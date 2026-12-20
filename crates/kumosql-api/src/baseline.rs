//! `kumosql baseline write` and `kumosql baseline update`: the stored quality baseline that the
//! `untangle` gates compare with.
//!
//! The baseline is built from the untangle score of the project (see
//! [`kumosql_analysis::baseline`]). These commands write one file, and only where the caller
//! says: `--out FILE`, or `kumosql-baseline.json` inside the project folder. The file is written
//! to a temporary neighbour and renamed, through the extended-path helpers, so a failed run never
//! leaves half a file. Nothing else is written and nothing is read beyond the project, the usage
//! files and the baseline the caller names.

use std::path::{Path, PathBuf};

use kumosql_analysis::baseline::{diff, Baseline, BaselineFinding, ScoreChange, DEFAULT_FILE_NAME};
use kumosql_analysis::untangle::{score_pipeline, UsageTable};
use kumosql_analysis::untangle_groups::GroupBy;
use kumosql_pipeline::actions::{read_gaps, ActionUnknown};
use serde::Serialize;

use crate::untangle_options::UntangleOptions;
use crate::{
    display_name, git_input, load_schema, require_file, usage_input, CliError, Command, Envelope,
    ErrorKind, SchemaFile,
};

/// The largest baseline file read.
const MAX_BASELINE_BYTES: u64 = 16 * 1024 * 1024;

/// What `baseline write` and `baseline update` score: the project and how `untangle` would score
/// it. Use the same settings for the baseline and for the gates that read it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BaselineScoring {
    /// A Dataform project folder, or a git revision (then `--out` is required).
    pub project_dir: PathBuf,
    /// A compiled Dataform graph for `project_dir`.
    pub compiled: Option<PathBuf>,
    /// Usage exports (they decide the `orphans` axis).
    pub usage: Vec<PathBuf>,
    pub generated_tags: Vec<String>,
    pub generated_paths: Vec<String>,
    /// `--group-by`, `tag_groups` and `score_weights`. Only these fields are read. With no
    /// grouping, `baseline write` uses `folder`, and `baseline update` keeps the file's.
    pub options: UntangleOptions,
}

/// The scores a baseline holds, without the findings.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BaselineSummary {
    pub total_score: f64,
    pub axes: std::collections::BTreeMap<String, f64>,
    pub group_by: Vec<String>,
    pub groups: usize,
    pub findings: usize,
}

impl BaselineSummary {
    fn of(baseline: &Baseline) -> Self {
        BaselineSummary {
            total_score: baseline.total_score,
            axes: baseline.axes.clone(),
            group_by: baseline.group_by.clone(),
            groups: baseline.groups.len(),
            findings: baseline.findings.len(),
        }
    }
}

/// The body of a `kumosql/baseline-write/v1` document.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BaselineWriteOutput {
    /// The file written, by name only.
    pub file: String,
    pub baseline: BaselineSummary,
    /// Files, folders and configs of the project that could not be read.
    pub unread: Vec<ActionUnknown>,
}

/// The body of a `kumosql/baseline-update/v1` document.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BaselineUpdateOutput {
    /// The file refreshed, by name only.
    pub file: String,
    /// Whether the file was rewritten: false when nothing changed, and when the update was
    /// refused.
    pub written: bool,
    /// Why nothing was written although something changed: the update would record a
    /// regression and `--accept-regressions` was not given. The exit status is then 3.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
    /// The baseline as it was.
    pub before: BaselineSummary,
    /// The baseline as the project scores now (what was written, or would have been).
    pub after: BaselineSummary,
    /// Scores that fell, the largest improvement first.
    pub improved: Vec<ScoreChange>,
    /// Scores that rose, the largest first.
    pub regressed: Vec<ScoreChange>,
    /// Findings the old file had and the project no longer has.
    pub findings_resolved: Vec<BaselineFinding>,
    /// Findings the project has and the old file did not.
    pub findings_new: Vec<BaselineFinding>,
    /// Files, folders and configs of the project that could not be read.
    pub unread: Vec<ActionUnknown>,
}

fn bad_args(message: impl Into<String>) -> CliError {
    CliError::new(ErrorKind::BadArguments, message)
}

/// Read a `kumosql/baseline/v1` file. Messages name the file, never its contents.
pub(crate) fn read_baseline(path: &Path) -> Result<Baseline, CliError> {
    require_file(path, "baseline file")?;
    let name = display_name(path);
    let unreadable = || {
        CliError::new(
            ErrorKind::NotReadable,
            format!("the baseline file {name} could not be read"),
        )
    };
    let size = crate::fs_paths::metadata(path)
        .map_err(|_| unreadable())?
        .len();
    if size > MAX_BASELINE_BYTES {
        return Err(CliError::new(
            ErrorKind::BadInput,
            format!("the baseline file {name} exceeds the {MAX_BASELINE_BYTES}-byte limit"),
        ));
    }
    let text = crate::fs_paths::read_to_string(path).map_err(|_| unreadable())?;
    Baseline::parse(&text).map_err(|reason| {
        CliError::new(
            ErrorKind::BadInput,
            format!("the baseline file {name} is not usable: {reason}"),
        )
    })
}

/// Several usage exports are one table: their rows are added together.
pub(crate) fn merged_usage(paths: &[&Path]) -> Result<Option<UsageTable>, CliError> {
    let mut merged: Option<UsageTable> = None;
    for path in paths {
        let table = usage_input::usage_table(path)?;
        match &mut merged {
            Some(all) => all.rows.extend(table.rows),
            None => merged = Some(table),
        }
    }
    Ok(merged)
}

fn score(
    scoring: &BaselineScoring,
    default_group_by: Option<&[String]>,
    schema: Option<&SchemaFile>,
) -> Result<(Baseline, Vec<ActionUnknown>), CliError> {
    let mut options = scoring.options.clone();
    if options.group_by.is_empty() {
        options.group_by = match default_group_by {
            Some(names) if !names.is_empty() => names
                .iter()
                .map(|n| n.parse::<GroupBy>().map_err(bad_args))
                .collect::<Result<_, _>>()?,
            _ => vec![GroupBy::Folder],
        };
    }
    let prepared = options.prepare(&scoring.generated_tags, &scoring.generated_paths)?;
    let usage_paths: Vec<&Path> = scoring.usage.iter().map(PathBuf::as_path).collect();
    let usage = merged_usage(&usage_paths)?;
    let anchors = git_input::Anchors::new(None, &[scoring.project_dir.as_path()]);
    let side = git_input::load_side(
        &scoring.project_dir,
        &anchors,
        schema,
        scoring.compiled.as_deref(),
    )?;
    let report = score_pipeline(&side.pipeline, &prepared.config, usage.as_ref());
    Ok((Baseline::from_report(&report), read_gaps(&side.pipeline)))
}

/// Write `text` to `path` through a temporary neighbour and a rename.
fn write_file(path: &Path, text: &str) -> Result<(), CliError> {
    let failed = || {
        CliError::new(
            ErrorKind::NotReadable,
            format!(
                "the baseline file {} could not be written",
                display_name(path)
            ),
        )
    };
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        crate::fs_paths::create_dir_all(parent).map_err(|_| failed())?;
    }
    let mut temp_name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    temp_name.push(".tmp");
    let temp = path.with_file_name(temp_name);
    crate::fs_paths::write(&temp, text).map_err(|_| failed())?;
    crate::fs_paths::rename(&temp, path).map_err(|_| {
        let _ = crate::fs_paths::remove_file(&temp);
        failed()
    })
}

/// `kumosql baseline write <project-dir> [--out FILE] [--force]`: score the project and store the
/// baseline (`kumosql/baseline/v1`) in `out`, or in `kumosql-baseline.json` inside the project
/// folder. This writes that one file; an existing file is only replaced with `force`.
pub fn baseline_write(
    scoring: &BaselineScoring,
    out: Option<&Path>,
    force: bool,
    schema: Option<&Path>,
) -> Result<Envelope<BaselineWriteOutput>, CliError> {
    baseline_write_with_schema(scoring, out, force, load_schema(schema)?.as_ref())
}

pub(crate) fn baseline_write_with_schema(
    scoring: &BaselineScoring,
    out: Option<&Path>,
    force: bool,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<BaselineWriteOutput>, CliError> {
    let path = match out {
        Some(path) => path.to_path_buf(),
        None if scoring.project_dir.is_dir() => scoring.project_dir.join(DEFAULT_FILE_NAME),
        None => {
            return Err(bad_args(
                "the project is a git revision: give the file to write with --out",
            ))
        }
    };
    if path.is_dir() {
        return Err(bad_args(format!(
            "--out {} is a folder: name a file",
            display_name(&path)
        )));
    }
    if path.exists() && !force {
        return Err(bad_args(format!(
            "{} already exists: refresh it with `kumosql baseline update`, or replace it with --force",
            display_name(&path)
        )));
    }
    let (baseline, unread) = score(scoring, None, schema)?;
    write_file(&path, &baseline.to_text())?;
    Ok(Envelope::new(
        Command::BaselineWrite,
        BaselineWriteOutput {
            file: display_name(&path),
            baseline: BaselineSummary::of(&baseline),
            unread,
        },
    ))
}

/// `kumosql baseline update <project-dir> --baseline FILE [--accept-regressions]`: score the
/// project again and refresh the baseline file. The document says what improved and what got
/// worse. When something got worse (a score rose, a finding is new) nothing is written unless
/// `accept_regressions`: the document is printed and `refused` says why (exit status 3).
pub fn baseline_update(
    scoring: &BaselineScoring,
    baseline: &Path,
    accept_regressions: bool,
    schema: Option<&Path>,
) -> Result<Envelope<BaselineUpdateOutput>, CliError> {
    baseline_update_with_schema(
        scoring,
        baseline,
        accept_regressions,
        load_schema(schema)?.as_ref(),
    )
}

pub(crate) fn baseline_update_with_schema(
    scoring: &BaselineScoring,
    path: &Path,
    accept_regressions: bool,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<BaselineUpdateOutput>, CliError> {
    let old = read_baseline(path)?;
    let (new, unread) = score(scoring, Some(&old.group_by), schema)?;
    let changes = diff(&old, &new);
    let changed = old != new;
    let refused = (changes.has_regressions() && !accept_regressions).then(|| {
        let mut parts: Vec<String> = changes
            .regressed
            .iter()
            .take(5)
            .map(|c| {
                format!(
                    "{} rose by {:.4} (baseline {:.4}, now {:.4})",
                    c.subject.replacen(':', " ", 1),
                    c.delta,
                    c.before,
                    c.after
                )
            })
            .collect();
        if !changes.findings_new.is_empty() {
            parts.push(format!("{} new finding(s)", changes.findings_new.len()));
        }
        format!(
            "the baseline was not updated: {}; fix them, or record them with --accept-regressions",
            parts.join("; ")
        )
    });
    let written = changed && refused.is_none();
    if written {
        write_file(path, &new.to_text())?;
    }
    Ok(Envelope::new(
        Command::BaselineUpdate,
        BaselineUpdateOutput {
            file: display_name(path),
            written,
            refused,
            before: BaselineSummary::of(&old),
            after: BaselineSummary::of(&new),
            improved: changes.improved,
            regressed: changes.regressed,
            findings_resolved: changes.findings_resolved,
            findings_new: changes.findings_new,
            unread,
        },
    ))
}

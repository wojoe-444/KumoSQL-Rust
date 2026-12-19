//! `kumosql untangle` and `kumosql untangle-diff`: the pipeline untangling score of a Dataform
//! project, and the comparison of two saved scores.

use std::io::Read;
use std::path::Path;

use kumosql_analysis::untangle::{
    diff_untangle, parse_usage_csv, parse_usage_json, score_pipeline, UntangleDiff,
    UntangleOptions, UntangleReport,
};
use kumosql_pipeline::actions::{read_gaps, ActionUnknown};
use kumosql_pipeline::SchemaFile;
use serde::Serialize;

use crate::{
    display_name, load_project, load_schema, require_file, CliError, Command, Envelope, ErrorKind,
};

/// The largest usage, options or report file read (16 MiB).
pub const MAX_UNTANGLE_INPUT_BYTES: u64 = 16 * 1024 * 1024;

/// `kumosql untangle`: the untangling score, and what the project loader could not read.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UntangleOutput {
    #[serde(flatten)]
    pub report: UntangleReport,
    /// Files, folders and configs of the project that could not be read (as `kumosql actions`
    /// lists them in `unknown`).
    pub unread: Vec<ActionUnknown>,
}

/// What `kumosql untangle` takes besides the project folder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UntangleInputs<'a> {
    /// A JSON file of [`UntangleOptions`] (every field optional).
    pub options: Option<&'a Path>,
    /// A flat per-table usage file: CSV, or JSON when the name ends in `.json`.
    pub usage: Option<&'a Path>,
    /// File path patterns of generated models, added to the options' own.
    pub generated: &'a [String],
    /// Dataform tags of generated models, added to the options' own.
    pub generated_tags: &'a [String],
}

fn read_input(path: &Path, role: &str) -> Result<String, CliError> {
    require_file(path, role)?;
    let name = display_name(path);
    let unreadable = || {
        CliError::new(
            ErrorKind::NotReadable,
            format!("the {role} {name} could not be read as UTF-8 text"),
        )
    };
    let file = std::fs::File::open(path).map_err(|_| unreadable())?;
    let mut text = String::new();
    file.take(MAX_UNTANGLE_INPUT_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|_| unreadable())?;
    if text.len() as u64 > MAX_UNTANGLE_INPUT_BYTES {
        return Err(CliError::new(
            ErrorKind::BadInput,
            format!("the {role} {name} exceeds the {MAX_UNTANGLE_INPUT_BYTES}-byte limit"),
        ));
    }
    Ok(text)
}

fn is_json(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("json"))
}

/// The scoring options: the options file (or the defaults), the usage file and the generated
/// patterns and tags.
pub fn untangle_options(inputs: &UntangleInputs<'_>) -> Result<UntangleOptions, CliError> {
    let mut options = match inputs.options {
        Some(path) => {
            let text = read_input(path, "options file")?;
            serde_json::from_str::<UntangleOptions>(&text).map_err(|e| {
                CliError::new(
                    ErrorKind::BadInput,
                    format!(
                        "the options file {} is not untangle options (line {}, column {})",
                        display_name(path),
                        e.line(),
                        e.column()
                    ),
                )
            })?
        }
        None => UntangleOptions::default(),
    };
    if let Some(path) = inputs.usage {
        let text = read_input(path, "usage file")?;
        let parsed = if is_json(path) {
            parse_usage_json(&text)
        } else {
            parse_usage_csv(&text)
        };
        let usage = parsed.map_err(|e| {
            CliError::new(
                ErrorKind::BadInput,
                format!("the usage file {}: {e}", display_name(path)),
            )
        })?;
        options.usage = Some(usage);
    }
    options
        .generated
        .path_patterns
        .extend(inputs.generated.iter().cloned());
    options
        .generated
        .tags
        .extend(inputs.generated_tags.iter().cloned());
    Ok(options)
}

/// `kumosql untangle <project-dir>`: the decomposable untangling score of a Dataform project
/// (lower is better), with every component, per-model breakdown, offenders, consolidation
/// targets and, with usage, the usage rolled up the graph.
pub fn untangle(
    project_dir: &Path,
    inputs: &UntangleInputs<'_>,
    schema: Option<&Path>,
) -> Result<Envelope<UntangleOutput>, CliError> {
    untangle_with_schema(project_dir, inputs, load_schema(schema)?.as_ref())
}

pub(crate) fn untangle_with_schema(
    project_dir: &Path,
    inputs: &UntangleInputs<'_>,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<UntangleOutput>, CliError> {
    let options = untangle_options(inputs)?;
    let pipeline = load_project(project_dir, schema)?;
    let report = score_pipeline(&pipeline, &options);
    Ok(Envelope::new(
        Command::Untangle,
        UntangleOutput {
            report,
            unread: read_gaps(&pipeline),
        },
    ))
}

fn read_report(path: &Path, role: &str) -> Result<UntangleReport, CliError> {
    let text = read_input(path, role)?;
    untangle_report_from_json(&text).map_err(|_| {
        CliError::new(
            ErrorKind::BadInput,
            format!(
                "the {role} {} is not a kumosql untangle report",
                display_name(path)
            ),
        )
    })
}

/// Read an untangle report from JSON: a `kumosql/untangle/v1` document or the bare report.
pub fn untangle_report_from_json(text: &str) -> Result<UntangleReport, CliError> {
    serde_json::from_str::<UntangleReport>(text).map_err(|_| {
        CliError::new(
            ErrorKind::BadInput,
            "the text is not a kumosql untangle report",
        )
    })
}

/// `kumosql untangle-diff <before> <after>`: compare two saved untangle reports.
pub fn untangle_diff(before: &Path, after: &Path) -> Result<Envelope<UntangleDiff>, CliError> {
    let before = read_report(before, "before report")?;
    let after = read_report(after, "after report")?;
    Ok(Envelope::new(
        Command::UntangleDiff,
        diff_untangle(&before, &after),
    ))
}

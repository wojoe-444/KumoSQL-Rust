//! `check_malloy`: is a Malloy model's `primary_key` really the grain of its table, and does each
//! `join_one` match at most one row?
//!
//! The structural checks of [`kumosql_pipeline::malloy_check`] (a join `with` a source without
//! `primary_key`, join cycles, duplicate names, undefined sources and fields) plus checks against
//! what the server holds: the table's derived or declared grain (the table profiles and the grain
//! claims), saved data profiles and join profiles, the schema snapshot and the project's columns,
//! and sums or averages of ratio columns. Each finding is `contradicted`, `unconfirmed` or
//! `confirmed`, with its evidence; an unconfirmed key names the `profile_table` or `join_profile`
//! call that would measure it. It reads no warehouse. Default: the server's `--malloy` folders.

use std::path::{Path, PathBuf};

use kumosql_analysis::data_profile::{lookup, KeyObservation};
use kumosql_pipeline::malloy_check::{
    check, import_loader, read_files, Evidence, KeyMeasurement, CONFIRMED, CONTRADICTED, STATUSES,
    UNCONFIRMED,
};

use crate::answer::{clip, plural, Answer, Listing, ToolError};
use crate::json::J;
use crate::project::Project;
use crate::registry::{choice, string, Args, Tool};

type Loader = Box<dyn Fn(&str, &str) -> Option<(String, String)>>;
/// The files to check, their import loader, and how the answer names them.
type ToolFiles = (Vec<(String, String)>, Option<Loader>, String);

pub fn tool() -> Tool {
    Tool {
        name: "check_malloy",
        title: "Check a Malloy model against the project",
        description: "Is this Malloy model's primary_key really the grain of its table, and does each join_one match at most one row? Structural \
checks (join `with` a source without primary_key, join cycles, duplicate names, undefined sources and fields) plus checks against what \
the server holds: the table's derived or declared grain, saved data profiles and join profiles, the schema snapshot and the project's \
columns, and sums or averages of ratio columns. Each finding is contradicted, unconfirmed or confirmed, with its evidence; an unconfirmed \
key names the profile_table or join_profile call that would measure it. Reads no warehouse. Default: the server's --malloy folders.",
        properties: vec![
            ("path", string("A .malloy file or folder, relative to the project folder (or a --malloy folder).")),
            ("text", string("Malloy source to check instead of a file (imports are not followed).")),
            ("status", choice(&STATUSES, "Only findings with this status.")),
        ],
        required: &[],
        open_world: false,
        run,
        assets: None,
    }
}

fn keys_text(keys: &[String]) -> String {
    if keys.is_empty() {
        "a single row".into()
    } else {
        keys.join(", ")
    }
}

/// The `--malloy` folders, resolved.
pub(crate) fn malloy_folders(p: &Project) -> Vec<PathBuf> {
    p.settings
        .malloy
        .iter()
        .map(|f| f.canonicalize().unwrap_or_else(|_| f.clone()))
        .collect()
}

/// The file or folder `given` names inside the project folder (or the current folder, when there
/// is none) or one of the `--malloy` `folders`; `None` when there is no such thing there.
pub(crate) fn inside_roots(p: &Project, folders: &[PathBuf], given: &str) -> Option<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    roots.push(
        p.root()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default()),
    );
    roots.extend(folders.iter().cloned());
    let roots: Vec<PathBuf> = roots
        .iter()
        .map(|r| r.canonicalize().unwrap_or_else(|_| r.clone()))
        .collect();
    let candidate = Path::new(given);
    let targets: Vec<PathBuf> = if candidate.is_absolute() {
        vec![candidate.to_path_buf()]
    } else {
        roots.iter().map(|root| root.join(candidate)).collect()
    };
    targets
        .into_iter()
        .filter_map(|target| target.canonicalize().ok())
        .find(|target| roots.iter().any(|root| target.starts_with(root)))
}

/// The files a call names: `text`, a `path` inside the project or a `--malloy` folder, or every
/// `--malloy` folder; with the import loader and how the answer names them.
fn tool_files(p: &Project, args: &Args) -> Result<ToolFiles, ToolError> {
    if let Some(text) = args.str("text") {
        return Ok((
            vec![("(text)".to_string(), text.to_string())],
            None,
            "the text given".into(),
        ));
    }
    let folders = malloy_folders(p);
    if let Some(given) = args.str("path") {
        if !p.load_saved_profiles_and_equivalences {
            return Err(
                ToolError::new("file paths are not available in offline mode")
                    .with_next("Pass text=... with the Malloy source instead."),
            );
        }
        if let Some(target) = inside_roots(p, &folders, given) {
            let files = read_files(&target).map_err(|e| {
                ToolError::new(clip(&e.to_string(), 200)).with_next(
                    "Pass a .malloy file or a folder of them, relative to the project folder.",
                )
            })?;
            let base = if target.is_dir() {
                target.clone()
            } else {
                target.parent().map(Path::to_path_buf).unwrap_or_default()
            };
            let loader: Loader = Box::new(import_loader(&base));
            return Ok((files, Some(loader), clip(given, 60)));
        }
        return Err(ToolError::new(
            "no such .malloy file or folder inside the project folder or a --malloy folder",
        )
        .with_next(
            "Pass the path relative to the project folder, or text=... with the Malloy source.",
        ));
    }
    if folders.is_empty() {
        let next = if p.load_saved_profiles_and_equivalences {
            "Pass path=... (a .malloy file or folder inside the project) or text=... (the Malloy source), or start the server with --malloy DIR."
        } else {
            "Pass text=... with the Malloy source."
        };
        return Err(ToolError::new("no Malloy model to check").with_next(next));
    }
    let mut files: Vec<(String, String)> = Vec::new();
    let mut loaders: Vec<(String, Loader)> = Vec::new();
    for (n, folder) in folders.iter().enumerate() {
        let name = folder
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let prefix = if folders.len() == 1 {
            format!("{name}/")
        } else {
            format!("{}:{name}/", n + 1)
        };
        let Ok(found) = read_files(folder) else {
            continue;
        };
        files.extend(
            found
                .into_iter()
                .map(|(f, text)| (format!("{prefix}{f}"), text)),
        );
        loaders.push((prefix, Box::new(import_loader(folder))));
    }
    if files.is_empty() {
        return Err(ToolError::new("the --malloy folders hold no .malloy files")
            .with_next("Pass path=... or text=..."));
    }
    let loader: Loader = Box::new(move |importing: &str, spec: &str| {
        let (prefix, load) = loaders
            .iter()
            .find(|(p, _)| importing.starts_with(p.as_str()))?;
        let (name, text) = load(&importing[prefix.len()..], spec)?;
        Some((format!("{prefix}{name}"), text))
    });
    Ok((files, Some(loader), "the --malloy folders".into()))
}

/// What the project shows and states about the keys of its tables, for the checks of a Malloy
/// model. `observations` are its saved measurements ([`Project::key_observations`]) and `ratio` is
/// its [`crate::context::ratio_context`].
pub fn project_evidence<'a>(
    p: &'a Project,
    observations: &'a [KeyObservation],
    ratio: &'a dyn kumosql_types::ratio_check::RatioContext,
) -> Evidence<'a> {
    Evidence {
        pipeline: Some(&p.pipeline),
        project_label: None,
        // the server's snapshot keeps only the project's tables, so a warehouse table outside the
        // project has no column list here
        snapshot: p.snapshot(),
        assumed: Default::default(),
        grain: Some(Box::new(move |key: &str| grain_of(p, key))),
        measured: Some(Box::new(move |names: &[String], columns: &[String]| {
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            let columns: Vec<&str> = columns.iter().map(String::as_str).collect();
            let (kind, found) = lookup(observations, &names, &columns);
            let o = found?;
            Some(KeyMeasurement {
                kind,
                source: if o.source == "join_profile" {
                    "join_profile".into()
                } else {
                    "data_profile".into()
                },
                generated_at: o.generated_at.clone(),
                columns: o.columns.clone(),
                rows: o.rows,
                counts: o.counts(),
                null_rows: o.null_rows,
            })
        })),
        measurements: observations.len(),
        ratio_context: Some(ratio),
        surface: "mcp".into(),
    }
}

fn run(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    let (files, loader, label) = tool_files(p, args)?;
    let observations = p.key_observations();
    let ratio = crate::context::ratio_context(p);
    let evidence = project_evidence(p, &observations, &ratio);
    let report = check(&files, &evidence, loader.as_deref());
    let counts = report.counts();
    let wanted = args.str("status");
    let rows: Vec<J> = report
        .findings
        .iter()
        .filter(|f| wanted.is_none_or(|w| f.status == w))
        .map(|f| {
            let mut row = crate::obj! {
                "check" => f.check.as_str(),
                "status" => f.status.as_str(),
                "source" => f.source.as_str(),
                "at" => f.at.as_str(),
                "what" => clip(&f.what, 200),
                "why" => clip(&f.why, 240),
            };
            if let Some(next) = &f.next {
                row.insert("next", clip(next, 180));
            }
            row
        })
        .collect();
    let offset = args.offset();
    let mut answer = Answer::new("");
    answer.field(
        "checked",
        format!(
            "{} sources, {} joins, {} measures in {} file{} ({label})",
            report.sources,
            report.joins,
            report.measures,
            report.files.len(),
            plural(report.files.len())
        ),
    );
    for status in STATUSES {
        answer.count(status, counts.get(status).copied().unwrap_or(0));
    }
    answer.list(
        "findings",
        Listing::page(&rows, offset, rows.len().max(1))
            .primary()
            .keep(1),
    );
    for (what, reason) in report.unknown.iter().take(4) {
        answer.unknown(clip(what, 80), clip(reason, 140));
    }
    if report.unknown.len() > 4 {
        answer.unknown(
            format!("{} more parts of the model", report.unknown.len() - 4),
            "not read; pipeline::malloy_check::check_path lists them all",
        );
    }
    if report
        .evidence
        .get("schema_snapshot")
        .and_then(|v| v.as_bool())
        != Some(true)
    {
        answer.unknown(
            "which columns the warehouse tables have",
            "no schema snapshot: columns are checked only against the project's models and declared schemas",
        );
    }
    let (contradicted, unconfirmed, confirmed) = (
        counts.get(CONTRADICTED).copied().unwrap_or(0),
        counts.get(UNCONFIRMED).copied().unwrap_or(0),
        counts.get(CONFIRMED).copied().unwrap_or(0),
    );
    let lead = if contradicted > 0 {
        CONTRADICTED
    } else {
        UNCONFIRMED
    };
    let first = report
        .findings
        .iter()
        .find(|f| f.status == lead && f.next.is_some());
    answer.summary = if contradicted > 0 {
        format!("{contradicted} contradicted, {unconfirmed} unconfirmed, {confirmed} confirmed: the evidence shows problems in the model.")
    } else if unconfirmed > 0 {
        format!("Nothing contradicted; {unconfirmed} unconfirmed and {confirmed} confirmed. Unconfirmed is not a pass: the evidence is missing.")
    } else {
        format!("Nothing contradicted or unconfirmed: {confirmed} checks confirmed by the evidence the server holds.")
    };
    match first.and_then(|f| f.next.as_deref()) {
        Some(next) => answer.next(clip(next, 200)),
        None => answer.next("Check again after the model or the tables change; a saved measurement is a count on one day."),
    }
    Ok(answer)
}

/// The grain the project shows or states for table `key`, with where it comes from in words;
/// never a Malloy key.
fn grain_of(p: &Project, key: &str) -> Option<(Vec<String>, String)> {
    if p.is_model(key) {
        let profile = p.profile_of(key)?;
        let grain = &profile.grain;
        if !grain.known() {
            return None;
        }
        let name = crate::reasons::bare(key);
        let keys = keys_text(&grain.keys);
        let origin = if grain.status == kumosql_analysis::table_profile::GrainStatus::Derived {
            format!("the query of model {name}, whose grain is ({keys})")
        } else {
            format!(
                "{} ({keys})",
                p.grain_origin(key, grain)
                    .unwrap_or_else(|| "a declared grain".into())
            )
        };
        return Some((grain.keys.clone(), origin));
    }
    let claim = p.grain_claim(key)?;
    Some((
        claim.keys.clone(),
        format!("{} ({})", claim.origin, keys_text(&claim.keys)),
    ))
}

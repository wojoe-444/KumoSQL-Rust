//! The saved crosswalk: which tables and columns are the same (`equal`), differ on purpose
//! (`differs`) or have no counterpart (`missing`).
//!
//! It is two JSON files in the KumoSQL data folder (`KUMOSQL_HOME`, else the platform's) or in
//! the folder the caller names: `equivalences.json` holds the `equal` declarations, which proofs
//! may assume, and `crosswalk.json` the rest, which are records only. [`equivalence_list`] and
//! [`equivalence_suggest`] read them; [`equivalence_add`] and [`equivalence_remove`] write them.
//! Nothing is contacted.

use std::path::{Path, PathBuf};

use kumosql_analysis::crosswalk::shell_quote;
use kumosql_analysis::equivalences::{self, Equivalence, CROSSWALK_FILE, EQUAL_FILE};
use kumosql_refactor::pipeline_equivalence;
use serde::Serialize;
use serde_json::{json, Value};

use crate::parity_analysis::{bad_args, bad_input};
use crate::project_reports::{ProjectReportOutput, ProjectSource};
use crate::{CliError, Command, Envelope, ErrorKind, FloatArg, Output};

/// Which saved entries [`equivalence_list`] lists.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct EquivalenceFilter {
    /// Entries that name this table on either side, by full name or its last parts.
    pub table: Option<String>,
    /// Entries that name this column (of `table`, when given).
    pub column: Option<String>,
    /// `equal`, `differs` or `missing`.
    pub status: Option<String>,
}

/// The saved entries.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EquivalenceListOutput {
    /// How many entries are listed.
    pub count: usize,
    pub entries: Vec<Value>,
}

/// An entry to save.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct EquivalenceEntry {
    /// The table that stands for both, or `-` for none (with `status` `missing`).
    pub left: String,
    pub right: String,
    /// `LEFTCOL=RIGHTCOL`; `LEFTCOL=` or `=RIGHTCOL` for a column with no counterpart.
    pub columns: Vec<String>,
    /// The two tables hold the same rows, and a column that is not listed keeps its name.
    pub whole: bool,
    /// `equal` (the default), `differs` or `missing`.
    pub status: Option<String>,
    /// Why the two differ.
    pub explanation: Option<String>,
    /// Where it was checked.
    pub evidence: Option<String>,
    /// `YYYY-MM-DD`.
    pub verified_at: Option<String>,
}

/// The entry [`equivalence_add`] saved.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EquivalenceAddOutput {
    pub added: Value,
    /// The file it is in, inside the crosswalk folder.
    pub file: &'static str,
    /// Whether proofs may assume it (an `equal` entry).
    pub assumed_by_proofs: bool,
}

/// The entries [`equivalence_remove`] deleted.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EquivalenceRemoveOutput {
    pub removed: Vec<Value>,
}

/// How [`equivalence_suggest`] compares two sets of tables.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EquivalenceSuggestArgs {
    /// Tables, datasets, folders, name prefixes or globs.
    pub left: Vec<String>,
    pub right: Vec<String>,
    /// The folder of the saved crosswalk (default: the KumoSQL data folder).
    pub data_dir: Option<PathBuf>,
    /// The most suggestions listed (`None`: all).
    pub top: Option<usize>,
    /// Pairs that score under this are counted, not listed.
    pub min_score: FloatArg,
}

fn folder(data_dir: Option<&Path>) -> PathBuf {
    data_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(kumosql_analysis::metrics::default_crosswalk_dir)
}

/// The folder to read, after checking that both files can be read as a whole: an unreadable file
/// would otherwise look like an empty crosswalk.
pub(crate) fn readable(data_dir: Option<&Path>) -> Result<PathBuf, CliError> {
    let dir = folder(data_dir);
    if data_dir.is_some_and(|d| d.exists() && !d.is_dir()) {
        return Err(bad_args("the crosswalk folder is not a folder"));
    }
    equivalences::check_files(&dir).map_err(|e| bad_input(e.to_string()))?;
    Ok(dir)
}

fn writable(data_dir: Option<&Path>) -> Result<PathBuf, CliError> {
    let dir = readable(data_dir)?;
    for file in [EQUAL_FILE, CROSSWALK_FILE] {
        kumosql_core::state::require_writes_at(&dir.join(file), "the crosswalk")
            .map_err(|e| bad_args(e.to_string()))?;
    }
    Ok(dir)
}

fn labelled(entry: &Equivalence) -> Value {
    let mut value = entry.to_json();
    value["label"] = json!(entry.label());
    value
}

/// The saved entries, each with a `label` in words. With a table or a column each entry also
/// says which side matched, the `counterpart` table and the matching column pairs.
pub fn equivalence_list(
    data_dir: Option<&Path>,
    filter: &EquivalenceFilter,
) -> Result<Envelope<EquivalenceListOutput>, CliError> {
    let listed = pipeline_equivalence::equivalence_list(
        &readable(data_dir)?,
        filter.status.as_deref(),
        filter.table.as_deref(),
        filter.column.as_deref(),
    )
    .map_err(bad_args)?;
    let entries = match listed {
        Value::Array(entries) => entries,
        _ => Vec::new(),
    };
    Ok(Envelope::new(
        Command::EquivalenceList,
        EquivalenceListOutput {
            count: entries.len(),
            entries,
        },
    ))
}

/// Save one entry. An entry that repeats or contradicts a saved one is refused, and so is a
/// table defined through itself. An `equal` entry is taken on trust: every proof that reads the
/// right table may assume it.
pub fn equivalence_add(
    data_dir: Option<&Path>,
    entry: &EquivalenceEntry,
) -> Result<Envelope<EquivalenceAddOutput>, CliError> {
    let saved = pipeline_equivalence::equivalence_add(
        &writable(data_dir)?,
        &entry.left,
        &entry.right,
        &entry.columns,
        entry.whole,
        entry.status.as_deref().unwrap_or("equal"),
        entry.explanation.as_deref(),
        entry.evidence.as_deref(),
        entry.verified_at.as_deref(),
    )
    .map_err(bad_args)?;
    Ok(Envelope::new(
        Command::EquivalenceAdd,
        EquivalenceAddOutput {
            added: labelled(&saved),
            file: if saved.is_equal() {
                EQUAL_FILE
            } else {
                CROSSWALK_FILE
            },
            assumed_by_proofs: saved.is_equal(),
        },
    ))
}

/// Delete the entries for the table `right` (or for a table with no counterpart), only those from
/// `left` and with `status` when given. No matching entry is a `not_found` error.
pub fn equivalence_remove(
    data_dir: Option<&Path>,
    right: &str,
    left: Option<&str>,
    status: Option<&str>,
) -> Result<Envelope<EquivalenceRemoveOutput>, CliError> {
    let dir = writable(data_dir)?;
    let before = equivalences::load_all(&dir);
    pipeline_equivalence::equivalence_remove(&dir, right, left, status).map_err(bad_args)?;
    let after = equivalences::load_all(&dir);
    let removed: Vec<Value> = before
        .iter()
        .filter(|entry| !after.contains(entry))
        .map(labelled)
        .collect();
    if removed.is_empty() {
        return Err(CliError::new(
            ErrorKind::NotFound,
            "no saved entry matches (see kumosql equivalence list)",
        ));
    }
    Ok(Envelope::new(
        Command::EquivalenceRemove,
        EquivalenceRemoveOutput { removed },
    ))
}

/// Ranked candidate entries between two sets of tables of a project, from what their columns
/// mean rather than what they are called. Each has the `kumosql equivalence add` command that
/// would save it. Nothing is saved.
pub fn equivalence_suggest(
    project: &ProjectSource<'_>,
    args: &EquivalenceSuggestArgs,
) -> Result<Envelope<ProjectReportOutput<Value>>, CliError> {
    let min_score = args.min_score.get();
    if !(0.0..=1.0).contains(&min_score) {
        return Err(bad_args("--min-score must be from 0 to 1"));
    }
    let dir = readable(args.data_dir.as_deref())?;
    let pipeline = project.load()?;
    let mut found = pipeline_equivalence::equivalence_suggest(
        &pipeline,
        &args.left,
        &args.right,
        &dir,
        args.top,
        min_score,
    )
    .map_err(bad_args)?;
    // a hint saves to the folder that was read
    if let (Some(dir), Some(suggestions)) = (&args.data_dir, found["suggestions"].as_array_mut()) {
        let flag = format!(" --data-dir {}", shell_quote(&dir.to_string_lossy()));
        for suggestion in suggestions {
            for key in ["command_hint", "differs_hint"] {
                if let Value::String(hint) = &mut suggestion[key] {
                    hint.push_str(&flag);
                }
            }
        }
    }
    crate::project_reports::document(Command::EquivalenceSuggest, &pipeline, found)
}

/// One request about the saved crosswalk.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EquivalenceRequest {
    /// The folder of the saved crosswalk (default: the KumoSQL data folder).
    pub data_dir: Option<PathBuf>,
    pub action: EquivalenceAction,
}

/// What an [`EquivalenceRequest`] does.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum EquivalenceAction {
    /// [`equivalence_list`].
    List(EquivalenceFilter),
    /// [`equivalence_add`].
    Add(EquivalenceEntry),
    /// [`equivalence_remove`].
    Remove {
        right: String,
        left: Option<String>,
        status: Option<String>,
    },
}

impl EquivalenceRequest {
    pub(crate) fn run(&self, pretty: bool) -> Output {
        let dir = self.data_dir.as_deref();
        match &self.action {
            EquivalenceAction::List(filter) => {
                Output::document(equivalence_list(dir, filter), pretty)
            }
            EquivalenceAction::Add(entry) => Output::document(equivalence_add(dir, entry), pretty),
            EquivalenceAction::Remove {
                right,
                left,
                status,
            } => Output::document(
                equivalence_remove(dir, right, left.as_deref(), status.as_deref()),
                pretty,
            ),
        }
    }
}

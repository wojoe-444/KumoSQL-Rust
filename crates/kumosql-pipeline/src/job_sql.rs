//! Scheduled-job SQL loaded beside a Dataform project, joined to it by the tables the jobs write.
//!
//! Mirrors `kumosql.job_sql`. During a move from scheduled BigQuery SQL jobs to Dataform, the new
//! models usually reach the old tables through declarations, and lineage inside the project stops
//! there. This module loads the old jobs into the same [`Pipeline`], one model per step that
//! writes a table, so [`Pipeline::trace_column`] on a Dataform column continues into the job
//! statement that wrote the declared table, and on through the jobs before it. Each hop that lies
//! in a job carries the job's id and step ([`crate::TraceHop::job_id`], [`crate::TraceHop::step`]).
//!
//! Two inputs are read:
//!
//! * **A job folder**: one SQL script per job and a manifest, `jobs.yaml` (or `jobs.yml` /
//!   `jobs.json`), with optional `defaults: {project, dataset}` and `jobs: [{job_id, script,
//!   project?, dataset?, destination?, steps?: [{step, destination, statement?}]}]`. Steps are read
//!   from the script's own statements when left out; `destination` names where a script's final
//!   plain `SELECT` writes. Paths are relative to the manifest.
//! * **A job-history export** (`INFORMATION_SCHEMA.JOBS` rows as JSON, JSON lines or CSV): query
//!   text, destination table, statement type, `parent_job_id`. Child jobs of a script are grouped
//!   under it in run order; runs of one scheduled query (same text, literals aside, same
//!   destination) fold into one writer. Dry runs and failed jobs are left out. When the parent's
//!   own text hides the work (a `CALL` of a procedure whose definition is not in it, or
//!   `EXECUTE IMMEDIATE` of dynamic SQL), the script is the statements its child jobs ran, in run
//!   order (a child job with children of its own, such as a nested `CALL`, gives its children).
//!
//! A step's own SQL is the statement that writes the table plus what it needs from earlier in the
//! script (`DECLARE` / `SET`, procedure definitions, the scalar functions it calls, statements
//! that cannot be read, the `CREATE` that gives the table's columns), with lines kept.
//!
//! Intermediate tables are steps of their own, so a trace shows each one as a hop. A temporary
//! table a step reads is a model under a script-local key ([`script_table_key`]), built by the
//! script's `CREATE` of it and every `INSERT` / `MERGE` / `UPDATE` / `DELETE` that fills or
//! changes it (a `MERGE` or `UPDATE` read as the fills it equals, a `DELETE` or a `MERGE`'s
//! conditions as row scope), and the step reads it by that key, as does an inlined procedure
//! body that reads it. One whose columns are not known (a `SELECT *` over a table that no loaded
//! step, definition, declared schema or warehouse schema snapshot lists) stays in the reader's SQL
//! instead ([`JobStep::inlined_temps`]). A real table the script creates and then fills with
//! further `INSERT ... SELECT`s, `MERGE`s or `UPDATE`s is one step read as one query. Each step
//! names the statements that build its table
//! ([`JobStep::statements`]) and whether the table outlives the script ([`JobStep::lifecycle`]: a
//! temporary table, or a table a later statement drops); its model carries both.
//!
//! A called SQL function is traced through its body (see [`crate::udf_model`]). Unqualified table names take the job's project and
//! dataset first, so an old bare name never resolves to a new model. An `EXECUTE IMMEDIATE` whose
//! text is known before the script runs (a literal, or script values built from literals) is read
//! as the statement it runs, and that statement takes its place in the step's SQL.
//!
//! A `CALL` of a procedure defined in the script, in another loaded job script, or supplied by the
//! caller ([`with_jobs_and_procedures`]) is read as the procedure body ([`crate::procedures`]):
//! each table the body writes is a step at the `CALL`, whose SQL puts the body in place of the
//! call on the call's own lines. A procedure definition stays in a step only for a `CALL` kept as
//! written.
//!
//! Gaps: `job_writer_ambiguous` (more than one loaded writer), `job_writer_missing` (a declaration
//! in a dataset the jobs write that no loaded job writes), `job_destination_ambiguous`,
//! `job_sql_unread`, `job_call_not_inlined` (a `CALL` kept as written: the procedure is unknown or
//! the call is not simple). Notes: `job_temp_table_inlined` (a temporary table read inside its
//! reader's SQL because its columns are not known). Nothing here contacts BigQuery or writes
//! anything.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use kumosql_sql::ast::{CopyKind, ObjectName, Query, Statement, TableFactor, TableName};
use kumosql_sql::scripts::{
    analyse_script, lex, script_tree, split_script, token_reads, Disposition, NodeKind, ScriptNode,
    TokKind, MAX_PROCEDURE_DEPTH,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::pipeline::{Pipeline, TargetResolver};
use crate::procedures::{CallNotInlined, ProcedureSet};
use crate::types::{Model, ModelKind, PipelineDiagnostic, TableLifecycle, Target};
use crate::writers::TableWriter;

pub const MANIFEST_NAMES: [&str; 3] = ["jobs.yaml", "jobs.yml", "jobs.json"];
pub const MAX_MANIFEST_BYTES: u64 = 1_000_000;
pub const MAX_SCRIPT_BYTES: u64 = 2_000_000;
pub const MAX_JOBS: usize = 5_000;
/// How the dataset part of every script-local table key starts (see [`script_table_key`]).
pub const SCRIPT_DATASET_PREFIX: &str = "_script_";
const MAX_PROBLEMS: usize = 5;
const JOB_KEYS: [&str; 6] = [
    "job_id",
    "script",
    "project",
    "dataset",
    "destination",
    "steps",
];
const STEP_KEYS: [&str; 3] = ["step", "destination", "statement"];
const TOP_KEYS: [&str; 2] = ["defaults", "jobs"];
const DEFAULT_KEYS: [&str; 2] = ["project", "dataset"];
/// Statement kinds that write values into a table's columns (DELETE, TRUNCATE and DROP do not).
const VALUE_WRITES: [&str; 7] = [
    "create_table",
    "create_view",
    "insert",
    "merge",
    "update",
    "clone",
    "copy",
];
const CONTEXT: [&str; 2] = ["declare", "set"];
const OPAQUE: [&str; 4] = ["call", "execute", "execute_immediate", "other"];

/// The job folder or job history cannot be used; the message names what is wrong and where.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct JobSqlError(pub String, Option<String>);

impl JobSqlError {
    /// An error whose message may quote the input.
    pub fn new(message: impl Into<String>) -> Self {
        JobSqlError(message.into(), None)
    }

    /// An error whose message names at most the file that was given.
    fn plain(message: impl Into<String>) -> Self {
        let message = message.into();
        JobSqlError(message.clone(), Some(message))
    }

    /// The message without job ids, table names, paths of scripts and SQL, for logs and reports.
    /// `None` when there is no such form.
    pub fn without_values(&self) -> Option<&str> {
        self.1.as_deref()
    }
}

type R<T> = std::result::Result<T, JobSqlError>;

// ------------------------------------------------------------------ what is loaded

/// One step a manifest names: its number, the table it writes, optionally which statement it is.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ManifestStep {
    pub step: u32,
    pub destination: String,
    pub statement: Option<usize>,
}

/// One job: its script and what unqualified names in it mean.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct JobScript {
    pub job_id: String,
    pub text: String,
    pub path: Option<String>,
    pub project: String,
    pub dataset: String,
    /// Where a final plain `SELECT` writes (a scheduled query's destination table).
    pub destination: String,
    /// `None`: the steps are read from the script's own statements.
    pub steps: Option<Vec<ManifestStep>>,
    /// `folder` or `history`.
    pub origin: String,
    /// How many runs of the job were folded into this script (one for a job folder).
    pub runs: usize,
    /// When the latest run ran (its start time, else its creation time). `job_id` is that run's.
    pub last_run: Option<String>,
    /// When the earliest run ran (its start time, else its creation time).
    pub first_run: Option<String>,
    /// When the latest run ended.
    pub last_end_time: Option<String>,
    /// The tables the job history says the job wrote (the destinations of its write statements,
    /// its child jobs' included; temporary tables left out), as `project.dataset.table`. A table
    /// here that no step of the script writes is a writer that could not be traced.
    pub observed_writes: Vec<String>,
}

impl JobScript {
    /// A job read from a folder, steps read from the script.
    pub fn new(job_id: impl Into<String>, text: impl Into<String>) -> Self {
        JobScript {
            job_id: job_id.into(),
            text: text.into(),
            path: None,
            project: String::new(),
            dataset: String::new(),
            destination: String::new(),
            steps: None,
            origin: "folder".into(),
            runs: 1,
            last_run: None,
            first_run: None,
            last_end_time: None,
            observed_writes: Vec::new(),
        }
    }
}

/// One statement of a job that writes a table, ready to be a model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobStep {
    pub job_id: String,
    pub step: u32,
    /// The statement's number in the script (1-based).
    pub statement: usize,
    pub destination: Vec<String>,
    pub sql: String,
    /// `view` for `CREATE VIEW`, else `sql`.
    pub kind: String,
    /// The statement that writes the table: `create_table`, `create_view`, `insert`, `merge`,
    /// `update`, `select` (a scheduled query's destination), `copy`, `clone`. A step of an
    /// inlined `CALL` has the kind of the body's statement.
    pub statement_kind: String,
    pub path: Option<String>,
    pub origin: String,
    pub runs: usize,
    /// Every statement of the script (1-based) that builds the table, in order: the `CREATE` that
    /// defines it, then each statement that fills it. `statement` is the last. A step read from
    /// an inlined `CALL` names the `CALL`.
    pub statements: Vec<usize>,
    /// Whether the table outlives the script: [`TableLifecycle::Temporary`] for a temporary table
    /// of the script (its `destination` is then a script-local key, see [`script_table_key`]),
    /// [`TableLifecycle::Dropped`] for a table a later statement of the script drops.
    pub lifecycle: TableLifecycle,
    /// Temporary tables (names in lower case) this step reads inside its own SQL, with the
    /// statements that build them, rather than as models of their own: their columns are not
    /// known (a `SELECT *` over a table that no loaded step, definition, declared schema or
    /// warehouse schema snapshot lists). Their lineage is still traced, by column name, through the step;
    /// they have no hop of their own. Reported as the diagnostic `job_temp_table_inlined`.
    pub inlined_temps: Vec<String>,
}

impl JobStep {
    pub fn label(&self) -> String {
        format!("job {} step {}", self.job_id, self.step)
    }
}

/// The jobs read from one input.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobSet {
    pub source: String,
    pub scripts: Vec<JobScript>,
    /// Counts of what reading left out (dry runs, failed jobs, rows without text, runs folded).
    pub summary: BTreeMap<String, usize>,
    /// The files this input was read from, for a watcher.
    pub paths: Vec<PathBuf>,
    /// Jobs of a job history with no query text whose history shows the tables they wrote
    /// ([`JobScript::observed_writes`]; `text` is empty). They are counted as writers of those
    /// tables that could not be traced ([`crate::WriterGap::NoQueryText`]).
    pub unread: Vec<JobScript>,
}

/// What is wrong with a manifest: each problem in full, and without the values it quotes.
#[derive(Default)]
struct Problems {
    found: Vec<String>,
    plain: Vec<String>,
    /// How the entry being read is named in full, and by its place in the list.
    entry: (String, String),
}

impl Problems {
    /// A problem that quotes no value but the name of the entry.
    fn add(&mut self, text: impl Into<String>) {
        let text = text.into();
        self.add_quoting(text.clone(), text);
    }

    /// A problem that quotes a value, and the same one without it.
    fn add_quoting(&mut self, text: impl Into<String>, plain: impl Into<String>) {
        self.found.push(text.into());
        let plain = plain.into();
        let (full, place) = &self.entry;
        self.plain.push(match plain.strip_prefix(full.as_str()) {
            Some(rest) if !full.is_empty() => format!("{place}{rest}"),
            _ => plain,
        });
    }

    fn check(&self, where_: &str) -> R<()> {
        if self.found.is_empty() {
            return Ok(());
        }
        let message = |problems: &[String]| {
            let shown = &problems[..problems.len().min(MAX_PROBLEMS)];
            let more = if problems.len() > shown.len() {
                format!(" (and {} more)", problems.len() - shown.len())
            } else {
                String::new()
            };
            format!("{where_}: {}{more}", shown.join("; "))
        };
        Err(JobSqlError(
            message(&self.found),
            Some(message(&self.plain)),
        ))
    }
}

// ------------------------------------------------------------------ reading inputs

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Read a job folder (a folder with `jobs.yaml`, or the manifest itself) or a job-history export.
/// A `.json` file is a manifest when it is a mapping with `jobs`, a job history when it is a list.
pub fn load_job_sql(path: impl AsRef<Path>) -> R<JobSet> {
    let path = path.as_ref();
    if path.is_dir() {
        for name in MANIFEST_NAMES {
            if path.join(name).is_file() {
                return read_manifest(path.join(name));
            }
        }
        return Err(JobSqlError::plain(format!(
            "job folder {}: no manifest ({}) was found in it",
            file_name(path),
            MANIFEST_NAMES.join(", ")
        )));
    }
    if !path.is_file() {
        return Err(JobSqlError::plain(format!(
            "job SQL input {} was not found",
            file_name(path)
        )));
    }
    let suffix = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    match suffix.as_str() {
        "yaml" | "yml" => read_manifest(path),
        "json" => {
            let data = read_text(path, "job SQL input", MAX_MANIFEST_BYTES)
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok());
            if data
                .as_ref()
                .is_some_and(|d| d.as_object().is_some_and(|m| m.contains_key("jobs")))
            {
                read_manifest(path)
            } else {
                read_job_history(path)
            }
        }
        "jsonl" | "ndjson" | "csv" => read_job_history(path),
        _ => Err(JobSqlError::plain(format!(
            "job SQL input {}: give a job folder, a jobs.yaml manifest or a job-history export (.json, .jsonl, .csv)",
            file_name(path)
        ))),
    }
}

fn read_text(path: &Path, what: &str, limit: u64) -> R<String> {
    let meta = kumosql_core::fs_paths::metadata(path)
        .map_err(|e| JobSqlError::plain(format!("{what} cannot be read ({:?})", e.kind())))?;
    if meta.len() > limit {
        return Err(JobSqlError::plain(format!(
            "{what} is larger than {} MB",
            limit / 1_000_000
        )));
    }
    let bytes = kumosql_core::fs_paths::read(path)
        .map_err(|e| JobSqlError::plain(format!("{what} cannot be read ({:?})", e.kind())))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| JobSqlError::plain(format!("{what} is not UTF-8 text")))?;
    Ok(text.strip_prefix('\u{feff}').unwrap_or(&text).to_string())
}

fn text_of(value: Option<&Value>, what: &str, problems: &mut Problems, required: bool) -> String {
    let limit = 300;
    match value {
        None | Some(Value::Null) => {
            if required {
                problems.add(format!("{what} is missing"));
            }
            String::new()
        }
        Some(Value::String(s)) if s.is_empty() => {
            if required {
                problems.add(format!("{what} is missing"));
            }
            String::new()
        }
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.chars().count() > limit {
                problems.add(format!("{what} is longer than {limit} characters"));
                return String::new();
            }
            t.to_string()
        }
        Some(Value::Number(n)) if n.is_i64() || n.is_u64() => n.to_string(),
        Some(_) => {
            problems.add(format!("{what} must be text"));
            String::new()
        }
    }
}

fn number_of(value: Option<&Value>, what: &str, problems: &mut Problems) -> Option<u64> {
    match value {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) if n.as_u64().is_some_and(|v| v >= 1) => n.as_u64(),
        Some(_) => {
            problems.add(format!("{what} must be a whole number from 1"));
            None
        }
    }
}

fn closest<'a>(word: &str, allowed: &[&'a str]) -> Option<&'a str> {
    let ratio = |a: &str, b: &str| -> f64 {
        // the ratio difflib uses: 2 * matches / total, matches by longest common subsequence
        let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
        let mut dp = vec![vec![0usize; b.len() + 1]; a.len() + 1];
        for i in 0..a.len() {
            for j in 0..b.len() {
                dp[i + 1][j + 1] = if a[i] == b[j] {
                    dp[i][j] + 1
                } else {
                    dp[i][j + 1].max(dp[i + 1][j])
                };
            }
        }
        2.0 * dp[a.len()][b.len()] as f64 / (a.len() + b.len()).max(1) as f64
    };
    allowed
        .iter()
        .map(|c| (ratio(word, c), *c))
        .filter(|(r, _)| *r >= 0.6)
        .max_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(_, c)| c)
}

fn check_keys(
    entry: &serde_json::Map<String, Value>,
    allowed: &[&str],
    what: &str,
    problems: &mut Problems,
) {
    for key in entry.keys() {
        if !allowed.contains(&key.as_str()) {
            let shown: String = key.chars().take(40).collect();
            let hint = match closest(key, allowed) {
                Some(c) => format!("; did you mean {c}?"),
                None => format!("; allowed: {}", allowed.join(", ")),
            };
            problems.add_quoting(
                format!("{what} has an unknown key '{shown}'{hint}"),
                format!("{what} has an unknown key{hint}"),
            );
        }
    }
}

fn table_text(value: String, what: &str, problems: &mut Problems) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r"^`?[A-Za-z0-9_\-:$*]+(?:`?\.`?[A-Za-z0-9_\-$*]+){0,2}`?$")
            .expect("valid")
    });
    if !value.is_empty() && !re.is_match(&value) {
        let shown: String = value.chars().take(80).collect();
        let expected = "is not a table name (table, dataset.table or project.dataset.table)";
        problems.add_quoting(
            format!("{what} '{shown}' {expected}"),
            format!("{what} {expected}"),
        );
        return String::new();
    }
    value
}

/// The jobs a manifest names, each script read and checked: its steps must be found in its
/// statements.
pub fn read_manifest(path: impl AsRef<Path>) -> R<JobSet> {
    let path = path.as_ref();
    let where_ = format!("job manifest {}", file_name(path));
    let raw = read_text(path, &where_, MAX_MANIFEST_BYTES)?;
    let is_json = path
        .extension()
        .is_some_and(|e| e.to_string_lossy().eq_ignore_ascii_case("json"));
    let base = path
        .canonicalize()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| path.parent().map(Path::to_path_buf).unwrap_or_default());
    let parent = path
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let source_label = format!("{parent}/{}", file_name(path));
    parse_manifest_with(
        &raw,
        is_json,
        &where_,
        source_label,
        vec![path.to_path_buf()],
        |script_val, label, problems, files| {
            let relative = text_of(script_val, &format!("{label} script"), problems, true);
            if relative.is_empty() {
                return None;
            }
            let absolute = relative.starts_with(['/', '~', '\\'])
                || relative
                    .as_bytes()
                    .get(1)
                    .is_some_and(|c| *c == b':' && relative.as_bytes()[0].is_ascii_alphabetic());
            if absolute {
                problems.add(format!(
                    "{label} script must be relative to the manifest, not absolute"
                ));
                return None;
            }
            let script_path = base.join(&relative);
            if !script_path.is_file() {
                problems.add_quoting(
                    format!("{label} script {relative} is not a file"),
                    format!("{label} script is not a file beside the manifest"),
                );
                return None;
            }
            match read_text(
                &script_path,
                &format!("{label} script {relative}"),
                MAX_SCRIPT_BYTES,
            ) {
                Err(e) => {
                    problems.add_quoting(
                        e.0,
                        format!("{label} script cannot be read, is too large or is not UTF-8 text"),
                    );
                    None
                }
                Ok(t) => {
                    files.push(script_path);
                    if t.trim().is_empty() {
                        problems.add_quoting(
                            format!("{label} script {relative} is empty"),
                            format!("{label} script is empty"),
                        );
                        None
                    } else {
                        Some((Some(relative.replace('\\', "/")), t))
                    }
                }
            }
        },
    )
}

/// Parse a job manifest YAML or JSON string in memory without touching disk.
/// Each job's `script` field supplies its SQL script text inline.
pub fn parse_manifest_str(text: &str, source: &str) -> R<JobSet> {
    let where_ = if source.trim().is_empty() {
        "job manifest".to_string()
    } else {
        format!("job manifest {source}")
    };
    if text.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(JobSqlError::new(format!(
            "{where_} is larger than {} MB",
            MAX_MANIFEST_BYTES / 1_000_000
        )));
    }
    let raw = text.strip_prefix('\u{feff}').unwrap_or(text);
    let is_json =
        source.to_ascii_lowercase().ends_with(".json") || raw.trim_start().starts_with('{');
    parse_manifest_with(
        raw,
        is_json,
        &where_,
        source.to_string(),
        Vec::new(),
        |script_val, label, problems, _| match script_val {
            None | Some(Value::Null) => {
                problems.add(format!("{label} script is missing"));
                None
            }
            Some(Value::String(s)) if s.trim().is_empty() => {
                problems.add(format!("{label} script is empty"));
                None
            }
            Some(Value::String(s)) => {
                if s.len() as u64 > MAX_SCRIPT_BYTES {
                    problems.add(format!(
                        "{label} script is larger than {} MB",
                        MAX_SCRIPT_BYTES / 1_000_000
                    ));
                    None
                } else {
                    Some((None, s.strip_prefix('\u{feff}').unwrap_or(s).to_string()))
                }
            }
            Some(_) => {
                problems.add(format!("{label} script must be text"));
                None
            }
        },
    )
}

fn parse_manifest_with<F>(
    raw: &str,
    is_json: bool,
    where_: &str,
    source_label: String,
    initial_paths: Vec<PathBuf>,
    mut resolve_script: F,
) -> R<JobSet>
where
    F: FnMut(
        Option<&Value>,
        &str,
        &mut Problems,
        &mut Vec<PathBuf>,
    ) -> Option<(Option<String>, String)>,
{
    let unsupported = || {
        JobSqlError::plain(format!(
            "{where_} is not valid YAML or JSON: unsupported values"
        ))
    };
    let data: Value = if is_json {
        match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(json_err) => {
                let yaml: serde_yaml::Value = serde_yaml::from_str(raw).map_err(|_| {
                    JobSqlError(
                        format!(
                            "{where_} is not valid YAML or JSON: {}",
                            json_err.to_string().chars().take(120).collect::<String>()
                        ),
                        Some(format!(
                            "{where_} is not valid YAML or JSON (line {} column {})",
                            json_err.line(),
                            json_err.column()
                        )),
                    )
                })?;
                serde_json::to_value(yaml).map_err(|_| unsupported())?
            }
        }
    } else {
        let yaml: serde_yaml::Value = serde_yaml::from_str(raw).map_err(|e| {
            let place = e.location().map_or(String::new(), |at| {
                format!(" (line {} column {})", at.line(), at.column())
            });
            JobSqlError(
                format!(
                    "{where_} is not valid YAML or JSON: {}",
                    e.to_string()
                        .lines()
                        .next()
                        .unwrap_or("")
                        .chars()
                        .take(120)
                        .collect::<String>()
                ),
                Some(format!("{where_} is not valid YAML or JSON{place}")),
            )
        })?;
        serde_json::to_value(yaml).map_err(|_| unsupported())?
    };
    let Some(top) = data.as_object() else {
        return Err(JobSqlError::plain(format!(
            "{where_} must be a mapping with a `jobs` list"
        )));
    };
    let mut problems = Problems::default();
    check_keys(top, &TOP_KEYS, where_, &mut problems);
    let empty = serde_json::Map::new();
    let defaults = match top.get("defaults") {
        None | Some(Value::Null) => &empty,
        Some(Value::Object(m)) => m,
        Some(_) => {
            problems.add("defaults must be a mapping with project and dataset");
            &empty
        }
    };
    check_keys(defaults, &DEFAULT_KEYS, "defaults", &mut problems);
    let default_project = text_of(
        defaults.get("project"),
        "defaults.project",
        &mut problems,
        false,
    );
    let default_dataset = text_of(
        defaults.get("dataset"),
        "defaults.dataset",
        &mut problems,
        false,
    );
    let mut entries: Vec<&Value> = match top.get("jobs") {
        Some(Value::Array(items)) if !items.is_empty() => items.iter().collect(),
        _ => {
            problems.add("`jobs` must be a non-empty list");
            Vec::new()
        }
    };
    if entries.len() > MAX_JOBS {
        problems.add(format!("it lists more than {MAX_JOBS} jobs"));
        entries.truncate(MAX_JOBS);
    }
    let mut scripts = Vec::new();
    let mut files = initial_paths;
    let mut seen: HashSet<String> = HashSet::new();
    for (index, entry) in entries.iter().enumerate() {
        let place = format!("jobs[{}]", index + 1);
        let mut label = place.clone();
        problems.entry = (label.clone(), place.clone());
        let Some(entry) = entry.as_object() else {
            problems.add(format!("{label} must be a mapping"));
            continue;
        };
        check_keys(entry, &JOB_KEYS, &label, &mut problems);
        let job_id = text_of(
            entry.get("job_id"),
            &format!("{label} job_id"),
            &mut problems,
            true,
        );
        if !job_id.is_empty() {
            label = format!("job {job_id}");
            problems.entry = (label.clone(), place.clone());
            if !seen.insert(job_id.to_lowercase()) {
                problems.add(format!("{label} is listed twice"));
            }
        }
        let project = Some(text_of(
            entry.get("project"),
            &format!("{label} project"),
            &mut problems,
            false,
        ))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_project.clone());
        let dataset = Some(text_of(
            entry.get("dataset"),
            &format!("{label} dataset"),
            &mut problems,
            false,
        ))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_dataset.clone());
        let destination = text_of(
            entry.get("destination"),
            &format!("{label} destination"),
            &mut problems,
            false,
        );
        let destination = table_text(destination, &format!("{label} destination"), &mut problems);
        let steps = manifest_steps(entry.get("steps"), &label, &mut problems);
        let resolved_script =
            resolve_script(entry.get("script"), &label, &mut problems, &mut files);
        if let (false, Some((script_path, text))) = (job_id.is_empty(), resolved_script) {
            let script = JobScript {
                job_id: job_id.clone(),
                text,
                path: script_path,
                project,
                dataset,
                destination,
                steps,
                origin: "folder".into(),
                runs: 1,
                last_run: None,
                first_run: None,
                last_end_time: None,
                observed_writes: Vec::new(),
            };
            scripts.push((label, place, script));
        }
    }
    // steps are checked once every script is read: a CALL may use a procedure another job defines
    problems.entry = Default::default();
    let loaded = ProcedureSet::from_sql(scripts.iter().map(|(_, _, s)| s.text.as_str()));
    for (label, place, script) in &scripts {
        for problem in script_steps_with(script, &loaded).1 {
            // a problem of a step names tables
            let plain = match problem.strip_prefix("step ").and_then(|p| p.split_once(':')) {
                Some((number, _)) => format!(
                    "{place}: step {number} does not match one statement of the script that writes its destination"
                ),
                None => format!("{place}: {problem}"),
            };
            problems.add_quoting(format!("{label}: {problem}"), plain);
        }
    }
    let scripts: Vec<JobScript> = scripts.into_iter().map(|(_, _, s)| s).collect();
    problems.check(where_)?;
    Ok(JobSet {
        source: source_label,
        scripts,
        summary: BTreeMap::new(),
        paths: files,
        unread: Vec::new(),
    })
}

fn manifest_steps(
    value: Option<&Value>,
    label: &str,
    problems: &mut Problems,
) -> Option<Vec<ManifestStep>> {
    let value = value.filter(|v| !v.is_null())?;
    let Some(items) = value.as_array().filter(|a| !a.is_empty()) else {
        problems.add(format!(
            "{label} steps must be a non-empty list (or left out, to read them from the script)"
        ));
        return None;
    };
    let mut steps = Vec::new();
    let mut numbers: HashSet<u64> = HashSet::new();
    for (position, item) in items.iter().enumerate() {
        let what = format!("{label} steps[{}]", position + 1);
        let Some(item) = item.as_object() else {
            problems.add(format!(
                "{what} must be a mapping with step and destination"
            ));
            continue;
        };
        check_keys(item, &STEP_KEYS, &what, problems);
        let number = if item.contains_key("step") {
            number_of(item.get("step"), &format!("{what} step"), problems)
        } else {
            Some(position as u64 + 1)
        };
        let statement = number_of(
            item.get("statement"),
            &format!("{what} statement"),
            problems,
        );
        let destination = text_of(
            item.get("destination"),
            &format!("{what} destination"),
            problems,
            statement.is_none(),
        );
        let destination = table_text(destination, &format!("{what} destination"), problems);
        let Some(number) = number else {
            continue;
        };
        if !numbers.insert(number) {
            problems.add(format!("{label} step {number} is listed twice"));
        }
        steps.push(ManifestStep {
            step: number as u32,
            destination,
            statement: statement.map(|s| s as usize),
        });
    }
    Some(steps)
}

/// One executed job of a job-history export, with the fields this module reads.
///
/// Times are read from RFC 3339 / BigQuery timestamp text (`2026-11-01T06:00:00Z`,
/// `2026-11-01 06:00:00.123 UTC`, `2026-11-01 06:00:00+00`) or epoch numbers (seconds,
/// milliseconds as the jobs API gives them, or microseconds, told apart by size), and kept as RFC
/// 3339 in UTC with microseconds (see [`normalize_timestamp`]); a time that cannot be read is kept
/// as exported.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ObservedJob {
    pub job_id: String,
    pub creation_time: Option<String>,
    /// When the job started running (`start_time`, `statistics.startTime`).
    pub start_time: Option<String>,
    /// When the job finished (`end_time`, `statistics.endTime`).
    pub end_time: Option<String>,
    pub project: String,
    pub statement_type: String,
    pub destination_table: Option<String>,
    pub dry_run: bool,
    pub query: String,
    pub failed: bool,
    pub parent_job_id: String,
    /// For a child job of a script: the line of the script that ran it (`startLine` of the last
    /// of `statistics.scriptStatistics.stackFrames`, which is the frame of the script itself).
    pub script_line: Option<usize>,
}

/// The line of the script in a child job's stack trace; `None` when the last frame is one of a
/// procedure or there is no trace.
fn script_line(record: &serde_json::Map<String, Value>) -> Option<usize> {
    let held = |map: &serde_json::Map<String, Value>| {
        ["script_statistics", "scriptStatistics"]
            .iter()
            .find_map(|key| map.get(*key).filter(|v| !v.is_null()).cloned())
    };
    let statistics = held(record).or_else(|| held(record.get("statistics")?.as_object()?))?;
    let statistics = match statistics {
        Value::String(text) => serde_json::from_str(&text).ok()?,
        other => other,
    };
    let frames = statistics
        .get("stackFrames")
        .or_else(|| statistics.get("stack_frames"))?;
    let script = frames.as_array()?.last()?;
    let field = |names: [&str; 2]| names.iter().find_map(|n| script.get(*n));
    if field(["procedureId", "procedure_id"])
        .is_some_and(|id| !id.is_null() && id.as_str() != Some(""))
    {
        return None;
    }
    match field(["startLine", "start_line"])? {
        Value::Number(n) => n.as_u64().and_then(|n| usize::try_from(n).ok()),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
    .filter(|line| *line > 0)
}

fn flatten(record: &serde_json::Map<String, Value>) -> serde_json::Map<String, Value> {
    let mut out = record.clone();
    let get = |path: &[&str]| -> Option<Value> {
        let mut v = record.get(path[0])?;
        for p in &path[1..] {
            v = v.get(*p)?;
        }
        Some(v.clone())
    };
    let pairs: [(&str, &[&str]); 11] = [
        ("job_id", &["jobReference", "jobId"]),
        ("project_id", &["jobReference", "projectId"]),
        ("query", &["configuration", "query", "query"]),
        (
            "destination_table",
            &["configuration", "query", "destinationTable"],
        ),
        ("statement_type", &["statistics", "query", "statementType"]),
        ("creation_time", &["statistics", "creationTime"]),
        ("start_time", &["statistics", "startTime"]),
        ("end_time", &["statistics", "endTime"]),
        ("parent_job_id", &["statistics", "parentJobId"]),
        ("dry_run", &["configuration", "dryRun"]),
        ("error_result", &["status", "errorResult"]),
    ];
    for (key, path) in pairs {
        if out.get(key).is_none_or(|v| v.is_null() || v == "") {
            if let Some(v) = get(path) {
                out.insert(key.to_string(), v);
            }
        }
    }
    out
}

fn destination_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if s.trim_start().starts_with('{') => serde_json::from_str::<Value>(s)
            .ok()
            .and_then(|v| destination_text(&v)),
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Object(m) => {
            let part = |a: &str, b: &str| {
                m.get(a)
                    .or_else(|| m.get(b))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            };
            let parts: Vec<String> = [
                part("projectId", "project_id"),
                part("datasetId", "dataset_id"),
                part("tableId", "table_id"),
            ]
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect();
            (!parts.is_empty()).then(|| parts.join("."))
        }
        _ => None,
    }
}

/// A job-history time as RFC 3339 in UTC with microseconds (`2026-11-01T06:00:00.000000Z`), so
/// times from different export forms compare as text.
///
/// Reads RFC 3339, BigQuery's `YYYY-MM-DD HH:MM:SS[.ffffff] UTC` and `... +00` / `+00:00` forms, a
/// date and time with no zone (taken as UTC), and epoch numbers or numeric text: seconds below
/// 1e11, milliseconds (the jobs API's `statistics.endTime`) below 1e14, microseconds below 1e17,
/// nanoseconds above. Other text is kept as written (trimmed). `None` for a null or empty value.
pub fn normalize_timestamp(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::Number(n) => n.as_f64().and_then(from_epoch),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() || t.eq_ignore_ascii_case("null") {
                return None;
            }
            let numeric = t.starts_with(|c: char| c.is_ascii_digit())
                && t.chars()
                    .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+'));
            if numeric {
                if let Some(found) = t.parse::<f64>().ok().and_then(from_epoch) {
                    return Some(found);
                }
            }
            Some(parse_time_text(t).unwrap_or_else(|| t.to_string()))
        }
        other => Some(other.to_string()),
    }
}

fn utc_text(time: chrono::DateTime<chrono::Utc>) -> String {
    time.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

fn from_epoch(n: f64) -> Option<String> {
    if !n.is_finite() || n < 0.0 {
        return None;
    }
    let micros = if n < 1e11 {
        n * 1e6
    } else if n < 1e14 {
        n * 1e3
    } else if n < 1e17 {
        n
    } else {
        n / 1e3
    };
    chrono::DateTime::<chrono::Utc>::from_timestamp_micros(micros.round() as i64).map(utc_text)
}

fn parse_time_text(text: &str) -> Option<String> {
    if let Ok(found) = chrono::DateTime::parse_from_rfc3339(text) {
        return Some(utc_text(found.with_timezone(&chrono::Utc)));
    }
    let mut rest = text.trim();
    for suffix in [" UTC", "UTC", "Z", "z"] {
        if let Some(stripped) = rest.strip_suffix(suffix) {
            rest = stripped.trim_end();
            break;
        }
    }
    let rest = rest.replacen('T', " ", 1);
    // an offset after the time of day: +HH, +HHMM or +HH:MM
    let (naive, offset) = match rest.rfind(['+', '-']).filter(|at| *at > 10) {
        Some(at) => {
            let digits: String = rest[at + 1..].chars().filter(|c| *c != ':').collect();
            let digits = digits.trim();
            if !digits.chars().all(|c| c.is_ascii_digit()) || !matches!(digits.len(), 2 | 4) {
                return None;
            }
            let hours: i64 = digits[..2].parse().ok()?;
            let minutes: i64 = digits.get(2..).unwrap_or("0").parse().unwrap_or(0);
            let sign = if rest.as_bytes()[at] == b'-' { -1 } else { 1 };
            (rest[..at].trim_end(), sign * (hours * 3600 + minutes * 60))
        }
        None => (rest.as_str(), 0),
    };
    let parsed = chrono::NaiveDateTime::parse_from_str(naive, "%Y-%m-%d %H:%M:%S%.f")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(naive, "%Y-%m-%d %H:%M"))
        .ok()?;
    Some(utc_text(
        (parsed - chrono::TimeDelta::seconds(offset)).and_utc(),
    ))
}

impl ObservedJob {
    /// When the run happened, for ordering: its start time, else its creation time.
    pub fn run_time(&self) -> Option<&str> {
        self.start_time.as_deref().or(self.creation_time.as_deref())
    }

    /// Build from a job-history export row or an API job resource (flattened first).
    pub fn from_record(record: &serde_json::Map<String, Value>) -> Self {
        let script_line = script_line(record);
        let record = flatten(record);
        let pick = |names: &[&str]| -> Option<Value> {
            names.iter().find_map(|n| {
                record
                    .get(*n)
                    .filter(|v| !v.is_null() && v.as_str() != Some(""))
                    .cloned()
            })
        };
        let text = |names: &[&str]| -> String {
            match pick(names) {
                Some(Value::String(s)) => s,
                Some(other) => other.to_string(),
                None => String::new(),
            }
        };
        let truthy = |names: &[&str]| -> bool {
            match pick(names) {
                Some(Value::Bool(b)) => b,
                Some(Value::String(s)) => {
                    matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes")
                }
                Some(Value::Number(n)) => n.as_i64().is_some_and(|v| v != 0),
                _ => false,
            }
        };
        let failed = match pick(&["error_result", "errorResult"]) {
            None => false,
            Some(Value::String(s)) => !matches!(s.trim(), "" | "null" | "{}"),
            Some(Value::Object(m)) => !m.is_empty(),
            Some(_) => true,
        };
        let time = |names: &[&str]| pick(names).and_then(|v| normalize_timestamp(&v));
        ObservedJob {
            job_id: text(&["job_id", "jobId"]),
            creation_time: time(&["creation_time", "creationTime"]),
            start_time: time(&["start_time", "startTime"]),
            end_time: time(&["end_time", "endTime"]),
            project: text(&["project_id", "project"]),
            statement_type: text(&["statement_type"]).to_ascii_uppercase(),
            destination_table: pick(&["destination_table"]).and_then(|v| destination_text(&v)),
            dry_run: truthy(&["dry_run", "dryRun"]),
            query: text(&["query"]),
            failed,
            parent_job_id: text(&["parent_job_id"]),
            script_line,
        }
    }
}

/// The rows of an exported job history: a JSON array, JSON lines, or CSV file.
pub fn load_jobs(path: &Path) -> R<Vec<ObservedJob>> {
    let where_ = format!("job history {}", file_name(path));
    let (text, csv) = read_export_text(path, &where_)?;
    load_jobs_str(&text, &where_, csv)
}

fn load_jobs_str(text: &str, where_: &str, csv: bool) -> R<Vec<ObservedJob>> {
    let records = read_records(text, where_, "a job-history export", csv)?;
    Ok(records.iter().map(ObservedJob::from_record).collect())
}

/// The text of an exported file, and whether its name says it is CSV.
fn read_export_text(path: &Path, where_: &str) -> R<(String, bool)> {
    let raw = kumosql_core::fs_paths::read(path)
        .map_err(|e| JobSqlError::new(format!("{where_} cannot be read ({:?})", e.kind())))?;
    let text = String::from_utf8(raw)
        .map_err(|_| JobSqlError::new(format!("{where_} cannot be read (UnicodeDecodeError)")))?;
    let csv = path
        .extension()
        .is_some_and(|e| e.to_string_lossy().eq_ignore_ascii_case("csv"));
    Ok((text, csv))
}

/// The rows of a local warehouse export (a JSON array, JSON lines or CSV file) as objects; CSV
/// values are strings. `what` names the expected kind of file in the error.
pub fn read_export(path: &Path, what: &str) -> R<Vec<serde_json::Map<String, Value>>> {
    let where_ = file_name(path);
    let (text, csv) = read_export_text(path, &where_)?;
    read_records(&text, &where_, what, csv)
}

/// The rows of a JSON array, JSON lines or CSV text as objects (CSV values are strings). `what`
/// names the expected kind of file in the error, which carries no row content.
pub(crate) fn read_records(
    text: &str,
    where_: &str,
    what: &str,
    csv: bool,
) -> R<Vec<serde_json::Map<String, Value>>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let bad = |e: String| {
        JobSqlError::new(format!(
            "{where_} is not {what} (JSON, JSON lines or CSV): {}",
            e.lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(120)
                .collect::<String>()
        ))
    };
    let mut records: Vec<serde_json::Map<String, Value>> = Vec::new();
    if csv {
        let mut reader = csv::ReaderBuilder::new()
            .flexible(true)
            .from_reader(text.as_bytes());
        let headers = reader.headers().map_err(|e| bad(e.to_string()))?.clone();
        for row in reader.records() {
            let row = row.map_err(|e| bad(e.to_string()))?;
            let mut map = serde_json::Map::new();
            for (h, v) in headers.iter().zip(row.iter()) {
                map.insert(h.to_string(), Value::String(v.to_string()));
            }
            records.push(map);
        }
    } else {
        let stripped = text.trim();
        let values: Vec<Value> = if stripped.starts_with('[') {
            serde_json::from_str::<Vec<Value>>(stripped).map_err(|e| bad(e.to_string()))?
        } else if stripped.starts_with('{') {
            match serde_json::from_str::<Value>(stripped) {
                Ok(Value::Object(map)) => unwrap_json_object_rows(map, &bad)?,
                Ok(_) => return Err(bad("a row is not an object".into())),
                Err(_) => text
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .map(|l| serde_json::from_str::<Value>(l).map_err(|e| bad(e.to_string())))
                    .collect::<R<Vec<_>>>()?,
            }
        } else {
            text.lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| serde_json::from_str::<Value>(l).map_err(|e| bad(e.to_string())))
                .collect::<R<Vec<_>>>()?
        };
        for v in values {
            match v {
                Value::Object(m) => records.push(m),
                _ => return Err(bad("a row is not an object".into())),
            }
        }
    }
    Ok(records)
}

const WRAPPER_ARRAY_KEYS: &[&str] = &["rows", "jobs", "records", "items", "data"];
const RECORD_HINT_KEYS: &[&str] = &[
    "job_id",
    "jobId",
    "query",
    "destination_table",
    "referenced_tables",
    "table",
    "table_name",
];

fn has_wrapper_array(map: &serde_json::Map<String, Value>) -> bool {
    !looks_like_single_record(map)
        && WRAPPER_ARRAY_KEYS
            .iter()
            .any(|k| matches!(map.get(*k), Some(Value::Array(_))))
}

fn looks_like_single_record(map: &serde_json::Map<String, Value>) -> bool {
    RECORD_HINT_KEYS.iter().any(|k| map.contains_key(*k))
}

fn unwrap_json_object_rows(
    mut map: serde_json::Map<String, Value>,
    bad: &dyn Fn(String) -> JobSqlError,
) -> R<Vec<Value>> {
    if !looks_like_single_record(&map) {
        for key in WRAPPER_ARRAY_KEYS {
            if matches!(map.get(*key), Some(Value::Array(_))) {
                if let Some(Value::Array(items)) = map.remove(*key) {
                    return Ok(items);
                }
            }
        }
        return Err(bad(
            "expected a JSON array, JSON lines, or an object with a \"rows\"/\"jobs\" array".into(),
        ));
    }
    Ok(vec![Value::Object(map)])
}

fn is_temporary_destination(name: &str) -> bool {
    let normalized = name.replace(':', ".");
    let parts: Vec<&str> = normalized
        .split('.')
        .map(|p| p.trim_matches('`'))
        .filter(|p| !p.is_empty())
        .collect();
    parts.len() >= 2 && parts[parts.len() - 2].starts_with('_')
}

/// Job-history rows as jobs: scripts grouped, repeated runs folded into one writer.
///
/// The export (a JSON array, JSON lines or CSV file) is read as a stream, one record at a time,
/// and never held whole. Each run of a plain job folds on arrival into the writer for its
/// destination and normalized SQL ([`fingerprint`]): the writer keeps the latest run (by start
/// time, then end time, then job id, so a tie is decided the same way every time), its id and
/// text, the number of runs and the first run's time. Memory therefore grows with the number of
/// distinct (destination, SQL) pairs, not with the number of jobs.
///
/// The file is read twice: the first pass only notes which job ids are the parents of script
/// jobs, so the second pass can tell a script's own row and its child jobs (which are held, with
/// their query text shared, until the script is read from them) from a plain job. A script is the
/// one case whose rows are kept until the end of the file; its repeated runs are folded then.
pub fn read_job_history(path: impl AsRef<Path>) -> R<JobSet> {
    let path = path.as_ref();
    let where_ = format!("job history {}", file_name(path));
    let csv = path
        .extension()
        .is_some_and(|e| e.to_string_lossy().eq_ignore_ascii_case("csv"));
    ingest_history(
        &HistorySource::Path(path),
        &where_,
        csv,
        file_name(path),
        vec![path.to_path_buf()],
    )
}

/// Parse a job-history export (JSON array, JSON lines, or CSV) from text without touching disk.
pub fn parse_job_history_str(text: &str, source: &str) -> R<JobSet> {
    let where_ = if source.trim().is_empty() {
        "job history".to_string()
    } else {
        format!("job history {source}")
    };
    let lower_src = source.to_ascii_lowercase();
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text).trim();
    let is_csv = if lower_src.ends_with(".csv") {
        true
    } else if lower_src.ends_with(".json")
        || lower_src.ends_with(".jsonl")
        || lower_src.ends_with(".ndjson")
    {
        false
    } else {
        !(trimmed.starts_with('[') || trimmed.starts_with('{'))
    };
    ingest_history(
        &HistorySource::Text(text),
        &where_,
        is_csv,
        source.to_string(),
        Vec::new(),
    )
}

/// Where a job-history export is read from: a file or text already in memory.
enum HistorySource<'a> {
    Path(&'a Path),
    Text(&'a str),
}

impl HistorySource<'_> {
    fn open(&self, where_: &str) -> R<Box<dyn BufRead + '_>> {
        match self {
            HistorySource::Path(path) => {
                let file = kumosql_core::fs_paths::open_file(path).map_err(|e| {
                    JobSqlError::new(format!("{where_} cannot be read ({:?})", e.kind()))
                })?;
                Ok(Box::new(BufReader::with_capacity(1 << 20, file)))
            }
            HistorySource::Text(text) => Ok(Box::new(text.as_bytes())),
        }
    }
}

/// Hands each row of a JSON array to a callback as the array is read, so the array is never
/// held whole.
struct RowStream<'a> {
    each: &'a mut dyn FnMut(serde_json::Map<String, Value>) -> R<()>,
    failure: &'a mut Option<JobSqlError>,
    bad: &'a dyn Fn(String) -> JobSqlError,
}

impl<'de> serde::de::Visitor<'de> for RowStream<'_> {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("an array of job rows")
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while let Some(value) = seq.next_element::<Value>()? {
            let outcome = match value {
                Value::Object(row) => (self.each)(row),
                _ => Err((self.bad)("a row is not an object".into())),
            };
            if let Err(e) = outcome {
                *self.failure = Some(e);
                return Err(serde::de::Error::custom("row rejected"));
            }
        }
        Ok(())
    }
}

/// Call `each` with every row of a JSON array, JSON lines or CSV export, in order, reading the
/// input once and holding one row at a time. `what` names the expected kind of file in an error,
/// which carries no row content.
fn stream_records(
    reader: &mut dyn BufRead,
    where_: &str,
    csv: bool,
    each: &mut dyn FnMut(serde_json::Map<String, Value>) -> R<()>,
) -> R<()> {
    let bad = |e: String| {
        JobSqlError::new(format!(
            "{where_} is not a job-history export (JSON, JSON lines or CSV): {}",
            e.lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(120)
                .collect::<String>()
        ))
    };
    let unicode = || JobSqlError::new(format!("{where_} cannot be read (UnicodeDecodeError)"));
    let io = |e: std::io::Error| {
        if e.kind() == std::io::ErrorKind::InvalidData {
            unicode()
        } else {
            JobSqlError::new(format!("{where_} cannot be read ({:?})", e.kind()))
        }
    };
    if reader
        .fill_buf()
        .map_err(io)?
        .starts_with(&[0xEF, 0xBB, 0xBF])
    {
        reader.consume(3);
    }
    if csv {
        let mut rows = csv::ReaderBuilder::new()
            .flexible(true)
            .from_reader(&mut *reader);
        let csv_error = |e: csv::Error| {
            if matches!(e.kind(), csv::ErrorKind::Utf8 { .. }) {
                unicode()
            } else {
                bad(e.to_string())
            }
        };
        let headers = rows.headers().map_err(csv_error)?.clone();
        for row in rows.records() {
            let row = row.map_err(csv_error)?;
            let mut map = serde_json::Map::new();
            for (h, v) in headers.iter().zip(row.iter()) {
                map.insert(h.to_string(), Value::String(v.to_string()));
            }
            each(map)?;
        }
        return Ok(());
    }
    // the first byte that is not white space tells an array from JSON lines
    loop {
        let buf = reader.fill_buf().map_err(io)?;
        if buf.is_empty() {
            return Ok(());
        }
        let skip = buf.iter().take_while(|b| b.is_ascii_whitespace()).count();
        let length = buf.len();
        reader.consume(skip);
        if skip < length {
            break;
        }
    }
    let first = reader.fill_buf().map_err(io)?.first().copied();
    if first == Some(b'[') {
        let mut failure: Option<JobSqlError> = None;
        let mut de = serde_json::Deserializer::from_reader(&mut *reader);
        let outcome = serde::Deserializer::deserialize_seq(
            &mut de,
            RowStream {
                each,
                failure: &mut failure,
                bad: &bad,
            },
        );
        return match outcome {
            Ok(()) => de.end().map_err(|e| bad(e.to_string())),
            Err(e) => Err(failure.take().unwrap_or_else(|| bad(e.to_string()))),
        };
    }
    let mut line = String::new();
    let mut first_record = true;
    loop {
        line.clear();
        if reader.read_line(&mut line).map_err(io)? == 0 {
            return Ok(());
        }
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(&line) {
            Ok(Value::Object(row)) => {
                if first_record && has_wrapper_array(&row) {
                    for item in unwrap_json_object_rows(row, &bad)? {
                        match item {
                            Value::Object(m) => each(m)?,
                            _ => return Err(bad("a row is not an object".into())),
                        }
                    }
                    // wrapper object must be the sole non-empty content
                    let mut rest = String::new();
                    loop {
                        rest.clear();
                        if reader.read_line(&mut rest).map_err(io)? == 0 {
                            return Ok(());
                        }
                        if !rest.trim().is_empty() {
                            return Err(bad("expected a single wrapper object".into()));
                        }
                    }
                }
                first_record = false;
                each(row)?;
            }
            Ok(_) => return Err(bad("a row is not an object".into())),
            Err(e) if first_record && e.is_eof() && line.trim_start().starts_with('{') => {
                // Pretty-printed JSON object spanning multiple lines.
                let chained =
                    std::io::Read::chain(std::io::Cursor::new(line.as_bytes()), &mut *reader);
                let mut de = serde_json::Deserializer::from_reader(chained);
                let value = <Value as serde::Deserialize>::deserialize(&mut de)
                    .map_err(|err| bad(err.to_string()))?;
                match value {
                    Value::Object(map) => {
                        for item in unwrap_json_object_rows(map, &bad)? {
                            match item {
                                Value::Object(m) => each(m)?,
                                _ => return Err(bad("a row is not an object".into())),
                            }
                        }
                    }
                    _ => return Err(bad("a row is not an object".into())),
                }
                de.end().map_err(|err| bad(err.to_string()))?;
                return Ok(());
            }
            Err(e) => return Err(bad(e.to_string())),
        }
    }
}

/// Read an export in two streaming passes and fold it into a [`JobSet`].
fn ingest_history(
    source: &HistorySource,
    where_: &str,
    csv: bool,
    name: String,
    paths: Vec<PathBuf>,
) -> R<JobSet> {
    // pass 1: the ids of the parents of script jobs
    let mut parents: HashSet<String> = HashSet::new();
    stream_records(&mut *source.open(where_)?, where_, csv, &mut |record| {
        let job = ObservedJob::from_record(&record);
        if !job.dry_run && !job.failed && !job.parent_job_id.is_empty() {
            parents.insert(job.parent_job_id);
        }
        Ok(())
    })?;
    // pass 2: fold
    let mut ingest = Ingest::new(parents);
    stream_records(&mut *source.open(where_)?, where_, csv, &mut |record| {
        ingest.add(ObservedJob::from_record(&record));
        Ok(())
    })?;
    Ok(ingest.finish(name, paths))
}

/// A job row of a script family (a script's own row or one of its child jobs), kept until the
/// end of the export, with its query text shared between rows that have the same text.
struct Held {
    /// The job with an empty `query`.
    job: ObservedJob,
    query: std::sync::Arc<str>,
}

/// The query text of a run as a hash-keyed cache of its [`fingerprint`], so a text that repeats
/// is read once.
#[derive(Default)]
struct FingerprintCache {
    seen: HashMap<[u8; 16], String>,
}

impl FingerprintCache {
    /// The cache holds at most this many texts (it is emptied when it is full).
    const LIMIT: usize = 100_000;

    fn of(&mut self, text: &str) -> String {
        let digest = Sha256::digest(text.as_bytes());
        let mut key = [0u8; 16];
        key.copy_from_slice(&digest[..16]);
        if let Some(found) = self.seen.get(&key) {
            return found.clone();
        }
        let found = fingerprint(text);
        if self.seen.len() >= Self::LIMIT {
            self.seen.clear();
        }
        self.seen.insert(key, found.clone());
        found
    }
}

/// The runs of one writer folded together as they arrive: the latest run's id and text, the run
/// count, the first run's time and every table any run wrote.
struct FoldAcc {
    latest: Run,
    runs: usize,
    first: Option<String>,
    writes: BTreeSet<String>,
}

impl FoldAcc {
    fn new(run: Run) -> Self {
        FoldAcc {
            runs: 1,
            first: run.when.clone(),
            writes: run.writes.clone(),
            latest: run,
        }
    }

    /// Whether `run` is at least as late as the latest run so far: by start (or creation) time,
    /// then end time, then job id.
    fn is_latest(&self, run: &Run) -> bool {
        (run.when.as_ref(), run.end.as_ref(), &run.id)
            >= (
                self.latest.when.as_ref(),
                self.latest.end.as_ref(),
                &self.latest.id,
            )
    }

    fn add(&mut self, run: Run) {
        self.runs += 1;
        if let Some(when) = &run.when {
            if self.first.as_ref().is_none_or(|first| when < first) {
                self.first = Some(when.clone());
            }
        }
        self.writes.extend(run.writes.iter().cloned());
        if self.is_latest(&run) {
            self.latest = run;
        }
    }

    /// The writer as a script. `unnumbered` is the number of runs read before the first row with
    /// no job id, which `row<N>` ids count on from.
    fn finish(self, unnumbered: usize) -> JobScript {
        let run = self.latest;
        let job_id = match run.ordinal {
            Some(ordinal) => format!("row{}", unnumbered + ordinal + 1),
            None => run.id,
        };
        JobScript {
            job_id,
            text: run.text,
            path: None,
            project: run.project,
            dataset: String::new(),
            destination: run.destination,
            steps: None,
            origin: "history".into(),
            runs: self.runs,
            last_run: run.when,
            first_run: self.first,
            last_end_time: run.end,
            observed_writes: self.writes.into_iter().collect(),
        }
    }
}

/// A job-history export being folded: counts, writers by (SQL, destination) and the rows of
/// script families held until the end.
struct Ingest {
    summary: BTreeMap<String, usize>,
    /// Ids of the parents of script jobs.
    parents: HashSet<String>,
    held: Vec<Held>,
    texts: HashSet<std::sync::Arc<str>>,
    fingerprints: FingerprintCache,
    /// Writers by the fingerprint of their SQL and their destination (lower case).
    groups: BTreeMap<(String, String), FoldAcc>,
    /// Jobs with no text, by the tables they wrote (lower case).
    unread: BTreeMap<Vec<String>, FoldAcc>,
    /// Plain-job runs read so far (those of a job with no id are numbered by their place).
    pushed: usize,
    /// Runs and unread jobs read from script families.
    family_pushed: usize,
}

impl Ingest {
    fn new(parents: HashSet<String>) -> Self {
        Ingest {
            summary: [
                "rows",
                "dry_runs",
                "failed",
                "no_query_text",
                "scripts",
                "runs_folded",
                "scripts_from_child_jobs",
            ]
            .into_iter()
            .map(|k| (k.to_string(), 0))
            .collect(),
            parents,
            held: Vec::new(),
            texts: HashSet::new(),
            fingerprints: FingerprintCache::default(),
            groups: BTreeMap::new(),
            unread: BTreeMap::new(),
            pushed: 0,
            family_pushed: 0,
        }
    }

    fn count(&mut self, key: &str) {
        *self.summary.get_mut(key).expect("key") += 1;
    }

    fn intern(&mut self, text: &str) -> std::sync::Arc<str> {
        if let Some(found) = self.texts.get(text) {
            return std::sync::Arc::clone(found);
        }
        let shared: std::sync::Arc<str> = std::sync::Arc::from(text);
        self.texts.insert(std::sync::Arc::clone(&shared));
        shared
    }

    fn add(&mut self, job: ObservedJob) {
        self.count("rows");
        if job.dry_run {
            self.count("dry_runs");
            return;
        }
        if job.failed {
            self.count("failed"); // a failed run wrote nothing
            return;
        }
        if !job.parent_job_id.is_empty() || self.parents.contains(&job.job_id) {
            let query = self.intern(&job.query);
            self.held.push(Held {
                job: ObservedJob {
                    query: String::new(),
                    ..job
                },
                query,
            });
            return;
        }
        let writes: BTreeSet<String> = observed_write(&job).into_iter().collect();
        let unreadable = job.query.trim().is_empty();
        let (id, ordinal) = if job.job_id.is_empty() {
            (String::new(), Some(self.pushed))
        } else {
            (job.job_id.clone(), None)
        };
        let destination = if unreadable {
            String::new()
        } else {
            job.destination_table
                .as_ref()
                .filter(|d| !is_temporary_destination(d))
                .map(|d| dotted_destination(d))
                .unwrap_or_default()
        };
        let is_script = !unreadable && job.statement_type == "SCRIPT";
        let when = job.run_time().map(str::to_string);
        let run = Run {
            id,
            ordinal,
            text: job.query,
            project: job.project,
            destination,
            when,
            end: job.end_time,
            writes,
        };
        if unreadable {
            self.count("no_query_text");
            if !run.writes.is_empty() {
                self.pushed += 1;
                self.add_unread(run);
            }
            return;
        }
        if is_script {
            self.count("scripts");
        }
        self.pushed += 1;
        self.add_run(run);
    }

    fn add_run(&mut self, run: Run) {
        let key = (
            self.fingerprints.of(&run.text),
            run.destination.to_lowercase(),
        );
        match self.groups.get_mut(&key) {
            Some(group) => group.add(run),
            None => {
                self.groups.insert(key, FoldAcc::new(run));
            }
        }
    }

    fn add_unread(&mut self, run: Run) {
        let key: Vec<String> = run.writes.iter().map(|w| w.to_lowercase()).collect();
        match self.unread.get_mut(&key) {
            Some(group) => group.add(run),
            None => {
                self.unread.insert(key, FoldAcc::new(run));
            }
        }
    }

    /// Read each script from its own row or its child jobs and fold it. Each script's rows are
    /// given back before the next is read, so only one script's text is whole at a time.
    fn fold_families(&mut self) {
        let held = std::mem::take(&mut self.held);
        let mut children: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for (i, h) in held.iter().enumerate() {
            if !h.job.parent_job_id.is_empty() {
                children
                    .entry(h.job.parent_job_id.as_str())
                    .or_default()
                    .push(i);
            }
        }
        let parents: HashMap<&str, usize> = held
            .iter()
            .enumerate()
            .filter(|(_, h)| children.contains_key(h.job.job_id.as_str()))
            .map(|(i, h)| (h.job.job_id.as_str(), i))
            .collect();
        for (parent_id, kids) in &children {
            let parent_at = parents.get(parent_id).copied();
            if parent_at.is_some_and(|p| !held[p].job.parent_job_id.is_empty()) {
                continue; // a child job with children of its own: read as part of its parent
            }
            // the rows of this script: the parent, its children and theirs, in file order
            let mut tree: BTreeSet<usize> = BTreeSet::new();
            tree.extend(parent_at);
            let mut pending: Vec<usize> = kids.clone();
            while let Some(at) = pending.pop() {
                if tree.insert(at) {
                    if let Some(inner) = children.get(held[at].job.job_id.as_str()) {
                        pending.extend(inner.iter().copied());
                    }
                }
            }
            let owned: Vec<(usize, ObservedJob)> = tree
                .iter()
                .map(|&at| {
                    let h = &held[at];
                    (
                        at,
                        ObservedJob {
                            query: h.query.to_string(),
                            ..h.job.clone()
                        },
                    )
                })
                .collect();
            let mut nested: BTreeMap<String, Vec<&ObservedJob>> = BTreeMap::new();
            for (_, job) in &owned {
                if !job.parent_job_id.is_empty() {
                    nested
                        .entry(job.parent_job_id.clone())
                        .or_default()
                        .push(job);
                }
            }
            let parent =
                parent_at.and_then(|p| owned.iter().find(|(at, _)| *at == p).map(|(_, j)| j));
            let kids_here: Vec<&ObservedJob> = nested.get(*parent_id).cloned().unwrap_or_default();
            let mut from_children = 0usize;
            let run = family_run(parent_id, &kids_here, parent, &nested, &mut from_children);
            *self
                .summary
                .get_mut("scripts_from_child_jobs")
                .expect("key") += from_children;
            if run.text.trim().is_empty() {
                self.count("no_query_text");
                if !run.writes.is_empty() {
                    self.family_pushed += 1;
                    self.add_unread(run);
                }
                continue;
            }
            self.count("scripts");
            self.family_pushed += 1;
            self.add_run(run);
        }
    }

    fn finish(mut self, source: String, paths: Vec<PathBuf>) -> JobSet {
        self.fold_families();
        let family = self.family_pushed;
        let folded: usize = self.groups.values().map(|g| g.runs - 1).sum();
        self.summary.insert("runs_folded".into(), folded);
        let mut scripts: Vec<JobScript> = std::mem::take(&mut self.groups)
            .into_values()
            .map(|g| g.finish(family))
            .collect();
        scripts.sort_by(|a, b| a.job_id.cmp(&b.job_id));
        // jobs with no text fold by the tables they wrote: one writer that could not be read
        let mut unread: Vec<JobScript> = std::mem::take(&mut self.unread)
            .into_values()
            .map(|g| g.finish(family))
            .collect();
        unread.sort_by(|a, b| a.job_id.cmp(&b.job_id));
        JobSet {
            source,
            scripts,
            summary: self.summary,
            paths,
            unread,
        }
    }
}

/// The script one parent id names, read from its own text or the statements its child jobs ran.
/// `scripts_from_children` is raised when the child jobs' statements stand in for the parent's
/// own text.
fn family_run(
    parent_id: &str,
    kids: &[&ObservedJob],
    parent: Option<&ObservedJob>,
    children: &BTreeMap<String, Vec<&ObservedJob>>,
    scripts_from_children: &mut usize,
) -> Run {
    let ran = statements_run(kids, children);
    let from_children = || {
        let readable: Vec<&ObservedJob> = ran
            .iter()
            .copied()
            .filter(|j| !j.query.trim().is_empty())
            .collect();
        // a CALL child adds nothing once the statements it ran are here
        let work: Vec<&ObservedJob> = readable
            .iter()
            .copied()
            .filter(|j| !hides_work(&j.query))
            .collect();
        let chosen = if work.is_empty() { readable } else { work };
        chosen
            .iter()
            .map(|j| j.query.trim().trim_end_matches(';').to_string())
            .collect::<Vec<_>>()
            .join(";\n")
    };
    let text = match parent {
        Some(p) if !p.query.trim().is_empty() => {
            let children_text = if hides_work(&p.query) {
                from_children()
            } else {
                String::new()
            };
            if children_text.trim().is_empty() {
                p.query.clone()
            } else {
                *scripts_from_children += 1;
                children_text
            }
        }
        _ => from_children(),
    };
    let writes: BTreeSet<String> = ran.iter().filter_map(|j| observed_write(j)).collect();
    let when = parent
        .and_then(|p| p.run_time().map(str::to_string))
        .or_else(|| {
            kids.iter()
                .filter_map(|j| j.run_time())
                .min()
                .map(str::to_string)
        });
    let end = parent
        .and_then(|p| p.end_time.clone())
        .or_else(|| kids.iter().filter_map(|j| j.end_time.clone()).max());
    let project = parent
        .map(|p| p.project.clone())
        .filter(|p| !p.is_empty())
        .or_else(|| {
            kids.iter()
                .map(|j| j.project.clone())
                .find(|p| !p.is_empty())
        })
        .unwrap_or_default();
    Run {
        id: parent_id.to_string(),
        ordinal: None,
        text,
        project,
        destination: String::new(),
        when,
        end,
        writes,
    }
}

/// The reference form of [`read_job_history`]: every row held in memory, grouped and folded at
/// the end. Kept for tests, which check the streaming form against it.
#[cfg(test)]
fn job_history_from_jobs(jobs: Vec<ObservedJob>, source: String, paths: Vec<PathBuf>) -> JobSet {
    let mut summary: BTreeMap<String, usize> = [
        "rows",
        "dry_runs",
        "failed",
        "no_query_text",
        "scripts",
        "runs_folded",
        "scripts_from_child_jobs",
    ]
    .into_iter()
    .map(|k| (k.to_string(), 0))
    .collect();
    summary.insert("rows".into(), jobs.len());
    let mut usable: Vec<&ObservedJob> = Vec::new();
    for job in &jobs {
        if job.dry_run {
            *summary.get_mut("dry_runs").expect("key") += 1;
        } else if job.failed {
            *summary.get_mut("failed").expect("key") += 1; // a failed run wrote nothing
        } else {
            usable.push(job);
        }
    }
    let mut children: BTreeMap<String, Vec<&ObservedJob>> = BTreeMap::new();
    for job in &usable {
        if !job.parent_job_id.is_empty() {
            children
                .entry(job.parent_job_id.clone())
                .or_default()
                .push(job);
        }
    }
    let mut runs: Vec<Run> = Vec::new();
    let mut unread: Vec<Run> = Vec::new();
    let parents: HashMap<&str, &ObservedJob> = usable
        .iter()
        .filter(|j| children.contains_key(&j.job_id))
        .map(|j| (j.job_id.as_str(), *j))
        .collect();
    for (parent_id, kids) in &children {
        let parent = parents.get(parent_id.as_str()).copied();
        if parent.is_some_and(|p| !p.parent_job_id.is_empty()) {
            continue; // a child job with children of its own: read as part of its parent
        }
        let mut from_children = 0usize;
        let run = family_run(parent_id, kids, parent, &children, &mut from_children);
        *summary.get_mut("scripts_from_child_jobs").expect("key") += from_children;
        if run.text.trim().is_empty() {
            *summary.get_mut("no_query_text").expect("key") += 1;
            if !run.writes.is_empty() {
                unread.push(run);
            }
            continue;
        }
        *summary.get_mut("scripts").expect("key") += 1;
        runs.push(run);
    }
    for job in &usable {
        if !job.parent_job_id.is_empty() || children.contains_key(&job.job_id) {
            continue;
        }
        let writes: BTreeSet<String> = observed_write(job).into_iter().collect();
        let id = if job.job_id.is_empty() {
            format!("row{}", runs.len() + unread.len() + 1)
        } else {
            job.job_id.clone()
        };
        let mut run = Run {
            id,
            ordinal: None,
            text: job.query.clone(),
            project: job.project.clone(),
            destination: String::new(),
            when: job.run_time().map(str::to_string),
            end: job.end_time.clone(),
            writes,
        };
        if job.query.trim().is_empty() {
            *summary.get_mut("no_query_text").expect("key") += 1;
            if !run.writes.is_empty() {
                unread.push(run);
            }
            continue;
        }
        run.destination = job
            .destination_table
            .as_ref()
            .filter(|d| !is_temporary_destination(d))
            .map(|d| dotted_destination(d))
            .unwrap_or_default();
        if job.statement_type == "SCRIPT" {
            *summary.get_mut("scripts").expect("key") += 1;
        }
        runs.push(run);
    }
    let mut groups: BTreeMap<(String, String), Vec<usize>> = BTreeMap::new();
    for (i, run) in runs.iter().enumerate() {
        groups
            .entry((fingerprint(&run.text), run.destination.to_lowercase()))
            .or_default()
            .push(i);
    }
    let mut scripts: Vec<JobScript> = groups
        .values()
        .map(|members| {
            *summary.get_mut("runs_folded").expect("key") += members.len() - 1;
            fold_runs(&runs, members)
        })
        .collect();
    scripts.sort_by(|a, b| a.job_id.cmp(&b.job_id));
    let mut unread_groups: BTreeMap<Vec<String>, Vec<usize>> = BTreeMap::new();
    for (i, run) in unread.iter().enumerate() {
        unread_groups
            .entry(run.writes.iter().map(|w| w.to_lowercase()).collect())
            .or_default()
            .push(i);
    }
    let mut unread_scripts: Vec<JobScript> = unread_groups
        .values()
        .map(|members| fold_runs(&unread, members))
        .collect();
    unread_scripts.sort_by(|a, b| a.job_id.cmp(&b.job_id));
    JobSet {
        source,
        scripts,
        summary,
        paths,
        unread: unread_scripts,
    }
}

/// One run of a job history (a script parent or a job of its own) before runs are folded.
struct Run {
    id: String,
    /// For a run of a job with no id: the number of runs read before it (its id is `row<N>`,
    /// numbered once the whole export is read).
    ordinal: Option<usize>,
    text: String,
    project: String,
    /// Where a scheduled query's result is written.
    destination: String,
    /// The run's start (or creation) time.
    when: Option<String>,
    end: Option<String>,
    /// The tables its write statements wrote, per the job history.
    writes: BTreeSet<String>,
}

/// Statement types whose destination table is a table the statement writes.
const WRITE_TYPES: [&str; 9] = [
    "",
    "SELECT",
    "INSERT",
    "UPDATE",
    "DELETE",
    "MERGE",
    "CREATE_TABLE_AS_SELECT",
    "CREATE_VIEW",
    "CREATE_MATERIALIZED_VIEW",
];

fn dotted_destination(name: &str) -> String {
    let identity = kumosql_core::normalize_table_reference(name, None, None);
    [identity.project, identity.dataset, Some(identity.name)]
        .into_iter()
        .flatten()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(".")
}

/// The table a job wrote, per its statement type and destination (temporary tables left out).
fn observed_write(job: &ObservedJob) -> Option<String> {
    if !WRITE_TYPES.contains(&job.statement_type.as_str()) {
        return None;
    }
    job.destination_table
        .as_ref()
        .filter(|d| !is_temporary_destination(d))
        .map(|d| dotted_destination(d))
        .filter(|d| !d.is_empty())
}

/// Runs of one job folded into one script (the reference form kept for tests): the latest run's id and text, the run count, the
/// first and last run times, the latest run's end time and every table any run wrote.
#[cfg(test)]
fn fold_runs(runs: &[Run], members: &[usize]) -> JobScript {
    let latest = members
        .iter()
        .copied()
        .max_by(|a, b| {
            let key = |r: &Run| (r.when.clone(), r.end.clone(), r.id.clone());
            key(&runs[*a]).cmp(&key(&runs[*b]))
        })
        .expect("a group has members");
    let run = &runs[latest];
    let mut writes: BTreeSet<String> = BTreeSet::new();
    for member in members {
        writes.extend(runs[*member].writes.iter().cloned());
    }
    JobScript {
        job_id: run.id.clone(),
        text: run.text.clone(),
        path: None,
        project: run.project.clone(),
        dataset: String::new(),
        destination: run.destination.clone(),
        steps: None,
        origin: "history".into(),
        runs: members.len(),
        last_run: run.when.clone(),
        first_run: members.iter().filter_map(|m| runs[*m].when.clone()).min(),
        last_end_time: run.end.clone(),
        observed_writes: writes.into_iter().collect(),
    }
}

/// The jobs that ran the statements under one parent, in run order: a child job with child jobs
/// of its own (a `CALL` inside a procedure, an `EXECUTE IMMEDIATE`) is replaced by them.
fn statements_run<'j>(
    kids: &[&'j ObservedJob],
    children: &BTreeMap<String, Vec<&'j ObservedJob>>,
) -> Vec<&'j ObservedJob> {
    fn walk<'j>(
        kids: &[&'j ObservedJob],
        children: &BTreeMap<String, Vec<&'j ObservedJob>>,
        seen: &mut HashSet<String>,
        out: &mut Vec<&'j ObservedJob>,
    ) {
        let mut ordered = kids.to_vec();
        ordered.sort_by(|a, b| {
            (a.creation_time.clone().unwrap_or_default(), &a.job_id)
                .cmp(&(b.creation_time.clone().unwrap_or_default(), &b.job_id))
        });
        for job in ordered {
            match children.get(&job.job_id) {
                Some(inner) if seen.insert(job.job_id.clone()) => walk(inner, children, seen, out),
                _ => out.push(job),
            }
        }
    }
    let mut out = Vec::new();
    walk(kids, children, &mut HashSet::new(), &mut out);
    out
}

/// The text runs statements that are not in it: a `CALL` of a procedure it does not define, or
/// `EXECUTE IMMEDIATE` of SQL built at run time.
fn hides_work(text: &str) -> bool {
    analyse_script(text).statements.iter().any(|s| {
        matches!(s.kind.as_str(), "call" | "execute_immediate")
            && s.disposition == Disposition::Unknown
    })
}

/// The query text with literal values, layout and letter case set aside.
pub fn fingerprint(text: &str) -> String {
    let tokens: Vec<String> = lex(text)
        .into_iter()
        .map(|t| match t.kind {
            TokKind::String | TokKind::Number => "?".to_string(),
            _ => t.text.to_uppercase(),
        })
        .collect();
    hex::encode(Sha256::digest(tokens.join(" ").as_bytes()))[..20].to_string()
}

/// The dataset part of the keys of one job's script-local tables: [`SCRIPT_DATASET_PREFIX`]
/// then the job id. A character of the job id other than an ASCII letter, digit or `_` becomes
/// `_`; when any did, the first 8 hex digits of the job id's SHA-256 are added (`_` first), so
/// two job ids never share a dataset.
pub fn script_dataset(job_id: &str) -> String {
    let cleaned: String = job_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned == job_id && !job_id.is_empty() {
        format!("{SCRIPT_DATASET_PREFIX}{cleaned}")
    } else {
        let hash = hex::encode(Sha256::digest(job_id.as_bytes()));
        format!("{SCRIPT_DATASET_PREFIX}{cleaned}_{}", &hash[..8])
    }
}

/// The model key of a temporary table a job script builds: `<project>.<script dataset>.<table>`,
/// the dataset from [`script_dataset`] (`p._script_daily.staged`). Without a project the key has
/// two parts. `table` is the temporary table's name in lower case, as [`with_jobs`] spells it:
///
/// * `staged`: the table as the script leaves it (its last `CREATE` and every fill after it);
/// * `staged__7`: an earlier state a statement reads before the script fills it again, `7` being
///   the number of the last statement that built that state;
/// * `call5__staged`: a temporary table the body of the procedure called at statement 5 builds
///   (nested calls add one `call<n>__` each).
///
/// The key never matches a bare table name: a reference must name the script dataset to reach it.
pub fn script_table_key(project: &str, job_id: &str, table: &str) -> String {
    script_key_parts(project, job_id, table).join(".")
}

fn script_key_parts(project: &str, job_id: &str, table: &str) -> Vec<String> {
    let mut parts = Vec::new();
    if !project.is_empty() {
        parts.push(project.to_string());
    }
    parts.push(script_dataset(job_id));
    parts.push(table.to_string());
    parts
}

// ------------------------------------------------------------------ the statements of a script

#[derive(Debug, Clone, Default)]
struct Leaf {
    number: usize,
    start: usize,
    end: usize,
    text: String,
    conditional: bool,
    in_procedure: bool,
    kind: String,
    /// Real tables it writes values into, as spelled (parts).
    writes: Vec<Vec<String>>,
    /// Real tables it changes without writing values.
    touches: Vec<Vec<String>>,
    temp_writes: BTreeSet<String>,
    temp_reads: BTreeSet<String>,
    query: bool,
    /// A `CALL` read as the procedure body it stands for.
    call: Option<Box<CallBody>>,
    /// Why a `CALL` was not inlined.
    call_gap: Option<String>,
    /// The one statement an `EXECUTE IMMEDIATE` runs, when its text is known before the script
    /// runs (see [`kumosql_sql::scripts::DynamicSql`]) and it binds nothing.
    dynamic: Option<String>,
}

/// The steps of an inlined procedure body, and what in it was not inlined.
#[derive(Debug, Clone, Default)]
struct CallBody {
    procedure: String,
    steps: Vec<JobStep>,
    gaps: Vec<String>,
    /// The body's `DELETE` and `MERGE` statements (see [`scope_statements`]).
    scopes: Vec<ScopeStatement>,
}

/// What a script is read with: the procedures its `CALL`s may stand for, the procedures being
/// inlined now (outermost first) and the temporary tables of the script that calls this one.
#[derive(Debug, Clone, Default)]
struct Scope {
    procedures: ProcedureSet,
    stack: Vec<String>,
    outer_temps: BTreeSet<String>,
    /// Put before the names of the temporary tables this script builds (`call5__` in the body of
    /// the procedure called at statement 5), so they do not meet the caller's.
    prefix: String,
    /// Tables whose columns are known outside the scripts.
    known: KnownColumns,
}

#[derive(Debug, Clone, Default)]
struct Block {
    start: usize,
    end: usize,
    parent: Option<usize>,
    leaves: BTreeSet<usize>,
    conditions: Vec<(usize, usize)>,
    temp_reads: BTreeSet<String>,
    defines: bool,
}

#[derive(Debug, Clone, Default)]
struct Script {
    leaves: Vec<Leaf>,
    blocks: Vec<Block>,
    /// Temporary tables: the script's own and those of the script that calls it.
    temps: BTreeSet<String>,
    /// The temporary tables the script itself creates.
    own_temps: BTreeSet<String>,
    /// Spans of the procedure definitions in the script.
    procedures: Vec<(usize, usize)>,
}

fn is_temp_table(table: &TableName, temps: &BTreeSet<String>) -> bool {
    if table.project.is_some() {
        return false;
    }
    match &table.dataset {
        Some(d) => d.eq_ignore_ascii_case("_session"),
        None => temps.contains(&table.name.to_lowercase()),
    }
}

fn parts_of(table: &TableName) -> Vec<String> {
    [
        table.project.clone(),
        table.dataset.clone(),
        Some(table.name.clone()),
    ]
    .into_iter()
    .flatten()
    .filter(|p| !p.is_empty())
    .collect()
}

fn procedure_spans(nodes: &[ScriptNode], out: &mut Vec<(usize, usize)>) {
    for node in nodes {
        if node.kind == NodeKind::Procedure {
            out.push((node.start, node.end));
            continue;
        }
        for branch in &node.branches {
            procedure_spans(branch, out);
        }
    }
}

/// `leaf`, a `CALL`, read as the steps of the procedure body it stands for.
fn inline_call(leaf: &mut Leaf, script: &JobScript, scope: &Scope, temps: &BTreeSet<String>) {
    let inlined = match scope
        .procedures
        .inline_call(&leaf.text, &script.project, &script.dataset)
    {
        Ok(inlined) => inlined,
        Err(CallNotInlined::NotACall) => return,
        Err(reason) => {
            leaf.call_gap = Some(reason.to_string());
            return;
        }
    };
    let key = inlined.procedure.to_lowercase();
    if scope.stack.contains(&key) || scope.stack.len() >= MAX_PROCEDURE_DEPTH {
        leaf.call_gap = Some(
            CallNotInlined::TooDeep {
                procedure: inlined.procedure,
            }
            .to_string(),
        );
        return;
    }
    let mut stack = scope.stack.clone();
    stack.push(key);
    let inner = Scope {
        procedures: scope.procedures.clone(),
        stack,
        outer_temps: temps.clone(),
        prefix: format!("{}call{}__", scope.prefix, leaf.number),
        known: scope.known.clone(),
    };
    let mut body = JobScript::new(script.job_id.clone(), inlined.script);
    body.project = script.project.clone();
    body.dataset = script.dataset.clone();
    let Read {
        parsed,
        steps,
        gaps,
        scopes,
        ..
    } = read_steps(&body, &inner);
    let mut writes: Vec<Vec<String>> = Vec::new();
    for step in &steps {
        if !writes.iter().any(|w| same_table(w, &step.destination)) {
            writes.push(step.destination.clone());
        }
    }
    let own: BTreeSet<String> = parsed
        .temps
        .iter()
        .filter(|t| !temps.contains(*t))
        .cloned()
        .collect();
    for inner_leaf in &parsed.leaves {
        leaf.temp_reads.extend(
            inner_leaf
                .temp_reads
                .iter()
                .filter(|t| temps.contains(*t) && !own.contains(*t))
                .cloned(),
        );
        leaf.temp_writes.extend(
            inner_leaf
                .temp_writes
                .iter()
                .filter(|t| temps.contains(*t))
                .cloned(),
        );
    }
    leaf.writes = writes;
    leaf.call = Some(Box::new(CallBody {
        procedure: inlined.procedure,
        steps,
        gaps,
        scopes,
    }));
}

fn leaves(script: &JobScript, scope: &Scope) -> Script {
    let text = script.text.as_str();
    let mut found: Vec<Leaf> = Vec::new();
    let mut blocks: Vec<Block> = Vec::new();
    let mut condition_texts: HashMap<usize, Vec<String>> = HashMap::new();

    #[allow(clippy::too_many_arguments)]
    fn walk(
        text: &str,
        nodes: &[ScriptNode],
        conditional: bool,
        in_procedure: bool,
        inside: &[usize],
        found: &mut Vec<Leaf>,
        blocks: &mut Vec<Block>,
        condition_texts: &mut HashMap<usize, Vec<String>>,
    ) {
        for node in nodes {
            if node.kind == NodeKind::Stmt {
                found.push(Leaf {
                    number: found.len() + 1,
                    start: node.start,
                    end: node.end,
                    text: node.header.clone(),
                    conditional,
                    in_procedure,
                    ..Leaf::default()
                });
                for index in inside {
                    blocks[*index].leaves.insert(found.len());
                }
                continue;
            }
            let mut here: Vec<usize> = inside.to_vec();
            if node.kind == NodeKind::Procedure {
                for index in inside {
                    blocks[*index].defines = true;
                }
            } else if !in_procedure {
                let mut block = Block {
                    start: node.start,
                    end: node.end,
                    parent: inside.last().copied(),
                    ..Block::default()
                };
                let mut written: Vec<String> = node.conditions.clone();
                if !node.query.is_empty() {
                    written.push(node.query.clone());
                }
                let mut search = node.start;
                for condition in &written {
                    if condition.is_empty() || search > node.end.min(text.len()) {
                        continue;
                    }
                    let window = &text[search..node.end.min(text.len())];
                    if let Some(offset) = window.find(condition.as_str()) {
                        let at = search + offset;
                        block.conditions.push((at, at + condition.len()));
                        search = at + condition.len();
                    }
                }
                blocks.push(block);
                condition_texts.insert(blocks.len() - 1, written);
                here.push(blocks.len() - 1);
            }
            for (index, branch) in node.branches.iter().enumerate() {
                let gated = conditional
                    || matches!(
                        node.kind,
                        NodeKind::If
                            | NodeKind::While
                            | NodeKind::For
                            | NodeKind::Repeat
                            | NodeKind::Case
                            | NodeKind::Loop
                    )
                    || (matches!(node.kind, NodeKind::Begin | NodeKind::Procedure) && index > 0);
                walk(
                    text,
                    branch,
                    gated,
                    in_procedure || node.kind == NodeKind::Procedure,
                    &here,
                    found,
                    blocks,
                    condition_texts,
                );
            }
        }
    }
    let tree = script_tree(text);
    walk(
        text,
        &tree,
        false,
        false,
        &[],
        &mut found,
        &mut blocks,
        &mut condition_texts,
    );
    let mut procedures = Vec::new();
    procedure_spans(&tree, &mut procedures);
    let whole = analyse_script(text);
    let mut temps: BTreeSet<String> = whole.temp_names.iter().map(|n| n.to_lowercase()).collect();
    let own_temps = temps.clone();
    temps.extend(scope.outer_temps.iter().cloned());
    for (index, written) in &condition_texts {
        let mut names = BTreeSet::new();
        for condition in written {
            let (reads, _) = token_reads(&format!("SELECT {condition}"));
            names.extend(
                reads
                    .iter()
                    .filter(|t| is_temp_table(t, &temps))
                    .map(|t| t.name.to_lowercase()),
            );
        }
        blocks[*index].temp_reads = names;
    }
    for leaf in &mut found {
        if leaf.in_procedure {
            leaf.kind = "procedure".into();
            continue;
        }
        // an EXECUTE IMMEDIATE whose text is known is read as the statement it runs
        leaf.dynamic = whole
            .dynamic_sql
            .iter()
            .find(|d| d.start < leaf.end && leaf.start < d.end)
            .filter(|d| !d.binds && split_script(&d.sql).len() == 1)
            .map(|d| d.sql.clone());
        let alone = analyse_script(leaf.dynamic.as_deref().unwrap_or(&leaf.text));
        let first = alone.statements.first();
        leaf.kind = first
            .map(|s| s.kind.clone())
            .unwrap_or_else(|| "other".into());
        let mut temp_writes: BTreeSet<String> =
            alone.temp_names.iter().map(|n| n.to_lowercase()).collect();
        let mut writes: Vec<Vec<String>> = Vec::new();
        let mut touches: Vec<Vec<String>> = Vec::new();
        for write in &alone.writes {
            if is_temp_table(&write.table, &temps) {
                temp_writes.insert(write.table.name.to_lowercase());
                continue;
            }
            let parts = parts_of(&write.table);
            let values = VALUE_WRITES.contains(&leaf.kind.as_str())
                && !first.is_some_and(|f| f.complete)
                && !(leaf.kind == "create_table"
                    && first.is_some_and(|f| f.reason == "no source query"));
            let list = if values { &mut writes } else { &mut touches };
            if !list.contains(&parts) {
                list.push(parts);
            }
        }
        leaf.writes = writes;
        leaf.touches = touches;
        leaf.temp_writes = temp_writes;
        let mut reads = alone.all_reads();
        reads.extend(alone.side_reads.values().cloned());
        leaf.temp_reads = reads
            .iter()
            .filter(|t| is_temp_table(t, &temps))
            .map(|t| t.name.to_lowercase())
            .collect();
        // a dynamic SELECT's result is not where a scheduled query's destination is written
        leaf.query = leaf.kind == "select"
            && leaf.dynamic.is_none()
            && leaf.writes.is_empty()
            && leaf.touches.is_empty();
        if leaf.kind == "call" {
            inline_call(leaf, script, scope, &temps);
        }
    }
    Script {
        leaves: found,
        blocks,
        temps,
        own_temps,
        procedures,
    }
}

/// Whether two spellings name the same table: the shorter is the end of the longer (case aside).
fn same_table(left: &[String], right: &[String]) -> bool {
    let fold = |p: &[String]| p.iter().map(|s| s.to_lowercase()).collect::<Vec<_>>();
    let (a, b) = (fold(left), fold(right));
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    !short.is_empty() && long[long.len() - short.len()..] == short[..]
}

fn qualified(parts: &[String], project: &str, dataset: &str) -> Vec<String> {
    let mut parts: Vec<String> = parts
        .iter()
        .map(|p| p.trim_matches('`').to_string())
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() == 1 && parts[0].contains('.') {
        parts = parts[0].split('.').map(str::to_string).collect();
    }
    if parts.len() == 2 && parts[0].contains(':') {
        let (p, d) = parts[0].split_once(':').expect("checked");
        parts = vec![p.to_string(), d.to_string(), parts[1].clone()];
    }
    if parts.len() == 1 && !dataset.is_empty() {
        parts.insert(0, dataset.to_string());
    }
    if parts.len() == 2 && !project.is_empty() {
        parts.insert(0, project.to_string());
    }
    parts
}

fn split_name(name: &str) -> Vec<String> {
    name.replace('`', "")
        .split('.')
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect()
}

/// The steps of one job, each with its own SQL; and problems (a step that names no statement, a
/// script with none).
///
/// A `CALL` of a procedure the script defines is read as the procedure's body: each table the
/// body writes is a step whose statement is the `CALL` (see [`crate::procedures`]).
pub fn script_steps(script: &JobScript) -> (Vec<JobStep>, Vec<String>) {
    script_steps_with(script, &ProcedureSet::new())
}

/// [`script_steps`] with stored procedures defined outside the script as well (procedures that
/// live in BigQuery, supplied as their `CREATE PROCEDURE` text). A definition in the script
/// itself wins over one of the same name in `procedures`.
pub fn script_steps_with(
    script: &JobScript,
    procedures: &ProcedureSet,
) -> (Vec<JobStep>, Vec<String>) {
    let read = read_steps(script, &top_scope(script, procedures));
    (read.steps, read.problems)
}

/// The `CALL`s of a script that were not inlined, each with its statement number and why.
pub fn script_call_gaps(script: &JobScript, procedures: &ProcedureSet) -> Vec<String> {
    read_steps(script, &top_scope(script, procedures)).gaps
}

fn top_scope(script: &JobScript, procedures: &ProcedureSet) -> Scope {
    let own = ProcedureSet::from_sql([script.text.as_str()]);
    Scope {
        procedures: own.with_fallback(procedures),
        ..Scope::default()
    }
}

/// A script read: its statements, its steps, its problems and its `CALL`s that were not inlined.
struct Read {
    parsed: Script,
    steps: Vec<JobStep>,
    problems: Vec<String>,
    gaps: Vec<String>,
    /// Its `DELETE` and `MERGE` statements, read for row scope.
    scopes: Vec<ScopeStatement>,
}

/// The steps of a script: one per table it writes (the statements that fill one table in a row,
/// after the `CREATE` that defines it, are one step when they can be read as one query), then one
/// per state of a temporary table those steps read (see [`script_table_key`]).
fn read_steps(script: &JobScript, scope: &Scope) -> Read {
    let parsed = leaves(script, scope);
    let all = &parsed.leaves;
    let top: Vec<&Leaf> = all.iter().filter(|l| !l.in_procedure).collect();
    let mut problems: Vec<String> = Vec::new();
    let mut gaps: Vec<String> = Vec::new();
    for leaf in &top {
        if let Some(gap) = &leaf.call_gap {
            gaps.push(format!("statement {}: {gap}", leaf.number));
        }
        if let Some(call) = &leaf.call {
            for gap in &call.gaps {
                gaps.push(format!(
                    "statement {}, in {}: {gap}",
                    leaf.number, call.procedure
                ));
            }
        }
    }
    // (step number, statement number, destination as written, step of an inlined CALL)
    let mut chosen: Vec<(u32, usize, Vec<String>, Option<usize>)> = Vec::new();
    let final_query = top
        .iter()
        .rev()
        .find(|l| !l.conditional)
        .filter(|l| l.query)
        .map(|l| l.number);
    let folds = fold_groups(script, &parsed);
    match &script.steps {
        None => {
            let mut body_temps: Vec<(usize, Vec<String>, usize)> = Vec::new();
            let mut number = 0u32;
            for leaf in &top {
                if let Some(call) = &leaf.call {
                    for (index, step) in call.steps.iter().enumerate() {
                        if step.lifecycle == TableLifecycle::Temporary {
                            // numbered after the tables the script writes, like its own
                            // temporary tables
                            body_temps.push((leaf.number, step.destination.clone(), index));
                            continue;
                        }
                        number += 1;
                        chosen.push((number, leaf.number, step.destination.clone(), Some(index)));
                    }
                    continue;
                }
                for written in &leaf.writes {
                    let table = qualified(written, &script.project, &script.dataset);
                    if folds.away.contains(&(leaf.number, table_key(&table))) {
                        continue; // read as part of the step at the last statement that fills it
                    }
                    number += 1;
                    chosen.push((number, leaf.number, written.clone(), None));
                }
            }
            if let (false, Some(last)) = (script.destination.is_empty(), final_query) {
                chosen.push((number + 1, last, split_name(&script.destination), None));
            }
            for (statement, destination, index) in body_temps {
                let next = chosen.iter().map(|c| c.0).max().unwrap_or(0) + 1;
                chosen.push((next, statement, destination, Some(index)));
            }
            if chosen.is_empty() {
                problems.push(if final_query.is_some() {
                    "the script writes no table; give `destination` (where its final SELECT writes) or list its `steps`".into()
                } else {
                    "the script writes no table, so it has no step to load".into()
                });
            }
        }
        Some(items) => {
            for item in items {
                let destination = if item.destination.is_empty() {
                    Vec::new()
                } else {
                    split_name(&item.destination)
                };
                let wanted = if destination.is_empty() {
                    Vec::new()
                } else {
                    qualified(&destination, &script.project, &script.dataset)
                };
                if let Some(statement) = item.statement {
                    if statement > all.len() {
                        problems.push(format!(
                            "step {}: statement {statement} does not exist (the script has {})",
                            item.step,
                            all.len()
                        ));
                        continue;
                    }
                    let leaf = &all[statement - 1];
                    if leaf.in_procedure {
                        problems.push(format!(
                            "step {}: statement {statement} is inside a procedure definition",
                            item.step
                        ));
                        continue;
                    }
                    if !leaf.writes.is_empty() {
                        let found = leaf.writes.iter().find(|w| {
                            wanted.is_empty()
                                || same_table(
                                    &qualified(w, &script.project, &script.dataset),
                                    &wanted,
                                )
                        });
                        match found {
                            None => problems.push(format!(
                                "step {}: statement {statement} writes {}, not {}",
                                item.step,
                                leaf.writes[0].join("."),
                                item.destination
                            )),
                            Some(w) => chosen.push((
                                item.step,
                                leaf.number,
                                if destination.is_empty() {
                                    w.clone()
                                } else {
                                    destination.clone()
                                },
                                None,
                            )),
                        }
                    } else if leaf.query && !destination.is_empty() {
                        chosen.push((item.step, leaf.number, destination, None));
                    } else if leaf.query {
                        problems.push(format!(
                            "step {}: statement {statement} is a SELECT; give the destination it writes",
                            item.step
                        ));
                    } else {
                        problems.push(format!(
                            "step {}: statement {statement} writes no table",
                            item.step
                        ));
                    }
                    continue;
                }
                let matches: Vec<usize> = top
                    .iter()
                    .flat_map(|l| {
                        l.writes
                            .iter()
                            .filter(|w| {
                                same_table(&qualified(w, &script.project, &script.dataset), &wanted)
                            })
                            .map(move |_| l.number)
                    })
                    .collect();
                if matches.len() == 1 {
                    chosen.push((item.step, matches[0], destination, None));
                } else if matches.len() > 1 {
                    let numbers = matches
                        .iter()
                        .take(6)
                        .map(|n| n.to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    problems.push(format!(
                        "step {}: {} statements write {} (statements {numbers}); give `statement`",
                        item.step,
                        matches.len(),
                        item.destination
                    ));
                } else if let Some(last) =
                    final_query.filter(|n| !chosen.iter().any(|(_, s, _, _)| s == n))
                {
                    chosen.push((item.step, last, destination, None));
                } else {
                    problems.push(format!(
                        "step {}: no statement of the script writes {}",
                        item.step, item.destination
                    ));
                }
            }
        }
    }
    let states = temp_states(script, &parsed, scope);
    let mut used: BTreeSet<(String, usize)> = BTreeSet::new();
    let mut steps = Vec::new();
    for (number, statement, destination, inlined) in chosen {
        let parts = qualified(&destination, &script.project, &script.dataset);
        if parts.is_empty() || parts.len() > 3 {
            problems.push(format!(
                "step {number}: {} is not a table name",
                destination.join(".")
            ));
            continue;
        }
        let leaf = &all[statement - 1];
        // a CALL stands for the step of its body that writes the destination
        let body = leaf.call.as_ref().and_then(|call| {
            inlined
                .or_else(|| {
                    call.steps
                        .iter()
                        .position(|s| same_table(&s.destination, &parts))
                })
                .and_then(|index| call.steps.get(index))
        });
        let fold = if body.is_none() && script.steps.is_none() {
            folds.groups.get(&(leaf.number, table_key(&parts)))
        } else {
            None
        };
        let own: Vec<usize> = match (body, fold) {
            (Some(_), _) => vec![leaf.number],
            (None, Some(group)) => group.statements.clone(),
            (None, None) => defining_create(script, &parsed, &parts, leaf.number)
                .into_iter()
                .chain([leaf.number])
                .collect(),
        };
        let build = Build {
            own: own.clone(),
            last: leaf,
            body: body.map(|inner| inner.sql.as_str()),
            temp: None,
            folded: fold.map(|group| (group.table.as_slice(), group.alias.as_str())),
        };
        let (sql, reads, mut inlined) = step_sql(script, &parsed, &states, &build);
        used.extend(reads);
        if let Some(inner) = body {
            inlined.extend(inner.inlined_temps.iter().cloned());
        }
        let inlined_temps: Vec<String> = inlined.into_iter().collect();
        let kind = match body {
            Some(inner) => inner.kind.as_str(),
            None if leaf.kind == "create_view" => "view",
            None => "sql",
        };
        let dropped = dropped_after(script, &parsed, &parts, leaf.number);
        let (statements, lifecycle) = match body {
            Some(inner) if inner.lifecycle.is_persistent() && dropped => {
                (vec![leaf.number], TableLifecycle::Dropped)
            }
            Some(inner) => (vec![leaf.number], inner.lifecycle),
            None if dropped => (own, TableLifecycle::Dropped),
            None => (own, TableLifecycle::Persistent),
        };
        // a folded table is written as its first statement (usually its CREATE) writes it
        let statement_kind = match (body, fold) {
            (Some(inner), _) => inner.statement_kind.clone(),
            (None, Some(group)) => all[group.statements[0] - 1].kind.clone(),
            (None, None) => leaf.kind.clone(),
        };
        // an UPDATE is read as the MERGE it equals, so its columns have lineage
        let sql = match (body, statement_kind.as_str()) {
            (None, "update") => update_as_merge(&sql).unwrap_or(sql),
            _ => sql,
        };
        steps.push(JobStep {
            job_id: script.job_id.clone(),
            step: number,
            statement: leaf.number,
            destination: parts,
            sql,
            kind: kind.into(),
            statement_kind,
            path: script.path.clone(),
            origin: script.origin.clone(),
            runs: script.runs,
            statements,
            lifecycle,
            inlined_temps,
        });
    }
    // every state of a temporary table those steps read, each a step of its own
    let mut reached: BTreeSet<(usize, String)> = BTreeSet::new();
    let mut pending: Vec<(String, usize)> = used.into_iter().collect();
    while let Some(state) = pending.pop() {
        let Some(found) = states.get(&state).filter(|s| s.own_model) else {
            continue;
        };
        if reached.insert((state.1, state.0.clone())) {
            pending.extend(found.reads.iter().cloned());
        }
    }
    let first = steps.iter().map(|s| s.step).max().unwrap_or(0) + 1;
    let scoped = reached.clone();
    for (number, (last, name)) in (first..).zip(reached) {
        let state = &states[&(name, last)];
        steps.push(JobStep {
            job_id: script.job_id.clone(),
            step: number,
            statement: last,
            destination: state.key.clone(),
            sql: state.sql.clone(),
            kind: "sql".into(),
            statement_kind: state
                .fills
                .first()
                .and_then(|n| all.get(n - 1))
                .map_or_else(|| "create_table".into(), |l| l.kind.clone()),
            path: script.path.clone(),
            origin: script.origin.clone(),
            runs: script.runs,
            statements: state.fills.clone(),
            lifecycle: TableLifecycle::Temporary,
            inlined_temps: state.inlined.iter().cloned().collect(),
        });
    }
    let scopes = scope_statements(script, &parsed, &states, &scoped);
    Read {
        parsed,
        steps,
        problems,
        gaps,
        scopes,
    }
}

fn table_key(parts: &[String]) -> String {
    parts.join(".").to_lowercase()
}

/// The statements of the script outside procedure definitions.
fn top_leaves(parsed: &Script) -> impl Iterator<Item = &Leaf> {
    parsed.leaves.iter().filter(|l| !l.in_procedure)
}

/// Whether one of `list` is `table` (both completed with the job's project and dataset).
fn names_table(script: &JobScript, list: &[Vec<String>], table: &[String]) -> bool {
    list.iter()
        .any(|w| same_table(&qualified(w, &script.project, &script.dataset), table))
}

/// The statement before `before` that defines `table` with a column list and no query
/// (`CREATE TABLE t (a INT64, ...)`), when nothing between replaces or empties the table: it gives
/// the columns an `INSERT` without a column list fills by position.
fn defining_create(
    script: &JobScript,
    parsed: &Script,
    table: &[String],
    before: usize,
) -> Option<usize> {
    let mut found = None;
    for leaf in top_leaves(parsed).filter(|l| l.number < before && l.call.is_none()) {
        let touched = names_table(script, &leaf.touches, table);
        if leaf.kind == "create_table" && touched {
            found = Some(leaf.number);
        } else if (leaf.kind == "create_table" && names_table(script, &leaf.writes, table))
            || (matches!(leaf.kind.as_str(), "drop" | "truncate") && touched)
        {
            found = None;
        }
    }
    found
}

/// Whether a statement after `after` drops `table` (unconditionally) and nothing fills it again.
fn dropped_after(script: &JobScript, parsed: &Script, table: &[String], after: usize) -> bool {
    let mut dropped = false;
    for leaf in top_leaves(parsed).filter(|l| l.number > after) {
        if leaf.kind == "drop" && !leaf.conditional && names_table(script, &leaf.touches, table) {
            dropped = true;
        } else if names_table(script, &leaf.writes, table)
            || (leaf.kind == "create_table" && names_table(script, &leaf.touches, table))
        {
            dropped = false;
        }
    }
    dropped
}

/// Real tables the script builds with several statements in a row that can be read as one query.
#[derive(Debug, Default)]
struct Folds {
    /// (last statement, table key) -> the group.
    groups: BTreeMap<(usize, String), FoldGroup>,
    /// (statement, table key) of the statements read as part of a later step.
    away: BTreeSet<(usize, String)>,
}

#[derive(Debug, Clone)]
struct FoldGroup {
    /// The table, completed with the job's project and dataset.
    table: Vec<String>,
    /// The `CREATE` that defines it (with a column list, or as a query), then each fill.
    statements: Vec<usize>,
    /// The temporary table it is read as.
    alias: String,
}

/// The real tables the script creates and then fills with further `INSERT ... SELECT`s, `MERGE`s
/// or `UPDATE`s: each such run (from a `CREATE` up to the last fill before the next `CREATE`,
/// `DROP` or `TRUNCATE` of the table) is one step, read as one query: the statements are read as
/// filling a temporary table of the same name (a `MERGE` or `UPDATE` as the fills it equals, see
/// [`dml_as_fills`]), and the step selects every column of it.
fn fold_groups(script: &JobScript, parsed: &Script) -> Folds {
    let mut folds = Folds::default();
    let mut tables: Vec<Vec<String>> = Vec::new();
    for leaf in top_leaves(parsed).filter(|l| l.call.is_none()) {
        for written in &leaf.writes {
            let table = qualified(written, &script.project, &script.dataset);
            if !tables.iter().any(|t| table_key(t) == table_key(&table)) {
                tables.push(table);
            }
        }
    }
    for table in tables {
        let key = table_key(&table);
        let base = table.last().map(|n| n.to_lowercase()).unwrap_or_default();
        let alias = if parsed.temps.contains(&base) {
            format!("{base}__table")
        } else {
            base
        };
        let mut create: Option<usize> = None;
        let mut fills: Vec<usize> = Vec::new();
        let close = |create: Option<usize>, fills: &[usize], folds: &mut Folds| {
            if fills.len() < 2 {
                return;
            }
            let statements: Vec<usize> = create.into_iter().chain(fills.iter().copied()).collect();
            // fills of a table the script did not create are separate writers, unioned
            if parsed.leaves[statements[0] - 1].kind != "create_table" {
                return;
            }
            let readable = statements.iter().all(|n| {
                let leaf = &parsed.leaves[n - 1];
                leaf.call.is_none()
                    && leaf.dynamic.is_none()
                    && leaf.writes.len() <= 1
                    && matches!(
                        leaf.kind.as_str(),
                        "create_table" | "insert" | "merge" | "update"
                    )
                    && as_temp(
                        &leaf.text,
                        &table,
                        &alias,
                        &script.project,
                        &script.dataset,
                        &parsed.temps,
                        &BTreeMap::new(),
                    )
                    .is_some()
            });
            if !readable {
                return;
            }
            let last = *fills.last().expect("two or more");
            for n in &fills[..fills.len() - 1] {
                folds.away.insert((*n, key.clone()));
            }
            folds.groups.insert(
                (last, key.clone()),
                FoldGroup {
                    table: table.clone(),
                    statements,
                    alias: alias.clone(),
                },
            );
        };
        for leaf in top_leaves(parsed).filter(|l| l.call.is_none()) {
            let written = names_table(script, &leaf.writes, &table);
            let touched = names_table(script, &leaf.touches, &table);
            if leaf.kind == "create_table" && (written || touched) {
                close(create, &fills, &mut folds);
                create = touched.then_some(leaf.number);
                fills = if written {
                    vec![leaf.number]
                } else {
                    Vec::new()
                };
            } else if matches!(leaf.kind.as_str(), "drop" | "truncate") && touched {
                close(create, &fills, &mut folds);
                create = None;
                fills = Vec::new();
            } else if written {
                fills.push(leaf.number);
            }
        }
        close(create, &fills, &mut folds);
    }
    folds
}

/// One state of a temporary table that a statement of the script reads.
#[derive(Debug, Clone)]
struct TempState {
    /// Its model key (see [`script_table_key`]).
    key: Vec<String>,
    /// The statements that build it: its last `CREATE`, then each statement that fills it.
    fills: Vec<usize>,
    /// Read as a model of its own: its columns are known from the script, a loaded table
    /// definition, the declared schema or a warehouse schema snapshot (or it is a table the script
    /// fills in a way that cannot be followed, which its model says). Otherwise its statements are
    /// kept in each reader's SQL, read as one query with it.
    own_model: bool,
    sql: String,
    /// The states its SQL reads as models of their own.
    reads: BTreeSet<(String, usize)>,
    /// The temporary tables its SQL reads inside itself because their columns are not known.
    inlined: BTreeSet<String>,
}

/// (temporary table, last statement that built the state) -> the state.
type States = BTreeMap<(String, usize), TempState>;

/// The statements that build temporary table `name` as the statement numbered `before` sees it:
/// the last `CREATE` of it, then every statement after that fills or changes it. Empty when
/// nothing before builds it (or a `DROP` removed it).
fn temp_fills(parsed: &Script, name: &str, before: usize) -> Vec<usize> {
    let mut fills = Vec::new();
    for leaf in top_leaves(parsed).filter(|l| l.number < before) {
        if !leaf.temp_writes.contains(name) {
            continue;
        }
        if leaf.kind == "drop" {
            fills.clear();
            continue;
        }
        if leaf.kind == "create_table" && leaf.call.is_none() {
            fills.clear();
        }
        fills.push(leaf.number);
    }
    fills
}

/// The state of temporary table `name` that statement `at` reads: (name, the last statement that
/// built it). `None` when this script does not build it (a temporary table of a calling script).
fn state_at(parsed: &Script, name: &str, at: usize) -> Option<(String, usize)> {
    if !parsed.own_temps.contains(name) {
        return None;
    }
    temp_fills(parsed, name, at)
        .last()
        .map(|last| (name.to_string(), *last))
}

/// Every state of a temporary table that a statement or condition of the script reads, with its
/// SQL: the script with only the statements that build it kept, and `SELECT *` of it at the end.
fn temp_states(script: &JobScript, parsed: &Script, scope: &Scope) -> States {
    let mut wanted: BTreeSet<(usize, String)> = BTreeSet::new();
    for leaf in top_leaves(parsed) {
        for name in &leaf.temp_reads {
            if let Some((name, last)) = state_at(parsed, name, leaf.number) {
                wanted.insert((last, name));
            }
        }
    }
    for block in &parsed.blocks {
        if let Some(first) = block.leaves.iter().next() {
            for name in &block.temp_reads {
                if let Some((name, last)) = state_at(parsed, name, *first) {
                    wanted.insert((last, name));
                }
            }
        }
    }
    // earliest first: what a state reads was built before it
    let mut states = States::new();
    for (last, name) in wanted {
        let fills = temp_fills(parsed, &name, last + 1);
        let build = Build {
            own: fills.clone(),
            last: &parsed.leaves[last - 1],
            body: None,
            temp: Some(name.as_str()),
            folded: None,
        };
        let (sql, reads, inlined) = step_sql(script, parsed, &states, &build);
        let later = top_leaves(parsed)
            .any(|l| l.number > last && l.temp_writes.contains(&name) && l.kind != "drop");
        let table = if later {
            format!("{}{name}__{last}", scope.prefix)
        } else {
            format!("{}{name}", scope.prefix)
        };
        let own_model = lists_columns(&sql, &name, &states, &scope.known);
        states.insert(
            (name, last),
            TempState {
                key: script_key_parts(&script.project, &script.job_id, &table),
                fills,
                own_model,
                sql,
                reads,
                inlined,
            },
        );
    }
    states
}

/// Whether the columns of temporary table `name`, as `sql` (its state's SQL) builds it, can be
/// listed: its query names every column, or selects `*` only of states with models of their own
/// and of tables whose columns are `known`. A table filled in a way the script analysis cannot
/// follow counts too: its model says so.
fn lists_columns(sql: &str, name: &str, states: &States, known: &KnownColumns) -> bool {
    let analysis = analyse_script(sql);
    let versions = format!("{name}__v");
    if analysis
        .opaque_temps
        .keys()
        .any(|k| k == name || k.starts_with(&versions))
    {
        return true;
    }
    let Some(query) = analysis.final_query_with_temps() else {
        return false;
    };
    let Some(with) = &query.with else {
        return false;
    };
    let Some(built) = with.ctes.last() else {
        return false;
    };
    if built.query.output_names().is_some() {
        return true;
    }
    let ctes: BTreeSet<String> = with
        .ctes
        .iter()
        .map(|c| c.name.value.to_lowercase())
        .collect();
    let models: BTreeSet<String> = states
        .values()
        .filter(|s| s.own_model)
        .map(|s| table_key(&s.key))
        .collect();
    let tables = built.query.referenced_tables();
    !tables.is_empty()
        && tables.iter().all(|t| {
            let parts = parts_of(t);
            let name = table_key(&parts);
            ctes.contains(&name) || models.contains(&name) || known.lists(&parts)
        })
}

/// The tables whose columns are known before the job steps are read: those a `CREATE TABLE t
/// (...)` of a loaded job script declares, those the declared source schema lists, and those a
/// warehouse schema snapshot lists (keys in lower case). A `SELECT *` over one of them can be
/// expanded, so a temporary table built that way has a model of its own.
#[derive(Debug, Clone, Default)]
struct KnownColumns {
    tables: std::sync::Arc<BTreeSet<String>>,
}

impl KnownColumns {
    fn of(pipeline: &Pipeline, declared: &BTreeMap<String, Vec<String>>) -> Self {
        let mut tables: BTreeSet<String> = BTreeSet::new();
        tables.extend(declared.keys().map(|k| k.to_lowercase()));
        tables.extend(pipeline.script_columns.keys().map(|k| k.to_lowercase()));
        let listed =
            |columns: &indexmap::IndexMap<String, String>| columns.keys().any(|c| c != "*");
        tables.extend(
            pipeline
                .source_schema
                .iter()
                .filter(|(_, columns)| listed(columns))
                .map(|(k, _)| k.to_lowercase()),
        );
        if let Some(snapshot) = &pipeline.warehouse_schema {
            tables.extend(
                snapshot
                    .tables()
                    .iter()
                    .filter(|(_, columns)| listed(columns))
                    .map(|(k, _)| k.to_lowercase()),
            );
        }
        KnownColumns {
            tables: std::sync::Arc::new(tables),
        }
    }

    /// The same tables and `more` (keys in lower case).
    fn with_tables(&self, more: impl IntoIterator<Item = String>) -> Self {
        let mut tables: BTreeSet<String> = (*self.tables).clone();
        tables.extend(more.into_iter().map(|k| k.to_lowercase()));
        KnownColumns {
            tables: std::sync::Arc::new(tables),
        }
    }

    /// Whether `parts` (as qualified in a step's SQL) names a table whose columns are known: the
    /// same key, or for a partial name the one known table that ends that way.
    fn lists(&self, parts: &[String]) -> bool {
        if parts.is_empty() {
            return false;
        }
        let key = table_key(parts);
        if self.tables.contains(&key) {
            return true;
        }
        if parts.len() >= 3 {
            return false;
        }
        let tail = format!(".{key}");
        self.tables.iter().filter(|t| t.ends_with(&tail)).count() == 1
    }
}

fn blank(text: &str) -> String {
    text.chars()
        .map(|c| if c == '\n' { '\n' } else { ' ' })
        .collect()
}

/// Whether a statement in `keep` calls a scalar function `leaf` defines (by its last name part).
fn called_by_kept(
    leaf: &Leaf,
    parsed: &Script,
    keep: &BTreeSet<usize>,
    body: Option<&str>,
) -> bool {
    let names: Vec<String> = kumosql_sql::udf::function_definitions(&leaf.text)
        .iter()
        .map(|d| d.name.base_name())
        .filter(|n| !n.is_empty())
        .collect();
    names.iter().any(|name| {
        let Ok(call) =
            regex::Regex::new(&format!(r"(?i)(?:^|[^\w$]){}`?\s*\(", regex::escape(name)))
        else {
            return false;
        };
        body.is_some_and(|sql| call.is_match(sql))
            || parsed
                .leaves
                .iter()
                .filter(|l| l.number != leaf.number && keep.contains(&l.number))
                .any(|l| {
                    call.is_match(&l.text) || l.dynamic.as_deref().is_some_and(|d| call.is_match(d))
                })
    })
}

/// What one step's SQL builds.
struct Build<'a> {
    /// The statements that build the table, kept as written (the last is `last`).
    own: Vec<usize>,
    last: &'a Leaf,
    /// The SQL of the procedure body's step, put in place of the `CALL` at `last`.
    body: Option<&'a str>,
    /// A temporary table `own` builds: its own reads of itself are kept, and the SQL ends by
    /// selecting every column of it.
    temp: Option<&'a str>,
    /// A real table `own` builds in several statements: read as a temporary table of the second
    /// name, which the SQL ends by selecting.
    folded: Option<(&'a [String], &'a str)>,
}

/// Temporary tables `leaf` reads as models of their own, by name, to their keys; and the states.
fn renames(
    parsed: &Script,
    states: &States,
    names: &BTreeSet<String>,
    at: usize,
    skip: &BTreeSet<String>,
    used: &mut BTreeSet<(String, usize)>,
) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    for name in names.iter().filter(|n| !skip.contains(*n)) {
        let Some(state) = state_at(parsed, name, at) else {
            continue;
        };
        if let Some(found) = states.get(&state).filter(|s| s.own_model) {
            out.insert(name.clone(), found.key.clone());
            used.insert(state);
        }
    }
    out
}

/// `text` with the `;` of each empty statement (one right after `BEGIN` or after another `;`, as a
/// statement blanked out of a procedure body leaves) turned into a space: `BEGIN ;` would read as
/// `BEGIN TRANSACTION`, not as the start of a block.
fn drop_empty_statements(text: &str) -> String {
    let mut out = text.to_string();
    let mut previous: Option<kumosql_sql::scripts::Tok> = None;
    let mut dropped = Vec::new();
    for tok in lex(text) {
        let empty = tok.kind == TokKind::Semicolon
            && previous.as_ref().is_some_and(|p| {
                p.kind == TokKind::Semicolon || (p.kind == TokKind::Word && p.up() == "BEGIN")
            });
        if empty {
            dropped.push(tok.start..tok.end);
        }
        // a dropped `;` leaves what came before it as the previous token
        if !empty {
            previous = Some(tok);
        }
    }
    for range in dropped.into_iter().rev() {
        out.replace_range(range, " ");
    }
    out
}

/// `text`, a script (an inlined procedure body), with the temporary tables in `local` named by
/// their keys in every statement and condition. `None` when a reference to one of them is left
/// (a statement that does not parse), so the caller can keep those tables' statements instead.
fn rename_temps(
    text: &str,
    temps: &BTreeSet<String>,
    local: &BTreeMap<String, Vec<String>>,
) -> Option<String> {
    fn walk(
        text: &str,
        nodes: &[ScriptNode],
        temps: &BTreeSet<String>,
        local: &BTreeMap<String, Vec<String>>,
        edits: &mut Vec<(usize, usize, String)>,
    ) {
        for node in nodes {
            let end = node.end.min(text.len());
            let start = node.start.min(end);
            if node.kind == NodeKind::Procedure {
                continue;
            }
            if node.kind == NodeKind::Stmt {
                let original = &text[start..end];
                let renamed = qualify_with(original, "", "", temps, local);
                if renamed != original {
                    edits.push((start, end, renamed));
                }
                continue;
            }
            let mut written: Vec<&String> = node.conditions.iter().collect();
            if !node.query.is_empty() {
                written.push(&node.query);
            }
            let mut search = start;
            for condition in written {
                if condition.is_empty() || search > end {
                    continue;
                }
                if let Some(offset) = text[search..end].find(condition.as_str()) {
                    let at = search + offset;
                    let renamed = qualify_condition(condition, "", "", temps, local);
                    if renamed != *condition {
                        edits.push((at, at + condition.len(), renamed));
                    }
                    search = at + condition.len();
                }
            }
            for branch in &node.branches {
                walk(text, branch, temps, local, edits);
            }
        }
    }
    let mut edits = Vec::new();
    walk(text, &script_tree(text), temps, local, &mut edits);
    edits.sort();
    let mut out = String::new();
    let mut position = 0usize;
    for (start, end, replacement) in edits {
        if start < position {
            continue;
        }
        out.push_str(&text[position..start]);
        out.push_str(&replacement);
        position = end;
    }
    out.push_str(&text[position..]);
    let analysis = analyse_script(&out);
    let mut reads = analysis.all_reads();
    reads.extend(analysis.side_reads.values().cloned());
    let left = reads.iter().any(|t| {
        t.project.is_none() && t.dataset.is_none() && local.contains_key(&t.name.to_lowercase())
    });
    (!left).then_some(out)
}

/// The script with every statement the step does not need blanked out (lines kept), and its table
/// names qualified; the temporary-table states it reads as models of their own; and the
/// temporary tables it reads inside its own SQL because their columns are not known.
///
/// A temporary table the step reads is named by its state's model key (see
/// [`script_table_key`]) when that state has one; otherwise the statements that build it stay,
/// read with the step as one query. A `MERGE` or `UPDATE` of a temporary table is read as the
/// fills it equals ([`dml_as_fills`]). A step that is an inlined `CALL` has the call replaced by
/// `BEGIN body END` on the call's own lines, `body` being the SQL of the procedure body's step,
/// with the calling script's temporary tables it reads named by their keys too. A step that builds
/// a temporary table, or a real table in several statements, ends with a line that selects every
/// column of it.
fn step_sql(
    script: &JobScript,
    parsed: &Script,
    states: &States,
    build: &Build,
) -> (String, BTreeSet<(String, usize)>, BTreeSet<String>) {
    let text = &script.text;
    let step = build.last;
    let before: Vec<&Leaf> = top_leaves(parsed)
        .filter(|l| l.number < step.number)
        .collect();
    let mut keep: BTreeSet<usize> = build.own.iter().copied().collect();
    keep.insert(step.number);
    for leaf in &before {
        if CONTEXT.contains(&leaf.kind.as_str())
            || (OPAQUE.contains(&leaf.kind.as_str()) && leaf.writes.is_empty())
        {
            keep.insert(leaf.number);
        }
    }
    let own_temp: BTreeSet<String> = build.temp.map(str::to_string).into_iter().collect();
    let mut used: BTreeSet<(String, usize)> = BTreeSet::new();
    // temporary tables kept with the statements that build them: states without a model of their
    // own, and those a CALL body reads that cannot be named by their keys in the body
    let mut inline: BTreeSet<String> = BTreeSet::new();
    // states read inside this SQL only because their columns are not known
    let mut unknown_columns: BTreeSet<String> = BTreeSet::new();
    let mut body_text: Option<String> = build.body.map(str::to_string);
    if let Some(body) = build.body {
        let mut local: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut read: Vec<(String, usize)> = Vec::new();
        for name in &step.temp_reads {
            match state_at(parsed, name, step.number) {
                Some(state) if states.get(&state).is_some_and(|found| found.own_model) => {
                    local.insert(name.clone(), states[&state].key.clone());
                    read.push(state);
                }
                Some(_) => {
                    unknown_columns.insert(name.clone());
                    inline.insert(name.clone());
                }
                None => {
                    inline.insert(name.clone());
                }
            }
        }
        if !local.is_empty() {
            match rename_temps(body, &parsed.temps, &local) {
                Some(renamed) => {
                    body_text = Some(renamed);
                    used.extend(read);
                }
                None => inline.extend(local.into_keys()),
            }
        }
    }
    let needs_inline = |names: &BTreeSet<String>, at: usize, inline: &BTreeSet<String>| {
        names
            .iter()
            .filter(|n| !inline.contains(*n) && !own_temp.contains(*n))
            .filter(|n| {
                state_at(parsed, n, at)
                    .is_some_and(|s| !states.get(&s).is_some_and(|found| found.own_model))
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    let mut kept_blocks: BTreeSet<usize> = BTreeSet::new();
    let mut changed = true;
    while changed {
        changed = false;
        for number in keep.clone() {
            let leaf = &parsed.leaves[number - 1];
            for name in needs_inline(&leaf.temp_reads, number, &inline) {
                unknown_columns.insert(name.clone());
                inline.insert(name);
                changed = true;
            }
        }
        for leaf in &before {
            if !keep.contains(&leaf.number)
                && leaf.temp_writes.iter().any(|t| inline.contains(t))
                && leaf.writes.is_empty()
            {
                keep.insert(leaf.number);
                changed = true;
            }
        }
        // Scalar function definitions a kept statement calls, so its lineage can model them.
        for leaf in &before {
            if !keep.contains(&leaf.number)
                && leaf.kind == "create_function"
                && called_by_kept(leaf, parsed, &keep, build.body)
            {
                keep.insert(leaf.number);
                changed = true;
            }
        }
        for (index, block) in parsed.blocks.iter().enumerate() {
            if !kept_blocks.contains(&index)
                && (block.leaves.iter().any(|l| keep.contains(l)) || block.defines)
            {
                kept_blocks.insert(index);
                changed = true;
            }
        }
        for index in &kept_blocks {
            let block = &parsed.blocks[*index];
            let Some(first) = block.leaves.iter().next() else {
                continue;
            };
            for name in needs_inline(&block.temp_reads, *first, &inline) {
                unknown_columns.insert(name.clone());
                inline.insert(name);
                changed = true;
            }
        }
    }
    let mut skip = inline.clone();
    skip.extend(own_temp.iter().cloned());
    let slice = |start: usize, end: usize| -> &str {
        let end = end.min(text.len());
        let start = start.min(end);
        text.get(start..end).unwrap_or("")
    };
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let mut blanked: Vec<(usize, usize)> = Vec::new();
    for (index, block) in parsed.blocks.iter().enumerate() {
        if kept_blocks.contains(&index) || block.parent.is_some_and(|p| !kept_blocks.contains(&p)) {
            continue; // kept, or inside a block that is blanked whole
        }
        blanked.push((block.start, block.end));
        edits.push((block.start, block.end, blank(slice(block.start, block.end))));
    }
    let inside_blanked =
        |position: usize| blanked.iter().any(|(s, e)| *s <= position && position < *e);
    // procedure definitions are read where they are called; keep them only for a CALL kept as written
    let calls_kept = keep.iter().any(|n| {
        parsed.leaves[*n - 1].kind == "call" && !(*n == step.number && build.body.is_some())
    });
    if !calls_kept {
        for (start, end) in &parsed.procedures {
            if !inside_blanked(*start) {
                edits.push((*start, *end, blank(slice(*start, *end))));
            }
        }
    }
    for index in &kept_blocks {
        let block = &parsed.blocks[*index];
        let first = block.leaves.iter().next().copied().unwrap_or(usize::MAX);
        let local = renames(parsed, states, &block.temp_reads, first, &skip, &mut used);
        for (start, end) in &block.conditions {
            let q = qualify_condition(
                slice(*start, *end),
                &script.project,
                &script.dataset,
                &parsed.temps,
                &local,
            );
            edits.push((*start, *end, q));
        }
    }
    let own: BTreeSet<usize> = build.own.iter().copied().collect();
    for leaf in &parsed.leaves {
        if leaf.in_procedure || inside_blanked(leaf.start) {
            continue;
        }
        let original = slice(leaf.start, leaf.end);
        if let (true, Some(body)) = (leaf.number == step.number, body_text.as_deref()) {
            let block = format!("BEGIN\n{body}\nEND");
            edits.push((
                leaf.start,
                leaf.end,
                drop_empty_statements(&crate::procedures::fit_lines(&block, original)),
            ));
        } else if keep.contains(&leaf.number) {
            let local = renames(
                parsed,
                states,
                &leaf.temp_reads,
                leaf.number,
                &skip,
                &mut used,
            );
            let folded = build
                .folded
                .filter(|_| own.contains(&leaf.number))
                .and_then(|(table, alias)| {
                    as_temp(
                        original,
                        table,
                        alias,
                        &script.project,
                        &script.dataset,
                        &parsed.temps,
                        &local,
                    )
                });
            let inlined = || {
                leaf.dynamic.as_deref().and_then(|sql| {
                    inline_statement(
                        sql,
                        original,
                        &script.project,
                        &script.dataset,
                        &parsed.temps,
                        &local,
                    )
                })
            };
            // a MERGE or UPDATE of a temporary table, as the fills it equals
            let dml = || {
                let changes_temp = matches!(leaf.kind.as_str(), "merge" | "update")
                    && leaf.dynamic.is_none()
                    && leaf.writes.is_empty()
                    && !leaf.temp_writes.is_empty();
                if !changes_temp {
                    return None;
                }
                temp_dml(
                    original,
                    &script.project,
                    &script.dataset,
                    &parsed.temps,
                    &local,
                )
            };
            let rewritten = folded.or_else(inlined).or_else(dml).unwrap_or_else(|| {
                qualify_with(
                    original,
                    &script.project,
                    &script.dataset,
                    &parsed.temps,
                    &local,
                )
            });
            edits.push((leaf.start, leaf.end, rewritten));
        } else {
            edits.push((leaf.start, leaf.end, blank(original)));
        }
    }
    edits.sort();
    let mut out = String::new();
    let mut position = 0usize;
    for (start, end, replacement) in edits {
        if start < position {
            continue; // inside a span already replaced
        }
        out.push_str(slice(position, start));
        out.push_str(&replacement);
        position = end;
    }
    out.push_str(slice(position, text.len()));
    let read_back = build.temp.or(build.folded.map(|(_, alias)| alias));
    if let Some(name) = read_back {
        out.push_str(&format!("\n;SELECT * FROM {name}"));
    }
    (out, used, unknown_columns)
}

/// The statement an `EXECUTE IMMEDIATE` runs, in place of `original`: names qualified, on one
/// line, followed by as many line breaks as `original` has so later lines keep their numbers.
/// `None` when it does not parse or does not print back to a statement that parses.
fn inline_statement(
    sql: &str,
    original: &str,
    project: &str,
    dataset: &str,
    temps: &BTreeSet<String>,
    local: &BTreeMap<String, Vec<String>>,
) -> Option<String> {
    let mut parsed = kumosql_sql::parse_statement(sql).ok()?;
    qualify_parsed(&mut parsed, project, dataset, temps, local);
    let printed = kumosql_sql::to_sql_compact(&parsed);
    if printed.contains('\n') || kumosql_sql::parse_statement(&printed).is_err() {
        return None;
    }
    Some(format!(
        "{printed}{}",
        "\n".repeat(original.matches('\n').count())
    ))
}

/// `statement`, which builds real table `table`, as building temporary table `alias` instead
/// (`CREATE TEMP TABLE alias ...`, `INSERT INTO alias ...`, its reads of the table too), other
/// names qualified; with as many line breaks as `statement`. A `MERGE` or `UPDATE` of the table
/// becomes the fills it equals ([`dml_as_fills`]). `None` when it does not parse, is not a
/// `CREATE TABLE`, `INSERT`, `MERGE` or `UPDATE` of the table, or does not print back to SQL that
/// parses.
fn as_temp(
    statement: &str,
    table: &[String],
    alias: &str,
    project: &str,
    dataset: &str,
    temps: &BTreeSet<String>,
    local: &BTreeMap<String, Vec<String>>,
) -> Option<String> {
    let mut parsed = kumosql_sql::parse_statement(statement).ok()?;
    let is_it = |name: &ObjectName| {
        let found = name.table_name();
        !found.name.is_empty() && same_table(&qualified(&parts_of(&found), project, dataset), table)
    };
    let renamed = ObjectName(vec![kumosql_sql::ast::Ident::new(alias)]);
    match &mut parsed {
        Statement::CreateTable(create) if is_it(&create.name) => {
            create.temporary = true;
            create.name = renamed.clone();
        }
        Statement::Insert(insert) if is_it(&insert.table) => insert.table = renamed.clone(),
        Statement::Merge(merge) if is_it(&merge.target) => merge.target = renamed.clone(),
        Statement::Update(update) if is_it(&update.table) => update.table = renamed.clone(),
        _ => return None,
    }
    parsed.visit_tables_mut(&mut |factor, is_cte| {
        if let (false, TableFactor::Table { name, .. }) = (is_cte, factor) {
            if is_it(name) {
                *name = renamed.clone();
            }
        }
    });
    let mut temps = temps.clone();
    temps.insert(alias.to_lowercase());
    qualify_parsed(&mut parsed, project, dataset, &temps, local);
    if matches!(parsed, Statement::Merge(_) | Statement::Update(_)) {
        // read as the fills it equals, which the script analysis follows into a temporary table
        return fills_text(&parsed, statement);
    }
    let printed = kumosql_sql::to_sql_compact(&parsed);
    kumosql_sql::parse_statement(&printed).ok()?;
    Some(format!(
        "{printed}{}",
        "\n".repeat(statement.matches('\n').count())
    ))
}

fn qualify_name(name: &mut ObjectName, project: &str, dataset: &str) -> bool {
    let table = name.table_name();
    if table.name.is_empty() {
        return false;
    }
    let mut parts = parts_of(&table);
    let mut changed = false;
    if parts.len() == 1 && !dataset.is_empty() {
        parts.insert(0, dataset.to_string());
        changed = true;
    }
    if parts.len() == 2 && !project.is_empty() {
        parts.insert(0, project.to_string());
        changed = true;
    }
    if changed {
        *name = object_name(parts);
    }
    changed
}

fn object_name(parts: Vec<String>) -> ObjectName {
    ObjectName(
        parts
            .into_iter()
            .map(kumosql_sql::ast::Ident::new)
            .collect(),
    )
}

fn skip_table(table: &TableName, temps: &BTreeSet<String>) -> bool {
    is_temp_table(table, temps)
        || table
            .dataset
            .as_deref()
            .is_some_and(|d| d.to_ascii_uppercase().contains("INFORMATION_SCHEMA"))
        || table.name.eq_ignore_ascii_case("INFORMATION_SCHEMA")
}

/// `statement` with partial table names completed by the job's project and dataset; as written
/// when nothing changes or the statement does not parse. Temporary tables, CTEs and table
/// functions are left alone; the rewritten text keeps the statement's line count.
pub fn qualify_statement(
    statement: &str,
    project: &str,
    dataset: &str,
    temps: &BTreeSet<String>,
) -> String {
    qualify_with(statement, project, dataset, temps, &BTreeMap::new())
}

/// [`qualify_statement`], with the temporary tables in `local` named by their model keys.
fn qualify_with(
    statement: &str,
    project: &str,
    dataset: &str,
    temps: &BTreeSet<String>,
    local: &BTreeMap<String, Vec<String>>,
) -> String {
    if project.is_empty() && dataset.is_empty() && local.is_empty() {
        return statement.to_string();
    }
    let Ok(mut parsed) = kumosql_sql::parse_statement(statement) else {
        return statement.to_string();
    };
    if !qualify_parsed(&mut parsed, project, dataset, temps, local) {
        return statement.to_string();
    }
    let rewritten = kumosql_sql::to_sql_compact(&parsed);
    if kumosql_sql::parse_statement(&rewritten).is_err() {
        return statement.to_string(); // keep what the job wrote rather than a text that might not parse
    }
    let lines = statement.matches('\n').count();
    format!("{rewritten}{}", "\n".repeat(lines))
}

/// A condition of `IF` / `WHILE` (or the query of a `FOR`), qualified like a statement; one that is
/// an expression is read as `SELECT <condition>` and printed back on its own lines.
fn qualify_condition(
    condition: &str,
    project: &str,
    dataset: &str,
    temps: &BTreeSet<String>,
    local: &BTreeMap<String, Vec<String>>,
) -> String {
    if kumosql_sql::parse_statement(condition).is_ok() || local.is_empty() {
        return qualify_with(condition, project, dataset, temps, local);
    }
    let Ok(mut parsed) = kumosql_sql::parse_statement(&format!("SELECT {condition}")) else {
        return condition.to_string();
    };
    if !qualify_parsed(&mut parsed, project, dataset, temps, local) {
        return condition.to_string();
    }
    let printed = kumosql_sql::to_sql_compact(&parsed);
    match printed.strip_prefix("SELECT ") {
        Some(rest) if kumosql_sql::parse_statement(&printed).is_ok() => {
            crate::procedures::fit_lines(rest, condition)
        }
        _ => condition.to_string(),
    }
}

/// Completes partial table names in `parsed`, and names the temporary tables in `local` by their
/// model keys; whether any changed.
fn qualify_parsed(
    parsed: &mut Statement,
    project: &str,
    dataset: &str,
    temps: &BTreeSet<String>,
    local: &BTreeMap<String, Vec<String>>,
) -> bool {
    if project.is_empty() && dataset.is_empty() && local.is_empty() {
        return false;
    }
    let mut changed = false;
    parsed.visit_tables_mut(&mut |factor, is_cte| {
        if is_cte {
            return;
        }
        if let TableFactor::Table { name, .. } = factor {
            let table = name.table_name();
            if is_temp_table(&table, temps) {
                if let Some(key) = local.get(&table.name.to_lowercase()) {
                    *name = object_name(key.clone());
                    changed = true;
                }
                return;
            }
            if skip_table(&table, temps) {
                return;
            }
            changed |= qualify_name(name, project, dataset);
        }
    });
    let mut target = |name: &mut ObjectName| {
        if !skip_table(&name.table_name(), temps) {
            changed |= qualify_name(name, project, dataset);
        }
    };
    match parsed {
        Statement::CreateTable(c) => {
            target(&mut c.name);
            if let Some(copy) = c.copy.as_mut().filter(|copy| copy.kind == CopyKind::Copy) {
                target(&mut copy.source);
            }
        }
        Statement::CreateView(c) => target(&mut c.name),
        Statement::Insert(i) => target(&mut i.table),
        Statement::Update(u) => target(&mut u.table),
        Statement::Delete(d) => target(&mut d.table),
        Statement::Merge(m) => target(&mut m.target),
        Statement::Truncate { name } => target(name),
        _ => {}
    }
    changed
}

// ------------------------------------------------------------------ DML read as lineage

/// `UPDATE t SET ... [FROM ...] WHERE c` as the `MERGE` it equals:
/// `MERGE t USING <the FROM, joined> ON c WHEN MATCHED THEN UPDATE SET ...`. Without a `FROM`
/// the source is a one-row derived table, so every value comes from the target's own columns.
pub fn update_as_merge_statement(update: &kumosql_sql::ast::Update) -> Option<Statement> {
    use kumosql_sql::ast::{
        Ident, Join, JoinConstraint, JoinKind, Merge, MergeAction, MergeClause, MergeMatch,
    };
    let source = match update.from.split_first() {
        None => {
            let unit = kumosql_sql::parse_query("SELECT 1 AS kumosql_update_row").ok()?;
            TableFactor::Derived {
                subquery: Box::new(unit),
                alias: Some(Ident::new("kumosql_update_row")),
                sample: None,
            }
        }
        Some((first, rest)) => {
            let mut joined = first.clone();
            for item in rest {
                joined.joins.push(Join {
                    kind: JoinKind::Cross,
                    natural: false,
                    relation: item.relation.clone(),
                    constraint: JoinConstraint::None,
                });
                joined.joins.extend(item.joins.iter().cloned());
            }
            if joined.joins.is_empty() {
                joined.relation
            } else {
                TableFactor::NestedJoin {
                    table: Box::new(joined),
                    alias: None,
                }
            }
        }
    };
    let on = match &update.selection {
        Some(condition) => condition.clone(),
        None => kumosql_sql::parse_expr("TRUE").ok()?,
    };
    Some(Statement::Merge(Box::new(Merge {
        target: update.table.clone(),
        target_alias: update.alias.clone(),
        source,
        on,
        clauses: vec![MergeClause {
            kind: MergeMatch::Matched,
            explicit_by_target: false,
            condition: None,
            action: MergeAction::Update(update.assignments.clone()),
        }],
    })))
}

/// A `MERGE` or `UPDATE` (read as the `MERGE` it equals) as statements that fill its target the
/// same way, for a target the script analysis follows only through `CREATE`, `INSERT` and
/// `DELETE` (a temporary table): one `INSERT INTO t (columns) SELECT ...` per clause that writes
/// values, each selecting what the clause assigns from the source joined to the target (see
/// [`kumosql_sql::scripts::merge_query`]), so a column's lineage is the union over the clauses. A
/// `MERGE` that only deletes is a `DELETE` whose condition reads the source. `None` for any other
/// statement, or a `MERGE` whose clauses cannot be read that way (`INSERT ROW`, positional
/// `INSERT VALUES`).
fn dml_as_fills(statement: &Statement) -> Option<Vec<Statement>> {
    use kumosql_sql::ast::{
        Delete, Expr, Insert, InsertSource, MergeAction, Query, Select, SelectItem, SetExpr,
        SetOperator, TableWithJoins,
    };
    let merge = match statement {
        Statement::Merge(merge) => (**merge).clone(),
        Statement::Update(update) => match update_as_merge_statement(update)? {
            Statement::Merge(merge) => *merge,
            _ => return None,
        },
        _ => return None,
    };
    if merge.clauses.is_empty() {
        return None;
    }
    if merge
        .clauses
        .iter()
        .all(|c| c.action == MergeAction::Delete)
    {
        let mut probe = Select::new(vec![SelectItem::expr(
            kumosql_sql::parse_expr("1").ok()?,
            None,
        )]);
        probe.from.push(TableWithJoins {
            relation: merge.source.clone(),
            joins: Vec::new(),
        });
        probe.where_clause = Some(merge.on.clone());
        return Some(vec![Statement::Delete(Box::new(Delete {
            table: merge.target.clone(),
            alias: merge.target_alias.clone(),
            selection: Some(Expr::Exists(Box::new(Query::from_select(probe)))),
        }))]);
    }
    fn operands(body: &SetExpr, out: &mut Vec<Select>) -> bool {
        match body {
            SetExpr::Select(select) => {
                out.push((**select).clone());
                true
            }
            SetExpr::Query(query) if query.with.is_none() && query.pipes.is_empty() => {
                operands(&query.body, out)
            }
            SetExpr::SetOperation {
                op: SetOperator::Union,
                corresponding: None,
                left,
                right,
                ..
            } => operands(left, out) && operands(right, out),
            _ => false,
        }
    }
    let query = kumosql_sql::scripts::merge_query(&merge)?;
    let mut arms = Vec::new();
    if query.with.is_some() || !operands(&query.body, &mut arms) {
        return None;
    }
    let mut fills = Vec::new();
    for arm in arms {
        let mut columns = Vec::new();
        for item in &arm.projection {
            match item {
                SelectItem::Expr {
                    alias: Some(alias), ..
                } => columns.push(alias.clone()),
                _ => return None, // a star (INSERT ROW): positions need the target's columns
            }
        }
        fills.push(Statement::Insert(Box::new(Insert {
            table: merge.target.clone(),
            columns,
            source: InsertSource::Query(Box::new(Query::from_select(arm))),
        })));
    }
    Some(fills)
}

/// `parsed`, a `MERGE` or `UPDATE`, as the statements [`dml_as_fills`] gives, printed on one line
/// and joined by `;`, with as many line breaks after as `original` has. `None` when it is not one
/// or a statement does not print back to SQL that parses.
fn fills_text(parsed: &Statement, original: &str) -> Option<String> {
    let printed: Vec<String> = dml_as_fills(parsed)?
        .iter()
        .map(kumosql_sql::to_sql_compact)
        .collect();
    if printed
        .iter()
        .any(|p| p.contains('\n') || kumosql_sql::parse_statement(p).is_err())
    {
        return None;
    }
    Some(format!(
        "{}{}",
        printed.join("; "),
        "\n".repeat(original.matches('\n').count())
    ))
}

/// `statement`, a `MERGE` or `UPDATE` of a temporary table, as the fills [`dml_as_fills`] gives,
/// names qualified and the temporary tables in `local` named by their keys. `None` for any other
/// statement or when it cannot be read that way.
fn temp_dml(
    statement: &str,
    project: &str,
    dataset: &str,
    temps: &BTreeSet<String>,
    local: &BTreeMap<String, Vec<String>>,
) -> Option<String> {
    let mut parsed = kumosql_sql::parse_statement(statement).ok()?;
    let target = match &parsed {
        Statement::Merge(merge) => merge.target.table_name(),
        Statement::Update(update) => update.table.table_name(),
        _ => return None,
    };
    if !is_temp_table(&target, temps) {
        return None;
    }
    qualify_parsed(&mut parsed, project, dataset, temps, local);
    fills_text(&parsed, statement)
}

/// A step's SQL whose last statement is an `UPDATE`, with the `UPDATE` replaced by the `MERGE` it
/// equals ([`update_as_merge_statement`]) on the same lines. `None` when the last statement is not
/// an `UPDATE` or the `MERGE` does not print back to SQL that parses.
fn update_as_merge(sql: &str) -> Option<String> {
    let statements = split_script(sql);
    let last = statements
        .iter()
        .rev()
        .find(|s| s.in_procedure.is_empty() && !s.text.trim().is_empty())?;
    let Ok(Statement::Update(update)) = kumosql_sql::parse_statement(&last.text) else {
        return None;
    };
    let merge = update_as_merge_statement(&update)?;
    let printed = kumosql_sql::to_sql_compact(&merge);
    if printed.contains('\n') || kumosql_sql::parse_statement(&printed).is_err() {
        return None;
    }
    let (start, end) = (last.span.start, last.span.end.min(sql.len()));
    let original = sql.get(start..end)?;
    Some(format!(
        "{}{printed}{}{}",
        &sql[..start],
        "\n".repeat(original.matches('\n').count()),
        &sql[end..]
    ))
}

/// A `DELETE` or `MERGE` of a script, read for the row-scope conditions it puts on the table it
/// changes.
#[derive(Debug, Clone)]
struct ScopeStatement {
    /// Its number in the script; for one in the body of an inlined procedure, the `CALL`'s.
    statement: usize,
    /// The statement, names qualified; a temporary table it changes or reads is named by the key
    /// of its state's model, when it has one.
    parsed: Statement,
    target: ScopeTarget,
}

/// The table a [`ScopeStatement`] changes.
#[derive(Debug, Clone)]
enum ScopeTarget {
    /// A real table (qualified), or a state of a temporary table by its key.
    Table(Vec<String>),
    /// A temporary table of the script that calls this one, by name: the caller finds its state.
    Outer(String),
}

/// `parsed`, a `DELETE` or `MERGE`, with its target named `key` (a temporary table's state) and
/// still referable by its own name.
fn retarget(parsed: &mut Statement, key: &[String]) {
    let (name, alias) = match parsed {
        Statement::Delete(delete) => (&mut delete.table, &mut delete.alias),
        Statement::Merge(merge) => (&mut merge.target, &mut merge.target_alias),
        _ => return,
    };
    if alias.is_none() {
        *alias = Some(kumosql_sql::ast::Ident::new(name.table_name().name));
    }
    *name = object_name(key.to_vec());
}

/// The `DELETE` and `MERGE` statements of a script (outside procedure definitions, those of the
/// procedure bodies its `CALL`s stand for included), each with the table it changes. A statement
/// that changes a temporary table belongs to every state of it that has a model and that the
/// statement builds; one that changes a temporary table with no such state is left out.
fn scope_statements(
    script: &JobScript,
    parsed: &Script,
    states: &States,
    reached: &BTreeSet<(usize, String)>,
) -> Vec<ScopeStatement> {
    let modelled = |name: &str, number: usize| -> Vec<Vec<String>> {
        states
            .iter()
            .filter(|((n, last), state)| {
                n == name && reached.contains(&(*last, n.clone())) && state.fills.contains(&number)
            })
            .map(|(_, state)| state.key.clone())
            .collect()
    };
    let mut out = Vec::new();
    for leaf in top_leaves(parsed) {
        if let Some(call) = &leaf.call {
            for inner in &call.scopes {
                let mut inner = inner.clone();
                inner.statement = leaf.number;
                match inner.target.clone() {
                    ScopeTarget::Outer(name) if parsed.own_temps.contains(&name) => {
                        for key in modelled(&name, leaf.number) {
                            let mut at = inner.clone();
                            retarget(&mut at.parsed, &key);
                            at.target = ScopeTarget::Table(key);
                            out.push(at);
                        }
                    }
                    _ => out.push(inner),
                }
            }
            continue;
        }
        if !matches!(leaf.kind.as_str(), "delete" | "merge") {
            continue;
        }
        let text = leaf.dynamic.as_deref().unwrap_or(&leaf.text);
        let Ok(mut statement) = kumosql_sql::parse_statement(text) else {
            continue;
        };
        let target = match &statement {
            Statement::Delete(delete) => delete.table.table_name(),
            Statement::Merge(merge) => merge.target.table_name(),
            _ => continue,
        };
        // the other temporary tables it reads, by the keys of their states' models
        let mut local: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for name in &leaf.temp_reads {
            if let Some(state) = state_at(parsed, name, leaf.number) {
                if reached.contains(&(state.1, state.0.clone())) {
                    local.insert(name.clone(), states[&state].key.clone());
                }
            }
        }
        qualify_parsed(
            &mut statement,
            &script.project,
            &script.dataset,
            &parsed.temps,
            &local,
        );
        if !is_temp_table(&target, &parsed.temps) {
            out.push(ScopeStatement {
                statement: leaf.number,
                parsed: statement,
                target: ScopeTarget::Table(qualified(
                    &parts_of(&target),
                    &script.project,
                    &script.dataset,
                )),
            });
            continue;
        }
        let name = target.name.to_lowercase();
        if !parsed.own_temps.contains(&name) {
            out.push(ScopeStatement {
                statement: leaf.number,
                parsed: statement,
                target: ScopeTarget::Outer(name),
            });
            continue;
        }
        for key in modelled(&name, leaf.number) {
            let mut at = statement.clone();
            retarget(&mut at, &key);
            out.push(ScopeStatement {
                statement: leaf.number,
                parsed: at,
                target: ScopeTarget::Table(key),
            });
        }
    }
    out
}

/// The row-scope conditions of `parsed`, a `DELETE` or `MERGE` numbered `number`: a `DELETE`'s
/// condition, a `MERGE`'s `ON` and each of its `WHEN ... THEN DELETE` clauses, each with a probe
/// query over the rows it decides.
fn row_scopes(number: usize, parsed: &Statement) -> Vec<crate::writers::RowScope> {
    use crate::writers::{RowScope, RowScopeKind};
    use kumosql_sql::ast::{
        Expr, Join, JoinConstraint, JoinKind, MergeAction, MergeMatch, Query, Select, SelectItem,
        TableWithJoins, WildcardOptions,
    };
    // SELECT * FROM <target> [<kind> JOIN <source> ON <on>] [WHERE <condition>]
    let probe = |target: TableFactor,
                 join: Option<(JoinKind, TableFactor, Expr)>,
                 condition: Option<&Expr>| {
        let mut select = Select::new(vec![SelectItem::Wildcard(WildcardOptions::default())]);
        select.from.push(TableWithJoins {
            relation: target,
            joins: join
                .map(|(kind, relation, on)| Join {
                    kind,
                    natural: false,
                    relation,
                    constraint: JoinConstraint::On(on),
                })
                .into_iter()
                .collect(),
        });
        select.where_clause = condition.cloned();
        kumosql_sql::query_to_sql(&Query::from_select(select))
    };
    let mut out = Vec::new();
    match parsed {
        Statement::Delete(delete) => {
            let target = TableFactor::table(delete.table.clone(), delete.alias.clone());
            out.push(RowScope {
                statement: number,
                kind: RowScopeKind::Delete,
                condition: delete
                    .selection
                    .as_ref()
                    .map(kumosql_sql::expr_to_sql)
                    .unwrap_or_else(|| "TRUE".into()),
                probe: probe(target, None, delete.selection.as_ref()),
            });
        }
        Statement::Merge(merge) => {
            let target = TableFactor::table(merge.target.clone(), merge.target_alias.clone());
            out.push(RowScope {
                statement: number,
                kind: RowScopeKind::MergeMatch,
                condition: kumosql_sql::expr_to_sql(&merge.on),
                probe: probe(
                    target.clone(),
                    Some((JoinKind::Inner, merge.source.clone(), merge.on.clone())),
                    None,
                ),
            });
            for clause in &merge.clauses {
                if clause.action != MergeAction::Delete {
                    continue;
                }
                let (join, label) = match clause.kind {
                    MergeMatch::Matched => (JoinKind::Inner, "MATCHED"),
                    MergeMatch::NotMatchedBySource => (JoinKind::Left, "NOT MATCHED BY SOURCE"),
                    MergeMatch::NotMatchedByTarget => continue, // removes no target row
                };
                let extra = clause
                    .condition
                    .as_ref()
                    .map(|c| format!(" AND {}", kumosql_sql::expr_to_sql(c)))
                    .unwrap_or_default();
                out.push(RowScope {
                    statement: number,
                    kind: RowScopeKind::MergeDelete,
                    condition: format!("WHEN {label}{extra} THEN DELETE"),
                    probe: probe(
                        target.clone(),
                        Some((join, merge.source.clone(), merge.on.clone())),
                        clause.condition.as_ref(),
                    ),
                });
            }
        }
        _ => {}
    }
    out
}

/// Whether the script runs `EXECUTE IMMEDIATE` of SQL that is only built at run time.
fn runs_dynamic_sql(text: &str) -> bool {
    analyse_script(text)
        .statements
        .iter()
        .any(|s| s.kind == "execute_immediate" && s.disposition == Disposition::Unknown)
}

// ------------------------------------------------------------------ joining the jobs to a project

fn dataset_of(parts: &[String]) -> Vec<String> {
    parts[..parts.len().saturating_sub(1)]
        .iter()
        .map(|p| p.to_lowercase())
        .collect()
}

fn same_dataset(left: &[String], right: &[String]) -> bool {
    if left.is_empty() || right.is_empty() {
        return false;
    }
    let (short, long) = if left.len() <= right.len() {
        (left, right)
    } else {
        (right, left)
    };
    long[long.len() - short.len()..] == short[..]
}

/// `pipeline` with every loaded job step that writes a table added as a model, and the writer gaps
/// as diagnostics. A declared table one step writes becomes that step's model, so lineage
/// continues through it. Returns a new pipeline.
///
/// A `CALL` is read as the body of the procedure it calls when the script itself, or another loaded
/// job script, defines it (see [`with_jobs_and_procedures`] for procedures defined elsewhere). A
/// `CALL` that is not inlined is kept as written and reported as `job_call_not_inlined`.
pub fn with_jobs(pipeline: &Pipeline, jobs: &[JobSet]) -> Pipeline {
    with_jobs_and_procedures(pipeline, jobs, &ProcedureSet::new())
}

/// [`with_jobs`] with stored procedures defined outside the loaded scripts, supplied as their
/// `CREATE PROCEDURE` text. A definition in the calling script wins, then one in `procedures`,
/// then one in another loaded job script.
///
/// Every loaded statement that writes a table is a writer of it ([`crate::writers`]). The table's
/// model is built from one writer (a `CREATE`, a scheduled query's destination or a copy first,
/// then the latest run) and every other writer is traced too: the table's lineage is the union
/// of the writers', and [`Pipeline::table_writers`] gives each writer's own. A table the project's
/// own model builds keeps that model; its job writers are listed as untraced
/// ([`crate::WriterGap::ProjectModel`]).
pub fn with_jobs_and_procedures(
    pipeline: &Pipeline,
    jobs: &[JobSet],
    procedures: &ProcedureSet,
) -> Pipeline {
    use crate::writers::{RowScope, RowScopeKind, TableWriters, UntracedWriter, WriterGap};
    let loaded = ProcedureSet::from_sql(
        jobs.iter()
            .flat_map(|set| set.scripts.iter().map(|s| s.text.as_str())),
    );
    let known = procedures.with_fallback(&loaded);
    // the column lists `CREATE TABLE t (...)` statements of the loaded scripts give
    let mut declared_columns: BTreeMap<String, Vec<String>> = BTreeMap::new();
    script_columns(jobs, &mut declared_columns);
    let columns_known = KnownColumns::of(pipeline, &declared_columns);
    let mut diagnostics: Vec<PipelineDiagnostic> = Vec::new();
    // every script read: its steps, its row-scope statements, the tables its DDL declares, and
    // why a table the history says it wrote has no step
    let mut read: Vec<ReadScript> = Vec::new();
    for set in jobs {
        for script in &set.scripts {
            let Read {
                steps: found,
                problems,
                gaps,
                scopes,
                ..
            } = read_steps(
                script,
                &Scope {
                    known: columns_known.clone(),
                    ..top_scope(script, &known)
                },
            );
            let scopes = qualified_scopes(script, &scopes);
            let gap = if !gaps.is_empty() {
                WriterGap::CallNotInlined
            } else if runs_dynamic_sql(&script.text) {
                WriterGap::DynamicSql
            } else if !problems.is_empty() {
                WriterGap::SqlUnread
            } else {
                WriterGap::NotFoundInSql
            };
            for gap in gaps {
                diagnostics.push(PipelineDiagnostic::new(
                    format!("job {}", script.job_id),
                    "job_call_not_inlined",
                    format!("{gap}; the CALL is kept as written and the tables it writes are not loaded from it"),
                ));
            }
            for problem in problems {
                diagnostics.push(PipelineDiagnostic::new(
                    format!("job {}", script.job_id),
                    "job_sql_unread",
                    format!("{problem}; nothing of it was loaded"),
                ));
            }
            let declared = analyse_script(&script.text)
                .declared_columns
                .iter()
                .map(|(table, columns)| {
                    (
                        qualified(&parts_of(table), &script.project, &script.dataset),
                        columns.clone(),
                    )
                })
                .collect();
            read.push(ReadScript {
                script,
                steps: found,
                scopes,
                gap,
                declared,
            });
        }
        for script in &set.unread {
            read.push(ReadScript {
                script,
                steps: Vec::new(),
                scopes: Vec::new(),
                gap: WriterGap::NoQueryText,
                declared: Vec::new(),
            });
        }
    }
    // A temporary table that selects `*` from a table another loaded step builds is read inside
    // its reader when only the snapshot, a `CREATE TABLE t (...)` or the declared schema could
    // list the source's columns. The steps just read list the columns of the tables they build,
    // so read those scripts again with these tables known: the temporary table gets a hop.
    if read
        .iter()
        .any(|r| r.steps.iter().any(|s| !s.inlined_temps.is_empty()))
    {
        let built = producer_tables(&read, &columns_known);
        if !built.is_empty() {
            let wider = columns_known.with_tables(built);
            for entry in read
                .iter_mut()
                .filter(|r| r.steps.iter().any(|s| !s.inlined_temps.is_empty()))
            {
                let again = read_steps(
                    entry.script,
                    &Scope {
                        known: wider.clone(),
                        ..top_scope(entry.script, &known)
                    },
                );
                entry.scopes = qualified_scopes(entry.script, &again.scopes);
                entry.steps = again.steps;
            }
        }
    }
    for step in read
        .iter()
        .flat_map(|r| r.steps.iter())
        .filter(|s| !s.inlined_temps.is_empty())
    {
        diagnostics.push(PipelineDiagnostic::new(
            step.destination.join("."),
            "job_temp_table_inlined",
            format!(
                "{} reads temporary table(s) {} inside its own SQL, without a hop of their own: their columns are not known (a SELECT * over a table that no loaded step, table definition, declared schema or warehouse schema snapshot lists), so the trace follows them by column name; a warehouse schema snapshot that lists the table gives them hops",
                step.label(),
                step.inlined_temps.join(", ")
            ),
        ));
    }
    let nothing = read
        .iter()
        .all(|r| r.steps.is_empty() && r.scopes.is_empty() && r.script.observed_writes.is_empty());
    if nothing && diagnostics.is_empty() {
        return pipeline.clone();
    }
    let project_keys: Vec<String> = pipeline
        .models
        .keys()
        .cloned()
        .chain(pipeline.sources.keys().cloned())
        .collect();
    let resolver = TargetResolver::new(project_keys.iter().cloned());
    let mut entries: BTreeMap<String, WriterEntry> = BTreeMap::new();
    // the key a destination joins to; `None` (with a gap for a step) when it matches several
    let mut place = |parts: &[String], step: Option<&JobStep>| -> Option<String> {
        let name = parts.join(".");
        let split = split_name(&name);
        let key = resolver.resolve(&split);
        if key.is_none() && resolver.is_ambiguous(&split) {
            if let Some(step) = step {
                let mut close: Vec<&String> = project_keys
                    .iter()
                    .filter(|k| same_table(&split_name(k), parts))
                    .collect();
                close.sort();
                close.truncate(4);
                diagnostics.push(PipelineDiagnostic::new(
                    name.clone(),
                    "job_destination_ambiguous",
                    format!(
                        "{} writes {name}, which matches {} tables of the project ({}); it was not joined to any (qualify the destination in the manifest, or set the job's project and dataset)",
                        step.label(),
                        close.len(),
                        close.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
                    ),
                ));
            }
            return None;
        }
        Some(key.unwrap_or(name))
    };
    for (index, script) in read.iter().enumerate() {
        for step in &script.steps {
            if let Some(key) = place(&step.destination, Some(step)) {
                entries
                    .entry(key)
                    .or_default()
                    .steps
                    .push((index, step.clone()));
            }
        }
        for (parts, scope) in &script.scopes {
            if let Some(key) = place(parts, None) {
                entries
                    .entry(key)
                    .or_default()
                    .scopes
                    .push((index, scope.clone()));
            }
        }
        // a table the history says the job wrote that no statement read here writes
        for written in &script.script.observed_writes {
            let parts = split_name(written);
            let covered = script
                .steps
                .iter()
                .any(|s| same_table(&s.destination, &parts))
                || script.scopes.iter().any(|(p, _)| same_table(p, &parts));
            if covered {
                continue;
            }
            if let Some(key) = place(&parts, None) {
                entries.entry(key).or_default().observed.push(index);
            }
        }
    }
    // A partial destination no project table has, and a qualified one that ends the same way,
    // are one table.
    let full = TargetResolver::new(
        entries
            .keys()
            .filter(|k| {
                !pipeline.models.contains_key(*k)
                    && !pipeline.sources.contains_key(*k)
                    && k.matches('.').count() == 2
            })
            .cloned(),
    );
    let partial: Vec<String> = entries
        .keys()
        .filter(|k| {
            k.matches('.').count() < 2
                && !pipeline.models.contains_key(*k)
                && !pipeline.sources.contains_key(*k)
        })
        .cloned()
        .collect();
    for key in partial {
        if let Some(other) = full.resolve(&split_name(&key)) {
            if other != key {
                let moved = entries.remove(&key).unwrap_or_default();
                entries.entry(other).or_default().absorb(moved);
            }
        }
    }
    let mut out = pipeline.clone();
    for (table, columns) in declared_columns {
        out.script_columns.entry(table).or_insert(columns);
    }
    let mut added = 0usize;
    for (key, entry) in &entries {
        let parts = split_name(key);
        let declared = read.iter().find_map(|r| {
            r.declared
                .iter()
                .find(|(table, _)| same_table(table, &parts))
                .map(|(_, columns)| columns.clone())
        });
        // the writers whose statements were read, each with its own row-scope statements
        let mut writers: Vec<TableWriter> = Vec::new();
        for (index, step) in &entry.steps {
            let scope: Vec<RowScope> = entry
                .scopes
                .iter()
                .filter(|(r, s)| {
                    r == index
                        && match s.kind {
                            RowScopeKind::Delete => true,
                            _ => {
                                s.statement == step.statement
                                    || step.statements.contains(&s.statement)
                            }
                        }
                })
                .map(|(_, s)| s.clone())
                .collect();
            writers.push(table_writer(read[*index].script, step, scope));
        }
        // a job that only removes rows of the table is a writer with no values
        let mut deleting: BTreeMap<usize, Vec<RowScope>> = BTreeMap::new();
        for (index, scope) in &entry.scopes {
            if scope.kind == RowScopeKind::Delete && !entry.steps.iter().any(|(r, _)| r == index) {
                deleting.entry(*index).or_default().push(scope.clone());
            }
        }
        for (index, scopes) in deleting {
            let script = read[index].script;
            writers.push(TableWriter {
                job_id: script.job_id.clone(),
                step: 0,
                statement: scopes[0].statement,
                statements: scopes
                    .iter()
                    .map(|s| s.statement)
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
                statement_kind: "delete".into(),
                origin: script.origin.clone(),
                path: script.path.clone(),
                runs: script.runs,
                first_run: script.first_run.clone(),
                last_run: script.last_run.clone(),
                last_end_time: script.last_end_time.clone(),
                sql: String::new(),
                row_scope: scopes,
            });
        }
        writers.sort_by(|a, b| {
            let rank = |w: &TableWriter| match w.statement_kind.as_str() {
                _ if !w.writes_values() => 2,
                "create_table" | "create_view" | "select" | "copy" | "clone" => 0,
                _ => 1,
            };
            (rank(a), std::cmp::Reverse(&a.last_run), &a.job_id, a.step).cmp(&(
                rank(b),
                std::cmp::Reverse(&b.last_run),
                &b.job_id,
                b.step,
            ))
        });
        let mut untraced: Vec<UntracedWriter> = Vec::new();
        let mut seen: HashSet<usize> = HashSet::new();
        for index in &entry.observed {
            if !seen.insert(*index) {
                continue;
            }
            let r = &read[*index];
            untraced.push(UntracedWriter {
                job_id: r.script.job_id.clone(),
                step: None,
                statement_kind: None,
                runs: r.script.runs,
                first_run: r.script.first_run.clone(),
                last_run: r.script.last_run.clone(),
                last_end_time: r.script.last_end_time.clone(),
                reason: r.gap,
                detail: untraced_detail(r.gap).into(),
            });
        }
        untraced.sort_by(|a, b| a.job_id.cmp(&b.job_id));
        if pipeline.models.contains_key(key) {
            if !entry.steps.is_empty() {
                let names = entry
                    .steps
                    .iter()
                    .take(4)
                    .map(|(_, s)| s.label())
                    .collect::<Vec<_>>()
                    .join("; ");
                diagnostics.push(PipelineDiagnostic::new(
                    key.clone(),
                    "job_writer_ambiguous",
                    format!(
                        "written by the project's own model and by {} loaded job step(s) ({names}); the model was kept",
                        entry.steps.len()
                    ),
                ));
            }
            let mut replaced: Vec<UntracedWriter> = writers
                .iter()
                .map(|w| {
                    UntracedWriter::from_writer(
                        w,
                        WriterGap::ProjectModel,
                        "a model of the project builds this table; the project's model was kept",
                    )
                })
                .collect();
            replaced.extend(untraced.into_iter().map(|mut u| {
                u.reason = WriterGap::ProjectModel;
                u.detail =
                    "a model of the project builds this table; the project's model was kept".into();
                u
            }));
            out.job_writers.insert(
                key.clone(),
                TableWriters {
                    table: key.clone(),
                    writers: Vec::new(),
                    untraced: replaced,
                    kept_model: Some(key.clone()),
                    declared_columns: declared,
                },
            );
            continue;
        }
        let valued: Vec<&TableWriter> = writers.iter().filter(|w| w.writes_values()).collect();
        if valued.len() > 1 {
            let names = valued
                .iter()
                .take(6)
                .map(|w| w.label())
                .collect::<Vec<_>>()
                .join("; ");
            let more = if valued.len() > 6 {
                format!(" and {} more", valued.len() - 6)
            } else {
                String::new()
            };
            diagnostics.push(PipelineDiagnostic::new(
                key.clone(),
                "job_writers_unioned",
                format!(
                    "written by {} loaded writers ({names}{more}); the table's lineage is the union of theirs, and each writer's own is in Pipeline::table_writers",
                    valued.len()
                ),
            ));
        }
        if !untraced.is_empty() {
            let names = untraced
                .iter()
                .take(6)
                .map(|u| format!("job {} ({})", u.job_id, u.reason.as_str()))
                .collect::<Vec<_>>()
                .join("; ");
            diagnostics.push(PipelineDiagnostic::new(
                key.clone(),
                "job_writer_untraced",
                format!(
                    "{} known writer(s) of this table could not be traced ({names}); its lineage leaves out what they write",
                    untraced.len()
                ),
            ));
        }
        if let Some(primary) = valued.first() {
            let target = pipeline.sources.get(key).cloned().unwrap_or_else(|| {
                let mut padded = vec![String::new(); 3usize.saturating_sub(parts.len())];
                padded.extend(parts.iter().cloned());
                Target::new(padded[0].clone(), padded[1].clone(), padded[2].clone())
            });
            let kind = if primary.statement_kind == "create_view" {
                ModelKind::View
            } else {
                ModelKind::Sql
            };
            let mut model = Model::new(target, kind, primary.sql.clone());
            if let Some(path) = &primary.path {
                model = model.with_path(path.clone());
            }
            model.job_id = Some(primary.job_id.clone());
            model.job_step = Some(primary.step);
            if let Some((_, step)) = entry
                .steps
                .iter()
                .find(|(_, s)| s.job_id == primary.job_id && s.step == primary.step)
            {
                model.job_statements = step.statements.clone();
                model.lifecycle = step.lifecycle;
            }
            out.models.insert(key.clone(), model);
            added += 1;
        }
        out.job_writers.insert(
            key.clone(),
            TableWriters {
                table: key.clone(),
                writers,
                untraced,
                kept_model: None,
                declared_columns: declared,
            },
        );
    }
    let written: Vec<Vec<String>> = entries.keys().map(|k| dataset_of(&split_name(k))).collect();
    for key in pipeline.sources.keys() {
        if entries.contains_key(key) || pipeline.models.contains_key(key) {
            continue;
        }
        let dataset = dataset_of(&split_name(key));
        if written.iter().any(|other| same_dataset(&dataset, other)) {
            let shown = split_name(key);
            diagnostics.push(PipelineDiagnostic::new(
                key.clone(),
                "job_writer_missing",
                format!(
                    "declared in {}, which the loaded jobs write, but no loaded job writes it; lineage stops at this table (load the job that builds it)",
                    shown[..shown.len().saturating_sub(1)].join(".")
                ),
            ));
        }
    }
    let note = format!(
        "loaded {added} job step(s) from {} input(s): {}",
        jobs.len(),
        jobs.iter()
            .map(|s| s.source.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    diagnostics.push(PipelineDiagnostic::new("", "job_sql_loaded", note));
    out.diagnostics.extend(diagnostics);
    out.invalidate();
    out
}

/// One loaded script as [`with_jobs_and_procedures`] reads it.
struct ReadScript<'s> {
    script: &'s JobScript,
    steps: Vec<JobStep>,
    /// Row-scope statements, with the table each changes (qualified).
    scopes: Vec<(Vec<String>, crate::writers::RowScope)>,
    /// Why a table the job history says the script wrote has no step.
    gap: crate::writers::WriterGap,
    /// Tables a `CREATE TABLE t (...)` of the script declares, with their columns.
    declared: Vec<(Vec<String>, Vec<String>)>,
}

/// The row-scope conditions of a script's `DELETE` and `MERGE` statements, each with the table it
/// changes (qualified with the job's project and dataset).
fn qualified_scopes(
    script: &JobScript,
    scopes: &[ScopeStatement],
) -> Vec<(Vec<String>, crate::writers::RowScope)> {
    scopes
        .iter()
        .filter_map(|s| match &s.target {
            ScopeTarget::Table(parts) => Some((parts, s)),
            ScopeTarget::Outer(_) => None,
        })
        .flat_map(|(parts, s)| {
            let parts = qualified(parts, &script.project, &script.dataset);
            row_scopes(s.statement, &s.parsed)
                .into_iter()
                .map(move |scope| (parts.clone(), scope))
        })
        .collect()
}

/// The persistent tables loaded steps build (`CREATE TABLE ... AS SELECT`, a scheduled query's
/// destination, a copy or a view) whose query lists its output columns, or selects `*` only of
/// tables whose columns are known, keys in lower case. A `SELECT *` over one of them can be
/// expanded from the step's own output columns.
fn producer_tables(read: &[ReadScript], known: &KnownColumns) -> BTreeSet<String> {
    let mut pending: Vec<(String, Query)> = Vec::new();
    for step in read.iter().flat_map(|r| r.steps.iter()) {
        if step.lifecycle == TableLifecycle::Temporary
            || !matches!(
                step.statement_kind.as_str(),
                "create_table" | "create_view" | "select" | "copy" | "clone"
            )
        {
            continue;
        }
        let key = table_key(&step.destination);
        if known.lists(&step.destination) {
            continue;
        }
        if let Some(query) = analyse_script(&step.sql).final_query_with_temps() {
            pending.push((key, query));
        }
    }
    let mut found: BTreeSet<String> = BTreeSet::new();
    // a step that selects `*` of another step's table is listed once that table is
    loop {
        let before = found.len();
        pending.retain(|(key, query)| {
            if found.contains(key) {
                return false;
            }
            let lists = query.output_names().is_some() || {
                let ctes: BTreeSet<String> = query
                    .with
                    .iter()
                    .flat_map(|w| w.ctes.iter().map(|c| c.name.value.to_lowercase()))
                    .collect();
                let tables = query.referenced_tables();
                !tables.is_empty()
                    && tables.iter().all(|t| {
                        let parts = parts_of(t);
                        let name = table_key(&parts);
                        ctes.contains(&name) || found.contains(&name) || known.lists(&parts)
                    })
            };
            if lists {
                found.insert(key.clone());
            }
            !lists
        });
        if found.len() == before || pending.is_empty() {
            break;
        }
    }
    found
}

/// What the loaded scripts do to one table (indexes into the scripts read).
#[derive(Default)]
struct WriterEntry {
    steps: Vec<(usize, JobStep)>,
    scopes: Vec<(usize, crate::writers::RowScope)>,
    /// Scripts the job history says wrote the table, though no statement read here does.
    observed: Vec<usize>,
}

impl WriterEntry {
    fn absorb(&mut self, other: WriterEntry) {
        self.steps.extend(other.steps);
        self.scopes.extend(other.scopes);
        self.observed.extend(other.observed);
    }
}

fn table_writer(
    script: &JobScript,
    step: &JobStep,
    row_scope: Vec<crate::writers::RowScope>,
) -> TableWriter {
    TableWriter {
        job_id: step.job_id.clone(),
        step: step.step,
        statement: step.statement,
        statements: step.statements.clone(),
        statement_kind: step.statement_kind.clone(),
        origin: step.origin.clone(),
        path: step.path.clone(),
        runs: script.runs,
        first_run: script.first_run.clone(),
        last_run: script.last_run.clone(),
        last_end_time: script.last_end_time.clone(),
        sql: step.sql.clone(),
        row_scope,
    }
}

fn untraced_detail(gap: crate::writers::WriterGap) -> &'static str {
    use crate::writers::WriterGap;
    match gap {
        WriterGap::NoQueryText => "the job history shows the job wrote this table but has no query text for it",
        WriterGap::CallNotInlined => "the job history shows the job wrote this table through a CALL that was not inlined",
        WriterGap::DynamicSql => "the job history shows the job wrote this table through EXECUTE IMMEDIATE of SQL built at run time",
        WriterGap::SqlUnread => "the job history shows the job wrote this table, but its SQL could not be read",
        _ => "the job history shows the job wrote this table, but no statement of its SQL writes it",
    }
}

/// The column lists `CREATE TABLE t (a INT64, ...)` statements in the job scripts give permanent
/// tables, under the table name qualified by the job's project and dataset. A step's own SQL
/// keeps only what it needs, so a table's definition earlier in a script (or in another loaded
/// script) is kept here: a `*` over the table and an `INSERT` into it without a column list use
/// it, ahead of a warehouse schema snapshot. The first definition read wins.
fn script_columns(jobs: &[JobSet], out: &mut BTreeMap<String, Vec<String>>) {
    for script in jobs.iter().flat_map(|set| set.scripts.iter()) {
        if !script.text.to_ascii_uppercase().contains("CREATE") {
            continue;
        }
        let analysis = analyse_script(&script.text);
        for (table, columns) in &analysis.declared_columns {
            let mut parts = parts_of(table);
            if parts.is_empty() || columns.is_empty() {
                continue;
            }
            if parts.len() == 1 && !script.dataset.is_empty() {
                parts.insert(0, script.dataset.clone());
            }
            if parts.len() == 2 && !script.project.is_empty() {
                parts.insert(0, script.project.clone());
            }
            out.entry(parts.join("."))
                .or_insert_with(|| columns.clone());
        }
    }
}

/// Read every job input and join them to `pipeline`.
pub fn load_into(pipeline: &Pipeline, paths: &[PathBuf]) -> R<Pipeline> {
    if paths.is_empty() {
        return Ok(pipeline.clone());
    }
    let sets = paths.iter().map(load_job_sql).collect::<R<Vec<_>>>()?;
    Ok(with_jobs(pipeline, &sets))
}

/// [`load_into`] with stored procedures defined outside the job inputs (see
/// [`with_jobs_and_procedures`]).
pub fn load_into_with(
    pipeline: &Pipeline,
    paths: &[PathBuf],
    procedures: &ProcedureSet,
) -> R<Pipeline> {
    if paths.is_empty() {
        return Ok(pipeline.clone());
    }
    let sets = paths.iter().map(load_job_sql).collect::<R<Vec<_>>>()?;
    Ok(with_jobs_and_procedures(pipeline, &sets, procedures))
}

/// The files the job inputs are read from (manifest, scripts, history file), for a file watcher.
/// Only lists them: no script is read and nothing is checked.
pub fn job_files(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for path in paths {
        let manifest = if path.is_dir() {
            MANIFEST_NAMES
                .iter()
                .map(|n| path.join(n))
                .find(|p| p.is_file())
        } else {
            Some(path.clone())
        };
        let Some(manifest) = manifest else {
            continue;
        };
        found.push(manifest.clone());
        let suffix = manifest
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if !matches!(suffix.as_str(), "yaml" | "yml" | "json") || !manifest.is_file() {
            continue;
        }
        let Ok(raw) = kumosql_core::fs_paths::read_to_string(&manifest) else {
            continue;
        };
        let data: Option<Value> = if suffix == "json" {
            serde_json::from_str(&raw).ok()
        } else {
            serde_yaml::from_str::<serde_yaml::Value>(&raw)
                .ok()
                .and_then(|v| serde_json::to_value(v).ok())
        };
        let entries = data
            .as_ref()
            .and_then(|d| d.get("jobs"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for entry in entries {
            if let Some(script) = entry.get("script").and_then(Value::as_str) {
                if !script.trim().is_empty() {
                    if let Some(parent) = manifest.parent() {
                        found.push(parent.join(script.trim()));
                    }
                }
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_of_the_script_is_that_of_the_last_frame() {
        let line = |statistics: &str| {
            let job = format!(r#"[{{"job_id": "c", "query": "SELECT 1", {statistics}}}]"#);
            load_jobs_str(&job, "jobs.json", false).unwrap()[0].script_line
        };
        // the innermost frame comes first: a procedure called at line 9 of the script
        let frames =
            r#"{"stackFrames": [{"startLine": 2, "procedureId": "ops.p"}, {"startLine": 9}]}"#;
        assert_eq!(line(&format!(r#""script_statistics": {frames}"#)), Some(9));
        assert_eq!(
            line(&format!(
                r#""statistics": {{"scriptStatistics": {frames}}}"#
            )),
            Some(9)
        );
        // an export can hold the record as text, with numbers as text
        let text = serde_json::to_string(&frames.replace('9', "\"9\"")).unwrap();
        assert_eq!(line(&format!(r#""script_statistics": {text}"#)), Some(9));
        for none in [
            r#""script_statistics": null"#,
            r#""script_statistics": {"stackFrames": []}"#,
            r#""script_statistics": {"stackFrames": [{"startLine": 2, "procedureId": "ops.p"}]}"#,
            r#""script_statistics": {"stackFrames": [{"startLine": 0}]}"#,
            r#""script_statistics": "not json""#,
        ] {
            assert_eq!(line(none), None, "{none}");
        }
    }

    #[test]
    fn steps_are_read_from_the_script() {
        let mut script = JobScript::new(
            "daily",
            "CREATE TEMP TABLE staged AS SELECT id, amount FROM raw.orders;\n\
             DECLARE run_day DATE DEFAULT CURRENT_DATE();\n\
             CREATE OR REPLACE TABLE sandbox.orders_clean AS SELECT id, amount FROM staged WHERE amount > 0;\n\
             INSERT INTO orders_daily (id, total) SELECT id, SUM(amount) FROM sandbox.orders_clean GROUP BY id;\n",
        );
        script.project = "legacy".into();
        script.dataset = "sandbox".into();
        let (steps, problems) = script_steps(&script);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0].destination, ["legacy", "sandbox", "orders_clean"]);
        assert_eq!(steps[1].destination, ["legacy", "sandbox", "orders_daily"]);
        // the temporary table the first step reads is a step of its own, under a script-local key
        assert_eq!(steps[2].destination, ["legacy", "_script_daily", "staged"]);
        assert_eq!(steps[2].lifecycle, TableLifecycle::Temporary);
        assert_eq!(
            (steps[2].statement, steps[2].statements.clone()),
            (1, vec![1])
        );
        assert!(
            steps[2].sql.contains("CREATE TEMP TABLE staged"),
            "{}",
            steps[2].sql
        );
        assert!(
            steps[2].sql.ends_with("\n;SELECT * FROM staged"),
            "{}",
            steps[2].sql
        );
        // the first step reads it by that key and keeps the DECLARE, lines kept
        assert!(
            steps[0].sql.contains("legacy._script_daily.staged"),
            "{}",
            steps[0].sql
        );
        assert!(steps[0].sql.contains("DECLARE run_day"));
        assert!(!steps[0].sql.contains("CREATE TEMP TABLE"));
        assert_eq!(steps[0].sql.lines().count(), script.text.lines().count());
        assert!(!steps[0].sql.contains("orders_daily"));
        assert_eq!(steps[0].lifecycle, TableLifecycle::Persistent);
        // the second step qualifies its bare names with the job's project and dataset
        assert!(
            steps[1].sql.contains("legacy.sandbox.orders_daily"),
            "{}",
            steps[1].sql
        );
        assert!(!steps[1].sql.contains("CREATE TEMP TABLE"));
    }

    #[test]
    fn a_scheduled_select_needs_its_destination() {
        let script = JobScript::new("q", "SELECT 1 AS x");
        let (steps, problems) = script_steps(&script);
        assert!(steps.is_empty());
        assert!(problems[0].contains("give `destination`"));
        let mut with = JobScript::new("q", "SELECT 1 AS x");
        with.destination = "d.t".into();
        assert_eq!(script_steps(&with).0[0].destination, ["d", "t"]);
    }

    #[test]
    fn fingerprints_ignore_literals_and_case() {
        assert_eq!(
            fingerprint("select a from t where d = '2024-01-01' and n = 3"),
            fingerprint("SELECT a FROM t WHERE d = '2025-02-02' AND n = 7")
        );
        assert_ne!(
            fingerprint("SELECT a FROM t"),
            fingerprint("SELECT b FROM t")
        );
    }

    #[test]
    fn qualify_keeps_ctes_temps_and_lines() {
        let temps = BTreeSet::from(["tmp".to_string()]);
        let out = qualify_statement(
            "WITH c AS (SELECT * FROM orders)\nSELECT * FROM c JOIN tmp USING (id)",
            "p",
            "d",
            &temps,
        );
        assert!(out.contains("p.d.orders"), "{out}");
        assert!(!out.contains("p.d.c") && !out.contains("p.d.tmp"), "{out}");
        assert_eq!(out.matches('\n').count(), 1);
        assert_eq!(qualify_statement("SELECT 1", "", "", &temps), "SELECT 1");
    }

    // ---------------------------------------------------------------- streaming ingest

    fn history_row(
        id: &str,
        start: &str,
        end: &str,
        destination: &str,
        query: &str,
    ) -> serde_json::Value {
        serde_json::json!({
            "job_id": id,
            "project_id": "p",
            "start_time": start,
            "end_time": end,
            "statement_type": "SELECT",
            "destination_table": destination,
            "query": query,
        })
    }

    fn child(
        id: &str,
        parent: &str,
        at: &str,
        destination: &str,
        query: &str,
    ) -> serde_json::Value {
        serde_json::json!({
            "job_id": id,
            "parent_job_id": parent,
            "project_id": "p",
            "creation_time": at,
            "start_time": at,
            "end_time": at,
            "statement_type": "CREATE_TABLE_AS_SELECT",
            "destination_table": destination,
            "query": query,
        })
    }

    /// Rows with repeated scheduled runs, ties, rows with no id, scripts (also read from their
    /// children, nested and repeated), dry runs, failed jobs and jobs with no text.
    fn mixed_history() -> Vec<serde_json::Value> {
        let sales = |d: &str| format!("SELECT id FROM p.raw.orders WHERE d = '{d}'");
        let mut rows = vec![
            history_row(
                "a1",
                "2026-11-01T06:00:00Z",
                "2026-11-01T06:05:00Z",
                "p.mart.sales",
                &sales("2026-11-01"),
            ),
            history_row(
                "a3",
                "2026-11-03T06:00:00Z",
                "2026-11-03T06:07:00Z",
                "p.mart.sales",
                &sales("2026-11-03"),
            ),
            history_row(
                "a2",
                "2026-11-02T06:00:00Z",
                "2026-11-02T06:06:00Z",
                "p.mart.sales",
                &sales("2026-11-02"),
            ),
            // two runs that tie on every time: the larger job id is the latest
            history_row(
                "b2",
                "2026-11-01T01:00:00Z",
                "2026-11-01T01:01:00Z",
                "p.mart.tie",
                "SELECT 1 AS x",
            ),
            history_row(
                "b1",
                "2026-11-01T01:00:00Z",
                "2026-11-01T01:01:00Z",
                "p.mart.tie",
                "SELECT 1 AS x",
            ),
            // the same text for another destination is another writer
            history_row(
                "c1",
                "2026-11-01T02:00:00Z",
                "2026-11-01T02:01:00Z",
                "p.mart.other",
                "SELECT 1 AS x",
            ),
            serde_json::json!({"job_id": "d1", "dry_run": true, "query": "SELECT 9", "destination_table": "p.mart.dry"}),
            serde_json::json!({"job_id": "f1", "error_result": {"reason": "invalidQuery"}, "query": "SELECT 8", "destination_table": "p.mart.failed"}),
            serde_json::json!({"job_id": "u1", "statement_type": "INSERT", "destination_table": "p.mart.nt", "start_time": "2026-11-01T03:00:00Z"}),
            serde_json::json!({"job_id": "u2", "statement_type": "INSERT", "destination_table": "p.mart.nt", "start_time": "2026-11-02T03:00:00Z"}),
            serde_json::json!({"job_id": "u3", "statement_type": "INSERT", "destination_table": "p.mart.other_nt"}),
            serde_json::json!({"job_id": "n1", "query": ""}),
            serde_json::json!({"start_time": "2026-11-01T04:00:00Z", "statement_type": "SELECT", "destination_table": "p.mart.noid", "query": "SELECT 3 AS y"}),
            serde_json::json!({"start_time": "2026-11-02T04:00:00Z", "statement_type": "SELECT", "destination_table": "p.mart.noid", "query": "SELECT 3 AS y"}),
            serde_json::json!({"start_time": "2026-11-01T04:30:00Z", "statement_type": "SELECT", "destination_table": "p.mart.noid2", "query": "SELECT 4 AS y"}),
        ];
        // a script whose own text is the work, run twice
        for (run, day) in [("s1", "2026-11-01"), ("s2", "2026-11-02")] {
            rows.push(serde_json::json!({
                "job_id": run, "project_id": "p", "statement_type": "SCRIPT",
                "start_time": format!("{day}T05:00:00Z"), "end_time": format!("{day}T05:10:00Z"),
                "query": format!("CREATE OR REPLACE TABLE p.mart.s_out AS SELECT 1 AS a WHERE d = '{day}'"),
            }));
            rows.push(child(
                &format!("{run}c"),
                run,
                &format!("{day}T05:01:00Z"),
                "p.mart.s_out",
                "SELECT 1",
            ));
        }
        // a script that hides its work in a CALL: read from its children, run twice, one child
        // with children of its own
        for (run, day) in [("t1", "2026-11-01"), ("t2", "2026-11-02")] {
            rows.push(serde_json::json!({
                "job_id": run, "project_id": "p", "statement_type": "SCRIPT",
                "start_time": format!("{day}T07:00:00Z"), "end_time": format!("{day}T07:10:00Z"),
                "query": "CALL p.procs.build()",
            }));
            rows.push(child(
                &format!("{run}a"),
                run,
                &format!("{day}T07:01:00Z"),
                "p.mart.t_a",
                "CREATE OR REPLACE TABLE p.mart.t_a AS SELECT id FROM p.raw.orders",
            ));
            rows.push(child(
                &format!("{run}b"),
                run,
                &format!("{day}T07:02:00Z"),
                "p.mart.t_b",
                "CALL p.procs.inner()",
            ));
            rows.push(child(
                &format!("{run}b1"),
                &format!("{run}b"),
                &format!("{day}T07:03:00Z"),
                "p.mart.t_b",
                "CREATE OR REPLACE TABLE p.mart.t_b AS SELECT id FROM p.mart.t_a",
            ));
        }
        // child jobs whose parent has no row of its own
        rows.push(child(
            "o1",
            "orphan",
            "2026-11-01T08:00:00Z",
            "p.mart.orph",
            "CREATE OR REPLACE TABLE p.mart.orph AS SELECT 5 AS z",
        ));
        rows.push(child(
            "o2",
            "orphan",
            "2026-11-01T08:01:00Z",
            "p.mart.orph2",
            "CREATE OR REPLACE TABLE p.mart.orph2 AS SELECT z FROM p.mart.orph",
        ));
        rows
    }

    fn jsonl(rows: &[serde_json::Value]) -> String {
        rows.iter()
            .map(|r| r.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn csv_text(rows: &[serde_json::Value]) -> String {
        let columns = [
            "job_id",
            "parent_job_id",
            "project_id",
            "creation_time",
            "start_time",
            "end_time",
            "statement_type",
            "destination_table",
            "query",
            "dry_run",
            "error_result",
        ];
        let mut writer = csv::Writer::from_writer(Vec::new());
        writer.write_record(columns).unwrap();
        for row in rows {
            let cells: Vec<String> = columns
                .iter()
                .map(|c| match row.get(*c) {
                    Some(serde_json::Value::String(s)) => s.clone(),
                    Some(serde_json::Value::Null) | None => String::new(),
                    Some(other) => other.to_string(),
                })
                .collect();
            writer.write_record(&cells).unwrap();
        }
        String::from_utf8(writer.into_inner().unwrap()).unwrap()
    }

    fn reference(text: &str, source: &str, csv: bool) -> JobSet {
        let jobs = load_jobs_str(text, "reference", csv).unwrap();
        job_history_from_jobs(jobs, source.to_string(), Vec::new())
    }

    #[test]
    fn streaming_ingest_matches_the_in_memory_fold() {
        let rows = mixed_history();
        for (text, source, csv) in [
            (jsonl(&rows), "jobs.jsonl", false),
            (
                serde_json::Value::Array(rows.clone()).to_string(),
                "jobs.json",
                false,
            ),
            (csv_text(&rows), "jobs.csv", true),
        ] {
            let streamed = parse_job_history_str(&text, source).unwrap();
            assert_eq!(streamed, reference(&text, source, csv), "{source}");
            assert!(
                streamed.scripts.len() >= 8,
                "{source}: {}",
                streamed.scripts.len()
            );
        }
    }

    #[test]
    fn json_lines_and_json_arrays_and_csv_read_the_same_jobs() {
        let rows = mixed_history();
        let lines = parse_job_history_str(&jsonl(&rows), "jobs.jsonl").unwrap();
        let array = parse_job_history_str(
            &serde_json::Value::Array(rows.clone()).to_string(),
            "jobs.json",
        )
        .unwrap();
        let table = parse_job_history_str(&csv_text(&rows), "jobs.csv").unwrap();
        for other in [&array, &table] {
            assert_eq!(lines.scripts, other.scripts);
            assert_eq!(lines.unread, other.unread);
            assert_eq!(lines.summary, other.summary);
        }
    }

    #[test]
    fn a_file_is_read_as_a_stream_and_matches_the_text() {
        let rows = mixed_history();
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in [
            ("h.jsonl", jsonl(&rows)),
            (
                "h.json",
                serde_json::to_string_pretty(&serde_json::Value::Array(rows.clone())).unwrap(),
            ),
            ("h.csv", csv_text(&rows)),
            ("bom.jsonl", format!("\u{feff}{}", jsonl(&rows))),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, &text).unwrap();
            let from_file = read_job_history(&path).unwrap();
            let from_text = parse_job_history_str(&text, name).unwrap();
            assert_eq!(from_file.scripts, from_text.scripts, "{name}");
            assert_eq!(from_file.unread, from_text.unread, "{name}");
            assert_eq!(from_file.summary, from_text.summary, "{name}");
            assert_eq!(from_file.source, name);
            assert_eq!(from_file.paths, vec![path.clone()]);
        }
    }

    #[test]
    fn repeated_runs_keep_the_latest_run_and_count_them() {
        let set = parse_job_history_str(&jsonl(&mixed_history()), "jobs.jsonl").unwrap();
        let sales = set
            .scripts
            .iter()
            .find(|s| s.destination == "p.mart.sales")
            .unwrap();
        // however the rows are ordered, the latest start wins, with its id, text and end time
        assert_eq!(sales.job_id, "a3");
        assert_eq!(sales.runs, 3);
        assert!(sales.text.contains("2026-11-03"), "{}", sales.text);
        assert_eq!(
            sales.last_end_time.as_deref(),
            Some("2026-11-03T06:07:00.000000Z")
        );
        assert_eq!(
            sales.first_run.as_deref(),
            Some("2026-11-01T06:00:00.000000Z")
        );
        assert_eq!(
            sales.last_run.as_deref(),
            Some("2026-11-03T06:00:00.000000Z")
        );
        // a tie on every time is decided by the job id, not the row order
        let tie = set
            .scripts
            .iter()
            .find(|s| s.destination == "p.mart.tie")
            .unwrap();
        assert_eq!((tie.job_id.as_str(), tie.runs), ("b2", 2));
        // the same text written to another table is its own writer
        let other = set
            .scripts
            .iter()
            .find(|s| s.destination == "p.mart.other")
            .unwrap();
        assert_eq!((other.job_id.as_str(), other.runs), ("c1", 1));
        // jobs with no text fold by the tables they wrote
        let nt = set
            .unread
            .iter()
            .find(|s| s.observed_writes == ["p.mart.nt"])
            .unwrap();
        assert_eq!((nt.job_id.as_str(), nt.runs), ("u2", 2));
        assert_eq!(set.summary["dry_runs"], 1);
        assert_eq!(set.summary["failed"], 1);
        assert_eq!(set.summary["rows"], mixed_history().len());
    }

    #[test]
    fn the_fold_does_not_depend_on_row_order() {
        let mut rows: Vec<serde_json::Value> = mixed_history()
            .into_iter()
            .filter(|r| r.get("job_id").is_some())
            .collect();
        let forward = parse_job_history_str(&jsonl(&rows), "jobs.jsonl").unwrap();
        rows.reverse();
        let backward = parse_job_history_str(&jsonl(&rows), "jobs.jsonl").unwrap();
        assert_eq!(forward, backward);
        // and the order of equal writers' tied ids
        rows.rotate_left(7);
        assert_eq!(
            forward,
            parse_job_history_str(&jsonl(&rows), "jobs.jsonl").unwrap()
        );
    }

    #[test]
    fn rows_with_no_job_id_are_numbered_after_the_scripts() {
        let set = parse_job_history_str(&jsonl(&mixed_history()), "jobs.jsonl").unwrap();
        let noid: Vec<&JobScript> = set
            .scripts
            .iter()
            .filter(|s| s.destination.starts_with("p.mart.noid"))
            .collect();
        assert_eq!(noid.len(), 2);
        assert!(noid.iter().all(|s| s.job_id.starts_with("row")));
        // two runs of the first, folded
        assert_eq!(noid.iter().map(|s| s.runs).max(), Some(2));
    }

    #[test]
    fn scripts_are_read_from_their_rows_and_folded_across_runs() {
        let set = parse_job_history_str(&jsonl(&mixed_history()), "jobs.jsonl").unwrap();
        // a script's own text
        let own = set.scripts.iter().find(|s| s.job_id == "s2").unwrap();
        assert_eq!((own.runs, own.destination.as_str()), (2, ""));
        assert!(own.text.contains("s_out"));
        // a script read from its (nested) children
        let built = set.scripts.iter().find(|s| s.job_id == "t2").unwrap();
        assert_eq!(built.runs, 2);
        assert!(
            built.text.contains("p.mart.t_a") && built.text.contains("p.mart.t_b"),
            "{}",
            built.text
        );
        assert!(!built.text.contains("CALL"), "{}", built.text);
        assert_eq!(set.summary["scripts_from_child_jobs"], 2);
        // child jobs of a parent with no row of its own
        let orphan = set.scripts.iter().find(|s| s.job_id == "orphan").unwrap();
        assert!(orphan.text.contains("p.mart.orph2"), "{}", orphan.text);
    }

    #[test]
    fn a_bad_row_is_named_without_its_content() {
        for (text, source) in [
            (
                "{\"query\": \"SELECT secret_column FROM t\"}\nnot json at all",
                "jobs.jsonl",
            ),
            (
                "[{\"query\": \"SELECT secret_column FROM t\"}, 7]",
                "jobs.json",
            ),
            (
                "[{\"query\": \"SELECT secret_column FROM t\"},",
                "jobs.json",
            ),
            (
                "[1]\n{\"query\": \"SELECT secret_column FROM t\"}",
                "jobs.json",
            ),
        ] {
            let error = parse_job_history_str(text, source).unwrap_err();
            assert!(
                error.0.contains("is not a job-history export"),
                "{}",
                error.0
            );
            assert!(!error.0.contains("secret_column"), "{}", error.0);
        }
        assert!(parse_job_history_str("", "empty.jsonl")
            .unwrap()
            .scripts
            .is_empty());
        assert!(parse_job_history_str("[]", "empty.json")
            .unwrap()
            .scripts
            .is_empty());
        let missing = read_job_history("definitely-missing-history.jsonl").unwrap_err();
        assert!(missing.0.contains("cannot be read"), "{}", missing.0);
    }

    #[test]
    fn pretty_printed_json_wrapper_and_single_record_are_handled() {
        let wrapped = r#"{
  "rows": [
    {
      "job_id": "j1",
      "destination_table": "proj.ds.orders",
      "query": "SELECT id FROM proj.raw.orders"
    }
  ]
}"#;
        let records = read_records(wrapped, "jobs.json", "a job-history export", false).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["job_id"], "j1");

        let parsed = parse_job_history_str(wrapped, "jobs.json").unwrap();
        assert_eq!(parsed.scripts.len(), 1);

        let single = r#"{
  "job_id": "j2",
  "destination_table": "proj.ds.items",
  "query": "SELECT id FROM proj.raw.items"
}"#;
        let single_records =
            read_records(single, "single.json", "a job-history export", false).unwrap();
        assert_eq!(single_records.len(), 1);
        assert_eq!(single_records[0]["job_id"], "j2");

        let unknown_obj = "{\n  \"unexpected\": 123\n}";
        let err = read_records(unknown_obj, "bad.json", "a job-history export", false).unwrap_err();
        assert!(
            !err.0.contains("EOF while parsing"),
            "got misleading EOF error: {}",
            err.0
        );
        assert!(
            err.0.contains("rows") || err.0.contains("jobs"),
            "got unhelpful error: {}",
            err.0
        );
    }
}

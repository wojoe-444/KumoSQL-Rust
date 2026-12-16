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
//! script (the temporary tables it reads, `DECLARE` / `SET`, procedure definitions, the scalar
//! functions it calls, statements that cannot be read), with lines kept; a called SQL function is
//! traced through its body (see [`crate::udf_model`]). Unqualified table names take the job's project and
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
//! the call is not simple). Nothing here contacts BigQuery or writes anything.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use kumosql_sql::ast::{CopyKind, ObjectName, Statement, TableFactor, TableName};
use kumosql_sql::scripts::{
    analyse_script, lex, script_tree, split_script, token_reads, Disposition, NodeKind, ScriptNode,
    TokKind, MAX_PROCEDURE_DEPTH,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::pipeline::{Pipeline, TargetResolver};
use crate::procedures::{CallNotInlined, ProcedureSet};
use crate::types::{Model, ModelKind, PipelineDiagnostic, Target};
use crate::writers::TableWriter;

pub const MANIFEST_NAMES: [&str; 3] = ["jobs.yaml", "jobs.yml", "jobs.json"];
pub const MAX_MANIFEST_BYTES: u64 = 1_000_000;
pub const MAX_SCRIPT_BYTES: u64 = 2_000_000;
pub const MAX_JOBS: usize = 5_000;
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
pub struct JobSqlError(pub String);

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

#[derive(Default)]
struct Problems {
    found: Vec<String>,
}

impl Problems {
    fn add(&mut self, text: impl Into<String>) {
        self.found.push(text.into());
    }

    fn check(&self, where_: &str) -> R<()> {
        if self.found.is_empty() {
            return Ok(());
        }
        let shown: Vec<&str> = self
            .found
            .iter()
            .take(MAX_PROBLEMS)
            .map(String::as_str)
            .collect();
        let more = if self.found.len() > shown.len() {
            format!(" (and {} more)", self.found.len() - shown.len())
        } else {
            String::new()
        };
        Err(JobSqlError(format!("{where_}: {}{more}", shown.join("; "))))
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
        return Err(JobSqlError(format!(
            "job folder {}: no manifest ({}) was found in it",
            file_name(path),
            MANIFEST_NAMES.join(", ")
        )));
    }
    if !path.is_file() {
        return Err(JobSqlError(format!(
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
        _ => Err(JobSqlError(format!(
            "job SQL input {}: give a job folder, a jobs.yaml manifest or a job-history export (.json, .jsonl, .csv)",
            file_name(path)
        ))),
    }
}

fn read_text(path: &Path, what: &str, limit: u64) -> R<String> {
    let meta = std::fs::metadata(path)
        .map_err(|e| JobSqlError(format!("{what} cannot be read ({:?})", e.kind())))?;
    if meta.len() > limit {
        return Err(JobSqlError(format!(
            "{what} is larger than {} MB",
            limit / 1_000_000
        )));
    }
    let bytes = std::fs::read(path)
        .map_err(|e| JobSqlError(format!("{what} cannot be read ({:?})", e.kind())))?;
    let text =
        String::from_utf8(bytes).map_err(|_| JobSqlError(format!("{what} is not UTF-8 text")))?;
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
            problems.add(format!("{what} has an unknown key '{shown}'{hint}"));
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
        problems.add(format!(
            "{what} '{shown}' is not a table name (table, dataset.table or project.dataset.table)"
        ));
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
                problems.add(format!("{label} script {relative} is not a file"));
                return None;
            }
            match read_text(
                &script_path,
                &format!("{label} script {relative}"),
                MAX_SCRIPT_BYTES,
            ) {
                Err(e) => {
                    problems.add(e.0);
                    None
                }
                Ok(t) => {
                    files.push(script_path);
                    if t.trim().is_empty() {
                        problems.add(format!("{label} script {relative} is empty"));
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
        return Err(JobSqlError(format!(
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
    let data: Value = if is_json {
        match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(json_err) => {
                let yaml: serde_yaml::Value = serde_yaml::from_str(raw).map_err(|_| {
                    JobSqlError(format!(
                        "{where_} is not valid YAML or JSON: {}",
                        json_err.to_string().chars().take(120).collect::<String>()
                    ))
                })?;
                serde_json::to_value(yaml).map_err(|_| {
                    JobSqlError(format!(
                        "{where_} is not valid YAML or JSON: unsupported values"
                    ))
                })?
            }
        }
    } else {
        let yaml: serde_yaml::Value = serde_yaml::from_str(raw).map_err(|e| {
            JobSqlError(format!(
                "{where_} is not valid YAML or JSON: {}",
                e.to_string()
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(120)
                    .collect::<String>()
            ))
        })?;
        serde_json::to_value(yaml).map_err(|_| {
            JobSqlError(format!(
                "{where_} is not valid YAML or JSON: unsupported values"
            ))
        })?
    };
    let Some(top) = data.as_object() else {
        return Err(JobSqlError(format!(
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
        let mut label = format!("jobs[{}]", index + 1);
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
            scripts.push((label, script));
        }
    }
    // steps are checked once every script is read: a CALL may use a procedure another job defines
    let loaded = ProcedureSet::from_sql(scripts.iter().map(|(_, s)| s.text.as_str()));
    for (label, script) in &scripts {
        for problem in script_steps_with(script, &loaded).1 {
            problems.add(format!("{label}: {problem}"));
        }
    }
    let scripts: Vec<JobScript> = scripts.into_iter().map(|(_, s)| s).collect();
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
        }
    }
}

/// The rows of an exported job history: a JSON array, JSON lines, or CSV file.
pub fn load_jobs(path: &Path) -> R<Vec<ObservedJob>> {
    let where_ = format!("job history {}", file_name(path));
    let raw = std::fs::read(path)
        .map_err(|e| JobSqlError(format!("{where_} cannot be read ({:?})", e.kind())))?;
    let text = String::from_utf8(raw)
        .map_err(|_| JobSqlError(format!("{where_} cannot be read (UnicodeDecodeError)")))?;
    let csv = path
        .extension()
        .is_some_and(|e| e.to_string_lossy().eq_ignore_ascii_case("csv"));
    load_jobs_str(&text, &where_, csv)
}

fn load_jobs_str(text: &str, where_: &str, csv: bool) -> R<Vec<ObservedJob>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let bad = |e: String| {
        JobSqlError(format!(
            "{where_} is not a job-history export (JSON, JSON lines or CSV): {}",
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
    Ok(records.iter().map(ObservedJob::from_record).collect())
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
pub fn read_job_history(path: impl AsRef<Path>) -> R<JobSet> {
    let path = path.as_ref();
    let jobs = load_jobs(path)?;
    Ok(job_history_from_jobs(
        jobs,
        file_name(path),
        vec![path.to_path_buf()],
    ))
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
    let jobs = load_jobs_str(text, &where_, is_csv)?;
    Ok(job_history_from_jobs(jobs, source.to_string(), Vec::new()))
}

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
        let ran = statements_run(kids, &children);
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
                    *summary.get_mut("scripts_from_child_jobs").expect("key") += 1;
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
        let run = Run {
            id: parent_id.clone(),
            text,
            project,
            destination: String::new(),
            when,
            end,
            writes,
        };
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
    // jobs with no text fold by the tables they wrote: one writer that could not be read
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

/// Runs of one job folded into one script: the latest run's id and text, the run count, the
/// first and last run times, the latest run's end time and every table any run wrote.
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
}

/// What a script is read with: the procedures its `CALL`s may stand for, the procedures being
/// inlined now (outermost first) and the temporary tables of the script that calls this one.
#[derive(Debug, Clone, Default)]
struct Scope {
    procedures: ProcedureSet,
    stack: Vec<String>,
    outer_temps: BTreeSet<String>,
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
    };
    let mut body = JobScript::new(script.job_id.clone(), inlined.script);
    body.project = script.project.clone();
    body.dataset = script.dataset.clone();
    let (parsed, steps, _, gaps) = read_steps(&body, &inner);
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
    let (_, steps, problems, _) = read_steps(script, &top_scope(script, procedures));
    (steps, problems)
}

/// The `CALL`s of a script that were not inlined, each with its statement number and why.
pub fn script_call_gaps(script: &JobScript, procedures: &ProcedureSet) -> Vec<String> {
    read_steps(script, &top_scope(script, procedures)).3
}

fn top_scope(script: &JobScript, procedures: &ProcedureSet) -> Scope {
    let own = ProcedureSet::from_sql([script.text.as_str()]);
    Scope {
        procedures: own.with_fallback(procedures),
        ..Scope::default()
    }
}

/// The script read, its steps, its problems and its `CALL`s that were not inlined.
fn read_steps(
    script: &JobScript,
    scope: &Scope,
) -> (Script, Vec<JobStep>, Vec<String>, Vec<String>) {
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
    match &script.steps {
        None => {
            let mut number = 0u32;
            for leaf in &top {
                if let Some(call) = &leaf.call {
                    for (index, step) in call.steps.iter().enumerate() {
                        number += 1;
                        chosen.push((number, leaf.number, step.destination.clone(), Some(index)));
                    }
                    continue;
                }
                for written in &leaf.writes {
                    number += 1;
                    chosen.push((number, leaf.number, written.clone(), None));
                }
            }
            if let (false, Some(last)) = (script.destination.is_empty(), final_query) {
                chosen.push((number + 1, last, split_name(&script.destination), None));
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
        let (sql, kind) = match body {
            Some(inner) => (
                step_sql(script, &parsed, leaf, Some(&inner.sql)),
                inner.kind.as_str(),
            ),
            None if leaf.kind == "create_view" => (step_sql(script, &parsed, leaf, None), "view"),
            None => (step_sql(script, &parsed, leaf, None), "sql"),
        };
        let statement_kind = match body {
            Some(inner) => inner.statement_kind.clone(),
            None => leaf.kind.clone(),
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
        });
    }
    (parsed, steps, problems, gaps)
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

/// The script with every statement the step does not need blanked out (lines kept), and its table
/// names qualified. A step that is an inlined `CALL` has the call replaced by `BEGIN body END` on the
/// call's own lines, `body` being the SQL of the procedure body's step.
fn step_sql(script: &JobScript, parsed: &Script, step: &Leaf, body: Option<&str>) -> String {
    let text = &script.text;
    let before: Vec<&Leaf> = parsed
        .leaves
        .iter()
        .filter(|l| l.number < step.number && !l.in_procedure)
        .collect();
    let mut keep: BTreeSet<usize> = BTreeSet::from([step.number]);
    for leaf in &before {
        if CONTEXT.contains(&leaf.kind.as_str())
            || (OPAQUE.contains(&leaf.kind.as_str()) && leaf.writes.is_empty())
        {
            keep.insert(leaf.number);
        }
    }
    let mut needed: BTreeSet<String> = step.temp_reads.clone();
    let mut kept_blocks: BTreeSet<usize> = BTreeSet::new();
    let mut changed = true;
    while changed {
        changed = false;
        for leaf in &before {
            if !keep.contains(&leaf.number)
                && leaf.temp_writes.iter().any(|t| needed.contains(t))
                && leaf.writes.is_empty()
            {
                keep.insert(leaf.number);
                needed.extend(leaf.temp_reads.iter().cloned());
                changed = true;
            }
        }
        // Scalar function definitions a kept statement calls, so its lineage can model them.
        for leaf in &before {
            if !keep.contains(&leaf.number)
                && leaf.kind == "create_function"
                && called_by_kept(leaf, parsed, &keep, body)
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
                if block.temp_reads.iter().any(|t| !needed.contains(t)) {
                    needed.extend(block.temp_reads.iter().cloned());
                    changed = true;
                }
            }
        }
    }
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
    let calls_kept = keep
        .iter()
        .any(|n| *n != step.number && parsed.leaves[*n - 1].kind == "call");
    if !calls_kept {
        for (start, end) in &parsed.procedures {
            if !inside_blanked(*start) {
                edits.push((*start, *end, blank(slice(*start, *end))));
            }
        }
    }
    for index in &kept_blocks {
        for (start, end) in &parsed.blocks[*index].conditions {
            let q = qualify_statement(
                slice(*start, *end),
                &script.project,
                &script.dataset,
                &parsed.temps,
            );
            edits.push((*start, *end, q));
        }
    }
    for leaf in &parsed.leaves {
        if leaf.in_procedure || inside_blanked(leaf.start) {
            continue;
        }
        let original = slice(leaf.start, leaf.end);
        if let (true, Some(body)) = (leaf.number == step.number, body) {
            let block = format!("BEGIN\n{body}\nEND");
            edits.push((
                leaf.start,
                leaf.end,
                crate::procedures::fit_lines(&block, original),
            ));
        } else if keep.contains(&leaf.number) {
            let inlined = leaf.dynamic.as_deref().and_then(|sql| {
                inline_statement(
                    sql,
                    original,
                    &script.project,
                    &script.dataset,
                    &parsed.temps,
                )
            });
            edits.push((
                leaf.start,
                leaf.end,
                inlined.unwrap_or_else(|| {
                    qualify_statement(original, &script.project, &script.dataset, &parsed.temps)
                }),
            ));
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
    out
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
) -> Option<String> {
    let mut parsed = kumosql_sql::parse_statement(sql).ok()?;
    qualify_parsed(&mut parsed, project, dataset, temps);
    let printed = kumosql_sql::to_sql_compact(&parsed);
    if printed.contains('\n') || kumosql_sql::parse_statement(&printed).is_err() {
        return None;
    }
    Some(format!(
        "{printed}{}",
        "\n".repeat(original.matches('\n').count())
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
        *name = ObjectName(
            parts
                .into_iter()
                .map(kumosql_sql::ast::Ident::new)
                .collect(),
        );
    }
    changed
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
    if project.is_empty() && dataset.is_empty() {
        return statement.to_string();
    }
    let Ok(mut parsed) = kumosql_sql::parse_statement(statement) else {
        return statement.to_string();
    };
    if !qualify_parsed(&mut parsed, project, dataset, temps) {
        return statement.to_string();
    }
    let rewritten = kumosql_sql::to_sql_compact(&parsed);
    if kumosql_sql::parse_statement(&rewritten).is_err() {
        return statement.to_string(); // keep what the job wrote rather than a text that might not parse
    }
    let lines = statement.matches('\n').count();
    format!("{rewritten}{}", "\n".repeat(lines))
}

/// Completes partial table names in `parsed`; whether any changed.
fn qualify_parsed(
    parsed: &mut Statement,
    project: &str,
    dataset: &str,
    temps: &BTreeSet<String>,
) -> bool {
    if project.is_empty() && dataset.is_empty() {
        return false;
    }
    let mut changed = false;
    parsed.visit_tables_mut(&mut |factor, is_cte| {
        if is_cte {
            return;
        }
        if let TableFactor::Table { name, .. } = factor {
            if skip_table(&name.table_name(), temps) {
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

/// The `DELETE` and `MERGE` statements of a script as row-scope conditions on the tables they
/// change, each with the table as written (names completed with the job's project and dataset).
/// Statements inside procedure definitions and on temporary tables are left out.
fn row_scopes(script: &JobScript) -> Vec<(Vec<String>, crate::writers::RowScope)> {
    use crate::writers::{RowScope, RowScopeKind};
    use kumosql_sql::ast::{
        Expr, Join, JoinConstraint, JoinKind, MergeAction, MergeMatch, Query, Select, SelectItem,
        TableWithJoins, WildcardOptions,
    };
    let upper = script.text.to_ascii_uppercase();
    if !upper.contains("DELETE") && !upper.contains("MERGE") {
        return Vec::new();
    }
    let temps: BTreeSet<String> = analyse_script(&script.text)
        .temp_names
        .iter()
        .map(|n| n.to_lowercase())
        .collect();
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
    for (index, statement) in split_script(&script.text).into_iter().enumerate() {
        if !statement.in_procedure.is_empty() {
            continue;
        }
        let Ok(mut parsed) = kumosql_sql::parse_statement(&statement.text) else {
            continue;
        };
        if !matches!(parsed, Statement::Delete(_) | Statement::Merge(_)) {
            continue;
        }
        qualify_parsed(&mut parsed, &script.project, &script.dataset, &temps);
        let number = index + 1;
        match &parsed {
            Statement::Delete(delete) => {
                let table = delete.table.table_name();
                if is_temp_table(&table, &temps) {
                    continue;
                }
                let target = TableFactor::table(delete.table.clone(), delete.alias.clone());
                out.push((
                    parts_of(&table),
                    RowScope {
                        statement: number,
                        kind: RowScopeKind::Delete,
                        condition: delete
                            .selection
                            .as_ref()
                            .map(kumosql_sql::expr_to_sql)
                            .unwrap_or_else(|| "TRUE".into()),
                        probe: probe(target, None, delete.selection.as_ref()),
                    },
                ));
            }
            Statement::Merge(merge) => {
                let table = merge.target.table_name();
                if is_temp_table(&table, &temps) {
                    continue;
                }
                let target = TableFactor::table(merge.target.clone(), merge.target_alias.clone());
                out.push((
                    parts_of(&table),
                    RowScope {
                        statement: number,
                        kind: RowScopeKind::MergeMatch,
                        condition: kumosql_sql::expr_to_sql(&merge.on),
                        probe: probe(
                            target.clone(),
                            Some((JoinKind::Inner, merge.source.clone(), merge.on.clone())),
                            None,
                        ),
                    },
                ));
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
                    out.push((
                        parts_of(&table),
                        RowScope {
                            statement: number,
                            kind: RowScopeKind::MergeDelete,
                            condition: format!("WHEN {label}{extra} THEN DELETE"),
                            probe: probe(
                                target.clone(),
                                Some((join, merge.source.clone(), merge.on.clone())),
                                clause.condition.as_ref(),
                            ),
                        },
                    ));
                }
            }
            _ => {}
        }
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
    let mut diagnostics: Vec<PipelineDiagnostic> = Vec::new();
    // every script read: its steps, its row-scope statements, the tables its DDL declares, and
    // why a table the history says it wrote has no step
    let mut read: Vec<ReadScript> = Vec::new();
    for set in jobs {
        for script in &set.scripts {
            let (_, found, problems, gaps) = read_steps(script, &top_scope(script, &known));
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
                scopes: row_scopes(script)
                    .into_iter()
                    .map(|(parts, scope)| {
                        (qualified(&parts, &script.project, &script.dataset), scope)
                    })
                    .collect(),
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
    script_columns(jobs, &mut out.script_columns);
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
                            _ => s.statement == step.statement,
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
        let Ok(raw) = std::fs::read_to_string(&manifest) else {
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
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].destination, ["legacy", "sandbox", "orders_clean"]);
        assert_eq!(steps[1].destination, ["legacy", "sandbox", "orders_daily"]);
        // the first step keeps the temporary table it reads and the DECLARE, lines kept
        assert!(
            steps[0].sql.contains("CREATE TEMP TABLE staged"),
            "{}",
            steps[0].sql
        );
        assert_eq!(steps[0].sql.lines().count(), script.text.lines().count());
        assert!(!steps[0].sql.contains("orders_daily"));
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
}

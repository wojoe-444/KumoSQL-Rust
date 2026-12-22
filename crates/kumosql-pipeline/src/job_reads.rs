//! A staged table of what jobs read, compared with the lineage of the repository.
//!
//! Teams that already stage job lineage (one row per job, table and column read) can export that
//! table to CSV or JSON lines and give it here, with a column mapping that says which export column
//! holds the job id, the referenced table, the referenced column, the user, the time and,
//! optionally, the table the job wrote. [`read_job_reads`] reads such files and
//! [`compare_job_reads`] puts them against a loaded [`Pipeline`]. Nothing leaves the machine and
//! nothing is written.
//!
//! The comparison goes both ways, inside a window the caller names:
//!
//! * **reads the repository does not explain**: tables and columns jobs read that no model of the
//!   repository reads (`unknown_to_repository`: the repository does not know the table at all;
//!   `not_read_by_repository`: it is a model or source but no model reads it; for columns,
//!   `column_not_read_by_repository`);
//! * **repository edges no job exercised**: table edges (source to model) and column edges (source
//!   column to output column) of the repository's lineage that no job in the window read.
//!
//! Without a destination column a job proves only that its source was read, so an edge counts as
//! exercised when its source (table or column) was read at all (`by_source`). With one, the job
//! must also have written the edge's model (`by_destination`); a row with no destination matches
//! every model, since it cannot tell.
//!
//! User names are read only to count distinct users: they are never kept in output, errors or
//! `Debug` text. Output is sorted, holds no clock time and shows the window the caller gave.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::graph::reference_label;
use crate::job_sql::{normalize_timestamp, read_records, JobSqlError};
use crate::lineage_table::HistoryWindow;
use crate::pipeline::{split_reference, Pipeline};
use crate::types::LineageStatus;

type R<T> = std::result::Result<T, JobSqlError>;

/// How many examples a section lists unless the caller says otherwise.
pub const DEFAULT_EXAMPLES: usize = 10;
/// The most examples a section may list.
pub const MAX_EXAMPLES: usize = 1000;

/// The fields of a job-lineage row, in the order the mapping lists them.
pub const FIELDS: [&str; 6] = ["job_id", "table", "column", "user", "time", "destination"];

/// The export column each field is read from when the caller does not say.
pub const DEFAULT_COLUMNS: [(&str, &str); 6] = [
    ("job_id", "job_id"),
    ("table", "referenced_table"),
    ("column", "referenced_column"),
    ("user", "user_email"),
    ("time", "creation_time"),
    ("destination", "destination_table"),
];

/// Which export column holds each field. A field left `None` uses its default column
/// ([`DEFAULT_COLUMNS`]); a default column the file lacks leaves an optional field absent, while a
/// column the caller named and the file lacks is an error. `job_id` and `table` are required.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobReadMapping {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
}

impl JobReadMapping {
    /// The mapping from `field=COLUMN` pairs (`table=ref_table`). A field named twice, an unknown
    /// field or an empty column is refused.
    pub fn from_pairs<I, S>(pairs: I) -> R<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut mapping = JobReadMapping::default();
        for pair in pairs {
            let pair = pair.as_ref();
            let Some((field, column)) = pair.split_once('=') else {
                return Err(JobSqlError::new(
                    "a column mapping is written field=COLUMN (fields: job_id, table, column, user, time, destination)",
                ));
            };
            mapping.set(field.trim(), column.trim())?;
        }
        Ok(mapping)
    }

    /// Name the export column of one field.
    pub fn set(&mut self, field: &str, column: &str) -> R<()> {
        if column.is_empty() {
            return Err(JobSqlError::new(format!(
                "the column mapped to {} is empty",
                shown(field)
            )));
        }
        let slot = match field {
            "job_id" => &mut self.job_id,
            "table" => &mut self.table,
            "column" => &mut self.column,
            "user" => &mut self.user,
            "time" => &mut self.time,
            "destination" => &mut self.destination,
            _ => {
                return Err(JobSqlError::new(format!(
                    "{} is not a job-lineage field (fields: job_id, table, column, user, time, destination)",
                    shown(field)
                )));
            }
        };
        if slot.is_some() {
            return Err(JobSqlError::new(format!(
                "the field {field} is mapped twice"
            )));
        }
        *slot = Some(column.to_string());
        Ok(())
    }

    fn requested(&self, field: &str) -> Option<&str> {
        match field {
            "job_id" => self.job_id.as_deref(),
            "table" => self.table.as_deref(),
            "column" => self.column.as_deref(),
            "user" => self.user.as_deref(),
            "time" => self.time.as_deref(),
            _ => self.destination.as_deref(),
        }
    }
}

/// A field name in a message, cut short and without anything but plain characters.
fn shown(text: &str) -> String {
    let clean: String = text
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '-' | ' '))
        .take(40)
        .collect();
    format!("\"{clean}\"")
}

/// The export columns actually read, after the defaults and the file's header are applied. `None`:
/// the file has no such column.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ResolvedMapping {
    pub job_id: String,
    pub table: String,
    pub column: Option<String>,
    pub user: Option<String>,
    pub time: Option<String>,
    pub destination: Option<String>,
}

/// A user name that never prints.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Hidden(String);

impl fmt::Debug for Hidden {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<hidden>")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    job: String,
    table: String,
    column: Option<String>,
    user: Option<Hidden>,
    time: Option<String>,
    destination: Option<String>,
}

/// The rows of one or more job-lineage exports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobReads {
    rows: Vec<Row>,
    /// The file names read (no folders), sorted.
    pub sources: Vec<String>,
    /// `csv` or `jsonl`/`json`, one entry per kind read.
    pub formats: Vec<String>,
    /// The columns read in the first file.
    pub mapping: ResolvedMapping,
    /// Rows left out, by reason: `no_job_id`, `no_table`, `system_table`, `anonymous_table`.
    pub skipped: BTreeMap<String, usize>,
}

impl JobReads {
    /// Rows kept (one per job, table and column read).
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether no row was kept.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

/// Read job-lineage exports (CSV, JSON array or JSON lines; Parquet is not read). Each file is
/// mapped on its own header; the first file's resolved mapping is reported.
pub fn read_job_reads(paths: &[PathBuf], mapping: &JobReadMapping) -> R<JobReads> {
    if paths.is_empty() {
        return Err(JobSqlError::new("no job-lineage file given"));
    }
    let mut out = JobReads::default();
    let mut names = BTreeSet::new();
    let mut formats = BTreeSet::new();
    for (index, path) in paths.iter().enumerate() {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "job lineage".into());
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if matches!(ext.as_str(), "parquet" | "pq") {
            return Err(JobSqlError::new(format!(
                "{name}: Parquet is not read; export the table as CSV or JSON lines"
            )));
        }
        let raw = std::fs::read(path)
            .map_err(|e| JobSqlError::new(format!("{name} cannot be read ({:?})", e.kind())))?;
        let text = String::from_utf8(raw)
            .map_err(|_| JobSqlError::new(format!("{name} cannot be read (not UTF-8 text)")))?;
        let csv = ext == "csv";
        let (reads, kind) = parse_one(&text, &name, csv, mapping)?;
        formats.insert(kind.to_string());
        names.insert(name);
        if index == 0 {
            out.mapping = reads.mapping;
        }
        for (reason, count) in reads.skipped {
            *out.skipped.entry(reason).or_default() += count;
        }
        out.rows.extend(reads.rows);
    }
    out.sources = names.into_iter().collect();
    out.formats = formats.into_iter().collect();
    Ok(out)
}

/// Read one job-lineage export from text (`csv`: the text is CSV, else JSON or JSON lines).
/// `source` names it in errors.
pub fn parse_job_reads(
    text: &str,
    source: &str,
    csv: bool,
    mapping: &JobReadMapping,
) -> R<JobReads> {
    let (mut reads, kind) = parse_one(text, source, csv, mapping)?;
    reads.sources = vec![source.to_string()];
    reads.formats = vec![kind.to_string()];
    Ok(reads)
}

fn parse_one(
    text: &str,
    name: &str,
    csv: bool,
    mapping: &JobReadMapping,
) -> R<(JobReads, &'static str)> {
    let records = read_records(text, name, "a job-lineage export", csv)?;
    let resolved = resolve(&records, name, mapping)?;
    let mut reads = JobReads {
        mapping: resolved.clone(),
        ..JobReads::default()
    };
    for record in &records {
        let job = cell(record, &resolved.job_id)
            .map(scalar_text)
            .unwrap_or_default();
        if job.is_empty() {
            *reads.skipped.entry("no_job_id".into()).or_default() += 1;
            continue;
        }
        let tables: Vec<String> = match cell(record, &resolved.table) {
            Some(Value::Array(items)) => items.iter().filter_map(reference_label).collect(),
            Some(other) => reference_label(other).into_iter().collect(),
            None => Vec::new(),
        };
        if tables.is_empty() {
            *reads.skipped.entry("no_table".into()).or_default() += 1;
            continue;
        }
        let columns: Vec<Option<String>> =
            match resolved.column.as_deref().and_then(|c| cell(record, c)) {
                Some(Value::Array(items)) => {
                    let list: Vec<Option<String>> = items
                        .iter()
                        .map(scalar_text)
                        .filter(|c| !c.is_empty())
                        .map(|c| Some(column_name(&c)))
                        .collect();
                    if list.is_empty() {
                        vec![None]
                    } else {
                        list
                    }
                }
                Some(other) => {
                    let text = scalar_text(other);
                    vec![(!text.is_empty()).then(|| column_name(&text))]
                }
                None => vec![None],
            };
        let user = resolved
            .user
            .as_deref()
            .and_then(|c| cell(record, c))
            .map(scalar_text)
            .filter(|u| !u.is_empty())
            .map(Hidden);
        let time = resolved
            .time
            .as_deref()
            .and_then(|c| cell(record, c))
            .and_then(normalize_timestamp);
        let destination = resolved
            .destination
            .as_deref()
            .and_then(|c| cell(record, c))
            .and_then(reference_label)
            .map(|d| split_reference(&d).join("."))
            .filter(|d| !d.is_empty());
        for table in tables {
            let parts = split_reference(&table);
            if parts.is_empty() {
                *reads.skipped.entry("no_table".into()).or_default() += 1;
                continue;
            }
            if parts
                .iter()
                .any(|p| p.eq_ignore_ascii_case("INFORMATION_SCHEMA"))
            {
                *reads.skipped.entry("system_table".into()).or_default() += 1;
                continue;
            }
            if parts.len() >= 2 && parts[parts.len() - 2].starts_with('_') {
                *reads.skipped.entry("anonymous_table".into()).or_default() += 1;
                continue;
            }
            for column in &columns {
                reads.rows.push(Row {
                    job: job.clone(),
                    table: parts.join("."),
                    column: column.clone(),
                    user: user.clone(),
                    time: time.clone(),
                    destination: destination.clone(),
                });
            }
        }
    }
    let kind = if csv {
        "csv"
    } else if text
        .trim_start_matches('\u{feff}')
        .trim_start()
        .starts_with('[')
    {
        "json"
    } else {
        "jsonl"
    };
    Ok((reads, kind))
}

/// A struct path (`address.city`) is read as its top-level column.
fn column_name(text: &str) -> String {
    text.trim()
        .trim_matches('`')
        .split('.')
        .next()
        .unwrap_or("")
        .to_string()
}

fn scalar_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => String::new(),
    }
}

/// A record's value for a column name: the key itself, else a dotted path into nested objects.
/// Null and empty text count as absent.
fn cell<'a>(record: &'a Map<String, Value>, name: &str) -> Option<&'a Value> {
    let found = match record.get(name) {
        Some(v) => Some(v),
        None => {
            let (head, rest) = name.split_once('.')?;
            let mut value = record.get(head)?;
            for part in rest.split('.') {
                value = value.get(part)?;
            }
            Some(value)
        }
    };
    found.filter(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.trim().is_empty()))
}

fn resolve(
    records: &[Map<String, Value>],
    source: &str,
    mapping: &JobReadMapping,
) -> R<ResolvedMapping> {
    let keys: BTreeSet<&str> = records
        .iter()
        .flat_map(|r| r.keys().map(String::as_str))
        .collect();
    let mut found: BTreeMap<&str, Option<String>> = BTreeMap::new();
    for (field, default) in DEFAULT_COLUMNS {
        let requested = mapping.requested(field);
        let wanted = requested.unwrap_or(default);
        let mut hit: Option<String> = None;
        if keys.contains(wanted) {
            hit = Some(wanted.to_string());
        } else {
            let lower = wanted.to_ascii_lowercase();
            let matching: Vec<&&str> = keys
                .iter()
                .filter(|k| k.to_ascii_lowercase() == lower)
                .collect();
            match matching.len() {
                1 => hit = Some((*matching[0]).to_string()),
                0 => {
                    if wanted.contains('.') && records.iter().any(|r| cell(r, wanted).is_some()) {
                        hit = Some(wanted.to_string());
                    }
                }
                _ => {
                    return Err(JobSqlError::new(format!(
                        "{source}: the column {} matches several columns that differ only in case",
                        shown(wanted)
                    )));
                }
            }
        }
        if hit.is_none() && (requested.is_some() || matches!(field, "job_id" | "table")) {
            return Err(JobSqlError::new(format!(
                "{source}: the column {} (field {field}) is not in the export; name the right column with a mapping ({field}=COLUMN)",
                shown(wanted)
            )));
        }
        found.insert(field, hit);
    }
    let take = |field: &str| found.get(field).cloned().flatten();
    Ok(ResolvedMapping {
        job_id: take("job_id").unwrap_or_default(),
        table: take("table").unwrap_or_default(),
        column: take("column"),
        user: take("user"),
        time: take("time"),
        destination: take("destination"),
    })
}

// ------------------------------------------------------------------------ comparison

/// What to compare.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompareOptions {
    /// Only rows whose time falls in the window count (start inclusive, end exclusive). With a
    /// bound set, rows with no readable time are left out and counted.
    pub window: HistoryWindow,
    /// The most examples listed per section.
    pub examples: usize,
}

impl Default for CompareOptions {
    fn default() -> Self {
        CompareOptions {
            window: HistoryWindow::unbounded(),
            examples: DEFAULT_EXAMPLES,
        }
    }
}

/// The rows compared, counted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InputSummary {
    pub sources: Vec<String>,
    pub formats: Vec<String>,
    pub mapping: ResolvedMapping,
    pub rows: usize,
    pub rows_in_window: usize,
    pub rows_outside_window: usize,
    /// Rows with no readable time, left out because the window has a bound.
    pub rows_without_time: usize,
    pub skipped: BTreeMap<String, usize>,
    pub jobs: usize,
    /// Distinct users among the rows compared; `None` without a user column. Names are not kept.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distinct_users: Option<usize>,
    pub tables_read: usize,
    pub columns_read: usize,
}

/// A table a job read that the repository does not explain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TableFinding {
    pub table: String,
    /// `unknown_to_repository` or `not_read_by_repository`.
    pub kind: String,
    pub jobs: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub users: Option<usize>,
}

/// A column a job read that the repository does not explain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ColumnFinding {
    pub table: String,
    pub column: String,
    /// `column_not_read_by_repository`.
    pub kind: String,
    pub jobs: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub users: Option<usize>,
}

/// Findings of one kind of read, counted, with the first few.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Findings<T> {
    pub count: usize,
    pub by_kind: BTreeMap<String, usize>,
    /// Most jobs first, then by name; at most the example limit.
    pub examples: Vec<T>,
}

/// Reads of tables and columns that no model of the repository reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnexplainedReads {
    pub tables: Findings<TableFinding>,
    /// Whether the export has a column to compare (`mapping.column`).
    pub columns_compared: bool,
    pub columns: Findings<ColumnFinding>,
    /// Columns of explained tables left out because a model that reads the table could not be
    /// traced completely, so its column reads are not known.
    pub columns_unverifiable: usize,
}

/// A table edge of the repository: `model` reads `source`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct TableEdge {
    pub source: String,
    pub model: String,
}

/// A column edge of the repository: `model.column` is built from `source_table.source_column`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct ColumnEdge {
    pub source_table: String,
    pub source_column: String,
    pub model: String,
    pub column: String,
}

/// Edges of one kind, counted, with the first few that no job exercised.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EdgeCounts<T> {
    pub total: usize,
    pub exercised: usize,
    pub unexercised: usize,
    /// In name order; at most the example limit.
    pub examples: Vec<T>,
}

/// Repository edges, and which of them a job exercised in the window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnexercisedEdges {
    /// `by_source` (a job read the edge's source) or `by_destination` (and wrote its model).
    pub matching: String,
    pub tables: EdgeCounts<TableEdge>,
    pub columns_compared: bool,
    pub columns: EdgeCounts<ColumnEdge>,
}

/// The two directions of disagreement between a repository and the job-lineage table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JobLineageComparison {
    pub window: HistoryWindow,
    pub window_description: String,
    pub example_limit: usize,
    pub input: InputSummary,
    pub unexplained_reads: UnexplainedReads,
    pub unexercised_edges: UnexercisedEdges,
}

/// A table name as the repository knows it, and whether it does.
fn canonical(pipeline: &Pipeline, name: &str) -> (String, bool) {
    if let Some(key) = pipeline.resolve_observed(name) {
        return (key, true);
    }
    let mut parts = split_reference(name);
    // The default project (or any project, when the repository names none) is not part of the
    // name an unqualified read is compared by.
    if parts.len() == 3
        && (pipeline.default_project.is_empty()
            || parts[0].eq_ignore_ascii_case(&pipeline.default_project))
    {
        parts.remove(0);
    }
    let short = parts.join(".");
    if let Some(key) = pipeline.resolve_observed(&short) {
        return (key, true);
    }
    if parts.len() >= 2 {
        if let Some(key) = pipeline.resolve(&short) {
            return (key, true);
        }
    }
    (short, false)
}

fn lower(text: &str) -> String {
    text.to_lowercase()
}

#[derive(Default)]
struct Tally {
    jobs: BTreeSet<String>,
    users: BTreeSet<Hidden>,
}

fn rank<T, F: Fn(&T) -> (usize, String)>(mut items: Vec<T>, key: F, limit: usize) -> Vec<T> {
    items.sort_by(|a, b| {
        let (ja, na) = key(a);
        let (jb, nb) = key(b);
        jb.cmp(&ja).then(na.cmp(&nb))
    });
    items.truncate(limit);
    items
}

/// Compare the job reads with the repository's lineage.
pub fn compare_job_reads(
    pipeline: &Pipeline,
    reads: &JobReads,
    options: &CompareOptions,
) -> JobLineageComparison {
    let limit = options.examples.min(MAX_EXAMPLES);
    let bounded = options.window.is_bounded();
    let has_users = reads.mapping.user.is_some();
    let columns_present = reads.mapping.column.is_some();
    let by_destination = reads.mapping.destination.is_some();

    // The rows inside the window.
    let mut in_window: Vec<&Row> = Vec::new();
    let (mut outside, mut untimed) = (0usize, 0usize);
    for row in &reads.rows {
        match (&row.time, bounded) {
            (_, false) => in_window.push(row),
            (None, true) => untimed += 1,
            (Some(time), true) => {
                if options.window.contains(time) {
                    in_window.push(row);
                } else {
                    outside += 1;
                }
            }
        }
    }

    // What the repository reads.
    let mut display: BTreeMap<String, String> = BTreeMap::new();
    let mut shown_name = |name: &str| -> String {
        let key = lower(name);
        display
            .entry(key.clone())
            .or_insert_with(|| name.to_string());
        key
    };
    let mut table_edges: BTreeSet<(String, String)> = BTreeSet::new();
    let mut readers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (model, sources) in pipeline.table_reads() {
        let model_key = shown_name(&canonical(pipeline, &model).0);
        for source in sources {
            let source_key = shown_name(&canonical(pipeline, &source).0);
            if source_key != model_key {
                readers
                    .entry(source_key.clone())
                    .or_default()
                    .insert(model_key.clone());
                table_edges.insert((source_key, model_key.clone()));
            }
        }
    }
    let mut column_edges: BTreeSet<(String, String, String, String)> = BTreeSet::new();
    let mut read_columns: BTreeSet<(String, String)> = BTreeSet::new();
    for (out, sources) in pipeline.column_lineage() {
        let model_key = shown_name(&canonical(pipeline, &out.table).0);
        for source in sources {
            let table_key = shown_name(&canonical(pipeline, &source.table).0);
            let column = lower(&column_name(&source.column));
            read_columns.insert((table_key.clone(), column.clone()));
            column_edges.insert((table_key, column, model_key.clone(), lower(&out.column)));
        }
    }
    for consumed in pipeline.consumed_columns().values() {
        for source in consumed {
            let table_key = shown_name(&canonical(pipeline, &source.table).0);
            read_columns.insert((table_key, lower(&column_name(&source.column))));
        }
    }
    // Tables whose readers could not all be traced: their column reads are not fully known.
    let mut untraced_models: BTreeSet<String> = BTreeSet::new();
    for (model, _) in pipeline.table_reads() {
        if pipeline.model_query(&model).is_none() {
            untraced_models.insert(lower(&canonical(pipeline, &model).0));
        }
    }
    for (column, record) in pipeline.explain_lineage() {
        if record.status == LineageStatus::Unknown {
            untraced_models.insert(lower(&canonical(pipeline, &column.table).0));
        }
    }

    // What the jobs read.
    let mut table_tally: BTreeMap<String, Tally> = BTreeMap::new();
    let mut column_tally: BTreeMap<(String, String), Tally> = BTreeMap::new();
    let mut known: BTreeMap<String, bool> = BTreeMap::new();
    let mut written: BTreeMap<String, String> = BTreeMap::new();
    let mut jobs: BTreeSet<&str> = BTreeSet::new();
    let mut users: BTreeSet<&Hidden> = BTreeSet::new();
    // (table, destination) and (table, column, destination) read; destination None matches all.
    let mut table_reads: BTreeSet<(String, Option<String>)> = BTreeSet::new();
    let mut column_reads: BTreeSet<(String, String, Option<String>)> = BTreeSet::new();
    for row in &in_window {
        let (name, is_known) = canonical(pipeline, &row.table);
        let key = shown_name(&name);
        known.insert(key.clone(), is_known);
        written
            .entry(key.clone())
            .or_insert_with(|| row.table.clone());
        jobs.insert(&row.job);
        if let Some(user) = &row.user {
            users.insert(user);
        }
        let destination = row
            .destination
            .as_deref()
            .map(|d| lower(&canonical(pipeline, d).0));
        let tally = table_tally.entry(key.clone()).or_default();
        tally.jobs.insert(row.job.clone());
        if let Some(user) = &row.user {
            tally.users.insert(user.clone());
        }
        table_reads.insert((key.clone(), destination.clone()));
        if let Some(column) = &row.column {
            let column = lower(column);
            let tally = column_tally
                .entry((key.clone(), column.clone()))
                .or_default();
            tally.jobs.insert(row.job.clone());
            if let Some(user) = &row.user {
                tally.users.insert(user.clone());
            }
            column_reads.insert((key.clone(), column, destination));
        }
    }

    // A table the repository does not know is shown as the export wrote it.
    for (key, name) in written {
        if !known.get(&key).copied().unwrap_or(false) && !readers.contains_key(&key) {
            display.insert(key, name);
        }
    }

    // Reads the repository does not explain.
    let mut table_findings: Vec<TableFinding> = Vec::new();
    let mut by_kind: BTreeMap<String, usize> = BTreeMap::new();
    for (key, tally) in &table_tally {
        if readers.contains_key(key) {
            continue;
        }
        let kind = if known.get(key).copied().unwrap_or(false) {
            "not_read_by_repository"
        } else {
            "unknown_to_repository"
        };
        *by_kind.entry(kind.to_string()).or_default() += 1;
        table_findings.push(TableFinding {
            table: display.get(key).cloned().unwrap_or_else(|| key.clone()),
            kind: kind.to_string(),
            jobs: tally.jobs.len(),
            users: has_users.then_some(tally.users.len()),
        });
    }
    let table_count = table_findings.len();
    let table_examples = rank(table_findings, |f| (f.jobs, f.table.clone()), limit);

    let mut column_findings: Vec<ColumnFinding> = Vec::new();
    let mut column_kinds: BTreeMap<String, usize> = BTreeMap::new();
    let mut unverifiable = 0usize;
    for ((table, column), tally) in &column_tally {
        if !readers.contains_key(table) || read_columns.contains(&(table.clone(), column.clone())) {
            continue;
        }
        let incomplete = readers
            .get(table)
            .is_some_and(|models| models.iter().any(|m| untraced_models.contains(m)));
        if incomplete {
            unverifiable += 1;
            continue;
        }
        *column_kinds
            .entry("column_not_read_by_repository".into())
            .or_default() += 1;
        column_findings.push(ColumnFinding {
            table: display.get(table).cloned().unwrap_or_else(|| table.clone()),
            column: column.clone(),
            kind: "column_not_read_by_repository".into(),
            jobs: tally.jobs.len(),
            users: has_users.then_some(tally.users.len()),
        });
    }
    let column_count = column_findings.len();
    let column_examples = rank(
        column_findings,
        |f| (f.jobs, format!("{}.{}", f.table, f.column)),
        limit,
    );

    // Repository edges no job exercised.
    let table_hit = |source: &str, model: &str| {
        table_reads.contains(&(source.to_string(), Some(model.to_string())))
            || (if by_destination {
                table_reads.contains(&(source.to_string(), None))
            } else {
                table_reads.iter().any(|(t, _)| t == source)
            })
    };
    let mut table_edge_list: Vec<TableEdge> = Vec::new();
    let mut table_exercised = 0usize;
    for (source, model) in &table_edges {
        if table_hit(source, model) {
            table_exercised += 1;
        } else {
            table_edge_list.push(TableEdge {
                source: display
                    .get(source)
                    .cloned()
                    .unwrap_or_else(|| source.clone()),
                model: display.get(model).cloned().unwrap_or_else(|| model.clone()),
            });
        }
    }
    table_edge_list.sort();
    let table_unexercised = table_edge_list.len();
    table_edge_list.truncate(limit);

    let column_hit = |table: &str, column: &str, model: &str| {
        column_reads.contains(&(
            table.to_string(),
            column.to_string(),
            Some(model.to_string()),
        )) || (if by_destination {
            column_reads.contains(&(table.to_string(), column.to_string(), None))
        } else {
            column_reads
                .iter()
                .any(|(t, c, _)| t == table && c == column)
        })
    };
    let mut column_edge_list: Vec<ColumnEdge> = Vec::new();
    let mut column_exercised = 0usize;
    let mut column_total = 0usize;
    if columns_present {
        column_total = column_edges.len();
        for (table, column, model, out) in &column_edges {
            if column_hit(table, column, model) {
                column_exercised += 1;
            } else {
                column_edge_list.push(ColumnEdge {
                    source_table: display.get(table).cloned().unwrap_or_else(|| table.clone()),
                    source_column: column.clone(),
                    model: display.get(model).cloned().unwrap_or_else(|| model.clone()),
                    column: out.clone(),
                });
            }
        }
        column_edge_list.sort();
    }
    let column_unexercised = column_edge_list.len();
    column_edge_list.truncate(limit);

    let distinct_columns: BTreeSet<&(String, String)> = column_tally.keys().collect();
    JobLineageComparison {
        window: options.window.clone(),
        window_description: options.window.describe(),
        example_limit: limit,
        input: InputSummary {
            sources: reads.sources.clone(),
            formats: reads.formats.clone(),
            mapping: reads.mapping.clone(),
            rows: reads.rows.len(),
            rows_in_window: in_window.len(),
            rows_outside_window: outside,
            rows_without_time: untimed,
            skipped: reads.skipped.clone(),
            jobs: jobs.len(),
            distinct_users: has_users.then_some(users.len()),
            tables_read: table_tally.len(),
            columns_read: distinct_columns.len(),
        },
        unexplained_reads: UnexplainedReads {
            tables: Findings {
                count: table_count,
                by_kind,
                examples: table_examples,
            },
            columns_compared: columns_present,
            columns: Findings {
                count: column_count,
                by_kind: column_kinds,
                examples: column_examples,
            },
            columns_unverifiable: unverifiable,
        },
        unexercised_edges: UnexercisedEdges {
            matching: if by_destination {
                "by_destination"
            } else {
                "by_source"
            }
            .into(),
            tables: EdgeCounts {
                total: table_edges.len(),
                exercised: table_exercised,
                unexercised: table_unexercised,
                examples: table_edge_list,
            },
            columns_compared: columns_present,
            columns: EdgeCounts {
                total: column_total,
                exercised: column_exercised,
                unexercised: column_unexercised,
                examples: column_edge_list,
            },
        },
    }
}

/// The file name of a path, for output that must not hold folders.
pub fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

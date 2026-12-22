//! Consumers outside the project: BI workbooks, scheduled jobs and ad hoc warehouse readers.
//!
//! One format, `kumosql/usage/v1`, says who reads which tables and columns, when they were last
//! seen and how often. Every `--usage` input of KumoSQL is read into it:
//!
//! * a `kumosql/usage/v1` document (`{"consumers": [...]}`), the canonical form;
//! * flat rows, as CSV, JSON or JSON lines, with one row per consumer and table (`consumer`,
//!   `consumer_type`, `table`, `columns`, `last_seen`, `frequency`, and the aliases of
//!   [`CONSUMER_KEYS`] and friends);
//! * `INFORMATION_SCHEMA.JOBS`-style exports (rows with `referenced_tables` and/or `query`, and
//!   `user_email`, `creation_time`, `labels`): one consumer per principal, its tables from
//!   `referenced_tables` and its columns from the query text (never kept);
//! * a `kumosql/assets/v1` report of `kumosql assets` (workbooks and notebooks): one consumer per
//!   file, the tables it reads, columns unknown.
//!
//! A flat table usage file (`table_name,query_count,...`) is not a consumer export: [`parse`]
//! returns `None` for it and the table-level reader of `untangle` keeps it.
//!
//! Columns are `None` (unknown) unless the export or the query text names them; an unknown column
//! list always counts as "may read the changed column". Several rows of one consumer and table
//! merge: columns are united (unknown wins), frequencies add up, the latest time stays. Nothing
//! of a query's text leaves this module.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use crate::observed_usage::columns_read_sql;

/// The schema id of the canonical document.
pub const SCHEMA_ID: &str = "kumosql/usage/v1";
/// Rows read from one export; more is refused.
pub const MAX_ROWS: usize = 100_000;
/// Placeholder consumer of a row that names none.
pub const UNATTRIBUTED: &str = "(unattributed)";

/// Keys that name the consumer, in priority order, with the type each implies.
pub const CONSUMER_KEYS: &[(&str, &str)] = &[
    ("consumer", ""),
    ("consumer_name", ""),
    ("workbook", "bi_workbook"),
    ("dashboard", "dashboard"),
    ("report", "bi_workbook"),
    ("notebook", "notebook"),
    ("job_name", "scheduled_job"),
    ("user_email", ""),
    ("principal", ""),
    ("service_account", "service_account"),
    ("reader", ""),
    ("user", ""),
];
const TYPE_KEYS: &[&str] = &["consumer_type", "type", "kind"];
const TABLE_KEYS: &[&str] = &[
    "table",
    "table_name",
    "referenced_table",
    "target",
    "model",
    "model_name",
];
const TABLE_LIST_KEYS: &[&str] = &["tables", "referenced_tables", "reads"];
const COLUMN_KEYS: &[&str] = &["columns", "columns_read", "column_names", "fields"];
const SEEN_KEYS: &[&str] = &[
    "last_seen",
    "last_seen_at",
    "last_run",
    "last_run_time",
    "last_used",
    "creation_time",
    "start_time",
    "end_time",
];
const FREQUENCY_KEYS: &[&str] = &[
    "frequency",
    "runs",
    "run_count",
    "executions",
    "job_count",
    "views",
    "count",
];
const QUERY_KEYS: &[&str] = &["query", "query_text"];

/// The tables and columns one consumer reads from one table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsumerRead {
    /// As written in the export, without backticks.
    pub table: String,
    /// Lower-case column names, `*` for a star; `None` when the export does not say.
    pub columns: Option<BTreeSet<String>>,
    pub last_seen: Option<String>,
    pub frequency: Option<u64>,
}

/// One reader outside the project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Consumer {
    pub name: String,
    /// Lower-case snake case: `bi_workbook`, `dashboard`, `notebook`, `scheduled_query`,
    /// `scheduled_job`, `service_account`, `warehouse_reader` or whatever the export says.
    pub kind: String,
    pub reads: Vec<ConsumerRead>,
}

impl Consumer {
    /// The latest time any read was seen.
    pub fn last_seen(&self) -> Option<&str> {
        self.reads
            .iter()
            .filter_map(|r| r.last_seen.as_deref())
            .max()
    }
}

/// Every consumer of one or more exports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConsumerUsage {
    pub consumers: Vec<Consumer>,
    /// Rows or records read.
    pub rows_read: usize,
    /// Why records were left out, with how many. `invalid_frequency` counts the readers that were
    /// kept without their frequency, which is not a count.
    pub skipped: BTreeMap<String, usize>,
}

/// An export that cannot be read; the message never quotes the export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageFormatError(pub String);

impl std::fmt::Display for UsageFormatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UsageFormatError {}

fn bad(message: impl Into<String>) -> UsageFormatError {
    UsageFormatError(message.into())
}

/// The name a table is matched by: the last two dot-separated parts, lower case, without
/// backticks. The project part is ignored, so `proj.shop.orders` and `shop.orders` are one table.
pub fn table_key(name: &str) -> String {
    let cleaned = name.replace('`', "").replace(':', ".");
    let parts: Vec<&str> = cleaned
        .split('.')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    let tail = &parts[parts.len().saturating_sub(2)..];
    tail.join(".").to_lowercase()
}

fn kind_name(text: &str) -> String {
    text.trim()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect::<String>()
        .split('_')
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("_")
}

fn column_name(text: &str) -> String {
    text.replace('`', "").trim().to_lowercase()
}

// ------------------------------------------------------------------ building

#[derive(Default)]
struct Builder {
    consumers: BTreeMap<(String, String), BTreeMap<String, ConsumerRead>>,
    rows_read: usize,
    skipped: BTreeMap<String, usize>,
}

impl Builder {
    fn skip(&mut self, reason: &str) {
        *self.skipped.entry(reason.to_string()).or_default() += 1;
    }

    fn add(&mut self, name: &str, kind: &str, read: ConsumerRead) {
        let tables = self
            .consumers
            .entry((name.to_string(), kind.to_string()))
            .or_default();
        match tables.get_mut(&table_key(&read.table)) {
            None => {
                tables.insert(table_key(&read.table), read);
            }
            Some(have) => {
                have.columns = match (have.columns.take(), read.columns) {
                    (Some(mut a), Some(b)) => {
                        a.extend(b);
                        Some(a)
                    }
                    _ => None,
                };
                if read.last_seen > have.last_seen {
                    have.last_seen = read.last_seen;
                }
                have.frequency = match (have.frequency, read.frequency) {
                    (None, None) => None,
                    (a, b) => Some(a.unwrap_or(0).saturating_add(b.unwrap_or(0))),
                };
            }
        }
    }

    fn finish(self) -> ConsumerUsage {
        let mut consumers: Vec<Consumer> = self
            .consumers
            .into_iter()
            .map(|((name, kind), reads)| {
                let mut reads: Vec<ConsumerRead> = reads.into_values().collect();
                reads.sort_by_key(|a| table_key(&a.table));
                Consumer { name, kind, reads }
            })
            .collect();
        consumers.sort_by(|a, b| (&a.kind, &a.name).cmp(&(&b.kind, &b.name)));
        ConsumerUsage {
            consumers,
            rows_read: self.rows_read,
            skipped: self.skipped,
        }
    }
}

fn norm_key(key: &str) -> String {
    key.trim()
        .trim_start_matches('\u{feff}')
        .to_lowercase()
        .replace([' ', '-'], "_")
}

type Row = Map<String, Value>;

fn normalized(row: &Row) -> Row {
    let mut out = Row::new();
    let mut keys: Vec<&String> = row.keys().collect();
    keys.sort();
    for key in keys {
        out.entry(norm_key(key)).or_insert_with(|| row[key].clone());
    }
    out
}

fn present<'a>(row: &'a Row, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|k| {
        row.get(*k)
            .filter(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.trim().is_empty()))
    })
}

fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// A table named by a string, or by `{project_id, dataset_id, table_id}` / `{table, ...}`.
fn table_of(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => {
            let t = s.replace('`', "");
            let t = t.trim();
            (!t.is_empty()).then(|| t.to_string())
        }
        Value::Object(m) => {
            let m = normalized(m);
            if let Some(name) = present(&m, TABLE_KEYS).and_then(table_of) {
                return Some(name);
            }
            let part = |keys: &[&str]| {
                keys.iter()
                    .find_map(|k| m.get(*k).and_then(Value::as_str))
                    .unwrap_or("")
                    .trim()
                    .to_string()
            };
            let parts: Vec<String> = [
                part(&["project_id", "projectid", "project"]),
                part(&["dataset_id", "datasetid", "dataset"]),
                part(&["table_id", "tableid"]),
            ]
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect();
            (!parts.is_empty()).then(|| parts.join("."))
        }
        _ => None,
    }
}

/// The tables of a list value: a JSON array, JSON text of one, or text split on `;`, `|`, `,`.
fn tables_of(value: &Value) -> Vec<(String, Option<Value>)> {
    match value {
        Value::Array(items) => items
            .iter()
            .filter_map(|v| table_of(v).map(|t| (t, Some(v.clone()))))
            .collect(),
        Value::String(s) => {
            let t = s.trim();
            if t.starts_with('[') {
                if let Ok(parsed) = serde_json::from_str::<Value>(t) {
                    return tables_of(&parsed);
                }
            }
            t.split([';', '|', ','])
                .filter_map(|p| table_of(&Value::String(p.to_string())).map(|t| (t, None)))
                .collect()
        }
        other => table_of(other)
            .map(|t| (t, Some(other.clone())))
            .into_iter()
            .collect(),
    }
}

fn columns_of(value: &Value) -> Vec<String> {
    let items: Vec<String> = match value {
        Value::Array(items) => items.iter().filter_map(text_of).collect(),
        Value::String(s) => {
            let t = s.trim();
            if t.starts_with('[') {
                if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(t) {
                    return items
                        .iter()
                        .filter_map(text_of)
                        .map(|c| column_name(&c))
                        .collect();
                }
            }
            t.split([';', '|', ','])
                .map(str::to_string)
                .filter(|c| !c.trim().is_empty())
                .collect()
        }
        _ => Vec::new(),
    };
    items
        .iter()
        .map(|c| column_name(c))
        .filter(|c| !c.is_empty())
        .collect()
}

fn frequency_of(value: &Value) -> Result<Option<u64>, ()> {
    match value {
        Value::Null => Ok(None),
        Value::Number(n) => n
            .as_u64()
            .or_else(|| {
                n.as_f64()
                    .filter(|f| *f >= 0.0 && f.fract() == 0.0)
                    .map(|f| f as u64)
            })
            .map(Some)
            .ok_or(()),
        Value::String(s) if s.trim().is_empty() => Ok(None),
        Value::String(s) => s.trim().parse::<u64>().map(Some).map_err(|_| ()),
        _ => Err(()),
    }
}

fn seen_of(value: &Value) -> Option<String> {
    // a date alone is midnight UTC, so times from different exports compare as text
    if let Some(day) = value.as_str().map(str::trim) {
        if chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").is_ok() {
            return Some(format!("{day}T00:00:00.000000Z"));
        }
    }
    kumosql_pipeline::job_sql::normalize_timestamp(value)
}

fn is_write_role(detail: &Value) -> bool {
    let Some(m) = detail.as_object() else {
        return false;
    };
    let m = normalized(m);
    present(&m, &["role", "mode", "access"])
        .and_then(text_of)
        .is_some_and(|r| r.eq_ignore_ascii_case("write") || r.eq_ignore_ascii_case("writes"))
}

/// Add one flat row (or one canonical consumer, whose `reads` items carry the tables).
fn add_flat(builder: &mut Builder, row: &Row, parent: Option<(&str, &str)>) {
    let name_key = CONSUMER_KEYS
        .iter()
        .find(|(k, _)| present(row, &[k]).is_some());
    let name = name_key
        .and_then(|(k, _)| present(row, &[k]).and_then(text_of))
        .or_else(|| parent.map(|(n, _)| n.to_string()))
        .unwrap_or_else(|| UNATTRIBUTED.to_string());
    let kind = present(row, TYPE_KEYS)
        .and_then(text_of)
        .map(|k| kind_name(&k))
        .or_else(|| {
            name_key
                .map(|(_, implied)| *implied)
                .filter(|k| !k.is_empty())
                .map(str::to_string)
        })
        .or_else(|| parent.map(|(_, k)| k.to_string()))
        .unwrap_or_else(|| "other".to_string());
    let tables: Vec<(String, Option<Value>)> = if let Some(list) = present(row, TABLE_LIST_KEYS) {
        tables_of(list)
    } else if let Some(one) = present(row, TABLE_KEYS) {
        tables_of(one)
    } else {
        Vec::new()
    };
    if tables.is_empty() {
        builder.skip("no_table");
        return;
    }
    let seen = present(row, SEEN_KEYS).and_then(seen_of);
    let frequency = match present(row, FREQUENCY_KEYS).map(frequency_of) {
        None => None,
        Some(Ok(f)) => f,
        // whoever reads the table still reads it: only the count is unknown
        Some(Err(())) => {
            builder.skip("invalid_frequency");
            None
        }
    };
    let listed_columns = present(row, COLUMN_KEYS).map(columns_of);
    let single = tables.len() == 1;
    let mut added_any = false;
    let mut skipped_writes = 0usize;
    for (table, detail) in tables {
        if detail.as_ref().is_some_and(is_write_role) {
            skipped_writes += 1;
            continue;
        }
        // an object in a list carries its own columns, time and frequency
        let (own_columns, own_seen, own_frequency) =
            match detail.as_ref().and_then(Value::as_object) {
                Some(m) => {
                    let m = normalized(m);
                    (
                        present(&m, COLUMN_KEYS).map(columns_of),
                        present(&m, SEEN_KEYS).and_then(seen_of),
                        match present(&m, FREQUENCY_KEYS).map(frequency_of) {
                            Some(Ok(f)) => f,
                            Some(Err(())) => {
                                builder.skip("invalid_frequency");
                                None
                            }
                            None => None,
                        },
                    )
                }
                None => (None, None, None),
            };
        let columns = match (&own_columns, &listed_columns) {
            (Some(own), _) => Some(own.clone()),
            (None, Some(all)) if single => Some(all.clone()),
            (None, Some(all)) => {
                // several tables: only a column qualified by its table can be attributed
                let key = table_key(&table);
                let mine: Vec<String> = all
                    .iter()
                    .filter_map(|c| {
                        let (prefix, column) = c.rsplit_once('.')?;
                        (table_key(prefix) == key).then(|| column.to_string())
                    })
                    .collect();
                (!mine.is_empty()).then_some(mine)
            }
            (None, None) => None,
        };
        builder.add(
            &name,
            &kind,
            ConsumerRead {
                table,
                columns: columns.map(|c| c.into_iter().collect()),
                last_seen: own_seen.or_else(|| seen.clone()),
                frequency: own_frequency.or(frequency),
            },
        );
        added_any = true;
    }
    if !added_any && skipped_writes > 0 {
        builder.skip("writes");
    }
}

fn labels_mark_scheduled(value: &Value) -> bool {
    let text = match value {
        Value::String(s) => s.to_lowercase(),
        other => other.to_string().to_lowercase(),
    };
    text.contains("data_source_id") || text.contains("scheduled_query")
}

/// One `INFORMATION_SCHEMA.JOBS`-style row.
fn add_job(builder: &mut Builder, row: &Row) {
    let mut flat = row.clone();
    // an API job resource nests what the view has flat
    if let Some(tables) = row
        .get("statistics")
        .and_then(|s| s.get("query"))
        .and_then(|q| q.get("referencedTables"))
    {
        flat.entry("referenced_tables".to_string())
            .or_insert_with(|| tables.clone());
    }
    let job = kumosql_pipeline::job_sql::ObservedJob::from_record(&flat);
    if job.failed {
        builder.skip("failed_job");
        return;
    }
    if job.dry_run {
        builder.skip("dry_run");
        return;
    }
    if ["CREATE_VIEW", "ALTER_VIEW", "DROP_VIEW"].contains(&job.statement_type.as_str()) {
        builder.skip("view_definition");
        return;
    }
    let name_key = CONSUMER_KEYS
        .iter()
        .find(|(k, _)| present(&flat, &[k]).is_some());
    let name = name_key
        .and_then(|(k, _)| present(&flat, &[k]).and_then(text_of))
        .or_else(|| present(&flat, &["name"]).and_then(text_of))
        .unwrap_or_else(|| UNATTRIBUTED.to_string());
    let kind = present(&flat, TYPE_KEYS)
        .and_then(text_of)
        .map(|k| kind_name(&k))
        .or_else(|| {
            present(&flat, &["labels"])
                .filter(|l| labels_mark_scheduled(l))
                .map(|_| "scheduled_query".to_string())
        })
        .or_else(|| {
            name.to_lowercase()
                .ends_with(".gserviceaccount.com")
                .then(|| "service_account".to_string())
        })
        .or_else(|| {
            name_key
                .map(|(_, implied)| *implied)
                .filter(|k| !k.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "warehouse_reader".to_string());
    let raw_tables: Vec<(String, Option<Value>)> = present(&flat, &["referenced_tables"])
        .or_else(|| present(&flat, TABLE_LIST_KEYS))
        .map(tables_of)
        .unwrap_or_default();
    let mut referenced: Vec<String> = Vec::new();
    let mut table_details: BTreeMap<
        String,
        (Option<BTreeSet<String>>, Option<String>, Option<u64>),
    > = BTreeMap::new();
    let mut skipped_writes = 0usize;
    for (table, detail) in raw_tables {
        if detail.as_ref().is_some_and(is_write_role) {
            skipped_writes += 1;
            continue;
        }
        let (own_columns, own_seen, own_frequency) =
            match detail.as_ref().and_then(Value::as_object) {
                Some(m) => {
                    let m = normalized(m);
                    let freq = match present(&m, FREQUENCY_KEYS).map(frequency_of) {
                        Some(Ok(f)) => f,
                        Some(Err(())) => {
                            builder.skip("invalid_frequency");
                            None
                        }
                        None => None,
                    };
                    (
                        present(&m, COLUMN_KEYS).map(|c| columns_of(c).into_iter().collect()),
                        present(&m, SEEN_KEYS).and_then(seen_of),
                        freq,
                    )
                }
                None => (None, None, None),
            };
        let key = table_key(&table);
        match table_details.get_mut(&key) {
            None => {
                table_details.insert(key, (own_columns, own_seen, own_frequency));
                referenced.push(table);
            }
            Some((cols, seen, freq)) => {
                *cols = match (cols.take(), own_columns) {
                    (Some(mut a), Some(b)) => {
                        a.extend(b);
                        Some(a)
                    }
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                if own_seen > *seen {
                    *seen = own_seen;
                }
                *freq = match (*freq, own_frequency) {
                    (None, None) => None,
                    (a, b) => Some(a.unwrap_or(0).saturating_add(b.unwrap_or(0))),
                };
            }
        }
    }
    let parsed = if job.query.trim().is_empty() {
        None
    } else {
        columns_read_sql(&job.query).ok()
    };
    // columns by table key; a one-part name in the text belongs to the one referenced table that
    // ends with it
    let mut columns: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut tables: Vec<String> = referenced.clone();
    for (written, cols) in parsed.iter().flatten() {
        let mut key = table_key(written);
        if !key.contains('.') {
            let ends: Vec<&String> = referenced
                .iter()
                .filter(|r| table_key(r).rsplit('.').next() == Some(key.as_str()))
                .collect();
            if let [one] = ends.as_slice() {
                key = table_key(one);
            }
        }
        if !tables.iter().any(|t| table_key(t) == key) {
            tables.push(written.replace('`', ""));
        }
        columns
            .entry(key)
            .or_default()
            .extend(cols.iter().map(|c| column_name(c)));
    }
    if tables.is_empty() {
        if skipped_writes > 0 {
            builder.skip("writes");
        } else {
            builder.skip("no_tables");
        }
        return;
    }
    let seen = job
        .creation_time
        .clone()
        .or_else(|| job.start_time.clone())
        .or_else(|| present(&flat, SEEN_KEYS).and_then(seen_of));
    for table in tables {
        let key = table_key(&table);
        let parsed_cols = parsed
            .is_some()
            .then(|| columns.get(&key).cloned())
            .flatten();
        let (own_cols, own_seen, own_freq) = table_details.get(&key).cloned().unwrap_or_default();
        let merged_cols = match (parsed_cols, own_cols) {
            (Some(mut a), Some(b)) => {
                a.extend(b);
                Some(a)
            }
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        builder.add(
            &name,
            &kind,
            ConsumerRead {
                columns: merged_cols,
                table,
                last_seen: own_seen.or_else(|| seen.clone()),
                frequency: own_freq.or(Some(1)),
            },
        );
    }
}

fn is_job_row(row: &Row) -> bool {
    present(row, &["referenced_tables", "job_id", "jobid"]).is_some()
        || present(row, QUERY_KEYS).is_some()
        || row.contains_key("statistics")
}

fn is_consumer_row(row: &Row) -> bool {
    CONSUMER_KEYS
        .iter()
        .any(|(k, _)| row.contains_key(*k) && *k != "user")
        || row.contains_key("consumer_type")
        || COLUMN_KEYS.iter().any(|k| row.contains_key(*k))
        || row.contains_key("last_seen")
        || row.contains_key("frequency")
}

fn has_table_ref_key(row: &Row) -> bool {
    TABLE_KEYS.iter().any(|k| row.contains_key(*k))
        || TABLE_LIST_KEYS.iter().any(|k| row.contains_key(*k))
        || QUERY_KEYS.iter().any(|k| row.contains_key(*k))
        || row.contains_key("statistics")
}

/// Rows of text: a JSON array or document, JSON lines or CSV, paired with the top-level JSON
/// wrapper key when present (`rows`, `usage`, `jobs`, `data`, `consumers`, `dashboards`).
fn read_rows(text: &str) -> Result<(Option<&'static str>, Vec<Row>), UsageFormatError> {
    let clean = text.trim_start_matches('\u{feff}');
    let head = clean.trim_start();
    let objects = |items: Vec<Value>| -> Result<Vec<Row>, UsageFormatError> {
        items
            .into_iter()
            .map(|v| match v {
                Value::Object(m) => Ok(m),
                _ => Err(bad("a usage row is not an object")),
            })
            .collect()
    };
    if head.starts_with('[') {
        let items: Vec<Value> =
            serde_json::from_str(head).map_err(|_| bad("the usage input is not valid JSON"))?;
        return Ok((None, objects(items)?));
    }
    if head.starts_with('{') {
        return match serde_json::from_str::<Value>(head) {
            Ok(Value::Object(doc)) => {
                for key in ["rows", "usage", "jobs", "data", "consumers", "dashboards"] {
                    if let Some(Value::Array(items)) = doc.get(key) {
                        let mut rows = objects(items.clone())?;
                        if key == "dashboards" {
                            for row in &mut rows {
                                let norm = normalized(row);
                                let has_consumer =
                                    CONSUMER_KEYS.iter().any(|(k, _)| norm.contains_key(*k));
                                if !has_consumer {
                                    if let Some(name) = norm.get("name").cloned() {
                                        row.insert("consumer".to_string(), name);
                                    }
                                }
                                let has_type = TYPE_KEYS.iter().any(|k| norm.contains_key(*k));
                                if !has_type {
                                    row.insert(
                                        "consumer_type".to_string(),
                                        Value::String("dashboard".to_string()),
                                    );
                                }
                            }
                        }
                        return Ok((Some(key), rows));
                    }
                }
                Ok((None, vec![doc]))
            }
            Ok(_) => Err(bad("the usage input is not a JSON object or array")),
            Err(_) => {
                // JSON lines
                let items = head
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .map(|l| {
                        serde_json::from_str::<Value>(l)
                            .map_err(|_| bad("the usage input is not valid JSON or JSON lines"))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Ok((None, objects(items)?))
            }
        };
    }
    let mut reader = csv::ReaderBuilder::new()
        .flexible(true)
        .trim(csv::Trim::All)
        .from_reader(clean.as_bytes());
    let headers = reader
        .headers()
        .map_err(|_| bad("the usage CSV headers could not be read"))?
        .clone();
    let mut rows = Vec::new();
    for record in reader.records() {
        let record = record.map_err(|_| bad("a usage CSV row could not be read"))?;
        let mut map = Row::new();
        for (h, v) in headers.iter().zip(record.iter()) {
            map.insert(h.to_string(), Value::String(v.to_string()));
        }
        rows.push(map);
        if rows.len() > MAX_ROWS {
            break;
        }
    }
    Ok((None, rows))
}

fn from_assets(report: &Row) -> ConsumerUsage {
    let kind = match report.get("kind").and_then(Value::as_str) {
        Some("notebook") => "notebook",
        _ => "bi_workbook",
    };
    let mut builder = Builder::default();
    for reference in report
        .get("references")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        builder.rows_read += 1;
        if reference.get("relation").and_then(Value::as_str) == Some("writes") {
            builder.skip("writes");
            continue;
        }
        let (Some(table), Some(file)) = (
            reference.get("table").and_then(Value::as_str),
            reference.get("file").and_then(Value::as_str),
        ) else {
            builder.skip("no_table");
            continue;
        };
        builder.add(
            file,
            kind,
            ConsumerRead {
                table: table.to_string(),
                columns: None,
                last_seen: None,
                frequency: None,
            },
        );
    }
    builder.finish()
}

/// Read one export. `Ok(None)` means the text is a flat table usage file, not a consumer export.
pub fn parse(text: &str) -> Result<Option<ConsumerUsage>, UsageFormatError> {
    let (wrapper, rows) = read_rows(text)?;
    if rows.len() > MAX_ROWS {
        return Err(bad(format!(
            "the usage input exceeds the {MAX_ROWS}-row limit"
        )));
    }
    // an assets report is one document
    if let [only] = rows.as_slice() {
        if only.get("schema").and_then(Value::as_str) == Some("kumosql/assets/v1") {
            return Ok(Some(from_assets(only)));
        }
    }
    let rows: Vec<Row> = rows.iter().map(normalized).collect();
    let canonical = rows
        .iter()
        .any(|r| r.get("reads").is_some_and(Value::is_array) && !is_job_row(r));
    let shaped = rows.iter().any(|r| is_job_row(r) || is_consumer_row(r));
    if matches!(wrapper, Some("jobs" | "dashboards" | "consumers" | "data"))
        && !rows.is_empty()
        && !rows.iter().any(has_table_ref_key)
    {
        return Err(bad(format!(
            "the usage '{}' array is present, but none of its entries contain table references",
            wrapper.unwrap_or_default()
        )));
    }
    if !shaped && !canonical {
        return Ok(None);
    }
    let mut builder = Builder::default();
    for row in &rows {
        builder.rows_read += 1;
        if is_job_row(row) {
            add_job(&mut builder, row);
        } else {
            add_flat(&mut builder, row, None);
        }
    }
    Ok(Some(builder.finish()))
}

// ------------------------------------------------------------------ use

/// One external reader of a table, for [`ConsumerUsage::affected`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reader<'a> {
    pub consumer: &'a Consumer,
    pub read: &'a ConsumerRead,
}

impl ConsumerUsage {
    /// Merge another export into this one.
    pub fn merge(&mut self, other: ConsumerUsage) {
        let mut builder = Builder::default();
        for consumer in self.consumers.drain(..).chain(other.consumers) {
            for read in consumer.reads {
                builder.add(&consumer.name, &consumer.kind, read);
            }
        }
        let rows = self.rows_read + other.rows_read;
        let mut skipped = std::mem::take(&mut self.skipped);
        for (reason, n) in other.skipped {
            *skipped.entry(reason).or_default() += n;
        }
        *self = builder.finish();
        self.rows_read = rows;
        self.skipped = skipped;
    }

    /// Every table any consumer reads, as written.
    pub fn tables(&self) -> BTreeSet<String> {
        self.consumers
            .iter()
            .flat_map(|c| c.reads.iter().map(|r| r.table.clone()))
            .collect()
    }

    /// The consumers that read `table` (matched by [`table_key`]).
    pub fn readers_of(&self, table: &str) -> Vec<Reader<'_>> {
        let key = table_key(table);
        self.consumers
            .iter()
            .flat_map(|consumer| {
                consumer
                    .reads
                    .iter()
                    .filter(|r| table_key(&r.table) == key)
                    .map(move |read| Reader { consumer, read })
            })
            .collect()
    }

    /// The consumers of `table` that a change reaches, as JSON, sorted by type, name and table.
    ///
    /// `changed` limits the change to columns (lower case): a consumer is listed when it reads one
    /// of them, reads `*`, or does not say which columns it reads. `None` is a change to the whole
    /// table, listing every consumer. Each entry has `consumer`, `type`, `table`, `columns` (the
    /// columns it reads, absent when unknown), `columns_known`, `affected_columns` (for a column
    /// change, the changed columns it reads; `*` readers and unknown readers list none), and
    /// `last_seen` and `frequency` when known.
    pub fn affected(&self, table: &str, changed: Option<&BTreeSet<String>>) -> Vec<Value> {
        let mut out: Vec<Value> = Vec::new();
        for Reader { consumer, read } in self.readers_of(table) {
            let mut entry = json!({
                "consumer": consumer.name, "type": consumer.kind, "table": read.table,
                "columns_known": read.columns.is_some(),
            });
            if let Some(columns) = &read.columns {
                entry["columns"] = json!(columns);
            }
            if let (Some(changed), Some(columns)) = (changed, &read.columns) {
                let hit: Vec<&String> = columns.iter().filter(|c| changed.contains(*c)).collect();
                if hit.is_empty() && !columns.contains("*") {
                    continue;
                }
                if !hit.is_empty() {
                    entry["affected_columns"] = json!(hit);
                }
            }
            if let Some(seen) = &read.last_seen {
                entry["last_seen"] = json!(seen);
            }
            if let Some(f) = read.frequency {
                entry["frequency"] = json!(f);
            }
            out.push(entry);
        }
        out.sort_by_key(|e| {
            (
                e["type"].as_str().unwrap_or("").to_string(),
                e["consumer"].as_str().unwrap_or("").to_string(),
                e["table"].as_str().unwrap_or("").to_string(),
            )
        });
        out
    }

    /// The consumers that read tables `known` does not accept: reported, never dropped. One entry
    /// per consumer and table, in the shape of [`ConsumerUsage::affected`].
    pub fn unmatched(&self, known: impl Fn(&str) -> bool) -> Vec<Value> {
        let mut out = Vec::new();
        for consumer in &self.consumers {
            for read in consumer.reads.iter().filter(|r| !known(&r.table)) {
                out.extend(self.affected(&read.table, None).into_iter().filter(|e| {
                    e["consumer"] == json!(consumer.name) && e["type"] == json!(consumer.kind)
                }));
            }
        }
        out.dedup();
        out
    }

    /// The `kumosql/usage/v1` body: `consumers` and `rows`.
    pub fn to_json(&self) -> Value {
        let consumers: Vec<Value> = self
            .consumers
            .iter()
            .map(|c| {
                let reads: Vec<Value> = c
                    .reads
                    .iter()
                    .map(|r| {
                        let mut v = json!({"table": r.table});
                        if let Some(columns) = &r.columns {
                            v["columns"] = json!(columns);
                        }
                        if let Some(seen) = &r.last_seen {
                            v["last_seen"] = json!(seen);
                        }
                        if let Some(f) = r.frequency {
                            v["frequency"] = json!(f);
                        }
                        v
                    })
                    .collect();
                let mut v = json!({"consumer": c.name, "type": c.kind, "reads": reads});
                if let Some(seen) = c.last_seen() {
                    v["last_seen"] = json!(seen);
                }
                v
            })
            .collect();
        let used: usize = self.consumers.iter().map(|c| c.reads.len()).sum();
        json!({
            "consumers": consumers,
            "rows": {"read": self.rows_read, "tables_read": used, "skipped": self.skipped},
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_flat_usage_table_with_a_reads_count_is_not_a_consumer_export() {
        let text = r#"{"rows":[{"table":"sales_a","queries":12},{"table":"sales_b","reads":8,"dashboard_views":1}]}"#;
        assert!(parse(text).unwrap().is_none());
    }

    fn usage(text: &str) -> ConsumerUsage {
        parse(text).unwrap().expect("a consumer export")
    }

    #[test]
    fn flat_csv_rows_become_consumers_with_columns() {
        let u = usage(
            "consumer,consumer_type,table,columns,last_seen,frequency\n\
             Sales board,bi_workbook,shop.orders,\"amount;status\",2026-11-02,14\n\
             Sales board,bi_workbook,shop.customers,,2026-11-03,14\n\
             nightly_rollup,scheduled_job,Shop.Orders,order_id,2026-11-01 06:00:00 UTC,30\n",
        );
        assert_eq!(u.consumers.len(), 2);
        let board = u
            .consumers
            .iter()
            .find(|c| c.name == "Sales board")
            .unwrap();
        assert_eq!(board.kind, "bi_workbook");
        assert_eq!(board.reads.len(), 2);
        let orders = &board.reads[1];
        assert_eq!(orders.columns.as_ref().unwrap().len(), 2);
        // an empty column cell is unknown, not empty
        assert!(board.reads[0].columns.is_none());
        assert_eq!(board.last_seen(), Some("2026-11-03T00:00:00.000000Z"));
        // matched case-insensitively
        assert_eq!(u.readers_of("shop.orders").len(), 2);
        assert_eq!(u.readers_of("proj.shop.orders").len(), 2);
    }

    #[test]
    fn a_flat_table_usage_file_is_not_a_consumer_export() {
        assert!(parse("table_name,query_count\nshop.orders,4\n")
            .unwrap()
            .is_none());
        assert!(parse(r#"[{"table":"a","query_count":1}]"#)
            .unwrap()
            .is_none());
    }

    #[test]
    fn job_history_rows_give_one_consumer_per_principal_with_columns_from_the_query() {
        let u = usage(
            r#"[
              {"job_id":"j1","user_email":"ana@example.com","creation_time":"2026-11-01 06:00:00 UTC",
               "referenced_tables":[{"project_id":"p","dataset_id":"shop","table_id":"orders"}],
               "query":"SELECT order_id, SUM(amount) FROM shop.orders WHERE status = 'x' GROUP BY 1"},
              {"job_id":"j2","user_email":"ana@example.com","creation_time":"2026-11-05T00:00:00Z",
               "referenced_tables":["p.shop.orders"],"query":"SELECT region FROM shop.orders"},
              {"job_id":"j3","user_email":"etl@proj.iam.gserviceaccount.com",
               "referenced_tables":["p.shop.customers"],"query":""},
              {"job_id":"j4","user_email":"ana@example.com","dry_run":true,
               "referenced_tables":["p.shop.orders"]},
              {"job_id":"j5","user_email":"bo@example.com","error_result":"{\"reason\":\"x\"}",
               "referenced_tables":["p.shop.orders"]}
            ]"#,
        );
        assert_eq!(u.skipped["dry_run"], 1);
        assert_eq!(u.skipped["failed_job"], 1);
        let ana = u
            .consumers
            .iter()
            .find(|c| c.name == "ana@example.com")
            .unwrap();
        assert_eq!(ana.kind, "warehouse_reader");
        let read = &ana.reads[0];
        assert_eq!(read.frequency, Some(2));
        let columns: Vec<&str> = read
            .columns
            .as_ref()
            .unwrap()
            .iter()
            .map(String::as_str)
            .collect();
        assert_eq!(columns, ["amount", "order_id", "region", "status"]);
        assert_eq!(
            read.last_seen.as_deref(),
            Some("2026-11-05T00:00:00.000000Z")
        );
        let etl = u
            .consumers
            .iter()
            .find(|c| c.name.starts_with("etl@"))
            .unwrap();
        assert_eq!(etl.kind, "service_account");
        // no query text: the table is read, the columns are unknown
        assert!(etl.reads[0].columns.is_none());
    }

    #[test]
    fn unknown_columns_are_never_narrowed_away() {
        let u = usage(
            "consumer,table,columns\na,shop.orders,amount\nb,shop.orders,\nc,shop.orders,*\nd,shop.orders,status\n",
        );
        let changed: BTreeSet<String> = ["amount".to_string()].into();
        let who: Vec<String> = u
            .affected("shop.orders", Some(&changed))
            .iter()
            .map(|e| e["consumer"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(who, ["a", "b", "c"]);
        assert_eq!(u.affected("shop.orders", None).len(), 4);
    }

    #[test]
    fn an_assets_report_lists_workbooks_that_read_tables() {
        let u = usage(
            r#"{"schema":"kumosql/assets/v1","kind":"tableau","files":1,"unknown":[],
                "references":[
                 {"table":"reporting.dash_feed","relation":"reads","file":"sales.twb","actor":"A","origin":"parsed","confidence":"high"},
                 {"table":"reporting.out","relation":"writes","file":"sales.twb","actor":"A","origin":"parsed","confidence":"high"}]}"#,
        );
        assert_eq!(u.consumers.len(), 1);
        assert_eq!(u.consumers[0].kind, "bi_workbook");
        assert_eq!(u.consumers[0].reads.len(), 1);
        assert_eq!(u.skipped["writes"], 1);
    }

    #[test]
    fn the_canonical_document_round_trips() {
        let u = usage(
            "consumer,consumer_type,table,columns,frequency\nboard,dashboard,shop.orders,amount,3\n",
        );
        let body = u.to_json();
        let again = usage(&serde_json::to_string(&body).unwrap());
        assert_eq!(again.consumers, u.consumers);
    }

    #[test]
    fn unmatched_consumers_are_reported() {
        let u = usage("consumer,table\na,shop.orders\nb,legacy.gone\n");
        let missing = u.unmatched(|t| table_key(t) == "shop.orders");
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0]["consumer"], "b");
    }

    #[test]
    fn several_exports_merge() {
        let mut a = usage("consumer,table,columns,frequency\nx,shop.orders,amount,2\n");
        a.merge(usage(
            "consumer,table,columns,frequency\nx,shop.orders,status,3\n",
        ));
        assert_eq!(a.consumers.len(), 1);
        assert_eq!(a.consumers[0].reads[0].frequency, Some(5));
        assert_eq!(a.consumers[0].reads[0].columns.as_ref().unwrap().len(), 2);
    }

    #[test]
    fn a_bad_frequency_keeps_the_reader_and_says_so() {
        let u = usage("consumer,table,frequency\na,shop.orders,many\nb,shop.orders,2\n");
        assert_eq!(u.skipped["invalid_frequency"], 1);
        assert_eq!(u.consumers.len(), 2);
        assert_eq!(u.consumers[0].reads[0].frequency, None);
        assert_eq!(u.consumers[1].reads[0].frequency, Some(2));
    }

    #[test]
    fn job_rows_read_tables_list_and_filter_write_roles() {
        let u = usage(
            r#"{
              "jobs": [
                {
                  "job_id": "j1",
                  "name": "job_a",
                  "tables": [
                    {"table": "proj.ds.orders", "role": "read", "columns": ["order_id", "amount"]},
                    {"table": "proj.ds.summary", "role": "write", "columns": ["total"]},
                    "proj.ds.users"
                  ]
                },
                {
                  "job_id": "j2",
                  "name": "job_b",
                  "tables": [
                    {"table": "proj.ds.output", "role": "write"}
                  ]
                }
              ]
            }"#,
        );
        assert_eq!(u.consumers.len(), 1);
        assert_eq!(u.consumers[0].name, "job_a");
        assert_eq!(u.consumers[0].reads.len(), 2);
        assert!(u.readers_of("proj.ds.summary").is_empty());
        assert!(u.readers_of("proj.ds.output").is_empty());
        let orders = u.readers_of("proj.ds.orders");
        assert_eq!(orders.len(), 1);
        assert_eq!(
            orders[0].read.columns.as_ref().unwrap(),
            &BTreeSet::from(["amount".to_string(), "order_id".to_string()])
        );
        let users = u.readers_of("proj.ds.users");
        assert_eq!(users.len(), 1);
        assert!(users[0].read.columns.is_none());
        assert_eq!(u.skipped["writes"], 1);
    }

    #[test]
    fn dashboards_wrapper_produces_dashboard_consumers() {
        let u = usage(
            r#"{
              "dashboards": [
                {
                  "name": "exec_board",
                  "tables": [
                    {"table": "proj.ds.orders", "columns": ["amount"]},
                    "proj.ds.items"
                  ]
                }
              ]
            }"#,
        );
        assert_eq!(u.consumers.len(), 1);
        assert_eq!(u.consumers[0].name, "exec_board");
        assert_eq!(u.consumers[0].kind, "dashboard");
        assert_eq!(u.consumers[0].reads.len(), 2);
    }

    #[test]
    fn metadata_only_wrapper_arrays_report_missing_table_references() {
        for (wrapper, json) in [
            (
                "jobs",
                r#"{"jobs": [{"job_id": "j1", "schedule": "0 * * * *"}]}"#,
            ),
            (
                "jobs",
                r#"{"jobs": [{"id": "j1", "schedule": "0 * * * *"}]}"#,
            ),
            (
                "dashboards",
                r#"{"dashboards": [{"name": "exec_board", "owner": "analytics"}]}"#,
            ),
        ] {
            let err = parse(json).unwrap_err().to_string();
            assert!(
                err.contains(wrapper) && err.contains("table references"),
                "unexpected error for {json}: {err}"
            );
            assert!(!err.contains("j1") && !err.contains("exec_board"), "{err}");
        }
    }
}

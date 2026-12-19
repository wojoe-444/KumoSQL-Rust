//! User-defined data sources: a saved query whose result rows scopes and tag rules can use.
//!
//! A data source is a name, a type (today only `bigquery_sql`), one read-only query and an optional
//! cache lifetime in hours (the BigQuery query cache lifetime when unset). Populating it runs the
//! query through a caller-supplied [`QueryExecutor`] under the byte cap of
//! [`crate::scope_queries`] and keeps the rows in the data folder (`data-sources/<id>.json`) until
//! the lifetime is over. Expired, edited or other-context rows are deleted on access; a failed
//! refresh can use unexpired rows of the same query and context, flagged stale. Nothing runs
//! unless an executor is handed in.
//!
//! Each saved source is an `applies_to` domain of scopes (`source:<id>`), and its result columns are
//! rule fields. A source with a `full_name` column (`project.dataset.name`) is joined to objects, so
//! tag and catalog rules can use its other columns.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::scope_queries::{self, QueryExecutor, MAX_QUERY_CHARS};
use crate::util::{fold, quoted, sha256_hex};
use crate::workspace::Workspace;

pub const SECTION: &str = "data_sources";
pub const PREFIX: &str = "source:";
pub const MAX_SOURCES: usize = 50;
pub const MAX_ROWS: usize = 100_000;
pub const MAX_NAME: usize = 80;
pub const MAX_CACHE_HOURS: f64 = 24.0 * 365.0;
/// Source types: key, then the name shown in Settings.
pub const TYPES: &[(&str, &str)] = &[("bigquery_sql", "BigQuery SQL")];
pub const JOIN_FIELD: &str = "full_name";

static LOCK: Mutex<()> = Mutex::new(());

/// One saved data source.
#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub query: String,
    pub cache_hours: Option<f64>,
}

impl Source {
    pub fn domain(&self) -> String {
        format!("{PREFIX}{}", self.id)
    }

    pub fn to_json(&self) -> Value {
        json!({"id": self.id, "name": self.name, "type": self.kind, "query": self.query, "cache_hours": self.cache_hours})
    }
}

fn slug(name: &str) -> String {
    let re = Regex::new("[^a-z0-9]+").expect("valid regex");
    let text = re
        .replace_all(&fold(name), "-")
        .trim_matches('-')
        .to_string();
    let text: String = text.chars().take(60).collect();
    if text.is_empty() {
        "source".into()
    } else {
        text
    }
}

fn valid_id(id: &str) -> bool {
    Regex::new("^[a-z0-9][a-z0-9_-]{0,59}$")
        .expect("valid regex")
        .is_match(id)
}

/// Validate one JSON-shaped source (`id` optional).
pub fn parse_source(data: &Value) -> Result<Source, String> {
    let Some(map) = data.as_object() else {
        return Err("a data source must be an object".into());
    };
    let name = match map.get("name") {
        Some(Value::String(n)) if !n.trim().is_empty() && n.trim().chars().count() <= MAX_NAME => {
            n.trim().to_string()
        }
        _ => {
            return Err(format!(
                "a data source needs a name of up to {MAX_NAME} characters"
            ))
        }
    };
    let kind = match map.get("type") {
        None => "bigquery_sql".to_string(),
        Some(Value::String(k)) if TYPES.iter().any(|(t, _)| t == k) => k.clone(),
        Some(other) => {
            return Err(format!(
                "unknown data source type {}. Choose from: {}",
                match other {
                    Value::String(s) => quoted(s),
                    v => v.to_string(),
                },
                TYPES.iter().map(|(t, _)| *t).collect::<Vec<_>>().join(", ")
            ))
        }
    };
    let query = match map.get("query") {
        Some(Value::String(q)) if !q.trim().is_empty() => q,
        _ => return Err(format!("data source {} needs a query", quoted(&name))),
    };
    if query.chars().count() > MAX_QUERY_CHARS {
        return Err(format!(
            "the query can have at most {MAX_QUERY_CHARS} characters"
        ));
    }
    scope_queries::validate_query(query)?;
    let cache_hours = match map.get("cache_hours") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => match n.as_f64() {
            Some(h) if (0.0..=MAX_CACHE_HOURS).contains(&h) => Some(h),
            _ => {
                return Err(format!(
                    "cache_hours must be a number of hours from 0 to {MAX_CACHE_HOURS}"
                ))
            }
        },
        Some(_) => {
            return Err(format!(
                "cache_hours must be a number of hours from 0 to {MAX_CACHE_HOURS}"
            ))
        }
    };
    let id = match map.get("id") {
        None | Some(Value::Null) => slug(&name),
        Some(Value::String(id)) if valid_id(id) => id.clone(),
        Some(_) => return Err("a data source id uses lowercase letters, digits, - and _".into()),
    };
    Ok(Source {
        id,
        name,
        kind,
        query: query.trim().to_string(),
        cache_hours,
    })
}

// ---------------------------------------------------------------------------------- storage

/// The saved sources (a stored source that no longer parses is skipped, never run).
pub fn list_sources(ws: &Workspace) -> Vec<Source> {
    let stored = ws.section(SECTION, json!([]));
    let mut found: Vec<Source> = Vec::new();
    for item in stored.as_array().into_iter().flatten() {
        if let Ok(source) = parse_source(item) {
            if !found.iter().any(|s| s.id == source.id) {
                found.push(source);
            }
        }
    }
    found
}

pub fn get_source(ws: &Workspace, id: &str) -> Option<Source> {
    list_sources(ws).into_iter().find(|s| s.id == id)
}

pub fn source_for_domain(ws: &Workspace, domain: &str) -> Option<Source> {
    domain
        .strip_prefix(PREFIX)
        .and_then(|id| get_source(ws, id))
}

/// Replace the saved sources. A new source gets an id from its name; a removed one loses its rows
/// and its place in every scope's `applies_to` (a scope that would apply to nothing blocks it).
pub fn save_sources(ws: &Workspace, items: &Value) -> Result<Vec<Source>, String> {
    let Some(items) = items.as_array() else {
        return Err("data sources must be a list".into());
    };
    if items.len() > MAX_SOURCES {
        return Err(format!("at most {MAX_SOURCES} data sources can be saved"));
    }
    let parsed = items
        .iter()
        .map(parse_source)
        .collect::<Result<Vec<_>, _>>()?;
    let mut taken: Vec<String> = Vec::new();
    let mut sources = Vec::new();
    for source in parsed {
        let mut id = source.id.clone();
        let mut number = 1;
        while taken.contains(&id) {
            number += 1;
            id = format!("{}-{number}", source.id);
        }
        taken.push(id.clone());
        sources.push(Source { id, ..source });
    }
    let names: Vec<String> = sources.iter().map(|s| fold(&s.name)).collect();
    let mut unique = names.clone();
    unique.sort();
    unique.dedup();
    if unique.len() != names.len() {
        return Err("data source names must be unique".into());
    }
    let removed: Vec<Source> = list_sources(ws)
        .into_iter()
        .filter(|s| !taken.contains(&s.id))
        .collect();
    if !removed.is_empty() {
        crate::scopes::drop_domains(ws, &removed.iter().map(Source::domain).collect::<Vec<_>>())
            .map_err(|e| e.to_string())?;
    }
    ws.set_section(
        SECTION,
        Value::Array(sources.iter().map(Source::to_json).collect()),
    )?;
    for source in &removed {
        delete_rows(ws, &source.id);
    }
    Ok(sources)
}

// ---------------------------------------------------------------------------------- rows

/// The rows of a source, with when they were fetched.
#[derive(Debug, Clone, PartialEq)]
pub struct Table {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    pub fetched_at: f64,
    pub expires_at: f64,
    pub stale: bool,
    pub error: Option<String>,
    pub estimated_bytes: Option<u64>,
    pub bytes_billed: Option<u64>,
}

impl Table {
    /// Make an uncached table from column names and nullable cells. No query or clock is needed.
    pub fn from_rows(
        columns: impl IntoIterator<Item = impl Into<String>>,
        rows: impl IntoIterator<Item = impl IntoIterator<Item = Option<impl Into<String>>>>,
    ) -> Self {
        Self {
            columns: columns.into_iter().map(Into::into).collect(),
            rows: rows
                .into_iter()
                .map(|r| r.into_iter().map(|v| v.map(Into::into)).collect())
                .collect(),
            fetched_at: 0.0,
            expires_at: 0.0,
            stale: false,
            error: None,
            estimated_bytes: None,
            bytes_billed: None,
        }
    }

    /// Rows as flat records for rules.
    pub fn records(&self) -> Vec<Map<String, Value>> {
        self.rows
            .iter()
            .map(|row| {
                self.columns
                    .iter()
                    .zip(row)
                    .map(|(c, v)| (c.clone(), json!(v)))
                    .collect()
            })
            .collect()
    }

    pub fn status(&self, now: f64) -> Value {
        json!({
            "rows": self.rows.len(), "columns": self.columns, "fetched_at": self.fetched_at,
            "expires_at": self.expires_at, "expired": now >= self.expires_at, "stale": self.stale,
            "error": self.error, "bytes_billed": self.bytes_billed,
        })
    }
}

fn rows_dir(ws: &Workspace) -> Option<PathBuf> {
    ws.data_dir().map(|d| d.join("data-sources"))
}

fn rows_path(ws: &Workspace, id: &str) -> Option<PathBuf> {
    rows_dir(ws).map(|d| d.join(format!("{id}.json")))
}

fn delete_rows(ws: &Workspace, id: &str) {
    if let Some(path) = rows_path(ws, id) {
        let _ = kumosql_core::fs_paths::remove_file(path);
    }
}

fn query_hash(source: &Source) -> String {
    sha256_hex(&format!("{}\x1f{}", source.kind, source.query))
}

/// How long rows of `source` are kept, in seconds.
pub fn cache_seconds(ws: &Workspace, source: &Source) -> f64 {
    match source.cache_hours {
        Some(hours) => hours * 3600.0,
        None => ws.query_cache_seconds(),
    }
}

/// Remove legacy, expired and other-context rows, including those of removed sources.
fn prune_rows(ws: &Workspace, context: &str) {
    let Some(dir) = rows_dir(ws) else {
        return;
    };
    let Ok(listing) = kumosql_core::fs_paths::read_dir(&dir) else {
        return;
    };
    let now = ws.now();
    let sources: BTreeMap<String, Source> = list_sources(ws)
        .into_iter()
        .map(|s| (s.id.clone(), s))
        .collect();
    for item in listing.flatten() {
        let path = item.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let valid = crate::store::read_json(&path).is_some_and(|entry| {
            let at = entry.get("at").and_then(Value::as_f64);
            let expires = entry.get("expires_at").and_then(Value::as_f64);
            entry.get("context").and_then(Value::as_str) == Some(context)
                && at.is_some()
                && expires.is_some_and(|e| now < e)
                && sources.get(&stem).is_none_or(|source| {
                    entry.get("query").and_then(Value::as_str) == Some(&query_hash(source))
                        && at.is_some_and(|at| now < at + cache_seconds(ws, source))
                })
        });
        if !valid {
            let _ = kumosql_core::fs_paths::remove_file(&path);
        }
    }
}

fn stored(ws: &Workspace, source: &Source, context: &str) -> Option<Value> {
    scope_queries::validate_query(&source.query).ok()?;
    prune_rows(ws, context);
    let path = rows_path(ws, &source.id)?;
    let entry = crate::store::read_json(&path)?;
    let ok = entry.get("columns").is_some_and(Value::is_array)
        && entry.get("rows").is_some_and(Value::is_array)
        && entry.get("context").and_then(Value::as_str) == Some(context)
        && entry.get("query").and_then(Value::as_str) == Some(&query_hash(source))
        && entry
            .get("at")
            .and_then(Value::as_f64)
            .is_some_and(|at| ws.now() < at + cache_seconds(ws, source));
    if ok {
        Some(entry)
    } else {
        delete_rows(ws, &source.id);
        None
    }
}

fn table(
    ws: &Workspace,
    source: &Source,
    entry: &Value,
    stale: bool,
    error: Option<String>,
) -> Table {
    let at = entry.get("at").and_then(Value::as_f64).unwrap_or(0.0);
    let columns = entry
        .get("columns")
        .and_then(Value::as_array)
        .map(|c| {
            c.iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| v.to_string())
                })
                .collect()
        })
        .unwrap_or_default();
    let rows = entry
        .get("rows")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .map(|row| {
                    row.as_array()
                        .map(|cells| {
                            cells
                                .iter()
                                .map(|c| c.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default()
                })
                .collect()
        })
        .unwrap_or_default();
    Table {
        columns,
        rows,
        fetched_at: at,
        expires_at: at + cache_seconds(ws, source),
        stale,
        error,
        estimated_bytes: entry.get("estimated").and_then(Value::as_u64),
        bytes_billed: entry.get("billed").and_then(Value::as_u64),
    }
}

/// The unexpired rows of the current source and context, without running anything.
pub fn peek(ws: &Workspace, source: &Source) -> Option<Table> {
    let entry = stored(ws, source, ws.context())?;
    Some(table(ws, source, &entry, false, None))
}

/// The rows of `source`: the saved ones while fresh, else the query is run now with `executor`
/// (under the byte cap). Without an executor a cache miss is an error and nothing runs.
pub fn populate(
    ws: &Workspace,
    source: &Source,
    executor: Option<&dyn QueryExecutor>,
    refresh: bool,
) -> Result<Table, String> {
    scope_queries::validate_query(&source.query)?;
    let context = ws.context().to_string();
    let _held = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let entry = stored(ws, source, &context);
    if let Some(entry) = &entry {
        if !refresh {
            return Ok(table(ws, source, entry, false, None));
        }
    }
    let message = match executor {
        None => {
            "the rows are not saved and no query runner was given, so nothing was run".to_string()
        }
        Some(executor) => match executor.run(
            &source.query,
            scope_queries::get_settings(ws).max_bytes_billed,
            "data_source",
        ) {
            Ok(run) => {
                if run.columns.is_empty() {
                    return Err("the query returns no columns".into());
                }
                if run.rows.len() > MAX_ROWS {
                    return Err(format!(
                        "the query returns more than {MAX_ROWS} rows; narrow it"
                    ));
                }
                let now = ws.now();
                let fresh = json!({
                    "at": now, "query": query_hash(source), "columns": run.columns, "rows": run.rows,
                    "estimated": run.estimated_bytes, "billed": run.bytes_billed,
                    "context": context, "expires_at": now + cache_seconds(ws, source),
                });
                if cache_seconds(ws, source) > 0.0 && ws.context() == context {
                    if let Some(path) = rows_path(ws, &source.id) {
                        crate::store::write_json_atomic(&path, &fresh).map_err(|e| {
                            format!("could not save the rows to the data folder: {e}")
                        })?;
                    }
                }
                return Ok(table(ws, source, &fresh, false, None));
            }
            Err(error) => error,
        },
    };
    prune_rows(ws, ws.context());
    match entry {
        Some(entry)
            if ws.context() == context
                && entry
                    .get("at")
                    .and_then(Value::as_f64)
                    .is_some_and(|at| ws.now() < at + cache_seconds(ws, source)) =>
        {
            Ok(table(ws, source, &entry, true, Some(message)))
        }
        _ => Err(message),
    }
}

// ---------------------------------------------------------------------------------- use

/// The result columns of a populated source (none when not populated).
pub fn columns_of(ws: &Workspace, source: &Source) -> Vec<String> {
    peek(ws, source).map(|t| t.columns).unwrap_or_default()
}

/// `source:<id>` -> name, for every saved source.
pub fn domains(ws: &Workspace) -> IndexMap<String, String> {
    list_sources(ws)
        .into_iter()
        .map(|s| (s.domain(), s.name))
        .collect()
}

/// Result columns by `source:<id>` of every populated source.
pub fn field_columns(ws: &Workspace) -> IndexMap<String, Vec<String>> {
    list_sources(ws)
        .into_iter()
        .filter_map(|s| {
            let columns = columns_of(ws, &s);
            (!columns.is_empty()).then(|| (s.domain(), columns))
        })
        .collect()
}

/// The saved rows of `source` as flat records (nothing is run).
pub fn records(ws: &Workspace, source: &Source) -> Vec<Map<String, Value>> {
    peek(ws, source).map(|t| t.records()).unwrap_or_default()
}

/// Rows of every populated source with a `full_name` column, by lower-cased full name.
pub type JoinIndex = Vec<(String, BTreeMap<String, Vec<Map<String, Value>>>)>;

/// Build the join index once and pass it to [`extra_fields`] for many objects.
pub fn join_index(ws: &Workspace) -> JoinIndex {
    JoinedSources::saved(ws).index
}

/// Object joins and their schema. A column remains valid even if no rows matched.
#[derive(Debug, Clone, Default)]
pub struct JoinedSources {
    pub index: JoinIndex,
    pub columns: Vec<String>,
}

impl JoinedSources {
    /// Index caller-supplied tables in order, ignoring those without a full_name column.
    pub fn from_tables(tables: &[Table]) -> Self {
        let mut joined = Self::default();
        for table in tables {
            joined.add(table);
        }
        joined
    }

    pub(crate) fn saved(ws: &Workspace) -> Self {
        let mut joined = Self::default();
        for source in list_sources(ws) {
            if let Some(table) = peek(ws, &source) {
                joined.add(&table);
            }
        }
        joined
    }

    /// Add a table without rebuilding existing joins.
    pub fn add(&mut self, table: &Table) {
        let Some(key) = table
            .columns
            .iter()
            .find(|c| fold(c) == JOIN_FIELD)
            .cloned()
        else {
            return;
        };
        extend_joined_columns(&mut self.columns, &table.columns);
        let mut by_name: BTreeMap<String, Vec<Map<String, Value>>> = BTreeMap::new();
        for row in table.records() {
            if let Some(Value::String(name)) = row.get(&key) {
                if !name.is_empty() {
                    by_name
                        .entry(fold(name).replace('`', ""))
                        .or_default()
                        .push(row);
                }
            }
        }
        self.index.push((key, by_name));
    }

    /// Extra object fields available for tag and catalog validation.
    pub fn tag_fields(&self) -> Vec<String> {
        tag_fields_from(&self.columns)
    }
}

/// The source columns that join to object `full_name` and that `record` does not already have. A
/// column with several matching rows is a list (a rule matches when any element does).
pub fn extra_fields(
    index: &JoinIndex,
    full_name: &str,
    record: &Map<String, Value>,
) -> Map<String, Value> {
    let mut extra: IndexMap<String, Vec<Value>> = IndexMap::new();
    let wanted = fold(full_name).replace('`', "");
    for (key, by_name) in index {
        for row in by_name.get(&wanted).into_iter().flatten() {
            for (column, value) in row {
                if column == key || record.contains_key(column) || value.is_null() {
                    continue;
                }
                let seen = extra.entry(column.clone()).or_default();
                if !seen.contains(value) {
                    seen.push(value.clone());
                }
            }
        }
    }
    extra
        .into_iter()
        .map(|(column, mut values)| {
            let value = if values.len() == 1 {
                values.remove(0)
            } else {
                Value::Array(values)
            };
            (column, value)
        })
        .collect()
}

/// Every column of the sources joined to objects by `full_name` (the join column included).
pub fn joined_columns(ws: &Workspace) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for source in list_sources(ws) {
        extend_joined_columns(&mut found, &columns_of(ws, &source));
    }
    found
}

fn extend_joined_columns(found: &mut Vec<String>, columns: &[String]) {
    if columns.iter().any(|c| fold(c) == JOIN_FIELD) {
        for c in columns {
            crate::util::push_unique(found, c.clone());
        }
    }
}

fn tag_fields_from(columns: &[String]) -> Vec<String> {
    columns
        .iter()
        .filter(|c| fold(c) != JOIN_FIELD)
        .cloned()
        .collect()
}

/// Columns tag and catalog rules can use because their source is joined to objects.
pub fn tag_fields(ws: &Workspace) -> Vec<String> {
    tag_fields_from(&joined_columns(ws))
}

/// Each source with the state of its saved rows, for Settings.
pub fn describe(ws: &Workspace) -> Vec<Value> {
    list_sources(ws)
        .into_iter()
        .map(|source| {
            let mut item = source.to_json();
            item["domain"] = json!(source.domain());
            item["status"] = peek(ws, &source)
                .map(|t| t.status(ws.now()))
                .unwrap_or(Value::Null);
            item
        })
        .collect()
}

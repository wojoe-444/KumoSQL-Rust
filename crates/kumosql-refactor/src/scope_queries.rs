//! The scope condition "is returned by this SQL query" (`in_query`).
//!
//! `{"field": "user_email", "op": "in_query", "query": "SELECT ..."}` is true when the record's value
//! is among the values the query returns, so a team kept in a BigQuery table drives the scope.
//!
//! Running a query costs money, so it is guarded and cached:
//!
//! * the text must be exactly one read-only query ([`validate_query`]), checked before anything
//!   else, cache hits included;
//! * nothing runs unless the caller hands in a [`QueryExecutor`]; the BigQuery one
//!   ([`BigQueryExecutor`]) dry-runs first, refuses an estimate over the byte cap, and carries
//!   `maximumBytesBilled` and a job label on the real run, in the billing project chosen in Settings;
//! * values are kept in memory for the query cache lifetime (default 48 hours), bound to the
//!   workspace's execution context. The disk file `scope-query-cache.json` holds summaries only
//!   (counts and times, never SQL or values). A failed refresh can reuse an unexpired copy from
//!   the same context, flagged stale.
//!
//! The byte cap is this module's setting (`scope_queries.max_bytes_billed` in `state.json`); the
//! cache lifetime and billing project are the BigQuery settings.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::{json, Map, Value};

use crate::scopes::{self, ScopeError, ValueSource};
use crate::util::{fold, sha256_hex};
use crate::workspace::Workspace;

pub const SECTION: &str = "scope_queries";
pub use kumosql_bq::settings::{DEFAULT_MAX_BYTES_BILLED, MAX_BYTES_BILLED, MIN_BYTES_BILLED};
pub const MAX_VALUES: usize = 200_000;
pub const MAX_QUERY_CHARS: usize = 20_000;
pub const CACHE_FILE: &str = "scope-query-cache.json";

/// Exactly one read-only query, or the reason it is refused.
pub fn validate_query(sql: &str) -> Result<(), String> {
    if sql.chars().count() > MAX_QUERY_CHARS {
        return Err(format!(
            "the query can have at most {MAX_QUERY_CHARS} characters"
        ));
    }
    kumosql_sql::validate_readonly_query(sql).map_err(|e| e.to_string())
}

/// The byte cap for queries scopes, tag rules and data sources run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub max_bytes_billed: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            max_bytes_billed: DEFAULT_MAX_BYTES_BILLED,
        }
    }
}

impl Settings {
    pub fn to_json(&self) -> Value {
        json!({"max_bytes_billed": self.max_bytes_billed})
    }
}

/// Validate JSON-shaped settings.
pub fn parse_settings(data: &Value) -> Result<Settings, String> {
    let Some(map) = data.as_object() else {
        return Err("query settings must be an object".into());
    };
    let error = || {
        format!("max_bytes_billed must be a whole number of bytes from {MIN_BYTES_BILLED} (10 MB) to {MAX_BYTES_BILLED}")
    };
    match map.get("max_bytes_billed") {
        None => Ok(Settings::default()),
        Some(Value::Number(n)) => {
            let cap = n.as_u64().ok_or_else(error)?;
            if (MIN_BYTES_BILLED..=MAX_BYTES_BILLED).contains(&cap) {
                Ok(Settings {
                    max_bytes_billed: cap,
                })
            } else {
                Err(error())
            }
        }
        Some(_) => Err(error()),
    }
}

pub fn get_settings(ws: &Workspace) -> Settings {
    parse_settings(&ws.section(SECTION, json!({}))).unwrap_or_default()
}

pub fn save_settings(ws: &Workspace, data: &Value) -> Result<Settings, String> {
    let settings = parse_settings(data)?;
    ws.set_section(SECTION, settings.to_json())?;
    Ok(settings)
}

// ---------------------------------------------------------------------------------- running

/// What one execution produced: every column, rows as text (`None` for NULL).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueryOutput {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    pub estimated_bytes: Option<u64>,
    pub bytes_billed: Option<u64>,
    pub cache_hit: bool,
}

/// Runs one read-only query under a byte cap. Implementations must refuse anything over the cap.
pub trait QueryExecutor {
    /// Run `sql` (already validated as read-only) billing at most `max_bytes_billed`.
    fn run(&self, sql: &str, max_bytes_billed: u64, label: &str) -> Result<QueryOutput, String>;
}

/// The BigQuery executor: [`kumosql_bq::run_bounded_query`] in one project (a dry run first, the
/// estimate checked against the cap, `maximumBytesBilled` and a `kumosql` job label on the run).
pub struct BigQueryExecutor<'t> {
    pub project: String,
    pub location: Option<String>,
    pub transport: &'t dyn kumosql_bq::BqTransport,
    pub token: &'t dyn kumosql_bq::TokenProvider,
    pub max_rows: usize,
}

impl<'t> BigQueryExecutor<'t> {
    /// An executor for the billing project chosen in `ws` (an error when none is chosen: a project
    /// is never guessed from the query).
    pub fn for_workspace(
        ws: &Workspace,
        transport: &'t dyn kumosql_bq::BqTransport,
        token: &'t dyn kumosql_bq::TokenProvider,
    ) -> Result<Self, String> {
        let project = ws.billing_project();
        if project.is_empty() {
            return Err(
                "choose a billing project in Settings → BigQuery projects before running queries"
                    .into(),
            );
        }
        let location = kumosql_bq::settings::execution_location(ws.state());
        Ok(BigQueryExecutor {
            project,
            location: (!location.is_empty()).then_some(location),
            transport,
            token,
            max_rows: MAX_VALUES,
        })
    }
}

impl QueryExecutor for BigQueryExecutor<'_> {
    fn run(&self, sql: &str, max_bytes_billed: u64, label: &str) -> Result<QueryOutput, String> {
        validate_query(sql)?;
        let options = kumosql_bq::BoundedQueryOptions {
            byte_cap: max_bytes_billed,
            max_rows: self.max_rows,
            label: label.to_string(),
            ..kumosql_bq::BoundedQueryOptions::default()
        };
        let run = kumosql_bq::run_bounded_query(
            sql,
            &self.project,
            self.location.as_deref(),
            self.transport,
            self.token,
            &options,
        )
        .map_err(|e| e.to_string())?;
        Ok(QueryOutput {
            columns: run.columns,
            rows: run.rows,
            estimated_bytes: run.estimated_bytes,
            bytes_billed: run.bytes_billed,
            cache_hit: run.cache_hit,
        })
    }
}

fn pick_column(names: &[String], column: Option<&str>) -> Result<usize, String> {
    if names.is_empty() {
        return Err("the query returns no columns".into());
    }
    let Some(column) = column.filter(|c| !c.is_empty()) else {
        return Ok(0);
    };
    names
        .iter()
        .position(|n| fold(n) == fold(column))
        .ok_or_else(|| {
            format!(
                "the query has no column {}; it returns {}",
                crate::util::quoted(column),
                names.join(", ")
            )
        })
}

// ---------------------------------------------------------------------------------- cache

/// The values of one query, from the cache or a run.
#[derive(Debug, Clone, PartialEq)]
pub struct QueryResult {
    pub values: BTreeSet<String>,
    pub folded: BTreeSet<String>,
    pub column: String,
    pub fetched_at: f64,
    pub expires_at: f64,
    pub estimated_bytes: Option<u64>,
    pub bytes_billed: Option<u64>,
    pub stale: bool,
    pub error: Option<String>,
}

impl QueryResult {
    pub fn to_json(&self, sample: usize) -> Value {
        json!({
            "count": self.values.len(), "column": self.column,
            "sample": self.values.iter().take(sample).collect::<Vec<_>>(),
            "fetched_at": self.fetched_at, "expires_at": self.expires_at, "stale": self.stale,
            "error": self.error, "estimated_bytes": self.estimated_bytes, "bytes_billed": self.bytes_billed,
        })
    }
}

#[derive(Debug, Clone)]
struct Entry {
    at: f64,
    values: Vec<String>,
    column: String,
    estimated: Option<u64>,
    billed: Option<u64>,
    context: String,
}

impl Entry {
    fn summary(&self) -> Value {
        json!({
            "at": self.at, "column": self.column, "estimated": self.estimated, "billed": self.billed,
            "context": self.context, "count": self.values.len(),
        })
    }
}

#[derive(Debug, Default)]
struct Inner {
    entries: BTreeMap<String, Entry>,
    context: Option<String>,
    disk_loaded: bool,
}

/// The in-memory cache of query values. Share one per process (or per test).
#[derive(Debug, Default)]
pub struct ScopeQueries {
    inner: Mutex<Inner>,
}

/// The cache key of a query in a context.
pub fn cache_key(sql: &str, column: Option<&str>, context: &str) -> String {
    sha256_hex(&format!(
        "{context}\x1f{}\x1f{}",
        sql.trim(),
        fold(column.unwrap_or("").trim())
    ))
}

fn cache_path(ws: &Workspace) -> Option<PathBuf> {
    ws.data_dir().map(|d| d.join(CACHE_FILE))
}

fn write_summaries(ws: &Workspace, entries: &BTreeMap<String, Entry>) {
    let Some(path) = cache_path(ws) else {
        return;
    };
    let summaries: Map<String, Value> = entries
        .iter()
        .map(|(k, e)| (k.clone(), e.summary()))
        .collect();
    // the cache is an optimization: a failed save never fails a request
    let _ = crate::store::write_json_atomic(&path, &Value::Object(summaries));
}

impl ScopeQueries {
    pub fn new() -> Self {
        ScopeQueries::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Forget other contexts and expired values (called with the lock held).
    fn prepare(&self, inner: &mut Inner, ws: &Workspace, context: &str) {
        if inner.context.as_deref().is_some_and(|c| c != context) {
            inner.entries.clear();
            if let Some(path) = cache_path(ws) {
                let _ = kumosql_core::fs_paths::remove_file(path);
            }
            inner.disk_loaded = true;
        }
        inner.context = Some(context.to_string());
        let now = ws.now();
        let ttl = ws.query_cache_seconds();
        if !inner.disk_loaded {
            inner.disk_loaded = true;
            if let Some(path) = cache_path(ws) {
                if let Some(Value::Object(stored)) = kumosql_core::fs_paths::read_to_string(&path)
                    .ok()
                    .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                {
                    // disk rows are summaries only: legacy rows, other contexts and expired ones go
                    let keep = |entry: &Value| {
                        entry.get("context").and_then(Value::as_str) == Some(context)
                            && entry.get("values").is_none()
                            && entry.get("sql").is_none()
                            && entry
                                .get("at")
                                .and_then(Value::as_f64)
                                .is_some_and(|at| now < at + ttl)
                    };
                    if stored.values().any(|e| !keep(e)) {
                        let kept: Map<String, Value> = stored
                            .iter()
                            .filter(|(_, e)| keep(e))
                            .map(|(k, e)| (k.clone(), e.clone()))
                            .collect();
                        let _ = crate::store::write_json_atomic(&path, &Value::Object(kept));
                    }
                }
            }
        }
        let before = inner.entries.len();
        inner.entries.retain(|_, e| now < e.at + ttl);
        if inner.entries.len() != before {
            write_summaries(ws, &inner.entries);
        }
    }

    fn result(entry: &Entry, ttl: f64, stale: bool, error: Option<String>) -> QueryResult {
        let values: BTreeSet<String> = entry.values.iter().cloned().collect();
        QueryResult {
            folded: values.iter().map(|v| fold(v)).collect(),
            values,
            column: entry.column.clone(),
            fetched_at: entry.at,
            expires_at: entry.at + ttl,
            estimated_bytes: entry.estimated,
            bytes_billed: entry.billed,
            stale,
            error,
        }
    }

    /// The unexpired cached result, without running anything.
    pub fn peek(
        &self,
        ws: &Workspace,
        sql: &str,
        column: Option<&str>,
    ) -> Result<Option<QueryResult>, String> {
        validate_query(sql)?;
        let context = ws.context().to_string();
        let mut inner = self.lock();
        self.prepare(&mut inner, ws, &context);
        let ttl = ws.query_cache_seconds();
        Ok(inner
            .entries
            .get(&cache_key(sql, column, &context))
            .map(|e| Self::result(e, ttl, ws.now() - e.at >= ttl, None)))
    }

    /// The values `sql` returns: from the cache while fresh, else by running it with `executor`
    /// under the workspace's byte cap. Without an executor nothing runs and a cache miss is an
    /// error. A failed run can fall back to an unexpired copy of the same context, flagged stale.
    pub fn result_for(
        &self,
        ws: &Workspace,
        sql: &str,
        column: Option<&str>,
        refresh: bool,
        executor: Option<&dyn QueryExecutor>,
    ) -> Result<QueryResult, String> {
        validate_query(sql)?;
        let context = ws.context().to_string();
        let key = cache_key(sql, column, &context);
        let ttl = ws.query_cache_seconds();
        let entry = {
            let mut inner = self.lock();
            self.prepare(&mut inner, ws, &context);
            inner.entries.get(&key).cloned()
        };
        let now = ws.now();
        if let Some(entry) = &entry {
            if !refresh && now - entry.at < ttl {
                return Ok(Self::result(entry, ttl, false, None));
            }
        }
        let outcome = match executor {
            None => Err(
                "the query is not cached and no query runner was given, so nothing was run"
                    .to_string(),
            ),
            Some(executor) => executor
                .run(sql.trim(), get_settings(ws).max_bytes_billed, "scope_query")
                .and_then(|run| {
                    let index = pick_column(&run.columns, column)?;
                    let mut values: BTreeSet<String> = BTreeSet::new();
                    for row in &run.rows {
                        if let Some(Some(cell)) = row.get(index) {
                            values.insert(cell.clone());
                        }
                        if values.len() > MAX_VALUES {
                            return Err(format!(
                                "the query returns more than {MAX_VALUES} values; narrow it"
                            ));
                        }
                    }
                    Ok((run.columns[index].clone(), values, run))
                }),
        };
        match outcome {
            Ok((column_name, values, run)) => {
                let fresh = Entry {
                    at: ws.now(),
                    values: values.into_iter().collect(),
                    column: column_name,
                    estimated: run.estimated_bytes,
                    billed: run.bytes_billed,
                    context: context.clone(),
                };
                if ttl > 0.0 && ws.context() == context {
                    let mut inner = self.lock();
                    self.prepare(&mut inner, ws, &context);
                    inner.entries.insert(key, fresh.clone());
                    write_summaries(ws, &inner.entries);
                }
                Ok(Self::result(&fresh, ttl, false, None))
            }
            Err(message) => match entry {
                Some(entry) if ws.context() == context && ws.now() < entry.at + ttl => {
                    Ok(Self::result(&entry, ttl, true, Some(message)))
                }
                _ => Err(message),
            },
        }
    }

    /// What is cached, newest first.
    pub fn cached_queries(&self, ws: &Workspace) -> Vec<Value> {
        let ttl = ws.query_cache_seconds();
        let now = ws.now();
        let context = ws.context().to_string();
        let mut inner = self.lock();
        self.prepare(&mut inner, ws, &context);
        let mut items: Vec<(f64, Value)> = inner
            .entries
            .iter()
            .map(|(k, e)| {
                (
                    e.at,
                    json!({"key": k, "column": e.column, "count": e.values.len(), "fetched_at": e.at,
                           "expires_at": e.at + ttl, "expired": now - e.at >= ttl, "bytes_billed": e.billed}),
                )
            })
            .collect();
        items.sort_by(|a, b| b.0.total_cmp(&a.0));
        items.into_iter().map(|(_, v)| v).collect()
    }

    /// Drop every cached value and the summary file.
    pub fn clear(&self, ws: &Workspace) {
        let mut inner = self.lock();
        inner.entries.clear();
        inner.disk_loaded = true;
        inner.context = None;
        if let Some(path) = cache_path(ws) {
            let _ = kumosql_core::fs_paths::remove_file(path);
        }
    }
}

/// A [`ValueSource`] over the cache: `in_query` conditions are answered from it, running a query
/// only when an executor is given.
pub struct QueryValues<'a> {
    pub cache: &'a ScopeQueries,
    pub ws: &'a Workspace,
    pub executor: Option<&'a dyn QueryExecutor>,
}

impl ValueSource for QueryValues<'_> {
    fn values_for(
        &self,
        query: &str,
        column: Option<&str>,
        case_sensitive: bool,
    ) -> scopes::Result<BTreeSet<String>> {
        let result = self
            .cache
            .result_for(self.ws, query, column, false, self.executor)
            .map_err(ScopeError::Query)?;
        Ok(if case_sensitive {
            result.values
        } else {
            result.folded
        })
    }
}

//! Read-only BigQuery project, dataset, table, routine and schema browsing, with a cache.
//!
//! Catalog listings and schemas are metadata calls: free, but each is a network round trip. Answers
//! are kept in memory and in `catalog-cache.json` (written atomically, in the same format as the
//! Python KumoSQL), so reopening a page or revisiting an item is instant. A saved answer older than
//! the query cache lifetime (default 48 hours) is still returned at once and fetched again in the
//! background; `refresh` fetches now instead, and a failed forced refresh returns the older copy
//! marked `stale`.
//!
//! The BigQuery settings that other features share (chosen projects, billing project, cache
//! lifetime) live in the `bigquery` section of `state.json` and are read and written here.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;

use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use thiserror::Error;

use crate::auth::{AuthError, TokenProvider};
use crate::dryrun::dry_run;
use crate::error::BqError;
use crate::settings::{StateStore, BIGQUERY_SECTION};
use crate::transport::{BqTransport, BIGQUERY_API};
use crate::util::{
    atomic_write, encode_query, lock, parallel_map, quote_segment, system_clock, Clock,
};

/// The cache file's name in the KumoSQL data folder.
pub const CACHE_FILE_NAME: &str = "catalog-cache.json";
/// At most this many projects can be chosen.
pub const MAX_SELECTED: usize = 100;
pub const DEFAULT_QUERY_CACHE_HOURS: f64 = 48.0;
pub const MAX_QUERY_CACHE_HOURS: f64 = 24.0 * 365.0;
/// How many metadata requests run at once when probing access.
const WORKERS: usize = 8;
const SEPARATOR: char = '\x1f';

/// BigQuery's routine types, as shown in the explorer and used by tag rules.
pub const ROUTINE_TYPES: [(&str, &str); 4] = [
    ("SCALAR_FUNCTION", "UDF"),
    ("TABLE_VALUED_FUNCTION", "TABLE_FUNCTION"),
    ("AGGREGATE_FUNCTION", "AGGREGATE_FUNCTION"),
    ("PROCEDURE", "PROCEDURE"),
];

/// Whether an object type from [`Catalog::list_tables`] is a routine.
pub fn is_routine(object_type: &str) -> bool {
    ROUTINE_TYPES.iter().any(|(_, shown)| *shown == object_type)
}

fn routine_type(api_type: &str) -> &'static str {
    ROUTINE_TYPES
        .iter()
        .find(|(api, _)| *api == api_type)
        .map_or("UDF", |(_, shown)| shown)
}

fn project_id_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"^[A-Za-z][A-Za-z0-9.:_-]{0,99}$").expect("valid project id pattern")
    })
}

/// Whether `value` looks like a BigQuery project id.
pub fn is_project_id(value: &str) -> bool {
    project_id_pattern().is_match(value)
}

// ------------------------------------------------------------------------------- errors

/// What kind of failure a [`CatalogError`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogErrorKind {
    /// BigQuery answered with an HTTP error (`status` says which).
    Http,
    /// No answer arrived.
    Network,
    /// No usable credentials.
    Auth,
}

/// A BigQuery catalog request failed with a user-facing message.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct CatalogError {
    pub message: String,
    pub status: Option<u16>,
    pub kind: CatalogErrorKind,
}

impl CatalogError {
    pub fn http(status: u16, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status: Some(status),
            kind: CatalogErrorKind::Http,
        }
    }

    pub fn network(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status: None,
            kind: CatalogErrorKind::Network,
        }
    }

    pub fn auth(error: &AuthError) -> Self {
        Self {
            message: error.to_string(),
            status: None,
            kind: CatalogErrorKind::Auth,
        }
    }

    /// A definite denial: 403 (no access) or 404 (gone, or BigQuery disabled there).
    pub fn is_denial(&self) -> bool {
        matches!(self.status, Some(403 | 404))
    }
}

// -------------------------------------------------------------------------------- types

/// A cached answer and how fresh it is.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Cached {
    pub data: Value,
    #[serde(rename = "fetchedAt")]
    pub fetched_at: f64,
    /// Served from the cache rather than fetched by this call.
    pub cached: bool,
    /// A forced refresh failed and this is the older copy.
    pub stale: bool,
    /// The copy is past its lifetime and a background fetch was started (or is running).
    pub refreshing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectInfo {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatasetInfo {
    pub id: String,
    pub location: String,
}

/// A table, view, materialized view, external table, or routine in a dataset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogObject {
    pub id: String,
    #[serde(rename = "type")]
    pub object_type: String,
}

/// Table metadata with its BigQuery schema, as `tables.get` returns it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableMetadata {
    pub id: String,
    #[serde(rename = "type")]
    pub table_type: String,
    #[serde(rename = "numRows", default)]
    pub num_rows: Option<Value>,
    /// The raw `schema.fields` list.
    #[serde(default)]
    pub schema: Vec<Value>,
    #[serde(default)]
    pub constraints: Option<Value>,
    /// A view's or materialized view's definition SQL (`None` when BigQuery gave none, or for a
    /// table). See [`TableMetadata::view_legacy_sql`] to tell "asked, none given" apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view_query: Option<String>,
    /// For a view or materialized view: whether its definition is legacy SQL. Present for every
    /// view read with the definition asked for, so an entry saved before then reads `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view_legacy_sql: Option<bool>,
    /// How the table is partitioned (`None`: not partitioned, or not asked).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partitioning: Option<TablePartitioning>,
}

impl TableMetadata {
    /// Whether BigQuery calls this a view (`VIEW` or `MATERIALIZED_VIEW`).
    pub fn is_view(&self) -> bool {
        matches!(self.table_type.as_str(), "VIEW" | "MATERIALIZED_VIEW")
    }
}

/// A table's partitioning, from `tables.get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TablePartitioning {
    /// The partitioning column; `_PARTITIONTIME` for ingestion-time partitioning.
    pub column: String,
    /// `DATE`, `TIMESTAMP`, `DATETIME` or `INT64`, or `None` when the schema does not say.
    pub column_type: Option<String>,
    /// The table's `requirePartitionFilter`, or `None` when the answer did not say.
    pub require_filter: Option<bool>,
}

/// The partitioning of a `tables.get` answer, or `None` when the table is not partitioned.
///
/// Ingestion-time partitioning (`timePartitioning` without a field) is the `_PARTITIONTIME`
/// pseudo-column, a `TIMESTAMP`.
pub fn partitioning_of(payload: &Value) -> Option<TablePartitioning> {
    let object = |key: &str| {
        payload
            .get(key)
            .and_then(Value::as_object)
            .filter(|map| !map.is_empty())
    };
    let time = object("timePartitioning");
    let range = object("rangePartitioning");
    if time.is_none() && range.is_none() {
        return None;
    }
    let types: std::collections::BTreeMap<String, String> = payload
        .pointer("/schema/fields")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|field| {
            let name = field.get("name").and_then(Value::as_str).unwrap_or("");
            let kind = field
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_uppercase();
            let kind = if kind == "INTEGER" {
                "INT64".to_string()
            } else {
                kind
            };
            field.is_object().then(|| (name.to_lowercase(), kind))
        })
        .collect();
    let field_of = |map: Option<&serde_json::Map<String, Value>>| {
        map.and_then(|m| m.get("field"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let (column, kind) = if range.is_some() {
        (field_of(range)?, Some("INT64".to_string()))
    } else {
        match field_of(time) {
            Some(field) => {
                let kind = types.get(&field.to_lowercase()).cloned();
                (field, kind)
            }
            None => ("_PARTITIONTIME".to_string(), Some("TIMESTAMP".to_string())),
        }
    };
    let require = payload
        .get("requirePartitionFilter")
        .or_else(|| time.and_then(|t| t.get("requirePartitionFilter")))
        .and_then(|v| match v {
            Value::Bool(b) => Some(*b),
            Value::String(s) => match s.to_ascii_lowercase().as_str() {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            },
            _ => None,
        });
    Some(TablePartitioning {
        column,
        column_type: kind
            .filter(|k| matches!(k.as_str(), "DATE" | "TIMESTAMP" | "DATETIME" | "INT64")),
        require_filter: require,
    })
}

/// The fields `tables.get` asks for: metadata only, with view definitions and partitioning.
pub const TABLE_FIELDS: &str = "tableReference,type,numRows,schema,tableConstraints,view,materializedView,timePartitioning,rangePartitioning,requirePartitionFilter";

/// The BigQuery settings shown in Settings.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BigQuerySettings {
    pub projects: Vec<String>,
    #[serde(rename = "billingProject")]
    pub billing_project: String,
    #[serde(rename = "queryCacheHours")]
    pub query_cache_hours: f64,
}

// ------------------------------------------------------------------------------ settings

/// The chosen project ids (empty until the user picks some).
pub fn selected_projects(state: &StateStore) -> Vec<String> {
    match state.section_object(BIGQUERY_SECTION).get("projects") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .filter(|item| is_project_id(item))
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

/// The project query jobs run and bill in, or `""` when none has been chosen.
pub fn billing_project(state: &StateStore) -> String {
    match state.section_object(BIGQUERY_SECTION).get("billingProject") {
        Some(Value::String(value)) if is_project_id(value) => value.clone(),
        _ => String::new(),
    }
}

/// The billing project, or [`BqError::BillingProjectRequired`].
pub fn require_billing_project(state: &StateStore) -> Result<String, BqError> {
    let project = billing_project(state);
    if project.is_empty() {
        Err(BqError::BillingProjectRequired)
    } else {
        Ok(project)
    }
}

/// How long results of queries KumoSQL runs (and catalog answers) are reused, in hours.
pub fn query_cache_hours(state: &StateStore) -> f64 {
    state
        .section_object(BIGQUERY_SECTION)
        .get("queryCacheHours")
        .and_then(Value::as_f64)
        .filter(|hours| (0.0..=MAX_QUERY_CACHE_HOURS).contains(hours))
        .unwrap_or(DEFAULT_QUERY_CACHE_HOURS)
}

pub fn query_cache_seconds(state: &StateStore) -> f64 {
    query_cache_hours(state) * 3600.0
}

pub fn bigquery_settings(state: &StateStore) -> BigQuerySettings {
    BigQuerySettings {
        projects: selected_projects(state),
        billing_project: billing_project(state),
        query_cache_hours: query_cache_hours(state),
    }
}

// ------------------------------------------------------------------------------- keys

/// Cache key of a project's browsable datasets.
pub fn datasets_key(project: &str) -> String {
    format!("datasets{SEPARATOR}browsable{SEPARATOR}{project}")
}

/// Cache key of a dataset's tables and routines.
pub fn tables_key(project: &str, dataset: &str) -> String {
    format!("tables{SEPARATOR}{project}{SEPARATOR}{dataset}")
}

/// Cache key of one table's metadata.
pub fn table_key(project: &str, dataset: &str, table: &str) -> String {
    format!("table{SEPARATOR}{project}{SEPARATOR}{dataset}{SEPARATOR}{table}")
}

// ------------------------------------------------------------------------------ catalog

/// What happens when a saved answer is past its lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpiredRefresh {
    /// Return the saved copy now and fetch again on a worker thread (the Python behaviour).
    Background,
    /// Fetch now; return the saved copy marked `stale` if that fails.
    Inline,
}

/// How a [`Catalog`] keeps its cache.
#[derive(Clone)]
pub struct CatalogOptions {
    /// `None` keeps answers in memory only.
    pub cache_path: Option<PathBuf>,
    pub expired_refresh: ExpiredRefresh,
    pub clock: Clock,
}

impl std::fmt::Debug for CatalogOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CatalogOptions")
            .field("cache_path", &self.cache_path)
            .field("expired_refresh", &self.expired_refresh)
            .finish()
    }
}

impl Default for CatalogOptions {
    /// `catalog-cache.json` in the KumoSQL data folder, background refreshes, the wall clock.
    fn default() -> Self {
        Self {
            cache_path: Some(kumosql_core::paths::data_dir().join(CACHE_FILE_NAME)),
            expired_refresh: ExpiredRefresh::Background,
            clock: system_clock(),
        }
    }
}

impl CatalogOptions {
    pub fn memory_only() -> Self {
        Self {
            cache_path: None,
            ..Self::default()
        }
    }

    pub fn with_cache_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.cache_path = Some(path.into());
        self
    }

    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    pub fn with_expired_refresh(mut self, policy: ExpiredRefresh) -> Self {
        self.expired_refresh = policy;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct CacheEntry {
    at: f64,
    data: Value,
}

#[derive(Default)]
struct CacheState {
    memory: IndexMap<String, CacheEntry>,
    disk_loaded: bool,
    batching: usize,
    dirty: bool,
}

struct Shared {
    transport: Arc<dyn BqTransport>,
    tokens: Arc<dyn TokenProvider>,
    state: StateStore,
    options: CatalogOptions,
    cache: Mutex<CacheState>,
    refreshing: Mutex<HashSet<String>>,
    background: Mutex<Vec<JoinHandle<()>>>,
}

/// The read-only catalog browser. Cheap to clone; clones share the cache.
#[derive(Clone)]
pub struct Catalog {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for Catalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Catalog")
            .field("options", &self.shared.options)
            .field("state", &self.shared.state)
            .finish()
    }
}

/// Saves the cache once when the last guard is dropped (see [`Catalog::batched_saves`]).
#[must_use = "saves are batched only while the guard is alive"]
pub struct BatchedSaves<'a> {
    catalog: &'a Catalog,
}

impl Drop for BatchedSaves<'_> {
    fn drop(&mut self) {
        let mut cache = self.catalog.cache();
        cache.batching -= 1;
        if cache.batching == 0 && cache.dirty {
            cache.dirty = false;
            self.catalog.save_disk(&cache);
        }
    }
}

impl Catalog {
    pub fn new(
        transport: Arc<dyn BqTransport>,
        tokens: Arc<dyn TokenProvider>,
        state: StateStore,
        options: CatalogOptions,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                transport,
                tokens,
                state,
                options,
                cache: Mutex::new(CacheState::default()),
                refreshing: Mutex::new(HashSet::new()),
                background: Mutex::new(Vec::new()),
            }),
        }
    }

    pub fn state(&self) -> &StateStore {
        &self.shared.state
    }

    pub fn tokens(&self) -> &Arc<dyn TokenProvider> {
        &self.shared.tokens
    }

    pub fn transport(&self) -> &Arc<dyn BqTransport> {
        &self.shared.transport
    }

    pub fn cache_path(&self) -> Option<&PathBuf> {
        self.shared.options.cache_path.as_ref()
    }

    fn now(&self) -> f64 {
        (self.shared.options.clock)()
    }

    /// Catalog answers live as long as the query cache lifetime setting.
    pub fn ttl_seconds(&self) -> f64 {
        query_cache_seconds(&self.shared.state)
    }

    // ------------------------------------------------------------------------- cache

    fn cache(&self) -> std::sync::MutexGuard<'_, CacheState> {
        let mut cache = lock(&self.shared.cache);
        self.load_disk(&mut cache);
        cache
    }

    fn load_disk(&self, cache: &mut CacheState) {
        if cache.disk_loaded {
            return;
        }
        cache.disk_loaded = true;
        let Some(path) = &self.shared.options.cache_path else {
            return;
        };
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        let Ok(Value::Object(stored)) = serde_json::from_str::<Value>(&text) else {
            return;
        };
        for (key, entry) in stored {
            let (Some(at), Some(data)) =
                (entry.get("at").and_then(Value::as_f64), entry.get("data"))
            else {
                continue;
            };
            cache.memory.entry(key).or_insert_with(|| CacheEntry {
                at,
                data: data.clone(),
            });
        }
    }

    /// Write the whole cache. Failures are ignored: the cache is an optimisation.
    fn save_disk(&self, cache: &CacheState) {
        let Some(path) = &self.shared.options.cache_path else {
            return;
        };
        if let Ok(bytes) = serde_json::to_vec(&cache.memory) {
            let _ = atomic_write(path, &bytes, ".catalog-");
        }
    }

    /// Save now, or once the enclosing [`Catalog::batched_saves`] guard ends.
    fn changed(&self, cache: &mut CacheState) {
        if cache.batching > 0 {
            cache.dirty = true;
        } else {
            self.save_disk(cache);
        }
    }

    /// Write the cache file once, when the returned guard (the last one, if nested) is dropped,
    /// instead of after every answer (it is rewritten whole each time).
    pub fn batched_saves(&self) -> BatchedSaves<'_> {
        self.cache().batching += 1;
        BatchedSaves { catalog: self }
    }

    /// Forget every saved answer, in memory and on disk.
    pub fn clear_cache(&self) {
        let mut cache = lock(&self.shared.cache);
        cache.memory.clear();
        cache.disk_loaded = true;
        if let Some(path) = &self.shared.options.cache_path {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Drop saved answers whose key starts with `prefix`; returns how many.
    pub fn forget_prefix(&self, prefix: &str) -> usize {
        let mut cache = self.cache();
        let before = cache.memory.len();
        cache.memory.retain(|key, _| !key.starts_with(prefix));
        let removed = before - cache.memory.len();
        if removed > 0 {
            self.save_disk(&cache);
        }
        removed
    }

    /// The saved answer for `key`, without calling BigQuery.
    pub fn peek(&self, key: &str) -> Option<Cached> {
        let entry = self.cache().memory.get(key).cloned()?;
        let refreshing = self.now() - entry.at >= self.ttl_seconds();
        Some(Cached {
            data: entry.data,
            fetched_at: entry.at,
            cached: true,
            stale: false,
            refreshing,
        })
    }

    /// How old the saved answer for `key` is, in seconds.
    pub fn age_seconds(&self, key: &str) -> Option<f64> {
        let at = self.cache().memory.get(key)?.at;
        Some((self.now() - at).max(0.0))
    }

    /// `(project, dataset, table, metadata)` for every table whose schema is saved; calls nothing.
    pub fn saved_tables(&self) -> Vec<(String, String, String, Value)> {
        let cache = self.cache();
        cache
            .memory
            .iter()
            .filter_map(|(key, entry)| {
                let parts: Vec<&str> = key.split(SEPARATOR).collect();
                match parts.as_slice() {
                    ["table", project, dataset, table] if entry.data.is_object() => Some((
                        project.to_string(),
                        dataset.to_string(),
                        table.to_string(),
                        entry.data.clone(),
                    )),
                    _ => None,
                }
            })
            .collect()
    }

    /// Whether a background fetch of `key` is running.
    pub fn is_refreshing(&self, key: &str) -> bool {
        lock(&self.shared.refreshing).contains(key)
    }

    /// Wait for every background fetch started so far.
    pub fn wait_for_background_refreshes(&self) {
        let handles: Vec<JoinHandle<()>> = lock(&self.shared.background).drain(..).collect();
        for handle in handles {
            let _ = handle.join();
        }
    }

    /// The answer for `key`: a saved one while fresh, else `fetch`'s. See the module documentation
    /// for what happens to saved answers past their lifetime and to failed forced refreshes.
    pub fn cached<F>(&self, key: &str, fetch: F, refresh: bool) -> Result<Cached, CatalogError>
    where
        F: FnOnce() -> Result<Value, CatalogError> + Send + 'static,
    {
        let entry = self.cache().memory.get(key).cloned();
        let busy = self.is_refreshing(key);
        let now = self.now();
        if let Some(saved) = entry.as_ref().filter(|_| !refresh) {
            let expired = now - saved.at >= self.ttl_seconds();
            if !expired {
                return Ok(Cached {
                    data: saved.data.clone(),
                    fetched_at: saved.at,
                    cached: true,
                    stale: false,
                    refreshing: busy,
                });
            }
            if self.shared.options.expired_refresh == ExpiredRefresh::Background {
                self.refresh_in_background(key, fetch);
                return Ok(Cached {
                    data: saved.data.clone(),
                    fetched_at: saved.at,
                    cached: true,
                    stale: false,
                    refreshing: true,
                });
            }
        }
        match fetch() {
            Ok(data) => {
                let mut cache = self.cache();
                cache.memory.insert(
                    key.to_string(),
                    CacheEntry {
                        at: now,
                        data: data.clone(),
                    },
                );
                self.changed(&mut cache);
                Ok(Cached {
                    data,
                    fetched_at: now,
                    cached: false,
                    stale: false,
                    refreshing: false,
                })
            }
            Err(error) => match entry {
                Some(saved) => Ok(Cached {
                    data: saved.data,
                    fetched_at: saved.at,
                    cached: true,
                    stale: true,
                    refreshing: false,
                }),
                None => Err(error),
            },
        }
    }

    /// Fetch `key` again on a worker thread; a failure leaves the saved copy in place.
    fn refresh_in_background<F>(&self, key: &str, fetch: F)
    where
        F: FnOnce() -> Result<Value, CatalogError> + Send + 'static,
    {
        if !lock(&self.shared.refreshing).insert(key.to_string()) {
            return;
        }
        let this = self.clone();
        let key = key.to_string();
        let handle = std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(fetch));
            if let Ok(Ok(data)) = result {
                let now = this.now();
                let mut cache = this.cache();
                cache
                    .memory
                    .insert(key.clone(), CacheEntry { at: now, data });
                this.save_disk(&cache);
            }
            lock(&this.shared.refreshing).remove(&key);
        });
        let mut background = lock(&self.shared.background);
        background.retain(|handle| !handle.is_finished());
        background.push(handle);
    }

    /// Drop `table` from its dataset's saved listing and forget its saved schema (it turned out
    /// to be inaccessible).
    pub fn forget_table(&self, project: &str, dataset: &str, table: &str) {
        let mut cache = self.cache();
        let mut changed = cache
            .memory
            .shift_remove(&table_key(project, dataset, table))
            .is_some();
        if let Some(entry) = cache.memory.get_mut(&tables_key(project, dataset)) {
            if let Value::Array(items) = &mut entry.data {
                let before = items.len();
                items.retain(|item| item.get("id").and_then(Value::as_str) != Some(table));
                changed |= items.len() != before;
            }
        }
        if changed {
            self.save_disk(&cache);
        }
    }

    // -------------------------------------------------------------------------- HTTP

    fn get(&self, path: &str, params: &[(String, String)]) -> Result<Value, CatalogError> {
        let token = self
            .shared
            .tokens
            .token()
            .map_err(|error| CatalogError::auth(&error))?;
        let mut url = format!("{BIGQUERY_API}/{path}");
        if !params.is_empty() {
            url.push('?');
            url.push_str(&encode_query(params));
        }
        let headers = [("Authorization".to_string(), format!("Bearer {token}"))];
        let response = self
            .shared
            .transport
            .get_json(&url, &headers)
            .map_err(|error| CatalogError::network(error.to_string()))?;
        if response.status >= 400 {
            let message = response
                .error_message()
                .unwrap_or_else(|| format!("BigQuery returned HTTP {}", response.status));
            return Err(CatalogError::http(response.status, message));
        }
        Ok(response.body)
    }

    fn list(
        &self,
        path: &str,
        key: &str,
        params: &[(&str, &str)],
    ) -> Result<Vec<Value>, CatalogError> {
        let mut query: Vec<(String, String)> = vec![("maxResults".into(), "1000".into())];
        for (name, value) in params {
            set_param(&mut query, name, value);
        }
        let mut items = Vec::new();
        loop {
            let payload = self.get(path, &query)?;
            if let Some(found) = payload.get(key).and_then(Value::as_array) {
                items.extend(found.iter().cloned());
            }
            match payload
                .get("nextPageToken")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
            {
                Some(token) => set_param(&mut query, "pageToken", token),
                None => return Ok(items),
            }
        }
    }

    /// Whether the credentials may list datasets in `project`. Only a definite denial (403 or
    /// 404) hides a project; a network or server error keeps it. Missing credentials are an error.
    pub fn can_browse(&self, project: &str) -> Result<bool, CatalogError> {
        let path = format!("projects/{}/datasets", quote_segment(project));
        probe(self.get(&path, &params(&[("maxResults", "1"), ("all", "true")])))
    }

    fn can_list_tables(&self, project: &str, dataset: &str) -> Result<bool, CatalogError> {
        let path = format!(
            "projects/{}/datasets/{}/tables",
            quote_segment(project),
            quote_segment(dataset)
        );
        probe(self.get(&path, &params(&[("maxResults", "1")])))
    }

    /// Every project the credentials hold some role on (not probed for BigQuery access).
    pub fn list_projects(&self) -> Result<Vec<ProjectInfo>, CatalogError> {
        Ok(self
            .list("projects", "projects", &[])?
            .iter()
            .map(|item| {
                let text = |key: &str| {
                    item.get(key)
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                };
                let id = text("id").unwrap_or("").to_string();
                let name = text("friendlyName")
                    .or_else(|| text("name"))
                    .unwrap_or(&id)
                    .to_string();
                ProjectInfo { id, name }
            })
            .collect())
    }

    /// Validate and save the chosen projects; refuses ids BigQuery denies access to.
    pub fn select_projects(&self, projects: &[String]) -> Result<Vec<String>, BqError> {
        let mut ids: Vec<String> = Vec::new();
        for item in projects
            .iter()
            .map(|item| item.trim())
            .filter(|item| !item.is_empty())
        {
            if !ids.iter().any(|known| known == item) {
                ids.push(item.to_string());
            }
        }
        if ids.len() > MAX_SELECTED {
            return Err(BqError::InvalidInput(format!(
                "choose at most {MAX_SELECTED} projects"
            )));
        }
        if let Some(bad) = ids.iter().find(|item| !is_project_id(item)) {
            return Err(BqError::InvalidInput(format!("not a project id: {bad}")));
        }
        let previous = selected_projects(&self.shared.state);
        let new: Vec<&String> = ids.iter().filter(|item| !previous.contains(item)).collect();
        let allowed = parallel_map(&new, WORKERS, |project| self.can_browse(project));
        let mut denied = Vec::new();
        for (project, allowed) in new.iter().zip(allowed) {
            if !allowed? {
                denied.push(project.as_str());
            }
        }
        if !denied.is_empty() {
            return Err(BqError::InvalidInput(format!(
                "No access to BigQuery in {}",
                denied.join(", ")
            )));
        }
        let mut changes = Map::new();
        changes.insert("projects".into(), json!(ids));
        self.shared
            .state
            .update_section(BIGQUERY_SECTION, changes)?;
        Ok(ids)
    }

    /// Save the billing project and the query cache lifetime; `None` leaves a value unchanged.
    ///
    /// A new billing project is checked with a free `SELECT 1` dry run, which also proves the
    /// credentials may create jobs there. An empty string clears it.
    pub fn save_settings(
        &self,
        billing: Option<&str>,
        cache_hours: Option<f64>,
    ) -> Result<BigQuerySettings, BqError> {
        let state = &self.shared.state;
        let mut changes = Map::new();
        if let Some(billing) = billing.map(str::trim) {
            if !billing.is_empty() {
                if !is_project_id(billing) {
                    return Err(BqError::InvalidInput(format!(
                        "not a project id: {billing}"
                    )));
                }
                if billing != billing_project(state) {
                    let check = dry_run(
                        "SELECT 1",
                        billing,
                        None,
                        &*self.shared.transport,
                        &*self.shared.tokens,
                    )
                    .map_err(|error| BqError::InvalidInput(error.to_string()))?;
                    if !check.ok {
                        let why = check
                            .error_message
                            .or(check.error_reason)
                            .unwrap_or_default();
                        return Err(BqError::InvalidInput(format!(
                            "Cannot run queries in {billing}: {why}"
                        )));
                    }
                }
            }
            changes.insert("billingProject".into(), json!(billing));
        }
        if let Some(hours) = cache_hours {
            if !(0.0..=MAX_QUERY_CACHE_HOURS).contains(&hours) {
                return Err(BqError::InvalidInput(format!(
                    "query cache hours must be a number from 0 to {MAX_QUERY_CACHE_HOURS}"
                )));
            }
            changes.insert("queryCacheHours".into(), json!(hours));
        }
        if !changes.is_empty() {
            state.update_section(BIGQUERY_SECTION, changes)?;
        }
        Ok(bigquery_settings(state))
    }

    /// Datasets the credentials can browse. Names starting with `_` are hidden anonymous datasets
    /// holding cached query results (the console hides them too); datasets whose table listing
    /// BigQuery denies are dropped.
    pub fn list_datasets(&self, project: &str) -> Result<Vec<DatasetInfo>, CatalogError> {
        let path = format!("projects/{}/datasets", quote_segment(project));
        let datasets: Vec<DatasetInfo> = self
            .list(&path, "datasets", &[("all", "true")])?
            .iter()
            .map(|item| DatasetInfo {
                id: item
                    .pointer("/datasetReference/datasetId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                location: item
                    .get("location")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            })
            .filter(|item| !item.id.starts_with('_'))
            .collect();
        let allowed = parallel_map(&datasets, WORKERS, |item| {
            self.can_list_tables(project, &item.id)
        });
        let mut out = Vec::new();
        for (item, allowed) in datasets.into_iter().zip(allowed) {
            if allowed? {
                out.push(item);
            }
        }
        Ok(out)
    }

    /// Everything in the dataset: tables, views, materialized views and external tables, then
    /// functions and procedures. If BigQuery refuses the routines call, the tables still come back.
    pub fn list_tables(
        &self,
        project: &str,
        dataset: &str,
    ) -> Result<Vec<CatalogObject>, CatalogError> {
        let base = format!(
            "projects/{}/datasets/{}",
            quote_segment(project),
            quote_segment(dataset)
        );
        let mut items: Vec<CatalogObject> = self
            .list(&format!("{base}/tables"), "tables", &[])?
            .iter()
            .map(|item| CatalogObject {
                id: item
                    .pointer("/tableReference/tableId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                object_type: item
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("TABLE")
                    .to_string(),
            })
            .collect();
        let routines = self
            .list(&format!("{base}/routines"), "routines", &[])
            .unwrap_or_default();
        items.extend(routines.iter().map(|item| {
            CatalogObject {
                id: item
                    .pointer("/routineReference/routineId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                object_type: routine_type(
                    item.get("routineType")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                )
                .to_string(),
            }
        }));
        Ok(items)
    }

    /// Table metadata with its schema. `tables.get` reads metadata only, never rows, so a table
    /// that requires a partition filter is no problem.
    pub fn get_table(
        &self,
        project: &str,
        dataset: &str,
        table: &str,
    ) -> Result<TableMetadata, CatalogError> {
        let path = format!(
            "projects/{}/datasets/{}/tables/{}",
            quote_segment(project),
            quote_segment(dataset),
            quote_segment(table)
        );
        let payload = self.get(&path, &params(&[("fields", TABLE_FIELDS)]))?;
        Ok(table_metadata_from(&payload, table))
    }

    /// `(project, dataset, items)` for every saved dataset listing (each item has `id` and
    /// `type`); calls nothing.
    pub fn saved_listings(&self) -> Vec<(String, String, Vec<Value>)> {
        let cache = self.cache();
        cache
            .memory
            .iter()
            .filter_map(|(key, entry)| {
                let parts: Vec<&str> = key.split(SEPARATOR).collect();
                match (parts.as_slice(), entry.data.as_array()) {
                    (["tables", project, dataset], Some(items)) => Some((
                        project.to_string(),
                        dataset.to_string(),
                        items.iter().filter(|i| i.is_object()).cloned().collect(),
                    )),
                    _ => None,
                }
            })
            .collect()
    }
}

/// Read a `tables.get` answer (`table` is the id asked for, used when the answer has none).
pub fn table_metadata_from(payload: &Value, table: &str) -> TableMetadata {
    let mut found = {
        TableMetadata {
            id: payload
                .pointer("/tableReference/tableId")
                .and_then(Value::as_str)
                .unwrap_or(table)
                .to_string(),
            table_type: payload
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("TABLE")
                .to_string(),
            num_rows: payload.get("numRows").cloned(),
            schema: payload
                .pointer("/schema/fields")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            constraints: payload.get("tableConstraints").cloned(),
            view_query: None,
            view_legacy_sql: None,
            partitioning: partitioning_of(payload),
        }
    };
    if found.is_view() {
        let definition = payload
            .get("view")
            .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()))
            .or_else(|| payload.get("materializedView"));
        let definition = definition.and_then(Value::as_object);
        found.view_query = definition
            .and_then(|d| d.get("query"))
            .and_then(Value::as_str)
            .map(str::to_string);
        found.view_legacy_sql = Some(
            definition
                .and_then(|d| d.get("useLegacySql"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
        );
    }
    found
}

impl Catalog {
    // ------------------------------------------------------------------ cached views

    /// [`Catalog::list_datasets`] through the cache.
    pub fn cached_datasets(&self, project: &str, refresh: bool) -> Result<Cached, CatalogError> {
        let (this, project_owned) = (self.clone(), project.to_string());
        self.cached(
            &datasets_key(project),
            move || this.list_datasets(&project_owned).map(|items| json!(items)),
            refresh,
        )
    }

    /// [`Catalog::list_tables`] through the cache.
    pub fn cached_tables(
        &self,
        project: &str,
        dataset: &str,
        refresh: bool,
    ) -> Result<Cached, CatalogError> {
        let (this, p, d) = (self.clone(), project.to_string(), dataset.to_string());
        self.cached(
            &tables_key(project, dataset),
            move || this.list_tables(&p, &d).map(|items| json!(items)),
            refresh,
        )
    }

    /// [`Catalog::get_table`] through the cache. A table BigQuery denies (403) or no longer has
    /// (404) is removed from its dataset's saved listing.
    pub fn describe_table(
        &self,
        project: &str,
        dataset: &str,
        table: &str,
        refresh: bool,
    ) -> Result<Cached, CatalogError> {
        let (this, p, d, t) = (
            self.clone(),
            project.to_string(),
            dataset.to_string(),
            table.to_string(),
        );
        let result = self.cached(
            &table_key(project, dataset, table),
            move || {
                this.get_table(&p, &d, &t).and_then(|meta| {
                    serde_json::to_value(meta).map_err(|e| CatalogError::network(e.to_string()))
                })
            },
            refresh,
        );
        if let Err(error) = &result {
            if error.is_denial() {
                self.forget_table(project, dataset, table);
            }
        }
        result
    }
}

fn params(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn set_param(query: &mut Vec<(String, String)>, name: &str, value: &str) {
    match query.iter_mut().find(|(key, _)| key == name) {
        Some(existing) => existing.1 = value.to_string(),
        None => query.push((name.to_string(), value.to_string())),
    }
}

/// A probe's verdict: denied on 403/404, allowed on success or any other failure, except that
/// missing credentials are reported.
fn probe(result: Result<Value, CatalogError>) -> Result<bool, CatalogError> {
    match result {
        Ok(_) => Ok(true),
        Err(error) if error.kind == CatalogErrorKind::Auth => Err(error),
        Err(error) => Ok(!error.is_denial()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{HttpMethod, MockTransport, TransportError};
    use crate::util::ManualClock;

    struct Fixture {
        mock: Arc<MockTransport>,
        clock: ManualClock,
        dir: tempfile::TempDir,
        state: StateStore,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let state = StateStore::at(dir.path().join("state.json"));
            Self {
                mock: Arc::new(MockTransport::new()),
                clock: ManualClock::new(1_000_000.0),
                dir,
                state,
            }
        }

        fn cache_file(&self) -> PathBuf {
            self.dir.path().join(CACHE_FILE_NAME)
        }

        fn catalog(&self, policy: ExpiredRefresh) -> Catalog {
            Catalog::new(
                self.mock.clone(),
                Arc::new("tok".to_string()),
                self.state.clone(),
                CatalogOptions::memory_only()
                    .with_cache_path(self.cache_file())
                    .with_clock(self.clock.clock())
                    .with_expired_refresh(policy),
            )
        }
    }

    fn counter_fetch(
        value: Value,
    ) -> impl FnOnce() -> Result<Value, CatalogError> + Send + 'static {
        move || Ok(value)
    }

    #[test]
    fn tables_get_reads_view_definitions_and_partitioning() {
        let view = table_metadata_from(
            &json!({"tableReference": {"tableId": "v"}, "type": "VIEW",
                    "view": {"query": "SELECT 1 AS x", "useLegacySql": false}}),
            "v",
        );
        assert!(view.is_view());
        assert_eq!(view.view_query.as_deref(), Some("SELECT 1 AS x"));
        assert_eq!(view.view_legacy_sql, Some(false));
        let materialized = table_metadata_from(
            &json!({"type": "MATERIALIZED_VIEW", "materializedView": {"query": "SELECT 2"}}),
            "mv",
        );
        assert_eq!(materialized.id, "mv");
        assert_eq!(materialized.view_query.as_deref(), Some("SELECT 2"));
        let legacy = table_metadata_from(
            &json!({"type": "VIEW", "view": {"useLegacySql": true}}),
            "l",
        );
        assert_eq!(
            (legacy.view_query, legacy.view_legacy_sql),
            (None, Some(true))
        );
        let table = table_metadata_from(&json!({"type": "TABLE"}), "t");
        assert_eq!((table.view_query, table.view_legacy_sql), (None, None));
        assert!(table.partitioning.is_none());
        // an old saved entry without the new fields still reads
        let old: TableMetadata =
            serde_json::from_value(json!({"id": "t", "type": "TABLE", "schema": []})).unwrap();
        assert!(old.partitioning.is_none() && old.view_legacy_sql.is_none());

        let by_day = partitioning_of(&json!({
            "schema": {"fields": [{"name": "Day", "type": "DATE"}]},
            "timePartitioning": {"type": "DAY", "field": "Day"},
            "requirePartitionFilter": true,
        }))
        .unwrap();
        assert_eq!(by_day.column, "Day");
        assert_eq!(by_day.column_type.as_deref(), Some("DATE"));
        assert_eq!(by_day.require_filter, Some(true));
        let ingestion = partitioning_of(
            &json!({"timePartitioning": {"type": "DAY", "requirePartitionFilter": false}}),
        )
        .unwrap();
        assert_eq!(ingestion.column, "_PARTITIONTIME");
        assert_eq!(ingestion.column_type.as_deref(), Some("TIMESTAMP"));
        assert_eq!(ingestion.require_filter, Some(false));
        let range = partitioning_of(&json!({
            "schema": {"fields": [{"name": "n", "type": "INTEGER"}]},
            "rangePartitioning": {"field": "n", "range": {"start": "0", "end": "10", "interval": "1"}},
        }))
        .unwrap();
        assert_eq!(
            (
                range.column.as_str(),
                range.column_type.as_deref(),
                range.require_filter
            ),
            ("n", Some("INT64"), None)
        );
        let odd = partitioning_of(
            &json!({"schema": {"fields": [{"name": "s", "type": "STRING"}]},
                                          "timePartitioning": {"field": "s"}}),
        )
        .unwrap();
        assert_eq!(odd.column_type, None);
        assert!(partitioning_of(&json!({"timePartitioning": {}})).is_none());
        assert!(partitioning_of(&json!({"rangePartitioning": {"range": {}}})).is_none());
    }

    #[test]
    fn cached_serves_fresh_answers_without_fetching() {
        let fx = Fixture::new();
        let catalog = fx.catalog(ExpiredRefresh::Inline);
        let first = catalog.cached("k", counter_fetch(json!(1)), false).unwrap();
        assert!(!first.cached);
        let second = catalog
            .cached("k", || panic!("must not fetch"), false)
            .unwrap();
        assert!(second.cached && !second.stale && !second.refreshing);
        assert_eq!(second.data, json!(1));
        assert_eq!(second.fetched_at, 1_000_000.0);
        fx.clock.advance(30.0);
        assert_eq!(catalog.age_seconds("k"), Some(30.0));
    }

    #[test]
    fn cache_file_is_shared_with_a_new_process() {
        let fx = Fixture::new();
        fx.catalog(ExpiredRefresh::Inline)
            .cached("k", counter_fetch(json!({"a": 1})), false)
            .unwrap();
        let stored: Value =
            serde_json::from_str(&std::fs::read_to_string(fx.cache_file()).unwrap()).unwrap();
        assert_eq!(
            stored,
            json!({"k": {"at": 1_000_000.0, "data": {"a": 1}}}),
            "same format as the Python cache"
        );
        let reopened = fx.catalog(ExpiredRefresh::Inline);
        assert_eq!(reopened.peek("k").unwrap().data, json!({"a": 1}));
    }

    #[test]
    fn expired_answers_refresh_inline_or_in_the_background() {
        let fx = Fixture::new();
        let ttl = query_cache_seconds(&fx.state);
        assert_eq!(ttl, 48.0 * 3600.0);

        let inline = fx.catalog(ExpiredRefresh::Inline);
        inline
            .cached("k", counter_fetch(json!("old")), false)
            .unwrap();
        fx.clock.advance(ttl);
        assert!(inline.peek("k").unwrap().refreshing);
        let fresh = inline
            .cached("k", counter_fetch(json!("new")), false)
            .unwrap();
        assert_eq!((fresh.data, fresh.cached), (json!("new"), false));

        let background = fx.catalog(ExpiredRefresh::Background);
        fx.clock.advance(ttl);
        let served = background
            .cached("k", counter_fetch(json!("newest")), false)
            .unwrap();
        assert_eq!(
            served.data,
            json!("new"),
            "the saved copy is served at once"
        );
        assert!(served.cached && served.refreshing);
        background.wait_for_background_refreshes();
        assert!(!background.is_refreshing("k"));
        assert_eq!(background.peek("k").unwrap().data, json!("newest"));
    }

    #[test]
    fn failed_forced_refresh_returns_the_stale_copy() {
        let fx = Fixture::new();
        let catalog = fx.catalog(ExpiredRefresh::Inline);
        catalog
            .cached("k", counter_fetch(json!("saved")), false)
            .unwrap();
        let stale = catalog
            .cached("k", || Err(CatalogError::network("down")), true)
            .unwrap();
        assert!(stale.stale && stale.cached);
        assert_eq!(stale.data, json!("saved"));
        let missing = catalog.cached("other", || Err(CatalogError::http(500, "boom")), true);
        assert_eq!(missing.unwrap_err().status, Some(500));
    }

    #[test]
    fn background_failures_keep_the_saved_copy() {
        let fx = Fixture::new();
        let catalog = fx.catalog(ExpiredRefresh::Background);
        catalog
            .cached("k", counter_fetch(json!("saved")), false)
            .unwrap();
        fx.clock.advance(query_cache_seconds(&fx.state) + 1.0);
        catalog
            .cached("k", || Err(CatalogError::network("down")), false)
            .unwrap();
        catalog.wait_for_background_refreshes();
        assert_eq!(catalog.peek("k").unwrap().data, json!("saved"));
    }

    #[test]
    fn batched_saves_write_once_at_the_end() {
        let fx = Fixture::new();
        let catalog = fx.catalog(ExpiredRefresh::Inline);
        {
            let _outer = catalog.batched_saves();
            catalog.cached("a", counter_fetch(json!(1)), false).unwrap();
            {
                let _inner = catalog.batched_saves();
                catalog.cached("b", counter_fetch(json!(2)), false).unwrap();
            }
            assert!(
                !fx.cache_file().exists(),
                "nothing is written while a batch is open"
            );
        }
        let stored: Value =
            serde_json::from_str(&std::fs::read_to_string(fx.cache_file()).unwrap()).unwrap();
        assert_eq!(stored.as_object().unwrap().len(), 2);
    }

    #[test]
    fn clear_and_forget() {
        let fx = Fixture::new();
        let catalog = fx.catalog(ExpiredRefresh::Inline);
        for key in ["x\x1f1", "x\x1f2", "y"] {
            catalog
                .cached(key, counter_fetch(json!(key)), false)
                .unwrap();
        }
        assert_eq!(catalog.forget_prefix("x\x1f"), 2);
        assert!(catalog.peek("y").is_some());
        catalog.clear_cache();
        assert!(catalog.peek("y").is_none());
        assert!(!fx.cache_file().exists());
        assert!(fx.catalog(ExpiredRefresh::Inline).peek("y").is_none());
    }

    #[test]
    fn query_cache_lifetime_follows_settings() {
        let fx = Fixture::new();
        assert_eq!(query_cache_hours(&fx.state), DEFAULT_QUERY_CACHE_HOURS);
        for (value, expected) in [
            (json!(2), 2.0),
            (json!(0), 0.0),
            (json!(-1), 48.0),
            (json!(true), 48.0),
            (json!("5"), 48.0),
            (json!(1e9), 48.0),
        ] {
            fx.state
                .set_section(BIGQUERY_SECTION, json!({"queryCacheHours": value}))
                .unwrap();
            assert_eq!(query_cache_hours(&fx.state), expected, "{value}");
        }
    }

    #[test]
    fn lists_projects_with_pagination() {
        let fx = Fixture::new();
        fx.mock.on_once(
            HttpMethod::Get,
            "/projects",
            200,
            json!({"projects": [{"id": "a", "friendlyName": "Alpha"}], "nextPageToken": "p2"}),
        );
        fx.mock.on_once(
            HttpMethod::Get,
            "/projects",
            200,
            json!({"projects": [{"id": "b"}]}),
        );
        let projects = fx.catalog(ExpiredRefresh::Inline).list_projects().unwrap();
        assert_eq!(
            projects,
            vec![
                ProjectInfo {
                    id: "a".into(),
                    name: "Alpha".into()
                },
                ProjectInfo {
                    id: "b".into(),
                    name: "b".into()
                },
            ]
        );
        let requests = fx.mock.requests();
        assert_eq!(
            requests[0].query_param("maxResults").as_deref(),
            Some("1000")
        );
        assert_eq!(requests[1].query_param("pageToken").as_deref(), Some("p2"));
        assert_eq!(requests[0].header("Authorization"), Some("Bearer tok"));
    }

    #[test]
    fn lists_browsable_datasets_only() {
        let fx = Fixture::new();
        fx.mock.on(
            HttpMethod::Get,
            "/projects/p/datasets",
            200,
            json!({"datasets": [
                {"datasetReference": {"datasetId": "sales"}, "location": "EU"},
                {"datasetReference": {"datasetId": "_anon123"}, "location": "EU"},
                {"datasetReference": {"datasetId": "secret"}, "location": "US"},
                {"datasetReference": {"datasetId": "flaky"}, "location": "US"},
            ]}),
        );
        fx.mock
            .on(HttpMethod::Get, "/datasets/sales/tables", 200, json!({}));
        fx.mock.on(
            HttpMethod::Get,
            "/datasets/secret/tables",
            403,
            json!({"error": {"message": "denied"}}),
        );
        fx.mock
            .on(HttpMethod::Get, "/datasets/flaky/tables", 503, json!({}));
        let datasets = fx
            .catalog(ExpiredRefresh::Inline)
            .list_datasets("p")
            .unwrap();
        let ids: Vec<&str> = datasets.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["sales", "flaky"],
            "403 hides a dataset; a server error keeps it"
        );
        assert!(fx.mock.requests_to("/datasets/_anon123/tables").is_empty());
        assert_eq!(
            fx.mock.requests_to("/projects/p/datasets")[0]
                .query_param("all")
                .as_deref(),
            Some("true")
        );
    }

    #[test]
    fn lists_tables_then_routines_even_when_routines_fail() {
        let fx = Fixture::new();
        fx.mock.on(
            HttpMethod::Get,
            "/datasets/d/tables",
            200,
            json!({"tables": [
                {"tableReference": {"tableId": "t"}, "type": "TABLE"},
                {"tableReference": {"tableId": "v"}, "type": "VIEW"},
                {"tableReference": {"tableId": "m"}, "type": "MATERIALIZED_VIEW"},
                {"tableReference": {"tableId": "e"}, "type": "EXTERNAL"},
            ]}),
        );
        fx.mock.on_once(
            HttpMethod::Get,
            "/datasets/d/routines",
            200,
            json!({"routines": [
                {"routineReference": {"routineId": "f"}, "routineType": "SCALAR_FUNCTION"},
                {"routineReference": {"routineId": "tf"}, "routineType": "TABLE_VALUED_FUNCTION"},
                {"routineReference": {"routineId": "agg"}, "routineType": "AGGREGATE_FUNCTION"},
                {"routineReference": {"routineId": "proc"}, "routineType": "PROCEDURE"},
                {"routineReference": {"routineId": "odd"}},
            ]}),
        );
        let catalog = fx.catalog(ExpiredRefresh::Inline);
        let types: Vec<(String, String)> = catalog
            .list_tables("p", "d")
            .unwrap()
            .into_iter()
            .map(|o| (o.id, o.object_type))
            .collect();
        let expected = [
            ("t", "TABLE"),
            ("v", "VIEW"),
            ("m", "MATERIALIZED_VIEW"),
            ("e", "EXTERNAL"),
            ("f", "UDF"),
            ("tf", "TABLE_FUNCTION"),
            ("agg", "AGGREGATE_FUNCTION"),
            ("proc", "PROCEDURE"),
            ("odd", "UDF"),
        ];
        assert_eq!(
            types,
            expected
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect::<Vec<_>>()
        );
        assert!(is_routine("TABLE_FUNCTION") && !is_routine("VIEW"));

        fx.mock
            .on(HttpMethod::Get, "/datasets/d/routines", 403, json!({}));
        assert_eq!(catalog.list_tables("p", "d").unwrap().len(), 4);
    }

    #[test]
    fn gets_table_metadata_and_forgets_denied_tables() {
        let fx = Fixture::new();
        fx.mock.on(
            HttpMethod::Get,
            "/datasets/d/tables",
            200,
            json!({"tables": [
                {"tableReference": {"tableId": "ok"}}, {"tableReference": {"tableId": "gone"}},
            ]}),
        );
        fx.mock
            .on(HttpMethod::Get, "/datasets/d/routines", 200, json!({}));
        fx.mock.on(
            HttpMethod::Get,
            "/tables/ok",
            200,
            json!({
                "tableReference": {"tableId": "ok"}, "type": "TABLE", "numRows": "42",
                "schema": {"fields": [{"name": "id", "type": "INTEGER"}]},
            }),
        );
        fx.mock.on(
            HttpMethod::Get,
            "/tables/gone",
            404,
            json!({"error": {"message": "Not found: Table p:d.gone"}}),
        );
        let catalog = fx.catalog(ExpiredRefresh::Inline);
        assert_eq!(
            catalog
                .cached_tables("p", "d", false)
                .unwrap()
                .data
                .as_array()
                .unwrap()
                .len(),
            2
        );

        let meta = catalog.get_table("p", "d", "ok").unwrap();
        assert_eq!(meta.num_rows, Some(json!("42")));
        assert_eq!(meta.schema.len(), 1);
        assert_eq!(
            fx.mock.requests_to("/tables/ok")[0]
                .query_param("fields")
                .as_deref(),
            Some(TABLE_FIELDS)
        );
        let described = catalog.describe_table("p", "d", "ok", false).unwrap();
        assert_eq!(described.data["id"], "ok");
        assert_eq!(catalog.saved_tables().len(), 1);

        let error = catalog.describe_table("p", "d", "gone", false).unwrap_err();
        assert_eq!(error.status, Some(404));
        let listing = catalog.peek(&tables_key("p", "d")).unwrap().data;
        assert_eq!(listing, json!([{"id": "ok", "type": "TABLE"}]));
    }

    #[test]
    fn select_projects_validates_and_probes_new_ones() {
        let fx = Fixture::new();
        fx.mock
            .on(HttpMethod::Get, "/projects/good/datasets", 200, json!({}));
        fx.mock
            .on(HttpMethod::Get, "/projects/denied/datasets", 403, json!({}));
        fx.mock.fail(
            HttpMethod::Get,
            "/projects/offline/datasets",
            TransportError::Connect("x".into()),
        );
        let catalog = fx.catalog(ExpiredRefresh::Inline);
        let chosen = catalog
            .select_projects(&[" good ".into(), "good".into(), "offline".into(), "".into()])
            .unwrap();
        assert_eq!(chosen, vec!["good", "offline"]);
        assert_eq!(selected_projects(&fx.state), vec!["good", "offline"]);

        let error = catalog
            .select_projects(&["good".into(), "denied".into()])
            .unwrap_err();
        assert_eq!(error.to_string(), "No access to BigQuery in denied");
        assert_eq!(
            fx.mock.requests_to("/projects/good/datasets").len(),
            1,
            "known projects are not probed again"
        );
        assert!(catalog.select_projects(&["bad id!".into()]).is_err());
        let many: Vec<String> = (0..=MAX_SELECTED).map(|i| format!("p{i}")).collect();
        assert!(catalog
            .select_projects(&many)
            .unwrap_err()
            .to_string()
            .contains("at most 100"));
    }

    #[test]
    fn missing_credentials_are_reported_not_treated_as_access() {
        let fx = Fixture::new();
        let catalog = Catalog::new(
            fx.mock.clone(),
            Arc::new(String::new()),
            fx.state.clone(),
            CatalogOptions::memory_only(),
        );
        let error = catalog.can_browse("p").unwrap_err();
        assert_eq!(error.kind, CatalogErrorKind::Auth);
        assert!(catalog.select_projects(&["p".into()]).is_err());
        assert_eq!(fx.mock.request_count(), 0);
    }

    #[test]
    fn billing_project_is_checked_with_a_dry_run() {
        let fx = Fixture::new();
        let catalog = fx.catalog(ExpiredRefresh::Inline);
        assert!(matches!(
            require_billing_project(&fx.state),
            Err(BqError::BillingProjectRequired)
        ));
        fx.mock.on(
            HttpMethod::Post,
            "/projects/nope/jobs",
            403,
            json!({"error": {"message": "bigquery.jobs.create denied"}}),
        );
        let error = catalog.save_settings(Some("nope"), None).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Cannot run queries in nope: bigquery.jobs.create denied"
        );

        fx.mock.on(
            HttpMethod::Post,
            "/projects/bill/jobs",
            200,
            json!({"statistics": {}}),
        );
        let settings = catalog.save_settings(Some(" bill "), Some(12.0)).unwrap();
        assert_eq!(settings.billing_project, "bill");
        assert_eq!(settings.query_cache_hours, 12.0);
        assert_eq!(require_billing_project(&fx.state).unwrap(), "bill");
        let sql = fx.mock.requests_to("/projects/bill/jobs")[0]
            .sql()
            .map(str::to_string);
        assert_eq!(sql.as_deref(), Some("SELECT 1"));

        catalog.save_settings(Some("bill"), None).unwrap();
        assert_eq!(
            fx.mock.requests_to("/projects/bill/jobs").len(),
            1,
            "an unchanged project is not checked again"
        );
        assert!(catalog.save_settings(None, Some(-1.0)).is_err());
        assert_eq!(
            catalog
                .save_settings(Some(""), None)
                .unwrap()
                .billing_project,
            ""
        );
    }

    #[test]
    fn path_segments_are_encoded() {
        let fx = Fixture::new();
        fx.mock.push(200, json!({}));
        fx.catalog(ExpiredRefresh::Inline)
            .get_table("p", "d", "t/../x")
            .unwrap();
        assert!(fx.mock.requests()[0]
            .path()
            .ends_with("/datasets/d/tables/t%2F..%2Fx"));
    }
}

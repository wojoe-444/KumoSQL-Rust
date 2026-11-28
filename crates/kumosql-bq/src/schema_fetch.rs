//! Column names and types for tables an analysis meets but the project does not define.
//!
//! `SELECT *` over a table the project does not declare cannot be expanded, and every column read
//! through it is lost. Before a project is analysed, the tables it reads that no model or declared
//! source accounts for are looked up: first in the saved BigQuery catalog, then (only when the
//! caller opted in) from BigQuery table metadata, which is free. The lookup is **off by default**,
//! so a library call never reaches the network on its own; `KUMOSQL_SCHEMA_FETCH=1` or the
//! `schema_fetch.enabled` setting turn it on.
//!
//! Each table is fetched once per analysis and kept in the catalog cache. A table the user cannot
//! read, or one that is gone, stays unknown: nothing is guessed. A wildcard table (`prefix_*`)
//! takes the union of the columns of the tables it matches, or stays unknown when more than
//! [`MAX_WILDCARD_MATCHES`] match or any of them cannot be read.
//!
//! Table and column names never reach a log or a summary; only counts do.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{json, Value};

use crate::catalog::{is_routine, table_key, Catalog, CatalogError, TableMetadata};
use crate::env::EnvSource;
use crate::error::BqError;
use crate::settings::StateStore;
use crate::util::{lock, parallel_map, system_clock, Clock};

/// The environment variable that turns the lookup on (`1`, `true`, ...) or off (`0`, `false`,
/// `no`, `off`, or empty). It wins over the saved setting.
pub const ENV: &str = "KUMOSQL_SCHEMA_FETCH";
/// The `state.json` section holding `{"enabled": bool}`.
pub const SECTION: &str = "schema_fetch";
/// Tables asked about per analysis; the rest stay unknown.
pub const MAX_TABLES: usize = 2000;
/// A wildcard matching more tables than this stays unknown.
pub const MAX_WILDCARD_MATCHES: usize = 50;
/// Metadata requests in flight at once.
pub const WORKERS: usize = 8;
/// Per analysis; tables not answered by then stay unknown.
pub const MAX_SECONDS: f64 = 60.0;
/// A table BigQuery refused or does not have is not asked about again for this long.
pub const DENIED_SECONDS: f64 = 3600.0;
/// After credentials fail, nothing is fetched for this long.
pub const CREDENTIAL_RETRY_SECONDS: f64 = 60.0;

/// Column types are mapped to GoogleSQL names; a type this set does not know becomes `UNKNOWN`.
const KNOWN_TYPES: &[&str] = &[
    "STRING",
    "BYTES",
    "INT64",
    "FLOAT64",
    "NUMERIC",
    "BIGNUMERIC",
    "DECIMAL",
    "BIGDECIMAL",
    "BOOL",
    "TIMESTAMP",
    "DATE",
    "TIME",
    "DATETIME",
    "GEOGRAPHY",
    "STRUCT",
    "JSON",
    "INTERVAL",
    "RANGE",
    "ARRAY",
];

/// Whether unknown tables are looked up in BigQuery: the environment first, then Settings.
pub fn enabled(env: &dyn EnvSource, state: &StateStore) -> bool {
    if let Some(raw) = env.var(ENV) {
        return !matches!(
            raw.trim().to_lowercase().as_str(),
            "0" | "false" | "no" | "off" | ""
        );
    }
    matches!(
        state.section_object(SECTION).get("enabled"),
        Some(Value::Bool(true))
    )
}

/// The lookup's settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SchemaFetchSettings {
    pub enabled: bool,
}

pub fn settings(env: &dyn EnvSource, state: &StateStore) -> SchemaFetchSettings {
    SchemaFetchSettings {
        enabled: enabled(env, state),
    }
}

/// Save the toggle (`None` leaves it unchanged) and return the effective settings.
pub fn save_settings(
    env: &dyn EnvSource,
    state: &StateStore,
    enabled: Option<bool>,
) -> Result<SchemaFetchSettings, BqError> {
    if let Some(enabled) = enabled {
        state.set_section(SECTION, json!({"enabled": enabled}))?;
    }
    Ok(settings(env, state))
}

/// Part of a saved-analysis key: results computed with and without fetching differ.
pub fn cache_tag(env: &dyn EnvSource, state: &StateStore) -> &'static str {
    if enabled(env, state) {
        "fetch"
    } else {
        "nofetch"
    }
}

/// The GoogleSQL type of one schema field (`ARRAY<...>` for repeated fields, `UNKNOWN` when
/// the type is missing or not a BigQuery type).
pub fn column_type(field: &Value) -> String {
    let raw = field
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_uppercase();
    let mut kind = match raw.as_str() {
        "INTEGER" => "INT64".to_string(),
        "FLOAT" => "FLOAT64".to_string(),
        "BOOLEAN" => "BOOL".to_string(),
        "RECORD" => "STRUCT".to_string(),
        _ => raw,
    };
    let repeated = field
        .get("mode")
        .and_then(Value::as_str)
        .is_some_and(|mode| mode.eq_ignore_ascii_case("REPEATED"));
    if repeated {
        kind = if !kind.is_empty() && kind != "STRUCT" {
            format!("ARRAY<{kind}>")
        } else {
            "ARRAY".to_string()
        };
    }
    // An ARRAY<...> of anything reads as a type (as sqlglot does); a bare name must be known.
    let readable =
        KNOWN_TYPES.contains(&kind.as_str()) || (kind.starts_with("ARRAY<") && kind.ends_with('>'));
    if kind.is_empty() || !readable {
        "UNKNOWN".to_string()
    } else {
        kind
    }
}

/// `{column: type}` from raw schema fields, in table order (the first spelling of a name wins).
fn columns_from_fields(fields: &[Value]) -> IndexMap<String, String> {
    let mut found = IndexMap::new();
    for field in fields {
        if let Some(name) = field
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
        {
            found
                .entry(name.to_string())
                .or_insert_with(|| column_type(field));
        }
    }
    found
}

/// `{column: type}` of a catalog table entry; empty when it has no schema.
pub fn columns_of(metadata: &TableMetadata) -> IndexMap<String, String> {
    columns_from_fields(&metadata.schema)
}

/// [`columns_of`] for a catalog entry kept as JSON.
pub fn columns_of_value(metadata: &Value) -> IndexMap<String, String> {
    metadata
        .get("schema")
        .and_then(Value::as_array)
        .map(|fields| columns_from_fields(fields))
        .unwrap_or_default()
}

/// Split a table name as spelled in SQL into `(project, dataset, table)`.
///
/// Dots inside backticks do not split a part, but a fully quoted path (`` `p.d.t` ``) is a path,
/// as in BigQuery. A two-part name takes `default_project`. Templated names (`${...}`) and names
/// with empty parts are refused.
pub fn table_parts(name: &str, default_project: &str) -> Option<(String, String, String)> {
    if name.contains("${") {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for ch in name.chars() {
        match ch {
            '`' => quoted = !quoted,
            '.' if !quoted => parts.push(std::mem::take(&mut current)),
            _ => current.push(ch),
        }
    }
    if quoted {
        return None;
    }
    parts.push(current);
    // A fully quoted path, or one quoted segment holding the rest of the path.
    let mut parts: Vec<String> = parts
        .into_iter()
        .flat_map(|part| {
            part.split('.')
                .map(|piece| piece.trim().to_string())
                .collect::<Vec<_>>()
        })
        .collect();
    if parts.len() == 2 && !default_project.is_empty() {
        parts.insert(0, default_project.to_string());
    }
    match parts.as_slice() {
        [project, dataset, table]
            if !project.is_empty() && !dataset.is_empty() && !table.is_empty() =>
        {
            Some((project.clone(), dataset.clone(), table.clone()))
        }
        _ => None,
    }
}

/// What a lookup did, in counts only (no table or column names).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ResolveStats {
    pub asked: usize,
    pub found: usize,
    pub from_catalog: usize,
    pub unknown: usize,
    /// Whether fetching was on.
    pub fetch: bool,
    /// Tables whose columns came from BigQuery.
    pub fetched: usize,
    /// Tables BigQuery was asked about and could not describe.
    pub failed: usize,
    pub failed_by_reason: BTreeMap<String, usize>,
    /// Tables never asked about: `fetch_off`, `no_credentials`, `no_project`, `over_limit`, `out_of_time`.
    pub skipped_by_reason: BTreeMap<String, usize>,
}

type Triple = (String, String, String);
type Lookup = Result<IndexMap<String, String>, &'static str>;

/// Looks up columns of unknown tables through a [`Catalog`]. Keep one per process: it remembers
/// denied tables and failed credentials for a while.
pub struct SchemaFetcher {
    catalog: Catalog,
    env: Arc<dyn EnvSource>,
    clock: Clock,
    max_seconds: f64,
    denied: Mutex<HashMap<Triple, f64>>,
    no_credentials: Mutex<Option<f64>>,
}

impl std::fmt::Debug for SchemaFetcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SchemaFetcher")
            .field("denied", &lock(&self.denied).len())
            .finish()
    }
}

impl SchemaFetcher {
    pub fn new(catalog: Catalog, env: Arc<dyn EnvSource>) -> Self {
        Self {
            catalog,
            env,
            clock: system_clock(),
            max_seconds: MAX_SECONDS,
            denied: Mutex::new(HashMap::new()),
            no_credentials: Mutex::new(None),
        }
    }

    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// Change the per-analysis time limit.
    pub fn with_max_seconds(mut self, seconds: f64) -> Self {
        self.max_seconds = seconds;
        self
    }

    pub fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    fn now(&self) -> f64 {
        (self.clock)()
    }

    /// Whether fetching is on (environment, then Settings).
    pub fn enabled(&self) -> bool {
        enabled(&*self.env, self.catalog.state())
    }

    pub fn cache_tag(&self) -> &'static str {
        cache_tag(&*self.env, self.catalog.state())
    }

    /// How many tables are remembered as denied or missing right now.
    pub fn denied_count(&self) -> usize {
        let now = self.now();
        lock(&self.denied)
            .values()
            .filter(|at| now - **at < DENIED_SECONDS)
            .count()
    }

    /// `{"project.dataset.table": {column: type}}` for every table in the saved catalog; calls nothing.
    pub fn saved_schema(&self) -> IndexMap<String, IndexMap<String, String>> {
        self.catalog
            .saved_tables()
            .into_iter()
            .filter_map(|(project, dataset, table, data)| {
                let columns = columns_of_value(&data);
                (!columns.is_empty()).then(|| (format!("{project}.{dataset}.{table}"), columns))
            })
            .collect()
    }

    fn credentials_ok(&self) -> bool {
        let now = self.now();
        if lock(&self.no_credentials).is_some_and(|at| now - at < CREDENTIAL_RETRY_SECONDS) {
            return false;
        }
        if self.catalog.tokens().token().is_err() {
            *lock(&self.no_credentials) = Some(now);
            return false;
        }
        true
    }

    fn is_denied(&self, triple: &Triple) -> bool {
        let now = self.now();
        lock(&self.denied)
            .get(triple)
            .is_some_and(|at| now - at < DENIED_SECONDS)
    }

    fn fetch_one(&self, triple: &Triple) -> Lookup {
        if self.is_denied(triple) {
            return Err("denied");
        }
        let (project, dataset, table) = triple;
        let (catalog, p, d, t) = (
            self.catalog.clone(),
            project.clone(),
            dataset.clone(),
            table.clone(),
        );
        let fetch = move || {
            catalog.get_table(&p, &d, &t).and_then(|meta| {
                serde_json::to_value(meta).map_err(|e| CatalogError::network(e.to_string()))
            })
        };
        match self
            .catalog
            .cached(&table_key(project, dataset, table), fetch, false)
        {
            Ok(entry) => {
                let columns = columns_of_value(&entry.data);
                if columns.is_empty() {
                    Err("no_columns")
                } else {
                    Ok(columns)
                }
            }
            Err(error) if error.is_denial() => {
                lock(&self.denied).insert(triple.clone(), self.now());
                Err(if error.status == Some(403) {
                    "denied"
                } else {
                    "not_found"
                })
            }
            Err(_) => Err("error"),
        }
    }

    fn wildcard(&self, triple: &Triple) -> Lookup {
        let (project, dataset, table) = triple;
        let prefix = &table[..table.len() - 1];
        let listing = match self.catalog.cached_tables(project, dataset, false) {
            Ok(entry) => entry.data,
            Err(error) => {
                return Err(match error.status {
                    Some(403) => "denied",
                    Some(404) => "not_found",
                    _ => "error",
                })
            }
        };
        let matches: Vec<String> = listing
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| {
                !item
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(is_routine)
            })
            .filter_map(|item| item.get("id").and_then(Value::as_str))
            .filter(|id| id.starts_with(prefix))
            .map(str::to_string)
            .collect();
        if matches.is_empty() {
            return Err("not_found");
        }
        if matches.len() > MAX_WILDCARD_MATCHES {
            return Err("wildcard_too_many");
        }
        let mut merged = IndexMap::new();
        for name in matches {
            // One unreadable table of the set would make the union a guess.
            let columns = self
                .fetch_one(&(project.clone(), dataset.clone(), name))
                .map_err(|_| "wildcard_unreadable")?;
            for (column, kind) in columns {
                merged.entry(column).or_insert(kind);
            }
        }
        if merged.is_empty() {
            Err("no_columns")
        } else {
            Ok(merged)
        }
    }

    /// Schemas for the table names as spelled in the SQL, plus counts of what happened.
    ///
    /// The saved catalog answers first. With `fetch` (default: [`SchemaFetcher::enabled`]) the
    /// rest are requested from BigQuery, each distinct table once, [`WORKERS`] at a time.
    pub fn resolve<I, S>(
        &self,
        names: I,
        default_project: &str,
        fetch: Option<bool>,
    ) -> (IndexMap<String, IndexMap<String, String>>, ResolveStats)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut names: Vec<String> = names
            .into_iter()
            .map(|name| name.as_ref().to_string())
            .filter(|name| !name.is_empty())
            .collect();
        names.sort();
        names.dedup();

        let saved = self.saved_schema();
        let mut answers: IndexMap<String, IndexMap<String, String>> = IndexMap::new();
        let mut pending: IndexMap<Triple, Vec<String>> = IndexMap::new();
        let mut stats = ResolveStats {
            asked: names.len(),
            ..ResolveStats::default()
        };
        let skip = |stats: &mut ResolveStats, reason: &str, count: usize| {
            *stats
                .skipped_by_reason
                .entry(reason.to_string())
                .or_default() += count;
        };
        for name in &names {
            let Some(triple) = table_parts(name, default_project) else {
                // Not a project.dataset.table name, and no default project to complete it.
                skip(&mut stats, "no_project", 1);
                continue;
            };
            let full = format!("{}.{}.{}", triple.0, triple.1, triple.2);
            match saved.get(&full) {
                Some(columns) => {
                    answers.insert(name.clone(), columns.clone());
                }
                None => pending.entry(triple).or_default().push(name.clone()),
            }
        }
        stats.from_catalog = answers.len();
        stats.fetch = fetch.unwrap_or_else(|| self.enabled());
        let waiting =
            |pending: &IndexMap<Triple, Vec<String>>| pending.values().map(Vec::len).sum::<usize>();
        if !pending.is_empty() && !stats.fetch {
            skip(&mut stats, "fetch_off", waiting(&pending));
        } else if !pending.is_empty() && !self.credentials_ok() {
            skip(&mut stats, "no_credentials", waiting(&pending));
        } else if !pending.is_empty() {
            let todo: Vec<Triple> = pending.keys().take(MAX_TABLES).cloned().collect();
            let over: usize = pending.values().skip(MAX_TABLES).map(Vec::len).sum();
            if over > 0 {
                skip(&mut stats, "over_limit", over);
            }
            let deadline = self.now() + self.max_seconds;
            let results = {
                let _batch = self.catalog.batched_saves();
                parallel_map(&todo, WORKERS, |triple| {
                    if self.now() > deadline {
                        return Err("out_of_time"); // the table stays unknown rather than holding the analysis up
                    }
                    if triple.2.ends_with('*') {
                        self.wildcard(triple)
                    } else {
                        self.fetch_one(triple)
                    }
                })
            };
            for (triple, result) in todo.iter().zip(results) {
                match result {
                    Ok(columns) => {
                        stats.fetched += 1;
                        for name in &pending[triple] {
                            answers.insert(name.clone(), columns.clone());
                        }
                    }
                    Err("out_of_time") => skip(&mut stats, "out_of_time", pending[triple].len()),
                    Err(reason) => {
                        stats.failed += 1;
                        *stats
                            .failed_by_reason
                            .entry(reason.to_string())
                            .or_default() += 1;
                    }
                }
            }
        }
        stats.found = answers.len();
        stats.unknown = names.len() - answers.len();
        answers.sort_keys();
        (answers, stats)
    }
}

fn hint(reason: &str) -> String {
    match reason {
        "fetch_off" => {
            "fetching is off (pass --fetch-schema, or turn it on in Settings)".to_string()
        }
        "no_credentials" => {
            "no BigQuery credentials were found, so nothing was fetched".to_string()
        }
        "no_project" => {
            "the table name has no project and the project has no default one".to_string()
        }
        "over_limit" => format!("more than {MAX_TABLES} tables, so the rest were not asked about"),
        "out_of_time" => {
            format!("the {MAX_SECONDS:.0}s limit passed before the table was asked about")
        }
        "denied" => "the account may not read the table's metadata (HTTP 403)".to_string(),
        "not_found" => "the table was not found (HTTP 404)".to_string(),
        "error" => "BigQuery could not be reached or returned an error".to_string(),
        "no_columns" => "the table has no schema".to_string(),
        "wildcard_too_many" => {
            format!("a wildcard matches more than {MAX_WILDCARD_MATCHES} tables")
        }
        "wildcard_unreadable" => "a table matched by a wildcard could not be read".to_string(),
        other => other.to_string(),
    }
}

/// One line for a person: what the lookup did, and why tables stayed unknown (counts only).
pub fn summary(stats: &ResolveStats) -> String {
    if stats.asked == 0 {
        return "schema lookup: every table the project reads has known columns (or none is read from outside the project)"
            .to_string();
    }
    let mut parts = vec![format!(
        "{} of {} tables without known columns now have them",
        stats.found, stats.asked
    )];
    if stats.from_catalog > 0 {
        parts.push(format!("{} from the saved catalog", stats.from_catalog));
    }
    let asked = stats.fetched + stats.failed;
    if stats.fetch && asked > 0 {
        parts.push(format!(
            "fetched {} of {asked} tables, {} failed",
            stats.fetched, stats.failed
        ));
    }
    let mut reasons = stats.failed_by_reason.clone();
    reasons.extend(
        stats
            .skipped_by_reason
            .iter()
            .map(|(reason, count)| (reason.clone(), *count)),
    );
    let mut text = format!("schema lookup: {}", parts.join("; "));
    if !reasons.is_empty() {
        let lines: Vec<String> = reasons
            .iter()
            .map(|(reason, count)| format!("{count} table(s): {}", hint(reason)))
            .collect();
        text.push_str(&format!(". Unknown because: {}", lines.join("; ")));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{CatalogOptions, ExpiredRefresh};
    use crate::env::MapEnv;
    use crate::transport::{HttpMethod, MockTransport};
    use crate::util::ManualClock;

    fn table(columns: &[(&str, &str)]) -> Value {
        json!({"tableReference": {"tableId": "x"}, "type": "TABLE",
               "schema": {"fields": columns.iter().map(|(n, t)| json!({"name": n, "type": t})).collect::<Vec<_>>()}})
    }

    struct Fixture {
        mock: Arc<MockTransport>,
        clock: ManualClock,
        state: StateStore,
        env: Arc<MapEnv>,
        _dir: tempfile::TempDir,
        cache: std::path::PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            Self {
                mock: Arc::new(MockTransport::new()),
                clock: ManualClock::new(5_000.0),
                state: StateStore::in_memory(),
                env: Arc::new(MapEnv::new()),
                cache: dir.path().join("catalog-cache.json"),
                _dir: dir,
            }
        }

        fn fetcher_with(&self, token: &str) -> SchemaFetcher {
            let catalog = Catalog::new(
                self.mock.clone(),
                Arc::new(token.to_string()),
                self.state.clone(),
                CatalogOptions::memory_only()
                    .with_cache_path(&self.cache)
                    .with_clock(self.clock.clock())
                    .with_expired_refresh(ExpiredRefresh::Inline),
            );
            SchemaFetcher::new(catalog, self.env.clone()).with_clock(self.clock.clock())
        }

        fn fetcher(&self) -> SchemaFetcher {
            self.fetcher_with("tok")
        }
    }

    #[test]
    fn off_by_default_and_switchable() {
        let state = StateStore::in_memory();
        let env = MapEnv::new();
        assert!(!enabled(&env, &state));
        assert_eq!(cache_tag(&env, &state), "nofetch");
        save_settings(&env, &state, Some(true)).unwrap();
        assert!(enabled(&env, &state));
        for (raw, expected) in [
            ("0", false),
            ("false", false),
            (" OFF ", false),
            ("no", false),
            ("", false),
            ("1", true),
            ("yes", true),
        ] {
            env.set(ENV, raw);
            assert_eq!(enabled(&env, &state), expected, "{raw:?}");
        }
        env.remove(ENV);
        state
            .set_section(SECTION, json!({"enabled": "yes"}))
            .unwrap();
        assert!(!enabled(&env, &state), "only a real boolean counts");
        assert_eq!(
            settings(&env, &state),
            SchemaFetchSettings { enabled: false }
        );
    }

    #[test]
    fn column_types_follow_bigquery() {
        let cases = [
            (json!({"type": "INTEGER"}), "INT64"),
            (json!({"type": "float"}), "FLOAT64"),
            (json!({"type": "BOOLEAN"}), "BOOL"),
            (json!({"type": "RECORD"}), "STRUCT"),
            (
                json!({"type": "STRING", "mode": "REPEATED"}),
                "ARRAY<STRING>",
            ),
            (json!({"type": "RECORD", "mode": "repeated"}), "ARRAY"),
            (json!({"type": "RANGE"}), "RANGE"),
            (json!({"type": "MYSTERY"}), "UNKNOWN"),
            (
                json!({"type": "MYSTERY", "mode": "REPEATED"}),
                "ARRAY<MYSTERY>",
            ),
            (json!({}), "UNKNOWN"),
        ];
        for (field, expected) in cases {
            assert_eq!(column_type(&field), expected, "{field}");
        }
    }

    #[test]
    fn columns_keep_table_order_and_first_spelling() {
        let meta: TableMetadata = serde_json::from_value(json!({
            "id": "t", "type": "TABLE",
            "schema": [{"name": "b", "type": "STRING"}, {"name": "a", "type": "INTEGER"}, {"name": "b", "type": "INT64"}, {"type": "STRING"}],
        }))
        .unwrap();
        let columns = columns_of(&meta);
        assert_eq!(columns.keys().collect::<Vec<_>>(), vec!["b", "a"]);
        assert_eq!(columns["b"], "STRING");
        assert!(columns_of_value(&json!({"schema": null})).is_empty());
    }

    #[test]
    fn table_names_split_like_bigquery() {
        let triple =
            |p: &str, d: &str, t: &str| Some((p.to_string(), d.to_string(), t.to_string()));
        assert_eq!(table_parts("p.d.t", ""), triple("p", "d", "t"));
        assert_eq!(table_parts("`p.d.t`", ""), triple("p", "d", "t"));
        assert_eq!(
            table_parts("`my-proj`.d.`t`", ""),
            triple("my-proj", "d", "t")
        );
        assert_eq!(table_parts("d.t", "def"), triple("def", "d", "t"));
        assert_eq!(
            table_parts("d.events_*", "def"),
            triple("def", "d", "events_*")
        );
        assert_eq!(table_parts("d.t", ""), None);
        assert_eq!(table_parts("t", "def"), None);
        assert_eq!(table_parts("p..t", ""), None);
        assert_eq!(table_parts("${ref('x')}.d.t", ""), None);
        assert_eq!(table_parts("`p.d.t", ""), None);
    }

    #[test]
    fn saved_catalog_answers_without_network_even_when_fetch_is_off() {
        let fx = Fixture::new();
        let fetcher = fx.fetcher();
        fx.mock.on(
            HttpMethod::Get,
            "/tables/zebra",
            200,
            table(&[("id", "INTEGER")]),
        );
        fetcher
            .catalog()
            .describe_table("p", "d", "zebra", false)
            .unwrap();
        let before = fx.mock.request_count();

        let (answers, stats) =
            fetcher.resolve(["p.d.zebra", "d.zebra", "p.d.yak", "bare", ""], "p", None);
        assert_eq!(
            fx.mock.request_count(),
            before,
            "fetching is off: nothing is sent"
        );
        assert_eq!(
            answers.keys().collect::<Vec<_>>(),
            vec!["d.zebra", "p.d.zebra"]
        );
        assert_eq!(answers["d.zebra"]["id"], "INT64");
        assert_eq!(
            stats,
            ResolveStats {
                asked: 4,
                found: 2,
                from_catalog: 2,
                unknown: 2,
                fetch: false,
                fetched: 0,
                failed: 0,
                failed_by_reason: BTreeMap::new(),
                skipped_by_reason: BTreeMap::from([
                    ("fetch_off".to_string(), 1),
                    ("no_project".to_string(), 1)
                ]),
            }
        );
        let line = summary(&stats);
        assert!(line.starts_with("schema lookup: 2 of 4 tables without known columns now have them; 2 from the saved catalog."));
        assert!(line.contains("1 table(s): fetching is off"));
        assert!(
            !line.contains("zebra") && !line.contains("yak"),
            "summaries never name tables: {line}"
        );
    }

    #[test]
    fn fetches_unknown_tables_once_and_remembers_denials() {
        let fx = Fixture::new();
        fx.env.set(ENV, "1");
        fx.mock
            .on(HttpMethod::Get, "/tables/a", 200, table(&[("x", "STRING")]));
        fx.mock.on(
            HttpMethod::Get,
            "/tables/secret",
            403,
            json!({"error": {"message": "Access Denied"}}),
        );
        fx.mock.on(HttpMethod::Get, "/tables/gone", 404, json!({}));
        fx.mock
            .on(HttpMethod::Get, "/tables/empty", 200, table(&[]));
        fx.mock
            .on(HttpMethod::Get, "/tables/broken", 500, json!({}));
        let fetcher = fx.fetcher();
        let names = [
            "p.d.a",
            "`p.d.a`",
            "p.d.secret",
            "p.d.gone",
            "p.d.empty",
            "p.d.broken",
        ];
        let (answers, stats) = fetcher.resolve(names, "", None);
        assert_eq!(answers.len(), 2);
        assert_eq!(
            fx.mock.requests_to("/tables/a").len(),
            1,
            "two spellings, one request"
        );
        assert_eq!((stats.fetched, stats.failed, stats.unknown), (1, 4, 4));
        assert_eq!(
            stats.failed_by_reason,
            BTreeMap::from([
                ("denied".to_string(), 1),
                ("error".to_string(), 1),
                ("no_columns".to_string(), 1),
                ("not_found".to_string(), 1),
            ])
        );
        assert_eq!(fetcher.denied_count(), 2);
        assert!(summary(&stats).contains("fetched 1 of 5 tables, 4 failed"));

        // A second analysis neither asks again about denied tables nor about saved ones.
        let before = fx.mock.request_count();
        let (_, again) = fetcher.resolve(["p.d.secret", "p.d.a"], "", None);
        assert_eq!(fx.mock.request_count(), before);
        assert_eq!(
            (
                again.from_catalog,
                again.failed_by_reason.get("denied").copied()
            ),
            (1, Some(1))
        );

        fx.clock.advance(DENIED_SECONDS);
        fetcher.resolve(["p.d.secret"], "", None);
        assert_eq!(
            fx.mock.requests_to("/tables/secret").len(),
            2,
            "denials expire"
        );
    }

    #[test]
    fn wildcard_takes_the_union_of_matching_tables() {
        let fx = Fixture::new();
        fx.mock.on(HttpMethod::Get, "/datasets/d/tables", 200, json!({"tables": [
            {"tableReference": {"tableId": "events_1"}}, {"tableReference": {"tableId": "events_2"}},
            {"tableReference": {"tableId": "other"}},
        ]}));
        fx.mock.on(
            HttpMethod::Get,
            "/datasets/d/routines",
            200,
            json!({"routines": [
                {"routineReference": {"routineId": "events_fn"}, "routineType": "SCALAR_FUNCTION"},
            ]}),
        );
        fx.mock.on(
            HttpMethod::Get,
            "/tables/events_1",
            200,
            table(&[("id", "INTEGER"), ("a", "STRING")]),
        );
        fx.mock.on(
            HttpMethod::Get,
            "/tables/events_2",
            200,
            table(&[("id", "INTEGER"), ("b", "BOOL")]),
        );
        let (answers, stats) = fx.fetcher().resolve(["p.d.events_*"], "", Some(true));
        assert_eq!(stats.fetched, 1);
        let columns = &answers["p.d.events_*"];
        assert_eq!(columns.keys().collect::<Vec<_>>(), vec!["id", "a", "b"]);
        assert!(
            fx.mock.requests_to("/tables/events_fn").is_empty(),
            "routines are not tables"
        );
    }

    #[test]
    fn wildcard_stays_unknown_when_too_many_or_unreadable() {
        let fx = Fixture::new();
        let many: Vec<Value> = (0..=MAX_WILDCARD_MATCHES)
            .map(|i| json!({"tableReference": {"tableId": format!("big_{i}")}}))
            .collect();
        fx.mock.on(
            HttpMethod::Get,
            "/datasets/many/tables",
            200,
            json!({"tables": many}),
        );
        fx.mock.on(HttpMethod::Get, "/datasets/mixed/tables", 200, json!({"tables": [
            {"tableReference": {"tableId": "s_ok"}}, {"tableReference": {"tableId": "s_denied"}},
        ]}));
        fx.mock.on(HttpMethod::Get, "/routines", 200, json!({}));
        fx.mock.on(
            HttpMethod::Get,
            "/tables/s_ok",
            200,
            table(&[("id", "INTEGER")]),
        );
        fx.mock
            .on(HttpMethod::Get, "/tables/s_denied", 403, json!({}));
        fx.mock
            .on(HttpMethod::Get, "/datasets/nope/tables", 404, json!({}));
        let (answers, stats) = fx.fetcher().resolve(
            ["p.many.big_*", "p.mixed.s_*", "p.mixed.zzz_*", "p.nope.x_*"],
            "",
            Some(true),
        );
        assert!(answers.is_empty());
        assert_eq!(
            stats.failed_by_reason,
            BTreeMap::from([
                ("not_found".to_string(), 2),
                ("wildcard_too_many".to_string(), 1),
                ("wildcard_unreadable".to_string(), 1),
            ])
        );
        assert!(
            fx.mock.requests_to("/tables/big_0").is_empty(),
            "nothing is fetched past the limit"
        );
    }

    #[test]
    fn no_credentials_means_nothing_is_fetched_for_a_while() {
        let fx = Fixture::new();
        let fetcher = fx.fetcher_with("");
        let (_, stats) = fetcher.resolve(["p.d.a", "p.d.b"], "", Some(true));
        assert_eq!(
            stats.skipped_by_reason,
            BTreeMap::from([("no_credentials".to_string(), 2)])
        );
        assert_eq!(fx.mock.request_count(), 0);
        assert!(summary(&stats).contains("no BigQuery credentials were found"));
    }

    #[test]
    fn tables_past_the_deadline_stay_unknown() {
        let fx = Fixture::new();
        fx.mock
            .on(HttpMethod::Get, "/tables/a", 200, table(&[("x", "STRING")]));
        let fetcher = fx.fetcher().with_max_seconds(-1.0);
        let (answers, stats) = fetcher.resolve(["p.d.a"], "", Some(true));
        assert!(answers.is_empty());
        assert_eq!(
            stats.skipped_by_reason,
            BTreeMap::from([("out_of_time".to_string(), 1)])
        );
        assert_eq!(stats.failed, 0);
        assert_eq!(fx.mock.request_count(), 0);
    }

    #[test]
    fn fetched_schemas_are_saved_once_for_the_whole_analysis() {
        let fx = Fixture::new();
        fx.mock
            .on(HttpMethod::Get, "/tables/a", 200, table(&[("x", "STRING")]));
        fx.mock
            .on(HttpMethod::Get, "/tables/b", 200, table(&[("y", "STRING")]));
        fx.fetcher().resolve(["p.d.a", "p.d.b"], "", Some(true));
        let stored: Value =
            serde_json::from_str(&std::fs::read_to_string(&fx.cache).unwrap()).unwrap();
        assert_eq!(stored.as_object().unwrap().len(), 2);
        let fresh = fx.fetcher();
        assert_eq!(
            fresh.saved_schema().len(),
            2,
            "a new process starts from the saved catalog"
        );
    }

    #[test]
    fn summary_of_nothing_asked() {
        assert_eq!(
            summary(&ResolveStats::default()),
            "schema lookup: every table the project reads has known columns (or none is read from outside the project)"
        );
        let stats = ResolveStats {
            asked: 1,
            unknown: 1,
            fetch: true,
            failed: 1,
            failed_by_reason: BTreeMap::from([("wildcard_too_many".to_string(), 1)]),
            ..ResolveStats::default()
        };
        assert_eq!(
            summary(&stats),
            "schema lookup: 0 of 1 tables without known columns now have them; fetched 0 of 1 tables, 1 failed. \
             Unknown because: 1 table(s): a wildcard matches more than 50 tables"
        );
    }
}

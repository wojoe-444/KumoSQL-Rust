//! Cost and access: what will this query scan, and can this account read its tables?
//!
//! A free BigQuery dry run already says how many bytes a query would process. This module adds
//! what an agent otherwise finds out the slow way:
//!
//! * **a readable/denied verdict and a byte figure per source table**: when the whole query plans,
//!   every table it reads is readable; when BigQuery answers `Access Denied` for a table it names
//!   that table, and a few other sources are probed with their own `SELECT *` dry run. Nothing
//!   here runs a query: dry runs read no data and cost nothing;
//! * **a denial is remembered** for a while, per account and table, so the next answer says
//!   "not readable with the current account (cached, N min ago; recheck with refresh=true)"
//!   instead of sending the same request again. Estimates are remembered the same way, per
//!   normalised SQL, and a table whose `SELECT *` was dry-run has a known full-scan size;
//! * **a query over the byte cap** is answered with the cap, the estimate and the cheapest
//!   remedy, never "raise the cap".
//!
//! Entries are keyed by a non-secret account namespace
//! ([`crate::auth::ExecutionContext::execution_context`]) and hold the table name (in the key),
//! the outcome, a byte count and a time: never a credential, a token, error text or SQL. The
//! cache lives in memory; `KUMOSQL_ACCESS_CACHE_FILE=user` (the user cache folder's
//! `kumosql/access-cache.json`) or a path also keeps it in a file, so a restart or a second
//! process knows what the first learned. A path inside the project folder is refused, because
//! KumoSQL never writes into the repository. The file is written atomically after merging what
//! other processes wrote. `KUMOSQL_ACCESS_TTL_SECONDS` (default 3600, `0` turns the cache off)
//! sets how long an entry counts.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::auth::{ExecutionContext, TokenProvider};
use crate::dryrun::{dry_run, DryRunResult};
use crate::env::{expand_user, non_empty, EnvSource};
use crate::sql_validation::{
    is_plain_select_star, normalize_sql, quote_table_path, selects_star, validate_readonly_query,
};
use crate::transport::BqTransport;
use crate::util::{
    atomic_write, clip, create_private_dir, group_thousands, lock, system_clock, Clock,
};

pub const DEFAULT_TTL_SECONDS: f64 = 3600.0;
/// At most this many extra `SELECT *` dry runs per check.
pub const MAX_PROBES: usize = 3;
/// The cache keeps at most this many entries, dropping the oldest.
pub const MAX_ENTRIES: usize = 500;
pub const TTL_ENV: &str = "KUMOSQL_ACCESS_TTL_SECONDS";
pub const FILE_ENV: &str = "KUMOSQL_ACCESS_CACHE_FILE";
pub const NO_CONNECTION: &str =
    "not checked: no connection (dry_run=true with project=<the BigQuery project to bill> asks BigQuery; it is free)";

// ------------------------------------------------------------------------------ helpers

/// `512 bytes`, `1.5 KiB`, `3.0 GiB`, ... (binary units, up to TiB).
pub fn human_bytes(count: u64) -> String {
    let mut value = count as f64;
    for unit in ["bytes", "KiB", "MiB", "GiB", "TiB"] {
        if value < 1024.0 || unit == "TiB" {
            return if unit == "bytes" {
                format!("{} bytes", value as u64)
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1024.0;
    }
    format!("{count} bytes")
}

/// A hash of the query that ignores spacing, comments and keyword case, never the spelling of
/// a table or column.
pub fn sql_hash(sql: &str) -> String {
    kumosql_core::redact::sha256_hex(&normalize_sql(sql))[..32].to_string()
}

/// `kumosql/access-cache.json` in the user cache folder (`XDG_CACHE_HOME`, else the platform
/// cache folder), outside every project.
pub fn user_cache_file(env: &dyn EnvSource) -> PathBuf {
    match non_empty(env, "XDG_CACHE_HOME") {
        Some(base) => PathBuf::from(base)
            .join("kumosql")
            .join("access-cache.json"),
        None => kumosql_core::paths::cache_dir().join("access-cache.json"),
    }
}

/// An absolute, lexically normalised path (`..` and `.` resolved without touching the disk).
fn absolute(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// `path` with every symlink of its deepest existing ancestor resolved.
fn resolved(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut rest = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name().map(|name| name.to_os_string()) else {
            return path.to_path_buf();
        };
        rest.push(name);
        if !existing.pop() {
            return path.to_path_buf();
        }
    }
    let mut out = existing.canonicalize().unwrap_or(existing);
    for name in rest.into_iter().rev() {
        out.push(name);
    }
    out
}

fn starts_with(path: &Path, root: &Path) -> bool {
    if cfg!(windows) {
        let lower = |p: &Path| p.to_string_lossy().replace('/', "\\").to_lowercase();
        let (path, root) = (lower(path), lower(root));
        let root = root.trim_end_matches('\\');
        path == root || path.starts_with(&format!("{root}\\"))
    } else {
        path.starts_with(root)
    }
}

/// Whether `path` is inside `root`, compared lexically and with symlinks resolved.
pub fn is_inside(path: &Path, root: &Path) -> bool {
    let (path, root) = (absolute(path), absolute(root));
    starts_with(&path, &root) || starts_with(&resolved(&path), &resolved(&root))
}

// -------------------------------------------------------------------------------- cache

/// One remembered fact.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AccessEntry {
    /// `denied` or `readable` for tables; `None` for query estimates.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// When it was learned (seconds since the epoch).
    pub at: f64,
    /// Output columns of an estimate (memory only; never written to the file).
    #[serde(skip)]
    pub columns: Option<Vec<String>>,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<String, AccessEntry>,
    /// `(mtime ns, size)` of the file when it was last read.
    seen: Option<(u128, u64)>,
}

type Identity = Arc<dyn Fn() -> String + Send + Sync>;

/// Denials, readable tables with their full-scan size, and dry-run estimates, each with the time
/// it was learned.
pub struct AccessCache {
    ttl: f64,
    clock: Clock,
    identity: Identity,
    path: Option<PathBuf>,
    refused: Option<PathBuf>,
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for AccessCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccessCache")
            .field("ttl", &self.ttl)
            .field("path", &self.path)
            .field("entries", &lock(&self.inner).entries.len())
            .finish()
    }
}

impl AccessCache {
    /// A memory-only cache keyed by the process-wide execution context.
    pub fn new(ttl: f64) -> Self {
        Self {
            ttl,
            clock: system_clock(),
            identity: Arc::new(|| ExecutionContext::process().execution_context("")),
            path: None,
            refused: None,
            inner: Mutex::new(Inner::default()),
        }
    }

    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// Key entries by `identity()` (an account namespace) instead of the process context.
    pub fn with_identity<F: Fn() -> String + Send + Sync + 'static>(mut self, identity: F) -> Self {
        self.identity = Arc::new(identity);
        self
    }

    /// Also keep the cache in `path`, taking in what is already there.
    pub fn with_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.path = Some(path.into());
        {
            let mut inner = lock(&self.inner);
            self.merge_file(&mut inner);
        }
        self
    }

    /// The cache the environment asks for. A file inside the project folder `root` is refused and
    /// the cache stays in memory ([`AccessCache::refused_path`] says so).
    pub fn from_environment(env: &dyn EnvSource, root: Option<&Path>) -> Self {
        let ttl = env
            .var(TTL_ENV)
            .and_then(|raw| raw.trim().parse::<f64>().ok())
            .unwrap_or(DEFAULT_TTL_SECONDS);
        let mut cache = Self::new(ttl);
        let wanted = env.var(FILE_ENV).unwrap_or_default();
        let wanted = wanted.trim();
        if wanted.is_empty() {
            return cache;
        }
        let path = if wanted.eq_ignore_ascii_case("user") {
            user_cache_file(env)
        } else {
            expand_user(env, wanted)
        };
        if root.is_some_and(|root| is_inside(&path, root)) {
            cache.refused = Some(path);
            return cache;
        }
        cache.with_path(path)
    }

    /// Whether entries are kept at all (a TTL of 0 turns the cache off).
    pub fn enabled(&self) -> bool {
        self.ttl > 0.0
    }

    pub fn ttl(&self) -> f64 {
        self.ttl
    }

    /// The file the cache is kept in, if any.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// A file the environment asked for but that was refused because it is inside the project.
    pub fn refused_path(&self) -> Option<&Path> {
        self.refused.as_deref()
    }

    /// The warning to show when the file was refused.
    pub fn warning(&self) -> Option<String> {
        self.refused
            .as_ref()
            .map(|_| format!("kumosql: {FILE_ENV} is inside the project folder; the access cache stays in memory"))
    }

    fn now(&self) -> f64 {
        (self.clock)()
    }

    fn get(&self, key: &str) -> Option<AccessEntry> {
        if !self.enabled() {
            return None;
        }
        let mut inner = lock(&self.inner);
        self.sync(&mut inner);
        let entry = inner.entries.get(key)?.clone();
        if self.now() - entry.at >= self.ttl {
            inner.entries.remove(key);
            return None;
        }
        Some(entry)
    }

    fn put(&self, key: String, mut entry: AccessEntry) {
        if !self.enabled() {
            return;
        }
        entry.at = self.now();
        let mut inner = lock(&self.inner);
        inner.entries.insert(key, entry);
        if inner.entries.len() > MAX_ENTRIES {
            let mut by_age: Vec<(String, f64)> = inner
                .entries
                .iter()
                .map(|(k, e)| (k.clone(), e.at))
                .collect();
            by_age.sort_by(|a, b| a.1.total_cmp(&b.1));
            let excess = inner.entries.len() - MAX_ENTRIES;
            for (old, _) in by_age.into_iter().take(excess) {
                inner.entries.remove(&old);
            }
        }
        self.save(&mut inner);
    }

    fn table_key(&self, table: &str) -> String {
        format!("t|{}|{}", (self.identity)(), table.to_lowercase())
    }

    fn estimate_key(&self, project: &str, sql: &str) -> String {
        format!(
            "q|{}|{}|{}",
            (self.identity)(),
            project.to_lowercase(),
            sql_hash(sql)
        )
    }

    // ------------------------------------------------------------------------ tables

    pub fn denial(&self, table: &str) -> Option<AccessEntry> {
        self.get(&self.table_key(table))
            .filter(|entry| entry.outcome.as_deref() == Some("denied"))
    }

    pub fn readable(&self, table: &str) -> Option<AccessEntry> {
        self.get(&self.table_key(table))
            .filter(|entry| entry.outcome.as_deref() == Some("readable"))
    }

    pub fn record_denied(&self, table: &str) {
        let entry = AccessEntry {
            outcome: Some("denied".into()),
            bytes: None,
            at: 0.0,
            columns: None,
        };
        self.put(self.table_key(table), entry);
    }

    /// Remember `table` as readable, keeping a full-scan size learned earlier when none is given.
    pub fn record_readable(&self, table: &str, scan_bytes: Option<u64>) {
        let bytes = scan_bytes.or_else(|| self.readable(table).and_then(|known| known.bytes));
        let entry = AccessEntry {
            outcome: Some("readable".into()),
            bytes,
            at: 0.0,
            columns: None,
        };
        self.put(self.table_key(table), entry);
    }

    // --------------------------------------------------------------------- estimates

    pub fn estimate(&self, project: &str, sql: &str) -> Option<AccessEntry> {
        self.get(&self.estimate_key(project, sql))
    }

    pub fn record_estimate(
        &self,
        project: &str,
        sql: &str,
        estimated_bytes: u64,
        columns: Option<Vec<String>>,
    ) {
        let columns = columns.filter(|columns| !columns.is_empty());
        let entry = AccessEntry {
            outcome: None,
            bytes: Some(estimated_bytes),
            at: 0.0,
            columns,
        };
        self.put(self.estimate_key(project, sql), entry);
    }

    // --------------------------------------------------------------------------- age

    /// Seconds since `entry` was learned.
    pub fn age_seconds(&self, entry: &AccessEntry) -> u64 {
        (self.now() - entry.at).max(0.0) as u64
    }

    /// `under 1 min ago`, `12 min ago`, `3 h ago`.
    pub fn age(&self, entry: &AccessEntry) -> String {
        let seconds = self.age_seconds(entry);
        if seconds < 60 {
            "under 1 min ago".to_string()
        } else if seconds < 7200 {
            format!("{} min ago", seconds / 60)
        } else {
            format!("{} h ago", seconds / 3600)
        }
    }

    // -------------------------------------------------------------------------- disk

    /// The well-formed, unexpired entries in the file; anything else is ignored.
    fn read_file(&self) -> HashMap<String, AccessEntry> {
        let Some(path) = &self.path else {
            return HashMap::new();
        };
        let Ok(Value::Object(stored)) = std::fs::read_to_string(path)
            .map_err(|_| ())
            .and_then(|text| serde_json::from_str::<Value>(&text).map_err(|_| ()))
        else {
            return HashMap::new();
        };
        let now = self.now();
        let mut kept = HashMap::new();
        for (key, entry) in stored {
            let Some(at) = entry.get("at").and_then(Value::as_f64) else {
                continue;
            };
            let bytes = match entry.get("bytes") {
                None => None,
                Some(value) => match value.as_u64() {
                    Some(bytes) => Some(bytes),
                    None => continue,
                },
            };
            let outcome = match entry.get("outcome") {
                None => None,
                Some(Value::String(outcome)) if outcome == "denied" || outcome == "readable" => {
                    Some(outcome.clone())
                }
                Some(Value::String(outcome)) if outcome == "estimate" => None,
                Some(_) => continue,
            };
            if now - at < self.ttl {
                kept.insert(
                    key,
                    AccessEntry {
                        outcome,
                        bytes,
                        at,
                        columns: None,
                    },
                );
            }
        }
        kept
    }

    fn stamp(&self) -> Option<(u128, u64)> {
        let metadata = std::fs::metadata(self.path.as_ref()?).ok()?;
        let modified = metadata
            .modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_nanos();
        Some((modified, metadata.len()))
    }

    /// Take in what another process wrote: for each key the newer entry wins.
    fn merge_file(&self, inner: &mut Inner) {
        inner.seen = self.stamp();
        for (key, entry) in self.read_file() {
            let newer = match inner.entries.get(&key) {
                Some(mine) => mine.at < entry.at,
                None => true,
            };
            if newer {
                inner.entries.insert(key, entry);
            }
        }
    }

    fn sync(&self, inner: &mut Inner) {
        if self.path.is_some() && self.stamp() != inner.seen {
            self.merge_file(inner);
        }
    }

    /// Merge, then replace the file in one step. Only the key, the outcome, a byte count and a
    /// time are written: no columns, no SQL, no error text. A failed save never fails an answer.
    fn save(&self, inner: &mut Inner) {
        let Some(path) = &self.path else {
            return;
        };
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            if create_private_dir(parent).is_err() {
                return;
            }
        }
        self.merge_file(inner);
        let kept: Map<String, Value> = inner
            .entries
            .iter()
            .filter_map(|(key, entry)| Some((key.clone(), serde_json::to_value(entry).ok()?)))
            .collect();
        let Ok(bytes) = serde_json::to_vec(&kept) else {
            return;
        };
        if atomic_write(path, &bytes, ".access-cache-").is_ok() {
            inner.seen = self.stamp();
        }
    }
}

// --------------------------------------------------------------------------- assessment

/// One finding with its fix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub check: String,
    pub what: String,
    pub fix: String,
}

/// Something that could not be checked, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Gap {
    pub what: String,
    pub why: String,
}

/// What the dry run said (or the cache remembered).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrySummary {
    pub ok: bool,
    pub estimated_bytes: Option<u64>,
    pub byte_cap: Option<u64>,
    pub columns: Option<Vec<String>>,
    /// The age of a cached estimate (`12 min ago`), when it came from the cache.
    pub cached: Option<String>,
}

impl Serialize for DrySummary {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = Map::new();
        map.insert("ok".into(), json!(self.ok));
        if self.ok {
            map.insert("estimated_bytes".into(), json!(self.estimated_bytes));
            map.insert("byte_cap".into(), json!(self.byte_cap));
            map.insert("columns".into(), json!(self.columns));
            if let Some(age) = &self.cached {
                map.insert("cached".into(), json!(age));
            }
        }
        Value::Object(map).serialize(serializer)
    }
}

/// A source table's access as far as known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceLine {
    pub table: String,
    /// `denied`, `readable` or `unknown`.
    pub access: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scan_bytes: Option<u64>,
}

/// The cost and access part of a query check.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Assessment {
    pub findings: Vec<Finding>,
    pub gaps: Vec<Gap>,
    /// `None` when no dry run planned (or recalled) the query.
    pub dry: Option<DrySummary>,
    pub sources: Vec<SourceLine>,
}

impl Assessment {
    fn gap(&mut self, what: &str, why: impl Into<String>) {
        self.gaps.push(Gap {
            what: what.to_string(),
            why: why.into(),
        });
    }
}

/// What to check.
#[derive(Debug, Clone, Copy)]
pub struct CostCheck<'a> {
    pub sql: &'a str,
    /// The project to bill the dry run to; `None` means no dry run was asked for.
    pub project: Option<&'a str>,
    /// The tables the query reads (`project.dataset.table`), from the caller's parser.
    pub sources: &'a [String],
    pub byte_cap: u64,
    /// Ignore cached denials and estimates.
    pub refresh: bool,
}

/// Plans a query; `Err` carries why BigQuery could not be asked (no credentials, no network).
pub trait DryRunner {
    fn dry_run(&self, sql: &str, project: &str) -> Result<DryRunResult, String>;
}

impl<F: Fn(&str, &str) -> Result<DryRunResult, String>> DryRunner for F {
    fn dry_run(&self, sql: &str, project: &str) -> Result<DryRunResult, String> {
        self(sql, project)
    }
}

/// A [`DryRunner`] over a transport and a token, in the configured location.
pub struct BigQueryDryRunner<'a, T: TokenProvider + ?Sized> {
    pub transport: &'a dyn BqTransport,
    pub token: &'a T,
    pub location: Option<String>,
}

impl<T: TokenProvider + ?Sized> DryRunner for BigQueryDryRunner<'_, T> {
    fn dry_run(&self, sql: &str, project: &str) -> Result<DryRunResult, String> {
        dry_run(
            sql,
            project,
            self.location.as_deref(),
            self.transport,
            self.token,
        )
        .map_err(|error| error.to_string())
    }
}

fn ask(runner: &dyn DryRunner, sql: &str, project: &str) -> Result<DryRunResult, String> {
    runner.dry_run(sql, project).map_err(|error| {
        let error = if error.is_empty() {
            "the dry run failed".to_string()
        } else {
            error
        };
        clip(&error, 160)
    })
}

fn regex_table_in_error() -> &'static regex::Regex {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| {
        regex::Regex::new(r"Table\s+`?([A-Za-z0-9_\-.:$]+)").expect("valid pattern")
    })
}

fn is_denied(result: &DryRunResult) -> bool {
    result.error_reason.as_deref() == Some("accessDenied")
        || result
            .error_message
            .as_deref()
            .is_some_and(|message| message.starts_with("Access Denied"))
}

/// The table an `Access Denied` dry-run error names (`project.dataset.table`), or `None`: not a
/// denial, or no table named.
pub fn denied_table(result: &DryRunResult) -> Option<String> {
    if !is_denied(result) {
        return None;
    }
    let message = result.error_message.as_deref().unwrap_or("");
    let found = regex_table_in_error().captures(message)?.get(1)?.as_str();
    let cleaned = found.trim_end_matches(['.', ':']).replacen(':', ".", 1);
    let parts: Vec<&str> = cleaned.split('.').collect();
    (parts.len() == 3 && parts.iter().all(|part| !part.is_empty())).then(|| parts.join("."))
}

fn select_star(table: &str) -> Option<String> {
    quote_table_path(table)
        .ok()
        .map(|quoted| format!("SELECT * FROM {quoted}"))
}

fn denied_finding(table: &str, cache: &AccessCache, entry: Option<&AccessEntry>) -> Finding {
    let what = match entry {
        Some(entry) => format!(
            "{table} is not readable with the current account (cached, {}; recheck with refresh=true)",
            cache.age(entry)
        ),
        None => format!(
            "{table} is not readable with the current account (BigQuery: Access Denied, or the table does not exist in that location)"
        ),
    };
    Finding {
        check: "access".into(),
        what: clip(&what, 200),
        fix: "Ask the table's owner for read access, or use a table this account can read; once access is granted, \
              ask again with dry_run=true and refresh=true."
            .into(),
    }
}

fn source_line(table: &str, cache: &AccessCache) -> SourceLine {
    if let Some(denied) = cache.denial(table) {
        return SourceLine {
            table: table.into(),
            access: "denied".into(),
            note: Some(format!("cached, {}", cache.age(&denied))),
            scan_bytes: None,
        };
    }
    match cache.readable(table) {
        Some(known) => SourceLine {
            table: table.into(),
            access: "readable".into(),
            note: None,
            scan_bytes: known.bytes,
        },
        None => SourceLine {
            table: table.into(),
            access: "unknown".into(),
            note: None,
            scan_bytes: None,
        },
    }
}

/// The over-cap finding: the cap, the estimate, and the cheapest remedy, never "raise the cap".
pub fn over_cap_finding(sql: &str, estimated: u64, cap: u64) -> Finding {
    let first = if selects_star(sql) {
        "Name the columns you need instead of *"
    } else {
        "Drop the columns you do not use"
    };
    Finding {
        check: "dry_run".into(),
        what: format!(
            "the query would process about {} bytes ({}), over the {}-byte cap ({})",
            group_thousands(estimated),
            human_bytes(estimated),
            group_thousands(cap),
            human_bytes(cap)
        ),
        fix: clip(
            &format!(
                "{first} (BigQuery bills the columns it reads), then filter on the table's partition column. \
                 LIMIT does not cut bytes. The cap is the budget owner's call: do not raise it to get past this."
            ),
            230,
        ),
    }
}

/// The cost and access part of a query check. Every request is a free dry run in `project` (the
/// project the caller bills), never in a source project.
pub fn check_access_and_cost(
    cache: &AccessCache,
    check: &CostCheck<'_>,
    runner: &dyn DryRunner,
) -> Assessment {
    let mut sources: Vec<&str> = Vec::new();
    for table in check.sources {
        if !sources.contains(&table.as_str()) {
            sources.push(table);
        }
    }
    let mut out = Assessment::default();
    let denied: Vec<(&str, AccessEntry)> = if check.refresh {
        Vec::new()
    } else {
        sources
            .iter()
            .filter_map(|table| cache.denial(table).map(|entry| (*table, entry)))
            .collect()
    };
    out.findings.extend(
        denied
            .iter()
            .map(|(table, entry)| denied_finding(table, cache, Some(entry))),
    );

    let Some(project) = check.project else {
        if !check.refresh {
            out.sources = sources
                .iter()
                .filter(|table| cache.denial(table).is_some() || cache.readable(table).is_some())
                .map(|table| source_line(table, cache))
                .collect();
        }
        out.gap("estimated bytes and source access", NO_CONNECTION);
        return out;
    };
    if !denied.is_empty() {
        out.sources = sources
            .iter()
            .map(|table| source_line(table, cache))
            .collect();
        out.gap(
            "estimated bytes",
            "not checked: BigQuery was not asked because a source is cached as not readable; refresh=true asks again",
        );
        return out;
    }
    if let Err(error) = validate_readonly_query(check.sql) {
        out.gap(
            "BigQuery dry run",
            format!("not checked: {}", clip(&error.to_string(), 120)),
        );
        return out;
    }

    let cap = check.byte_cap;
    let remembered = if check.refresh {
        None
    } else {
        cache.estimate(project, check.sql)
    };
    if let Some(entry) = remembered {
        out.dry = Some(DrySummary {
            ok: true,
            estimated_bytes: entry.bytes,
            byte_cap: Some(cap),
            columns: entry.columns.clone(),
            cached: Some(cache.age(&entry)),
        });
        out.sources = sources
            .iter()
            .map(|table| {
                let mut line = source_line(table, cache);
                if cache.readable(table).is_none() {
                    line.access = "readable".into(); // the query planned, so it can read every source
                }
                line
            })
            .collect();
    } else {
        let result = match ask(runner, check.sql, project) {
            Ok(result) => result,
            Err(why) => {
                out.gap("BigQuery dry run", format!("not checked: {why}"));
                return out;
            }
        };
        if !result.ok {
            return rejected(cache, &sources, &result, project, runner, out);
        }
        let columns: Option<Vec<String>> = result.schema_observed.then(|| {
            result
                .schema
                .iter()
                .map(|field| clip(&format!("{} {}", field.name, field.field_type), 90))
                .collect()
        });
        out.dry = Some(DrySummary {
            ok: true,
            estimated_bytes: result.total_bytes_processed,
            byte_cap: Some(cap),
            columns: columns.clone(),
            cached: None,
        });
        if let Some(bytes) = result.total_bytes_processed {
            cache.record_estimate(project, check.sql, bytes, columns);
        }
        for table in &sources {
            // A query that plans reads only tables the account can read.
            if sources.len() == 1 && is_plain_select_star(check.sql, table) {
                cache.record_readable(table, result.total_bytes_processed);
            } else {
                cache.record_readable(table, None);
            }
        }
        out.sources = probe_sizes(cache, &sources, project, runner);
    }
    match out.dry.as_ref().and_then(|dry| dry.estimated_bytes) {
        Some(estimated) if estimated > cap => out
            .findings
            .push(over_cap_finding(check.sql, estimated, cap)),
        Some(_) => {}
        None => out.gap("estimated bytes", "BigQuery returned no estimate"),
    }
    out
}

/// After a query planned: learn the full-scan size of up to [`MAX_PROBES`] sources not known yet.
fn probe_sizes(
    cache: &AccessCache,
    sources: &[&str],
    project: &str,
    runner: &dyn DryRunner,
) -> Vec<SourceLine> {
    let mut probes = 0;
    for table in sources {
        if cache
            .readable(table)
            .is_some_and(|known| known.bytes.is_some())
        {
            continue;
        }
        if probes >= MAX_PROBES {
            break;
        }
        let Some(sql) = select_star(table) else {
            continue;
        };
        probes += 1;
        let Ok(result) = ask(runner, &sql, project) else {
            break;
        };
        if result.ok {
            if let Some(bytes) = result.total_bytes_processed {
                cache.record_readable(table, Some(bytes));
            }
        }
    }
    sources
        .iter()
        .map(|table| source_line(table, cache))
        .collect()
}

/// BigQuery rejected the query: an access error names the unreadable table, and the other
/// sources are probed one by one.
fn rejected(
    cache: &AccessCache,
    sources: &[&str],
    result: &DryRunResult,
    project: &str,
    runner: &dyn DryRunner,
    mut out: Assessment,
) -> Assessment {
    let Some(named) = denied_table(result) else {
        let location = result
            .error_location
            .as_deref()
            .map(|at| format!(" (at {at})"))
            .unwrap_or_default();
        let message = result
            .error_message
            .clone()
            .or_else(|| result.error_reason.clone())
            .unwrap_or_else(|| "no reason given".to_string());
        out.findings.push(Finding {
            check: "dry_run".into(),
            what: clip(&format!("BigQuery rejects the query{location}: {message}"), 260),
            fix: "Fix what BigQuery reports; check_query without dry_run shows type problems it can see offline.".into(),
        });
        out.dry = Some(DrySummary {
            ok: false,
            estimated_bytes: None,
            byte_cap: None,
            columns: None,
            cached: None,
        });
        return out;
    };
    cache.record_denied(&named);
    let mut unreadable = vec![named.clone()];
    let mut probes = 0;
    for table in sources {
        if table.eq_ignore_ascii_case(&named) || cache.denial(table).is_some() {
            continue;
        }
        if probes >= MAX_PROBES {
            break;
        }
        let Some(sql) = select_star(table) else {
            continue;
        };
        probes += 1;
        let Ok(probed) = ask(runner, &sql, project) else {
            break;
        };
        if probed.ok {
            cache.record_readable(table, probed.total_bytes_processed);
        } else if is_denied(&probed) {
            cache.record_denied(table);
        }
    }
    for table in sources {
        if cache.denial(table).is_some() && !unreadable.iter().any(|known| known == table) {
            unreadable.push(table.to_string());
        }
    }
    out.findings.extend(
        unreadable
            .iter()
            .map(|table| denied_finding(table, cache, None)),
    );
    out.sources = sources
        .iter()
        .map(|table| source_line(table, cache))
        .collect();
    out.dry = Some(DrySummary {
        ok: false,
        estimated_bytes: None,
        byte_cap: None,
        columns: None,
        cached: None,
    });
    out
}

/// What a table description can say about cost and access without asking BigQuery.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TableAccess {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_scan: Option<String>,
    /// `(what, why)` when the full-scan size is unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unknown: Option<(String, String)>,
    /// The call that would find out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

/// The cost and access facts a table description shows, from the cache only.
pub fn describe_access(cache: &AccessCache, table: &str) -> TableAccess {
    let mut out = TableAccess::default();
    if let Some(denied) = cache.denial(table) {
        out.access = Some(format!(
            "not readable with the current account (cached, {}; recheck with check_query dry_run=true refresh=true)",
            cache.age(&denied)
        ));
    }
    if let Some((known, bytes)) = cache
        .readable(table)
        .and_then(|known| known.bytes.map(|bytes| (known, bytes)))
    {
        out.full_scan = Some(format!(
            "{} bytes ({}), from a dry run, cached {}",
            group_thousands(bytes),
            human_bytes(bytes),
            cache.age(&known)
        ));
        return out;
    }
    out.unknown = Some((
        "full-scan size".into(),
        "unknown until a dry run has been made".into(),
    ));
    if let Some(sql) = select_star(table) {
        out.next = Some(format!(
            "check_query dry_run=true project=<billing project> sql=\"{sql}\" makes the dry run (free)."
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dryrun::Field;
    use crate::env::MapEnv;
    use crate::transport::{HttpMethod, MockTransport};
    use crate::util::ManualClock;
    use std::cell::RefCell;

    fn cache(clock: &ManualClock) -> AccessCache {
        AccessCache::new(DEFAULT_TTL_SECONDS)
            .with_clock(clock.clock())
            .with_identity(|| "acct".to_string())
    }

    /// A runner answering by SQL, recording what it was asked.
    struct Script {
        answers: Vec<(String, Result<DryRunResult, String>)>,
        asked: RefCell<Vec<String>>,
    }

    impl Script {
        fn new(answers: Vec<(&str, Result<DryRunResult, String>)>) -> Self {
            Self {
                answers: answers
                    .into_iter()
                    .map(|(sql, answer)| (sql.to_string(), answer))
                    .collect(),
                asked: RefCell::new(Vec::new()),
            }
        }
    }

    impl DryRunner for Script {
        fn dry_run(&self, sql: &str, project: &str) -> Result<DryRunResult, String> {
            assert_eq!(project, "bill");
            self.asked.borrow_mut().push(sql.to_string());
            self.answers
                .iter()
                .find(|(want, _)| want == sql)
                .map(|(_, answer)| answer.clone())
                .unwrap_or_else(|| panic!("unexpected dry run: {sql}"))
        }
    }

    fn planned(bytes: u64) -> Result<DryRunResult, String> {
        Ok(DryRunResult::planned(
            vec![Field::new("id", "INT64")],
            Some(bytes),
        ))
    }

    fn denied_on(table: &str) -> Result<DryRunResult, String> {
        Ok(DryRunResult::failed(
            Some("accessDenied"),
            &format!("Access Denied: Table {table}: User does not have permission"),
        ))
    }

    fn sources(tables: &[&str]) -> Vec<String> {
        tables.iter().map(|t| t.to_string()).collect()
    }

    #[test]
    fn human_bytes_matches_python() {
        assert_eq!(human_bytes(0), "0 bytes");
        assert_eq!(human_bytes(1023), "1023 bytes");
        assert_eq!(human_bytes(1024), "1.0 KiB");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(1024 * 1024 - 40), "1024.0 KiB");
        assert_eq!(human_bytes(1024 * 1024 - 52), "1023.9 KiB");
        assert_eq!(human_bytes(5 * 1024u64.pow(3)), "5.0 GiB");
        assert_eq!(human_bytes(3 * 1024u64.pow(5)), "3072.0 TiB");
    }

    #[test]
    fn sql_hash_ignores_layout_but_not_names() {
        assert_eq!(
            sql_hash("select a from t"),
            sql_hash("SELECT  a\nFROM t -- note")
        );
        assert_ne!(sql_hash("SELECT a FROM t"), sql_hash("SELECT a FROM u"));
        assert_eq!(sql_hash("SELECT 1").len(), 32);
    }

    #[test]
    fn remembers_denials_and_readable_tables_until_they_expire() {
        let clock = ManualClock::new(10_000.0);
        let cache = cache(&clock);
        cache.record_denied("P.D.Secret");
        assert!(
            cache.denial("p.d.secret").is_some(),
            "table names compare case-insensitively"
        );
        assert!(cache.readable("p.d.secret").is_none());
        cache.record_readable("p.d.t", Some(4096));
        cache.record_readable("p.d.t", None);
        assert_eq!(
            cache.readable("p.d.t").unwrap().bytes,
            Some(4096),
            "a known size is kept"
        );
        clock.advance(125.0);
        assert_eq!(cache.age(&cache.readable("p.d.t").unwrap()), "2 min ago");
        clock.advance(DEFAULT_TTL_SECONDS);
        assert!(cache.denial("p.d.secret").is_none() && cache.readable("p.d.t").is_none());
    }

    #[test]
    fn age_wording() {
        let clock = ManualClock::new(0.0);
        let cache = cache(&clock);
        let entry = AccessEntry {
            outcome: None,
            bytes: None,
            at: 0.0,
            columns: None,
        };
        for (seconds, expected) in [
            (0.0, "under 1 min ago"),
            (59.0, "under 1 min ago"),
            (60.0, "1 min ago"),
            (7199.0, "119 min ago"),
            (7200.0, "2 h ago"),
        ] {
            clock.set(seconds);
            assert_eq!(cache.age(&entry), expected);
        }
    }

    #[test]
    fn entries_are_per_account() {
        let clock = ManualClock::new(0.0);
        let account = Arc::new(Mutex::new("a".to_string()));
        let current = account.clone();
        let cache = AccessCache::new(60.0)
            .with_clock(clock.clock())
            .with_identity(move || lock(&current).clone());
        cache.record_denied("p.d.t");
        cache.record_estimate("bill", "SELECT 1", 10, None);
        *lock(&account) = "b".to_string();
        assert!(cache.denial("p.d.t").is_none());
        assert!(cache.estimate("bill", "SELECT 1").is_none());
    }

    #[test]
    fn zero_ttl_turns_the_cache_off() {
        let cache = AccessCache::new(0.0).with_identity(|| "x".into());
        assert!(!cache.enabled());
        cache.record_denied("p.d.t");
        assert!(cache.denial("p.d.t").is_none());
    }

    #[test]
    fn keeps_at_most_max_entries() {
        let clock = ManualClock::new(0.0);
        let cache = cache(&clock);
        for index in 0..=MAX_ENTRIES {
            clock.advance(1.0);
            cache.record_denied(&format!("p.d.t{index}"));
        }
        assert!(
            cache.denial("p.d.t0").is_none(),
            "the oldest entry is dropped"
        );
        assert!(cache.denial(&format!("p.d.t{MAX_ENTRIES}")).is_some());
        assert_eq!(lock(&cache.inner).entries.len(), MAX_ENTRIES);
    }

    #[test]
    fn file_holds_no_sql_columns_or_errors_and_is_shared() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("access-cache.json");
        let clock = ManualClock::new(1_000.0);
        let first = cache(&clock).with_path(&path);
        first.record_estimate(
            "bill",
            "SELECT secret_column FROM t",
            77,
            Some(vec!["secret_column INT64".into()]),
        );
        first.record_denied("p.d.hidden");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("secret_column") && !text.contains("SELECT"),
            "{text}"
        );
        let stored: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            stored["t|acct|p.d.hidden"],
            json!({"outcome": "denied", "at": 1000.0})
        );

        let second = cache(&clock).with_path(&path);
        assert!(second.denial("p.d.hidden").is_some());
        assert_eq!(
            second
                .estimate("bill", "SELECT secret_column FROM t")
                .unwrap()
                .bytes,
            Some(77)
        );

        // Two processes writing in turn keep both sets of facts.
        clock.advance(1.0);
        second.record_readable("p.d.mine", Some(5));
        clock.advance(1.0);
        first.record_readable("p.d.theirs", None);
        let merged = cache(&clock).with_path(&path);
        assert!(merged.readable("p.d.mine").is_some() && merged.readable("p.d.theirs").is_some());
        assert!(
            first.readable("p.d.mine").is_some(),
            "a running process picks up the other's writes"
        );
        let leftovers = std::fs::read_dir(path.parent().unwrap()).unwrap().count();
        assert_eq!(leftovers, 1, "no temporary files are left behind");
    }

    #[test]
    fn malformed_or_expired_file_entries_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("access-cache.json");
        std::fs::write(
            &path,
            json!({
                "t|acct|p.d.ok": {"outcome": "denied", "at": 9_990.0},
                "t|acct|p.d.old": {"outcome": "denied", "at": 1.0},
                "t|acct|p.d.bad_bytes": {"outcome": "readable", "bytes": true, "at": 9_990.0},
                "t|acct|p.d.bad_outcome": {"outcome": "maybe", "at": 9_990.0},
                "t|acct|p.d.no_time": {"outcome": "denied"},
            })
            .to_string(),
        )
        .unwrap();
        let loaded = cache(&ManualClock::new(10_000.0)).with_path(&path);
        assert!(loaded.denial("p.d.ok").is_some());
        for table in ["p.d.old", "p.d.bad_bytes", "p.d.bad_outcome", "p.d.no_time"] {
            assert!(
                loaded.denial(table).is_none() && loaded.readable(table).is_none(),
                "{table}"
            );
        }
        std::fs::write(&path, "not json").unwrap();
        assert!(cache(&ManualClock::new(10_000.0))
            .with_path(&path)
            .denial("p.d.ok")
            .is_none());
    }

    #[test]
    fn environment_configures_ttl_and_file() {
        let dir = tempfile::tempdir().unwrap();
        let env = MapEnv::new()
            .with(TTL_ENV, "120")
            .with(FILE_ENV, "user")
            .with("XDG_CACHE_HOME", dir.path().to_string_lossy());
        let cache = AccessCache::from_environment(&env, None);
        assert_eq!(cache.ttl(), 120.0);
        assert_eq!(
            cache.path().unwrap(),
            dir.path().join("kumosql").join("access-cache.json")
        );

        let env = MapEnv::new().with(TTL_ENV, "soon");
        let cache = AccessCache::from_environment(&env, None);
        assert_eq!(cache.ttl(), DEFAULT_TTL_SECONDS);
        assert!(cache.path().is_none());
        assert!(!AccessCache::from_environment(&MapEnv::new().with(TTL_ENV, "0"), None).enabled());
    }

    #[test]
    fn a_file_inside_the_project_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("repo");
        std::fs::create_dir_all(project.join("sub")).unwrap();
        let inside = [
            project.join("access.json"),
            project.join("sub").join("..").join("x.json"),
            project.join("new").join("deep").join("x.json"),
        ];
        for path in inside {
            let env = MapEnv::new().with(FILE_ENV, path.to_string_lossy());
            let cache = AccessCache::from_environment(&env, Some(&project));
            assert!(cache.path().is_none(), "{}", path.display());
            assert_eq!(cache.refused_path(), Some(path.as_path()));
            assert!(cache
                .warning()
                .unwrap()
                .contains("inside the project folder"));
            cache.with_identity(|| "x".into()).record_denied("p.d.t");
            assert!(!path.exists(), "nothing is written into the project");
        }
        let escaping = project.join("..").join("outside.json");
        let env = MapEnv::new().with(FILE_ENV, escaping.to_string_lossy());
        let cache = AccessCache::from_environment(&env, Some(&project));
        assert!(
            cache.path().is_some(),
            "a path that leaves the project is fine"
        );
        let sibling = dir.path().join("repo-other").join("x.json");
        assert!(
            !is_inside(&sibling, &project),
            "a sibling with the same prefix is outside"
        );
        if cfg!(windows) {
            let shouted = PathBuf::from(project.to_string_lossy().to_uppercase()).join("x.json");
            assert!(
                is_inside(&shouted, &project),
                "Windows paths compare case-insensitively"
            );
        }
    }

    #[test]
    fn denied_table_reads_bigquery_messages() {
        let cases = [
            (
                "Access Denied: Table my-proj:ds.tbl: User does not have permission",
                Some("my-proj.ds.tbl"),
            ),
            ("Access Denied: Table `p.d.t`.", Some("p.d.t")),
            (
                "Access Denied: Project p: User does not have bigquery.jobs.create",
                None,
            ),
            ("Not found: Table p:d.t was not found", None),
        ];
        for (message, expected) in cases {
            let result = DryRunResult::failed(None, message);
            assert_eq!(denied_table(&result).as_deref(), expected, "{message}");
        }
        let by_reason = DryRunResult::failed(Some("accessDenied"), "Table p:d.t: no");
        assert_eq!(denied_table(&by_reason).as_deref(), Some("p.d.t"));
    }

    #[test]
    fn no_project_means_no_request_and_cached_facts_only() {
        let clock = ManualClock::new(0.0);
        let cache = cache(&clock);
        cache.record_readable("p.d.known", Some(2048));
        let runner = Script::new(vec![]);
        let list = sources(&["p.d.known", "p.d.new"]);
        let check = CostCheck {
            sql: "SELECT * FROM p.d.known",
            project: None,
            sources: &list,
            byte_cap: 1 << 30,
            refresh: false,
        };
        let out = check_access_and_cost(&cache, &check, &runner);
        assert!(runner.asked.borrow().is_empty());
        assert_eq!(
            out.gaps,
            vec![Gap {
                what: "estimated bytes and source access".into(),
                why: NO_CONNECTION.into()
            }]
        );
        assert_eq!(
            out.sources,
            vec![SourceLine {
                table: "p.d.known".into(),
                access: "readable".into(),
                note: None,
                scan_bytes: Some(2048)
            }]
        );
        assert!(out.dry.is_none());
    }

    #[test]
    fn a_planned_query_records_estimates_and_probes_sizes() {
        let clock = ManualClock::new(0.0);
        let cache = cache(&clock);
        let sql = "SELECT id FROM `p.d.a` JOIN `p.d.b` USING (id)";
        let runner = Script::new(vec![
            (sql, planned(5_000)),
            ("SELECT * FROM `p.d.a`", planned(3_000)),
            ("SELECT * FROM `p.d.b`", planned(4_000)),
        ]);
        let list = sources(&["p.d.a", "p.d.b", "p.d.a"]);
        let check = CostCheck {
            sql,
            project: Some("bill"),
            sources: &list,
            byte_cap: 1 << 30,
            refresh: false,
        };
        let out = check_access_and_cost(&cache, &check, &runner);
        assert!(out.findings.is_empty() && out.gaps.is_empty());
        let dry = out.dry.clone().unwrap();
        assert_eq!(
            (dry.ok, dry.estimated_bytes, dry.columns),
            (true, Some(5_000), Some(vec!["id INT64".to_string()]))
        );
        assert_eq!(
            out.sources.iter().map(|s| s.scan_bytes).collect::<Vec<_>>(),
            vec![Some(3_000), Some(4_000)]
        );
        assert_eq!(runner.asked.borrow().len(), 3);
        let json = serde_json::to_value(&out).unwrap();
        assert_eq!(
            json["dry"],
            json!({"ok": true, "estimated_bytes": 5000, "byte_cap": 1u64 << 30, "columns": ["id INT64"]})
        );

        // The same query again comes from the cache, with nothing sent.
        clock.advance(90.0);
        let again = check_access_and_cost(&cache, &check, &runner);
        assert_eq!(runner.asked.borrow().len(), 3);
        assert_eq!(again.dry.unwrap().cached.as_deref(), Some("1 min ago"));
        assert!(again.sources.iter().all(|s| s.access == "readable"));

        // refresh=true asks again.
        let refreshed = CostCheck {
            refresh: true,
            ..check
        };
        check_access_and_cost(&cache, &refreshed, &runner);
        assert_eq!(
            runner.asked.borrow().len(),
            4,
            "sizes are known now, so only the query is planned"
        );
    }

    #[test]
    fn plain_select_star_learns_the_full_scan_size() {
        let clock = ManualClock::new(0.0);
        let cache = cache(&clock);
        let runner = Script::new(vec![("SELECT * FROM `p.d.t`", planned(9_999))]);
        let list = sources(&["p.d.t"]);
        let check = CostCheck {
            sql: "SELECT * FROM `p.d.t`",
            project: Some("bill"),
            sources: &list,
            byte_cap: 1 << 30,
            refresh: false,
        };
        check_access_and_cost(&cache, &check, &runner);
        assert_eq!(
            runner.asked.borrow().len(),
            1,
            "no separate probe is needed"
        );
        let described = describe_access(&cache, "p.d.t");
        assert_eq!(
            described.full_scan.as_deref(),
            Some("9,999 bytes (9.8 KiB), from a dry run, cached under 1 min ago")
        );
    }

    #[test]
    fn over_cap_answers_with_the_remedy_never_raise_the_cap() {
        let clock = ManualClock::new(0.0);
        let cache = cache(&clock);
        let sql = "SELECT * FROM `p.d.big`";
        let runner = Script::new(vec![(sql, planned(5 * 1024u64.pow(3)))]);
        let list = sources(&["p.d.big"]);
        let check = CostCheck {
            sql,
            project: Some("bill"),
            sources: &list,
            byte_cap: 1 << 30,
            refresh: false,
        };
        let out = check_access_and_cost(&cache, &check, &runner);
        let finding = &out.findings[0];
        assert_eq!(finding.check, "dry_run");
        assert_eq!(
            finding.what,
            "the query would process about 5,368,709,120 bytes (5.0 GiB), over the 1,073,741,824-byte cap (1.0 GiB)"
        );
        assert!(finding
            .fix
            .starts_with("Name the columns you need instead of *"));
        assert!(
            finding.fix.contains("partition column")
                && finding.fix.contains("LIMIT does not cut bytes")
        );
        assert!(finding.fix.contains("do not raise it"));
        let unstarred = over_cap_finding("SELECT a, COUNT(*) FROM t GROUP BY a", 10, 1);
        assert!(unstarred.fix.starts_with("Drop the columns you do not use"));
    }

    #[test]
    fn access_denied_names_the_table_and_probes_the_others() {
        let clock = ManualClock::new(0.0);
        let cache = cache(&clock);
        let sql =
            "SELECT * FROM `p.d.secret` JOIN `p.d.open` USING (id) JOIN `p.d.also` USING (id)";
        let runner = Script::new(vec![
            (sql, denied_on("p:d.secret")),
            ("SELECT * FROM `p.d.open`", planned(100)),
            ("SELECT * FROM `p.d.also`", denied_on("p:d.also")),
        ]);
        let list = sources(&["p.d.secret", "p.d.open", "p.d.also"]);
        let check = CostCheck {
            sql,
            project: Some("bill"),
            sources: &list,
            byte_cap: 1 << 30,
            refresh: false,
        };
        let out = check_access_and_cost(&cache, &check, &runner);
        let unreadable: Vec<&str> = out
            .findings
            .iter()
            .map(|f| f.what.split(' ').next().unwrap())
            .collect();
        assert_eq!(unreadable, vec!["p.d.secret", "p.d.also"]);
        assert_eq!(
            out.dry,
            Some(DrySummary {
                ok: false,
                estimated_bytes: None,
                byte_cap: None,
                columns: None,
                cached: None
            })
        );
        assert_eq!(
            serde_json::to_value(&out).unwrap()["dry"],
            json!({"ok": false})
        );
        let access: Vec<&str> = out.sources.iter().map(|s| s.access.as_str()).collect();
        assert_eq!(access, vec!["denied", "readable", "denied"]);

        // The next check says so from the cache, without asking BigQuery.
        let asked = runner.asked.borrow().len();
        let again = check_access_and_cost(&cache, &check, &runner);
        assert_eq!(runner.asked.borrow().len(), asked);
        assert!(again.findings[0]
            .what
            .contains("cached, under 1 min ago; recheck with refresh=true"));
        assert!(again.gaps[0].why.contains("cached as not readable"));
    }

    #[test]
    fn other_rejections_are_reported_with_their_location() {
        let clock = ManualClock::new(0.0);
        let cache = cache(&clock);
        let mut failure = DryRunResult::failed(Some("invalidQuery"), "Unrecognized name: nope");
        failure.error_location = Some("query".into());
        let runner = Script::new(vec![("SELECT nope FROM t", Ok(failure))]);
        let check = CostCheck {
            sql: "SELECT nope FROM t",
            project: Some("bill"),
            sources: &[],
            byte_cap: 1,
            refresh: false,
        };
        let out = check_access_and_cost(&cache, &check, &runner);
        assert_eq!(
            out.findings[0].what,
            "BigQuery rejects the query (at query): Unrecognized name: nope"
        );
    }

    #[test]
    fn unreachable_bigquery_and_writes_are_gaps_not_findings() {
        let clock = ManualClock::new(0.0);
        let cache = cache(&clock);
        let runner = Script::new(vec![("SELECT 1", Err("no BigQuery credentials".into()))]);
        let check = CostCheck {
            sql: "SELECT 1",
            project: Some("bill"),
            sources: &[],
            byte_cap: 1,
            refresh: false,
        };
        let out = check_access_and_cost(&cache, &check, &runner);
        assert_eq!(
            out.gaps,
            vec![Gap {
                what: "BigQuery dry run".into(),
                why: "not checked: no BigQuery credentials".into()
            }]
        );

        let write = CostCheck {
            sql: "DELETE FROM d.t WHERE TRUE",
            ..check
        };
        let out = check_access_and_cost(&cache, &write, &runner);
        assert_eq!(
            out.gaps[0].why,
            format!("not checked: {}", crate::sql_validation::READONLY_MESSAGE)
        );
        assert_eq!(runner.asked.borrow().len(), 1);
    }

    #[test]
    fn no_estimate_is_a_gap() {
        let clock = ManualClock::new(0.0);
        let runner = Script::new(vec![("SELECT 1", Ok(DryRunResult::planned(vec![], None)))]);
        let check = CostCheck {
            sql: "SELECT 1",
            project: Some("bill"),
            sources: &[],
            byte_cap: 1,
            refresh: false,
        };
        let out = check_access_and_cost(&cache(&clock), &check, &runner);
        assert_eq!(
            out.gaps[0],
            Gap {
                what: "estimated bytes".into(),
                why: "BigQuery returned no estimate".into()
            }
        );
    }

    #[test]
    fn describe_access_without_facts_suggests_the_dry_run() {
        let clock = ManualClock::new(0.0);
        let cache = cache(&clock);
        let out = describe_access(&cache, "p.d.t");
        assert_eq!(
            out.unknown,
            Some((
                "full-scan size".into(),
                "unknown until a dry run has been made".into()
            ))
        );
        assert_eq!(
            out.next.as_deref(),
            Some("check_query dry_run=true project=<billing project> sql=\"SELECT * FROM `p.d.t`\" makes the dry run (free).")
        );
        cache.record_denied("p.d.t");
        assert!(describe_access(&cache, "p.d.t")
            .access
            .unwrap()
            .starts_with("not readable with the current account (cached"));
        assert!(describe_access(&cache, "not a table").next.is_none());
    }

    #[test]
    fn bigquery_runner_goes_through_the_transport() {
        let mock = MockTransport::new();
        mock.on(HttpMethod::Post, "/projects/bill/jobs", 200, json!({"statistics": {"totalBytesProcessed": "42", "query": {"schema": {"fields": []}}}}));
        let runner = BigQueryDryRunner {
            transport: &mock,
            token: "tok",
            location: Some("EU".into()),
        };
        let clock = ManualClock::new(0.0);
        let check = CostCheck {
            sql: "SELECT 1",
            project: Some("bill"),
            sources: &[],
            byte_cap: 100,
            refresh: false,
        };
        let out = check_access_and_cost(&cache(&clock), &check, &runner);
        assert_eq!(out.dry.unwrap().estimated_bytes, Some(42));
        assert_eq!(
            mock.requests()[0].body.as_ref().unwrap()["jobReference"]["location"],
            "EU"
        );

        let offline = BigQueryDryRunner {
            transport: &MockTransport::new(),
            token: "tok",
            location: None,
        };
        let out = check_access_and_cost(&cache(&clock), &check, &offline);
        assert!(out.gaps[0]
            .why
            .starts_with("not checked: Could not connect to BigQuery"));
    }
}

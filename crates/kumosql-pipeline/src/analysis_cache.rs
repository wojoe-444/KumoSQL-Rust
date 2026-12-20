//! An on-disk cache of the two expensive steps of a project analysis: reading each model's SQL
//! (`analyse_script_with`) and tracing each query's columns ([`crate::lineage::trace_query`]).
//!
//! # What is cached, and why a hit cannot change a result
//!
//! * **Parses.** The result of reading one script is a function of the script text and of the
//!   project's `CREATE PROCEDURE` and `CREATE TABLE FUNCTION` definitions. The key is a SHA-256 of
//!   the text, a fingerprint of those definitions, the cache format, the KumoSQL version and (for a
//!   source checkout) its commit.
//! * **Lineage.** A traced query is a function of the query and of what the tracer asks the
//!   catalog about tables: which table a name resolves to, its columns, its column types and
//!   whether it is known not to exist. The key is the hash of the query (its parsed form) and the
//!   tracing limits; the entry also records every answer the catalog gave while tracing. A hit
//!   replays those questions against the *current* catalog and is used only when every answer is
//!   the same. When an upstream model's output columns change, the questions its readers asked
//!   get another answer, so their entries are not used and the readers are traced again, while a
//!   change that leaves the columns alone leaves the readers' entries valid.
//!
//! An entry that cannot be read, is for another format, version or key, or does not parse back is
//! a miss: the step is computed as if there were no cache. A trace that hit the time limit is never
//! stored.
//!
//! # Where it lives
//!
//! The cache is a folder the caller chooses ([`default_dir`] when none is given: the per-user cache
//! folder, or `analysis-cache` in `KUMOSQL_HOME`). **Never inside the analyzed project**
//! ([`is_inside`] lets a caller refuse it). Entries are JSON files, written to a private temporary
//! file renamed over the entry, so a reader sees an old entry or a new one. A write that fails is
//! counted ([`AnalysisCacheStats::write_failures`]) and otherwise ignored. A cache holds script text and
//! column names of the projects it analysed: treat it like the project. [`clear`] empties it.
//!
//! The cache is off unless a caller builds one ([`AnalysisCache::new`]) and gives it to the loader
//! ([`crate::loader::LoadOptions::cache`]).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use indexmap::IndexMap;
use kumosql_sql::ast::{Query, TableName};
use kumosql_sql::scripts::{Procedure, ScriptAnalysis, TableFunction};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{PipelineError, Result};
use crate::fs_paths;
use crate::lineage::{trace_query, Catalog, LineageLimits, TraceError, TracedQuery};

/// The entry format. Raise it when what an entry holds, or what a key covers, changes.
pub const FORMAT: u32 = 2;
/// The file that marks a folder as an analysis cache (see [`clear`]).
pub const MARKER_FILE: &str = "kumosql-analysis-cache.json";
/// The environment variable that names the cache folder, like the other KumoSQL caches.
pub const DIR_ENV: &str = "KUMOSQL_CACHE_DIR";
const PARSE_DIR: &str = "parse";
const TRACE_DIR: &str = "trace";
/// Hex characters of the SHA-256 key used for entry filenames (128-bit prefix) to stay well
/// under Windows `MAX_PATH`; the full 64-char key is still checked inside every entry file.
const FILE_KEY_LEN: usize = 32;
const MAX_ENTRY_BYTES: u64 = 256 * 1024 * 1024;

/// The folder used when the caller names none: `analysis` in the per-user cache folder
/// (`KUMOSQL_CACHE_DIR` when set), or `analysis-cache` in `KUMOSQL_HOME` when that is set, so a
/// run pointed at a folder of its own leaves nothing in the user's real cache.
pub fn default_dir() -> PathBuf {
    if std::env::var(DIR_ENV).is_ok_and(|v| !v.trim().is_empty()) {
        return kumosql_core::paths::cache_dir().join("analysis");
    }
    match std::env::var("KUMOSQL_HOME") {
        Ok(home) if !home.trim().is_empty() => PathBuf::from(home).join("analysis-cache"),
        _ => kumosql_core::paths::cache_dir().join("analysis"),
    }
}

/// Whether `path` is `root` or lies inside it, comparing real locations where they exist.
pub fn is_inside(path: &Path, root: &Path) -> bool {
    let resolve = |p: &Path| {
        let absolute = if p.is_absolute() {
            p.to_path_buf()
        } else {
            std::env::current_dir().unwrap_or_default().join(p)
        };
        // the deepest existing ancestor is resolved, the rest is appended as written
        let mut existing = absolute.clone();
        let mut rest = Vec::new();
        while fs_paths::symlink_metadata(&existing).is_err() {
            match existing.file_name() {
                Some(name) => rest.push(name.to_os_string()),
                None => break,
            }
            if !existing.pop() {
                break;
            }
        }
        let mut base = existing.canonicalize().unwrap_or(existing);
        for name in rest.into_iter().rev() {
            base.push(name);
        }
        base.to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches("//?/")
            .trim_end_matches('/')
            .to_lowercase()
    };
    let (path, root) = (resolve(path), resolve(root));
    path == root || path.starts_with(&format!("{root}/"))
}

/// What the cache did during a run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnalysisCacheStats {
    /// Scripts whose reading came from the cache.
    pub parse_hits: u64,
    /// Scripts read again (no entry, or an entry that could not be used).
    pub parse_misses: u64,
    /// Queries whose column trace came from the cache.
    pub lineage_hits: u64,
    /// Queries traced again (every miss, including the invalidated ones).
    pub lineage_misses: u64,
    /// Of the lineage misses: an entry existed, but what the query reads (a table's columns)
    /// changed since it was written.
    pub lineage_invalidated: u64,
    /// Entries that could not be written (the run is not affected).
    pub write_failures: u64,
}

impl AnalysisCacheStats {
    /// Whether the cache was asked for anything.
    pub fn is_empty(&self) -> bool {
        *self == AnalysisCacheStats::default()
    }

    /// One line for a person: `analysis cache: parse 9 hits, 1 miss; lineage 7 hits, 3 misses
    /// (2 invalidated by a change upstream)`.
    pub fn summary(&self) -> String {
        let count = |n: u64, word: &str| format!("{n} {word}{}", if n == 1 { "" } else { "s" });
        let mut line = format!(
            "analysis cache: parse {}, {}; lineage {}, {}",
            count(self.parse_hits, "hit"),
            count(self.parse_misses, "miss").replace("misss", "misses"),
            count(self.lineage_hits, "hit"),
            count(self.lineage_misses, "miss").replace("misss", "misses"),
        );
        if self.lineage_invalidated > 0 {
            line.push_str(&format!(
                " ({} invalidated by a change upstream)",
                self.lineage_invalidated
            ));
        }
        if self.write_failures > 0 {
            line.push_str(&format!(
                "; {} not written",
                count(self.write_failures, "entry").replace("entrys", "entries")
            ));
        }
        line
    }
}

#[derive(Debug, Default)]
struct Counters {
    parse_hits: AtomicU64,
    parse_misses: AtomicU64,
    lineage_hits: AtomicU64,
    lineage_misses: AtomicU64,
    lineage_invalidated: AtomicU64,
    write_failures: AtomicU64,
}

fn bump(counter: &AtomicU64) {
    counter.fetch_add(1, Ordering::Relaxed);
}

/// A handle on a cache folder and the counters of the runs that used it.
#[derive(Debug)]
pub struct AnalysisCache {
    dir: PathBuf,
    counters: Counters,
}

// Two handles are equal when they name the same folder (so options holding one can be compared).
impl PartialEq for AnalysisCache {
    fn eq(&self, other: &Self) -> bool {
        self.dir == other.dir
    }
}

impl Eq for AnalysisCache {}

/// A fingerprint of the project's procedures and table functions: part of every parse key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptContext(String);

impl ScriptContext {
    /// Fingerprint the definitions a script's reading may use.
    pub fn new(
        procedures: &IndexMap<String, Procedure>,
        functions: &IndexMap<String, TableFunction>,
    ) -> Option<ScriptContext> {
        if procedures.is_empty() && functions.is_empty() {
            return Some(ScriptContext(String::new()));
        }
        let procedures = serde_json::to_vec(procedures).ok()?;
        let functions = serde_json::to_vec(functions).ok()?;
        Some(ScriptContext(digest(&[&procedures, &functions])))
    }
}

#[derive(Serialize)]
struct EntryOut<'a, T: Serialize> {
    format: u32,
    kumosql_version: &'a str,
    kumosql_commit: Option<&'a str>,
    kind: &'a str,
    key: &'a str,
    body: &'a T,
}

#[derive(Deserialize)]
struct EntryIn<T> {
    format: u32,
    kumosql_version: String,
    kumosql_commit: Option<String>,
    kind: String,
    key: String,
    body: T,
}

#[derive(Serialize, Deserialize)]
struct TraceBody {
    /// Every answer the catalog gave while the query was traced.
    lookups: Vec<Lookup>,
    traced: TracedQuery,
}

/// One question the tracer asked a catalog, with the answer it got.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "ask", rename_all = "snake_case")]
enum Lookup {
    Resolve {
        table: TableName,
        found: Option<String>,
    },
    Columns {
        key: String,
        found: Option<Vec<String>>,
    },
    ColumnType {
        key: String,
        column: String,
        found: Option<String>,
    },
    Missing {
        key: String,
        found: bool,
    },
}

impl Lookup {
    /// Whether `catalog` gives the answer it gave when this was recorded.
    fn holds(&self, catalog: &dyn Catalog) -> bool {
        match self {
            Lookup::Resolve { table, found } => catalog.resolve(table) == *found,
            Lookup::Columns { key, found } => catalog.columns(key) == *found,
            Lookup::ColumnType { key, column, found } => catalog.column_type(key, column) == *found,
            Lookup::Missing { key, found } => catalog.missing(key) == *found,
        }
    }
}

/// A catalog that remembers each distinct question and answer.
struct Recording<'a> {
    inner: &'a dyn Catalog,
    seen: RefCell<BTreeMap<String, Lookup>>,
}

impl Recording<'_> {
    fn note(&self, id: String, lookup: Lookup) {
        self.seen.borrow_mut().entry(id).or_insert(lookup);
    }
}

impl Catalog for Recording<'_> {
    fn resolve(&self, table: &TableName) -> Option<String> {
        let found = self.inner.resolve(table);
        self.note(
            format!("r\u{1}{}", serde_json::to_string(table).unwrap_or_default()),
            Lookup::Resolve {
                table: table.clone(),
                found: found.clone(),
            },
        );
        found
    }

    fn columns(&self, key: &str) -> Option<Vec<String>> {
        let found = self.inner.columns(key);
        self.note(
            format!("c\u{1}{key}"),
            Lookup::Columns {
                key: key.to_string(),
                found: found.clone(),
            },
        );
        found
    }

    fn column_type(&self, key: &str, column: &str) -> Option<String> {
        let found = self.inner.column_type(key, column);
        self.note(
            format!("t\u{1}{key}\u{1}{column}"),
            Lookup::ColumnType {
                key: key.to_string(),
                column: column.to_string(),
                found: found.clone(),
            },
        );
        found
    }

    fn missing(&self, key: &str) -> bool {
        let found = self.inner.missing(key);
        self.note(
            format!("m\u{1}{key}"),
            Lookup::Missing {
                key: key.to_string(),
                found,
            },
        );
        found
    }
}

fn digest(parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part);
    }
    hex::encode(hasher.finalize())
}

fn commit() -> Option<&'static str> {
    kumosql_prover::kumosql_commit()
}

impl AnalysisCache {
    /// A cache in `dir`. Nothing is created until the first entry is written.
    pub fn new(dir: impl Into<PathBuf>) -> Arc<AnalysisCache> {
        Arc::new(AnalysisCache {
            dir: dir.into(),
            counters: Counters::default(),
        })
    }

    /// The cache folder.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// What the cache did so far.
    pub fn stats(&self) -> AnalysisCacheStats {
        let load = |c: &AtomicU64| c.load(Ordering::Relaxed);
        AnalysisCacheStats {
            parse_hits: load(&self.counters.parse_hits),
            parse_misses: load(&self.counters.parse_misses),
            lineage_hits: load(&self.counters.lineage_hits),
            lineage_misses: load(&self.counters.lineage_misses),
            lineage_invalidated: load(&self.counters.lineage_invalidated),
            write_failures: load(&self.counters.write_failures),
        }
    }

    fn key(&self, kind: &str, parts: &[&[u8]]) -> String {
        let format = FORMAT.to_le_bytes();
        let mut all: Vec<&[u8]> = vec![
            &format,
            kind.as_bytes(),
            kumosql_prover::KUMOSQL_VERSION.as_bytes(),
            commit().unwrap_or("").as_bytes(),
        ];
        all.extend_from_slice(parts);
        digest(&all)
    }

    fn entry_path(&self, kind: &str, key: &str) -> PathBuf {
        let short = &key[..FILE_KEY_LEN.min(key.len())];
        self.dir.join(kind).join(format!("{short}.json"))
    }

    fn read<T: DeserializeOwned>(&self, kind: &str, key: &str) -> Option<T> {
        let path = self.entry_path(kind, key);
        let meta = fs_paths::metadata(&path).ok()?;
        if !meta.is_file() || meta.len() > MAX_ENTRY_BYTES {
            return None;
        }
        let bytes = fs_paths::read(&path).ok()?;
        let entry: EntryIn<T> = serde_json::from_slice(&bytes).ok()?;
        (entry.format == FORMAT
            && entry.kumosql_version == kumosql_prover::KUMOSQL_VERSION
            && entry.kumosql_commit.as_deref() == commit()
            && entry.kind == kind
            && entry.key == key)
            .then_some(entry.body)
    }

    fn write<T: Serialize>(&self, kind: &str, key: &str, body: &T) {
        if self.try_write(kind, key, body).is_none() {
            bump(&self.counters.write_failures);
        }
    }

    fn try_write<T: Serialize>(&self, kind: &str, key: &str, body: &T) -> Option<()> {
        static TEMP: AtomicU64 = AtomicU64::new(0);
        let path = self.entry_path(kind, key);
        kumosql_core::state::require_writes_at(&path, "the analysis cache").ok()?;
        let text = serde_json::to_vec(&EntryOut {
            format: FORMAT,
            kumosql_version: kumosql_prover::KUMOSQL_VERSION,
            kumosql_commit: commit(),
            kind,
            key,
            body,
        })
        .ok()?;
        fs_paths::create_dir_all(path.parent()?).ok()?;
        let marker = self.dir.join(MARKER_FILE);
        if !fs_paths::is_file(&marker) {
            let note = format!(
                "{{\"kumosql_analysis_cache\":{FORMAT},\"note\":\"Safe to delete: `kumosql cache clear` empties it.\"}}\n"
            );
            fs_paths::write(&marker, note).ok()?;
            // never picked up by a `git add` of a folder it sits in
            let _ = fs_paths::write(self.dir.join(".gitignore"), "*\n");
        }
        let temp = path.with_extension(format!(
            "tmp-{}-{}",
            std::process::id(),
            TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        if fs_paths::write(&temp, &text).is_err() {
            let _ = fs_paths::remove_file(&temp);
            return None;
        }
        if fs_paths::rename(&temp, &path).is_err() {
            let _ = fs_paths::remove_file(&temp);
            return None;
        }
        Some(())
    }

    /// The reading of `text` as a script: from the cache, else `compute`, which is then stored.
    pub fn script(
        &self,
        text: &str,
        context: Option<&ScriptContext>,
        compute: impl FnOnce() -> ScriptAnalysis,
    ) -> ScriptAnalysis {
        let Some(context) = context else {
            bump(&self.counters.parse_misses);
            return compute();
        };
        let key = self.key(PARSE_DIR, &[text.as_bytes(), context.0.as_bytes()]);
        if let Some(found) = self.read::<ScriptAnalysis>(PARSE_DIR, &key) {
            // an entry holds the text it was made from: a different one is another script
            if found.text == text {
                bump(&self.counters.parse_hits);
                return found;
            }
        }
        bump(&self.counters.parse_misses);
        let analysis = compute();
        self.write(PARSE_DIR, &key, &analysis);
        analysis
    }

    /// The trace of `query` against `catalog`: from the cache when every answer the catalog gave
    /// when it was stored is still the answer, else traced now (and stored unless it timed out).
    pub fn trace(
        &self,
        query: &Query,
        limits: LineageLimits,
        catalog: &dyn Catalog,
        deadline: Option<Instant>,
    ) -> std::result::Result<TracedQuery, TraceError> {
        let Ok(query_bytes) = serde_json::to_vec(query) else {
            bump(&self.counters.lineage_misses);
            return trace_query(query, catalog, deadline);
        };
        let limit_bytes = format!("{:?}/{:?}", limits.per_model_secs, limits.total_secs);
        let key = self.key(TRACE_DIR, &[&query_bytes, limit_bytes.as_bytes()]);
        if let Some(body) = self.read::<TraceBody>(TRACE_DIR, &key) {
            if body.lookups.iter().all(|l| l.holds(catalog)) {
                bump(&self.counters.lineage_hits);
                return Ok(body.traced);
            }
            bump(&self.counters.lineage_invalidated);
        }
        bump(&self.counters.lineage_misses);
        let recording = Recording {
            inner: catalog,
            seen: RefCell::new(BTreeMap::new()),
        };
        let traced = trace_query(query, &recording, deadline)?;
        let body = TraceBody {
            lookups: recording.seen.into_inner().into_values().collect(),
            traced,
        };
        self.write(TRACE_DIR, &key, &body);
        Ok(body.traced)
    }
}

/// What [`clear`] removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Cleared {
    /// Whether the folder existed.
    pub existed: bool,
    /// Entries (and leftover temporary files) removed.
    pub entries: u64,
    /// Their size in bytes.
    pub bytes: u64,
}

/// Empty the cache in `dir`: remove its entries, its marker and the folders they were in, and the
/// folder itself when nothing else is in it.
///
/// Only what the cache wrote goes: a folder that is not empty and has no cache marker is left
/// alone and reported as an error (a mistyped `--cache-dir` must not delete anything), and files
/// in a cache folder that are not entries stay.
pub fn clear(dir: &Path) -> Result<Cleared> {
    if !fs_paths::exists(dir) {
        return Ok(Cleared::default());
    }
    if !fs_paths::is_dir(dir) {
        return Err(PipelineError::Invalid(
            "the cache folder is not a folder".into(),
        ));
    }
    let marker = dir.join(MARKER_FILE);
    let empty = fs_paths::read_dir(dir)
        .map(|mut entries| entries.next().is_none())
        .unwrap_or(false);
    if !fs_paths::is_file(&marker) && !empty {
        return Err(PipelineError::Invalid(
            "the folder is not a KumoSQL analysis cache (it has no cache marker file); nothing was removed"
                .into(),
        ));
    }
    kumosql_core::state::require_writes_at(&marker, "the analysis cache")
        .map_err(|e| PipelineError::Invalid(e.to_string()))?;
    let mut cleared = Cleared {
        existed: true,
        ..Cleared::default()
    };
    for kind in [PARSE_DIR, TRACE_DIR] {
        remove_entries(&dir.join(kind), &mut cleared)?;
    }
    // the marker and the ignore file go with the last entry: while something else is in the folder
    // the marker stays, so the folder is still known as a cache
    let ours = |name: &str| name == MARKER_FILE || name == ".gitignore";
    let others = fs_paths::read_dir(dir)
        .map_err(io_error)?
        .filter_map(|e| e.ok())
        .any(|e| !ours(&e.file_name().to_string_lossy()));
    if !others {
        for name in [MARKER_FILE, ".gitignore"] {
            let path = dir.join(name);
            // the `.gitignore` is ours only when it is the one line the cache wrote
            if name == ".gitignore"
                && fs_paths::read_to_string(&path).ok().as_deref() != Some("*\n")
            {
                continue;
            }
            if fs_paths::is_file(&path) {
                fs_paths::remove_file(&path).map_err(io_error)?;
            }
        }
        let _ = std::fs::remove_dir(fs_paths::extended_path(dir));
    }
    Ok(cleared)
}

fn io_error(error: std::io::Error) -> PipelineError {
    PipelineError::Invalid(format!("the cache could not be emptied: {}", error.kind()))
}

fn remove_entries(root: &Path, cleared: &mut Cleared) -> Result<()> {
    if !fs_paths::is_dir(root) {
        return Ok(());
    }
    let items: Vec<_> = fs_paths::read_dir(root)
        .map_err(io_error)?
        .filter_map(|e| e.ok())
        .collect();
    for item in items {
        let Ok(file_type) = item.file_type() else {
            continue;
        };
        let item_path = item.path();
        if file_type.is_file() {
            let name = item.file_name().to_string_lossy().to_string();
            if name.ends_with(".json") || name.contains(".tmp-") {
                let size = item.metadata().map(|m| m.len()).unwrap_or(0);
                fs_paths::remove_file(item_path).map_err(io_error)?;
                cleared.entries += 1;
                cleared.bytes += size;
            }
            continue;
        }
        // a symbolic link is never followed out of the folder; remove legacy shard dirs too
        if !file_type.is_dir() {
            continue;
        }
        let files: Vec<_> = fs_paths::read_dir(&item_path)
            .map_err(io_error)?
            .filter_map(|e| e.ok())
            .collect();
        for file in files {
            let is_file = file.file_type().map(|t| t.is_file()).unwrap_or(false);
            let name = file.file_name().to_string_lossy().to_string();
            if is_file && (name.ends_with(".json") || name.contains(".tmp-")) {
                let size = file.metadata().map(|m| m.len()).unwrap_or(0);
                fs_paths::remove_file(file.path()).map_err(io_error)?;
                cleared.entries += 1;
                cleared.bytes += size;
            }
        }
        let _ = std::fs::remove_dir(fs_paths::extended_path(&item_path));
    }
    let _ = std::fs::remove_dir(fs_paths::extended_path(root));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_reads_as_a_sentence() {
        let stats = AnalysisCacheStats {
            parse_hits: 1,
            parse_misses: 2,
            lineage_hits: 0,
            lineage_misses: 1,
            lineage_invalidated: 1,
            write_failures: 0,
        };
        assert_eq!(
            stats.summary(),
            "analysis cache: parse 1 hit, 2 misses; lineage 0 hits, 1 miss (1 invalidated by a change upstream)"
        );
    }

    #[test]
    fn inside_is_by_path_not_by_prefix() {
        let root = std::env::temp_dir().join("kumo-cache-inside");
        assert!(is_inside(&root.join("a/b"), &root));
        assert!(is_inside(&root, &root));
        assert!(!is_inside(
            &std::env::temp_dir().join("kumo-cache-inside-other"),
            &root
        ));
    }

    #[test]
    fn entry_paths_are_compact_and_format_bumped() {
        assert_eq!(FORMAT, 2);
        let cache = AnalysisCache::new("/tmp/cache");
        let key = "a".repeat(64);
        let path = cache.entry_path(PARSE_DIR, &key);
        let rel = path.strip_prefix("/tmp/cache").unwrap();
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        assert_eq!(rel_str, format!("parse/{}.json", "a".repeat(32)));
        assert!(rel_str.len() <= 45, "too long: {rel_str}");
    }
}

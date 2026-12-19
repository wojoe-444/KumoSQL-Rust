//! A proof cache that persists across runs.
//!
//! [`ProofCache::prove`] is [`prove_equivalent`] that remembers its *proofs* in a directory the
//! caller chose. Nothing else is cached: an unproven, refuted, conditional or timed-out result is
//! always computed again, and a cached proof is never an answer to a different question.
//!
//! # What an entry is keyed by
//!
//! The key is the SHA-256 of the KumoSQL version and commit, both queries as written, every option
//! that can change a proof (row order, output names, search, conditional proofs, tie-breaking) and
//! the whole declared schema, which is where the facts a proof may use (keys, NOT NULL columns,
//! foreign keys, dependencies) live. Change a fact, a query or the KumoSQL build and the key
//! changes, so the old entry is never read. An entry also records the version and commit it was
//! made by and is ignored when they differ from this build's. A time limit is not part of the key:
//! a proof does not depend on it.
//!
//! # Work budgets
//!
//! An entry records how many units of work ([`crate::deadline::tick`]) its proof took. A hit
//! charges that work to the budget in force, as running the proof would, so a budgeted run behaves
//! the same with a cold or a warm cache. An entry that would not have fit in the remaining budget
//! is not used.
//!
//! # Privacy
//!
//! An entry holds hashes, the proof's method, reason and assumptions (which can name tables and
//! columns) and the names of the canonicalizer steps that fired. It holds no SQL text and no
//! normalized query. The directory is
//! created and written only when the caller opens a cache.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::deadline;
use crate::equivalence::{prove_equivalent, EquivalenceResult, EquivalenceStatus, ProveOptions};
use crate::record::{kumosql_commit, KUMOSQL_VERSION};
use crate::util::fingerprint;

const ENTRY_SCHEMA: &str = "kumosql/proof-cache-entry/v1";
const STEP_PREFIX: &str = "step: ";

/// How a cache was used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheStats {
    /// Proofs asked of the cache.
    pub lookups: u64,
    /// Proofs answered from the cache.
    pub hits: u64,
    /// Proofs computed because the cache had none, or none that applied.
    pub misses: u64,
    /// Proofs written to the cache.
    pub stored: u64,
}

impl CacheStats {
    /// What happened after `earlier`, a reading of the same cache taken before.
    pub fn since(&self, earlier: &CacheStats) -> CacheStats {
        CacheStats {
            lookups: self.lookups.saturating_sub(earlier.lookups),
            hits: self.hits.saturating_sub(earlier.hits),
            misses: self.misses.saturating_sub(earlier.misses),
            stored: self.stored.saturating_sub(earlier.stored),
        }
    }

    /// `hits / lookups` to four decimals, `0` before the first lookup.
    pub fn hit_rate(&self) -> f64 {
        if self.lookups == 0 {
            return 0.0;
        }
        ((self.hits as f64 / self.lookups as f64) * 10_000.0).round() / 10_000.0
    }
}

#[derive(Serialize)]
struct KeyInput<'a> {
    kumosql_version: &'a str,
    kumosql_commit: Option<&'a str>,
    left: &'a str,
    right: &'a str,
    ignore_row_order: bool,
    compare_names: bool,
    counterexamples: bool,
    conditional: bool,
    extended_syntax: bool,
    same_tie_breaking: bool,
    search: String,
    schema: Option<&'a crate::schema::ProverSchema>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    schema: String,
    kumosql_version: String,
    kumosql_commit: Option<String>,
    key: String,
    reason: String,
    method: Option<String>,
    assumptions: Vec<String>,
    steps: Vec<String>,
    left_fingerprint: Option<String>,
    right_fingerprint: Option<String>,
    work_units: u64,
}

/// A directory of remembered proofs.
#[derive(Debug)]
pub struct ProofCache {
    dir: PathBuf,
    lookups: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
    stored: AtomicU64,
}

impl ProofCache {
    /// Use `dir`, creating it when it does not exist. This is the only place the cache writes
    /// before a proof is stored.
    pub fn open(dir: impl Into<PathBuf>) -> std::io::Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir)?;
        Ok(ProofCache {
            dir,
            lookups: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            stored: AtomicU64::new(0),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn stats(&self) -> CacheStats {
        CacheStats {
            lookups: self.lookups.load(Ordering::Relaxed),
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            stored: self.stored.load(Ordering::Relaxed),
        }
    }

    /// The key of a question, or `None` when it cannot be cached: a pair an executing oracle
    /// helps with has evidence that is not a proof.
    pub fn key(left: &str, right: &str, opts: &ProveOptions) -> Option<String> {
        if opts.oracle.is_some() {
            return None;
        }
        let input = KeyInput {
            kumosql_version: KUMOSQL_VERSION,
            kumosql_commit: kumosql_commit(),
            left,
            right,
            ignore_row_order: opts.ignore_row_order,
            compare_names: opts.compare_names,
            counterexamples: opts.counterexamples,
            conditional: opts.conditional,
            extended_syntax: opts.extended_syntax,
            same_tie_breaking: opts.same_tie_breaking,
            search: format!("{:?}", opts.search),
            schema: opts.schema.as_ref(),
        };
        Some(fingerprint(&serde_json::to_string(&input).ok()?))
    }

    fn path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.json"))
    }

    fn read(&self, key: &str) -> Option<Entry> {
        let text = std::fs::read_to_string(self.path(key)).ok()?;
        let entry: Entry = serde_json::from_str(&text).ok()?;
        // an entry from another build, or one that does not belong to this key, is not ours
        (entry.schema == ENTRY_SCHEMA
            && entry.key == key
            && entry.kumosql_version == KUMOSQL_VERSION
            && entry.kumosql_commit.as_deref() == kumosql_commit())
        .then_some(entry)
    }

    fn write(&self, key: &str, entry: &Entry) {
        let Ok(text) = serde_json::to_string(entry) else {
            return;
        };
        let temp = self
            .dir
            .join(format!("{key}.{}.tmp", std::process::id()));
        // a cache that cannot be written is only slower
        if std::fs::write(&temp, text).is_ok() {
            if std::fs::rename(&temp, self.path(key)).is_ok() {
                self.stored.fetch_add(1, Ordering::Relaxed);
            } else {
                let _ = std::fs::remove_file(&temp);
            }
        }
    }

    /// [`prove_equivalent`], answered from the cache when it holds this exact question's proof.
    pub fn prove(&self, left: &str, right: &str, opts: &ProveOptions) -> EquivalenceResult {
        let Some(key) = Self::key(left, right, opts) else {
            return prove_equivalent(left, right, opts);
        };
        self.lookups.fetch_add(1, Ordering::Relaxed);
        if let Some(entry) = self.read(&key) {
            let fits = deadline::work_remaining().is_none_or(|left| entry.work_units <= left);
            if fits {
                self.hits.fetch_add(1, Ordering::Relaxed);
                deadline::charge(entry.work_units);
                return proven_from(entry);
            }
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        let before = deadline::work_used();
        let result = prove_equivalent(left, right, opts);
        let work_units = deadline::work_used().wrapping_sub(before);
        if cacheable(&result) {
            let entry = Entry {
                schema: ENTRY_SCHEMA.into(),
                kumosql_version: KUMOSQL_VERSION.into(),
                kumosql_commit: kumosql_commit().map(str::to_owned),
                key: key.clone(),
                reason: result.reason.clone(),
                method: result.proof_method.clone(),
                assumptions: result.assumptions.clone(),
                steps: result
                    .diagnostics
                    .iter()
                    .filter(|d| d.starts_with(STEP_PREFIX))
                    .cloned()
                    .collect(),
                left_fingerprint: result.left_fingerprint.clone(),
                right_fingerprint: result.right_fingerprint.clone(),
                work_units,
            };
            self.write(&key, &entry);
        }
        result
    }
}

/// An unconditional proof that nothing cut short.
fn cacheable(result: &EquivalenceResult) -> bool {
    result.status == EquivalenceStatus::Proven
        && !result.timed_out
        && !deadline::hit()
        && result.conditions.is_empty()
        && result.conditional_assumptions.is_empty()
        && result.counterexample.is_none()
}

fn proven_from(entry: Entry) -> EquivalenceResult {
    EquivalenceResult {
        status: EquivalenceStatus::Proven,
        reason: entry.reason,
        proof_method: entry.method,
        assumptions: entry.assumptions,
        diagnostics: entry.steps,
        left_fingerprint: entry.left_fingerprint,
        right_fingerprint: entry.right_fingerprint,
        ..EquivalenceResult::unknown("")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{ProverSchema, TableSchema};

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kumosql_proof_cache_{name}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    const DISTINCT: &str = "SELECT DISTINCT id FROM orders";
    const PLAIN: &str = "SELECT id FROM orders";

    fn keyed() -> ProveOptions {
        ProveOptions::default().with_unique_key("orders", ["id"])
    }

    #[test]
    fn a_second_run_reuses_the_proof_and_reports_the_hit_rate() {
        let path = dir("reuse");
        let first = ProofCache::open(&path).unwrap();
        let cold = first.prove(DISTINCT, PLAIN, &keyed());
        assert!(cold.proven(), "{cold:?}");
        assert_eq!(first.stats().hits, 0);
        assert_eq!(first.stats().stored, 1);

        let second = ProofCache::open(&path).unwrap();
        let warm = second.prove(DISTINCT, PLAIN, &keyed());
        assert!(warm.proven());
        assert_eq!(warm.reason, cold.reason);
        assert_eq!(warm.assumptions, cold.assumptions);
        assert_eq!(warm.left_fingerprint, cold.left_fingerprint);
        let stats = second.stats();
        assert_eq!((stats.lookups, stats.hits, stats.misses), (1, 1, 0));
        assert_eq!(stats.hit_rate(), 1.0);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn a_changed_fact_or_query_never_reuses_an_entry() {
        let path = dir("facts");
        let cache = ProofCache::open(&path).unwrap();
        assert!(cache.prove(DISTINCT, PLAIN, &keyed()).proven());

        // without the key declaration the pair is not proven, and the proof is not served
        let without = cache.prove(DISTINCT, PLAIN, &ProveOptions::default());
        assert!(!without.proven(), "{without:?}");
        // a different declared fact is a different key
        let other = ProveOptions::default().with_unique_key("orders", ["id", "sku"]);
        assert!(!cache.prove(DISTINCT, PLAIN, &other).proven());
        assert_ne!(
            ProofCache::key(DISTINCT, PLAIN, &keyed()),
            ProofCache::key(DISTINCT, PLAIN, &other)
        );
        let typed = keyed().with_schema(ProverSchema::new().with_table(
            "orders",
            TableSchema::default().with_types([("id", "INT64")]),
        ));
        assert_ne!(
            ProofCache::key(DISTINCT, PLAIN, &keyed()),
            ProofCache::key(DISTINCT, PLAIN, &typed)
        );
        // a different query is a different key
        assert!(!cache.prove(DISTINCT, "SELECT id FROM orders WHERE id > 1", &keyed()).proven());
        assert_eq!(cache.stats().hits, 0);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn an_entry_from_another_version_is_ignored() {
        let path = dir("version");
        let cache = ProofCache::open(&path).unwrap();
        assert!(cache.prove(DISTINCT, PLAIN, &keyed()).proven());
        let key = ProofCache::key(DISTINCT, PLAIN, &keyed()).unwrap();
        let file = cache.path(&key);
        let text = std::fs::read_to_string(&file).unwrap();
        let aged = text.replace(
            &format!("\"kumosql_version\":\"{KUMOSQL_VERSION}\""),
            "\"kumosql_version\":\"0.0.1\"",
        );
        assert_ne!(text, aged);
        std::fs::write(&file, aged).unwrap();
        let again = ProofCache::open(&path).unwrap();
        assert!(again.prove(DISTINCT, PLAIN, &keyed()).proven());
        assert_eq!(again.stats().hits, 0);
        assert_eq!(again.stats().misses, 1);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn only_proofs_are_stored_and_no_sql_is_written() {
        let path = dir("only_proofs");
        let cache = ProofCache::open(&path).unwrap();
        let refuted = cache.prove(
            "SELECT id FROM orders",
            "SELECT id FROM orders WHERE secret_flag = 1",
            &ProveOptions::default(),
        );
        assert!(!refuted.proven());
        assert_eq!(cache.stats().stored, 0);
        assert!(cache.prove(DISTINCT, PLAIN, &keyed()).proven());
        for entry in std::fs::read_dir(&path).unwrap() {
            let text = std::fs::read_to_string(entry.unwrap().path()).unwrap();
            assert!(!text.contains("SELECT"), "{text}");
            assert!(!text.contains("secret_flag"));
        }
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn a_hit_charges_its_work_so_budgeted_runs_do_not_depend_on_the_cache() {
        let path = dir("work");
        let cache = ProofCache::open(&path).unwrap();
        let cold_used = {
            let before = deadline::work_used();
            assert!(cache.prove(DISTINCT, PLAIN, &keyed()).proven());
            deadline::work_used() - before
        };
        let warm_used = {
            let before = deadline::work_used();
            assert!(cache.prove(DISTINCT, PLAIN, &keyed()).proven());
            deadline::work_used() - before
        };
        assert_eq!(cache.stats().hits, 1);
        assert_eq!(cold_used, warm_used);
        // a proof that does not fit the remaining budget is run live, as without a cache
        assert!(cold_used > 0, "the proof ticks no work");
        {
            let _scope = deadline::scope_with_work(None, Some(cold_used - 1));
            let cut = cache.prove(DISTINCT, PLAIN, &keyed());
            assert!(!cut.proven());
            assert_eq!(cache.stats().hits, 1);
        }
        let _ = std::fs::remove_dir_all(&path);
    }
}

//! Minimize a set of tables while some must stay: the simplest SQL that keeps every protected table.
//!
//! [`minimize_tables`] takes table definitions (name to one SELECT; a name a query reads that is not
//! a table is a source) and the names of the **protected** tables. It returns a new set of tables in
//! which every protected table still exists under the same name, with the same output columns in the
//! same order, and is **proved** to return the same rows as before (agreement on test data never
//! counts), and the total complexity is as low as the search could make it.
//!
//! Unprotected tables may be dropped, folded into their readers, merged into an equal table, pruned
//! of columns no reader uses, or rewritten. Each step is kept only when every protected table of the
//! whole new set is proved equal to the original; anything unknown is rejected, so the worst outcome
//! is the input unchanged. Nothing is written anywhere: the result is the new set of SQL texts.
//!
//! Only the BigQuery dialect is read (another dialect is refused rather than guessed).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::OnceLock;
use std::time::Instant;

use kumosql_pipeline::cycles::cyclic_components;
use kumosql_prover::{
    work, EquivalenceStatus, ProofCache, ProveOptions, ProverSchema, TableSchema,
};
use kumosql_sql::ast::*;
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::minimizer_identity::{ambiguous, fresh_catalogs, internal_name};
use crate::pipeline_equivalence::{
    all_of, decide_proof, refusal_of, Admission, AdmissionCode, AdmissionPolicy, AdmissionReason,
    Authority,
};
use crate::sqltools::{alias_of, cte_names, print, single_query, ReplaceError};

mod compose;
mod exclusions;
mod ranking;
mod rejections;
mod search_state;
mod subsume;
pub use exclusions::move_id;
pub use ranking::{MoveRanking, RankingConfig, RefusedMove, OBJECTIVE_AXES};

pub use compose::Provenance;
use rejections::{classify_proof, RejectionCode, COULD_NOT_EXPAND, GREW_TOO_LARGE};
pub use rejections::{rejection_codes, RejectionCount, Rejections};
pub use search_state::{Branch, SearchState};

/// The default cap on the SQL of one table, in bytes (see [`MinimizeOptions::max_sql_bytes`]).
pub const MAX_SQL_CHARS: usize = 200_000;

/// The largest cap [`MinimizeOptions::max_sql_bytes`] accepts, in bytes.
pub const MAX_SQL_BYTES_CEILING: usize = 64 * 1024 * 1024;

/// The cap a search runs under: `requested`, or [`MAX_SQL_CHARS`] when none was given. A cap of
/// zero or above [`MAX_SQL_BYTES_CEILING`] is refused.
pub fn effective_max_sql_bytes(requested: Option<usize>) -> Result<usize, MinimizationError> {
    match requested {
        None => Ok(MAX_SQL_CHARS),
        Some(n) if (1..=MAX_SQL_BYTES_CEILING).contains(&n) => Ok(n),
        Some(_) => Err(err(format!(
            "max_sql_bytes must be a whole number from 1 to {MAX_SQL_BYTES_CEILING}"
        ))),
    }
}

/// The input cannot be minimized as given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MinimizationError(pub String);

impl std::fmt::Display for MinimizationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MinimizationError {}

fn err(message: impl Into<String>) -> MinimizationError {
    MinimizationError(message.into())
}

// ---------------------------------------------------------------------------------- score

fn structural(sql: &str, unscored: Option<&RefCell<usize>>) -> f64 {
    match kumosql_sql::complexity(sql) {
        Ok(c) => c.score,
        Err(_) => {
            if let Some(u) = unscored {
                *u.borrow_mut() += 1;
            }
            crate::util::round_to(sql.len() as f64 / 40.0, 1)
        }
    }
}

/// Total complexity of a set of tables: the structural score of each, plus one per table.
pub fn pipeline_score(tables: &BTreeMap<String, String>) -> f64 {
    crate::util::round_to(
        tables.values().map(|s| structural(s, None)).sum::<f64>() + tables.len() as f64,
        2,
    )
}

// ---------------------------------------------------------------------------------- names

fn parts_of(name: &str) -> Result<Vec<String>, MinimizationError> {
    let parts: Vec<String> = name
        .trim()
        .trim_matches('`')
        .split('.')
        .map(|p| p.trim_matches('`').trim().to_string())
        .collect();
    if parts.iter().any(String::is_empty) || parts.len() > 3 {
        return Err(err(format!("'{name}' is not a table name")));
    }
    Ok(parts)
}

fn key_of(parts: &[String]) -> String {
    parts.join(".")
}

/// How the SQL spells a source the caller named `parts`: the one spelling the queries read it by
/// when that differs from `parts` only in case. `parts` stays when the SQL spells it the same
/// way, spells it several ways (a real clash) or does not read it, and when the spelling is a
/// table of the input.
fn spelled_by_sql(
    parts: &[String],
    tables: &BTreeMap<Vec<String>, String>,
    reads: &[Vec<String>],
) -> Vec<String> {
    let same = |other: &Vec<String>| {
        other.len() == parts.len()
            && other
                .iter()
                .zip(parts)
                .all(|(a, b)| kumosql_core::names::same(a, b))
    };
    let spellings: BTreeSet<&Vec<String>> = reads.iter().filter(|r| same(r)).collect();
    match spellings.iter().next() {
        Some(only) if spellings.len() == 1 && !tables.contains_key(*only) => (*only).clone(),
        _ => parts.to_vec(),
    }
}

// ---------------------------------------------------------------------------------- result

/// How one protected table is known to be unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectedProof {
    pub table: String,
    /// `unchanged`, `proved`, `missing` or `unknown`.
    pub status: String,
    pub reason: String,
    pub assumptions: Vec<String>,
    /// Whether the table's new SQL may replace the old automatically: `unchanged` is admitted
    /// without a proof, `proved` only with an admitted proof ([`MinimizeOptions::admission`]).
    pub admission: Admission,
    /// How a `proved` table was proved: directly, or by composing local proofs of the models
    /// upstream of it (see [`Provenance`]). Empty for the other statuses.
    pub provenance: Provenance,
    /// For a `proved` table: what produced the proof and the fingerprints of the two texts it
    /// relates (see [`kumosql_prover::output_record`]). `None` for the other statuses.
    pub record: Option<Value>,
    /// For a table left unproven only for lack of `--same-tie-breaking`: one read-only query per
    /// tie-dependent window, counting the groups of rows that tie. Empty otherwise.
    pub tie_check_sql: Vec<String>,
}

impl ProtectedProof {
    fn new(table: &str, status: &str, reason: impl Into<String>, assumptions: Vec<String>) -> Self {
        let reason = reason.into();
        ProtectedProof {
            table: table.into(),
            status: status.into(),
            admission: if status == "unchanged" {
                Admission::permit(AdmissionReason::new(
                    AdmissionCode::Unchanged,
                    reason.clone(),
                ))
            } else {
                not_proved(&reason)
            },
            reason,
            assumptions,
            provenance: Provenance::default(),
            record: None,
            tie_check_sql: Vec::new(),
        }
    }

    fn with_tie_checks(mut self, checks: Vec<String>) -> Self {
        if !checks.is_empty() {
            self.reason.push_str(
                "; its tie-dependent windows are unchanged: --same-tie-breaking assumes tied rows are broken alike (tie_check_sql counts the tied groups)",
            );
        }
        self.tie_check_sql = checks;
        self
    }

    fn with_record(mut self, record: Value) -> Self {
        self.record = Some(record);
        self
    }

    fn with_provenance(mut self, provenance: Provenance) -> Self {
        self.provenance = provenance;
        self
    }

    fn with_admission(mut self, admission: Admission) -> Self {
        self.admission = admission;
        self
    }

    /// The table is unchanged, or proved equal with an admitted proof.
    pub fn holds(&self) -> bool {
        (self.status == "unchanged" || self.status == "proved") && self.admission.permitted
    }

    pub fn to_json(&self) -> Value {
        let mut out = json!({"table": self.table, "status": self.status, "reason": self.reason,
               "assumptions": self.assumptions, "admission": self.admission});
        if !self.tie_check_sql.is_empty() {
            out["tie_check_sql"] = json!(self.tie_check_sql);
        }
        if !self.provenance.method.is_empty() {
            out["proof"] = json!(self.provenance.method);
            out["chain"] = json!(self.provenance.chain);
        }
        if let Some(record) = &self.record {
            out["record"] = record.clone();
        }
        out
    }
}

/// The minimization result.
#[derive(Debug, Clone, PartialEq)]
pub struct TableMinimization {
    /// The new set: name -> SQL.
    pub tables: BTreeMap<String, String>,
    /// The input names in input order, then factored tables.
    pub order: Vec<String>,
    pub original: BTreeMap<String, String>,
    pub protected: Vec<String>,
    pub proofs: BTreeMap<String, ProtectedProof>,
    pub score: f64,
    pub original_score: f64,
    pub moves: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<String>,
    /// Shared tables factored out of repeated queries.
    pub added: Vec<String>,
    pub tried: usize,
    pub rejected: usize,
    pub rejected_moves: Vec<Value>,
    /// Every rejected move by reason (`rejected_moves` keeps only a few examples).
    pub rejections: Rejections,
    /// The cap on one table's SQL the search ran under, in bytes.
    pub max_sql_bytes: usize,
    /// When rewrites were rejected because rows can tie and same tie-breaking was not assumed:
    /// one read-only query per tie-dependent window of the given tables, counting the groups of
    /// rows that tie. Empty otherwise.
    pub tie_check_sql: Vec<String>,
    pub stopped: String,
    pub seconds: f64,
    pub unscored: usize,
    /// Prover calls that reached [`MinimizeOptions::timeout`] while moves were being checked.
    pub timed_out_proofs: usize,
    /// Units of prover work the search used (see [`MinimizeOptions::work_budget`]). Counts what a
    /// proof taken from [`MinimizeOptions::proof_cache`] would have used.
    pub work_units: u64,
    /// Where the search stopped: enough to continue it (see [`MinimizeOptions::resume`]).
    pub search: SearchState,
    /// Every move in `moves` with its stable id: `{id, move}` (see [`move_id`]).
    pub move_ids: Vec<Value>,
    /// What became of each move the caller excluded: `{id, move, status}`.
    pub excluded_moves: Vec<Value>,
    /// The axes, flags and ranking of the moves, when [`MinimizeOptions::ranking`] was given.
    pub ranking: Option<MoveRanking>,
}

impl TableMinimization {
    pub fn improved(&self) -> bool {
        self.score < self.original_score
    }

    pub fn to_json(&self) -> Value {
        let mut out = json!({
            "tables": self.tables, "protected": self.protected,
            "proofs": self.proofs.iter().map(|(k, v)| (k.clone(), v.to_json())).collect::<Map<_, _>>(),
            "score": self.score, "original_score": self.original_score, "moves": self.moves,
            "removed": self.removed, "changed": self.changed, "added": self.added,
            "tried": self.tried, "rejected": self.rejected, "rejected_moves": self.rejected_moves,
            "rejections": self.rejections, "max_sql_bytes": self.max_sql_bytes,
            "stopped": self.stopped, "seconds": crate::util::round_to(self.seconds, 2),
            "complexity_unscored_tables": self.unscored,
            "evidence": "proof: every changed protected table is proved equal to its original by the prover",
        });
        if !self.tie_check_sql.is_empty() {
            out["tie_check_sql"] = json!(self.tie_check_sql);
        }
        out
    }
}

/// Options of [`minimize_tables`] and [`verify_tables`].
#[derive(Clone, Default)]
pub struct MinimizeOptions {
    /// `{name: {"columns": {col: type}, "key": [...], "not_null": [...]}}`, `{col: type}` or a
    /// list of columns. Keys and NOT NULL columns are facts the prover may assume.
    pub sources: Map<String, Value>,
    /// Only `bigquery` (the default) is read.
    pub dialect: Option<String>,
    pub max_seconds: Option<f64>,
    pub max_steps: Option<usize>,
    /// A deterministic limit on the search: units of prover work (see
    /// [`kumosql_prover::work::tick`]) shared by every move it checks. Unlike
    /// [`MinimizeOptions::max_seconds`] it does not depend on the machine, so equal inputs and an
    /// equal budget give equal output. The search stops with `stopped: "work limit"` and keeps
    /// what it had proved; a proof the budget cut short is not a proof. The final check of the
    /// answer is not budgeted. `None` (the default) is no limit.
    pub work_budget: Option<u64>,
    /// A deterministic limit on the search counted in prover checks (candidate moves checked,
    /// plus the one check of the all-folded alternative), over the whole search including any
    /// run it resumes. The search stops with `stopped: "attempt limit"` and keeps what it had
    /// proved. Unlike `work_budget` it counts whole checks, so a search interrupted at `n` checks
    /// and resumed (see `resume`) with a limit of `m` gives the result of one run with a limit of
    /// `m`. `None` (the default) is no limit.
    pub max_attempts: Option<u64>,
    /// The most bytes of SQL one table may reach: a move that makes any table's SQL longer, or
    /// whose expansion into a single query for the prover is longer, is rejected as
    /// `sql_too_large`. `None` (the default) is [`MAX_SQL_CHARS`]. A loose cap admits moves that
    /// grow a query before a later move shrinks it, at the cost of larger prover inputs; it must
    /// be from 1 to [`MAX_SQL_BYTES_CEILING`].
    pub max_sql_bytes: Option<usize>,
    /// Continue a search from the [`SearchState`] of an earlier result (`TableMinimization::search`).
    /// It must belong to the same tables, protected set and options, or the search is refused.
    pub resume: Option<SearchState>,
    /// Remember proofs across runs in this cache. A hit counts the work its proof took against
    /// `work_budget`.
    pub proof_cache: Option<std::sync::Arc<ProofCache>>,
    /// Tables kept exactly as given (with their columns, when known).
    pub fixed: BTreeMap<String, Option<Vec<String>>>,
    /// Tables whose rows depend on earlier runs: fixed.
    pub incremental: Vec<String>,
    /// Tables that may go but, while they exist, must stay proved equal on the columns they keep.
    pub checked: Vec<String>,
    /// Columns of a table that are never pruned.
    pub keep_columns: BTreeMap<String, Vec<String>>,
    /// Move a query repeated in several tables into a table of its own.
    pub factor: bool,
    /// A step must lower the score (shorter text at the same score does not count).
    pub lower_score_only: bool,
    /// Stop each prover call after this long (`None`, the default, is no limit). A call that is
    /// cut short is not a proof, so the move or table it was meant to prove stays unproved.
    pub timeout: Option<std::time::Duration>,
    pub progress: Option<std::sync::Arc<dyn Fn(&str) + Send + Sync>>,
    /// What a kept step may rest on beyond an unconditional proof. The default admits only
    /// unconditional proofs: a step proved only for inputs on which both queries succeed, or only
    /// with the declared keys and NOT NULL columns of `sources`, is rejected with that reason.
    pub admission: AdmissionPolicy,
    /// Prove a step by congruence when the whole-pair proof fails: the changed subtrees, each
    /// proven, plus an identical context (see [`kumosql_prover::prove_by_congruence`]).
    pub congruence: bool,
    /// With `congruence`: state [`kumosql_prover::SHARED_CHOICE_ASSUMPTION`]. A proof resting on
    /// it is reported but refused by every admission policy.
    pub shared_choice: bool,
    /// Admit execution assumptions (`--admit execution`, see
    /// [`crate::pipeline_equivalence::Authority::admit_execution`]). A table whose only
    /// nondeterminism is stable-per-query calls (`CURRENT_DATE()`, `CURRENT_TIMESTAMP()`,
    /// `SESSION_USER()`, ...) may then be moved, folded, factored or simplified like any other,
    /// and every proof or composition that relies on it lists
    /// [`kumosql_prover::volatile::STABLE_QUERY_ASSUMPTION`] in its assumptions and an
    /// `authorized_premise` reason in its admission. Off by default: such tables stay as written
    /// and a proof resting on them is refused. Per-row volatile calls (`RAND()`,
    /// `GENERATE_UUID()`), sampling, unordered or approximate aggregates, `ANY_VALUE`, `LIMIT`
    /// and the like keep a table fixed either way.
    pub admit_execution: bool,
    /// `--same-tie-breaking` (also implied by [`MinimizeOptions::admit_execution`]): a proof may
    /// assume that tied rows are broken the same way before and after. It holds only for an edit
    /// that leaves every tie-dependent window and `LIMIT` as it was, and lists the assumption. A
    /// table holding such a window stays as written. Off by default.
    pub same_tie_breaking: bool,
    /// Moves the search must not take, by id (see [`move_id`]) or by the exact text of the move.
    /// The search goes on from the state before such a move and takes the best remaining one.
    pub exclude_moves: Vec<String>,
    /// Measure every move on separate axes, rank them, and (with weights or a worsening limit)
    /// refuse moves the axes rule out (see [`RankingConfig`]). `None` leaves the search and the
    /// result as they were.
    pub ranking: Option<std::sync::Arc<RankingConfig>>,
}

// ---------------------------------------------------------------------------------- setup

type Facts = (
    String,
    Vec<String>,
    Vec<String>,
    Vec<Vec<String>>,
    Vec<(String, String)>,
);

fn source_facts(
    spec: &Value,
) -> Result<(Vec<(String, String)>, Vec<String>, Vec<String>), MinimizationError> {
    let typed = |columns: &Value| -> Vec<(String, String)> {
        let listed: Vec<(String, String)> = match columns {
            Value::Object(map) => map
                .iter()
                .map(|(c, t)| (c.clone(), t.as_str().unwrap_or("").to_string()))
                .collect(),
            Value::Array(items) => items
                .iter()
                .map(|c| (crate::util::py_str(c), String::new()))
                .collect(),
            _ => Vec::new(),
        };
        // one entry per column, in the spelling the source gives it first
        let mut seen = BTreeSet::new();
        listed
            .into_iter()
            .filter(|(c, _)| seen.insert(kumosql_core::names::fold(c)))
            .collect()
    };
    let names = |v: Option<&Value>| -> Vec<String> {
        v.and_then(Value::as_array)
            .map(|a| a.iter().map(crate::util::py_str).collect())
            .unwrap_or_default()
    };
    match spec {
        Value::Null => Ok((Vec::new(), Vec::new(), Vec::new())),
        // names the project worked out (compiled or inferred, see `column_origins`) are never
        // unique keys or NOT NULL columns, whatever the spec holds
        Value::Object(map) if map.contains_key("columns") => {
            let facts = crate::column_origins::ColumnOrigin::of_spec(spec).states_facts();
            Ok((
                typed(&map["columns"]),
                if facts {
                    names(map.get("key"))
                } else {
                    Vec::new()
                },
                if facts {
                    names(map.get("not_null"))
                } else {
                    Vec::new()
                },
            ))
        }
        Value::Object(_) | Value::Array(_) => Ok((typed(spec), Vec::new(), Vec::new())),
        _ => Err(err("a source is described by its columns")),
    }
}

struct Setup {
    original: BTreeMap<String, String>,
    protected: Vec<String>,
    opaque: BTreeSet<String>,
    pinned: BTreeSet<String>,
    fixed: BTreeSet<String>,
    tables: RefCell<BTreeSet<String>>,
    known: RefCell<BTreeSet<String>>,
    known_folded: RefCell<HashMap<String, Option<String>>>,
    source_columns: BTreeMap<String, Vec<String>>,
    facts: Vec<Facts>,
    back: RefCell<BTreeMap<String, Vec<String>>>,
    names: BTreeMap<Vec<String>, String>,
    catalogs: (String, String),
    ambiguous: BTreeSet<String>,
    touching: BTreeSet<String>,
    protected_opaque: Vec<String>,
    checked: BTreeSet<String>,
    keep_columns: BTreeMap<String, BTreeSet<String>>,
    factor: bool,
    opaque_text: BTreeMap<String, String>,
    unscored: RefCell<usize>,
    scores: RefCell<HashMap<String, f64>>,
    proofs: RefCell<BTreeMap<(String, String), Checked>>,
    authority: Authority,
    timeout: Option<std::time::Duration>,
    cache: Option<std::sync::Arc<ProofCache>>,
    timed_out: std::cell::Cell<usize>,
    /// The cap on one table's SQL, in bytes.
    max_sql_bytes: usize,
    /// Why the last [`check`] rejected its candidate.
    rejection: std::cell::Cell<Option<RejectionCode>>,
    forms: RefCell<HashMap<String, Vec<String>>>,
    reads_cache: RefCell<HashMap<String, (BTreeSet<String>, BTreeSet<String>)>>,
    parsed_cache: RefCell<HashMap<String, Option<std::rc::Rc<Query>>>>,
    volatile_cache: RefCell<HashMap<String, bool>>,
    tie_sites_cache: RefCell<HashMap<String, Vec<(String, String)>>>,
    /// Some check was rejected because rows can tie.
    tie_blocked: std::cell::Cell<bool>,
    original_columns: RefCell<Option<BTreeMap<String, Vec<String>>>>,
    new_tables: RefCell<BTreeMap<String, String>>,
    /// How the last successful check proved each table it proved (see [`Provenance`]).
    provenance: RefCell<BTreeMap<String, Provenance>>,
    /// `(table SQL, superset SQL)` -> the proved thin query over the superset (see
    /// [`subsume`]).
    reuse: RefCell<HashMap<(String, String), Option<String>>>,
    /// The near-duplicate clusters of a state, by digest of editable `(key, sql)` (see [`subsume`]).
    near: RefCell<HashMap<String, Vec<kumosql_analysis::duplicates::NearDuplicateCluster>>>,
}

impl Setup {
    fn parse_query(&self, sql: &str) -> Option<std::rc::Rc<Query>> {
        if let Some(hit) = self.parsed_cache.borrow().get(sql) {
            return hit.clone();
        }
        let parsed = single_query(sql).map(std::rc::Rc::new);
        self.parsed_cache
            .borrow_mut()
            .insert(sql.to_string(), parsed.clone());
        parsed
    }

    /// Whether a pre-parsed query stays out of edits.
    fn volatile_query(&self, query: &Query) -> bool {
        crate::sqltools::query_volatility(query).blocks(self.authority.admit_execution)
    }

    /// Whether `sql`, though volatile, may still be rewritten: only its windows' ties make it so,
    /// and same tie-breaking is assumed. Every proof of it states that assumption, and
    /// [`duplicated_tie_window`] keeps a window from being evaluated a second time.
    fn movable_under_ties(&self, sql: &str) -> bool {
        self.authority.ties_allowed()
            && self.parse_query(sql).is_some_and(|q| {
                crate::sqltools::only_window_ties(&q, self.authority.admit_execution)
            })
    }

    /// The queries counting the tied groups of the original tables' windows, when a check was
    /// rejected because rows can tie and same tie-breaking was not assumed.
    fn blocked_tie_checks(&self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.tie_blocked.get() || self.authority.ties_allowed() {
            return out;
        }
        for sql in self.original.values() {
            if let Some(query) = self.parse_query(sql) {
                for check in kumosql_prover::tie_check_sql(&query) {
                    crate::util::push_unique(&mut out, self.label(&check));
                }
            }
        }
        out
    }

    /// The tie-dependent sites of one model's SQL, as `(function, description)`.
    fn tie_sites(&self, sql: &str) -> Vec<(String, String)> {
        if let Some(hit) = self.tie_sites_cache.borrow().get(sql) {
            return hit.clone();
        }
        let sites: Vec<(String, String)> =
            kumosql_prover::check_tie_determinism_with(sql, &Default::default())
                .findings
                .into_iter()
                .map(|f| (f.function, f.detail))
                .collect();
        self.tie_sites_cache
            .borrow_mut()
            .insert(sql.to_string(), sites.clone());
        sites
    }

    /// Whether `sql` stays out of edits: nondeterministic (see [`crate::sqltools::volatile`]),
    /// except that stable-per-query calls do not count under an execution admission.
    fn volatile(&self, sql: &str) -> bool {
        if let Some(&hit) = self.volatile_cache.borrow().get(sql) {
            return hit;
        }
        let value = match self.parse_query(sql) {
            Some(q) => self.volatile_query(&q),
            None => true,
        };
        self.volatile_cache
            .borrow_mut()
            .insert(sql.to_string(), value);
        value
    }

    /// Whether `sql` calls stable-per-query functions that an execution admission lets a proof
    /// or composition rely on.
    fn stable(&self, sql: &str) -> bool {
        self.authority.admit_execution
            && self.parse_query(sql).is_some_and(|q| {
                matches!(
                    crate::sqltools::query_volatility(&q),
                    crate::sqltools::RunVolatility::StablePerQuery(_)
                )
            })
    }

    /// A rejection of the candidate being checked, with its code and reason text.
    fn reject(&self, code: RejectionCode, why: String) -> (bool, Vec<String>, String) {
        if why.contains(kumosql_prover::smt::UNSTABLE_SELECTION_REASON)
            || why.contains(kumosql_prover::admission::TIE_REFUSAL)
        {
            self.tie_blocked.set(true);
        }
        self.rejection.set(Some(code));
        (false, Vec::new(), why)
    }

    fn add_known(&self, key: String) {
        if self.known.borrow_mut().insert(key.clone()) {
            let folded = kumosql_core::names::fold(&key);
            let mut map = self.known_folded.borrow_mut();
            match map.get(&folded) {
                None => {
                    map.insert(folded, Some(key));
                }
                Some(Some(existing)) if existing == &key => {}
                Some(_) => {
                    map.insert(folded, None);
                }
            }
        }
    }

    fn resolve(&self, name: &str) -> Option<String> {
        if self.known.borrow().contains(name) {
            return Some(name.to_string());
        }
        let folded = kumosql_core::names::fold(name);
        self.known_folded.borrow().get(&folded).cloned().flatten()
    }

    fn score(&self, sql: &str) -> f64 {
        if let Some(hit) = self.scores.borrow().get(sql) {
            return *hit;
        }
        let value = structural(sql, Some(&self.unscored));
        self.scores.borrow_mut().insert(sql.to_string(), value);
        value
    }

    fn cost(&self, state: &BTreeMap<String, String>) -> (f64, usize) {
        (
            crate::util::round_to(
                state.values().map(|s| self.score(s)).sum::<f64>() + state.len() as f64,
                2,
            ),
            state.values().map(String::len).sum(),
        )
    }

    /// Score and byte length of `state` after applying `delta`, in O(changed).
    /// Falls back to an exact `BTreeMap`-ordered sum over cached scores only near a half-way
    /// rounding boundary so `round_to(..., 2)` matches `cost(&delta.apply(state))` identically.
    fn delta_cost(
        &self,
        state: &BTreeMap<String, String>,
        current_scores: &BTreeMap<String, f64>,
        current_raw: f64,
        current_bytes: usize,
        delta: &MoveDelta,
    ) -> (f64, usize) {
        let mut raw = current_raw;
        let mut count = state.len() as isize;
        let mut bytes = current_bytes as isize;
        for key in &delta.removed {
            if let Some(old_sql) = state.get(key) {
                raw -= current_scores[key];
                count -= 1;
                bytes -= old_sql.len() as isize;
            }
        }
        let mut new_scores: Vec<(&String, f64)> = Vec::with_capacity(delta.changed.len());
        for (key, new_sql) in &delta.changed {
            let s = self.score(new_sql);
            if let Some(old_sql) = state.get(key) {
                raw -= current_scores[key];
                bytes -= old_sql.len() as isize;
            } else {
                count += 1;
            }
            raw += s;
            bytes += new_sql.len() as isize;
            new_scores.push((key, s));
        }
        let total = raw + count as f64;
        let frac = (total * 100.0).fract().abs();
        let rounded = if (frac - 0.5).abs() < 1e-5 {
            let removed: BTreeSet<&str> = delta.removed.iter().map(String::as_str).collect();
            let mut exact = 0.0f64;
            let mut base_iter = current_scores.iter().peekable();
            let mut new_iter = new_scores.iter().peekable();
            loop {
                match (base_iter.peek(), new_iter.peek()) {
                    (Some(&(bk, &bs)), Some(&(nk, ns))) => match bk.cmp(*nk) {
                        std::cmp::Ordering::Less => {
                            if !removed.contains(bk.as_str()) {
                                exact += bs;
                            }
                            base_iter.next();
                        }
                        std::cmp::Ordering::Equal => {
                            exact += ns;
                            base_iter.next();
                            new_iter.next();
                        }
                        std::cmp::Ordering::Greater => {
                            exact += ns;
                            new_iter.next();
                        }
                    },
                    (Some(&(bk, &bs)), None) => {
                        if !removed.contains(bk.as_str()) {
                            exact += bs;
                        }
                        base_iter.next();
                    }
                    (None, Some(&(_, ns))) => {
                        exact += ns;
                        new_iter.next();
                    }
                    (None, None) => break,
                }
            }
            crate::util::round_to(exact + count as f64, 2)
        } else {
            crate::util::round_to(total, 2)
        };
        (rounded, bytes.max(0) as usize)
    }

    /// `(tables read, tables and sources read)` of a query (WITH tables aside).
    fn reads_both(&self, sql: &str) -> (BTreeSet<String>, BTreeSet<String>) {
        if let Some(hit) = self.reads_cache.borrow().get(sql) {
            return hit.clone();
        }
        let mut all = BTreeSet::new();
        if let Some(q) = self.parse_query(sql) {
            for name in crate::sqltools::physical_reads(&q) {
                if let Some(key) = self.resolve(&name) {
                    all.insert(key);
                }
            }
        }
        let tables = self.tables.borrow();
        let models: BTreeSet<String> = all
            .iter()
            .filter(|k| tables.contains(*k))
            .cloned()
            .collect();
        let out = (models, all);
        self.reads_cache
            .borrow_mut()
            .insert(sql.to_string(), out.clone());
        out
    }

    fn reads(&self, sql: &str) -> BTreeSet<String> {
        self.reads_both(sql).0
    }

    fn all_reads(&self, sql: &str) -> BTreeSet<String> {
        self.reads_both(sql).1
    }

    fn user_name(&self, key: &str) -> String {
        let back = self.back.borrow();
        let parts = back
            .get(key)
            .cloned()
            .unwrap_or_else(|| key.split('.').map(str::to_string).collect());
        self.names
            .get(&parts)
            .cloned()
            .unwrap_or_else(|| key_of(&parts))
    }

    fn label(&self, text: &str) -> String {
        let back = self.back.borrow();
        let mut pairs: Vec<(&String, &Vec<String>)> = back.iter().collect();
        pairs.sort_by_key(|(k, _)| std::cmp::Reverse(k.len()));
        let mut out = text.to_string();
        for (internal, parts) in pairs {
            let user = self
                .names
                .get(parts)
                .cloned()
                .unwrap_or_else(|| key_of(parts));
            out = out.replace(internal.as_str(), &user);
        }
        out
    }

    fn closure(&self, state: &BTreeMap<String, String>, key: &str) -> Vec<(String, String)> {
        let mut seen: BTreeMap<String, String> = BTreeMap::new();
        let mut todo = vec![key.to_string()];
        while let Some(model) = todo.pop() {
            if seen.contains_key(&model) {
                continue;
            }
            let Some(sql) = state.get(&model) else {
                continue;
            };
            seen.insert(model.clone(), sql.clone());
            todo.extend(self.reads(sql));
        }
        seen.into_iter().collect()
    }

    fn unchanged(&self, state: &BTreeMap<String, String>, key: &str) -> bool {
        state.get(key) == self.original.get(key)
            && self.closure(state, key) == self.closure(&self.original, key)
    }
}

fn rename_reads(query: &mut Query, map: &dyn Fn(&[String]) -> Option<Vec<String>>) {
    query.visit_tables_mut(&mut |factor, bound| {
        if bound {
            return;
        }
        if let TableFactor::Table { name, .. } = factor {
            if let Some(new) = map(&name.parts()) {
                *name = ObjectName(new.into_iter().map(Ident::new).collect());
            }
        }
    });
}

struct Prepared {
    setup: Setup,
    order: Vec<String>,
}

fn prepare(
    tables: &[(String, String)],
    protected: &[String],
    options: &MinimizeOptions,
    extra_texts: &[&str],
) -> Result<Prepared, MinimizationError> {
    if tables.is_empty() {
        return Err(err("give at least one table"));
    }
    let dialect = options.dialect.as_deref().unwrap_or("bigquery");
    if !dialect.eq_ignore_ascii_case("bigquery") {
        return Err(err(format!(
            "only the bigquery dialect is read, not {dialect}"
        )));
    }
    let mut names: BTreeMap<Vec<String>, String> = BTreeMap::new();
    let mut order = Vec::new();
    let mut texts: BTreeMap<Vec<String>, String> = BTreeMap::new();
    for (name, sql) in tables {
        let parts = parts_of(name)?;
        if names.contains_key(&parts) {
            return Err(err(format!("'{name}' is given twice")));
        }
        names.insert(parts.clone(), name.clone());
        texts.insert(parts, sql.clone());
        order.push(name.clone());
    }
    let mut source_specs: BTreeMap<Vec<String>, Value> = BTreeMap::new();
    for (name, spec) in &options.sources {
        let parts = parts_of(name)?;
        if names.contains_key(&parts) {
            return Err(err(format!("'{name}' is both a source and a table")));
        }
        source_specs.insert(parts, spec.clone());
    }
    let mut haystack: Vec<&str> = tables
        .iter()
        .flat_map(|(n, s)| [n.as_str(), s.as_str()])
        .collect();
    haystack.extend(options.sources.keys().map(String::as_str));
    haystack.extend(extra_texts.iter().copied());
    let catalogs = fresh_catalogs(haystack);
    let mut fixed_specs: BTreeMap<Vec<String>, Option<Vec<String>>> = BTreeMap::new();
    for (name, columns) in options
        .fixed
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .chain(options.incremental.iter().map(|n| (n.clone(), None)))
    {
        let parts = parts_of(&name)?;
        if !names.contains_key(&parts) {
            return Err(err(format!(
                "fixed table '{name}' is not one of the tables"
            )));
        }
        fixed_specs.entry(parts).or_insert(columns);
    }
    let mut parsed: BTreeMap<Vec<String>, Option<Query>> = BTreeMap::new();
    let mut reads: Vec<Vec<String>> = Vec::new();
    for (parts, sql) in &texts {
        let tree = if fixed_specs.contains_key(parts) {
            None
        } else {
            single_query(sql)
        };
        if let Some(q) = &tree {
            for read in q.referenced_tables() {
                let ref_parts: Vec<String> = [
                    read.project.clone(),
                    read.dataset.clone(),
                    Some(read.name.clone()),
                ]
                .into_iter()
                .flatten()
                .collect();
                if ref_parts.len() <= 3 {
                    reads.push(ref_parts);
                }
            }
        }
        parsed.insert(parts.clone(), tree);
    }
    // A source the caller spells differently from the SQL (`P.Raw.Events` for `p.raw.events`) is
    // the same table, not a second one that differs only by case. The SQL's spelling is the one
    // the rewrites keep; two spellings in the SQL itself stay a real clash.
    let source_specs: BTreeMap<Vec<String>, Value> = source_specs
        .into_iter()
        .map(|(parts, spec)| (spelled_by_sql(&parts, &names, &reads), spec))
        .collect();
    let mut mapping: BTreeMap<Vec<String>, Vec<String>> = BTreeMap::new();
    let mut back: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for parts in names.keys().chain(source_specs.keys()) {
        let internal = internal_name(parts, &catalogs);
        back.insert(key_of(&internal), parts.clone());
        mapping.insert(parts.clone(), internal);
    }
    for ref_parts in reads {
        mapping.entry(ref_parts.clone()).or_insert_with(|| {
            let internal = internal_name(&ref_parts, &catalogs);
            back.insert(key_of(&internal), ref_parts);
            internal
        });
    }
    let mut protected_keys: Vec<String> = Vec::new();
    for name in protected {
        let parts = parts_of(name)?;
        if !names.contains_key(&parts) {
            return Err(err(format!(
                "protected table '{name}' is not one of the tables"
            )));
        }
        crate::util::push_unique(&mut protected_keys, key_of(&mapping[&parts]));
    }
    let map = |parts: &[String]| mapping.get(parts).cloned();
    let mut original: BTreeMap<String, String> = BTreeMap::new();
    let mut opaque: BTreeSet<String> = BTreeSet::new();
    let mut opaque_text: BTreeMap<String, String> = BTreeMap::new();
    let mut table_keys: BTreeSet<String> = BTreeSet::new();
    for (parts, tree) in &parsed {
        let key = key_of(&mapping[parts]);
        table_keys.insert(key.clone());
        match tree {
            None => {
                opaque.insert(key.clone());
                opaque_text.insert(key, texts[parts].clone());
            }
            Some(q) => {
                let mut q = q.clone();
                rename_reads(&mut q, &map);
                original.insert(key, print(&q));
            }
        }
    }
    let mut source_columns: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut facts: Vec<Facts> = Vec::new();
    for (parts, spec) in &source_specs {
        let key = key_of(&mapping[parts]);
        let (typed, key_cols, not_null) = source_facts(spec)?;
        if !typed.is_empty() {
            source_columns.insert(
                key.clone(),
                typed
                    .iter()
                    .map(|(c, _)| kumosql_core::names::fold(c))
                    .collect(),
            );
        }
        let mut nn = not_null.clone();
        nn.extend(key_cols.iter().cloned());
        facts.push((
            key,
            typed.iter().map(|(c, _)| c.clone()).collect(),
            nn,
            if key_cols.is_empty() {
                Vec::new()
            } else {
                vec![key_cols]
            },
            typed.into_iter().filter(|(_, t)| !t.is_empty()).collect(),
        ));
    }
    for (parts, columns) in &fixed_specs {
        if let Some(columns) = columns {
            source_columns.insert(
                key_of(&mapping[parts]),
                columns
                    .iter()
                    .map(|c| kumosql_core::names::fold(c))
                    .collect(),
            );
        }
    }
    let known: BTreeSet<String> = back.keys().cloned().collect();
    let mut known_folded: HashMap<String, Option<String>> = HashMap::with_capacity(known.len());
    for key in &known {
        let folded = kumosql_core::names::fold(key);
        match known_folded.get(&folded) {
            None => {
                known_folded.insert(folded, Some(key.clone()));
            }
            Some(_) => {
                known_folded.insert(folded, None);
            }
        }
    }
    let protected_opaque: Vec<String> = protected_keys
        .iter()
        .filter(|k| opaque.contains(*k))
        .cloned()
        .collect();
    protected_keys.retain(|k| !opaque.contains(k));
    let setup = Setup {
        original,
        protected: protected_keys,
        opaque: opaque.clone(),
        pinned: BTreeSet::new(),
        fixed: BTreeSet::new(),
        tables: RefCell::new(table_keys),
        known: RefCell::new(known),
        known_folded: RefCell::new(known_folded),
        source_columns,
        facts,
        back: RefCell::new(back),
        names: names.clone(),
        catalogs,
        ambiguous: BTreeSet::new(),
        touching: BTreeSet::new(),
        protected_opaque,
        checked: BTreeSet::new(),
        keep_columns: BTreeMap::new(),
        factor: options.factor,
        opaque_text,
        unscored: RefCell::new(0),
        scores: RefCell::default(),
        proofs: RefCell::default(),
        authority: Authority {
            congruence: options.congruence,
            shared_choice: options.shared_choice,
            admit_execution: options.admit_execution,
            same_tie_breaking: options.same_tie_breaking,
            ..Authority::from(options.admission)
        },
        timeout: options.timeout,
        cache: options.proof_cache.clone(),
        timed_out: std::cell::Cell::new(0),
        max_sql_bytes: effective_max_sql_bytes(options.max_sql_bytes)?,
        rejection: std::cell::Cell::new(None),
        forms: RefCell::default(),
        reads_cache: RefCell::default(),
        parsed_cache: RefCell::default(),
        volatile_cache: RefCell::default(),
        tie_sites_cache: RefCell::default(),
        tie_blocked: std::cell::Cell::new(false),
        original_columns: RefCell::default(),
        new_tables: RefCell::default(),
        provenance: RefCell::default(),
        reuse: RefCell::default(),
        near: RefCell::default(),
    };
    let reads: BTreeMap<String, BTreeSet<String>> = setup
        .original
        .iter()
        .map(|(k, sql)| (k.clone(), setup.reads(sql).into_iter().collect()))
        .collect();
    if !cyclic_components(&reads).is_empty() {
        return Err(err("the tables read each other in a cycle"));
    }
    let mut setup = setup;
    // an unreadable table's text is not renamed: any table whose name it mentions counts as read
    let word = Regex::new(r"[A-Za-z_][A-Za-z0-9_]*").expect("regex");
    let words: BTreeSet<String> = setup
        .opaque_text
        .values()
        .flat_map(|t| {
            word.find_iter(t)
                .map(|m| m.as_str().to_lowercase())
                .collect::<Vec<_>>()
        })
        .collect();
    let mentioned: BTreeSet<String> = setup
        .original
        .keys()
        .filter(|k| words.contains(&k.rsplit('.').next().unwrap_or(k).to_lowercase()))
        .cloned()
        .collect();
    let back_parts: Vec<Vec<String>> = setup.back.borrow().values().cloned().collect();
    let clash: BTreeSet<String> = ambiguous(back_parts.iter())
        .iter()
        .map(|parts| key_of(&mapping.get(parts).cloned().unwrap_or_else(|| parts.clone())))
        .collect();
    let touching: BTreeSet<String> = setup
        .original
        .iter()
        .filter(|(k, sql)| clash.contains(*k) || !setup.all_reads(sql).is_disjoint(&clash))
        .map(|(k, _)| k.clone())
        .collect();
    let pinned: BTreeSet<String> = mentioned
        .iter()
        .chain(touching.iter())
        .filter(|r| setup.original.contains_key(*r) && !setup.protected.contains(r))
        .cloned()
        .collect();
    let mut fixed: BTreeSet<String> = setup.opaque.clone();
    fixed.extend(touching.iter().cloned());
    fixed.extend(
        setup
            .original
            .iter()
            .filter(|(_, sql)| setup.volatile(sql) && !setup.movable_under_ties(sql))
            .map(|(k, _)| k.clone()),
    );
    setup.pinned = pinned;
    setup.fixed = fixed;
    setup.ambiguous = clash;
    setup.touching = touching;
    for name in &options.checked {
        let parts = parts_of(name)?;
        if !names.contains_key(&parts) {
            return Err(err(format!(
                "checked table '{name}' is not one of the tables"
            )));
        }
        let key = key_of(&mapping[&parts]);
        if setup.original.contains_key(&key)
            && !setup.protected.contains(&key)
            && !setup.pinned.contains(&key)
        {
            setup.checked.insert(key);
        }
    }
    for (name, columns) in &options.keep_columns {
        if let Ok(parts) = parts_of(name) {
            if let Some(internal) = mapping.get(&parts) {
                setup.keep_columns.insert(
                    key_of(internal),
                    columns.iter().map(|c| c.to_lowercase()).collect(),
                );
            }
        }
    }
    Ok(Prepared { setup, order })
}

// ---------------------------------------------------------------------------------- columns

fn factor_columns(
    factor: &TableFactor,
    columns: &BTreeMap<String, Vec<String>>,
    ctes: &BTreeMap<String, Vec<String>>,
    resolve: &dyn Fn(&str) -> Option<String>,
) -> Option<Vec<String>> {
    match factor {
        TableFactor::Table { name, .. } => {
            let dotted = name.dotted();
            if !dotted.contains('.') {
                if let Some(c) = ctes.get(&dotted.to_lowercase()) {
                    return Some(c.clone());
                }
            }
            columns.get(&resolve(&dotted)?).cloned()
        }
        TableFactor::Derived { subquery, .. } => output_names(subquery, columns, resolve),
        _ => None,
    }
}

fn factor_label(factor: &TableFactor) -> Option<String> {
    match factor {
        TableFactor::Table { name, alias, .. } => Some(
            alias
                .as_ref()
                .map(|a| a.value.clone())
                .unwrap_or_else(|| name.base_name()),
        ),
        other => other.alias().map(|a| a.value.clone()),
    }
}

/// Output column names of a query, expanding stars from known columns; `None` when unknown.
fn output_names(
    query: &Query,
    columns: &BTreeMap<String, Vec<String>>,
    resolve: &dyn Fn(&str) -> Option<String>,
) -> Option<Vec<String>> {
    if let Some(names) = query.output_names() {
        return Some(names.iter().map(|n| n.to_lowercase()).collect());
    }
    if !query.pipes.is_empty() {
        return None;
    }
    let mut ctes: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if let Some(with) = &query.with {
        if with.recursive {
            return None;
        }
        for cte in &with.ctes {
            if let Some(names) = output_names(&cte.query, columns, resolve) {
                ctes.insert(cte.name.value.to_lowercase(), names);
            }
        }
    }
    let mut body = &query.body;
    let select = loop {
        match body {
            SetExpr::Select(s) => break s,
            SetExpr::SetOperation { left, .. } => body = left,
            SetExpr::Query(q) => return output_names(q, columns, resolve),
            SetExpr::From(_) => return None,
        }
    };
    let mut factors: Vec<&TableFactor> = Vec::new();
    for twj in &select.from {
        factors.push(&twj.relation);
        for join in &twj.joins {
            if matches!(join.constraint, JoinConstraint::Using(_)) || join.natural {
                return None;
            }
            factors.push(&join.relation);
        }
    }
    let mut out = Vec::new();
    for item in &select.projection {
        match item {
            SelectItem::Expr { .. } => out.push(item.output_name()?.to_lowercase()),
            SelectItem::Wildcard(options) => {
                if !options.replace.is_empty() && options.except.is_empty() {
                    // REPLACE keeps the names
                }
                let except: BTreeSet<String> = options
                    .except
                    .iter()
                    .map(|e| e.value.to_lowercase())
                    .collect();
                for factor in &factors {
                    for c in factor_columns(factor, columns, &ctes, resolve)? {
                        if !except.contains(&c) {
                            out.push(c);
                        }
                    }
                }
            }
            SelectItem::QualifiedWildcard { qualifier, options } => {
                let parts = kumosql_analysis::sqlutil::column_parts(qualifier)?;
                if parts.len() != 1 {
                    return None;
                }
                let factor = factors
                    .iter()
                    .find(|f| factor_label(f).is_some_and(|l| l.eq_ignore_ascii_case(&parts[0])))?;
                let except: BTreeSet<String> = options
                    .except
                    .iter()
                    .map(|e| e.value.to_lowercase())
                    .collect();
                for c in factor_columns(factor, columns, &ctes, resolve)? {
                    if !except.contains(&c) {
                        out.push(c);
                    }
                }
            }
        }
    }
    Some(out)
}

fn state_columns(setup: &Setup, state: &BTreeMap<String, String>) -> BTreeMap<String, Vec<String>> {
    let mut columns = setup.source_columns.clone();
    let keys: Vec<&str> = state.keys().map(String::as_str).collect();
    let n = keys.len();
    let index: HashMap<&str, usize> = keys.iter().enumerate().map(|(i, &k)| (k, i)).collect();
    let mut indeg = vec![0usize; n];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, &key) in keys.iter().enumerate() {
        for r in setup.reads(&state[key]) {
            if let Some(&ri) = index.get(r.as_str()) {
                if ri != i {
                    indeg[i] += 1;
                    dependents[ri].push(i);
                }
            }
        }
    }
    let mut queue: std::collections::VecDeque<usize> = indeg
        .iter()
        .enumerate()
        .filter(|(_, &d)| d == 0)
        .map(|(i, _)| i)
        .collect();
    let resolve = |n: &str| setup.resolve(n);
    while let Some(i) = queue.pop_front() {
        let key = keys[i];
        let sql = &state[key];
        if let Some(names) = setup
            .parse_query(sql)
            .and_then(|q| output_names(&q, &columns, &resolve))
        {
            if !names.is_empty() {
                columns.insert(key.to_string(), names);
            }
        }
        for &dep in &dependents[i] {
            indeg[dep] -= 1;
            if indeg[dep] == 0 {
                queue.push_back(dep);
            }
        }
    }
    columns
}

fn state_columns_indexed(
    setup: &Setup,
    state: &BTreeMap<String, String>,
    round: &RoundIndex,
) -> BTreeMap<String, Vec<String>> {
    let mut columns = setup.source_columns.clone();
    let n = round.keys.len();
    let mut indeg = vec![0usize; n];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, reads) in round.reads.iter().enumerate() {
        for r in reads {
            if let Some(&ri) = round.index.get(r) {
                if ri != i {
                    indeg[i] += 1;
                    dependents[ri].push(i);
                }
            }
        }
    }
    let mut queue: std::collections::VecDeque<usize> = indeg
        .iter()
        .enumerate()
        .filter(|(_, &d)| d == 0)
        .map(|(i, _)| i)
        .collect();
    let resolve = |n: &str| setup.resolve(n);
    while let Some(i) = queue.pop_front() {
        let key = &round.keys[i];
        let sql = &state[key];
        if let Some(names) = setup
            .parse_query(sql)
            .and_then(|q| output_names(&q, &columns, &resolve))
        {
            if !names.is_empty() {
                columns.insert(key.clone(), names);
            }
        }
        for &dep in &dependents[i] {
            indeg[dep] -= 1;
            if indeg[dep] == 0 {
                queue.push_back(dep);
            }
        }
    }
    columns
}

fn columns_after_delta(
    setup: &Setup,
    base: &BTreeMap<String, Vec<String>>,
    delta: &MoveDelta,
) -> BTreeMap<String, Vec<String>> {
    let mut columns = base.clone();
    for key in &delta.removed {
        columns.remove(key);
    }
    let mut pending: BTreeMap<&str, (&str, BTreeSet<String>)> = delta
        .changed
        .iter()
        .map(|(k, sql)| (k.as_str(), (sql.as_str(), setup.reads(sql))))
        .collect();
    let resolve = |n: &str| setup.resolve(n);
    for _ in 0..=pending.len() {
        let ready: Vec<&str> = pending
            .iter()
            .filter(|(k, (_, reads))| {
                !reads
                    .iter()
                    .any(|r| r.as_str() != **k && pending.contains_key(r.as_str()))
            })
            .map(|(k, _)| *k)
            .collect();
        if ready.is_empty() {
            break;
        }
        for key in ready {
            let (sql, _) = pending.remove(key).expect("pending");
            if let Some(names) = setup
                .parse_query(sql)
                .and_then(|q| output_names(&q, &columns, &resolve))
            {
                if !names.is_empty() {
                    columns.insert(key.to_string(), names);
                } else {
                    columns.remove(key);
                }
            } else {
                columns.remove(key);
            }
        }
        if pending.is_empty() {
            break;
        }
    }
    columns
}

fn schema_for(setup: &Setup, columns: &BTreeMap<String, Vec<String>>) -> ProverSchema {
    let mut schema = ProverSchema::new();
    for (key, cols, not_null, keys, types) in &setup.facts {
        let fold = |c: &String| kumosql_core::names::fold(c);
        let mut table = TableSchema::new(cols.iter().map(fold))
            .with_types(types.iter().map(|(c, t)| (fold(c), t.to_uppercase())))
            .with_not_null(not_null.iter().map(fold));
        for k in keys {
            table = table.with_unique_key(k.iter().map(fold));
        }
        schema.add_table(key, table);
    }
    for (key, cols) in columns {
        schema.add_table(key, TableSchema::new(cols.iter().cloned()));
    }
    schema
}

// ---------------------------------------------------------------------------------- proofs

fn expanded(
    setup: &Setup,
    sqls: &BTreeMap<String, String>,
    key: &str,
    stop: &BTreeSet<String>,
    trail: &[String],
) -> Result<Query, String> {
    let mut query = match setup.parse_query(&sqls[key]) {
        Some(q) => (*q).clone(),
        None => crate::sqltools::query_or_error(&sqls[key])?,
    };
    let mut deeper = trail.to_vec();
    deeper.push(key.to_string());
    let resolve = |n: &str| setup.resolve(n);
    let mut failure: Option<String> = None;
    let mut swap = |_: &ObjectName, alias: Option<&Ident>, found: &str| {
        if stop.contains(found) || !sqls.contains_key(found) || deeper.iter().any(|t| t == found) {
            return Ok(None);
        }
        match expanded(setup, sqls, found, stop, &deeper) {
            Ok(body) => Ok(Some(TableFactor::Derived {
                subquery: Box::new(body),
                alias: Some(Ident::new(alias_of(alias, found))),
                sample: None,
            })),
            Err(e) => {
                failure = Some(e.clone());
                Err(ReplaceError::Parse(e))
            }
        }
    };
    crate::sqltools::replace_in_query(&mut query, &resolve, &mut swap)
        .map_err(|e| failure.clone().unwrap_or_else(|| e.to_string()))?;
    Ok(query)
}

fn shared(setup: &Setup, state: &BTreeMap<String, String>) -> BTreeSet<String> {
    fn same(
        setup: &Setup,
        state: &BTreeMap<String, String>,
        key: &str,
        trail: &mut Vec<String>,
        memo: &mut BTreeMap<String, bool>,
    ) -> bool {
        if let Some(v) = memo.get(key) {
            return *v;
        }
        if trail.iter().any(|t| t == key) || state.get(key) != setup.original.get(key) {
            return false;
        }
        trail.push(key.to_string());
        let result = setup
            .reads(&state[key])
            .iter()
            .filter(|r| setup.original.contains_key(*r))
            .all(|r| same(setup, state, r, trail, memo));
        trail.pop();
        memo.insert(key.to_string(), result);
        result
    }
    let mut memo = BTreeMap::new();
    state
        .keys()
        .filter(|k| {
            setup.original.contains_key(*k) && same(setup, state, k, &mut Vec::new(), &mut memo)
        })
        .cloned()
        .collect()
}

fn projected(query: Query, columns: &[String]) -> Query {
    let projection = columns
        .iter()
        .map(|c| SelectItem::Expr {
            expr: Expr::Identifier(Ident::new(c.clone())),
            alias: None,
        })
        .collect();
    let mut select = Select::new(projection);
    select.from = vec![TableWithJoins {
        relation: TableFactor::Derived {
            subquery: Box::new(query),
            alias: Some(Ident::new("kumo_kept")),
            sample: None,
        },
        joins: Vec::new(),
    }];
    Query::from_select(select)
}

fn effective_timeout(setup: &Setup, deadline: Option<Instant>) -> Option<std::time::Duration> {
    let remaining = deadline.map(|d| d.saturating_duration_since(Instant::now()));
    match (setup.timeout, remaining) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Immutable, `Send + Sync` snapshot of proof inputs for parallel `compose` and `verify_tables`
/// waves. Holds pre-parsed ASTs and a read-only copy of already-cached proof outcomes so worker
/// threads run pure proof calls with zero shared mutable state.
pub(super) struct ProveSnapshot {
    pub(super) original: BTreeMap<String, String>,
    pub(super) state: BTreeMap<String, String>,
    pub(super) source_columns: BTreeMap<String, Vec<String>>,
    pub(super) facts: Vec<Facts>,
    pub(super) known: BTreeSet<String>,
    pub(super) known_folded: HashMap<String, Option<String>>,
    pub(super) authority: Authority,
    pub(super) timeout: Option<std::time::Duration>,
    pub(super) cache: Option<std::sync::Arc<ProofCache>>,
    pub(super) max_sql_bytes: usize,
    parsed: HashMap<String, Query>,
    proofs: BTreeMap<(String, String), Checked>,
}

impl ProveSnapshot {
    fn build(setup: &Setup, state: &BTreeMap<String, String>) -> Self {
        let mut parsed: HashMap<String, Query> = HashMap::new();
        for sql in setup.original.values().chain(state.values()) {
            if !parsed.contains_key(sql) {
                if let Some(q) = setup.parse_query(sql) {
                    parsed.insert(sql.clone(), (*q).clone());
                }
            }
        }
        ProveSnapshot {
            original: setup.original.clone(),
            state: state.clone(),
            source_columns: setup.source_columns.clone(),
            facts: setup.facts.clone(),
            known: setup.known.borrow().clone(),
            known_folded: setup.known_folded.borrow().clone(),
            authority: setup.authority,
            timeout: setup.timeout,
            cache: setup.cache.clone(),
            max_sql_bytes: setup.max_sql_bytes,
            parsed,
            proofs: setup.proofs.borrow().clone(),
        }
    }

    fn resolve(&self, name: &str) -> Option<String> {
        if self.known.contains(name) {
            return Some(name.to_string());
        }
        let folded = kumosql_core::names::fold(name);
        self.known_folded.get(&folded).cloned().flatten()
    }

    fn expanded_from(
        &self,
        sqls: &BTreeMap<String, String>,
        key: &str,
        stop: &BTreeSet<String>,
        trail: &[String],
    ) -> Result<Query, String> {
        let sql = &sqls[key];
        let mut query = match self.parsed.get(sql) {
            Some(q) => q.clone(),
            None => crate::sqltools::query_or_error(sql)?,
        };
        let mut deeper = trail.to_vec();
        deeper.push(key.to_string());
        let resolve = |n: &str| self.resolve(n);
        let mut failure: Option<String> = None;
        let mut swap = |_: &ObjectName, alias: Option<&Ident>, found: &str| {
            if stop.contains(found)
                || !sqls.contains_key(found)
                || deeper.iter().any(|t| t == found)
            {
                return Ok(None);
            }
            match self.expanded_from(sqls, found, stop, &deeper) {
                Ok(body) => Ok(Some(TableFactor::Derived {
                    subquery: Box::new(body),
                    alias: Some(Ident::new(alias_of(alias, found))),
                    sample: None,
                })),
                Err(e) => {
                    failure = Some(e.clone());
                    Err(ReplaceError::Parse(e))
                }
            }
        };
        crate::sqltools::replace_in_query(&mut query, &resolve, &mut swap)
            .map_err(|e| failure.clone().unwrap_or_else(|| e.to_string()))?;
        Ok(query)
    }

    fn schema_for_stop(
        &self,
        before: &BTreeMap<String, Vec<String>>,
        stop: &BTreeSet<String>,
    ) -> ProverSchema {
        let mut schema = ProverSchema::new();
        for (key, cols, not_null, keys, types) in &self.facts {
            let fold = |c: &String| kumosql_core::names::fold(c);
            let mut table = TableSchema::new(cols.iter().map(fold))
                .with_types(types.iter().map(|(c, t)| (fold(c), t.to_uppercase())))
                .with_not_null(not_null.iter().map(fold));
            for k in keys {
                table = table.with_unique_key(k.iter().map(fold));
            }
            schema.add_table(key, table);
        }
        for (k, cols) in before {
            if stop.contains(k) || self.source_columns.contains_key(k) {
                schema.add_table(k, TableSchema::new(cols.iter().cloned()));
            }
        }
        schema
    }

    fn effective_timeout(&self, deadline: Option<Instant>) -> Option<std::time::Duration> {
        let remaining = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        match (self.timeout, remaining) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    pub(super) fn prove_expanded(
        &self,
        key: &str,
        stop: &BTreeSet<String>,
        schema: &ProverSchema,
        narrowed: Option<&[String]>,
        deadline: Option<Instant>,
        local_proofs: &mut HashMap<(String, String), Checked>,
    ) -> (Checked, Option<((String, String), Checked)>, bool) {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return (
                (
                    false,
                    Vec::new(),
                    format!("{key}: time limit reached"),
                    not_proved("time limit reached"),
                ),
                None,
                true,
            );
        }
        let left = match self.expanded_from(&self.original, key, stop, &[]) {
            Ok(q) => q,
            Err(e) => {
                return (
                    (
                        false,
                        Vec::new(),
                        format!("{key}: {e}"),
                        not_proved(COULD_NOT_EXPAND),
                    ),
                    None,
                    false,
                )
            }
        };
        let left = match narrowed {
            Some(columns) => projected(left, columns),
            None => left,
        };
        let right = match self.expanded_from(&self.state, key, stop, &[]) {
            Ok(q) => q,
            Err(e) => {
                return (
                    (
                        false,
                        Vec::new(),
                        format!("{key}: {e}"),
                        not_proved(COULD_NOT_EXPAND),
                    ),
                    None,
                    false,
                )
            }
        };
        let (left, right) = (print(&left), print(&right));
        if left.len().max(right.len()) > self.max_sql_bytes {
            return (
                (
                    false,
                    Vec::new(),
                    format!("{key}: {GREW_TOO_LARGE}"),
                    not_proved(GREW_TOO_LARGE),
                ),
                None,
                false,
            );
        }
        let signature = (left.clone(), right.clone());
        if let Some(hit) = local_proofs
            .get(&signature)
            .or_else(|| self.proofs.get(&signature))
        {
            return (hit.clone(), None, false);
        }
        let timeout = self.effective_timeout(deadline);
        let options = self.authority.prove_options(schema, false, timeout);
        let mut result = prove_with_cache(&left, &right, &options, self.cache.as_deref());
        if !result.timed_out
            && result.status != EquivalenceStatus::Proven
            && self.authority.congruence
            && deadline.is_none_or(|d| Instant::now() < d)
        {
            let congruent = kumosql_prover::prove_by_congruence(
                &left,
                &right,
                &kumosql_prover::CongruenceOptions::new(kumosql_prover::ProveOptions {
                    compare_names: true,
                    ..self
                        .authority
                        .prove_options(schema, false, self.effective_timeout(deadline))
                })
                .with_shared_choice(self.authority.shared_choice),
            );
            if congruent.congruence && congruent.result.status == EquivalenceStatus::Proven {
                result = congruent.result;
            }
        }
        let timed_out = result.timed_out;
        let decision = decide_proof(key, &left, &right, &result, &options, self.authority, true);
        let proved = result.status == EquivalenceStatus::Proven;
        let outcome = if proved && decision.admission.permitted {
            let mut assumptions = schema.notes();
            assumptions.extend(result.assumptions);
            (
                true,
                crate::util::dedup_keep_order(assumptions),
                format!("{key}: {}", result.reason),
                decision.admission,
            )
        } else if proved {
            (
                false,
                Vec::new(),
                format!("{key}: {}", refusal_of(&decision.admission)),
                decision.admission,
            )
        } else {
            (
                false,
                Vec::new(),
                format!("{key}: {}", result.reason),
                decision.admission,
            )
        };
        let cache_entry = if !(timed_out && deadline.is_some()) {
            local_proofs.insert(signature.clone(), outcome.clone());
            Some((signature, outcome.clone()))
        } else {
            None
        };
        (outcome, cache_entry, timed_out)
    }
}

fn prove_expanded(
    setup: &Setup,
    state: &BTreeMap<String, String>,
    key: &str,
    before: &BTreeMap<String, Vec<String>>,
    stop: &BTreeSet<String>,
    narrowed: Option<&[String]>,
    deadline: Option<Instant>,
) -> Checked {
    if deadline.is_some_and(|d| Instant::now() >= d) {
        setup.timed_out.set(setup.timed_out.get() + 1);
        return (
            false,
            Vec::new(),
            format!("{key}: time limit reached"),
            not_proved("time limit reached"),
        );
    }
    let left = match expanded(setup, &setup.original, key, stop, &[]) {
        Ok(q) => q,
        Err(e) => {
            return (
                false,
                Vec::new(),
                format!("{key}: {e}"),
                not_proved(COULD_NOT_EXPAND),
            )
        }
    };
    let left = match narrowed {
        Some(columns) => projected(left, columns),
        None => left,
    };
    let right = match expanded(setup, state, key, stop, &[]) {
        Ok(q) => q,
        Err(e) => {
            return (
                false,
                Vec::new(),
                format!("{key}: {e}"),
                not_proved(COULD_NOT_EXPAND),
            )
        }
    };
    let (left, right) = (print(&left), print(&right));
    if left.len().max(right.len()) > setup.max_sql_bytes {
        return (
            false,
            Vec::new(),
            format!("{key}: {GREW_TOO_LARGE}"),
            not_proved(GREW_TOO_LARGE),
        );
    }
    let signature = (left.clone(), right.clone());
    if let Some(hit) = setup.proofs.borrow().get(&signature) {
        return hit.clone();
    }
    let columns: BTreeMap<String, Vec<String>> = before
        .iter()
        .filter(|(k, _)| stop.contains(*k) || setup.source_columns.contains_key(*k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let schema = schema_for(setup, &columns);
    let timeout = effective_timeout(setup, deadline);
    let options = setup.authority.prove_options(&schema, false, timeout);
    let mut result = prove_with_cache(&left, &right, &options, setup.cache.as_deref());
    if !result.timed_out
        && result.status != EquivalenceStatus::Proven
        && setup.authority.congruence
        && deadline.is_none_or(|d| Instant::now() < d)
    {
        // `check` compared the output columns before proving, so names agree
        let congruent = kumosql_prover::prove_by_congruence(
            &left,
            &right,
            &kumosql_prover::CongruenceOptions::new(kumosql_prover::ProveOptions {
                compare_names: true,
                ..setup
                    .authority
                    .prove_options(&schema, false, effective_timeout(setup, deadline))
            })
            .with_shared_choice(setup.authority.shared_choice),
        );
        if congruent.congruence && congruent.result.status == EquivalenceStatus::Proven {
            result = congruent.result;
        }
    }
    if result.timed_out {
        setup.timed_out.set(setup.timed_out.get() + 1);
    }
    // `check` compared the output columns before proving (or narrowed both sides to the same
    // columns), so the positional proof covers the names
    let decision = decide_proof(key, &left, &right, &result, &options, setup.authority, true);
    let proved = result.status == EquivalenceStatus::Proven;
    let outcome = if proved && decision.admission.permitted {
        let mut assumptions = schema.notes();
        assumptions.extend(result.assumptions);
        (
            true,
            crate::util::dedup_keep_order(assumptions),
            format!("{key}: {}", result.reason),
            decision.admission,
        )
    } else if proved {
        (
            false,
            Vec::new(),
            format!("{key}: {}", refusal_of(&decision.admission)),
            decision.admission,
        )
    } else {
        (
            false,
            Vec::new(),
            format!("{key}: {}", result.reason),
            decision.admission,
        )
    };
    if !(result.timed_out && deadline.is_some()) {
        setup.proofs.borrow_mut().insert(signature, outcome.clone());
    }
    outcome
}

fn prove_with_cache(
    left: &str,
    right: &str,
    options: &ProveOptions,
    cache: Option<&kumosql_prover::ProofCache>,
) -> kumosql_prover::EquivalenceResult {
    match cache {
        Some(cache) => cache.prove(left, right, options),
        None => kumosql_prover::work::prove_equivalent(left, right, options),
    }
}

/// When `key` is left unproven because its rows can tie (`why`), and the edit leaves every
/// tie-dependent window as it was: the queries counting the tied groups of those windows (see
/// [`kumosql_prover::tie_check_sql`]). Empty otherwise, and when same tie-breaking is already
/// assumed.
fn tie_checks(
    setup: &Setup,
    state: &BTreeMap<String, String>,
    key: &str,
    why: &str,
) -> Vec<String> {
    let about_ties = why.contains(kumosql_prover::smt::UNSTABLE_SELECTION_REASON)
        || why.contains(kumosql_prover::admission::TIE_REFUSAL);
    if !about_ties || setup.authority.ties_allowed() || kumosql_prover::deadline::expired() {
        return Vec::new();
    }
    let none = BTreeSet::new();
    let (Ok(left), Ok(right)) = (
        expanded(setup, &setup.original, key, &none, &[]),
        expanded(setup, state, key, &none, &[]),
    ) else {
        return Vec::new();
    };
    let facts = kumosql_prover::TieFacts {
        types: schema_for(setup, &BTreeMap::new()).tie_facts().types,
        ..Default::default()
    };
    if !kumosql_prover::same_tie_sites(&print(&left), &print(&right), &facts) {
        return Vec::new();
    }
    kumosql_prover::tie_check_sql(&left)
}

/// `(admitted, assumptions, why not, admission)` of one protected table or a set of them.
type Checked = (bool, Vec<String>, String, Admission);

fn not_proved(why: &str) -> Admission {
    Admission::refuse(AdmissionReason::new(AdmissionCode::Refused, why))
}

fn kept_in_order(kept: Option<&Vec<String>>, original: Option<&Vec<String>>) -> bool {
    let (Some(kept), Some(original)) = (kept, original) else {
        return false;
    };
    if kept.is_empty() || original.is_empty() {
        return false;
    }
    let mut remaining = original.iter();
    kept.iter().all(|name| remaining.any(|o| o == name))
}

fn captured(setup: &Setup, sql: &str) -> Option<String> {
    if count_ascii_ci(sql, "with") == 0 {
        return None;
    }
    let query = setup.parse_query(sql)?;
    let ctes = cte_names(&query);
    if ctes.is_empty() {
        return None;
    }
    let back = setup.back.borrow();
    for read in crate::sqltools::physical_reads(&query) {
        if let Some(given) = setup.resolve(&read).and_then(|k| back.get(&k).cloned()) {
            if given.len() == 1 && ctes.contains(&given[0].to_lowercase()) {
                return Some(given[0].clone());
            }
        }
    }
    None
}

fn dangling(setup: &Setup, state: &BTreeMap<String, String>, keys: &[String]) -> Option<String> {
    let mut todo: Vec<String> = keys.to_vec();
    let mut seen = BTreeSet::new();
    while let Some(key) = todo.pop() {
        if !seen.insert(key.clone()) {
            continue;
        }
        let Some(sql) = state.get(&key) else {
            continue;
        };
        for read in setup.reads(sql) {
            if !state.contains_key(&read) && !setup.opaque.contains(&read) {
                return Some(read);
            }
            todo.push(read);
        }
    }
    None
}

fn default_keys(setup: &Setup, state: &BTreeMap<String, String>) -> Vec<String> {
    let mut keys = setup.protected.clone();
    keys.extend(setup.pinned.iter().cloned());
    keys.extend(
        setup
            .checked
            .iter()
            .filter(|k| state.contains_key(*k))
            .cloned(),
    );
    keys
}

/// Every protected table (or `keys`) of `state` keeps its output names and is proved equal with
/// an admitted proof; each decided proof's admission is pushed to `admissions`.
/// Precomputed per-state facts shared across checking multiple protected keys of the same `state`.
struct CheckContext {
    before: BTreeMap<String, Vec<String>>,
    after: BTreeMap<String, Vec<String>>,
    unchanged_keys: BTreeSet<String>,
    oversized: bool,
    captured_err: Option<(String, String)>,
}

impl CheckContext {
    fn build(setup: &Setup, state: &BTreeMap<String, String>) -> Self {
        let oversized = state.values().any(|s| s.len() > setup.max_sql_bytes);
        let before = {
            let mut cached = setup.original_columns.borrow_mut();
            cached
                .get_or_insert_with(|| state_columns(setup, &setup.original))
                .clone()
        };
        let after = state_columns(setup, state);
        let unchanged_keys = shared(setup, state);
        let mut captured_err = None;
        for (key, sql) in state {
            if setup.original.get(key) != Some(sql) {
                if let Some(name) = captured(setup, sql) {
                    captured_err = Some((key.clone(), name));
                    break;
                }
            }
        }
        CheckContext {
            before,
            after,
            unchanged_keys,
            oversized,
            captured_err,
        }
    }
}

fn check_proved(
    setup: &Setup,
    state: &BTreeMap<String, String>,
    keys: Option<&[String]>,
    admissions: &mut Vec<Admission>,
    deadline: Option<Instant>,
) -> (bool, Vec<String>, String) {
    let keys: Vec<String> = match keys {
        Some(k) => k.to_vec(),
        None => default_keys(setup, state),
    };
    if state.values().any(|s| s.len() > setup.max_sql_bytes) {
        return setup.reject(RejectionCode::SqlTooLarge, GREW_TOO_LARGE.into());
    }
    if let Some(key) = keys.iter().find(|k| !state.contains_key(*k)) {
        return setup.reject(
            RejectionCode::TableMissing,
            format!("{key} no longer exists"),
        );
    }
    if let Some(missing) = dangling(setup, state, &keys) {
        let who = if keys.len() == 1 {
            keys[0].clone()
        } else {
            "a protected table".into()
        };
        return setup.reject(
            RejectionCode::ReadsMissingTable,
            format!("{who} reads {missing}, which no longer exists"),
        );
    }
    let before = {
        let mut cached = setup.original_columns.borrow_mut();
        cached
            .get_or_insert_with(|| state_columns(setup, &setup.original))
            .clone()
    };
    let after = state_columns(setup, state);
    let unchanged_keys: BTreeSet<String> = shared(setup, state);
    for key in &keys {
        if unchanged_keys.contains(key) {
            continue;
        }
        if !setup.ambiguous.is_empty()
            && [&setup.original, state].iter().any(|tables| {
                setup.closure(tables, key).iter().any(|(model, sql)| {
                    setup.ambiguous.contains(model)
                        || !setup.all_reads(sql).is_disjoint(&setup.ambiguous)
                })
            })
        {
            let reason = format!("{key}: table names that differ only by case require an unverified name resolution assumption");
            admissions.push(Admission::refuse(AdmissionReason::new(
                AdmissionCode::ExternalPremise,
                &reason,
            )));
            return setup.reject(RejectionCode::AmbiguousNames, reason);
        }
        if after.get(key).is_none_or(Vec::is_empty) || after.get(key) != before.get(key) {
            if setup.checked.contains(key) && kept_in_order(after.get(key), before.get(key)) {
                continue;
            }
            return setup.reject(
                RejectionCode::OutputColumnsChanged,
                format!("{key}: output columns are not known to be the same"),
            );
        }
    }
    for (key, sql) in state {
        if setup.original.get(key) != Some(sql) {
            if let Some(name) = captured(setup, sql) {
                return setup.reject(
                    RejectionCode::NameCaptured,
                    format!("{key}: a WITH table named {name} would hide the table of that name"),
                );
            }
        }
    }
    let mut assumptions = Vec::new();
    let composition = compose::compose_with_unchanged(
        setup,
        state,
        &before,
        &after,
        &unchanged_keys,
        &keys,
        deadline,
    );
    finish_check_keys(
        setup,
        state,
        &keys,
        &before,
        &after,
        &unchanged_keys,
        &composition,
        &mut assumptions,
        admissions,
        deadline,
    )
}

/// A tie-dependent window of the checked tables that `state` evaluates in more places than the
/// original did: two evaluations may break ties differently from each other, which assuming that
/// each edit breaks them as before does not cover.
fn duplicated_tie_window(setup: &Setup, state: &BTreeMap<String, String>) -> Option<String> {
    if !setup.authority.ties_allowed() {
        return None;
    }
    let count = |tables: &BTreeMap<String, String>| {
        let mut models: BTreeMap<String, String> = BTreeMap::new();
        for root in setup.protected.iter().chain(&setup.checked) {
            models.extend(setup.closure(tables, root));
        }
        let mut sites: BTreeMap<(String, String), usize> = BTreeMap::new();
        for sql in models.values() {
            for site in setup.tie_sites(sql) {
                *sites.entry(site).or_default() += 1;
            }
        }
        sites
    };
    let before = count(&setup.original);
    count(state)
        .into_iter()
        .find(|(site, n)| before.get(site).is_some_and(|m| n > m))
        .map(|((_, detail), _)| detail)
}

#[allow(clippy::too_many_arguments)]
fn finish_check_keys(
    setup: &Setup,
    state: &BTreeMap<String, String>,
    keys: &[String],
    before: &BTreeMap<String, Vec<String>>,
    after: &BTreeMap<String, Vec<String>>,
    unchanged_keys: &BTreeSet<String>,
    composition: &compose::Composition,
    assumptions: &mut Vec<String>,
    admissions: &mut Vec<Admission>,
    deadline: Option<Instant>,
) -> (bool, Vec<String>, String) {
    if let Some(site) = duplicated_tie_window(setup, state) {
        return setup.reject(
            RejectionCode::Proof(AdmissionCode::Refused),
            format!(
                "{}: the edit evaluates a tie-dependent window in one more place than before, and the two could break ties differently: {site}",
                keys.first().map_or("", String::as_str)
            ),
        );
    }
    for key in keys {
        if unchanged_keys.contains(key) {
            continue;
        }
        let narrowed: Option<Vec<String>> =
            (after.get(key) != before.get(key)).then(|| after[key].clone());
        if narrowed.is_none() && composition.composes(key) {
            // equal by composition: every model on the way is proved locally or unchanged
            let mut entries = Vec::new();
            for (model, link) in composition.chain(setup, state, key) {
                if let Some((local, admission)) = link.reliance() {
                    for a in local {
                        crate::util::push_unique(assumptions, a);
                    }
                    admissions.push(admission);
                }
                entries.push(compose::chain_entry(setup, &model, link));
            }
            setup.provenance.borrow_mut().insert(
                key.clone(),
                Provenance {
                    method: "composed".into(),
                    chain: entries,
                },
            );
            continue;
        }
        let common = unchanged_keys.clone();
        let composed_stop = composition.stop();
        let mut outcome: Checked = (
            false,
            Vec::new(),
            format!("{key}: not proved"),
            not_proved("not proved"),
        );
        // a proof that was found but not admitted is the reason reported, unless another route
        // is admitted
        let mut refused: Option<Checked> = None;
        // otherwise the first failure is reported: later attempts expand further from the
        // table being checked, so their reasons are less about what was edited
        let mut local_failure: Option<Checked> = None;
        let mut stops: Vec<BTreeSet<String>> = vec![composed_stop];
        for stop in [common, BTreeSet::new()] {
            if !stops.contains(&stop) {
                stops.push(stop);
            }
        }
        let mut proved_with: Option<BTreeSet<String>> = None;
        for stop in stops {
            outcome = prove_expanded(
                setup,
                state,
                key,
                before,
                &stop,
                narrowed.as_deref(),
                deadline,
            );
            if outcome.0 {
                proved_with = Some(stop);
                break;
            }
            if refused.is_none() && outcome.2.contains(NOT_ADMITTED) {
                refused = Some(outcome.clone());
            }
            local_failure.get_or_insert_with(|| outcome.clone());
            if deadline.is_some_and(|d| Instant::now() >= d) {
                break;
            }
        }
        if !outcome.0 {
            let outcome = refused.or(local_failure).unwrap_or(outcome);
            let code = classify_proof(&outcome.3);
            admissions.push(outcome.3);
            return setup.reject(code, outcome.2);
        }
        // the models this proof read by name: when some were proved locally, so is it composed
        let used: Vec<(String, &compose::Link)> = composition
            .chain(setup, state, key)
            .into_iter()
            .filter(|(model, _)| {
                model != key && proved_with.as_ref().is_some_and(|s| s.contains(model))
            })
            .collect();
        let mut entries = Vec::new();
        for (model, link) in &used {
            if let Some((local, admission)) = link.reliance() {
                for a in local {
                    crate::util::push_unique(assumptions, a);
                }
                admissions.push(admission);
            }
            entries.push(compose::chain_entry(setup, model, link));
        }
        let method = if used.is_empty() {
            "direct"
        } else {
            entries.push(json!({
                "model": setup.user_name(key), "link": "local_proof",
                "reason": setup.label(&outcome.2),
            }));
            "composed"
        };
        setup.provenance.borrow_mut().insert(
            key.clone(),
            Provenance {
                method: method.into(),
                chain: entries,
            },
        );
        for a in outcome.1 {
            crate::util::push_unique(assumptions, a);
        }
        admissions.push(outcome.3);
    }
    (true, std::mem::take(assumptions), String::new())
}

fn check_single_ctx(
    setup: &Setup,
    state: &BTreeMap<String, String>,
    ctx: &CheckContext,
    composition: &compose::Composition,
    key: &str,
    deadline: Option<Instant>,
) -> Checked {
    let mut admissions: Vec<Admission> = Vec::new();
    setup.rejection.set(None);
    let (ok, assumptions, why) = (|| {
        if ctx.oversized {
            return setup.reject(RejectionCode::SqlTooLarge, GREW_TOO_LARGE.into());
        }
        if !state.contains_key(key) {
            return setup.reject(
                RejectionCode::TableMissing,
                format!("{key} no longer exists"),
            );
        }
        if let Some(missing) = dangling(setup, state, std::slice::from_ref(&key.to_string())) {
            return setup.reject(
                RejectionCode::ReadsMissingTable,
                format!("{key} reads {missing}, which no longer exists"),
            );
        }
        if !ctx.unchanged_keys.contains(key) {
            if !setup.ambiguous.is_empty()
                && [&setup.original, state].iter().any(|tables| {
                    setup.closure(tables, key).iter().any(|(model, sql)| {
                        setup.ambiguous.contains(model)
                            || !setup.all_reads(sql).is_disjoint(&setup.ambiguous)
                    })
                })
            {
                let reason = format!("{key}: table names that differ only by case require an unverified name resolution assumption");
                admissions.push(Admission::refuse(AdmissionReason::new(
                    AdmissionCode::ExternalPremise,
                    &reason,
                )));
                return setup.reject(RejectionCode::AmbiguousNames, reason);
            }
            if (ctx.after.get(key).is_none_or(Vec::is_empty)
                || ctx.after.get(key) != ctx.before.get(key))
                && !(setup.checked.contains(key)
                    && kept_in_order(ctx.after.get(key), ctx.before.get(key)))
            {
                return setup.reject(
                    RejectionCode::OutputColumnsChanged,
                    format!("{key}: output columns are not known to be the same"),
                );
            }
        }
        if let Some((cap_key, name)) = &ctx.captured_err {
            return setup.reject(
                RejectionCode::NameCaptured,
                format!("{cap_key}: a WITH table named {name} would hide the table of that name"),
            );
        }
        let mut assumptions = Vec::new();
        finish_check_keys(
            setup,
            state,
            std::slice::from_ref(&key.to_string()),
            &ctx.before,
            &ctx.after,
            &ctx.unchanged_keys,
            composition,
            &mut assumptions,
            &mut admissions,
            deadline,
        )
    })();
    let admission = if ok {
        all_of(
            admissions,
            Admission::permit(AdmissionReason::new(
                AdmissionCode::Unchanged,
                "no checked table changed",
            )),
        )
    } else {
        admissions.pop().unwrap_or_else(|| not_proved(&why))
    };
    (ok, assumptions, why, admission)
}

/// The marker [`refusal_of`] puts in a reason.
const NOT_ADMITTED: &str = "automatic use does not admit";

/// Every protected table (or `keys`) of `state` keeps its output names, is proved equal and the
/// proof is admitted under the minimizer's [`AdmissionPolicy`].
fn check(
    setup: &Setup,
    state: &BTreeMap<String, String>,
    keys: Option<&[String]>,
    deadline: Option<Instant>,
) -> Checked {
    let mut admissions: Vec<Admission> = Vec::new();
    setup.rejection.set(None);
    let (ok, assumptions, why) = check_proved(setup, state, keys, &mut admissions, deadline);
    let admission = if ok {
        all_of(
            admissions,
            Admission::permit(AdmissionReason::new(
                AdmissionCode::Unchanged,
                "no checked table changed",
            )),
        )
    } else {
        admissions.pop().unwrap_or_else(|| not_proved(&why))
    };
    (ok, assumptions, why, admission)
}

// ---------------------------------------------------------------------------------- moves

pub(super) struct FormRequest {
    signature: String,
    sql: String,
    known: kumosql_rewrite::sql_simplify::Columns,
}

fn form_signature(
    reads: &BTreeSet<String>,
    sql: &str,
    columns: &BTreeMap<String, Vec<String>>,
) -> String {
    let mut sig = String::with_capacity(sql.len() + reads.len() * 24 + 1);
    sig.push_str(sql);
    sig.push('\u{1f}');
    for (i, r) in reads.iter().enumerate() {
        if i > 0 {
            sig.push(';');
        }
        sig.push_str(r);
        sig.push(':');
        if let Some(cols) = columns.get(r) {
            for (j, c) in cols.iter().enumerate() {
                if j > 0 {
                    sig.push(',');
                }
                sig.push_str(c);
            }
        }
    }
    sig
}

fn make_form_request(
    setup: &Setup,
    sql: &str,
    columns: &BTreeMap<String, Vec<String>>,
) -> Option<FormRequest> {
    let reads = setup.all_reads(sql);
    let signature = form_signature(&reads, sql, columns);
    if setup.forms.borrow().contains_key(&signature) {
        return None;
    }
    let known: kumosql_rewrite::sql_simplify::Columns = reads
        .iter()
        .filter_map(|r| columns.get(r).map(|c| (r.clone(), c.clone())))
        .collect();
    Some(FormRequest {
        signature,
        sql: sql.to_string(),
        known,
    })
}

/// Deterministic parallel map over independent pure tasks with cooperative deadline checking.
/// Falls back to sequential execution when a thread-local prover work budget is active or the
/// batch is small. Results are returned in exact input order.
pub(super) fn par_map_deadline<T, R, F>(
    items: &[T],
    deadline: Option<Instant>,
    f: F,
) -> Option<Vec<R>>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync,
{
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    if items.is_empty() {
        return Some(Vec::new());
    }
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(items.len());
    if items.len() < 4 || workers <= 1 || kumosql_prover::work::remaining().is_some() {
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            if deadline_passed(deadline) {
                return None;
            }
            out.push(f(item));
        }
        return Some(out);
    }
    let next = AtomicUsize::new(0);
    let aborted = AtomicBool::new(false);
    let outer_remaining = kumosql_prover::deadline::remaining();
    let slots: Vec<std::sync::Mutex<Option<R>>> = (0..items.len())
        .map(|_| std::sync::Mutex::new(None))
        .collect();
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                let rem = match (
                    deadline.map(|d| d.saturating_duration_since(Instant::now())),
                    outer_remaining,
                ) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                let _dscope = kumosql_prover::deadline::scope(rem);
                loop {
                    if aborted.load(Ordering::Relaxed) || deadline_passed(deadline) {
                        aborted.store(true, Ordering::Relaxed);
                        break;
                    }
                    let idx = next.fetch_add(1, Ordering::Relaxed);
                    if idx >= items.len() {
                        break;
                    }
                    let val = f(&items[idx]);
                    *slots[idx].lock().expect("slot lock") = Some(val);
                }
            });
        }
    });
    if aborted.load(Ordering::Relaxed) || deadline_passed(deadline) {
        return None;
    }
    let mut out = Vec::with_capacity(items.len());
    for slot in slots {
        out.push(slot.into_inner().expect("slot lock")?);
    }
    Some(out)
}

fn par_prefetch_forms(
    setup: &Setup,
    reqs: Vec<FormRequest>,
    deadline: Option<Instant>,
) -> Option<()> {
    if reqs.is_empty() {
        return Some(());
    }
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let unique: Vec<FormRequest> = reqs
        .into_iter()
        .filter(|r| seen.insert(r.signature.clone()))
        .collect();
    if unique.is_empty() {
        return Some(());
    }
    let results = par_map_deadline(&unique, deadline, |r| {
        kumosql_rewrite::simpler_forms(&r.sql, Some(&r.known))
    })?;
    let mut cache = setup.forms.borrow_mut();
    for (req, forms) in unique.into_iter().zip(results) {
        cache.insert(req.signature, forms);
    }
    Some(())
}

fn simplified(setup: &Setup, sql: &str, columns: &BTreeMap<String, Vec<String>>) -> Vec<String> {
    let reads = setup.all_reads(sql);
    let signature = form_signature(&reads, sql, columns);
    if let Some(hit) = setup.forms.borrow().get(&signature) {
        return hit.clone();
    }
    let known: kumosql_rewrite::sql_simplify::Columns = reads
        .iter()
        .filter_map(|r| columns.get(r).map(|c| (r.clone(), c.clone())))
        .collect();
    let forms = kumosql_rewrite::simpler_forms(sql, Some(&known));
    setup.forms.borrow_mut().insert(signature, forms.clone());
    forms
}

fn best(setup: &Setup, sql: &str, columns: &BTreeMap<String, Vec<String>>) -> Vec<String> {
    let mut forms = vec![sql.to_string()];
    forms.extend(simplified(setup, sql, columns));
    let mut forms = crate::util::dedup_keep_order(forms);
    forms.sort_by(|a, b| {
        setup
            .score(a)
            .total_cmp(&setup.score(b))
            .then(a.len().cmp(&b.len()))
    });
    forms
}

fn readers(setup: &Setup, state: &BTreeMap<String, String>) -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> =
        state.keys().map(|k| (k.clone(), BTreeSet::new())).collect();
    for (key, sql) in state {
        for read in setup.reads(sql) {
            if read != *key {
                if let Some(slot) = out.get_mut(&read) {
                    slot.insert(key.clone());
                }
            }
        }
    }
    out
}

fn used_columns(setup: &Setup, sql: &str, table_key: &str) -> Option<BTreeSet<String>> {
    let query = setup.parse_query(sql)?;
    let mut aliases: BTreeSet<String> = BTreeSet::new();
    let table_base = table_key.to_lowercase();
    let maybe_shadowed = !table_key.contains('.')
        && count_ascii_ci(sql, "with") > 0
        && cte_names(&query).contains(&table_base);
    if maybe_shadowed {
        let mut q = (*query).clone();
        q.visit_tables_mut(&mut |factor, bound| {
            if bound {
                return;
            }
            if let TableFactor::Table { name, alias, .. } = factor {
                if setup.resolve(&name.dotted()).as_deref() == Some(table_key) {
                    aliases.insert(alias_of(alias.as_ref(), &name.dotted()).to_lowercase());
                }
            }
        });
    } else {
        struct Aliases<'a> {
            setup: &'a Setup,
            table_key: &'a str,
            aliases: &'a mut BTreeSet<String>,
        }
        impl Visitor for Aliases<'_> {
            fn visit_table_factor(&mut self, factor: &TableFactor) {
                if let TableFactor::Table { name, alias, .. } = factor {
                    let dotted = name.dotted();
                    if self.setup.resolve(&dotted).as_deref() == Some(self.table_key) {
                        self.aliases
                            .insert(alias_of(alias.as_ref(), &dotted).to_lowercase());
                    }
                }
            }
        }
        let mut visitor = Aliases {
            setup,
            table_key,
            aliases: &mut aliases,
        };
        walk_query(&query, &mut visitor);
    }
    let mut star = false;
    query.walk_selects(|s| {
        for item in &s.projection {
            match item {
                SelectItem::Wildcard(_) => star = true,
                SelectItem::QualifiedWildcard { qualifier, .. } => {
                    let first = kumosql_analysis::sqlutil::column_parts(qualifier)
                        .and_then(|p| p.first().cloned())
                        .unwrap_or_default()
                        .to_lowercase();
                    if aliases.contains(&first) {
                        star = true;
                    }
                }
                SelectItem::Expr { .. } => {}
            }
        }
    });
    if star {
        return None;
    }
    let mut names = BTreeSet::new();
    query.walk_exprs(|e| match e {
        Expr::Identifier(i) => {
            names.insert(i.value.to_lowercase());
        }
        Expr::CompoundIdentifier(parts) => {
            for p in parts {
                names.insert(p.value.to_lowercase());
            }
        }
        _ => {}
    });
    Some(names)
}

fn prune(sql: &str, keep: &BTreeSet<String>) -> Option<String> {
    let mut query = single_query(sql)?;
    let SetExpr::Select(select) = &mut query.body else {
        return None;
    };
    if select.distinct || select.projection.iter().any(SelectItem::is_star) {
        return None;
    }
    let total = select.projection.len();
    let kept: Vec<SelectItem> = select
        .projection
        .iter()
        .filter(|i| {
            i.output_name()
                .is_some_and(|n| keep.contains(&n.to_lowercase()))
        })
        .cloned()
        .collect();
    if kept.is_empty() || kept.len() == total {
        return None;
    }
    select.projection = kept;
    Some(print(&query))
}

/// A compact edit relative to a fixed `state` map.
///
/// Materializing a full `BTreeMap<String, String>` for every candidate clones every SQL string
/// in the pipeline; storing only removed and changed/added keys keeps candidate generation and
/// deduplication O(changed).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct MoveDelta {
    /// Keys removed from `state` (sorted, deduped, disjoint from `changed`).
    pub(super) removed: Vec<String>,
    /// Keys inserted or replaced relative to `state`.
    pub(super) changed: BTreeMap<String, String>,
}

impl MoveDelta {
    pub(super) fn remove(key: String) -> Self {
        MoveDelta {
            removed: vec![key],
            changed: BTreeMap::new(),
        }
    }

    pub(super) fn replace(key: String, sql: String) -> Self {
        let mut changed = BTreeMap::new();
        changed.insert(key, sql);
        MoveDelta {
            removed: Vec::new(),
            changed,
        }
    }

    pub(super) fn remove_and_change(key: String, changed: BTreeMap<String, String>) -> Self {
        MoveDelta {
            removed: vec![key],
            changed,
        }
    }

    pub(super) fn canonical(mut self, state: &BTreeMap<String, String>) -> Self {
        self.removed
            .retain(|k| state.contains_key(k) && !self.changed.contains_key(k));
        self.removed.sort();
        self.removed.dedup();
        self.changed.retain(|k, v| state.get(k) != Some(v));
        self
    }

    pub(super) fn apply(&self, state: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        let mut next = state.clone();
        for key in &self.removed {
            next.remove(key);
        }
        for (key, sql) in &self.changed {
            next.insert(key.clone(), sql.clone());
        }
        next
    }
}

/// Precomputed per-round read graph, volatility flags, and transitive ancestor bitsets.
pub(super) struct RoundIndex {
    pub(super) keys: Vec<String>,
    pub(super) index: HashMap<String, usize>,
    pub(super) reads: Vec<BTreeSet<String>>,
    pub(super) all_reads: Vec<BTreeSet<String>>,
    pub(super) volatile: Vec<bool>,
    pub(super) has_oversized: bool,
    ancestors: Vec<Vec<u64>>,
    words: usize,
}

impl RoundIndex {
    fn build(setup: &Setup, state: &BTreeMap<String, String>) -> Self {
        let n = state.len();
        let mut keys = Vec::with_capacity(n);
        let mut index = HashMap::with_capacity(n);
        let mut reads = Vec::with_capacity(n);
        let mut all_reads = Vec::with_capacity(n);
        let mut volatile = Vec::with_capacity(n);
        let mut has_oversized = false;
        for (i, (key, sql)) in state.iter().enumerate() {
            if sql.len() > setup.max_sql_bytes {
                has_oversized = true;
            }
            let (m, a) = setup.reads_both(sql);
            keys.push(key.clone());
            index.insert(key.clone(), i);
            reads.push(m);
            all_reads.push(a);
            volatile.push(setup.volatile(sql));
        }
        let words = n.div_ceil(64);
        let mut ancestors = vec![vec![0u64; words]; n];
        let mut direct: Vec<Vec<usize>> = Vec::with_capacity(n);
        let mut indeg = vec![0usize; n];
        let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (i, model_reads) in reads.iter().enumerate() {
            if words > 0 {
                ancestors[i][i / 64] |= 1u64 << (i % 64);
            }
            let mut deps = Vec::new();
            for r in model_reads {
                if let Some(&ri) = index.get(r) {
                    if ri != i {
                        deps.push(ri);
                        indeg[i] += 1;
                        dependents[ri].push(i);
                    }
                }
            }
            direct.push(deps);
        }
        let mut queue: std::collections::VecDeque<usize> = indeg
            .iter()
            .enumerate()
            .filter(|(_, &d)| d == 0)
            .map(|(i, _)| i)
            .collect();
        let mut visited = 0usize;
        while let Some(u) = queue.pop_front() {
            visited += 1;
            for &v in &dependents[u] {
                for w in 0..words {
                    let bits = ancestors[u][w];
                    ancestors[v][w] |= bits;
                }
                indeg[v] -= 1;
                if indeg[v] == 0 {
                    queue.push_back(v);
                }
            }
        }
        if visited < n {
            // Cycle-safe fixed-point fallback (prepare rejects cycles, moves preserve acyclicity).
            loop {
                let mut changed = false;
                for (i, deps) in direct.iter().enumerate() {
                    for &d in deps {
                        for w in 0..words {
                            let before = ancestors[i][w];
                            let after = before | ancestors[d][w];
                            if after != before {
                                ancestors[i][w] = after;
                                changed = true;
                            }
                        }
                    }
                }
                if !changed {
                    break;
                }
            }
        }
        RoundIndex {
            keys,
            index,
            reads,
            all_reads,
            volatile,
            has_oversized,
            ancestors,
            words,
        }
    }

    pub(super) fn depends_on_idx(&self, model: usize, target: usize) -> bool {
        self.words > 0 && (self.ancestors[model][target / 64] & (1u64 << (target % 64))) != 0
    }

    pub(super) fn depends_on(&self, model: &str, target: &str) -> bool {
        if model == target {
            return true;
        }
        match (self.index.get(model), self.index.get(target)) {
            (Some(&mi), Some(&ti)) => self.depends_on_idx(mi, ti),
            _ => false,
        }
    }

    pub(super) fn readers(&self) -> BTreeMap<String, BTreeSet<String>> {
        let mut out: BTreeMap<String, BTreeSet<String>> = self
            .keys
            .iter()
            .map(|k| (k.clone(), BTreeSet::new()))
            .collect();
        for (i, key) in self.keys.iter().enumerate() {
            for read in &self.reads[i] {
                if read != key {
                    if let Some(slot) = out.get_mut(read) {
                        slot.insert(key.clone());
                    }
                }
            }
        }
        out
    }

    fn subsume_eligible_index(
        &self,
        setup: &Setup,
        columns: &BTreeMap<String, Vec<String>>,
    ) -> HashMap<String, Vec<usize>> {
        let mut read_to_tables: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, key) in self.keys.iter().enumerate() {
            if setup.fixed.contains(key)
                || self.volatile[i]
                || columns.get(key).is_none_or(Vec::is_empty)
            {
                continue;
            }
            for r in &self.all_reads[i] {
                read_to_tables.entry(r.clone()).or_default().push(i);
            }
        }
        read_to_tables
    }
}

fn count_ascii_ci(haystack: &str, needle: &str) -> usize {
    if needle.is_empty() || needle.len() > haystack.len() {
        return 0;
    }
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    let mut count = 0usize;
    let mut i = 0usize;
    while i + n.len() <= h.len() {
        if h[i..i + n.len()].eq_ignore_ascii_case(n) {
            count += 1;
            i += n.len();
        } else {
            i += 1;
        }
    }
    count
}

fn may_read_twice(sql: &str, target_key: &str) -> bool {
    let base = target_key.rsplit('.').next().unwrap_or(target_key);
    if !base.is_ascii() || base.is_empty() {
        return true;
    }
    count_ascii_ci(sql, base) >= 2
}

fn deadline_passed(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|d| Instant::now() >= d)
}

fn prewarm_reads_and_scores(setup: &Setup, state: &BTreeMap<String, String>) {
    let missing_reads: Vec<&str> = {
        let cache = setup.reads_cache.borrow();
        let mut seen = BTreeSet::new();
        state
            .values()
            .filter(|s| !cache.contains_key(s.as_str()) && seen.insert(s.as_str()))
            .map(String::as_str)
            .collect()
    };
    if missing_reads.len() >= 16 {
        let known = setup.known.borrow().clone();
        let known_folded = setup.known_folded.borrow().clone();
        let tables = setup.tables.borrow().clone();
        let computed = kumosql_core::parallel::par_map_ordered(&missing_reads, 16, |sql| {
            let mut all = BTreeSet::new();
            if let Some(q) = single_query(sql) {
                for name in crate::sqltools::physical_reads(&q) {
                    let resolved = if known.contains(&name) {
                        Some(name)
                    } else {
                        let folded = kumosql_core::names::fold(&name);
                        known_folded.get(&folded).cloned().flatten()
                    };
                    if let Some(key) = resolved {
                        all.insert(key);
                    }
                }
            }
            let models: BTreeSet<String> = all
                .iter()
                .filter(|k| tables.contains(*k))
                .cloned()
                .collect();
            (models, all)
        });
        let mut cache = setup.reads_cache.borrow_mut();
        for (sql, pair) in missing_reads.into_iter().zip(computed) {
            cache.insert(sql.to_string(), pair);
        }
    }
    let missing_scores: Vec<&str> = {
        let cache = setup.scores.borrow();
        let mut seen = BTreeSet::new();
        state
            .values()
            .filter(|s| !cache.contains_key(s.as_str()) && seen.insert(s.as_str()))
            .map(String::as_str)
            .collect()
    };
    if missing_scores.len() >= 16 {
        let computed = kumosql_core::parallel::par_map_ordered(&missing_scores, 16, |sql| {
            match kumosql_sql::complexity(sql) {
                Ok(c) => (c.score, false),
                Err(_) => (crate::util::round_to(sql.len() as f64 / 40.0, 1), true),
            }
        });
        let mut cache = setup.scores.borrow_mut();
        let mut unscored = setup.unscored.borrow_mut();
        for (sql, (score, was_unscored)) in missing_scores.into_iter().zip(computed) {
            if cache.insert(sql.to_string(), score).is_none() && was_unscored {
                *unscored += 1;
            }
        }
    }
}

fn moves(
    setup: &Setup,
    state: &BTreeMap<String, String>,
    columns: &BTreeMap<String, Vec<String>>,
    round: &RoundIndex,
    deadline: Option<Instant>,
) -> Option<Vec<(String, MoveDelta)>> {
    prewarm_reads_and_scores(setup, state);
    let resolve = |n: &str| setup.resolve(n);
    let readers = round.readers();
    let protected: BTreeSet<&String> = setup.protected.iter().chain(setup.pinned.iter()).collect();
    let editable: Vec<&String> = round
        .keys
        .iter()
        .filter(|k| !protected.contains(k))
        .collect();
    let mut out = Vec::new();
    struct FoldPlan {
        key: String,
        users_text: String,
        raw: BTreeMap<String, String>,
        shared: Option<BTreeMap<String, String>>,
    }
    let mut fold_plans: Vec<FoldPlan> = Vec::new();
    let mut form_reqs: Vec<FormRequest> = Vec::new();
    for key in &editable {
        if deadline_passed(deadline) {
            return None;
        }
        let users = &readers[*key];
        if users.is_empty() {
            out.push((format!("drop {key}"), MoveDelta::remove((*key).clone())));
            continue;
        }
        if setup.fixed.contains(*key) || users.iter().any(|u| setup.fixed.contains(u)) {
            continue;
        }
        // a copy of the body at every read (the fold as it always was), and the same fold with
        // one shared WITH table where a reader reads the table more than once
        let mut raw: BTreeMap<String, String> = BTreeMap::new();
        let mut ok = true;
        for u in users {
            if deadline_passed(deadline) {
                return None;
            }
            match crate::sqltools::inline_into(&state[u], key, &state[*key], &resolve) {
                Ok(s) => {
                    raw.insert(u.clone(), s);
                }
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            continue;
        }
        let shared: Option<BTreeMap<String, String>> =
            if users.iter().any(|u| may_read_twice(&state[u], key)) {
                let mut m = BTreeMap::new();
                let mut shared_ok = true;
                for u in users {
                    if deadline_passed(deadline) {
                        return None;
                    }
                    if !may_read_twice(&state[u], key) {
                        m.insert(u.clone(), raw[u].clone());
                        continue;
                    }
                    match crate::sqltools::inline_shared(&state[u], key, &state[*key], &resolve) {
                        Ok(s) => {
                            m.insert(u.clone(), s);
                        }
                        Err(_) => {
                            shared_ok = false;
                            break;
                        }
                    }
                }
                shared_ok.then_some(m).filter(|with| *with != raw)
            } else {
                None
            };
        for sql in raw.values() {
            if let Some(req) = make_form_request(setup, sql, columns) {
                form_reqs.push(req);
            }
        }
        if let Some(with) = &shared {
            for (u, sql) in with {
                if raw.get(u) != Some(sql) {
                    if let Some(req) = make_form_request(setup, sql, columns) {
                        form_reqs.push(req);
                    }
                }
            }
        }
        let users_text = users.iter().cloned().collect::<Vec<_>>().join(", ");
        fold_plans.push(FoldPlan {
            key: (*key).clone(),
            users_text,
            raw,
            shared,
        });
    }
    // Collect prune and simplify requests up front so fold, prune, and simplify share one
    // parallel prefetch wave (fewer thread-pool spawns and better load balance).
    let mut prune_plans: Vec<(String, String)> = Vec::new();
    for key in &editable {
        if deadline_passed(deadline) {
            return None;
        }
        let users = &readers[*key];
        if users.is_empty() || setup.fixed.contains(*key) {
            continue;
        }
        let mut used: BTreeSet<String> = BTreeSet::new();
        let mut known = true;
        for user in users {
            match used_columns(setup, &state[user], key) {
                Some(found) => used.extend(found),
                None => {
                    known = false;
                    break;
                }
            }
        }
        if !known || used.is_empty() {
            continue;
        }
        used.extend(setup.keep_columns.get(*key).cloned().unwrap_or_default());
        if let Some(pruned) = prune(&state[*key], &used) {
            if let Some(req) = make_form_request(setup, &pruned, columns) {
                form_reqs.push(req);
            }
            prune_plans.push(((*key).clone(), pruned));
        }
    }
    for (key, sql) in state {
        if setup.fixed.contains(key) {
            continue;
        }
        if let Some(req) = make_form_request(setup, sql, columns) {
            form_reqs.push(req);
        }
    }
    par_prefetch_forms(setup, form_reqs, deadline)?;
    for plan in fold_plans {
        let FoldPlan {
            key,
            users_text,
            raw,
            shared,
        } = plan;
        let mut simple: BTreeMap<String, String> = BTreeMap::new();
        for (u, sql) in &raw {
            simple.insert(u.clone(), best(setup, sql, columns).remove(0));
        }
        let differs = raw != simple;
        let simple_clone = shared.is_some().then(|| simple.clone());
        out.push((
            format!("fold {key} into {users_text}"),
            MoveDelta::remove_and_change(key.clone(), simple),
        ));
        if differs {
            out.push((
                format!("fold {key} into {users_text} (unsimplified)"),
                MoveDelta::remove_and_change(key.clone(), raw.clone()),
            ));
        }
        if let Some(with) = shared {
            let simple_prev = simple_clone.expect("simple_clone");
            let mut sharing: BTreeMap<String, String> = BTreeMap::new();
            for (u, sql) in &with {
                if raw.get(u) == Some(sql) {
                    sharing.insert(u.clone(), simple_prev[u].clone());
                } else {
                    sharing.insert(u.clone(), best(setup, sql, columns).remove(0));
                }
            }
            out.push((
                format!("fold {key} into {users_text}{SHARED_WITH}"),
                MoveDelta::remove_and_change(key, sharing),
            ));
        }
    }
    // merge a table into another that returns the same columns from the same tables
    let mut groups: BTreeMap<(Vec<String>, BTreeSet<String>), Vec<String>> = BTreeMap::new();
    for (i, key) in round.keys.iter().enumerate() {
        if let Some(names) = columns.get(key).filter(|n| !n.is_empty()) {
            if !setup.fixed.contains(key) {
                groups
                    .entry((names.clone(), round.reads[i].clone()))
                    .or_default()
                    .push(key.clone());
            }
        }
    }
    for members in groups.values() {
        if deadline_passed(deadline) {
            return None;
        }
        for key in members {
            if protected.contains(key) {
                continue;
            }
            let mut others = members.clone();
            others.sort_by_key(|k| (!protected.contains(k), state[k] != state[key], k.clone()));
            for other in others {
                if other == *key || round.depends_on(&other, key) {
                    continue;
                }
                let users = &readers[key];
                if users.iter().any(|u| setup.fixed.contains(u)) {
                    break;
                }
                let changed: Result<BTreeMap<String, String>, _> = users
                    .iter()
                    .map(|u| {
                        crate::sqltools::redirect(&state[u], key, &other, &resolve)
                            .map(|s| (u.clone(), s))
                    })
                    .collect();
                let Ok(changed) = changed else {
                    break;
                };
                out.push((
                    format!("merge {key} into {other}"),
                    MoveDelta::remove_and_change(key.clone(), changed),
                ));
                break;
            }
        }
    }
    // merge a table onto a superset table that answers it through a proved thin query
    out.extend(subsume::subsume_moves(
        setup, state, columns, &readers, round, deadline,
    )?);
    // columns no reader uses (forms were prefetched above)
    for (key, pruned) in prune_plans {
        out.push((
            format!("prune unused columns of {key}"),
            MoveDelta::replace(key, best(setup, &pruned, columns).remove(0)),
        ));
    }
    // simpler SQL for one table (forms were prefetched above)
    for (key, sql) in state {
        if deadline_passed(deadline) {
            return None;
        }
        if setup.fixed.contains(key) {
            continue;
        }
        for form in simplified(setup, sql, columns).into_iter().take(2) {
            out.push((
                format!("simplify {key}"),
                MoveDelta::replace(key.clone(), form),
            ));
        }
    }
    if setup.factor {
        let mut cached_words: Option<BTreeSet<String>> = None;
        let (factored, cached_occurrences) =
            factor_moves(setup, state, columns, round, deadline, &mut cached_words)?;
        out.extend(factored);
        out.extend(subsume::near_factor_moves(
            setup,
            state,
            columns,
            round,
            deadline,
            Some(&cached_occurrences),
            &mut cached_words,
        )?);
    }
    Some(out)
}

// ---------------------------------------------------------------------------------- shared tables

fn generic_alias() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:[a-z]{1,3}\d*|t\w{0,2}|sub\w*|sq\w*|dt\w*|tmp\w*|temp\w*|base\d*|inner\w*|q\d*|x\d*)$").expect("regex")
    })
}

#[derive(Debug, Clone)]
struct Occurrence {
    key: String,
    /// `derived`, `cte` or `table`.
    kind: &'static str,
    name: String,
    sql: String,
}

/// `(sql, fingerprint)` when `body` can be its own table: it reads only tables and sources, has
/// unique named outputs and gives the same rows wherever it runs.
fn standalone(
    setup: &Setup,
    body: &Query,
    outer_ctes: &BTreeSet<String>,
) -> Option<(String, String)> {
    if setup.volatile_query(body) || crate::sqltools::has_recursive_with(body) {
        return None;
    }
    let own = cte_names(body);
    for read in body.referenced_tables() {
        if read.project.is_none() && read.dataset.is_none() {
            let name = read.name.to_lowercase();
            if own.contains(&name) {
                continue;
            }
            if outer_ctes.contains(&name) {
                return None;
            }
        }
        setup.resolve(&read.dotted())?;
    }
    let names: Vec<String> = body
        .output_names()?
        .iter()
        .map(|n| n.to_lowercase())
        .collect();
    if names.is_empty() || names.iter().collect::<BTreeSet<_>>().len() != names.len() {
        return None;
    }
    let sql = print(body);
    let fingerprint = format!(
        "{}|{}",
        crate::util::short_digest(&sql, 16),
        names.join(",")
    );
    Some((sql, fingerprint))
}

fn top_select_mut(query: &mut Query) -> Option<&mut Select> {
    match &mut query.body {
        SetExpr::Select(s) => Some(s),
        _ => None,
    }
}

fn occurrences(setup: &Setup, key: &str, sql: &str) -> Vec<(String, Occurrence)> {
    let Some(query) = setup.parse_query(sql) else {
        return Vec::new();
    };
    let ctes = cte_names(&query);
    let mut found = Vec::new();
    if let Some((text, fp)) = standalone(setup, &query, &BTreeSet::new()) {
        found.push((
            fp,
            Occurrence {
                key: key.into(),
                kind: "table",
                name: String::new(),
                sql: text,
            },
        ));
    }
    if let SetExpr::Select(select) = &query.body {
        for twj in &select.from {
            let factors =
                std::iter::once(&twj.relation).chain(twj.joins.iter().map(|j| &j.relation));
            for factor in factors {
                if let TableFactor::Derived {
                    subquery,
                    alias: Some(alias),
                    sample: None,
                } = factor
                {
                    if let Some((text, fp)) = standalone(setup, subquery, &ctes) {
                        found.push((
                            fp,
                            Occurrence {
                                key: key.into(),
                                kind: "derived",
                                name: alias.value.to_lowercase(),
                                sql: text,
                            },
                        ));
                    }
                }
            }
        }
    }
    if let Some(with) = query.with.as_ref().filter(|w| !w.recursive) {
        for cte in &with.ctes {
            if let Some((text, fp)) = standalone(setup, &cte.query, &ctes) {
                found.push((
                    fp,
                    Occurrence {
                        key: key.into(),
                        kind: "cte",
                        name: cte.name.value.to_lowercase(),
                        sql: text,
                    },
                ));
            }
        }
    }
    found
}

fn replace_occurrences(
    setup: &Setup,
    sql: &str,
    fingerprint: &str,
    target: &str,
) -> Option<String> {
    let mut query = (*setup.parse_query(sql)?).clone();
    let ctes = cte_names(&query);
    let mut changed = false;
    if let Some(select) = top_select_mut(&mut query) {
        for twj in &mut select.from {
            let factors = std::iter::once(&mut twj.relation)
                .chain(twj.joins.iter_mut().map(|j| &mut j.relation));
            for factor in factors {
                let replace = match factor {
                    TableFactor::Derived {
                        subquery,
                        alias: Some(alias),
                        sample: None,
                    } => standalone(setup, subquery, &ctes)
                        .filter(|(_, fp)| fp == fingerprint)
                        .map(|_| alias.value.clone()),
                    _ => None,
                };
                if let Some(alias) = replace {
                    *factor = crate::sqltools::table_for(target, &alias);
                    changed = true;
                }
            }
        }
    }
    let mut removed: Vec<String> = Vec::new();
    if let Some(with) = query.with.as_mut().filter(|w| !w.recursive) {
        let before = with.ctes.len();
        let mut keep = Vec::new();
        for cte in with.ctes.drain(..) {
            let hit = standalone(setup, &cte.query, &ctes).is_some_and(|(_, fp)| fp == fingerprint);
            if hit {
                removed.push(cte.name.value.to_lowercase());
            } else {
                keep.push(cte);
            }
        }
        with.ctes = keep;
        if with.ctes.len() != before {
            changed = true;
        }
    }
    if query.with.as_ref().is_some_and(|w| w.ctes.is_empty()) {
        query.with = None;
    }
    if !removed.is_empty() {
        // a WITH table defined again inside would make the references ambiguous: refuse
        let mut nested = query.clone();
        nested.with = None;
        if !cte_names(&nested).is_disjoint(&removed.iter().cloned().collect()) {
            return None;
        }
        let mut target_reads = 0;
        query.visit_tables_mut(&mut |factor, _bound| {
            if let TableFactor::Table { name, alias, .. } = factor {
                let dotted = name.dotted();
                if !dotted.contains('.') && removed.contains(&dotted.to_lowercase()) {
                    let alias = alias_of(alias.as_ref(), &dotted);
                    *factor = crate::sqltools::table_for(target, &alias);
                    target_reads += 1;
                }
            }
        });
        let _ = target_reads;
    }
    changed.then(|| print(&query))
}

fn fresh_name(
    setup: &Setup,
    hints: &[String],
    reader: &str,
    state: &BTreeMap<String, String>,
    cached_words: &mut Option<BTreeSet<String>>,
) -> String {
    static WORD: OnceLock<Regex> = OnceLock::new();
    static CLEANER: OnceLock<Regex> = OnceLock::new();
    let word = WORD.get_or_init(|| Regex::new(r"[A-Za-z_][A-Za-z0-9_]*").expect("regex"));
    let cleaner = CLEANER.get_or_init(|| Regex::new(r"[^a-z0-9_]").expect("regex"));
    let back = setup.back.borrow();
    let tables: BTreeSet<String> = back
        .values()
        .filter_map(|p| p.last().map(|s| s.to_lowercase()))
        .collect();
    let words = cached_words.get_or_insert_with(|| {
        state
            .values()
            .flat_map(|s| {
                word.find_iter(s)
                    .map(|m| m.as_str().to_lowercase())
                    .collect::<Vec<_>>()
            })
            .collect()
    });
    let mut base = String::new();
    for hint in hints {
        let hint = cleaner
            .replace_all(&hint.to_lowercase(), "_")
            .trim_matches('_')
            .to_string();
        if !hint.is_empty() && !generic_alias().is_match(&hint) && !tables.contains(&hint) {
            base = hint;
            break;
        }
    }
    if base.is_empty() {
        base = format!("{reader}_shared");
    }
    let mut taken = tables.clone();
    taken.extend(words.iter().filter(|w| *w != &base).cloned());
    let mut name = base.clone();
    let mut n = 1;
    while taken.contains(&name) {
        n += 1;
        name = if n == 2 {
            format!("{base}_shared")
        } else {
            format!("{base}_{}", n - 1)
        };
    }
    name
}

fn new_table(
    setup: &Setup,
    fingerprint: &str,
    occurrences: &[Occurrence],
    state: &BTreeMap<String, String>,
    cached_words: &mut Option<BTreeSet<String>>,
) -> String {
    if let Some(key) = setup.new_tables.borrow().get(fingerprint) {
        return key.clone();
    }
    let first = &occurrences[0];
    let reader_parts: Vec<String> = setup
        .back
        .borrow()
        .get(&first.key)
        .cloned()
        .unwrap_or_else(|| first.key.split('.').map(str::to_string).collect());
    let mut hints: Vec<String> = occurrences
        .iter()
        .filter(|o| o.kind == "cte")
        .map(|o| o.name.clone())
        .collect();
    hints.extend(
        occurrences
            .iter()
            .filter(|o| o.kind == "derived")
            .map(|o| o.name.clone()),
    );
    let name = fresh_name(
        setup,
        &hints,
        reader_parts.last().map(String::as_str).unwrap_or("table"),
        state,
        cached_words,
    );
    let mut parts = reader_parts[..reader_parts.len() - 1].to_vec();
    parts.push(name);
    let internal = internal_name(&parts, &setup.catalogs);
    let key = key_of(&internal);
    setup.back.borrow_mut().insert(key.clone(), parts);
    setup.add_known(key.clone());
    setup.tables.borrow_mut().insert(key.clone());
    setup.reads_cache.borrow_mut().clear();
    setup
        .new_tables
        .borrow_mut()
        .insert(fingerprint.to_string(), key.clone());
    key
}

#[allow(clippy::type_complexity)]
fn factor_moves(
    setup: &Setup,
    state: &BTreeMap<String, String>,
    columns: &BTreeMap<String, Vec<String>>,
    round: &RoundIndex,
    deadline: Option<Instant>,
    cached_words: &mut Option<BTreeSet<String>>,
) -> Option<(
    Vec<(String, MoveDelta)>,
    BTreeMap<String, Vec<(String, Occurrence)>>,
)> {
    let mut groups: BTreeMap<String, Vec<Occurrence>> = BTreeMap::new();
    let mut cached_occurrences: BTreeMap<String, Vec<(String, Occurrence)>> = BTreeMap::new();
    for (key, sql) in state {
        if deadline_passed(deadline) {
            return None;
        }
        if setup.fixed.contains(key) {
            continue;
        }
        let occs = occurrences(setup, key, sql);
        for (fp, occurrence) in &occs {
            groups
                .entry(fp.clone())
                .or_default()
                .push(occurrence.clone());
        }
        cached_occurrences.insert(key.clone(), occs);
    }
    let protected: BTreeSet<&String> = setup.protected.iter().chain(setup.pinned.iter()).collect();
    struct FactorPlan {
        label: String,
        raw_delta: MoveDelta,
        raw_changed: BTreeMap<String, String>,
        changed: BTreeMap<String, String>,
        after: BTreeMap<String, Vec<String>>,
    }
    let mut plans: Vec<FactorPlan> = Vec::new();
    let mut form_reqs: Vec<FormRequest> = Vec::new();
    for (fingerprint, members) in groups {
        if deadline_passed(deadline) {
            return None;
        }
        let inner: Vec<Occurrence> = members
            .iter()
            .filter(|m| m.kind != "table")
            .cloned()
            .collect();
        let mut tables: Vec<String> = members
            .iter()
            .filter(|m| m.kind == "table")
            .map(|m| m.key.clone())
            .collect();
        tables.sort_by_key(|k| (!protected.contains(k), k.clone()));
        if inner.is_empty() || (tables.is_empty() && inner.len() < 2) {
            continue;
        }
        let (target, label) = match tables.first() {
            Some(t) => (t.clone(), format!("reuse {t} in")),
            None => {
                let t = new_table(setup, &fingerprint, &inner, state, cached_words);
                let label = format!("factor {t} out of");
                (t, label)
            }
        };
        let readers: Vec<String> = inner
            .iter()
            .map(|m| m.key.clone())
            .filter(|k| *k != target)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if readers.is_empty() || readers.iter().any(|r| round.depends_on(&target, r)) {
            continue;
        }
        let changed: Option<BTreeMap<String, String>> = readers
            .iter()
            .map(|r| {
                replace_occurrences(setup, &state[r], &fingerprint, &target).map(|s| (r.clone(), s))
            })
            .collect();
        let Some(changed) = changed else {
            continue;
        };
        let mut raw_changed = changed.clone();
        if tables.is_empty() {
            raw_changed.insert(target.clone(), inner[0].sql.clone());
        }
        let raw_delta = MoveDelta {
            removed: Vec::new(),
            changed: raw_changed.clone(),
        };
        let after = columns_after_delta(setup, columns, &raw_delta);
        for sql in changed.values() {
            if let Some(req) = make_form_request(setup, sql, &after) {
                form_reqs.push(req);
            }
        }
        plans.push(FactorPlan {
            label: format!("{label} {}", readers.join(", ")),
            raw_delta,
            raw_changed,
            changed,
            after,
        });
    }
    par_prefetch_forms(setup, form_reqs, deadline)?;
    let mut out = Vec::new();
    for plan in plans {
        let mut simple_changed = plan.raw_changed.clone();
        for (r, sql) in &plan.changed {
            simple_changed.insert(r.clone(), best(setup, sql, &plan.after).remove(0));
        }
        let differs = simple_changed != plan.raw_changed;
        out.push((plan.label.clone(), plan.raw_delta));
        if differs {
            out.push((
                format!("{} (simplified)", plan.label),
                MoveDelta {
                    removed: Vec::new(),
                    changed: simple_changed,
                },
            ));
        }
    }
    Some((out, cached_occurrences))
}

/// The state after each move of `path`, found by taking the same moves again (no proofs: the
/// search already proved them). `None` when a move does not come up, which must not happen.
const FOLD_ALL: &str = "fold every unprotected table into its readers";

/// Ends the label of a fold that gives a reader reading the folded table more than once a shared
/// WITH table. The same fold with a copy of the body at every read has the label without it.
const SHARED_WITH: &str = " (shared WITH)";

fn replay(
    setup: &Setup,
    start: &BTreeMap<String, String>,
    path: &[String],
) -> Option<Vec<BTreeMap<String, String>>> {
    let mut states: Vec<BTreeMap<String, String>> = Vec::new();
    let mut state = start.clone();
    for (index, label) in path.iter().enumerate() {
        let round = RoundIndex::build(setup, &state);
        let columns = state_columns_indexed(setup, &state, &round);
        let next = moves(setup, &state, &columns, &round, None)?
            .into_iter()
            .find(|(l, _)| l == label)
            .map(|(_, delta)| delta.apply(&state))
            .or_else(|| {
                [true, false]
                    .into_iter()
                    .filter_map(|shared| fold_all(setup, &state, shared))
                    .find(|(l, _)| index == 0 && l == label)
                    .map(|(_, folded)| folded)
            })?;
        states.push(next.clone());
        state = next;
    }
    Some(states)
}

/// Every unprotected table folded into its readers. With `shared`, a reader that reads a folded
/// table more than once gets one WITH table for it; without, a copy of its body at every read.
fn fold_all(
    setup: &Setup,
    state: &BTreeMap<String, String>,
    shared: bool,
) -> Option<(String, BTreeMap<String, String>)> {
    let protected: BTreeSet<&String> = setup.protected.iter().chain(setup.pinned.iter()).collect();
    let mut current = state.clone();
    let resolve = |n: &str| setup.resolve(n);
    // sources first: a table before its readers
    let mut order: Vec<String> = Vec::new();
    let mut placed: BTreeSet<String> = BTreeSet::new();
    while order.len() < current.len() {
        let before = order.len();
        for (key, sql) in &current {
            if placed.contains(key) {
                continue;
            }
            if setup
                .reads(sql)
                .iter()
                .all(|r| placed.contains(r) || !current.contains_key(r) || r == key)
            {
                order.push(key.clone());
                placed.insert(key.clone());
            }
        }
        if order.len() == before {
            return None;
        }
    }
    for key in order {
        if protected.contains(&key) || setup.fixed.contains(&key) {
            continue;
        }
        let users = readers(setup, &current)[&key].clone();
        if users.iter().any(|u| setup.fixed.contains(u)) {
            continue;
        }
        for user in &users {
            let sql = if shared {
                crate::sqltools::inline_shared(&current[user], &key, &current[&key], &resolve)
            } else {
                crate::sqltools::inline_into(&current[user], &key, &current[&key], &resolve)
            }
            .ok()?;
            current.insert(user.clone(), sql);
        }
        current.remove(&key);
    }
    let columns = state_columns(setup, &current);
    let keys: Vec<String> = current.keys().cloned().collect();
    for key in keys {
        if !setup.fixed.contains(&key) {
            let form = best(setup, &current[&key], &columns).remove(0);
            current.insert(key, form);
        }
    }
    (current != *state).then(|| {
        (
            if shared {
                format!("{FOLD_ALL}{SHARED_WITH}")
            } else {
                FOLD_ALL.to_string()
            },
            current,
        )
    })
}

// ---------------------------------------------------------------------------------- search

fn render(
    setup: &Setup,
    state: &BTreeMap<String, String>,
    tables: &BTreeMap<String, String>,
    order: &[String],
) -> (BTreeMap<String, String>, Vec<String>) {
    render_inner(setup, state, tables, order, true)
}

fn render_inner(
    setup: &Setup,
    state: &BTreeMap<String, String>,
    tables: &BTreeMap<String, String>,
    order: &[String],
    tidy: bool,
) -> (BTreeMap<String, String>, Vec<String>) {
    let back = setup.back.borrow().clone();
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for (key, sql) in state {
        let user = setup.user_name(key);
        if setup.original.get(key) == Some(sql) {
            out.insert(user.clone(), tables[&user].clone());
            continue;
        }
        let text = match setup.parse_query(sql) {
            Some(q) => {
                let mut q = (*q).clone();
                rename_reads(&mut q, &|parts: &[String]| {
                    back.get(&key_of(parts)).cloned()
                });
                let printed = print(&q);
                if tidy {
                    kumosql_rewrite::tidy(&printed, None)
                } else {
                    printed
                }
            }
            None => sql.clone(),
        };
        out.insert(user, text);
    }
    for key in &setup.opaque {
        let user = setup.user_name(key);
        out.entry(user.clone())
            .or_insert_with(|| tables[&user].clone());
    }
    let mut ordered: Vec<String> = order
        .iter()
        .filter(|n| out.contains_key(*n))
        .cloned()
        .collect();
    let extra: Vec<String> = out
        .keys()
        .filter(|n| !ordered.contains(n))
        .cloned()
        .collect();
    ordered.extend(extra);
    (out, ordered)
}

fn holds_together(
    setup: &Setup,
    state: &BTreeMap<String, String>,
    out: &BTreeMap<String, String>,
) -> bool {
    let back = setup.back.borrow();
    let known: BTreeSet<Vec<String>> = back.values().cloned().collect();
    let gone: BTreeSet<Vec<String>> = setup
        .original
        .keys()
        .filter(|k| !state.contains_key(*k))
        .filter_map(|k| back.get(k).cloned())
        .collect();
    let kept_as_given: BTreeSet<String> = setup.opaque.iter().map(|k| setup.user_name(k)).collect();
    for (user, sql) in out {
        if kept_as_given.contains(user) {
            continue;
        }
        let Some(query) = setup.parse_query(sql) else {
            continue;
        };
        for read in query.referenced_tables() {
            let parts: Vec<String> = [
                read.project.clone(),
                read.dataset.clone(),
                Some(read.name.clone()),
            ]
            .into_iter()
            .flatten()
            .collect();
            if !known.contains(&parts) || gone.contains(&parts) {
                return false;
            }
        }
    }
    true
}

fn answer_proofs(
    setup: &Setup,
    state: &BTreeMap<String, String>,
) -> Option<BTreeMap<String, ProtectedProof>> {
    let mut proofs = BTreeMap::new();
    for key in &setup.protected_opaque {
        let user = setup.user_name(key);
        proofs.insert(
            user.clone(),
            ProtectedProof::new(
                &user,
                "unchanged",
                "not a single query: returned exactly as given",
                Vec::new(),
            ),
        );
    }
    for key in &setup.protected {
        let user = setup.user_name(key);
        if setup.unchanged(state, key) {
            proofs.insert(
                user.clone(),
                ProtectedProof::new(
                    &user,
                    "unchanged",
                    "its SQL and every table it reads are as given",
                    Vec::new(),
                ),
            );
            continue;
        }
        let (ok, assumptions, _, admission) =
            check(setup, state, Some(std::slice::from_ref(key)), None);
        if !ok {
            return None;
        }
        let provenance = setup
            .provenance
            .borrow()
            .get(key)
            .cloned()
            .unwrap_or_default();
        let record = proof_record(setup, state, key, &provenance, &assumptions);
        proofs.insert(
            user.clone(),
            ProtectedProof::new(
                &user,
                "proved",
                "proved equal to the original by the prover",
                assumptions,
            )
            .with_provenance(provenance)
            .with_record(record)
            .with_admission(admission),
        );
    }
    Some(proofs)
}

/// The record of the proof of `key`: what produced it and the fingerprints of the table's SQL
/// before and after.
fn proof_record(
    setup: &Setup,
    state: &BTreeMap<String, String>,
    key: &str,
    provenance: &Provenance,
    assumptions: &[String],
) -> Value {
    kumosql_prover::output_record(
        &provenance.method,
        assumptions,
        setup.original.get(key).map_or("", String::as_str),
        state.get(key).map_or("", String::as_str),
    )
}

/// Fast structural unwrap for `preview_plan` (no prover, no optimizer, no tidy).
fn preview_fold_candidate(setup: &Setup, inlined: &str, _users_len: usize) -> Option<String> {
    if inlined.len() > setup.max_sql_bytes {
        return None;
    }
    if let Some(q) = setup.parse_query(inlined) {
        if let Some(unwrapped) = fast_unwrap_single_derived(&q) {
            let text = print(&unwrapped);
            if text.len() <= setup.max_sql_bytes {
                return Some(text);
            }
        }
    }
    Some(inlined.to_string())
}

/// Pure-AST single-derived-table unwrap for `preview_plan` (no prover, no optimizer, no tidy).
fn fast_unwrap_single_derived(outer: &Query) -> Option<Query> {
    if outer.with.is_some() || !outer.pipes.is_empty() {
        return None;
    }
    let SetExpr::Select(o) = &outer.body else {
        return None;
    };
    if o.from.len() != 1
        || !o.from[0].joins.is_empty()
        || o.group_by.is_some()
        || o.having.is_some()
        || o.qualify.is_some()
    {
        return None;
    }
    let TableFactor::Derived {
        subquery,
        alias: Some(alias),
        sample: None,
    } = &o.from[0].relation
    else {
        return None;
    };
    if subquery.with.is_some()
        || !subquery.pipes.is_empty()
        || subquery.limit.is_some()
        || !subquery.order_by.is_empty()
    {
        return None;
    }
    let SetExpr::Select(inner) = &subquery.body else {
        return None;
    };
    if inner.distinct
        || inner.group_by.is_some()
        || inner.having.is_some()
        || inner.qualify.is_some()
        || inner.from.is_empty()
        || inner.projection.iter().any(SelectItem::is_star)
    {
        return None;
    }
    // Map inner output name (lowercase) -> inner expression (only simple column/expr mappings).
    let mut map: BTreeMap<String, Expr> = BTreeMap::new();
    for item in &inner.projection {
        let SelectItem::Expr { expr, alias: a } = item else {
            return None;
        };
        let name = a
            .as_ref()
            .map(|i| i.value.clone())
            .or_else(|| expr.implicit_name())?;
        if matches!(expr, Expr::Function(f) if f.over.is_some()) {
            return None;
        }
        map.insert(name.to_lowercase(), expr.clone());
    }
    let alias_lower = alias.value.to_lowercase();
    let rewrite_expr = |e: &Expr| -> Option<Expr> {
        let mut cloned = e.clone();
        let mut ok = true;
        kumosql_sql::ast::walk_expr_mut(&mut cloned, false, &mut |sub| {
            if !ok {
                return;
            }
            match sub {
                Expr::Identifier(ident) => {
                    if let Some(repl) = map.get(&ident.value.to_lowercase()) {
                        *sub = repl.clone();
                    }
                }
                Expr::CompoundIdentifier(parts)
                    if parts.len() == 2 && parts[0].value.to_lowercase() == alias_lower =>
                {
                    if let Some(repl) = map.get(&parts[1].value.to_lowercase()) {
                        *sub = repl.clone();
                    } else {
                        ok = false;
                    }
                }
                _ => {}
            }
        });
        ok.then_some(cloned)
    };
    let mut merged = o.clone();
    merged.from = inner.from.clone();
    let mut new_proj = Vec::with_capacity(o.projection.len());
    for item in &o.projection {
        match item {
            SelectItem::Expr { expr, alias: a } => {
                let name = a
                    .as_ref()
                    .map(|i| i.value.clone())
                    .or_else(|| expr.implicit_name());
                let new_expr = rewrite_expr(expr)?;
                let new_alias = a.clone().or_else(|| {
                    (new_expr.implicit_name() != name)
                        .then(|| name.map(Ident::new))
                        .flatten()
                });
                new_proj.push(SelectItem::Expr {
                    expr: new_expr,
                    alias: new_alias,
                });
            }
            _ => return None,
        }
    }
    merged.projection = new_proj;
    let outer_where = match &o.where_clause {
        Some(w) => Some(rewrite_expr(w)?),
        None => None,
    };
    merged.where_clause = match (inner.where_clause.clone(), outer_where) {
        (Some(a), Some(b)) => Some(Expr::BinaryOp {
            left: Box::new(a),
            op: BinaryOperator::And,
            right: Box::new(b),
        }),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let mut out = outer.clone();
    out.body = SetExpr::Select(merged);
    Some(out)
}

/// Fast, deterministic structural preview of drops and folds with **no** prover calls.
///
/// Used by `reduce --preview`, whose contract is: "deletions and folds are planned, not proved;
/// nothing is patched". Returns empty `proofs`, `stopped: "preview"`, and the planned `moves` /
/// `removed` list so callers can build `deletion_groups` without spending minutes proving moves
/// that preview immediately discards.
pub(crate) fn preview_plan(
    tables: &[(String, String)],
    protected: &[String],
    options: &MinimizeOptions,
) -> Result<TableMinimization, MinimizationError> {
    let started = Instant::now();
    let Prepared { setup, order } = prepare(tables, protected, options, &[])?;
    let table_map: BTreeMap<String, String> = tables.iter().cloned().collect();
    let resolve = |n: &str| setup.resolve(n);
    let mut state = setup.original.clone();
    let mut round = RoundIndex::build(&setup, &state);
    let mut readers = round.readers();
    let protected_set: BTreeSet<String> = setup
        .protected
        .iter()
        .chain(setup.pinned.iter())
        .cloned()
        .collect();
    let exclusions = exclusions::Exclusions::new(&options.exclude_moves);
    let mut current_scores: BTreeMap<String, f64> = state
        .iter()
        .map(|(k, s)| (k.clone(), setup.score(s)))
        .collect();
    let mut current_raw: f64 = current_scores.values().sum();
    let mut current_bytes: usize = state.values().map(String::len).sum();
    let mut moves_taken: Vec<String> = Vec::new();
    let mut columns = state_columns_indexed(&setup, &state, &round);
    let keys: Vec<String> = round.keys.clone();

    // Pass 1: drop unprotected tables with no readers (cascading in reverse dependency order).
    let mut dropped_any = true;
    while dropped_any {
        dropped_any = false;
        for key in &keys {
            if !state.contains_key(key) || protected_set.contains(key) || setup.fixed.contains(key)
            {
                continue;
            }
            if readers.get(key).is_some_and(BTreeSet::is_empty) {
                let label = format!("drop {key}");
                if !exclusions.is_empty() && exclusions.skips_variant(&setup.label(&label)) {
                    continue;
                }
                if let Some(old_sql) = state.remove(key) {
                    current_raw -= current_scores.remove(key).unwrap_or(0.0);
                    current_bytes -= old_sql.len();
                    columns.remove(key);
                    for r in setup.reads(&old_sql) {
                        if let Some(slot) = readers.get_mut(&r) {
                            slot.remove(key);
                        }
                    }
                    readers.remove(key);
                    moves_taken.push(label);
                    dropped_any = true;
                }
            }
        }
    }

    // Pass 2: greedily plan score-lowering folds without calling the prover.
    let better = |a: (f64, usize), b: (f64, usize)| {
        if options.lower_score_only {
            a.0 < b.0
        } else {
            a.0 < b.0 || (a.0 == b.0 && a.1 < b.1)
        }
    };
    let max_steps = options.max_steps.unwrap_or(200);
    for key in &keys {
        if moves_taken.len() >= max_steps {
            break;
        }
        if !state.contains_key(key) || protected_set.contains(key) || setup.fixed.contains(key) {
            continue;
        }
        let Some(users) = readers.get(key).cloned() else {
            continue;
        };
        if users.is_empty() || users.iter().any(|u| setup.fixed.contains(u)) {
            continue;
        }
        let body = state[key].clone();
        let mut changed: BTreeMap<String, String> = BTreeMap::new();
        let mut ok = true;
        for u in &users {
            let Some(user_sql) = state.get(u) else {
                ok = false;
                break;
            };
            match crate::sqltools::inline_into(user_sql, key, &body, &resolve) {
                Ok(inlined) if inlined.len() <= setup.max_sql_bytes => {
                    let Some(candidate) = preview_fold_candidate(&setup, &inlined, users.len())
                    else {
                        ok = false;
                        break;
                    };
                    if candidate.len() > setup.max_sql_bytes
                        || captured(&setup, &candidate).is_some()
                    {
                        ok = false;
                        break;
                    }
                    changed.insert(u.clone(), candidate);
                }
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            continue;
        }
        let users_text = users.iter().cloned().collect::<Vec<_>>().join(", ");
        let label = format!("fold {key} into {users_text}");
        if !exclusions.is_empty() && exclusions.skips_variant(&setup.label(&label)) {
            continue;
        }
        let delta = MoveDelta::remove_and_change(key.clone(), changed).canonical(&state);
        let current = (
            crate::util::round_to(current_raw + state.len() as f64, 2),
            current_bytes,
        );
        let next_cost =
            setup.delta_cost(&state, &current_scores, current_raw, current_bytes, &delta);
        if !better(next_cost, current) {
            continue;
        }
        // Apply fold delta to state, scores, readers, and columns.
        for r in &delta.removed {
            if let Some(old_sql) = state.remove(r) {
                current_raw -= current_scores.remove(r).unwrap_or(0.0);
                current_bytes -= old_sql.len();
                columns.remove(r);
                for read in setup.reads(&old_sql) {
                    if let Some(slot) = readers.get_mut(&read) {
                        slot.remove(r);
                    }
                }
                readers.remove(r);
            }
        }
        for (u, new_sql) in &delta.changed {
            let new_score = setup.score(new_sql);
            if let Some(old_sql) = state.insert(u.clone(), new_sql.clone()) {
                current_raw -= current_scores.get(u).copied().unwrap_or(0.0);
                current_bytes -= old_sql.len();
                for read in setup.reads(&old_sql) {
                    if let Some(slot) = readers.get_mut(&read) {
                        slot.remove(u);
                    }
                }
            }
            current_scores.insert(u.clone(), new_score);
            current_raw += new_score;
            current_bytes += new_sql.len();
            for read in setup.reads(new_sql) {
                if read != *u {
                    if let Some(slot) = readers.get_mut(&read) {
                        slot.insert(u.clone());
                    }
                }
            }
        }
        moves_taken.push(label);
    }
    let _ = &mut round;
    let (out, out_order) = render_inner(&setup, &state, &table_map, &order, false);
    let original_score = crate::util::round_to(
        table_map.values().map(|s| setup.score(s)).sum::<f64>() + table_map.len() as f64,
        2,
    );
    let mut removed: Vec<String> = setup
        .original
        .keys()
        .filter(|k| !state.contains_key(*k))
        .map(|k| setup.user_name(k))
        .collect();
    removed.sort();
    let protected_names: Vec<String> = crate::util::dedup_keep_order(protected.iter().cloned())
        .iter()
        .filter_map(|p| parts_of(p).ok())
        .filter_map(|parts| setup.names.get(&parts).cloned())
        .collect();
    let unscored = *setup.unscored.borrow();
    Ok(TableMinimization {
        tables: out,
        order: out_order,
        original: table_map,
        protected: protected_names,
        proofs: BTreeMap::new(),
        score: original_score,
        original_score,
        moves: moves_taken.iter().map(|m| setup.label(m)).collect(),
        removed,
        changed: Vec::new(),
        added: Vec::new(),
        tried: 0,
        rejected: 0,
        rejected_moves: Vec::new(),
        rejections: Rejections::default(),
        max_sql_bytes: setup.max_sql_bytes,
        tie_check_sql: Vec::new(),
        stopped: "preview".into(),
        seconds: started.elapsed().as_secs_f64(),
        unscored,
        timed_out_proofs: 0,
        work_units: 0,
        search: SearchState {
            version: search_state::SEARCH_STATE_VERSION,
            problem: search_state::problem_digest(&setup, options),
            phase: "done".into(),
            main: Branch {
                tables: state,
                moves: moves_taken.clone(),
            },
            folded: None,
            skip: 0,
            steps: moves_taken.len(),
            tried: 0,
            rejected: 0,
            rejected_moves: Vec::new(),
            rejection_counts: BTreeMap::new(),
            added_tables: Vec::new(),
            assumed: BTreeMap::new(),
            refused: Vec::new(),
        },
        move_ids: moves_taken
            .iter()
            .map(|m| {
                let text = setup.label(m);
                json!({"id": move_id(&text), "move": text})
            })
            .collect(),
        excluded_moves: exclusions.report(),
        ranking: None,
    })
}

/// The lowest-complexity set of tables found that keeps every protected table, with its proofs.
/// `tables` are `(name, SQL)` pairs in input order.
pub fn minimize_tables(
    tables: &[(String, String)],
    protected: &[String],
    options: &MinimizeOptions,
) -> Result<TableMinimization, MinimizationError> {
    let started = Instant::now();
    let Prepared { setup, order } = prepare(tables, protected, options, &[])?;
    let table_map: BTreeMap<String, String> = tables.iter().cloned().collect();
    // The budget covers the search only: the final check of the answer must not be cut short.
    let work_start = work::used();
    let work_scope = options.work_budget.map(work::scope);
    let max_seconds = options.max_seconds.unwrap_or(120.0);
    let search_deadline = (max_seconds.is_finite() && max_seconds >= 0.0)
        .then(|| started + std::time::Duration::from_secs_f64(max_seconds));
    let max_steps = options.max_steps.unwrap_or(200);
    let start = setup.original.clone();
    let problem = search_state::problem_digest(&setup, options);
    let exclusions = exclusions::Exclusions::new(&options.exclude_moves);
    let mut tried = 0usize;
    let mut rejected = 0usize;
    let mut rejected_moves: Vec<Value> = Vec::new();
    // every rejected move by reason (a cell: the search closures and the fold check share it)
    let rejection_counts: RefCell<BTreeMap<String, usize>> = RefCell::default();
    let mut steps = 0usize;
    let mut stop = String::new();
    let mut phase = "main".to_string();
    let mut main_branch = Branch {
        tables: start.clone(),
        moves: Vec::new(),
    };
    let mut folded_branch: Option<Branch> = None;
    let mut skip = 0usize;
    if let Some(saved) = &options.resume {
        if saved.problem != problem {
            return Err(err(
                "the saved search state belongs to other tables or options",
            ));
        }
        search_state::restore_names(&setup, &saved.added_tables);
        phase = saved.phase.clone();
        main_branch = saved.main.clone();
        folded_branch = saved.folded.clone();
        skip = saved.skip;
        steps = saved.steps;
        tried = saved.tried;
        rejected = saved.rejected;
        rejected_moves = saved.rejected_moves.clone();
        let mut counts = saved.rejection_counts.clone();
        // a state saved before reasons were counted: keep the total exact
        let counted: usize = counts.values().sum();
        if counted < rejected {
            counts.insert(
                RejectionCode::Unclassified.as_str().to_string(),
                rejected - counted,
            );
        }
        *rejection_counts.borrow_mut() = counts;
    }
    let ranking_config: Option<std::sync::Arc<RankingConfig>> = options.ranking.clone();
    let measurer = ranking::Measurer::new(&ranking_config.clone().unwrap_or_default());
    let refused: RefCell<Vec<RefusedMove>> = RefCell::new(Vec::new());
    let assumed: RefCell<BTreeMap<String, Vec<String>>> = RefCell::new(BTreeMap::new());
    if let Some(saved) = &options.resume {
        *assumed.borrow_mut() = saved.assumed.clone();
        *refused.borrow_mut() = saved.refused.clone();
    }
    // A move the axes rule out is skipped like an excluded one: the search goes on from the state
    // before it, so the answer is proved as always.
    let refuses_move = |state: &BTreeMap<String, String>,
                        label: &str,
                        candidate: &BTreeMap<String, String>|
     -> bool {
        let Some(config) = ranking_config.as_deref().filter(|c| c.refuses()) else {
            return false;
        };
        let measure = |tables: &BTreeMap<String, String>| {
            let shown = render(&setup, tables, &table_map, &order).0;
            measurer.measure(&shown, pipeline_score(&shown))
        };
        let evaluation = ranking::evaluate(config, &measure(state), &measure(candidate));
        let Some(reason) = evaluation.refusal else {
            return false;
        };
        let text = setup.label(label);
        let mut list = refused.borrow_mut();
        if list.len() < 50 && !list.iter().any(|r| r.text == text) {
            list.push(RefusedMove {
                text,
                reason,
                axes: evaluation.axes,
                flags: evaluation.flags.iter().map(|f| f.to_string()).collect(),
            });
        }
        true
    };
    let count_rejection = |code: Option<RejectionCode>| {
        let code = code.unwrap_or(RejectionCode::Unclassified).as_str();
        *rejection_counts
            .borrow_mut()
            .entry(code.to_string())
            .or_default() += 1;
    };
    let better = |a: (f64, usize), b: (f64, usize)| {
        if options.lower_score_only {
            a.0 < b.0
        } else {
            a.0 < b.0 || (a.0 == b.0 && a.1 < b.1)
        }
    };
    let attempts_used = |tried: usize| {
        options
            .max_attempts
            .is_some_and(|limit| tried as u64 >= limit)
    };
    let mut attempt = |label: &str,
                       candidate: &BTreeMap<String, String>,
                       tried: &mut usize,
                       rejected: &mut usize|
     -> bool {
        *tried += 1;
        let (ok, assumptions, why, _) = check(&setup, candidate, None, search_deadline);
        if ok {
            assumed.borrow_mut().insert(label.to_string(), assumptions);
        }
        if !ok {
            *rejected += 1;
            count_rejection(setup.rejection.take());
            if rejected_moves.len() < 20 && !rejected_moves.iter().any(|m| m["move"] == label) {
                rejected_moves
                    .push(json!({"move": label, "why": why.chars().take(200).collect::<String>()}));
            }
        }
        ok
    };
    // Descend from `state` while a step lowers the cost. `skip` candidates of the first round
    // were rejected before an earlier stop; `position` is where a stop left the current round.
    let mut descend = |state: BTreeMap<String, String>,
                       path: Vec<String>,
                       skip: usize,
                       position: &mut usize,
                       stop: &mut String,
                       steps: &mut usize,
                       tried: &mut usize,
                       rejected: &mut usize| {
        let mut state = state;
        let mut path = path;
        let mut skip = skip;
        loop {
            *position = 0;
            if stop.is_empty() {
                if work::remaining() == Some(0) {
                    *stop = "work limit".into();
                } else if started.elapsed().as_secs_f64() > max_seconds {
                    *stop = "time limit".into();
                } else if attempts_used(*tried) {
                    *stop = "attempt limit".into();
                } else if *steps >= max_steps {
                    *stop = "step limit".into();
                }
            }
            if !stop.is_empty() {
                return (state, path);
            }
            let current_scores: BTreeMap<String, f64> = state
                .iter()
                .map(|(k, s)| (k.clone(), setup.score(s)))
                .collect();
            let current_raw: f64 = current_scores.values().sum();
            let current_bytes: usize = state.values().map(String::len).sum();
            let current = (
                crate::util::round_to(current_raw + state.len() as f64, 2),
                current_bytes,
            );
            let round = RoundIndex::build(&setup, &state);
            let columns = state_columns_indexed(&setup, &state, &round);
            let Some(generated) = moves(&setup, &state, &columns, &round, search_deadline) else {
                *stop = "time limit".into();
                *position = 0;
                return (state, path);
            };
            let mut seen: BTreeSet<MoveDelta> = BTreeSet::new();
            let mut candidates: Vec<((f64, usize), String, MoveDelta)> = Vec::new();
            for (label, delta) in generated {
                if deadline_passed(search_deadline) {
                    *stop = "time limit".into();
                    *position = 0;
                    return (state, path);
                }
                if !exclusions.is_empty() && exclusions.skips_variant(&setup.label(&label)) {
                    continue;
                }
                let canonical = delta.canonical(&state);
                if !seen.insert(canonical.clone()) {
                    continue;
                }
                let cost = setup.delta_cost(
                    &state,
                    &current_scores,
                    current_raw,
                    current_bytes,
                    &canonical,
                );
                if better(cost, current) {
                    candidates.push((cost, label, canonical));
                }
            }
            candidates.sort_by(|a, b| {
                a.0 .0
                    .total_cmp(&b.0 .0)
                    .then(a.0 .1.cmp(&b.0 .1))
                    .then(a.1.cmp(&b.1))
            });
            let mut moved = false;
            for (index, (cost, label, delta)) in candidates.into_iter().enumerate() {
                if index < skip {
                    continue;
                }
                if work::remaining() == Some(0) {
                    *stop = "work limit".into();
                    *position = index;
                    return (state, path);
                }
                if started.elapsed().as_secs_f64() > max_seconds {
                    *stop = "time limit".into();
                    *position = index;
                    return (state, path);
                }
                if attempts_used(*tried) {
                    *stop = "attempt limit".into();
                    *position = index;
                    return (state, path);
                }
                let candidate = delta.apply(&state);
                if refuses_move(&state, &label, &candidate) {
                    continue;
                }
                if attempt(&label, &candidate, tried, rejected) {
                    *steps += 1;
                    if let Some(progress) = &options.progress {
                        progress(&format!(
                            "{}: proved (score {})",
                            setup.label(&label),
                            cost.0
                        ));
                    }
                    state = candidate;
                    path.push(label);
                    moved = true;
                    break;
                }
                if search_deadline.is_some_and(|d| Instant::now() >= d) {
                    *stop = "time limit".into();
                    *position = index;
                    return (state, path);
                }
            }
            skip = 0;
            if !moved {
                return (state, path);
            }
        }
    };
    let mut position = 0usize;
    if phase == "main" {
        let (tables, moves) = descend(
            main_branch.tables.clone(),
            main_branch.moves.clone(),
            skip,
            &mut position,
            &mut stop,
            &mut steps,
            &mut tried,
            &mut rejected,
        );
        main_branch = Branch { tables, moves };
        if stop.is_empty() {
            phase = "fold".into();
            skip = 0;
        } else {
            skip = position;
        }
    }
    if phase == "fold" && stop.is_empty() {
        if attempts_used(tried) {
            stop = "attempt limit".into();
        } else if search_deadline.is_some_and(|d| Instant::now() >= d) {
            stop = "time limit".into();
        } else {
            // the shared-WITH form first, then (when it differs) the copy-at-every-read form
            let copied = fold_all(&setup, &start, false);
            let shared_form = fold_all(&setup, &start, true)
                .filter(|(_, tables)| copied.as_ref().is_none_or(|(_, c)| c != tables));
            let mut folded_state: Option<(String, BTreeMap<String, String>)> = None;
            for (label, folded) in shared_form.into_iter().chain(copied) {
                if !exclusions.is_empty() && exclusions.skips_variant(&setup.label(&label)) {
                    continue;
                }
                if refuses_move(&start, &label, &folded) {
                    continue;
                }
                // both forms count as one step of the fold phase for the attempt limit
                if folded_state.is_some() {
                    break;
                }
                tried += 1;
                let (ok, assumptions, _, _) = check(&setup, &folded, None, search_deadline);
                if ok {
                    assumed.borrow_mut().insert(label.clone(), assumptions);
                    folded_state = Some((label, folded));
                } else {
                    rejected += 1;
                    count_rejection(setup.rejection.take());
                }
            }
            match folded_state {
                Some((label, folded)) => {
                    folded_branch = Some(Branch {
                        tables: folded,
                        moves: vec![label],
                    });
                    phase = "folded".into();
                    skip = 0;
                }
                None => phase = "done".into(),
            }
        }
    }
    if phase == "folded" && stop.is_empty() {
        let branch = folded_branch.take().expect("a folded branch to continue");
        let (tables, moves) = descend(
            branch.tables,
            branch.moves,
            skip,
            &mut position,
            &mut stop,
            &mut steps,
            &mut tried,
            &mut rejected,
        );
        folded_branch = Some(Branch { tables, moves });
        if stop.is_empty() {
            phase = "done".into();
            skip = 0;
        } else {
            skip = position;
        }
    }
    let (mut best_state, mut best_path) = (main_branch.tables.clone(), main_branch.moves.clone());
    if let Some(other) = &folded_branch {
        if better(setup.cost(&other.tables), setup.cost(&best_state)) {
            best_state = other.tables.clone();
            best_path = other.moves.clone();
        }
    }
    let search = SearchState {
        version: search_state::SEARCH_STATE_VERSION,
        problem,
        phase,
        main: main_branch,
        folded: folded_branch,
        skip,
        steps,
        tried,
        rejected,
        rejected_moves: rejected_moves.clone(),
        rejection_counts: rejection_counts.borrow().clone(),
        added_tables: search_state::added_tables(&setup),
        assumed: assumed.borrow().clone(),
        refused: refused.borrow().clone(),
    };
    let work_units = work::used().wrapping_sub(work_start);
    drop(work_scope);
    let mut result_state = best_state;
    let mut moves_taken = best_path;
    let mut proofs = match answer_proofs(&setup, &result_state) {
        Some(p) => p,
        None => {
            // cannot happen for a state the search accepted; never return an unproved answer
            result_state = start.clone();
            moves_taken.clear();
            answer_proofs(&setup, &start).unwrap_or_default()
        }
    };
    let (start_out, start_order) = render(&setup, &start, &table_map, &order);
    let original_score = pipeline_score(&start_out);
    let (mut out, mut out_order) = if result_state == start {
        (start_out.clone(), start_order.clone())
    } else {
        render(&setup, &result_state, &table_map, &order)
    };
    if result_state != start && !holds_together(&setup, &result_state, &out) {
        result_state = start.clone();
        moves_taken.clear();
        proofs = answer_proofs(&setup, &start).unwrap_or_default();
        out = start_out.clone();
        out_order = start_order;
    }
    let score = if result_state == start {
        original_score
    } else {
        pipeline_score(&out)
    };
    let mut removed: Vec<String> = setup
        .original
        .keys()
        .filter(|k| !result_state.contains_key(*k))
        .map(|k| setup.user_name(k))
        .collect();
    removed.sort();
    let mut changed: Vec<String> = result_state
        .iter()
        .filter(|(k, v)| setup.original.get(*k).is_some_and(|o| o != *v))
        .map(|(k, _)| setup.user_name(k))
        .collect();
    changed.sort();
    let mut added: Vec<String> = result_state
        .keys()
        .filter(|k| !setup.original.contains_key(*k))
        .map(|k| setup.user_name(k))
        .collect();
    added.sort();
    let protected_names: Vec<String> = crate::util::dedup_keep_order(protected.iter().cloned())
        .iter()
        .filter_map(|p| parts_of(p).ok())
        .filter_map(|parts| setup.names.get(&parts).cloned())
        .collect();
    let ranking = options.ranking.as_deref().and_then(|config| {
        let start_measure = measurer.measure(&start_out, original_score);
        let end_measure = if result_state == start {
            start_measure.clone()
        } else {
            measurer.measure(&out, score)
        };
        if moves_taken.is_empty() {
            return Some(ranking::build(
                config,
                &[],
                &refused.borrow(),
                &start_measure,
                &end_measure,
            ));
        }
        let measure = |tables: &BTreeMap<String, String>| {
            let shown = render(&setup, tables, &table_map, &order).0;
            measurer.measure(&shown, pipeline_score(&shown))
        };
        let states = replay(&setup, &start, &moves_taken)?;
        if states.last().unwrap_or(&start) != &result_state {
            return None;
        }
        let assumed = assumed.borrow();
        let mut steps = Vec::new();
        let mut before = start.clone();
        for (label, after) in moves_taken.iter().zip(states) {
            steps.push(ranking::Step {
                text: setup.label(label),
                before_measure: measure(&before),
                after_measure: measure(&after),
                assumptions: assumed.get(label).cloned().unwrap_or_default(),
                before: render(&setup, &before, &table_map, &order).0,
                after: render(&setup, &after, &table_map, &order).0,
            });
            before = after;
        }
        Some(ranking::build(
            config,
            &steps,
            &refused.borrow(),
            &start_measure,
            &end_measure,
        ))
    });
    let unscored = *setup.unscored.borrow();
    let rejections = Rejections::from_counts(&rejection_counts.borrow());
    Ok(TableMinimization {
        ranking,
        score,
        tables: out,
        order: out_order,
        original: table_map,
        protected: protected_names,
        proofs,
        original_score,
        moves: moves_taken.iter().map(|m| setup.label(m)).collect(),
        removed,
        changed,
        added,
        tried,
        rejected,
        rejected_moves: rejected_moves
            .iter()
            .map(|m| json!({"move": setup.label(m["move"].as_str().unwrap_or("")), "why": setup.label(m["why"].as_str().unwrap_or(""))}))
            .collect(),
        rejections,
        max_sql_bytes: setup.max_sql_bytes,
        tie_check_sql: setup.blocked_tie_checks(),
        stopped: stop,
        seconds: started.elapsed().as_secs_f64(),
        unscored,
        timed_out_proofs: setup.timed_out.get(),
        work_units,
        search,
        move_ids: moves_taken
            .iter()
            .map(|m| {
                let text = setup.label(m);
                json!({"id": move_id(&text), "move": text})
            })
            .collect(),
        excluded_moves: exclusions.report(),
    })
}

/// Check a proposed set of tables against the original: one result per protected table (and per
/// table a fixed or unreadable table reads, and per checked table the candidate still has).
pub fn verify_tables(
    original: &[(String, String)],
    candidate: &[(String, String)],
    protected: &[String],
    options: &MinimizeOptions,
) -> Result<BTreeMap<String, ProtectedProof>, MinimizationError> {
    let original_parts: BTreeSet<Vec<String>> = original
        .iter()
        .filter_map(|(n, _)| parts_of(n).ok())
        .collect();
    let added: Vec<(String, String)> = candidate
        .iter()
        .filter(|(n, _)| parts_of(n).is_ok_and(|p| !original_parts.contains(&p)))
        .cloned()
        .collect();
    let mut all = original.to_vec();
    all.extend(added);
    let checked: Vec<String> = options
        .checked
        .iter()
        .filter(|c| candidate.iter().any(|(n, _)| n == *c) && !protected.contains(c))
        .cloned()
        .collect();
    let mut options = options.clone();
    options.checked = checked;
    let extra: Vec<&str> = candidate.iter().map(|(_, s)| s.as_str()).collect();
    let Prepared { setup, .. } = prepare(&all, protected, &options, &extra)?;
    let original_map: BTreeMap<String, String> = original.iter().cloned().collect();
    let by_parts: BTreeMap<Vec<String>, String> = candidate
        .iter()
        .filter_map(|(n, s)| parts_of(n).ok().map(|p| (p, s.clone())))
        .collect();
    let back = setup.back.borrow().clone();
    let mapping: BTreeMap<Vec<String>, Vec<String>> = back
        .iter()
        .map(|(k, p)| (p.clone(), k.split('.').map(str::to_string).collect()))
        .collect();
    for key in &setup.opaque {
        let user = setup.user_name(key);
        let parts = back.get(key).cloned().unwrap_or_default();
        if original_map.contains_key(&user) && by_parts.get(&parts) != original_map.get(&user) {
            let why = format!("{user} is kept as written but the candidate changed or removed it");
            let mut out = BTreeMap::new();
            for k in setup
                .protected_opaque
                .iter()
                .chain(setup.protected.iter())
                .chain(setup.checked.iter())
            {
                let name = setup.user_name(k);
                out.insert(
                    name.clone(),
                    ProtectedProof::new(&name, "unknown", why.clone(), Vec::new()),
                );
            }
            return Ok(out);
        }
    }
    let mut state: BTreeMap<String, String> = BTreeMap::new();
    let mut unreadable: BTreeSet<String> = BTreeSet::new();
    let mut lookup: BTreeMap<Vec<String>, Vec<String>> = mapping.clone();
    for (parts, user) in &setup.names {
        let Some(sql) = by_parts.get(parts) else {
            continue;
        };
        let Some(internal) = mapping.get(parts) else {
            continue;
        };
        let key = key_of(internal);
        if setup.opaque.contains(&key) {
            continue;
        }
        if original_map.get(user) == Some(sql) {
            if let Some(o) = setup.original.get(&key) {
                state.insert(key, o.clone());
                continue;
            }
        }
        match setup.parse_query(sql) {
            None => {
                state.insert(key.clone(), sql.clone());
                unreadable.insert(key);
            }
            Some(q) => {
                let mut q = (*q).clone();
                for read in q.referenced_tables() {
                    let ref_parts: Vec<String> = [
                        read.project.clone(),
                        read.dataset.clone(),
                        Some(read.name.clone()),
                    ]
                    .into_iter()
                    .flatten()
                    .collect();
                    if !lookup.contains_key(&ref_parts) && ref_parts.len() <= 3 {
                        let internal = internal_name(&ref_parts, &setup.catalogs);
                        let key_str = key_of(&internal);
                        setup
                            .back
                            .borrow_mut()
                            .insert(key_str.clone(), ref_parts.clone());
                        setup.add_known(key_str);
                        lookup.insert(ref_parts, internal);
                    }
                }
                rename_reads(&mut q, &|parts: &[String]| lookup.get(parts).cloned());
                state.insert(key, print(&q));
            }
        }
    }
    setup.reads_cache.borrow_mut().clear();
    prewarm_reads_and_scores(&setup, &state);
    let mut results = BTreeMap::new();
    for key in &setup.protected_opaque {
        let user = setup.user_name(key);
        results.insert(
            user.clone(),
            ProtectedProof::new(
                &user,
                "unchanged",
                "not a single query: the candidate has it exactly as given",
                Vec::new(),
            ),
        );
    }
    let mut keys: Vec<String> = setup.protected.clone();
    keys.extend(
        setup
            .pinned
            .iter()
            .filter(|k| !setup.protected.contains(k))
            .cloned(),
    );
    keys.extend(
        setup
            .checked
            .iter()
            .filter(|k| state.contains_key(*k))
            .cloned(),
    );
    let ambiguous_changed = !setup.ambiguous.is_empty()
        && setup.ambiguous.iter().any(|m| {
            setup
                .original
                .get(m)
                .is_some_and(|o| state.get(m) != Some(o))
        });
    let unchanged_all = shared(&setup, &state);
    let mut check_ctx: Option<CheckContext> = None;
    let mut shared_comp: Option<compose::Composition> = None;
    let mut to_check: Vec<(String, String)> = Vec::new();
    for key in keys {
        let user = setup.user_name(&key);
        if !state.contains_key(&key) {
            results.insert(
                user.clone(),
                ProtectedProof::new(
                    &user,
                    "missing",
                    "the table is not in the candidate",
                    Vec::new(),
                ),
            );
            continue;
        }
        if let Some(blocked) = reaches(&setup, &state, &key, &unreadable) {
            results.insert(
                user.clone(),
                ProtectedProof::new(
                    &user,
                    "unknown",
                    format!("{} is not a single query", setup.label(&blocked)),
                    Vec::new(),
                ),
            );
            continue;
        }
        if setup.touching.contains(&key) && ambiguous_changed {
            results.insert(user.clone(), ProtectedProof::new(&user, "unknown", "table names that differ only by case may be one table, and one of them was changed", Vec::new()));
            continue;
        }
        if unchanged_all.contains(&key) {
            results.insert(
                user.clone(),
                ProtectedProof::new(
                    &user,
                    "unchanged",
                    "its SQL and every table it reads are as given",
                    Vec::new(),
                ),
            );
            continue;
        }
        to_check.push((key, user));
    }
    if !to_check.is_empty() && !kumosql_prover::deadline::expired() {
        let ctx = CheckContext::build(&setup, &state);
        let comp_keys: Vec<String> = to_check
            .iter()
            .map(|(k, _)| k.clone())
            .filter(|k| {
                !ctx.oversized
                    && ctx.captured_err.is_none()
                    && ctx.after.get(k).is_some_and(|c| !c.is_empty())
                    && (ctx.after.get(k) == ctx.before.get(k)
                        || (setup.checked.contains(k)
                            && kept_in_order(ctx.after.get(k), ctx.before.get(k))))
                    && dangling(&setup, &state, std::slice::from_ref(k)).is_none()
            })
            .collect();
        let comp = if comp_keys.is_empty() {
            compose::compose_with_unchanged(
                &setup,
                &state,
                &ctx.before,
                &ctx.after,
                &ctx.unchanged_keys,
                &[],
                None,
            )
        } else {
            compose::compose_with_unchanged(
                &setup,
                &state,
                &ctx.before,
                &ctx.after,
                &ctx.unchanged_keys,
                &comp_keys,
                None,
            )
        };
        // Check if we can run all eligible `to_check` proofs in parallel across `ProveSnapshot`.
        let can_parallel = !ctx.oversized
            && ctx.captured_err.is_none()
            && setup.ambiguous.is_empty()
            && to_check.len() >= 2
            && kumosql_prover::work::remaining().is_none()
            && !kumosql_prover::deadline::expired();
        if can_parallel {
            let mut par_items: Vec<(String, String, Option<Vec<String>>)> = Vec::new();
            let mut fallbacks: Vec<(String, String)> = Vec::new();
            for (key, user) in &to_check {
                let eligible = state.contains_key(key)
                    && dangling(&setup, &state, std::slice::from_ref(key)).is_none()
                    && ctx.after.get(key).is_some_and(|c| !c.is_empty())
                    && (ctx.after.get(key) == ctx.before.get(key)
                        || (setup.checked.contains(key)
                            && kept_in_order(ctx.after.get(key), ctx.before.get(key))));
                if !eligible {
                    fallbacks.push((key.clone(), user.clone()));
                    continue;
                }
                let narrowed =
                    (ctx.after.get(key) != ctx.before.get(key)).then(|| ctx.after[key].clone());
                if narrowed.is_none() && comp.composes(key) {
                    fallbacks.push((key.clone(), user.clone()));
                    continue;
                }
                par_items.push((key.clone(), user.clone(), narrowed));
            }
            if !par_items.is_empty() {
                let snap = ProveSnapshot::build(&setup, &state);
                let mut stop_list: Vec<BTreeSet<String>> = vec![comp.stop()];
                for stop in [ctx.unchanged_keys.clone(), BTreeSet::new()] {
                    if !stop_list.contains(&stop) {
                        stop_list.push(stop);
                    }
                }
                let stops_with_schema: Vec<(BTreeSet<String>, ProverSchema)> = stop_list
                    .into_iter()
                    .map(|stop| {
                        let schema = snap.schema_for_stop(&ctx.before, &stop);
                        (stop, schema)
                    })
                    .collect();
                let outcomes = par_map_deadline(&par_items, None, |(key, _user, narrowed)| {
                    let mut local_proofs = HashMap::new();
                    let mut entries_to_cache = Vec::new();
                    let mut any_timed_out = false;
                    let mut outcome: Checked = (
                        false,
                        Vec::new(),
                        format!("{key}: not proved"),
                        not_proved("not proved"),
                    );
                    let mut refused: Option<Checked> = None;
                    let mut local_failure: Option<Checked> = None;
                    let mut proved_stop: Option<usize> = None;
                    for (si, (stop, schema)) in stops_with_schema.iter().enumerate() {
                        let (res, entry, timed_out) = snap.prove_expanded(
                            key,
                            stop,
                            schema,
                            narrowed.as_deref(),
                            None,
                            &mut local_proofs,
                        );
                        any_timed_out |= timed_out;
                        if let Some(e) = entry {
                            entries_to_cache.push(e);
                        }
                        outcome = res;
                        if outcome.0 {
                            proved_stop = Some(si);
                            break;
                        }
                        if refused.is_none() && outcome.2.contains(NOT_ADMITTED) {
                            refused = Some(outcome.clone());
                        }
                        local_failure.get_or_insert_with(|| outcome.clone());
                    }
                    let final_outcome = if outcome.0 {
                        outcome
                    } else {
                        refused.or(local_failure).unwrap_or(outcome)
                    };
                    (final_outcome, proved_stop, entries_to_cache, any_timed_out)
                });
                if let Some(outcomes) = outcomes {
                    let mut cache = setup.proofs.borrow_mut();
                    for ((key, user, _), (outcome, proved_stop, entries, any_to)) in
                        par_items.into_iter().zip(outcomes)
                    {
                        if any_to {
                            setup.timed_out.set(setup.timed_out.get() + 1);
                        }
                        for (sig, val) in entries {
                            cache.insert(sig, val);
                        }
                        let proof = if outcome.0 {
                            let mut assumptions = Vec::new();
                            let mut chain_entries = Vec::new();
                            let stop_set = proved_stop.map(|si| &stops_with_schema[si].0);
                            let used: Vec<(String, &compose::Link)> = comp
                                .chain(&setup, &state, &key)
                                .into_iter()
                                .filter(|(model, _)| {
                                    model != &key && stop_set.is_some_and(|s| s.contains(model))
                                })
                                .collect();
                            for (model, link) in &used {
                                if let Some((local, _)) = link.reliance() {
                                    for a in local {
                                        crate::util::push_unique(&mut assumptions, a);
                                    }
                                }
                                chain_entries.push(compose::chain_entry(&setup, model, link));
                            }
                            let method = if used.is_empty() {
                                "direct"
                            } else {
                                chain_entries.push(json!({
                                    "model": setup.user_name(&key), "link": "local_proof",
                                    "reason": setup.label(&outcome.2),
                                }));
                                "composed"
                            };
                            for a in outcome.1 {
                                crate::util::push_unique(&mut assumptions, a);
                            }
                            let provenance = Provenance {
                                method: method.into(),
                                chain: chain_entries,
                            };
                            let mut admissions = Vec::new();
                            for (_, link) in &used {
                                if let Some((_, adm)) = link.reliance() {
                                    admissions.push(adm);
                                }
                            }
                            admissions.push(outcome.3);
                            let admission = all_of(
                                admissions,
                                Admission::permit(AdmissionReason::new(
                                    AdmissionCode::Unchanged,
                                    "no checked table changed",
                                )),
                            );
                            let record =
                                proof_record(&setup, &state, &key, &provenance, &assumptions);
                            setup
                                .provenance
                                .borrow_mut()
                                .insert(key.clone(), provenance.clone());
                            ProtectedProof::new(
                                &user,
                                "proved",
                                "proved equal to the original",
                                assumptions,
                            )
                            .with_provenance(provenance)
                            .with_record(record)
                            .with_admission(admission)
                        } else {
                            ProtectedProof::new(
                                &user,
                                "unknown",
                                setup.label(&outcome.2),
                                Vec::new(),
                            )
                            .with_admission(outcome.3)
                            .with_tie_checks(tie_checks(&setup, &state, &key, &outcome.2))
                        };
                        results.insert(user, proof);
                    }
                    drop(cache);
                    to_check = fallbacks;
                }
            }
        }
        check_ctx = Some(ctx);
        shared_comp = Some(comp);
    }
    for (key, user) in to_check {
        // a caller's deadline (kumosql_prover::deadline) that has passed stops the remaining
        // checks before they build their queries: each is "not proved", never a proof
        if kumosql_prover::deadline::expired() {
            results.insert(
                user.clone(),
                ProtectedProof::new(
                    &user,
                    "unknown",
                    format!(
                        "{}the time limit was reached before the table was checked",
                        kumosql_prover::deadline::TIMED_OUT_PREFIX
                    ),
                    Vec::new(),
                ),
            );
            continue;
        }
        let (ok, assumptions, why, admission) = match (&check_ctx, &shared_comp) {
            (Some(ctx), Some(comp)) => check_single_ctx(&setup, &state, ctx, comp, &key, None),
            _ => check(&setup, &state, Some(std::slice::from_ref(&key)), None),
        };
        let proof = if ok {
            let provenance = setup
                .provenance
                .borrow()
                .get(&key)
                .cloned()
                .unwrap_or_default();
            let record = proof_record(&setup, &state, &key, &provenance, &assumptions);
            ProtectedProof::new(&user, "proved", "proved equal to the original", assumptions)
                .with_provenance(provenance)
                .with_record(record)
                .with_admission(admission)
        } else {
            ProtectedProof::new(&user, "unknown", setup.label(&why), Vec::new())
                .with_admission(admission)
                .with_tie_checks(tie_checks(&setup, &state, &key, &why))
        };
        results.insert(user, proof);
    }
    Ok(results)
}

fn reaches(
    setup: &Setup,
    state: &BTreeMap<String, String>,
    key: &str,
    targets: &BTreeSet<String>,
) -> Option<String> {
    let mut todo = vec![key.to_string()];
    let mut seen = BTreeSet::new();
    while let Some(node) = todo.pop() {
        if !seen.insert(node.clone()) || !state.contains_key(&node) {
            continue;
        }
        if targets.contains(&node) {
            return Some(node);
        }
        todo.extend(setup.reads(&state[&node]));
    }
    None
}

/// Eval harness entry point: `{tables, protected, sources?, dialect?, incremental?, max_seconds?}`
/// to the new `{name: SQL}`.
pub fn minimize_case(case: &Value) -> Result<BTreeMap<String, String>, MinimizationError> {
    let tables: Vec<(String, String)> = case["tables"]
        .as_object()
        .ok_or_else(|| err("tables must be an object"))?
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string()))
        .collect();
    let protected: Vec<String> = case["protected"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let options = MinimizeOptions {
        sources: case
            .get("sources")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default(),
        dialect: case
            .get("dialect")
            .and_then(Value::as_str)
            .map(str::to_string),
        max_seconds: case
            .get("max_seconds")
            .and_then(Value::as_f64)
            .or(Some(60.0)),
        incremental: case
            .get("incremental")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        ..MinimizeOptions::default()
    };
    Ok(minimize_tables(&tables, &protected, &options)?.tables)
}

#[cfg(test)]
mod deadline_tests {
    use super::*;

    #[test]
    fn effective_timeout_clamps_to_remaining_deadline() {
        let mut setup = prepare(
            &[(
                "proj.ds.orders".to_string(),
                "SELECT id FROM proj.raw.items".to_string(),
            )],
            &["proj.ds.orders".to_string()],
            &MinimizeOptions {
                timeout: Some(std::time::Duration::from_secs(10)),
                ..MinimizeOptions::default()
            },
            &[],
        )
        .unwrap()
        .setup;
        let soon = Instant::now() + std::time::Duration::from_millis(50);
        let eff = effective_timeout(&setup, Some(soon)).unwrap();
        assert!(eff <= std::time::Duration::from_millis(60), "{eff:?}");
        assert_eq!(
            effective_timeout(&setup, None),
            Some(std::time::Duration::from_secs(10))
        );
        setup.timeout = None;
        let past = Instant::now();
        assert_eq!(
            effective_timeout(&setup, Some(past)),
            Some(std::time::Duration::ZERO)
        );
    }

    #[test]
    fn minimize_tables_stops_promptly_when_max_seconds_is_zero() {
        let input = vec![
            (
                "proj.ds.stage".to_string(),
                "SELECT id, amount FROM proj.raw.orders WHERE amount > 0".to_string(),
            ),
            (
                "proj.ds.report".to_string(),
                "SELECT id, amount FROM proj.ds.stage".to_string(),
            ),
        ];
        let options = MinimizeOptions {
            max_seconds: Some(0.0),
            ..MinimizeOptions::default()
        };
        let r = minimize_tables(&input, &["proj.ds.report".to_string()], &options).unwrap();
        assert_eq!(r.stopped, "time limit");
        assert!(r.moves.is_empty());
    }
}

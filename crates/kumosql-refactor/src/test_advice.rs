//! `suggest-tests`: which read-only warehouse checks unlock the most refactors.
//!
//! Many refactors KumoSQL finds stay **conditional** ([`crate::proof_tiers::Tier::Conditional`]):
//! two near-duplicate models are equal if a key is unique, a fold holds if a column is never
//! `NULL`, a stand-in's readers can move once its contract is confirmed. [`suggest_tests`]
//! collects every such candidate the project's producers report (near-duplicate model proofs,
//! near-duplicate supersets, repeated-CTE extractions, folds, supplied stand-in contracts and
//! discovered stand-in pairs), merges identical premises under a typed key
//! ([`premises::PremiseKey`]) so that a premise blocking many candidates is one check, and ranks
//! the checks by what one passing run would make possible ([`score`]).
//!
//! Each recommendation carries one read-only BigQuery `check_sql` (zero violations means it
//! passes) and, when one applies, a draft to save afterwards: a Dataform assertion, a
//! `kumosql/fd-contract/v1` or a `kumosql/stand-in/v1` document.
//!
//! # Guarantees
//!
//! * Nothing runs against a warehouse, nothing is written, nothing is cached.
//! * A recommendation is never admitted into a proof: a discovered stand-in is a hypothesis, and
//!   its draft says so. Admission is unchanged; the caller saves a contract and passes it (with
//!   `--admit data`) after the check passes.
//! * The time budget ([`Budget`], the `--max-seconds` deadline) is strict: every prover call
//!   stops at it, collectors stop at a unit boundary, and the result is then `partial` with unlock
//!   counts that are lower bounds. Output holds no timings; without `partial`, equal inputs give
//!   equal output.

pub mod collect;
pub mod premises;
pub mod score;

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use kumosql_contracts::stand_in::StandInContract;
use kumosql_pipeline::{Pipeline, SchemaFile};
use kumosql_prover::admission::AdmissionPolicy;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub use collect::{BlockedCandidate, CheckSpec, Collection, UnlockTarget};
pub use premises::PremiseKey;
pub use score::{GraphWeights, Recommendation, UnlockCounts, Unlocks};

/// What a recommendation checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecommendationKind {
    /// A key is unique in a table.
    UniquenessCheck,
    /// A column is never `NULL` (or never `NaN`).
    NotNullCheck,
    /// Rows stay in scope: a foreign key, or another premise with the prover's check.
    ScopeCheck,
    /// A functional dependency holds.
    FdCheck,
    /// Two tables hold the same rows (a supplied or a discovered stand-in).
    StandInCandidate,
    /// Two in-repo SQLX models that may compute overlapping base tables (unverified hypothesis).
    ModelOverlapCandidate,
}

impl RecommendationKind {
    pub const ALL: [RecommendationKind; 6] = [
        RecommendationKind::StandInCandidate,
        RecommendationKind::ModelOverlapCandidate,
        RecommendationKind::UniquenessCheck,
        RecommendationKind::NotNullCheck,
        RecommendationKind::FdCheck,
        RecommendationKind::ScopeCheck,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            RecommendationKind::UniquenessCheck => "uniqueness_check",
            RecommendationKind::NotNullCheck => "not_null_check",
            RecommendationKind::ScopeCheck => "scope_check",
            RecommendationKind::FdCheck => "fd_check",
            RecommendationKind::StandInCandidate => "stand_in_candidate",
            RecommendationKind::ModelOverlapCandidate => "model_overlap_candidate",
        }
    }

    pub fn parse(name: &str) -> Option<RecommendationKind> {
        Self::ALL.into_iter().find(|k| k.as_str() == name.trim())
    }
}

/// The collectors, in the order they run.
pub const COLLECTORS: &[&str] = &[
    "supplied_stand_ins",
    "model_overlap",
    "model_merges",
    "near_duplicate_supersets",
    "shared_models",
    "folds",
];

/// The wall-clock budget of a run: the same deadline `plan-refactor --max-seconds` uses
/// ([`crate::project_reduction::ReduceOptions::deadline`]), with the prover's deadline scope
/// installed for every call made under it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Budget {
    deadline: Option<Instant>,
}

impl Budget {
    /// No deadline.
    pub fn unlimited() -> Budget {
        Budget { deadline: None }
    }

    /// The deadline `deadline` (shared with an enclosing operation).
    pub fn until(deadline: Option<Instant>) -> Budget {
        Budget { deadline }
    }

    /// `seconds` from now; `None`, or a value that is not finite and positive, is no deadline.
    pub fn from_max_seconds(seconds: Option<f64>) -> Budget {
        Budget {
            deadline: seconds
                .filter(|s| s.is_finite() && *s > 0.0)
                .map(|s| Instant::now() + Duration::from_secs_f64(s.min(86_400.0))),
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// The time left; `None` without a deadline.
    pub fn remaining(&self) -> Option<Duration> {
        self.deadline
            .map(|d| d.saturating_duration_since(Instant::now()))
    }

    pub fn expired(&self) -> bool {
        self.remaining().is_some_and(|left| left.is_zero())
    }

    /// A prover call's limit: `per_call`, never more than what is left.
    pub fn prover_timeout(&self, per_call: Option<Duration>) -> Option<Duration> {
        let floor = Duration::from_millis(1);
        match (per_call, self.remaining()) {
            (Some(call), Some(left)) => Some(call.min(left).max(floor)),
            (None, Some(left)) => Some(left.max(floor)),
            (call, None) => call,
        }
    }

    /// A sub-budget ending after `share` of what is left (all of it without a deadline).
    pub fn phase(&self, share: f64) -> Budget {
        match (self.deadline, self.remaining()) {
            (Some(outer), Some(left)) => Budget {
                deadline: Some((Instant::now() + left.mul_f64(share.clamp(0.0, 1.0))).min(outer)),
            },
            _ => *self,
        }
    }

    /// Install the deadline for the prover calls made on this thread until the scope is dropped.
    pub fn scope(&self) -> kumosql_prover::deadline::Scope {
        kumosql_prover::deadline::scope(self.remaining())
    }
}

/// Caps on the work of one run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_pairs: usize,
    pub max_partners_per_root: usize,
    pub max_readers_per_root: usize,
    pub max_merge_proofs: usize,
    pub max_folds: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_pairs: 2_000,
            max_partners_per_root: 20,
            max_readers_per_root: 50,
            max_merge_proofs: 200,
            max_folds: 25,
        }
    }
}

/// Options of [`suggest_tests`].
#[derive(Clone)]
pub struct SuggestTestsOptions<'a> {
    /// Most recommendations returned (after ranking; `total` counts all). Default 20.
    pub top: usize,
    /// The kinds to return (default: every kind).
    pub kinds: BTreeSet<RecommendationKind>,
    /// The least confidence of a discovered stand-in (default 0.5).
    pub min_confidence: f64,
    /// Look for stand-in pairs among the root tables (default true).
    pub discover_stand_ins: bool,
    /// Supplied stand-in contracts: their pairs are not discovered again, and readers refused
    /// only for want of a passing check are ranked.
    pub stand_ins: &'a [StandInContract],
    /// The collectors to run (default: all of [`COLLECTORS`]).
    pub collectors: BTreeSet<String>,
    /// The smallest SELECT (in AST nodes) compared for near duplicates (default 12).
    pub min_nodes: usize,
    /// Each prover call's limit.
    pub timeout: Option<Duration>,
    /// The whole run's deadline.
    pub budget: Budget,
    /// Typed columns for stand-in discovery.
    pub schema: Option<&'a SchemaFile>,
    /// What a proof may rest on (default: unconditional proofs only, so declared facts show up
    /// as checks).
    pub admission: AdmissionPolicy,
    pub limits: Limits,
    /// A model's `--usage` consumers (name, read frequency).
    pub consumers: Option<&'a dyn Fn(&str) -> Vec<(String, f64)>>,
    /// A table's stored bytes (`--stats`).
    pub bytes: Option<&'a dyn Fn(&str) -> Option<u64>>,
}

impl Default for SuggestTestsOptions<'_> {
    fn default() -> Self {
        SuggestTestsOptions {
            top: 20,
            kinds: RecommendationKind::ALL.into_iter().collect(),
            min_confidence: 0.5,
            discover_stand_ins: true,
            stand_ins: &[],
            collectors: COLLECTORS.iter().map(|c| c.to_string()).collect(),
            min_nodes: 12,
            timeout: None,
            budget: Budget::unlimited(),
            schema: None,
            admission: AdmissionPolicy::default(),
            limits: Limits::default(),
            consumers: None,
            bytes: None,
        }
    }
}

/// The result of [`suggest_tests`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SuggestTests {
    /// Ranked, at most `top`.
    pub recommendations: Vec<Recommendation>,
    /// Every recommendation of the selected kinds, before `top`.
    pub total: usize,
    /// Premises no check can confirm: `{assumption, blocks}`.
    pub unverifiable: Vec<Value>,
    /// Flags and inputs candidates also need: `{unlocker, blocks}`.
    pub prerequisites: Vec<Value>,
    /// Per collector: candidates seen and conditional ones.
    pub collected: BTreeMap<String, Value>,
    pub skipped: BTreeMap<String, usize>,
    /// The time budget ran out: what was collected is ranked, and counts are lower bounds.
    pub partial: bool,
    pub notes: Vec<String>,
    /// Stand-in discovery's summary, when it ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stand_in_discovery: Option<Value>,
    /// Model-overlap discovery's summary, when it ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_overlap: Option<Value>,
}

/// The note every partial result carries.
pub const PARTIAL_NOTE: &str = "the time budget (--max-seconds) ran out: the ranking covers what was collected, and unlock counts are lower bounds";

fn equal_phase(budget: &Budget, remaining_phases: usize) -> Budget {
    if remaining_phases <= 1 {
        *budget
    } else {
        budget.phase(1.0 / remaining_phases as f64)
    }
}

/// Collect the blocked candidates of `pipeline` (`files` is its project text, needed for
/// repeated `WITH` tables and stand-in contracts; it may be empty).
///
/// Fast stand-in passes run first with bounded slices of the budget (supplied stand-ins up to
/// 20% when other work is enabled; stand-in discovery up to 35% when premise collectors are
/// enabled, or 100% otherwise) so premise collectors cannot starve `stand_in_discovery`. Unused
/// time flows immediately to the enabled premise collectors, which share what remains fairly.
/// Near-duplicate clusters are computed once and reused by `model_merges` and
/// `near_duplicate_supersets`, and merged outputs are ordered deterministically.
pub fn collect(
    pipeline: &Pipeline,
    files: &BTreeMap<String, String>,
    options: &SuggestTestsOptions<'_>,
) -> Collection {
    let _scope = options.budget.scope();
    let mut collection = Collection::default();
    let on = |name: &str| options.collectors.contains(name);
    let run_supplied = on("supplied_stand_ins");
    let run_overlap = on("model_overlap");
    let run_merges = on("model_merges");
    let run_supersets = on("near_duplicate_supersets");
    let run_shared = on("shared_models");
    let run_folds = on("folds");
    let run_discovery = options.discover_stand_ins;
    let premise_count = [run_merges, run_supersets, run_shared, run_folds]
        .into_iter()
        .filter(|&enabled| enabled)
        .count();

    if run_supplied {
        let phase = if (run_discovery || run_overlap || premise_count > 0)
            && !options.stand_ins.is_empty()
        {
            options.budget.phase(0.2)
        } else {
            options.budget
        };
        collect::supplied_stand_ins_with_budget(pipeline, files, options, &phase, &mut collection);
    }

    if run_discovery {
        let phase = if run_overlap || premise_count > 0 {
            options.budget.phase(0.35)
        } else {
            options.budget
        };
        collect::discovered_stand_ins(pipeline, options, &phase, &mut collection);
    }

    if run_overlap {
        let phase = if premise_count > 0 {
            options.budget.phase(0.35)
        } else {
            options.budget
        };
        collect::model_overlaps(pipeline, options, &phase, &mut collection);
    }

    let clusters = if (run_merges || run_supersets) && !options.budget.expired() {
        Some(collect::find_near_duplicate_clusters(
            pipeline,
            options.min_nodes,
        ))
    } else {
        None
    };

    let mut phases_left = premise_count;
    if run_merges {
        let phase = equal_phase(&options.budget, phases_left);
        phases_left -= 1;
        match &clusters {
            Some(clusters) => collect::model_merges_with_clusters(
                pipeline,
                clusters,
                options,
                &phase,
                &mut collection,
            ),
            None => collect::skip_collector_deadline(&mut collection, "model_merges", 1),
        }
    }
    if run_supersets {
        let phase = equal_phase(&options.budget, phases_left);
        phases_left -= 1;
        match &clusters {
            Some(clusters) => collect::near_supersets_with_clusters(
                pipeline,
                clusters,
                options,
                &phase,
                &mut collection,
            ),
            None => {
                collect::skip_collector_deadline(&mut collection, "near_duplicate_supersets", 1)
            }
        }
    }
    if run_shared {
        let phase = equal_phase(&options.budget, phases_left);
        phases_left -= 1;
        collect::shared_models(pipeline, files, options, &phase, &mut collection);
    }
    if run_folds {
        let phase = equal_phase(&options.budget, phases_left);
        collect::folds(pipeline, options, &phase, &mut collection);
    }
    if run_overlap && run_merges {
        collect::prune_subsumed_model_overlaps(pipeline, options, &options.budget, &mut collection);
    }

    collection.blocked.sort_by(|a, b| {
        a.target
            .cmp(&b.target)
            .then_with(|| a.checks.cmp(&b.checks))
            .then_with(|| a.unverifiable.cmp(&b.unverifiable))
            .then_with(|| a.prerequisites.cmp(&b.prerequisites))
    });
    if options.budget.expired() {
        collection.partial = true;
    }
    collection
}

/// Rank the checks of `collection`. See the module documentation.
pub fn rank(
    pipeline: &Pipeline,
    collection: Collection,
    options: &SuggestTestsOptions<'_>,
) -> SuggestTests {
    let graph = GraphWeights::new(pipeline, options.consumers, options.bytes);
    let (all, invalid) = score::recommendations(&collection, &graph);
    let mut skipped = collection.skipped.clone();
    if invalid > 0 {
        *skipped.entry("invalid_check_sql".into()).or_default() += invalid;
    }
    let selected: Vec<Recommendation> = all
        .into_iter()
        .filter(|r| options.kinds.contains(&r.kind))
        .collect();
    let total = selected.len();
    let mut notes = collection.notes.clone();
    if collection.partial {
        notes.push(PARTIAL_NOTE.into());
    }
    if options.bytes.is_some() && !graph.cost_weighted() {
        notes.push(
            "the cost statistics name no model of the project, so scores are not cost weighted"
                .into(),
        );
    }
    if selected
        .iter()
        .any(|r| r.kind == RecommendationKind::StandInCandidate)
    {
        notes.push(
            "a discovered stand-in is a hypothesis: run its check_sql in your own BigQuery project before saving draft_contract.document, then pass it with --stand-ins and --admit data"
                .into(),
        );
    }
    if selected
        .iter()
        .any(|r| r.kind == RecommendationKind::ModelOverlapCandidate)
    {
        notes.push(
            "a model overlap candidate is a hypothesis: run its check_sql in your own BigQuery project before consolidating models"
                .into(),
        );
    }
    SuggestTests {
        unverifiable: score::unverifiable(&collection, &graph),
        prerequisites: score::prerequisites(&collection, &graph),
        collected: collection
            .collected
            .iter()
            .map(|(k, c)| {
                (
                    k.clone(),
                    json!({"candidates": c.candidates, "conditional": c.conditional}),
                )
            })
            .collect(),
        recommendations: selected.into_iter().take(options.top.max(1)).collect(),
        total,
        skipped,
        partial: collection.partial,
        notes,
        stand_in_discovery: collection.discovery,
        model_overlap: collection.model_overlap,
    }
}

/// Rank the read-only checks that would unlock the most refactors of `pipeline`. Strictly
/// offline: nothing runs, nothing is written, and no recommendation is admitted into a proof.
pub fn suggest_tests(
    pipeline: &Pipeline,
    files: &BTreeMap<String, String>,
    options: &SuggestTestsOptions<'_>,
) -> SuggestTests {
    let collection = collect(pipeline, files, options);
    rank(pipeline, collection, options)
}

/// [`suggest_tests`] for `plan-refactor --suggest-tests`: the same collectors on the original
/// project, plus the stand-in moves the plan's stand-in stage refused only for want of a passing
/// check (its `stand_in_checks`), as plan-stage targets.
pub fn suggest_tests_for_plan(
    pipeline: &Pipeline,
    files: &BTreeMap<String, String>,
    stand_in_checks: &[Value],
    options: &SuggestTestsOptions<'_>,
) -> SuggestTests {
    let mut collection = if options.budget.expired() {
        Collection {
            partial: true,
            ..Collection::default()
        }
    } else {
        collect(pipeline, files, options)
    };
    collect::plan_stand_in_stage(stand_in_checks, options.stand_ins, &mut collection);
    rank(pipeline, collection, options)
}

#[cfg(test)]
mod tests {
    use super::collect::{BlockedCandidate, CheckSpec, Collection, UnlockTarget};
    use super::*;
    use crate::proof_tiers::Unlocker;

    fn spec(key: &PremiseKey) -> CheckSpec {
        CheckSpec {
            kind: key.kind(),
            premise: Some(key.clone()),
            title: key.title(),
            check_sql: key.check_sql().unwrap(),
            confidence: 1.0,
            producers: BTreeSet::from(["model_merges"]),
            parsed: "typed",
            stand_in: None,
            model_overlap: None,
            tables: 1,
        }
    }

    fn unique(table: &str, cols: &[&str]) -> PremiseKey {
        PremiseKey::Unique {
            table: table.into(),
            columns: cols.iter().map(|c| c.to_string()).collect(),
        }
    }

    fn merge(a: &str, b: &str, checks: &[&PremiseKey]) -> BlockedCandidate {
        BlockedCandidate {
            target: UnlockTarget::NearDuplicateMerge {
                models: [a.into(), b.into()],
            },
            checks: checks.iter().map(|k| k.canonical()).collect(),
            unverifiable: Vec::new(),
            prerequisites: Vec::new(),
        }
    }

    fn collection(keys: &[&PremiseKey], blocked: Vec<BlockedCandidate>) -> Collection {
        Collection {
            specs: keys.iter().map(|k| (k.canonical(), spec(k))).collect(),
            blocked,
            ..Collection::default()
        }
    }

    fn pipeline() -> Pipeline {
        Pipeline::from_queries(Vec::<(String, String)>::new(), None)
    }

    #[test]
    fn a_premise_blocking_three_merges_ranks_above_one_blocking_one() {
        let p1 = unique("p.raw.orders", &["id"]);
        let p2 = unique("p.raw.refunds", &["id"]);
        let blocked = vec![
            merge("d.a1", "d.b1", &[&p2]),
            merge("d.a2", "d.b2", &[&p1]),
            merge("d.a3", "d.b3", &[&p1]),
            merge("d.a4", "d.b4", &[&p1]),
        ];
        let out = rank(
            &pipeline(),
            collection(&[&p1, &p2], blocked),
            &SuggestTestsOptions::default(),
        );
        assert_eq!(out.total, 2);
        assert_eq!(out.recommendations[0].premise.as_ref(), Some(&p1));
        assert_eq!(
            out.recommendations[0]
                .unlocks
                .sole_blocker
                .near_duplicate_merges,
            3
        );
        assert_eq!(out.recommendations[0].unlocks.sole_blocker.models, 6);
        assert_eq!(
            out.recommendations[1]
                .unlocks
                .sole_blocker
                .near_duplicate_merges,
            1
        );
        assert!(out.recommendations[0].score > out.recommendations[1].score);
        assert!(out.recommendations[0].id.starts_with("t-"));
    }

    #[test]
    fn a_candidate_needing_two_premises_splits_its_credit() {
        let p1 = unique("t", &["a"]);
        let p3 = unique("u", &["b"]);
        let blocked = vec![merge("d.a", "d.b", &[&p1, &p3])];
        let out = rank(
            &pipeline(),
            collection(&[&p1, &p3], blocked),
            &SuggestTestsOptions::default(),
        );
        assert_eq!(out.recommendations.len(), 2);
        for r in &out.recommendations {
            assert_eq!(r.unlocks.contributes.near_duplicate_merges, 1);
            assert_eq!(r.unlocks.sole_blocker.near_duplicate_merges, 0);
            assert_eq!(r.score, 0.5);
            assert_eq!(
                r.unlocks.targets[0]["other_premises"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
        }
    }

    #[test]
    fn flags_are_listed_and_do_not_split_credit() {
        let p1 = unique("t", &["a"]);
        let mut m = merge("d.a", "d.b", &[&p1]);
        m.prerequisites = vec![Unlocker::flag(crate::proof_tiers::FLAG_AUTHORIZED_FACTS)];
        let out = rank(
            &pipeline(),
            collection(&[&p1], vec![m]),
            &SuggestTestsOptions::default(),
        );
        assert_eq!(out.recommendations[0].score, 1.0);
        assert_eq!(out.prerequisites.len(), 1);
        assert_eq!(out.prerequisites[0]["blocks"]["near_duplicate_merges"], 1);
    }

    #[test]
    fn top_truncates_after_ranking_and_kinds_filter() {
        let p1 = unique("t", &["a"]);
        let p2 = PremiseKey::NotNull {
            table: "t".into(),
            column: "a".into(),
        };
        let blocked = vec![merge("d.a", "d.b", &[&p1]), merge("d.c", "d.d", &[&p2])];
        let options = SuggestTestsOptions {
            top: 1,
            ..SuggestTestsOptions::default()
        };
        let out = rank(
            &pipeline(),
            collection(&[&p1, &p2], blocked.clone()),
            &options,
        );
        assert_eq!((out.recommendations.len(), out.total), (1, 2));
        let options = SuggestTestsOptions {
            kinds: BTreeSet::from([RecommendationKind::NotNullCheck]),
            ..SuggestTestsOptions::default()
        };
        let out = rank(&pipeline(), collection(&[&p1, &p2], blocked), &options);
        assert_eq!(out.total, 1);
        assert_eq!(
            out.recommendations[0].kind,
            RecommendationKind::NotNullCheck
        );
    }

    #[test]
    fn usage_weighting_breaks_an_otherwise_equal_tie() {
        let p1 = unique("t", &["a"]);
        let p2 = unique("u", &["a"]);
        let blocked = vec![merge("d.a", "d.b", &[&p1]), merge("d.c", "d.d", &[&p2])];
        let consumers = |model: &str| -> Vec<(String, f64)> {
            if model == "d.c" {
                vec![("dashboard".into(), 10.0)]
            } else {
                Vec::new()
            }
        };
        let options = SuggestTestsOptions {
            consumers: Some(&consumers),
            ..SuggestTestsOptions::default()
        };
        let out = rank(&pipeline(), collection(&[&p1, &p2], blocked), &options);
        assert_eq!(out.recommendations[0].premise.as_ref(), Some(&p2));
        assert_eq!(out.recommendations[0].unlocks.sole_blocker.consumers, 1);
        assert_eq!(
            out.recommendations[0].score_breakdown["usage_weighted"],
            true
        );
    }

    #[test]
    fn a_unique_key_also_unlocks_its_supersets() {
        let id = unique("t", &["id"]);
        let id_day = unique("t", &["day", "id"]);
        let blocked = vec![merge("d.a", "d.b", &[&id]), merge("d.c", "d.d", &[&id_day])];
        let out = rank(
            &pipeline(),
            collection(&[&id, &id_day], blocked),
            &SuggestTestsOptions::default(),
        );
        let first = &out.recommendations[0];
        assert_eq!(first.premise.as_ref(), Some(&id));
        assert_eq!(
            first
                .unlocks
                .also_unlocks_via_implication
                .as_ref()
                .unwrap()
                .near_duplicate_merges,
            1
        );
        assert_eq!(first.unlocks.sole_blocker.near_duplicate_merges, 1);
    }

    #[test]
    fn ranking_is_deterministic_under_shuffled_input() {
        let keys: Vec<PremiseKey> = (0..6).map(|i| unique(&format!("t{i}"), &["k"])).collect();
        let mut blocked: Vec<BlockedCandidate> = (0..6)
            .flat_map(|i| (0..=i % 3).map(move |j| (i, j)))
            .map(|(i, j)| merge(&format!("d.a{i}{j}"), &format!("d.b{i}{j}"), &[&keys[i]]))
            .collect();
        let refs: Vec<&PremiseKey> = keys.iter().collect();
        let first = rank(
            &pipeline(),
            collection(&refs, blocked.clone()),
            &SuggestTestsOptions::default(),
        );
        blocked.reverse();
        let second = rank(
            &pipeline(),
            collection(&refs, blocked),
            &SuggestTestsOptions::default(),
        );
        assert_eq!(
            serde_json::to_string(&first.recommendations).unwrap(),
            serde_json::to_string(&second.recommendations).unwrap()
        );
    }

    #[test]
    fn an_expired_budget_marks_the_result_partial() {
        let budget = Budget::until(Some(Instant::now()));
        assert!(budget.expired());
        assert_eq!(
            budget.prover_timeout(Some(Duration::from_secs(5))),
            Some(Duration::from_millis(1))
        );
        let pipeline = Pipeline::from_queries(
            [
                (
                    "d.a",
                    "SELECT DISTINCT id, amount FROM raw.orders WHERE region = 'east'",
                ),
                (
                    "d.b",
                    "SELECT id, amount FROM raw.orders WHERE region = 'east'",
                ),
            ],
            None,
        );
        let options = SuggestTestsOptions {
            budget,
            ..SuggestTestsOptions::default()
        };
        let out = suggest_tests(&pipeline, &BTreeMap::new(), &options);
        assert!(out.partial);
        assert!(out.notes.iter().any(|n| n == PARTIAL_NOTE));
        assert!(Budget::from_max_seconds(Some(f64::NAN))
            .deadline()
            .is_none());
        assert!(Budget::unlimited().prover_timeout(None).is_none());
    }

    #[test]
    fn kinds_parse_by_their_wire_names() {
        for kind in RecommendationKind::ALL {
            assert_eq!(RecommendationKind::parse(kind.as_str()), Some(kind));
            assert_eq!(serde_json::to_value(kind).unwrap(), kind.as_str());
        }
        assert_eq!(RecommendationKind::parse("bogus"), None);
    }

    #[test]
    fn fd_check_emits_readonly_sql_and_valid_fd_contract_draft() {
        let fd = PremiseKey::Fd {
            table: "p.raw.customers".into(),
            determinant: vec!["id".into()],
            dependents: vec!["tier".into()],
            sql_matching: true,
        };
        let blocked = vec![merge("d.a", "d.b", &[&fd])];
        let out = rank(
            &pipeline(),
            collection(&[&fd], blocked),
            &SuggestTestsOptions::default(),
        );
        assert_eq!(out.total, 1);
        let rec = &out.recommendations[0];
        assert_eq!(rec.kind, RecommendationKind::FdCheck);
        assert!(kumosql_sql::validate_generated_readonly_query(&rec.check_sql).is_ok());
        let draft = rec.draft_contract.as_ref().unwrap();
        assert_eq!(draft["format"], "fd_contract");
        assert_eq!(draft["schema"], "kumosql/fd-contract/v1");
        let parsed = kumosql_contracts::fd::FdContract::from_json(
            &serde_json::to_string(&draft["document"]).unwrap(),
        )
        .unwrap();
        parsed.validate().unwrap();
    }

    fn parallel_synthetic_project() -> (Pipeline, BTreeMap<String, String>) {
        let mut files = BTreeMap::new();
        files.insert(
            "workflow_settings.yaml".into(),
            "defaultProject: p\ndefaultDataset: d\n".into(),
        );
        files.insert(
            "definitions/sources/legacy_orders.sqlx".into(),
            "config { type: \"declaration\", schema: \"legacy_raw\", name: \"orders\", columns: { id: \"INT64\", k: \"INT64\", region: \"STRING\", amount: \"INT64\" } }\n".into(),
        );
        files.insert(
            "definitions/sources/curated_orders.sqlx".into(),
            "config { type: \"declaration\", schema: \"curated_raw\", name: \"orders\", columns: { id: \"INT64\", k: \"INT64\", region: \"STRING\", amount: \"INT64\", channel: \"STRING\" } }\n".into(),
        );
        files.insert(
            "definitions/sources/dim.sqlx".into(),
            "config { type: \"declaration\", schema: \"raw\", name: \"dim\", columns: { k: \"INT64\", name: \"STRING\" } }\n".into(),
        );
        for (i, region) in ["east", "west", "north", "south", "central", "metro"]
            .into_iter()
            .enumerate()
        {
            files.insert(
                format!("definitions/m_{i}_a.sqlx"),
                format!(
                    "config {{ type: \"table\" }}\nWITH base AS (SELECT o.id, o.k, o.amount FROM ${{ref(\"legacy_raw\", \"orders\")}} AS o WHERE o.region = '{region}')\nSELECT b.id, b.amount FROM base AS b LEFT JOIN ${{ref(\"raw\", \"dim\")}} AS d ON b.k = d.k\n"
                ),
            );
            files.insert(
                format!("definitions/m_{i}_b.sqlx"),
                format!(
                    "config {{ type: \"table\" }}\nWITH base AS (SELECT o.id, o.k, o.amount FROM ${{ref(\"curated_raw\", \"orders\")}} AS o WHERE o.region = '{region}')\nSELECT b.id, b.amount FROM base AS b LEFT JOIN ${{ref(\"raw\", \"dim\")}} AS d ON b.k = d.k AND d.name IS NOT NULL\n"
                ),
            );
        }
        // Single-reader chains for folds collector
        files.insert(
            "definitions/chain_stage.sqlx".into(),
            "config { type: \"table\" }\nSELECT id, amount FROM ${ref(\"legacy_raw\", \"orders\")} WHERE amount > 0\n".into(),
        );
        files.insert(
            "definitions/chain_final.sqlx".into(),
            "config { type: \"table\" }\nSELECT id, amount * 2 AS doubled FROM ${ref(\"chain_stage\")}\n".into(),
        );
        let pipeline = kumosql_pipeline::loader::load_from_files(&files, None).unwrap();
        (pipeline, files)
    }

    #[test]
    fn parallel_collection_is_byte_identical_across_runs() {
        let (pipeline, files) = parallel_synthetic_project();
        let options = SuggestTestsOptions {
            min_nodes: 4,
            ..SuggestTestsOptions::default()
        };
        let baseline = serde_json::to_string(&suggest_tests(&pipeline, &files, &options)).unwrap();
        for _ in 0..3 {
            let next = suggest_tests(&pipeline, &files, &options);
            assert!(!next.partial);
            assert_eq!(serde_json::to_string(&next).unwrap(), baseline);
        }
    }

    #[test]
    fn stand_in_discovery_is_not_starved_under_tight_budget() {
        let (pipeline, files) = parallel_synthetic_project();
        let options = SuggestTestsOptions {
            min_nodes: 4,
            // 1.0s gives stand_in_discovery a 350ms slice before premise collectors run,
            // avoiding debug-mode CI timing flakes while still verifying non-starvation.
            budget: Budget::from_max_seconds(Some(1.0)),
            ..SuggestTestsOptions::default()
        };
        let out = suggest_tests(&pipeline, &files, &options);
        let discovery = out
            .stand_in_discovery
            .as_ref()
            .expect("stand_in_discovery summary present");
        let pairs_compared = discovery["pairs_compared"].as_u64().unwrap_or(0);
        assert!(
            pairs_compared > 0,
            "stand_in_discovery was starved: {discovery}"
        );
    }

    #[test]
    fn shared_clusters_match_standalone_collectors_and_expired_plan_skips() {
        let (pipeline, files) = parallel_synthetic_project();
        let options = SuggestTestsOptions {
            min_nodes: 4,
            ..SuggestTestsOptions::default()
        };
        let clusters = collect::find_near_duplicate_clusters(&pipeline, options.min_nodes);

        let mut direct = Collection::default();
        collect::model_merges(&pipeline, &options, &Budget::unlimited(), &mut direct);
        collect::near_supersets(&pipeline, &options, &Budget::unlimited(), &mut direct);

        let mut shared = Collection::default();
        collect::model_merges_with_clusters(
            &pipeline,
            &clusters,
            &options,
            &Budget::unlimited(),
            &mut shared,
        );
        collect::near_supersets_with_clusters(
            &pipeline,
            &clusters,
            &options,
            &Budget::unlimited(),
            &mut shared,
        );
        assert_eq!(direct, shared);

        let expired = SuggestTestsOptions {
            budget: Budget::until(Some(Instant::now())),
            ..options
        };
        let plan_out = suggest_tests_for_plan(&pipeline, &files, &[], &expired);
        assert!(plan_out.partial);
        assert_eq!(
            plan_out
                .collected
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["plan_stages"]
        );
        assert!(plan_out.notes.iter().any(|n| n == PARTIAL_NOTE));
    }

    #[test]
    fn phase_and_equal_phase_never_exceed_outer_deadline() {
        let outer = Budget::from_max_seconds(Some(10.0));
        let outer_deadline = outer.deadline().unwrap();
        for share in [0.0, 0.2, 0.35, 0.7, 1.0, 2.0] {
            let sub = outer.phase(share);
            assert!(sub.deadline().unwrap() <= outer_deadline);
        }
        assert_eq!(equal_phase(&outer, 1), outer);
        assert!(equal_phase(&outer, 4).deadline().unwrap() <= outer_deadline);
        assert_eq!(equal_phase(&Budget::unlimited(), 4), Budget::unlimited());
    }
}

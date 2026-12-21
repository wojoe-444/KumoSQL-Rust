//! Collectors: every candidate refactor that a data check could settle, with what blocks it.
//!
//! Each collector runs a producer KumoSQL already has (near-duplicate model proofs, near-duplicate
//! supersets, repeated-CTE extractions, folds, stand-in contracts, stand-in discovery), keeps the
//! candidates that are conditional, and records each as a [`BlockedCandidate`] over the checks it
//! needs. Checks are merged by key ([`Collection::specs`]): one premise that blocks many
//! candidates is one entry.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_analysis::model_overlap::{
    discover_model_overlaps, ModelOverlapCandidate, ModelOverlapOptions,
};
use kumosql_analysis::stand_in_discovery::{
    discover_stand_ins, draft_stand_in_contract, symmetric_difference_sql, DiscoveryOptions,
    StandInCandidate,
};
use kumosql_contracts::stand_in::StandInContract;
use kumosql_pipeline::Pipeline;
use kumosql_prover::admission::{Discharge, PremiseKind};
use kumosql_prover::smt::{Condition, ConditionKind};
use serde_json::{json, Value};

use super::premises::{parse_condition, parse_declared, parse_declared_fd, PremiseKey};
use super::{Budget, RecommendationKind, SuggestTestsOptions};
use crate::pipeline_equivalence::{prove_models, ProofDecision, ProveModelsOptions};
use crate::proof_tiers::{normalize_unlockers, unlockers_from_decisions, Tier, Unlocker};

/// What one passing check (or set of checks) would make possible.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum UnlockTarget {
    /// Two near-duplicate models proved equal: one can read the other.
    NearDuplicateMerge { models: [String; 2] },
    /// A repeated `WITH` table extracted into a shared model read by `sites`.
    SharedModelExtraction { group: String, sites: Vec<String> },
    /// A near-duplicate cluster served by one shared superset model.
    NearDuplicateSuperset { group: String, callers: Vec<String> },
    /// `folded` folded into `target` (consolidate).
    Fold { target: String, folded: Vec<String> },
    /// The readers of a stand-in moved onto its canonical table under `contract`.
    StandInReplacement {
        contract: String,
        readers: Vec<String>,
    },
    /// Two readers that become twins once the stand-in is replaced.
    TwinMerge { models: [String; 2] },
    /// Two overlapping SQLX base models consolidated into one shared model.
    ModelOverlapConsolidation { models: [String; 2] },
    /// A `plan-refactor` stage's moves.
    PlanStage { stage: String, models: Vec<String> },
}

impl UnlockTarget {
    pub fn type_str(&self) -> &'static str {
        match self {
            UnlockTarget::NearDuplicateMerge { .. } => "near_duplicate_merge",
            UnlockTarget::SharedModelExtraction { .. } => "shared_model_extraction",
            UnlockTarget::NearDuplicateSuperset { .. } => "near_duplicate_superset",
            UnlockTarget::Fold { .. } => "fold",
            UnlockTarget::StandInReplacement { .. } => "stand_in_replacement",
            UnlockTarget::TwinMerge { .. } => "twin_merge",
            UnlockTarget::ModelOverlapConsolidation { .. } => "model_overlap_consolidation",
            UnlockTarget::PlanStage { .. } => "plan_stage",
        }
    }

    /// The target's id: a group id, `fold:<target>`, a contract id, or `a|b`.
    pub fn id(&self) -> String {
        match self {
            UnlockTarget::NearDuplicateMerge { models }
            | UnlockTarget::TwinMerge { models }
            | UnlockTarget::ModelOverlapConsolidation { models } => {
                format!("{}|{}", models[0], models[1])
            }
            UnlockTarget::SharedModelExtraction { group, .. }
            | UnlockTarget::NearDuplicateSuperset { group, .. } => group.clone(),
            UnlockTarget::Fold { target, .. } => format!("fold:{target}"),
            UnlockTarget::StandInReplacement { contract, .. } => contract.clone(),
            UnlockTarget::PlanStage { stage, models } => {
                format!("{stage}:{}", models.join(","))
            }
        }
    }

    /// The models the move removes or rewrites, sorted.
    pub fn models(&self) -> Vec<String> {
        let mut out: Vec<String> = match self {
            UnlockTarget::NearDuplicateMerge { models }
            | UnlockTarget::TwinMerge { models }
            | UnlockTarget::ModelOverlapConsolidation { models } => models.to_vec(),
            UnlockTarget::SharedModelExtraction { sites, .. } => sites.clone(),
            UnlockTarget::NearDuplicateSuperset { callers, .. } => callers.clone(),
            UnlockTarget::Fold { target, folded } => {
                let mut m = folded.clone();
                m.push(target.clone());
                m
            }
            UnlockTarget::StandInReplacement { readers, .. } => readers.clone(),
            UnlockTarget::PlanStage { models, .. } => models.clone(),
        };
        out.sort();
        out.dedup();
        out
    }
}

/// One candidate refactor that stays conditional, and what would settle it.
#[derive(Debug, Clone, PartialEq)]
pub struct BlockedCandidate {
    pub target: UnlockTarget,
    /// The keys of the checks it needs ([`Collection::specs`]), sorted.
    pub checks: Vec<String>,
    /// Premises no check can confirm (no SQL), by text.
    pub unverifiable: Vec<String>,
    /// Flags and inputs it also needs: listed, never ranked.
    pub prerequisites: Vec<Unlocker>,
}

/// Where a stand-in recommendation came from.
#[derive(Debug, Clone, PartialEq)]
pub enum StandInOrigin {
    Discovered(Box<StandInCandidate>),
    Supplied(Box<StandInContract>),
}

/// One check, merged across every producer that needs it.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckSpec {
    pub kind: RecommendationKind,
    pub premise: Option<PremiseKey>,
    pub title: String,
    pub check_sql: String,
    /// 1 for a premise (the proof is exact given it); the discovery confidence for a stand-in.
    pub confidence: f64,
    pub producers: BTreeSet<&'static str>,
    /// How the key was obtained: `typed`, `round_trip`, `declared_fact` or `opaque`.
    pub parsed: &'static str,
    pub stand_in: Option<StandInOrigin>,
    pub model_overlap: Option<Box<ModelOverlapCandidate>>,
    /// The tables the check reads.
    pub tables: usize,
}

/// Counts of one collector.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Collected {
    pub candidates: usize,
    pub conditional: usize,
}

/// Everything the collectors found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Collection {
    pub specs: BTreeMap<String, CheckSpec>,
    pub blocked: Vec<BlockedCandidate>,
    pub collected: BTreeMap<String, Collected>,
    pub skipped: BTreeMap<String, usize>,
    pub notes: Vec<String>,
    /// The time budget cut some collector short.
    pub partial: bool,
    /// The summary of stand-in discovery, when it ran.
    pub discovery: Option<Value>,
    /// The summary of model-overlap discovery, when it ran.
    pub model_overlap: Option<Value>,
    /// Model pairs `(min, max)` already proved unconditionally equal or conditionally merged by
    /// `model_merges`, so `model_overlap` never emits a redundant hypothesis for them.
    pub proved_or_merged_pairs: BTreeSet<(String, String)>,
}

impl Collection {
    pub fn skip(&mut self, reason: &str, n: usize) {
        if n > 0 {
            *self.skipped.entry(reason.to_string()).or_default() += n;
        }
    }

    fn count(&mut self, collector: &str, conditional: bool) {
        let entry = self.collected.entry(collector.to_string()).or_default();
        entry.candidates += 1;
        if conditional {
            entry.conditional += 1;
        }
    }

    fn touch(&mut self, collector: &str) {
        self.collected.entry(collector.to_string()).or_default();
    }

    /// Register the check of `key` for `producer`; returns its spec key.
    fn premise(
        &mut self,
        key: PremiseKey,
        producer: &'static str,
        parsed: &'static str,
    ) -> Option<String> {
        let check_sql = key.check_sql()?;
        let id = key.canonical();
        let spec = self.specs.entry(id.clone()).or_insert_with(|| CheckSpec {
            kind: key.kind(),
            title: key.title(),
            tables: key.tables(),
            premise: Some(key.clone()),
            check_sql,
            confidence: 1.0,
            producers: BTreeSet::new(),
            parsed,
            stand_in: None,
            model_overlap: None,
        });
        spec.producers.insert(producer);
        // the strongest evidence of how the key was read wins
        if rank_parsed(parsed) < rank_parsed(spec.parsed) {
            spec.parsed = parsed;
        }
        Some(id)
    }

    /// Record `target`, blocked by `conditions` (typed), `unlockers` and the declared facts
    /// `decisions` rest on.
    fn block(
        &mut self,
        target: UnlockTarget,
        conditions: &[Condition],
        unlockers: &[Unlocker],
        decisions: &[ProofDecision],
        producer: &'static str,
        resolve: &dyn Fn(&str) -> String,
    ) -> bool {
        let mut checks: BTreeSet<String> = BTreeSet::new();
        let mut unverifiable: BTreeSet<String> = BTreeSet::new();
        let mut prerequisites: Vec<Unlocker> = Vec::new();
        let mut typed_texts: BTreeSet<String> = BTreeSet::new();
        for condition in conditions {
            typed_texts.insert(condition.text.clone());
            let key = PremiseKey::from_condition(condition, resolve);
            if let Some(id) = self.premise(key, producer, "typed") {
                checks.insert(id);
            }
        }
        for unlocker in normalize_unlockers(unlockers.to_vec()) {
            match &unlocker {
                Unlocker::Assumption {
                    assumption,
                    check_sql,
                } => {
                    if typed_texts.contains(assumption) {
                        continue;
                    }
                    let id = match parse_condition(assumption, check_sql) {
                        Some(c) => self.premise(
                            PremiseKey::from_condition(&c, resolve),
                            producer,
                            "round_trip",
                        ),
                        None if !check_sql.trim().is_empty() => self.premise(
                            PremiseKey::opaque(assumption, check_sql),
                            producer,
                            "opaque",
                        ),
                        None => None,
                    };
                    match id {
                        Some(id) => {
                            checks.insert(id);
                        }
                        None => {
                            unverifiable.insert(assumption.clone());
                        }
                    }
                }
                _ => prerequisites.push(unlocker.clone()),
            }
        }
        // a declared fact the proof consumed becomes a concrete data check too
        for decision in decisions {
            for premise in &decision.premises {
                if premise.discharge != Discharge::External
                    || premise.kind != PremiseKind::DeclaredFact
                {
                    continue;
                }
                let key = parse_declared(&premise.text)
                    .map(|c| PremiseKey::from_condition(&c, resolve))
                    .or_else(|| parse_declared_fd(&premise.text, resolve));
                if let Some(id) = key.and_then(|k| self.premise(k, producer, "declared_fact")) {
                    checks.insert(id);
                }
            }
        }
        if checks.is_empty() {
            return false;
        }
        prerequisites.sort();
        prerequisites.dedup();
        self.blocked.push(BlockedCandidate {
            target,
            checks: checks.into_iter().collect(),
            unverifiable: unverifiable.into_iter().collect(),
            prerequisites,
        });
        true
    }
}

fn rank_parsed(parsed: &str) -> u8 {
    match parsed {
        "typed" => 0,
        "round_trip" => 1,
        "declared_fact" => 2,
        _ => 3,
    }
}

/// A condition from its JSON form (as [`crate::pipeline_equivalence::PipelineResult::conditions`]
/// carries it), rebuilt by the prover's constructor so its text and check are the prover's.
pub fn condition_from_json(value: &Value) -> Option<Condition> {
    let table = value.get("table")?.as_str()?;
    let strings = |field: &str| -> Vec<String> {
        value
            .get(field)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let columns = strings("columns");
    let condition = match value.get("kind")?.as_str()? {
        "unique" => Condition::unique(table, &columns),
        "not_null" => Condition::not_null(table, columns.first()?),
        "not_nan" => Condition::not_nan(table, columns.first()?),
        "foreign_key" => Condition::foreign_key(
            table,
            &columns,
            value.get("parent")?.as_str()?,
            &strings("parent_columns"),
        ),
        _ => return None,
    };
    let text = value.get("text").and_then(Value::as_str).unwrap_or("");
    (condition.text == text
        && !matches!(condition.kind, ConditionKind::ForeignKey if columns.is_empty()))
    .then_some(condition)
}

fn resolver(pipeline: &Pipeline) -> impl Fn(&str) -> String + '_ {
    move |name: &str| {
        pipeline
            .resolve(name)
            .unwrap_or_else(|| name.to_lowercase())
    }
}

/// Stop a collector at a unit boundary once its phase is over.
fn out_of_time(budget: &Budget, collection: &mut Collection, collector: &str, left: usize) -> bool {
    if !budget.expired() {
        return false;
    }
    skip_collector_deadline(collection, collector, left);
    true
}

pub(crate) fn skip_collector_deadline(collection: &mut Collection, collector: &str, left: usize) {
    collection.touch(collector);
    collection.partial = true;
    collection.skip(&format!("{collector}_deadline"), left.max(1));
}

pub(crate) fn find_near_duplicate_clusters(
    pipeline: &Pipeline,
    min_nodes: usize,
) -> Vec<kumosql_analysis::duplicates::NearDuplicateCluster> {
    kumosql_analysis::duplicates::find_near_duplicates(
        pipeline.parsed_queries(),
        &kumosql_analysis::duplicates::NearOptions {
            min_nodes,
            threshold: 0.7,
            seed: 1,
            ..Default::default()
        },
    )
}

/// Evaluate `f` across `items` in parallel with exact input-index order using
/// [`kumosql_core::parallel::par_map_balanced`], installing `budget.scope()` on every worker
/// thread and returning `None` for items skipped once `budget.expired()` triggers. Falls back to
/// sequential execution when a deterministic prover work budget is active.
fn par_map_budgeted<T, R, F>(items: &[T], budget: &Budget, f: F) -> Vec<Option<R>>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync,
{
    let run = |item: &T| {
        if budget.expired() {
            return None;
        }
        let _scope = budget.scope();
        Some(f(item))
    };
    if kumosql_prover::work::remaining().is_none() {
        kumosql_core::parallel::par_map_balanced(items, 1, run)
    } else {
        items.iter().map(run).collect()
    }
}

// ---------------------------------------------------------------------------------- model merges

/// Near-duplicate models whose equality a premise would prove.
pub fn model_merges(
    pipeline: &Pipeline,
    options: &SuggestTestsOptions<'_>,
    budget: &Budget,
    collection: &mut Collection,
) {
    if out_of_time(budget, collection, "model_merges", 1) {
        return;
    }
    let clusters = find_near_duplicate_clusters(pipeline, options.min_nodes);
    model_merges_with_clusters(pipeline, &clusters, options, budget, collection);
}

pub(crate) fn model_merges_with_clusters(
    pipeline: &Pipeline,
    clusters: &[kumosql_analysis::duplicates::NearDuplicateCluster],
    options: &SuggestTestsOptions<'_>,
    budget: &Budget,
    collection: &mut Collection,
) {
    const COLLECTOR: &str = "model_merges";
    const MAX_PAIRS_PER_CLUSTER: usize = 15;
    collection.touch(COLLECTOR);
    if out_of_time(budget, collection, COLLECTOR, clusters.len()) {
        return;
    }
    let resolve = resolver(pipeline);
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    for cluster in clusters {
        // whole models only, each with its similarity to the representative
        let mut members: Vec<(f64, String)> = Vec::new();
        for variant in &cluster.variants {
            for (model, location) in &variant.occurrences {
                if location == "query" && pipeline.models.contains_key(model) {
                    members.push((variant.similarity, model.clone()));
                }
            }
        }
        members.sort_by(|a, b| a.1.cmp(&b.1));
        members.dedup_by(|a, b| a.1 == b.1);
        let mut local: Vec<(f64, String, String)> = Vec::new();
        for i in 0..members.len() {
            for j in i + 1..members.len() {
                let sim = members[i].0.min(members[j].0);
                local.push((sim, members[i].1.clone(), members[j].1.clone()));
            }
        }
        local.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
        if local.len() > MAX_PAIRS_PER_CLUSTER {
            collection.skip(
                "model_merges_cluster_cap",
                local.len() - MAX_PAIRS_PER_CLUSTER,
            );
        }
        for (_, a, b) in local.into_iter().take(MAX_PAIRS_PER_CLUSTER) {
            if seen.insert((a.clone(), b.clone())) {
                pairs.push((a, b));
            }
        }
    }
    if pairs.len() > options.limits.max_merge_proofs {
        collection.skip(
            "model_merges_cap",
            pairs.len() - options.limits.max_merge_proofs,
        );
        pairs.truncate(options.limits.max_merge_proofs);
    }
    if out_of_time(budget, collection, COLLECTOR, pairs.len()) {
        return;
    }
    let per_call_timeout = options.timeout;
    let admission = options.admission;
    let results = par_map_budgeted(&pairs, budget, |(a, b)| {
        let prove = ProveModelsOptions {
            conditional: true,
            timeout: budget.prover_timeout(per_call_timeout),
            admission,
            ..ProveModelsOptions::default()
        };
        prove_models(pipeline, a, b, &prove)
    });
    let mut skipped_deadline = 0usize;
    let mut unreadable = 0usize;
    for ((a, b), outcome) in pairs.into_iter().zip(results) {
        let Some(result) = outcome else {
            skipped_deadline += 1;
            continue;
        };
        let Ok(result) = result else {
            unreadable += 1;
            continue;
        };
        let blocked = match result.status.as_str() {
            "conditional" => true,
            "equivalent" => !result.admission.permitted,
            _ => false,
        };
        let mut conditional = false;
        if result.status == "equivalent" && result.admission.permitted {
            let pair = if a <= b {
                (a.clone(), b.clone())
            } else {
                (b.clone(), a.clone())
            };
            collection.proved_or_merged_pairs.insert(pair);
        }
        if blocked {
            let pair = if a <= b {
                (a.clone(), b.clone())
            } else {
                (b.clone(), a.clone())
            };
            let conditions: Vec<Condition> = result
                .conditions
                .iter()
                .filter_map(condition_from_json)
                .collect();
            let unlockers = unlockers_from_decisions(&result.proofs);
            conditional = collection.block(
                UnlockTarget::NearDuplicateMerge { models: [a, b] },
                &conditions,
                &unlockers,
                &result.proofs,
                COLLECTOR,
                &resolve,
            );
            if conditional {
                collection.proved_or_merged_pairs.insert(pair);
            }
        }
        collection.count(COLLECTOR, conditional);
    }
    if unreadable > 0 {
        collection.skip("model_merges_unreadable", unreadable);
    }
    if skipped_deadline > 0 {
        collection.partial = true;
        collection.skip("model_merges_deadline", skipped_deadline);
    } else if budget.expired() {
        collection.partial = true;
    }
}

// ---------------------------------------------------------------------------------- supersets

/// Near-duplicate clusters a shared superset would serve once its callers' premises hold.
pub fn near_supersets(
    pipeline: &Pipeline,
    options: &SuggestTestsOptions<'_>,
    budget: &Budget,
    collection: &mut Collection,
) {
    if out_of_time(budget, collection, "near_duplicate_supersets", 1) {
        return;
    }
    let clusters = find_near_duplicate_clusters(pipeline, options.min_nodes);
    near_supersets_with_clusters(pipeline, &clusters, options, budget, collection);
}

pub(crate) fn near_supersets_with_clusters(
    pipeline: &Pipeline,
    clusters: &[kumosql_analysis::duplicates::NearDuplicateCluster],
    options: &SuggestTestsOptions<'_>,
    budget: &Budget,
    collection: &mut Collection,
) {
    const COLLECTOR: &str = "near_duplicate_supersets";
    collection.touch(COLLECTOR);
    if out_of_time(budget, collection, COLLECTOR, clusters.len()) {
        return;
    }
    let _scope = budget.scope();
    let resolve = resolver(pipeline);
    let (groups, skipped_deadline) = crate::shared_models::near_duplicate_supersets_from_clusters(
        pipeline,
        clusters,
        &crate::shared_models::NearSupersetOptions {
            min_nodes: options.min_nodes,
            admission: options.admission,
            conditional: true,
            ..Default::default()
        },
        budget.deadline(),
    );
    for group in groups {
        if group.status == crate::shared_models::PROVEN || group.status == "unsupported" {
            collection.count(COLLECTOR, false);
            continue;
        }
        // every caller must be proved: a caller that differs, or is unknown with nothing to
        // check, keeps the group out of reach
        let reachable = group.callers.iter().all(|c| {
            c.status == crate::shared_models::PROVEN
                || c.status == crate::shared_models::PROVEN_WITH_ASSUMPTIONS
                || (c.status == crate::shared_models::UNKNOWN
                    && (!c.conditions.is_empty() || !c.unlockers.is_empty()))
        });
        if !reachable {
            collection.count(COLLECTOR, false);
            continue;
        }
        let conditions: Vec<Condition> = group
            .callers
            .iter()
            .flat_map(|c| c.conditions.iter().cloned())
            .collect();
        let unlockers: Vec<Unlocker> = group
            .callers
            .iter()
            .flat_map(|c| c.unlockers.iter().cloned())
            .collect();
        let mut callers: Vec<String> = group
            .callers
            .iter()
            .flat_map(|c| c.occurrences.iter())
            .filter_map(|o| o.split(" (").next().map(str::to_string))
            .collect();
        callers.sort();
        callers.dedup();
        let conditional = collection.block(
            UnlockTarget::NearDuplicateSuperset {
                group: group.id.clone(),
                callers,
            },
            &conditions,
            &unlockers,
            &[],
            COLLECTOR,
            &resolve,
        );
        collection.count(COLLECTOR, conditional);
    }
    if skipped_deadline > 0 {
        collection.partial = true;
        collection.skip("near_duplicate_supersets_deadline", skipped_deadline);
    } else if budget.expired() {
        collection.partial = true;
    }
}

// ---------------------------------------------------------------------------------- shared models

/// Repeated `WITH` tables whose extraction is conditional.
pub fn shared_models(
    pipeline: &Pipeline,
    files: &BTreeMap<String, String>,
    options: &SuggestTestsOptions<'_>,
    budget: &Budget,
    collection: &mut Collection,
) {
    const COLLECTOR: &str = "shared_models";
    collection.touch(COLLECTOR);
    if files.is_empty() {
        collection.notes.push(
            "shared_models: no project files were given, so repeated WITH tables were not checked"
                .into(),
        );
        return;
    }
    if out_of_time(budget, collection, COLLECTOR, 1) {
        return;
    }
    let _scope = budget.scope();
    let resolve = resolver(pipeline);
    let mut groups = crate::shared_models::repeated_ctes(pipeline, files, options.min_nodes);
    groups.sort_by(|a, b| {
        (!a.extractable())
            .cmp(&!b.extractable())
            .then(b.sites.len().cmp(&a.sites.len()))
            .then(b.node_count.cmp(&a.node_count))
            .then(a.id.cmp(&b.id))
    });
    let mut candidates = Vec::new();
    let mut unchecked = 0usize;
    let mut to_check: Vec<&crate::shared_models::RepeatedCte> = Vec::new();
    for group in &groups {
        if !group.extractable() {
            candidates.push(group.structural_tier());
            continue;
        }
        if to_check.len() >= crate::shared_models::MAX_TIERED_GROUPS {
            unchecked += 1;
            continue;
        }
        to_check.push(group);
    }
    let min_nodes = options.min_nodes;
    let admission = options.admission;
    let results = par_map_budgeted(&to_check, budget, |group| {
        let probe = crate::shared_models::ExtractOptions {
            name: None,
            kind: None,
            pipeline: Some(pipeline),
            prove: None,
            min_nodes: Some(min_nodes),
            admission,
            conventions: None,
            schedules: None,
        };
        match crate::shared_models::extract_shared_model(files, &group.id, &probe) {
            Ok(patch) => patch.tier(),
            Err(error) => crate::shared_models::CandidateTier {
                group: group.id.clone(),
                tier: Tier::Unknown,
                proved_by: None,
                unknown_reason: Some(crate::proof_tiers::group_reason(&error.0, "group")),
                unlockers: Vec::new(),
                rank: None,
            },
        }
    });
    let mut skipped_deadline = 0usize;
    for outcome in results {
        match outcome {
            Some(tier) => candidates.push(tier),
            None => skipped_deadline += 1,
        }
    }
    let ordered = crate::shared_models::order_candidates(candidates);
    collection.skip("shared_models_unchecked", unchecked);
    for candidate in &ordered {
        let mut conditional = false;
        if candidate.tier == Tier::Conditional {
            let sites: Vec<String> = groups
                .iter()
                .find(|g| g.id == candidate.group)
                .map(|g| g.sites.iter().map(|s| s.model.clone()).collect())
                .unwrap_or_default();
            conditional = collection.block(
                UnlockTarget::SharedModelExtraction {
                    group: candidate.group.clone(),
                    sites,
                },
                &[],
                &candidate.unlockers,
                &[],
                COLLECTOR,
                &resolve,
            );
        }
        collection.count(COLLECTOR, conditional);
    }
    if skipped_deadline > 0 {
        collection.partial = true;
        collection.skip("shared_models_deadline", skipped_deadline);
    } else if budget.expired() {
        collection.partial = true;
    }
}

// ---------------------------------------------------------------------------------- folds

/// Single-reader chains (`m` read only by `t`) whose fold is conditional.
pub fn folds(
    pipeline: &Pipeline,
    options: &SuggestTestsOptions<'_>,
    budget: &Budget,
    collection: &mut Collection,
) {
    const COLLECTOR: &str = "folds";
    collection.touch(COLLECTOR);
    if out_of_time(budget, collection, COLLECTOR, 1) {
        return;
    }
    let resolve = resolver(pipeline);
    let foldable = |key: &str| {
        pipeline
            .models
            .get(key)
            .is_some_and(|m| crate::consolidate::FOLDABLE.contains(&m.kind))
    };
    let downstream = pipeline.downstream();
    let chains: Vec<(String, String)> = downstream
        .iter()
        .filter(|(m, _)| foldable(m))
        .filter_map(|(m, readers)| {
            (readers.len() == 1)
                .then(|| readers.iter().next().cloned())
                .flatten()
                .filter(|t| foldable(t))
                .map(|t| (m.clone(), t))
        })
        .collect();
    if chains.len() > options.limits.max_folds {
        collection.skip("folds_cap", chains.len() - options.limits.max_folds);
    }
    let chains: Vec<(String, String)> = chains.into_iter().take(options.limits.max_folds).collect();
    if out_of_time(budget, collection, COLLECTOR, chains.len()) {
        return;
    }
    let per_call_timeout = options.timeout;
    let admission = options.admission;
    let results = par_map_budgeted(&chains, budget, |(member, target)| {
        let fold_options = crate::consolidate::ConsolidateOptions {
            timeout: budget.prover_timeout(per_call_timeout),
            admission,
            ..Default::default()
        };
        crate::consolidate::consolidate_tables(
            pipeline,
            std::slice::from_ref(member),
            target,
            &fold_options,
        )
    });
    let mut skipped_deadline = 0usize;
    for ((member, target), outcome) in chains.into_iter().zip(results) {
        let Some(result) = outcome else {
            skipped_deadline += 1;
            continue;
        };
        let mut conditional = false;
        if let Ok(result) = result {
            if result.tier == Tier::Conditional {
                conditional = collection.block(
                    UnlockTarget::Fold {
                        target,
                        folded: vec![member],
                    },
                    &[],
                    &result.unlockers,
                    &[],
                    "consolidate",
                    &resolve,
                );
            }
        }
        collection.count(COLLECTOR, conditional);
    }
    if skipped_deadline > 0 {
        collection.partial = true;
        collection.skip("folds_deadline", skipped_deadline);
    } else if budget.expired() {
        collection.partial = true;
    }
}

// ---------------------------------------------------------------------------------- stand-ins

/// The refusal codes a passing check settles (the others need the reader or contract changed).
pub const SETTLED_BY_CHECK: &[&str] = &[
    "data_not_admitted",
    "key_coverage_unverified",
    "consistent_values_unverified",
    "preconditions_unverified",
];

/// The readers of each contract every one of whose refusals a check settles, from
/// `stand_in_checks` entries (`{contract, reader?, reasons: [{code}], sql?}`): contract id to
/// `(readers, check sql)`.
pub fn settleable_readers(checks: &[Value]) -> BTreeMap<String, (Vec<String>, Option<String>)> {
    let mut out: BTreeMap<String, (Vec<String>, Option<String>)> = BTreeMap::new();
    for check in checks {
        let (Some(contract), Some(reader)) = (
            check.get("contract").and_then(Value::as_str),
            check.get("reader").and_then(Value::as_str),
        ) else {
            continue;
        };
        let codes: Vec<&str> = check
            .get("reasons")
            .and_then(Value::as_array)
            .map(|r| r.iter().filter_map(|x| x.get("code")?.as_str()).collect())
            .unwrap_or_default();
        if codes.is_empty() || !codes.iter().all(|c| SETTLED_BY_CHECK.contains(c)) {
            continue;
        }
        let entry = out.entry(contract.to_string()).or_default();
        if !entry.0.iter().any(|r| r == reader) {
            entry.0.push(reader.to_string());
        }
        if entry.1.is_none() {
            entry.1 = check.get("sql").and_then(Value::as_str).map(str::to_string);
        }
    }
    for (readers, _) in out.values_mut() {
        readers.sort();
    }
    out
}

/// Register a supplied contract's check; returns its spec key.
fn supplied_spec(
    collection: &mut Collection,
    contract: &StandInContract,
    sql: Option<String>,
    producer: &'static str,
) -> Option<String> {
    let check_sql = sql.or_else(|| contract.violation_sql().ok())?;
    let id = format!("stand_in_contract:{}", contract.id);
    let spec = collection
        .specs
        .entry(id.clone())
        .or_insert_with(|| CheckSpec {
            kind: RecommendationKind::StandInCandidate,
            premise: None,
            title: format!(
                "{} holds the same rows as {} (contract {})",
                contract.stand_in, contract.canonical, contract.id
            ),
            check_sql,
            confidence: 1.0,
            producers: BTreeSet::new(),
            parsed: "opaque",
            stand_in: Some(StandInOrigin::Supplied(Box::new(contract.clone()))),
            model_overlap: None,
            tables: 2,
        });
    spec.producers.insert(producer);
    Some(id)
}

/// Readers of supplied stand-in contracts that are refused only for want of a passing check.
pub fn supplied_stand_ins(
    pipeline: &Pipeline,
    files: &BTreeMap<String, String>,
    options: &SuggestTestsOptions<'_>,
    collection: &mut Collection,
) {
    supplied_stand_ins_with_budget(pipeline, files, options, &options.budget, collection);
}

pub(crate) fn supplied_stand_ins_with_budget(
    pipeline: &Pipeline,
    files: &BTreeMap<String, String>,
    options: &SuggestTestsOptions<'_>,
    budget: &Budget,
    collection: &mut Collection,
) {
    const COLLECTOR: &str = "supplied_stand_ins";
    collection.touch(COLLECTOR);
    if options.stand_ins.is_empty() {
        return;
    }
    if files.is_empty() {
        collection.notes.push(
            "supplied_stand_ins: no project files were given, so the contracts were not checked"
                .into(),
        );
        return;
    }
    if out_of_time(budget, collection, COLLECTOR, options.stand_ins.len()) {
        return;
    }
    let _scope = budget.scope();
    let reduce_options = crate::project_reduction::ReduceOptions {
        deadline: budget.deadline(),
        timeout: budget.prover_timeout(options.timeout),
        ..crate::project_reduction::ReduceOptions::default()
    };
    let checks = match crate::project_reduction::stand_in_refusals(
        files.clone(),
        Some(pipeline.clone()),
        options.stand_ins,
        &reduce_options,
    ) {
        Ok(checks) => checks,
        Err(_) => {
            collection.notes.push(
                "supplied_stand_ins: the project could not be loaded for the contracts".into(),
            );
            return;
        }
    };
    if budget.expired() {
        collection.partial = true;
    }
    let settleable = settleable_readers(&checks);
    for contract in options.stand_ins {
        let Some((readers, sql)) = settleable.get(&contract.id) else {
            collection.count(COLLECTOR, false);
            continue;
        };
        let Some(id) = supplied_spec(collection, contract, sql.clone(), COLLECTOR) else {
            collection.count(COLLECTOR, false);
            continue;
        };
        collection.blocked.push(BlockedCandidate {
            target: UnlockTarget::StandInReplacement {
                contract: contract.id.clone(),
                readers: readers.clone(),
            },
            checks: vec![id],
            unverifiable: Vec::new(),
            prerequisites: vec![Unlocker::flag(crate::proof_tiers::FLAG_AUTHORIZED_FACTS)],
        });
        collection.count(COLLECTOR, true);
    }
}

/// `plan-refactor`'s refused stand-in moves (its `stand_in_checks`) as plan-stage targets.
pub fn plan_stand_in_stage(
    checks: &[Value],
    contracts: &[StandInContract],
    collection: &mut Collection,
) {
    const COLLECTOR: &str = "plan_stages";
    collection.touch(COLLECTOR);
    for (contract_id, (readers, sql)) in settleable_readers(checks) {
        let Some(contract) = contracts.iter().find(|c| c.id == contract_id) else {
            continue;
        };
        let Some(id) = supplied_spec(collection, contract, sql, "plan_refactor") else {
            continue;
        };
        collection.blocked.push(BlockedCandidate {
            target: UnlockTarget::PlanStage {
                stage: "stand_ins".into(),
                models: readers,
            },
            checks: vec![id],
            unverifiable: Vec::new(),
            prerequisites: vec![Unlocker::flag(crate::proof_tiers::FLAG_AUTHORIZED_FACTS)],
        });
        collection.count(COLLECTOR, true);
    }
}

/// Discovered stand-in pairs: each a hypothesis whose check, once it passes and the draft is
/// saved, lets the stand-in's compliant readers move and its twins merge.
pub fn discovered_stand_ins(
    pipeline: &Pipeline,
    options: &SuggestTestsOptions<'_>,
    budget: &Budget,
    collection: &mut Collection,
) {
    const COLLECTOR: &str = "stand_in_discovery";
    collection.touch(COLLECTOR);
    let known: BTreeSet<(String, String)> = options
        .stand_ins
        .iter()
        .map(|c| {
            let (a, b) = (
                pipeline
                    .resolve(&c.stand_in)
                    .unwrap_or_else(|| c.stand_in.to_lowercase()),
                pipeline
                    .resolve(&c.canonical)
                    .unwrap_or_else(|| c.canonical.to_lowercase()),
            );
            if a <= b {
                (a, b)
            } else {
                (b, a)
            }
        })
        .collect();
    let report = discover_stand_ins(
        pipeline,
        &DiscoveryOptions {
            min_confidence: options.min_confidence,
            max_pairs: options.limits.max_pairs,
            max_partners_per_root: options.limits.max_partners_per_root,
            max_readers_per_root: options.limits.max_readers_per_root,
            min_nodes: options.min_nodes,
            deadline: budget.deadline(),
            schema: options.schema,
            known_pairs: known,
            ..DiscoveryOptions::default()
        },
    );
    if report.timed_out {
        collection.partial = true;
    }
    for (reason, n) in &report.skipped {
        collection.skip(&format!("stand_in_discovery_{reason}"), *n);
    }
    let mut declared = 0usize;
    let total_candidates = report.candidates.len();
    for (done, candidate) in report.candidates.iter().enumerate() {
        if out_of_time(budget, collection, COLLECTOR, total_candidates - done) {
            break;
        }
        if candidate.already_declared {
            declared += 1;
            continue;
        }
        let draft = draft_stand_in_contract(candidate);
        let check_sql = match &draft {
            Some(contract) => contract.violation_sql().ok(),
            None => symmetric_difference_sql(candidate),
        };
        let Some(check_sql) = check_sql else {
            collection.skip("stand_in_discovery_no_check", 1);
            continue;
        };
        let readers: Vec<String> = match &draft {
            Some(contract) => kumosql_analysis::semantic_contracts::check_stand_in_compliance(
                std::slice::from_ref(contract),
                pipeline,
            )
            .findings
            .iter()
            .filter(|f| {
                f.status
                    == kumosql_analysis::semantic_contracts::ConsumerComplianceStatus::Compliant
            })
            .map(|f| f.consumer_model.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
            None => Vec::new(),
        };
        let id = format!(
            "stand_in:{}\u{0}{}",
            candidate.stand_in, candidate.canonical
        );
        collection.specs.insert(
            id.clone(),
            CheckSpec {
                kind: RecommendationKind::StandInCandidate,
                premise: None,
                title: format!(
                    "{} may hold the same rows as {} (unverified)",
                    candidate.stand_in, candidate.canonical
                ),
                check_sql,
                confidence: candidate.confidence,
                producers: BTreeSet::from([COLLECTOR]),
                parsed: "opaque",
                stand_in: Some(StandInOrigin::Discovered(Box::new(candidate.clone()))),
                model_overlap: None,
                tables: 2,
            },
        );
        collection.blocked.push(BlockedCandidate {
            target: UnlockTarget::StandInReplacement {
                contract: draft
                    .as_ref()
                    .map(|c| c.id.clone())
                    .unwrap_or_else(|| candidate.id.clone()),
                readers,
            },
            checks: vec![id.clone()],
            unverifiable: Vec::new(),
            prerequisites: vec![Unlocker::flag(crate::proof_tiers::FLAG_AUTHORIZED_FACTS)],
        });
        for twin in &candidate.twins {
            collection.blocked.push(BlockedCandidate {
                target: UnlockTarget::TwinMerge {
                    models: [twin.stand_in_model.clone(), twin.canonical_model.clone()],
                },
                checks: vec![id.clone()],
                unverifiable: Vec::new(),
                prerequisites: Vec::new(),
            });
        }
        collection.count(COLLECTOR, true);
    }
    collection.skip("stand_in_discovery_already_declared", declared);
    collection.discovery = Some(json!({
        "roots": report.roots,
        "wrappers": report.wrappers,
        "pairs_compared": report.pairs_compared,
        "candidates": report.candidates.len(),
        "skipped": report.skipped,
        "timed_out": report.timed_out,
    }));
}

// ---------------------------------------------------------------------------------- model overlap

/// Model-level overlap hypotheses: pairs of in-repo SQLX models likely computing overlapping base
/// tables across divergent wrappers, lookup tables, or extra joins. Always unverified hypotheses.
pub fn model_overlaps(
    pipeline: &Pipeline,
    options: &SuggestTestsOptions<'_>,
    budget: &Budget,
    collection: &mut Collection,
) {
    const COLLECTOR: &str = "model_overlap";
    collection.touch(COLLECTOR);
    if out_of_time(budget, collection, COLLECTOR, 1) {
        return;
    }

    // Gather stand-in equivalences (normalization hints only, never admitted into proofs) and
    // already-emitted stand-in pairs to exclude from overlap recommendations.
    let mut equivalences: Vec<(String, String)> = Vec::new();
    let mut excluded: BTreeSet<(String, String)> = BTreeSet::new();
    let push_pair =
        |a: &str, b: &str, eq: &mut Vec<(String, String)>, ex: &mut BTreeSet<(String, String)>| {
            let ra = pipeline.resolve(a).unwrap_or_else(|| a.to_lowercase());
            let rb = pipeline.resolve(b).unwrap_or_else(|| b.to_lowercase());
            eq.push((ra.clone(), rb.clone()));
            if ra <= rb {
                ex.insert((ra, rb));
            } else {
                ex.insert((rb, ra));
            }
        };
    for contract in options.stand_ins {
        push_pair(
            &contract.stand_in,
            &contract.canonical,
            &mut equivalences,
            &mut excluded,
        );
    }
    for spec in collection.specs.values() {
        match &spec.stand_in {
            Some(StandInOrigin::Discovered(c)) => {
                push_pair(&c.stand_in, &c.canonical, &mut equivalences, &mut excluded);
                // Exclude whole-query twins already surfaced under the stand-in candidate, while
                // keeping CTE-only matches eligible for model_overlap (they often diverge with
                // extra joins or lookup tables).
                for twin in &c.twins {
                    if twin.location == "query" {
                        let (a, b) = (&twin.stand_in_model, &twin.canonical_model);
                        if a <= b {
                            excluded.insert((a.clone(), b.clone()));
                        } else {
                            excluded.insert((b.clone(), a.clone()));
                        }
                    }
                }
            }
            Some(StandInOrigin::Supplied(c)) => {
                push_pair(&c.stand_in, &c.canonical, &mut equivalences, &mut excluded);
            }
            None => {}
        }
    }

    let report = discover_model_overlaps(
        pipeline,
        &ModelOverlapOptions {
            min_confidence: options.min_confidence,
            max_pairs: options.limits.max_pairs,
            max_partners_per_model: options.limits.max_partners_per_root,
            min_nodes: options.min_nodes,
            deadline: budget.deadline(),
            schema: options.schema,
            stand_in_equivalences: &equivalences,
            excluded_pairs: &excluded,
            ..ModelOverlapOptions::default()
        },
    );
    if report.timed_out {
        collection.partial = true;
    }
    for (reason, n) in &report.skipped {
        collection.skip(&format!("model_overlap_{reason}"), *n);
    }
    let total_candidates = report.candidates.len();
    for (done, candidate) in report.candidates.iter().enumerate() {
        if out_of_time(budget, collection, COLLECTOR, total_candidates - done) {
            break;
        }
        let id = format!(
            "model_overlap:{}\u{0}{}",
            candidate.models[0], candidate.models[1]
        );
        collection.specs.insert(
            id.clone(),
            CheckSpec {
                kind: RecommendationKind::ModelOverlapCandidate,
                premise: None,
                title: format!(
                    "{} may overlap with {} (unverified)",
                    candidate.models[0], candidate.models[1]
                ),
                check_sql: candidate.check_sql.clone(),
                confidence: candidate.confidence,
                producers: BTreeSet::from([COLLECTOR]),
                parsed: "opaque",
                stand_in: None,
                model_overlap: Some(Box::new(candidate.clone())),
                tables: 2,
            },
        );
        collection.blocked.push(BlockedCandidate {
            target: UnlockTarget::ModelOverlapConsolidation {
                models: candidate.models.clone(),
            },
            checks: vec![id],
            unverifiable: Vec::new(),
            prerequisites: Vec::new(),
        });
        collection.count(COLLECTOR, true);
    }
    collection.model_overlap = Some(json!({
        "models_analyzed": report.models_analyzed,
        "pairs_compared": report.pairs_compared,
        "candidates": report.candidates.len(),
        "skipped": report.skipped,
        "timed_out": report.timed_out,
    }));
}

/// Remove `model_overlap_candidate` hypotheses for pairs already proved equal or conditionally
/// merged by `model_merges`, avoiding duplicate lower-strength recommendations. For exact-structure
/// overlaps with no divergent base sources, also consult the prover so unconditionally proved
/// exact duplicates never surface as unverified hypotheses.
pub(crate) fn prune_subsumed_model_overlaps(
    pipeline: &Pipeline,
    options: &SuggestTestsOptions<'_>,
    budget: &Budget,
    collection: &mut Collection,
) {
    let drop_keys: BTreeSet<String> = collection
        .specs
        .iter()
        .filter_map(|(k, spec)| {
            let c = spec.model_overlap.as_ref()?;
            let pair = if c.models[0] <= c.models[1] {
                (c.models[0].clone(), c.models[1].clone())
            } else {
                (c.models[1].clone(), c.models[0].clone())
            };
            if collection.proved_or_merged_pairs.contains(&pair) {
                return Some(k.clone());
            }
            if c.evidence.structure >= 1.0
                && c.evidence.divergent_sources_a.is_empty()
                && c.evidence.divergent_sources_b.is_empty()
                && !budget.expired()
            {
                let prove = ProveModelsOptions {
                    conditional: true,
                    timeout: budget.prover_timeout(options.timeout),
                    admission: options.admission,
                    ..ProveModelsOptions::default()
                };
                if let Ok(result) = prove_models(pipeline, &c.models[0], &c.models[1], &prove) {
                    if result.status == "equivalent" && result.admission.permitted {
                        return Some(k.clone());
                    }
                }
            }
            None
        })
        .collect();
    if drop_keys.is_empty() {
        return;
    }
    for key in &drop_keys {
        collection.specs.remove(key);
    }
    collection.blocked.retain(|b| {
        if let UnlockTarget::ModelOverlapConsolidation { .. } = b.target {
            !b.checks.iter().all(|c| drop_keys.contains(c))
        } else {
            true
        }
    });
}

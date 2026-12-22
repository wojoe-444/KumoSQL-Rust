//! Unlock-impact scoring: what one passing check would make possible, and how it ranks.
//!
//! For a check `r` and each candidate `t` it blocks:
//!
//! ```text
//! credit(r, t) = 1 / k            (t needs k premises; 1 when r is its only one: "sole blocker")
//! w(t)         = merge 1 | extraction sites-1 | superset callers-1 | fold |folded|
//!              | stand-in readers moved | twin merge 1 | plan stage 2+|models|
//! value(t)     = w(t) + 0.5·log2(1 + downstream models) + 0.5·log2(1 + consumer reads)
//!              + cost share
//! impact(r)    = Σ credit · value  (+ the candidates it settles by implication)
//! effort(r)    = 1 + 0.25·(tables read − 1) + 0.25·log10(1 + GiB scanned, with --stats)
//! score(r)     = impact · confidence / effort
//! ```
//!
//! Flags and inputs a candidate also needs are listed, never ranked, and do not divide credit.
//! Ties break on the models a check alone settles, then the kind, then the id, so equal inputs
//! give equal output.

use kumosql_core::num::round_half_away;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use kumosql_analysis::stand_in_discovery::draft_stand_in_contract;
use kumosql_contracts::stand_in::{StandInContract, STAND_IN_SCHEMA};
use kumosql_pipeline::Pipeline;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::collect::{BlockedCandidate, CheckSpec, Collection, StandInOrigin, UnlockTarget};
use super::premises::{assertion_json, PremiseKey};
use super::RecommendationKind;
use crate::proof_tiers::Unlocker;

/// Most targets listed per recommendation.
pub const MAX_TARGETS: usize = 50;
/// The weight of the downstream models a target's models feed.
pub const DOWNSTREAM_WEIGHT: f64 = 0.5;
/// The weight of the consumer reads (`--usage`) of a target's models.
pub const CONSUMER_WEIGHT: f64 = 0.5;
/// The weight of the share of scanned bytes (`--stats`) a target's models account for.
pub const COST_WEIGHT: f64 = 1.0;

/// Counts of what a check would make possible.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnlockCounts {
    pub near_duplicate_merges: usize,
    pub shared_model_extractions: usize,
    pub near_duplicate_supersets: usize,
    pub folds: usize,
    /// Readers moved.
    pub stand_in_replacements: usize,
    pub twin_merges: usize,
    #[serde(default)]
    pub model_overlaps: usize,
    pub plan_stages: usize,
    /// Distinct models removed or rewritten.
    pub models: usize,
    /// Distinct transitive readers of those models, apart from themselves.
    pub downstream_models: usize,
    /// Distinct `--usage` consumers reading any of them.
    pub consumers: usize,
}

/// What a check unlocks if it returns zero violations.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Unlocks {
    /// Candidates this check alone settles.
    pub sole_blocker: UnlockCounts,
    /// Candidates that also need other checks.
    pub contributes: UnlockCounts,
    /// Candidates blocked by a premise this check implies (a unique key makes its supersets
    /// unique).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub also_unlocks_via_implication: Option<UnlockCounts>,
    /// The candidates, at most [`MAX_TARGETS`].
    pub targets: Vec<Value>,
    pub targets_truncated: bool,
}

/// One ranked check.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Recommendation {
    /// `t-` (or `si-` for a discovered stand-in) and 16 hex digits.
    pub id: String,
    pub kind: RecommendationKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub premise: Option<PremiseKey>,
    pub title: String,
    pub score: f64,
    pub confidence: f64,
    pub score_breakdown: Value,
    pub evidence: Value,
    pub unlocks: Unlocks,
    /// One read-only BigQuery query; zero violations (or no rows) means the check passes.
    pub check_sql: String,
    pub expect: String,
    /// More checks, added by the API layer (reconcile and key-check SQL, with a schema).
    pub extra_checks: Vec<Value>,
    pub draft_contract: Option<Value>,
}

/// What the graph and the optional usage and cost inputs say about a set of models.
pub struct GraphWeights<'a> {
    readers: BTreeMap<String, BTreeSet<String>>,
    closures: RefCell<BTreeMap<String, BTreeSet<String>>>,
    consumers: Option<&'a dyn Fn(&str) -> Vec<(String, f64)>>,
    bytes: Option<&'a dyn Fn(&str) -> Option<u64>>,
    total_bytes: f64,
}

impl<'a> GraphWeights<'a> {
    /// `consumers` maps a model to the `--usage` consumers that read it (name and read
    /// frequency); `bytes` maps a table to its stored bytes (`--stats`).
    pub fn new(
        pipeline: &Pipeline,
        consumers: Option<&'a dyn Fn(&str) -> Vec<(String, f64)>>,
        bytes: Option<&'a dyn Fn(&str) -> Option<u64>>,
    ) -> Self {
        let total_bytes = bytes
            .map(|b| {
                pipeline
                    .models
                    .keys()
                    .filter_map(|m| b(m))
                    .map(|v| v as f64)
                    .sum()
            })
            .unwrap_or(0.0);
        GraphWeights {
            readers: pipeline.downstream(),
            closures: RefCell::new(BTreeMap::new()),
            consumers,
            bytes,
            total_bytes,
        }
    }

    /// The models `model` feeds, transitively.
    fn closure(&self, model: &str) -> BTreeSet<String> {
        if let Some(found) = self.closures.borrow().get(model) {
            return found.clone();
        }
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut todo: Vec<String> = self
            .readers
            .get(model)
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        while let Some(next) = todo.pop() {
            if seen.insert(next.clone()) {
                todo.extend(self.readers.get(&next).into_iter().flatten().cloned());
            }
        }
        self.closures
            .borrow_mut()
            .insert(model.to_string(), seen.clone());
        seen
    }

    fn downstream(&self, models: &[String]) -> BTreeSet<String> {
        let own: BTreeSet<&String> = models.iter().collect();
        models
            .iter()
            .flat_map(|m| self.closure(m))
            .filter(|m| !own.contains(m))
            .collect()
    }

    fn consumers_of(&self, models: &[String]) -> BTreeMap<String, f64> {
        let mut out: BTreeMap<String, f64> = BTreeMap::new();
        if let Some(consumers) = self.consumers {
            for model in models {
                for (name, frequency) in consumers(model) {
                    *out.entry(name).or_default() += frequency.max(1.0);
                }
            }
        }
        out
    }

    fn cost_share(&self, models: &[String]) -> f64 {
        match self.bytes {
            Some(bytes) if self.total_bytes > 0.0 => {
                models
                    .iter()
                    .filter_map(|m| bytes(m))
                    .map(|v| v as f64)
                    .sum::<f64>()
                    / self.total_bytes
            }
            _ => 0.0,
        }
    }

    fn table_bytes(&self, table: &str) -> Option<u64> {
        self.bytes.and_then(|b| b(table))
    }

    pub fn usage_weighted(&self) -> bool {
        self.consumers.is_some()
    }

    pub fn cost_weighted(&self) -> bool {
        self.bytes.is_some() && self.total_bytes > 0.0
    }
}

fn weight(target: &UnlockTarget) -> f64 {
    match target {
        UnlockTarget::NearDuplicateMerge { .. }
        | UnlockTarget::TwinMerge { .. }
        | UnlockTarget::ModelOverlapConsolidation { .. } => 1.0,
        UnlockTarget::SharedModelExtraction { sites, .. } => sites.len().saturating_sub(1) as f64,
        UnlockTarget::NearDuplicateSuperset { callers, .. } => {
            callers.len().saturating_sub(1) as f64
        }
        UnlockTarget::Fold { folded, .. } => folded.len() as f64,
        UnlockTarget::StandInReplacement { readers, .. } => readers.len() as f64,
        UnlockTarget::PlanStage { models, .. } => 2.0 + models.len() as f64,
    }
}

fn value(target: &UnlockTarget, graph: &GraphWeights<'_>) -> f64 {
    let models = target.models();
    let downstream = graph.downstream(&models).len() as f64;
    let reads: f64 = graph.consumers_of(&models).values().sum();
    weight(target)
        + DOWNSTREAM_WEIGHT * (1.0 + downstream).log2()
        + CONSUMER_WEIGHT * (1.0 + reads).log2()
        + COST_WEIGHT * graph.cost_share(&models)
}

/// The counts of a set of targets.
fn counts(targets: &[&UnlockTarget], graph: &GraphWeights<'_>) -> UnlockCounts {
    let mut out = UnlockCounts::default();
    let mut models: BTreeSet<String> = BTreeSet::new();
    for target in targets {
        match target {
            UnlockTarget::NearDuplicateMerge { .. } => out.near_duplicate_merges += 1,
            UnlockTarget::SharedModelExtraction { .. } => out.shared_model_extractions += 1,
            UnlockTarget::NearDuplicateSuperset { .. } => out.near_duplicate_supersets += 1,
            UnlockTarget::Fold { .. } => out.folds += 1,
            UnlockTarget::StandInReplacement { readers, .. } => {
                out.stand_in_replacements += readers.len()
            }
            UnlockTarget::TwinMerge { .. } => out.twin_merges += 1,
            UnlockTarget::ModelOverlapConsolidation { .. } => out.model_overlaps += 1,
            UnlockTarget::PlanStage { .. } => out.plan_stages += 1,
        }
        models.extend(target.models());
    }
    let models: Vec<String> = models.into_iter().collect();
    out.models = models.len();
    out.downstream_models = graph.downstream(&models).len();
    out.consumers = graph.consumers_of(&models).len();
    out
}

/// The id of a check: `t-` and 16 hex digits of its kind and key; a discovered stand-in keeps
/// its pair id; a model overlap candidate keeps its `mo-` pair id.
pub fn recommendation_id(spec_key: &str, spec: &CheckSpec) -> String {
    if let Some(StandInOrigin::Discovered(candidate)) = &spec.stand_in {
        return candidate.id.clone();
    }
    if let Some(candidate) = &spec.model_overlap {
        return candidate.id.clone();
    }
    let digest = Sha256::digest(format!("{}\0{spec_key}", spec.kind.as_str()).as_bytes());
    format!("t-{}", &hex::encode(digest)[..16])
}

fn contract_draft(contract: &StandInContract) -> Option<Value> {
    let document: Value = serde_json::from_str(&contract.to_json().ok()?).ok()?;
    let assertion = contract.dataform_assertion(None).ok()?;
    Some(
        json!({"format": "stand_in", "schema": STAND_IN_SCHEMA, "document": document,
                "assertion": assertion_json(&assertion)}),
    )
}

fn evidence(spec: &CheckSpec) -> Value {
    if let Some(c) = &spec.model_overlap {
        return json!({
            "origin": "model_overlap",
            "models": c.models,
            "name": c.evidence.name,
            "sources": c.evidence.sources,
            "columns": c.evidence.columns,
            "structure": c.evidence.structure,
            "shared_base_sources": c.evidence.shared_base_sources,
            "divergent_sources_a": c.evidence.divergent_sources_a,
            "divergent_sources_b": c.evidence.divergent_sources_b,
            "matched_columns": c.evidence.matched_columns,
            "matched_column_count": c.evidence.matched_column_count,
            "keys": c.evidence.keys,
            "hypothesis": true,
        });
    }
    match &spec.stand_in {
        Some(StandInOrigin::Discovered(c)) => {
            let mut out = json!({
                "origin": "discovered",
                "stand_in": c.stand_in,
                "canonical": c.canonical,
                "direction_basis": c.direction_basis,
                "name": c.evidence.name,
                "columns": c.evidence.columns,
                "twins": c.evidence.twins,
                "matched_columns": c.evidence.matched_columns,
                "type_conflicts": c.evidence.type_conflicts,
                "columns_inferred": c.evidence.columns_inferred,
                "keys": c.keys.as_ref().map(|k| json!({"columns": k.columns, "source": k.source})),
                "column_map": c.column_map,
                "twin_pairs": c.twins,
                "hypothesis": true,
            });
            if let Some(rel) = c.evidence.relationship {
                out["relationship"] = json!(rel);
            }
            if let Some(wrapper) = &c.evidence.wrapper {
                out["wrapper"] = json!(wrapper);
            }
            out
        }
        Some(StandInOrigin::Supplied(contract)) => json!({
            "origin": "supplied_contract",
            "stand_in": contract.stand_in,
            "canonical": contract.canonical,
            "direction_basis": "contract",
            "name": 0.0,
            "columns": 0.0,
            "twins": 0.0,
            "matched_columns": contract.column_map.len(),
            "type_conflicts": [],
            "columns_inferred": false,
            "keys": {"columns": contract.keys.iter().map(|k| k.to_string()).collect::<Vec<_>>(),
                     "source": "contract"},
            "column_map": contract.column_map.iter().map(|m| json!({
                "stand_in": m.stand_in, "canonical": m.canonical, "compatible": true,
            })).collect::<Vec<_>>(),
            "twin_pairs": [],
            "hypothesis": false,
        }),
        None => json!({
            "origin": "unlocker",
            "producers": spec.producers.iter().collect::<Vec<_>>(),
            "parsed": spec.parsed,
        }),
    }
}

fn draft(spec: &CheckSpec, id: &str) -> Option<Value> {
    match (&spec.stand_in, &spec.premise) {
        (Some(StandInOrigin::Discovered(c)), _) => {
            draft_stand_in_contract(c).and_then(|d| contract_draft(&d))
        }
        (Some(StandInOrigin::Supplied(contract)), _) => contract_draft(contract),
        (None, Some(premise)) => premise.draft_contract(id),
        (None, None) => None,
    }
}

fn expect(spec: &CheckSpec) -> &'static str {
    let rows = match (&spec.stand_in, &spec.premise) {
        (Some(StandInOrigin::Discovered(c)), _) => {
            c.keys.is_some() && draft_stand_in_contract(c).is_some()
        }
        (Some(StandInOrigin::Supplied(_)), _) => true,
        (None, Some(PremiseKey::Fd { .. })) => true,
        _ => false,
    };
    if rows {
        "no rows"
    } else {
        "violations = 0"
    }
}

/// The tables a check reads (for its effort and its scanned bytes).
fn check_tables(spec: &CheckSpec) -> Vec<String> {
    match (&spec.premise, &spec.stand_in) {
        (Some(PremiseKey::ForeignKey { table, parent, .. }), _) => {
            vec![table.clone(), parent.clone()]
        }
        (
            Some(
                PremiseKey::Unique { table, .. }
                | PremiseKey::NotNull { table, .. }
                | PremiseKey::NotNan { table, .. }
                | PremiseKey::Fd { table, .. },
            ),
            _,
        ) => vec![table.clone()],
        (_, Some(StandInOrigin::Discovered(c))) => vec![c.stand_in.clone(), c.canonical.clone()],
        (_, Some(StandInOrigin::Supplied(c))) => vec![c.stand_in.clone(), c.canonical.clone()],
        _ => match &spec.model_overlap {
            Some(c) => c.models.to_vec(),
            None => Vec::new(),
        },
    }
}

/// The ranked recommendations of `collection`, every one of them (the caller truncates), and
/// how many were dropped for a check that is not one read-only query.
pub fn recommendations(
    collection: &Collection,
    graph: &GraphWeights<'_>,
) -> (Vec<Recommendation>, usize) {
    let blocked: &[BlockedCandidate] = &collection.blocked;
    let ids: BTreeMap<&String, String> = collection
        .specs
        .iter()
        .map(|(key, spec)| (key, recommendation_id(key, spec)))
        .collect();
    let mut by_check: BTreeMap<&String, Vec<usize>> = BTreeMap::new();
    for (i, candidate) in blocked.iter().enumerate() {
        for check in &candidate.checks {
            by_check.entry(check).or_default().push(i);
        }
    }
    let values: Vec<f64> = blocked.iter().map(|b| value(&b.target, graph)).collect();
    let needs = |b: &BlockedCandidate| (b.checks.len() + b.unverifiable.len()).max(1);
    let mut invalid = 0usize;
    let mut out: Vec<Recommendation> = Vec::new();
    for (key, spec) in &collection.specs {
        let Some(mine) = by_check.get(key) else {
            continue;
        };
        if kumosql_sql::validate_generated_readonly_query(&spec.check_sql).is_err() {
            invalid += 1;
            continue;
        }
        let id = ids[key].clone();
        let mut impact = 0.0;
        let mut sole: Vec<&UnlockTarget> = Vec::new();
        let mut shared: Vec<&UnlockTarget> = Vec::new();
        let mut listed: Vec<Value> = Vec::new();
        for &i in mine {
            let candidate = &blocked[i];
            impact += values[i] / needs(candidate) as f64;
            if needs(candidate) == 1 {
                sole.push(&candidate.target);
            } else {
                shared.push(&candidate.target);
            }
            listed.push(target_json(candidate, key, &ids));
        }
        // candidates blocked by a premise this one implies
        let mut implied: Vec<&UnlockTarget> = Vec::new();
        if let Some(premise) = &spec.premise {
            for (other_key, other) in &collection.specs {
                let Some(other_premise) = &other.premise else {
                    continue;
                };
                if !premise.implies(other_premise) {
                    continue;
                }
                for &i in by_check.get(other_key).into_iter().flatten() {
                    if mine.contains(&i) {
                        continue;
                    }
                    impact += values[i] / needs(&blocked[i]) as f64;
                    implied.push(&blocked[i].target);
                }
            }
        }
        listed.sort_by(|a, b| {
            (a["type"].as_str(), a["id"].as_str()).cmp(&(b["type"].as_str(), b["id"].as_str()))
        });
        let truncated = listed.len() > MAX_TARGETS;
        listed.truncate(MAX_TARGETS);
        let tables = check_tables(spec);
        let gib: f64 = tables
            .iter()
            .filter_map(|t| graph.table_bytes(t))
            .map(|b| b as f64 / (1u64 << 30) as f64)
            .sum();
        let effort = 1.0
            + 0.25 * (spec.tables.max(1) - 1) as f64
            + if graph.cost_weighted() {
                0.25 * (1.0 + gib).log10()
            } else {
                0.0
            };
        let score = round_half_away(impact * spec.confidence / effort, 3);
        let mut breakdown =
            json!({"impact": round_half_away(impact, 3), "effort": round_half_away(effort, 3)});
        if graph.usage_weighted() {
            breakdown["usage_weighted"] = json!(true);
        }
        if graph.cost_weighted() {
            breakdown["cost_weighted"] = json!(true);
        }
        out.push(Recommendation {
            kind: spec.kind,
            premise: spec.premise.clone(),
            title: spec.title.clone(),
            score,
            confidence: round_half_away(spec.confidence, 3),
            score_breakdown: breakdown,
            evidence: evidence(spec),
            unlocks: Unlocks {
                sole_blocker: counts(&sole, graph),
                contributes: counts(&shared, graph),
                also_unlocks_via_implication: (!implied.is_empty())
                    .then(|| counts(&implied, graph)),
                targets: listed,
                targets_truncated: truncated,
            },
            check_sql: spec.check_sql.clone(),
            expect: expect(spec).to_string(),
            extra_checks: Vec::new(),
            draft_contract: draft(spec, &id),
            id,
        });
    }
    out.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(
                b.unlocks
                    .sole_blocker
                    .models
                    .cmp(&a.unlocks.sole_blocker.models),
            )
            .then(a.kind.cmp(&b.kind))
            .then(a.id.cmp(&b.id))
    });
    (out, invalid)
}

fn target_json(
    candidate: &BlockedCandidate,
    own: &String,
    ids: &BTreeMap<&String, String>,
) -> Value {
    let mut out = json!({
        "type": candidate.target.type_str(),
        "id": candidate.target.id(),
        "models": candidate.target.models(),
    });
    let others: Vec<&String> = candidate
        .checks
        .iter()
        .filter(|c| *c != own)
        .filter_map(|c| ids.get(c))
        .collect();
    if !others.is_empty() {
        out["other_premises"] = json!(others);
    }
    if !candidate.prerequisites.is_empty() {
        out["prerequisites"] = json!(candidate.prerequisites);
    }
    out
}

/// Premises no check can confirm, merged, with what they block.
pub fn unverifiable(collection: &Collection, graph: &GraphWeights<'_>) -> Vec<Value> {
    let mut by_text: BTreeMap<&String, Vec<&UnlockTarget>> = BTreeMap::new();
    for candidate in &collection.blocked {
        for text in &candidate.unverifiable {
            by_text.entry(text).or_default().push(&candidate.target);
        }
    }
    by_text
        .into_iter()
        .map(|(text, targets)| json!({"assumption": text, "blocks": counts(&targets, graph)}))
        .collect()
}

/// Flags and inputs candidates also need, merged, with what they block.
pub fn prerequisites(collection: &Collection, graph: &GraphWeights<'_>) -> Vec<Value> {
    let mut by_unlocker: BTreeMap<&Unlocker, Vec<&UnlockTarget>> = BTreeMap::new();
    for candidate in &collection.blocked {
        for unlocker in &candidate.prerequisites {
            by_unlocker
                .entry(unlocker)
                .or_default()
                .push(&candidate.target);
        }
    }
    by_unlocker
        .into_iter()
        .map(|(unlocker, targets)| json!({"unlocker": unlocker, "blocks": counts(&targets, graph)}))
        .collect()
}

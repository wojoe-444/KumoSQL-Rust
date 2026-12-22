//! The metric consistency report: candidate clusters ranked by how much a difference matters,
//! with a suggested canonical member, the diff of every other member against it, and what the
//! crosswalk records say about each difference.
//!
//! * **Clusters** come from candidate discovery ([`cluster_metrics`]): warehouse columns and, when
//!   the caller supplies them, BI fields. A cluster is a group of metrics that are probably the
//!   same metric; the report says how they differ, never that they are equal.
//! * **Ranking** is `reach x severity x confidence`, and every factor is part of the output (see
//!   [`Ranking`]).
//! * **Canonical member**: the most-read member; on a tie the one whose model declares
//!   assertions; on a tie the smallest id.
//! * **Pairs** are the diffs ([`diff_metrics`]) of each other member against the canonical one.
//!   With a prover supplied by the caller, a pair whose two sides are proven equal is
//!   `proven_equivalent`; a proof that decides nothing never changes a pair.
//! * **Acknowledgements** are crosswalk records of status `differs` that pair the two columns
//!   (`kumosql equivalence add A B colA=colB --status differs --explanation ...`). A fresh one
//!   marks the pair `acknowledged`; an expired one (older than the maximum age, or undated when a
//!   maximum age is set) is reported as a stale acknowledgement and does **not** suppress.
//! * **Gate** ([`gate`]): a divergence (pair and difference kind) that is not in a baseline report
//!   and is not acknowledged. Acknowledged pairs never trip it.
//! * **Renderings**: Markdown for a pull request comment with a hard size cap, and SARIF.
//! * **Changes** ([`metric_consistency_changes`]): what a change does to the clusters of a base
//!   project.
//!
//! See `docs/metric-consistency.md`.

mod ack;
mod change;
mod gate;
mod render;

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use kumosql_pipeline::Pipeline;
use kumosql_prover::VerdictReason;

use super::{
    cluster_metrics, diff_metrics, metric_candidate_inputs, CandidateLabel, CandidatePair,
    CandidateStats, DifferenceKind, MetricCandidateInput, MetricCandidateOptions, MetricCluster,
    MetricDefinition, MetricDiff, MetricDifference, MetricId, Severity, SourceLocation,
};
use crate::equivalences::Equivalence;

pub use ack::{
    acknowledge_difference, default_crosswalk_dir, todays_date, AckState, AcknowledgementRecord,
    AcknowledgementReport, AcknowledgementRequest, OrphanedAcknowledgement, StaleAcknowledgement,
};
pub use change::{
    metric_consistency_changes, IntroducedDifference, MetricChangeFinding, MetricChangeKind,
    MetricChanges,
};
pub use gate::{baseline_keys, evaluate_gate, DivergenceKey, GateReport, FAIL_ON_NEW_DIVERGENCE};
pub use render::{
    render_consistency_markdown, render_consistency_sarif, MarkdownOptions, MARKDOWN_LIMIT,
};

/// The schema id of the JSON document.
pub const METRIC_CONSISTENCY_SCHEMA: &str = "kumosql/metric-consistency/v1";

/// Default maximum number of pairs proved in a single `metrics consistency --prove` run.
pub const DEFAULT_MAX_PROOFS: usize = 25;

/// How a prover is attached: given the canonical and the other member of a pair, whether the two
/// are proven equal. Only called for pairs that differ by definition and are not acknowledged.
pub type ProveFn<'a> = dyn Fn(&MetricId, &MetricId) -> PairProof + 'a;

/// What a prover decided about a pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProofStatus {
    /// Proven equal under the facts the proof lists (see `metric-proof`).
    Equivalent,
    /// A verified counterexample exists.
    Different,
    /// Not proven and no counterexample: the pair stays open.
    Unknown,
}

/// The outcome of proving one pair: only `equivalent` changes how the pair counts.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PairProof {
    pub status: ProofStatus,
    /// The prover's own words.
    pub detail: String,
    /// Why the pair stays open, for `unknown`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<VerdictReason>,
}

/// What `metric_consistency` is given besides the pipeline.
pub struct MetricConsistencyOptions<'a> {
    /// How candidates are found and clustered (selection, thresholds, abbreviations).
    pub candidates: MetricCandidateOptions,
    /// The metrics to cluster, and how many output columns were skipped as row-level values,
    /// when the caller built them (warehouse columns plus BI fields). `None`: the warehouse
    /// columns of the pipeline.
    pub inputs: Option<(Vec<MetricCandidateInput>, usize)>,
    /// The saved crosswalk entries; only those of status `differs` are read.
    pub acknowledgements: Vec<Equivalence>,
    /// The date (`YYYY-MM-DD`) acknowledgements are aged at. `None`: today.
    pub as_of: Option<String>,
    /// An acknowledgement verified more than this many days before `as_of` is stale. `None`: an
    /// acknowledgement never expires.
    pub max_age_days: Option<u32>,
    /// Keep only the first `top` clusters of the ranking (after `min_score`).
    pub top: Option<usize>,
    /// Keep only clusters whose rank score is at least this.
    pub min_score: f64,
    /// Decide pairs that differ by definition.
    pub prove: Option<&'a ProveFn<'a>>,
    /// Maximum number of pairs to call `prove` on (`None` or `Some(0)` = unlimited).
    pub max_proofs: Option<usize>,
}

impl Default for MetricConsistencyOptions<'_> {
    fn default() -> Self {
        MetricConsistencyOptions {
            candidates: MetricCandidateOptions::default(),
            inputs: None,
            acknowledgements: Vec::new(),
            as_of: None,
            max_age_days: None,
            top: None,
            min_score: 0.0,
            prove: None,
            max_proofs: None,
        }
    }
}

impl MetricConsistencyOptions<'_> {
    /// An error text when an option is not valid.
    pub fn validate(&self) -> Result<(), String> {
        self.candidates.validate()?;
        if !self.min_score.is_finite() || self.min_score < 0.0 {
            return Err("the minimum score must be a number not below 0".into());
        }
        if self.top == Some(0) {
            return Err("the top count must be at least 1".into());
        }
        if let Some(date) = &self.as_of {
            ack::parse_date(date).ok_or("the as-of date must be written YYYY-MM-DD")?;
        }
        Ok(())
    }
}

/// The weight of a severity in the ranking.
pub fn severity_weight(severity: Severity) -> u32 {
    match severity {
        Severity::Low => 1,
        Severity::Medium => 2,
        Severity::High => 3,
    }
}

/// What a pair is, from the diff, the crosswalk and the proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PairStatus {
    /// Nothing differs and nothing is unresolved.
    Identical,
    /// The definitions differ in at least one part, and nothing says the difference is intended.
    Divergent,
    /// The only differences are parts that could not be read. Not a divergence: it cannot be
    /// said that the pair differs.
    Unresolved,
    /// A fresh crosswalk `differs` entry covers the pair. Never fails a gate.
    Acknowledged,
    /// A crosswalk entry covers the pair but is older than the maximum age. Counts as divergent.
    StaleAcknowledgement,
    /// The definitions differ but the prover proved the two metrics equal.
    ProvenEquivalent,
}

impl PairStatus {
    /// Whether the pair's differences count against the cluster and the gate.
    pub fn is_open(self) -> bool {
        matches!(
            self,
            PairStatus::Divergent | PairStatus::StaleAcknowledgement
        )
    }

    pub fn name(self) -> &'static str {
        match self {
            PairStatus::Identical => "identical",
            PairStatus::Divergent => "divergent",
            PairStatus::Unresolved => "unresolved",
            PairStatus::Acknowledged => "acknowledged",
            PairStatus::StaleAcknowledgement => "stale_acknowledgement",
            PairStatus::ProvenEquivalent => "proven_equivalent",
        }
    }
}

/// One kind of difference of a pair, with the worst severity among the differences of that kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PairDivergence {
    pub difference: DifferenceKind,
    pub severity: Severity,
}

/// The crosswalk entry that covers a pair.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PairAcknowledgement {
    pub state: AckState,
    /// The known-difference rule the entry names.
    pub explanation: Option<String>,
    pub evidence: Option<String>,
    pub verified_at: Option<String>,
    /// Days from `verified_at` to the as-of date; `None` without a date.
    pub age_days: Option<i64>,
    pub max_age_days: Option<u32>,
    /// Why the entry is stale: `older_than_max_age` or `no_verified_at`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale_reason: Option<&'static str>,
}

/// The diff of one member against the canonical member.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConsistencyPair {
    pub canonical: MetricId,
    pub member: MetricId,
    /// The candidate score of the pair when candidate discovery scored it.
    pub candidate_score: Option<f64>,
    pub status: PairStatus,
    /// The kinds of difference, without the parts that could not be read.
    pub divergences: Vec<PairDivergence>,
    pub diff: MetricDiff,
    pub acknowledgement: Option<PairAcknowledgement>,
    pub proof: Option<PairProof>,
}

/// One member of a cluster.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ClusterMember {
    pub id: MetricId,
    pub name: String,
    pub canonical: bool,
    /// The models that read the metric.
    pub model_readers: Vec<String>,
    /// The other consumers: dashboards, sheets, workbooks.
    pub external_consumers: Vec<String>,
    /// The member's model declares an assertion (`nonNull`, `uniqueKey`, `uniqueKeys` or
    /// `rowConditions`). Always false for a field of a BI asset.
    pub has_assertions: bool,
    pub location: Option<SourceLocation>,
}

/// Why a member is the suggested canonical one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CanonicalRule {
    /// More readers than any other member.
    MostRead,
    /// Tied on readers; the only tied member whose model declares assertions.
    HasAssertions,
    /// Tied on readers and assertions; the smallest id.
    IdOrder,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Canonical {
    pub id: MetricId,
    pub rule: CanonicalRule,
    pub reason: String,
}

/// Consumer reach: how many places read the cluster's metrics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reach {
    /// `1 + model_readers + external_consumers`, so a metric nobody reads still ranks.
    pub value: u32,
    /// Distinct models that read any member.
    pub model_readers: u32,
    /// Distinct consumers outside the project (BI sheets, dashboards, workbooks) of any member.
    pub external_consumers: u32,
}

/// The severity of a cluster: the worst severity among its open differences.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SeverityInput {
    /// `max`: the worst, not the sum, so many small differences do not outrank one large one.
    pub aggregate: &'static str,
    /// The worst open severity; `None` when nothing is open.
    pub level: Option<Severity>,
    /// 3 for high, 2 medium, 1 low, 0 for nothing open.
    pub weight: u32,
    /// Open (pair, kind) differences by severity.
    pub high: u32,
    pub medium: u32,
    pub low: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Confidence {
    /// The candidate score of the cluster (the mean score of its pairs, 0 to 1).
    pub score: f64,
    pub label: CandidateLabel,
}

/// Every input of a cluster's rank score.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Ranking {
    pub reach: Reach,
    pub severity: SeverityInput,
    pub confidence: Confidence,
    /// `reach.value x severity.weight x confidence.score`, to four decimals.
    pub score: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClusterStatus {
    /// At least one pair is divergent or has a stale acknowledgement.
    Divergent,
    /// Every difference is covered by a fresh acknowledgement.
    Acknowledged,
    /// Some pair has only differences that could not be read.
    Unresolved,
    /// No pair differs by definition (or what differs is proven equal).
    Consistent,
}

impl ClusterStatus {
    pub fn name(self) -> &'static str {
        match self {
            ClusterStatus::Divergent => "divergent",
            ClusterStatus::Acknowledged => "acknowledged",
            ClusterStatus::Unresolved => "unresolved",
            ClusterStatus::Consistent => "consistent",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConsistencyCluster {
    pub id: String,
    /// The position in the ranking of all clusters, from 1.
    pub rank: usize,
    pub status: ClusterStatus,
    pub ranking: Ranking,
    pub members: Vec<ClusterMember>,
    pub canonical: Canonical,
    pub pairs: Vec<ConsistencyPair>,
    pub oversized: bool,
}

/// One difference kind of one pair, over every cluster: what a gate and a baseline read.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Divergence {
    pub cluster: String,
    /// The two members, ordered by id (not canonical first), so the entry is the same whichever
    /// member is canonical.
    pub a: MetricId,
    pub b: MetricId,
    pub difference: DifferenceKind,
    pub severity: Severity,
    pub status: PairStatus,
    pub explanation: String,
    /// Where each member is written.
    pub a_location: Option<SourceLocation>,
    pub b_location: Option<SourceLocation>,
    /// The member that is not the canonical one.
    pub member: MetricId,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ConsistencySummary {
    pub clusters_total: usize,
    pub clusters_shown: usize,
    pub omitted_by_top: usize,
    pub omitted_by_min_score: usize,
    /// Clusters (of all) with status `divergent`.
    pub divergent_clusters: usize,
    /// Open (pair, kind) differences over all clusters.
    pub open_divergences: usize,
    /// (pair, kind) differences covered by a fresh acknowledgement.
    pub acknowledged_divergences: usize,
    pub proven_equivalent_pairs: usize,
    pub stale_acknowledgements: usize,
    pub orphaned_acknowledgements: usize,
    /// Number of pairs sent to the prover (present when proving was enabled).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proofs_attempted: Option<usize>,
    /// Number of provable pairs skipped because `max_proofs` was reached (present when proving was
    /// enabled).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proofs_skipped: Option<usize>,
}

/// The report of `metric_consistency`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MetricConsistencyReport {
    pub summary: ConsistencySummary,
    /// The shown clusters, best first: rank score, then `meaning_backed` before `name_only`, then
    /// candidate score, then id.
    pub clusters: Vec<ConsistencyCluster>,
    /// Every difference of every pair of every cluster (shown or not), the input of a gate.
    pub divergences: Vec<Divergence>,
    pub acknowledgements: AcknowledgementReport,
    pub stats: CandidateStats,
}

/// The consistency report of a pipeline: see the module documentation. Options that are not valid
/// (see [`MetricConsistencyOptions::validate`]) are replaced by their defaults.
pub fn metric_consistency(
    pipeline: &Pipeline,
    options: &MetricConsistencyOptions<'_>,
) -> MetricConsistencyReport {
    let (inputs, not_metrics) = match &options.inputs {
        Some((inputs, skipped)) => (inputs.clone(), *skipped),
        None => metric_candidate_inputs(pipeline, &options.candidates),
    };
    let mut candidates = cluster_metrics(&inputs, &options.candidates);
    candidates.stats.not_metrics = not_metrics;
    build(pipeline, &inputs, &candidates, options)
}

fn build(
    pipeline: &Pipeline,
    inputs: &[MetricCandidateInput],
    candidates: &super::MetricCandidates,
    options: &MetricConsistencyOptions<'_>,
) -> MetricConsistencyReport {
    let by_id: BTreeMap<&MetricId, &MetricCandidateInput> =
        inputs.iter().map(|i| (&i.id, i)).collect();
    let acks = ack::Acknowledgements::new(pipeline, &options.acknowledgements, options);
    let mut built: Vec<ConsistencyCluster> = Vec::new();
    let mut divergences: Vec<Divergence> = Vec::new();
    let mut used_pairs: BTreeSet<(MetricId, MetricId)> = BTreeSet::new();
    let mut stale: Vec<StaleAcknowledgement> = Vec::new();

    for cluster in &candidates.clusters {
        let Some(members) = cluster
            .members
            .iter()
            .map(|id| by_id.get(id).copied())
            .collect::<Option<Vec<&MetricCandidateInput>>>()
        else {
            continue;
        };
        let (cluster_built, found) = build_cluster(
            pipeline,
            cluster,
            &members,
            &acks,
            &mut used_pairs,
            &mut stale,
        );
        divergences.extend(found);
        built.push(cluster_built);
    }

    // First sort by pre-proof ranking so any proof budget goes to the highest-ranked clusters first.
    sort_clusters(&mut built);

    let (proofs_attempted, proofs_skipped) = if let Some(prove) = options.prove {
        let budget = options.max_proofs.filter(|&n| n > 0);
        let mut attempted = 0usize;
        let mut skipped = 0usize;
        let mut proven_keys: BTreeSet<(String, MetricId, MetricId)> = BTreeSet::new();
        for c in &mut built {
            let mut changed = false;
            for pair in &mut c.pairs {
                if pair.divergences.is_empty() || pair.status == PairStatus::Acknowledged {
                    continue;
                }
                if budget.is_some_and(|cap| attempted >= cap) {
                    skipped += 1;
                    continue;
                }
                let outcome = prove(&pair.canonical, &pair.member);
                attempted += 1;
                if outcome.status == ProofStatus::Equivalent {
                    pair.status = PairStatus::ProvenEquivalent;
                    changed = true;
                    let (a, b) = sorted_pair(&pair.canonical, &pair.member);
                    proven_keys.insert((c.id.clone(), a, b));
                }
                pair.proof = Some(outcome);
            }
            if changed {
                c.status = cluster_status(&c.pairs);
                let confidence = c.ranking.confidence.clone();
                c.ranking = rank_from_confidence(&c.members, &c.pairs, confidence);
            }
        }
        if !proven_keys.is_empty() {
            for d in &mut divergences {
                if proven_keys.contains(&(d.cluster.clone(), d.a.clone(), d.b.clone())) {
                    d.status = PairStatus::ProvenEquivalent;
                }
            }
            // Re-sort after proven-equivalent pairs update cluster severity and rank scores.
            sort_clusters(&mut built);
        }
        (Some(attempted), Some(skipped))
    } else {
        (None, None)
    };

    let order: BTreeMap<String, usize> = built
        .iter()
        .enumerate()
        .map(|(i, c)| (c.id.clone(), i + 1))
        .collect();
    for (i, c) in built.iter_mut().enumerate() {
        c.rank = i + 1;
    }
    divergences.sort_by(|x, y| {
        (order[&x.cluster], &x.a, &x.b, x.difference).cmp(&(
            order[&y.cluster],
            &y.a,
            &y.b,
            y.difference,
        ))
    });

    stale.sort_by(|x, y| (&x.a, &x.b).cmp(&(&y.a, &y.b)));
    stale.dedup_by(|x, y| x.a == y.a && x.b == y.b);
    let acknowledgements = acks.report(pipeline, stale, used_pairs.len());

    let total = built.len();
    let kept_by_score: Vec<ConsistencyCluster> = built
        .iter()
        .filter(|c| c.ranking.score >= options.min_score)
        .cloned()
        .collect();
    let omitted_by_min_score = total - kept_by_score.len();
    let shown: Vec<ConsistencyCluster> = match options.top {
        Some(n) => kept_by_score.into_iter().take(n).collect(),
        None => kept_by_score,
    };
    let summary = ConsistencySummary {
        clusters_total: total,
        clusters_shown: shown.len(),
        omitted_by_top: total - omitted_by_min_score - shown.len(),
        omitted_by_min_score,
        divergent_clusters: built
            .iter()
            .filter(|c| c.status == ClusterStatus::Divergent)
            .count(),
        open_divergences: divergences.iter().filter(|d| d.status.is_open()).count(),
        acknowledged_divergences: divergences
            .iter()
            .filter(|d| d.status == PairStatus::Acknowledged)
            .count(),
        proven_equivalent_pairs: built
            .iter()
            .flat_map(|c| &c.pairs)
            .filter(|p| p.status == PairStatus::ProvenEquivalent)
            .count(),
        stale_acknowledgements: acknowledgements.stale.len(),
        orphaned_acknowledgements: acknowledgements.orphaned.len(),
        proofs_attempted,
        proofs_skipped,
    };
    MetricConsistencyReport {
        summary,
        clusters: shown,
        divergences,
        acknowledgements,
        stats: candidates.stats.clone(),
    }
}

fn has_assertions(pipeline: &Pipeline, id: &MetricId) -> bool {
    let MetricId::Column { model, .. } = id else {
        return false;
    };
    pipeline.models.get(model).is_some_and(|m| {
        !m.non_null.is_empty()
            || !m.assertion_unique_keys.is_empty()
            || !m.row_conditions.is_empty()
            || m.assertion_scope.claims.iter().any(|c| c.is_resolved())
    })
}

/// Models read by a member, and the consumers that are not models.
fn split_readers(pipeline: &Pipeline, consumers: &[String]) -> (Vec<String>, Vec<String>) {
    let mut models = BTreeSet::new();
    let mut external = BTreeSet::new();
    for c in consumers {
        if pipeline.models.contains_key(c) {
            models.insert(c.clone());
        } else {
            external.insert(c.clone());
        }
    }
    (models.into_iter().collect(), external.into_iter().collect())
}

fn pair_score<'a>(
    cluster: &'a MetricCluster,
    x: &MetricId,
    y: &MetricId,
) -> Option<&'a CandidatePair> {
    cluster
        .pairs
        .iter()
        .find(|p| (&p.a == x && &p.b == y) || (&p.a == y && &p.b == x))
}

/// The kinds of a diff worth acting on, one per kind (the worst severity, the first
/// explanation); the parts that could not be read are left out.
fn open_kinds(diff: &MetricDiff) -> Vec<(&MetricDifference, DifferenceKind)> {
    let mut by_kind: BTreeMap<DifferenceKind, &MetricDifference> = BTreeMap::new();
    for d in &diff.differences {
        if d.kind == DifferenceKind::Unresolved {
            continue;
        }
        match by_kind.get(&d.kind) {
            Some(existing) if existing.severity >= d.severity => {}
            _ => {
                by_kind.insert(d.kind, d);
            }
        }
    }
    by_kind.into_iter().map(|(k, d)| (d, k)).collect()
}

fn build_cluster(
    pipeline: &Pipeline,
    cluster: &MetricCluster,
    members: &[&MetricCandidateInput],
    acks: &ack::Acknowledgements<'_>,
    used_pairs: &mut BTreeSet<(MetricId, MetricId)>,
    stale: &mut Vec<StaleAcknowledgement>,
) -> (ConsistencyCluster, Vec<Divergence>) {
    // The members, with what reads them.
    let mut infos: Vec<ClusterMember> = members
        .iter()
        .map(|m| {
            let (model_readers, external_consumers) = split_readers(pipeline, &m.consumers);
            ClusterMember {
                id: m.id.clone(),
                name: m.name.clone(),
                canonical: false,
                model_readers,
                external_consumers,
                has_assertions: has_assertions(pipeline, &m.id),
                location: m.definition.location.clone(),
            }
        })
        .collect();

    // The canonical member: most read, then with assertions, then the smallest id.
    let readers = |m: &ClusterMember| m.model_readers.len() + m.external_consumers.len();
    let mut order: Vec<usize> = (0..infos.len()).collect();
    order.sort_by(|&x, &y| {
        let (a, b) = (&infos[x], &infos[y]);
        readers(b)
            .cmp(&readers(a))
            .then_with(|| b.has_assertions.cmp(&a.has_assertions))
            .then_with(|| a.id.cmp(&b.id))
    });
    let best = order[0];
    let runner_up = order.get(1).copied();
    let (rule, reason) = {
        let top = &infos[best];
        match runner_up {
            Some(next) if readers(&infos[next]) == readers(top) => {
                if infos[next].has_assertions == top.has_assertions {
                    (
                        CanonicalRule::IdOrder,
                        format!(
                            "tied with {} reader(s) and the same assertions; the smallest id",
                            readers(top)
                        ),
                    )
                } else {
                    (
                        CanonicalRule::HasAssertions,
                        format!(
                            "tied with {} reader(s); the only one of the tied members whose model declares assertions",
                            readers(top)
                        ),
                    )
                }
            }
            _ => (
                CanonicalRule::MostRead,
                format!("the most read member ({} reader(s))", readers(top)),
            ),
        }
    };
    infos[best].canonical = true;
    let canonical_id = infos[best].id.clone();
    let canonical_input = members[best];

    // The pairs: every other member against the canonical one.
    let mut pairs = Vec::new();
    let mut divergences = Vec::new();
    for (i, input) in members.iter().enumerate() {
        if i == best {
            continue;
        }
        let diff = diff_metrics(&canonical_input.definition, &input.definition);
        let kinds = open_kinds(&diff);
        let mut acknowledgement = None;
        let proof = None;
        let status = if kinds.is_empty() {
            if diff.equal_definitions {
                PairStatus::Identical
            } else {
                PairStatus::Unresolved
            }
        } else {
            let mut pair_status = PairStatus::Divergent;
            if let Some(found) = acks.find(&canonical_id, &input.id) {
                used_pairs.insert(sorted_pair(&canonical_id, &input.id));
                if found.state == AckState::Fresh {
                    pair_status = PairStatus::Acknowledged;
                } else {
                    pair_status = PairStatus::StaleAcknowledgement;
                    stale.push(StaleAcknowledgement {
                        a: sorted_pair(&canonical_id, &input.id).0,
                        b: sorted_pair(&canonical_id, &input.id).1,
                        explanation: found.explanation.clone(),
                        verified_at: found.verified_at.clone(),
                        age_days: found.age_days,
                        max_age_days: found.max_age_days,
                        reason: found.stale_reason.unwrap_or("older_than_max_age"),
                    });
                }
                acknowledgement = Some(found);
            }
            pair_status
        };
        let (a, b) = sorted_pair(&canonical_id, &input.id);
        for (difference, kind) in &kinds {
            divergences.push(Divergence {
                cluster: cluster.id.clone(),
                a: a.clone(),
                b: b.clone(),
                difference: *kind,
                severity: difference.severity,
                status,
                explanation: difference.explanation.clone(),
                a_location: location_of(members, &a),
                b_location: location_of(members, &b),
                member: input.id.clone(),
            });
        }
        pairs.push(ConsistencyPair {
            canonical: canonical_id.clone(),
            member: input.id.clone(),
            candidate_score: pair_score(cluster, &canonical_id, &input.id).map(|p| p.score),
            status,
            divergences: kinds
                .iter()
                .map(|(d, k)| PairDivergence {
                    difference: *k,
                    severity: d.severity,
                })
                .collect(),
            diff,
            acknowledgement,
            proof,
        });
    }
    pairs.sort_by(|x, y| x.member.cmp(&y.member));
    infos.sort_by(|x, y| x.id.cmp(&y.id));

    let status = cluster_status(&pairs);
    let ranking = rank(&infos, &pairs, cluster);
    (
        ConsistencyCluster {
            id: cluster.id.clone(),
            rank: 0,
            status,
            ranking,
            members: infos,
            canonical: Canonical {
                id: canonical_id,
                rule,
                reason,
            },
            pairs,
            oversized: cluster.oversized,
        },
        divergences,
    )
}

fn location_of(members: &[&MetricCandidateInput], id: &MetricId) -> Option<SourceLocation> {
    members
        .iter()
        .find(|m| &m.id == id)
        .and_then(|m| m.definition.location.clone())
}

fn sorted_pair(x: &MetricId, y: &MetricId) -> (MetricId, MetricId) {
    if x <= y {
        (x.clone(), y.clone())
    } else {
        (y.clone(), x.clone())
    }
}

fn sort_clusters(built: &mut [ConsistencyCluster]) {
    built.sort_by(|a, b| {
        b.ranking
            .score
            .total_cmp(&a.ranking.score)
            .then_with(|| a.ranking.confidence.label.cmp(&b.ranking.confidence.label))
            .then_with(|| {
                b.ranking
                    .confidence
                    .score
                    .total_cmp(&a.ranking.confidence.score)
            })
            .then_with(|| a.id.cmp(&b.id))
    });
}

fn cluster_status(pairs: &[ConsistencyPair]) -> ClusterStatus {
    if pairs.iter().any(|p| p.status.is_open()) {
        ClusterStatus::Divergent
    } else if pairs.iter().any(|p| p.status == PairStatus::Acknowledged) {
        ClusterStatus::Acknowledged
    } else if pairs.iter().any(|p| p.status == PairStatus::Unresolved) {
        ClusterStatus::Unresolved
    } else {
        ClusterStatus::Consistent
    }
}

fn rank(members: &[ClusterMember], pairs: &[ConsistencyPair], cluster: &MetricCluster) -> Ranking {
    let confidence = Confidence {
        score: cluster.score,
        label: cluster.label,
    };
    rank_from_confidence(members, pairs, confidence)
}

fn rank_from_confidence(
    members: &[ClusterMember],
    pairs: &[ConsistencyPair],
    confidence: Confidence,
) -> Ranking {
    let models: BTreeSet<&String> = members.iter().flat_map(|m| &m.model_readers).collect();
    let external: BTreeSet<&String> = members.iter().flat_map(|m| &m.external_consumers).collect();
    let reach = Reach {
        value: 1 + models.len() as u32 + external.len() as u32,
        model_readers: models.len() as u32,
        external_consumers: external.len() as u32,
    };
    let (mut high, mut medium, mut low) = (0u32, 0u32, 0u32);
    for pair in pairs.iter().filter(|p| p.status.is_open()) {
        for d in &pair.divergences {
            match d.severity {
                Severity::High => high += 1,
                Severity::Medium => medium += 1,
                Severity::Low => low += 1,
            }
        }
    }
    let level = if high > 0 {
        Some(Severity::High)
    } else if medium > 0 {
        Some(Severity::Medium)
    } else if low > 0 {
        Some(Severity::Low)
    } else {
        None
    };
    let weight = level.map_or(0, severity_weight);
    let score = kumosql_core::num::round_half_away(
        f64::from(reach.value) * f64::from(weight) * confidence.score,
        4,
    );
    Ranking {
        reach,
        severity: SeverityInput {
            aggregate: "max",
            level,
            weight,
            high,
            medium,
            low,
        },
        confidence,
        score,
    }
}

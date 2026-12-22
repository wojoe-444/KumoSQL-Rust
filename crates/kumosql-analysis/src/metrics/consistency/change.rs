//! What a change does to the metric clusters: a new member of a cluster, or a member whose
//! definition now diverges from the rest.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use kumosql_pipeline::Pipeline;

use super::{open_kinds, MetricCandidateInput, MetricCandidateOptions, MetricDefinition, MetricId};
use crate::metrics::{
    cluster_metrics, diff_metrics, metric_candidate_inputs, DifferenceKind, Severity,
};

/// What happened to a metric of a cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricChangeKind {
    /// The change adds a metric that clusters with others.
    NewMember,
    /// The change edits a metric's definition and it now differs from another member in a way it
    /// did not before.
    DivergedMember,
}

/// A difference the change introduces between the changed metric and another member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntroducedDifference {
    /// The other member of the cluster.
    pub against: MetricId,
    pub difference: DifferenceKind,
    pub severity: Severity,
    pub explanation: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricChangeFinding {
    pub kind: MetricChangeKind,
    /// The id of the cluster in the head project.
    pub cluster: String,
    /// The members of the cluster in the head project.
    pub cluster_members: Vec<MetricId>,
    /// The cluster (at least one of its members) was already a cluster, or part of one, in the
    /// base project.
    pub cluster_existed_in_base: bool,
    /// The metric the change adds or edits.
    pub metric: MetricId,
    /// The differences the change introduces; empty for a new member that matches every other
    /// member's definition.
    pub introduced: Vec<IntroducedDifference>,
    /// One sentence naming the cluster and the new differences.
    pub summary: String,
}

/// The findings of a change report.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MetricChanges {
    /// Sorted by cluster id, then metric.
    pub findings: Vec<MetricChangeFinding>,
}

type Definitions<'a> = BTreeMap<&'a MetricId, &'a MetricDefinition>;

fn definitions(inputs: &[MetricCandidateInput]) -> Definitions<'_> {
    inputs.iter().map(|i| (&i.id, &i.definition)).collect()
}

fn kinds(
    a: &MetricDefinition,
    b: &MetricDefinition,
) -> BTreeMap<DifferenceKind, (Severity, String)> {
    let diff = diff_metrics(a, b);
    open_kinds(&diff)
        .into_iter()
        .map(|(d, kind)| (kind, (d.severity, d.explanation.clone())))
        .collect()
}

/// Compare the metric clusters of two versions of a project. A metric of a head cluster that does
/// not exist in the base is a [`MetricChangeKind::NewMember`]; one whose meaning changed (its
/// definition differs ignoring file locations and names) is a
/// [`MetricChangeKind::DivergedMember`] when it now has a kind of difference from another member
/// that the base pair did not have. Differences between two members that did not change are
/// never reported.
pub fn metric_consistency_changes(
    base: &Pipeline,
    head: &Pipeline,
    options: &MetricCandidateOptions,
) -> MetricChanges {
    let (base_inputs, _) = metric_candidate_inputs(base, options);
    let (head_inputs, _) = metric_candidate_inputs(head, options);
    let base_defs = definitions(&base_inputs);
    let head_defs = definitions(&head_inputs);
    let base_clusters = cluster_metrics(&base_inputs, options);
    let head_clusters = cluster_metrics(&head_inputs, options);
    let base_members: BTreeSet<&MetricId> = base_clusters
        .clusters
        .iter()
        .flat_map(|c| &c.members)
        .collect();

    let mut findings = Vec::new();
    for cluster in &head_clusters.clusters {
        let existed = cluster.members.iter().any(|m| base_members.contains(m));
        // The members that are new, or whose meaning changed.
        let mut changed: BTreeMap<&MetricId, MetricChangeKind> = BTreeMap::new();
        for m in &cluster.members {
            let Some(head_def) = head_defs.get(m) else {
                continue;
            };
            match base_defs.get(m) {
                None => {
                    changed.insert(m, MetricChangeKind::NewMember);
                }
                Some(base_def) if base_def.semantic_view() != head_def.semantic_view() => {
                    changed.insert(m, MetricChangeKind::DivergedMember);
                }
                Some(_) => {}
            }
        }
        for (&metric, &kind) in &changed {
            let Some(head_def) = head_defs.get(metric) else {
                continue;
            };
            let mut introduced = Vec::new();
            for other in &cluster.members {
                if other == metric {
                    continue;
                }
                // A pair of two changed metrics is reported once, under the smaller id.
                if changed.contains_key(other) && other < metric {
                    continue;
                }
                let Some(other_def) = head_defs.get(other) else {
                    continue;
                };
                let now = kinds(head_def, other_def);
                let before = match (base_defs.get(metric), base_defs.get(other)) {
                    (Some(a), Some(b)) => kinds(a, b),
                    _ => BTreeMap::new(),
                };
                for (difference, (severity, explanation)) in now {
                    if !before.contains_key(&difference) {
                        introduced.push(IntroducedDifference {
                            against: other.clone(),
                            difference,
                            severity,
                            explanation,
                        });
                    }
                }
            }
            if kind == MetricChangeKind::DivergedMember && introduced.is_empty() {
                continue;
            }
            let name = |id: &MetricId| id.key();
            let summary = match (kind, introduced.is_empty()) {
                (MetricChangeKind::NewMember, true) => format!(
                    "{} is a new member of metric cluster {} and matches the definition of the other members",
                    name(metric),
                    cluster.id
                ),
                (MetricChangeKind::NewMember, false) => format!(
                    "{} is a new member of metric cluster {} and introduces {}",
                    name(metric),
                    cluster.id,
                    list(&introduced)
                ),
                (MetricChangeKind::DivergedMember, _) => format!(
                    "{} now diverges from the rest of metric cluster {}: {}",
                    name(metric),
                    cluster.id,
                    list(&introduced)
                ),
            };
            findings.push(MetricChangeFinding {
                kind,
                cluster: cluster.id.clone(),
                cluster_members: cluster.members.clone(),
                cluster_existed_in_base: existed,
                metric: metric.clone(),
                introduced,
                summary,
            });
        }
    }
    findings.sort_by(|a, b| (&a.cluster, &a.metric).cmp(&(&b.cluster, &b.metric)));
    MetricChanges { findings }
}

fn list(introduced: &[IntroducedDifference]) -> String {
    let kinds: BTreeSet<&str> = introduced.iter().map(|i| i.difference.name()).collect();
    let against: BTreeSet<String> = introduced.iter().map(|i| i.against.key()).collect();
    format!(
        "{} (against {})",
        kinds.into_iter().collect::<Vec<_>>().join(", "),
        against.into_iter().collect::<Vec<_>>().join(", ")
    )
}

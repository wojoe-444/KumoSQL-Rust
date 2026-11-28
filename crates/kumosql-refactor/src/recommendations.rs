//! The recommendation record: where work repeats, who relies on it, the proposed change and how it
//! would be verified. Anything the caller does not supply renders as `"unknown"`; nothing is guessed.
//! A graph never proves that nothing outside it reads an output, so consumers are at most `partial`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use kumosql_pipeline::GraphResult;
use kumosql_rewrite::Verification;
use serde_json::{json, Value};

pub const UNKNOWN: &str = "unknown";

/// One place the same work is computed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepeatLocation {
    pub node: String,
    pub location: Option<String>,
}

impl RepeatLocation {
    pub fn to_json(&self) -> Value {
        json!({"node": self.node, "where": self.location.as_deref().unwrap_or(UNKNOWN)})
    }
}

/// What the builder needs from repeat detection and ranking.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecommendationInput {
    pub repeats: Vec<RepeatLocation>,
    pub title: Option<String>,
    pub proposed_change: Option<String>,
    pub rule: Option<String>,
    /// The evidence label the change must reach before acceptance.
    pub required_label: Option<String>,
    /// Steps that would be run (nothing here is a result).
    pub verification_plan: Vec<String>,
}

/// The four-part record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recommendation {
    pub title: String,
    pub repeats: Vec<RepeatLocation>,
    pub consumers: Option<Vec<String>>,
    pub consumers_completeness: String,
    pub consumer_gaps: Vec<String>,
    pub proposed_change: String,
    pub rule: String,
    pub verification_required: String,
    pub verification_plan: Vec<String>,
    pub evidence_label: String,
    pub evidence_reason: String,
}

impl Recommendation {
    pub fn to_json(&self) -> Value {
        json!({
            "title": self.title,
            "repeats": if self.repeats.is_empty() { json!(UNKNOWN) } else { json!(self.repeats.iter().map(RepeatLocation::to_json).collect::<Vec<_>>()) },
            "consumers": match &self.consumers { Some(c) => json!(c), None => json!(UNKNOWN) },
            "consumers_completeness": self.consumers_completeness,
            "consumer_gaps": self.consumer_gaps,
            "proposed_change": self.proposed_change,
            "rule": self.rule,
            "verification": {"required": self.verification_required, "plan": self.verification_plan,
                             "plan_known": !self.verification_plan.is_empty()},
            "evidence": {"label": self.evidence_label, "reason": self.evidence_reason},
        })
    }

    pub fn to_text(&self) -> String {
        let mut lines = vec![
            self.title.clone(),
            String::new(),
            "Where the work repeats:".into(),
        ];
        if self.repeats.is_empty() {
            lines.push(format!("  {UNKNOWN}"));
        } else {
            for r in &self.repeats {
                lines.push(format!(
                    "  - {}: {}",
                    r.node,
                    r.location.as_deref().unwrap_or(UNKNOWN)
                ));
            }
        }
        lines.push(format!(
            "Who relies on it ({}):",
            self.consumers_completeness
        ));
        match &self.consumers {
            None => lines.push(format!("  {UNKNOWN}")),
            Some(c) if c.is_empty() => lines.push("  none found in the supplied graph".into()),
            Some(c) => lines.extend(c.iter().map(|x| format!("  - {x}"))),
        }
        lines.extend(self.consumer_gaps.iter().map(|g| format!("  gap: {g}")));
        lines.push("Proposed change:".into());
        lines.push(format!("  {}", self.proposed_change));
        lines.push(format!("  rule: {}", self.rule));
        lines.push("How it would be verified:".into());
        lines.push(format!("  required: {}", self.verification_required));
        if self.verification_plan.is_empty() {
            lines.push(format!("  plan: {UNKNOWN}"));
        } else {
            lines.extend(self.verification_plan.iter().map(|s| format!("  - {s}")));
        }
        lines.push(format!(
            "Evidence so far: {} ({})",
            self.evidence_label, self.evidence_reason
        ));
        lines.join("\n")
    }
}

fn consumers(
    repeats: &[RepeatLocation],
    graph: Option<&GraphResult>,
) -> (Option<Vec<String>>, String, Vec<String>) {
    let Some(graph) = graph else {
        return (None, "unknown".into(), vec!["no graph supplied".into()]);
    };
    let mut ids: BTreeMap<String, String> = BTreeMap::new();
    let mut labels: BTreeMap<String, String> = BTreeMap::new();
    for node in &graph.nodes {
        ids.insert(node.id.clone(), node.id.clone());
        ids.insert(node.key.clone(), node.id.clone());
        labels.insert(node.id.clone(), node.key.clone());
    }
    let mut children: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for edge in &graph.edges {
        children
            .entry(edge.upstream.as_str())
            .or_default()
            .insert(edge.downstream.as_str());
    }
    let mut gaps = Vec::new();
    let mut start = Vec::new();
    for r in repeats {
        match ids.get(&r.node).or_else(|| ids.get(&r.node.to_lowercase())) {
            Some(id) => start.push(id.clone()),
            None => gaps.push(format!("repeat node not in graph: {}", r.node)),
        }
    }
    if start.is_empty() {
        if gaps.is_empty() {
            gaps.push("no repeat nodes to look up".into());
        }
        return (None, "unknown".into(), gaps);
    }
    let mut seen: BTreeSet<String> = start.iter().cloned().collect();
    let mut found: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<String> = start.into_iter().collect();
    while let Some(node) = queue.pop_front() {
        for next in children.get(node.as_str()).into_iter().flatten() {
            if seen.insert(next.to_string()) {
                found.insert(next.to_string());
                queue.push_back(next.to_string());
            }
        }
    }
    if !graph.edges.iter().any(|e| e.observed) {
        gaps.push(
            "no observed reads supplied; readers outside the loaded project are invisible".into(),
        );
    }
    if let Some(diagnostics) = graph.to_json()["diagnostics"].as_array() {
        for d in diagnostics {
            gaps.push(format!(
                "{}: {}",
                d["code"].as_str().unwrap_or(""),
                d["count"]
            ));
        }
    }
    let mut list: Vec<String> = found
        .iter()
        .map(|k| labels.get(k).cloned().unwrap_or_else(|| k.clone()))
        .collect();
    list.sort();
    (Some(list), "partial".into(), gaps)
}

/// Assemble the record; unsupplied parts stay `"unknown"`.
pub fn build_recommendation(
    spec: &RecommendationInput,
    graph: Option<&GraphResult>,
    verification: Option<&Verification>,
) -> Recommendation {
    let (consumers, completeness, gaps) = consumers(&spec.repeats, graph);
    let (label, reason) = match verification {
        Some(v) => (v.status.as_str().to_string(), v.reason.clone()),
        None => (
            UNKNOWN.to_string(),
            "no verification has been run".to_string(),
        ),
    };
    Recommendation {
        title: spec.title.clone().unwrap_or_else(|| UNKNOWN.into()),
        repeats: spec.repeats.clone(),
        consumers,
        consumers_completeness: completeness,
        consumer_gaps: gaps,
        proposed_change: spec
            .proposed_change
            .clone()
            .unwrap_or_else(|| UNKNOWN.into()),
        rule: spec.rule.clone().unwrap_or_else(|| UNKNOWN.into()),
        verification_required: spec
            .required_label
            .clone()
            .unwrap_or_else(|| UNKNOWN.into()),
        verification_plan: spec.verification_plan.clone(),
        evidence_label: label,
        evidence_reason: reason,
    }
}

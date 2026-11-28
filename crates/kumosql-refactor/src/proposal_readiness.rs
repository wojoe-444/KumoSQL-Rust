//! Readiness gate for refactoring proposals.
//!
//! A proposal is ready only when every affected consumer has a verification result and each result
//! is `proven` or `unchanged` (`planner_checked` does not count). Anything missing is `unknown`,
//! never a pass: a consumer without a result, a proposal without a consumer list or with one flagged
//! incomplete (an explicit `<unresolved readers>` row is added), or a label that is not known.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_rewrite::{verify_rewrite, Verification, VerificationCheck, VerificationStatus};
use serde_json::{json, Map, Value};

pub const UNKNOWN: &str = "unknown";
pub const UNRESOLVED_CONSUMERS: &str = "<unresolved readers>";
pub const READY_LABELS: &[&str] = &["proven", "unchanged"];

fn known_labels() -> BTreeSet<&'static str> {
    VerificationStatus::ALL.iter().map(|s| s.as_str()).collect()
}

/// Verification outcome for one consumer, with the reason behind it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsumerResult {
    pub node: String,
    pub label: String,
    pub reason: String,
}

impl ConsumerResult {
    pub fn to_json(&self) -> Value {
        json!({"node": self.node, "label": self.label})
    }

    pub fn from_verification(node: &str, v: &Verification) -> Self {
        ConsumerResult {
            node: node.into(),
            label: v.status.as_str().into(),
            reason: v.reason.clone(),
        }
    }
}

fn normalize(label: &str, reason: &str) -> (String, String) {
    if label == UNKNOWN {
        return (UNKNOWN.into(), reason.into());
    }
    if !known_labels().contains(label) {
        return (
            UNKNOWN.into(),
            format!("Unrecognized verification label '{label}'."),
        );
    }
    (label.into(), reason.into())
}

/// The proposal in the UI shape with a label per consumer, `ready` and `not_ready_reasons`.
/// `proposal.consumers` holds `{"node": ...}` objects or node names; `consumers_complete: false`
/// marks an incomplete list. A label embedded on a consumer is used when `results` has none.
pub fn assess_proposal(proposal: &Value, results: &BTreeMap<String, ConsumerResult>) -> Value {
    let empty = Map::new();
    let map = proposal.as_object().unwrap_or(&empty);
    let mut entries: Vec<(String, Option<(String, String)>)> = Vec::new();
    for item in map
        .get("consumers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let (node, embedded) = match item {
            Value::Object(o) => (
                o.get("node").and_then(Value::as_str).map(str::to_string),
                o.get("label").and_then(Value::as_str).map(str::to_string),
            ),
            Value::String(s) => (Some(s.clone()), None),
            _ => (None, None),
        };
        let Some(node) = node.filter(|n| !n.is_empty()) else {
            continue;
        };
        let result = results
            .get(&node)
            .map(|r| (r.label.clone(), r.reason.clone()))
            .or_else(|| embedded.map(|l| (l, String::new())));
        entries.push((node, result));
    }
    let mut consumers: Vec<Value> = Vec::new();
    let mut reasons: Vec<String> = Vec::new();
    let mut seen = BTreeSet::new();
    let mut labels: Vec<String> = Vec::new();
    for (node, result) in &entries {
        if !seen.insert(node.clone()) {
            continue;
        }
        let (label, reason) = match result {
            None => (
                UNKNOWN.to_string(),
                "No verification result for this consumer.".to_string(),
            ),
            Some((label, reason)) => normalize(label, reason),
        };
        consumers.push(json!({"node": node, "label": label}));
        if !READY_LABELS.contains(&label.as_str()) {
            reasons.push(if reason.is_empty() {
                format!("{node}: {label}")
            } else {
                format!("{node}: {label} ({reason})")
            });
        }
        labels.push(label);
    }
    let incomplete = map.get("consumers_complete") == Some(&Value::Bool(false));
    if entries.is_empty() {
        reasons.push("The proposal has no consumer list, so its effect is unknown.".into());
    } else if incomplete {
        reasons.push("The consumer list is incomplete; some readers were not identified.".into());
    }
    if entries.is_empty() || incomplete {
        consumers.push(json!({"node": UNRESOLVED_CONSUMERS, "label": UNKNOWN}));
        labels.push(UNKNOWN.into());
    }
    let ready = !labels.is_empty() && labels.iter().all(|l| READY_LABELS.contains(&l.as_str()));
    let mut out: Map<String, Value> = map
        .iter()
        .filter(|(k, _)| k.as_str() != "consumers" && k.as_str() != "consumers_complete")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    out.insert("consumers".into(), Value::Array(consumers));
    out.insert("ready".into(), json!(ready));
    out.insert("not_ready_reasons".into(), json!(reasons));
    Value::Object(out)
}

/// Verify one consumer with the rewrite verifier. `before_sql`/`after_sql` must be the consumer's
/// effective query before and after the proposal (the changed model inlined). Missing text is
/// `unknown`.
pub fn verify_consumer(
    before_sql: Option<&str>,
    after_sql: Option<&str>,
    node: &str,
    planner_check: Option<VerificationCheck>,
) -> ConsumerResult {
    match (before_sql, after_sql) {
        (Some(b), Some(a)) if !b.trim().is_empty() && !a.trim().is_empty() => {
            ConsumerResult::from_verification(node, &verify_rewrite(b, a, planner_check))
        }
        _ => ConsumerResult {
            node: node.into(),
            label: UNKNOWN.into(),
            reason: "The consumer's before/after query is not available.".into(),
        },
    }
}

/// [`verify_consumer`] for every consumer of a proposal (`queries`: node -> (before, after)).
pub fn verify_consumers(
    proposal: &Value,
    queries: &BTreeMap<String, (Option<String>, Option<String>)>,
) -> BTreeMap<String, ConsumerResult> {
    let mut out = BTreeMap::new();
    for item in proposal
        .get("consumers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let node = match item {
            Value::Object(o) => o.get("node").and_then(Value::as_str),
            Value::String(s) => Some(s.as_str()),
            _ => None,
        };
        let Some(node) = node.filter(|n| !n.is_empty()) else {
            continue;
        };
        let (before, after) = queries.get(node).cloned().unwrap_or((None, None));
        out.insert(
            node.to_string(),
            verify_consumer(before.as_deref(), after.as_deref(), node, None),
        );
    }
    out
}

/// Assess several proposals; `results` maps a proposal id to its per-consumer results.
pub fn assess_proposals(
    proposals: &[Value],
    results: &BTreeMap<String, BTreeMap<String, ConsumerResult>>,
) -> Vec<Value> {
    let empty = BTreeMap::new();
    proposals
        .iter()
        .map(|p| {
            let id = match p.get("id") {
                Some(Value::String(s)) => s.clone(),
                Some(v) => v.to_string(),
                None => "None".into(),
            };
            assess_proposal(p, results.get(&id).unwrap_or(&empty))
        })
        .collect()
}

//! The CI gate: new metric divergences against a baseline.

use std::collections::BTreeSet;

use serde::Serialize;
use serde_json::Value;

use super::{Divergence, MetricConsistencyReport, MetricId, METRIC_CONSISTENCY_SCHEMA};

/// The name `--fail-on` takes for this gate.
pub const FAIL_ON_NEW_DIVERGENCE: &str = "new-metric-divergence";

/// A divergence as a baseline stores it: the two metrics (in key order) and the kind of
/// difference. Which member is canonical, the cluster id and the status are not part of it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct DivergenceKey {
    pub a: String,
    pub b: String,
    pub difference: String,
}

fn key_of(a: &MetricId, b: &MetricId, difference: &str) -> DivergenceKey {
    let (x, y) = (a.key(), b.key());
    let (a, b) = if x <= y { (x, y) } else { (y, x) };
    DivergenceKey {
        a,
        b,
        difference: difference.to_string(),
    }
}

impl Divergence {
    /// The key a baseline compares.
    pub fn key(&self) -> DivergenceKey {
        key_of(&self.a, &self.b, self.difference.name())
    }
}

/// The divergences a previous `kumosql/metric-consistency/v1` document records (every one it
/// lists, whatever its status: a divergence that was acknowledged or proven equal when the
/// baseline was written is not new). An error text when the document is not one.
pub fn baseline_keys(document: &Value) -> Result<BTreeSet<DivergenceKey>, String> {
    if document["schema"] != METRIC_CONSISTENCY_SCHEMA {
        return Err(format!(
            "the baseline is not a {METRIC_CONSISTENCY_SCHEMA} document"
        ));
    }
    let Some(list) = document["divergences"].as_array() else {
        return Err("the baseline has no divergences list".into());
    };
    let mut keys = BTreeSet::new();
    for (i, entry) in list.iter().enumerate() {
        let id = |side: &str| -> Result<MetricId, String> {
            serde_json::from_value(entry[side].clone())
                .map_err(|_| format!("divergences[{i}].{side} is not a metric id"))
        };
        let Some(kind) = entry["difference"].as_str() else {
            return Err(format!("divergences[{i}].difference is missing"));
        };
        keys.insert(key_of(&id("a")?, &id("b")?, kind));
    }
    Ok(keys)
}

/// What a gate found.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GateReport {
    pub fail_on: Vec<String>,
    /// `--fail-on` was given: a tripped gate fails the run. False when the baseline was only
    /// asked for, to show what is new.
    pub enforced: bool,
    /// Divergences the baseline lists.
    pub baseline_entries: usize,
    /// At least one new divergence.
    pub tripped: bool,
    /// The divergences that are open (divergent or with a stale acknowledgement) and not in the
    /// baseline: what tripped the gate.
    pub new_divergences: Vec<Divergence>,
    /// Open divergences the baseline already had.
    pub known_divergences: usize,
    /// Divergences covered by a fresh acknowledgement: never counted.
    pub acknowledged: usize,
}

/// Compare the divergences of every cluster (not only the shown ones) with a baseline.
/// Acknowledged pairs never trip the gate; a stale acknowledgement does not protect its pair.
pub fn evaluate_gate(
    report: &MetricConsistencyReport,
    baseline: &BTreeSet<DivergenceKey>,
) -> GateReport {
    let mut new_divergences = Vec::new();
    let mut known = 0;
    let mut acknowledged = 0;
    for d in &report.divergences {
        if d.status == super::PairStatus::Acknowledged {
            acknowledged += 1;
        } else if d.status.is_open() {
            if baseline.contains(&d.key()) {
                known += 1;
            } else {
                new_divergences.push(d.clone());
            }
        }
    }
    GateReport {
        fail_on: vec![FAIL_ON_NEW_DIVERGENCE.to_string()],
        enforced: false,
        baseline_entries: baseline.len(),
        tripped: !new_divergences.is_empty(),
        new_divergences,
        known_divergences: known,
        acknowledged,
    }
}

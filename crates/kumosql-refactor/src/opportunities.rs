//! Rank savings opportunities by savings, frequency and downstream reach.
//!
//! The ranking is pure: it takes opportunity records that already carry cost figures and returns the
//! `opportunities[]` shape. Every priced entry carries exactly one basis (`measured`, `estimate` or
//! `upper_bound`); bases are never compared with each other. An entry without a figure is still
//! listed, last, with `savings: null`.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::GraphResult;
use serde_json::{json, Map, Value};

pub const BASES: &[&str] = &["measured", "estimate", "upper_bound"];

/// One candidate opportunity with the cost data joined to it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct OpportunityInput {
    pub id: String,
    pub title: String,
    pub savings_value: Option<f64>,
    pub savings_basis: Option<String>,
    pub savings_range: Option<(f64, f64)>,
    pub measured_cost: Option<f64>,
    pub runs: Option<u64>,
    pub window_days: Option<f64>,
    pub downstream_reach: usize,
    /// Documented fields carried through unchanged.
    pub extra: Map<String, Value>,
}

impl OpportunityInput {
    /// Check the savings fields: a basis or range needs a value, a value needs a known basis, is not
    /// negative and lies within its range.
    pub fn validate(&self) -> Result<(), String> {
        let Some(value) = self.savings_value else {
            if self.savings_basis.is_some() || self.savings_range.is_some() {
                return Err(format!(
                    "{}: basis or range given without a savings value",
                    self.id
                ));
            }
            return Ok(());
        };
        if !self
            .savings_basis
            .as_deref()
            .is_some_and(|b| BASES.contains(&b))
        {
            return Err(format!(
                "{}: savings basis must be one of {}, got {:?}",
                self.id,
                BASES.join(", "),
                self.savings_basis
            ));
        }
        if value < 0.0 {
            return Err(format!("{}: savings value must not be negative", self.id));
        }
        if let Some((low, high)) = self.savings_range {
            if !(low <= value && value <= high) {
                return Err(format!(
                    "{}: savings value must lie within its range",
                    self.id
                ));
            }
        }
        Ok(())
    }
}

/// Describe run frequency; `unknown` when no run data exists.
pub fn frequency_label(runs: Option<u64>, window_days: Option<f64>) -> String {
    let (Some(runs), Some(days)) = (runs, window_days) else {
        return "unknown".into();
    };
    if days <= 0.0 {
        return "unknown".into();
    }
    let per_day = runs as f64 / days;
    if per_day >= 0.9 {
        return if per_day < 1.5 {
            "daily".into()
        } else {
            format!("{:.0} per day", per_day)
        };
    }
    if per_day >= 0.9 / 7.0 {
        return "weekly".into();
    }
    if per_day >= 0.9 / 31.0 {
        return "monthly".into();
    }
    format!("{runs} runs in {} days", crate::util::fmt_g(days))
}

/// Transitive downstream nodes of `node_id` (a graph node id).
pub fn downstream_reach(graph: &GraphResult, node_id: &str) -> usize {
    reach(graph, &[node_id.to_string()])
}

/// Transitive readers of `keys`, not counting the keys themselves.
pub fn reach(graph: &GraphResult, keys: &[String]) -> usize {
    let mut children: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for edge in &graph.edges {
        children
            .entry(edge.upstream.as_str())
            .or_default()
            .insert(edge.downstream.as_str());
    }
    let start: BTreeSet<String> = keys.iter().map(|k| k.to_lowercase()).collect();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut stack: Vec<&str> = start.iter().map(String::as_str).collect();
    while let Some(node) = stack.pop() {
        for child in children.get(node).into_iter().flatten() {
            if !start.contains(*child) && seen.insert(child) {
                stack.push(child);
            }
        }
    }
    seen.len()
}

fn tier(item: &OpportunityInput) -> usize {
    match (item.savings_value, item.savings_basis.as_deref()) {
        (Some(_), Some("measured")) => 0,
        (Some(_), Some("estimate")) => 1,
        (Some(_), Some("upper_bound")) => 2,
        _ => 3,
    }
}

/// `opportunities[]` entries, best first, with 1-based ranks.
pub fn rank_opportunities(items: &[OpportunityInput]) -> Result<Vec<Value>, String> {
    for item in items {
        item.validate()?;
    }
    let mut sorted: Vec<&OpportunityInput> = items.iter().collect();
    sorted.sort_by(|a, b| {
        tier(a)
            .cmp(&tier(b))
            .then(
                b.savings_value
                    .unwrap_or(0.0)
                    .total_cmp(&a.savings_value.unwrap_or(0.0)),
            )
            .then(b.runs.unwrap_or(0).cmp(&a.runs.unwrap_or(0)))
            .then(b.downstream_reach.cmp(&a.downstream_reach))
            .then(a.id.cmp(&b.id))
    });
    Ok(sorted
        .into_iter()
        .enumerate()
        .map(|(index, item)| {
            let savings = item.savings_value.map(|value| {
                let mut s = json!({"value": value, "basis": item.savings_basis});
                if let Some((low, high)) = item.savings_range {
                    s["range"] = json!([low, high]);
                }
                s
            });
            let mut entry = json!({
                "id": item.id, "rank": index + 1, "title": item.title, "savings": savings,
                "measured_cost": item.measured_cost,
                "frequency": frequency_label(item.runs, item.window_days),
                "downstream_reach": item.downstream_reach,
            });
            if let Some(map) = entry.as_object_mut() {
                for (k, v) in &item.extra {
                    map.entry(k.clone()).or_insert_with(|| v.clone());
                }
            }
            entry
        })
        .collect())
}

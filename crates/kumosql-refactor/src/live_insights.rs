//! The cost and change-report views, built from a loaded project and its job history.
//!
//! When an input is missing the payload says what to load. Nothing here makes up numbers: a figure
//! appears only when the data behind it was supplied. Repeated work is listed with the *measured*
//! cost of the models that repeat it; no saving is estimated (`savings: null`), because that needs a
//! proposed change.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_analysis::repeated_work::{repeated_work_report, RepeatOptions};
use kumosql_pipeline::{build_query_graph, GraphOptions, ObservedRead, Pipeline};
use serde_json::{json, Map, Value};

use crate::costs::{build_cost, CostOptions, ObservedJob, TIB};
use crate::opportunities::{rank_opportunities, reach, OpportunityInput};
use crate::query_sources::{ObservedReadsSource, SourceRegistry};
use crate::workspace::Workspace;

pub const MAX_OPPORTUNITIES: usize = 50;

/// Days in a `{start, end}` window (at least one), or `None`.
pub fn window_days(window: &Value) -> Option<f64> {
    let start = crate::util::parse_iso(window.get("start")?.as_str()?)?;
    let end = crate::util::parse_iso(window.get("end")?.as_str()?)?;
    Some(((end - start).num_milliseconds() as f64 / 86_400_000.0).max(1.0))
}

fn model_names(pipeline: &Pipeline) -> BTreeMap<String, String> {
    let mut names = BTreeMap::new();
    for (key, model) in &pipeline.models {
        names.insert(key.clone(), key.clone());
        let short = [&model.target.schema, &model.target.name]
            .iter()
            .filter(|p| !p.is_empty())
            .map(|p| p.as_str())
            .collect::<Vec<_>>()
            .join(".");
        if !short.is_empty() {
            names.entry(short).or_insert_with(|| key.clone());
        }
    }
    names
}

/// Repeated work with the measured cost of the models that repeat it, ranked by that cost.
pub fn opportunities(
    pipeline: &Pipeline,
    reads: &[Value],
    nodes: &BTreeMap<String, Value>,
    window: &Value,
    keep: Option<&BTreeSet<String>>,
    unit_value: &dyn Fn(u64) -> Value,
) -> Vec<Value> {
    let found = repeated_work_report(pipeline, &RepeatOptions::default())["opportunities"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if found.is_empty() {
        return Vec::new();
    }
    let names = model_names(pipeline);
    let observed: Vec<ObservedRead> = reads
        .iter()
        .filter_map(|r| ObservedRead::from_json(r).ok())
        .collect();
    let graph = build_query_graph(pipeline, &observed, &GraphOptions::default());
    let days = window_days(window);
    let mut items = Vec::new();
    for item in &found {
        let keys: BTreeSet<String> = item["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter_map(|m| names.get(m).cloned())
            .collect();
        if let Some(keep) = keep {
            if keys.is_disjoint(keep) {
                continue;
            }
        }
        let priced: Vec<&Value> = keys.iter().filter_map(|k| nodes.get(k)).collect();
        let billed: u64 = priced
            .iter()
            .filter_map(|n| n["bytes_billed"].as_u64())
            .sum();
        let runs: u64 = priced.iter().filter_map(|n| n["runs"].as_u64()).sum();
        let mut extra = Map::new();
        for key in ["repeats", "occurrences", "certainty", "kind"] {
            extra.insert(key.into(), item.get(key).cloned().unwrap_or(Value::Null));
        }
        extra.insert("consumers".into(), json!([]));
        items.push(OpportunityInput {
            id: item["id"].as_str().unwrap_or("").to_string(),
            title: item["title"].as_str().unwrap_or("").to_string(),
            measured_cost: (!nodes.is_empty())
                .then(|| unit_value(billed).as_f64())
                .flatten(),
            runs: (!nodes.is_empty()).then_some(runs),
            window_days: if nodes.is_empty() { None } else { days },
            downstream_reach: reach(&graph, &keys.iter().cloned().collect::<Vec<_>>()),
            extra,
            ..OpportunityInput::default()
        });
    }
    let mut ranked = rank_opportunities(&items).unwrap_or_default();
    ranked.sort_by(|a, b| {
        let ca = a["measured_cost"].as_f64().unwrap_or(0.0);
        let cb = b["measured_cost"].as_f64().unwrap_or(0.0);
        cb.total_cmp(&ca)
            .then(a["rank"].as_u64().cmp(&b["rank"].as_u64()))
    });
    ranked.truncate(MAX_OPPORTUNITIES);
    for (index, row) in ranked.iter_mut().enumerate() {
        row["rank"] = json!(index + 1);
    }
    ranked
}

/// The `/api/cost` payload for a loaded project. `reads` is the (scoped) job history; `keep` the
/// model keys in view (`None`: all); `rate` a price per TiB billed.
pub fn cost_payload(
    ws: &Workspace,
    pipeline: &Pipeline,
    reads: &[Value],
    rate: Option<f64>,
    keep: Option<&BTreeSet<String>>,
) -> Result<Value, String> {
    if let Some(rate) = rate {
        if !(rate > 0.0 && rate < 1e6) {
            return Err("price per TiB must be a positive number".into());
        }
    }
    let mut payload = json!({
        "has_jobs": !reads.is_empty(), "needs_jobs": reads.is_empty(),
        "unit": "bytes_billed", "currency": null, "basis": null, "window": {"start": null, "end": null},
        "totals": null, "nodes": [], "unattributed": [], "counts": null,
    });
    let mut nodes: BTreeMap<String, Value> = BTreeMap::new();
    if !reads.is_empty() {
        let jobs: Vec<ObservedJob> = reads.iter().map(ObservedJob::from_record).collect();
        let mut built = build_cost(
            pipeline,
            &jobs,
            &CostOptions {
                usd_per_tib: rate,
                ..CostOptions::default()
            },
        );
        if let Some(keep) = keep {
            let kept: Vec<Value> = built["nodes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|n| n["node"].as_str().is_some_and(|k| keep.contains(k)))
                .cloned()
                .collect();
            built["nodes"] = Value::Array(kept);
        }
        for key in [
            "unit",
            "currency",
            "basis",
            "window",
            "totals",
            "nodes",
            "unattributed",
            "counts",
        ] {
            payload[key] = built[key].clone();
        }
        for node in built["nodes"].as_array().into_iter().flatten() {
            if let Some(key) = node["node"].as_str() {
                nodes.insert(key.to_string(), node.clone());
            }
        }
    }
    let unit_value = |billed: u64| -> Value {
        match rate {
            Some(rate) => {
                crate::util::num(crate::util::round_to(billed as f64 / TIB as f64 * rate, 6))
            }
            None => json!(billed),
        }
    };
    let window = payload["window"].clone();
    payload["opportunities"] = json!(opportunities(
        pipeline,
        reads,
        &nodes,
        &window,
        keep,
        &unit_value
    ));
    payload["rules"] = rule_catalog();
    let unit = payload["unit"]
        .as_str()
        .unwrap_or("bytes_billed")
        .to_string();
    payload["validated"] = crate::savings::load(ws).summary(&unit, 1);
    Ok(payload)
}

/// The cost rule catalog (`rules[]`): no outcome is claimed until it is measured.
pub fn rule_catalog() -> Value {
    Value::Array(
        kumosql_rewrite::cost_rule_catalog()
            .iter()
            .map(|r| {
                json!({"id": r.id, "name": r.name, "state": r.state, "safe_when": r.safe_when,
                       "requires": r.requires, "outcome": "Not yet measured", "measured_outcome": null})
            })
            .collect(),
    )
}

/// Label counts over changed models (proof, planner and synthetic agreement kept apart).
pub fn evidence_coverage(changes: &[Value]) -> Value {
    let mut counts: BTreeMap<&str, usize> = ["proven", "planner_checked", "unproven", "failed"]
        .iter()
        .map(|k| (*k, 0))
        .collect();
    let (mut agreed, mut useful) = (0, 0);
    for change in changes {
        let label = change["verification"]["label"].as_str().unwrap_or("");
        let slot = if counts.contains_key(label) {
            label
        } else {
            "unproven"
        };
        *counts.get_mut(slot).expect("known") += 1;
        let passed = label != "failed"
            && change["verification"]["checks"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|c| c["kind"] == "synthetic_results" && c["outcome"] == "passed");
        agreed += passed as usize;
        useful += (passed || label == "proven") as usize;
    }
    let mut out =
        json!({"changed": changes.len(), "synthetic_agreed": agreed, "useful_evidence": useful});
    for (k, v) in counts {
        out[k] = json!(v);
    }
    out
}

/// The query sources of a loaded project (the project itself and its job history).
pub fn sources(pipeline: &Pipeline, label: &str, from_git: bool, reads: &[Value]) -> Vec<Value> {
    let mut out = vec![json!({
        "name": "Dataform project", "kind": "compiled models", "state": "connected", "matched": null,
        "detail": format!("{} models from {label}{}", pipeline.models.len(), if from_git { "" } else { " (not loaded from git)" }),
    })];
    if reads.is_empty() {
        out.push(json!({"name": "Job history", "kind": "observed reads", "state": "not_enabled", "matched": null,
                        "detail": "Load a job-history export to compare against what actually ran."}));
    } else {
        let mut registry = SourceRegistry::new();
        let _ = registry.register(Box::new(ObservedReadsSource::new(
            reads.to_vec(),
            "Job history",
        )));
        out.extend(registry.to_json(pipeline));
    }
    out
}

/// The `/api/changes` payload around a change report (`None` until a comparison ran).
pub fn changes_payload(
    report: Option<&Value>,
    proposals: Vec<Value>,
    sources: Vec<Value>,
) -> Value {
    let mut payload = json!({"report": report, "proposals": proposals, "sources": sources});
    if let Some(report) = report {
        let changed: Vec<Value> = report["changes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|c| c["kind"] != "unchanged")
            .cloned()
            .collect();
        payload["evidence_coverage"] = evidence_coverage(&changed);
        payload["ci"] = crate::ci_check::build_check(Some(report), false);
    }
    payload
}

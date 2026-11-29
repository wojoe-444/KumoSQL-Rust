//! The Cost and Change reports views, built from the loaded project, its job history and (for
//! change reports) a comparison against another git branch.
//!
//! Nothing here makes up numbers: a figure appears only when the data behind it was supplied.
//! Repeated work comes from the background analysis ([`crate::live::repeated_work`]) and is listed
//! with the *measured* cost of the models that repeat it; no saving is estimated.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use kumosql_pipeline::{build_query_graph, GraphOptions, Pipeline};
use kumosql_refactor::change_report::{build_change_report, ReportOptions};
use kumosql_refactor::costs::{build_cost, CostOptions, ObservedJob, TIB};
use kumosql_refactor::live_insights::{self, window_days, MAX_OPPORTUNITIES};
use kumosql_refactor::opportunities::{rank_opportunities, reach, OpportunityInput};
use kumosql_refactor::{catalogs, tags};
use serde_json::{json, Map, Value};

use crate::app::App;
use crate::live::{self, Loaded};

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
fn opportunities(
    pipeline: &Pipeline,
    found: &[Value],
    reads: &[Value],
    nodes: &BTreeMap<String, Value>,
    window: &Value,
    keep: Option<&BTreeSet<String>>,
    unit_value: &dyn Fn(u64) -> Value,
) -> Vec<Value> {
    if found.is_empty() {
        return Vec::new();
    }
    let names = model_names(pipeline);
    let graph = build_query_graph(
        pipeline,
        &live::observed_reads(reads),
        &GraphOptions::default(),
    );
    let days = window_days(window);
    let mut items = Vec::new();
    for item in found {
        let keys: BTreeSet<String> = item["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter_map(|m| names.get(m).cloned())
            .collect();
        if keep.is_some_and(|keep| keys.is_disjoint(keep)) {
            continue;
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

/// `GET /api/cost`. Needs a loaded project; with job history it adds measured cost per asset and
/// what could not be attributed. `rate` is a price per TiB billed; without one, values are bytes.
pub fn cost_payload(app: &App, scope: Option<&str>, rate: Option<f64>) -> Result<Value, String> {
    let Some(current) = live::loaded(app) else {
        return Ok(live::empty_payload(
            app,
            "project",
            "Load a Dataform project to see where the same work repeats.",
            scope,
        ));
    };
    if let Some(waiting) = live::pending_payload(app, &current) {
        return Ok(waiting);
    }
    if let Some(rate) = rate {
        if !(rate > 0.0 && rate < 1e6) {
            return Err("price per TiB must be a positive number".into());
        }
    }
    let ws = app.workspace();
    let filter = live::filtered(app, &ws, &current, scope, true)?;
    let all_reads = live::job_records(app);
    let mut payload = json!({
        "source": live::source_info(app), "scope": filter.plan_json(),
        "has_jobs": !filter.reads.is_empty(), "needs_jobs": all_reads.is_empty(),
        "unit": "bytes_billed", "currency": null, "basis": null, "window": {"start": null, "end": null},
        "totals": null, "nodes": [], "unattributed": [], "counts": null,
    });
    let mut nodes: BTreeMap<String, Value> = BTreeMap::new();
    if !filter.reads.is_empty() {
        let jobs: Vec<ObservedJob> = filter.reads.iter().map(ObservedJob::from_record).collect();
        let mut built = build_cost(
            &current.pipeline,
            &jobs,
            &CostOptions {
                usd_per_tib: rate,
                ..CostOptions::default()
            },
        );
        if let Some(keep) = &filter.keep {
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
            Some(rate) => kumosql_refactor::util::num(kumosql_refactor::util::round_to(
                billed as f64 / TIB as f64 * rate,
                6,
            )),
            None => json!(billed),
        }
    };
    let found = live::repeated_work(app, &current)["opportunities"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let window = payload["window"].clone();
    payload["opportunities"] = json!(opportunities(
        &current.pipeline,
        &found,
        &filter.reads,
        &nodes,
        &window,
        filter.keep.as_ref(),
        &unit_value,
    ));
    payload["rules"] = live_insights::rule_catalog();
    let unit = payload["unit"]
        .as_str()
        .unwrap_or("bytes_billed")
        .to_string();
    payload["validated"] = kumosql_refactor::savings::load(&ws).summary(&unit, 1);
    Ok(payload)
}

fn proposals(app: &App, current: &Loaded) -> Vec<Value> {
    let reads = live::job_records(app);
    // proposals are advisory; the rest of the page must still load
    crate::console::catch(|| live::shared_logic(app, current, &reads)).unwrap_or_else(|failure| {
        app.console.log_failure(
            "shared-logic proposals failed (the page is shown without them)",
            &failure.with_code("KS-ANALYSIS"),
        );
        Vec::new()
    })
}

/// `GET /api/changes`. Guided refactors and query sources come from the project alone; the change
/// report appears after a comparison with another branch ([`compare_branch`]).
pub fn changes_payload(app: &App, scope: Option<&str>) -> Result<Value, String> {
    let Some(current) = live::loaded(app) else {
        return Ok(live::empty_payload(
            app,
            "project",
            "Load a Dataform git repository to compare branches.",
            scope,
        ));
    };
    if let Some(waiting) = live::pending_payload(app, &current) {
        return Ok(waiting);
    }
    let ws = app.workspace();
    let filter = live::filtered(app, &ws, &current, scope, false)?;
    let reads = live::job_records(app);
    let sources = live_insights::sources(
        &current.pipeline,
        &current.label,
        current.remote.is_some(),
        &reads,
    );
    let mut payload =
        live_insights::changes_payload(current.report.as_ref(), proposals(app, &current), sources);
    payload["source"] = live::source_info(app);
    payload["scope"] = filter.plan_json();
    payload["can_compare"] = json!(current.remote.is_some());
    payload["remote_branch"] = json!(current.remote.as_ref().and_then(|r| r.actual.clone()));
    Ok(payload)
}

/// `POST /api/changes/compare`: compare the loaded project (head) with another branch of the same
/// git remote. Runs git because the request asked for it; the report is kept in memory only.
pub fn compare_branch(
    app: &Arc<App>,
    base: &Value,
    refresh: bool,
    scope: Option<&str>,
) -> Result<Value, String> {
    let current = live::loaded(app).ok_or(live::NOT_LOADED)?;
    let Some(remote) = current.remote.clone() else {
        return Err(
            "change reports compare git branches; load the project from a git repository first"
                .into(),
        );
    };
    let Some(base_branch) = base.as_str().map(str::trim).filter(|b| !b.is_empty()) else {
        return Err("enter the branch to compare against".into());
    };
    let ws = app.workspace();
    let keep = match scope {
        Some(name) => live::filtered(app, &ws, &current, Some(name), false)?.keep,
        None => None,
    };
    let _busy = app.live.busy("Comparing branches");
    let fetch = |branch: Option<&str>| {
        kumosql_pipeline::git_repo::fetch_project_with(&app.git, &remote.url, branch, refresh)
            .map_err(|e| crate::redact::sanitize_credentials(&e.to_string()))
    };
    let base_project = fetch(Some(base_branch))?;
    let head_project = fetch(remote.branch.as_deref())?;
    let options = live::load_options(app);
    let base_pipeline = kumosql_pipeline::git_repo::pipeline_from_fetched(&base_project, &options);
    let head_pipeline = kumosql_pipeline::git_repo::pipeline_from_fetched(&head_project, &options);
    let catalog = live::catalog_tables(app, &ws);
    let values = app.cached_values(&ws);
    let owned = |pipeline: &Pipeline| {
        let objects = tags::collect_objects(Some(pipeline), &catalog);
        catalogs::owned(&ws, &objects, &values)
    };
    let report = build_change_report(
        &base_pipeline,
        &head_pipeline,
        &ReportOptions {
            title: Some(format!("{} → {}", base_project.branch, head_project.branch)),
            base_label: Some(format!("{} @ {}", base_project.branch, base_project.commit)),
            head_label: Some(format!("{} @ {}", head_project.branch, head_project.commit)),
            scope: keep,
            owned: Some((owned(&base_pipeline), owned(&head_pipeline))),
            ..ReportOptions::default()
        },
    );
    live::set_report(app, current.id, report);
    changes_payload(app, scope)
}

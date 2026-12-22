//! Architectural plan steps (`apply_cube_plan`, `replace_stand_in`) and the `plan-refactor`
//! planner. A synthetic shop project with invented names, offline: every final state is proved
//! against the ORIGINAL project, never against a step's own start.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use kumosql_contracts::stand_in::StandInContract;
use kumosql_prover::admission::AdmissionPolicy;
use kumosql_refactor::project_reduction::keep_set::{KeepPolicy, UsageRef};
use kumosql_refactor::project_reduction::stack::{
    apply_plan, apply_plan_with, parse_plan, PlanDocument, PlanInputs, PlanRun, StandInContracts,
};
use kumosql_refactor::project_reduction::{plan_refactor, PlanRefactorInputs, ReduceOptions};
use serde_json::{json, Value};

const SETTINGS: &str = "defaultProject: acme\ndefaultDataset: analytics\n";
const BY_STORE: &str = "config { type: \"table\" }\nSELECT store_id, SUM(amount) AS net_sales, COUNT(*) AS orders\nFROM ${ref(\"shop\", \"orders\")}\nGROUP BY store_id\n";
const BY_CUSTOMER: &str = "config { type: \"table\" }\nSELECT customer_id, SUM(amount) AS net_sales\nFROM ${ref(\"shop\", \"orders\")}\nGROUP BY customer_id\n";
const PAYMENTS: &str = "config { type: \"view\" }\nSELECT order_id, amount FROM ${ref(\"shop\", \"events\")} WHERE kind = 'payment'\n";
const LEGACY: &str = "config { type: \"table\" }\nSELECT order_id, SUM(amount) AS total FROM ${ref(\"stg_payments\")} GROUP BY order_id\n";
const CANONICAL: &str = "config { type: \"table\" }\nSELECT order_id, amount AS order_total FROM ${ref(\"shop\", \"orders\")}\n";
const BIG_ORDERS: &str = "config { type: \"table\" }\nSELECT t.order_id, t.total FROM ${ref(\"legacy_order_totals\")} AS t WHERE t.total > 100\n";
const PAID_CTE: &str = "WITH paid AS (\n  SELECT o.order_id, o.customer_id, o.amount, c.segment\n  FROM ${ref(\"shop\", \"orders\")} AS o\n  JOIN ${ref(\"shop\", \"customers\")} AS c ON o.customer_id = c.customer_id\n  WHERE o.status = 'paid'\n)\n";

fn project() -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    let mut put = |path: &str, text: String| {
        files.insert(path.to_string(), text);
    };
    put("workflow_settings.yaml", SETTINGS.into());
    for table in ["orders", "customers", "events"] {
        put(
            &format!("definitions/sources/{table}.sqlx"),
            format!("config {{ type: \"declaration\", schema: \"shop\", name: \"{table}\" }}\n"),
        );
    }
    put("definitions/marts/sales_by_store.sqlx", BY_STORE.into());
    put(
        "definitions/marts/sales_by_customer.sqlx",
        BY_CUSTOMER.into(),
    );
    put("definitions/staging/stg_payments.sqlx", PAYMENTS.into());
    put("definitions/legacy/legacy_order_totals.sqlx", LEGACY.into());
    put("definitions/core/order_totals.sqlx", CANONICAL.into());
    put("definitions/marts/big_orders.sqlx", BIG_ORDERS.into());
    put(
        "definitions/marts/vip_paid.sqlx",
        format!("config {{ type: \"table\" }}\n{PAID_CTE}SELECT order_id, amount FROM paid WHERE segment = 'vip'\n"),
    );
    put(
        "definitions/marts/paid_by_segment.sqlx",
        format!("config {{ type: \"table\" }}\n{PAID_CTE}SELECT segment, order_id FROM paid\n"),
    );
    put(
        "definitions/marts/unused_report.sqlx",
        "config { type: \"view\" }\nSELECT customer_id FROM ${ref(\"shop\", \"customers\")}\n"
            .into(),
    );
    // read by no model: only a usage export keeps it
    put(
        "definitions/marts/dashboard_feed.sqlx",
        "config { type: \"view\" }\nSELECT customer_id, segment FROM ${ref(\"shop\", \"customers\")}\n".into(),
    );
    files
}

fn contract(overrides: Value) -> StandInContract {
    let mut doc = json!({
        "schema": "kumosql/stand-in/v1", "id": "order-totals",
        "stand_in": "analytics.legacy_order_totals", "canonical": "analytics.order_totals",
        "mode": "equivalent", "key_coverage": "exact", "keys": ["order_id"],
        "column_map": [{"stand_in": "total", "canonical": "order_total"}]
    });
    for (k, v) in overrides.as_object().unwrap() {
        doc[k] = v.clone();
    }
    StandInContract::from_json(&doc.to_string()).unwrap()
}

fn options(data: bool, usage: bool) -> ReduceOptions {
    ReduceOptions {
        source_columns: json!({
            "acme.shop.orders": {"columns": {"order_id": "INT64", "customer_id": "INT64", "store_id": "INT64", "amount": "INT64", "status": "STRING"}},
            "acme.shop.customers": {"columns": {"customer_id": "INT64", "segment": "STRING"}},
            "acme.shop.events": {"columns": {"event_id": "INT64", "order_id": "INT64", "kind": "STRING", "amount": "INT64"}}
        })
        .as_object()
        .unwrap()
        .clone(),
        admission: AdmissionPolicy {
            authorized_facts: data,
            accept_error_scope: true,
            authorized_column_types: false,
        },
        keep_policy: KeepPolicy {
            usage: if usage {
                vec![UsageRef {
                    table: "analytics.dashboard_feed".into(),
                    source: "bi.csv".into(),
                }]
            } else {
                Vec::new()
            },
            ..KeepPolicy::default()
        },
        ..ReduceOptions::default()
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn keep() -> Vec<String> {
    strings(&[
        "sales_by_store",
        "sales_by_customer",
        "big_orders",
        "vip_paid",
        "paid_by_segment",
    ])
}

fn shared(contracts: Vec<StandInContract>) -> PlanInputs {
    PlanInputs {
        stand_ins: StandInContracts {
            shared: contracts,
            ..StandInContracts::default()
        },
    }
}

fn plan(steps: Value, keep: &[&str]) -> PlanDocument {
    parse_plan(&json!({"schema": "kumosql/plan/v1", "keep": keep, "steps": steps}).to_string())
        .unwrap()
}

fn labels(run: &PlanRun) -> BTreeMap<String, String> {
    run.verification
        .outputs
        .iter()
        .map(|o| {
            (
                o.model.rsplit('.').next().unwrap().to_string(),
                o.label.to_string(),
            )
        })
        .collect()
}

fn holds(label: &str) -> bool {
    matches!(label, "proven" | "proven_with_assumptions" | "unchanged")
}

// ------------------------------------------------------------------------ apply_cube_plan

#[test]
fn a_cube_plan_step_moves_aggregate_models_onto_a_shared_cube_and_the_final_state_proves() {
    let plan = plan(
        json!([{"op": "apply_cube_plan"}, {"op": "reduce", "rewrite": false}]),
        &["sales_by_store", "sales_by_customer"],
    );
    let run = apply_plan(project(), &plan, &[], &options(false, false)).unwrap();
    let cube = &run.steps[0];
    assert_eq!(cube.op, "apply_cube_plan");
    assert_eq!(cube.status, "applied", "{:?}", cube.notes);
    assert_eq!(cube.detail["derived_request"], true);
    assert_eq!(cube.detail["cubes"][0]["id"], "shared_1");
    assert!(cube.detail["savings"]["savings"].as_f64().unwrap() > 0.0);
    assert!(!cube.detail["build_order"].as_array().unwrap().is_empty());
    let moved: Vec<&str> = cube.detail["consumers"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["verdict"] == "proven")
        .map(|c| c["model"].as_str().unwrap())
        .collect();
    assert_eq!(moved, ["sales_by_customer", "sales_by_store"]);
    assert!(run.result.contains_key("definitions/marts/shared_1.sqlx"));
    assert!(run.result["definitions/marts/sales_by_store.sqlx"].contains("shared_1"));
    // the final proof is against the original: both outputs hold
    assert!(
        run.verification.verified(),
        "{:#?}",
        run.verification.outputs
    );
    let labels = labels(&run);
    assert_eq!(labels["sales_by_store"], "proven_with_assumptions");
    assert_eq!(labels["sales_by_customer"], "proven_with_assumptions");
    // the sweep dropped what neither output needs, the stand-in and its upstream with it
    let removed = &run.steps[1].detail["removed"];
    assert!(
        removed.to_string().contains("legacy_order_totals"),
        "{removed}"
    );
    assert!(!run
        .result
        .contains_key("definitions/legacy/legacy_order_totals.sqlx"));
}

#[test]
fn a_cube_plan_step_with_an_inline_request_that_rewrites_nothing_changes_nothing() {
    let request = json!({
        "request": "kumosql/cube-plan-request/v1",
        "outputs": [{"id": "not_a_model", "fact": "shop.orders", "group_by": ["shop.orders.store_id"],
                     "measures": [{"name": "n", "agg": "count"}]}]
    });
    let plan = plan(
        json!([{"op": "apply_cube_plan", "request": request}]),
        &["sales_by_store"],
    );
    let run = apply_plan(project(), &plan, &[], &options(false, false)).unwrap();
    assert_eq!(run.steps[0].status, "no_change");
    assert_eq!(run.steps[0].detail["derived_request"], false);
    assert_eq!(run.result, project());
}

#[test]
fn a_cube_plan_step_refuses_an_invalid_request_when_the_plan_is_read() {
    let text =
        json!({"keep": ["x"], "steps": [{"op": "apply_cube_plan", "request": {"outputs": 3}}]})
            .to_string();
    let error = parse_plan(&text).unwrap_err().0;
    assert!(error.starts_with("step 1:"), "{error}");
    assert!(!error.contains('3'), "{error}");
    let text =
        json!({"keep": ["x"], "steps": [{"op": "replace_stand_in", "contract": " "}]}).to_string();
    assert!(parse_plan(&text).is_err());
    // the contract defaults to all
    let text = json!({"keep": ["x"], "steps": [{"op": "replace_stand_in"}]}).to_string();
    let parsed = parse_plan(&text).unwrap();
    assert_eq!(
        serde_json::to_value(&parsed.steps[0]).unwrap(),
        json!({"op": "replace_stand_in", "contract": "all"})
    );
}

// ----------------------------------------------------------------------- replace_stand_in

fn stand_in_plan() -> PlanDocument {
    plan(
        json!([{"op": "replace_stand_in"}, {"op": "reduce", "rewrite": false}]),
        &["big_orders"],
    )
}

#[test]
fn a_stand_in_under_data_admission_moves_its_readers_and_the_sweep_drops_its_upstream() {
    let run = apply_plan_with(
        project(),
        &stand_in_plan(),
        &[],
        &options(true, false),
        &shared(vec![contract(json!({}))]),
    )
    .unwrap();
    let step = &run.steps[0];
    assert_eq!(step.status, "applied", "{:?} {:#}", step.notes, step.detail);
    assert_eq!(step.detail["contracts"][0]["status"], "applied");
    assert_eq!(
        step.detail["contracts"][0]["rewritten"],
        json!(["acme.analytics.big_orders"])
    );
    let reader = &run.result["definitions/marts/big_orders.sqlx"];
    assert!(reader.contains("${ref(\"order_totals\")}"), "{reader}");
    // the column-map rewrite: mapped columns renamed, the output name kept
    assert!(reader.contains("t.order_total AS total"), "{reader}");
    assert!(reader.contains("t.order_total > 100"), "{reader}");
    assert_eq!(run.stand_in_rewrites.len(), 1);
    for gone in [
        "definitions/legacy/legacy_order_totals.sqlx",
        "definitions/staging/stg_payments.sqlx",
        "definitions/sources/events.sqlx",
    ] {
        assert!(!run.result.contains_key(gone), "{gone} should be dropped");
    }
    assert!(
        run.verification.verified(),
        "{:#?}",
        run.verification.outputs
    );
    let output = &run.verification.outputs[0];
    assert_eq!(output.label, "proven_with_assumptions");
    assert!(output
        .assumptions
        .iter()
        .any(|a| a.starts_with("stand-in contract order-totals:")));
    assert!(run.stand_in_checks.is_empty());
}

#[test]
fn without_data_admission_the_stand_in_is_refused_with_its_check_sql_and_nothing_moves() {
    let run = apply_plan_with(
        project(),
        &stand_in_plan(),
        &[],
        &options(false, false),
        &shared(vec![contract(json!({}))]),
    )
    .unwrap();
    assert_eq!(run.steps[0].status, "not_applied");
    assert!(run.steps[0].changed_files.is_empty());
    assert_eq!(run.stand_in_checks.len(), 1);
    let check = &run.stand_in_checks[0];
    assert_eq!(check["reasons"][0]["code"], "data_not_admitted");
    let sql = check["sql"].as_str().unwrap();
    assert!(sql.contains("FULL OUTER JOIN"), "{sql}");
    // the reader still reads the stand-in, so the sweep keeps it and its upstream
    assert!(run
        .result
        .contains_key("definitions/legacy/legacy_order_totals.sqlx"));
    assert_eq!(run.result["definitions/marts/big_orders.sqlx"], BIG_ORDERS);
    assert!(run.verification.verified());
    assert!(run
        .verification
        .assumptions()
        .iter()
        .all(|a| !a.contains("stand-in")));
}

#[test]
fn a_contract_that_does_not_state_equal_rows_is_refused_even_under_data_admission() {
    for (overrides, code) in [
        (
            json!({"mode": "consistent", "key_coverage": "subset"}),
            "key_coverage_unverified",
        ),
        (
            json!({"preconditions": ["amount > 0"]}),
            "preconditions_unverified",
        ),
        (
            json!({"column_map": [{"stand_in": "total", "canonical": "order_total", "tolerance": 0.5}]}),
            "tolerance",
        ),
    ] {
        let run = apply_plan_with(
            project(),
            &stand_in_plan(),
            &[],
            &options(true, false),
            &shared(vec![contract(overrides)]),
        )
        .unwrap();
        assert_eq!(run.steps[0].status, "not_applied", "{code}");
        let codes: Vec<&str> = run.stand_in_checks[0]["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["code"].as_str().unwrap())
            .collect();
        assert!(codes.contains(&code), "{codes:?}");
    }
}

#[test]
fn a_reader_outside_the_contract_keeps_reading_the_stand_in() {
    let mut files = project();
    files.insert(
        "definitions/marts/legacy_audit.sqlx".into(),
        "config { type: \"table\" }\nSELECT * FROM ${ref(\"legacy_order_totals\")}\n".into(),
    );
    let run = apply_plan_with(
        files.clone(),
        &plan(
            json!([{"op": "replace_stand_in", "contract": "order-totals"}, {"op": "reduce", "rewrite": false}]),
            &["big_orders", "legacy_audit"],
        ),
        &[],
        &options(true, false),
        &shared(vec![contract(json!({}))]),
    )
    .unwrap();
    assert_eq!(run.steps[0].status, "applied");
    let readers = run.steps[0].detail["contracts"][0]["readers"].to_string();
    assert!(readers.contains("non_compliant"), "{readers}");
    assert_eq!(
        run.result["definitions/marts/legacy_audit.sqlx"],
        files["definitions/marts/legacy_audit.sqlx"]
    );
    // the stand-in still has a reader, so it stays
    assert!(run
        .result
        .contains_key("definitions/legacy/legacy_order_totals.sqlx"));
    assert!(
        run.verification.verified(),
        "{:#?}",
        run.verification.outputs
    );
}

#[test]
fn an_edit_after_the_stand_in_step_is_caught_by_the_final_proof() {
    let edited = "config { type: \"table\" }\nSELECT t.order_id, t.total FROM (SELECT `order_id` AS `order_id`, `order_total` AS `total` FROM ${ref(\"order_totals\")}) AS t WHERE t.total > 101\n";
    let run = apply_plan_with(
        project(),
        &plan(
            json!([{"op": "replace_stand_in"}, {"op": "edit", "files": {"definitions/marts/big_orders.sqlx": edited}}]),
            &["big_orders"],
        ),
        &[],
        &options(true, false),
        &shared(vec![contract(json!({}))]),
    )
    .unwrap();
    assert_eq!(run.steps[0].status, "applied");
    assert!(!run.verification.verified());
    assert!(!holds(run.verification.outputs[0].label));
}

#[test]
fn a_step_naming_an_unknown_contract_does_nothing() {
    let run = apply_plan_with(
        project(),
        &plan(
            json!([{"op": "replace_stand_in", "contract": "nope"}]),
            &["big_orders"],
        ),
        &[],
        &options(true, false),
        &shared(vec![contract(json!({}))]),
    )
    .unwrap();
    assert_eq!(run.steps[0].status, "not_applied");
    assert_eq!(run.result, project());
    // a step naming a file the caller did not load is refused outright
    let missing = apply_plan_with(
        project(),
        &plan(
            json!([{"op": "replace_stand_in", "stand_ins": ["contracts/x.yaml"]}]),
            &["big_orders"],
        ),
        &[],
        &options(true, false),
        &PlanInputs::default(),
    );
    assert!(missing.unwrap_err().0.starts_with("step 1:"));
}

// --------------------------------------------------------------------------- plan_refactor

fn planner_inputs() -> PlanRefactorInputs {
    PlanRefactorInputs {
        stand_ins: StandInContracts {
            shared: Vec::new(),
            by_path: [(
                "stand_ins/order_totals.json".to_string(),
                vec![contract(json!({}))],
            )]
            .into(),
        },
        ..PlanRefactorInputs::default()
    }
}

#[test]
fn plan_refactor_chains_stand_ins_cubes_shared_models_and_the_sweep_and_round_trips() {
    let files = project();
    let options = options(true, true);
    let out = plan_refactor(files.clone(), &keep(), &options, &planner_inputs()).unwrap();
    let included: Vec<(&str, bool)> = out
        .stages
        .iter()
        .map(|s| (s["stage"].as_str().unwrap(), s["included"] == true))
        .collect();
    assert_eq!(
        included,
        [
            ("stand_ins", true),
            ("cube_plan", true),
            ("shared_models", true),
            ("dead_upstream", true)
        ],
        "{:#?}",
        out.stages
    );
    let plan = out.plan.clone().unwrap();
    let ops: Vec<&str> = plan.steps.iter().map(|s| s.op()).collect();
    assert_eq!(
        ops,
        [
            "replace_stand_in",
            "apply_cube_plan",
            "extract_shared_model",
            "reduce"
        ]
    );
    assert_eq!(
        serde_json::to_value(&plan.steps[3]).unwrap(),
        json!({"op": "reduce", "exclude_moves": [], "pin": [], "rewrite": false, "factor": false})
    );
    // the plan names the contract file, so it reads it again on its own
    assert_eq!(
        serde_json::to_value(&plan.steps[0]).unwrap()["stand_ins"],
        json!(["stand_ins/order_totals.json"])
    );

    // every kept output and the usage reader are proved against the original
    let verification = &out.run.verification;
    assert!(verification.verified(), "{:#?}", verification.outputs);
    let labels = labels(&out.run);
    for name in keep().iter().map(String::as_str).chain(["dashboard_feed"]) {
        assert!(holds(&labels[name]), "{name}: {labels:?}");
    }
    // the usage table is read by no model, and it is never dropped
    assert_eq!(
        out.run.result["definitions/marts/dashboard_feed.sqlx"],
        files["definitions/marts/dashboard_feed.sqlx"]
    );
    for gone in [
        "definitions/legacy/legacy_order_totals.sqlx",
        "definitions/staging/stg_payments.sqlx",
        "definitions/marts/unused_report.sqlx",
    ] {
        assert!(!out.run.result.contains_key(gone), "{gone}");
    }
    assert!(out
        .run
        .result
        .contains_key("definitions/marts/shared_1.sqlx"));
    assert!(out.run.result.contains_key("definitions/marts/paid.sqlx"));

    // the shared-models stage reports what it found
    let shared_stage = &out.stages[2];
    assert_eq!(
        shared_stage["opportunities"]["repeated_ctes"][0]["extractable"],
        true
    );

    // the plan, read back as text, gives the same final state and the same verdicts
    let text = serde_json::to_string(&plan).unwrap();
    let parsed = parse_plan(&text).unwrap();
    assert_eq!(parsed, plan);
    let again = apply_plan_with(
        files.clone(),
        &parsed,
        &[],
        &options,
        &PlanInputs {
            stand_ins: planner_inputs().stand_ins,
        },
    )
    .unwrap();
    assert_eq!(again.result, out.run.result);
    assert_eq!(again.verification, out.run.verification);
    assert!(out.notes.is_empty(), "{:?}", out.notes);
}

#[test]
fn plan_refactor_without_data_admission_leaves_the_stand_in_and_reports_its_check() {
    let out = plan_refactor(project(), &keep(), &options(false, true), &planner_inputs()).unwrap();
    assert_eq!(out.stages[0]["included"], false);
    assert_eq!(out.stages[0]["reason"], "not_applied");
    assert_eq!(out.run.stand_in_checks.len(), 1);
    assert_eq!(
        out.run.stand_in_checks[0]["reasons"][0]["code"],
        "data_not_admitted"
    );
    let plan = out.plan.unwrap();
    assert!(plan.steps.iter().all(|s| s.op() != "replace_stand_in"));
    assert!(out.run.verification.verified());
    assert!(out
        .run
        .result
        .contains_key("definitions/legacy/legacy_order_totals.sqlx"));
}

#[test]
fn plan_refactor_with_nothing_to_do_returns_no_plan_and_proves_the_project_unchanged() {
    let mut files = BTreeMap::new();
    files.insert("workflow_settings.yaml".to_string(), SETTINGS.to_string());
    files.insert(
        "definitions/sources/orders.sqlx".to_string(),
        "config { type: \"declaration\", schema: \"shop\", name: \"orders\" }\n".to_string(),
    );
    files.insert(
        "definitions/marts/report.sqlx".to_string(),
        "config { type: \"view\" }\nSELECT order_id FROM ${ref(\"shop\", \"orders\")}\n"
            .to_string(),
    );
    let out = plan_refactor(
        files.clone(),
        &strings(&["report"]),
        &ReduceOptions::default(),
        &PlanRefactorInputs::default(),
    )
    .unwrap();
    assert!(out.plan.is_none());
    assert_eq!(out.run.result, files);
    assert!(out.run.verification.verified());
    assert_eq!(out.stages[0]["reason"], "no_input");
    assert!(out.stages.iter().all(|s| s["included"] == false));
    assert!(plan_refactor(
        files,
        &[],
        &ReduceOptions::default(),
        &PlanRefactorInputs::default()
    )
    .is_err());
}

// ------------------------------------------------------------------------------ time budget

/// A synthetic project big enough that planning it takes far longer than a one-second budget:
/// `n` staging views with a mart each, `n` marts repeating one `WITH` table, and `n` unused views.
fn large_project(n: usize) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    files.insert("workflow_settings.yaml".to_string(), SETTINGS.to_string());
    for table in ["orders", "customers", "events"] {
        files.insert(
            format!("definitions/sources/{table}.sqlx"),
            format!("config {{ type: \"declaration\", schema: \"shop\", name: \"{table}\" }}\n"),
        );
    }
    for i in 0..n {
        files.insert(
            format!("definitions/staging/stg_{i}.sqlx"),
            format!("config {{ type: \"view\" }}\nSELECT order_id, customer_id, store_id, amount * {} AS amount_{i}, status FROM ${{ref(\"shop\", \"orders\")}} WHERE store_id > {i}\n", i + 1),
        );
        files.insert(
            format!("definitions/marts/by_store_{i}.sqlx"),
            format!("config {{ type: \"table\" }}\nSELECT store_id, SUM(amount_{i}) AS sales, COUNT(*) AS n FROM ${{ref(\"stg_{i}\")}} GROUP BY store_id\n"),
        );
        files.insert(
            format!("definitions/marts/segment_{i}.sqlx"),
            format!("config {{ type: \"table\" }}\n{PAID_CTE}SELECT segment, SUM(amount) AS total_{i}, COUNT(DISTINCT customer_id) AS buyers FROM paid WHERE customer_id <> {i} GROUP BY segment\n"),
        );
        files.insert(
            format!("definitions/marts/unused_{i}.sqlx"),
            format!("config {{ type: \"view\" }}\nSELECT customer_id, segment FROM ${{ref(\"shop\", \"customers\")}} WHERE segment = 's{i}'\n"),
        );
    }
    files
}

fn with_budget(seconds: f64) -> ReduceOptions {
    ReduceOptions {
        deadline: Some(Instant::now() + Duration::from_secs_f64(seconds)),
        ..options(false, false)
    }
}

#[test]
fn a_spent_budget_skips_every_stage_and_says_the_plan_is_partial() {
    let options = ReduceOptions {
        deadline: Some(Instant::now()),
        ..options(true, false)
    };
    let out = plan_refactor(project(), &keep(), &options, &planner_inputs()).unwrap();
    assert!(out.budget_exhausted);
    assert_eq!(
        out.skipped_stages,
        ["stand_ins", "cube_plan", "shared_models", "dead_upstream"]
    );
    for stage in &out.stages {
        assert_eq!(stage["included"], false, "{stage}");
        assert_eq!(stage["reason"], "budget_exhausted", "{stage}");
    }
    assert!(out.plan.is_none());
    assert!(
        out.notes
            .iter()
            .any(|n| n.contains("these stages did not run")),
        "{:?}",
        out.notes
    );
    // nothing ran, so the state is the original
    assert_eq!(out.run.result, project());
}

#[test]
fn a_one_second_budget_on_a_large_project_returns_promptly_with_partial_results() {
    let files = large_project(120);
    let budget = 1.0;
    let started = Instant::now();
    let out = plan_refactor(
        files,
        &strings(&["auto"]),
        &with_budget(budget),
        &PlanRefactorInputs::default(),
    )
    .unwrap();
    let elapsed = started.elapsed().as_secs_f64();
    assert!(out.budget_exhausted, "{:#?}", out.stages);
    assert!(
        !out.skipped_stages.is_empty()
            || out.stages.iter().any(|s| s["reason"] == "budget_exhausted"),
        "{:#?}",
        out.stages
    );
    // Past the deadline only work that is not a proof is left: the stage that was running when it
    // passed finishes its bookkeeping and the answer is assembled. A generous bound for an
    // unoptimized build on a loaded machine; the same plan without a budget takes far longer.
    assert!(elapsed < budget + 20.0, "took {elapsed:.1}s");
    // every included stage, if any, is still proved against the original
    if let Some(plan) = &out.plan {
        assert!(!plan.steps.is_empty());
    }
    for output in &out.run.verification.outputs {
        // a proof the deadline cut short is never a proof
        if output.reason.contains("timed out: ") {
            assert_eq!(output.label, "unknown", "{output:?}");
        }
    }
}

#[test]
fn an_apply_plan_run_out_of_time_skips_the_rest_and_writes_nothing() {
    let plan = parse_plan(
        &json!({"schema": "kumosql/plan/v1", "keep": keep(),
                "steps": [{"op": "extract_shared_model", "group": "all"},
                          {"op": "reduce", "rewrite": false, "factor": false}]})
        .to_string(),
    )
    .unwrap();
    let options = ReduceOptions {
        deadline: Some(Instant::now()),
        ..options(false, false)
    };
    let run = apply_plan(project(), &plan, &[], &options).unwrap();
    assert!(run.budget_exhausted);
    assert_eq!(run.skipped_steps, [1, 2]);
    assert!(run.steps.iter().all(|s| s.status == "skipped"));
    assert_eq!(run.result, project());
    let dir = tempfile::tempdir().unwrap();
    let error = run.apply(dir.path()).unwrap_err();
    assert!(error.0.contains("time budget ran out"), "{}", error.0);
    // with time to spare the same plan runs every step and is not partial
    let full = apply_plan(project(), &plan, &[], &options_with_time()).unwrap();
    assert!(!full.budget_exhausted);
    assert!(full.skipped_steps.is_empty());
    assert!(full.steps.iter().all(|s| s.status != "skipped"));
}

fn options_with_time() -> ReduceOptions {
    ReduceOptions {
        deadline: Some(Instant::now() + Duration::from_secs(3600)),
        ..options(false, false)
    }
}

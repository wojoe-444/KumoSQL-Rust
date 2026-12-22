//! `replace_stand_in` with contracts beyond the basic shape: renamed keys, expression maps,
//! one-sided scopes and preconditions over renamed columns are proved on each reader and
//! rewritten onto a derived canonical table; pivots, function stand-ins and stand-ins grouped on
//! their own side are refused with a typed reason. A synthetic project with invented names.

use std::collections::BTreeMap;

use kumosql_contracts::stand_in::StandInContract;
use kumosql_prover::admission::AdmissionPolicy;
use kumosql_refactor::project_reduction::stack::{
    apply_plan_with, parse_plan, PlanDocument, PlanInputs, PlanRun, StandInContracts,
};
use kumosql_refactor::project_reduction::ReduceOptions;
use serde_json::{json, Value};

const SETTINGS: &str = "defaultProject: acme\ndefaultDataset: analytics\n";
const STAGED: &str = "config { type: \"view\" }\nSELECT order_id, amount, status, region FROM ${ref(\"shop\", \"events\")}\n";
const LEGACY: &str = "config { type: \"table\" }\nSELECT order_id AS legacy_id, amount AS gross, status, region FROM ${ref(\"stg_events\")}\n";
const CORE: &str = "config { type: \"table\" }\nSELECT order_id, amount AS total_amount, region, is_current FROM ${ref(\"shop\", \"orders\")}\n";
const READER: &str = "config { type: \"table\" }\nSELECT l.legacy_id, l.gross FROM ${ref(\"legacy_orders\")} AS l WHERE l.status = 'active' AND l.region = 'eu'\n";

fn project(reader: &str) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    files.insert("workflow_settings.yaml".to_string(), SETTINGS.to_string());
    for table in ["orders", "events"] {
        files.insert(
            format!("definitions/sources/{table}.sqlx"),
            format!("config {{ type: \"declaration\", schema: \"shop\", name: \"{table}\" }}\n"),
        );
    }
    files.insert("definitions/staging/stg_events.sqlx".into(), STAGED.into());
    files.insert(
        "definitions/legacy/legacy_orders.sqlx".into(),
        LEGACY.into(),
    );
    files.insert("definitions/core/orders_core.sqlx".into(), CORE.into());
    files.insert("definitions/marts/eu_active.sqlx".into(), reader.into());
    files
}

fn contract(overrides: Value) -> StandInContract {
    let mut doc = json!({
        "schema": "kumosql/stand-in/v1", "id": "orders",
        "stand_in": "analytics.legacy_orders", "canonical": "analytics.orders_core",
        "mode": "equivalent", "key_coverage": "exact",
        "keys": [{"stand_in": "legacy_id", "canonical": "order_id"}],
        "column_map": [
            {"stand_in": "gross", "canonical": "total_amount"},
            {"stand_in": "region", "canonical": "region"}
        ],
        "preconditions": ["region = 'eu'"],
        "stand_in_scope": ["status = 'active'"],
        "canonical_scope": ["is_current"]
    });
    for (k, v) in overrides.as_object().unwrap() {
        if v.is_null() {
            doc.as_object_mut().unwrap().remove(k);
        } else {
            doc[k] = v.clone();
        }
    }
    StandInContract::from_json(&doc.to_string()).unwrap()
}

fn options() -> ReduceOptions {
    ReduceOptions {
        source_columns: json!({
            "acme.shop.orders": {"columns": {"order_id": "INT64", "amount": "INT64", "region": "STRING", "is_current": "BOOL"}},
            "acme.shop.events": {"columns": {"order_id": "INT64", "amount": "INT64", "status": "STRING", "region": "STRING"}}
        })
        .as_object()
        .unwrap()
        .clone(),
        admission: AdmissionPolicy {
            authorized_facts: true,
            accept_error_scope: true,
            authorized_column_types: false,
        },
        ..ReduceOptions::default()
    }
}

fn plan() -> PlanDocument {
    parse_plan(
        &json!({"schema": "kumosql/plan/v1", "keep": ["eu_active"],
                "steps": [{"op": "replace_stand_in"}, {"op": "reduce", "rewrite": false}]})
        .to_string(),
    )
    .unwrap()
}

fn run(reader: &str, contract: StandInContract) -> PlanRun {
    apply_plan_with(
        project(reader),
        &plan(),
        &[],
        &options(),
        &PlanInputs {
            stand_ins: StandInContracts {
                shared: vec![contract],
                ..StandInContracts::default()
            },
        },
    )
    .unwrap()
}

fn codes(run: &PlanRun) -> Vec<String> {
    run.stand_in_checks
        .iter()
        .flat_map(|c| c["reasons"].as_array().cloned().unwrap_or_default())
        .filter_map(|r| r["code"].as_str().map(str::to_string))
        .collect()
}

#[test]
fn a_reader_inside_the_preconditions_and_scopes_moves_onto_a_derived_canonical_table() {
    let run = run(READER, contract(json!({})));
    let step = &run.steps[0];
    assert_eq!(step.status, "applied", "{:?} {:#}", step.notes, step.detail);
    let reader = &run.result["definitions/marts/eu_active.sqlx"];
    assert!(reader.contains("${ref(\"orders_core\")}"), "{reader}");
    assert!(!reader.contains("legacy_orders"), "{reader}");
    // the canonical rows within the preconditions and the canonical scope, under the stand-in's names
    for part in [
        "`order_id` AS `legacy_id`",
        "`total_amount` AS `gross`",
        "(region = 'eu')",
        "(is_current)",
    ] {
        assert!(reader.contains(part), "{part} not in {reader}");
    }
    // the stand-in scope's own filter holds on every covered row and is dropped
    assert!(!reader.contains("status"), "{reader}");
    assert!(reader.contains("l.region = 'eu'"), "{reader}");
    assert!(
        run.verification.verified(),
        "{:#?}",
        run.verification.outputs
    );
    let output = &run.verification.outputs[0];
    assert_eq!(output.label, "proven_with_assumptions");
    assert!(
        output
            .assumptions
            .iter()
            .any(|a| a.starts_with("stand-in contract orders:")
                && a.contains("within its preconditions and scopes")
                && a.contains("legacy_id = order_id")),
        "{:?}",
        output.assumptions
    );
    // the stand-in and what only it read are swept
    assert!(!run
        .result
        .contains_key("definitions/legacy/legacy_orders.sqlx"));
    assert!(run.stand_in_checks.is_empty(), "{:#?}", run.stand_in_checks);
}

#[test]
fn a_reader_outside_the_stand_in_scope_or_the_preconditions_is_refused() {
    for (reader, which) in [
        (
            "config { type: \"table\" }\nSELECT l.legacy_id, l.gross FROM ${ref(\"legacy_orders\")} AS l WHERE l.region = 'eu'\n",
            "stand_in_scope[0]",
        ),
        (
            "config { type: \"table\" }\nSELECT l.legacy_id, l.gross FROM ${ref(\"legacy_orders\")} AS l WHERE l.status = 'active'\n",
            "preconditions[0]",
        ),
    ] {
        let run = run(reader, contract(json!({})));
        assert_eq!(run.steps[0].status, "not_applied", "{which}");
        assert_eq!(codes(&run), ["preconditions_unverified"], "{which}");
        let detail = run.stand_in_checks[0]["reasons"][0]["detail"].as_str().unwrap();
        assert!(detail.contains(which), "{detail}");
        // the refusal carries the check SQL with both one-sided scopes
        let sql = run.stand_in_checks[0]["sql"].as_str().unwrap();
        assert!(sql.contains("(status = 'active')"), "{sql}");
        assert!(sql.contains("(is_current)"), "{sql}");
        assert!(run.verification.verified());
    }
}

#[test]
fn reading_a_scope_only_column_outside_its_filter_is_refused() {
    let reader = "config { type: \"table\" }\nSELECT l.legacy_id, l.status FROM ${ref(\"legacy_orders\")} AS l WHERE l.status = 'active' AND l.region = 'eu'\n";
    let run = run(reader, contract(json!({})));
    assert_eq!(run.steps[0].status, "not_applied");
    assert_eq!(codes(&run), ["scope_column_read"]);
}

#[test]
fn an_expression_mapping_is_computed_from_the_canonical_columns() {
    let reader = "config { type: \"table\" }\nSELECT l.legacy_id, l.gross FROM ${ref(\"legacy_orders\")} AS l WHERE l.status = 'active' AND l.region = 'eu'\n";
    let run = run(
        reader,
        contract(json!({"column_map": [
            {"stand_in": "gross", "canonical": "total_amount * 1"},
            {"stand_in": "region", "canonical": "region"}
        ]})),
    );
    assert_eq!(run.steps[0].status, "applied", "{:#}", run.steps[0].detail);
    let reader = &run.result["definitions/marts/eu_active.sqlx"];
    assert!(reader.contains("(total_amount * 1) AS `gross`"), "{reader}");
    assert!(run.verification.verified());
}

#[test]
fn pivots_functions_and_stand_ins_grouped_on_their_own_side_are_refused() {
    let pivot = contract(json!({
        "column_map": null, "stand_in_scope": null, "preconditions": null,
        "pivot": {"attribute_column": "status", "value_column": "gross",
                  "attributes": [{"attribute": "a", "canonical": "total_amount"}]}
    }));
    let run_pivot = run(READER, pivot);
    assert_eq!(codes(&run_pivot), ["pivot_not_rewritten"]);
    assert_eq!(run_pivot.steps[0].status, "not_applied");

    let grouped = contract(json!({
        "grouped": true,
        "column_map": [
            {"stand_in": "gross", "canonical": "total_amount", "aggregate": "sum"},
            {"stand_in": "region", "canonical": "region", "aggregate": "any_value"}
        ]
    }));
    let run_grouped = run(READER, grouped);
    assert_eq!(codes(&run_grouped), ["grouped_stand_in_finer"]);

    let function = StandInContract::from_json(
        &json!({
            "schema": "kumosql/stand-in/v1", "id": "fn", "stand_in": "analytics.region_of",
            "canonical": "analytics.orders_core", "mode": "equivalent", "key_coverage": "exact",
            "keys": ["order_id"], "stand_in_function": {"output": "region"}
        })
        .to_string(),
    )
    .unwrap();
    let run_function = run(READER, function);
    assert_eq!(codes(&run_function), ["function_stand_in"]);
    let sql = run_function.stand_in_checks[0]["sql"].as_str().unwrap();
    assert!(sql.contains("'function_mismatch'"), "{sql}");
}

#[test]
fn the_model_that_builds_the_canonical_table_is_not_a_reader() {
    // the canonical table is built from the stand-in itself
    let mut files = project(READER);
    files.insert(
        "definitions/core/orders_core.sqlx".into(),
        "config { type: \"table\" }\nSELECT legacy_id AS order_id, gross AS total_amount, region, TRUE AS is_current FROM ${ref(\"legacy_orders\")} WHERE status = 'active'\n".into(),
    );
    let run = apply_plan_with(
        files,
        &plan(),
        &[],
        &options(),
        &PlanInputs {
            stand_ins: StandInContracts {
                shared: vec![contract(json!({}))],
                ..StandInContracts::default()
            },
        },
    )
    .unwrap();
    assert!(
        run.stand_in_checks
            .iter()
            .all(|c| c["reader"] != json!("acme.analytics.orders_core")),
        "{:#?}",
        run.stand_in_checks
    );
    let readers = run.steps[0].detail["contracts"][0]["readers"].clone();
    assert!(!readers.to_string().contains("orders_core"), "{readers:#}");
    assert_eq!(
        run.steps[0].detail["contracts"][0]["rewritten"],
        json!(["acme.analytics.eu_active"])
    );
}

fn run_files(files: BTreeMap<String, String>, contract: StandInContract) -> PlanRun {
    apply_plan_with(
        files,
        &plan(),
        &[],
        &options(),
        &PlanInputs {
            stand_ins: StandInContracts {
                shared: vec![contract],
                ..StandInContracts::default()
            },
        },
    )
    .unwrap()
}

#[test]
fn contract_tables_resolve_through_the_dataset_suffix() {
    // The project builds `analytics_dev.*`; the contract names the tables before the suffix.
    let mut files = project(READER);
    files.insert(
        "workflow_settings.yaml".into(),
        format!("{SETTINGS}datasetSuffix: dev\n"),
    );
    let run = run_files(files, contract(json!({})));
    let step = &run.steps[0];
    assert_eq!(step.status, "applied", "{:?} {:#}", step.notes, step.detail);
    let reader = &run.result["definitions/marts/eu_active.sqlx"];
    assert!(reader.contains("${ref(\"orders_core\")}"), "{reader}");
    assert!(!reader.contains("legacy_orders"), "{reader}");
}

#[test]
fn a_contract_table_in_another_dataset_is_not_found_and_says_why() {
    // Strict resolution: a table name that is unique but in another dataset is not taken.
    let run = run(
        READER,
        contract(json!({"stand_in": "archive.legacy_orders"})),
    );
    let step = &run.steps[0];
    assert_ne!(step.status, "applied", "{:?} {:#}", step.notes, step.detail);
    let said = format!("{:?} {}", step.notes, step.detail);
    assert!(
        said.contains("archive.legacy_orders matches no model"),
        "{said}"
    );
    assert!(run.result["definitions/marts/eu_active.sqlx"].contains("legacy_orders"));
}

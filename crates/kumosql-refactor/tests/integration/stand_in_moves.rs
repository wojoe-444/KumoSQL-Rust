//! Stand-in moves: rewrite the readers of a stand-in table onto its canonical table under a typed
//! `kumosql/stand-in/v1` contract, only with data admission. Synthetic `shop.*` projects with
//! invented names, offline.

use std::collections::BTreeMap;

use kumosql_contracts::stand_in::StandInContract;
use kumosql_prover::admission::AdmissionPolicy;
use kumosql_refactor::project_reduction::stack::{
    apply_plan_with, parse_plan, PlanInputs, StandInContracts,
};
use kumosql_refactor::project_reduction::verify::verify_states;
use kumosql_refactor::project_reduction::{reduce_files, ProjectReduction, ReduceOptions};
use serde_json::Value;

fn project() -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    let mut put = |path: &str, text: &str| {
        files.insert(path.to_string(), text.to_string());
    };
    put(
        "workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: d\n",
    );
    for name in ["orders", "customers", "events"] {
        put(
            &format!("definitions/sources/{name}.sqlx"),
            &format!(
                "config {{ type: \"declaration\", database: \"p\", schema: \"shop\", name: \"{name}\" }}\n"
            ),
        );
    }
    put(
        "definitions/stg_legacy_orders.sqlx",
        "config { type: \"view\" }\nSELECT line_id, order_id AS ord_id, amount AS gross_amt, region, note AS legacy_note\nFROM ${ref(\"orders\")}\nWHERE status = 'paid'\n",
    );
    put(
        "definitions/legacy_orders_mart.sqlx",
        "config { type: \"table\" }\nSELECT line_id, ord_id, gross_amt, region, legacy_note\nFROM ${ref(\"stg_legacy_orders\")}\n",
    );
    put(
        "definitions/canonical_orders.sqlx",
        "config { type: \"table\" }\nSELECT line_id, order_id, amount AS total_amount, region\nFROM ${ref(\"events\")}\nWHERE event_type = 'order'\n",
    );
    put(
        "definitions/mart_revenue.sqlx",
        "config { type: \"table\" }\nSELECT ord_id, SUM(gross_amt) AS revenue\nFROM ${ref(\"legacy_orders_mart\")}\nGROUP BY ord_id\n",
    );
    put(
        "definitions/customer_report.sqlx",
        "config { type: \"table\" }\nSELECT c.customer_id, o.total_amount\nFROM ${ref(\"customers\")} AS c\nJOIN ${ref(\"canonical_orders\")} AS o ON o.order_id = c.last_order_id\n",
    );
    files
}

fn contract_json(extra: &str) -> String {
    format!(
        r#"{{
  "schema": "kumosql/stand-in/v1",
  "id": "legacy_orders",
  "stand_in": "legacy_orders_mart",
  "canonical": "canonical_orders",
  "mode": "equivalent",
  "key_coverage": "exact",
  "keys": ["line_id"],
  "column_map": [
    {{"stand_in": "ord_id", "canonical": "order_id"}},
    {{"stand_in": "gross_amt", "canonical": "total_amount"}},
    {{"stand_in": "region", "canonical": "region"}}
  ]{extra}
}}"#
    )
}

fn contract() -> StandInContract {
    StandInContract::from_json(&contract_json("")).unwrap()
}

fn admit_data() -> AdmissionPolicy {
    AdmissionPolicy {
        authorized_facts: true,
        accept_error_scope: true,
        authorized_column_types: false,
    }
}

fn options(stand_ins: Vec<StandInContract>, data: bool) -> ReduceOptions {
    ReduceOptions {
        max_seconds: 600.0,
        rewrite: false,
        stand_ins,
        admission: if data {
            admit_data()
        } else {
            AdmissionPolicy {
                authorized_facts: false,
                accept_error_scope: true,
                authorized_column_types: false,
            }
        },
        ..ReduceOptions::default()
    }
}

fn keep() -> Vec<String> {
    vec!["mart_revenue".into(), "customer_report".into()]
}

fn action(reduction: &ProjectReduction, path: &str) -> Option<String> {
    reduction
        .files
        .iter()
        .find(|f| f.path == path)
        .map(|f| f.action.clone())
}

fn after(reduction: &ProjectReduction, path: &str) -> String {
    reduction
        .files
        .iter()
        .find(|f| f.path == path)
        .map(|f| f.after.clone())
        .unwrap_or_default()
}

fn patched(
    files: &BTreeMap<String, String>,
    reduction: &ProjectReduction,
) -> BTreeMap<String, String> {
    let mut out = files.clone();
    for change in &reduction.files {
        if change.action == "delete" {
            out.remove(&change.path);
        } else {
            out.insert(change.path.clone(), change.after.clone());
        }
    }
    out
}

fn codes(checks: &[Value]) -> Vec<(String, String)> {
    checks
        .iter()
        .map(|c| {
            (
                c["reader"]
                    .as_str()
                    .unwrap_or("")
                    .rsplit('.')
                    .next()
                    .unwrap_or("")
                    .to_string(),
                c["reasons"][0]["code"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect()
}

#[test]
fn without_data_admission_the_rewrite_is_refused_with_the_check_sql() {
    let reduction = reduce_files(project(), &keep(), &options(vec![contract()], false)).unwrap();
    assert!(reduction.verified, "{:?}", reduction.notes);
    assert!(reduction.stand_in_rewrites.is_empty());
    assert_eq!(
        codes(&reduction.stand_in_checks),
        vec![("mart_revenue".to_string(), "data_not_admitted".to_string())]
    );
    let check = &reduction.stand_in_checks[0];
    assert_eq!(check["status"], "refused");
    assert!(check["reasons"][0]["detail"]
        .as_str()
        .unwrap()
        .contains("--admit data"));
    let sql = check["sql"].as_str().unwrap();
    assert!(sql.contains("FULL OUTER JOIN"), "{sql}");
    // the legacy pipeline stays as written
    assert_eq!(
        action(&reduction, "definitions/legacy_orders_mart.sqlx"),
        None
    );
    assert_eq!(
        action(&reduction, "definitions/stg_legacy_orders.sqlx"),
        None
    );
    assert_eq!(action(&reduction, "definitions/mart_revenue.sqlx"), None);
    assert!(reduction.to_json()["stand_in_checks"].is_array());
}

#[test]
fn with_data_admission_the_reader_moves_and_the_legacy_chain_drops() {
    let files = project();
    let reduction = reduce_files(files.clone(), &keep(), &options(vec![contract()], true)).unwrap();
    assert!(reduction.verified, "{:?}", reduction.notes);
    assert_eq!(reduction.verdict(), "proven_with_assumptions");
    let text = after(&reduction, "definitions/mart_revenue.sqlx");
    assert!(text.starts_with("config { type: \"table\" }"), "{text}");
    assert!(text.contains("${ref(\"canonical_orders\")}"), "{text}");
    assert!(text.contains("order_id AS ord_id"), "{text}");
    assert!(text.contains("SUM(total_amount) AS revenue"), "{text}");
    assert!(text.contains("GROUP BY order_id"), "{text}");
    assert!(!text.contains("legacy_orders_mart"), "{text}");
    // both the stand-in and its only upstream drop
    assert_eq!(
        action(&reduction, "definitions/legacy_orders_mart.sqlx").as_deref(),
        Some("delete")
    );
    assert_eq!(
        action(&reduction, "definitions/stg_legacy_orders.sqlx").as_deref(),
        Some("delete")
    );
    // the patch starts from the original files
    for change in &reduction.files {
        if change.action != "add" {
            assert_eq!(
                Some(&change.before),
                files.get(&change.path),
                "{}",
                change.path
            );
        }
    }
    let rewrite = &reduction.stand_in_rewrites[0];
    assert_eq!(rewrite["contract"], "legacy_orders");
    assert_eq!(rewrite["category"], "data");
    assert!(reduction.moves[0].starts_with("stand-in "));
    assert_eq!(reduction.move_ids.len(), reduction.moves.len());
    let json = reduction.to_json();
    let assumptions: Vec<&str> = json["assumptions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        assumptions
            .iter()
            .any(|a| a.starts_with("stand-in contract legacy_orders:")),
        "{assumptions:?}"
    );
    let removed = json["removed"].as_array().unwrap();
    assert!(removed.iter().any(|r| r["why"]
        .as_str()
        .unwrap()
        .contains("stand-in contract legacy_orders")));

    // the reduced project re-proves against the original with the contract, not without
    let head = patched(&files, &reduction);
    let refused = verify_states(
        files.clone(),
        head.clone(),
        &keep(),
        &options(vec![contract()], false),
    )
    .unwrap();
    assert_eq!(refused.verdict(), "unknown");
    assert!(!refused.stand_in_checks.is_empty());
    let proved = verify_states(files, head, &keep(), &options(vec![contract()], true)).unwrap();
    assert_eq!(
        proved.verdict(),
        "proven_with_assumptions",
        "{:?}",
        proved.outputs
    );
    assert!(proved
        .assumptions()
        .iter()
        .any(|a| a.starts_with("stand-in contract legacy_orders:")));
    assert!(!proved.stand_in_rewrites.is_empty());
}

#[test]
fn the_full_search_also_drops_the_legacy_chain() {
    let opts = ReduceOptions {
        rewrite: true,
        ..options(vec![contract()], true)
    };
    let reduction = reduce_files(project(), &keep(), &opts).unwrap();
    assert!(reduction.verified, "{:?}", reduction.notes);
    assert_eq!(
        action(&reduction, "definitions/legacy_orders_mart.sqlx").as_deref(),
        Some("delete")
    );
    assert_eq!(
        action(&reduction, "definitions/stg_legacy_orders.sqlx").as_deref(),
        Some("delete")
    );
}

#[test]
fn preconditions_are_verified_on_each_reader() {
    let mut files = project();
    files.insert(
        "definitions/mart_revenue_eu.sqlx".into(),
        "config { type: \"table\" }\nSELECT ord_id, SUM(gross_amt) AS revenue\nFROM ${ref(\"legacy_orders_mart\")} AS l\nWHERE l.region = 'eu' AND l.gross_amt > 0\nGROUP BY ord_id\n".into(),
    );
    let contract = StandInContract::from_json(&contract_json(
        ",\n  \"preconditions\": [\"region = 'eu'\"]",
    ))
    .unwrap();
    let keep = vec!["mart_revenue".to_string(), "mart_revenue_eu".to_string()];
    let reduction = reduce_files(files, &keep, &options(vec![contract], true)).unwrap();
    assert!(reduction.verified, "{:?}", reduction.notes);
    let rewritten: Vec<&str> = reduction
        .stand_in_rewrites
        .iter()
        .filter_map(|r| r["reader"].as_str())
        .collect();
    assert_eq!(rewritten.len(), 1, "{rewritten:?}");
    assert!(rewritten[0].ends_with("mart_revenue_eu"));
    assert_eq!(
        codes(&reduction.stand_in_checks),
        vec![(
            "mart_revenue".to_string(),
            "preconditions_unverified".to_string()
        )]
    );
    assert_eq!(reduction.stand_in_checks[0]["status"], "unverified");
    let sql = reduction.stand_in_checks[0]["sql"].as_str().unwrap();
    assert!(sql.contains("region = 'eu'"), "{sql}");
    // the other reader still reads the stand-in, so it stays
    assert_eq!(
        action(&reduction, "definitions/legacy_orders_mart.sqlx"),
        None
    );
    let text = after(&reduction, "definitions/mart_revenue_eu.sqlx");
    assert!(
        text.contains("l.region = 'eu' AND l.total_amount > 0"),
        "{text}"
    );
}

#[test]
fn subset_coverage_and_tolerances_are_unverified() {
    let subset = StandInContract::from_json(
        &contract_json("")
            .replace("\"equivalent\"", "\"consistent\"")
            .replace("\"exact\"", "\"subset\""),
    )
    .unwrap();
    let reduction = reduce_files(project(), &keep(), &options(vec![subset], true)).unwrap();
    assert!(reduction.stand_in_rewrites.is_empty());
    // a contract-level refusal is listed once, for no reader in particular
    assert_eq!(
        codes(&reduction.stand_in_checks),
        vec![(String::new(), "key_coverage_unverified".to_string())]
    );
    assert_eq!(reduction.stand_in_checks[0]["status"], "unverified");
    assert!(reduction.stand_in_checks[0]["sql"]
        .as_str()
        .unwrap()
        .contains("LEFT JOIN"));

    let tolerant = StandInContract::from_json(&contract_json("").replace(
        "\"canonical\": \"total_amount\"}",
        "\"canonical\": \"total_amount\", \"tolerance\": 0.01}",
    ))
    .unwrap();
    let reduction = reduce_files(project(), &keep(), &options(vec![tolerant], true)).unwrap();
    assert_eq!(
        codes(&reduction.stand_in_checks),
        vec![(String::new(), "tolerance".to_string())]
    );
    assert_eq!(
        action(&reduction, "definitions/legacy_orders_mart.sqlx"),
        None
    );
}

#[test]
fn non_compliant_readers_are_refused_with_a_redacted_reason() {
    let mut files = project();
    files.insert(
        "definitions/legacy_dump.sqlx".into(),
        "config { type: \"view\" }\nSELECT * FROM ${ref(\"legacy_orders_mart\")}\n".into(),
    );
    files.insert(
        "definitions/legacy_notes.sqlx".into(),
        "config { type: \"view\" }\nSELECT ord_id, legacy_note FROM ${ref(\"legacy_orders_mart\")} WHERE legacy_note = 'secret-literal'\n".into(),
    );
    let keep = vec![
        "mart_revenue".to_string(),
        "legacy_dump".to_string(),
        "legacy_notes".to_string(),
    ];
    let reduction = reduce_files(files, &keep, &options(vec![contract()], true)).unwrap();
    assert!(reduction.verified, "{:?}", reduction.notes);
    let found = codes(&reduction.stand_in_checks);
    assert!(
        found.contains(&("legacy_dump".into(), "consumer_not_compliant".into())),
        "{found:?}"
    );
    assert!(
        found.contains(&("legacy_notes".into(), "consumer_not_compliant".into())),
        "{found:?}"
    );
    let notes = reduction
        .stand_in_checks
        .iter()
        .find(|c| c["reader"].as_str().unwrap().ends_with("legacy_notes"))
        .unwrap();
    assert_eq!(
        notes["unmapped_columns"],
        serde_json::json!(["legacy_note"])
    );
    let text = serde_json::to_string(&reduction.stand_in_checks).unwrap();
    assert!(!text.contains("secret-literal"));
    // the compliant reader still moves; the stand-in stays for the others
    assert_eq!(reduction.stand_in_rewrites.len(), 1);
    assert_eq!(
        action(&reduction, "definitions/legacy_orders_mart.sqlx"),
        None
    );
}

fn shared(contracts: Vec<StandInContract>) -> PlanInputs {
    PlanInputs {
        stand_ins: StandInContracts {
            shared: contracts,
            ..StandInContracts::default()
        },
    }
}

#[test]
fn a_plan_replaces_the_stand_in_then_reduces_and_proves_against_the_original() {
    let plan = parse_plan(
        r#"{"schema": "kumosql/plan/v1", "keep": ["mart_revenue", "customer_report"],
            "steps": [{"op": "replace_stand_in"}, {"op": "reduce", "rewrite": false}]}"#,
    )
    .unwrap();
    let inputs = shared(vec![contract()]);
    let run = apply_plan_with(project(), &plan, &[], &options(Vec::new(), true), &inputs).unwrap();
    assert_eq!(run.steps[0].op, "replace_stand_in");
    assert_eq!(run.steps[0].status, "applied", "{:?}", run.steps[0]);
    assert_eq!(run.steps[1].status, "applied", "{:?}", run.steps[1]);
    // the column-map rewrite, not a wrapped projection
    let reader = &run.result["definitions/mart_revenue.sqlx"];
    assert!(reader.contains("${ref(\"canonical_orders\")}"), "{reader}");
    assert!(reader.contains("order_id AS ord_id"), "{reader}");
    assert!(reader.contains("SUM(total_amount) AS revenue"), "{reader}");
    assert_eq!(run.stand_in_rewrites.len(), 1);
    assert!(!run
        .result
        .contains_key("definitions/legacy_orders_mart.sqlx"));
    assert!(!run
        .result
        .contains_key("definitions/stg_legacy_orders.sqlx"));
    assert_eq!(
        run.verification.verdict(),
        "proven_with_assumptions",
        "{:?}",
        run.verification.outputs
    );
    assert!(run
        .verification
        .assumptions()
        .iter()
        .any(|a| a.starts_with("stand-in contract legacy_orders:")));

    // without data admission the step is not applied and the plan changes nothing
    let run = apply_plan_with(project(), &plan, &[], &options(Vec::new(), false), &inputs).unwrap();
    assert_eq!(run.steps[0].status, "not_applied");
    let checks = run.steps[0].detail["checks"].as_array().unwrap();
    assert!(!checks.is_empty());
    assert!(checks.iter().all(|c| c["sql"].is_string()));
    assert_eq!(run.stand_in_checks, *checks);
    assert!(run
        .result
        .contains_key("definitions/legacy_orders_mart.sqlx"));

    // a step's own contract paths come from what the caller loaded
    let plan = parse_plan(
        r#"{"keep": ["mart_revenue"], "steps": [{"op": "replace_stand_in", "contract": "legacy_orders", "stand_ins": ["contracts/legacy.json"]}]}"#,
    )
    .unwrap();
    let opts = options(Vec::new(), true);
    let missing =
        apply_plan_with(project(), &plan, &[], &opts, &PlanInputs::default()).unwrap_err();
    assert!(missing.0.starts_with("step 1:"), "{}", missing.0);
    let inputs = PlanInputs {
        stand_ins: StandInContracts {
            by_path: [("contracts/legacy.json".to_string(), vec![contract()])].into(),
            ..StandInContracts::default()
        },
    };
    let run = apply_plan_with(project(), &plan, &[], &opts, &inputs).unwrap();
    assert_eq!(run.steps[0].status, "applied");
    assert_eq!(run.verification.verdict(), "proven_with_assumptions");
}

#[test]
fn a_reduce_step_with_shared_contracts_moves_readers_and_the_final_proof_rests_on_them() {
    let plan = parse_plan(
        r#"{"keep": ["mart_revenue", "customer_report"], "steps": [{"op": "reduce", "rewrite": false}]}"#,
    )
    .unwrap();
    let run = apply_plan_with(
        project(),
        &plan,
        &[],
        &options(Vec::new(), true),
        &shared(vec![contract()]),
    )
    .unwrap();
    assert_eq!(run.steps[0].status, "applied", "{:?}", run.steps[0]);
    assert!(run.steps[0].detail["stand_in_rewrites"].is_array());
    assert!(!run
        .result
        .contains_key("definitions/legacy_orders_mart.sqlx"));
    assert_eq!(
        run.verification.verdict(),
        "proven_with_assumptions",
        "{:?}",
        run.verification.outputs
    );
}

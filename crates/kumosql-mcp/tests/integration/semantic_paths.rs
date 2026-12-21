//! The semantic tools read files and folders: path arguments resolved inside the permitted
//! folders, the configured semantic paths as defaults, and the `cube_plan` tool.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use super::common;

use common::{ask, call, fixture, project, text, write, Fixture};
use kumosql_mcp::{CubePlanCall, Inputs, Project, SemanticInputs};
use serde_json::{json, Value};

const ENTITY: &str = "schema: kumosql/fd-contract/v1
id: order_region
table: shop.orders
kind: entity
determinant: [order_id]
dependents: [region_id]
";

const PICK: &str = "schema: kumosql/fd-contract/v1
id: latest_status
table: shop.orders
kind: pick
determinant: [customer_id]
dependents: [status]
tie_breaker:
  - column: updated_at
    direction: desc
";

const STAND_IN: &str = "schema: kumosql/stand-in/v1
id: orders_stand_in
stand_in: acme.raw.orders
canonical: acme.core.orders_canonical
mode: equivalent
key_coverage: exact
keys: [order_id]
column_map:
  - stand_in: amount
    canonical: total_amount
";

const MODEL: &str = "source: orders is bigquery.table('acme.core.stg_orders') extend {
  primary_key: order_id
  measure: revenue is amount.sum()
  measure: order_count is count()
}
";

const SPEC: &str = "spec: kumosql/output-spec/v1
outputs:
  - id: revenue_by_status
    source: orders
    group_by: [status]
    measures: [revenue]
";

/// Contracts, models and output specs inside the project folder, plus a non-contract file.
fn semantic_tree(f: &Fixture) {
    let root = f.root();
    write(root, "semantic/contracts/entity.yaml", ENTITY);
    write(root, "semantic/contracts/pick.yml", PICK);
    write(
        root,
        "semantic/contracts/notes.yaml",
        "title: not a contract\n",
    );
    write(root, "semantic/stand_ins/orders.yaml", STAND_IN);
    write(root, "semantic/models/shop.malloy", MODEL);
    write(root, "semantic/output_specs/status.yaml", SPEC);
    write(
        root,
        "semantic/output_specs/readme.yaml",
        "title: not a spec\n",
    );
    write(
        root,
        "semantic/dashboards.json",
        r#"[{"name": "Sales", "tables": ["acme.core.stg_orders"], "metrics": ["revenue"]}]"#,
    );
}

fn with_semantic(f: &Fixture, semantic: SemanticInputs) -> Project {
    project(f, true).with_inputs(Arc::new(Inputs {
        semantic,
        ..Inputs::default()
    }))
}

fn configured(f: &Fixture) -> SemanticInputs {
    let root = f.root();
    SemanticInputs {
        models: Some(root.join("semantic/models")),
        output_specs: vec![root.join("semantic/output_specs")],
        contracts: vec![root.join("semantic/contracts")],
        catalog: None,
        logical_tables: Vec::new(),
        ignore: Vec::new(),
        roots: Vec::new(),
    }
}

fn refused(p: &Project, tool: &str, args: Value) -> String {
    let (answer, failed) = call(p, tool, args.clone());
    assert!(failed, "{tool} {args} should fail: {answer}");
    text(&answer)
}

#[test]
fn check_fd_contracts_reads_a_folder_and_skips_other_documents() {
    let f = fixture();
    semantic_tree(&f);
    let p = project(&f, true);
    let answer = ask(
        &p,
        "check_fd_contracts",
        json!({"paths": ["semantic/contracts"]}),
    );
    assert_eq!(answer["counts"]["contracts_checked"], 2, "{answer}");
    assert_eq!(answer["counts"]["valid"], 2);
    assert_eq!(answer["counts"]["skipped_documents"], 1);
    assert_eq!(answer["contracts_from"], "paths");
    let shown = text(&answer);
    assert!(
        shown.contains("entity.yaml") && shown.contains("pick.yml"),
        "{shown}"
    );
    // Only the last path part is shown, never the folder the project sits in.
    assert!(!shown.contains(&f.root().display().to_string().replace('\\', "\\\\")));

    // A single file is read as given.
    let one = ask(
        &p,
        "check_fd_contracts",
        json!({"paths": ["semantic/contracts/entity.yaml"]}),
    );
    assert_eq!(one["counts"]["contracts_checked"], 1);
    assert_eq!(one["counts"]["entity_ready"], 1);
}

#[test]
fn semantic_tools_fall_back_to_the_configured_paths() {
    let f = fixture();
    semantic_tree(&f);
    let p = with_semantic(&f, configured(&f));
    let answer = ask(&p, "check_fd_contracts", json!({}));
    assert_eq!(answer["counts"]["contracts_checked"], 2, "{answer}");
    assert_eq!(answer["contracts_from"], "semantic.contracts");

    // Inline text still wins over the configured paths.
    let inline = ask(&p, "check_fd_contracts", json!({"text": ENTITY}));
    assert_eq!(inline["counts"]["contracts_checked"], 1);
    // Inline answers keep their earlier shape: no `contracts_from`.
    assert!(inline.get("contracts_from").is_none(), "{inline}");

    // The stand-in tool skips the FD contracts of the configured folder.
    let stand_ins = ask(&p, "check_stand_ins", json!({}));
    assert_eq!(stand_ins["counts"]["contracts_checked"], 0, "{stand_ins}");
    assert_eq!(stand_ins["counts"]["skipped_documents"], 3);
    let given = ask(
        &p,
        "check_stand_ins",
        json!({"paths": ["semantic/stand_ins"], "project_dir": "."}),
    );
    assert_eq!(given["counts"]["contracts_checked"], 1, "{given}");

    // Without configured paths and without arguments nothing is checked.
    let bare = ask(&project(&f, true), "check_fd_contracts", json!({}));
    assert_eq!(bare["counts"]["contracts_checked"], 0);
}

#[test]
fn path_arguments_stay_inside_the_permitted_folders() {
    let f = fixture();
    semantic_tree(&f);
    write(f.outside.path(), "contracts/entity.yaml", ENTITY);
    let p = project(&f, true);
    let outside = f.outside.path().join("contracts");
    let outside = outside.to_string_lossy();
    for path in [outside.as_ref(), "../contracts", "semantic/no_such_folder"] {
        let shown = refused(&p, "check_fd_contracts", json!({"paths": [path]}));
        assert!(
            shown.contains("inside the project folder"),
            "{path}: {shown}"
        );
        assert!(!shown.contains("entity.yaml"));
    }
    let shown = refused(&p, "semantic_coverage", json!({"models": outside.as_ref()}));
    assert!(shown.contains("inside the project folder"), "{shown}");
    let shown = refused(
        &p,
        "check_fd_contracts",
        json!({"text": ENTITY, "paths": ["semantic/contracts"]}),
    );
    assert!(shown.contains("not both"), "{shown}");

    // A configured folder outside the project is itself permitted.
    let p = with_semantic(
        &f,
        SemanticInputs {
            contracts: vec![f.outside.path().join("contracts")],
            ..SemanticInputs::default()
        },
    );
    let answer = ask(
        &p,
        "check_fd_contracts",
        json!({"paths": [f.outside.path().join("contracts/entity.yaml").to_string_lossy()]}),
    );
    assert_eq!(answer["counts"]["contracts_checked"], 1);

    // An in-memory project with no folder refuses path arguments.
    let memory = Project::new(
        project(&f, true).pipeline.clone(),
        Arc::new(kumosql_mcp::Settings::default()),
    );
    let shown = refused(
        &memory,
        "check_fd_contracts",
        json!({"paths": ["semantic/contracts"]}),
    );
    assert!(shown.contains("without a project folder"), "{shown}");
}

#[test]
fn semantic_coverage_reads_models_output_specs_and_dashboards() {
    let f = fixture();
    semantic_tree(&f);
    let p = project(&f, true);
    let answer = ask(
        &p,
        "semantic_coverage",
        json!({
            "models": "semantic/models",
            "output_specs": ["semantic/output_specs"],
            "bi_dashboards": "semantic/dashboards.json",
        }),
    );
    assert_eq!(answer["counts"]["malloy_sources"], 1, "{answer}");
    assert_eq!(answer["counts"]["malloy_measures"], 2);
    assert_eq!(answer["counts"]["output_specs"], 1);
    assert_eq!(answer["counts"]["dashboards"], 1);
    assert_eq!(answer["counts"]["skipped_documents"], 1);
    assert_eq!(answer["inputs"]["malloy"], "models");
    assert_eq!(answer["inputs"]["output_specs"], "output_specs");
    assert_eq!(answer["inputs"]["bi_dashboards"], 1);
    let uncovered = text(&answer["uncovered_measures"]);
    assert!(uncovered.contains("orders.order_count"), "{uncovered}");
    assert!(!uncovered.contains("orders.revenue"), "{uncovered}");

    // The same from the configured paths, with dashboards given inline.
    let p = with_semantic(&f, configured(&f));
    let answer = ask(
        &p,
        "semantic_coverage",
        json!({"bi_dashboards_text": r#"{"dashboards": [{"name": "Ops"}]}"#}),
    );
    assert_eq!(answer["counts"]["output_specs"], 1, "{answer}");
    assert_eq!(answer["counts"]["dashboards"], 1);
    assert_eq!(answer["inputs"]["malloy"], "semantic.models");
    assert_eq!(answer["inputs"]["output_specs"], "semantic.output_specs");

    let shown = refused(
        &p,
        "semantic_coverage",
        json!({"bi_dashboards_text": r#"{"name": "Ops"}"#}),
    );
    assert!(shown.contains("list of dashboards"), "{shown}");
}

static CALLS: Mutex<Vec<CubePlanCall>> = Mutex::new(Vec::new());

fn recording_planner(call: &CubePlanCall) -> Result<Value, String> {
    CALLS.lock().unwrap().push(call.clone());
    Ok(json!({
        "schema": "kumosql/cube-plan/v1",
        "intermediates": [{
            "spec": {"id": "cube_orders"},
            "kind": "cube",
            "source": "orders",
            "serves": ["revenue_by_status"],
            "sql": "SELECT 1",
        }],
        "outputs": [{"id": "revenue_by_status", "source": "orders", "sql": "SELECT 2"}],
        "refusals": [],
        "semantic": {
            "measures_total": 2,
            "measures_covered": 1,
            "share_covered": 0.5,
            "measures": [
                {"source": "orders", "measure": "revenue", "covered": true},
                {"source": "orders", "measure": "order_count", "covered": false, "reason": "no_output"},
            ],
        },
    }))
}

fn failing_planner(_: &CubePlanCall) -> Result<Value, String> {
    Err("the output spec status.yaml names no source".into())
}

#[test]
fn cube_plan_resolves_paths_and_fills_the_configured_defaults() {
    let f = fixture();
    semantic_tree(&f);
    let planned = |p: &Project, args: Value| -> (Value, CubePlanCall) {
        CALLS.lock().unwrap().clear();
        let answer = ask(p, "cube_plan", args);
        let call = CALLS.lock().unwrap().pop().expect("the planner was called");
        (answer, call)
    };
    let canonical = |relative: &str| -> PathBuf { f.root().join(relative).canonicalize().unwrap() };

    let p = project(&f, true).with_inputs(Arc::new(Inputs {
        semantic: configured(&f),
        cube_planner: Some(recording_planner),
        ..Inputs::default()
    }));
    let (answer, call) = planned(&p, json!({}));
    assert_eq!(call.outputs, vec![f.root().join("semantic/output_specs")]);
    assert_eq!(call.model, f.root().join("semantic/models"));
    assert_eq!(call.policy, None);
    assert_eq!(answer["counts"]["cubes"], 1, "{answer}");
    assert_eq!(answer["counts"]["measures_total"], 2);
    assert_eq!(answer["counts"]["measures_covered"], 1);
    assert_eq!(answer["share_covered"], 0.5);
    let shown = text(&answer);
    assert!(shown.contains("cube_orders") && shown.contains("order_count"));
    assert!(!shown.contains("SELECT"), "no SQL in the answer: {shown}");

    // Arguments override the defaults and are resolved inside the project folder.
    let (_, call) = planned(
        &p,
        json!({
            "outputs": ["semantic/output_specs/status.yaml"],
            "model": "semantic/models",
            "policy": "strict",
            "schema": "semantic/dashboards.json",
        }),
    );
    assert_eq!(
        call.outputs,
        vec![canonical("semantic/output_specs/status.yaml")]
    );
    assert_eq!(call.model, canonical("semantic/models"));
    assert_eq!(call.policy.as_deref(), Some("strict"));
    assert_eq!(call.schema, Some(canonical("semantic/dashboards.json")));

    let shown = refused(&p, "cube_plan", json!({"policy": "lenient"}));
    assert!(shown.contains("policy"), "{shown}");
    let shown = refused(&p, "cube_plan", json!({"outputs": ["../outside.yaml"]}));
    assert!(shown.contains("inside the project folder"), "{shown}");
}

#[test]
fn cube_plan_explains_missing_inputs_and_planner() {
    let f = fixture();
    semantic_tree(&f);
    let plain = project(&f, true).with_inputs(Arc::new(Inputs {
        cube_planner: Some(recording_planner),
        ..Inputs::default()
    }));
    let shown = refused(&plain, "cube_plan", json!({}));
    assert!(shown.contains("no output spec to plan"), "{shown}");
    let shown = refused(
        &plain,
        "cube_plan",
        json!({"outputs": ["semantic/output_specs"]}),
    );
    assert!(shown.contains("no Malloy models folder"), "{shown}");

    // Without a planner the tool says so instead of failing.
    let no_planner = with_semantic(&f, configured(&f));
    let answer = ask(&no_planner, "cube_plan", json!({}));
    assert!(text(&answer).contains("cube_plan"), "{answer}");
    assert!(answer["answer"].as_str().unwrap().contains("not available"));

    // A planner error is reported as a tool error.
    let failing = project(&f, true).with_inputs(Arc::new(Inputs {
        semantic: configured(&f),
        cube_planner: Some(failing_planner),
        ..Inputs::default()
    }));
    let shown = refused(&failing, "cube_plan", json!({}));
    assert!(shown.contains("names no source"), "{shown}");
}

const FD_SPEC: &str = "version: 1
id: order_status
kind: entity
source: fact_orders
determinant: [order_id]
dependent: [status]
description: One status per order.
";

const EQUIVALENCES: &str = "version: 1
contracts:
  - id: enriched_to_staged
    stand_in: orders_enriched
    canonical: core.stg_orders
    mode: consistent
    key_coverage: stand_in_in_canonical
    keys: [order_id]
    column_map:
      order_id: order_id
      amount: amount
    grouped: true
    rationale: The enriched table keeps one row per staged order.
";

#[test]
fn header_less_contract_files_are_read_and_resolved() {
    let f = fixture();
    let root = f.root();
    write(root, "semantic/real/order_status.yaml", FD_SPEC);
    write(root, "semantic/real/equivalences.yaml", EQUIVALENCES);
    write(
        root,
        "semantic/sources/fact_orders.yaml",
        "source: fact_orders\ntable: core.stg_orders\n",
    );
    let p = project(&f, true);

    // Without logical names the spec parses but its source names no table.
    let bare = ask(
        &p,
        "check_fd_contracts",
        json!({"paths": ["semantic/real"]}),
    );
    assert_eq!(bare["counts"]["contracts_checked"], 1, "{bare}");
    assert_eq!(bare["counts"]["valid"], 1, "{bare}");
    assert_eq!(bare["counts"]["skipped_documents"], 1, "{bare}");
    assert_eq!(bare["counts"]["unresolved"], 1, "{bare}");
    let shown = text(&bare);
    assert!(
        shown.contains("fd_spec") && shown.contains("unresolved"),
        "{shown}"
    );
    assert!(shown.contains("logical_tables"), "{shown}");

    for logical in [
        json!({"paths": ["semantic/real"], "logical_tables": ["semantic/sources"], "max_bytes": 20000}),
        json!({"paths": ["semantic/real"], "logical_tables_text": "source: fact_orders\ntable: core.stg_orders\n", "max_bytes": 20000}),
    ] {
        let answer = ask(&p, "check_fd_contracts", logical.clone());
        assert_eq!(answer["counts"]["resolved"], 1, "{logical}: {answer}");
        assert_eq!(answer["counts"]["unresolved"], 0, "{answer}");
        assert!(
            answer["counts"]["consumers"].as_u64().unwrap() >= 1,
            "{answer}"
        );
        let shown = text(&answer);
        assert!(shown.contains("acme.core.stg_orders"), "{shown}");
        assert!(shown.contains("logical_table"), "{shown}");
        assert!(shown.contains("acme.core.orders_enriched"), "{shown}");
        assert_eq!(answer["results"][0]["shape"], "fd_spec");
        assert_eq!(answer["results"][0]["check_sql_emitted"], true);
        // The check SQL reads the resolved table, not the logical name.
        let sql = answer["check_sql"][0]["sql"].as_str().unwrap();
        assert!(sql.contains("acme.core.stg_orders"), "{sql}");
        assert!(!sql.contains("fact_orders"), "{sql}");
        // The model that builds the owner is not a consumer.
        assert_eq!(answer["results"][0]["builders"][0], "acme.core.stg_orders");
    }

    // The stand-in tool reads the equivalence file and skips the FD spec.
    let stand_ins = ask(&p, "check_stand_ins", json!({"paths": ["semantic/real"]}));
    assert_eq!(stand_ins["counts"]["contracts_checked"], 1, "{stand_ins}");
    assert_eq!(stand_ins["counts"]["invalid_contracts"], 0, "{stand_ins}");
    assert_eq!(stand_ins["counts"]["skipped_documents"], 1, "{stand_ins}");
    assert_eq!(stand_ins["counts"]["unresolved_tables"], 0, "{stand_ins}");
    let shown = text(&stand_ins);
    assert!(
        shown.contains("resolutions") && shown.contains("acme.core.orders_enriched"),
        "{shown}"
    );
    assert!(shown.contains("grouped"), "{shown}");
}

#[test]
fn contract_table_names_that_do_not_resolve_are_reported() {
    let f = fixture();
    let p = project(&f, true);
    let answer = ask(
        &p,
        "check_stand_ins",
        json!({"text": EQUIVALENCES.replace("orders_enriched", "nowhere.missing_table")}),
    );
    assert_eq!(answer["counts"]["contracts_checked"], 1, "{answer}");
    assert_eq!(answer["counts"]["unresolved_tables"], 1, "{answer}");
    assert!(text(&answer).contains("unresolved"), "{answer}");

    // A v1 document with an unknown member is still refused.
    let strict = ask(
        &p,
        "check_fd_contracts",
        json!({"text": format!("{ENTITY}where: region_id IS NOT NULL\n")}),
    );
    assert_eq!(strict["counts"]["invalid"], 1, "{strict}");
}

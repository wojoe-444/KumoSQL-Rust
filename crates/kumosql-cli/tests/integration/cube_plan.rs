//! `kumosql cube-plan`: the binary and `kumosql_api` give the same document, which matches the
//! shipped schema; bad requests are refused without repeating their values.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use kumosql_cli::{cube_plan_json, run, Command, Request, CUBE_PLAN_REQUEST_SCHEMA};
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn example_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/examples/cube-plan-request.json")
}

fn proofs_fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/proofs")
        .join(name)
}

fn cli(args: &[&str], stdin: &[u8]) -> (String, Option<i32>) {
    let mut child = Process::new(BIN)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let out = child.wait_with_output().unwrap();
    (String::from_utf8(out.stdout).unwrap(), out.status.code())
}

fn validator(schema: &str) -> jsonschema::Validator {
    let schema: Value = serde_json::from_str(schema).unwrap();
    jsonschema::meta::validate(&schema).unwrap();
    jsonschema::validator_for(&schema).unwrap()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kumosql_cube_plan_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn the_example_plans_the_same_everywhere_and_matches_the_schemas() {
    let path = example_path();
    let text = std::fs::read_to_string(&path).unwrap();
    let (from_file, code) = cli(&["cube-plan", path.to_str().unwrap(), "--offline"], b"");
    assert_eq!(code, Some(0), "{from_file}");
    let (from_stdin, _) = cli(&["cube-plan", "-"], text.as_bytes());
    let api = run(
        &Request::CubePlan {
            request: path,
            contracts: None,
            policy: None,
            cost: Default::default(),
            existing: Default::default(),
        },
        false,
    );
    assert_eq!(from_file, from_stdin);
    assert_eq!(
        from_file.replace("\r\n", "\n"),
        api.stdout.replace("\r\n", "\n")
    );

    let doc: Value = serde_json::from_str(&from_file).unwrap();
    assert_eq!(doc["schema"], "kumosql/cube-plan/v1");
    assert_eq!(doc["executed"], false);
    assert!(doc.get("shortcut_savings").is_none());
    assert!(doc.get("shortcuts_applied").is_none());
    assert!(doc.get("shortcuts_skipped").is_none());
    assert!(doc["planned_cost"].as_f64().unwrap() < doc["naive_cost"].as_f64().unwrap());
    let region = doc["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "net_sales_by_region")
        .unwrap();
    assert_ne!(region["source"], "base", "{doc:#}");

    assert!(validator(Command::CubePlan.json_schema()).is_valid(&doc));
    let request: Value = serde_json::from_str(&text).unwrap();
    assert!(validator(CUBE_PLAN_REQUEST_SCHEMA).is_valid(&request));
    let (schema, code) = cli(&["schema", "cube-plan"], b"");
    assert_eq!(code, Some(0));
    assert!(schema.contains("kumosql/cube-plan/v1"));
}

#[test]
fn bad_requests_are_refused_without_their_values() {
    let mut request: Value =
        serde_json::from_str(&std::fs::read_to_string(example_path()).unwrap()).unwrap();
    request["outputs"][0]["group_by"][0] = Value::from("private_marker");
    let error = cube_plan_json(&request.to_string()).unwrap_err();
    assert!(
        error.message.starts_with("outputs[0].group_by[0]"),
        "{}",
        error.message
    );
    let (stdout, code) = cli(&["cube-plan"], request.to_string().as_bytes());
    assert_eq!(code, Some(2));
    assert!(
        stdout.contains("bad_input") && !stdout.contains("private_marker"),
        "{stdout}"
    );
    let (stdout, code) = cli(&["cube-plan", "-"], b"{\"request\": \"private_marker\"");
    assert_eq!(code, Some(2));
    assert!(!stdout.contains("private_marker"), "{stdout}");
}

#[test]
fn yaml_contracts_eliminate_redundant_join_and_validate_against_schema() {
    let req_path = proofs_fixture("cube-plan-request.json");
    let contracts_path = proofs_fixture("cube-plan-contracts.yaml");
    let schema = validator(Command::CubePlan.json_schema());

    let (base_out, code) = cli(&["cube-plan", req_path.to_str().unwrap(), "--offline"], b"");
    assert_eq!(code, Some(0), "{base_out}");
    let base: Value = serde_json::from_str(&base_out).unwrap();
    assert!(schema.is_valid(&base));

    let (out, code) = cli(
        &[
            "cube-plan",
            req_path.to_str().unwrap(),
            "--contracts",
            contracts_path.to_str().unwrap(),
            "--offline",
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{out}");
    let doc: Value = serde_json::from_str(&out).unwrap();
    let errors: Vec<String> = schema
        .iter_errors(&doc)
        .map(|e| format!("{e} at {}", e.instance_path()))
        .collect();
    assert!(errors.is_empty(), "{errors:?}\n{doc:#}");

    assert_eq!(doc["naive_cost"], base["naive_cost"]);
    assert!(
        doc["planned_cost"].as_f64().unwrap() < base["planned_cost"].as_f64().unwrap(),
        "expected shortcut plan to beat baseline: {doc:#} vs {base:#}"
    );
    assert!(doc["shortcut_savings"].as_f64().unwrap() > 0.0);

    let sub = doc["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "sales_by_subregion")
        .unwrap();
    let sub_sql = sub["sql"].as_str().unwrap();
    assert!(!sub_sql.contains("JOIN `locations`"), "{sub_sql}");
    assert!(sub_sql.contains("f.sales_region"), "{sub_sql}");
    assert!(sub_sql.contains("f.sales_subregion"), "{sub_sql}");

    let applied = doc["shortcuts_applied"].as_array().unwrap();
    assert_eq!(applied.len(), 2, "{applied:#?}");
    assert!(applied
        .iter()
        .all(|a| a["contract_id"] == "orders_locations_agreement" && a["dim"] == "locations"));
    assert!(applied.iter().all(|a| {
        a["fact_id"]
            .as_str()
            .is_some_and(|s| s.starts_with("fact1:"))
    }));
    assert!(doc.get("shortcuts_skipped").is_none());

    // Exploratory policy never applies shortcuts.
    let (exp_out, code) = cli(
        &[
            "cube-plan",
            req_path.to_str().unwrap(),
            "--contracts",
            contracts_path.to_str().unwrap(),
            "--policy",
            "exploratory",
            "--offline",
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{exp_out}");
    let exp: Value = serde_json::from_str(&exp_out).unwrap();
    assert!(schema.is_valid(&exp));
    assert_eq!(exp["planned_cost"], base["planned_cost"]);
    assert_eq!(exp["shortcut_savings"], 0.0);
    assert!(exp.get("shortcuts_applied").is_none());
    let skipped = exp["shortcuts_skipped"].as_array().unwrap();
    assert_eq!(skipped.len(), 1);
    assert!(skipped[0]["reason"]
        .as_str()
        .unwrap()
        .contains("exploratory"));

    // Strict policy refuses self-declared manifests without authorization.
    let (strict_out, code) = cli(
        &[
            "cube-plan",
            req_path.to_str().unwrap(),
            "--contracts",
            contracts_path.to_str().unwrap(),
            "--policy",
            "strict",
            "--offline",
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{strict_out}");
    let strict: Value = serde_json::from_str(&strict_out).unwrap();
    assert!(schema.is_valid(&strict));
    assert_eq!(strict["planned_cost"], base["planned_cost"]);
    assert_eq!(strict["shortcut_savings"], 0.0);
    assert!(strict.get("shortcuts_applied").is_none());
    assert!(!strict["shortcuts_skipped"].as_array().unwrap().is_empty());
}

#[test]
fn scoped_and_incomplete_yaml_contracts_are_skipped_and_request_shortcuts_match_schema() {
    let dir = temp_dir("scoped");
    let req_path = proofs_fixture("cube-plan-request.json");
    let scoped_yaml = dir.join("scoped.yaml");
    std::fs::write(
        &scoped_yaml,
        r#"schema: kumosql/contracts/v1
contracts:
  - id: scoped_agreement
    fact:
      kind: column_agreement
      source:
        relation: orders
        keys: [location_id]
        columns: [sales_region, sales_subregion]
        where:
          op: compare
          cmp: eq
          left: {term: column, name: status}
          right: {term: value, value: {type: str, value: "active"}}
      reference:
        relation: locations
        keys: [location_id]
        columns: [region, subregion]
"#,
    )
    .unwrap();
    let (out, code) = cli(
        &[
            "cube-plan",
            req_path.to_str().unwrap(),
            "--contracts",
            scoped_yaml.to_str().unwrap(),
        ],
        b"",
    );
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(code, Some(0), "{out}");
    let doc: Value = serde_json::from_str(&out).unwrap();
    assert!(validator(Command::CubePlan.json_schema()).is_valid(&doc));
    assert!(doc.get("shortcuts_applied").is_none());
    assert!(doc["shortcuts_skipped"][0]["reason"]
        .as_str()
        .unwrap()
        .contains("scoped"));
    assert!(!out.contains("active"), "must not leak predicate literal");

    let mut req: Value =
        serde_json::from_str(&std::fs::read_to_string(&req_path).unwrap()).unwrap();
    req["shortcuts"] = json!([
        {
            "contract_id": "inline_ca",
            "fact_id": "fact1:0123456789abcdef0123456789abcdef",
            "source_table": "orders",
            "dim_table": "locations",
            "on": [{"fact": "location_id", "dim": "location_id"}],
            "column_map": {"region": "sales_region", "subregion": "sales_subregion"},
            "key_matching": "sql",
            "unique_fact_id": "fact1:11111111111111111111111111111111",
            "unique_null_safe": true,
            "inclusion_fact_id": "fact1:22222222222222222222222222222222",
            "inclusion_null_safe": false,
            "not_null_fact_ids": {"location_id": "fact1:33333333333333333333333333333333"},
            "authorized": true
        }
    ]);
    assert!(validator(CUBE_PLAN_REQUEST_SCHEMA).is_valid(&req));
    let (inline_out, code) = cli(&["cube-plan", "-"], req.to_string().as_bytes());
    assert_eq!(code, Some(0), "{inline_out}");
    let inline_doc: Value = serde_json::from_str(&inline_out).unwrap();
    assert!(validator(Command::CubePlan.json_schema()).is_valid(&inline_doc));
    assert_eq!(inline_doc["shortcuts_applied"].as_array().unwrap().len(), 2);
}

#[test]
fn distinct_count_options_match_the_schemas_and_never_claim_equivalence_for_the_sketch() {
    let request = json!({
        "request": "kumosql/cube-plan-request/v1",
        "sketch_precision": 14,
        "tables": [{"name": "shop.orders", "rows": 100000, "distinct": {"customer_id": 4000, "region": 8}}],
        "outputs": [{
            "id": "buyers_by_region", "fact": "shop.orders", "group_by": ["shop.orders.region"],
            "measures": [
                {"name": "web_buyers", "agg": "count_distinct", "column": "shop.orders.customer_id",
                 "filters": [{"column": "shop.orders.channel", "op": "=", "value": "web"}]},
                {"name": "orders", "agg": "count"}
            ]
        }]
    });
    assert!(validator(CUBE_PLAN_REQUEST_SCHEMA).is_valid(&request));
    let api = run(
        &Request::CubePlanJson {
            json: request.to_string(),
            contracts: None,
            policy: None,
            cost: Default::default(),
            existing: Default::default(),
        },
        false,
    );
    let doc: Value = serde_json::from_str(&api.stdout).unwrap();
    let schema = validator(Command::CubePlan.json_schema());
    let errors: Vec<String> = schema.iter_errors(&doc).map(|e| e.to_string()).collect();
    assert!(errors.is_empty(), "{errors:?}\n{doc:#}");
    let option = &doc["distinct_options"][0];
    assert_eq!(option["condition_columns"][0], "shop.orders.channel");
    assert_eq!(option["bridge"]["status"], "available");
    assert_eq!(option["bridge"]["proof"]["equivalent"], true);
    assert_eq!(option["sketch"]["precision"], 14);
    assert_eq!(option["sketch"]["equivalent"], false);
    assert_eq!(option["sketch"]["admitted"], false);
    assert!(option["sketch"].get("proof").is_none());
    let mut bad = request.clone();
    bad["sketch_precision"] = json!(99);
    assert!(!validator(CUBE_PLAN_REQUEST_SCHEMA).is_valid(&bad));
}

fn docs_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/examples")
        .join(name)
}

#[test]
fn outputs_over_a_model_match_the_api_and_both_schemas() {
    let spec = docs_path("cube-plan-output-spec.yaml");
    let model = docs_path("cube-plan-model");
    let (from_cli, code) = cli(
        &[
            "cube-plan",
            "--outputs",
            spec.to_str().unwrap(),
            "--model",
            model.to_str().unwrap(),
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{from_cli}");
    let api = run(
        &Request::CubePlanOutputs {
            request: None,
            outputs: spec.clone(),
            model: Some(model),
            contracts: None,
            policy: None,
            cost: Default::default(),
            existing: Default::default(),
        },
        false,
    );
    assert_eq!(
        from_cli.replace("\r\n", "\n"),
        api.stdout.replace("\r\n", "\n")
    );
    let doc: Value = serde_json::from_str(&from_cli).unwrap();
    let schema = validator(Command::CubePlan.json_schema());
    let errors: Vec<String> = schema.iter_errors(&doc).map(|e| e.to_string()).collect();
    assert!(errors.is_empty(), "{errors:?}");
    assert!(doc["semantic"]["share_covered"].as_f64().unwrap() < 1.0);

    // the spec itself matches its schema, as YAML read to JSON
    let text = std::fs::read_to_string(&spec).unwrap();
    let as_json =
        serde_json::to_value(kumosql_analysis::cube_semantic::parse_output_spec(&text).unwrap())
            .unwrap();
    assert!(validator(kumosql_cli::OUTPUT_SPEC_SCHEMA).is_valid(&as_json));
    let mut broken = as_json.clone();
    broken["outputs"][0]["merge"] = Value::from("stack");
    assert!(!validator(kumosql_cli::OUTPUT_SPEC_SCHEMA).is_valid(&broken));
}

#[test]
fn measures_the_serve_translator_reads_are_rolled_up_or_read_from_the_base_tables() {
    let dir = temp_dir("translator");
    let model = dir.join("model");
    std::fs::create_dir_all(&model).unwrap();
    std::fs::write(
        model.join("shop.malloy"),
        "source: regions is bigquery.table('shop.regions') extend {
  primary_key: id
}
source: orders is bigquery.table('shop.orders') extend {
  primary_key: id
  join_one: stores is regions on region_id = stores.id and stores.kind = 'store'
}
",
    )
    .unwrap();
    let spec = dir.join("outputs.yaml");
    std::fs::write(
        &spec,
        "spec: kumosql/output-spec/v1
tables:
  - { source: orders, rows: 1000000, distinct: { channel: 4 } }
outputs:
  - id: by_channel
    source: orders
    group_by: [channel]
    measures:
      - { name: value, expression: \"sum(amount * qty)\" }
  - id: by_store
    source: orders
    group_by: [stores.name]
    measures:
      - { name: total, expression: \"amount.sum()\" }
",
    )
    .unwrap();
    let (from_cli, code) = cli(
        &[
            "cube-plan",
            "--outputs",
            spec.to_str().unwrap(),
            "--model",
            model.to_str().unwrap(),
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{from_cli}");
    let doc: Value = serde_json::from_str(&from_cli).unwrap();
    let errors: Vec<String> = validator(Command::CubePlan.json_schema())
        .iter_errors(&doc)
        .map(|e| e.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
    let semantic = &doc["semantic"];
    assert_eq!(semantic["measures_covered"], 2, "{doc:#}");
    assert_eq!(semantic["measures_rolled_up"], 1, "{doc:#}");
    assert_eq!(semantic["measures_from_base_table"], 1, "{doc:#}");
    let measures = semantic["measures"].as_array().unwrap();
    let find = |name: &str| measures.iter().find(|m| m["name"] == name).unwrap();
    assert!(find("value").get("base_table").is_none(), "{doc:#}");
    let base = &find("total")["base_table"];
    assert!(base["sql"].as_str().unwrap().contains("'store'"), "{base}");
    assert!(base["sql"].as_str().unwrap().contains("COALESCE"), "{base}");
    assert!(base["reason"]["code"].is_string(), "{base}");
    // an empty sum is 0 in the planned SQL too
    let by_channel = doc["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "by_channel")
        .unwrap();
    assert!(
        by_channel["sql"].as_str().unwrap().contains("COALESCE"),
        "{doc:#}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn outputs_and_model_go_together_and_a_missing_spec_is_refused() {
    let spec = docs_path("cube-plan-output-spec.yaml");
    let (out, code) = cli(&["cube-plan", "--outputs", spec.to_str().unwrap()], b"");
    assert_eq!(code, Some(2), "{out}");
    let (out, code) = cli(
        &[
            "cube-plan",
            "--outputs",
            "no_such_spec.yaml",
            "--model",
            docs_path("cube-plan-model").to_str().unwrap(),
        ],
        b"",
    );
    assert_eq!(code, Some(2), "{out}");
    assert!(
        out.contains("not_found") || out.contains("does not exist"),
        "{out}"
    );
}

#[test]
fn product_level_output_spec_validates_schema_and_emits_sqlx_row_conditions() {
    let base = std::env::temp_dir().join(format!("kumosql_cli_product_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let proj = base.join("project");
    std::fs::create_dir_all(proj.join("definitions/sources")).unwrap();
    std::fs::create_dir_all(proj.join("definitions/marts")).unwrap();
    std::fs::write(
        proj.join("workflow_settings.yaml"),
        "defaultProject: acme\ndefaultDataset: analytics\n",
    )
    .unwrap();
    std::fs::write(
        proj.join("definitions/sources/orders.sqlx"),
        "config { type: \"declaration\", schema: \"shop\", name: \"orders\" }\n",
    )
    .unwrap();
    std::fs::write(
        proj.join("definitions/sources/customers.sqlx"),
        "config { type: \"declaration\", schema: \"shop\", name: \"customers\" }\n",
    )
    .unwrap();
    std::fs::write(
        proj.join("definitions/sources/regions.sqlx"),
        "config { type: \"declaration\", schema: \"shop\", name: \"regions\" }\n",
    )
    .unwrap();

    let fam_dir = base.join("families");
    std::fs::create_dir_all(&fam_dir).unwrap();
    std::fs::write(
        fam_dir.join("summary.yaml"),
        r#"
- id: sales_by_region
  source: orders
  row_kind: orders
  group_by: [placed_on, customers.regions.region_name]
  measures:
    - revenue
    - {name: avg_order, nullable: true}
- id: sales_by_segment
  source: orders
  row_kind: orders
  group_by: [customers.segment]
  measures:
    - revenue
"#,
    )
    .unwrap();
    let spec_path = base.join("product.yaml");
    std::fs::write(
        &spec_path,
        r#"
spec: kumosql/output-spec/v1
product:
  name: daily_sales_summary
  grain: [placed_on, region_name, segment, channel]
  row_kinds: [{name: orders}]
tables:
  - {source: orders, rows: 5000000}
include_outputs:
  - families/summary.yaml
invariants:
  - name: non_negative_revenue
    condition: revenue >= 0
  - name: region_scoped_orders
    row_kind: orders
    condition: revenue >= 0
non_semantic:
  - name: legacy_note
    reason: UI-only note column
gaps:
  - name: gross_margin
    reason: Pending cost feed
"#,
    )
    .unwrap();

    // Schema validates the resolved spec JSON.
    let loaded = kumosql_analysis::cube_semantic::load_output_spec(&spec_path).unwrap();
    let spec_json = serde_json::to_value(&loaded).unwrap();
    let spec_errors: Vec<String> = validator(kumosql_cli::OUTPUT_SPEC_SCHEMA)
        .iter_errors(&spec_json)
        .map(|e| e.to_string())
        .collect();
    assert!(spec_errors.is_empty(), "{spec_errors:?}");

    let model = docs_path("cube-plan-model");
    let (out, code) = cli(
        &[
            "cube-plan",
            "--outputs",
            spec_path.to_str().unwrap(),
            "--model",
            model.to_str().unwrap(),
            "--project",
            proj.to_str().unwrap(),
            "--emit-sqlx",
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{out}");
    let doc: Value = serde_json::from_str(&out).unwrap();
    let plan_errors: Vec<String> = validator(Command::CubePlan.json_schema())
        .iter_errors(&doc)
        .map(|e| e.to_string())
        .collect();
    assert!(plan_errors.is_empty(), "{plan_errors:?}");
    let files = doc["sqlx"]["patch"]["files"].as_array().unwrap();
    assert!(!files.is_empty(), "{doc:#}");
    let sqlx_text = files[0]["contents"].as_str().unwrap();
    assert!(sqlx_text.contains("rowConditions:"), "{sqlx_text}");
    assert!(sqlx_text.contains("revenue >= 0"), "{sqlx_text}");
    assert!(
        sqlx_text.contains("NOT (row_kind = 'orders') OR (revenue >= 0)"),
        "{sqlx_text}"
    );
    assert!(sqlx_text.contains("NULL AS channel"), "{sqlx_text}");
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn a_flat_output_spec_plans_its_product_and_matches_both_schemas() {
    let spec = docs_path("cube-plan-flat/output_specs/sales_summary.yaml");
    let model = docs_path("cube-plan-flat/models");
    let (from_cli, code) = cli(
        &[
            "cube-plan",
            "--outputs",
            spec.to_str().unwrap(),
            "--model",
            model.to_str().unwrap(),
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{from_cli}");
    let api = run(
        &Request::CubePlanOutputs {
            request: None,
            outputs: spec.clone(),
            model: Some(model.clone()),
            contracts: None,
            policy: None,
            cost: Default::default(),
            existing: Default::default(),
        },
        false,
    );
    assert_eq!(
        from_cli.replace("\r\n", "\n"),
        api.stdout.replace("\r\n", "\n")
    );
    let doc: Value = serde_json::from_str(&from_cli).unwrap();
    let errors: Vec<String> = validator(Command::CubePlan.json_schema())
        .iter_errors(&doc)
        .map(|e| e.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(doc["semantic"]["share_covered"], 1.0);
    let product = &doc["semantic"]["products"][0];
    assert_eq!(product["layout"], "stacked");
    assert_eq!(product["row_family_column"], "row_family");
    assert!(product["sql"].as_str().unwrap().contains("UNION ALL"));
    assert_eq!(product["kpis"][0]["placement"], "derived");

    // the flat document matches its schema as read; a classic-only key breaks it
    let text = std::fs::read_to_string(&spec).unwrap();
    let as_json =
        serde_json::to_value(kumosql_analysis::cube_semantic::parse_flat_document(&text).unwrap())
            .unwrap();
    let schema = validator(kumosql_cli::OUTPUT_SPEC_SCHEMA);
    let errors: Vec<String> = schema
        .iter_errors(&as_json)
        .map(|e| e.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
    let mut broken = as_json.clone();
    broken["gaps"] = json!([{"name": "x", "reason": "y"}]);
    assert!(!schema.is_valid(&broken));
    let mut broken = as_json.clone();
    broken["layout"] = json!("side_by_side");
    assert!(!schema.is_valid(&broken));

    // --emit-sqlx writes the product as a model built from the cubes
    let base = temp_dir("flat_sqlx");
    let proj = base.join("project");
    std::fs::create_dir_all(proj.join("definitions/sources")).unwrap();
    std::fs::write(
        proj.join("workflow_settings.yaml"),
        "defaultProject: acme\ndefaultDataset: analytics\n",
    )
    .unwrap();
    for t in ["orders", "refunds", "customers", "regions"] {
        std::fs::write(
            proj.join(format!("definitions/sources/{t}.sqlx")),
            format!("config {{ type: \"declaration\", schema: \"shop\", name: \"{t}\" }}\n"),
        )
        .unwrap();
    }
    let (out, code) = cli(
        &[
            "cube-plan",
            "--outputs",
            spec.to_str().unwrap(),
            "--model",
            model.to_str().unwrap(),
            "--project",
            proj.to_str().unwrap(),
            "--emit-sqlx",
        ],
        b"",
    );
    assert_eq!(code, Some(0), "{out}");
    let doc: Value = serde_json::from_str(&out).unwrap();
    let errors: Vec<String> = validator(Command::CubePlan.json_schema())
        .iter_errors(&doc)
        .map(|e| e.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
    let emitted = &doc["sqlx"]["products"][0];
    assert_eq!(emitted["model"], "sales_summary", "{doc:#}");
    assert_eq!(emitted["schema"], "reporting");
    let path = emitted["path"].as_str().unwrap();
    let file = doc["sqlx"]["patch"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == path)
        .unwrap();
    let text = file["contents"].as_str().unwrap();
    assert!(text.contains("name: \"sales_summary\""), "{text}");
    assert!(text.contains("clusterBy: [\"region\"]"), "{text}");
    assert!(text.contains("rowConditions:"), "{text}");
    assert!(text.contains("row_family IN ("), "{text}");
    assert!(
        text.contains("-- planned, not built here: gross_margin"),
        "{text}"
    );
    assert!(text.contains("'ORDERS' AS row_family"), "{text}");
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn reserved_column_names_and_line_breaks_in_filters_stay_quoted_sql() {
    let request = json!({
        "request": "kumosql/cube-plan-request/v1",
        "tables": [{"name": "shop.orders", "rows": 100000, "distinct": {"group": 8}}],
        "outputs": [{
            "id": "by_group", "fact": "shop.orders", "group_by": ["shop.orders.group"],
            "filters": [{"column": "shop.orders.note", "op": "=", "value": "a\nb"}],
            "measures": [{"name": "orders", "agg": "count"}]
        }]
    });
    let (stdout, code) = cli(
        &["cube-plan", "-", "--offline"],
        request.to_string().as_bytes(),
    );
    assert_eq!(code, Some(0), "{stdout}");
    let doc: Value = serde_json::from_str(&stdout).unwrap();
    let sql = doc.to_string();
    assert!(sql.contains("`group`"), "{doc:#}");
    // no raw line break inside a string literal
    assert!(!sql.contains(r"'a\nb'"), "{doc:#}");
    assert!(sql.contains(r"'a\\nb'"), "{doc:#}");
}

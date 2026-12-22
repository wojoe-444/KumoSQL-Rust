//! `kumosql cube-plan --outputs --model`: an output spec over a Malloy model planned through
//! `kumosql_api`. The model and spec are the documented example; names are invented.

use std::path::{Path, PathBuf};

use kumosql_api::{run, CostOptions, Request, OUTPUT_SPEC_SCHEMA};
use serde_json::Value;

fn docs() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/examples")
}

fn plan(request: Option<PathBuf>) -> (Value, i32) {
    let output = run(
        &Request::CubePlanOutputs {
            request,
            outputs: docs().join("cube-plan-output-spec.yaml"),
            model: Some(docs().join("cube-plan-model")),
            contracts: None,
            policy: None,
            cost: CostOptions::default(),
            existing: Default::default(),
        },
        false,
    );
    (
        serde_json::from_str(&output.stdout).unwrap(),
        output.exit_code,
    )
}

#[test]
fn the_example_plans_and_reports_coverage_with_typed_reasons() {
    let (doc, code) = plan(None);
    assert_eq!(code, 0, "{doc:#}");
    assert_eq!(doc["schema"], "kumosql/cube-plan/v1");
    assert_eq!(doc["executed"], false);
    let semantic = &doc["semantic"];
    assert_eq!(semantic["spec"], "kumosql/output-spec/v1");
    let total = semantic["measures_total"].as_u64().unwrap();
    let covered = semantic["measures_covered"].as_u64().unwrap();
    assert_eq!(total, 9);
    assert_eq!(covered, 8);
    assert_eq!(semantic["measures_rolled_up"], 7);
    assert_eq!(semantic["measures_from_base_table"], 1);
    assert_eq!(semantic["share_covered"].as_f64().unwrap(), 0.8889);
    let measures = semantic["measures"].as_array().unwrap();
    assert_eq!(measures.len() as u64, total);
    let uncovered: Vec<(&str, &str)> = measures
        .iter()
        .filter(|m| m["covered"] == false)
        .map(|m| {
            (
                m["name"].as_str().unwrap(),
                m["reason"]["code"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(uncovered, [("avg_of_avg", "average_of_ratio")]);
    // no cube holds a revenue its own group-by fans out: it is read from the base tables
    let base: Vec<_> = measures
        .iter()
        .filter(|m| m["base_table"].is_object())
        .collect();
    assert_eq!(base.len(), 1);
    assert_eq!(base[0]["name"], "revenue");
    assert_eq!(base[0]["base_table"]["reason"]["code"], "join_fans_out");
    let sql = base[0]["base_table"]["sql"].as_str().unwrap();
    assert!(sql.contains("SUM(DISTINCT"), "{sql}");
    // every rolled-up measure names its cube, base fact, grain and additivity
    for m in measures
        .iter()
        .filter(|m| m["covered"] == true && m["base_table"].is_null())
    {
        assert!(m.get("reason").is_none());
        assert!(m["additivity"].is_string(), "{m}");
        assert!(!m["base_fact"].as_array().unwrap().is_empty());
        for c in m["components"].as_array().unwrap() {
            let cube = c["cube"].as_str().unwrap();
            let planned = doc["outputs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|o| o["id"] == cube);
            assert!(planned, "{cube} is not an output of the plan");
        }
    }
    // the coarser output is rolled up from a shared cube, with sums rather than averages
    let segment = doc["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "sales_by_segment")
        .unwrap();
    assert_ne!(segment["source"], "base", "{doc:#}");
    assert!(!segment["sql"].as_str().unwrap().contains("AVG("));
    // output is deterministic
    assert_eq!(doc, plan(None).0);
}

#[test]
fn the_join_plan_lists_each_checked_step_of_a_nested_path() {
    let (doc, _) = plan(None);
    let plans = doc["semantic"]["join_plans"].as_array().unwrap();
    let region = plans
        .iter()
        .find(|p| p["cube"] == "sales_by_region")
        .unwrap();
    let dim = &region["joins"][0];
    assert_eq!(dim["path"], "customers.regions");
    let steps = dim["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 2);
    for s in steps {
        assert_eq!(s["cardinality"], "many_to_one");
        assert_eq!(s["fan_out"], false);
    }
    // the spine's facts are a second cube merged onto the spine rows
    let merge = &doc["semantic"]["merges"][0];
    assert_eq!(merge["kind"], "left_from_base");
    assert_eq!(merge["output"], "shop_days");
}

#[test]
fn a_request_file_adds_its_cubes_and_the_spec_needs_a_model() {
    let dir = std::env::temp_dir().join(format!("kumosql_outputs_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let request = dir.join("request.json");
    std::fs::write(
        &request,
        r#"{"request":"kumosql/cube-plan-request/v1","outputs":[{"id":"extra","fact":"shop.orders","group_by":["shop.orders.status"],"measures":[{"name":"n","agg":"count"}]}]}"#,
    )
    .unwrap();
    let (doc, code) = plan(Some(request.clone()));
    assert_eq!(code, 0, "{doc:#}");
    let ids: Vec<&str> = doc["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["id"].as_str().unwrap())
        .collect();
    assert!(
        ids.contains(&"extra") && ids.contains(&"sales_by_region"),
        "{ids:?}"
    );
    // the spec's measures count, the request's do not
    assert_eq!(doc["semantic"]["measures_total"], 9);

    let no_model = run(
        &Request::CubePlanOutputs {
            request: None,
            outputs: docs().join("cube-plan-output-spec.yaml"),
            model: None,
            contracts: None,
            policy: None,
            cost: CostOptions::default(),
            existing: Default::default(),
        },
        false,
    );
    assert_eq!(no_model.exit_code, 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_spec_with_nothing_plannable_is_an_empty_plan_with_reasons() {
    let dir = std::env::temp_dir().join(format!("kumosql_outputs_empty_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let spec = dir.join("spec.yaml");
    std::fs::write(
        &spec,
        "spec: kumosql/output-spec/v1\noutputs:\n  - id: a\n    source: nowhere\n    measures: [m]\n",
    )
    .unwrap();
    let output = run(
        &Request::CubePlanOutputs {
            request: None,
            outputs: spec,
            model: Some(docs().join("cube-plan-model")),
            contracts: None,
            policy: None,
            cost: CostOptions::default(),
            existing: Default::default(),
        },
        false,
    );
    assert_eq!(output.exit_code, 0, "{}", output.stdout);
    let doc: Value = serde_json::from_str(&output.stdout).unwrap();
    assert_eq!(doc["outputs"].as_array().unwrap().len(), 0);
    assert_eq!(doc["semantic"]["share_covered"], 0.0);
    assert_eq!(
        doc["semantic"]["measures"][0]["reason"]["code"],
        "unknown_source"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_output_spec_schema_is_json_and_names_every_field_the_reader_takes() {
    let schema: Value = serde_json::from_str(OUTPUT_SPEC_SCHEMA).unwrap();
    assert_eq!(
        schema["properties"]["spec"]["const"],
        "kumosql/output-spec/v1"
    );
    let output = &schema["$defs"]["output"]["properties"];
    for field in [
        "id",
        "source",
        "group_by",
        "where",
        "measures",
        "families",
        "merge",
        "keys",
        "row_kind",
        "scope",
        "derived_columns",
        "non_semantic",
        "gaps",
    ] {
        assert!(output.get(field).is_some(), "{field}");
    }
    let root = &schema["properties"];
    for field in [
        "product",
        "include_outputs",
        "invariants",
        "non_semantic",
        "gaps",
    ] {
        assert!(root.get(field).is_some(), "{field}");
    }
    assert!(
        schema["$defs"]["measure"]["oneOf"][1]["properties"]
            .get("nullable")
            .is_some(),
        "measure.nullable"
    );
    let plan: Value = serde_json::from_str(kumosql_api::Command::CubePlan.json_schema()).unwrap();
    let reasons: Vec<&str> = plan["$defs"]["semantic_reason_code"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(reasons.contains(&"join_fans_out") && reasons.contains(&"average_of_ratio"));
}

#[test]
fn the_cube_plan_schema_lists_exactly_the_reason_codes() {
    use kumosql_analysis::cube_semantic::ReasonCode;
    let plan: Value = serde_json::from_str(kumosql_api::Command::CubePlan.json_schema()).unwrap();
    let mut schema: Vec<String> = plan["$defs"]["semantic_reason_code"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    let mut codes: Vec<String> = ReasonCode::ALL
        .iter()
        .map(|c| {
            serde_json::to_value(c)
                .unwrap()
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    schema.sort();
    codes.sort();
    assert_eq!(schema, codes);
}

#[test]
fn cube_plan_outputs_text_with_schema_resolves_struct_paths() {
    use kumosql_api::cube_plan_outputs_text_with_schema;
    use kumosql_pipeline::malloy_model::read_malloy_files;
    use kumosql_pipeline::schema_file::SchemaFile;

    let schema = SchemaFile::parse(
        r#"{
          "shop.orders": {
            "fields": [
              {"name": "order_id", "type": "INT64"},
              {"name": "billing", "type": "RECORD", "fields": [
                {"name": "tax", "type": "FLOAT64"},
                {"name": "region", "type": "STRING"}
              ]}
            ]
          }
        }"#,
        "schema.json",
    )
    .unwrap();
    let model = read_malloy_files(&[(
        "shop.malloy".to_string(),
        r#"
source: orders is bigquery.table('shop.orders') extend {
  primary_key: order_id
  measure: tax is billing.tax.sum()
  measure: n is count()
  measure: tax_per_order is tax / nullif(n, 0)
}
"#
        .to_string(),
    )]);
    let spec = r#"
spec: kumosql/output-spec/v1
outputs:
  - id: tax_by_region
    source: orders
    group_by: [billing.region]
    measures: [tax_per_order]
"#;
    let env = cube_plan_outputs_text_with_schema(
        spec,
        &model,
        Some(&schema),
        None,
        None,
        None,
        &CostOptions::default(),
        &Default::default(),
    )
    .unwrap();
    let sem = env.report.semantic.as_ref().unwrap();
    assert_eq!(sem.measures_covered, 1);
    assert!(env.report.outputs[0].sql.contains("f.billing.region"));
    assert!(env.report.outputs[0].sql.contains("f.billing.tax"));
    assert!(sem.measures[0]
        .formula
        .as_deref()
        .unwrap()
        .contains("NULLIF("));
}

#[test]
fn cube_plan_outputs_loads_split_family_files_and_rejects_traversal() {
    let dir = std::env::temp_dir().join(format!("kumosql_product_split_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let fam_dir = dir.join("families");
    std::fs::create_dir_all(&fam_dir).unwrap();
    std::fs::write(
        fam_dir.join("region.yaml"),
        r#"
- id: daily_region_summary
  source: orders
  row_kind: orders
  group_by: [placed_on, customers.regions.region_name]
  measures:
    - revenue
    - {name: avg_order, nullable: true}
  derived_columns:
    - name: has_revenue
      expr: "revenue > 0"
"#,
    )
    .unwrap();
    let spec_path = dir.join("product.yaml");
    std::fs::write(
        &spec_path,
        r#"
spec: kumosql/output-spec/v1
product:
  name: daily_sales_summary
  grain: [placed_on, region_name, channel]
  row_kinds: [{name: orders}]
include_outputs:
  - families/region.yaml
invariants:
  - name: non_negative_revenue
    row_kind: orders
    condition: revenue >= 0
gaps:
  - name: net_margin
    reason: Cost table not modeled yet
"#,
    )
    .unwrap();

    let output = run(
        &Request::CubePlanOutputs {
            request: None,
            outputs: spec_path.clone(),
            model: Some(docs().join("cube-plan-model")),
            contracts: None,
            policy: None,
            cost: CostOptions::default(),
            existing: Default::default(),
        },
        false,
    );
    assert_eq!(output.exit_code, 0, "{}", output.stdout);
    let doc: Value = serde_json::from_str(&output.stdout).unwrap();
    assert_eq!(doc["semantic"]["measures_covered"], 2);
    assert_eq!(
        doc["semantic"]["output_specs"][0]["omitted_grain"],
        serde_json::json!(["channel"])
    );
    assert_eq!(
        doc["semantic"]["invariants"][0]["name"],
        "non_negative_revenue"
    );
    assert_eq!(doc["semantic"]["gaps"][0]["name"], "net_margin");
    assert_eq!(doc["semantic"]["measures"][1]["nullable"], true);

    let bad_spec = dir.join("bad.yaml");
    std::fs::write(
        &bad_spec,
        "spec: kumosql/output-spec/v1\ninclude_outputs: [\"../escape.yaml\"]\n",
    )
    .unwrap();
    let bad_out = run(
        &Request::CubePlanOutputs {
            request: None,
            outputs: bad_spec,
            model: Some(docs().join("cube-plan-model")),
            contracts: None,
            policy: None,
            cost: CostOptions::default(),
            existing: Default::default(),
        },
        false,
    );
    assert_eq!(bad_out.exit_code, 2, "{}", bad_out.stdout);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_output_spec_folder_picks_up_flat_specs_and_their_products() {
    let flat = docs().join("cube-plan-flat");
    let folder = flat.join("output_specs");
    let files = kumosql_api::output_spec_files(std::slice::from_ref(&folder)).unwrap();
    assert_eq!(files.len(), 1, "{files:?}");
    assert!(files[0].ends_with("sales_summary.yaml"));
    // the folder plans like the file, products included
    let envelope = kumosql_api::cube_plan_output_specs_with_options(
        None,
        &[folder],
        Some(&flat.join("models")),
        &[],
        None,
        None,
        &CostOptions::default(),
        &Default::default(),
    )
    .unwrap();
    let doc = serde_json::to_value(&envelope.report).unwrap();
    assert_eq!(doc["semantic"]["products"][0]["product"], "sales_summary");
    assert_eq!(doc["semantic"]["measures_covered"], 4);
}

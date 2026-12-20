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
    assert_eq!(covered, 7);
    assert_eq!(semantic["share_covered"].as_f64().unwrap(), 0.7778);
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
    assert_eq!(
        uncovered,
        [
            ("revenue", "join_fans_out"),
            ("avg_of_avg", "average_of_ratio")
        ]
    );
    // every covered measure names its cube, base fact, grain and additivity
    for m in measures.iter().filter(|m| m["covered"] == true) {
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
        "id", "source", "group_by", "where", "measures", "families", "merge", "keys",
    ] {
        assert!(output.get(field).is_some(), "{field}");
    }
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

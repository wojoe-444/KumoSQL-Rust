//! `kumosql metric-definition`: the JSON document validates against its schema, equals the
//! library's output, is deterministic, can be narrowed to a model or column, and rejects bad input.

use std::path::{Path, PathBuf};
use std::process::Command as Process;

use kumosql_cli::{Command, Request};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/metrics")
}

fn cli(args: &[&str]) -> (String, String, Option<i32>) {
    let out = Process::new(BIN).args(args).output().unwrap();
    (
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
        out.status.code(),
    )
}

fn assert_valid(stdout: &str) -> Value {
    let doc: Value = serde_json::from_str(stdout).unwrap();
    assert_eq!(doc["schema"], Command::MetricDefinition.schema_id());
    let schema: Value = serde_json::from_str(Command::MetricDefinition.json_schema()).unwrap();
    assert_eq!(
        schema["$schema"],
        "https://json-schema.org/draft/2020-12/schema"
    );
    assert_eq!(schema["properties"]["schema"]["const"], doc["schema"]);
    jsonschema::meta::validate(&schema).unwrap();
    let v = jsonschema::validator_for(&schema).unwrap();
    if let Err(err) = v.validate(&doc) {
        panic!("output failed schema validation: {err}\n{doc:#}");
    }
    doc
}

fn find<'a>(doc: &'a Value, model: &str, column: &str) -> &'a Value {
    doc["definitions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| {
            d["model"].as_str().unwrap().ends_with(&format!(".{model}")) && d["column"] == column
        })
        .unwrap_or_else(|| panic!("no definition for {model}.{column}"))
}

#[test]
fn the_project_output_validates_and_equals_the_library() {
    let project = fixture().join("project");
    let schema = fixture().join("schema.json");
    let (out, err, code) = cli(&[
        "metric-definition",
        project.to_str().unwrap(),
        "--schema",
        schema.to_str().unwrap(),
        "--offline",
    ]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(&out);
    assert!(doc["definitions"].as_array().unwrap().len() >= 8);

    let rate = find(&doc, "daily_refund_rate", "refund_rate_pct");
    assert!(rate["ratio"].is_object());
    assert_eq!(rate["scale"]["multiplier"], "100");
    assert_eq!(rate["scale"]["rounding"]["function"], "round");
    assert_eq!(rate["ratio"]["zero_denominator"], "null");
    assert!(rate["location"]["line"].as_u64().unwrap() >= 1);

    let api = kumosql_cli::run(
        &Request::MetricDefinition {
            branches: false,
            compiled: None,
            project_dir: project.clone(),
            model: None,
            column: None,
            assume_grain: Vec::new(),
            schema: Some(schema.clone()),
        },
        false,
    );
    assert_eq!(out, api.stdout);

    let (again, _, _) = cli(&[
        "metric-definition",
        project.to_str().unwrap(),
        "--schema",
        schema.to_str().unwrap(),
        "--offline",
    ]);
    assert_eq!(out, again, "the output is byte-identical between runs");
}

#[test]
fn a_model_and_a_column_can_be_selected() {
    let project = fixture().join("project");
    let schema = fixture().join("schema.json");
    let p = project.to_str().unwrap();
    let s = schema.to_str().unwrap();

    let (out, err, code) = cli(&[
        "metric-definition",
        p,
        "--schema",
        s,
        "--model",
        "orders_enriched",
    ]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(&out);
    let defs = doc["definitions"].as_array().unwrap();
    assert!(!defs.is_empty());
    assert!(defs
        .iter()
        .all(|d| d["model"].as_str().unwrap().ends_with(".orders_enriched")));

    let first = defs[0]["column"].as_str().unwrap().to_string();
    let (out, err, code) = cli(&[
        "metric-definition",
        p,
        "--schema",
        s,
        "--model",
        "orders_enriched",
        "--column",
        &first,
    ]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(&out);
    assert_eq!(doc["definitions"].as_array().unwrap().len(), 1);
    assert_eq!(doc["definitions"][0]["column"], first.as_str());
}

#[test]
fn unknown_models_and_columns_are_rejected() {
    let project = fixture().join("project");
    let schema = fixture().join("schema.json");
    let p = project.to_str().unwrap();
    let s = schema.to_str().unwrap();

    let (out, _, code) = cli(&[
        "metric-definition",
        p,
        "--schema",
        s,
        "--model",
        "no_such_model",
    ]);
    assert_ne!(code, Some(0));
    assert!(out.is_empty() || !out.contains("kumosql/metric-definition/v1"));

    let (_, _, code) = cli(&[
        "metric-definition",
        p,
        "--schema",
        s,
        "--model",
        "orders_enriched",
        "--column",
        "nope",
    ]);
    assert_ne!(code, Some(0));

    let (_, _, code) = cli(&["metric-definition", p, "--schema", s, "--column", "x"]);
    assert_ne!(code, Some(0));
}

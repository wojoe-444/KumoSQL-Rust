//! `kumosql metric-diff`: the JSON document validates against its schema, equals the library's
//! output, is deterministic, can be printed as Markdown, and rejects bad input.

use std::path::{Path, PathBuf};
use std::process::Command as Process;

use kumosql_cli::{Command, Request};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/metric_diff")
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
    assert_eq!(doc["schema"], Command::MetricDiff.schema_id());
    let schema: Value = serde_json::from_str(Command::MetricDiff.json_schema()).unwrap();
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

fn args<'a>(project: &'a str, schema: &'a str, extra: &[&'a str]) -> Vec<&'a str> {
    let mut all = vec![
        "metric-diff",
        project,
        "--left",
        "revenue_a.revenue",
        "--right",
        "revenue_b.revenue",
        "--schema",
        schema,
    ];
    all.extend_from_slice(extra);
    all
}

#[test]
fn the_output_validates_and_equals_the_library() {
    let project = fixture().join("project");
    let schema = fixture().join("schema.json");
    let (p, s) = (project.to_str().unwrap(), schema.to_str().unwrap());
    let (out, err, code) = cli(&args(p, s, &["--offline"]));
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(&out);
    assert_eq!(doc["equal_definitions"], false);
    let kinds: Vec<&str> = doc["differences"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["aggregate_function", "row_scope_missing"]);
    let missing = &doc["differences"][1];
    assert!(missing["left"].is_null());
    assert_eq!(
        missing["right"]["location"]["file"],
        "definitions/revenue_b.sqlx"
    );
    assert_eq!(missing["right"]["location"]["line"], 10);

    let api = kumosql_cli::run(
        &Request::MetricDiff {
            project_dir: project.clone(),
            compiled: None,
            left: "revenue_a.revenue".into(),
            right: "revenue_b.revenue".into(),
            assume_grain: Vec::new(),
            markdown: false,
            facts: Default::default(),
            schema: Some(schema.clone()),
        },
        false,
    );
    assert_eq!(out, api.stdout);

    let (again, _, _) = cli(&args(p, s, &["--offline"]));
    assert_eq!(out, again, "the output is byte-identical between runs");
}

#[test]
fn identical_columns_have_equal_definitions() {
    let project = fixture().join("project");
    let schema = fixture().join("schema.json");
    let (out, err, code) = cli(&[
        "metric-diff",
        project.to_str().unwrap(),
        "--left",
        "revenue_a.revenue",
        "--right",
        "revenue_a.revenue",
        "--schema",
        schema.to_str().unwrap(),
    ]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(&out);
    assert_eq!(doc["equal_definitions"], true);
    assert!(doc["differences"].as_array().unwrap().is_empty());
}

#[test]
fn markdown_prints_a_table() {
    let project = fixture().join("project");
    let schema = fixture().join("schema.json");
    let (p, s) = (project.to_str().unwrap(), schema.to_str().unwrap());
    let (out, err, code) = cli(&args(p, s, &["--format", "markdown"]));
    assert_eq!(code, Some(0), "{err}\n{out}");
    assert!(out.starts_with("### Metric diff:"), "{out}");
    assert!(out.contains("| Kind | Severity | A | B | Explanation |"));
    assert!(out.contains("| aggregate_function | high |"));
    assert!(out.contains("definitions/revenue_b.sqlx:10"));
    assert!(serde_json::from_str::<Value>(&out).is_err());
}

#[test]
fn bad_columns_are_rejected() {
    let project = fixture().join("project");
    let schema = fixture().join("schema.json");
    let (p, s) = (project.to_str().unwrap(), schema.to_str().unwrap());
    for (left, right) in [
        ("no_such_model.revenue", "revenue_b.revenue"),
        ("revenue_a.nope", "revenue_b.revenue"),
        ("revenue_a", "revenue_b.revenue"),
        ("revenue_a.revenue", "no_such_model.x"),
    ] {
        let (out, _, code) = cli(&[
            "metric-diff",
            p,
            "--left",
            left,
            "--right",
            right,
            "--schema",
            s,
        ]);
        assert_eq!(code, Some(2), "{left} / {right}");
        assert!(!out.contains("kumosql/metric-diff/v1"));
    }
}

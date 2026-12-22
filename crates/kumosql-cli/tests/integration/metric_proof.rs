//! `kumosql metric-proof`: the JSON document validates against its schema, equals the library's
//! output, is deterministic, carries SQL that passes the read-only check, and rejects bad input.

use std::path::{Path, PathBuf};
use std::process::Command as Process;

use kumosql_cli::{Command, Request};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/metric_proof")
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
    assert_eq!(doc["schema"], Command::MetricProof.schema_id());
    let schema: Value = serde_json::from_str(Command::MetricProof.json_schema()).unwrap();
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

fn run(left: &str, right: &str, extra: &[&str]) -> (String, Option<i32>, String) {
    let project = fixture().join("project");
    let schema = fixture().join("schema.json");
    let mut args = vec![
        "metric-proof",
        project.to_str().unwrap(),
        "--left",
        left,
        "--right",
        right,
        "--schema",
        schema.to_str().unwrap(),
        "--offline",
    ];
    args.extend_from_slice(extra);
    let (out, err, code) = cli(&args);
    (out, code, err)
}

#[test]
fn a_vacuous_filter_is_proven_equivalent_with_its_facts() {
    let (out, code, err) = run("units_all.units", "units_open.units", &[]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(&out);
    assert_eq!(doc["verdict"]["status"], "equivalent");
    let facts = doc["verdict"]["facts"].as_array().unwrap();
    assert!(facts.iter().any(|f| f["statement"]
        .as_str()
        .unwrap()
        .contains("status is NOT NULL")));
    assert_eq!(doc["vacuous"][0]["kind"], "row_scope_missing");
    assert!(doc.get("counterexample").is_none());
}

#[test]
fn a_column_with_itself_is_equivalent() {
    let (out, code, err) = run("units_all.units", "units_all.units", &[]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(&out);
    assert_eq!(doc["verdict"]["status"], "equivalent");
    assert_eq!(doc["verdict"]["method"], "identical");
}

#[test]
fn a_real_difference_has_a_counterexample_and_read_only_sql() {
    let (out, code, err) = run("units_all.units", "units_paid.units", &["--top", "3"]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(&out);
    assert_eq!(doc["verdict"]["status"], "different");
    let cex = &doc["counterexample"];
    assert!(cex["values"][0]["differs"].as_bool().unwrap());
    assert!(cex["tables"]["proj.raw.orders"]["rows"][0]
        .as_array()
        .unwrap()
        .contains(&Value::from("refunded")));
    let mut sql = vec![
        doc["gap_sql"]["summary"].as_str().unwrap(),
        doc["gap_sql"]["top_keys"].as_str().unwrap(),
    ];
    sql.extend(
        doc["attribution"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a["sql"].as_str()),
    );
    assert!(sql.len() >= 3);
    assert!(doc["gap_sql"]["top_keys"]
        .as_str()
        .unwrap()
        .contains("LIMIT 3"));
    for s in sql {
        // the library tests run both read-only validators; here only the shape is checked
        let body = s
            .lines()
            .filter(|l| !l.starts_with("--"))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            body.trim_start().starts_with("WITH") && !body.contains(';'),
            "{s}"
        );
    }
}

#[test]
fn options_reach_the_gap_sql() {
    let (out, code, err) = run(
        "units_all.units",
        "units_paid.units",
        &[
            "--tolerance",
            "abs:0.5",
            "--snapshot",
            "2025-01-01T00:00:00Z",
        ],
    );
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(&out);
    let summary = doc["gap_sql"]["summary"].as_str().unwrap();
    assert!(summary.contains("<= 5e-1"));
    assert!(summary.contains("FOR SYSTEM_TIME AS OF"));
}

#[test]
fn the_output_equals_the_library_and_is_deterministic() {
    let (out, code, err) = run("units_all.units", "units_paid.units", &[]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let api = kumosql_cli::run(
        &Request::MetricProof {
            compiled: None,
            project_dir: fixture().join("project"),
            left: "units_all.units".into(),
            right: "units_paid.units".into(),
            assume_grain: Vec::new(),
            top: None,
            tolerance: None,
            snapshot: None,
            timeout_seconds: None,
            schema: Some(fixture().join("schema.json")),
            search: Default::default(),
        },
        false,
    );
    assert_eq!(out, api.stdout);
    let (again, _, _) = run("units_all.units", "units_paid.units", &[]);
    assert_eq!(out, again, "the output is byte-identical between runs");
}

#[test]
fn bad_input_is_rejected() {
    for (left, right, extra) in [
        ("no_such_model.units", "units_open.units", vec![]),
        ("units_all.nope", "units_open.units", vec![]),
        // a model or column that is not there is not equal to itself
        ("no_such_model.units", "no_such_model.units", vec![]),
        ("units_all.nope", "units_all.nope", vec![]),
        ("units_all", "units_open.units", vec![]),
        ("units_all.units", "units_open.units", vec!["--top", "0"]),
        (
            "units_all.units",
            "units_open.units",
            vec!["--tolerance", "abs:-1"],
        ),
        (
            "units_all.units",
            "units_open.units",
            vec!["--snapshot", "yesterday"],
        ),
    ] {
        let (out, code, _) = run(left, right, &extra);
        assert_eq!(code, Some(2), "{left} / {right} {extra:?}");
        assert!(!out.contains("kumosql/metric-proof/v1"));
    }
}

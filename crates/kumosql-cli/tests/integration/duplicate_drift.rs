//! `kumosql duplicate-drift`: the JSON document validates against its schema, equals the
//! library's output, is deterministic and classifies the groups of a synthetic project.

use std::path::{Path, PathBuf};
use std::process::Command as Process;

use kumosql_cli::{Command, Request};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/duplicate_drift")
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
    assert_eq!(doc["schema"], Command::DuplicateDrift.schema_id());
    let schema: Value = serde_json::from_str(Command::DuplicateDrift.json_schema()).unwrap();
    assert_eq!(schema["properties"]["schema"]["const"], doc["schema"]);
    jsonschema::meta::validate(&schema).unwrap();
    let v = jsonschema::validator_for(&schema).unwrap();
    if let Err(err) = v.validate(&doc) {
        panic!("output failed schema validation: {err}\n{doc:#}");
    }
    doc
}

#[test]
fn the_output_validates_and_equals_the_library() {
    let project = fixture().join("project");
    let schema = fixture().join("schema.json");
    let (p, s) = (project.to_str().unwrap(), schema.to_str().unwrap());
    let (out, err, code) = cli(&["duplicate-drift", p, "--schema", s, "--offline"]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(&out);
    assert_eq!(doc["summary"]["groups"], 2);
    assert_eq!(doc["summary"]["drifted"], 1);
    assert_eq!(doc["summary"]["equivalent"], 1);
    assert_eq!(doc["summary"]["identical"], 0);
    assert_eq!(doc["summary"]["drifted_undecided"], 1);
    let groups = doc["groups"].as_array().unwrap();
    let paid = groups
        .iter()
        .find(|g| g["target"] == "proj.core.paid")
        .unwrap();
    assert_eq!(paid["kept"], "definitions/c/paid.sqlx");
    assert_eq!(paid["class"], "drifted");
    assert_eq!(paid["files"].as_array().unwrap().len(), 3);
    // the identical copy is compared with the kept one too: only the drifted pairs carry a diff
    assert!(paid["pairs"][0]["diff"]
        .as_str()
        .unwrap()
        .contains("+++ definitions/c/paid.sqlx"));
    let open = groups
        .iter()
        .find(|g| g["target"] == "proj.core.open")
        .unwrap();
    assert_eq!(open["class"], "equivalent");
    assert_eq!(open["pairs"][0]["how"], "normalized_equal");

    let api = kumosql_cli::run(
        &Request::DuplicateDrift {
            project_dir: project.clone(),
            compiled: None,
            timeout_seconds: None,
            schema: Some(schema.clone()),
        },
        false,
    );
    assert_eq!(out, api.stdout);
    let (again, _, _) = cli(&["duplicate-drift", p, "--schema", s, "--offline"]);
    assert_eq!(out, again, "the output is byte-identical between runs");
}

#[test]
fn a_project_without_duplicates_has_an_empty_report() {
    let project = fixture().join("project/definitions/c");
    let (out, err, code) = cli(&["duplicate-drift", project.to_str().unwrap()]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(&out);
    assert_eq!(doc["summary"]["groups"], 0);
    assert!(doc["groups"].as_array().unwrap().is_empty());
}

#[test]
fn a_bad_timeout_is_rejected() {
    let project = fixture().join("project");
    let (out, _, code) = cli(&[
        "duplicate-drift",
        project.to_str().unwrap(),
        "--timeout-seconds",
        "0",
    ]);
    assert_eq!(code, Some(2));
    assert!(!out.contains("kumosql/duplicate-drift/v1"));
}

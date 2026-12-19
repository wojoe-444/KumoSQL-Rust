//! `kumosql cube-plan`: the binary and `kumosql_api` give the same document, which matches the
//! shipped schema; bad requests are refused without repeating their values.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use kumosql_cli::{cube_plan_json, run, Command, Request, CUBE_PLAN_REQUEST_SCHEMA};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn example_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/examples/cube-plan-request.json")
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

#[test]
fn the_example_plans_the_same_everywhere_and_matches_the_schemas() {
    let path = example_path();
    let text = std::fs::read_to_string(&path).unwrap();
    let (from_file, code) = cli(&["cube-plan", path.to_str().unwrap(), "--offline"], b"");
    assert_eq!(code, Some(0), "{from_file}");
    let (from_stdin, _) = cli(&["cube-plan", "-"], text.as_bytes());
    let api = run(&Request::CubePlan { request: path }, false);
    assert_eq!(from_file, from_stdin);
    assert_eq!(
        from_file.replace("\r\n", "\n"),
        api.stdout.replace("\r\n", "\n")
    );

    let doc: Value = serde_json::from_str(&from_file).unwrap();
    assert_eq!(doc["schema"], "kumosql/cube-plan/v1");
    assert_eq!(doc["executed"], false);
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

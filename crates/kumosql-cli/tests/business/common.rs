//! Helpers shared by the business checks test binaries.
#![allow(dead_code)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use kumosql_cli::{run, Request};
use serde_json::{json, Value};

pub const BIN: &str = env!("CARGO_BIN_EXE_kumosql");
pub const MARKER: &str = "private_marker";

pub fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

pub fn example_path() -> PathBuf {
    root().join("docs/examples/business-checks-request.json")
}

pub fn example() -> Value {
    serde_json::from_str(&std::fs::read_to_string(example_path()).unwrap()).unwrap()
}

pub struct Run {
    pub stdout: String,
    pub stderr: String,
    pub code: Option<i32>,
}

pub fn cli(args: &[&str], stdin: &[u8]) -> Run {
    let mut child = Process::new(BIN)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let out = child.wait_with_output().unwrap();
    Run {
        stdout: String::from_utf8(out.stdout).unwrap(),
        stderr: String::from_utf8(out.stderr).unwrap(),
        code: out.status.code(),
    }
}

pub fn normalized(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// The error message, after checking that the request is refused as `bad_input`.
pub fn refused(request: &str) -> String {
    let output = run(
        &Request::BusinessChecksJson {
            json: request.into(),
        },
        false,
    );
    assert_eq!(output.exit_code, 2, "{request}\n{}", output.stdout);
    let doc: Value = serde_json::from_str(&output.stdout).unwrap();
    assert_eq!(doc["schema"], "kumosql/error/v1");
    assert_eq!(doc["error"]["kind"], "bad_input", "{request}");
    let message = doc["error"]["message"].as_str().unwrap().to_owned();
    assert!(
        !output.stdout.contains(MARKER) && !output.stderr.unwrap().contains(MARKER),
        "{message}"
    );
    message
}

pub fn with_check(check: Value) -> Value {
    json!({"request": "kumosql/business-checks-request/v1", "checks": [check]})
}

pub fn example_check(index: usize) -> Value {
    example()["checks"][index].clone()
}

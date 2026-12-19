//! Exercise file, text and stdin through the real CLI. The working directory deliberately
//! contains the missing import, so an accidental file fallback changes the result.
use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::Value;

fn run(args: &[&str], stdin: &[u8], code: i32) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_kumosql"))
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/serve"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    assert_eq!(output.stderr.is_empty(), code == 0);
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(doc["kumosql_version"], env!("CARGO_PKG_VERSION"));
    if code != 0 {
        assert_eq!(doc["schema"], "kumosql/error/v1");
        assert!(!doc.to_string().contains("private_input"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("private_input"));
    }
    doc
}

const RUN: &str = include_str!("../fixtures/serve/runs.malloy");
const MODEL: &str = include_str!("../fixtures/serve/model.malloy");
const SQL: &str = "SELECT COUNT(*) AS order_count FROM proj.raw.orders";

#[test]
fn named_imports_match_file_documents() {
    let buffer = format!("model.malloy={MODEL}");
    let memory = ["--name", "runs.malloy", "--buffer", &buffer];
    for (command, path, extra, schema) in [
        (&["malloy"][..], ".", &[][..], "malloy"),
        (
            &["malloy", "resolve"][..],
            ".",
            &["orders", "region_name", "amount"][..],
            "malloy-resolve",
        ),
        (
            &["serve"][..],
            "runs.malloy",
            &["--target", "order_counts", "--target-sql", SQL][..],
            "serve",
        ),
    ] {
        let file = run(&[command, &[path], extra].concat(), &[], 0);
        assert_eq!(file["schema"], format!("kumosql/{schema}/v1"));
        let inline = run(
            &[command, &["--text", RUN], &memory, extra].concat(),
            &[],
            0,
        );
        let piped = run(
            &[command, &["--stdin"], &memory, extra].concat(),
            RUN.as_bytes(),
            0,
        );
        assert_eq!(inline, file);
        assert_eq!(piped, file);
    }
}

#[test]
fn missing_evidence_stays_unknown() {
    for args in [
        &["malloy", "--text", RUN][..],
        &[
            "serve",
            "--text",
            RUN,
            "--target",
            "counts",
            "--equivalence",
        ][..],
    ] {
        let doc = run(args, &[], 0);
        assert!(doc["unknown"]
            .as_array()
            .unwrap()
            .iter()
            .any(|u| u["what"].as_str().unwrap().contains("import")));
    }
    let fields = run(
        &["malloy", "resolve", "--text", MODEL, "orders", "amount"],
        &[],
        0,
    );
    assert_eq!(fields["results"][0]["status"], "unverified");
    let doc = run(
        &[
            "serve",
            "--text",
            MODEL,
            "--target",
            "counts",
            "--equivalence",
        ],
        &[],
        0,
    );
    assert_eq!(doc["equivalence"]["status"], "unknown");
}

#[test]
fn errors_are_bounded_and_redacted() {
    for args in [
        &["malloy", "--text", "private_input", "--name", "../x.malloy"][..],
        &[
            "malloy",
            "--text",
            "private_input",
            "--buffer",
            "main.malloy=duplicate",
        ][..],
        &[
            "serve",
            "--text",
            MODEL,
            "--target",
            "counts",
            "--project",
            ".",
            "--target-sql",
            "private_input",
        ][..],
    ] {
        assert_eq!(run(args, &[], 2)["error"]["kind"], "bad_arguments");
    }
    for bytes in [vec![0xff], vec![b'x'; 1_000_001]] {
        assert_eq!(
            run(&["malloy", "--stdin"], &bytes, 2)["error"]["kind"],
            "bad_input"
        );
    }
    let file = run(&["malloy", ".", "--schema", "missing.json"], &[], 2);
    assert_eq!(
        file,
        run(
            &["malloy", "--text", MODEL, "--schema", "missing.json"],
            &[],
            2
        )
    );
}

#[test]
fn inline_models_take_schema_text_from_stdin() {
    let ddl = b"CREATE TABLE proj.raw.orders (id INT64, region_id INT64, amount NUMERIC)";
    let args = ["malloy", "resolve", "--text", MODEL, "orders", "amount"];
    assert_eq!(run(&args, &[], 0)["results"][0]["status"], "unverified");
    let with_schema = run(&[&args[..], &["--schema", "-"]].concat(), ddl, 0);
    assert_ne!(with_schema["results"][0]["status"], "unverified");
    let doc = run(&["malloy", "--stdin", "--schema", "-"], b"private_input", 2);
    assert_eq!(doc["error"]["kind"], "bad_arguments");
}

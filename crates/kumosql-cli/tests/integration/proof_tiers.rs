//! `shared-models --tiers` and `consolidate` report where each candidate stands; every output
//! validates against the strict schema. Names are invented.

use std::path::{Path, PathBuf};
use std::process::Command as Process;

use kumosql_cli::Command;
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn write(root: &Path, path: &str, text: &str) {
    let full = root.join(path);
    std::fs::create_dir_all(full.parent().unwrap()).unwrap();
    std::fs::write(full, text).unwrap();
}

fn project(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("kumosql-tiers-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    write(
        &root,
        "workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: d\n",
    );
    write(
        &root,
        "definitions/orders.sqlx",
        "config { type: \"declaration\", database: \"p\", schema: \"raw\", name: \"orders\" }\n",
    );
    write(
        &root,
        "definitions/totals.sqlx",
        "config { type: \"table\" }\nWITH base AS (\n  SELECT id, amount, status FROM ${ref(\"orders\")} WHERE status = 'paid' AND amount > 0\n)\nSELECT id, amount FROM base\n",
    );
    write(
        &root,
        "definitions/large.sqlx",
        "config { type: \"table\" }\nWITH base AS (\n  SELECT id, amount, status FROM ${ref(\"orders\")} WHERE status = 'paid' AND amount > 0\n)\nSELECT id FROM base WHERE amount > 10\n",
    );
    root
}

fn run(dir: &Path, args: &[&str]) -> (String, String, Option<i32>) {
    let out = Process::new(BIN)
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    (
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
        out.status.code(),
    )
}

fn validate(command: Command, stdout: &str) -> Value {
    let doc: Value = serde_json::from_str(stdout).unwrap();
    let schema: Value = serde_json::from_str(command.json_schema()).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    if let Err(err) = validator.validate(&doc) {
        panic!("output failed validation: {err}\n{doc:#}");
    }
    doc
}

#[test]
fn tiers_prove_each_repeated_table_and_the_output_validates() {
    let root = project("on");
    let (out, err, code) = run(
        &root,
        &["shared-models", ".", "--min-nodes", "3", "--tiers"],
    );
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = validate(Command::SharedModels, &out);
    assert_eq!(doc["tiers"]["proved"], 1, "{doc:#}");
    assert_eq!(doc["tiers"]["conditional"], 0);
    let group = &doc["groups"][0];
    assert_eq!(group["tier"], "proved");
    assert_eq!(group["proved_by"], "by_construction");
    assert!(group.get("rank").is_none());
}

#[test]
fn without_tiers_the_output_has_no_tiers_summary() {
    let root = project("off");
    let (out, err, code) = run(&root, &["shared-models", ".", "--min-nodes", "3"]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = validate(Command::SharedModels, &out);
    assert!(doc.get("tiers").is_none(), "{doc:#}");
}

#[test]
fn a_patch_reports_the_route_that_proved_each_model() {
    let root = project("patch");
    let (out, _, _) = run(&root, &["shared-models", ".", "--min-nodes", "3"]);
    let id = serde_json::from_str::<Value>(&out).unwrap()["groups"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (out, err, code) = run(
        &root,
        &["shared-models", ".", "--min-nodes", "3", "--group-id", &id],
    );
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = validate(Command::SharedModels, &out);
    assert_eq!(doc["patch"]["tier"], "proved", "{doc:#}");
    assert_eq!(doc["patch"]["proved_by"], "by_construction");
    assert!(doc["patch"]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["role"] == "edited")
        .all(|c| c["proved_by"] == "by_construction"));
}

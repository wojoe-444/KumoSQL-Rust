//! `kumosql usage`, and `--usage` on `change-report` and `impact`: the flags, the documents and
//! their schemas. The matching rules are covered in `kumosql-api/tests/external_consumers.rs`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-external-consumers-tests")
        .join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn project(dir: &Path, name: &str, amount: u32) -> PathBuf {
    let root = dir.join(name);
    fs::create_dir_all(root.join("definitions")).unwrap();
    fs::write(
        root.join("workflow_settings.yaml"),
        "defaultDataset: shop\n",
    )
    .unwrap();
    fs::write(
        root.join("definitions/fct_sales.sqlx"),
        format!("config {{ type: \"table\" }}\nselect 1 as id, {amount} as amount\n"),
    )
    .unwrap();
    root
}

fn run(args: &[&str]) -> (i32, Value) {
    let out = Command::new(BIN)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("kumosql binary runs");
    let doc = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    (out.status.code().unwrap(), doc)
}

fn validate(command: &str, doc: &Value) {
    let out = Command::new(BIN)
        .args(["schema", command])
        .output()
        .expect("kumosql binary runs");
    let schema: Value = serde_json::from_slice(&out.stdout).unwrap();
    let validator = jsonschema::validator_for(&schema).expect("schema compiles");
    let errors: Vec<String> = validator
        .iter_errors(doc)
        .map(|e| format!("{e} at {}", e.instance_path()))
        .collect();
    assert!(errors.is_empty(), "{command}: {}\n{doc}", errors.join("\n"));
}

const ROWS: &str = "consumer,consumer_type,table,columns,last_seen,frequency\n\
Weekly sales board,bi_workbook,shop.fct_sales,amount,2026-11-12,42\n\
Legacy board,bi_workbook,archive.old_sales,amount,2026-09-01,2\n";

#[test]
fn the_usage_schema_is_available_and_the_command_matches_it() {
    let dir = scratch("usage");
    let file = dir.join("usage.csv");
    fs::write(&file, ROWS).unwrap();
    let (code, schema) = run(&["schema", "usage"]);
    assert_eq!(code, 0);
    assert_eq!(schema["properties"]["schema"]["const"], "kumosql/usage/v1");
    let (code, doc) = run(&["usage", file.to_str().unwrap()]);
    assert_eq!(code, 0, "{doc}");
    assert_eq!(doc["consumers"].as_array().unwrap().len(), 2);
    validate("usage", &doc);
    // a missing file is an input error that names it
    let (code, doc) = run(&["usage", dir.join("nowhere.csv").to_str().unwrap()]);
    assert_eq!(code, 2);
    validate("error", &doc);
    // the usage command needs a file
    let (code, _) = run(&["usage"]);
    assert_eq!(code, 2);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn change_report_and_impact_take_usage_and_stay_valid() {
    let dir = scratch("reports");
    let usage = dir.join("usage.csv");
    fs::write(&usage, ROWS).unwrap();
    let base = project(&dir, "base", 10);
    let head = project(&dir, "head", 20);
    let usage = usage.to_str().unwrap();
    let (code, doc) = run(&[
        "change-report",
        base.to_str().unwrap(),
        head.to_str().unwrap(),
        "--usage",
        usage,
    ]);
    assert_eq!(code, 0, "{doc}");
    assert_eq!(
        doc["changes"][0]["external_consumers"][0]["consumer"],
        "Weekly sales board"
    );
    assert_eq!(
        doc["unmatched_external_consumers"][0]["consumer"],
        "Legacy board"
    );
    validate("change-report", &doc);

    let (code, doc) = run(&[
        "impact",
        head.to_str().unwrap(),
        "--table",
        "shop.fct_sales",
        "--column",
        "amount",
        "--usage",
        usage,
    ]);
    assert_eq!(code, 0, "{doc}");
    assert_eq!(
        doc["external_consumers"][0]["consumer"],
        "Weekly sales board"
    );
    assert_eq!(doc["external_consumers"][0]["reason"], "drop_column");
    validate("impact", &doc);
    let _ = fs::remove_dir_all(&dir);
}

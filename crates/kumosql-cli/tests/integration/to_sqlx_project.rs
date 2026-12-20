//! `to-sqlx --project`: references in the project's style, config fields with their sources, a
//! proved reuse of an existing model, and the output validates against the strict schema. Names
//! are invented.

use std::path::{Path, PathBuf};
use std::process::Command as Process;

use kumosql_cli::Command;
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const SQL: &str = "CREATE OR REPLACE TABLE reporting.big_orders AS\nSELECT id, amount FROM shop.orders WHERE status = 'paid' AND amount > 10 AND amount IS NOT NULL;\n";

fn write(root: &Path, path: &str, text: &str) {
    let full = root.join(path);
    std::fs::create_dir_all(full.parent().unwrap()).unwrap();
    std::fs::write(full, text).unwrap();
}

fn project(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("kumosql-to-sqlx-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    write(
        &root,
        "dataform/workflow_settings.yaml",
        "defaultProject: acme\ndefaultDataset: analytics\n",
    );
    write(
        &root,
        "dataform/definitions/orders.sqlx",
        "config { type: \"declaration\", schema: \"shop\", name: \"orders\" }\n",
    );
    write(
        &root,
        "dataform/definitions/stg_paid.sqlx",
        "config { type: \"view\", schema: \"analytics\" }\nSELECT id, customer_id, amount, status FROM ${ref(\"shop\", \"orders\")} WHERE status = 'paid'\n",
    );
    write(
        &root,
        "docs/tables.md",
        "---\nkeys:\n  shop.orders: [id]\ndescriptions:\n  reporting.big_orders: One row per large paid order.\n---\n# Tables\n",
    );
    write(
        &root,
        "rules/conventions.yaml",
        "required_tags: [reporting]\nrequire_description: true\n",
    );
    write(&root, "input.sql", SQL);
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

fn validate(stdout: &str) -> Value {
    let doc: Value = serde_json::from_str(stdout).unwrap();
    let schema: Value = serde_json::from_str(Command::ToSqlx.json_schema()).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    if let Err(err) = validator.validate(&doc) {
        panic!("to-sqlx output failed validation: {err}\n{doc:#}");
    }
    doc
}

#[test]
fn the_project_flags_follow_the_project_and_the_output_validates() {
    let root = project("flags");
    let (out, err, code) = run(
        &root,
        &[
            "to-sqlx",
            "input.sql",
            "--project",
            "dataform",
            "--conventions",
            "rules/conventions.yaml",
            "--documented-keys",
            "docs",
        ],
    );
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = validate(&out);
    let contents = doc["files"][0]["contents"].as_str().unwrap();
    assert!(
        contents.contains("FROM ${ref(\"shop\", \"orders\")}"),
        "{contents}"
    );
    assert!(!contents.contains("FROM shop.orders"), "{contents}");
    assert!(contents.contains("tags: [\"reporting\"]"), "{contents}");
    assert!(contents.contains("uniqueKey: [\"id\"]"), "{contents}");
    let model = &doc["project_changes"]["models"][0];
    let fields: Vec<&str> = model["config"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["field"].as_str().unwrap())
        .collect();
    assert!(fields.contains(&"uniqueKey") && fields.contains(&"nonNull"));
    let reuse = model["reuse"].as_array().unwrap();
    assert!(reuse
        .iter()
        .any(|r| r["model"] == "acme.analytics.stg_paid" && r["relation"] == "containing"));
    assert!(reuse.iter().all(|r| r["verdict"] == "proven"));
    // nothing was written
    assert!(!root.join("definitions").exists());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn the_config_file_supplies_conventions_and_documentation() {
    let root = project("config");
    write(
        &root,
        "kumosql.yaml",
        "conventions: rules/conventions.yaml\ndocumented_keys: [docs]\n",
    );
    let (out, err, code) = run(&root, &["to-sqlx", "input.sql", "--project", "dataform"]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = validate(&out);
    let contents = doc["files"][0]["contents"].as_str().unwrap();
    assert!(contents.contains("tags: [\"reporting\"]"), "{contents}");
    assert!(contents.contains("uniqueKey: [\"id\"]"), "{contents}");
    assert!(
        contents.contains("One row per large paid order."),
        "{contents}"
    );
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn without_project_the_output_is_what_it_was() {
    let root = project("plain");
    let (out, err, code) = run(&root, &["to-sqlx", "input.sql"]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = validate(&out);
    assert!(doc.get("project_changes").is_none());
    assert!(doc["files"][0]["contents"]
        .as_str()
        .unwrap()
        .contains("FROM shop.orders"));
    // the project-only flags need --project
    let (_, _, code) = run(&root, &["to-sqlx", "input.sql", "--conventions", "x.yaml"]);
    assert_ne!(code, Some(0));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_missing_convention_file_names_the_file_not_the_sql() {
    let root = project("missing");
    let (out, _, code) = run(
        &root,
        &[
            "to-sqlx",
            "input.sql",
            "--project",
            "dataform",
            "--conventions",
            "nope.yaml",
        ],
    );
    assert_ne!(code, Some(0));
    assert!(
        out.contains("nope.yaml") && !out.contains("big_orders"),
        "{out}"
    );
    std::fs::remove_dir_all(&root).unwrap();
}

//! `shared-models` with a convention file: the generated config follows it, an existing model is
//! proposed for reuse, and the output validates against the strict schema. Names are invented.

use std::path::{Path, PathBuf};
use std::process::Command as Process;

use kumosql_cli::Command;
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const CONVENTIONS: &str = "name_prefix: int_\nnaming_pattern: \"^int_[a-z0-9_]+$\"\nrequired_tags: [shared]\nrequire_description: true\nschemas: { int_: analytics_int }\n";

fn write(root: &Path, path: &str, text: &str) {
    let full = root.join(path);
    std::fs::create_dir_all(full.parent().unwrap()).unwrap();
    std::fs::write(full, text).unwrap();
}

fn project(name: &str) -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("kumosql-conventions-{name}-{}", std::process::id()));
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
        "definitions/mart_totals.sqlx",
        "config { type: \"table\", schema: \"analytics_mart\", tags: [\"reporting\"], description: \"Paid order totals.\" }\nWITH base AS (\n  SELECT id, amount, status FROM ${ref(\"raw\", \"orders\")} WHERE status = 'paid' AND amount > 0\n)\nSELECT id, amount FROM base\n",
    );
    write(
        &root,
        "definitions/mart_large.sqlx",
        "config { type: \"table\", schema: \"analytics_mart\", tags: [\"reporting\"], description: \"Large paid orders.\" }\nWITH base AS (\n  SELECT id, amount, status FROM ${ref(\"raw\", \"orders\")} WHERE status = 'paid' AND amount > 0\n)\nSELECT id FROM base WHERE amount > 10\n",
    );
    write(
        &root,
        "definitions/paid_orders.sqlx",
        "config { type: \"view\" }\nSELECT id, amount, status FROM ${ref(\"raw\", \"orders\")} WHERE amount > 0 AND 'paid' = status\n",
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

fn validate(stdout: &str) -> Value {
    let doc: Value = serde_json::from_str(stdout).unwrap();
    let schema: Value = serde_json::from_str(Command::SharedModels.json_schema()).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    if let Err(err) = validator.validate(&doc) {
        panic!("shared-models output failed validation: {err}\n{doc:#}");
    }
    doc
}

fn group_id(dir: &Path) -> String {
    let (out, err, code) = run(dir, &["shared-models", ".", "--min-nodes", "3"]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = validate(&out);
    doc["groups"][0]["id"].as_str().unwrap().to_string()
}

#[test]
fn the_convention_file_shapes_the_new_model_and_the_output_validates() {
    let root = project("flag");
    write(&root, "conventions.yaml", CONVENTIONS);
    let id = group_id(&root);
    let (out, err, code) = run(
        &root,
        &[
            "shared-models",
            ".",
            "--min-nodes",
            "3",
            "--group-id",
            &id,
            "--conventions",
            "conventions.yaml",
        ],
    );
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = validate(&out);
    let patch = &doc["patch"];
    assert_eq!(patch["name"], "int_orders_filtered");
    assert_eq!(patch["lint"]["passed"], true, "{}", patch["lint"]);
    assert_eq!(patch["lint"]["conventions_applied"], true);
    assert_eq!(patch["materialization"]["recommended"], "view");
    assert!(patch["inferred_config"]["tags"]
        .as_array()
        .unwrap()
        .contains(&Value::String("shared".into())));
    // an existing model holds the same query: reuse is proposed with every consumer proved
    assert_eq!(patch["reuse"]["proposed"], true, "{}", patch["reuse"]);
    assert_eq!(patch["reuse"]["model"], "p.d.paid_orders");
    // dry run: nothing was written
    assert!(!root.join("definitions/int_orders_filtered.sqlx").exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_config_file_names_the_convention_file() {
    let root = project("config");
    write(&root, "rules/conventions.yaml", CONVENTIONS);
    write(
        &root,
        "kumosql.yaml",
        "conventions: rules/conventions.yaml\n",
    );
    let id = group_id(&root);
    let (out, err, code) = run(
        &root,
        &["shared-models", ".", "--min-nodes", "3", "--group-id", &id],
    );
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = validate(&out);
    assert_eq!(doc["patch"]["name"], "int_orders_filtered");
    assert_eq!(doc["config"]["path"], "kumosql.yaml");
    // `--no-config` ignores it: the bare names stay
    let (out, _, code) = run(
        &root,
        &[
            "--no-config",
            "shared-models",
            ".",
            "--min-nodes",
            "3",
            "--group-id",
            &id,
        ],
    );
    assert_eq!(code, Some(0));
    let doc = validate(&out);
    assert_eq!(doc["patch"]["lint"]["conventions_applied"], false);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_broken_convention_file_is_an_input_error_without_its_text() {
    let root = project("broken");
    write(&root, "conventions.yaml", "naming_pattern: \"(secret\"\n");
    let id = group_id(&root);
    let (out, err, code) = run(
        &root,
        &[
            "shared-models",
            ".",
            "--group-id",
            &id,
            "--min-nodes",
            "3",
            "--conventions",
            "conventions.yaml",
        ],
    );
    assert_eq!(code, Some(2), "{err}\n{out}");
    assert!(
        !out.contains("secret") && !err.contains("secret"),
        "{out}{err}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn near_duplicates_propose_a_proven_superset_and_validate() {
    let root = std::env::temp_dir().join(format!("kumosql-near-dup-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    write(
        &root,
        "workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: d\n",
    );
    write(
        &root,
        "definitions/orders.sqlx",
        "config { type: \"declaration\", database: \"p\", schema: \"shop\", name: \"orders\" }\n",
    );
    write(
        &root,
        "definitions/paid_orders.sqlx",
        "config { type: \"table\" }\nSELECT o.id, o.customer_id, o.amount FROM ${ref(\"shop\", \"orders\")} AS o WHERE o.status = 'paid' AND o.amount > 0\n",
    );
    write(
        &root,
        "definitions/refunded_orders.sqlx",
        "config { type: \"table\" }\nSELECT o.id, o.customer_id, o.amount FROM ${ref(\"shop\", \"orders\")} AS o WHERE o.status = 'refunded' AND o.amount > 0\n",
    );
    // the default output is unchanged: no near-duplicate groups unless asked
    let (out, err, code) = run(&root, &["shared-models", ".", "--min-nodes", "6"]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = validate(&out);
    assert!(doc.get("near_duplicate_groups").is_none());
    let (out, err, code) = run(
        &root,
        &[
            "shared-models",
            ".",
            "--min-nodes",
            "6",
            "--near-duplicates",
        ],
    );
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = validate(&out);
    let groups = doc["near_duplicate_groups"].as_array().unwrap();
    let group = groups
        .iter()
        .find(|g| g["kind"] == "literal_parameters")
        .unwrap_or_else(|| panic!("{doc:#}"));
    assert_eq!(group["status"], "proven", "{doc:#}");
    assert!(group["columns"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c == "status"));
    for caller in group["callers"].as_array().unwrap() {
        assert_eq!(caller["status"], "proven");
        assert!(caller["sql"].as_str().unwrap().contains("status ="));
    }
    let _ = std::fs::remove_dir_all(&root);
}

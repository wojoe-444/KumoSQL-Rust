//! Assumption categories, `--admit`/`--data` and error preservation in the CLI documents (#565).

use std::process::{Command as Process, Stdio};

use kumosql_api::Command;
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn cli(args: &[&str]) -> (Option<i32>, Value, String) {
    let out = Process::new(BIN)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("spawn kumosql");
    let stdout = String::from_utf8(out.stdout).unwrap();
    let doc = serde_json::from_str(&stdout).unwrap_or(Value::Null);
    (
        out.status.code(),
        doc,
        String::from_utf8(out.stderr).unwrap(),
    )
}

fn valid(command: Command, doc: &Value) {
    let schema: Value = serde_json::from_str(command.json_schema()).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let errors: Vec<_> = validator.iter_errors(doc).map(|e| e.to_string()).collect();
    assert!(errors.is_empty(), "{errors:#?}\n{doc:#}");
}

const RENAMED_LEFT: &str = "WITH x AS (SELECT a / b AS r FROM shop.orders) SELECT r FROM x";
const RENAMED_RIGHT: &str = "WITH y AS (SELECT a / b AS r FROM shop.orders) SELECT r FROM y";

#[test]
fn identical_expressions_prove_without_the_runtime_error_caveat() {
    let (code, doc, err) = cli(&["prove", RENAMED_LEFT, RENAMED_RIGHT]);
    assert_eq!(code, Some(0), "{err}");
    valid(Command::Prove, &doc);
    assert_eq!(doc["status"], "proven");
    assert_eq!(doc["proof_outcome"], "unconditional");
    assert_eq!(doc["admission"]["permitted"], true);
    assert_eq!(doc["admission_rules"][0], "proof.unconditional");
    assert_eq!(doc["error_preservation"]["preserved"], true);
    assert_eq!(doc["assumptions"], serde_json::json!([]));
    assert_eq!(doc["assumption_details"], serde_json::json!([]));
}

#[test]
fn a_division_moved_past_a_filter_keeps_the_caveat_and_explains_it() {
    let (code, doc, err) = cli(&[
        "prove",
        "SELECT a / b AS r FROM shop.orders WHERE b <> 0",
        "SELECT r FROM (SELECT a / b AS r, b FROM shop.orders) WHERE b <> 0",
    ]);
    assert_eq!(code, Some(0), "{err}");
    valid(Command::Prove, &doc);
    assert_eq!(doc["status"], "proven");
    assert_eq!(doc["admission"]["permitted"], false);
    assert_eq!(doc["admission_rules"][0], "admit.universal");
    assert_eq!(doc["error_preservation"]["preserved"], false);
    let why = doc["error_preservation"]["reason"].as_str().unwrap();
    assert!(
        why.contains("division") && why.contains("different rows"),
        "{why}"
    );
    let detail = &doc["assumption_details"][0];
    assert_eq!(detail["category"], "universal");
    assert_eq!(detail["code"], "runtime_errors");
    assert_eq!(detail["subject"], Value::Null);
    assert_eq!(detail["status"], "scope");
    assert!(!detail["text"].as_str().unwrap().is_empty());
}

#[test]
fn the_policy_flags_decide_admission_and_name_the_rule() {
    let left = "SELECT a / b AS r FROM shop.orders WHERE b <> 0";
    let right = "SELECT r FROM (SELECT a / b AS r, b FROM shop.orders) WHERE b <> 0";
    let (_, doc, err) = cli(&["prove", left, right, "--admit", "universal"]);
    assert_eq!(doc["admission"]["permitted"], true, "{err}");
    assert_eq!(doc["admission_rules"][1], "admit.universal");
    valid(Command::Prove, &doc);
    let (_, doc, _) = cli(&["prove", left, right, "--admit", "execution"]);
    assert_eq!(doc["admission"]["permitted"], false);
    let (code, doc, _) = cli(&["prove", left, right, "--admit", "everything"]);
    assert_eq!(code, Some(2));
    assert_eq!(doc["error"]["kind"], "bad_arguments");
    let (code, _, _) = cli(&["prove", left, right, "--data", "maybe"]);
    assert_eq!(code, Some(2));
}

#[test]
fn data_assumptions_are_typed_and_follow_the_data_rule() {
    let dir = std::env::temp_dir().join(format!("kumosql_policy_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let schema = dir.join("schema.json");
    std::fs::write(
        &schema,
        r#"{"shop.orders": {"fields": [{"name": "id", "type": "INT64"}, {"name": "code", "type": "STRING"}]}}"#,
    )
    .unwrap();
    let path = schema.to_str().unwrap();
    let args = |extra: &[&'static str]| -> Vec<String> {
        let mut v: Vec<String> = [
            "prove",
            "SELECT id FROM shop.orders WHERE id > 1",
            "SELECT id FROM shop.orders WHERE id >= 2",
            "--schema",
            path,
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        v.extend(extra.iter().map(|s| s.to_string()));
        v
    };
    let run = |extra: &[&'static str]| {
        let owned = args(extra);
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        cli(&refs)
    };
    let (_, doc, err) = run(&[]);
    valid(Command::Prove, &doc);
    assert_eq!(doc["status"], "proven", "{err} {doc}");
    let details = doc["assumption_details"].as_array().unwrap();
    let typed = details
        .iter()
        .find(|d| d["code"] == "declared_type")
        .expect("declared type assumption");
    assert_eq!(typed["category"], "data");
    assert_eq!(typed["subject"], "shop.orders.id");
    assert_eq!(typed["status"], "input");
    for d in details {
        for key in ["category", "code", "subject", "text"] {
            assert!(d.get(key).is_some(), "{d}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

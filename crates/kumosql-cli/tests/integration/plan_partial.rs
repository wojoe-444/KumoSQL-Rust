//! `plan-refactor` keeps the parts of a stage that prove, and reports the others with their files
//! and a check query, never as proven.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const PAID: &str = "WITH paid AS (\n  SELECT id, store_id, amount FROM ${ref(\"orders\")} \
                    WHERE status = 'paid' AND amount > 0 AND store_id IS NOT NULL\n)\n";
/// Ties in `created_date` make the row it picks arbitrary, so one shared evaluation cannot be
/// proved equal to the two copies.
const FIRST: &str = "WITH first_order AS (\n  SELECT id, store_id, ROW_NUMBER() OVER (PARTITION \
                     BY store_id ORDER BY created_date) AS rn FROM ${ref(\"orders\")} WHERE \
                     status = 'open' AND amount > 0\n)\n";

fn project(name: &str, marts: &[(&str, &str, &str)]) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-plan-partial-tests")
        .join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("definitions")).unwrap();
    fs::write(
        dir.join("workflow_settings.yaml"),
        "defaultProject: shop\ndefaultDataset: reporting\n",
    )
    .unwrap();
    fs::write(
        dir.join("definitions/orders.sqlx"),
        "config { type: \"declaration\", database: \"shop\", schema: \"raw\", name: \"orders\" }\n",
    )
    .unwrap();
    for (mart, with, select) in marts {
        fs::write(
            dir.join(format!("definitions/{mart}.sqlx")),
            format!("config {{ type: \"table\" }}\n{with}{select}\n"),
        )
        .unwrap();
    }
    dir
}

const PAID_A: (&str, &str, &str) = ("mart_a", PAID, "SELECT id, store_id FROM paid");
const PAID_B: (&str, &str, &str) = (
    "mart_b",
    PAID,
    "SELECT id, amount FROM paid WHERE amount > 10",
);
const FIRST_C: (&str, &str, &str) = ("mart_c", FIRST, "SELECT id FROM first_order WHERE rn = 1");
const FIRST_D: (&str, &str, &str) = (
    "mart_d",
    FIRST,
    "SELECT store_id, id FROM first_order WHERE rn = 1",
);

fn run(args: &[&str], stdin: &str) -> Value {
    use std::io::Write;
    let mut child = Process::new(BIN)
        .arg("--no-config")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)))
}

fn plan_refactor(dir: &Path, keep: &[&str]) -> Value {
    let dir = dir.to_str().unwrap();
    let mut args = vec!["plan-refactor", dir, "--admit", "universal"];
    for name in keep {
        args.extend(["--keep", name]);
    }
    let doc = run(&args, "");
    let schema = run(&["schema", "plan-refactor"], "");
    let validator = jsonschema::validator_for(&schema).unwrap();
    let errors: Vec<String> = validator.iter_errors(&doc).map(|e| e.to_string()).collect();
    assert!(errors.is_empty(), "{errors:?}");
    doc
}

fn stage<'a>(doc: &'a Value, name: &str) -> &'a Value {
    doc["stages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["stage"] == name)
        .unwrap()
}

/// The unproven entry names both readers of the arbitrary row, with a check for each.
fn assert_left_out(doc: &Value) {
    let unproven = doc["unproven"].as_array().unwrap();
    assert_eq!(unproven.len(), 1, "{doc:#}");
    let entry = &unproven[0];
    let models: Vec<&str> = entry["unproved"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["model"].as_str().unwrap())
        .collect();
    assert_eq!(
        models,
        ["shop.reporting.mart_c", "shop.reporting.mart_d"],
        "{entry:#}"
    );
    assert!(entry["files"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["path"] == "definitions/first_order.sqlx" && f["action"] == "add"));
    assert!(entry["diff"].as_str().unwrap().contains("first_order"));
    let checks = entry["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 2, "{entry:#}");
    for check in checks {
        let sql = check["sql"].as_str().unwrap();
        assert!(sql.contains("COUNT(*) AS violations"), "{sql}");
        assert!(sql.contains("`shop.raw.orders`"), "{sql}");
        assert!(check["note"]
            .as_str()
            .unwrap()
            .contains("differ between runs"));
    }
}

#[test]
fn a_stage_keeps_what_proves_and_reports_the_rest_with_checks() {
    let dir = project("partial", &[PAID_A, PAID_B, FIRST_C, FIRST_D]);
    let keep = ["mart_a", "mart_b", "mart_c", "mart_d"];
    let doc = plan_refactor(&dir, &keep);
    assert_eq!(doc["verified"], true, "{doc:#}");
    assert_eq!(
        doc["changed_files"],
        json!([
            "definitions/mart_a.sqlx",
            "definitions/mart_b.sqlx",
            "definitions/paid.sqlx"
        ]),
        "{doc:#}"
    );
    let shared = stage(&doc, "shared_models");
    assert_eq!(shared["included"], true, "{doc:#}");
    assert_eq!(shared["reason"], "partially_proven", "{doc:#}");
    assert_eq!(shared["units"].as_array().unwrap().len(), 2, "{doc:#}");
    assert_left_out(&doc);

    // the plan replays to the same proved state
    let mut args = vec!["apply-plan", dir.to_str().unwrap(), "--plan", "-"];
    args.extend(["--admit", "universal"]);
    let replay = run(&args, &doc["plan"].to_string());
    assert_eq!(replay["verified"], true, "{replay:#}");
    assert_eq!(replay["changed_files"], doc["changed_files"], "{replay:#}");
}

#[test]
fn an_unprovable_stage_alone_is_never_in_the_plan() {
    let dir = project("alone", &[FIRST_C, FIRST_D]);
    let doc = plan_refactor(&dir, &["mart_c", "mart_d"]);
    assert_eq!(doc["plan"], Value::Null, "{doc:#}");
    assert_eq!(doc["changed_files"], json!([]), "{doc:#}");
    let shared = stage(&doc, "shared_models");
    assert_eq!(shared["included"], false, "{doc:#}");
    assert_eq!(shared["reason"], "not_proved", "{doc:#}");
    assert_left_out(&doc);
}

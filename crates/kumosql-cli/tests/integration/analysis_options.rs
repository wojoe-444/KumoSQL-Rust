//! Options of the project analyses that the engines had and the commands did not:
//! `overlap`/`rollups` scopes, `table-profile --sizes`, `advisor` limits, `metric-diff` facts,
//! `reconcile-sql --map`/`--rules`, `minimize` rules and `shared-models` proofs.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as Process;

use kumosql_cli::Command;
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const DAILY: &str = "SELECT order_date, SUM(amount) AS revenue FROM ${ref(\"raw\", \"orders\")}";

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Folder {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-analysis-options")
            .join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let folder = Folder(dir);
        folder.write(
            "workflow_settings.yaml",
            "defaultProject: proj\ndefaultDataset: core\n",
        );
        folder
    }

    /// The project the analyses of models read.
    fn project(name: &str) -> Folder {
        let folder = Folder::new(name);
        folder.write(
            "definitions/orders.sqlx",
            "config { type: \"declaration\", schema: \"raw\", name: \"orders\" }\n",
        );
        folder.write(
            "schema.sql",
            "CREATE TABLE raw.orders (order_id INT64, customer_id INT64, order_date DATE, amount NUMERIC, qty INT64);\n",
        );
        let table = "config { type: \"table\" }\n";
        let finance = "config { type: \"table\", tags: [\"finance\"] }\n";
        for (file, config, sql) in [
            ("fin/lines", finance, "SELECT order_id, customer_id, order_date, amount, qty FROM ${ref(\"raw\", \"orders\")} WHERE qty > 0".to_string()),
            ("fin/daily_a", finance, format!("{DAILY} WHERE qty > 0 GROUP BY order_date")),
            ("ops/daily_b", table, format!("{DAILY} WHERE qty >= 1 GROUP BY order_date")),
            ("ops/daily_c", table, format!("{DAILY} GROUP BY order_date")),
            ("ops/daily_d", table, format!("{DAILY} WHERE qty IS NOT NULL GROUP BY order_date")),
            ("ops/totals", "config { type: \"view\" }\n", "SELECT customer_id, SUM(amount) AS total FROM ${ref(\"raw\", \"orders\")} GROUP BY customer_id".to_string()),
            ("ops/big", table, "SELECT customer_id, total FROM ${ref(\"totals\")} WHERE total > 10".to_string()),
            ("ops/joined", table, "SELECT l.order_id, t.total FROM ${ref(\"lines\")} AS l JOIN ${ref(\"totals\")} AS t ON l.customer_id = t.customer_id".to_string()),
        ] {
            folder.write(&format!("definitions/{file}.sqlx"), &format!("{config}{sql}\n"));
        }
        folder.write(
            "sizes.json",
            r#"{"proj.core.lines": {"rows": 5000000}, "proj.core.totals": {"rows": 100}, "proj.core.big": {"bytes": 10}}"#,
        );
        folder
    }

    fn write(&self, file: &str, text: &str) {
        let path = self.0.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn call(&self, args: &[&str]) -> (i32, String, String) {
        let out = Process::new(BIN)
            .current_dir(&self.0)
            .args(args)
            .output()
            .unwrap();
        (
            out.status.code().unwrap(),
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    }

    /// The document of a call that succeeds, checked against the command's schema.
    fn ok(&self, command: Command, args: &[&str], more: &[&str]) -> Value {
        let (status, stdout, stderr) = self.call(&[&[command.name()], args, more].concat());
        assert_eq!(status, 0, "{more:?} {stderr}");
        let document: Value = serde_json::from_str(&stdout).unwrap();
        let schema: Value = serde_json::from_str(command.json_schema()).unwrap();
        jsonschema::meta::validate(&schema).unwrap();
        let errors: Vec<String> = jsonschema::validator_for(&schema)
            .unwrap()
            .iter_errors(&document)
            .map(|e| format!("{}: {e}", e.instance_path()))
            .collect();
        assert!(errors.is_empty(), "{errors:#?}\n{document:#}");
        document
    }

    fn refused(&self, args: &[&str]) {
        let (status, stdout, stderr) = self.call(args);
        assert_eq!(status, 2, "{args:?} {stdout}");
        assert!(!(stdout + &stderr).contains("secret"), "{args:?}");
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tables(rows: &Value) -> Vec<&str> {
    let rows = rows.as_array().unwrap().iter();
    rows.map(|r| r["table"].as_str().unwrap()).collect()
}

#[test]
fn overlap_and_rollups_compare_only_with_the_selected_models() {
    let folder = Folder::project("scope");
    let args = [".", "--model", "daily_a", "--schema", "schema.sql"];
    let all = folder.ok(Command::Overlap, &args, &[]);
    assert_eq!(all["candidates_in_scope"], 7, "{all:#}");
    for (flags, wanted) in [
        (["--select", "daily_*"], 3),
        (["--select", "core.daily_b"], 1),
        (["--tag", "FINANCE"], 1),
        (["--folder", "definitions/ops"], 6),
    ] {
        let some = folder.ok(Command::Overlap, &args, &flags);
        assert_eq!(some["candidates_in_scope"], wanted, "{flags:?}");
        assert_eq!(some["skipped"]["outside_scope"], 7 - wanted, "{flags:?}");
    }
    let named = folder.ok(
        Command::Overlap,
        &args,
        &["--select", "daily_b", "--role", "daily_b=dimension"],
    );
    assert_eq!(tables(&named["matches"]), ["proj.core.daily_b"]);
    assert_eq!(named["matches"][0]["role"]["role"], "dimension");

    let rollups = folder.ok(Command::Rollups, &args, &["--select", "lines"]);
    assert_eq!(rollups["candidates_in_scope"], 1);
    assert_eq!(tables(&rollups["rollups"]), ["proj.core.lines"]);

    folder.refused(&["overlap", ".", "--model", "daily_a", "--role", "secret"]);
    folder.refused(&["rollups", ".", "--model", "daily_a", "--sizes", "none.json"]);
}

#[test]
fn row_counts_are_a_signal_of_a_role() {
    let folder = Folder::project("sizes");
    let args = [".", "--schema", "schema.sql"];
    let size = |document: &Value| -> Value {
        let signals = document["roles"]["proj.core.lines"]["signals"].clone();
        let signals = signals.as_array().unwrap().iter();
        signals.clone().find(|s| s["kind"] == "size").unwrap()["available"].clone()
    };
    let without = folder.ok(Command::TableProfile, &args, &[]);
    assert_eq!(size(&without), false);
    let with = folder.ok(Command::TableProfile, &args, &["--sizes", "sizes.json"]);
    assert_eq!(size(&with), true, "{with:#}");
    assert_eq!(with["roles"]["proj.core.lines"]["role"], "fact");
}

#[test]
fn advisor_limits_change_its_static_advice() {
    let folder = Folder::project("advisor");
    let args = [".", "--schema", "schema.sql"];
    let plain = folder.ok(Command::Advisor, &args, &[]);
    let summary = &plain["static_advice"]["summary"];
    assert!(summary.get("view_could_be_table").is_none(), "{summary:#}");
    let unread = summary["unread_model"].clone();
    let advice = folder.ok(
        Command::Advisor,
        &args,
        &["--min-readers", "2", "--max-per-kind", "1"],
    );
    let advice = &advice["static_advice"];
    assert_eq!(advice["summary"]["view_could_be_table"], 1, "{advice:#}");
    assert_eq!(advice["summary"]["unread_model"], unread);
    let items = advice["items"].as_array().unwrap().iter();
    assert_eq!(items.filter(|i| i["kind"] == "unread_model").count(), 1);
}

#[test]
fn metric_diff_takes_facts_about_source_columns() {
    let folder = Folder::project("facts");
    for (left, right, flag) in [
        ("daily_a.revenue", "daily_b.revenue", "--integer"),
        ("daily_c.revenue", "daily_d.revenue", "--not-null"),
    ] {
        let args = [".", "--left", left, "--right", right];
        let plain = folder.ok(Command::MetricDiff, &args, &[]);
        assert_eq!(plain["equal_definitions"], false, "{flag}");
        let told = folder.ok(Command::MetricDiff, &args, &[flag, "proj.raw.orders.qty"]);
        assert_eq!(told["equal_definitions"], true, "{flag} {told:#}");
        let other = folder.ok(
            Command::MetricDiff,
            &args,
            &[flag, "proj.raw.orders.amount"],
        );
        assert_eq!(other["equal_definitions"], false, "{flag}");
    }
}

#[test]
fn metric_proof_takes_a_time_limit() {
    let folder = Folder::project("proof");
    let args = [
        ".",
        "--left",
        "daily_a.revenue",
        "--right",
        "daily_a.revenue",
    ];
    folder.ok(Command::MetricProof, &args, &["--timeout-seconds", "60"]);
    folder.refused(&[&["metric-proof"], &args[..], &["--timeout-seconds", "0"]].concat());
}

#[test]
fn reconcile_sql_takes_a_column_map_and_rules() {
    let folder = Folder::new("reconcile");
    folder.write(
        "pair.sql",
        "CREATE TABLE raw.before (id INT64, total NUMERIC);\nCREATE TABLE raw.after (order_id INT64, amount NUMERIC);\n",
    );
    folder.write("map.json", r#"{"id": "order_id", "total": "amount"}"#);
    folder.write(
        "rules.yaml",
        "- name: rounding\n  predicate: ABS(l.total - r.amount) < 1\n  verified_at: \"2026-01-05\"\n",
    );
    let args = [
        "--left",
        "raw.before",
        "--right",
        "raw.after",
        "--key",
        "id",
        "--schema",
        "pair.sql",
    ];
    folder.refused(&[&["reconcile-sql"], &args[..]].concat());
    let mapped = folder.ok(Command::ReconcileSql, &args, &["--map", "map.json"]);
    assert_eq!(mapped["keys"], json!([["id", "order_id"]]));
    assert!(!mapped["sql"].as_str().unwrap().contains("ABS("));
    let ruled = folder.ok(
        Command::ReconcileSql,
        &args,
        &["--map", "map.json", "--rules", "rules.yaml"],
    );
    let sql = ruled["sql"].as_str().unwrap();
    assert!(sql.contains("ABS(l.`total` - r.`amount`) < 1"), "{sql}");

    folder.refused(&[&["reconcile-sql"], &args[..], &["--map", "none.json"]].concat());
    folder.refused(&[&["reconcile-sql"], &args[..], &["--data-dir", "."]].concat());
    folder.write(
        "rules.yaml",
        "- name: bad\n  predicate: \"secret(\"\n  verified_at: \"2026-01-05\"\n",
    );
    let bad = ["--map", "map.json", "--rules", "rules.yaml"];
    folder.refused(&[&["reconcile-sql"], &args[..], &bad].concat());
}

#[test]
fn minimize_leaves_alone_what_it_is_told_to() {
    let folder = Folder::new("minimize");
    folder.write(
        "tables.json",
        r#"{"base": "SELECT id, amount, note FROM raw.orders", "mid": "SELECT id, amount FROM base", "report": "SELECT id, SUM(amount) AS total FROM mid GROUP BY id"}"#,
    );
    let args = ["tables.json", "--protect", "report"];
    let run = |more: &[&str]| folder.ok(Command::Minimize, &args, more);
    let plain = run(&[]);
    let first = &plain["move_details"][0];
    assert_eq!(first["move"], plain["moves"][0], "{plain:#}");
    assert!(plain.get("move_ranking").is_none());

    let id = first["id"].as_str().unwrap();
    let without = run(&["--exclude-move", id]);
    assert_eq!(without["excluded_moves"][0]["status"], "excluded");
    assert!(!without["moves"]
        .as_array()
        .unwrap()
        .contains(&first["move"]));

    let pinned = run(&["--pin", "base", "--pin", "mid=id,amount"]);
    assert_eq!(pinned["moves"], json!([]));
    assert_eq!(pinned["tables"].as_object().unwrap().len(), 3);

    let limited = run(&["--max-attempts", "1", "--check", "mid"]);
    assert_eq!(limited["stopped"], "attempt limit", "{limited:#}");
    let weighed = run(&["--score-weight", "depth=0", "--max-axis-worsening", "0"]);
    assert_eq!(weighed["move_ranking"]["weights"]["depth"], 0.0);
    run(&["--keep-column", "base=note"]);

    for flags in [
        ["--pin", "secret"],
        ["--check", "secret"],
        ["--keep-column", "secret=id"],
        ["--keep-column", "mid"],
        ["--score-weight", "depth"],
        ["--max-axis-worsening", "-1"],
    ] {
        folder.refused(&[&["minimize"], &args[..], &flags].concat());
    }
}

#[test]
pub(crate) fn shared_models_can_admit_and_explain_near_duplicates() {
    let folder = Folder::new("near");
    folder.write(
        "schema.sql",
        "CREATE TABLE raw.orders (order_id INT64, customer_id INT64, amount NUMERIC, qty NUMERIC);\nCREATE TABLE raw.customers (id INT64, region STRING);\n",
    );
    let sql = "SELECT o.order_id, o.customer_id, o.amount / o.qty AS unit, c.region FROM raw.orders AS o JOIN raw.customers AS c ON o.customer_id = c.id WHERE o.amount > 0";
    let config = "config { type: \"table\" }\n";
    folder.write("definitions/a.sqlx", &format!("{config}{sql}\n"));
    folder.write(
        "definitions/b.sqlx",
        &format!("{config}{sql} AND c.region = 'eu'\n"),
    );
    let args = [".", "--schema", "schema.sql", "--near-duplicates"];
    let run = |more: &[&str]| {
        let mut document = folder.ok(Command::SharedModels, &args, more);
        document["near_duplicate_groups"].take()
    };
    // a division can fail, so the default admits no proof
    let plain = run(&[]);
    assert_eq!(plain[0]["status"], "proven_with_assumptions", "{plain:#}");
    assert!(plain[0]["callers"][0].get("unlockers").is_none());
    let explained = run(&["--conditions"]);
    assert_eq!(explained[0]["status"], plain[0]["status"]);
    let unlockers = &explained[0]["callers"][0]["unlockers"];
    assert!(!unlockers.as_array().unwrap().is_empty(), "{explained:#}");
    let admitted = run(&["--admit", "universal"]);
    assert_eq!(admitted[0]["status"], "proven", "{admitted:#}");
    assert!(!admitted[0]["callers"][0]["assumptions"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(run(&["--similarity", "0.99"]), json!([]));

    folder.refused(&[&["shared-models"], &args[..], &["--similarity", "2"]].concat());
    folder.refused(&[&["shared-models"], &args[..], &["--admit", "user"]].concat());
    folder.refused(&["shared-models", ".", "--conditions"]);
}

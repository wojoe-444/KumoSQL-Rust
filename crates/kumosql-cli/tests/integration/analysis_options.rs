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

#[test]
fn incremental_uses_the_facts_you_state() {
    let folder = Folder::new("incremental-facts");
    folder.write(
        "schema.sql",
        "CREATE TABLE raw.orders (order_no INT64, changed_on TIMESTAMP, amount NUMERIC, secret STRING);\n",
    );
    folder.write(
        "definitions/orders.sqlx",
        "config { type: \"declaration\", schema: \"raw\", name: \"orders\" }\n",
    );
    folder.write(
        "definitions/lines.sqlx",
        r#"config { type: "incremental", uniqueKey: ["order_no"] }
SELECT order_no, changed_on, amount, CURRENT_TIMESTAMP() AS loaded_at FROM ${ref("raw", "orders")}
${when(incremental(), `WHERE changed_on > (SELECT COALESCE(MAX(changed_on), TIMESTAMP '1970-01-01') FROM ${self()})`)}
"#,
    );
    let args = [".", "--schema", "schema.sql"];
    let outcome = |doc: &Value| doc["models"][0]["verdicts"]["append_only"]["outcome"].clone();
    let plain = folder.ok(Command::Incremental, &args, &[]);
    assert_eq!(outcome(&plain), "diverges");
    assert!(plain.get("assumptions").is_none());
    let facts = [
        "--assume-grain",
        "raw.orders=order_no",
        "--event-time",
        "raw.orders=changed_on",
    ];
    // the load time still differs from a full refresh
    let two = folder.ok(Command::Incremental, &args, &facts);
    assert_eq!(outcome(&two), "diverges");
    let all = [&facts[..], &["--ignore-column", "loaded_at"]].concat();
    let all = folder.ok(Command::Incremental, &args, &all);
    assert_ne!(outcome(&all), "diverges", "{all:#}");
    assert_eq!(
        all["assumptions"],
        json!([
            "raw.orders has one row per order_no",
            "changed_on is the event time of raw.orders",
            "loaded_at may differ from a full refresh"
        ])
    );
    for flags in [
        ["--event-time", "raw.orders=secret"],
        ["--event-time", "raw.secret=changed_on"],
        ["--assume-grain", "raw.orders=secret_no"],
        ["--assume-grain", "secret"],
        ["--ignore-column", "secret"],
    ] {
        folder.refused(&[&["incremental"], &args[..], &flags].concat());
    }
}

#[test]
fn a_fingerprint_counts_a_column_that_one_side_lacks() {
    let folder = Folder::new("fingerprint-columns");
    folder.write(
        "both.sql",
        "CREATE TABLE a.t (id INT64, amount NUMERIC);\nCREATE TABLE b.t (id INT64, amount NUMERIC, extra STRING);\n",
    );
    let pair = ["--before", "a.t", "--after", "b.t", "--schema", "both.sql"];
    let both = folder.ok(Command::FingerprintSql, &pair, &[]);
    let both = &both["tables"][0];
    assert_eq!(both["only_after"], json!(["extra"]), "{both:#}");
    assert!(both["compare_sql"].as_str().unwrap().contains("extra"));
    let less = folder.ok(
        Command::FingerprintSql,
        &pair,
        &["--ignore-column", "extra"],
    );
    let sql = less["tables"][0]["compare_sql"].as_str().unwrap();
    assert!(!sql.contains("extra"), "{sql}");
}

#[test]
fn a_report_counts_the_usage_rows_it_could_not_read() {
    let folder = Folder::project("usage-rows");
    folder.write(
        "usage.csv",
        "consumer,table,frequency\nsecret,core.totals,often\nsecret,,3\n",
    );
    folder.write(
        "good.csv",
        "consumer,table,frequency\nboard,core.daily_a,3\n",
    );
    let skipped = json!({"invalid_frequency": 1, "no_table": 1});
    let usage = ["--usage", "usage.csv"];
    let untangle = folder.ok(Command::Untangle, &["."], &usage);
    assert_eq!(untangle["usage_rows_skipped"], skipped);
    // the reader without a readable count still keeps its table
    let args = [".", "--schema", "schema.sql"];
    let reduce = folder.ok(Command::Reduce, &args, &usage);
    assert_eq!(reduce["usage_rows_skipped"], skipped);
    assert_eq!(reduce["keep"], json!(["proj.core.totals"]));
    let metrics = folder.ok(Command::MetricCandidates, &["."], &usage);
    assert_eq!(metrics["usage_rows_skipped"], skipped);
    let good = folder.ok(Command::Untangle, &["."], &["--usage", "good.csv"]);
    assert!(good.get("usage_rows_skipped").is_none());
    // the usage command has the same counts in its own member
    let usage = folder.ok(Command::Usage, &["usage.csv"], &[]);
    assert_eq!(usage["rows"]["skipped"], skipped);
    assert!(usage.get("usage_rows_skipped").is_none());
}

#[test]
fn a_sizes_file_of_another_shape_is_refused() {
    let folder = Folder::project("sizes-shape");
    let sized = |text: &str| {
        folder.write("other.json", text);
        folder.ok(Command::TableProfile, &["."], &["--sizes", "other.json"])
    };
    // BigQuery writes 64-bit integers as text
    let text =
        sized(r#"{"proj.core.lines": {"rows": "5000000"}, "proj.core.totals": {"rows": "100"}}"#);
    let same = folder.ok(Command::TableProfile, &["."], &["--sizes", "sizes.json"]);
    assert_eq!(text["tables"], same["tables"]);
    for text in [
        r#"[{"table": "secret", "rows": 5}]"#,
        r#"{"secret": {"numRows": 5}}"#,
        r#"{"secret": {"rows": "many"}}"#,
        r#"{"secret": {"rows": 5, "columns": {"id": "INT64"}}}"#,
        "not JSON secret",
    ] {
        folder.write("other.json", text);
        folder.refused(&["table-profile", ".", "--sizes", "other.json"]);
        folder.refused(&["advisor", ".", "--sizes", "other.json"]);
    }
}

#[test]
fn schedules_that_match_only_in_part_are_reported() {
    let folder = Folder::project("schedules-part");
    folder.write(
        "workflows.json",
        r#"{"workflowConfigs": [{"name": "nightly", "cronSchedule": "0 3 * * *", "releaseConfig": "production",
            "invocationConfig": {"includedTargets": [{"schema": "core", "name": "daily_a"}, {"schema": "core", "name": "gone"}]}}]}"#,
    );
    for command in [Command::Advisor, Command::SharedModels] {
        let plain = folder.ok(command, &["."], &[]);
        assert!(plain.get("unresolved_schedules").is_none());
        let group = plain["groups"][0]["id"].as_str().map(str::to_string);
        let mut flags = vec!["--workflows", "workflows.json"];
        if command == Command::SharedModels {
            assert!(group.is_none(), "{plain:#}");
            flags.push("--tiers");
        }
        let partly = folder.ok(command, &["."], &flags);
        let found = &partly["unresolved_schedules"][0];
        assert_eq!(found["config"], "nightly", "{partly:#}");
        assert_eq!(found["status"], "resolved");
        assert!(found["unmatched_targets"][0]
            .as_str()
            .unwrap()
            .ends_with("gone"));
    }
}

#[test]
fn project_checks_run_the_query_rules_when_asked() {
    let folder = Folder::project("query-rules");
    folder.write(
        "definitions/ops/twice.sqlx",
        "config { type: \"table\" }\nWITH few AS (SELECT order_id FROM ${ref(\"lines\")} LIMIT 5)\nSELECT a.order_id FROM few AS a JOIN few AS b ON a.order_id = b.order_id\n",
    );
    let all = folder.ok(Command::ProjectChecks, &["."], &[]);
    assert!(!all.to_string().contains("query_rules"));
    let args = [".", "--check", "query_rules"];
    let rules = folder.ok(Command::ProjectChecks, &args, &[]);
    let found = &rules["findings"][0];
    assert_eq!(found["table"], "proj.core.twice", "{rules:#}");
    assert_eq!(found["file"], "definitions/ops/twice.sqlx");
    assert!(found["line"].as_str().unwrap().ends_with("(limit_reread)"));
    assert_eq!(rules["summary"][0]["check"], "query_rules");
    let (status, _, _) =
        folder.call(&[&["project-checks"], &args[..], &["--fail-on", "findings"]].concat());
    assert_eq!(status, 3);
}

#[test]
fn a_join_order_needs_statistics_of_every_table() {
    let folder = Folder::new("join-stats");
    folder.write("a.csv", "x,y\n1,2\n2,3\n");
    folder.write("b.csv", "x,z\n1,abc\n2,def\n");
    let join = "SELECT a.y FROM a JOIN b ON a.x = b.x";
    let files = ["--table", "a=a.csv", "--table", "b=b.csv"];
    let save = [&files[..], &["--save-stats", "stats.gz"]].concat();
    let whole = folder.ok(Command::JoinOrder, &[join], &save);
    assert!(whole.get("filters_not_read").is_none());
    let stats = ["--stats", "stats.gz"];
    folder.ok(Command::JoinOrder, &[join], &stats);
    folder.refused(&[
        "join-order",
        "SELECT a.y FROM a JOIN secret ON a.x = secret.x",
        "--stats",
        "stats.gz",
    ]);
    // the evaluator has no such function, so the filter keeps every row
    let filtered = format!("{join} WHERE ST_GEOHASH(b.z) = 'x'");
    let filtered = folder.ok(Command::JoinOrder, &[&filtered], &stats);
    assert_eq!(filtered["filters_not_read"], json!(["b"]), "{filtered:#}");
}

#[test]
fn a_boundary_says_when_it_did_not_read_every_file() {
    let folder = Folder::project("boundary-files");
    for n in 0..=200 {
        folder.write(&format!("reports/r{n:03}.txt"), "nothing\n");
    }
    folder.write(
        "boundary.yaml",
        "producers: []\nconsumers:\n  - {name: board, kind: dashboard, path: \"reports/*.txt\"}\n",
    );
    let args = [".", "--file", "boundary.yaml", "--table", "daily_a"];
    let many = folder.ok(Command::Boundary, &args, &[]).to_string();
    assert!(many.contains("more than 200 files"), "{many}");
    fs::remove_file(folder.0.join("reports/r000.txt")).unwrap();
    let all = folder.ok(Command::Boundary, &args, &[]).to_string();
    assert!(!all.contains("more than 200 files"), "{all}");
}

#[test]
fn a_reduction_keeps_the_unit_tests_of_the_tables_it_keeps() {
    let folder = Folder::new("unit-tests");
    folder.write(
        "schema.sql",
        "CREATE TABLE raw.orders (id INT64, amount INT64);\n",
    );
    folder.write(
        "definitions/orders.sqlx",
        "config { type: \"declaration\", schema: \"raw\", name: \"orders\" }\n",
    );
    let table = "config { type: \"table\" }\n";
    let unit = |table: &str, name: &str| {
        folder.write(
            &format!("definitions/{name}.sqlx"),
            &format!("config {{ type: \"test\", dataset: \"{table}\" }}\ninput \"mid\" {{\n  SELECT 1 AS id, 2 AS amount\n}}\nSELECT 1 AS id, 2 AS total\n"),
        );
    };
    for (name, sql) in [
        (
            "mid",
            "SELECT id, amount FROM ${ref(\"raw\", \"orders\")} WHERE amount > 0",
        ),
        (
            "top",
            "SELECT id, SUM(amount) AS total FROM ${ref(\"mid\")} GROUP BY id",
        ),
        ("spare", "SELECT id FROM ${ref(\"raw\", \"orders\")}"),
    ] {
        folder.write(
            &format!("definitions/{name}.sqlx"),
            &format!("{table}{sql}\n"),
        );
        unit(name, &format!("{name}_test"));
    }
    let args = [".", "--schema", "schema.sql", "--keep", "top"];
    let gone = |doc: &Value| -> Vec<String> {
        let rows = doc["removed"].as_array().unwrap().iter();
        rows.map(|r| r["path"].as_str().unwrap_or("").to_string())
            .collect()
    };
    let few = folder.ok(Command::Reduce, &args, &[]);
    assert!(!gone(&few).contains(&"definitions/top_test.sqlx".into()));
    assert!(gone(&few).contains(&"definitions/spare_test.sqlx".into()));
    // a table that is folded away takes its test with it, and the other test is named
    let fold = folder.ok(Command::Reduce, &args, &["--admit", "universal"]);
    assert!(gone(&fold).contains(&"definitions/mid.sqlx".into()));
    assert!(gone(&fold).contains(&"definitions/mid_test.sqlx".into()));
    assert!(!gone(&fold).contains(&"definitions/top_test.sqlx".into()));
    let notes = fold["notes"].to_string();
    assert!(notes.contains("top_test has input rows for"), "{notes}");
}

#[test]
fn actions_declared_in_yaml_are_reported_as_not_read() {
    let folder = Folder::new("actions-yaml");
    folder.write("definitions/daily.sql", "SELECT id FROM raw.orders\n");
    folder.write(
        "definitions/actions.yaml",
        "actions:\n  - table:\n      filename: daily.sql\n      dataset: mart\n",
    );
    let found = folder.ok(Command::Actions, &["."], &[]);
    assert_eq!(found["unknown"][0]["file"], "definitions/actions.yaml");
    assert_eq!(found["unknown"][0]["code"], "actions_yaml_not_read");
    let checks = folder.ok(Command::ProjectChecks, &["."], &[]);
    assert_eq!(checks["findings"][0]["check"], "loader_diagnostics");
    folder.write("graph.json", r#"{"tables": []}"#);
    let graph = ["--compiled", "graph.json"];
    let compiled = folder.ok(Command::Actions, &["."], &graph).to_string();
    assert!(!compiled.contains("actions_yaml_not_read"), "{compiled}");
}

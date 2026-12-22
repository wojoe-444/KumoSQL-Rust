//! `--admit`, `--data`, `--contracts`, `--strict-admission` (`--no-assume-assertions`) and
//! `--assume-assertions` on the refactor commands, `refactor_admission` in kumosql.yaml, and the
//! documents they print, checked against their JSON Schemas. Synthetic `shop` fixtures. Offline.

use std::path::PathBuf;
use std::process::{Command as Process, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_api::Command;
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "kumosql-cli-refactor-admission-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn write(&self, rel: &str, text: &str) -> String {
        let path = self.0.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn dir(&self) -> String {
        self.0.to_string_lossy().into_owned()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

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

/// Both sources declare the key `id`; only `shop.customers(id)` is checked by an assertion.
fn shop() -> Scratch {
    let s = Scratch::new();
    s.write(
        "definitions/customers.sqlx",
        "config { type: \"declaration\", schema: \"shop\", name: \"customers\", uniqueKey: [\"id\"] }\n",
    );
    s.write(
        "definitions/orders.sqlx",
        "config { type: \"declaration\", schema: \"shop\", name: \"orders\", uniqueKey: [\"id\"] }\n",
    );
    s.write(
        "definitions/customers_unique.sqlx",
        "config { type: \"assertion\" }\nSELECT id FROM ${ref(\"customers\")} GROUP BY id HAVING COUNT(*) > 1\n",
    );
    s.write(
        "definitions/customers_view.sqlx",
        "config { type: \"view\" }\nSELECT id, name FROM ${ref(\"customers\")}\n",
    );
    s.write(
        "definitions/report.sqlx",
        "config { type: \"table\" }\nSELECT o.id, v.name FROM ${ref(\"orders\")} AS o LEFT JOIN ${ref(\"customers_view\")} AS v ON o.customer_id = v.id\n",
    );
    s
}

fn consolidate(s: &Scratch, extra: &[&str]) -> (Option<i32>, Value, String) {
    let dir = s.dir();
    let mut args = vec![
        "--no-config",
        "consolidate",
        dir.as_str(),
        "--table",
        "customers_view",
        "--target",
        "report",
    ];
    args.extend_from_slice(extra);
    cli(&args)
}

#[test]
fn refactor_commands_assume_enabled_assertions_by_default() {
    let s = shop();
    let (code, doc, err) = consolidate(&s, &[]);
    assert_eq!(code, Some(0), "{err}");
    valid(Command::Consolidate, &doc);
    assert_eq!(doc["fact_admission"]["assume_assertions"], true, "{doc:#}");
    assert_eq!(
        doc["fact_admission"]["assumed"],
        serde_json::json!(["shop.customers: key (id)"]),
        "{doc:#}"
    );

    let dir = s.dir();
    let (code, doc, err) = cli(&[
        "--no-config",
        "reduce",
        dir.as_str(),
        "--keep",
        "report",
        "--max-seconds",
        "30",
    ]);
    assert_eq!(code, Some(0), "{err}");
    valid(Command::Reduce, &doc);
    assert_eq!(doc["fact_admission"]["assume_assertions"], true, "{doc:#}");
    assert!(doc["proof_outcome"].is_string(), "{doc:#}");

    let (code, doc, err) = cli(&[
        "--no-config",
        "verify",
        "--base",
        dir.as_str(),
        "--head",
        dir.as_str(),
        "--keep",
        "report",
    ]);
    assert_eq!(code, Some(0), "{err}");
    valid(Command::Verify, &doc);
    assert_eq!(doc["fact_admission"]["assume_assertions"], true, "{doc:#}");
}

#[test]
fn strict_admission_and_its_alias_assume_nothing() {
    let s = shop();
    for flag in ["--strict-admission", "--no-assume-assertions"] {
        let (code, doc, err) = consolidate(&s, &[flag]);
        assert_eq!(code, Some(0), "{flag}: {err}");
        valid(Command::Consolidate, &doc);
        assert_eq!(doc["fact_admission"]["assume_assertions"], false, "{doc:#}");
        assert_eq!(doc["fact_admission"]["authorized_facts"], false, "{doc:#}");
        assert_eq!(doc["fact_admission"]["assumed"], serde_json::json!([]));
    }
    let (code, _, _) = consolidate(&s, &["--strict-admission", "--assume-assertions"]);
    assert_eq!(code, Some(2));
    let (code, _, _) = consolidate(&s, &["--strict-admission", "--data", "authorize"]);
    assert_eq!(code, Some(2));
    // consolidate admits execution like reduce; `user` never applies to a refactor
    let (code, doc, err) = consolidate(&s, &["--admit", "execution"]);
    assert_eq!(code, Some(0), "{err}");
    valid(Command::Consolidate, &doc);
    let (code, _, _) = consolidate(&s, &["--admit", "user"]);
    assert_eq!(code, Some(2));
}

#[test]
fn the_config_file_can_make_refactors_strict_and_a_flag_wins() {
    let s = shop();
    let config = s.write("kumosql.yaml", "refactor_admission: strict\n");
    let dir = s.dir();
    let run = |extra: &[&str]| {
        let mut args = vec![
            "--config",
            config.as_str(),
            "consolidate",
            dir.as_str(),
            "--table",
            "customers_view",
            "--target",
            "report",
        ];
        args.extend_from_slice(extra);
        cli(&args)
    };
    let (code, doc, err) = run(&[]);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(doc["fact_admission"]["assume_assertions"], false, "{doc:#}");
    let (code, doc, err) = run(&["--assume-assertions"]);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(doc["fact_admission"]["assume_assertions"], true, "{doc:#}");

    let bad = s.write("bad.yaml", "refactor_admission: loose\n");
    let (code, _, _) = cli(&["--config", bad.as_str(), "consolidate", dir.as_str()]);
    assert_eq!(code, Some(2));
}

#[test]
fn contracts_admit_and_prove_take_assume_assertions() {
    let s = shop();
    let contracts = s.write(
        "contracts.json",
        r#"{"schema":"kumosql/contracts/v1","contracts":[
          {"id":"customers_key","origin":"asserted",
           "fact":{"kind":"unique","relation":"shop.customers","columns":["id"]}}]}"#,
    );
    let (code, doc, err) = cli(&["contracts-admit", contracts.as_str(), "--assume-assertions"]);
    assert_eq!(code, Some(0), "{err}");
    valid(Command::ContractsAdmit, &doc);
    assert_eq!(doc["policy"], "active_assertions");
    assert_eq!(doc["converted"][0]["support"], "contract", "{doc:#}");
    let (code, doc, err) = cli(&[
        "contracts-admit",
        contracts.as_str(),
        "--policy",
        "active_assertions",
        "--data",
        "require_check_sql",
    ]);
    assert_eq!(code, Some(0), "{err}");
    valid(Command::ContractsAdmit, &doc);
    assert!(
        doc["converted"][0]["check_sql"]["sql"].is_string(),
        "{doc:#}"
    );
    let (code, _, _) = cli(&[
        "contracts-admit",
        contracts.as_str(),
        "--policy",
        "strict",
        "--assume-assertions",
    ]);
    assert_eq!(code, Some(2));

    let schema = s.write(
        "schema.json",
        r#"{"shop.customers": {"fields": [{"name": "id", "type": "INT64"}, {"name": "name", "type": "STRING"}]},
            "shop.orders": {"fields": [{"name": "id", "type": "INT64"}, {"name": "customer_id", "type": "INT64"}]}}"#,
    );
    let left =
        "SELECT o.id FROM shop.orders AS o LEFT JOIN shop.customers AS c ON o.customer_id = c.id";
    let right = "SELECT o.id FROM shop.orders AS o";
    let (code, doc, err) = cli(&[
        "prove",
        "--contracts",
        contracts.as_str(),
        "--schema",
        schema.as_str(),
        "--assume-assertions",
        left,
        right,
    ]);
    assert_eq!(code, Some(0), "{err}");
    valid(Command::Prove, &doc);
    assert_eq!(doc["admission"]["permitted"], true, "{doc:#}");
    assert_eq!(doc["proof_outcome"], "conditional", "{doc:#}");
    let (code, _, _) = cli(&["prove", "--assume-assertions", left, right]);
    assert_eq!(code, Some(2), "--assume-assertions needs --contracts");
}

/// `stg_orders` states three inline checks and a standalone assertion reads it; `report` passes
/// its rows through; `dated` stamps the rows of `stg_dates` with `CURRENT_DATE()`.
fn orders() -> Scratch {
    let s = Scratch::new();
    s.write(
        "workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: shop\n",
    );
    s.write(
        "definitions/orders.sqlx",
        "config { type: \"declaration\", database: \"p\", schema: \"raw\", name: \"orders\" }\n",
    );
    s.write(
        "definitions/stg_orders.sqlx",
        "config {\n  type: \"view\",\n  assertions: {\n    uniqueKey: [\"order_id\"],\n    nonNull: [\"order_id\"],\n    rowConditions: [\"amount >= 0\"]\n  }\n}\nSELECT order_id, customer_id, amount FROM ${ref(\"orders\")} WHERE status = 'paid'\n",
    );
    s.write(
        "definitions/report.sqlx",
        "config { type: \"table\" }\nSELECT customer_id, SUM(amount) AS total FROM ${ref(\"stg_orders\")} GROUP BY customer_id\n",
    );
    s.write(
        "definitions/paid_positive.sqlx",
        "config { type: \"assertion\" }\nSELECT order_id FROM ${ref(\"stg_orders\")} WHERE amount < 0\n",
    );
    s.write(
        "definitions/stg_dates.sqlx",
        "config { type: \"view\" }\nSELECT order_id, amount FROM ${ref(\"orders\")} WHERE status = 'paid'\n",
    );
    s.write(
        "definitions/dated.sqlx",
        "config { type: \"table\" }\nSELECT order_id, amount, CURRENT_DATE() AS as_of FROM ${ref(\"stg_dates\")}\n",
    );
    s
}

fn fold(s: &Scratch, table: &str, target: &str, extra: &[&str]) -> (Option<i32>, Value, String) {
    let dir = s.dir();
    let mut args = vec![
        "--no-config",
        "consolidate",
        dir.as_str(),
        "--table",
        table,
        "--target",
        target,
        "--admit",
    ];
    args.extend_from_slice(extra);
    cli(&args)
}

#[test]
pub(crate) fn consolidate_admit_execution_lists_the_stable_query_premise() {
    let s = orders();
    let (code, refused, err) = fold(&s, "stg_dates", "dated", &["universal"]);
    assert_eq!(code, Some(0), "{err}");
    valid(Command::Consolidate, &refused);
    assert_eq!(refused["status"], "unknown", "{refused:#}");
    let (code, admitted, err) = fold(&s, "stg_dates", "dated", &["universal,execution"]);
    assert_eq!(code, Some(0), "{err}");
    valid(Command::Consolidate, &admitted);
    assert_eq!(admitted["status"], "equivalent", "{admitted:#}");
    assert!(
        admitted["admission"]["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["code"] == "authorized_premise"
                && r["detail"]
                    .as_str()
                    .unwrap()
                    .starts_with("CURRENT_DATE/CURRENT_TIMESTAMP-style calls")),
        "{admitted:#}"
    );
}

#[test]
fn consolidate_migrate_assertions_proposes_standalone_files_and_rewrites_readers() {
    let s = orders();
    let (code, plain, err) = fold(&s, "stg_orders", "report", &["universal"]);
    assert_eq!(code, Some(0), "{err}");
    valid(Command::Consolidate, &plain);
    assert_eq!(plain["assertion_readers"][0]["status"], "dropped");
    assert_eq!(plain["dropped_assertions"].as_array().unwrap().len(), 3);

    let (code, doc, err) = fold(
        &s,
        "stg_orders",
        "report",
        &["universal", "--migrate-assertions"],
    );
    assert_eq!(code, Some(0), "{err}");
    valid(Command::Consolidate, &doc);
    assert_eq!(doc["migrate_assertions"], true);
    assert_eq!(doc["assertion_readers"][0]["status"], "migrated", "{doc:#}");
    let files = doc["assertion_files"].as_array().unwrap();
    assert_eq!(files.len(), 2, "{doc:#}");
    assert_eq!(
        files[0]["path"],
        "definitions/stg_orders_assertions_uniqueKey_0.sqlx"
    );
    assert!(doc["migrated_assertions"]
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e["target"]["kind"] == "standalone"));
    // a proposal only: nothing was written
    assert!(!s
        .0
        .join("definitions/stg_orders_assertions_uniqueKey_0.sqlx")
        .exists());
}

#[test]
fn consolidate_usage_refuses_a_consumed_table_and_allow_delete_lets_it_go() {
    let s = orders();
    let usage = s.write(
        "exports/usage.csv",
        "consumer,consumer_type,table,columns,last_seen,frequency\nWeekly board,bi_workbook,shop.stg_orders,amount,2026-11-12,42\n",
    );
    let (code, doc, _) = fold(
        &s,
        "stg_orders",
        "report",
        &["universal", "--usage", usage.as_str()],
    );
    assert_eq!(code, Some(2), "{doc:#}");
    assert!(
        doc["error"]["message"]
            .as_str()
            .unwrap()
            .contains("externally_consumed"),
        "{doc:#}"
    );
    let (code, doc, err) = fold(
        &s,
        "stg_orders",
        "report",
        &[
            "universal",
            "--usage",
            usage.as_str(),
            "--allow-delete",
            "stg_orders",
        ],
    );
    assert_eq!(code, Some(0), "{err}");
    valid(Command::Consolidate, &doc);
    assert_eq!(doc["externally_consumed"][0]["model"], "p.shop.stg_orders");

    // the `usage` key of kumosql.yaml applies too
    let config = s.write("kumosql.yaml", "usage: [exports/usage.csv]\n");
    let dir = s.dir();
    let (code, doc, _) = cli(&[
        "--config",
        config.as_str(),
        "consolidate",
        dir.as_str(),
        "--table",
        "stg_orders",
        "--target",
        "report",
        "--admit",
        "universal",
    ]);
    assert_eq!(code, Some(2), "{doc:#}");
}

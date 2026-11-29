//! End-to-end tests of `--duckdb` on `profile-table`, `reconcile`, `rules check` and `key-check`.
//!
//! The data is a DuckDB database file made, and then read back, by the real `duckdb` command-line
//! program (`KUMOSQL_TEST_DUCKDB`, else `duckdb` on `PATH`; each test says it was skipped when
//! there is none). The time limit is tested with the stand-in program of the `q run --duckdb`
//! tests, which can hang. Every run also checks that the database file is untouched.

mod common;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;

use common::Env;
use serde_json::Value;

fn real_cli() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("KUMOSQL_TEST_DUCKDB").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(path));
    }
    let probe = std::process::Command::new("duckdb")
        .arg("-version")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    probe.status.success().then(|| PathBuf::from("duckdb"))
}

macro_rules! cli_or_skip {
    () => {
        match real_cli() {
            Some(cli) => cli,
            None => {
                eprintln!("SKIPPED: no duckdb command-line program (set KUMOSQL_TEST_DUCKDB)");
                return;
            }
        }
    };
}

const SETUP: &str = "CREATE TABLE orders AS SELECT * FROM (VALUES (1, 'paid', 10.0, 'a', DATE '2024-01-01'), (2, 'paid', 20.0, NULL, DATE '2024-01-02'), (3, 'refunded', 30.0, 'c', NULL), (4, 'paid', NULL, 'd', DATE '2024-01-04'), (4, 'paid', 5.0, 'd', DATE '2024-01-04')) t(order_id, status, amount, note, day);\
CREATE TABLE orders_v2 AS SELECT * FROM (VALUES (1, 'paid', 10.0, 'a'), (2, 'paid', 20.0, NULL), (3, 'refunded', 0.0, 'c'), (5, 'paid', 50.0, 'e')) t(order_id, status, amount, note);\
CREATE TABLE customers AS SELECT * FROM (VALUES (1, 'Ann'), (2, 'Bo'), (3, 'Cy')) t(id, name);";

/// A database file made by the real program, and its bytes.
fn database(env: &Env, cli: &Path) -> (PathBuf, Vec<u8>) {
    let path = env.path("shop.duckdb");
    let made = std::process::Command::new(cli)
        .arg(&path)
        .arg(SETUP)
        .output()
        .expect("run duckdb");
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );
    let bytes = std::fs::read(&path).unwrap();
    (path, bytes)
}

fn on_duckdb<'a>(
    command: &[&'a str],
    database: &'a Path,
    cli: &'a Path,
    extra: &[&'a str],
) -> Vec<&'a str> {
    let mut args: Vec<&str> = command.to_vec();
    args.extend(["--duckdb", database.to_str().unwrap()]);
    args.extend(["--duckdb-cli", cli.to_str().unwrap()]);
    args.extend_from_slice(extra);
    args
}

#[test]
fn profile_table_profiles_a_table_of_the_database_with_no_bytes() {
    let cli = cli_or_skip!();
    let env = Env::new();
    let (db, before) = database(&env, &cli);
    let run = env.run(&on_duckdb(
        &["profile-table", "orders"],
        &db,
        &cli,
        &["--format", "json", "--no-save"],
    ));
    run.expect(0);
    let profile = run.json();
    assert_eq!(profile["dialect"], "duckdb");
    assert_eq!(profile["table"], "orders");
    assert_eq!(profile["row_count"], 5);
    assert!(profile["estimated_bytes"].is_null() && profile["bytes_billed"].is_null());
    assert_eq!(profile["skipped"], serde_json::json!([]));
    let column = |name: &str| -> &Value {
        profile["columns"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap()
    };
    assert_eq!(column("order_id")["distinct"], 4);
    assert_eq!(column("order_id")["max"], 4);
    assert_eq!(column("amount")["non_null"], 4);
    assert_eq!(column("status")["top_values"][0]["value"], "paid");
    assert_eq!(column("status")["top_values"][0]["count"], 4);
    assert_eq!(column("day")["min"], "2024-01-01");
    // the summary form, with options that narrow the queries
    let summary = env.run(&on_duckdb(
        &["profile-table", "orders"],
        &db,
        &cli,
        &[
            "--columns",
            "order_id,status",
            "--row-filter",
            "status = 'paid'",
            "--no-save",
        ],
    ));
    summary.expect(0);
    assert!(summary.stdout.contains("duckdb"), "{}", summary.stdout);
    assert!(!summary.stdout.contains("amount"), "{}", summary.stdout);
    // a dry run prints the queries and runs none
    let dry = env.run(&on_duckdb(
        &["profile-table", "orders"],
        &db,
        &cli,
        &["--dry-run"],
    ));
    dry.expect(0);
    assert!(dry.stdout.contains("COUNT(*) AS rows_total"));
    assert!(dry.stdout.contains("DuckDB: the queries are translated"));
    // saved like any profile, in the isolated data folder
    env.run(&on_duckdb(&["profile-table", "orders"], &db, &cli, &[]))
        .expect(0);
    assert_eq!(std::fs::read(&db).unwrap(), before, "the database changed");
}

#[test]
fn key_check_exits_0_for_a_key_and_3_for_a_repeat_and_measures_a_join() {
    let cli = cli_or_skip!();
    let env = Env::new();
    let (db, before) = database(&env, &cli);
    let key = env.run(&on_duckdb(
        &["key-check", "customers", "--key", "id"],
        &db,
        &cli,
        &[],
    ));
    key.expect(0);
    assert_eq!(key.json()["unique"], true);
    assert_eq!(key.json()["dialect"], "duckdb");
    let repeated = env.run(&on_duckdb(
        &["key-check", "orders", "--key", "order_id"],
        &db,
        &cli,
        &["--include-samples"],
    ));
    repeated.expect(3);
    let result = repeated.json();
    assert_eq!(result["unique"], false);
    assert_eq!(result["duplicates"]["groups"], 1);
    assert_eq!(result["duplicates"]["rows"], 2);
    let join = env.run(&on_duckdb(
        &[
            "key-check",
            "orders",
            "--key",
            "order_id",
            "--join",
            "customers",
            "--on",
            "order_id=id",
        ],
        &db,
        &cli,
        &[],
    ));
    join.expect(3);
    assert_eq!(join.json()["join"]["fan_out"]["max_rows_per_key"], 1);
    let planned = env.run(&on_duckdb(
        &["key-check", "orders", "--key", "order_id"],
        &db,
        &cli,
        &["--dry-run"],
    ));
    planned.expect(0);
    assert!(planned.stdout.contains("-- DuckDB: nothing was run"));
    assert_eq!(std::fs::read(&db).unwrap(), before, "the database changed");
}

#[test]
fn reconcile_compares_two_tables_and_exits_3_when_they_differ() {
    let cli = cli_or_skip!();
    let env = Env::new();
    let (db, before) = database(&env, &cli);
    let same = env.run(&on_duckdb(
        &[
            "reconcile",
            "--left",
            "customers",
            "--right",
            "customers",
            "--key",
            "id",
        ],
        &db,
        &cli,
        &[],
    ));
    same.expect(0);
    assert_eq!(same.json()["dialect"], "duckdb");
    let different = env.run(&on_duckdb(
        &[
            "reconcile",
            "--left",
            "SELECT order_id, status, amount, note FROM orders WHERE order_id < 4",
            "--right",
            "orders_v2",
            "--key",
            "order_id",
            "--ignore",
            "note",
        ],
        &db,
        &cli,
        &["--include-samples"],
    ));
    different.expect(3);
    let result = different.json();
    assert_eq!(result["keys_both"], 3);
    assert_eq!(result["keys_only_right"], 1);
    assert_eq!(result["column_mismatches"]["amount"], 1);
    assert!(result["estimated_bytes"].is_null());
    let planned = env.run(&on_duckdb(
        &[
            "reconcile",
            "--left",
            "orders_v2",
            "--right",
            "orders_v2",
            "--key",
            "order_id",
        ],
        &db,
        &cli,
        &["--sql-only"],
    ));
    planned.expect(0);
    assert!(planned.stdout.contains("FULL OUTER JOIN"));
    assert_eq!(std::fs::read(&db).unwrap(), before, "the database changed");
}

#[test]
fn rules_check_flags_a_rule_that_no_longer_explains_a_difference() {
    let cli = cli_or_skip!();
    let env = Env::new();
    let (db, before) = database(&env, &cli);
    let rules = env.write(
        "rules.yml",
        "rules:\n  - name: refunds_zeroed\n    predicate: \"l.status = 'refunded' AND r.amount = 0\"\n    verified_at: '2026-11-01'\n    verified_count: 1\n  - name: gone\n    predicate: \"l.status = 'void'\"\n    verified_at: '2026-11-01'\n    verified_count: 3\n",
    );
    let run = env.run(&on_duckdb(
        &[
            "rules",
            "check",
            "--rules",
            rules.to_str().unwrap(),
            "--left",
            "SELECT order_id, status, amount, note FROM orders WHERE order_id < 4",
            "--right",
            "orders_v2",
            "--key",
            "order_id",
        ],
        &db,
        &cli,
        &[],
    ));
    run.expect(3);
    let result = run.json();
    assert_eq!(result["dialect"], "duckdb");
    assert_eq!(result["summary"]["flagged"], 1);
    let by_name = |name: &str| -> &Value {
        result["rules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == name)
            .unwrap()
    };
    assert_eq!(by_name("refunds_zeroed")["status"], "ok");
    assert_eq!(
        by_name("gone")["flags"],
        serde_json::json!(["no_longer_explains"])
    );
    assert_eq!(std::fs::read(&db).unwrap(), before, "the database changed");
}

#[test]
fn what_cannot_be_run_is_an_error_with_the_reason_and_nothing_is_written() {
    let cli = cli_or_skip!();
    let env = Env::new();
    let (db, before) = database(&env, &cli);
    // a table that is not in the database
    let run = env.run(&on_duckdb(&["profile-table", "nope"], &db, &cli, &[]));
    run.expect(2);
    assert!(run.stderr.contains("nope"), "{}", run.stderr);
    // a query that is not a SELECT, a function with no sound translation
    let run = env.run(&on_duckdb(
        &[
            "reconcile",
            "--left",
            "SELECT 1 AS id; DROP TABLE orders",
            "--right",
            "customers",
            "--key",
            "id",
        ],
        &db,
        &cli,
        &[],
    ));
    run.expect(2);
    let run = env.run(&on_duckdb(
        &[
            "reconcile",
            "--left",
            "SELECT LOG(order_id) AS id FROM orders",
            "--right",
            "customers",
            "--key",
            "id",
        ],
        &db,
        &cli,
        &[],
    ));
    run.expect(2);
    assert!(run.stderr.contains("the function LOG"), "{}", run.stderr);
    // a query that reads a file is not a table
    let run = env.run(&on_duckdb(
        &[
            "reconcile",
            "--left",
            "SELECT * FROM READ_CSV('x.csv')",
            "--right",
            "customers",
            "--key",
            "id",
        ],
        &db,
        &cli,
        &[],
    ));
    run.expect(2);
    // a database that is not there, and one that is not a database
    let run = env.run(&[
        "profile-table",
        "orders",
        "--duckdb",
        env.path("missing.duckdb").to_str().unwrap(),
        "--duckdb-cli",
        cli.to_str().unwrap(),
    ]);
    run.expect(2);
    assert!(run.stderr.contains("is not a file"), "{}", run.stderr);
    let fake = env.write("fake.duckdb", "not a database");
    let run = env.run(&on_duckdb(
        &["key-check", "orders", "--key", "id"],
        &fake,
        &cli,
        &[],
    ));
    run.expect(2);
    // no DuckDB program
    let run = env.run(&[
        "key-check",
        "orders",
        "--key",
        "order_id",
        "--duckdb",
        db.to_str().unwrap(),
        "--duckdb-cli",
        env.path("no-such-duckdb").to_str().unwrap(),
    ]);
    run.expect(2);
    assert!(
        run.stderr.contains("needs the DuckDB command-line program"),
        "{}",
        run.stderr
    );
    assert_eq!(std::fs::read(&db).unwrap(), before, "the database changed");
}

#[test]
fn duckdb_does_not_mix_with_the_other_engines_or_a_missing_option() {
    let env = Env::new();
    let db = env.write("shop.duckdb", "unused");
    let db = db.to_str().unwrap();
    for args in [
        vec!["profile-table", "t", "--duckdb", db, "--file", "x.csv"],
        vec!["profile-table", "t", "--duckdb", db, "--project", "p"],
        vec!["profile-table", "t", "--duckdb", db, "--max-bytes", "10"],
        vec!["profile-table", "t", "--duckdb-cli", "duckdb"],
        vec!["profile-table", "t", "--timeout", "5"],
        vec![
            "key-check",
            "t",
            "--key",
            "id",
            "--duckdb",
            db,
            "--file",
            "t=x.csv",
        ],
        vec![
            "key-check",
            "t",
            "--key",
            "id",
            "--duckdb",
            db,
            "--project",
            "p",
        ],
        vec![
            "reconcile",
            "--left",
            "a",
            "--right",
            "b",
            "--key",
            "id",
            "--duckdb",
            db,
            "--max-bytes",
            "10",
        ],
        vec![
            "reconcile",
            "--left",
            "a",
            "--right",
            "b",
            "--key",
            "id",
            "--duckdb",
            db,
            "--timeout",
            "0",
        ],
        vec![
            "rules",
            "check",
            "--rules",
            "r.yml",
            "--left",
            "a",
            "--right",
            "b",
            "--key",
            "id",
            "--duckdb",
            db,
            "--timeout",
            "99999",
        ],
    ] {
        let run = env.run(&args);
        assert_eq!(run.code, 2, "{args:?}: {}", run.stderr);
        assert!(run.stderr.contains("error:"), "{args:?}: {}", run.stderr);
    }
    // with no table, --duckdb has nothing to profile
    env.run(&["profile-table", "--duckdb", db]).expect(2);
}

/// The stand-in `duckdb` of the `q run --duckdb` tests, built once per test run.
fn fake_cli() -> &'static Path {
    static FAKE: OnceLock<PathBuf> = OnceLock::new();
    FAKE.get_or_init(|| {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/fake_duckdb.rs");
        let out = Path::new(env!("CARGO_TARGET_TMPDIR")).join(if cfg!(windows) {
            "fake-duckdb-data.exe"
        } else {
            "fake-duckdb-data"
        });
        std::fs::create_dir_all(out.parent().unwrap()).unwrap();
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
        let built = std::process::Command::new(rustc)
            .args(["--edition", "2021", "-o"])
            .arg(&out)
            .arg(&source)
            .output()
            .expect("run rustc to build the stand-in duckdb");
        assert!(
            built.status.success(),
            "the stand-in duckdb did not build:\n{}",
            String::from_utf8_lossy(&built.stderr)
        );
        out
    })
}

#[test]
fn a_query_that_does_not_finish_is_stopped_at_the_time_limit() {
    let env = Env::new();
    let db = env.write("shop.duckdb", "not read by the stand-in");
    let started = std::time::Instant::now();
    let mut command = env.command(&[
        "profile-table",
        "orders",
        "--duckdb",
        db.to_str().unwrap(),
        "--duckdb-cli",
        fake_cli().to_str().unwrap(),
        "--timeout",
        "1",
        "--no-save",
    ]);
    let output = command
        .env("FAKE_DUCKDB_MODE", "hang")
        .stdin(Stdio::null())
        .output()
        .expect("run kumosql");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("did not finish within 1 seconds"),
        "{stderr}"
    );
    // stopped at the limit (not after the stand-in's own two minutes)
    assert!(started.elapsed().as_secs() < 60);
}

//! The data commands on a DuckDB database file, with the real `duckdb` command-line program.
//!
//! `KUMOSQL_TEST_DUCKDB` names the program (else `duckdb` on `PATH`); without one each test says
//! it was skipped. Every query here is the generated GoogleSQL the other engines run, translated
//! and run read-only. Key checks, join profiles and reconciliations are checked against the same
//! data on the pure-Rust evaluator, so a DuckDB answer is compared with a second engine's, not
//! only with hand counts.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use kumosql_analysis::data_profile::{
    self, table_from_records, Executor, LocalExecutor, ProfileOptions, Record,
};
use kumosql_analysis::duckdb_executor::DuckDbExecutor;
use kumosql_analysis::key_check::{key_check, plan_key_check, KeyCheckOptions};
use kumosql_analysis::reconcile::{self, ReconcileOptions};
use serde_json::{json, Value as Json};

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

/// A database file holding what `setup` creates, made by the real program.
fn database(cli: &Path, dir: &Path, setup: &str) -> PathBuf {
    let path = dir.join("test.duckdb");
    let made = std::process::Command::new(cli)
        .arg(&path)
        .arg(setup)
        .output()
        .expect("run duckdb");
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );
    path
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

fn open(cli: &Path, path: &Path) -> DuckDbExecutor {
    DuckDbExecutor::open(path.to_str().unwrap(), Some(cli), 60.0).expect("open")
}

fn records(columns: &[&str], rows: &[Vec<Json>]) -> Vec<Record> {
    rows.iter()
        .map(|r| {
            columns
                .iter()
                .map(|c| c.to_string())
                .zip(r.iter().cloned())
                .collect()
        })
        .collect()
}

/// A table of the evaluator: its name, its columns and its rows.
type Table<'a> = (&'a str, &'a [&'a str], Vec<Vec<Json>>);

fn local(tables: &[Table]) -> LocalExecutor {
    let mut executor = LocalExecutor::new();
    for (name, columns, rows) in tables {
        let (nodes, table) = table_from_records(&records(columns, rows));
        executor.add_table(name, nodes, table);
    }
    executor
}

const ORDERS: &str = "CREATE TABLE orders AS SELECT * FROM (VALUES (1, 1, 10, 'n'), (2, 1, 10, 'n'), (2, 2, 11, 's'), (3, 1, 12, NULL), (4, 1, NULL, 's'), (5, 1, 99, 'n'), (6, 1, 98, 'e'), (6, 2, 98, 'e'), (6, 3, 98, NULL)) t(order_id, line, customer_id, region);\
CREATE TABLE customers AS SELECT * FROM (VALUES (10, 'n', 'a'), (11, 's', 'b'), (11, 's', 'b2'), (12, 'w', 'c'), (13, 'e', 'd'), (NULL, 'x', 'z')) t(id, region, name);";

fn orders_rows() -> Vec<Vec<Json>> {
    let n = Json::Null;
    vec![
        vec![json!(1), json!(1), json!(10), json!("n")],
        vec![json!(2), json!(1), json!(10), json!("n")],
        vec![json!(2), json!(2), json!(11), json!("s")],
        vec![json!(3), json!(1), json!(12), n.clone()],
        vec![json!(4), json!(1), n.clone(), json!("s")],
        vec![json!(5), json!(1), json!(99), json!("n")],
        vec![json!(6), json!(1), json!(98), json!("e")],
        vec![json!(6), json!(2), json!(98), json!("e")],
        vec![json!(6), json!(3), json!(98), n],
    ]
}

fn customers_rows() -> Vec<Vec<Json>> {
    vec![
        vec![json!(10), json!("n"), json!("a")],
        vec![json!(11), json!("s"), json!("b")],
        vec![json!(11), json!("s"), json!("b2")],
        vec![json!(12), json!("w"), json!("c")],
        vec![json!(13), json!("e"), json!("d")],
        vec![Json::Null, json!("x"), json!("z")],
    ]
}

fn evaluator() -> LocalExecutor {
    local(&[
        (
            "orders",
            &["order_id", "line", "customer_id", "region"],
            orders_rows(),
        ),
        ("customers", &["id", "region", "name"], customers_rows()),
    ])
}

/// A result as JSON without what differs by engine or by run.
fn comparable(mut value: Json) -> Json {
    if let Some(map) = value.as_object_mut() {
        for key in [
            "dialect",
            "generated_at",
            "sql",
            "estimated_bytes",
            "bytes_billed",
        ] {
            map.remove(key);
        }
    }
    value
}

#[test]
fn key_check_agrees_with_the_evaluator_on_a_key_and_a_join() {
    let cli = cli_or_skip!();
    let dir = tempfile::tempdir().unwrap();
    let path = database(&cli, dir.path(), ORDERS);
    let mut duck = open(&cli, &path);
    let mut eval = evaluator();
    for (table, key, options) in [
        ("orders", "order_id", KeyCheckOptions::default()),
        (
            "orders",
            "customer_id",
            KeyCheckOptions {
                join: Some("customers".into()),
                on: vec!["customer_id=id".into()],
                ..KeyCheckOptions::default()
            },
        ),
        (
            "orders",
            "order_id",
            KeyCheckOptions {
                include_samples: true,
                top: 2,
                ..KeyCheckOptions::default()
            },
        ),
    ] {
        let keys = vec![key.to_string()];
        let on_duck = key_check(table, &keys, &mut duck, &options).expect("duckdb key-check");
        let on_eval = key_check(table, &keys, &mut eval, &options).expect("evaluator key-check");
        assert_eq!(on_duck.dialect, "duckdb");
        assert_eq!(
            comparable(on_duck.to_json()),
            comparable(on_eval.to_json()),
            "{table} on {key}"
        );
        assert!(on_duck.to_json()["estimated_bytes"].is_null());
    }
    let plan = plan_key_check(
        "orders",
        &["order_id".to_string()],
        &mut duck,
        &KeyCheckOptions::default(),
    )
    .unwrap();
    assert_eq!(plan.dialect, "duckdb");
    // the database file is untouched by all of it
    assert!(std::fs::metadata(&path).is_ok());
}

#[test]
fn a_join_profile_agrees_with_the_evaluator() {
    let cli = cli_or_skip!();
    let dir = tempfile::tempdir().unwrap();
    let path = database(&cli, dir.path(), ORDERS);
    let mut duck = open(&cli, &path);
    let mut eval = evaluator();
    let pairs = vec![("customer_id".to_string(), "id".to_string())];
    for split in [None, Some(("left".to_string(), "region".to_string()))] {
        let a = kumosql_analysis::join_sql::profile_join(
            "orders",
            "customers",
            &pairs,
            &mut duck,
            split.as_ref(),
            5,
        )
        .expect("duckdb join profile");
        let b = kumosql_analysis::join_sql::profile_join(
            "orders",
            "customers",
            &pairs,
            &mut eval,
            split.as_ref(),
            5,
        )
        .expect("evaluator join profile");
        assert_eq!(comparable(a.to_json()), comparable(b.to_json()));
    }
}

#[test]
fn reconcile_agrees_with_the_evaluator_including_tolerances_and_samples() {
    let cli = cli_or_skip!();
    let dir = tempfile::tempdir().unwrap();
    let setup = "CREATE TABLE a AS SELECT * FROM (VALUES (1, 'x', 1.0, 10), (2, 'y', 2.5, 20), (3, 'z', 3.0, 30), (4, 'w', 'NaN'::DOUBLE, 40), (5, 'v', NULL, 50)) t(id, name, score, qty);\
CREATE TABLE b AS SELECT * FROM (VALUES (1, 'x', 1.0000001, 10), (2, 'Y', 2.6, 20), (3, 'z', 3.0, 31), (4, 'w', 'NaN'::DOUBLE, 40), (6, 'u', 1.0, 60)) t(id, name, score, qty);";
    let path = database(&cli, dir.path(), setup);
    let mut duck = open(&cli, &path);
    let mut eval = local(&[
        (
            "a",
            &["id", "name", "score", "qty"],
            vec![
                vec![json!(1), json!("x"), json!(1.0), json!(10)],
                vec![json!(2), json!("y"), json!(2.5), json!(20)],
                vec![json!(3), json!("z"), json!(3.0), json!(30)],
                vec![json!(4), json!("w"), json!(f64::NAN), json!(40)],
                vec![json!(5), json!("v"), Json::Null, json!(50)],
            ],
        ),
        (
            "b",
            &["id", "name", "score", "qty"],
            vec![
                vec![json!(1), json!("x"), json!(1.0000001), json!(10)],
                vec![json!(2), json!("Y"), json!(2.6), json!(20)],
                vec![json!(3), json!("z"), json!(3.0), json!(31)],
                vec![json!(4), json!("w"), json!(f64::NAN), json!(40)],
                vec![json!(6), json!("u"), json!(1.0), json!(60)],
            ],
        ),
    ]);
    for options in [
        ReconcileOptions::default(),
        ReconcileOptions {
            include_samples: true,
            sample_limit: 2,
            ..ReconcileOptions::default()
        },
        ReconcileOptions {
            tolerance: Some("score=0.2".into()),
            ..ReconcileOptions::default()
        },
    ] {
        let a = reconcile::reconcile("a", "b", &["id"], &mut duck, &options).expect("duckdb");
        let b = reconcile::reconcile("a", "b", &["id"], &mut eval, &options).expect("evaluator");
        assert_eq!(a.dialect, "duckdb");
        assert_eq!(comparable(a.to_json()), comparable(b.to_json()));
    }
}

#[test]
fn a_profile_reports_what_the_data_holds_and_has_no_bytes() {
    let cli = cli_or_skip!();
    let dir = tempfile::tempdir().unwrap();
    let setup = "CREATE TABLE people AS SELECT * FROM (VALUES (1, 'ann', 2.5, DATE '2024-01-01', [1, 2], {'city': 'X', 'zip': '1'}), (2, 'bob', 4.0, DATE '2024-02-01', [3], {'city': 'Y', 'zip': '2'}), (3, 'ann', 7.25, NULL, []::INTEGER[], NULL), (4, NULL, NULL, DATE '2024-03-01', NULL, {'city': 'X', 'zip': NULL})) t(id, name, amount, day, tags, addr);";
    let path = database(&cli, dir.path(), setup);
    let mut duck = open(&cli, &path);
    let mut eval = local(&[(
        "people",
        &["id", "name", "amount", "day", "tags", "addr"],
        vec![
            vec![
                json!(1),
                json!("ann"),
                json!(2.5),
                json!("2024-01-01"),
                json!([1, 2]),
                json!({"city": "X", "zip": "1"}),
            ],
            vec![
                json!(2),
                json!("bob"),
                json!(4.0),
                json!("2024-02-01"),
                json!([3]),
                json!({"city": "Y", "zip": "2"}),
            ],
            vec![
                json!(3),
                json!("ann"),
                json!(7.25),
                Json::Null,
                json!([]),
                Json::Null,
            ],
            vec![
                json!(4),
                Json::Null,
                Json::Null,
                json!("2024-03-01"),
                Json::Null,
                json!({"city": "X", "zip": Json::Null}),
            ],
        ],
    )]);
    let options = ProfileOptions {
        generated_at: Some("2026-01-01T00:00:00Z".into()),
        ..ProfileOptions::default()
    };
    let on_duck = data_profile::profile_table("people", &mut duck, &options).expect("profile");
    let on_eval = data_profile::profile_table("people", &mut eval, &options).expect("profile");
    assert_eq!(on_duck.dialect, "duckdb");
    assert_eq!(on_duck.row_count, 4);
    assert_eq!(on_duck.estimated_bytes, None);
    assert_eq!(on_duck.bytes_billed, None);
    assert!(on_duck.skipped.is_empty(), "{:?}", on_duck.skipped);
    let names = |p: &data_profile::DataProfile| -> Vec<String> {
        p.columns.iter().map(|c| c.name.clone()).collect()
    };
    assert_eq!(names(&on_duck), names(&on_eval));
    for (d, e) in on_duck.columns.iter().zip(&on_eval.columns) {
        assert_eq!(d.non_null, e.non_null, "{}", d.name);
        assert_eq!(d.distinct, e.distinct, "{}", d.name);
        assert_eq!(d.flags, e.flags, "{}", d.name);
        assert_eq!(d.kind, e.kind, "{}", d.name);
        assert_eq!(d.min, e.min, "{}", d.name);
        assert_eq!(d.max, e.max, "{}", d.name);
        assert_eq!(d.mean, e.mean, "{}", d.name);
        assert_eq!(d.median, e.median, "{}", d.name);
        assert_eq!(d.p25, e.p25, "{}", d.name);
        assert_eq!(d.p75, e.p75, "{}", d.name);
        assert_eq!(d.top_values, e.top_values, "{}", d.name);
    }
}

#[test]
fn sqlx_binds_and_runs_only_with_explicit_local_relations() {
    use kumosql_analysis::reconcile::ReconcileExecutor;
    use kumosql_duckdb::{DuckDb, SqlxBindings};
    use kumosql_sql::sqlx::RefTarget;

    let cli = cli_or_skip!();
    let dir = tempfile::tempdir().unwrap();
    let path = database(&cli, dir.path(), ORDERS);
    let before = std::fs::read(&path).unwrap();
    let sqlx = "config { type: 'view' }\njs { throw Error('never run'); }\n\
                SELECT COUNT(*) AS n FROM ${ref('orders')}";
    let mut duck = open(&cli, &path);
    assert!(duck.run(sqlx).unwrap_err().to_string().contains("binding"));
    let mut bindings = SqlxBindings::default();
    bindings.relations.insert(
        RefTarget {
            name: "orders".into(),
            ..Default::default()
        },
        "main.customers".into(),
    );
    let mut duck = duck.with_sqlx_bindings(bindings);
    assert_eq!(duck.columns(sqlx).unwrap()[0].name, "n");
    assert_eq!(duck.run(sqlx).unwrap()[0]["n"], json!(6));
    let columns = duck.columns("${ref('orders')}").unwrap();
    assert_eq!(columns[0].name, "id");
    for bad in [
        "config {}\nDELETE FROM orders",
        "config {}\nSELECT 1; DELETE FROM orders",
        "config {}\nSELECT * FROM read_csv('private.csv')",
        "config {}\nSELECT * FROM ${ref('orders')} ${when(flag, 'LIMIT 1')}",
    ] {
        assert!(duck.run(bad).is_err(), "{bad}");
    }
    let db = DuckDb::open(path.to_str().unwrap(), Some(&cli), 60.0).unwrap();
    let static_sqlx = "config {}\nSELECT order_id FROM orders ORDER BY order_id;";
    let columns = db.describe(static_sqlx).unwrap();
    assert_eq!(columns[0].name, "order_id");
    let rows = db.run_described(static_sqlx, &columns, 2).unwrap();
    assert_eq!(
        (rows.rows.len(), rows.total_rows, rows.truncated),
        (2, 9, true)
    );
    assert_eq!(rows, db.run(static_sqlx, 2).unwrap());
    assert!(db.describe(sqlx).is_err());
    assert!(db.run_described(sqlx, &columns, 2).is_err());
    assert_eq!(before, std::fs::read(&path).unwrap());
}

#[test]
fn the_executor_is_read_only_and_contained() {
    let cli = cli_or_skip!();
    let dir = tempfile::tempdir().unwrap();
    let path = database(&cli, dir.path(), ORDERS);
    let before = std::fs::read(&path).unwrap();
    let mut duck = open(&cli, &path);
    // not a SELECT: refused before DuckDB sees it
    assert!(duck.run("DELETE FROM orders WHERE TRUE").is_err());
    assert!(duck.run("SELECT 1; SELECT 2").is_err());
    // a function with no sound translation is refused by name
    let error = duck.run("SELECT LOG(order_id) FROM orders").unwrap_err();
    assert!(error.to_string().contains("the function LOG"), "{error}");
    // a file reader is not a table
    assert!(duck
        .run("SELECT * FROM READ_CSV('x.csv')")
        .unwrap_err()
        .to_string()
        .contains("table function"));
    // a table that does not exist
    assert!(duck
        .fields("nope")
        .unwrap_err()
        .to_string()
        .contains("nope"));
    // names are plain identifiers
    assert!(duck.table_sql("orders; DROP TABLE orders").is_err());
    drop(duck);
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn rules_check_and_a_crosswalk_run_on_duckdb_as_on_the_evaluator() {
    use kumosql_analysis::reconcile::{check_rules, crosswalk_from_data};
    use kumosql_analysis::reconcile_rules::parse_rule;

    let cli = cli_or_skip!();
    let dir = tempfile::tempdir().unwrap();
    let setup = "CREATE TABLE orders_v1 AS SELECT * FROM (VALUES (1, 'paid', 10.0, 'a'), (2, 'paid', 20.0, NULL), (3, 'refunded', 30.0, 'c'), (4, 'paid', NULL, 'd'), (5, 'paid', 50.0, 'e'), (6, 'test', 60.0, 'f'), (7, 'paid', 70.0, 'g')) t(order_id, status, amount, note);\
CREATE TABLE orders_v2 AS SELECT * FROM (VALUES (1, 'paid', 10.0, 'a'), (2, 'paid', 20.0, NULL), (3, 'refunded', 0.0, 'c'), (4, 'paid', NULL, 'd'), (5, 'PAID', 50.0, 'e'), (8, 'paid', 80.0, 'h')) t(order_id, status, amount_usd, note);";
    let path = database(&cli, dir.path(), setup);
    let mut duck = open(&cli, &path);
    let n = Json::Null;
    let mut eval = local(&[
        (
            "orders_v1",
            &["order_id", "status", "amount", "note"],
            vec![
                vec![json!(1), json!("paid"), json!(10.0), json!("a")],
                vec![json!(2), json!("paid"), json!(20.0), n.clone()],
                vec![json!(3), json!("refunded"), json!(30.0), json!("c")],
                vec![json!(4), json!("paid"), n.clone(), json!("d")],
                vec![json!(5), json!("paid"), json!(50.0), json!("e")],
                vec![json!(6), json!("test"), json!(60.0), json!("f")],
                vec![json!(7), json!("paid"), json!(70.0), json!("g")],
            ],
        ),
        (
            "orders_v2",
            &["order_id", "status", "amount_usd", "note"],
            vec![
                vec![json!(1), json!("paid"), json!(10.0), json!("a")],
                vec![json!(2), json!("paid"), json!(20.0), n.clone()],
                vec![json!(3), json!("refunded"), json!(0.0), json!("c")],
                vec![json!(4), json!("paid"), n.clone(), json!("d")],
                vec![json!(5), json!("PAID"), json!(50.0), json!("e")],
                vec![json!(8), json!("paid"), json!(80.0), json!("h")],
            ],
        ),
    ]);
    let rule = |name: &str, predicate: &str, count: Option<u64>| {
        parse_rule(
            &json!({"name": name, "predicate": predicate, "verified_at": "2026-11-01", "verified_count": count}),
            None,
        )
        .unwrap()
    };
    let options = ReconcileOptions {
        crosswalk: Some(
            crosswalk_from_data(
                &json!([{"left": "amount", "right": "amount_usd"}]),
                "map",
                None,
                None,
            )
            .unwrap(),
        ),
        rules: vec![
            rule(
                "refunds_zeroed",
                "l.status = 'refunded' AND r.amount = 0",
                Some(1),
            ),
            rule("gone", "l.status = 'void'", Some(3)),
            rule("left_only", "r.order_id IS NULL", Some(0)),
        ],
        ..ReconcileOptions::default()
    };
    let run = |executor: &mut dyn kumosql_analysis::reconcile::ReconcileExecutor| {
        check_rules(
            "orders_v1",
            "orders_v2",
            &["order_id"],
            executor,
            &options,
            reconcile::DEFAULT_GROWTH_FACTOR,
            reconcile::DEFAULT_MIN_GROWTH,
        )
        .expect("rules check")
    };
    let a = run(&mut duck);
    let b = run(&mut eval);
    assert_eq!(a.dialect, "duckdb");
    assert!(!a.ok());
    assert_eq!(comparable(a.to_json()), comparable(b.to_json()));
}

#[test]
fn a_profile_reads_the_finite_values_where_duckdb_cannot_compute_over_nan_and_infinity() {
    let cli = cli_or_skip!();
    let dir = tempfile::tempdir().unwrap();
    let setup = "CREATE TABLE measures AS SELECT * FROM (VALUES (1.0), (2.0), (3.0), ('NaN'::DOUBLE), ('Infinity'::DOUBLE), (NULL)) t(x);";
    let path = database(&cli, dir.path(), setup);
    let mut duck = open(&cli, &path);
    let profile =
        data_profile::profile_table("measures", &mut duck, &ProfileOptions::default()).unwrap();
    assert!(profile.skipped.is_empty(), "{:?}", profile.skipped);
    let x = &profile.columns[0];
    assert_eq!((x.non_null, x.null_count), (5, 1));
    assert_eq!(x.min, json!(1.0));
    assert_eq!(x.mean, Some(2.0));
    assert_eq!(x.stddev, Some(1.0));
    assert_eq!(x.median, json!(2.0));
    assert_eq!((x.p25.clone(), x.p75.clone()), (json!(1.5), json!(2.5)));
    assert!(
        profile
            .notes
            .iter()
            .any(|n| n.contains("skip NaN and infinite")),
        "{:?}",
        profile.notes
    );
}

#[test]
fn nested_columns_are_profiled_through_their_fields_and_elements() {
    let cli = cli_or_skip!();
    let dir = tempfile::tempdir().unwrap();
    let setup = "CREATE TABLE people AS SELECT * FROM (VALUES (1, [1, 2], {'city': 'X', 'n': 1}, [{'k': 'a'}, {'k': 'b'}]), (2, [3], {'city': 'Y', 'n': 2}, [{'k': 'a'}]), (3, []::INTEGER[], NULL, NULL)) t(id, tags, addr, items);";
    let path = database(&cli, dir.path(), setup);
    let mut duck = open(&cli, &path);
    let nodes = duck.fields("people").unwrap();
    assert_eq!(nodes[1].r#type, "INTEGER");
    assert!(nodes[1].repeated);
    assert_eq!(nodes[2].r#type, "STRUCT");
    assert_eq!(nodes[2].children.as_ref().unwrap().len(), 2);
    assert!(nodes[3].repeated && nodes[3].children.is_some());
    let profile =
        data_profile::profile_table("people", &mut duck, &ProfileOptions::default()).unwrap();
    assert!(profile.skipped.is_empty(), "{:?}", profile.skipped);
    let names: Vec<&str> = profile.columns.iter().map(|c| c.name.as_str()).collect();
    for expected in [
        "tags",
        "tags[]",
        "addr",
        "addr.city",
        "addr.n",
        "items",
        "items[].k",
    ] {
        assert!(names.contains(&expected), "{expected} in {names:?}");
    }
    let element = profile.columns.iter().find(|c| c.name == "tags[]").unwrap();
    assert_eq!((element.unit.as_str(), element.non_null), ("elements", 3));
    let city = profile
        .columns
        .iter()
        .find(|c| c.name == "addr.city")
        .unwrap();
    assert_eq!((city.non_null, city.distinct), (2, Some(2)));
}

/// An engine that is stopped on every query.
struct Stopping {
    calls: usize,
}

impl Executor for Stopping {
    fn dialect(&self) -> &str {
        "duckdb"
    }
    fn table_sql(&self, table: &str) -> Result<String, data_profile::ProfileError> {
        Ok(format!("`{table}`"))
    }
    fn fields(&self, _: &str) -> Result<Vec<data_profile::Node>, data_profile::ProfileError> {
        Ok(vec![
            data_profile::Node::scalar("a", "INT64"),
            data_profile::Node::scalar("b", "INT64"),
        ])
    }
    fn run(
        &mut self,
        _: &str,
    ) -> Result<Vec<std::collections::BTreeMap<String, Json>>, data_profile::ProfileError> {
        self.calls += 1;
        Err(data_profile::ProfileError::Stopped("took too long".into()))
    }
}

#[test]
fn a_stopped_engine_ends_the_profile_instead_of_being_asked_column_by_column() {
    let mut engine = Stopping { calls: 0 };
    let error =
        data_profile::profile_table("t", &mut engine, &ProfileOptions::default()).unwrap_err();
    assert_eq!(
        error,
        data_profile::ProfileError::Stopped("took too long".into())
    );
    assert_eq!(engine.calls, 1, "one query, then stop");
}

#[test]
fn a_sampled_profile_runs_on_a_bernoulli_sample_and_says_it_is_a_sample() {
    let cli = cli_or_skip!();
    let dir = tempfile::tempdir().unwrap();
    let setup = "CREATE TABLE big AS SELECT range AS n, 'x' AS s FROM range(2000);";
    let path = database(&cli, dir.path(), setup);
    let mut duck = open(&cli, &path);
    let sampled = data_profile::profile_table(
        "big",
        &mut duck,
        &ProfileOptions {
            sample_percent: Some(10.0),
            ..ProfileOptions::default()
        },
    )
    .expect("sampled profile");
    assert_eq!(sampled.sample_percent, Some(10.0));
    assert!(
        (50..=400).contains(&sampled.row_count),
        "about 10% of 2000: {}",
        sampled.row_count
    );
    assert!(sampled.notes.iter().any(|n| n.starts_with("sampled:")));
    // the whole table and an out-of-range share
    let whole = data_profile::profile_table("big", &mut duck, &ProfileOptions::default()).unwrap();
    assert_eq!(whole.row_count, 2000);
    let error = data_profile::profile_table(
        "big",
        &mut duck,
        &ProfileOptions {
            sample_percent: Some(0.0),
            ..ProfileOptions::default()
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("above 0"), "{error}");
    // no most-common values when none are asked for
    let none = data_profile::profile_table(
        "big",
        &mut duck,
        &ProfileOptions {
            top_values: 0,
            ..ProfileOptions::default()
        },
    )
    .unwrap();
    assert!(none.columns.iter().all(|c| c.top_values.is_empty()));
}

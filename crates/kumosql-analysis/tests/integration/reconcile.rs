use std::collections::BTreeMap;

use kumosql_analysis::data_profile::{table_from_records, LocalExecutor};
use kumosql_analysis::reconcile::*;
use kumosql_analysis::reconcile_rules::*;
use serde_json::{json, Value as Json};

fn records(columns: &[&str], rows: &[Vec<Json>]) -> Vec<kumosql_analysis::data_profile::Record> {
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

fn add(executor: &mut LocalExecutor, name: &str, columns: &[&str], rows: &[Vec<Json>]) {
    let (nodes, table) = table_from_records(&records(columns, rows));
    executor.add_table(name, nodes, table);
}

fn orders() -> LocalExecutor {
    let mut ex = LocalExecutor::new();
    let n = Json::Null;
    add(
        &mut ex,
        "orders_v1",
        &["order_id", "status", "amount", "note"],
        &[
            vec![json!(1), json!("paid"), json!(10.0), json!("a")],
            vec![json!(2), json!("paid"), json!(20.0), n.clone()],
            vec![json!(3), json!("refunded"), json!(30.0), json!("c")],
            vec![json!(4), json!("paid"), n.clone(), json!("d")],
            vec![json!(5), json!("paid"), json!(50.0), json!("e")],
            vec![json!(6), json!("test"), json!(60.0), json!("f")],
            vec![json!(7), json!("paid"), json!(70.0), json!("g")],
        ],
    );
    add(
        &mut ex,
        "orders_v2",
        &["order_id", "status", "amount_usd", "note"],
        &[
            vec![json!(1), json!("paid"), json!(10.0), json!("a")],
            vec![json!(2), json!("paid"), json!(20.0), n.clone()],
            vec![json!(3), json!("refunded"), json!(0.0), json!("c")],
            vec![json!(4), json!("paid"), n.clone(), json!("d")],
            vec![json!(5), json!("PAID"), json!(50.0), json!("e")],
            vec![json!(8), json!("paid"), json!(80.0), json!("h")],
        ],
    );
    ex
}

fn rule(name: &str, predicate: &str, count: Option<u64>) -> KnownDiffRule {
    parse_rule(&json!({"name": name, "predicate": predicate, "verified_at": "2026-11-01", "verified_count": count}), None).unwrap()
}

fn walk() -> Crosswalk {
    crosswalk_from_data(
        &json!([{"left": "amount", "right": "amount_usd"}]),
        "map",
        None,
        None,
    )
    .unwrap()
}

fn run(ex: &mut LocalExecutor, rules: Vec<KnownDiffRule>) -> ReconcileResult {
    let options = ReconcileOptions {
        crosswalk: Some(walk()),
        rules,
        ..ReconcileOptions::default()
    };
    reconcile("orders_v1", "orders_v2", &["order_id"], ex, &options).unwrap()
}

#[test]
fn every_row_is_matched_explained_or_unexplained() {
    let mut ex = orders();
    let result = run(
        &mut ex,
        vec![
            rule(
                "refunds_zeroed",
                "l.status = 'refunded' AND r.amount = 0",
                Some(1),
            ),
            rule("test_orders", "status = 'test'", Some(1)),
        ],
    );
    assert_eq!((result.left_rows, result.right_rows), (7, 6));
    assert_eq!(
        (
            result.keys_only_left,
            result.keys_only_right,
            result.keys_both
        ),
        (2, 1, 5)
    );
    assert_eq!((result.matched_rows, result.mismatched_rows), (3, 5));
    assert_eq!((result.explained_rows, result.unexplained_rows), (2, 3));
    assert_eq!(
        result.unexplained_by_kind,
        BTreeMap::from([
            ("only_left".to_string(), 1),
            ("only_right".to_string(), 1),
            ("value_mismatch".to_string(), 1)
        ])
    );
    assert_eq!(
        result.column_mismatches,
        vec![("amount".to_string(), 1), ("status".to_string(), 1)]
    );
    assert_eq!(
        result.unexplained_column_mismatches,
        vec![("status".to_string(), 1)]
    );
    assert_eq!(result.rules[0]["matched_rows"], 1);
    assert_eq!(result.rules[1]["matched_rows"], 1);
    assert_eq!(result.compared_columns, vec!["status", "amount", "note"]);
    assert_eq!(
        result.column_map,
        BTreeMap::from([("amount".to_string(), "amount_usd".to_string())])
    );
    assert!(result.left_only_columns.is_empty() && result.right_only_columns.is_empty());
    assert!(!result.ok());
    let data = result.to_json();
    assert_eq!(data["column_mismatches"], json!({"amount": 1, "status": 1}));
}

#[test]
fn without_rules_every_difference_is_unexplained_and_first_rule_wins() {
    let mut ex = orders();
    let result = run(&mut ex, vec![]);
    assert_eq!(
        (
            result.mismatched_rows,
            result.explained_rows,
            result.unexplained_rows
        ),
        (5, 0, 5)
    );
    let broad = rule("any_left_only", "r.order_id IS NULL", None);
    let tests = rule("test_orders", "status = 'test'", None);
    let first = run(&mut ex, vec![tests.clone(), broad.clone()]);
    assert_eq!(
        first
            .rules
            .iter()
            .map(|r| r["matched_rows"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        vec![1, 1]
    );
    let second = run(&mut ex, vec![broad, tests]);
    assert_eq!(
        second
            .rules
            .iter()
            .map(|r| r["matched_rows"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        vec![2, 0]
    );
}

#[test]
fn null_safe_values_null_keys_and_duplicates() {
    let mut ex = LocalExecutor::new();
    add(
        &mut ex,
        "a",
        &["id", "v"],
        &[
            vec![json!(1), Json::Null],
            vec![json!(2), json!(5)],
            vec![Json::Null, json!(1)],
            vec![json!(2), json!(5)],
        ],
    );
    add(
        &mut ex,
        "b",
        &["id", "v"],
        &[
            vec![json!(1), json!(5)],
            vec![json!(2), json!(5)],
            vec![Json::Null, json!(1)],
        ],
    );
    let result = reconcile("a", "b", &["id"], &mut ex, &ReconcileOptions::default()).unwrap();
    assert_eq!(result.column_mismatches, vec![("v".to_string(), 1)]);
    assert_eq!(
        result.null_keys,
        BTreeMap::from([("left".to_string(), 1), ("right".to_string(), 1)])
    );
    assert_eq!((result.keys_only_left, result.keys_only_right), (1, 1));
    assert_eq!(result.duplicate_keys["left"], 1);
    assert!(result.notes.iter().any(|n| n.contains("NULL in the key")));
    assert!(result
        .notes
        .iter()
        .any(|n| n.contains("not unique on the left") && n.contains("joined pairs")));
}

#[test]
fn composite_renamed_keys_ignore_and_samples() {
    let mut ex = LocalExecutor::new();
    add(
        &mut ex,
        "a",
        &["k1", "k2", "v"],
        &[
            vec![json!(1), json!("x"), json!(1)],
            vec![json!(1), json!("y"), json!(2)],
            vec![json!(2), json!("x"), json!(3)],
        ],
    );
    add(
        &mut ex,
        "b",
        &["id", "k2", "v"],
        &[
            vec![json!(1), json!("x"), json!(1)],
            vec![json!(1), json!("y"), json!(9)],
            vec![json!(3), json!("x"), json!(3)],
        ],
    );
    let result = reconcile(
        "a",
        "b",
        &["k1=id", "k2"],
        &mut ex,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert_eq!(result.keys, vec!["k1", "k2"]);
    assert_eq!(
        (
            result.matched_rows,
            result.keys_only_left,
            result.keys_only_right
        ),
        (1, 1, 1)
    );
    assert!(result.samples.is_none(), "samples are off by default");
    let plan = plan_reconcile(
        "a",
        "b",
        &["k1=id", "k2"],
        &mut ex,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(
        !plan.sql.contains("kumo_k0"),
        "no key value is selected without samples"
    );
    let with = ReconcileOptions {
        include_samples: true,
        sample_limit: 2,
        ..ReconcileOptions::default()
    };
    let result = reconcile("a", "b", &["k1=id", "k2"], &mut ex, &with).unwrap();
    let samples = result.samples.unwrap();
    assert_eq!(samples["value_mismatch"], json!([{"k1": 1, "k2": "y"}]));
    assert_eq!(samples["only_left"], json!([{"k1": 2, "k2": "x"}]));
    let ignore = ReconcileOptions {
        ignore: vec!["V".into()],
        ..ReconcileOptions::default()
    };
    let result = reconcile("a", "b", &["k1=id", "k2"], &mut ex, &ignore).unwrap();
    assert_eq!(result.ignored_columns, vec!["v"]);
    assert!(result.compared_columns.is_empty());
    let bad = ReconcileOptions {
        ignore: vec!["k2".into()],
        ..ReconcileOptions::default()
    };
    assert!(reconcile("a", "b", &["k1=id", "k2"], &mut ex, &bad).is_err());
}

#[test]
fn crosswalk_missing_links_and_unmapped_renames() {
    let mut ex = orders();
    let result = reconcile(
        "orders_v1",
        "orders_v2",
        &["order_id"],
        &mut ex,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert_eq!(result.left_only_columns, vec!["amount"]);
    assert_eq!(result.right_only_columns, vec!["amount_usd"]);
    let skipping = crosswalk_from_data(
        &json!({"links": [{"left": "amount", "right": "amount_usd", "status": "missing", "explanation": "currency_change"}]}),
        "walk.json",
        None,
        None,
    )
    .unwrap();
    let options = ReconcileOptions {
        crosswalk: Some(skipping),
        ..ReconcileOptions::default()
    };
    let result = reconcile("orders_v1", "orders_v2", &["order_id"], &mut ex, &options).unwrap();
    assert_eq!(result.skipped_columns.len(), 2);
    assert_eq!(
        result.column_explanations.get("amount").map(String::as_str),
        Some("currency_change")
    );
    let twice = crosswalk_from_data(
        &json!([{"left": "amount", "right": "amount_usd"}, {"left": "amount", "right": "note"}]),
        "x",
        None,
        None,
    )
    .unwrap();
    let options = ReconcileOptions {
        crosswalk: Some(twice),
        ..ReconcileOptions::default()
    };
    assert!(plan_reconcile("orders_v1", "orders_v2", &["order_id"], &mut ex, &options).is_err());
}

#[test]
fn commented_queries_use_readonly_validation_before_table_or_file_lookup() {
    let mut ex = LocalExecutor::new();
    let options = ReconcileOptions::default();
    let left = "-- sample\nSELECT 1 AS id";
    let right = "/* label */ WITH t AS (SELECT 1 AS id) SELECT * FROM t";
    let plan = plan_reconcile(left, right, &["id"], &mut ex, &options).unwrap();
    assert_eq!(plan.left.kind, "query");
    assert_eq!(plan.right.kind, "query");
    assert!(plan.left.source.contains(left));
    assert!(plan.right.source.contains(right));
    for sql in [
        "-- sample\nDELETE FROM demo.ds.sql",
        "/* sample */ SELECT 1 AS id; SELECT 2",
        "SELECT 'unterminated.sql",
    ] {
        let err = plan_reconcile(sql, right, &["id"], &mut ex, &options).unwrap_err();
        assert!(
            err.to_string().contains("--left: the query must be"),
            "{err}"
        );
    }
    let too_long = format!("-- {}\nSELECT 1 AS id", "x".repeat(20_000));
    for input in [
        InputSpec::Query(&too_long),
        InputSpec::from_legacy(&too_long),
    ] {
        assert!(input.resolve(&ex, "--left").is_err());
    }
}

#[test]
fn explicit_inputs_only_read_a_file_when_requested() {
    let mut ex = LocalExecutor::new();
    add(&mut ex, "demo.ds.sql", &["id"], &[vec![json!(1)]]);
    let options = ReconcileOptions::default();
    let table = InputSpec::Table("demo.ds.sql");
    let query = InputSpec::Query("/* inline */ SELECT 1 AS id");
    let plan = plan_reconcile_inputs(table, query, &["id"], &mut ex, &options).unwrap();
    assert_eq!(plan.left.table.as_deref(), Some("demo.ds.sql"));
    assert_eq!(plan.left.source, "`demo.ds.sql`");
    assert_eq!(plan.right.kind, "query");
    let result = reconcile_inputs(query, table, &["id"], &mut ex, &options).unwrap();
    assert_eq!(result.matched_rows, 1);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("query.SQL");
    std::fs::write(&path, "\u{feff}-- sample\nSELECT 1 AS id;").unwrap();
    let file = InputSpec::File(&path);
    let plan = plan_reconcile_inputs(file, table, &["id"], &mut ex, &options).unwrap();
    assert_eq!(plan.left.kind, "file");
    let name = path.to_str().unwrap();
    assert_eq!(InputSpec::from_legacy(name), file);
    let err = InputSpec::Query(name).resolve(&ex, "--left").unwrap_err();
    assert!(err.to_string().contains("read-only SELECT"), "{err}");
    assert!(InputSpec::Table(name).resolve(&ex, "--left").is_err());
    std::fs::write(&path, "/* comment */ DELETE FROM t").unwrap();
    assert!(file.resolve(&ex, "--left").is_err());
}

#[test]
fn inputs_are_tables_queries_or_files_and_nothing_else() {
    let mut ex = orders();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("left.sql");
    std::fs::write(&file, "SELECT order_id, status FROM orders_v1;").unwrap();
    let options = ReconcileOptions::default();
    let result = reconcile(
        file.to_str().unwrap(),
        "SELECT order_id, status FROM orders_v2",
        &["order_id"],
        &mut ex,
        &options,
    )
    .unwrap();
    assert_eq!(result.compared_columns, vec!["status"]);
    for bad in ["DELETE FROM orders_v1 WHERE TRUE", "SELECT 1; SELECT 2", ""] {
        assert!(
            plan_reconcile(bad, "orders_v2", &["order_id"], &mut ex, &options).is_err(),
            "{bad}"
        );
    }
    assert!(plan_reconcile("orders_v1", "orders_v2", &["nope"], &mut ex, &options).is_err());
    let marker = "SELECT order_id, 1 AS kumo_in FROM orders_v1";
    assert!(plan_reconcile(
        marker,
        "SELECT order_id, 1 AS kumo_in FROM orders_v2",
        &["order_id"],
        &mut ex,
        &options
    )
    .is_err());
}

#[test]
fn every_generated_query_is_one_read_only_statement_within_the_limit() {
    let mut ex = orders();
    let options = ReconcileOptions {
        crosswalk: Some(walk()),
        include_samples: true,
        rules: vec![rule("t", "status = 'test'", None)],
        ..ReconcileOptions::default()
    };
    let sql =
        build_reconcile_sql("orders_v1", "orders_v2", &["order_id"], &mut ex, &options).unwrap();
    kumosql_sql::validate_readonly_query(&sql).unwrap();

    // Wide tables (60 and 100 columns) pass the generated-query bound even when they exceed the
    // 20,000-character bound kept for untrusted user SQL.
    for width in [60usize, 100] {
        let names: Vec<String> = (0..width)
            .map(|i| {
                if i == 0 {
                    "id".to_string()
                } else {
                    format!("col_{i:03}_metric_value")
                }
            })
            .collect();
        let row: Vec<Json> = (0..width).map(|i| json!(i as f64 + 0.5)).collect();
        let columns: Vec<&str> = names.iter().map(String::as_str).collect();
        let (la, lb) = (format!("wide_{width}_a"), format!("wide_{width}_b"));
        add(&mut ex, &la, &columns, std::slice::from_ref(&row));
        add(&mut ex, &lb, &columns, std::slice::from_ref(&row));
        let plan = plan_reconcile(
            &la,
            &lb,
            &["id"],
            &mut ex,
            &ReconcileOptions {
                include_samples: true,
                ..ReconcileOptions::default()
            },
        )
        .unwrap();
        kumosql_sql::validate_generated_readonly_query(&plan.sql).unwrap();
        if width == 100 {
            assert!(
                plan.sql.chars().count() > kumosql_sql::validation::MAX_READONLY_QUERY_CHARS,
                "expected 100-column reconcile query to exceed user SQL bound, got {} chars",
                plan.sql.chars().count()
            );
        }
        let ties = kumosql_prover::check_tie_determinism(&plan.sql, &Default::default());
        assert!(
            ties.deterministic(),
            "wide {width}-column reconcile SQL had tie findings: {ties:?}"
        );
    }

    // A generated query exceeding MAX_GENERATED_READONLY_QUERY_CHARS is still refused with a
    // plain limit message.
    let huge_cols: Vec<String> = (0..1_200)
        .map(|i| format!("a_very_long_descriptive_column_name_for_wide_table_limit_test_{i:04}"))
        .collect();
    let huge_row: Vec<Json> = (0..1_200).map(|i| json!(i as f64 + 0.25)).collect();
    let huge_refs: Vec<&str> = huge_cols.iter().map(String::as_str).collect();
    add(
        &mut ex,
        "huge_a",
        &huge_refs,
        std::slice::from_ref(&huge_row),
    );
    add(
        &mut ex,
        "huge_b",
        &huge_refs,
        std::slice::from_ref(&huge_row),
    );
    let err = plan_reconcile(
        "huge_a",
        "huge_b",
        &["a_very_long_descriptive_column_name_for_wide_table_limit_test_0000"],
        &mut ex,
        &ReconcileOptions {
            include_samples: true,
            ..ReconcileOptions::default()
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("500,000"), "{err}");
}

#[test]
fn reconcile_sample_sql_has_no_tie_findings() {
    let mut ex = orders();
    let options = ReconcileOptions {
        include_samples: true,
        sample_limit: 5,
        ..ReconcileOptions::default()
    };
    let sql =
        build_reconcile_sql("orders_v1", "orders_v2", &["order_id"], &mut ex, &options).unwrap();
    kumosql_sql::validate_generated_readonly_query(&sql).unwrap();
    let ties = kumosql_prover::check_tie_determinism(&sql, &Default::default());
    assert!(
        ties.deterministic(),
        "reconcile sample SQL had tie findings: {ties:?}"
    );
}

#[test]
fn float_tolerance_nan_and_per_column_tolerances() {
    let mut ex = LocalExecutor::new();
    add(
        &mut ex,
        "a",
        &["id", "x", "n"],
        &[
            vec![json!(1), json!(1.0), json!(10)],
            vec![json!(2), json!(2.0), json!(20)],
            vec![json!(3), json!(3.0), json!(30)],
        ],
    );
    add(
        &mut ex,
        "b",
        &["id", "x", "n"],
        &[
            vec![json!(1), json!(1.0000000000001), json!(10)],
            vec![json!(2), json!(2.5), json!(21)],
            vec![json!(3), json!(3.0), json!(30)],
        ],
    );
    let result = reconcile("a", "b", &["id"], &mut ex, &ReconcileOptions::default()).unwrap();
    assert_eq!(
        result.column_mismatches,
        vec![("n".to_string(), 1), ("x".to_string(), 1)]
    );
    assert_eq!(result.comparisons["x"]["method"], "tolerance");
    assert_eq!(result.comparisons["n"]["method"], "exact");
    let loose = ReconcileOptions {
        tolerance: Some("x=1, n=2".into()),
        ..ReconcileOptions::default()
    };
    let result = reconcile("a", "b", &["id"], &mut ex, &loose).unwrap();
    assert!(result.ok(), "{:?}", result.column_mismatches);
    for bad in ["id=1", "nope=1", "x=-1", "x"] {
        let o = ReconcileOptions {
            tolerance: Some(bad.into()),
            ..ReconcileOptions::default()
        };
        assert!(
            plan_reconcile("a", "b", &["id"], &mut ex, &o).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn nested_values_compare_whole_and_are_not_keys() {
    let mut ex = LocalExecutor::new();
    add(
        &mut ex,
        "a",
        &["id", "s", "tags"],
        &[
            vec![json!(1), json!({"p": 1, "q": "x"}), json!(["a"])],
            vec![json!(2), json!({"p": 2, "q": "y"}), json!([])],
        ],
    );
    add(
        &mut ex,
        "b",
        &["id", "s", "tags"],
        &[
            vec![json!(1), json!({"p": 1, "q": "x"}), json!(["a"])],
            vec![json!(2), json!({"p": 3, "q": "y"}), json!([])],
        ],
    );
    let result = reconcile("a", "b", &["id"], &mut ex, &ReconcileOptions::default()).unwrap();
    assert_eq!(result.comparisons["s"]["method"], "whole_value");
    assert_eq!(result.column_mismatches, vec![("s".to_string(), 1)]);
    assert!(plan_reconcile("a", "b", &["s"], &mut ex, &ReconcileOptions::default()).is_err());
}

#[test]
fn rules_check_flags_stale_and_grown_rules() {
    let mut ex = orders();
    let options = ReconcileOptions {
        crosswalk: Some(walk()),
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
    let checked = check_rules(
        "orders_v1",
        "orders_v2",
        &["order_id"],
        &mut ex,
        &options,
        DEFAULT_GROWTH_FACTOR,
        DEFAULT_MIN_GROWTH,
    )
    .unwrap();
    let by_name: BTreeMap<String, &Json> = checked
        .rules
        .iter()
        .map(|r| (r["name"].as_str().unwrap().to_string(), r))
        .collect();
    assert_eq!(by_name["refunds_zeroed"]["status"], "ok");
    assert_eq!(by_name["gone"]["flags"], json!(["no_longer_explains"]));
    assert_eq!(by_name["left_only"]["flags"], json!(["grew_significantly"]));
    assert!(!checked.ok());
    assert_eq!(checked.to_json()["summary"]["flagged"], 2);
    assert!(check_rules(
        "orders_v1",
        "orders_v2",
        &["order_id"],
        &mut ex,
        &ReconcileOptions::default(),
        2.0,
        10
    )
    .is_err());
}

#[test]
fn rules_files_and_predicate_checks() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = dir.path().join("rules.yml");
    std::fs::write(
        &yaml,
        "rules:\n  - name: refunds\n    predicate: \"l.status = 'refunded' AND r.order_id IS NULL\"\n    verified_at: 2026-11-02\n    verified_count: 41\n",
    )
    .unwrap();
    let rules = load_rules(&yaml).unwrap();
    assert_eq!(rules[0].verified_count, Some(41));
    let json_path = dir.path().join("rules.json");
    save_rules(&rules, &json_path).unwrap();
    assert_eq!(load_rules(&json_path).unwrap(), rules);
    for bad in [
        "1; DROP TABLE x",
        "x IN (SELECT 1)",
        "SUM(x) > 1",
        "t.x = 1",
        "@p = 1",
        "1",
        "a.b.c = 1",
    ] {
        assert!(check_predicate(bad, "r").is_err(), "{bad}");
    }
    assert!(parse_rules(&json!({"rules": [], "extra": 1})).is_err());
    assert!(parse_rules(&json!([{"name": "a", "predicate": "x = 1", "verified_at": "2026-01-01"}, {"name": "A", "predicate": "x = 2", "verified_at": "2026-01-01"}])).is_err());
    assert!(parse_rule(
        &json!({"name": "a", "predicate": "x = 1", "verified_at": "yesterday"}),
        None
    )
    .is_err());
    let r = rule_from_except_when(
        "orders.amount > 100",
        &["proj.ds.orders".to_string()],
        true,
        None,
        Some("2026-01-02"),
    )
    .unwrap();
    assert_eq!(r.predicate, "amount > 100");
    assert!(r.name.starts_with("except_when_"));
    assert_eq!(r.columns, vec!["amount"]);
}

// ------------------------------------------------------------------ BigQuery byte caps (KumoSQL #971)

mod bigquery_caps {
    use kumosql_analysis::data_profile::BigQueryExecutor;
    use kumosql_analysis::key_check::{key_check, KeyCheckOptions};
    use kumosql_analysis::reconcile::*;
    use kumosql_bq::transport::HttpMethod;
    use kumosql_bq::{MockTransport, TokenProvider};
    use serde_json::json;
    use std::collections::BTreeMap;

    fn columns() -> serde_json::Value {
        json!({"statistics": {"totalBytesProcessed": "1000", "query": {"statementType": "SELECT",
               "schema": {"fields": [{"name": "order_id", "type": "INTEGER", "mode": "NULLABLE"},
                                     {"name": "amount", "type": "FLOAT", "mode": "NULLABLE"}]}}}})
    }

    fn rules() -> ReconcileOptions {
        let rule = kumosql_analysis::reconcile_rules::parse_rule(
            &json!({"name": "zeroed", "predicate": "r.amount = 0", "verified_at": "2026-11-01", "verified_count": 1}),
            None,
        )
        .unwrap();
        ReconcileOptions {
            rules: vec![rule],
            ..ReconcileOptions::default()
        }
    }

    #[test]
    fn bytes_billed_limit_exceeded_is_a_byte_cap_across_reconcile_rules_and_key_check() {
        let token: String = "test-token".into();
        let token: &dyn TokenProvider = &token;
        let mock = MockTransport::new();
        mock.on(HttpMethod::Post, "/jobs", 200, columns());
        mock.on(
            HttpMethod::Post,
            "/queries",
            400,
            json!({"error": {"message": "Query exceeded limit for bytes billed: 50000000.",
                             "errors": [{"reason": "bytesBilledLimitExceeded"}]}}),
        );
        let mut executor =
            BigQueryExecutor::new("bill-proj", &mock, token, 50_000_000, BTreeMap::new());
        let (left, right, keys) = ("proj.ds.orders_v1", "proj.ds.orders_v2", ["order_id"]);

        let error = reconcile(
            left,
            right,
            &keys,
            &mut executor,
            &ReconcileOptions::default(),
        )
        .unwrap_err();
        assert!(
            matches!(&error, ReconcileError::ByteCapExceeded(m) if m.contains("bytes billed")),
            "{error:?}"
        );
        let error = check_rules(left, right, &keys, &mut executor, &rules(), 2.0, 10).unwrap_err();
        assert!(
            matches!(error, ReconcileError::ByteCapExceeded(_)),
            "{error:?}"
        );
        let error = key_check(
            left,
            &["order_id".to_string()],
            &mut executor,
            &KeyCheckOptions::default(),
        )
        .unwrap_err();
        assert!(
            matches!(error, ReconcileError::ByteCapExceeded(_)),
            "{error:?}"
        );
        assert_eq!(
            mock.requests_to("/queries").len(),
            3,
            "one query each, none retried"
        );
    }

    #[test]
    fn a_byte_cap_of_zero_is_refused_before_anything_is_sent() {
        let token: String = "test-token".into();
        let token: &dyn TokenProvider = &token;
        let mock = MockTransport::new();
        let mut executor = BigQueryExecutor::new("bill-proj", &mock, token, 0, BTreeMap::new());
        let error = reconcile(
            "proj.ds.orders_v1",
            "proj.ds.orders_v2",
            &["order_id"],
            &mut executor,
            &ReconcileOptions::default(),
        )
        .unwrap_err();
        assert!(
            matches!(&error, ReconcileError::Invalid(m) if m.contains("above 0")),
            "{error:?}"
        );
        let error = key_check(
            "proj.ds.orders_v1",
            &["order_id".to_string()],
            &mut executor,
            &KeyCheckOptions::default(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("above 0"), "{error:?}");
        assert_eq!(mock.request_count(), 0);
    }
}

//! key-check: duplicate groups, NULL keys and a proposed join's fan-out, in one read-only query.
//!
//! Every number is checked against a count done by hand (the same fixture as KumoSQL's
//! `test_key_check.py`), on the pure-Rust evaluator over in-memory tables and CSV/TSV/JSON files.
//! BigQuery is a mocked transport: its dry runs give the column lists, and the SQL KumoSQL would
//! send is checked to be one read-only query.

use std::collections::BTreeMap;

use kumosql_analysis::data_profile::{table_from_records, BigQueryExecutor, LocalExecutor, Record};
use kumosql_analysis::join_sql;
use kumosql_analysis::key_check::*;
use kumosql_analysis::reconcile::{InputSpec, ReconcileError};
use kumosql_bq::transport::HttpMethod;
use kumosql_bq::{MockTransport, TokenProvider};
use serde_json::{json, Value as Json};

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

fn add(ex: &mut LocalExecutor, name: &str, columns: &[&str], rows: &[Vec<Json>]) {
    let (nodes, table) = table_from_records(&records(columns, rows));
    ex.add_table(name, nodes, table);
}

/// Order 2 has two lines, order 6 three; one NULL customer, two NULL regions.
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

fn db() -> LocalExecutor {
    let mut ex = LocalExecutor::new();
    add(
        &mut ex,
        "orders",
        &["order_id", "line", "customer_id", "region"],
        &orders_rows(),
    );
    add(
        &mut ex,
        "customers",
        &["id", "region", "name"],
        &customers_rows(),
    );
    ex
}

fn keys(text: &str) -> Vec<String> {
    vec![text.to_string()]
}

fn check(ex: &mut LocalExecutor, table: &str, key: &str, options: &KeyCheckOptions) -> Json {
    key_check(table, &keys(key), ex, options).unwrap().to_json()
}

fn plain() -> KeyCheckOptions {
    KeyCheckOptions::default()
}

fn joined(join: &str, on: &str) -> KeyCheckOptions {
    KeyCheckOptions {
        join: Some(join.into()),
        on: vec![on.into()],
        ..KeyCheckOptions::default()
    }
}

// --------------------------------------------------------- duplicates and NULLs

#[test]
fn a_unique_key_that_is_never_null_is_ok() {
    let mut ex = db();
    let data = check(&mut ex, "orders", "order_id, line", &plain());
    assert_eq!(
        (
            &data["rows"],
            &data["distinct_keys"],
            &data["unique"],
            &data["ok"]
        ),
        (&json!(9), &json!(9), &json!(true), &json!(true)),
        "{data}"
    );
    assert_eq!(data["problems"], json!([]));
    assert_eq!(
        data["duplicates"],
        json!({"groups": 0, "rows": 0, "extra_rows": 0, "max_rows_per_key": 1, "largest_groups": []})
    );
    assert_eq!(
        data["nulls"],
        json!({"rows": 0, "by_column": {"order_id": 0, "line": 0}})
    );
    assert_eq!(data["join"], Json::Null);
    assert_eq!(data["samples_included"], false);
    assert_eq!(data["key"], json!(["order_id", "line"]));
}

#[test]
fn duplicate_groups_are_sized_without_key_values_unless_samples_are_asked_for() {
    let mut ex = db();
    let data = check(&mut ex, "orders", "order_id", &plain());
    assert_eq!(
        data["duplicates"],
        json!({"groups": 2, "rows": 5, "extra_rows": 3, "max_rows_per_key": 3,
               "largest_groups": [{"rows": 3}, {"rows": 2}]})
    );
    assert_eq!(
        (
            &data["unique"],
            &data["ok"],
            &data["problems"],
            &data["distinct_keys"]
        ),
        (
            &json!(false),
            &json!(false),
            &json!(["duplicate_keys"]),
            &json!(6)
        )
    );
    let sql = build_key_check_sql("orders", &keys("order_id"), &mut ex, &plain()).unwrap();
    assert!(
        !sql.contains("AS `order_id`") && !sql.contains(" AS tk"),
        "no key value is selected at all: {sql}"
    );
    let sampled = check(
        &mut ex,
        "orders",
        "ORDER_ID",
        &KeyCheckOptions {
            include_samples: true,
            ..plain()
        },
    );
    assert_eq!(
        sampled["duplicates"]["largest_groups"],
        json!([{"rows": 3, "key": {"order_id": 6}}, {"rows": 2, "key": {"order_id": 2}}])
    );
    assert_eq!(sampled["samples_included"], true);
    assert_eq!(sampled["key"], json!(["order_id"]));
    let top = check(
        &mut ex,
        "orders",
        "order_id",
        &KeyCheckOptions { top: 1, ..plain() },
    );
    assert_eq!(top["duplicates"]["largest_groups"], json!([{"rows": 3}]));
}

#[test]
fn ties_are_listed_in_key_order_so_sizes_and_keys_line_up() {
    let mut ex = db();
    let data = check(
        &mut ex,
        "orders",
        "region",
        &KeyCheckOptions {
            include_samples: true,
            ..plain()
        },
    );
    // n three times, s and e twice each; the two NULL regions are not a group
    assert_eq!(
        data["duplicates"]["largest_groups"],
        json!([{"rows": 3, "key": {"region": "n"}}, {"rows": 2, "key": {"region": "e"}},
               {"rows": 2, "key": {"region": "s"}}])
    );
    assert_eq!(
        (
            &data["duplicates"]["groups"],
            &data["duplicates"]["rows"],
            &data["nulls"]["rows"]
        ),
        (&json!(3), &json!(7), &json!(2))
    );
}

#[test]
fn null_keys_are_counted_per_column_and_never_as_duplicates() {
    let mut ex = db();
    let single = check(&mut ex, "orders", "customer_id", &plain());
    assert_eq!(
        single["nulls"],
        json!({"rows": 1, "by_column": {"customer_id": 1}})
    );
    assert_eq!(single["problems"], json!(["duplicate_keys", "null_keys"]));
    assert!(single["notes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n.as_str().unwrap().contains("NULL in a key column")));
    let pair = check(&mut ex, "orders", "customer_id,region", &plain());
    assert_eq!(
        pair["nulls"],
        json!({"rows": 3, "by_column": {"customer_id": 1, "region": 2}})
    );
    assert_eq!(
        (&pair["duplicates"]["groups"], &pair["duplicates"]["rows"]),
        (&json!(2), &json!(4))
    );
    assert_eq!(pair["distinct_keys"], 4);
    add(
        &mut ex,
        "only_nulls",
        &["k"],
        &[vec![Json::Null], vec![Json::Null], vec![Json::Null]],
    );
    let data = check(&mut ex, "only_nulls", "k", &plain());
    assert_eq!(
        (
            &data["duplicates"]["groups"],
            &data["nulls"]["rows"],
            &data["distinct_keys"],
            &data["problems"]
        ),
        (&json!(0), &json!(3), &json!(0), &json!(["null_keys"]))
    );
}

// ----------------------------------------------------------------- the join

#[test]
fn fan_out_of_a_proposed_join_matches_a_count_by_hand() {
    let mut ex = db();
    let data = check(
        &mut ex,
        "orders",
        "customer_id",
        &joined("customers", "customer_id=id"),
    );
    // inner join: customer 10 twice, 11 x2 rows, 12 once = 5; left join adds the 5 unmatched rows
    assert_eq!(
        data["join"],
        json!({
            "other": "customers", "on": {"customer_id": "id"}, "cardinality": "N:M",
            "other_rows": 6, "other_null_key_rows": 1, "other_distinct_keys": 4, "other_duplicate_groups": 1,
            "other_max_rows_per_key": 2, "matched_keys": 3,
            "unmatched": {"rows": 5, "keys": 2, "other_rows": 2, "other_keys": 1},
            "fan_out": {"max_rows_per_key": 2, "keys_with_several_rows": 1, "rows_multiplied": 1,
                        "inner_join_rows": 5, "left_join_rows": 10, "added_rows": 1},
        }),
        "{}",
        data["join"]
    );
    assert_eq!(
        data["problems"],
        json!(["duplicate_keys", "null_keys", "join_fans_out"])
    );
    let notes: Vec<&str> = data["notes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n.as_str().unwrap())
        .collect();
    assert!(notes
        .iter()
        .any(|n| n.contains("a join repeats 1 row(s) of the table and adds 1")));
    assert!(notes.iter().any(|n| n.contains("--join table have a NULL")));
}

#[test]
fn key_check_is_join_profile_plus_duplicate_groups() {
    let mut ex = db();
    let ours = check(
        &mut ex,
        "orders",
        "customer_id",
        &joined("customers", "customer_id=id"),
    )["join"]
        .clone();
    let theirs = join_sql::profile_join(
        "orders",
        "customers",
        &[("customer_id".into(), "id".into())],
        &mut ex,
        None,
        join_sql::DEFAULT_TOP,
    )
    .unwrap()
    .to_json();
    assert_eq!(ours["matched_keys"], theirs["matched_keys"]);
    assert_eq!(ours["fan_out"]["inner_join_rows"], theirs["join_rows"]);
    assert_eq!(ours["cardinality"], theirs["cardinality"]);
    assert_eq!(
        ours["other_max_rows_per_key"],
        theirs["sides"]["right"]["max_rows_per_key"]
    );
    let sql = build_key_check_sql(
        "orders",
        &keys("customer_id"),
        &mut ex,
        &joined("customers", "customer_id=id"),
    )
    .unwrap();
    for piece in [join_sql::grouped_cte("l", 1), join_sql::grouped_cte("r", 1)] {
        assert!(sql.contains(&piece), "{sql}");
    }
    assert!(sql.contains("lg a JOIN rg b ON a.k0 = b.k0"));
    assert_eq!(sql.matches("FROM `orders`").count(), 1, "{sql}");
}

#[test]
fn a_join_that_repeats_no_row_is_ok_and_same_named_keys_need_no_on() {
    let mut ex = db();
    // one row per customer: a query works too
    let lookup = "SELECT * FROM customers WHERE name <> 'b2' AND id IS NOT NULL";
    let data = check(
        &mut ex,
        "orders",
        "order_id,line",
        &joined(lookup, "order_id=id, line=id"),
    );
    assert_eq!(data["ok"], true, "{data}");
    assert_eq!(data["join"]["fan_out"]["keys_with_several_rows"], 0);
    let data = check(
        &mut ex,
        "orders",
        "customer_id",
        &joined(lookup, "customer_id=id"),
    );
    assert!(!data["problems"]
        .as_array()
        .unwrap()
        .contains(&json!("join_fans_out")));
    assert_eq!(data["join"]["cardinality"], "N:1");
    assert_eq!(data["join"]["fan_out"]["added_rows"], 0);
    assert_eq!(data["join"]["other_duplicate_groups"], 0);
    let same = check(
        &mut ex,
        "orders",
        "region",
        &KeyCheckOptions {
            join: Some("customers".into()),
            ..plain()
        },
    );
    assert_eq!(same["join"]["on"], json!({"region": "region"}));
    assert_eq!(same["join"]["matched_keys"], 3); // n, s and e
    assert_eq!(same["join"]["fan_out"]["keys_with_several_rows"], 1); // s: two customers
}

#[test]
fn commented_table_and_join_queries_are_checked_before_embedding() {
    let mut ex = LocalExecutor::new();
    let table = "/* sample */ ( -- nested\n SELECT 1 AS id )";
    let join = "-- sample\nWITH t AS (SELECT 1 AS id) SELECT * FROM t";
    let plan = plan_key_check(table, &keys("id"), &mut ex, &joined(join, "")).unwrap();
    assert_eq!(plan.table.kind, "query");
    assert_eq!(plan.other.unwrap().kind, "query");
    for sql in [
        "/* sample */ DELETE FROM demo.ds.sql",
        "-- sample\nSELECT 1 AS id; SELECT 2",
    ] {
        let err = plan_key_check(sql, &keys("id"), &mut ex, &plain()).unwrap_err();
        assert!(
            err.to_string().contains("TABLE: the query must be"),
            "{err}"
        );
        let err = plan_key_check(table, &keys("id"), &mut ex, &joined(sql, "")).unwrap_err();
        assert!(
            err.to_string().contains("--join: the query must be"),
            "{err}"
        );
    }
}

#[test]
fn explicit_table_and_join_inputs_bypass_file_detection() {
    let mut ex = LocalExecutor::new();
    add(&mut ex, "demo.ds.sql", &["id"], &[vec![json!(1)]]);
    let table = InputSpec::Table("demo.ds.sql");
    let query = InputSpec::Query("# sample\nSELECT 1 AS id");
    let options = KeyCheckOptions {
        join: Some(table),
        ..Default::default()
    };
    let plan = plan_key_check_inputs(query, &keys("id"), &mut ex, &options).unwrap();
    assert_eq!(plan.table.kind, "query");
    assert_eq!(plan.other.unwrap().source, "`demo.ds.sql`");
    let result = key_check_inputs(
        table,
        &keys("id"),
        &mut ex,
        &KeyCheckOptions {
            join: Some(query),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(result.join.unwrap()["matched_keys"], 1);
    let err = plan_key_check_inputs(
        table,
        &keys("id"),
        &mut ex,
        &KeyCheckOptions {
            join: Some(InputSpec::Query("missing.sql")),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("--join: the query must be"),
        "{err}"
    );
}

#[test]
fn input_errors_say_what_to_change() {
    let cases: Vec<(&str, KeyCheckOptions, &str)> = vec![
        ("nope", plain(), "the table has no column 'nope'"),
        (
            "customer_id",
            KeyCheckOptions {
                on: vec!["customer_id=id".into()],
                ..plain()
            },
            "give --join too",
        ),
        (
            "customer_id",
            joined("customers", "region=region"),
            "not one of the --key columns",
        ),
        (
            "customer_id",
            joined("customers", "customer_id"),
            "key_column=other_column",
        ),
        (
            "customer_id",
            joined("customers", "customer_id=nope"),
            "the --join table has no column 'nope'",
        ),
        (
            "customer_id=id",
            plain(),
            "map them to the other table's with --on",
        ),
        ("order_id,ORDER_ID", plain(), "names a column twice"),
        ("a,b,c,d,e,f,g", plain(), "at most 6"),
        (" , ", plain(), "at least one column"),
        ("order_id", KeyCheckOptions { top: 0, ..plain() }, "--top"),
        (
            "order_id",
            KeyCheckOptions {
                top: 101,
                ..plain()
            },
            "--top",
        ),
    ];
    for (key, options, message) in cases {
        let mut ex = db();
        let error = key_check("orders", &keys(key), &mut ex, &options).unwrap_err();
        assert!(
            error.to_string().contains(message),
            "{key}: {error} does not say {message}"
        );
    }
}

#[test]
fn a_nested_key_is_refused_and_a_float_key_is_flagged() {
    let mut ex = LocalExecutor::new();
    add(
        &mut ex,
        "nested",
        &["s", "tags", "f"],
        &[vec![json!({"a": 1}), json!([1]), json!(1.5)]],
    );
    for name in ["s", "tags"] {
        let error = key_check("nested", &keys(name), &mut ex, &plain()).unwrap_err();
        assert!(
            error.to_string().contains(&format!("key column {name} is")),
            "{error}"
        );
    }
    let data = check(&mut ex, "nested", "f", &plain());
    assert!(data["notes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n.as_str().unwrap().contains("floating-point")));
}

#[test]
fn local_files_are_checked_like_tables() {
    let dir = tempfile::tempdir().unwrap();
    let csv = dir.path().join("orders.csv");
    let mut text = String::from("order_id,line,customer_id,region\n");
    for row in orders_rows() {
        let cells: Vec<String> = row
            .iter()
            .map(|v| match v {
                Json::Null => String::new(),
                Json::String(s) => s.clone(),
                other => other.to_string(),
            })
            .collect();
        text.push_str(&cells.join(","));
        text.push('\n');
    }
    std::fs::write(&csv, text).unwrap();
    let tsv = dir.path().join("customers.tsv");
    std::fs::write(
        &tsv,
        "id\tregion\tname\n10\tn\ta\n11\ts\tb\n11\ts\tb2\n12\tw\tc\n13\te\td\n\tx\tz\n",
    )
    .unwrap();
    let json_path = dir.path().join("customers.json");
    let lines: Vec<String> = customers_rows()
        .iter()
        .map(|r| json!({"id": r[0], "region": r[1], "name": r[2]}).to_string())
        .collect();
    std::fs::write(&json_path, lines.join("\n")).unwrap();
    let mut ex = LocalExecutor::new();
    ex.load_file("orders", &csv).unwrap();
    ex.load_file("customers", &tsv).unwrap();
    ex.load_file("customers_json", &json_path).unwrap();
    let from_tsv = check(
        &mut ex,
        "orders",
        "customer_id",
        &joined("customers", "customer_id=id"),
    );
    let from_json = check(
        &mut ex,
        "orders",
        "customer_id",
        &joined("customers_json", "customer_id=id"),
    );
    assert_eq!(from_tsv["join"]["matched_keys"], 3, "{from_tsv}");
    assert_eq!(from_tsv["join"]["fan_out"]["left_join_rows"], 10);
    let mut a = from_tsv["join"].clone();
    let mut b = from_json["join"].clone();
    a["other"] = Json::Null;
    b["other"] = Json::Null;
    assert_eq!(a, b, "the same table read from TSV and from JSON lines");
    assert_eq!(from_tsv["duplicates"]["groups"], 2);
}

#[test]
fn every_generated_query_is_one_read_only_select() {
    let mut ex = db();
    let options = KeyCheckOptions {
        include_samples: true,
        ..joined("customers", "customer_id=id")
    };
    for sql in [
        build_key_check_sql("orders", &keys("order_id"), &mut ex, &plain()).unwrap(),
        build_key_check_sql("orders", &keys("customer_id,region"), &mut ex, &options).unwrap(),
    ] {
        kumosql_sql::validate_readonly_query(&sql).unwrap();
        assert!(sql.starts_with("WITH l AS"), "{sql}");
        assert!(!sql.to_uppercase().contains("FULL OUTER"));
    }
    let join = join_sql::build_sql(
        "`a`",
        "`b`",
        &[("x".into(), "y".into())],
        "bigquery",
        Some(&("left".into(), "week".into())),
        5,
    )
    .unwrap();
    kumosql_sql::validate_readonly_query(&join).unwrap();
    assert!(join.contains("UNION ALL SELECT 'split', v, t, u"), "{join}");
    assert!(join_sql::build_sql("`a`", "`b`", &[], "bigquery", None, 5).is_err());
    assert!(join_sql::side_cte("l", "`t`", &["bad`name".into()], "").is_err());
}

#[test]
fn a_split_counts_unmatched_rows_by_value() {
    let mut ex = db();
    let profile = join_sql::profile_join(
        "orders",
        "customers",
        &[("customer_id".into(), "id".into())],
        &mut ex,
        Some(&("left".into(), "region".into())),
        5,
    )
    .unwrap();
    // unmatched: (4, NULL customer, s), (5, 99, n), (6, 98, e) x2, (6, 98, NULL)
    let by: BTreeMap<String, u64> = profile
        .unmatched_by
        .iter()
        .map(|r| {
            (
                r["value"].as_str().unwrap_or("NULL").to_string(),
                r["unmatched"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(by.get("e"), Some(&2), "{:?}", profile.unmatched_by);
    assert_eq!(by.get("n"), Some(&1));
    assert_eq!(by.get("s"), Some(&1));
    assert_eq!(profile.cardinality(), "N:M");
}

// ------------------------------------------------------------------ BigQuery

fn dry_run(fields: Json) -> Json {
    json!({"statistics": {"totalBytesProcessed": "1234", "query": {"statementType": "SELECT", "schema": {"fields": fields}}}})
}

#[test]
fn bigquery_sql_reads_the_columns_with_dry_runs_and_is_one_read_only_query() {
    let mock = MockTransport::new();
    mock.on_once(
        HttpMethod::Post,
        "/jobs",
        200,
        dry_run(json!([
            {"name": "order_id", "type": "INTEGER", "mode": "NULLABLE"},
            {"name": "customer_id", "type": "INTEGER", "mode": "NULLABLE"},
            {"name": "region", "type": "STRING", "mode": "NULLABLE"},
        ])),
    );
    mock.on_once(
        HttpMethod::Post,
        "/jobs",
        200,
        dry_run(json!([
            {"name": "id", "type": "INTEGER", "mode": "NULLABLE"},
            {"name": "region", "type": "STRING", "mode": "NULLABLE"},
        ])),
    );
    let token: String = "test-token".into();
    let token: &dyn TokenProvider = &token;
    let mut executor =
        BigQueryExecutor::new("bill-proj", &mock, token, 50_000_000, BTreeMap::new());
    let options = KeyCheckOptions {
        include_samples: true,
        ..joined("proj.ds.customers", "customer_id=id")
    };
    let plan = plan_key_check(
        "proj.ds.orders",
        &keys("customer_id,region"),
        &mut executor,
        &options,
    )
    .unwrap();
    assert_eq!(plan.dialect, "bigquery");
    assert_eq!(mock.request_count(), 2, "two free dry runs, nothing run");
    kumosql_sql::validate_readonly_query(&plan.sql).unwrap();
    assert!(
        plan.sql.contains("`proj.ds.orders` AS kumo_src"),
        "{}",
        plan.sql
    );
    assert!(plan.sql.contains(
        "TO_JSON_STRING(ARRAY_AGG(IF(ok AND n > 1, STRUCT(n AS `n`), NULL) IGNORE NULLS ORDER BY n DESC, k0, k1 LIMIT 5))"
    ));
    assert_eq!(
        plan.on,
        vec![
            ("customer_id".to_string(), "id".to_string()),
            ("region".to_string(), "region".to_string())
        ]
    );
}

#[test]
fn a_bigquery_column_lookup_that_fails_is_an_error_not_a_guess() {
    let mock = MockTransport::new();
    mock.on(
        HttpMethod::Post,
        "/jobs",
        400,
        json!({"error": {"message": "Not found: Table proj:ds.nope"}}),
    );
    let token: String = "test-token".into();
    let token: &dyn TokenProvider = &token;
    let mut executor =
        BigQueryExecutor::new("bill-proj", &mock, token, 50_000_000, BTreeMap::new());
    let error = plan_key_check("proj.ds.nope", &keys("id"), &mut executor, &plain()).unwrap_err();
    assert!(matches!(error, ReconcileError::Invalid(_)), "{error:?}");
}

#[test]
fn key_check_and_split_join_sql_have_no_tie_findings() {
    let mut ex = LocalExecutor::new();
    add(
        &mut ex,
        "orders",
        &["order_id", "line_no", "customer_id", "status"],
        &orders_rows(),
    );
    add(
        &mut ex,
        "customers",
        &["id", "name"],
        &[vec![json!(10), json!("a")], vec![json!(11), json!("b")]],
    );
    let options = KeyCheckOptions {
        include_samples: true,
        ..joined("customers", "customer_id=id")
    };
    let plan = plan_key_check("orders", &keys("customer_id"), &mut ex, &options).unwrap();
    let ties = kumosql_prover::check_tie_determinism(&plan.sql, &Default::default());
    assert!(ties.deterministic(), "key-check SQL had ties: {ties:?}");

    let split = ("left".to_string(), "status".to_string());
    let join_sql = kumosql_analysis::join_sql::build_sql(
        "`proj.ds.orders` AS kumo_src",
        "`proj.ds.customers` AS kumo_src",
        &plan.on,
        &plan.dialect,
        Some(&split),
        plan.top,
    )
    .unwrap();
    kumosql_sql::validate_readonly_query(&join_sql).unwrap();
    let join_ties = kumosql_prover::check_tie_determinism(&join_sql, &Default::default());
    assert!(
        join_ties.deterministic(),
        "split join SQL had ties: {join_ties:?}\n{join_sql}"
    );
}

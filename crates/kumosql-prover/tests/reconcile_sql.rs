//! Reconciliation SQL: snapshot pin, keyed comparison, numeric tolerance. Nothing here runs SQL.

use kumosql_prover::{
    build_bag_verifier_sql, build_reconcile_sql, AsOf, NumericTolerance, ProverSchema,
    ReconcileOptions, ReconcileSqlError, SnapshotPin, TableSchema, ToleranceMode,
};
use kumosql_sql::validate_readonly_query;

const LEFT: &str = "SELECT order_id, region, amount, note FROM shop.orders";
const RIGHT: &str = "SELECT order_id, region, amount, note FROM shop.orders_copy";

fn keyed() -> ReconcileOptions {
    ReconcileOptions {
        key: vec!["order_id".into()],
        ..ReconcileOptions::default()
    }
}

fn body(sql: &str) -> String {
    sql.lines()
        .filter(|l| !l.starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn types(pairs: &[(&str, &str)]) -> std::collections::BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn default_options_are_byte_identical_to_the_bag_verifier() {
    for (l, r) in [
        (LEFT, RIGHT),
        ("SELECT 1 AS x", "SELECT 1 AS x;"),
        (
            "WITH a AS (SELECT 1 AS x) SELECT x FROM a -- note;",
            "SELECT 1 AS x",
        ),
    ] {
        let expected = build_bag_verifier_sql(l, r).unwrap();
        let got = build_reconcile_sql(l, r, &ReconcileOptions::default()).unwrap();
        assert_eq!(got.sql, expected);
        assert!(!got.keyed);
        // Settings that only matter with a key do not change the output.
        let other = ReconcileOptions {
            sample_limit: 0,
            ignore_columns: vec!["x".into()],
            column_types: types(&[("x", "INT64")]),
            ..ReconcileOptions::default()
        };
        assert_eq!(build_reconcile_sql(l, r, &other).unwrap().sql, expected);
    }
}

#[test]
fn bag_verifier_text_is_pinned() {
    // The legacy generator is untouched: its first line and join shape are part of the contract.
    let sql = build_bag_verifier_sql("SELECT a FROM t", "SELECT a FROM u").unwrap();
    assert!(sql.starts_with("SELECT COUNTIF(COALESCE(left_counts.row_count, 0)"));
    assert!(sql.ends_with("USING (row_signature, row_typed)"));
}

#[test]
fn snapshot_pins_every_base_table_read_with_one_expression() {
    let options = ReconcileOptions {
        snapshot: Some(SnapshotPin::parse("2026-01-05 10:00:00 UTC").unwrap()),
        ..ReconcileOptions::default()
    };
    let left = "WITH recent AS (SELECT * FROM shop.orders) SELECT o.order_id FROM recent AS o \
                JOIN shop.customers c ON c.id = o.customer_id \
                WHERE o.order_id IN (SELECT order_id FROM shop.refunds)";
    let sql = build_reconcile_sql(left, "SELECT order_id FROM shop.orders_copy", &options)
        .unwrap()
        .sql;
    validate_readonly_query(&sql).unwrap();
    // orders, customers, refunds, orders_copy; the CTE reference is not a base table.
    assert_eq!(
        body(&sql)
            .matches("FOR SYSTEM_TIME AS OF TIMESTAMP '2026-01-05 10:00:00 UTC'")
            .count(),
        4,
        "{sql}"
    );
    assert!(sql.contains("pinned: 3 left, 1 right"), "{sql}");
    assert!(!sql.contains("DELETE") && !sql.contains("INSERT"));
}

#[test]
fn snapshot_keeps_an_existing_pin_and_skips_information_schema() {
    let options = ReconcileOptions {
        snapshot: Some(SnapshotPin::parse("auto").unwrap()),
        ..ReconcileOptions::default()
    };
    let left = "SELECT a FROM shop.orders FOR SYSTEM_TIME AS OF TIMESTAMP '2026-01-01' \
                UNION ALL SELECT column_name FROM shop.INFORMATION_SCHEMA.COLUMNS";
    let out = build_reconcile_sql(left, "SELECT 1", &options).unwrap();
    assert!(out.sql.contains("already pinned: 1 left"), "{}", out.sql);
    assert!(out.sql.contains("not coverable: 1 left"), "{}", out.sql);
    assert_eq!(body(&out.sql).matches("CURRENT_TIMESTAMP()").count(), 0);
    assert!(out.notes.iter().any(|n| n.contains("no base-table")));
}

#[test]
fn snapshot_parameter_and_auto_share_one_value() {
    let sql = |text: &str| {
        let options = ReconcileOptions {
            snapshot: Some(SnapshotPin::parse(text).unwrap()),
            ..ReconcileOptions::default()
        };
        build_reconcile_sql(
            "SELECT a FROM shop.orders",
            "SELECT a FROM shop.orders_copy",
            &options,
        )
        .unwrap()
        .sql
    };
    let param = sql("@as_of");
    validate_readonly_query(&param).unwrap();
    assert!(param.contains("FOR SYSTEM_TIME AS OF @as_of"));
    assert!(param.contains("bind the query parameter @as_of"));
    let auto = sql("auto");
    validate_readonly_query(&auto).unwrap();
    assert_eq!(
        body(&auto)
            .matches("FOR SYSTEM_TIME AS OF CURRENT_TIMESTAMP()")
            .count(),
        2
    );
}

#[test]
fn bad_timestamps_never_reach_the_sql() {
    for bad in [
        "2026-01-01' OR 1=1 --",
        "yesterday",
        "2026-01-01'; DROP TABLE t; --",
        "",
        "2026-01-01 10:00",
    ] {
        assert!(
            matches!(
                SnapshotPin::parse(bad),
                Err(ReconcileSqlError::InvalidTimestamp(_))
            ),
            "{bad}"
        );
    }
    for good in [
        "2026-01-01",
        "2026-01-01T10:00:00Z",
        "2026-01-01 10:00:00.123456+01:00",
    ] {
        SnapshotPin::parse(good).unwrap();
    }
}

#[test]
fn implicit_array_paths_are_refused_not_silently_unpinned() {
    let options = ReconcileOptions {
        snapshot: Some(SnapshotPin::new(AsOf::Auto).unwrap()),
        ..ReconcileOptions::default()
    };
    let left = "SELECT i FROM shop.orders AS o, o.items AS i";
    assert_eq!(
        build_reconcile_sql(left, "SELECT 1", &options).unwrap_err(),
        ReconcileSqlError::AmbiguousTableReference
    );
}

#[test]
fn keyed_sql_separates_presence_from_value_differences() {
    let out = build_reconcile_sql(LEFT, RIGHT, &keyed()).unwrap();
    let sql = &out.sql;
    validate_readonly_query(sql).unwrap();
    assert!(out.keyed);
    assert_eq!(out.compared, ["region", "amount", "note"]);
    for class in [
        "'match'",
        "'value_differs'",
        "'missing_right'",
        "'missing_left'",
        "'duplicate_key'",
        "'null_key_left'",
        "'null_key_right'",
    ] {
        assert!(sql.contains(class), "{class}\n{sql}");
    }
    // Per-column differences are NULL-safe and per column.
    assert!(sql.contains("l.`region` IS DISTINCT FROM r.`region`"));
    assert!(sql.contains("STRUCT('amount' AS column_name"));
    assert!(sql.contains("FULL OUTER JOIN kumo_recon_r AS r ON l.`order_id` = r.`order_id`"));
    // Keys are grouped per side, so duplicates are counted and cannot fan the join out.
    assert!(sql.contains("GROUP BY `order_id`"));
    assert!(sql.contains("duplicate_keys_left"));
    assert!(sql.contains("sample_keys"));
    assert!(!sql.to_uppercase().contains("DELETE FROM"));
}

#[test]
fn sample_limit_zero_selects_no_key_values_into_the_output() {
    let options = ReconcileOptions {
        sample_limit: 0,
        ..keyed()
    };
    let sql = build_reconcile_sql(LEFT, RIGHT, &options).unwrap().sql;
    assert!(!sql.contains("sample_keys"));
    validate_readonly_query(&sql).unwrap();
}

#[test]
fn composite_keys_and_missing_key_columns() {
    let options = ReconcileOptions {
        key: vec!["order_id".into(), "region".into()],
        ..ReconcileOptions::default()
    };
    let out = build_reconcile_sql(LEFT, RIGHT, &options).unwrap();
    assert_eq!(out.compared, ["amount", "note"]);
    assert!(out
        .sql
        .contains("l.`order_id` = r.`order_id` AND l.`region` = r.`region`"));

    let missing = ReconcileOptions {
        key: vec!["sku".into()],
        ..ReconcileOptions::default()
    };
    assert_eq!(
        build_reconcile_sql(LEFT, RIGHT, &missing).unwrap_err(),
        ReconcileSqlError::MissingKeyColumn {
            side: "left",
            column: "sku".into()
        }
    );
    assert!(matches!(
        build_reconcile_sql(
            LEFT,
            "SELECT order_id AS sku FROM shop.orders_copy",
            &ReconcileOptions {
                key: vec!["order_id".into()],
                ..ReconcileOptions::default()
            }
        ),
        Err(ReconcileSqlError::MissingKeyColumn { side: "right", .. })
    ));
}

#[test]
fn columns_on_one_side_only_are_reported_not_compared() {
    let out = build_reconcile_sql(
        "SELECT order_id, a, extra_l FROM shop.orders",
        "SELECT order_id, a, extra_r FROM shop.orders_copy",
        &keyed(),
    )
    .unwrap();
    assert_eq!(out.compared, ["a"]);
    assert!(out
        .sql
        .contains("-- only in the left query (not compared): `extra_l`"));
    assert!(out
        .sql
        .contains("-- only in the right query (not compared): `extra_r`"));
}

#[test]
fn select_star_needs_a_column_list() {
    let err = build_reconcile_sql("SELECT * FROM shop.orders", RIGHT, &keyed()).unwrap_err();
    assert_eq!(err, ReconcileSqlError::UnknownColumns("left"));
    let options = ReconcileOptions {
        columns: Some(vec!["order_id".into(), "amount".into()]),
        ..keyed()
    };
    let out = build_reconcile_sql(
        "SELECT * FROM shop.orders",
        "SELECT * FROM shop.orders_copy",
        &options,
    )
    .unwrap();
    validate_readonly_query(&out.sql).unwrap();
}

#[test]
fn tolerance_applies_only_to_known_numeric_columns_and_is_in_the_header() {
    let options = ReconcileOptions {
        tolerance: Some(NumericTolerance::new(1e-6, ToleranceMode::Relative).unwrap()),
        column_types: types(&[
            ("amount", "FLOAT64"),
            ("region", "STRING"),
            ("note", "NUMERIC(10, 2)"),
        ]),
        ..keyed()
    };
    let out = build_reconcile_sql(LEFT, RIGHT, &options).unwrap();
    validate_readonly_query(&out.sql).unwrap();
    assert_eq!(out.tolerance_columns, ["amount", "note"]);
    let header: String = out
        .sql
        .lines()
        .take_while(|l| l.starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(header.contains("t = 1e-6, relative: ABS(a - b) <= t * GREATEST(ABS(a), ABS(b))"));
    assert!(header.contains("`amount`, `note`"));
    // The tolerance expression is on the numeric columns and not on the string one.
    assert!(out.sql.contains(
        "ABS(l.`amount` - r.`amount`) <= 1e-6 * GREATEST(ABS(l.`amount`), ABS(r.`amount`))"
    ));
    assert!(out
        .sql
        .contains("ABS(l.`note` - r.`note`) <= 1e-6 * GREATEST(ABS(l.`note`), ABS(r.`note`))"));
    assert!(!out.sql.contains("ABS(l.`region`"));
    assert!(out.sql.contains("l.`region` IS DISTINCT FROM r.`region`"));
}

#[test]
fn tolerance_never_applies_to_integer_string_or_unknown_columns() {
    let options = ReconcileOptions {
        tolerance: Some(NumericTolerance::new(0.5, ToleranceMode::Absolute).unwrap()),
        column_types: types(&[("amount", "INT64"), ("region", "STRING")]),
        ..keyed()
    };
    let out = build_reconcile_sql(LEFT, RIGHT, &options).unwrap();
    assert!(out.tolerance_columns.is_empty());
    assert_eq!(out.exact_unknown_type, ["note"]);
    assert!(!body(&out.sql).contains("ABS("), "{}", out.sql);
    assert!(out
        .sql
        .contains("-- compared exactly because their type is unknown: `note`"));
    assert!(out
        .sql
        .contains("(no compared column is known to be numeric)"));
}

#[test]
fn float_comparison_handles_nan_and_infinity() {
    let options = ReconcileOptions {
        tolerance: Some(NumericTolerance::new(1e-9, ToleranceMode::Absolute).unwrap()),
        column_types: types(&[("amount", "FLOAT64")]),
        ..keyed()
    };
    let sql = build_reconcile_sql(LEFT, RIGHT, &options).unwrap().sql;
    // Exact equality (equal infinities) and NaN = NaN are spelled out; the tolerance branch is
    // guarded so an infinity or NaN can never agree through it.
    assert!(sql.contains("l.`amount` = r.`amount`"));
    assert!(sql.contains("IS_NAN(l.`amount`) AND IS_NAN(r.`amount`)"));
    assert!(sql.contains(
        "NOT IS_NAN(l.`amount`) AND NOT IS_NAN(r.`amount`) AND NOT IS_INF(l.`amount`) AND NOT IS_INF(r.`amount`) AND ABS("
    ));
    // A NULL on one side still reads as a difference.
    assert!(sql.contains("NOT COALESCE("));
}

#[test]
fn a_tolerance_without_a_key_is_refused() {
    let options = ReconcileOptions {
        tolerance: Some(NumericTolerance::new(1.0, ToleranceMode::Absolute).unwrap()),
        ..ReconcileOptions::default()
    };
    assert_eq!(
        build_reconcile_sql(LEFT, RIGHT, &options).unwrap_err(),
        ReconcileSqlError::ToleranceNeedsKey
    );
    for bad in [f64::NAN, f64::INFINITY, -1.0] {
        assert_eq!(
            NumericTolerance::new(bad, ToleranceMode::Absolute).unwrap_err(),
            ReconcileSqlError::InvalidTolerance
        );
    }
}

#[test]
fn types_come_from_a_schema() {
    let mut schema = ProverSchema::default();
    let mut table = TableSchema::default();
    table.types.insert("Amount".into(), "FLOAT64".into());
    schema.tables.insert("shop.orders".into(), table);
    let options = ReconcileOptions {
        tolerance: Some(NumericTolerance::new(1e-6, ToleranceMode::Absolute).unwrap()),
        ..keyed()
    }
    .with_schema_types(&schema, "shop.orders");
    let out = build_reconcile_sql(LEFT, RIGHT, &options).unwrap();
    assert_eq!(out.tolerance_columns, ["amount"]);
}

#[test]
fn complex_columns_compare_as_json_text() {
    let options = ReconcileOptions {
        column_types: types(&[("note", "ARRAY<STRING>")]),
        ..keyed()
    };
    let sql = build_reconcile_sql(LEFT, RIGHT, &options).unwrap().sql;
    assert!(sql.contains("TO_JSON_STRING(l.`note`) IS DISTINCT FROM TO_JSON_STRING(r.`note`)"));
}

#[test]
fn user_text_cannot_break_out_of_the_generated_sql() {
    for key in ["id`; DROP TABLE t; --", "a\\b", "kumo_n", "", "a\nb"] {
        let options = ReconcileOptions {
            key: vec![key.to_string()],
            columns: Some(vec![key.to_string(), "x".into()]),
            ..ReconcileOptions::default()
        };
        assert!(
            matches!(
                build_reconcile_sql("SELECT 1 AS x", "SELECT 1 AS x", &options),
                Err(ReconcileSqlError::UnsafeName(_))
            ),
            "{key:?}"
        );
    }
    // A single quote in a column name is escaped in the string literals that name it.
    let name = "it's";
    let options = ReconcileOptions {
        key: vec!["k".into()],
        columns: Some(vec!["k".into(), name.into()]),
        ..ReconcileOptions::default()
    };
    let sql = build_reconcile_sql("SELECT 1 AS k", "SELECT 1 AS k", &options)
        .unwrap()
        .sql;
    assert!(sql.contains("'it\\'s'"));
    validate_readonly_query(&sql).unwrap();
}

#[test]
fn writes_and_scripts_are_refused() {
    for bad in [
        "DELETE FROM shop.orders WHERE TRUE",
        "SELECT 1; SELECT 2",
        "INSERT INTO shop.orders SELECT 1",
    ] {
        assert!(matches!(
            build_reconcile_sql(bad, LEFT, &keyed()),
            Err(ReconcileSqlError::NotReadOnly("left"))
        ));
    }
    assert!(matches!(
        build_reconcile_sql(LEFT, "SELECT ${ref('x')}", &keyed()),
        Err(ReconcileSqlError::Templated("right"))
    ));
}

#[test]
fn inputs_cannot_see_the_generated_names() {
    let err = build_reconcile_sql(
        "SELECT order_id FROM kumo_recon_l",
        "SELECT order_id FROM shop.orders",
        &keyed(),
    )
    .unwrap_err();
    assert_eq!(err, ReconcileSqlError::NameCollision("kumo_recon_l"));
}

#[test]
fn comments_and_semicolons_inside_inputs_survive() {
    let out = build_reconcile_sql(
        "SELECT order_id, 'a;b' AS note FROM shop.orders; -- trailing; comment",
        "SELECT order_id, 'a;b' AS note FROM shop.orders_copy /* c; */",
        &keyed(),
    )
    .unwrap();
    validate_readonly_query(&out.sql).unwrap();
    assert!(out.sql.contains("'a;b'"));
}

#[test]
fn snapshot_with_a_key_pins_inside_the_keyed_sql() {
    let options = ReconcileOptions {
        snapshot: Some(SnapshotPin::parse("2026-02-01").unwrap()),
        ..keyed()
    };
    let sql = build_reconcile_sql(LEFT, RIGHT, &options).unwrap().sql;
    validate_readonly_query(&sql).unwrap();
    assert_eq!(
        body(&sql)
            .matches("FOR SYSTEM_TIME AS OF TIMESTAMP '2026-02-01'")
            .count(),
        2,
        "{sql}"
    );
}

#[test]
fn oversized_output_is_refused_with_a_clear_error() {
    let wide: Vec<String> = (0..400).map(|i| format!("column_number_{i}")).collect();
    let select = format!("SELECT order_id, {} FROM shop.orders", wide.join(", "));
    let err = build_reconcile_sql(&select, &select, &keyed()).unwrap_err();
    assert!(matches!(
        err,
        ReconcileSqlError::TooLong(_) | ReconcileSqlError::NotReadOnly(_)
    ));
}

#[test]
fn tolerance_flag_syntax() {
    let t = NumericTolerance::parse("rel:1e-6").unwrap();
    assert_eq!((t.value, t.mode), (1e-6, ToleranceMode::Relative));
    let t = NumericTolerance::parse("abs:0.5").unwrap();
    assert_eq!((t.value, t.mode), (0.5, ToleranceMode::Absolute));
    assert_eq!(
        NumericTolerance::parse("0.25").unwrap().mode,
        ToleranceMode::Absolute
    );
    for bad in ["", "rel:", "pct:1", "rel:-1", "rel:nan", "x"] {
        assert!(NumericTolerance::parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn schema_types_skip_names_typed_differently() {
    let mut schema = ProverSchema::default();
    for (table, amount) in [("shop.a", "FLOAT64"), ("shop.b", "INT64")] {
        let mut t = TableSchema::default();
        t.types.insert("amount".into(), amount.into());
        t.types.insert("Rate".into(), "NUMERIC".into());
        schema.tables.insert(table.into(), t);
    }
    let types = kumosql_prover::reconcile::column_types_from_schema(&schema);
    assert_eq!(types.get("rate").map(String::as_str), Some("NUMERIC"));
    assert!(!types.contains_key("amount"));
}

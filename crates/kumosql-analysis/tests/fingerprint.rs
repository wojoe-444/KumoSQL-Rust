use std::collections::{BTreeMap, BTreeSet};

use kumosql_analysis::fingerprint::*;
use kumosql_pipeline::{Model, ModelKind, Pipeline, SourceSchema, Target};
use serde_json::{json, Value as Json};

fn pipeline(models: &[(&str, &str)]) -> Pipeline {
    let models: Vec<Model> = models
        .iter()
        .map(|(n, sql)| Model::new(Target::new("proj", "analytics", *n), ModelKind::Table, *sql))
        .collect();
    let schema: SourceSchema = BTreeMap::from([(
        "proj.raw.orders".to_string(),
        [
            ("id", "INT64"),
            ("amount", "FLOAT64"),
            ("loaded_at", "TIMESTAMP"),
        ]
        .iter()
        .map(|(c, t)| (c.to_string(), t.to_string()))
        .collect(),
    )]);
    Pipeline::new(models, vec![Target::new("proj", "raw", "orders")], schema)
}

fn dev() -> Location {
    Location {
        dataset_suffix: "_dev".into(),
        ..Location::default()
    }
}

fn row(
    model: &str,
    column: &str,
    b: Option<(i64, &str)>,
    a: Option<(i64, &str)>,
) -> BTreeMap<String, Json> {
    let matches = b.is_some() && a.is_some() && b == a;
    BTreeMap::from([
        ("model".to_string(), json!(model)),
        ("column_name".to_string(), json!(column)),
        (
            "before_rows".to_string(),
            b.map(|x| json!(x.0)).unwrap_or(Json::Null),
        ),
        (
            "after_rows".to_string(),
            a.map(|x| json!(x.0)).unwrap_or(Json::Null),
        ),
        (
            "before_checksum".to_string(),
            b.map(|x| json!(x.1)).unwrap_or(Json::Null),
        ),
        (
            "after_checksum".to_string(),
            a.map(|x| json!(x.1)).unwrap_or(Json::Null),
        ),
        ("matches".to_string(), json!(matches)),
    ])
}

#[test]
fn plans_a_comparison_and_every_query_is_read_only() {
    let before = pipeline(&[
        (
            "orders",
            "SELECT id, amount, loaded_at FROM proj.raw.orders",
        ),
        ("gone", "SELECT id FROM proj.raw.orders"),
    ]);
    let after = pipeline(&[
        ("orders", "SELECT id, amount FROM proj.raw.orders"),
        ("new", "SELECT id FROM proj.raw.orders"),
    ]);
    let plan = plan_output_comparison(
        &before,
        Some(&after),
        PlanOptions {
            after_location: Some(Locator::At(dev())),
            normalize: BTreeMap::from([("AMOUNT".to_string(), "ROUND({col}, 6)".to_string())]),
            ignore_columns: vec!["loaded_at".into()],
            ..PlanOptions::default()
        },
    )
    .unwrap();
    let t = plan.table("proj.analytics.orders").unwrap();
    assert_eq!(t.after_table, "proj.analytics_dev.orders");
    assert_eq!(
        t.columns.as_deref(),
        Some(&["id".to_string(), "amount".to_string()][..])
    );
    assert_eq!(t.ignored, vec!["loaded_at"]);
    let codes: BTreeSet<&str> = plan.diagnostics.iter().map(|d| d.code.as_str()).collect();
    assert!(codes.contains("missing_after") && codes.contains("missing_before"));
    for sql in [
        plan.fingerprint_sql("before").unwrap(),
        plan.fingerprint_sql("after").unwrap(),
        plan.compare_sql().unwrap(),
    ] {
        kumosql_sql::validate_readonly_query(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert!(sql.contains("FARM_FINGERPRINT") && sql.contains("BIGNUMERIC"));
    }
    assert!(plan.compare_sql().unwrap().contains("ROUND(t.`amount`, 6)"));
    let keyed = plan
        .drilldown_sql("proj.analytics.orders", &["id".into()], None, 10)
        .unwrap();
    kumosql_sql::validate_readonly_query(&keyed).unwrap();
    assert!(keyed.contains("row_count_differs") && keyed.contains("changed_columns"));
    let bag = diff_rows_sql(
        "a.b.c",
        "a.b_dev.c",
        None,
        &[],
        Some("day = '2024-01-01'"),
        &BTreeMap::new(),
        5,
    )
    .unwrap();
    kumosql_sql::validate_readonly_query(&bag).unwrap();
    assert!(diff_rows_sql("a", "b", None, &["id".into()], None, &BTreeMap::new(), 5).is_err());
    assert!(diff_rows_sql("a", "b", None, &[], None, &BTreeMap::new(), 0).is_err());
    assert!(
        plan_output_comparison(&before, None, PlanOptions::default()).is_err(),
        "same table on both sides"
    );
    for sql in [
        table_fingerprint_sql(
            "p.d.t",
            Some(&["b".to_string(), "a".to_string()]),
            None,
            None,
            &BTreeMap::new(),
        ),
        compare_tables_sql("p.d.t", "p.d2.t", None, Some("t"), None, &BTreeMap::new()),
    ] {
        kumosql_sql::validate_readonly_query(&sql).unwrap();
    }
}

#[test]
fn summaries_say_what_differs() {
    let rows = vec![
        row("m1", ROW, Some((3, "10")), Some((3, "10"))),
        row("m1", "a", Some((3, "1")), Some((3, "1"))),
        row("m2", ROW, Some((3, "10")), Some((3, "11"))),
        row("m2", "a", Some((3, "1")), Some((3, "2"))),
        row("m3", ROW, None, Some((2, "5"))),
        row("m4", ROW, Some((2, "5")), None),
        row("m5", "a", Some((1, "1")), Some((1, "1"))),
        row("m6", ROW, Some((3, "10")), Some((4, "12"))),
        row("m7", ROW, Some((3, "10")), Some((3, "12"))),
        row("m7", "a", Some((3, "1")), Some((3, "1"))),
    ];
    let diffs = summarize_comparison(&rows);
    let by: BTreeMap<&str, &ModelDiff> = diffs.iter().map(|d| (d.model.as_str(), d)).collect();
    assert!(by["m1"].matches());
    assert_eq!(by["m2"].mismatched_columns, vec!["a"]);
    assert!(by["m2"].note.contains("values differ in a"));
    assert_eq!(by["m3"].status, "missing_before");
    assert_eq!(by["m4"].status, "missing_after");
    assert_eq!(by["m5"].status, "incomplete");
    assert!(by["m6"].note.contains("row count 3 before, 4 after"));
    assert!(by["m7"].note.contains("moved between rows"));
    let snap = |model: &str, column: &str, n: i64, c: &str| {
        BTreeMap::from([
            ("model".to_string(), json!(model)),
            ("column_name".to_string(), json!(column)),
            ("row_count".to_string(), json!(n)),
            ("checksum".to_string(), json!(c)),
        ])
    };
    let before = vec![snap("m", ROW, 2, "9"), snap("m", "x", 2, "4")];
    let after = vec![snap("m", ROW, 2, "9"), snap("m", "x", 2, "4")];
    assert!(compare_snapshots(&before, &after)[0].matches());
    let changed = vec![snap("m", ROW, 2, "8"), snap("m", "x", 2, "3")];
    assert_eq!(compare_snapshots(&before, &changed)[0].status, "mismatch");
}

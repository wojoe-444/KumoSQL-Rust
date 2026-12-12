//! Both advisors work on synthetic text and job records alone.

use kumosql_refactor::{advisor, incremental_fit as fit};
use serde_json::{json, Value};

fn read(name: &str) -> Value {
    json!({"referenced_tables": [name], "total_bytes_billed": 25_000_000})
}

#[test]
fn named_queries_keep_external_reads_and_measurement_gates() {
    let models = [
        ("stage", "SELECT id FROM raw.events"),
        ("daily", "SELECT id FROM stage"),
    ];
    let jobs = [
        read("daily"),
        json!({"referenced_tables": ["daily"]}),
        json!({"referenced_tables": ["stage"], "cache_hit": true}),
    ];
    let report = advisor::advise_sql(models, &jobs).unwrap();
    assert_eq!(report.workload["excluded"]["unmeasured"], 1);
    assert_eq!(report.workload["excluded"]["cache_hit"], 1);
    assert_eq!(report.candidates.len(), 2);
    for candidate in &report.candidates {
        assert_eq!(candidate["evidence"]["label"], "conditional");
        assert_eq!(candidate["chosen"], false);
    }
    assert!(advisor::advise_sql(models, &[])
        .unwrap()
        .candidates
        .is_empty());
}

#[test]
fn script_kinds_and_query_bodies_reach_the_advisor() {
    let bare = advisor::advise_script("SELECT RAND() AS r", &[read("query")]).unwrap();
    assert_eq!(bare.candidates[0]["id"], "store:query");
    assert_eq!(bare.candidates[0]["evidence"]["label"], "changes_results");

    let report = advisor::advise_script(
        "CREATE TABLE base AS SELECT 1 AS id;
         CREATE VIEW sample AS SELECT id, RAND() AS r FROM base;",
        &[
            json!({"destination_table": "base", "total_bytes_billed": 10000000}),
            read("sample"),
        ],
    )
    .unwrap();
    let candidate = |id: &str| report.candidates.iter().find(|c| c["id"] == id).unwrap();
    assert_eq!(candidate("unstore:base")["evidence"]["label"], "proven");
    assert_eq!(
        candidate("store:sample")["evidence"]["label"],
        "changes_results"
    );
}

const SQLX: [(&str, &str); 2] = [
    (
        "stage",
        r#"config { type: "incremental", bigquery: { partitionBy: "opened" } }
        SELECT id, opened FROM raw.events"#,
    ),
    (
        "recent",
        r#"config { type: "table" }
        SELECT id, opened FROM ${ref("stage")}"#,
    ),
];

#[test]
fn sqlx_resolves_references_and_preserves_parent_partition_metadata() {
    let fit = fit::advise_sqlx_models(SQLX).unwrap();
    assert_eq!(fit.len(), 1);
    assert_eq!(fit[0].model, "recent");
    assert_eq!(fit[0].status, "candidate");
    assert_eq!(fit[0].edges[0].watermark.as_deref(), Some("opened"));
    assert_eq!(fit[0].edges[0].watermark_basis, "partitionBy");
    let limited = fit::AdviseOptions {
        limit: Some(0),
        ..Default::default()
    };
    assert!(fit::advise_sqlx_with_options(SQLX, &limited)
        .unwrap()
        .is_empty());
    let report = advisor::advise_sqlx_models(
        SQLX,
        &[json!({"destination_table": "recent", "total_bytes_billed": 10000000})],
    )
    .unwrap();
    assert!(report
        .candidates
        .iter()
        .any(|c| c["id"] == "unstore:recent" && c["evidence"]["label"] == "conditional"));
}

#[test]
fn single_sqlx_action_uses_config_name_and_kind() {
    let view = r#"config { type: "view", name: "coin" }
        SELECT RAND() AS r"#;
    let report = advisor::advise_sqlx(view, &[read("coin")]).unwrap();
    assert_eq!(report.candidates[0]["id"], "store:coin");
    assert_eq!(report.candidates[0]["evidence"]["label"], "changes_results");
    assert!(fit::advise_sqlx(view).unwrap().is_empty());
    let table = r#"config { type: "table", name: "copy" }
        SELECT id, updated_at FROM events"#;
    let fit = fit::advise_sqlx(table).unwrap();
    assert_eq!(fit[0].model, "copy");
    assert_eq!(fit[0].status, "candidate");
}

#[test]
fn fit_accepts_sql_without_schema_or_options() {
    let sql = "SELECT id, updated_at FROM events";
    let fit = fit::advise_query(sql);
    assert_eq!(fit[0].model, "query");
    assert_eq!(fit[0].status, "candidate");
    assert_eq!(fit[0].edges[0].watermark_basis, "column name");
    let named = fit::advise_queries([("copy", sql), ("ids", "SELECT id FROM events")]);
    assert_eq!(named[0].edges, fit[0].edges);
    assert_eq!(named[1].status, "blocked");
    assert!(named[1]
        .all_blockers()
        .iter()
        .any(|b| b.code == "no_watermark"));
}

#[test]
fn invalid_inputs_do_not_leak_sql_or_silently_overwrite_actions() {
    let duplicate = [("a", "SELECT 'private_literal'"), ("a", "SELECT 2")];
    let error = fit::advise_sqlx_models(duplicate).unwrap_err();
    assert!(!error.to_string().contains("private_literal"));
    assert!(advisor::advise_sqlx_models(duplicate, &[]).is_err());
    let cyclic = [("a", "SELECT id FROM b"), ("b", "SELECT id FROM a")];
    assert!(advisor::advise_sql(cyclic, &[read("a")]).is_err());
    assert!(advisor::advise_sql([("a", "SELECT id FROM a")], &[read("a")]).is_err());
    let masked = r#"config { type: "view" }
        SELECT ${someFunction()} AS result"#;
    assert!(advisor::advise_sqlx(masked, &[read("query")]).is_err());
}

#[test]
fn qualified_source_is_distinct_from_a_local_model_with_the_same_name() {
    let options = advisor::AdviseOptions {
        days: Some(7.0),
        refresh_per_day: Some(2.0),
        ..Default::default()
    };
    let report = advisor::advise_sql_with_options(
        [("events", "SELECT id FROM raw.events")],
        &[read("events")],
        None,
        &options,
    )
    .unwrap();
    assert_eq!(report.candidates[0]["evidence"]["label"], "conditional");
    assert_eq!(report.candidates[0]["refresh_per_day"], 2.0);
    assert_eq!(report.workload["window"]["days"], 7.0);
}

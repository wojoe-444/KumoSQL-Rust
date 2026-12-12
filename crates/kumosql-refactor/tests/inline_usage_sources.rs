//! Offline usage and source checks with synthetic inputs only.

use kumosql_pipeline::{ObservedRead, Pipeline};
use kumosql_refactor::observed_usage::{
    observed_usage, observed_usage_reads, observed_usage_sql, UsageRecord,
};
use kumosql_refactor::query_sources::{
    assets_from_sql, evaluate_assets, evaluate_source, Asset, ObservedReadsSource, QuerySource,
    RepoFilesSource, SourceRegistry, STATE_ERROR,
};
use serde_json::json;

#[test]
fn sql_and_sqlx_report_the_same_physical_reads() {
    let sql =
        "WITH recent AS (SELECT o.id, o.amount FROM raw.orders o JOIN customers c ON o.id = c.id)
               SELECT id, SUM(amount) FROM recent GROUP BY id";
    let sqlx = r#"config { type: "table" }
        WITH recent AS (SELECT o.id, o.amount FROM ${ref("raw", "orders")} o JOIN ${ref("customers")} c ON o.id = c.id)
        SELECT id, SUM(amount) FROM recent GROUP BY id"#;
    let usage = observed_usage_sql(sqlx);
    assert_eq!(usage, observed_usage_sql(sql));
    assert_eq!(usage.records_examined, 1);
    assert_eq!(usage.tables.len(), 2);
    assert_eq!(usage.tables["customers"].join_columns, [("id".into(), 1)]);
    assert_eq!(usage.tables["raw.orders"].columns_selected.len(), 2);
    let assets = assets_from_sql(sqlx).unwrap();
    assert_eq!(assets, assets_from_sql(sql).unwrap());
    assert_eq!(
        assets,
        [
            Asset::Table("raw.orders".into()),
            Asset::Table("customers".into())
        ]
    );
}

#[test]
fn scripts_skip_temps_and_write_only_targets() {
    let sql = "CREATE TEMP TABLE tmp AS SELECT id FROM events;
               CREATE TABLE result AS SELECT id FROM tmp;
               SELECT id FROM events";
    assert_eq!(
        assets_from_sql(sql).unwrap(),
        [Asset::Table("events".into())]
    );
    let usage = observed_usage_sql(sql);
    assert_eq!(usage.temporary_references_ignored, 1);
    assert_eq!(usage.tables.len(), 1);
    assert_eq!(usage.tables["events"].columns_selected, [("id".into(), 1)]);
}

#[test]
fn plain_records_need_no_job_metadata_or_json() {
    let sql = "SELECT amount FROM sales";
    let usage = observed_usage_reads(["a", "A", "b"].map(|reader| UsageRecord {
        reader: Some(reader.into()),
        ..UsageRecord::from(sql)
    }));
    assert_eq!(usage.records_total, 3);
    assert_eq!(
        usage.tables["sales"].columns_selected,
        [("amount".into(), 2)]
    );
    let anonymous = observed_usage_reads([sql, sql]);
    assert_eq!(anonymous.readers_examined, 1);
    let truncated = observed_usage_reads([UsageRecord {
        truncated: true,
        referenced_tables: vec!["sales".into()],
        ..UsageRecord::from(sql)
    }]);
    assert_eq!(truncated.tables["sales"].unexamined_reasons["truncated"], 1);
}

#[test]
fn typed_reads_keep_reader_counts_and_privacy() {
    let mut read = ObservedRead {
        job_id: "job_marker".into(),
        referenced_tables: vec!["orders".into()],
        ..Default::default()
    };
    read.attributes
        .insert("reader".into(), json!("reader_marker"));
    read.attributes.insert(
        "query".into(),
        json!("SELECT SUM(amount) FROM orders WHERE id = 'literal_marker'"),
    );
    let mut repeated = read.clone();
    repeated.job_id = "another_job".into();
    let missing = ObservedRead {
        referenced_tables: vec!["orders".into()],
        ..Default::default()
    };
    let reads = [read, repeated, missing];
    let usage = observed_usage_reads(&reads);
    assert_eq!(usage.records_examined, 2);
    assert_eq!(
        usage.tables["orders"].columns_aggregated,
        [("amount".into(), 1)]
    );
    assert_eq!(
        usage.tables["orders"].unexamined_reasons["no_query_text"],
        1
    );
    assert!(!usage.to_json().to_string().contains("marker"));

    let models = Pipeline::from_queries([("orders", "SELECT 1 AS id, 2 AS amount")], None);
    let rows = reads.iter().map(|r| json!(r)).collect::<Vec<_>>();
    assert_eq!(usage, observed_usage(&models, &rows, None));
    let source = ObservedReadsSource::from_reads(&reads);
    assert_eq!(source.assets().unwrap(), [Asset::Table("orders".into())]);
    assert!(evaluate_source(&source, &models).enabled());
    assert!(!format!("{source:?}").contains("marker"));
}

#[test]
fn direct_evaluation_preserves_gaps_and_registry_results() {
    let mut models = Pipeline::from_queries([("orders", "SELECT 1 AS id")], None);
    models.models.get_mut("orders").unwrap().path = Some("models/orders.sqlx".into());
    let files = RepoFilesSource::new(
        vec!["models\\orders.sqlx".into(), "missing.sql".into()],
        "files",
    );
    let direct = evaluate_source(&files, &models);
    assert_eq!(direct.matched(), Some(0.5));
    assert_eq!(direct.unmatched, ["missing.sql"]);
    let mut registry = SourceRegistry::new();
    registry.register(Box::new(files)).unwrap();
    assert_eq!(registry.evaluate(&models), [direct]);

    let assets = assets_from_sql("SELECT * FROM orders CROSS JOIN missing").unwrap();
    let status = evaluate_assets(&assets, &models);
    assert!(!status.enabled());
    assert_eq!(status.unmatched, ["missing"]);
    assert!(!evaluate_assets(&[], &models).enabled());
    let malformed = ObservedReadsSource::new(vec![json!("bad record")], "jobs");
    assert_eq!(evaluate_source(&malformed, &models).state, STATE_ERROR);
}

#[test]
fn unsupported_input_never_exposes_sql_or_enables_a_partial_source() {
    for sql in [
        "SELECT 'literal_marker' FROM",
        "SELECT * FROM ${ref(computed_marker)}",
    ] {
        assert_eq!(assets_from_sql(sql).unwrap_err(), "parse_error");
        let usage = observed_usage_sql(sql);
        assert_eq!(usage.records_unexamined["parse_error"], 1);
        assert!(!usage.to_json().to_string().contains("marker"));
    }
    assert!(assets_from_sql("SELECT * FROM orders; SELECT * FROM").is_err());
    assert_eq!(
        observed_usage_sql("").records_unexamined["no_query_text"],
        1
    );
    assert_eq!(
        observed_usage_sql("CREATE VIEW v AS SELECT * FROM orders").records_unexamined
            ["view_definition"],
        1
    );
}

//! Integration tests for flexible in-memory inputs in `kumosql-rewrite`.

use std::collections::BTreeMap;

use indexmap::IndexMap;
use kumosql_pipeline::{ObservedRead, SchemaFile, SourceSchema};
use kumosql_rewrite::{
    find_upstream_filter_proposals_script, find_upstream_filter_proposals_sql, FilterPushdownResult,
};
use serde_json::json;

fn predicates(result: &FilterPushdownResult) -> Vec<String> {
    result
        .proposals
        .iter()
        .map(|p| p.predicate.clone())
        .collect()
}

fn reasons(result: &FilterPushdownResult) -> BTreeMap<String, String> {
    result
        .refusals
        .iter()
        .map(|r| (r.model.clone(), r.reason.clone()))
        .collect()
}

#[test]
fn filter_pushdown_from_queries_and_source_schema() {
    let mut schema = SourceSchema::new();
    schema.insert(
        "p.d.raw".to_string(),
        IndexMap::from([
            ("id".to_string(), "INT64".to_string()),
            ("amount".to_string(), "NUMERIC".to_string()),
            ("status".to_string(), "STRING".to_string()),
        ]),
    );

    let models = [
        ("p.d.stg", "SELECT id, amount AS amt, status FROM `p.d.raw`"),
        (
            "p.d.a",
            "SELECT id FROM `p.d.stg` AS s WHERE s.status = 'paid' AND s.amt > 0",
        ),
        (
            "p.d.b",
            "SELECT id FROM `p.d.stg` AS s WHERE s.status = 'paid' AND 0 < s.amt AND s.id > 5",
        ),
    ];

    let result = find_upstream_filter_proposals_sql(models, Some(schema.clone()), &[]);
    assert_eq!(
        predicates(&result),
        ["status = 'paid'", "amount > 0"],
        "{result:?}"
    );
    assert_eq!(result.proposals[0].model, "table:p.d.stg");
    assert!(!result.proposals[0].ready);
    let nodes: Vec<&str> = result.proposals[0]
        .consumers
        .iter()
        .map(|c| c["node"].as_str())
        .collect();
    assert_eq!(nodes, ["table:p.d.a", "table:p.d.b"]);

    // SELECT * in the target expands via SourceSchema
    let star_models = [
        ("p.d.stg", "SELECT * FROM `p.d.raw`"),
        (
            "p.d.a",
            "SELECT id FROM `p.d.stg` AS s WHERE s.status = 'paid'",
        ),
        (
            "p.d.b",
            "SELECT id FROM `p.d.stg` AS s WHERE s.status = 'paid' AND s.id > 1",
        ),
    ];
    let star_result = find_upstream_filter_proposals_sql(star_models, Some(schema), &[]);
    assert_eq!(
        predicates(&star_result),
        ["status = 'paid'"],
        "{star_result:?}"
    );
}

#[test]
fn filter_pushdown_sql_refuses_unknown_observed_and_unmappable() {
    let observed: ObservedRead = serde_json::from_value(json!({
        "job_id": "job_1",
        "destination": "p.other.out",
        "referenced_tables": ["p.d.stg"],
    }))
    .unwrap();
    let result = find_upstream_filter_proposals_sql(
        [
            ("p.d.stg", "SELECT id, status FROM `p.d.raw`"),
            (
                "p.d.a",
                "SELECT id FROM `p.d.stg` AS s WHERE s.status = 'paid'",
            ),
        ],
        None,
        &[observed],
    );
    assert!(result.proposals.is_empty());
    assert_eq!(reasons(&result)["p.d.stg"], "unknown_consumer");

    let computed = find_upstream_filter_proposals_sql(
        [
            ("p.d.stg", "SELECT id, amount * 2 AS amt FROM `p.d.raw`"),
            ("p.d.a", "SELECT id FROM `p.d.stg` AS s WHERE s.amt > 10"),
        ],
        None,
        &[],
    );
    assert!(computed.proposals.is_empty());
    assert_eq!(reasons(&computed)["p.d.stg"], "unmappable_filter");
}

#[test]
fn filter_pushdown_from_script_and_schema_file() {
    let script = r#"
        CREATE TABLE stg.orders AS
            SELECT * FROM raw.orders;
        CREATE VIEW mart.paid_eu AS
            SELECT order_id FROM stg.orders AS s WHERE s.status = 'paid' AND s.region = 'EU';
        CREATE MATERIALIZED VIEW mart.paid_high AS
            SELECT order_id FROM stg.orders AS s WHERE s.status = 'paid' AND s.amount > 100;
    "#;

    let schema = SchemaFile::parse_ddl(
        "CREATE TABLE raw.orders (order_id INT64, status STRING, region STRING, amount NUMERIC);",
    )
    .unwrap();

    let result = find_upstream_filter_proposals_script(script, Some(&schema), &[]);
    assert_eq!(predicates(&result), ["status = 'paid'"], "{result:?}");
    assert_eq!(result.proposals[0].model, "table:stg.orders");
    let nodes: Vec<&str> = result.proposals[0]
        .consumers
        .iter()
        .map(|c| c["node"].as_str())
        .collect();
    assert_eq!(nodes, ["table:mart.paid_eu", "table:mart.paid_high"]);

    // Inline DDL in the same script works without a separate SchemaFile
    let inline_ddl_script = r#"
        CREATE TABLE raw.users (user_id INT64, country STRING);
        CREATE TABLE stg.users (user_id INT64, country STRING) AS
            SELECT user_id, country FROM raw.users;
        CREATE VIEW mart.us_users AS
            SELECT user_id FROM stg.users AS u WHERE u.country = 'US';
    "#;
    let inline_result = find_upstream_filter_proposals_script(inline_ddl_script, None, &[]);
    assert_eq!(
        predicates(&inline_result),
        ["country = 'US'"],
        "{inline_result:?}"
    );
}

#[test]
fn filter_pushdown_script_refuses_unsafe_or_divergent_consumers() {
    let divergent = r#"
        CREATE TABLE stg.orders AS SELECT order_id, status FROM raw.orders;
        CREATE VIEW mart.a AS SELECT order_id FROM stg.orders WHERE status = 'paid';
        CREATE VIEW mart.b AS SELECT order_id FROM stg.orders WHERE status = 'open';
    "#;
    let result = find_upstream_filter_proposals_script(divergent, None, &[]);
    assert!(result.proposals.is_empty());
    assert_eq!(reasons(&result)["stg.orders"], "no_common_filter");

    let aggregating = r#"
        CREATE TABLE stg.counts AS SELECT status, COUNT(*) AS n FROM raw.orders GROUP BY status;
        CREATE VIEW mart.a AS SELECT n FROM stg.counts WHERE status = 'paid';
    "#;
    let agg_result = find_upstream_filter_proposals_script(aggregating, None, &[]);
    assert!(agg_result.proposals.is_empty());
    assert_eq!(reasons(&agg_result)["stg.counts"], "unsafe_target");
}

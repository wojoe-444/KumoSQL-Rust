//! Declared keys and facts read from configs and compiled graphs (KumoSQL #938 and #964):
//! assertions.uniqueKey as a model's grain claim, a declaration's config Dataform rejects, the
//! assertions Dataform generates in a compiled graph, and requirePartitionFilter.

use std::collections::BTreeMap;

use kumosql_pipeline::*;
use serde_json::json;

fn files(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

const SETTINGS: &str = "defaultProject: p\ndefaultDataset: d\n";

fn invalid(p: &Pipeline) -> Vec<String> {
    p.diagnostics
        .iter()
        .filter(|d| d.code == "invalid_config")
        .map(|d| format!("{}: {}", d.model, d.message))
        .collect()
}

#[test]
fn a_declarations_assertions_must_be_empty_but_its_keys_are_read() {
    let p = load_from_files(
        &files(&[
            ("workflow_settings.yaml", SETTINGS),
            (
                "definitions/orders.sqlx",
                r#"config { type: "declaration", schema: "raw", name: "orders", assertions: { uniqueKey: ["order_id"] } }"#,
            ),
            (
                "definitions/empty.sqlx",
                r#"config { type: "declaration", schema: "raw", name: "empty", assertions: { nonNull: [] } }"#,
            ),
            (
                "definitions/fine.sqlx",
                r#"config { type: "declaration", schema: "raw", name: "fine", assertions: { /* nothing */ } }"#,
            ),
            (
                "definitions/sources.js",
                r#"declare({ schema: "raw", name: "users", assertions: { uniqueKey: ["user_id"] } });"#,
            ),
        ]),
        None,
    )
    .unwrap();
    let problems = invalid(&p);
    assert!(
        problems
            .iter()
            .any(|m| m.starts_with("definitions/orders.sqlx") && m.contains("must be empty")),
        "{problems:?}"
    );
    assert!(
        problems
            .iter()
            .any(|m| m.starts_with("definitions/empty.sqlx")),
        "{problems:?}"
    );
    assert!(
        !problems
            .iter()
            .any(|m| m.starts_with("definitions/fine.sqlx")),
        "{problems:?}"
    );
    assert!(
        problems
            .iter()
            .any(|m| m.contains("sources.js") && m.contains("must be empty")),
        "{problems:?}"
    );
    // still the project's claim about the table
    assert_eq!(
        p.source_unique_keys["p.raw.orders"],
        vec![vec!["order_id".to_string()]]
    );
    assert_eq!(
        p.source_unique_keys["p.raw.users"],
        vec![vec!["user_id".to_string()]]
    );
}

#[test]
fn model_keys_read_the_merge_key_and_the_assertions_block_and_keep_partition_options() {
    let p = load_from_files(
        &files(&[
            ("workflow_settings.yaml", SETTINGS),
            (
                "definitions/events.sqlx",
                r#"config {
  type: "incremental",
  uniqueKey: ["event_id"],
  bigquery: { partitionBy: "DATE(ts)", requirePartitionFilter: true },
  assertions: {
    // the grain, with a comment and a trailing comma
    uniqueKey: ["event_id", "ts"],
    nonNull: "event_id",
  },
}
SELECT 1 AS event_id, CURRENT_TIMESTAMP() AS ts"#,
            ),
            (
                "definitions/daily.sqlx",
                r#"config { type: "table", requirePartitionFilter: false }
SELECT 1 AS d"#,
            ),
        ]),
        None,
    )
    .unwrap();
    let events = &p.models["p.d.events"];
    assert_eq!(
        events.unique_keys,
        vec![
            vec!["event_id".to_string()],
            vec!["event_id".to_string(), "ts".to_string()]
        ],
        "the merge key, then the assertions block"
    );
    assert_eq!(events.non_null, vec!["event_id".to_string()]);
    assert_eq!(events.partition_by.as_deref(), Some("DATE(ts)"));
    assert_eq!(events.require_partition_filter, Some(true));
    assert_eq!(p.models["p.d.daily"].require_partition_filter, Some(false));
}

fn compiled(assertions: serde_json::Value) -> Pipeline {
    let graph = json!({
        "projectConfig": {"defaultDatabase": "p", "defaultSchema": "d"},
        "tables": [{
            "target": {"database": "p", "schema": "d", "name": "orders"},
            "type": "table",
            "query": "SELECT 1 AS id, DATE '2024-01-01' AS day",
            "bigquery": {"partitionBy": "day", "requirePartitionFilter": true},
        }],
        "assertions": assertions,
        "declarations": [{
            "target": {"database": "p", "schema": "raw", "name": "users"},
            "assertions": {"uniqueKey": "user_id"},
        }],
    });
    load_compiled_graph_value(&graph, None).unwrap()
}

#[test]
fn compiled_graphs_read_the_generated_assertions() {
    let p = compiled(json!([
        {
            "target": {"database": "p", "schema": "d", "name": "d_orders_assertions_uniqueKey_0"},
            "parentAction": {"database": "p", "schema": "d", "name": "orders"},
            "query": "SELECT * FROM (SELECT id, COUNT(1) AS index_row_count FROM `p.d.orders` GROUP BY id) AS data WHERE index_row_count > 1",
        },
        {
            "target": {"database": "p", "schema": "d", "name": "d_orders_assertions_rowConditions"},
            "parentAction": {"database": "p", "schema": "d", "name": "orders"},
            "query": "SELECT 'day > DATE \\'2000-01-01\\'' AS failing_row_condition, * FROM `p.d.orders` WHERE NOT (day > DATE '2000-01-01')\nUNION ALL\nSELECT 'id IS NOT NULL' AS failing_row_condition, * FROM `p.d.orders` WHERE NOT (id IS NOT NULL)",
        },
    ]));
    let orders = &p.models["p.d.orders"];
    assert_eq!(orders.unique_keys, vec![vec!["id".to_string()]]);
    assert_eq!(orders.non_null, vec!["id".to_string()]);
    assert_eq!(orders.require_partition_filter, Some(true));
    assert_eq!(
        p.source_unique_keys["p.raw.users"],
        vec![vec!["user_id".to_string()]]
    );
}

#[test]
fn other_assertion_shapes_are_not_read() {
    let p = compiled(json!([
        {
            "target": {"database": "p", "schema": "d", "name": "custom"},
            "parentAction": {"database": "p", "schema": "d", "name": "orders"},
            "query": "SELECT * FROM (SELECT id, COUNT(1) AS index_row_count FROM `p.d.orders` WHERE id > 0 GROUP BY id) AS data WHERE index_row_count > 1",
        },
        {
            "target": {"database": "p", "schema": "d", "name": "mislabelled"},
            "parentAction": {"database": "p", "schema": "d", "name": "orders"},
            "query": "SELECT 'day IS NOT NULL' AS failing_row_condition, * FROM `p.d.orders` WHERE NOT (id IS NOT NULL)",
        },
        {
            "target": {"database": "p", "schema": "d", "name": "elsewhere"},
            "parentAction": {"database": "p", "schema": "d", "name": "orders"},
            "query": "SELECT * FROM (SELECT id, COUNT(1) AS index_row_count FROM `p.d.other` GROUP BY id) AS data WHERE index_row_count > 1",
        },
    ]));
    let orders = &p.models["p.d.orders"];
    assert!(orders.unique_keys.is_empty(), "{:?}", orders.unique_keys);
    assert!(orders.non_null.is_empty(), "{:?}", orders.non_null);
}

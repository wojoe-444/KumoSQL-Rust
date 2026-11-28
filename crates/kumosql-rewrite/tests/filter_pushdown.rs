//! Upstream filter proposals: refusal first, advice only.

use std::collections::BTreeMap;

use kumosql_pipeline::{load_compiled_graph_value, ObservedRead, Pipeline};
use kumosql_rewrite::{find_upstream_filter_proposals, FilterPushdownResult};
use serde_json::{json, Value};

fn table(name: &str, query: &str, kind: &str, deps: &[&str]) -> Value {
    json!({
        "target": {"database": "p", "schema": "d", "name": name},
        "type": kind,
        "query": query,
        "fileName": format!("definitions/{name}.sqlx"),
        "dependencyTargets": deps.iter().map(|d| json!({"database": "p", "schema": "d", "name": d})).collect::<Vec<_>>(),
    })
}

fn build(tables: Vec<Value>, extra: Option<Value>) -> Pipeline {
    let mut graph = json!({
        "tables": tables,
        "declarations": [{"target": {"database": "p", "schema": "d", "name": "raw"}}],
    });
    if let Some(Value::Object(extra)) = extra {
        for (k, v) in extra {
            graph[k] = v;
        }
    }
    load_compiled_graph_value(&graph, None).expect("a valid compiled graph")
}

fn stg() -> Value {
    table(
        "stg",
        "SELECT id, amount AS amt, status FROM `p.d.raw`",
        "table",
        &[],
    )
}

fn reader(name: &str, filter: &str) -> Value {
    table(
        name,
        &format!("SELECT id FROM `p.d.stg` AS s WHERE {filter}"),
        "table",
        &[],
    )
}

fn run(tables: Vec<Value>, extra: Option<Value>) -> FilterPushdownResult {
    find_upstream_filter_proposals(&build(tables, extra), &[])
}

fn reasons(result: &FilterPushdownResult) -> BTreeMap<String, String> {
    result
        .refusals
        .iter()
        .map(|r| (r.model.clone(), r.reason.clone()))
        .collect()
}

fn predicates(result: &FilterPushdownResult) -> Vec<String> {
    result
        .proposals
        .iter()
        .map(|p| p.predicate.clone())
        .collect()
}

#[test]
fn common_filter_is_proposed_with_full_consumer_set() {
    let result = run(
        vec![
            stg(),
            reader("a", "s.status = 'paid'"),
            reader("b", "s.status = 'paid' AND s.id > 3"),
        ],
        None,
    );
    assert_eq!(predicates(&result), ["status = 'paid'"], "{result:?}");
    let data = result.proposals[0].to_json();
    assert_eq!(data["kind"], json!("upstream_filter"));
    assert_eq!(data["ready"], json!(false));
    assert!(data["cost_rationale"]
        .as_str()
        .unwrap()
        .starts_with("Unknown"));
    let nodes: Vec<&str> = data["consumers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["node"].as_str().unwrap())
        .collect();
    assert_eq!(nodes, ["table:p.d.a", "table:p.d.b"]);
    assert!(data["consumers"]
        .as_array()
        .unwrap()
        .iter()
        .all(|c| c["label"] == json!("unproven")));
    assert_eq!(data["edits"][0]["action"], json!("add_where"));
}

#[test]
fn output_alias_is_mapped_to_source_column() {
    // `amt > 0` and `0 < amt` are the same filter, recognized by the predicate solver
    let result = run(
        vec![stg(), reader("a", "s.amt > 0"), reader("b", "0 < s.amt")],
        None,
    );
    assert_eq!(predicates(&result), ["amount > 0"], "{result:?}");
}

#[test]
fn absent_or_different_filter_is_refused() {
    let result = run(
        vec![
            stg(),
            reader("a", "s.status = 'paid'"),
            reader("b", "s.status = 'open'"),
        ],
        None,
    );
    assert!(result.proposals.is_empty());
    assert_eq!(reasons(&result)["p.d.stg"], "no_common_filter");
    let result = run(
        vec![
            stg(),
            reader("a", "s.status = 'paid'"),
            table("b", "SELECT id FROM `p.d.stg`", "table", &[]),
        ],
        None,
    );
    assert!(result.proposals.is_empty());
}

#[test]
fn unparsed_consumer_refuses() {
    let result = run(
        vec![
            stg(),
            reader("a", "s.status = 'paid'"),
            table("b", "SELECT FROM WHERE (", "table", &["stg"]),
        ],
        None,
    );
    assert!(result.proposals.is_empty());
    assert_eq!(
        reasons(&result)["p.d.stg"],
        "consumer_unparsed",
        "{result:?}"
    );
}

#[test]
fn unknown_observed_consumer_refuses() {
    let pipeline = build(vec![stg(), reader("a", "s.status = 'paid'")], None);
    let observed: ObservedRead = serde_json::from_value(json!({
        "job_id": "j",
        "destination": "p.other.out",
        "referenced_tables": ["p.d.stg"],
    }))
    .unwrap();
    let result = find_upstream_filter_proposals(&pipeline, &[observed]);
    assert!(result.proposals.is_empty());
    assert_eq!(
        reasons(&result)["p.d.stg"],
        "unknown_consumer",
        "{result:?}"
    );
}

#[test]
fn an_operation_that_reads_the_model_is_a_consumer_that_cannot_be_checked() {
    let reads = json!({"target": {"database": "p", "schema": "d", "name": "op"}, "queries": ["SELECT 1 FROM `p.d.stg`"]});
    let result = run(
        vec![stg(), reader("a", "s.status = 'paid'")],
        Some(json!({"operations": [reads]})),
    );
    assert!(result.proposals.is_empty());
    assert_eq!(
        reasons(&result)["p.d.stg"],
        "consumer_unparsed",
        "{result:?}"
    );
}

#[test]
fn blind_graph_refuses() {
    let blind = json!({
        "target": {"database": "p", "schema": "d", "name": "op"},
        "queries": ["EXECUTE IMMEDIATE FORMAT('SELECT 1 FROM %s', 'x' || CAST(1 AS STRING))"],
    });
    let result = run(
        vec![stg(), reader("a", "s.status = 'paid'")],
        Some(json!({"operations": [blind]})),
    );
    assert!(result.proposals.is_empty(), "{result:?}");
    assert_eq!(
        reasons(&result)["p.d.stg"],
        "graph_incomplete",
        "{result:?}"
    );
}

#[test]
fn outer_join_nullable_side_is_not_treated_as_filtered() {
    let left = table(
        "a",
        "SELECT o.id FROM `p.d.raw` AS o LEFT JOIN `p.d.stg` AS s ON o.id = s.id WHERE s.status = 'paid'",
        "table",
        &[],
    );
    let result = run(vec![stg(), left], None);
    assert!(result.proposals.is_empty());
    assert_eq!(reasons(&result)["p.d.stg"], "unsupported_read");
}

#[test]
fn filter_on_joined_reader_alias_only() {
    let joined = table(
        "a",
        "SELECT s.id FROM `p.d.stg` AS s JOIN `p.d.raw` AS o ON s.id = o.id WHERE s.status = 'paid' AND o.x = 1",
        "table",
        &[],
    );
    let result = run(vec![stg(), joined], None);
    assert_eq!(predicates(&result), ["status = 'paid'"], "{result:?}");
}

#[test]
fn aggregating_target_and_computed_column_refuse() {
    let agg = table(
        "stg",
        "SELECT status, COUNT(*) AS n FROM `p.d.raw` GROUP BY status",
        "table",
        &[],
    );
    assert_eq!(
        reasons(&run(vec![agg, reader("a", "s.status = 'x'")], None)),
        BTreeMap::from([("p.d.stg".to_string(), "unsafe_target".to_string())])
    );
    let computed = table(
        "stg",
        "SELECT id, amount * 2 AS amt FROM `p.d.raw`",
        "table",
        &[],
    );
    assert_eq!(
        reasons(&run(vec![computed, reader("a", "s.amt > 1")], None)),
        BTreeMap::from([("p.d.stg".to_string(), "unmappable_filter".to_string())])
    );
}

#[test]
fn nondeterministic_predicate_is_never_proposed() {
    let result = run(
        vec![
            stg(),
            reader("a", "s.amt > RAND()"),
            reader("b", "s.amt > RAND()"),
        ],
        None,
    );
    assert!(result.proposals.is_empty());
}

#[test]
fn incremental_target_refuses_and_star_passthrough_maps() {
    let inc = table("stg", "SELECT * FROM `p.d.raw`", "incremental", &[]);
    assert_eq!(
        reasons(&run(vec![inc, reader("a", "s.x = 1")], None))["p.d.stg"],
        "unsupported_target"
    );
    let star = table("stg", "SELECT * FROM `p.d.raw`", "table", &[]);
    let mut pipeline = build(
        vec![star, reader("a", "s.x = 1"), reader("b", "s.x = 1")],
        None,
    );
    pipeline.source_schema.insert(
        "p.d.raw".to_string(),
        [("x", "INT64"), ("id", "INT64")]
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect(),
    );
    pipeline.invalidate();
    let result = find_upstream_filter_proposals(&pipeline, &[]);
    assert_eq!(predicates(&result), ["x = 1"], "{result:?}");
}

#[test]
fn filter_already_in_target_is_not_proposed() {
    let stg = table(
        "stg",
        "SELECT id, status FROM `p.d.raw` WHERE status = 'paid'",
        "table",
        &[],
    );
    assert!(run(vec![stg, reader("a", "s.status = 'paid'")], None)
        .proposals
        .is_empty());
}

#[test]
fn a_filter_implied_by_a_stricter_one_is_common() {
    let result = run(
        vec![stg(), reader("a", "s.amt > 5"), reader("b", "s.amt > 9")],
        None,
    );
    // `amt > 5` holds wherever `amt > 9` does; the stricter one does not hold in `a`
    assert_eq!(predicates(&result), ["amount > 5"], "{result:?}");
}

#[test]
fn the_result_serializes_deterministically() {
    let make = || {
        run(
            vec![
                stg(),
                reader("a", "s.status = 'paid'"),
                reader("b", "s.status = 'paid'"),
            ],
            None,
        )
        .to_json()
    };
    assert_eq!(make(), make());
}

//! Targeted lineage: one node's neighborhood, without tracing unrelated models.

use kumosql_pipeline::targeted::{
    column_impact, count_edges, targeted_lineage, EdgeDirection, EdgeSource, LineageFocus,
};
use kumosql_pipeline::*;
use serde_json::json;

fn table(name: &str, query: &str, depends: &[&str]) -> serde_json::Value {
    json!({
        "target": {"database": "p", "schema": "d", "name": name},
        "type": "table",
        "query": query,
        "dependencyTargets": depends
            .iter()
            .map(|d| json!({"database": "p", "schema": "d", "name": d}))
            .collect::<Vec<_>>()
    })
}

fn pipeline() -> Pipeline {
    let graph = json!({
        "projectConfig": {"defaultDatabase": "p", "defaultSchema": "d"},
        "declarations": [
            {"target": {"database": "p", "schema": "raw", "name": "orders"}},
            {"target": {"database": "p", "schema": "raw", "name": "events"}}
        ],
        "tables": [
            table("stg", "SELECT id, amount, region FROM `p.raw.orders`", &[]),
            table("paid", "SELECT id, amount * 2 AS doubled, region FROM `p.d.stg`", &["stg"]),
            table("by_region", "SELECT region, SUM(doubled) AS total FROM `p.d.paid` GROUP BY region", &["paid"]),
            table("report", "SELECT region, total AS revenue FROM `p.d.by_region`", &["by_region"]),
            // a sibling of stg and a chain no query below touches; the last one cannot be parsed
            table("sibling", "SELECT id, amount FROM `p.raw.orders`", &[]),
            table("clicks", "SELECT user_id, kind FROM `p.raw.events`", &[]),
            table("broken", "SELECT ((( FROM `p.d.clicks`", &["clicks"])
        ]
    });
    let mut schema = SourceSchema::new();
    schema.insert(
        "p.raw.orders".into(),
        ["id", "amount", "region"]
            .iter()
            .map(|c| (c.to_string(), "STRING".to_string()))
            .collect(),
    );
    load_compiled_graph_value(&graph, Some(schema)).unwrap()
}

fn focus(model: &str, column: Option<&str>, depth: Option<usize>) -> LineageFocus {
    LineageFocus {
        model: model.into(),
        column: column.map(str::to_string),
        depth,
    }
}

fn names(edges: &[kumosql_pipeline::targeted::LineageEdge]) -> Vec<String> {
    edges
        .iter()
        .map(|e| format!("{}->{} {:?}", e.from, e.to, e.transform))
        .collect()
}

#[test]
fn unrelated_models_are_not_analyzed() {
    let p = pipeline();
    let whole = p.traced_models().len();
    assert_eq!(whole, 7);
    let answer = targeted_lineage(&p, &focus("p.d.paid", Some("doubled"), None)).unwrap();
    let scoped = p.traced_around("p.d.paid", None, None).unwrap();
    let traced = scoped.traced_models();
    for needed in ["p.d.stg", "p.d.paid", "p.d.by_region", "p.d.report"] {
        assert!(traced.contains(needed), "{needed} resolves the question");
    }
    for unrelated in ["p.d.sibling", "p.d.clicks", "p.d.broken"] {
        assert!(!traced.contains(unrelated), "{unrelated} is unrelated");
    }
    assert_eq!(answer.models_analyzed, 4);
    assert_eq!(answer.models_total, 7);
    // the unparseable model is never reached, so its gap is not this answer's
    assert!(answer
        .completeness
        .gaps
        .iter()
        .all(|gap| gap.asset != "p.d.broken"));
    assert!(p
        .completeness()
        .gaps
        .iter()
        .any(|g| g.asset == "p.d.broken"));
}

#[test]
fn a_column_has_upstream_and_downstream_hops_with_their_transform() {
    let p = pipeline();
    let answer = targeted_lineage(&p, &focus("p.d.paid", Some("doubled"), None)).unwrap();
    assert_eq!(
        names(&answer.edges),
        [
            "p.d.stg.amount->p.d.paid.doubled Computed",
            "p.raw.orders.amount->p.d.stg.amount Passthrough",
            "p.d.paid.doubled->p.d.by_region.total Aggregated",
            "p.d.by_region.total->p.d.report.revenue Rename",
        ]
    );
    assert_eq!(answer.upstream_models, ["p.d.stg", "p.raw.orders"]);
    assert_eq!(answer.downstream_models, ["p.d.by_region", "p.d.report"]);
    assert!(answer.edges.iter().all(|e| e.source == EdgeSource::Project));
    // rows describe the target and every column on an edge
    assert!(answer
        .rows
        .iter()
        .any(|r| r["node"] == "p.d.paid" && r["column"] == "doubled"));
    let up = count_edges(&answer.edges, EdgeDirection::Upstream);
    assert_eq!((up.edges, up.columns, up.models), (2, 2, 2));
    assert_eq!(up.by_transform["computed"], 1);
}

#[test]
fn depth_limits_both_directions() {
    let p = pipeline();
    let answer = targeted_lineage(&p, &focus("p.d.paid", Some("doubled"), Some(1))).unwrap();
    assert_eq!(
        names(&answer.edges),
        [
            "p.d.stg.amount->p.d.paid.doubled Computed",
            "p.d.paid.doubled->p.d.by_region.total Aggregated",
        ]
    );
    assert_eq!(answer.upstream_models, ["p.d.stg"]);
    assert_eq!(answer.downstream_models, ["p.d.by_region"]);
}

#[test]
fn a_model_without_a_column_covers_all_its_columns() {
    let p = pipeline();
    let answer = targeted_lineage(&p, &focus("paid", None, Some(1))).unwrap();
    let to: Vec<String> = answer.edges.iter().map(|e| e.to.to_string()).collect();
    assert!(to.contains(&"p.d.paid.id".to_string()));
    assert!(to.contains(&"p.d.paid.region".to_string()));
    assert!(to.contains(&"p.d.by_region.region".to_string()));
}

#[test]
fn unknown_models_and_columns_are_errors() {
    let p = pipeline();
    assert!(targeted_lineage(&p, &focus("nope", None, None)).is_err());
    assert!(targeted_lineage(&p, &focus("p.d.paid", Some("missing"), None)).is_err());
}

#[test]
fn column_impact_lists_every_downstream_column() {
    let p = pipeline();
    let impact = column_impact(&p, "p.d.stg", "amount", None).unwrap();
    assert_eq!(
        names(&impact.edges),
        [
            "p.d.stg.amount->p.d.paid.doubled Computed",
            "p.d.paid.doubled->p.d.by_region.total Aggregated",
            "p.d.by_region.total->p.d.report.revenue Rename",
        ]
    );
    assert_eq!(
        column_impact(&p, "p.d.stg", "amount", Some(1))
            .unwrap()
            .edges
            .len(),
        1
    );
}

//! Canonical tables deeper in the graph as the base: lineage through unions and large models,
//! grouped and deduplicated bases, and grain.

use std::collections::BTreeMap;

use kumosql_pipeline::{Model, ModelKind, Pipeline, SourceSchema, Target};

use super::*;

const JOINS: &str = "FROM p.raw.orders AS o JOIN p.raw.stops AS s ON o.stop_id = s.stop_id JOIN p.raw.routes AS r ON s.route_id = r.route_id";
const SIZE: &str =
    "CASE WHEN o.amount > 100 THEN 'large' WHEN o.amount > 10 THEN 'medium' ELSE 'small' END";

fn pipeline(models: &[(&str, &str, String)]) -> Pipeline {
    let mut schema = SourceSchema::new();
    let mut sources = Vec::new();
    let mut table = |name: &str, columns: &[&str]| {
        schema.insert(
            format!("p.raw.{name}"),
            columns
                .iter()
                .map(|c| (c.to_string(), "STRING".to_string()))
                .collect(),
        );
        sources.push(Target::new("p", "raw", name));
    };
    table("orders", &["order_id", "stop_id", "amount"]);
    table(
        "stops",
        &["stop_id", "route_id", "stop_name", "stop_kind", "zone_id"],
    );
    table("routes", &["route_id", "route_name"]);
    for n in 0..25 {
        table(&format!("extra_{n}"), &["stop_id", "note"]);
    }
    Pipeline::new(
        models
            .iter()
            .map(|(d, n, sql)| Model::new(Target::new("p", *d, *n), ModelKind::Table, sql.clone())),
        sources,
        schema,
    )
}

fn stop_reports() -> Vec<(&'static str, &'static str, String)> {
    vec![
        (
            "rpt",
            "order_stops",
            format!("SELECT o.order_id, s.stop_name, r.route_name, {SIZE} AS size_band {JOINS}"),
        ),
        (
            "rpt",
            "open_orders",
            format!("SELECT o.order_id, s.stop_name, r.route_name, {SIZE} AS size_band {JOINS} WHERE o.amount > 0"),
        ),
        (
            "rpt",
            "named_stops",
            format!("SELECT o.order_id, s.stop_name, r.route_name, o.amount {JOINS}"),
        ),
    ]
}

fn route_reports() -> Vec<(&'static str, &'static str, String)> {
    vec![
        (
            "rpt",
            "route_totals",
            format!(
                "SELECT r.route_id, r.route_name, SUM(o.amount) AS amount {JOINS} GROUP BY 1, 2"
            ),
        ),
        (
            "rpt",
            "route_counts",
            format!("SELECT r.route_id, r.route_name, COUNT(*) AS orders {JOINS} GROUP BY 1, 2"),
        ),
    ]
}

/// A fact over a union of two branches that read the same raw tables.
fn union_fact() -> (&'static str, &'static str, String) {
    let branch = |kind: &str| {
        format!("SELECT s.stop_id, s.route_id, o.order_id, o.amount FROM p.raw.stops AS s JOIN p.raw.orders AS o ON o.stop_id = s.stop_id WHERE s.stop_kind {kind} 'bus'")
    };
    (
        "core",
        "stop_fact",
        format!(
            "WITH spine AS ({} UNION ALL {}) SELECT sp.stop_id, sp.route_id, sp.order_id, sp.amount, r.route_name FROM spine AS sp JOIN p.raw.routes AS r ON sp.route_id = r.route_id",
            branch("="),
            branch("!=")
        ),
    )
}

fn dim_route() -> (&'static str, &'static str, String) {
    (
        "core",
        "dim_route",
        "SELECT route_id, ANY_VALUE(route_name) AS route_name, SUM(amount) AS amount FROM p.core.stop_fact GROUP BY route_id".into(),
    )
}

fn run(models: &[(&str, &str, String)]) -> SharedCoreReport {
    find_shared_cores(&pipeline(models), &SharedCoreOptions::default())
}

fn cluster(report: &SharedCoreReport) -> &SharedCoreCluster {
    assert!(!report.clusters.is_empty(), "{report:?}");
    &report.clusters[0]
}

fn added(cluster: &SharedCoreCluster) -> Vec<&str> {
    cluster
        .base
        .columns_to_add
        .iter()
        .map(|c| c.expression.as_str())
        .collect()
}

const STOP_ROUTE: &str = "p.raw.routes.route_id = p.raw.stops.route_id";
const ORDER_STOP: &str = "p.raw.orders.stop_id = p.raw.stops.stop_id";

#[test]
fn a_union_fact_read_by_a_dimension_is_the_base_of_stop_level_reports() {
    let mut models = stop_reports();
    models.extend([union_fact(), dim_route()]);
    let report = run(&models);
    let c = cluster(&report);
    assert_eq!(c.base.kind, "existing", "{c:?}");
    assert_eq!(c.base.table, "p.core.stop_fact");
    // each branch is a row per order
    assert_eq!(c.base.grain_table, "p.raw.orders", "{:?}", c.base);
    let columns = added(c);
    assert!(columns.contains(&"p.raw.stops.stop_name"), "{columns:?}");
    assert!(columns.iter().any(|e| e.starts_with("CASE")), "{columns:?}");
    assert!(!columns.contains(&"p.raw.routes.route_name"), "{columns:?}");
    assert!(c.base.joins_to_add.is_empty(), "{:?}", c.base);
    assert!(c
        .base
        .columns_to_add
        .iter()
        .all(|a| !a.needed_by.is_empty()));
    // the model keeps its own query, and what it lacks is joined to it
    let sql = c.base.sql.as_deref().expect("sql");
    assert!(sql.contains("UNION ALL"), "{sql}");
    assert!(sql.contains("LEFT JOIN `p.raw.stops`"), "{sql}");
    for consumer in &c.consumers {
        if consumer.model != "p.core.dim_route" {
            assert!(consumer.rewrite_sql.is_some(), "{consumer:?}");
            assert!(consumer.check_sql.is_some(), "{consumer:?}");
        }
    }
}

#[test]
fn a_join_on_a_union_column_is_the_join_of_the_source_column() {
    let mut models = stop_reports();
    models.push(union_fact());
    let report = run(&models);
    let c = cluster(&report);
    let joins: Vec<&str> = c.joins.iter().map(|j| j.on.as_str()).collect();
    assert!(joins.contains(&STOP_ROUTE), "{joins:?}");
    let routes = c.joins.iter().find(|j| j.on == STOP_ROUTE).unwrap();
    assert!(
        routes.models.iter().any(|m| m == "p.core.stop_fact"),
        "{routes:?}"
    );
}

#[test]
fn route_level_reports_take_a_canonical_table_and_never_a_report() {
    let mut models = route_reports();
    models.extend([union_fact(), dim_route()]);
    let report = run(&models);
    let c = cluster(&report);
    assert_eq!(c.base.kind, "existing", "{c:?}");
    assert!(
        ["p.core.stop_fact", "p.core.dim_route"].contains(&c.base.table.as_str()),
        "{}",
        c.base.table
    );
}

#[test]
fn a_grouped_table_serves_consumers_at_its_grain_only() {
    let grouped = (
        "core",
        "dim_route",
        format!("SELECT r.route_id, ANY_VALUE(r.route_name) AS route_name, COUNT(*) AS orders {JOINS} GROUP BY r.route_id"),
    );
    let mut models = route_reports();
    models.push(grouped.clone());
    let report = run(&models);
    let c = cluster(&report);
    assert_eq!(c.base.table, "p.core.dim_route", "{c:?}");
    assert_eq!(c.base.grain, ["route_id"]);
    assert_eq!(added(c), ["p.raw.orders.amount"]);
    let sql = c.base.sql.as_deref();
    assert!(sql.is_none_or(|s| s.contains("GROUP BY")), "{sql:?}");

    let mut models = stop_reports();
    models.push(grouped);
    let report = run(&models);
    assert_ne!(
        cluster(&report).base.table,
        "p.core.dim_route",
        "{report:?}"
    );
}

#[test]
fn a_deduplicated_table_is_a_base_and_keeps_its_qualify() {
    let dedup = |key: &str| {
        (
            "core",
            "order_fact",
            format!("SELECT o.order_id, o.amount, s.stop_id, s.stop_name, r.route_name {JOINS} QUALIFY ROW_NUMBER() OVER (PARTITION BY {key} ORDER BY o.amount DESC) = 1"),
        )
    };
    let mut models = stop_reports();
    models.push(dedup("o.order_id"));
    let report = run(&models);
    let c = cluster(&report);
    assert_eq!(c.base.table, "p.core.order_fact", "{c:?}");
    assert_eq!(c.base.grain, ["order_id"]);
    if let Some(sql) = &c.base.sql {
        assert!(sql.contains("QUALIFY"), "{sql}");
    }

    // one row per route cannot serve reports with a row per order
    let mut models = stop_reports();
    models.push(dedup("s.route_id"));
    assert_ne!(cluster(&run(&models)).base.table, "p.core.order_fact");
}

#[test]
fn joins_written_only_on_a_union_model_still_build_a_new_core() {
    let (_, _, fact) = union_fact();
    let spine = fact
        .split_once("SELECT sp.stop_id")
        .map(|(with, _)| format!("{with}SELECT * FROM spine"))
        .unwrap();
    let report = |name: &'static str, value: &str| {
        (
            "rpt",
            name,
            format!("SELECT r.route_name, {value} AS value FROM p.core.spine AS sp JOIN p.raw.routes AS r ON sp.route_id = r.route_id GROUP BY r.route_name"),
        )
    };
    let models = [
        (
            "core",
            "spine",
            spine.replace(
                "SELECT * FROM spine",
                "SELECT stop_id, route_id, order_id, amount FROM spine",
            ),
        ),
        report("by_order", "COUNT(sp.order_id)"),
        report("by_amount", "SUM(sp.amount)"),
    ];
    let report = run(&models);
    let c = cluster(&report);
    assert_eq!(c.base.kind, "new", "{c:?}");
    assert_eq!(c.joins[0].on, STOP_ROUTE);
    let sql = c.base.sql.as_deref().unwrap_or_default();
    assert!(sql.contains("p.core.spine"), "{:?}", c.base);
}

#[test]
fn a_model_too_large_to_inline_keeps_its_joins() {
    let extras: String = (0..25)
        .map(|n| format!(" LEFT JOIN p.raw.extra_{n} AS x{n} ON x{n}.stop_id = s.stop_id"))
        .collect();
    let wide = (
        "core",
        "wide_stops",
        format!("SELECT s.stop_id, s.route_id, r.route_name FROM p.raw.stops AS s JOIN p.raw.routes AS r ON s.route_id = r.route_id{extras}"),
    );
    let fact = (
        "core",
        "stop_fact",
        "SELECT w.stop_id, w.route_name, o.order_id, o.amount FROM p.core.wide_stops AS w JOIN p.raw.orders AS o ON o.stop_id = w.stop_id".to_string(),
    );
    let mut models = stop_reports();
    models.extend([wide, fact]);
    let report = run(&models);
    let c = cluster(&report);
    assert_eq!(c.base.table, "p.core.stop_fact", "{c:?}");
    assert!(c.base.joins_to_add.is_empty(), "{:?}", c.base);
    let joins: Vec<&str> = c.joins.iter().map(|j| j.on.as_str()).collect();
    assert!(joins.contains(&ORDER_STOP), "{joins:?}");
    assert!(added(c).contains(&"p.raw.stops.stop_name"), "{:?}", c.base);
}

#[test]
fn a_union_of_entities_with_null_placeholders_keeps_its_joins() {
    // one branch per entity: the route key comes from two tables, and lookups two reports share
    // do not count against the fact
    let fact = (
        "core",
        "stop_fact",
        "WITH spine AS (SELECT s.stop_id, s.route_id, CAST(NULL AS STRING) AS order_id FROM p.raw.stops AS s UNION ALL SELECT s.stop_id, s.route_id, o.order_id FROM p.raw.orders AS o JOIN p.raw.stops AS s ON o.stop_id = s.stop_id UNION ALL SELECT NULL, r.route_id, NULL FROM p.raw.routes AS r) SELECT sp.stop_id, sp.order_id, sp.route_id, r.route_name FROM spine AS sp LEFT JOIN p.raw.routes AS r ON sp.route_id = r.route_id".to_string(),
    );
    let mut models = stop_reports();
    let lookups = "JOIN p.raw.extra_0 AS a ON a.stop_id = s.stop_id JOIN p.raw.extra_1 AS b ON b.stop_id = s.stop_id JOIN p.raw.extra_2 AS c ON c.stop_id = s.stop_id";
    for name in ["noted", "noted_again"] {
        let sql = format!(
            "SELECT o.order_id, s.stop_name, a.note, b.note AS b, c.note AS c {JOINS} {lookups}"
        );
        models.push(("rpt", name, sql));
    }
    models.push(fact);
    let report = run(&models);
    let c = cluster(&report);
    assert_eq!(c.base.kind, "existing", "{c:?}");
    assert_eq!(c.base.table, "p.core.stop_fact");
    let columns = added(c);
    assert!(columns.contains(&"p.raw.stops.stop_name"), "{columns:?}");
    for held in ["p.raw.orders.order_id", "p.raw.routes.route_name"] {
        assert!(!columns.contains(&held), "{held}: {columns:?}");
    }
}

#[test]
fn a_star_over_one_source_of_unknown_columns_keeps_its_join_keys() {
    let branch = |kind: &str| format!("SELECT * FROM p.raw.stops WHERE stop_kind {kind} 'bus'");
    let fact = format!(
        "WITH spine AS ({} UNION ALL {}) SELECT sp.stop_id, r.route_name FROM spine AS sp JOIN p.raw.routes AS r ON sp.route_id = r.route_id",
        branch("="),
        branch("!=")
    );
    let pipeline = Pipeline::new(
        [Model::new(
            Target::new("p", "core", "stop_fact"),
            ModelKind::Table,
            fact,
        )],
        [
            Target::new("p", "raw", "stops"),
            Target::new("p", "raw", "routes"),
        ],
        SourceSchema::new(),
    );
    let canonical = |key: &str| key.to_string();
    let wrappers = BTreeMap::new();
    let mut tracer = Tracer::new(&pipeline, None, &wrappers, &canonical);
    let model = &pipeline.models["p.core.stop_fact"];
    let query = kumosql_sql::parse_query(&model.sql).unwrap();
    let (rel, _) = tracer.model("p.core.stop_fact", &query);
    let joins: Vec<String> = trace::joins_behind(&rel.nodes)
        .into_iter()
        .map(|(_, join)| join)
        .collect();
    assert_eq!(
        joins,
        vec!["p.raw.routes.route_id = p.raw.stops.route_id".to_string()]
    );
    let origins = trace::column_origins(&rel);
    let stop_id = origins[0].as_ref().unwrap();
    assert_eq!(stop_id.iter().next().unwrap().text, "p.raw.stops.stop_id");
}

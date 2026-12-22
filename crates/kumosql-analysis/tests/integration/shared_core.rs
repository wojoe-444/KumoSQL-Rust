//! Shared-core discovery over a synthetic orders / shipments / carriers project.

use kumosql_analysis::shared_core::{find_shared_cores, SharedCoreOptions, SharedCoreReport};
use kumosql_pipeline::{Model, ModelKind, Pipeline, SourceSchema, Target};

const LATE: &str = "CASE WHEN {s}.delivered_on > {s}.due_on THEN 'late' WHEN {s}.delivered_on IS NULL THEN 'open' ELSE 'on_time' END";
const BAND: &str = "CASE WHEN {s}.weight_kg < 5 THEN 'light' WHEN {s}.weight_kg < 30 THEN 'medium' ELSE 'heavy' END";

fn schema() -> SourceSchema {
    let table = |cols: &[&str]| {
        cols.iter()
            .map(|c| (c.to_string(), "STRING".to_string()))
            .collect()
    };
    let mut out = SourceSchema::new();
    out.insert(
        "p.raw.orders".into(),
        table(&[
            "order_id",
            "customer_id",
            "ordered_on",
            "status",
            "gross",
            "discount",
            "tax",
        ]),
    );
    out.insert(
        "p.raw.shipments".into(),
        table(&[
            "shipment_id",
            "order_id",
            "carrier_id",
            "shipped_on",
            "delivered_on",
            "due_on",
            "weight_kg",
        ]),
    );
    out.insert(
        "p.raw.carriers".into(),
        table(&["carrier_id", "carrier_name", "region"]),
    );
    out.insert("p.raw.calendar".into(), table(&["date_day", "week"]));
    out.insert("p.raw.visits".into(), table(&["visit_id", "visited_on"]));
    out.insert("p.raw.tickets".into(), table(&["ticket_id", "opened_on"]));
    out
}

fn sql(text: &str) -> String {
    text.replace("{late}", LATE)
        .replace("{band}", BAND)
        .replace("{s}", "s")
        .replace(
            "{joins}",
            "FROM p.raw.orders AS o JOIN p.raw.shipments AS s ON o.order_id = s.order_id JOIN p.raw.carriers AS c ON s.carrier_id = c.carrier_id",
        )
}

fn project() -> Vec<(&'static str, &'static str, String)> {
    vec![
        // thin wrapper, and an existing core two models deep with renamed columns
        ("stg", "shipments", "SELECT shipment_id AS id, order_id AS order_key, carrier_id, shipped_on AS ship_date, delivered_on, due_on, weight_kg FROM p.raw.shipments".into()),
        ("int", "shipment_orders", sql("SELECT s.shipment_id, s.order_id, s.carrier_id, s.shipped_on AS ship_day, {late} AS delivery_state, o.ordered_on AS order_day, o.status AS order_status, o.gross - o.discount AS net_revenue FROM p.raw.shipments AS s LEFT JOIN p.raw.orders AS o ON s.order_id = o.order_id")),
        ("mart", "shipment_core", "SELECT i.*, c.carrier_name AS carrier FROM p.int.shipment_orders AS i LEFT JOIN p.raw.carriers AS c ON i.carrier_id = c.carrier_id".into()),
        // the copies
        ("rpt", "daily_revenue", sql("SELECT o.ordered_on, SUM(o.gross - o.discount) AS net_revenue {joins} WHERE o.ordered_on >= '2024-01-01' GROUP BY o.ordered_on")),
        ("rpt", "carrier_monthly", sql("SELECT DATE_TRUNC(o.ordered_on, MONTH) AS month, c.carrier_name, {band} AS weight_band, SUM(o.gross - o.discount) AS net_revenue, COUNT(DISTINCT s.shipment_id) AS shipments {joins} WHERE o.ordered_on >= '2023-01-01' AND o.status = 'closed' GROUP BY 1, 2, 3")),
        ("rpt", "late_shipments", sql("SELECT s.shipment_id, c.carrier_name AS carrier, c.region, {late} AS delivery_state {joins} WHERE s.shipped_on > '2024-06-01'")),
        ("rpt", "region_state", sql("WITH joined AS (SELECT c.region, {late} AS st, {band} AS band, o.gross, o.discount {joins}), rolled AS (SELECT region, st, band, SUM(gross - discount) AS revenue FROM joined GROUP BY region, st, band) SELECT region, st, band, revenue FROM rolled WHERE revenue > 100")),
        // joins in WHERE, through the wrapper
        ("rpt", "wrapped", "SELECT x.id, k.carrier_name, a.gross - a.discount AS net FROM p.raw.orders a, p.stg.shipments x, p.raw.carriers k WHERE a.order_id = x.order_key AND k.carrier_id = x.carrier_id AND a.status <> 'void'".into()),
        ("rpt", "nested", sql("SELECT q.carrier_name, COUNT(*) AS n, MAX(q.state) AS worst FROM (SELECT c.carrier_name, {late} AS state, o.status {joins}) AS q WHERE q.status = 'open' GROUP BY q.carrier_name")),
        // a definition of its own
        ("rpt", "with_tax", sql("SELECT o.customer_id, {band} AS weight_band, SUM(o.gross - o.discount + o.tax) AS net_revenue {joins} GROUP BY o.customer_id, weight_band")),
        ("rpt", "with_calendar", sql("SELECT d.week, {late} AS delivery_state, SUM(o.gross - o.discount) AS net_revenue {joins} JOIN p.raw.calendar AS d ON o.ordered_on = d.date_day GROUP BY 1, 2")),
        // unrelated, sharing only the calendar
        ("web", "visits_weekly", "SELECT d.week, COUNT(*) AS n FROM p.raw.visits v JOIN p.raw.calendar d ON v.visited_on = d.date_day GROUP BY 1".into()),
        ("web", "visits_flagged", "SELECT v.visit_id, d.week FROM p.raw.visits v JOIN p.raw.calendar d ON v.visited_on = d.date_day".into()),
        ("web", "tickets_weekly", "WITH t AS (SELECT ticket_id, opened_on FROM p.raw.tickets) SELECT d.week, COUNT(*) AS n FROM t JOIN p.raw.calendar d ON t.opened_on = d.date_day GROUP BY 1".into()),
    ]
}

fn pipeline(models: Vec<(&str, &str, String)>) -> Pipeline {
    Pipeline::new(
        models
            .into_iter()
            .map(|(d, n, sql)| Model::new(Target::new("p", d, n), ModelKind::Table, sql)),
        [
            "orders",
            "shipments",
            "carriers",
            "calendar",
            "visits",
            "tickets",
        ]
        .into_iter()
        .map(|t| Target::new("p", "raw", t))
        .collect::<Vec<_>>(),
        schema(),
    )
}

fn run(models: Vec<(&str, &str, String)>) -> SharedCoreReport {
    find_shared_cores(&pipeline(models), &SharedCoreOptions::default())
}

#[test]
fn copies_with_other_filters_and_grains_share_the_existing_core() {
    let report = run(project());
    assert_eq!(report.clusters.len(), 1);
    let c = &report.clusters[0];
    assert_eq!(c.base.kind, "existing");
    assert_eq!(c.base.table, "p.mart.shipment_core");
    let consumers: Vec<&str> = c.consumers.iter().map(|c| c.model.as_str()).collect();
    assert_eq!(
        consumers,
        [
            "p.rpt.carrier_monthly",
            "p.rpt.daily_revenue",
            "p.rpt.late_shipments",
            "p.rpt.nested",
            "p.rpt.region_state",
            "p.rpt.with_calendar",
            "p.rpt.with_tax",
            "p.rpt.wrapped",
        ]
    );
    for consumer in &c.consumers {
        assert!(consumer.rewrite_sql.is_some(), "{consumer:?}");
        assert!(consumer.check_sql.is_some(), "{consumer:?}");
        assert_eq!(consumer.status, "hypothesis");
    }
    let added: Vec<&str> = c
        .base
        .columns_to_add
        .iter()
        .map(|a| a.name.as_str())
        .collect();
    for wanted in ["region", "weight_band", "customer_id"] {
        assert!(added.contains(&wanted), "{added:?}");
    }
    let disputed: Vec<&str> = c.conflicts.iter().map(|c| c.concept.as_str()).collect();
    assert_eq!(disputed, ["net_revenue"]);
    assert_eq!(report.pass_through_ctes[0].cte, "t");
    assert_eq!(run(project()), report);
}

#[test]
fn a_new_core_is_proposed_only_when_no_model_fits() {
    let mut models = project();
    models.retain(|(d, _, _)| *d != "mart" && *d != "int");
    let report = run(models);
    let c = &report.clusters[0];
    assert_eq!(c.base.kind, "new");
    assert_eq!(c.base.grain_table, "p.raw.shipments");
    assert!(c.base.filters.is_empty());
    assert!(c.consumers.iter().all(|c| c.rewrite_sql.is_some()));
}

#[test]
fn a_model_the_base_is_built_from_is_never_told_to_read_it() {
    let mut models = project();
    models.retain(|(_, name, _)| *name != "shipment_orders");
    for (_, name, text) in &mut models {
        if *name == "shipment_core" {
            // the core now reads one of the copies
            *text = sql("SELECT s.shipment_id, c.carrier_name, l.region AS late_region, o.gross - o.discount AS net_revenue {joins} LEFT JOIN p.rpt.late_shipments AS l ON s.shipment_id = l.shipment_id");
        }
    }
    let report = run(models);
    let c = &report.clusters[0];
    let reads_the_base = |model: &str| {
        let consumer = c.consumers.iter().find(|c| c.model == model);
        consumer.is_some_and(|c| c.rewrite_sql.is_some())
    };
    assert_eq!(c.base.table, "p.mart.shipment_core");
    assert!(!reads_the_base("p.rpt.late_shipments"));
    assert!(reads_the_base("p.rpt.daily_revenue"));
}

#[test]
fn a_stand_in_and_a_joined_rollup_stay_in_the_cluster() {
    let mut models = project();
    models.push((
        "rpt",
        "legacy",
        sql("SELECT c.region, {late} AS delivery_state {joins} WHERE o.status = 'open'")
            .replace("p.raw.shipments", "p.old.shipments"),
    ));
    models.push((
        "rpt",
        "with_totals",
        sql("SELECT s.shipment_id, t.total_kg, {late} AS delivery_state {joins} LEFT JOIN (SELECT order_id, SUM(weight_kg) AS total_kg FROM p.raw.shipments GROUP BY order_id) AS t ON t.order_id = o.order_id"),
    ));
    let constant = "SELECT DISTINCT 1 AS any_late {joins} WHERE {late} = 'late'";
    models.push(("rpt", "constant", sql(constant)));
    let pairs = [("p.old.shipments".to_string(), "p.raw.shipments".to_string())];
    let report = find_shared_cores(
        &pipeline(models),
        &SharedCoreOptions {
            stand_in_equivalences: &pairs,
            ..SharedCoreOptions::default()
        },
    );
    let consumer = |name: &str| {
        let all = &report.clusters[0].consumers;
        all.iter().find(|c| c.model == name).unwrap().clone()
    };
    let legacy = consumer("p.rpt.legacy");
    assert!(legacy.rewrite_sql.is_some());
    assert!(legacy.notes.iter().any(|n| n.contains("p.old.shipments")));
    let totals = consumer("p.rpt.with_totals").rewrite_sql.unwrap();
    // its own query is kept, so the grouping by a constant is not lost
    let constant = consumer("p.rpt.constant").rewrite_sql.unwrap();
    assert!(constant.starts_with("SELECT DISTINCT 1 AS any_late"));
    assert!(totals.contains("LEFT JOIN (") && totals.contains("p.mart.shipment_core"));
}

use kumosql_pipeline::{Model, ModelKind, Pipeline, SourceSchema, Target};

use super::{find_shared_cores, SharedCoreOptions, SharedCoreReport, NO_BASE_TABLE};

const TABLES: [&str; 16] = [
    "routes",
    "stops",
    "orders",
    "resources",
    "depots",
    "regions",
    "vehicles",
    "shifts",
    "customers",
    "shipments",
    "carriers",
    "payments",
    "methods",
    "tickets",
    "agents",
    "teams",
];

fn run(models: &[(String, String)]) -> SharedCoreReport {
    let pipeline = Pipeline::new(
        models.iter().map(|(name, sql)| {
            let target = Target::new("p", "rpt", name);
            Model::new(target, ModelKind::Table, sql.clone())
        }),
        TABLES.map(|t| Target::new("p", "raw", t)).to_vec(),
        SourceSchema::new(),
    );
    find_shared_cores(&pipeline, &SharedCoreOptions::default())
}

/// The names of the models of each cluster.
fn groups(report: &SharedCoreReport) -> Vec<Vec<&str>> {
    report
        .clusters
        .iter()
        .map(|c| {
            let models = c.models.iter();
            models.filter_map(|m| m.strip_prefix("p.rpt.")).collect()
        })
        .collect()
}

#[test]
fn extra_lookups_and_own_definitions_do_not_split_a_multi_table_core() {
    let core = "FROM p.raw.stops s JOIN p.raw.routes r ON s.route_id = r.route_id JOIN p.raw.orders o ON o.stop_id = s.stop_id JOIN p.raw.resources x ON o.resource_id = x.resource_id";
    let flavors = [
        (
            "CASE WHEN r.area = 'n' THEN 'north' WHEN r.area = 's' THEN 'south' WHEN r.area = 'e' THEN 'east' ELSE 'other' END",
            "LEFT JOIN p.raw.depots d ON r.depot_id = d.depot_id LEFT JOIN p.raw.regions g ON d.region_id = g.region_id",
        ),
        (
            "CASE WHEN s.zone > 10 THEN 'far' WHEN s.zone > 5 THEN 'mid' WHEN s.zone > 0 THEN 'near' ELSE 'other' END",
            "LEFT JOIN p.raw.vehicles v ON x.vehicle_id = v.vehicle_id LEFT JOIN p.raw.shifts h ON x.shift_id = h.shift_id",
        ),
        (
            "CASE WHEN o.priority = 1 THEN 'rush' WHEN o.priority = 2 THEN 'day' WHEN o.priority = 3 THEN 'week' ELSE 'other' END",
            "LEFT JOIN p.raw.customers cu ON o.customer_id = cu.customer_id LEFT JOIN p.raw.shipments sh ON o.shipment_id = sh.shipment_id",
        ),
    ];
    let mut models = Vec::new();
    let mut names = Vec::new();
    for (n, (market, lookups)) in flavors.iter().enumerate() {
        for copy in 0..2 {
            let name = format!("report_{n}_{copy}");
            let sql = format!(
                "SELECT o.order_id, {market} AS market {core} {lookups} WHERE o.qty > {copy}"
            );
            models.push((name.clone(), sql));
            names.push(name);
        }
    }
    let report = run(&models);
    assert_eq!(groups(&report), [names]);
    let disputed: Vec<&str> = report.clusters[0]
        .conflicts
        .iter()
        .map(|c| c.concept.as_str())
        .collect();
    assert_eq!(disputed, ["market"]);
}

#[test]
fn one_common_join_does_not_chain_different_cores() {
    let common = "FROM p.raw.orders o JOIN p.raw.customers c ON o.customer_id = c.customer_id";
    let shipping = "JOIN p.raw.shipments s ON o.order_id = s.order_id JOIN p.raw.carriers k ON s.carrier_id = k.carrier_id";
    let paying = "JOIN p.raw.payments y ON o.order_id = y.order_id JOIN p.raw.methods m ON y.method_id = m.method_id";
    // the same heavy definitions on both sides do not make one core of two
    let tier = "CASE WHEN c.spend > 100 THEN 'a' WHEN c.spend > 10 THEN 'b' WHEN c.spend > 1 THEN 'c' ELSE 'd' END AS tier, CASE WHEN o.gross > 100 THEN 'big' WHEN o.gross > 10 THEN 'mid' ELSE 'small' END AS size, CASE WHEN c.age > 60 THEN 'x' WHEN c.age > 30 THEN 'y' ELSE 'z' END AS age_band";
    let mut models = Vec::new();
    for copy in 0..3 {
        for (name, joins) in [("ship", shipping), ("pay", paying)] {
            let sql = format!("SELECT o.order_id, {tier} {common} {joins} WHERE o.qty > {copy}");
            models.push((format!("{name}_{copy}"), sql));
        }
    }
    // models that write only the common join, more of them than either side
    for copy in 0..8 {
        let sql = format!("SELECT o.order_id, c.name {common} WHERE o.qty > {copy}");
        models.push((format!("thin_{copy}"), sql));
    }
    let report = run(&models);
    let groups = groups(&report);
    for names in &groups {
        let has = |p: &str| names.iter().any(|n| n.starts_with(p));
        assert!(!(has("ship") && has("pay")), "{groups:?}");
    }
    for side in ["ship", "pay"] {
        let wanted = [0, 1, 2].map(|n| format!("{side}_{n}"));
        let held = groups
            .iter()
            .any(|names| wanted.iter().all(|w| names.contains(&w.as_str())));
        assert!(held, "{side}: {groups:?}");
    }
}

#[test]
fn a_cluster_with_only_a_set_operation_to_build_on_is_skipped() {
    let branch = |status: &str| {
        format!("SELECT '{status}' AS status, m.team_name, COUNT(*) AS n FROM p.raw.tickets t JOIN p.raw.agents a ON t.agent_id = a.agent_id JOIN p.raw.teams m ON a.team_id = m.team_id WHERE t.status = '{status}' GROUP BY 1, 2")
    };
    let summary = format!("{} UNION ALL {}", branch("open"), branch("late"));
    let mut models: Vec<(String, String)> = (0..3)
        .map(|n| (format!("summary_{n}"), summary.clone()))
        .collect();
    for n in 0..2 {
        let sql = format!("SELECT o.order_id, k.carrier_name FROM p.raw.orders o JOIN p.raw.shipments s ON o.order_id = s.order_id JOIN p.raw.carriers k ON s.carrier_id = k.carrier_id WHERE o.qty > {n}");
        models.push((format!("orders_{n}"), sql));
    }
    let report = run(&models);
    assert_eq!(groups(&report), [["orders_0", "orders_1"]]);
    assert_eq!(report.skipped.get(NO_BASE_TABLE), Some(&1));
}

#[test]
fn actionable_clusters_rank_first_whatever_the_score() {
    use super::{rank, CoreBase, CoreConsumer, RemovedLogic, SharedCoreCluster};
    let cluster = |id: &str, score: f64, kind: &'static str, sql: bool, rewrite: bool| {
        let text = |on: bool| on.then(|| "SELECT 1".to_string());
        SharedCoreCluster {
            id: id.into(),
            hypothesis: true,
            score,
            removed: RemovedLogic::default(),
            models: Vec::new(),
            joins: Vec::new(),
            expressions: Vec::new(),
            base: CoreBase {
                kind,
                table: "t".into(),
                grain_table: "t".into(),
                grain: Vec::new(),
                filters: Vec::new(),
                reused_columns: Vec::new(),
                columns_to_add: Vec::new(),
                joins_to_add: Vec::new(),
                sql: text(sql),
                notes: Vec::new(),
            },
            consumers: vec![CoreConsumer {
                model: "m".into(),
                status: "hypothesis",
                residual: Default::default(),
                rewrite_sql: text(rewrite),
                notes: Vec::new(),
                check_sql: None,
                expect: "violations = 0",
            }],
            conflicts: Vec::new(),
        }
    };
    let mut clusters = vec![
        cluster("nothing", 90.0, "new", false, false),
        cluster("sql", 6.0, "new", true, false),
        cluster("rewrite", 9.0, "new", false, true),
        cluster("existing_b", 3.0, "existing", false, false),
        cluster("existing_a", 3.0, "existing", false, false),
    ];
    rank(&mut clusters);
    let order: Vec<&str> = clusters.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(
        order,
        ["rewrite", "sql", "existing_a", "existing_b", "nothing"]
    );
}

#[test]
fn a_date_cut_from_another_column_is_a_definition_and_another_period_is_not() {
    let core = "FROM p.raw.stops s JOIN p.raw.routes r ON s.route_id = r.route_id JOIN p.raw.orders o ON o.stop_id = s.stop_id";
    let models = [
        (
            "planned",
            "DATE_TRUNC(r.planned_date, MONTH)",
            "r.planned_date",
        ),
        (
            "weekly",
            "DATE_TRUNC(r.planned_date, WEEK)",
            "r.planned_date",
        ),
        ("arrived", "r.planned_date", "DATE(s.arrived_ts)"),
    ]
    .map(|(name, period, day)| {
        let sql = format!("SELECT o.order_id, {period} AS period, {day} AS route_date {core}");
        (name.to_string(), sql)
    });
    let report = run(&models);
    let conflicts = &report.clusters[0].conflicts;
    let disputed: Vec<&str> = conflicts.iter().map(|c| c.concept.as_str()).collect();
    assert_eq!(disputed, ["route_date"]);
    let texts: Vec<&str> = conflicts[0]
        .definitions
        .iter()
        .map(|d| d.expression.as_str())
        .collect();
    assert_eq!(
        texts,
        ["p.raw.routes.planned_date", "DATE(p.raw.stops.arrived_ts)"]
    );
}

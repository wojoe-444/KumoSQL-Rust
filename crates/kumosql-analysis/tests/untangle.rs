//! The untangling score: anti-god-query, wrapper, deduplication, generated-cube and tangle
//! properties, the diff, usage parsing and diamond-safe propagation, and JSON determinism.

use kumosql_analysis::untangle::*;
use kumosql_pipeline::{Model, ModelKind, Pipeline, SourceSchema, Target};

const SOURCES: &[(&str, &str)] = &[
    ("raw", "orders"),
    ("raw", "customers"),
    ("raw", "locations"),
    ("raw", "shipments"),
    ("raw", "carriers"),
];

struct Spec<'a> {
    dataset: &'a str,
    name: &'a str,
    sql: String,
    tags: &'a [&'a str],
    path: Option<&'a str>,
}

fn m<'a>(dataset: &'a str, name: &'a str, sql: impl Into<String>) -> Spec<'a> {
    Spec {
        dataset,
        name,
        sql: sql.into(),
        tags: &[],
        path: None,
    }
}

fn pipeline(specs: Vec<Spec<'_>>) -> Pipeline {
    let models: Vec<Model> = specs
        .into_iter()
        .map(|s| {
            let mut model = Model::new(
                Target::new("proj", s.dataset, s.name),
                ModelKind::Table,
                s.sql,
            );
            model.tags = s.tags.iter().map(|t| t.to_string()).collect();
            model.path = s.path.map(str::to_string);
            model
        })
        .collect();
    let sources: Vec<Target> = SOURCES
        .iter()
        .map(|(d, n)| Target::new("proj", *d, *n))
        .collect();
    Pipeline::new(models, sources, SourceSchema::new())
}

fn score(p: &Pipeline) -> UntangleReport {
    score_pipeline(p, &UntangleOptions::default())
}

fn model<'a>(report: &'a UntangleReport, key: &str) -> &'a ModelScore {
    report
        .models
        .iter()
        .find(|m| m.model == key)
        .unwrap_or_else(|| panic!("no model {key} in {:#?}", report.models))
}

// ------------------------------------------------------------------ fixtures

const REVENUE_BODY: &str = "SELECT c.id AS customer_id, c.segment, \
    SUM(CASE WHEN o.status = 'paid' THEN o.amount ELSE 0 END) AS paid_amount, \
    SUM(CASE WHEN o.status = 'refunded' THEN o.amount ELSE 0 END) AS refunded_amount, \
    COUNT(DISTINCT o.id) AS orders, \
    ROW_NUMBER() OVER (PARTITION BY c.segment ORDER BY SUM(o.amount) DESC) AS segment_rank \
    FROM `proj.raw.orders` AS o \
    JOIN `proj.raw.customers` AS c ON o.customer_id = c.id \
    LEFT JOIN `proj.raw.locations` AS l ON c.location_id = l.id \
    WHERE o.amount > 0 AND o.status IS NOT NULL AND c.active AND l.country = 'NZ' \
    GROUP BY c.id, c.segment";

const DELAY_BODY: &str = "SELECT s.customer_id, \
    AVG(CASE WHEN s.delivered_at > s.promised_at THEN 1 ELSE 0 END) AS late_share, \
    MAX(CASE WHEN k.kind = 'express' THEN s.cost END) AS max_express_cost, \
    COUNT(*) AS shipments, \
    RANK() OVER (ORDER BY COUNT(*) DESC) AS volume_rank \
    FROM `proj.raw.shipments` AS s \
    JOIN `proj.raw.carriers` AS k ON s.carrier_id = k.id \
    LEFT JOIN `proj.raw.locations` AS l ON s.location_id = l.id \
    WHERE s.cost > 0 AND s.status <> 'void' AND l.region IS NOT NULL OR s.priority \
    GROUP BY s.customer_id";

const SUMMARY_TAIL: &str = "SELECT r.customer_id, r.segment, r.paid_amount, d.late_share \
    FROM revenue AS r JOIN delays AS d ON r.customer_id = d.customer_id \
    WHERE r.paid_amount > 100 AND d.shipments > 2";

fn modular() -> Pipeline {
    pipeline(vec![
        m("core", "int_customer_revenue", REVENUE_BODY),
        m("core", "int_customer_delays", DELAY_BODY),
        m(
            "mart",
            "rpt_customer_summary",
            SUMMARY_TAIL
                .replace("revenue AS r", "`proj.core.int_customer_revenue` AS r")
                .replace("delays AS d", "`proj.core.int_customer_delays` AS d"),
        ),
    ])
}

fn god_query() -> Pipeline {
    pipeline(vec![m(
        "mart",
        "rpt_customer_summary",
        format!("WITH revenue AS ({REVENUE_BODY}), delays AS ({DELAY_BODY}) {SUMMARY_TAIL}"),
    )])
}

// ------------------------------------------------------------------ complexity and wrappers

#[test]
fn inlining_medium_models_into_one_query_scores_worse() {
    let modular = score(&modular());
    let god = score(&god_query());
    assert!(
        god.total_score > modular.total_score,
        "god {} vs modular {}",
        god.total_score,
        modular.total_score
    );
    // The complexity curve alone already punishes the merge, overhead saved included.
    assert!(
        god.components.complexity + god.components.table_overhead
            > modular.components.complexity + modular.components.table_overhead
    );
    let summary = model(&god, "proj.mart.rpt_customer_summary");
    assert!(summary.excess_complexity > 0.0);
    assert_eq!(god.top_offenders[0].model, "proj.mart.rpt_customer_summary");
    assert_eq!(god.top_offenders[0].dominant_component, "complexity");
    assert!(god.unknown.is_empty(), "{:?}", god.unknown);
}

#[test]
fn dropping_a_reshape_only_wrapper_scores_better() {
    let with_wrapper = pipeline(vec![
        m("core", "int_customer_revenue", REVENUE_BODY),
        m(
            "core",
            "int_customer_revenue_renamed",
            "SELECT customer_id AS customer_key, segment AS customer_segment, \
             CAST(paid_amount AS NUMERIC) AS paid FROM `proj.core.int_customer_revenue`",
        ),
        m(
            "mart",
            "rpt_paid",
            "SELECT customer_segment, SUM(paid) AS paid FROM `proj.core.int_customer_revenue_renamed` \
             GROUP BY customer_segment",
        ),
    ]);
    let without_wrapper = pipeline(vec![
        m("core", "int_customer_revenue", REVENUE_BODY),
        m(
            "mart",
            "rpt_paid",
            "SELECT segment AS customer_segment, SUM(CAST(paid_amount AS NUMERIC)) AS paid \
             FROM `proj.core.int_customer_revenue` GROUP BY segment",
        ),
    ]);
    let before = score(&with_wrapper);
    let after = score(&without_wrapper);
    let wrapper = model(&before, "proj.core.int_customer_revenue_renamed");
    assert!(wrapper.reshape_only && wrapper.wraps_model, "{wrapper:#?}");
    assert_eq!(wrapper.components.wrapper_tax, 3.0);
    assert_eq!(before.metrics.reshape_only_wrappers, 1);
    assert!(after.total_score < before.total_score);
    let diff = diff_untangle(&before, &after);
    assert_eq!(diff.verdict, Verdict::Improved);
    assert_eq!(diff.removed_models.len(), 1);
    assert_eq!(diff.components["wrapper_tax"].delta, -3.0);
}

#[test]
fn staging_over_sources_is_not_a_wrapper() {
    let p = pipeline(vec![m(
        "staging",
        "stg_orders",
        "SELECT id AS order_id, CAST(amount AS NUMERIC) AS amount FROM `proj.raw.orders`",
    )]);
    let report = score(&p);
    let stg = model(&report, "proj.staging.stg_orders");
    assert!(stg.reshape_only);
    assert!(!stg.wraps_model);
    assert_eq!(stg.components.wrapper_tax, 0.0);
    assert_eq!(stg.layer, Layer::Staging);
}

// ------------------------------------------------------------------ duplicated logic

const REGION_CASE: &str = "CASE l.code WHEN 'N' THEN 'north' WHEN 'S' THEN 'south' \
    WHEN 'E' THEN 'east' WHEN 'W' THEN 'west' ELSE 'other' END";
const ENRICHED_JOIN: &str = "FROM `proj.raw.orders` AS o \
    JOIN `proj.raw.customers` AS c ON o.customer_id = c.id \
    JOIN `proj.raw.locations` AS l ON c.location_id = l.id";

fn duplicated() -> Pipeline {
    pipeline(vec![
        m(
            "mart",
            "rpt_revenue_by_region",
            format!(
                "SELECT {REGION_CASE} AS region, SUM(o.amount) AS revenue {ENRICHED_JOIN} \
                 GROUP BY 1"
            ),
        ),
        m(
            "mart",
            "rpt_shipped_by_region",
            format!(
                "SELECT {REGION_CASE} AS region, COUNT(DISTINCT o.id) AS shipped {ENRICHED_JOIN} \
                 WHERE o.status = 'shipped' GROUP BY 1"
            ),
        ),
    ])
}

fn deduplicated() -> Pipeline {
    pipeline(vec![
        m(
            "core",
            "int_orders_enriched",
            format!(
                "SELECT o.id AS order_id, o.amount, o.status, {REGION_CASE} AS region \
                 {ENRICHED_JOIN}"
            ),
        ),
        m(
            "mart",
            "rpt_revenue_by_region",
            "SELECT region, SUM(amount) AS revenue FROM `proj.core.int_orders_enriched` GROUP BY 1",
        ),
        m(
            "mart",
            "rpt_shipped_by_region",
            "SELECT region, COUNT(DISTINCT order_id) AS shipped \
             FROM `proj.core.int_orders_enriched` WHERE status = 'shipped' GROUP BY 1",
        ),
    ])
}

#[test]
fn extracting_repeated_case_and_join_logic_lowers_the_score() {
    let before = score(&duplicated());
    let after = score(&deduplicated());
    assert!(
        before.duplication.repeated_case_ladders > 0.0,
        "{:#?}",
        before.duplication
    );
    assert!(
        before.duplication.repeated_join_shapes > 0.0,
        "{:#?}",
        before.duplication
    );
    assert_eq!(
        after.components.duplicated_logic, 0.0,
        "{:#?}",
        after.consolidation_targets
    );
    assert!(after.total_score < before.total_score);

    let kinds: Vec<&str> = before
        .consolidation_targets
        .iter()
        .map(|t| t.kind.as_str())
        .collect();
    assert!(
        kinds.contains(&"case_ladder") && kinds.contains(&"join_shape"),
        "{kinds:?}"
    );
    let join = before
        .consolidation_targets
        .iter()
        .find(|t| t.kind == "join_shape")
        .unwrap();
    assert_eq!(join.size, 3);
    assert_eq!(join.copies, 2);
    assert_eq!(
        join.models,
        vec![
            "proj.mart.rpt_revenue_by_region".to_string(),
            "proj.mart.rpt_shipped_by_region".to_string()
        ]
    );
    // The targets are sorted by what consolidating them saves.
    let saved: Vec<f64> = before
        .consolidation_targets
        .iter()
        .map(|t| t.reducible_score)
        .collect();
    assert!(saved.windows(2).all(|w| w[0] >= w[1]), "{saved:?}");

    let diff = diff_untangle(&before, &after);
    assert_eq!(diff.verdict, Verdict::Improved);
    assert!(diff.duplication["repeated_case_ladders"].delta < 0.0);
    assert!(diff.duplication["repeated_join_shapes"].delta < 0.0);
    assert_eq!(diff.added_models.len(), 1);
    assert_eq!(diff.added_models[0].model, "proj.core.int_orders_enriched");
    assert_eq!(diff.improved_models.len(), 2);
    assert!(!diff.options_changed);
}

#[test]
fn exact_duplicate_selects_are_charged_and_shared() {
    let body = "SELECT o.customer_id, SUM(o.amount) AS total, COUNT(*) AS n \
        FROM `proj.raw.orders` AS o WHERE o.status = 'paid' AND o.amount > 0 GROUP BY o.customer_id";
    let p = pipeline(vec![
        m(
            "mart",
            "rpt_a",
            format!("SELECT customer_id, total FROM ({body}) AS x"),
        ),
        m(
            "mart",
            "rpt_b",
            format!("SELECT customer_id, n FROM ({body}) AS y"),
        ),
    ]);
    let report = score(&p);
    assert!(
        report.duplication.exact_duplicates > 0.0,
        "{:#?}",
        report.duplication
    );
    let target = report
        .consolidation_targets
        .iter()
        .find(|t| t.kind == "exact_duplicate")
        .expect("an exact duplicate target");
    assert_eq!(target.copies, 2);
    // Shared evenly between the two holders.
    assert_eq!(
        model(&report, "proj.mart.rpt_a")
            .duplication
            .exact_duplicates,
        model(&report, "proj.mart.rpt_b")
            .duplication
            .exact_duplicates
    );
}

#[test]
fn a_source_scanned_by_many_models_is_charged() {
    let p = pipeline(vec![
        m(
            "mart",
            "rpt_a",
            "SELECT id FROM `proj.raw.orders` WHERE amount > 1",
        ),
        m(
            "mart",
            "rpt_b",
            "SELECT customer_id FROM `proj.raw.orders` WHERE amount > 2",
        ),
        m(
            "mart",
            "rpt_c",
            "SELECT status FROM `proj.raw.orders` WHERE amount > 3",
        ),
    ]);
    let report = score(&p);
    assert_eq!(report.metrics.repeated_source_scans, 1);
    assert_eq!(report.duplication.repeated_source_scans, 1.0);
    let target = report
        .consolidation_targets
        .iter()
        .find(|t| t.kind == "source_scan")
        .unwrap();
    assert_eq!(target.id, "proj.raw.orders");
}

// ------------------------------------------------------------------ generated models

#[test]
fn marking_a_reporting_mart_generated_lowers_the_score() {
    let p = duplicated();
    let hand = score(&p);
    let by_table = score_pipeline(
        &p,
        &UntangleOptions {
            generated: GeneratedModels {
                tables: vec!["mart.rpt_revenue_by_region".into()],
                ..GeneratedModels::default()
            },
            ..UntangleOptions::default()
        },
    );
    assert!(by_table.total_score < hand.total_score);
    let cube = model(&by_table, "proj.mart.rpt_revenue_by_region");
    assert_eq!(cube.maintenance, Maintenance::Generated);
    assert_eq!(cube.generated_by.as_deref(), Some("table"));
    assert_eq!(cube.multiplier, 0.05);
    assert_eq!(by_table.metrics.generated_models, 1);
    let diff = diff_untangle(&hand, &by_table);
    // Different options: the diff says so.
    assert!(diff.options_changed);
    assert_eq!(diff.verdict, Verdict::Improved);
}

#[test]
fn generated_by_tag_and_path_pattern() {
    let specs = || {
        vec![
            Spec {
                tags: &["cube"],
                ..m(
                    "mart",
                    "rpt_a",
                    format!("SELECT {REGION_CASE} AS region {ENRICHED_JOIN}"),
                )
            },
            Spec {
                path: Some("definitions/cubes/rpt_b.sqlx"),
                ..m(
                    "mart",
                    "rpt_b",
                    format!("SELECT {REGION_CASE} AS r, o.id {ENRICHED_JOIN}"),
                )
            },
        ]
    };
    let hand = score(&pipeline(specs()));
    let options = UntangleOptions {
        generated: GeneratedModels {
            tags: vec!["cube".into()],
            path_patterns: vec!["definitions/*/rpt_*.sqlx".into()],
            tables: Vec::new(),
        },
        ..UntangleOptions::default()
    };
    let generated = score_pipeline(&pipeline(specs()), &options);
    assert_eq!(
        model(&generated, "proj.mart.rpt_a").generated_by.as_deref(),
        Some("tag")
    );
    assert_eq!(
        model(&generated, "proj.mart.rpt_b").generated_by.as_deref(),
        Some("path")
    );
    assert!(generated.total_score < hand.total_score);
    // Duplicated logic between two generated models is cheap too.
    assert!(generated.components.duplicated_logic < hand.components.duplicated_logic);
}

// ------------------------------------------------------------------ tangle

#[test]
fn mart_on_mart_and_diamonds_are_penalized() {
    let p =
        pipeline(vec![
        m("staging", "stg_orders", "SELECT id, customer_id, amount, status FROM `proj.raw.orders`"),
        m(
            "core",
            "int_paid",
            "SELECT id, customer_id, amount FROM `proj.staging.stg_orders` WHERE status = 'paid'",
        ),
        m(
            "core",
            "int_open",
            "SELECT id, customer_id, amount FROM `proj.staging.stg_orders` WHERE status = 'open'",
        ),
        m(
            "mart",
            "rpt_balance",
            "SELECT p.customer_id, SUM(p.amount) - SUM(o.amount) AS balance \
             FROM `proj.core.int_paid` AS p JOIN `proj.core.int_open` AS o \
             ON p.customer_id = o.customer_id GROUP BY p.customer_id",
        ),
        m(
            "mart",
            "rpt_top_balance",
            "SELECT customer_id FROM `proj.mart.rpt_balance` WHERE balance > 1000",
        ),
    ]);
    let report = score(&p);
    assert_eq!(report.layer_violations.len(), 1);
    let v = &report.layer_violations[0];
    assert_eq!(v.kind, "mart_on_mart");
    assert_eq!(v.model, "proj.mart.rpt_top_balance");
    assert_eq!(report.tangle.layer_violations, 4.0);

    // stg_orders reaches rpt_balance through both core models, filtered differently; the raw
    // source below it is not counted again.
    assert_eq!(report.diamonds.len(), 1, "{:#?}", report.diamonds);
    let d = &report.diamonds[0];
    assert_eq!(d.model, "proj.mart.rpt_balance");
    assert_eq!(d.ancestor, "proj.staging.stg_orders");
    assert!(d.filtered);
    assert_eq!(report.tangle.diamonds, 3.0);
    assert_eq!(model(&report, "proj.mart.rpt_top_balance").depth, 4);
    assert_eq!(report.tangle.excess_depth, 0.0);

    let strict = score_pipeline(
        &p,
        &UntangleOptions {
            tangle: TangleWeights {
                max_clean_depth: 2,
                ..TangleWeights::default()
            },
            ..UntangleOptions::default()
        },
    );
    // rpt_balance is 3 deep, rpt_top_balance 4: 1 + 2 levels over.
    assert_eq!(strict.tangle.excess_depth, 6.0);
}

#[test]
fn explicit_layer_rules_override_conventions() {
    let p = pipeline(vec![
        m(
            "reporting",
            "orders_wide",
            "SELECT id, amount FROM `proj.raw.orders`",
        ),
        m(
            "reporting",
            "orders_top",
            "SELECT id FROM `proj.reporting.orders_wide` WHERE amount > 9",
        ),
    ]);
    let report = score(&p);
    assert_eq!(
        model(&report, "proj.reporting.orders_wide").layer,
        Layer::Mart
    );
    assert_eq!(report.layer_violations.len(), 1);
    let mut options = UntangleOptions::default();
    options
        .layers
        .tables
        .insert("proj.reporting.orders_wide".into(), Layer::Core);
    let report = score_pipeline(&p, &options);
    assert_eq!(
        model(&report, "proj.reporting.orders_wide").layer,
        Layer::Core
    );
    assert!(report.layer_violations.is_empty());
    options.layers = LayerRules {
        conventions: false,
        ..LayerRules::default()
    };
    let report = score_pipeline(&p, &options);
    assert_eq!(
        model(&report, "proj.reporting.orders_wide").layer,
        Layer::Unclassified
    );
}

#[test]
fn unreadable_models_are_listed_and_charged() {
    let p = pipeline(vec![
        m("core", "int_ok", "SELECT id FROM `proj.raw.orders`"),
        m("core", "int_broken", "SELECT FROM WHERE ((("),
    ]);
    let report = score(&p);
    assert_eq!(
        report.unknown,
        vec![UnknownModel {
            model: "proj.core.int_broken".into(),
            reason: "unparsed_model".into()
        }]
    );
    let broken = model(&report, "proj.core.int_broken");
    assert!(broken.structural_complexity.is_none());
    assert_eq!(broken.components.unknown, 10.0);
    assert_eq!(report.metrics.unknown_models, 1);
    // No SQL text in the report.
    let json = serde_json::to_string(&report).unwrap();
    assert!(!json.contains("WHERE ((("));
}

// ------------------------------------------------------------------ diff

#[test]
fn diff_of_a_report_with_itself_is_unchanged() {
    let report = score(&duplicated());
    let diff = diff_untangle(&report, &report);
    assert_eq!(diff.verdict, Verdict::Unchanged);
    assert_eq!(diff.total.delta, 0.0);
    assert!(diff.improved_models.is_empty() && diff.regressed_models.is_empty());
    assert!(diff.components.values().all(|d| d.delta == 0.0));
    let back = diff_untangle(&score(&deduplicated()), &report);
    assert_eq!(back.verdict, Verdict::Regressed);
    assert_eq!(back.regressed_models.len(), 2);
    assert!(back.regressed_models[0].delta >= back.regressed_models[1].delta);
    assert!(!back.regressed_models[0].changed_components.is_empty());
}

// ------------------------------------------------------------------ usage

/// `stg_orders` feeds `int_paid` and `int_open`, which `rpt_balance` joins (a diamond);
/// `rpt_paid_by_customer` reads `int_paid` and the customers source.
fn usage_pipeline() -> Pipeline {
    pipeline(vec![
        m(
            "staging",
            "stg_orders",
            "SELECT id, customer_id, amount, status FROM `proj.raw.orders`",
        ),
        m(
            "core",
            "int_paid",
            "SELECT id, customer_id, amount FROM `proj.staging.stg_orders` WHERE status = 'paid'",
        ),
        m(
            "core",
            "int_open",
            "SELECT id, customer_id, amount FROM `proj.staging.stg_orders` WHERE status = 'open'",
        ),
        m(
            "mart",
            "rpt_balance",
            "SELECT p.customer_id, SUM(p.amount) - SUM(o.amount) AS balance \
             FROM `proj.core.int_paid` AS p JOIN `proj.core.int_open` AS o \
             ON p.customer_id = o.customer_id GROUP BY p.customer_id",
        ),
        m(
            "mart",
            "rpt_paid_by_customer",
            "SELECT c.name, SUM(p.amount) AS paid FROM `proj.core.int_paid` AS p \
             JOIN `proj.raw.customers` AS c ON p.customer_id = c.id GROUP BY c.name",
        ),
        m(
            "mart",
            "rpt_unused",
            "SELECT id FROM `proj.core.int_open` WHERE amount > 5",
        ),
    ])
}

const USAGE_CSV: &str =
    "\u{feff}Table_Name,query_count,report_views,dashboard_views,refresh_cadence,tags,owner\n\
mart.rpt_balance,10,4,,daily,finance;exec,someone\n\
proj.mart.rpt_paid_by_customer,6,0,2,hourly,finance,someone\n\
core.int_paid,1,,,,,\n\
mart.rpt_balance,5,0,1,daily,ops,someone\n\
no_such_table,99,,,,,\n";

const USAGE_JSON: &str = r#"[
  {"table_name": "mart.rpt_balance", "query_count": 10, "report_views": 4, "refresh_cadence": "daily", "tags": ["finance", "exec"]},
  {"table_name": "proj.mart.rpt_paid_by_customer", "query_count": "6", "dashboard_views": 2, "refresh_cadence": "hourly", "tags": "finance"},
  {"table": "core.int_paid", "queries": 1, "report_views": null},
  {"table_name": "mart.rpt_balance", "query_count": 5, "dashboard_views": 1.0, "cadence": "daily", "tags": "ops"},
  {"table_name": "no_such_table", "query_count": 99, "owner": "ignored"}
]"#;

fn usage_of<'a>(rollup: &'a UsageRollup, table: &str) -> &'a TableUsage {
    rollup.tables.iter().find(|t| t.table == table).unwrap()
}

#[test]
fn csv_and_json_usage_parse_to_the_same_table() {
    let csv = parse_usage_csv(USAGE_CSV).unwrap();
    let json = parse_usage_json(USAGE_JSON).unwrap();
    assert_eq!(csv, json);
    let balance = &csv.records["mart.rpt_balance"];
    assert_eq!(
        balance.counts,
        UsageCounts {
            query_count: 15,
            report_views: 4,
            dashboard_views: 1
        }
    );
    assert_eq!(balance.tags, vec!["exec", "finance", "ops"]);
    assert_eq!(balance.refresh_cadence.as_deref(), Some("daily"));
    // The map form reads the same.
    let map = parse_usage_json(
        r#"{"mart.rpt_balance": {"query_count": 15, "report_views": 4, "dashboard_views": 1}}"#,
    )
    .unwrap();
    assert_eq!(map.records["mart.rpt_balance"].counts, balance.counts);
    let wrapped =
        parse_usage_json(r#"{"tables": [{"table_name": "t", "query_count": 1}]}"#).unwrap();
    assert_eq!(wrapped.records["t"].counts.query_count, 1);
}

#[test]
fn usage_errors_name_rows_and_columns() {
    assert_eq!(
        parse_usage_csv("name,query_count\nt,1\n").unwrap_err(),
        UsageError::MissingTableColumn
    );
    assert_eq!(
        parse_usage_csv("table_name,query_count\nt,1\nu,-2\n").unwrap_err(),
        UsageError::BadCount {
            row: 2,
            column: "query_count".into()
        }
    );
    assert_eq!(
        parse_usage_csv("table_name,refresh_cadence\nt,daily\nt,weekly\n").unwrap_err(),
        UsageError::ConflictingCadence { row: 2 }
    );
    assert_eq!(
        parse_usage_csv("table_name,query_count\n,3\n").unwrap_err(),
        UsageError::MissingTableName { row: 1 }
    );
    assert!(matches!(
        parse_usage_csv("table_name,query_count\nt,1,extra\n").unwrap_err(),
        UsageError::Csv { row: 1 }
    ));
    assert_eq!(parse_usage_json("42").unwrap_err(), UsageError::JsonShape);
    assert!(matches!(
        parse_usage_json("[{").unwrap_err(),
        UsageError::Json { line: 1, .. }
    ));
    assert_eq!(
        parse_usage_json(r#"[{"table_name": "t", "query_count": 1.5}]"#).unwrap_err(),
        UsageError::BadCount {
            row: 1,
            column: "query_count".into()
        }
    );
}

#[test]
fn usage_propagates_upstream_once_per_distinct_consumer() {
    let p = usage_pipeline();
    let usage = parse_usage_csv(USAGE_CSV).unwrap();
    let rollup = propagate_usage(&p, &usage, &UsageOptions::default());
    assert_eq!(rollup.unmatched, vec!["no_such_table".to_string()]);
    assert!(rollup.cyclic.is_empty());

    let paid = usage_of(&rollup, "proj.core.int_paid");
    assert_eq!(paid.direct.query_count, 1);
    // rpt_balance (15) and rpt_paid_by_customer (6).
    assert_eq!(paid.transitive_downstream.query_count, 21.0);
    assert_eq!(paid.downstream_consumers, 2);

    // rpt_balance reaches stg_orders through int_paid and int_open, but counts once:
    // 15 + 6 + 1 (int_paid itself), not 15 twice.
    let stg = usage_of(&rollup, "proj.staging.stg_orders");
    assert_eq!(stg.direct, UsageCounts::default());
    assert_eq!(stg.transitive_downstream.query_count, 22.0);
    assert_eq!(stg.transitive_downstream.report_views, 4.0);
    assert_eq!(stg.transitive_downstream.dashboard_views, 3.0);
    assert_eq!(stg.downstream_consumers, 5);
    assert_eq!(stg.used_downstream_consumers, 3);
    assert_eq!(stg.demand, 29.0);
    // The undeclared-free source below it sees the same set.
    let raw = usage_of(&rollup, "proj.raw.orders");
    assert_eq!(raw.node, "source");
    assert_eq!(raw.transitive_downstream, stg.transitive_downstream);
    let customers = usage_of(&rollup, "proj.raw.customers");
    assert_eq!(customers.transitive_downstream.query_count, 6.0);

    let balance = usage_of(&rollup, "proj.mart.rpt_balance");
    assert_eq!(balance.refresh_cadences, vec!["daily"]);
    assert_eq!(balance.tags, vec!["exec", "finance", "ops"]);
    assert_eq!(balance.downstream_consumers, 0);
}

#[test]
fn split_attribution_conserves_each_consumers_usage() {
    let p = usage_pipeline();
    let usage = parse_usage_json(USAGE_JSON).unwrap();
    let rollup = propagate_usage(
        &p,
        &usage,
        &UsageOptions {
            attribution: Attribution::SplitAmongParents,
            ..UsageOptions::default()
        },
    );
    assert_eq!(rollup.attribution, Attribution::SplitAmongParents);
    // rpt_paid_by_customer splits 6 between int_paid and customers.
    assert_eq!(
        usage_of(&rollup, "proj.raw.customers")
            .transitive_downstream
            .query_count,
        3.0
    );
    // int_paid: half of rpt_balance (7.5) and half of rpt_paid_by_customer (3).
    let paid = usage_of(&rollup, "proj.core.int_paid");
    assert_eq!(paid.transitive_downstream.query_count, 10.5);
    // Everything that does not go to customers ends at orders: 15 + 6 + 1 - 3.
    let raw = usage_of(&rollup, "proj.raw.orders");
    assert_eq!(raw.transitive_downstream.query_count, 19.0);
    assert_eq!(
        usage_of(&rollup, "proj.staging.stg_orders")
            .transitive_downstream
            .query_count,
        19.0
    );
}

#[test]
fn usage_propagation_survives_cycles() {
    let p = pipeline(vec![
        m("core", "a", "SELECT x FROM `proj.core.b`"),
        m(
            "core",
            "b",
            "SELECT x FROM `proj.core.a` UNION ALL SELECT id FROM `proj.raw.orders`",
        ),
        m("mart", "rpt", "SELECT x FROM `proj.core.a`"),
    ]);
    let usage =
        parse_usage_json(r#"{"mart.rpt": {"query_count": 7}, "core.b": {"query_count": 1}}"#)
            .unwrap();
    for attribution in [
        Attribution::DistinctConsumers,
        Attribution::SplitAmongParents,
    ] {
        let rollup = propagate_usage(
            &p,
            &usage,
            &UsageOptions {
                attribution,
                ..UsageOptions::default()
            },
        );
        assert_eq!(rollup.cyclic, vec!["proj.core.a", "proj.core.b"]);
        let raw = usage_of(&rollup, "proj.raw.orders");
        assert!(
            raw.transitive_downstream.query_count > 0.0,
            "{attribution:?}"
        );
        let a = usage_of(&rollup, "proj.core.a");
        // a's distinct consumers: b and rpt (never itself).
        if attribution == Attribution::DistinctConsumers {
            assert_eq!(a.transitive_downstream.query_count, 8.0);
            assert_eq!(raw.transitive_downstream.query_count, 8.0);
        }
    }
    let report = score_pipeline(
        &p,
        &UntangleOptions {
            usage: Some(usage),
            ..UntangleOptions::default()
        },
    );
    assert!(report.unknown.iter().any(|u| u.reason == "on_cycle"));
}

#[test]
fn usage_feeds_the_report() {
    let p = usage_pipeline();
    let usage = parse_usage_csv(USAGE_CSV).unwrap();
    let plain = score(&p);
    let report = score_pipeline(
        &p,
        &UntangleOptions {
            usage: Some(usage.clone()),
            ..UntangleOptions::default()
        },
    );
    assert_eq!(plain.total_score, report.total_score);
    assert_eq!(plain.options_digest, report.options_digest);
    assert!(plain.usage_weighted_score.is_none());
    let weighted = report.usage_weighted_score.unwrap();
    assert!(weighted > report.total_score);
    assert_eq!(
        report.zero_usage_candidates,
        vec!["proj.mart.rpt_unused".to_string()]
    );
    assert_eq!(
        model(&report, "proj.mart.rpt_unused").usage_weight,
        Some(1.0)
    );
    assert!(
        model(&report, "proj.staging.stg_orders")
            .usage_weight
            .unwrap()
            > 1.0
    );
    assert!(report.usage.as_ref().unwrap().unmatched == vec!["no_such_table".to_string()]);
    // A diff between two usage-weighted reports carries the weighted delta.
    let diff = diff_untangle(&report, &report);
    assert_eq!(diff.usage_weighted.unwrap().delta, 0.0);
}

// ------------------------------------------------------------------ determinism

#[test]
fn json_is_byte_for_byte_deterministic() {
    let usage = parse_usage_csv(USAGE_CSV).unwrap();
    let options = UntangleOptions {
        usage: Some(usage),
        ..UntangleOptions::default()
    };
    let forward = usage_pipeline();
    let mut specs: Vec<(String, String)> = forward
        .models
        .iter()
        .map(|(k, m)| (k.clone(), m.sql.clone()))
        .collect();
    specs.reverse();
    let backward = pipeline(
        specs
            .iter()
            .map(|(k, sql)| {
                let parts: Vec<&str> = k.split('.').collect();
                m(parts[1], parts[2], sql.clone())
            })
            .collect(),
    );
    let a = serde_json::to_string(&score_pipeline(&forward, &options)).unwrap();
    let b = serde_json::to_string(&score_pipeline(&forward, &options)).unwrap();
    let c = serde_json::to_string(&score_pipeline(&backward, &options)).unwrap();
    assert_eq!(a, b);
    assert_eq!(a, c);
    // And it round-trips.
    let back: UntangleReport = serde_json::from_str(&a).unwrap();
    assert_eq!(serde_json::to_string(&back).unwrap(), a);
    let diff = diff_untangle(&back, &score(&duplicated()));
    let d1 = serde_json::to_string(&diff).unwrap();
    let d2 = serde_json::to_string(&diff_untangle(&back, &score(&duplicated()))).unwrap();
    assert_eq!(d1, d2);
    // Options read from JSON with every field optional.
    let parsed: UntangleOptions = serde_json::from_str(r#"{"wrapper_tax": 5.0}"#).unwrap();
    assert_eq!(parsed.wrapper_tax, 5.0);
    assert_eq!(parsed.generated_multiplier, 0.05);
}

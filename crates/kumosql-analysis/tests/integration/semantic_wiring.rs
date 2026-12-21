//! Integration tests for Malloy metric lowering, typed FD/stand-in contract hooks,
//! and offline semantic coverage using generic `shop.*` fixtures.

use super::common::schema;

use std::collections::{BTreeMap, BTreeSet};

use kumosql_analysis::metrics::{
    lower_malloy_measures_for_pipeline, metric_consistency_with_malloy, AggregateFunction,
    DifferenceKind, MetricConsistencyOptions, MetricId,
};
use kumosql_analysis::semantic_contracts::{
    check_pick_fd_ties, check_stand_in_compliance, entity_fds_to_prover_schema,
    entity_fds_to_table_facts, ConsumerComplianceStatus,
};
use kumosql_analysis::semantic_coverage::{
    compute_semantic_coverage, load_coverage_profile_json, CatalogDashboardRef, OutputSpecRef,
    SemanticCatalogSnapshot, SemanticCoverageInput,
};
use kumosql_contracts::fd::FdContract;
use kumosql_contracts::stand_in::StandInContract;
use kumosql_pipeline::malloy::read_malloy;
use kumosql_pipeline::{Model, ModelKind, Pipeline, Target};
use kumosql_prover::schema::{ProverSchema, TableSchema};

fn shop_pipeline() -> Pipeline {
    let models = vec![
        Model::new(
            Target::new("shop", "mart", "order_revenue"),
            ModelKind::Table,
            // Deliberately omits `WHERE status = 'paid'` to diverge from Malloy `orders.revenue`.
            "SELECT customer_id, SUM(amount) AS revenue FROM shop.raw.orders GROUP BY customer_id",
        ),
        Model::new(
            Target::new("shop", "mart", "order_counts"),
            ModelKind::Table,
            "SELECT customer_id, COUNT(DISTINCT order_id) AS order_count FROM shop.raw.orders GROUP BY customer_id",
        ),
        Model::new(
            Target::new("shop", "mart", "compliant_reader"),
            ModelKind::View,
            "SELECT order_id, amount FROM shop.raw.orders_v1",
        ),
        Model::new(
            Target::new("shop", "mart", "unmapped_reader"),
            ModelKind::View,
            "SELECT order_id, amount, legacy_note FROM shop.raw.orders_v1",
        ),
        Model::new(
            Target::new("shop", "mart", "star_reader"),
            ModelKind::View,
            "SELECT * FROM shop.raw.orders_v1",
        ),
    ];
    let sources = vec![
        Target::new("shop", "raw", "orders"),
        Target::new("shop", "raw", "orders_v1"),
        Target::new("shop", "raw", "customers"),
    ];
    let src_schema = schema(&[
        (
            "shop.raw.orders",
            &[
                ("order_id", "INT64"),
                ("customer_id", "INT64"),
                ("amount", "FLOAT64"),
                ("refund_amount", "FLOAT64"),
                ("status", "STRING"),
            ],
        ),
        (
            "shop.raw.orders_v1",
            &[
                ("order_id", "INT64"),
                ("amount", "FLOAT64"),
                ("legacy_note", "STRING"),
            ],
        ),
        (
            "shop.raw.customers",
            &[("customer_id", "INT64"), ("region", "STRING")],
        ),
    ]);
    Pipeline::new(models, sources, src_schema)
}

#[test]
fn malloy_measures_lower_and_detect_sqlx_divergence_in_consistency() {
    let pipeline = shop_pipeline();
    let malloy_src = r#"
        source: orders is bigquery.table('raw.orders') extend {
          primary_key: order_id
          where: status = 'paid'
          measure: revenue is amount.sum()
          measure: order_count is order_id.count_distinct()
          measure: avg_amount is amount.avg()
          measure: refund_rate is (refund_amount.sum() / amount.sum()) * 100
          measure: paid_order_count is count() { where: status = 'paid' }
        }
        export { orders }
    "#;
    let parsed = read_malloy(malloy_src, &BTreeMap::new());
    let lowered = lower_malloy_measures_for_pipeline(&parsed, &pipeline, "semantic/orders.malloy");

    assert_eq!(lowered.len(), 5);
    let rev = lowered.iter().find(|m| m.name == "revenue").unwrap();
    assert_eq!(rev.origin, "malloy");
    assert!(rev.canonical_source);
    assert_eq!(rev.source_table.as_deref(), Some("shop.raw.orders"));
    assert_eq!(
        rev.definition.aggregate.as_ref().unwrap().function,
        AggregateFunction::Sum
    );
    assert!(!rev.definition.row_scope.is_empty());
    assert!(rev.definition.row_scope[0]
        .predicate
        .contains("col:shop.raw.orders.status"));

    let oc = lowered.iter().find(|m| m.name == "order_count").unwrap();
    assert_eq!(
        oc.definition.aggregate.as_ref().unwrap().function,
        AggregateFunction::Count
    );
    assert!(oc.definition.aggregate.as_ref().unwrap().distinct);

    let avg = lowered.iter().find(|m| m.name == "avg_amount").unwrap();
    assert_eq!(
        avg.definition.aggregate.as_ref().unwrap().function,
        AggregateFunction::Avg
    );

    let rr = lowered.iter().find(|m| m.name == "refund_rate").unwrap();
    assert!(rr.definition.ratio.is_some());
    assert_eq!(rr.definition.scale.multiplier, "100");

    let poc = lowered
        .iter()
        .find(|m| m.name == "paid_order_count")
        .unwrap();
    assert!(poc.definition.conditional.is_some());

    // Run metric_consistency_with_malloy: `order_revenue.revenue` omits `status = 'paid'`,
    // so Malloy `orders.revenue` and SQLX `order_revenue.revenue` must cluster and diverge.
    let report =
        metric_consistency_with_malloy(&pipeline, &parsed, &MetricConsistencyOptions::default());
    let rev_cluster = report
        .clusters
        .iter()
        .find(|c| {
            c.members.iter().any(|m| {
                matches!(&m.id, MetricId::External { asset, container, field }
                    if asset == "malloy" && container == "orders" && field == "revenue")
            }) && c.members.iter().any(|m| {
                matches!(&m.id, MetricId::Column { model, column }
                    if model == "shop.mart.order_revenue" && column == "revenue")
            })
        })
        .expect("expected Malloy orders.revenue to cluster with SQLX order_revenue.revenue");

    let has_scope_diff = rev_cluster.pairs.iter().any(|pair| {
        pair.divergences.iter().any(|d| {
            matches!(
                d.difference,
                DifferenceKind::RowScopeExtra
                    | DifferenceKind::RowScopeMissing
                    | DifferenceKind::RowScopeConflict
            )
        })
    });
    assert!(
        has_scope_diff,
        "expected row scope divergence between filtered Malloy measure and unfiltered SQLX model: {rev_cluster:#?}"
    );
}

#[test]
fn pick_fd_tie_check_flags_non_total_and_accepts_unique_tie_breaker() {
    let pick_non_total = FdContract::from_yaml(
        r#"
schema: kumosql/fd-contract/v1
id: latest_order_status_weak
table: shop.orders
kind: pick
determinant: [customer_id]
dependents: [status]
tie_breaker:
  - column: updated_at
    direction: desc
"#,
    )
    .unwrap();

    // Without a unique key covering (customer_id, updated_at), the tie-breaker is non-deterministic.
    let weak = check_pick_fd_ties(&pick_non_total, None, None).unwrap();
    assert!(!weak.deterministic);
    assert!(!weak.findings.is_empty());
    assert!(weak.query_sql.contains("QUALIFY ROW_NUMBER()"));

    // With a unique key covering (customer_id, updated_at, order_id), adding `order_id` settles it.
    let pick_total = FdContract::from_yaml(
        r#"
schema: kumosql/fd-contract/v1
id: latest_order_status_strong
table: shop.orders
kind: pick
determinant: [customer_id]
dependents: [status]
tie_breaker:
  - column: updated_at
    direction: desc
  - column: order_id
    direction: asc
"#,
    )
    .unwrap();
    let mut schema = ProverSchema::new();
    schema.add_table(
        "shop.orders",
        TableSchema {
            unique_keys: vec![vec!["order_id".to_string()]],
            ..TableSchema::default()
        },
    );
    let strong = check_pick_fd_ties(&pick_total, Some(&schema), None).unwrap();
    assert!(
        strong.deterministic,
        "expected deterministic pick: {strong:#?}"
    );
    assert!(strong.findings.is_empty());
}

#[test]
fn entity_fds_bridge_into_prover_schema_and_table_facts() {
    let entity = FdContract::from_yaml(
        r#"
schema: kumosql/fd-contract/v1
id: order_region
table: shop.orders
kind: entity
determinant: [order_id]
dependents: [region_id, currency]
"#,
    )
    .unwrap();
    let pick = FdContract::from_yaml(
        r#"
schema: kumosql/fd-contract/v1
id: pick_latest
table: shop.orders
kind: pick
determinant: [customer_id]
dependents: [status]
tie_breaker:
  - column: updated_at
    direction: desc
"#,
    )
    .unwrap();

    let (schema, skipped) = entity_fds_to_prover_schema(&[entity.clone(), pick.clone()]);
    assert_eq!(skipped.len(), 1);
    assert_eq!(skipped[0].contract_id, "pick_latest");
    let tbl = schema.tables.get("shop.orders").unwrap();
    assert_eq!(tbl.functional_dependencies.len(), 1);
    assert_eq!(
        tbl.functional_dependencies[0].determinant,
        vec!["order_id".to_string()]
    );

    let (facts, skipped_facts) = entity_fds_to_table_facts(&[entity, pick]);
    assert_eq!(skipped_facts.len(), 1);
    assert_eq!(facts["shop.orders"].functional_dependencies.len(), 1);
}

#[test]
fn stand_in_compliance_classifies_compliant_unmapped_and_star_readers() {
    let pipeline = shop_pipeline();
    let contract = StandInContract::from_yaml(
        r#"
schema: kumosql/stand-in/v1
id: orders_v1_to_v2
stand_in: shop.raw.orders_v1
canonical: shop.raw.orders
mode: equivalent
key_coverage: exact
keys: [order_id]
column_map:
  - stand_in: amount
    canonical: total_amount
"#,
    )
    .unwrap();

    let report = check_stand_in_compliance(&[contract], &pipeline);
    assert_eq!(report.contracts_checked, 1);
    assert_eq!(report.compliant_consumers, 1);
    assert_eq!(report.non_compliant_consumers, 2);

    let by_model: BTreeMap<_, _> = report
        .findings
        .iter()
        .map(|f| (f.consumer_model.as_str(), f))
        .collect();

    assert_eq!(
        by_model["shop.mart.compliant_reader"].status,
        ConsumerComplianceStatus::Compliant
    );
    assert_eq!(
        by_model["shop.mart.unmapped_reader"].status,
        ConsumerComplianceStatus::NonCompliant
    );
    assert_eq!(
        by_model["shop.mart.unmapped_reader"].unmapped_columns,
        vec!["legacy_note".to_string()]
    );
    assert_eq!(
        by_model["shop.mart.star_reader"].status,
        ConsumerComplianceStatus::NonCompliant
    );
    assert!(by_model["shop.mart.star_reader"].uses_select_star);
}

#[test]
fn offline_semantic_coverage_computes_ratios_gaps_and_profile_attachment() {
    let pipeline = shop_pipeline();
    let malloy = read_malloy(
        r#"
        source: orders is bigquery.table('shop.mart.order_revenue') extend {
          measure: revenue is amount.sum()
          measure: order_count is order_id.count()
        }
        "#,
        &BTreeMap::new(),
    );
    let specs = vec![OutputSpecRef {
        name: "commerce_summary".into(),
        sources: vec!["shop.mart.order_revenue".into()],
        metrics: vec!["orders.revenue".into()],
    }];
    let catalog = SemanticCatalogSnapshot {
        metric_source_refs: BTreeSet::from([
            "orders.revenue".to_string(),
            "orders.ghost_metric".to_string(),
        ]),
        metric_names: BTreeSet::from(["revenue".to_string()]),
        tables: BTreeSet::from([
            "shop.mart.order_revenue".to_string(),
            "shop.raw.missing_tbl".to_string(),
        ]),
        dashboards: vec![CatalogDashboardRef {
            name: "exec_overview".into(),
            tables: vec!["shop.mart.order_revenue".into()],
            metrics: vec!["revenue".into()],
        }],
    };
    let profile = load_coverage_profile_json(
        "baseline.json",
        r#"{"table_counts":{"shop.mart.order_revenue":4200},"metrics":{"query_ms":12.5}}"#,
    )
    .unwrap();

    let report = compute_semantic_coverage(
        &pipeline,
        &SemanticCoverageInput {
            malloy: Some(&malloy),
            output_specs: &specs,
            catalog: Some(&catalog),
            bi_dashboards: &[],
            profile: Some(profile),
        },
    );

    assert_eq!(report.counts.sqlx_models, 5);
    assert_eq!(report.counts.malloy_sources, 1);
    assert_eq!(report.counts.malloy_measures, 2);
    assert_eq!(
        report.uncovered_measures,
        vec!["orders.order_count".to_string()]
    );
    assert!(report
        .uncovered_tables
        .contains(&"shop.mart.order_counts".to_string()));
    assert_eq!(report.catalog_findings.len(), 2);
    assert!(report
        .catalog_findings
        .iter()
        .any(|f| f.kind == "missing_source_ref" && f.reference == "orders.ghost_metric"));
    assert!(report
        .catalog_findings
        .iter()
        .any(|f| f.kind == "missing_table" && f.reference == "shop.raw.missing_tbl"));
    assert_eq!(
        report.profile.unwrap().table_counts["shop.mart.order_revenue"],
        4200
    );
}

#[test]
fn semantic_coverage_ignores_empty_source_refs_of_expression_only_metrics() {
    let pipeline = shop_pipeline();
    let malloy = read_malloy(
        r#"
        source: orders is bigquery.table('shop.mart.order_revenue') extend {
          measure: revenue is amount.sum()
        }
        "#,
        &BTreeMap::new(),
    );
    let catalog = SemanticCatalogSnapshot {
        metric_source_refs: BTreeSet::from([String::new(), "orders.revenue".to_string()]),
        metric_names: BTreeSet::from(["revenue".to_string(), "margin".to_string()]),
        tables: BTreeSet::new(),
        dashboards: Vec::new(),
    };
    let report = compute_semantic_coverage(
        &pipeline,
        &SemanticCoverageInput {
            malloy: Some(&malloy),
            output_specs: &[],
            catalog: Some(&catalog),
            bi_dashboards: &[],
            profile: None,
        },
    );
    assert!(
        report.catalog_findings.is_empty(),
        "{:?}",
        report.catalog_findings
    );
    assert_eq!(report.counts.catalog_metrics, 2);
}

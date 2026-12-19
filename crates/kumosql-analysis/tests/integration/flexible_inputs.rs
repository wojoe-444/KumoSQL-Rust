use std::collections::BTreeMap;

use kumosql_analysis::duplicates::{duplicate_selects_sql, near_duplicate_selects_sql};
use kumosql_analysis::expression_search::build_index_sql;
use kumosql_analysis::fingerprint::{plan_output_comparison_sql, Location, Locator, PlanOptions};
use kumosql_analysis::malloy_serving::{
    check_serving, EquivalenceLevel, EquivalenceReport, ServingInput, ServingOptions,
};
use kumosql_analysis::overlap::{find_overlaps_sql, OverlapOptions, OverlapTarget};
use kumosql_analysis::repeated_work::find_repeated_work_sql;
use kumosql_analysis::rollups::{find_rollups_sql, RollupOptions, RollupTarget};
use kumosql_analysis::shared_logic::{propose_shared_logic_sql, SharedLogicOptions};
use kumosql_analysis::table_profile::{assumed_grains, profile_sql, DeclaredGrain, GrainStatus};
use kumosql_analysis::table_roles::infer_roles_sql;
use kumosql_analysis::value_containment::{
    check_containment_json, check_values_containment, parse_profiles, ContainmentStatus,
};
use kumosql_pipeline::{SchemaFile, SourceSchema};
use serde_json::json;

const DDL: &str = r#"
CREATE TABLE proj.raw.orders (
    id INT64 NOT NULL,
    customer_id INT64,
    amount FLOAT64,
    status STRING,
    region_id INT64
);
CREATE TABLE proj.raw.regions (
    id INT64 PRIMARY KEY NOT ENFORCED,
    name STRING
);
"#;

fn malloy_revenue_equivalence(ddl: &str) -> EquivalenceReport {
    let schema = SchemaFile::parse_ddl(ddl).expect("valid DDL");
    let malloy = r#"
source: regions is bigquery.table('proj.raw.regions') extend {
  primary_key: id
}
source: orders is bigquery.table('proj.raw.orders') extend {
  join_one: regions with region_id
  dimension: region_name is regions.name
  measure: revenue is amount.sum()
  measure: order_count is count()
}
run: orders -> {
  group_by: region_name, status
  aggregate: order_count, revenue
}
"#;
    let target_sql = r#"
SELECT
  regions.name AS region_name,
  orders.status AS status,
  COUNT(*) AS order_count,
  COALESCE(SUM(orders.amount), 0) AS revenue
FROM `proj.raw.orders` AS orders
LEFT JOIN `proj.raw.regions` AS regions
  ON orders.region_id = regions.id
GROUP BY regions.name, orders.status
"#;

    let mut input =
        ServingInput::new("runs.malloy", malloy, "proj.core.summary").with_target_sql(target_sql);
    input.schema = Some(&schema);
    input.options = ServingOptions {
        equivalence: true,
        synthetic: true,
        ..ServingOptions::default()
    };

    let report = check_serving(&input);

    assert_eq!(
        report.columns.target_columns.as_deref(),
        Some(
            &[
                "region_name".to_string(),
                "status".to_string(),
                "order_count".to_string(),
                "revenue".to_string(),
            ][..]
        )
    );
    assert_eq!(report.columns.missing_in_target.as_deref(), Some(&[][..]));
    assert_eq!(report.columns.missing_in_runs.as_deref(), Some(&[][..]));
    assert!(report.columns.type_mismatches.is_empty());

    assert_eq!(report.grain.target_status, "derived");
    assert_eq!(
        report.grain.target.as_deref(),
        Some(&["region_name".to_string(), "status".to_string()][..])
    );

    report.equivalence.expect("equivalence report")
}

#[test]
fn malloy_serving_works_with_target_sql_and_ddl_without_pipeline() {
    let eq = malloy_revenue_equivalence(&DDL.replace("amount FLOAT64", "amount NUMERIC"));
    assert_eq!(eq.status, EquivalenceLevel::Proved, "{eq:?}");
    let stacked = eq.stacked.as_ref().expect("stacked comparison");
    assert_eq!(
        stacked.prover.as_ref().map(|p| p.status),
        Some(EquivalenceLevel::Proved)
    );
    let syn = stacked.synthetic.as_ref().expect("synthetic outcome");
    assert_eq!(syn.status, "equivalent", "{syn:?}");
}

#[test]
fn malloy_serving_discloses_float_sum_assumption() {
    let eq = malloy_revenue_equivalence(DDL);
    assert_eq!(eq.status, EquivalenceLevel::Proved, "{eq:?}");
    let stacked = eq.stacked.expect("stacked comparison");
    assert_eq!(stacked.status, EquivalenceLevel::Proved);
    let prover = stacked.prover.expect("prover outcome");
    assert_eq!(prover.status, EquivalenceLevel::Proved);
    assert!(
        prover
            .assumptions
            .iter()
            .any(|a| a.contains("aggregation order")),
        "{prover:?}"
    );
    let syn = stacked.synthetic.expect("synthetic outcome");
    assert_eq!(syn.status, "equivalent", "{syn:?}");
}

#[test]
fn malloy_serving_uses_manual_target_grain_when_sql_grain_is_unknown() {
    let schema = SchemaFile::parse_ddl(DDL).expect("valid DDL");
    let malloy = r#"
source: orders is bigquery.table('proj.raw.orders') extend {
  measure: order_count is count()
}
run: orders -> {
  group_by: status
  aggregate: order_count
}
"#;
    // Plain SELECT without GROUP BY has unknown derived grain.
    let target_sql = "SELECT status, id AS order_count FROM `proj.raw.orders`";
    let mut input = ServingInput::new("runs.malloy", malloy, "proj.core.summary")
        .with_target_sql(target_sql)
        .with_target_grain(["status"]);
    input.schema = Some(&schema);

    let report = check_serving(&input);
    assert_eq!(report.grain.target_status, "declared");
    assert_eq!(
        report.grain.target.as_deref(),
        Some(&["status".to_string()][..])
    );
    assert!(report.grain.target_reason.is_none());

    // Without target_sql at all, target_grain still populates declared grain.
    let no_sql_input = ServingInput::new("runs.malloy", malloy, "proj.core.summary")
        .with_target_grain(["status", "id"]);
    let no_sql_report = check_serving(&no_sql_input);
    assert_eq!(no_sql_report.grain.target_status, "declared");
    assert_eq!(
        no_sql_report.grain.target.as_deref(),
        Some(&["status".to_string(), "id".to_string()][..])
    );
}

#[test]
fn value_containment_json_and_raw_value_lists() {
    let json_text = serde_json::json!({
        "profiles": [
            {
                "version": 1,
                "table": "sales",
                "dialect": "bigquery",
                "generated_at": "2026-01-01T00:00:00Z",
                "row_count": 3,
                "sample_percent": null,
                "row_filter": null,
                "approximate_distinct": false,
                "estimated_bytes": null,
                "bytes_billed": null,
                "notes": [],
                "skipped": [],
                "columns": [
                    {
                        "name": "region_code",
                        "type": "STRING",
                        "kind": "string",
                        "non_null": 2,
                        "null_count": 1,
                        "null_fraction": 0.333,
                        "values": ["EU", "US"],
                        "values_complete": true
                    },
                    {
                        "name": "partial_code",
                        "type": "STRING",
                        "kind": "string",
                        "non_null": 10,
                        "null_count": 0,
                        "null_fraction": 0.0,
                        "values": ["EU"],
                        "values_complete": false
                    }
                ]
            },
            {
                "version": 1,
                "table": "regions",
                "dialect": "bigquery",
                "generated_at": "2026-01-01T00:00:00Z",
                "row_count": 3,
                "sample_percent": null,
                "row_filter": null,
                "approximate_distinct": false,
                "estimated_bytes": null,
                "bytes_billed": null,
                "notes": [],
                "skipped": [],
                "columns": [
                    {
                        "name": "code",
                        "type": "STRING",
                        "kind": "string",
                        "non_null": 3,
                        "null_count": 0,
                        "null_fraction": 0.0,
                        "values": ["APAC", "EU", "US"],
                        "values_complete": true
                    }
                ]
            }
        ]
    })
    .to_string();

    let profiles = parse_profiles(&json_text, "memory").expect("parse profiles");
    assert_eq!(profiles.len(), 2);

    let contained =
        check_containment_json(&json_text, "sales.region_code", "regions.code").unwrap();
    assert_eq!(contained.status, ContainmentStatus::Contained);
    assert_eq!(contained.nulls_in_a, 1);

    let incomplete =
        check_containment_json(&json_text, "sales.partial_code", "regions.code").unwrap();
    assert_eq!(incomplete.status, ContainmentStatus::Unknown);

    // Raw value lists: contained, not_contained, and unknown when incomplete.
    let c1 = check_values_containment(
        &[json!("EU"), json!("US")],
        &[json!("APAC"), json!("EU"), json!("US")],
        2,
        true,
        true,
    );
    assert_eq!(c1.status, ContainmentStatus::Contained);
    assert_eq!(c1.nulls_in_a, 2);
    assert_eq!(c1.comparison, "text");

    let c2 = check_values_containment(
        &[json!(1), json!(99)],
        &[json!(1.0), json!(2.0)],
        0,
        true,
        true,
    );
    assert_eq!(c2.status, ContainmentStatus::NotContained);
    assert_eq!(c2.missing_examples, vec!["99"]);
    assert_eq!(c2.comparison, "number");

    let c3 = check_values_containment(
        &[json!("EU")],
        &[json!("APAC"), json!("EU"), json!("US")],
        0,
        false,
        true,
    );
    assert_eq!(c3.status, ContainmentStatus::Unknown);

    let c4 = check_values_containment(
        &[json!("EU"), json!("LATAM")],
        &[json!("APAC"), json!("EU")],
        0,
        true,
        false,
    );
    assert_eq!(c4.status, ContainmentStatus::Unknown);
}

#[test]
fn profile_sql_profiles_standalone_query_with_schema_and_grains() {
    let schema = SchemaFile::parse_ddl(DDL).expect("valid DDL");
    let sql = r#"
SELECT
  o.status,
  COUNT(*) AS order_count,
  SUM(o.amount) AS total_amount
FROM proj.raw.orders AS o
WHERE o.amount > 0
GROUP BY o.status
"#;
    let profile = profile_sql(sql, Some(&schema), None);
    assert_eq!(profile.grain.status, GrainStatus::Derived);
    assert_eq!(profile.grain.keys, vec!["status"]);
    assert_eq!(profile.attributes.len(), 3);
    assert!(profile.attributes.iter().all(|a| a.is_known()));
    assert!(!profile.row_scope.filters.is_empty());

    let mut declared = assumed_grains([("query", ["status", "extra"])]);
    declared.insert(
        "my_view".into(),
        DeclaredGrain::new(vec!["id".into()], "caller"),
    );
    let declared_profile = profile_sql(
        "CREATE VIEW my_view AS SELECT id, status FROM proj.raw.orders",
        Some(&schema),
        Some(&declared),
    );
    assert_eq!(declared_profile.grain.status, GrainStatus::Declared);
    assert_eq!(declared_profile.grain.keys, vec!["id"]);
}

#[test]
fn sql_collection_entrypoints_work_without_pipeline_boilerplate() {
    let schema: SourceSchema = SchemaFile::parse_ddl(DDL)
        .expect("valid DDL")
        .to_source_schema();

    let models = [
        (
            "analytics.orders_a",
            "SELECT region_id, status, COUNT(*) AS order_count, SUM(amount) AS revenue FROM proj.raw.orders WHERE amount > 10 GROUP BY region_id, status",
        ),
        (
            "analytics.orders_b",
            "SELECT region_id, status, COUNT(*) AS order_count, SUM(amount) AS revenue FROM proj.raw.orders WHERE amount > 10 GROUP BY region_id, status",
        ),
        (
            "analytics.orders_near",
            "SELECT region_id, status, COUNT(*) AS order_count, SUM(amount) AS revenue FROM proj.raw.orders WHERE amount > 20 GROUP BY region_id, status",
        ),
        (
            "analytics.dim_regions",
            "SELECT id, name FROM proj.raw.regions",
        ),
        (
            "analytics.orders_with_region",
            "SELECT o.id, r.name AS region_name, SUM(o.amount) AS total FROM proj.raw.orders AS o LEFT JOIN analytics.dim_regions AS r ON o.region_id = r.id GROUP BY o.id, r.name",
        ),
    ];

    let exact = duplicate_selects_sql(models, 6);
    assert!(!exact.is_empty(), "expected exact duplicate group");

    let near = near_duplicate_selects_sql(models, 6, 0.5);
    assert!(!near.is_empty(), "expected near duplicate cluster");

    let repeated = find_repeated_work_sql(models, Some(schema.clone()), 6);
    assert!(!repeated.is_empty(), "expected repeated work findings");

    let index = build_index_sql(models, Some(schema.clone()));
    assert!(!index.exact.is_empty(), "expected indexed expressions");
    assert_eq!(index.models_searched, models.len());

    let roles = infer_roles_sql(models, Some(schema.clone()));
    assert!(roles.contains_key("analytics.dim_regions"));

    let overlaps = find_overlaps_sql(
        models,
        Some(schema.clone()),
        OverlapTarget::Sql(
            "SELECT region_id, status, COUNT(*) AS n, SUM(amount) AS rev FROM proj.raw.orders WHERE amount > 10 GROUP BY region_id, status",
        ),
        &OverlapOptions::default(),
    )
    .expect("overlaps");
    assert!(
        overlaps.matches.iter().any(|m| m.kind == "same_meaning"),
        "{:?}",
        overlaps.matches
    );

    let rollups = find_rollups_sql(
        models,
        Some(schema.clone()),
        RollupTarget::Sql(
            "SELECT status, COUNT(*) AS order_count, SUM(amount) AS revenue FROM proj.raw.orders WHERE amount > 10 GROUP BY status",
        ),
        &RollupOptions::default(),
    )
    .expect("rollups");
    assert!(!rollups.rollups.is_empty(), "expected rollup candidates");

    let proposals = propose_shared_logic_sql(
        models,
        Some(schema.clone()),
        &[],
        &SharedLogicOptions {
            min_nodes: 6,
            verify: false,
            ..SharedLogicOptions::default()
        },
    );
    assert!(!proposals.is_empty(), "expected shared logic proposals");

    let plan = plan_output_comparison_sql(
        models,
        Some(schema),
        None,
        PlanOptions {
            after_location: Some(Locator::At(Location {
                dataset_suffix: "_dev".into(),
                ..Location::default()
            })),
            r#where: BTreeMap::new(),
            ..PlanOptions::default()
        },
    )
    .expect("comparison plan");
    assert_eq!(plan.tables.len(), models.len());
}

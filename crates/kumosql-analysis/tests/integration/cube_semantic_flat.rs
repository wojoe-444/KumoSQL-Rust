//! The flat shape of an output spec: measures that inherit their row family, row filter,
//! dimension mapping and roles from their source; KPIs over them; stacked and joined products;
//! the checks and assertions of a product; and its SQL over the planned outputs.

use kumosql_analysis::cube_plan::{plan_cubes, CubePlanRequest, CUBE_PLAN_REQUEST};
use kumosql_analysis::cube_semantic::{
    attach_product_sql, find_semantic_catalog, is_flat_output_spec, load_output_spec,
    parse_output_spec, translate_output_spec, Layout, ProductReport, ReasonCode, Translation,
};
use kumosql_pipeline::malloy_model::read_malloy_files;

const MODEL: &str = r#"
source: regions is bigquery.table('shop.regions') extend {
  primary_key: region_id
  dimension: region_name is name
}
source: customers is bigquery.table('shop.customers') extend {
  primary_key: customer_id
  join_one: regions with region_id
}
source: orders is bigquery.table('shop.orders') extend {
  primary_key: order_id
  join_one: customers with customer_id
  dimension: order_month is order_date.month
  measure: revenue is amount.sum()
  measure: order_count is count()
  measure: order_days is count(order_date)
  measure: buyers is count(customer_id)
  measure: average_order is amount.avg()
}
source: refunds is bigquery.table('shop.refunds') extend {
  primary_key: refund_id
  join_one: customers with customer_id
  measure: refund_amount is amount.sum()
  measure: refund_count is count()
}
"#;

/// Source defaults every test shares: orders have two date roles, refunds one date.
const DEFAULTS: &str = r#"
spec_defaults:
  orders:
    row_family: ORDERS
    dimensions:
      region: customers.regions.region_name
      channel: channel
    roles:
      date:
        default: ordered
        allowed:
          ordered: {day: order_date}
          shipped: {day: shipped_date}
  refunds:
    row_family: REFUNDS
    where: "status = 'settled'"
    dimensions:
      region: customers.regions.region_name
      day: refunded_date
"#;

fn model() -> kumosql_pipeline::malloy_model::MalloyModel {
    read_malloy_files(&[("shop.malloy".to_string(), MODEL.to_string())])
}

fn spec(body: &str) -> String {
    format!("version: 1\nproduct: sales\n{DEFAULTS}{body}")
}

fn translate(text: &str) -> Translation {
    let spec = parse_output_spec(text).unwrap_or_else(|e| panic!("{e}"));
    translate_output_spec(&model(), &spec).unwrap_or_else(|e| panic!("{e}"))
}

fn error(text: &str) -> String {
    match parse_output_spec(text) {
        Err(e) => e.to_string(),
        Ok(spec) => match translate_output_spec(&model(), &spec) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("expected an error"),
        },
    }
}

/// The product with its SQL, as `cube-plan --outputs` reports it.
fn planned(text: &str) -> ProductReport {
    let t = translate(text);
    let request: CubePlanRequest = serde_json::from_value(serde_json::json!({
        "request": CUBE_PLAN_REQUEST,
        "tables": t.tables,
        "outputs": t.outputs,
    }))
    .unwrap();
    let mut plan = plan_cubes(&request).unwrap();
    plan.semantic = Some(t.report);
    attach_product_sql(&mut plan);
    plan.semantic.unwrap().products.remove(0)
}

#[test]
fn a_flat_document_is_told_apart_from_a_classic_one() {
    assert!(is_flat_output_spec(
        "version: 1\nmeasures: [orders.revenue]\n"
    ));
    assert!(is_flat_output_spec(
        "spec: kumosql/output-spec/v1\nmeasures: [orders.revenue]\n"
    ));
    assert!(!is_flat_output_spec(
        "spec: kumosql/output-spec/v1\noutputs:\n  - id: a\n    source: orders\n    measures: [revenue]\n"
    ));
    // a classic document still plans as before
    let t = translate(
        "spec: kumosql/output-spec/v1\noutputs:\n  - id: a\n    source: orders\n    group_by: [channel]\n    measures: [revenue]\n",
    );
    assert!(t.report.products.is_empty());
    assert_eq!(t.report.measures_covered, 1);
    // a flat document needs a header and measures
    assert!(error("product: sales\nmeasures: [orders.revenue]\n").contains("version"));
    assert!(error("version: 1\nmeasures: []\n").contains("measures"));
}

#[test]
fn measures_inherit_their_source_defaults_and_batch_into_branches() {
    let p = planned(&spec(
        r#"
dimensions: [day, region, channel]
measures:
  - orders.revenue
  - orders.order_count
  - refunds.refund_amount
"#,
    ));
    assert_eq!(p.layout, Layout::Stacked);
    assert_eq!(p.row_family_column.as_deref(), Some("row_family"));
    let names: Vec<&str> = p.branches.iter().map(|b| b.name.as_str()).collect();
    assert_eq!(names, ["ORDERS", "REFUNDS"]);
    // one branch per source: revenue and order_count share one aggregation
    assert_eq!(p.branches[0].measures.len(), 2);
    assert_eq!(
        p.branches[0].roles.get("date").map(String::as_str),
        Some("ordered")
    );
    // the default role binds day to order_date; the source filter lands on the refunds branch
    assert_eq!(
        p.branches[0].dimensions[0].path.as_deref(),
        Some("order_date")
    );
    assert_eq!(p.branches[1].row_where, ["status = 'settled'"]);
    // refunds have no channel: a typed NULL in its rows
    assert!(p.branches[1].dimensions[2].path.is_none());
    let sql = p.sql.as_deref().expect("product SQL");
    assert!(sql.contains("'ORDERS' AS row_family"), "{sql}");
    assert!(sql.contains("UNION ALL"), "{sql}");
    assert!(sql.contains("NULL AS channel"), "{sql}");
    assert!(sql.contains("status = 'settled'"), "{sql}");
    // the structural assertions name each family's NULL columns
    assert!(p
        .assertions
        .iter()
        .any(|a| a.starts_with("row_family IN ('ORDERS', 'REFUNDS')")));
    assert!(
        p.assertions
            .iter()
            .any(|a| a == "row_family <> 'REFUNDS' OR (channel IS NULL AND revenue IS NULL AND order_count IS NULL)"),
        "{:?}",
        p.assertions
    );
    // the families have different grains (refunds have no channel): nothing to prove disjoint
    assert!(p
        .verification
        .iter()
        .all(|c| c.check != "disjoint_measures"));
}

#[test]
fn a_single_branch_has_no_row_family_column_unless_asked() {
    let p = planned(&spec("dimensions: [region]\nmeasures: [orders.revenue]\n"));
    assert_eq!(p.branches.len(), 1);
    assert!(p.row_family_column.is_none());
    assert!(p.assertions.is_empty());
    let p = planned(&spec(
        "row_family_column: family\ndimensions: [region]\nmeasures: [orders.revenue]\n",
    ));
    assert_eq!(p.row_family_column.as_deref(), Some("family"));
}

#[test]
fn roles_pick_an_allowed_binding_and_split_the_branch() {
    let p = planned(&spec(
        r#"
dimensions: [day, region]
measures:
  - orders.revenue
  - {measure: orders.revenue, as: shipped_revenue, roles: {date: shipped}}
"#,
    ));
    let names: Vec<&str> = p.branches.iter().map(|b| b.name.as_str()).collect();
    assert_eq!(names, ["ORDERS", "ORDERS_SHIPPED"]);
    assert_eq!(
        p.branches[1].dimensions[0].path.as_deref(),
        Some("shipped_date")
    );
    // same grain, different measure columns: a row is never counted in both families
    let disjoint = p
        .verification
        .iter()
        .find(|c| c.check == "disjoint_measures")
        .unwrap();
    assert_eq!(disjoint.status, "proved");
}

#[test]
fn a_role_the_source_does_not_allow_is_refused_precisely() {
    let e = error(&spec(
        "dimensions: [day]\nmeasures:\n  - {measure: orders.revenue, as: r, roles: {date: invoiced}}\n",
    ));
    assert!(
        e.contains("invoiced is not an allowed date role of orders"),
        "{e}"
    );
    assert!(e.contains("ordered, shipped"), "{e}");
    let e = error(&spec(
        "dimensions: [day]\nmeasures:\n  - {measure: orders.revenue, as: r, roles: {department: owner}}\n",
    ));
    assert!(e.contains("declares no department role family"), "{e}");
}

#[test]
fn kpis_expand_recursively_and_cycles_are_named() {
    let p = planned(&spec(
        r#"
dimensions: [day, region]
metrics:
  net: {kind: kpi, measure: "gross - refunds_total", components: [gross, refunds_total]}
  gross: {source: orders, measure: revenue}
  refunds_total: {source: refunds, measure: refund_amount}
measures:
  - net
"#,
    ));
    let kpi = &p.kpis[0];
    assert_eq!(kpi.name, "net");
    assert_eq!(kpi.placement, "derived");
    assert!(kpi.covered);
    assert_eq!(kpi.branches, ["ORDERS", "REFUNDS"]);
    // the components are hidden branch measures, merged on the shared keys
    assert!(p.branches[0].measures.iter().all(|m| m.hidden));
    let derived = p.branches.iter().find(|b| b.kind == "kpi").unwrap();
    assert_eq!(derived.merges, ["ORDERS", "REFUNDS"]);
    let sql = p.sql.unwrap();
    assert!(sql.contains("GROUP BY day, region"), "{sql}");

    let e = error(&spec(
        r#"
metrics:
  a: {kind: kpi, measure: "b + 1", components: [b]}
  b: {kind: kpi, measure: "a + 1", components: [a]}
measures: [a]
"#,
    ));
    assert!(e.contains("KPI cycle a -> b -> a"), "{e}");
}

#[test]
fn reads_override_roles_wherever_a_name_is_read() {
    let p = planned(&spec(
        r#"
dimensions: [day]
reads:
  orders.revenue: {roles: {date: shipped}}
measures:
  - orders.revenue
"#,
    ));
    assert_eq!(
        p.branches[0].roles.get("date").map(String::as_str),
        Some("shipped")
    );
}

#[test]
fn a_joined_layout_keys_rows_by_the_shared_dimensions() {
    let p = planned(&spec(
        r#"
layout: joined
dimensions: [day, region, channel]
measures: [orders.revenue, refunds.refund_amount]
"#,
    ));
    assert_eq!(p.layout, Layout::Joined);
    assert_eq!(p.join_keys, ["day", "region"]);
    assert!(p.row_family_column.is_none());
    let sql = p.sql.unwrap();
    assert!(!sql.contains("row_family"), "{sql}");
    assert!(sql.contains("MAX(revenue) AS revenue"), "{sql}");
    // channel is on one side only: an attribute, not a key, so the join is not proved
    assert!(p
        .verification
        .iter()
        .any(|c| c.check == "join_keys" && c.status == "unproven"));
}

#[test]
fn a_month_grain_is_planned_at_the_date_and_rolled_up() {
    // `order_month` is the source's `order_date.month`
    let p = planned(
        r#"
version: 1
product: sales
spec_defaults:
  orders:
    dimensions: {region: customers.regions.region_name, month: order_month}
dimensions: [{dimension: month, type: DATE}, region]
measures: [orders.revenue, orders.order_days, orders.buyers, orders.average_order]
"#,
    );
    let month = &p.branches[0].dimensions[0];
    assert_eq!(month.rolled_up_from.as_deref(), Some("order_date"));
    assert_eq!(month.truncate.as_deref(), Some("MONTH"));
    let sql = p.sql.unwrap();
    assert!(
        sql.contains("DATE_TRUNC(shop_orders__order_date, MONTH) AS month"),
        "{sql}"
    );
    assert!(sql.contains("SUM(revenue) AS revenue"), "{sql}");
    // a distinct count of the date itself sums across the days of the month
    assert!(sql.contains("SUM(order_days) AS order_days"), "{sql}");
    // a distinct count of another column, or an average, does not roll up
    let m = |name: &str| {
        p.branches[0]
            .measures
            .iter()
            .find(|m| m.column == name)
            .unwrap()
    };
    assert!(m("buyers").expr.is_none());
    assert_eq!(
        m("buyers").reason.as_ref().unwrap().code,
        ReasonCode::UnsupportedExpression
    );
    assert!(m("average_order").expr.is_none());
    assert!(sql.contains("NULL AS buyers"), "{sql}");
}

#[test]
fn planned_and_non_semantic_columns_are_reported_not_emitted() {
    let p = planned(&spec(
        r#"
dimensions: [region]
measures: [orders.revenue]
planned: [{name: margin, reason: waiting for costs}]
non_semantic: [{name: note, reason: typed by hand}]
"#,
    ));
    assert_eq!(p.planned[0].name, "margin");
    assert_eq!(p.non_semantic[0].name, "note");
    let sql = p.sql.unwrap();
    assert!(!sql.contains("margin") && !sql.contains("note"), "{sql}");
}

#[test]
fn a_catalog_next_to_the_spec_supplies_sources_metrics_and_types() {
    let base = std::env::temp_dir().join(format!("kumosql_flat_catalog_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    for d in ["sources", "metrics", "dimensions", "output_specs"] {
        std::fs::create_dir_all(base.join(d)).unwrap();
    }
    std::fs::write(
        base.join("semantic.yaml"),
        "paths: {sources: sources, metrics: metrics, dimensions: dimensions}\ndefaults: {output_layout: stacked, row_family_column: family}\n",
    )
    .unwrap();
    std::fs::write(
        base.join("sources/orders.yaml"),
        "source: orders\nrow_family: SALES\ndimensions: {region: customers.regions.region_name}\n",
    )
    .unwrap();
    std::fs::write(
        base.join("metrics/revenue.yaml"),
        "metric: revenue\nsource: orders\nmeasure: revenue\ntype: NUMERIC\n",
    )
    .unwrap();
    std::fs::write(
        base.join("dimensions/geo.yaml"),
        "attributes: [{name: region, type: STRING}]\n",
    )
    .unwrap();
    let spec_path = base.join("output_specs/s.yaml");
    std::fs::write(
        &spec_path,
        "version: 1\nproduct: s\nrow_family_column: family\ndimensions: [region]\nmeasures: [revenue]\n",
    )
    .unwrap();
    assert!(find_semantic_catalog(&spec_path).unwrap().is_some());
    let spec = load_output_spec(&spec_path).unwrap();
    let t = translate_output_spec(&model(), &spec).unwrap();
    let p = &t.report.products[0];
    assert_eq!(p.branches[0].name, "SALES");
    let region = p.columns.iter().find(|c| c.name == "region").unwrap();
    assert_eq!(region.sql_type.as_deref(), Some("STRING"));

    // a catalog folder outside the semantic.yaml folder is refused
    std::fs::write(base.join("semantic.yaml"), "paths: {sources: ../}\n").unwrap();
    let e = load_output_spec(&spec_path).unwrap_err().to_string();
    assert!(e.contains("must stay inside"), "{e}");
    let _ = std::fs::remove_dir_all(&base);
}

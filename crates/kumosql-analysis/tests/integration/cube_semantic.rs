//! Semantic models and output specs read as cube-plan input: nested join paths with fan-out
//! checks, ratios as numerator and denominator pairs, `pick`, spines, merged families, and a
//! typed reason for every measure that is not covered.

use kumosql_analysis::cube_plan::{plan_cubes, CubePlanRequest, CUBE_PLAN_REQUEST};
use kumosql_analysis::cube_semantic::{
    parse_output_spec, translate_output_spec, Additivity, MeasureCoverage, ReasonCode, Translation,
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
  dimension: segment is segment_code
  dimension: shouted is upper(segment_code)
}
source: warehouses is bigquery.table('shop.warehouses') extend {
  join_one: owner is customers on owner_id = owner.customer_id
}
source: order_items is bigquery.table('shop.order_items') extend {
  measure: units is qty.sum()
  measure: line_revenue is price.sum()
}
source: active_customers is customers extend { where: active = true }
source: orders is bigquery.table('shop.orders') extend {
  primary_key: order_id
  join_one: customers with customer_id
  join_one: depots is warehouses on depot_id = depots.depot_id
  join_one: skus is bigquery.table('shop.skus') on sku_code = skus.code
  join_many: items is order_items on order_id = items.order_id
  join_cross: calendar is bigquery.table('shop.calendar')
  dimension: placed_on is order_date
  dimension: revenue_band is pick 'big' when amount > 100 else 'small'
  measure: revenue is amount.sum()
  measure: order_count is count()
  measure: avg_order is revenue / order_count
  measure: avg_of_avg is avg_order.avg()
  measure: gold_revenue is amount.sum() { where: tier = 'gold' }
  measure: biggest is amount.max()
  measure: buyers is count(customer_id)
  measure: net is revenue - refunds.sum()
  measure: units_sold is items.units
  measure: item_revenue is items.price.sum()
  measure: dim_sum is customers.score.sum()
  measure: weird is revenue.sum()
  measure: with_fn is round(amount.sum())
  measure: bare is amount
  measure: margin is (revenue - cost.sum()) / revenue
  measure: self_ref is self_ref + 1
  measure: dollars is amount.sum() * 100
}
source: activity is bigquery.table('shop.activity')
source: k_facts is bigquery.table('shop.k_facts')
source: orders_x is orders extend {
  join_one: bands is bigquery.table('shop.bands') on amount >= bands.low
  join_one: active is active_customers with customer_id
}
source: day_spine is bigquery.table('shop.day_spine') extend {
  join_many: activity on shop_id = activity.shop_id and day = activity.day
  measure: sales is activity.amount.sum()
  measure: visits is activity.count()
}
source: sql_orders is bigquery.sql("SELECT 1 AS id") extend {
  measure: n is count()
}
source: keyless_spine is bigquery.table('shop.k_spine') extend {
  join_many: facts is k_facts on shop_id = facts.shop_id
  measure: total is facts.amount.sum()
}
"#;

fn model() -> kumosql_pipeline::malloy_model::MalloyModel {
    read_malloy_files(&[("shop.malloy".to_string(), MODEL.to_string())])
}

fn translate(spec: &str) -> Translation {
    let spec = parse_output_spec(spec).unwrap();
    translate_output_spec(&model(), &spec).unwrap()
}

fn find<'a>(t: &'a Translation, output: &str, name: &str) -> &'a MeasureCoverage {
    t.report
        .measures
        .iter()
        .find(|m| m.output == output && m.name == name)
        .unwrap_or_else(|| panic!("no measure {output}.{name}: {:#?}", t.report.measures))
}

fn reason(t: &Translation, output: &str, name: &str) -> ReasonCode {
    let m = find(t, output, name);
    assert!(!m.covered, "{name} should be uncovered");
    m.reason.as_ref().expect("a reason").code
}

fn request(t: &Translation) -> CubePlanRequest {
    CubePlanRequest {
        request: CUBE_PLAN_REQUEST.into(),
        tables: t.tables.clone(),
        outputs: t.outputs.clone(),
        pinned: Vec::new(),
        existing: Vec::new(),
        cost: Default::default(),
        shortcuts: Vec::new(),
    }
}

#[test]
fn nested_join_path_becomes_an_explicit_checked_join_plan() {
    let t = translate(
        r#"
spec: kumosql/output-spec/v1
outputs:
  - id: revenue_by_region
    source: orders
    group_by: [customers.regions.region_name, placed_on]
    measures: [revenue]
"#,
    );
    let m = find(&t, "revenue_by_region", "revenue");
    assert!(m.covered, "{m:?}");
    assert_eq!(m.base_fact, ["shop.orders"]);
    assert_eq!(m.additivity, Some(Additivity::Additive));
    assert_eq!(
        m.grain,
        ["shop.customers>shop.regions.name", "shop.orders.order_date"]
    );
    let plan = &t.report.join_plans[0];
    assert_eq!(plan.fact, "shop.orders");
    let dim = &plan.joins[0];
    assert_eq!(dim.dim, "shop.customers>shop.regions");
    assert_eq!(dim.path, "customers.regions");
    assert_eq!(dim.steps.len(), 2);
    assert_eq!(dim.steps[0].evidence, "with_primary_key");
    assert_eq!(dim.steps[1].on[0].to_column, "region_id");
    assert!(dim.steps.iter().all(|s| !s.fan_out));
    assert_eq!(dim.key, ["customer_id"]);
    assert!(dim.definition.contains("LEFT JOIN shop.regions"), "{dim:?}");
    // the cube-plan input is valid and plans
    let plan = plan_cubes(&request(&t)).unwrap();
    assert_eq!(plan.outputs.len(), 1);
    assert_eq!(t.report.share_covered, 1.0);
}

#[test]
fn a_join_that_can_fan_out_is_refused_not_treated_as_many_to_one() {
    let t = translate(
        r#"
spec: kumosql/output-spec/v1
outputs:
  - id: by_item
    source: orders
    group_by: [items.sku]
    measures: [revenue, order_count]
  - id: by_calendar
    source: orders
    group_by: [calendar.day]
    measures: [revenue]
  - id: by_customer
    source: orders
    group_by: [customers.segment]
    measures: [revenue, order_count]
"#,
    );
    assert_eq!(reason(&t, "by_item", "revenue"), ReasonCode::JoinFansOut);
    assert_eq!(
        reason(&t, "by_item", "order_count"),
        ReasonCode::JoinFansOut
    );
    assert_eq!(reason(&t, "by_calendar", "revenue"), ReasonCode::CrossJoin);
    assert!(find(&t, "by_customer", "revenue").covered);
    assert_eq!(t.report.measures_total, 5);
    assert_eq!(t.report.measures_covered, 2);
    assert_eq!(t.report.share_covered, 0.4);
    // no cube was built for the refused outputs
    assert_eq!(t.outputs.len(), 1);
    assert_eq!(t.outputs[0].id, "by_customer");
}

#[test]
fn join_evidence_says_what_the_fan_out_check_rested_on() {
    let t = translate(
        r#"
spec: kumosql/output-spec/v1
outputs:
  - id: declared
    source: orders
    group_by: [depots.owner.segment]
    measures: [revenue]
  - id: by_table
    source: orders
    group_by: [skus.family]
    measures: [revenue]
"#,
    );
    // warehouses has no primary_key: the join_one declaration is all there is
    let by_table = &t
        .report
        .join_plans
        .iter()
        .find(|p| p.cube == "by_table")
        .unwrap();
    assert_eq!(by_table.joins[0].steps[0].evidence, "join_one_declaration");
    assert_eq!(by_table.joins[0].dim, "shop.skus");
    let declared = &t
        .report
        .join_plans
        .iter()
        .find(|p| p.cube == "declared")
        .unwrap();
    assert_eq!(declared.joins[0].steps[0].evidence, "join_one_declaration");
    assert_eq!(declared.joins[0].steps[1].evidence, "declared_key");
    // a key given in the spec makes the first hop's evidence a declared key
    let t = translate(
        r#"
spec: kumosql/output-spec/v1
tables:
  - source: warehouses
    key: [depot_id]
outputs:
  - id: declared
    source: orders
    group_by: [depots.owner.segment]
    measures: [revenue]
"#,
    );
    assert_eq!(
        t.report.join_plans[0].joins[0].steps[0].evidence,
        "declared_key"
    );
    assert_eq!(t.report.join_plans[0].joins[0].key, ["depot_id"]);
}

#[test]
fn ratios_are_numerator_denominator_pairs_never_averages() {
    let t = translate(
        r#"
spec: kumosql/output-spec/v1
outputs:
  - id: fine
    source: orders
    group_by: [customers.segment, customers.regions.region_name]
    measures: [avg_order]
  - id: coarse
    source: orders
    group_by: [customers.regions.region_name]
    measures: [avg_order]
"#,
    );
    let m = find(&t, "coarse", "avg_order");
    assert!(m.covered, "{m:?}");
    assert_eq!(m.additivity, Some(Additivity::Ratio));
    assert_eq!(m.numerator, ["avg_order__numerator"]);
    assert_eq!(m.denominator, ["avg_order__denominator"]);
    assert_eq!(
        m.formula.as_deref(),
        Some("avg_order__numerator / avg_order__denominator")
    );
    // the cube holds a sum and a count, never an AVG of the quotient
    let cube = t.outputs.iter().find(|o| o.id == "coarse").unwrap();
    let aggs: Vec<String> = cube
        .measures
        .iter()
        .map(|m| format!("{:?}", m.agg))
        .collect();
    assert_eq!(aggs, ["Sum", "Count"]);
    // and the coarse output is rolled up from the fine one with SUM and SUM of those components
    let plan = plan_cubes(&request(&t)).unwrap();
    let coarse = plan.outputs.iter().find(|o| o.id == "coarse").unwrap();
    assert_eq!(coarse.source, "fine", "{plan:#?}");
    assert!(
        coarse.sql.contains("SUM(") && !coarse.sql.contains("AVG("),
        "{}",
        coarse.sql
    );
}

#[test]
fn an_average_of_a_ratio_is_refused() {
    let t = translate(
        r#"
spec: kumosql/output-spec/v1
outputs:
  - id: o
    source: orders
    measures: [avg_of_avg, revenue.sum(), weird]
"#,
    );
    assert_eq!(reason(&t, "o", "avg_of_avg"), ReasonCode::AverageOfRatio);
}

#[test]
fn every_uncovered_measure_has_a_typed_reason() {
    let t = translate(
        r#"
spec: kumosql/output-spec/v1
outputs:
  - id: o
    source: orders
    group_by: [customers.shouted]
    measures: [revenue]
  - id: p
    source: orders
    measures:
      - avg_of_avg
      - dim_sum
      - weird
      - with_fn
      - bare
      - self_ref
      - missing_measure
      - {name: gold, expression: "amount.sum() { where: tier = 'gold' or tier = 'silver' }"}
      - {name: poly, expression: "items.price.sum() + items.skus.price.sum()"}
  - id: q
    source: nowhere
    measures: [revenue]
  - id: r
    source: sql_orders
    measures: [n]
  - id: s
    source: orders
    group_by: [customers]
    measures: [revenue]
"#,
    );
    assert_eq!(reason(&t, "o", "revenue"), ReasonCode::ComputedDimension);
    assert_eq!(
        reason(&t, "p", "dim_sum"),
        ReasonCode::AggregateAcrossOneJoin
    );
    assert_eq!(reason(&t, "p", "weird"), ReasonCode::AggregateOfMeasure);
    assert_eq!(reason(&t, "p", "with_fn"), ReasonCode::UnsupportedFunction);
    assert_eq!(reason(&t, "p", "bare"), ReasonCode::UnknownMeasure);
    assert_eq!(reason(&t, "p", "self_ref"), ReasonCode::CyclicMeasure);
    assert_eq!(
        reason(&t, "p", "missing_measure"),
        ReasonCode::UnknownMeasure
    );
    assert_eq!(reason(&t, "p", "gold"), ReasonCode::FilterNotRepresentable);
    assert_eq!(reason(&t, "p", "poly"), ReasonCode::NestedAggregatePath);
    assert_eq!(reason(&t, "q", "revenue"), ReasonCode::UnknownSource);
    assert_eq!(reason(&t, "r", "n"), ReasonCode::SourceNotATable);
    assert_eq!(reason(&t, "s", "revenue"), ReasonCode::NotADimension);
    // none of them is a covered measure
    assert_eq!(t.report.measures_covered, 0);
    assert_eq!(t.report.share_covered, 0.0);
    assert!(t.outputs.is_empty());
    for m in &t.report.measures {
        assert!(m.reason.is_some() && m.components.is_empty());
    }
}

#[test]
fn measure_filters_pick_and_arithmetic_are_planned_after_aggregation() {
    let t = translate(
        r#"
spec: kumosql/output-spec/v1
outputs:
  - id: o
    source: orders
    group_by: [customers.segment]
    measures:
      - gold_revenue
      - biggest
      - buyers
      - dollars
      - {name: split, expression: "pick revenue when customers.segment = 'a' pick order_count when customers.segment = 'b' else 0"}
      - {name: bad_split, expression: "pick revenue when amount > 5 else 0"}
"#,
    );
    let gold = find(&t, "o", "gold_revenue");
    assert!(gold.covered, "{gold:?}");
    let cube = &t.outputs[0];
    let gold_measure = cube
        .measures
        .iter()
        .find(|m| m.name == "gold_revenue")
        .unwrap();
    assert_eq!(gold_measure.filters.len(), 1);
    assert_eq!(gold_measure.filters[0].column, "shop.orders.tier");
    assert_eq!(
        find(&t, "o", "biggest").additivity,
        Some(Additivity::MinMax)
    );
    let buyers = find(&t, "o", "buyers");
    assert_eq!(buyers.additivity, Some(Additivity::Distinct));
    assert_eq!(
        buyers.components[0].column.as_deref(),
        Some("shop.orders.customer_id")
    );
    assert_eq!(
        find(&t, "o", "dollars").additivity,
        Some(Additivity::Additive)
    );
    let split = find(&t, "o", "split");
    assert!(split.covered, "{split:?}");
    assert_eq!(split.additivity, Some(Additivity::Conditional));
    let formula = split.formula.as_deref().unwrap();
    assert!(
        formula.starts_with("CASE WHEN") && !formula.contains("'a'"),
        "{formula}"
    );
    // a condition on a column that is not in the grain is not a function of the group
    assert_eq!(
        reason(&t, "o", "bad_split"),
        ReasonCode::PickConditionNotOnGrain
    );
    plan_cubes(&request(&t)).unwrap();
}

#[test]
fn a_spine_is_the_row_set_and_facts_are_left_joined_onto_it() {
    let t = translate(
        r#"
spec: kumosql/output-spec/v1
tables:
  - source: day_spine
    key: [shop_id, day]
outputs:
  - id: shop_days
    source: day_spine
    group_by: [shop_id, day]
    measures: [sales, visits]
"#,
    );
    assert!(find(&t, "shop_days", "sales").covered);
    assert!(find(&t, "shop_days", "visits").covered);
    let ids: Vec<&str> = t.outputs.iter().map(|o| o.id.as_str()).collect();
    assert_eq!(ids, ["shop_days", "shop_days.activity"]);
    let spine = &t.outputs[0];
    assert_eq!(spine.fact, "shop.day_spine");
    assert_eq!(spine.measures[0].name, "row_count");
    let facts = &t.outputs[1];
    assert_eq!(facts.fact, "shop.activity");
    assert_eq!(
        facts.group_by,
        ["shop.day_spine.shop_id", "shop.day_spine.day"]
    );
    assert_eq!(facts.joins[0].dim, "shop.day_spine");
    let merge = &t.report.merges[0];
    assert_eq!(merge.kind, "left_from_base");
    assert_eq!(merge.cubes.len(), 2);
    assert_eq!(
        find(&t, "shop_days", "sales").components[0].cube,
        "shop_days.activity"
    );
    let plan = plan_cubes(&request(&t)).unwrap();
    assert_eq!(plan.outputs.len(), 2);
}

#[test]
fn facts_cannot_join_back_to_a_base_without_a_declared_key() {
    let t = translate(
        r#"
spec: kumosql/output-spec/v1
outputs:
  - id: no_key
    source: keyless_spine
    group_by: [shop_id]
    measures: [total]
  - id: wrong_key
    source: day_spine
    group_by: [day]
    measures: [sales]
tables: []
"#,
    );
    assert_eq!(reason(&t, "no_key", "total"), ReasonCode::ReverseKeyUnknown);
    assert_eq!(
        reason(&t, "wrong_key", "sales"),
        ReasonCode::ReverseKeyUnknown
    );
}

#[test]
fn families_merge_full_outer_or_stack_and_name_their_cubes() {
    let t = translate(
        r#"
spec: kumosql/output-spec/v1
outputs:
  - id: side_by_side
    merge: full_outer
    keys: [region]
    families:
      - name: orders
        source: orders
        group_by: [customers.regions.region_name]
        measures: [revenue]
      - name: items
        source: order_items
        group_by: [region_name]
        measures: [units]
  - id: stacked
    merge: stack
    families:
      - name: a
        source: orders
        group_by: [customers.segment]
        measures: [revenue]
      - name: b
        source: orders
        group_by: [customers.segment]
        measures: [revenue]
  - id: mismatched
    merge: full_outer
    keys: [x, y]
    families:
      - name: a
        source: orders
        group_by: [customers.segment]
        measures: [revenue]
      - name: b
        source: orders
        group_by: [customers.segment]
        measures: [order_count]
  - id: clash
    merge: full_outer
    keys: [segment]
    families:
      - name: a
        source: orders
        group_by: [customers.segment]
        measures: [revenue]
      - name: b
        source: orders
        group_by: [customers.segment]
        measures: [revenue]
"#,
    );
    assert!(find(&t, "side_by_side", "revenue").covered);
    assert!(find(&t, "side_by_side", "units").covered);
    let merge = t
        .report
        .merges
        .iter()
        .find(|m| m.output == "side_by_side")
        .unwrap();
    assert_eq!(merge.kind, "full_outer");
    assert_eq!(merge.keys, ["region"]);
    let cubes: Vec<&str> = merge.cubes.iter().map(|c| c.cube.as_str()).collect();
    assert_eq!(cubes, ["side_by_side.orders", "side_by_side.items"]);
    // stacked families may repeat a measure name; each keeps its own cube
    let stacked: Vec<&MeasureCoverage> = t
        .report
        .measures
        .iter()
        .filter(|m| m.output == "stacked")
        .collect();
    assert!(stacked.iter().all(|m| m.covered));
    assert_eq!(
        t.report
            .merges
            .iter()
            .find(|m| m.output == "stacked")
            .unwrap()
            .kind,
        "stack"
    );
    for m in t
        .report
        .measures
        .iter()
        .filter(|m| m.output == "mismatched")
    {
        assert_eq!(
            m.reason.as_ref().unwrap().code,
            ReasonCode::MergeKeysMismatch
        );
    }
    let clash: Vec<&MeasureCoverage> = t
        .report
        .measures
        .iter()
        .filter(|m| m.output == "clash")
        .collect();
    assert!(clash[0].covered);
    assert_eq!(
        clash[1].reason.as_ref().unwrap().code,
        ReasonCode::DuplicateMeasureName
    );
    plan_cubes(&request(&t)).unwrap();
}

#[test]
fn row_filters_resolve_through_joins_and_keep_literals_out_of_reasons() {
    let t = translate(
        r#"
spec: kumosql/output-spec/v1
outputs:
  - id: o
    source: orders
    group_by: [customers.segment]
    where:
      - {column: customers.regions.region_name, op: "=", value: private_marker}
    measures: [revenue]
  - id: bad
    source: orders
    where:
      - {column: items.sku, op: "=", value: private_marker}
    measures: [revenue]
"#,
    );
    let cube = &t.outputs[0];
    assert_eq!(cube.filters[0].column, "shop.customers>shop.regions.name");
    assert_eq!(cube.joins.len(), 2);
    let bad = find(&t, "bad", "revenue");
    assert_eq!(bad.reason.as_ref().unwrap().code, ReasonCode::JoinFansOut);
    let text = serde_json::to_string(&t.report).unwrap();
    assert!(!text.contains("private_marker"));
    for m in &t.report.measures {
        if let Some(r) = &m.reason {
            assert!(!r.detail.contains("private_marker"), "{r:?}");
        }
    }
}

#[test]
fn specs_that_cannot_be_read_are_refused_by_position() {
    for (text, field) in [
        ("spec: other\noutputs: []\n", "spec"),
        ("spec: kumosql/output-spec/v1\noutputs: []\n", "outputs"),
        (
            "spec: kumosql/output-spec/v1\noutputs:\n  - id: a\n    measures: [x]\n",
            "outputs[0].source",
        ),
        (
            "spec: kumosql/output-spec/v1\noutputs:\n  - id: a\n    source: s\n    measures: [x]\n  - id: a\n    source: s\n    measures: [x]\n",
            "outputs[1].id",
        ),
        (
            "spec: kumosql/output-spec/v1\noutputs:\n  - id: a\n    source: s\n    families: []\n    measures: [x]\n    merge: stack\n",
            "outputs[0].merge",
        ),
    ] {
        let e = parse_output_spec(text).unwrap_err();
        assert!(e.0.starts_with(field), "{field}: {}", e.0);
    }
    let e = parse_output_spec("{\"spec\": \"private_marker\"").unwrap_err();
    assert!(!e.0.contains("private_marker"), "{}", e.0);
    let e = parse_output_spec("spec: [private_marker").unwrap_err();
    assert!(!e.0.contains("private_marker"), "{}", e.0);
    // JSON works as well as YAML
    let json = r#"{"spec":"kumosql/output-spec/v1","outputs":[{"id":"a","source":"orders","measures":["revenue",{"name":"n","expression":"count()"}]}]}"#;
    assert_eq!(
        parse_output_spec(json).unwrap().outputs[0].measures.len(),
        2
    );
}

#[test]
fn two_outputs_over_one_fact_share_cubes_in_the_plan() {
    let t = translate(
        r#"
spec: kumosql/output-spec/v1
tables:
  - source: orders
    rows: 5000000
outputs:
  - id: by_segment
    source: orders
    group_by: [customers.segment]
    measures: [revenue, order_count]
  - id: by_region
    source: orders
    group_by: [customers.regions.region_name]
    measures: [revenue, order_count]
"#,
    );
    assert_eq!(t.report.share_covered, 1.0);
    let plan = plan_cubes(&request(&t)).unwrap();
    assert_eq!(plan.outputs.len(), 2);
    assert!(plan.planned_cost <= plan.naive_cost);
}

#[test]
fn joins_that_cannot_be_shown_many_to_one_are_refused_with_their_own_reason() {
    let t = translate(
        r#"
spec: kumosql/output-spec/v1
outputs:
  - id: range_join
    source: orders_x
    group_by: [bands.label]
    measures: [revenue]
  - id: filtered_dim
    source: orders_x
    group_by: [active.segment]
    measures: [revenue]
"#,
    );
    assert_eq!(
        reason(&t, "range_join", "revenue"),
        ReasonCode::JoinConditionUnreadable
    );
    assert_eq!(
        reason(&t, "filtered_dim", "revenue"),
        ReasonCode::JoinedSourceFiltered
    );
    assert!(t.outputs.is_empty());
}

#[test]
fn joined_facts_need_the_whole_key_of_the_base_not_a_part_of_it() {
    // the join uses shop_id only, but a spine row is one shop and day: joining facts back on the
    // shop alone would repeat every spine row once per day
    let t = translate(
        r#"
spec: kumosql/output-spec/v1
tables:
  - source: keyless_spine
    key: [shop_id, day]
outputs:
  - id: partial
    source: keyless_spine
    group_by: [shop_id]
    measures: [total]
"#,
    );
    assert_eq!(
        reason(&t, "partial", "total"),
        ReasonCode::ReverseKeyUnknown
    );
    // with the join columns as the key, the same output is planned
    let t = translate(
        r#"
spec: kumosql/output-spec/v1
tables:
  - source: keyless_spine
    key: [shop_id]
outputs:
  - id: whole
    source: keyless_spine
    group_by: [shop_id]
    measures: [total]
"#,
    );
    assert!(find(&t, "whole", "total").covered);
    assert_eq!(
        t.report.join_plans[1].joins[0].steps[0].evidence,
        "base_key_declared"
    );
}

#[test]
fn a_ratio_is_never_rebuilt_from_averaged_parts() {
    // a finer cube of ratios would be wrong to average: the planned cube holds the parts
    let t = translate(
        r#"
spec: kumosql/output-spec/v1
outputs:
  - id: by_day
    source: orders
    group_by: [placed_on]
    measures: [avg_order]
  - id: total
    source: orders
    measures: [avg_order]
"#,
    );
    for cube in &t.outputs {
        for m in &cube.measures {
            assert!(
                !matches!(m.agg, kumosql_analysis::cube_plan::Agg::Avg),
                "{}: {m:?}",
                cube.id
            );
        }
    }
    let plan = plan_cubes(&request(&t)).unwrap();
    let total = plan.outputs.iter().find(|o| o.id == "total").unwrap();
    assert!(!total.sql.contains("AVG("), "{}", total.sql);
    // and a measure that really is an average stays an AVG, decomposed by the planner
    let t = translate(
        r#"
spec: kumosql/output-spec/v1
outputs:
  - id: o
    source: orders
    measures:
      - {name: mean_amount, expression: "amount.avg()"}
"#,
    );
    assert_eq!(
        find(&t, "o", "mean_amount").additivity,
        Some(Additivity::Decomposable)
    );
}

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

/// A covered measure no cube holds: why, and the query over the base tables.
fn from_base<'a>(t: &'a Translation, output: &str, name: &str) -> (ReasonCode, &'a str) {
    let m = find(t, output, name);
    assert!(m.covered && m.components.is_empty(), "{m:#?}");
    let base = m.base_table.as_ref().expect("a base table query");
    (base.reason.code, &base.sql)
}

fn request(t: &Translation) -> CubePlanRequest {
    serde_json::from_value(serde_json::json!({
        "request": CUBE_PLAN_REQUEST,
        "tables": t.tables,
        "outputs": t.outputs,
    }))
    .unwrap()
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
fn a_join_that_can_fan_out_is_never_rolled_up_as_many_to_one() {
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
    // read from the base tables, each order counted once by its primary key
    let (code, sql) = from_base(&t, "by_item", "revenue");
    assert_eq!(code, ReasonCode::JoinFansOut);
    assert!(
        sql.contains("SUM(DISTINCT") && sql.contains("base.order_id"),
        "{sql}"
    );
    let (code, sql) = from_base(&t, "by_item", "order_count");
    assert_eq!(code, ReasonCode::JoinFansOut);
    assert!(sql.contains("COUNT(DISTINCT base.order_id)"), "{sql}");
    // `.day` is a timeframe to Malloy, so `serve` cannot read the group-by either
    assert_eq!(reason(&t, "by_calendar", "revenue"), ReasonCode::CrossJoin);
    assert!(find(&t, "by_calendar", "revenue").serve_refusal.is_some());
    assert!(find(&t, "by_customer", "revenue").covered);
    assert_eq!(t.report.measures_total, 5);
    assert_eq!(t.report.measures_covered, 4);
    assert_eq!(t.report.measures_rolled_up, 2);
    assert_eq!(t.report.measures_from_base_table, 2);
    assert_eq!(t.report.share_covered, 0.8);
    // no cube was built for the fanned-out output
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
      - {name: gold, expression: "amount.sum() { where: tier = 'gold' or amount > 100 }"}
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
    assert_eq!(
        from_base(&t, "o", "revenue").0,
        ReasonCode::ComputedDimension
    );
    assert_eq!(
        from_base(&t, "p", "dim_sum").0,
        ReasonCode::AggregateAcrossOneJoin
    );
    assert_eq!(reason(&t, "p", "weird"), ReasonCode::AggregateOfMeasure);
    assert_eq!(
        find(&t, "p", "with_fn").formula.as_deref(),
        Some("ROUND(with_fn__part)")
    );
    assert_eq!(reason(&t, "p", "bare"), ReasonCode::UnknownMeasure);
    assert_eq!(reason(&t, "p", "self_ref"), ReasonCode::CyclicMeasure);
    assert_eq!(
        reason(&t, "p", "missing_measure"),
        ReasonCode::UnknownMeasure
    );
    assert_eq!(
        find(&t, "p", "gold").components[0].expr.as_deref(),
        Some("CASE WHEN (f.tier = 'gold') OR (f.amount > 100) THEN f.amount END")
    );
    assert_eq!(reason(&t, "p", "poly"), ReasonCode::NestedAggregatePath);
    assert_eq!(reason(&t, "q", "revenue"), ReasonCode::UnknownSource);
    assert_eq!(reason(&t, "r", "n"), ReasonCode::SourceNotATable);
    assert_eq!(reason(&t, "s", "revenue"), ReasonCode::NotADimension);
    assert_eq!(t.report.measures_covered, 4);
    assert_eq!(t.report.measures_rolled_up, 2);
    assert_eq!(t.outputs.len(), 1);
    for m in t.report.measures.iter().filter(|m| !m.covered) {
        assert!(m.reason.is_some() && m.next_step.is_some() && m.components.is_empty());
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
    // the fanned-out filter is read from the base tables; only its query holds the literal
    let (code, sql) = from_base(&t, "bad", "revenue");
    assert_eq!(code, ReasonCode::JoinFansOut);
    assert!(sql.contains("private_marker"), "{sql}");
    let mut report = t.report.clone();
    for m in &mut report.measures {
        m.base_table.iter_mut().for_each(|b| b.sql.clear());
    }
    assert!(!serde_json::to_string(&report)
        .unwrap()
        .contains("private_marker"));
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
    // `serve` takes a join_one at its word, and says so
    let m = find(&t, "range_join", "revenue");
    assert_eq!(
        from_base(&t, "range_join", "revenue").0,
        ReasonCode::JoinConditionUnreadable
    );
    let assumptions = &m.base_table.as_ref().unwrap().assumptions;
    assert!(
        assumptions.iter().any(|a| a.contains("at most one row")),
        "{assumptions:?}"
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

#[test]
fn nullif_zero_ratio_denominators_decompose_and_emit_guarded_formula() {
    let malloy = r#"
source: orders is bigquery.table('shop.orders') extend {
  primary_key: order_id
  measure: revenue is amount.sum()
  measure: order_count is count()
  measure: safe_avg is revenue / nullif(order_count, 0)
  measure: safe_avg_float is revenue / nullif(order_count, 0.0)
  measure: safe_avg_upper is revenue / NULLIF(order_count, 0)
  measure: safe_compound is revenue / nullif(order_count + refunds.sum(), 0)
  measure: avg_of_safe is safe_avg.avg()
  measure: bad_nonzero is revenue / nullif(order_count, 1)
  measure: bad_neg is revenue / nullif(order_count, -1)
  measure: bad_arity is revenue / nullif(order_count)
  measure: bad_standalone is nullif(amount.sum(), 0)
}
"#;
    let model = read_malloy_files(&[("shop.malloy".to_string(), malloy.to_string())]);
    let spec = parse_output_spec(
        r#"
spec: kumosql/output-spec/v1
outputs:
  - id: by_day
    source: orders
    group_by: [order_date]
    measures:
      - safe_avg
      - safe_avg_float
      - safe_avg_upper
      - safe_compound
      - avg_of_safe
      - bad_nonzero
      - bad_neg
      - bad_arity
      - bad_standalone
  - id: total
    source: orders
    measures: [safe_avg]
"#,
    )
    .unwrap();
    let t = translate_output_spec(&model, &spec).unwrap();

    for name in ["safe_avg", "safe_avg_float", "safe_avg_upper"] {
        let m = find(&t, "by_day", name);
        assert!(m.covered, "{name}: {m:?}");
        assert_eq!(m.additivity, Some(Additivity::Ratio));
        assert_eq!(m.numerator.len(), 1);
        assert_eq!(m.denominator.len(), 1);
        let formula = m.formula.as_deref().unwrap();
        assert_eq!(
            formula,
            format!("{} / NULLIF({}, 0)", m.numerator[0], m.denominator[0])
        );
    }
    let comp = find(&t, "by_day", "safe_compound");
    assert!(comp.covered, "{comp:?}");
    assert_eq!(comp.additivity, Some(Additivity::Ratio));
    assert_eq!(comp.denominator.len(), 2);
    assert!(
        comp.formula.as_deref().unwrap().contains("NULLIF("),
        "{:?}",
        comp.formula
    );

    // Negative checks
    assert_eq!(
        reason(&t, "by_day", "avg_of_safe"),
        ReasonCode::AverageOfRatio
    );
    // `nullif` with another value, or around one aggregate, is read as `serve` reads it
    for read in ["bad_nonzero", "bad_neg", "bad_standalone"] {
        let m = find(&t, "by_day", read);
        assert!(
            m.covered && m.formula.as_deref().unwrap().contains("NULLIF("),
            "{m:#?}"
        );
    }
    assert_eq!(
        reason(&t, "by_day", "bad_arity"),
        ReasonCode::UnsupportedExpression
    );

    // Roll-up still decomposes into SUM/COUNT without AVG
    let plan = plan_cubes(&request(&t)).unwrap();
    let total = plan.outputs.iter().find(|o| o.id == "total").unwrap();
    assert_eq!(total.source, "by_day", "{plan:#?}");
    assert!(total.sql.contains("SUM(") && !total.sql.contains("AVG("));
}

#[test]
fn schema_file_disambiguates_struct_field_paths_from_join_aliases() {
    use kumosql_analysis::cube_semantic::translate_output_spec_with_schema;
    use kumosql_pipeline::schema_file::SchemaFile;

    let schema = SchemaFile::parse(
        r#"{
          "shop.orders": {
            "fields": [
              {"name": "order_id", "type": "INT64"},
              {"name": "amount", "type": "FLOAT64"},
              {"name": "meta", "type": "RECORD", "fields": [
                {"name": "customer_id", "type": "INT64"},
                {"name": "channel", "type": "STRING"}
              ]},
              {"name": "billing", "type": "RECORD", "fields": [
                {"name": "tax", "type": "FLOAT64"},
                {"name": "address", "type": "RECORD", "fields": [
                  {"name": "city", "type": "STRING"},
                  {"name": "country", "type": "STRING"}
                ]}
              ]},
              {"name": "tags", "type": "RECORD", "mode": "REPEATED", "fields": [
                {"name": "label", "type": "STRING"}
              ]}
            ]
          },
          "shop.customers": {
            "fields": [
              {"name": "info", "type": "RECORD", "fields": [
                {"name": "id", "type": "INT64"},
                {"name": "segment", "type": "STRING"}
              ]}
            ]
          },
          "shop.order_items": {
            "fields": [
              {"name": "order_id", "type": "INT64"},
              {"name": "meta", "type": "RECORD", "fields": [
                {"name": "price", "type": "FLOAT64"}
              ]}
            ]
          }
        }"#,
        "schema.json",
    )
    .unwrap();

    let malloy = r#"
source: customers is bigquery.table('shop.customers') extend {
  primary_key: customer_id
}
source: order_items is bigquery.table('shop.order_items')
source: orders is bigquery.table('shop.orders') extend {
  primary_key: order_id
  join_one: customers on meta.customer_id = customers.info.id
  join_many: items is order_items on order_id = items.order_id
  measure: tax_total is billing.tax.sum()
  measure: cities is count(billing.address.city)
  measure: us_tax is billing.tax.sum() { where: billing.address.country = 'US' }
  measure: item_meta_price is items.meta.price.sum()
  measure: bare_struct is billing.tax
  measure: unknown_prefix is ghost.amount.sum()
  measure: repeated_field is tags.label.sum()
  measure: non_record is amount.sub.sum()
}
"#;
    let model = read_malloy_files(&[("shop.malloy".to_string(), malloy.to_string())]);
    let spec = parse_output_spec(
        r#"
spec: kumosql/output-spec/v1
outputs:
  - id: by_city
    source: orders
    group_by: [billing.address.city, customers.info.segment]
    where:
      - {column: meta.channel, op: "=", value: web}
    measures:
      - tax_total
      - cities
      - us_tax
      - item_meta_price
      - bare_struct
      - unknown_prefix
      - repeated_field
      - non_record
"#,
    )
    .unwrap();

    // With SchemaFile: valid STRUCT paths resolve and emit clean SQL without bogus backticks.
    let t = translate_output_spec_with_schema(&model, &spec, Some(&schema)).unwrap();
    assert!(find(&t, "by_city", "tax_total").covered);
    assert!(find(&t, "by_city", "cities").covered);
    assert!(find(&t, "by_city", "us_tax").covered);
    assert!(find(&t, "by_city", "item_meta_price").covered);
    assert_eq!(
        reason(&t, "by_city", "bare_struct"),
        ReasonCode::BareColumnInMeasure
    );
    assert_eq!(
        reason(&t, "by_city", "unknown_prefix"),
        ReasonCode::UnknownJoin
    );
    assert_eq!(
        reason(&t, "by_city", "repeated_field"),
        ReasonCode::UnknownJoin
    );
    assert_eq!(reason(&t, "by_city", "non_record"), ReasonCode::UnknownJoin);

    let plan = plan_cubes(&request(&t)).unwrap();
    let main_out = plan.outputs.iter().find(|o| o.id == "by_city").unwrap();
    assert!(
        main_out.sql.contains("f.billing.address.city"),
        "{}",
        main_out.sql
    );
    assert!(
        main_out.sql.contains("f.meta.customer_id = "),
        "{}",
        main_out.sql
    );
    assert!(main_out.sql.contains(".info.id"), "{}", main_out.sql);
    assert!(
        main_out.sql.contains("f.billing.address.country = 'US'"),
        "{}",
        main_out.sql
    );
    assert!(
        !main_out.sql.contains("`billing.address.city`"),
        "{}",
        main_out.sql
    );

    // Without SchemaFile: STRUCT paths remain refused.
    let t_no_schema = translate_output_spec(&model, &spec).unwrap();
    assert_eq!(
        reason(&t_no_schema, "by_city", "tax_total"),
        ReasonCode::UnknownJoin
    );
    let join_only_spec = parse_output_spec(
        r#"
spec: kumosql/output-spec/v1
outputs:
  - id: by_cust
    source: orders
    group_by: [customers.segment]
    measures: [tax_total]
"#,
    )
    .unwrap();
    let t_join_no_schema = translate_output_spec(&model, &join_only_spec).unwrap();
    assert_eq!(
        reason(&t_join_no_schema, "by_cust", "tax_total"),
        ReasonCode::JoinConditionUnreadable
    );
}

#[test]
fn richer_where_filters_and_filtered_measure_references() {
    let malloy = r#"
source: orders is bigquery.table('shop.orders') extend {
  primary_key: order_id
  dimension: is_paid_or_shipped is status = 'paid' or status = 'shipped'
  dimension: is_valid is is_paid_or_shipped and is_active and not is_cancelled
  dimension: cyc_a is cyc_b
  dimension: cyc_b is cyc_a
  dimension: bad_dim is upper(status)
  dimension: is_void is status = 'void' or status = 'test'
  measure: revenue is amount.sum()
  measure: order_count is count()
  measure: avg_order is revenue / nullif(order_count, 0)
  measure: paid_rev is amount.sum() { where: status = 'paid' or status = 'shipped' }
  measure: active_rev is amount.sum() { where: is_active and not is_cancelled }
  measure: null_shipped is count() { where: shipped_at is null }
  measure: nonnull_shipped is count() { where: shipped_at is not null }
  measure: combo is amount.sum() { where: (status = 'paid' or status = 'shipped') and is_active }
  measure: not_void is amount.sum() { where: not is_void }
  measure: dim_inlined is amount.sum() { where: is_valid }
  measure: ref_filtered is paid_rev { where: is_active }
  measure: ratio_filtered is avg_order { where: status = 'paid' }
  measure: bad_cross_or is amount.sum() { where: status = 'paid' or is_active }
  measure: bad_null_or is amount.sum() { where: status = 'paid' or status is null }
  measure: bad_cyc_dim is amount.sum() { where: cyc_a }
  measure: bad_expr_dim is amount.sum() { where: bad_dim }
  measure: bad_cyc_meas is bad_cyc_meas { where: is_active }
  measure: bad_empty_where is amount.sum() { where: }
  measure: bad_block is revenue { other: 1 }
}
"#;
    let model = read_malloy_files(&[("shop.malloy".to_string(), malloy.to_string())]);
    let spec = parse_output_spec(
        r#"
spec: kumosql/output-spec/v1
outputs:
  - id: o
    source: orders
    group_by: [order_date]
    measures:
      - paid_rev
      - active_rev
      - null_shipped
      - nonnull_shipped
      - combo
      - not_void
      - dim_inlined
      - ref_filtered
      - ratio_filtered
      - bad_cross_or
      - bad_null_or
      - bad_cyc_dim
      - bad_expr_dim
      - bad_cyc_meas
      - bad_empty_where
      - bad_block
"#,
    )
    .unwrap();
    let t = translate_output_spec(&model, &spec).unwrap();
    for name in [
        "paid_rev",
        "active_rev",
        "null_shipped",
        "nonnull_shipped",
        "combo",
        "not_void",
        "dim_inlined",
        "ref_filtered",
        "ratio_filtered",
    ] {
        assert!(
            find(&t, "o", name).covered,
            "{name}: {:?}",
            find(&t, "o", name)
        );
    }

    let cube = &t.outputs[0];
    let mf = |n: &str| {
        let comp = find(&t, "o", n).components[0].name.clone();
        &cube
            .measures
            .iter()
            .find(|m| m.name == comp)
            .unwrap()
            .filters
    };
    let raw_mf = |comp: &str| {
        &cube
            .measures
            .iter()
            .find(|m| m.name == comp)
            .unwrap()
            .filters
    };
    assert_eq!(
        mf("paid_rev")[0].op,
        kumosql_analysis::cube_plan::FilterOp::In
    );
    assert_eq!(
        mf("not_void")[0].op,
        kumosql_analysis::cube_plan::FilterOp::NotIn
    );
    assert_eq!(
        mf("null_shipped")[0].op,
        kumosql_analysis::cube_plan::FilterOp::IsNull
    );
    assert_eq!(
        mf("nonnull_shipped")[0].op,
        kumosql_analysis::cube_plan::FilterOp::IsNotNull
    );
    assert_eq!(mf("combo").len(), 2);
    assert_eq!(mf("dim_inlined").len(), 3);
    // Filtered measure ref combines inner OR-as-IN with outer is_active via AND
    assert_eq!(mf("ref_filtered").len(), 2);
    // Filtered ratio preserves Ratio additivity and applies filter to both numerator & denominator
    let rf = find(&t, "o", "ratio_filtered");
    assert_eq!(rf.additivity, Some(Additivity::Ratio));
    assert!(rf.formula.as_deref().unwrap().contains("NULLIF("));
    assert_eq!(raw_mf(&rf.numerator[0]).len(), 1);
    assert_eq!(raw_mf(&rf.denominator[0]).len(), 1);

    // Negative checks
    for read in ["bad_cross_or", "bad_null_or"] {
        let m = find(&t, "o", read);
        let expr = m.components[0].expr.as_deref().unwrap();
        assert!(expr.contains(" OR "), "{expr}");
    }
    for bad in ["bad_cyc_dim", "bad_expr_dim", "bad_empty_where"] {
        assert_eq!(
            reason(&t, "o", bad),
            ReasonCode::FilterNotRepresentable,
            "{bad}"
        );
    }
    assert_eq!(reason(&t, "o", "bad_cyc_meas"), ReasonCode::CyclicMeasure);
    assert_eq!(
        reason(&t, "o", "bad_block"),
        ReasonCode::UnsupportedExpression
    );

    plan_cubes(&request(&t)).unwrap();
}

#[test]
fn synthetic_concat_primary_keys_unpack_for_grain_and_join_checks() {
    let malloy = r#"
source: events is bigquery.table('shop.events')
source: daily_good is bigquery.table('shop.daily_good') extend {
  dimension: pk is concat(shop_id, '|', day)
  primary_key: pk
  join_many: events on shop_id = events.shop_id and day = events.day
  measure: total is events.amount.sum()
}
source: daily_cast is bigquery.table('shop.daily_cast') extend {
  dimension: pk is concat(coalesce(cast(shop_id as string), ''), '-', coalesce(safe_cast(day as string), ''))
  primary_key: pk
  join_many: events on shop_id = events.shop_id and day = events.day
  measure: total is events.amount.sum()
}
source: daily_no_sep is bigquery.table('shop.daily_no_sep') extend {
  dimension: pk is concat(shop_id, day)
  primary_key: pk
  join_many: events on shop_id = events.shop_id and day = events.day
  measure: total is events.amount.sum()
}
source: daily_empty_sep is bigquery.table('shop.daily_empty_sep') extend {
  dimension: pk is concat(shop_id, '', day)
  primary_key: pk
  join_many: events on shop_id = events.shop_id and day = events.day
  measure: total is events.amount.sum()
}
source: daily_opaque is bigquery.table('shop.daily_opaque') extend {
  dimension: pk is concat(shop_id, '|', upper(day))
  primary_key: pk
  join_many: events on shop_id = events.shop_id and day = events.day
  measure: total is events.amount.sum()
}
source: daily_hash is bigquery.table('shop.daily_hash') extend {
  dimension: pk is md5(shop_id)
  primary_key: pk
  join_many: events on shop_id = events.shop_id
  measure: total is events.amount.sum()
}
source: daily_const is bigquery.table('shop.daily_const') extend {
  dimension: pk is concat('a', '|', 'b')
  primary_key: pk
  join_many: events on shop_id = events.shop_id
  measure: total is events.amount.sum()
}
source: daily_partial_join is bigquery.table('shop.daily_partial_join') extend {
  dimension: pk is concat(shop_id, '|', day)
  primary_key: pk
  join_many: events on shop_id = events.shop_id
  measure: total is events.amount.sum()
}
source: ref_good is bigquery.table('shop.ref_good') extend {
  join_one: daily_good on shop_id = daily_good.shop_id and day = daily_good.day
  measure: n is count()
}
source: ref_with is bigquery.table('shop.ref_with') extend {
  join_one: daily_good with pk
  measure: n is count()
}
"#;
    let model = read_malloy_files(&[("shop.malloy".to_string(), malloy.to_string())]);
    let spec = parse_output_spec(
        r#"
spec: kumosql/output-spec/v1
outputs:
  - id: good
    source: daily_good
    group_by: [shop_id, day]
    measures: [total]
  - id: cast_pk
    source: daily_cast
    group_by: [shop_id, day]
    measures: [total]
  - id: partial
    source: daily_good
    group_by: [shop_id]
    measures: [total]
  - id: ref_declared
    source: ref_good
    group_by: [daily_good.label]
    measures: [n]
  - id: ref_bad_with
    source: ref_with
    group_by: [daily_good.label]
    measures: [n]
  - id: partial_join
    source: daily_partial_join
    group_by: [shop_id]
    measures: [total]
  - id: no_sep
    source: daily_no_sep
    group_by: [shop_id, day]
    measures: [total]
  - id: empty_sep
    source: daily_empty_sep
    group_by: [shop_id, day]
    measures: [total]
  - id: opaque
    source: daily_opaque
    group_by: [shop_id, day]
    measures: [total]
  - id: hash
    source: daily_hash
    group_by: [shop_id]
    measures: [total]
  - id: const_only
    source: daily_const
    group_by: [shop_id]
    measures: [total]
"#,
    )
    .unwrap();
    let t = translate_output_spec(&model, &spec).unwrap();
    assert!(find(&t, "good", "total").covered);
    assert!(find(&t, "cast_pk", "total").covered);
    assert!(find(&t, "partial", "total").covered);
    let good_tbl = t
        .tables
        .iter()
        .find(|tb| tb.name == "shop.daily_good")
        .unwrap();
    assert_eq!(good_tbl.key, ["shop_id", "day"]);
    let cast_tbl = t
        .tables
        .iter()
        .find(|tb| tb.name == "shop.daily_cast")
        .unwrap();
    assert_eq!(cast_tbl.key, ["shop_id", "day"]);
    assert!(find(&t, "ref_declared", "n").covered);
    let ref_plan = t
        .report
        .join_plans
        .iter()
        .find(|p| p.cube == "ref_declared")
        .unwrap();
    assert_eq!(ref_plan.joins[0].steps[0].evidence, "declared_key");
    assert_eq!(
        from_base(&t, "ref_bad_with", "n").0,
        ReasonCode::JoinKeyComputed
    );

    // Negative checks
    for bad in [
        "partial_join",
        "no_sep",
        "empty_sep",
        "opaque",
        "hash",
        "const_only",
    ] {
        assert_eq!(
            reason(&t, bad, "total"),
            ReasonCode::ReverseKeyUnknown,
            "{bad}"
        );
    }

    plan_cubes(&request(&t)).unwrap();
}

#[test]
fn product_level_output_spec_tracks_grain_defaults_nullable_derived_invariants_and_exclusions() {
    use kumosql_analysis::cube_semantic::validate_readonly_expr;

    let spec = parse_output_spec(
        r#"
spec: kumosql/output-spec/v1
product:
  name: daily_sales_summary
  description: Consolidated daily order and refund metrics
  grain: [placed_on, region_name, channel]
  row_kinds:
    - name: orders
      description: Completed order aggregates
    - name: returns
      description: Refund aggregates
invariants:
  - name: non_negative_revenue
    condition: revenue >= 0
  - name: positive_order_count
    row_kind: orders
    condition: order_count > 0
non_semantic:
  - name: legacy_export_flag
    reason: Presentation-only flag kept outside semantic layer
gaps:
  - name: net_margin
    reason: Cost of goods table not yet modeled
    owner: analytics-eng
outputs:
  - id: orders_by_region
    source: orders
    row_kind: orders
    scope: "status = 'paid'"
    group_by: [placed_on, customers.regions.region_name]
    measures:
      - revenue
      - {name: order_count}
      - {name: avg_order, expression: "revenue / nullif(order_count, 0)", nullable: true}
    derived_columns:
      - name: revenue_per_order
        expr: "SAFE_DIVIDE(revenue, NULLIF(order_count, 0))"
        nullable: true
        description: Post-aggregation average order value
    non_semantic:
      - name: audit_note
        reason: Free-text annotation
    gaps:
      - name: discount_amount
        reason: Pending promotion attribution source
"#,
    )
    .unwrap();
    let t = translate_output_spec(&model(), &spec).unwrap();
    assert_eq!(t.report.measures_total, 3);
    assert_eq!(t.report.measures_covered, 3);
    assert!(find(&t, "orders_by_region", "avg_order").nullable);
    assert!(!find(&t, "orders_by_region", "revenue").nullable);
    assert!(!find(&t, "orders_by_region", "order_count").nullable);

    let meta = &t.report.output_specs[0];
    assert_eq!(meta.output, "orders_by_region");
    assert_eq!(meta.row_kind.as_deref(), Some("orders"));
    assert_eq!(meta.scope.as_deref(), Some("status = 'paid'"));
    assert_eq!(meta.omitted_grain, vec!["channel"]);
    assert_eq!(meta.derived_columns.len(), 1);
    assert_eq!(meta.derived_columns[0].name, "revenue_per_order");
    assert!(meta.derived_columns[0].nullable);
    assert_eq!(meta.non_semantic.len(), 1);
    assert_eq!(meta.gaps.len(), 1);
    assert_eq!(t.report.invariants.len(), 2);
    assert_eq!(t.report.non_semantic.len(), 1);
    assert_eq!(t.report.gaps.len(), 1);

    // Valid read-only expressions pass; unsafe ones are rejected without echoing values.
    assert!(validate_readonly_expr("revenue >= 0"));
    assert!(validate_readonly_expr(
        "CASE WHEN order_count > 0 THEN revenue / order_count ELSE NULL END"
    ));
    assert!(validate_readonly_expr("status = 'paid' AND amount > 0"));
    assert!(validate_readonly_expr("refund_rate BETWEEN 0 AND 1"));
    assert!(validate_readonly_expr("revenue >= 0 -- trailing comment"));

    for bad_expr in [
        "",
        "   ",
        "DELETE FROM shop.orders",
        "DROP TABLE shop.orders",
        "INSERT INTO shop.orders VALUES (1)",
        "UPDATE shop.orders SET amount = 0",
        "1); DROP TABLE shop.orders; --",
        "1) UNION ALL SELECT 1 --",
        "1) AS _a, (2",
        "EXISTS (SELECT 1 FROM shop.orders)",
        "revenue >=",
    ] {
        assert!(
            !validate_readonly_expr(bad_expr),
            "should reject {bad_expr:?}"
        );
        let err = parse_output_spec(&format!(
            r#"
spec: kumosql/output-spec/v1
invariants:
  - name: bad_inv
    condition: {}
outputs:
  - id: o
    source: orders
    measures: [revenue]
"#,
            serde_json::to_string(bad_expr).unwrap()
        ))
        .unwrap_err();
        assert!(err.0.contains("invariants[0].condition"), "{err}");
        if !bad_expr.trim().is_empty() {
            assert!(!err.0.contains(bad_expr), "error leaked expression: {err}");
        }
    }

    // Undeclared row_kind rejected on both output and invariant.
    let err = parse_output_spec(
        r#"
spec: kumosql/output-spec/v1
product:
  row_kinds: [{name: orders}]
outputs:
  - id: o
    source: orders
    row_kind: unknown_kind
    measures: [revenue]
"#,
    )
    .unwrap_err();
    assert!(err.0.contains("row_kind"), "{err}");

    let err = parse_output_spec(
        r#"
spec: kumosql/output-spec/v1
product:
  row_kinds: [{name: orders}]
invariants:
  - name: bad_rk
    row_kind: unknown_kind
    condition: revenue >= 0
outputs:
  - id: o
    source: orders
    measures: [revenue]
"#,
    )
    .unwrap_err();
    assert!(err.0.contains("invariants[0].row_kind"), "{err}");

    // Bad SQL in derived_columns and scope rejected.
    let err = parse_output_spec(
        r#"
spec: kumosql/output-spec/v1
outputs:
  - id: o
    source: orders
    measures: [revenue]
    derived_columns:
      - {name: bad_col, expr: "1); DROP TABLE shop.orders; --"}
"#,
    )
    .unwrap_err();
    assert!(err.0.contains("derived_columns[0].expr"), "{err}");

    let err = parse_output_spec(
        r#"
spec: kumosql/output-spec/v1
outputs:
  - id: o
    source: orders
    scope: "DROP TABLE shop.orders"
    measures: [revenue]
"#,
    )
    .unwrap_err();
    assert!(err.0.contains("outputs[0].scope"), "{err}");

    // Legacy v1 specs omit all empty additive fields when serialized.
    let legacy = parse_output_spec(
        "spec: kumosql/output-spec/v1\noutputs:\n  - id: a\n    source: orders\n    measures: [revenue]\n",
    )
    .unwrap();
    let legacy_t = translate_output_spec(&model(), &legacy).unwrap();
    let report_json = serde_json::to_value(&legacy_t.report).unwrap();
    for key in [
        "product",
        "output_specs",
        "invariants",
        "non_semantic",
        "gaps",
    ] {
        assert!(report_json.get(key).is_none(), "unexpected key {key}");
    }
    assert!(report_json["measures"][0].get("nullable").is_none());
}

#[test]
fn load_output_spec_resolves_split_family_files_and_blocks_path_traversal() {
    use kumosql_analysis::cube_semantic::load_output_spec;

    let tmp = tempfile::tempdir().unwrap();
    let fam_dir = tmp.path().join("families");
    std::fs::create_dir_all(&fam_dir).unwrap();
    std::fs::write(
        fam_dir.join("orders.yaml"),
        r#"
- id: orders_summary
  source: orders
  row_kind: orders
  group_by: [placed_on]
  measures: [revenue, order_count]
"#,
    )
    .unwrap();
    std::fs::write(
        fam_dir.join("regions.json"),
        r#"{
  "outputs": [
    {
      "id": "orders_by_region",
      "source": "orders",
      "row_kind": "orders",
      "group_by": ["placed_on", "customers.regions.region_name"],
      "measures": ["revenue"]
    }
  ]
}"#,
    )
    .unwrap();
    let root = tmp.path().join("product.yaml");
    std::fs::write(
        &root,
        r#"
spec: kumosql/output-spec/v1
product:
  name: daily_sales_summary
  grain: [placed_on, region_name]
  row_kinds: [{name: orders}]
include_outputs:
  - families/orders.yaml
  - families/regions.json
"#,
    )
    .unwrap();

    // parse_output_spec alone succeeds, but translate_output_spec requires load_output_spec.
    let raw = parse_output_spec(&std::fs::read_to_string(&root).unwrap()).unwrap();
    assert!(raw.outputs.is_empty());
    let unresolved = translate_output_spec(&model(), &raw).unwrap_err();
    assert!(unresolved.0.contains("include_outputs"), "{unresolved}");

    let loaded = load_output_spec(&root).unwrap();
    assert!(loaded.include_outputs.is_empty());
    assert_eq!(loaded.outputs.len(), 2);
    let t = translate_output_spec(&model(), &loaded).unwrap();
    assert_eq!(t.report.measures_covered, 3);
    assert_eq!(t.report.output_specs[0].omitted_grain, vec!["region_name"]);
    assert!(t.report.output_specs[1].omitted_grain.is_empty());

    // Traversal and absolute paths are refused.
    let outside = tmp.path().parent().unwrap().join("outside_spec.yaml");
    for bad_path in [
        "../outside_spec.yaml",
        "..\\outside_spec.yaml",
        "families/../../outside_spec.yaml",
        outside.to_str().unwrap(),
        "families/not_a_spec.txt",
        "",
    ] {
        let bad_root = tmp.path().join("bad.yaml");
        std::fs::write(
            &bad_root,
            format!(
                "spec: kumosql/output-spec/v1\ninclude_outputs: [{}]\n",
                serde_json::to_string(bad_path).unwrap()
            ),
        )
        .unwrap();
        let err = load_output_spec(&bad_root).unwrap_err();
        assert!(err.0.contains("include_outputs[0]"), "{bad_path}: {err}");
    }
}

#[test]
fn filter_text_is_read_by_the_malloy_lexer() {
    let t = translate(
        r#"
spec: kumosql/output-spec/v1
outputs:
  - id: totals
    source: orders
    measures:
      - { name: tabbed, expression: "amount.sum() { where: tier = 'a\\tb' }" }
      - { name: large, expression: "amount.sum() { where: amount > 1e3 /* whole units */ }" }
"#,
    );
    let outputs = serde_json::to_value(&t.outputs).unwrap();
    let value = |n: usize| outputs[0]["measures"][n]["filters"][0]["value"].clone();
    assert_eq!(value(0), "a\tb", "{outputs}");
    assert_eq!(value(1).as_f64(), Some(1000.0), "{outputs}");
}

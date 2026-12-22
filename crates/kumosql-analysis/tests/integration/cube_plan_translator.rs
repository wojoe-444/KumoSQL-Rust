//! Measures `cube-plan` reads through the `serve` translator: rolled up as aggregates of an
//! expression where a cube can hold them, else read from the base tables. The planned SQL and the
//! `serve` SQL are run on the reference evaluator (`kumosql-eval`) over the same rows and must
//! agree, on NULLs, duplicates and groups without a matching row.

use kumosql_analysis::cube_plan::{plan_cubes, Agg, CubePlan, CubePlanRequest, CUBE_PLAN_REQUEST};
use kumosql_analysis::cube_semantic::{
    parse_output_spec, translate_output_spec, MeasureCoverage, ReasonCode, Translation,
};
use kumosql_analysis::malloy_serving::{check_serving, RunStatus, ServingInput};
use kumosql_eval::{Database, EvalOptions, Table, Value};
use kumosql_pipeline::malloy_model::read_malloy_files;

const MODEL: &str = r#"
source: regions is bigquery.table('shop.regions') extend {
  primary_key: id
}
source: orders is bigquery.table('shop.orders') extend {
  primary_key: id
  join_one: stores is regions on region_id = stores.id and stores.kind = 'store'
}
source: customers is bigquery.table('shop.customers') extend {
  primary_key: id
  join_many: orders on id = orders.customer_id
}
source: loose_customers is bigquery.table('shop.customers') extend {
  join_many: orders on id = orders.customer_id
}
"#;

fn i(v: i64) -> Value {
    Value::Int64(v)
}
fn s(v: &str) -> Value {
    Value::String(v.into())
}
const NULL: Value = Value::Null;

fn database() -> Database {
    let mut db = Database::new();
    let orders = [
        ("id", "INT64"),
        ("customer_id", "INT64"),
        ("region_id", "INT64"),
        ("channel", "STRING"),
        ("status", "STRING"),
        ("amount", "INT64"),
        ("qty", "INT64"),
    ];
    // the channel `post` has no paid order; `phone` has no amount at all
    let rows = vec![
        vec![i(1), i(1), i(1), s("web"), s("paid"), i(10), i(2)],
        vec![i(2), i(1), i(1), s("web"), s("paid"), i(10), i(2)],
        vec![i(3), i(2), i(2), s("web"), s("new"), i(7), NULL],
        vec![i(4), i(2), i(2), s("shop"), s("paid"), i(0), i(3)],
        vec![i(5), i(1), NULL, s("shop"), NULL, i(5), i(1)],
        vec![i(6), i(2), i(3), s("post"), s("new"), i(4), i(1)],
        vec![i(7), NULL, i(1), s("phone"), s("paid"), NULL, i(1)],
    ];
    db.add("shop.orders", Table::with_types(&orders, rows).unwrap());
    let regions = [("id", "INT64"), ("name", "STRING"), ("kind", "STRING")];
    let rows = vec![
        vec![i(1), s("north"), s("store")],
        vec![i(2), s("south"), s("depot")],
        vec![i(3), s("east"), s("store")],
    ];
    db.add("shop.regions", Table::with_types(&regions, rows).unwrap());
    let customers = [("id", "INT64"), ("segment", "STRING")];
    let rows = vec![vec![i(1), s("a")], vec![i(2), s("a")], vec![i(3), s("b")]];
    db.add(
        "shop.customers",
        Table::with_types(&customers, rows).unwrap(),
    );
    db
}

fn rows(sql: &str, db: &Database) -> Vec<Vec<Value>> {
    let mut out = kumosql_eval::evaluate(sql, db, &EvalOptions::default())
        .unwrap_or_else(|e| panic!("{e}\n{sql}"))
        .rows;
    out.sort_by_key(|r| format!("{r:?}"));
    out
}

fn translate(spec: &str) -> Translation {
    let model = read_malloy_files(&[("shop.malloy".to_string(), MODEL.to_string())]);
    translate_output_spec(&model, &parse_output_spec(spec).unwrap()).unwrap()
}

fn find<'a>(t: &'a Translation, output: &str, name: &str) -> &'a MeasureCoverage {
    t.report
        .measures
        .iter()
        .find(|m| m.output == output && m.name == name)
        .unwrap_or_else(|| panic!("no measure {output}.{name}: {:#?}", t.report.measures))
}

fn plan(t: &Translation) -> CubePlan {
    let request: CubePlanRequest = serde_json::from_value(serde_json::json!({
        "request": CUBE_PLAN_REQUEST,
        "tables": t.tables,
        "outputs": t.outputs,
    }))
    .unwrap();
    plan_cubes(&request).unwrap()
}

/// The database with every planned cube built, in the plan's order, and every output under its id.
fn built(plan: &CubePlan) -> Database {
    let mut db = database();
    let cubes = plan
        .intermediates
        .iter()
        .map(|c| (c.spec.table.as_ref().unwrap_or(&c.spec.id), &c.sql));
    let outputs = plan.outputs.iter().map(|o| (&o.id, &o.sql));
    for (name, sql) in cubes.chain(outputs) {
        let result = kumosql_eval::evaluate(sql, &db, &EvalOptions::default())
            .unwrap_or_else(|e| panic!("{e}\n{sql}"));
        let columns = result
            .columns
            .into_iter()
            .map(|(n, t)| (n.expect("a named column"), t))
            .collect();
        db.add(name, Table::new(columns, result.rows));
    }
    db
}

/// The group columns and the measure as `cube-plan` gives them.
fn planned(t: &Translation, db: &Database, output: &str, name: &str) -> Vec<Vec<Value>> {
    let m = find(t, output, name);
    assert!(m.covered, "{m:#?}");
    if let Some(base) = &m.base_table {
        return rows(&base.sql, db);
    }
    let grain: Vec<String> = m
        .grain
        .iter()
        .map(|g| {
            let (table, column) = g.rsplit_once('.').unwrap();
            format!("`{}__{column}`", table.replace('.', "_"))
        })
        .collect();
    let select = grain
        .iter()
        .cloned()
        .chain(std::iter::once(format!(
            "{} AS result",
            m.formula.as_ref().unwrap()
        )))
        .collect::<Vec<_>>()
        .join(", ");
    rows(&format!("SELECT {select} FROM `{output}`"), db)
}

/// The same from `serve`, which must compile it.
fn served(source: &str, group_by: &str, expr: &str) -> Vec<Vec<Value>> {
    let run = format!("run: {source} -> {{ group_by: {group_by}; aggregate: result is {expr} }}");
    let report = check_serving(&ServingInput::new(
        "shop.malloy",
        format!("{MODEL}\n{run}"),
        "summary",
    ));
    let run = &report.runs[0];
    assert_eq!(run.status, RunStatus::Compiled, "{:?}", run.reason);
    rows(run.compiled_sql.as_ref().unwrap(), &database())
}

/// Every measure the single-table outputs ask for, with the reason the cube planner's own
/// reading refuses it (`None`: it reads it itself).
const MEASURES: [(&str, &str); 8] = [
    ("product", "sum(amount * qty)"),
    (
        "either",
        "amount.sum() { where: status = 'paid' or channel = 'shop' }",
    ),
    ("filled", "sum(coalesce(amount, 0) - coalesce(qty, 0))"),
    ("unzeroed", "nullif(amount.sum(), 0)"),
    ("guarded", "sum(nullif(amount, 0))"),
    ("paid", "amount.sum() { where: status = 'paid' }"),
    ("paid_rows", "count() { where: status = 'paid' or qty > 2 }"),
    ("mean", "avg(amount * qty)"),
];

fn spec() -> String {
    let measures: String = MEASURES
        .iter()
        .map(|(n, e)| format!("      - {{ name: {n}, expression: \"{e}\" }}\n"))
        .collect();
    format!(
        "spec: kumosql/output-spec/v1
tables:
  - {{ source: orders, rows: 1000000, distinct: {{ channel: 4, status: 3 }} }}
outputs:
  - id: by_status
    source: orders
    group_by: [channel, status]
    measures:
{measures}  - id: by_channel
    source: orders
    group_by: [channel]
    measures:
{measures}"
    )
}

#[test]
fn expressions_over_the_fact_roll_up_and_agree_with_serve() {
    let t = translate(&spec());
    assert_eq!(t.report.measures_covered, 16, "{:#?}", t.report.measures);
    assert_eq!(t.report.measures_rolled_up, 16, "{:#?}", t.report.measures);
    assert_eq!(t.report.measures_from_base_table, 0);
    let plan = plan(&t);
    // the coarser output is rolled up from a cube, not read from the table again
    assert!(
        plan.outputs.iter().any(|o| o.source != "base"),
        "{:#?}",
        plan.outputs
    );
    let db = built(&plan);
    for (name, expr) in MEASURES {
        for (output, group_by) in [("by_status", "channel, status"), ("by_channel", "channel")] {
            assert_eq!(
                planned(&t, &db, output, name),
                served("orders", group_by, expr),
                "{output}.{name}"
            );
        }
    }
    let product = &find(&t, "by_channel", "product").components[0];
    assert_eq!(product.agg, Agg::Sum);
    assert_eq!(product.column, None);
    assert!(product.expr.as_ref().unwrap().contains("f.amount"));
    // no paid order: 0, not NULL, also after rolling up
    assert!(planned(&t, &db, "by_channel", "paid").contains(&vec![s("post"), i(0)]));
}

#[test]
fn an_empty_sum_is_zero_and_hand_written_cubes_keep_null() {
    let t = translate(
        "spec: kumosql/output-spec/v1
outputs:
  - id: by_channel
    source: orders
    group_by: [channel]
    measures: [{ name: total, expression: \"amount.sum()\" }]
",
    );
    let cube = &t.outputs[0];
    assert!(cube.measures[0].empty_as_zero);
    let db = built(&plan(&t));
    assert!(planned(&t, &db, "by_channel", "total").contains(&vec![s("phone"), i(0)]));
    // the same cube written by hand, without the flag, is plain SQL
    let mut by_hand = t.clone();
    by_hand.outputs[0].measures[0].empty_as_zero = false;
    let plain = plan(&by_hand);
    assert!(!plain.outputs[0].sql.contains("COALESCE"), "{plain:#?}");
}

#[test]
fn a_join_on_a_literal_is_read_from_the_base_tables() {
    let t = translate(
        "spec: kumosql/output-spec/v1
outputs:
  - id: by_store
    source: orders
    group_by: [stores.name]
    measures:
      - { name: total, expression: \"amount.sum()\" }
      - { name: orders_placed, expression: \"count()\" }
",
    );
    assert_eq!(t.report.measures_covered, 2, "{:#?}", t.report.measures);
    assert_eq!(t.report.measures_rolled_up, 0, "{:#?}", t.outputs);
    assert_eq!(t.report.measures_from_base_table, 2);
    assert!(t.outputs.is_empty());
    let db = database();
    for (name, expr) in [("total", "amount.sum()"), ("orders_placed", "count()")] {
        let base = find(&t, "by_store", name).base_table.as_ref().unwrap();
        assert_eq!(base.reason.code, ReasonCode::JoinConditionUnreadable);
        assert!(
            base.assumptions.iter().any(|a| a.contains("join_one")),
            "{base:#?}"
        );
        assert_eq!(
            planned(&t, &db, "by_store", name),
            served("orders", "stores.name", expr),
            "{name}"
        );
    }
}

#[test]
fn a_measure_over_joined_columns_is_read_from_the_base_tables_with_the_outputs_filters() {
    let t = translate(
        "spec: kumosql/output-spec/v1
outputs:
  - id: by_segment
    source: customers
    group_by: [segment]
    where: [{ column: segment, op: \"!=\", value: none }]
    measures:
      - { name: weighted, expression: \"orders.sum(orders.amount * orders.qty)\" }
",
    );
    let m = find(&t, "by_segment", "weighted");
    let base = m.base_table.as_ref().unwrap_or_else(|| panic!("{m:#?}"));
    assert!(base.sql.contains("WHERE"), "{}", base.sql);
    let db = database();
    let want = served(
        "customers",
        "segment",
        "orders.sum(orders.amount * orders.qty)",
    );
    assert_eq!(rows(&base.sql, &db), want);
    // segment `b` has no order
    assert!(want.contains(&vec![s("b"), i(0)]), "{want:?}");
}

#[test]
fn a_joined_family_without_a_row_counts_zero() {
    let t = translate(
        "spec: kumosql/output-spec/v1
outputs:
  - id: by_segment
    source: customers
    group_by: [segment]
    measures:
      - { name: total, expression: \"orders.amount.sum()\" }
      - { name: biggest, expression: \"orders.amount.max()\" }
      - { name: share, expression: \"orders.amount.sum() / orders.count()\" }
",
    );
    assert_eq!(
        find(&t, "by_segment", "total").formula.as_deref(),
        Some("COALESCE(total, 0)")
    );
    assert_eq!(
        find(&t, "by_segment", "biggest").formula.as_deref(),
        Some("biggest")
    );
    assert_eq!(
        find(&t, "by_segment", "share").formula.as_deref(),
        Some("COALESCE(total, 0) / NULLIF(COALESCE(share__denominator, 0), 0)")
    );
    // the outputs merged as the plan says: the base's groups, each joined family left-joined
    let db = built(&plan(&t));
    for (name, expr) in [
        ("total", "orders.amount.sum()"),
        ("biggest", "orders.amount.max()"),
        ("share", "orders.amount.sum() / nullif(orders.count(), 0)"),
    ] {
        let formula = find(&t, "by_segment", name).formula.as_ref().unwrap();
        let merged = rows(
            &format!(
                "SELECT b.shop_customers__segment, {formula} AS result \
                 FROM `by_segment` AS b LEFT JOIN `by_segment.orders` AS o \
                 ON b.shop_customers__segment = o.shop_customers__segment"
            ),
            &db,
        );
        assert_eq!(merged, served("customers", "segment", expr), "{name}");
    }
}

#[test]
fn what_serve_cannot_read_either_stays_uncovered_with_both_reasons() {
    let t = translate(
        "spec: kumosql/output-spec/v1
outputs:
  - id: loose
    source: loose_customers
    group_by: [segment]
    measures:
      - { name: total, expression: \"orders.amount.sum()\" }
      - { name: doubled, expression: \"orders.sum(orders.amount * 2)\" }
  - id: refused
    source: orders
    group_by: [channel]
    measures:
      - { name: raw, expression: \"stddev(amount)\" }
",
    );
    assert_eq!(t.report.measures_covered, 0, "{:#?}", t.report.measures);
    for (output, name, code, serve) in [
        (
            "loose",
            "total",
            ReasonCode::ReverseKeyUnknown,
            "primary_key",
        ),
        (
            "loose",
            "doubled",
            ReasonCode::ExpressionUnreadable,
            "primary_key",
        ),
        ("refused", "raw", ReasonCode::UnsupportedFunction, "stddev"),
    ] {
        let m = find(&t, output, name);
        assert!(!m.covered);
        assert_eq!(m.reason.as_ref().unwrap().code, code, "{m:#?}");
        assert!(m.serve_refusal.as_ref().unwrap().contains(serve), "{m:#?}");
        assert!(m.next_step.is_some(), "{m:#?}");
    }
}

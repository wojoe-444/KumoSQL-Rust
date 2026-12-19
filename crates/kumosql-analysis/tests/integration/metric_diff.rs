//! `diff_metrics`: every kind of difference from SQL, minimality, predicate comparison by
//! implication, locations on both sides, determinism and symmetry.
//!
//! The projects are small Dataform-style folders with invented names (orders, refunds,
//! customers), loaded from disk so locations are real file paths and lines.

use kumosql_analysis::metrics::*;
use kumosql_pipeline::{load_sqlx_project, Pipeline};

use super::common::*;

fn orders_schema() -> kumosql_pipeline::SourceSchema {
    schema(&[
        (
            "proj.raw.orders",
            &[
                ("id", "INT64"),
                ("customer_id", "INT64"),
                ("amount", "FLOAT64"),
                ("status", "STRING"),
                ("is_test_account", "BOOL"),
                ("region_id", "INT64"),
                ("order_date", "DATE"),
                ("created_at", "TIMESTAMP"),
            ],
        ),
        (
            "proj.raw.refunds",
            &[
                ("refund_id", "INT64"),
                ("order_id", "INT64"),
                ("amount", "FLOAT64"),
                ("reason", "STRING"),
            ],
        ),
        (
            "proj.raw.customers",
            &[("id", "INT64"), ("region", "STRING")],
        ),
    ])
}

/// The text of a model file: a config block (4 lines), a blank line, then `body`, so the first
/// line of `body` is line 6.
fn file(body: &str) -> String {
    format!("config {{\n  type: \"table\",\n  schema: \"core\"\n}}\n\n{body}\n")
}

/// One model per `(name, body)`, in `definitions/<name>.sqlx`.
fn project(models: &[(&str, &str)]) -> (tempfile::TempDir, Pipeline) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("workflow_settings.yaml"),
        "defaultProject: proj\ndefaultDataset: core\ndefaultLocation: US\n",
    )
    .unwrap();
    let defs = dir.path().join("definitions");
    std::fs::create_dir_all(&defs).unwrap();
    for (name, body) in models {
        std::fs::write(defs.join(format!("{name}.sqlx")), file(body)).unwrap();
    }
    let pipeline = load_sqlx_project(dir.path(), Some(orders_schema())).unwrap();
    (dir, pipeline)
}

fn definition(p: &Pipeline, model: &str, column: &str) -> MetricDefinition {
    metric_definition(p, model, column, &MetricDefinitionOptions::default())
}

/// The diff of column `m` of two single-model projects.
fn diff_of(a: &str, b: &str) -> MetricDiff {
    let (_da, pa) = project(&[("model_a", a)]);
    let (_db, pb) = project(&[("model_b", b)]);
    diff_metrics(
        &definition(&pa, "model_a", "m"),
        &definition(&pb, "model_b", "m"),
    )
}

/// `SELECT customer_id, <expr> AS m FROM orders [WHERE ..] GROUP BY customer_id`.
fn grouped(expr: &str, filter: &str) -> String {
    let filter = if filter.is_empty() {
        String::new()
    } else {
        format!("\nWHERE {filter}")
    };
    format!(
        "SELECT\n  customer_id,\n  {expr} AS m\nFROM proj.raw.orders{filter}\nGROUP BY customer_id"
    )
}

fn kinds(d: &MetricDiff) -> Vec<DifferenceKind> {
    d.differences.iter().map(|x| x.kind).collect()
}

/// The diff has exactly one difference, of this kind.
fn only(d: &MetricDiff, kind: DifferenceKind) -> &MetricDifference {
    assert_eq!(
        kinds(d),
        vec![kind],
        "{}",
        serde_json::to_string_pretty(d).unwrap()
    );
    assert!(!d.equal_definitions);
    &d.differences[0]
}

fn assert_equal(d: &MetricDiff) {
    assert!(
        d.differences.is_empty(),
        "{}",
        serde_json::to_string_pretty(d).unwrap()
    );
    assert!(d.equal_definitions);
}

fn loc(side: &Option<DifferenceSide>) -> (String, u32) {
    let l = side
        .as_ref()
        .expect("a side")
        .location
        .as_ref()
        .expect("a location");
    (l.file.clone(), l.line)
}

// ------------------------------------------------------- one fixture per kind

#[test]
fn distinct_vs_rows() {
    let d = diff_of(&grouped("COUNT(DISTINCT id)", ""), &grouped("COUNT(*)", ""));
    let x = only(&d, DifferenceKind::DistinctVsRows);
    assert_eq!(x.severity, Severity::High);
    assert!(x.left.as_ref().unwrap().fragment.contains("DISTINCT"));
    // Both sides name the line of the select item.
    assert_eq!(loc(&x.left), ("definitions/model_a.sqlx".to_string(), 8));
    assert_eq!(loc(&x.right), ("definitions/model_b.sqlx".to_string(), 8));

    // Against `COUNT(id)` too.
    let d = diff_of(
        &grouped("COUNT(DISTINCT id)", ""),
        &grouped("COUNT(id)", ""),
    );
    only(&d, DifferenceKind::DistinctVsRows);
}

#[test]
fn aggregate_function() {
    let d = diff_of(&grouped("SUM(amount)", ""), &grouped("AVG(amount)", ""));
    let x = only(&d, DifferenceKind::AggregateFunction);
    assert_eq!(x.severity, Severity::High);
    assert!(x.explanation.contains("SUM") && x.explanation.contains("AVG"));
    assert_eq!(loc(&x.left).1, 8);
    assert_eq!(loc(&x.right).1, 8);

    // An arbitrary pick against an exact one is less severe.
    let d = diff_of(
        &grouped("MAX(amount)", ""),
        &grouped("ANY_VALUE(amount)", ""),
    );
    assert_eq!(
        only(&d, DifferenceKind::AggregateFunction).severity,
        Severity::Medium
    );
}

#[test]
fn measure_expression() {
    let d = diff_of(&grouped("SUM(amount)", ""), &grouped("SUM(amount - 1)", ""));
    let x = only(&d, DifferenceKind::MeasureExpression);
    assert_eq!(
        x.left.as_ref().unwrap().fragment,
        "col:proj.raw.orders.amount"
    );
    assert!(x.right.as_ref().unwrap().fragment.contains("- 1"));
    assert_eq!(loc(&x.left).0, "definitions/model_a.sqlx");
    assert_eq!(loc(&x.right).0, "definitions/model_b.sqlx");

    // A different column.
    let d = diff_of(
        &grouped("SUM(amount)", ""),
        &grouped("SUM(customer_id)", ""),
    );
    only(&d, DifferenceKind::MeasureExpression);

    // Arithmetic the prover cannot show equal (it reads `a + b` and `b + a` as different
    // terms) is reported: only a proof makes two measures the same.
    let d = diff_of(
        &grouped("SUM(amount + id)", ""),
        &grouped("SUM(id + amount)", ""),
    );
    only(&d, DifferenceKind::MeasureExpression);

    // Spelled alike, the arithmetic is the same.
    let d = diff_of(
        &grouped("SUM(amount + id)", ""),
        &grouped("SUM((amount + id))", ""),
    );
    assert_equal(&d);
}

#[test]
fn row_scope_extra_and_missing() {
    let with = grouped("SUM(amount)", "NOT is_test_account");
    let without = grouped("SUM(amount)", "");
    let d = diff_of(&with, &without);
    let x = only(&d, DifferenceKind::RowScopeExtra);
    assert!(x.left.is_some() && x.right.is_none());
    assert!(x.explanation.starts_with("A excludes"), "{}", x.explanation);
    assert!(x.explanation.contains("is_test_account"));
    let (file, line) = loc(&x.left);
    assert_eq!((file.as_str(), line), ("definitions/model_a.sqlx", 10));
    assert_eq!(
        x.left.as_ref().unwrap().clause,
        Some(PredicateOrigin::Where)
    );
    assert!(x
        .left
        .as_ref()
        .unwrap()
        .origin_model
        .as_ref()
        .unwrap()
        .ends_with("model_a"));

    let d = diff_of(&without, &with);
    let x = only(&d, DifferenceKind::RowScopeMissing);
    assert!(x.left.is_none() && x.right.is_some());
    assert!(x.explanation.starts_with("B excludes"), "{}", x.explanation);
    assert!(x.explanation.contains("is_test_account"));
    assert_eq!(loc(&x.right).1, 10);
}

#[test]
fn row_scope_conflict_with_the_implication_relation() {
    let d = diff_of(
        &grouped("SUM(amount)", "status IN ('a', 'b')"),
        &grouped("SUM(amount)", "status != 'c'"),
    );
    let x = only(&d, DifferenceKind::RowScopeConflict);
    // Every row of `IN ('a', 'b')` satisfies `!= 'c'`: A is stricter.
    assert_eq!(x.relation, Some(PredicateRelation::Subset));
    assert_eq!(loc(&x.left), ("definitions/model_a.sqlx".to_string(), 10));
    assert_eq!(loc(&x.right), ("definitions/model_b.sqlx".to_string(), 10));

    let d = diff_of(
        &grouped("SUM(amount)", "status != 'c'"),
        &grouped("SUM(amount)", "status IN ('a', 'b')"),
    );
    assert_eq!(
        only(&d, DifferenceKind::RowScopeConflict).relation,
        Some(PredicateRelation::Superset)
    );

    let d = diff_of(
        &grouped("SUM(amount)", "status = 'a'"),
        &grouped("SUM(amount)", "status = 'b'"),
    );
    assert_eq!(
        only(&d, DifferenceKind::RowScopeConflict).relation,
        Some(PredicateRelation::Disjoint)
    );

    let d = diff_of(
        &grouped("SUM(amount)", "status != 'a'"),
        &grouped("SUM(amount)", "status != 'b'"),
    );
    // The prover cannot tell whether two string conditions share a row: unknown, not equal.
    assert_eq!(
        only(&d, DifferenceKind::RowScopeConflict).relation,
        Some(PredicateRelation::Unknown)
    );

    // Neither implies the other and a row satisfies both.
    let d = diff_of(
        &grouped("SUM(amount)", "amount > 3"),
        &grouped("SUM(amount)", "amount < 10"),
    );
    assert_eq!(
        only(&d, DifferenceKind::RowScopeConflict).relation,
        Some(PredicateRelation::Overlapping)
    );

    let d = diff_of(
        &grouped("SUM(amount)", "amount > 10"),
        &grouped("SUM(amount)", "amount < 3"),
    );
    assert_eq!(
        only(&d, DifferenceKind::RowScopeConflict).relation,
        Some(PredicateRelation::Disjoint)
    );

    // Different thresholds of one column.
    let d = diff_of(
        &grouped("SUM(amount)", "amount > 5"),
        &grouped("SUM(amount)", "amount > 3"),
    );
    assert_eq!(
        only(&d, DifferenceKind::RowScopeConflict).relation,
        Some(PredicateRelation::Subset)
    );
}

#[test]
fn a_condition_inside_the_aggregate_is_compared_too() {
    let d = diff_of(
        &grouped("COUNTIF(status = 'x')", ""),
        &grouped("COUNT(*)", ""),
    );
    let x = only(&d, DifferenceKind::RowScopeExtra);
    assert_eq!(
        x.left.as_ref().unwrap().clause,
        Some(PredicateOrigin::Aggregate)
    );
    assert!(x.explanation.contains("aggregates only rows where"));

    let d = diff_of(
        &grouped("COUNTIF(status = 'x')", ""),
        &grouped("COUNTIF(status = 'y')", ""),
    );
    assert_eq!(
        only(&d, DifferenceKind::RowScopeConflict).relation,
        Some(PredicateRelation::Disjoint)
    );
}

fn ratio(numerator: &str, denominator: &str) -> String {
    format!("SAFE_DIVIDE({numerator}, {denominator})")
}

#[test]
fn ratio_numerator_nests_the_difference() {
    let d = diff_of(
        &grouped(&ratio("SUM(amount)", "COUNT(*)"), ""),
        &grouped(&ratio("SUM(amount - 1)", "COUNT(*)"), ""),
    );
    let x = only(&d, DifferenceKind::RatioNumerator);
    assert_eq!(
        x.nested.iter().map(|n| n.kind).collect::<Vec<_>>(),
        vec![DifferenceKind::MeasureExpression]
    );
    assert!(x.explanation.starts_with("The numerators differ"));
    assert_eq!(x.severity, Severity::High);
    // The nested difference names its lines, too.
    assert_eq!(loc(&x.nested[0].left).0, "definitions/model_a.sqlx");
    assert_eq!(loc(&x.nested[0].right).0, "definitions/model_b.sqlx");
}

#[test]
fn ratio_denominator_nests_the_difference() {
    let d = diff_of(
        &grouped(&ratio("COUNTIF(status = 'x')", "COUNT(*)"), ""),
        &grouped(&ratio("COUNTIF(status = 'x')", "COUNT(DISTINCT id)"), ""),
    );
    let x = only(&d, DifferenceKind::RatioDenominator);
    assert_eq!(
        x.nested.iter().map(|n| n.kind).collect::<Vec<_>>(),
        vec![DifferenceKind::DistinctVsRows]
    );
}

#[test]
fn a_row_scope_shared_by_both_sides_of_a_ratio_is_reported_once() {
    let d = diff_of(
        &grouped(&ratio("SUM(amount)", "COUNT(*)"), "status = 'a'"),
        &grouped(&ratio("SUM(amount)", "COUNT(*)"), ""),
    );
    // The ratio's rows differ; the sides read the same rows and do not repeat it.
    let x = only(&d, DifferenceKind::RowScopeExtra);
    assert!(x.nested.is_empty());
}

#[test]
fn zero_denominator() {
    let d = diff_of(
        &grouped(&ratio("SUM(amount)", "COUNT(*)"), ""),
        &grouped("SUM(amount) / COUNT(*)", ""),
    );
    let x = only(&d, DifferenceKind::ZeroDenominator);
    assert_eq!(x.left.as_ref().unwrap().fragment, "NULL");
    assert_eq!(x.right.as_ref().unwrap().fragment, "error");
    assert_eq!(x.severity, Severity::Medium);

    let d = diff_of(
        &grouped(&ratio("SUM(amount)", "COUNT(*)"), ""),
        &grouped(
            &format!("COALESCE({}, 0)", ratio("SUM(amount)", "COUNT(*)")),
            "",
        ),
    );
    let x = only(&d, DifferenceKind::ZeroDenominator);
    assert_eq!(x.right.as_ref().unwrap().fragment, "0");
}

#[test]
fn scale_multiplier_offset_and_rounding() {
    let d = diff_of(
        &grouped("SUM(amount)", ""),
        &grouped("SUM(amount) * 100", ""),
    );
    let x = only(&d, DifferenceKind::Scale);
    assert_eq!(x.severity, Severity::High);
    assert_eq!(x.left.as_ref().unwrap().fragment, "multiplier 1");
    assert_eq!(x.right.as_ref().unwrap().fragment, "multiplier 100");

    // `100 * a / b` against a fraction: the multiplier differs on a ratio too.
    let d = diff_of(
        &grouped(&format!("100 * {}", ratio("SUM(amount)", "COUNT(*)")), ""),
        &grouped(&ratio("SUM(amount)", "COUNT(*)"), ""),
    );
    only(&d, DifferenceKind::Scale);

    let d = diff_of(&grouped("SUM(amount) + 5", ""), &grouped("SUM(amount)", ""));
    let x = only(&d, DifferenceKind::Scale);
    assert!(x.left.as_ref().unwrap().fragment.starts_with("offset"));

    // Rounding alone is low severity.
    let d = diff_of(
        &grouped("ROUND(SUM(amount), 2)", ""),
        &grouped("SUM(amount)", ""),
    );
    let x = only(&d, DifferenceKind::Scale);
    assert_eq!(x.severity, Severity::Low);
    let d = diff_of(
        &grouped("ROUND(SUM(amount), 2)", ""),
        &grouped("ROUND(SUM(amount), 1)", ""),
    );
    assert_eq!(only(&d, DifferenceKind::Scale).severity, Severity::Low);

    // The same constants in another order are the same scale.
    let d = diff_of(
        &grouped(&format!("100 * {}", ratio("SUM(amount)", "COUNT(*)")), ""),
        &grouped(&format!("{} * 100", ratio("SUM(amount)", "COUNT(*)")), ""),
    );
    assert_equal(&d);
}

#[test]
fn null_handling() {
    // COALESCE inside the aggregate on one side only.
    let d = diff_of(
        &grouped("AVG(COALESCE(amount, 0))", ""),
        &grouped("AVG(amount)", ""),
    );
    let x = only(&d, DifferenceKind::NullHandling);
    assert_eq!(x.severity, Severity::Medium);
    assert!(x.explanation.contains("AVG"));

    // For a SUM it only matters for an all-NULL group.
    let d = diff_of(
        &grouped("SUM(COALESCE(amount, 0))", ""),
        &grouped("SUM(amount)", ""),
    );
    assert_eq!(
        only(&d, DifferenceKind::NullHandling).severity,
        Severity::Low
    );

    // COALESCE around the aggregate.
    let d = diff_of(
        &grouped("COALESCE(SUM(amount), 0)", ""),
        &grouped("SUM(amount)", ""),
    );
    let x = only(&d, DifferenceKind::NullHandling);
    assert!(x
        .left
        .as_ref()
        .unwrap()
        .fragment
        .contains("COALESCE(result"));

    // What a group with no matching row yields: 0 or NULL.
    let d = diff_of(
        &grouped("SUM(IF(status = 'x', amount, 0))", ""),
        &grouped("SUM(IF(status = 'x', amount, NULL))", ""),
    );
    let x = only(&d, DifferenceKind::NullHandling);
    assert!(x.left.as_ref().unwrap().fragment.contains("no match"));
}

#[test]
fn grain_with_the_rollup_relation() {
    let a =
        "SELECT\n  customer_id,\n  SUM(amount) AS m\nFROM proj.raw.orders\nGROUP BY customer_id";
    let b = "SELECT\n  customer_id,\n  status,\n  SUM(amount) AS m\nFROM proj.raw.orders\nGROUP BY customer_id, status";
    let d = diff_of(a, b);
    let x = only(&d, DifferenceKind::Grain);
    assert_eq!(x.grain_rollup, Some(GrainRollup::RightFiner));
    let d = diff_of(b, a);
    assert_eq!(
        only(&d, DifferenceKind::Grain).grain_rollup,
        Some(GrainRollup::LeftFiner)
    );

    let c = "SELECT\n  status,\n  SUM(amount) AS m\nFROM proj.raw.orders\nGROUP BY status";
    let d = diff_of(a, c);
    assert_eq!(
        only(&d, DifferenceKind::Grain).grain_rollup,
        Some(GrainRollup::Incomparable)
    );

    // A scalar aggregate rolls up from any grouping.
    let scalar = "SELECT\n  SUM(amount) AS m\nFROM proj.raw.orders";
    let d = diff_of(a, scalar);
    let x = only(&d, DifferenceKind::Grain);
    assert_eq!(x.grain_rollup, Some(GrainRollup::LeftFiner));
    assert_eq!(x.severity, Severity::Medium);
}

#[test]
fn time_window_by_implication() {
    let d = diff_of(
        &grouped("SUM(amount)", "order_date >= DATE '2026-01-01'"),
        &grouped("SUM(amount)", "order_date >= DATE '2026-02-01'"),
    );
    let x = only(&d, DifferenceKind::TimeWindow);
    // B's window starts later: it keeps fewer rows.
    assert_eq!(x.relation, Some(PredicateRelation::Superset));
    assert_eq!(loc(&x.left), ("definitions/model_a.sqlx".to_string(), 10));
    assert_eq!(loc(&x.right), ("definitions/model_b.sqlx".to_string(), 10));

    // A window on one side only.
    let d = diff_of(
        &grouped("SUM(amount)", "order_date >= DATE '2026-01-01'"),
        &grouped("SUM(amount)", ""),
    );
    let x = only(&d, DifferenceKind::TimeWindow);
    assert!(x.right.is_none());
    assert_eq!(x.relation, Some(PredicateRelation::Subset));
}

#[test]
fn time_windows_with_a_clock_are_reported_not_equated() {
    let d = diff_of(
        &grouped(
            "SUM(amount)",
            "order_date >= DATE_SUB(CURRENT_DATE(), INTERVAL 28 DAY)",
        ),
        &grouped(
            "SUM(amount)",
            "order_date >= DATE_TRUNC(CURRENT_DATE(), MONTH)",
        ),
    );
    let x = only(&d, DifferenceKind::TimeWindow);
    assert!(matches!(
        x.relation,
        Some(PredicateRelation::Unknown | PredicateRelation::Overlapping)
    ));
    assert!(x.left.is_some() && x.right.is_some());

    // The same rolling window on both sides is no difference.
    let rolling = "order_date >= DATE_SUB(CURRENT_DATE(), INTERVAL 28 DAY)";
    assert_equal(&diff_of(
        &grouped("SUM(amount)", rolling),
        &grouped("SUM(amount)", rolling),
    ));
}

#[test]
fn fanout() {
    let plain = "SELECT\n  o.customer_id,\n  SUM(o.amount) AS m\nFROM proj.raw.orders AS o\nGROUP BY o.customer_id";
    let joined = "SELECT\n  o.customer_id,\n  SUM(o.amount) AS m\nFROM proj.raw.orders AS o\nLEFT JOIN proj.raw.refunds AS r ON r.order_id = o.id\nGROUP BY o.customer_id";
    let d = diff_of(joined, plain);
    let x = only(&d, DifferenceKind::Fanout);
    assert_eq!(x.severity, Severity::Medium);
    assert!(x.left.is_some() && x.right.is_none());
    assert!(x.explanation.contains("refunds"));
    assert_eq!(loc(&x.left), ("definitions/model_a.sqlx".to_string(), 10));

    let d = diff_of(plain, joined);
    assert!(only(&d, DifferenceKind::Fanout).right.is_some());
    assert_equal(&diff_of(joined, joined));
}

#[test]
fn unresolved_parts_are_reported_never_skipped() {
    let plain =
        "SELECT\n  customer_id,\n  SUM(amount) AS m\nFROM proj.raw.orders\nGROUP BY customer_id";
    let right_join = "SELECT\n  o.customer_id,\n  SUM(o.amount) AS m\nFROM proj.raw.orders AS o\nRIGHT JOIN proj.raw.refunds AS r ON r.order_id = o.id\nGROUP BY o.customer_id";
    let d = diff_of(plain, right_join);
    assert!(!d.equal_definitions);
    assert!(
        d.differences
            .iter()
            .any(|x| x.kind == DifferenceKind::Unresolved && x.right.is_some() && x.left.is_none()),
        "{}",
        serde_json::to_string_pretty(&d).unwrap()
    );

    // Two identical unresolved sides are not "equal": what could not be read is not shown equal.
    let d = diff_of(right_join, right_join);
    assert!(!d.equal_definitions);
    assert!(d
        .differences
        .iter()
        .any(|x| x.kind == DifferenceKind::Unresolved && x.left.is_some() && x.right.is_some()));
}

// ------------------------------------------------------------- minimality

#[test]
fn equal_meaning_forms_are_not_differences_end_to_end() {
    let forms = [
        "COUNTIF(status = 'x')",
        "SUM(IF(status = 'x', 1, 0))",
        "SUM(CASE WHEN status = 'x' THEN 1 ELSE 0 END)",
        "COUNT(CASE WHEN status = 'x' THEN 1 END)",
        "COUNT(IF(status = 'x', 1, NULL))",
        "COUNTIF('x' = status)",
    ];
    for a in forms {
        for b in forms {
            let d = diff_of(&grouped(a, ""), &grouped(b, ""));
            assert!(d.differences.is_empty(), "{a} vs {b}: {d:#?}");
            assert!(d.equal_definitions, "{a} vs {b}");
        }
    }
}

#[test]
fn a_shared_predicate_is_never_reported() {
    let d = diff_of(
        &grouped("SUM(amount)", "status != 'x' AND NOT is_test_account"),
        &grouped("SUM(amount)", "status != 'x'"),
    );
    let x = only(&d, DifferenceKind::RowScopeExtra);
    // Only the condition B lacks.
    assert!(x
        .left
        .as_ref()
        .unwrap()
        .fragment
        .contains("is_test_account"));
    assert!(!x.left.as_ref().unwrap().fragment.contains("status"));
}

#[test]
fn text_different_but_equivalent_predicates_produce_nothing() {
    let pairs = [
        ("amount > 5", "5 < amount"),
        ("status IN ('a', 'b')", "status = 'a' OR status = 'b'"),
        (
            "status != 'x' AND amount > 5",
            "amount > 5 AND status != 'x'",
        ),
        ("NOT (amount <= 5)", "amount > 5 AND amount IS NOT NULL"),
        ("amount BETWEEN 1 AND 5", "amount >= 1 AND amount <= 5"),
        (
            "NOT (status = 'a' OR amount > 5)",
            "status != 'a' AND amount <= 5",
        ),
    ];
    for (a, b) in pairs {
        let d = diff_of(&grouped("SUM(amount)", a), &grouped("SUM(amount)", b));
        assert_equal(&d);
        let d = diff_of(&grouped("SUM(amount)", b), &grouped("SUM(amount)", a));
        assert_equal(&d);
    }
}

#[test]
fn a_redundant_condition_is_covered_by_the_other_side() {
    // `amount > 3` follows from `amount > 5`: it adds nothing.
    let d = diff_of(
        &grouped("SUM(amount)", "amount > 5 AND amount > 3"),
        &grouped("SUM(amount)", "amount > 5"),
    );
    assert_equal(&d);
}

#[test]
fn a_condition_in_where_and_in_an_inner_join_on_are_the_same() {
    let in_where = "SELECT\n  o.customer_id,\n  SUM(o.amount) AS m\nFROM proj.raw.orders AS o\nJOIN proj.raw.customers AS c ON c.id = o.customer_id\nWHERE c.region = 'north'\nGROUP BY o.customer_id";
    let in_on = "SELECT\n  o.customer_id,\n  SUM(o.amount) AS m\nFROM proj.raw.orders AS o\nJOIN proj.raw.customers AS c ON c.id = o.customer_id AND c.region = 'north'\nGROUP BY o.customer_id";
    let d = diff_of(in_where, in_on);
    // Only the join's fan-out location could differ, never the condition.
    assert!(
        d.differences.iter().all(|x| !matches!(
            x.kind,
            DifferenceKind::RowScopeExtra
                | DifferenceKind::RowScopeMissing
                | DifferenceKind::RowScopeConflict
        )),
        "{}",
        serde_json::to_string_pretty(&d).unwrap()
    );
}

#[test]
fn a_condition_written_in_an_upstream_model_equals_one_written_in_place() {
    let (_d, p) = project(&[
        (
            "stg_orders",
            "SELECT * FROM proj.raw.orders WHERE status != 'x'",
        ),
        (
            "model_a",
            "SELECT\n  customer_id,\n  SUM(amount) AS m\nFROM ${ref(\"stg_orders\")}\nGROUP BY customer_id",
        ),
        (
            "model_b",
            "SELECT\n  customer_id,\n  SUM(amount) AS m\nFROM proj.raw.orders\nWHERE status != 'x'\nGROUP BY customer_id",
        ),
    ]);
    let d = diff_metrics(
        &definition(&p, "model_a", "m"),
        &definition(&p, "model_b", "m"),
    );
    assert_equal(&d);
}

#[test]
fn an_undecided_pair_is_a_difference_never_equal() {
    // Conditions the prover reads as opaque atoms: it cannot relate them.
    let d = diff_of(
        &grouped("SUM(amount)", "REGEXP_CONTAINS(status, 'a')"),
        &grouped("SUM(amount)", "STARTS_WITH(status, 'a')"),
    );
    let x = only(&d, DifferenceKind::RowScopeConflict);
    assert!(matches!(
        x.relation,
        Some(PredicateRelation::Overlapping | PredicateRelation::Unknown)
    ));
    assert!(!d.equal_definitions);

    // A hand-built definition with a condition that cannot be read: unknown, not equal.
    let mut a = MetricDefinition::new("a", "m");
    a.grain = MetricGrain::Table;
    let mut b = a.clone();
    b.model = "b".into();
    a.row_scope.push(ScopedPredicate {
        predicate: "opaque:f(x)".into(),
        origin: PredicateOrigin::Where,
        origin_model: "a".into(),
        location: None,
    });
    b.row_scope.push(ScopedPredicate {
        predicate: "opaque:g(x)".into(),
        origin: PredicateOrigin::Where,
        origin_model: "b".into(),
        location: None,
    });
    let d = diff_metrics(&a, &b);
    let x = only(&d, DifferenceKind::RowScopeConflict);
    assert_eq!(x.relation, Some(PredicateRelation::Unknown));
    assert!(x.explanation.contains("could not be decided"));

    // An unreadable condition with nothing to pair with is reported, relation unknown.
    b.row_scope.clear();
    let d = diff_metrics(&a, &b);
    let x = only(&d, DifferenceKind::RowScopeExtra);
    assert_eq!(x.relation, Some(PredicateRelation::Unknown));
    assert!(x.explanation.contains("could not be decided"));
}

#[test]
fn facts_let_the_prover_equate_what_it_cannot_otherwise() {
    // `amount IS NOT NULL AND amount > 5` against `amount > 5` is equal anyway; with
    // `NOT (amount <= 5)` it needs NOT NULL, which the option states.
    let (_da, pa) = project(&[("model_a", &grouped("SUM(amount)", "NOT (amount <= 5)"))]);
    let (_db, pb) = project(&[(
        "model_b",
        &grouped("SUM(amount)", "amount > 5 OR amount IS NULL"),
    )]);
    let a = definition(&pa, "model_a", "m");
    let b = definition(&pb, "model_b", "m");
    let plain = diff_metrics(&a, &b);
    assert!(!plain.equal_definitions);

    let mut options = MetricDiffOptions::default();
    options
        .not_null
        .insert("proj.raw.orders.amount".to_string());
    let with_facts = diff_metrics_with(&a, &b, &options);
    assert_equal(&with_facts);
}

// ---------------------------------------------------- determinism, symmetry

fn json(d: &MetricDiff) -> String {
    serde_json::to_string(d).unwrap()
}

fn swapped_kind(kind: DifferenceKind) -> DifferenceKind {
    match kind {
        DifferenceKind::RowScopeExtra => DifferenceKind::RowScopeMissing,
        DifferenceKind::RowScopeMissing => DifferenceKind::RowScopeExtra,
        other => other,
    }
}

/// `forward` and `backward` (the same pair with the sides swapped) say the same thing.
fn assert_mirrored(forward: &[MetricDifference], backward: &[MetricDifference]) {
    let mut expected: Vec<(DifferenceKind, Option<PredicateRelation>, String, String)> = forward
        .iter()
        .map(|x| {
            (
                swapped_kind(x.kind),
                x.relation.map(PredicateRelation::swapped),
                x.right
                    .as_ref()
                    .map(|s| s.fragment.clone())
                    .unwrap_or_default(),
                x.left
                    .as_ref()
                    .map(|s| s.fragment.clone())
                    .unwrap_or_default(),
            )
        })
        .collect();
    let mut actual: Vec<(DifferenceKind, Option<PredicateRelation>, String, String)> = backward
        .iter()
        .map(|x| {
            (
                x.kind,
                x.relation,
                x.left
                    .as_ref()
                    .map(|s| s.fragment.clone())
                    .unwrap_or_default(),
                x.right
                    .as_ref()
                    .map(|s| s.fragment.clone())
                    .unwrap_or_default(),
            )
        })
        .collect();
    expected.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
    actual.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
    assert_eq!(expected, actual);
    for (f, b) in forward.iter().zip(backward) {
        if f.nested.len() == b.nested.len() && !f.nested.is_empty() {
            assert_mirrored(&f.nested, &b.nested);
        }
    }
}

#[test]
fn the_json_is_byte_identical_across_runs() {
    let a = grouped(
        &ratio("COUNTIF(status = 'x')", "COUNT(*)"),
        "status IN ('a', 'b') AND amount > 5 AND order_date >= DATE '2026-01-01'",
    );
    let b = grouped(
        &format!(
            "100 * {}",
            ratio("COUNTIF(status = 'y')", "COUNT(DISTINCT id)")
        ),
        "status != 'c' AND amount > 3 AND NOT is_test_account",
    );
    let first = json(&diff_of(&a, &b));
    for _ in 0..3 {
        assert_eq!(first, json(&diff_of(&a, &b)));
    }
    // Several differences, in kind order.
    let d = diff_of(&a, &b);
    assert!(d.differences.len() >= 4, "{first}");
    let order: Vec<DifferenceKind> = kinds(&d);
    let mut sorted = order.clone();
    sorted.sort();
    assert_eq!(order, sorted);
}

#[test]
fn swapping_the_sides_swaps_extra_missing_and_the_relations() {
    let cases = [
        (
            grouped(
                "SUM(amount)",
                "status IN ('a', 'b') AND NOT is_test_account",
            ),
            grouped("SUM(amount)", "status != 'c' AND amount > 5"),
        ),
        (
            grouped("SUM(amount)", "order_date >= DATE '2026-01-01'"),
            grouped(
                "SUM(amount)",
                "order_date >= DATE '2026-02-01' AND amount > 1",
            ),
        ),
        (
            grouped("COUNTIF(status = 'x')", "amount > 5 AND amount < 100"),
            grouped("COUNT(*)", "amount > 3"),
        ),
        (
            grouped(&ratio("SUM(amount)", "COUNT(*)"), "status = 'a'"),
            grouped("SUM(amount) / COUNT(*)", "status = 'b'"),
        ),
    ];
    for (a, b) in cases {
        let forward = diff_of(&a, &b);
        let backward = diff_of(&b, &a);
        assert!(!forward.differences.is_empty());
        assert_mirrored(&forward.differences, &backward.differences);
        assert_eq!(forward.equal_definitions, backward.equal_definitions);
    }
}

// ------------------------------------------------------------------ output

#[test]
fn markdown_has_a_row_per_difference_with_file_and_line() {
    let d = diff_of(
        &grouped("SUM(amount)", "NOT is_test_account"),
        &grouped("AVG(amount)", ""),
    );
    let text = render_markdown(&d);
    assert!(
        text.contains("| Kind | Severity | A | B | Explanation |"),
        "{text}"
    );
    assert!(text.contains("| aggregate_function | high |"));
    assert!(text.contains("| row_scope_extra | high |"));
    assert!(text.contains("definitions/model_a.sqlx:10"));
    assert!(text.contains("definitions/model_b.sqlx:8"));
    assert!(text.contains("orders.is_test_account"));

    let same = diff_of(&grouped("SUM(amount)", ""), &grouped("SUM(amount)", ""));
    let text = render_markdown(&same);
    assert!(text.contains("No differences"));
    assert!(text.contains("does not prove"));
}

#[test]
fn nested_differences_are_rows_after_their_parent() {
    let d = diff_of(
        &grouped(&ratio("SUM(amount)", "COUNT(*)"), ""),
        &grouped(&ratio("SUM(amount - 1)", "COUNT(*)"), ""),
    );
    let text = render_markdown(&d);
    let parent = text.find("| ratio_numerator |").expect(&text);
    let child = text
        .find("| numerator > measure_expression |")
        .expect(&text);
    assert!(parent < child);
}

#[test]
fn serialization_round_trips() {
    let d = diff_of(
        &grouped("SUM(amount)", "status = 'a'"),
        &grouped("AVG(amount)", ""),
    );
    let text = serde_json::to_string(&d).unwrap();
    let back: MetricDiff = serde_json::from_str(&text).unwrap();
    assert_eq!(back, d);
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["differences"][0]["kind"], "aggregate_function");
    assert_eq!(value["differences"][0]["severity"], "high");
    assert_eq!(value["equal_definitions"], false);
}

//! Comparisons the predicate solver must not read as two-valued or as whole numbers.
use kumosql_prover::logic::{equivalent_3vl, filter_equivalent, implies, never_true};
use kumosql_prover::*;
use kumosql_sql::parse_expr;

fn p(sql: &str) -> kumosql_sql::ast::Expr {
    parse_expr(sql).unwrap()
}

/// `STRUCT(1, NULL) = STRUCT(1, NULL)` is NULL: "If all non-NULL field values are equal, the
/// comparison returns NULL" (BigQuery operators, comparison operators). So `s = t OR s != t` is
/// not TRUE for every pair of non-NULL values when `s` and `t` may be STRUCTs.
#[test]
fn struct_equality_can_be_null() {
    let facts = PredicateFacts::default();
    let excluded = p("s = t OR s != t");
    let present = p("s IS NOT NULL AND t IS NOT NULL");
    for (a, b) in [(&excluded, &present), (&present, &excluded)] {
        assert!(!filter_equivalent(a, b, &facts).holds(), "{a:?} vs {b:?}");
        assert!(!equivalent_3vl(a, b, &facts).holds(), "{a:?} vs {b:?}");
    }
    assert!(!implies(&present, &excluded, &facts).holds());
    // Equality stays symmetric and contradicts inequality, STRUCT or not.
    assert!(implies(&p("s = t"), &p("t = s"), &facts).holds());
    assert!(never_true(&p("s = t AND s != t"), &facts).holds());
    // A side of known type (here a number) is not a STRUCT.
    assert!(filter_equivalent(&p("x = 1 OR x != 1"), &p("x IS NOT NULL"), &facts).holds());
}

/// DATE coerces implicitly to DATETIME (BigQuery conversion rules, coercion table), so a term
/// compared with DATE literals may hold a time of day between two dates.
#[test]
fn date_literals_do_not_make_whole_days() {
    let between = p("d > DATE '2020-01-01' AND d < DATE '2020-01-02'");
    let facts = PredicateFacts::default();
    assert!(!never_true(&between, &facts).holds());
    assert!(!filter_equivalent(&between, &p("FALSE"), &facts).holds());
    assert!(!filter_equivalent(
        &p("d > DATE '2020-01-01'"),
        &p("d >= DATE '2020-01-02'"),
        &facts
    )
    .holds());
    // A column declared DATE holds whole days.
    let mut dated = PredicateFacts::default();
    dated.types.insert("d".into(), "DATE".into());
    assert!(never_true(&between, &dated).holds());
    assert!(filter_equivalent(
        &p("d > DATE '2020-01-01'"),
        &p("d >= DATE '2020-01-02'"),
        &dated
    )
    .holds());
}

//! Mining a column-agreement assertion back into the fact.

use kumosql_analysis::assertion_facts::*;
use kumosql_facts::{col, lit, AgreementMode, Fact, Matching, Predicate};

fn resolve(t: &str) -> Option<String> {
    Some(t.to_lowercase())
}

fn facts(sql: &str) -> Vec<Fact> {
    let m = mine_violation_sql(sql, &resolve);
    assert!(m.declined.is_empty(), "{:?}", m.declined);
    assert!(m
        .recognized
        .iter()
        .all(|r| r.shape == Shape::ColumnAgreement));
    m.recognized.into_iter().map(|r| r.fact).collect()
}

fn codes(sql: &str) -> Vec<UnminedCode> {
    let m = mine_violation_sql(sql, &resolve);
    assert!(m.recognized.is_empty(), "{:?}", m.recognized);
    m.declined.iter().map(|d| d.code).collect()
}

fn agreement(mode: AgreementMode) -> Fact {
    Fact::column_agreement("ext_orders", ["location_id"])
        .references("dim_location", ["location_id"])
        .same_columns(["region", "subregion"])
        .mode(mode)
        .build()
        .unwrap()
}

#[test]
fn left_join_distinct_test_is_a_left_join_agreement() {
    let sql = "SELECT e.* FROM ext_orders e LEFT JOIN dim_location d ON e.location_id = d.location_id \
               WHERE e.region IS DISTINCT FROM d.region OR d.subregion IS DISTINCT FROM e.subregion";
    assert_eq!(facts(sql), [agreement(AgreementMode::LeftJoin)]);
}

#[test]
fn inner_join_is_matched_only() {
    let sql = "SELECT e.* FROM ext_orders e JOIN dim_location d ON e.location_id = d.location_id \
               WHERE (e.region IS DISTINCT FROM d.region OR e.subregion IS DISTINCT FROM d.subregion)";
    assert_eq!(facts(sql), [agreement(AgreementMode::MatchedOnly)]);
}

#[test]
fn generated_grouped_check_reads_back() {
    let sql = "SELECT
  _c.`location_id` AS `location_id`,
  COUNT(*) AS `violating_rows`
FROM `ext_orders` AS _c
LEFT JOIN `dim_location` AS _p
  ON _c.`location_id` = _p.`location_id`
  AND (_p.`active` = TRUE)
WHERE (0 < _c.`order_id`)
  AND (_c.`region` IS DISTINCT FROM _p.`region` OR _c.`subregion` IS DISTINCT FROM _p.`subregion`)
GROUP BY _c.`location_id`";
    let expected = Fact::column_agreement("ext_orders", ["location_id"])
        .references("dim_location", ["location_id"])
        .same_columns(["region", "subregion"])
        .child_filter(Predicate::gt(col("order_id"), lit(0)))
        .parent_filter(Predicate::eq(col("active"), lit(true)))
        .build()
        .unwrap();
    assert_eq!(facts(sql), [expected]);
}

#[test]
fn missing_parent_disjunct_adds_the_inclusion() {
    let sql = "SELECT e.* FROM ext_orders e LEFT JOIN dim_location d ON e.location_id = d.location_id \
               WHERE e.location_id IS NOT NULL \
               AND (d.location_id IS NULL OR e.region IS DISTINCT FROM d.region OR e.subregion IS DISTINCT FROM d.subregion)";
    let got = facts(sql);
    let guard = Predicate::is_not_null(col("location_id"));
    let inclusion = Fact::inclusion("ext_orders", ["location_id"])
        .references("dim_location", ["location_id"])
        .matching(Matching::Sql)
        .build()
        .unwrap();
    let agreement = Fact::column_agreement("ext_orders", ["location_id"])
        .references("dim_location", ["location_id"])
        .same_columns(["region", "subregion"])
        .child_filter(guard)
        .build()
        .unwrap();
    assert_eq!(got, [inclusion, agreement]);
}

#[test]
fn near_misses_are_declined() {
    // `=` misses NULL against a value, but the shape is still not an agreement
    assert!(!codes(
        "SELECT e.* FROM ext_orders e LEFT JOIN dim_location d ON e.location_id = d.location_id WHERE e.region <> d.region"
    )
    .is_empty());
    // AND of two distinct tests lists only rows that differ on both
    assert_eq!(
        codes("SELECT e.* FROM ext_orders e LEFT JOIN dim_location d ON e.location_id = d.location_id \
               WHERE e.region IS DISTINCT FROM d.region AND e.subregion IS DISTINCT FROM d.subregion"),
        [UnminedCode::UnrecognizedShape]
    );
    // a NULL test on a payload column is not a missing parent
    assert_eq!(
        codes("SELECT e.* FROM ext_orders e LEFT JOIN dim_location d ON e.location_id = d.location_id \
               WHERE d.region IS NULL OR e.region IS DISTINCT FROM d.region"),
        [UnminedCode::ParentColumnNotJoinKey]
    );
    // under an inner join, `parent.key IS NULL` never holds
    assert_eq!(
        codes(
            "SELECT e.* FROM ext_orders e JOIN dim_location d ON e.location_id = d.location_id \
               WHERE d.location_id IS NULL OR e.region IS DISTINCT FROM d.region"
        ),
        [UnminedCode::UnrecognizedShape]
    );
}

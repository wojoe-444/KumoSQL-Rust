//! Mining standalone Dataform column-agreement assertions.

use kumosql_analysis::assertion_facts::{mine_violation_sql, Shape, UnminedCode};
use kumosql_facts::{col, lit, Fact, Matching, Predicate};

fn none(_: &str) -> Option<String> {
    None
}

#[test]
fn mines_plain_composite_null_safe_and_scoped_column_agreements() {
    // Plain INNER JOIN with IS DISTINCT FROM.
    let m = mine_violation_sql(
        "SELECT o.order_id FROM orders AS o INNER JOIN customers AS c ON o.customer_id = c.customer_id WHERE o.sales_region IS DISTINCT FROM c.region",
        &none,
    );
    assert!(m.declined.is_empty(), "{:?}", m.declined);
    assert_eq!(m.recognized.len(), 1);
    assert_eq!(m.recognized[0].shape, Shape::ColumnAgreement);
    let expected = Fact::column_agreement("orders", ["customer_id"], ["sales_region"])
        .with_reference("customers", ["customer_id"], ["region"])
        .build()
        .unwrap();
    assert_eq!(m.recognized[0].fact.id(), expected.id());

    // Composite keys with IS NOT DISTINCT FROM and multiple OR disjuncts (reversed operand order).
    let m2 = mine_violation_sql(
        "SELECT 1 FROM orders o JOIN locations l ON o.tenant_id IS NOT DISTINCT FROM l.tenant_id AND o.loc_id IS NOT DISTINCT FROM l.id WHERE (l.region IS DISTINCT FROM o.sales_region OR NOT (o.sales_subregion IS NOT DISTINCT FROM l.subregion))",
        &none,
    );
    assert!(m2.declined.is_empty(), "{:?}", m2.declined);
    let expected2 = Fact::column_agreement(
        "orders",
        ["tenant_id", "loc_id"],
        ["sales_region", "sales_subregion"],
    )
    .with_reference("locations", ["tenant_id", "id"], ["region", "subregion"])
    .key_matching(Matching::NullSafe)
    .build()
    .unwrap();
    assert_eq!(m2.recognized[0].fact.id(), expected2.id());

    // Guarded != with both NULL directions.
    let m3 = mine_violation_sql(
        "SELECT o.id FROM orders o JOIN customers c ON o.customer_id = c.id WHERE (o.sales_region != c.region OR (o.sales_region IS NULL AND c.region IS NOT NULL) OR (o.sales_region IS NOT NULL AND c.region IS NULL))",
        &none,
    );
    assert!(m3.declined.is_empty(), "{:?}", m3.declined);
    let expected3 = Fact::column_agreement("orders", ["customer_id"], ["sales_region"])
        .with_reference("customers", ["id"], ["region"])
        .build()
        .unwrap();
    assert_eq!(m3.recognized[0].fact.id(), expected3.id());

    // Scoped != guarded by IS NOT NULL on both sides, plus extra scope conjuncts in ON and WHERE.
    let m4 = mine_violation_sql(
        "SELECT o.id FROM orders o JOIN customers c ON o.customer_id = c.id AND c.active = TRUE WHERE o.sales_region <> c.region AND o.sales_region IS NOT NULL AND c.region IS NOT NULL AND o.status = 'open'",
        &none,
    );
    assert!(m4.declined.is_empty(), "{:?}", m4.declined);
    let expected4 = Fact::column_agreement("orders", ["customer_id"], ["sales_region"])
        .with_reference("customers", ["id"], ["region"])
        .source_filter(
            Predicate::is_not_null(col("sales_region"))
                .and(Predicate::eq(col("status"), lit("open"))),
        )
        .reference_filter(
            Predicate::eq(col("active"), lit(true)).and(Predicate::is_not_null(col("region"))),
        )
        .build()
        .unwrap();
    assert_eq!(m4.recognized[0].fact.id(), expected4.id());

    // Counting wrapper shape produced by kumosql-checks roundtrips identically.
    let m5 = mine_violation_sql(
        "SELECT _s.`customer_id` AS `customer_id`, COUNT(*) AS `violating_rows` FROM `orders` AS _s INNER JOIN `customers` AS _r ON _s.`customer_id` = _r.`customer_id` WHERE _s.`sales_region` IS DISTINCT FROM _r.`region` GROUP BY _s.`customer_id`",
        &none,
    );
    assert!(m5.declined.is_empty(), "{:?}", m5.declined);
    assert_eq!(m5.recognized[0].fact.id(), expected.id());
}

#[test]
fn declines_unsound_column_agreement_shapes() {
    // Unguarded != / <> skips NULL mismatches.
    for sql in [
        "SELECT o.id FROM orders o JOIN customers c ON o.customer_id = c.id WHERE o.sales_region != c.region",
        "SELECT o.id FROM orders o JOIN customers c ON o.customer_id = c.id WHERE o.sales_region <> c.region",
        // Only one NULL direction guarded.
        "SELECT o.id FROM orders o JOIN customers c ON o.customer_id = c.id WHERE (o.sales_region != c.region OR (o.sales_region IS NULL AND c.region IS NOT NULL))",
        // Separate AND-ed disagreements only catch rows where BOTH differ.
        "SELECT o.id FROM orders o JOIN customers c ON o.customer_id = c.id WHERE o.sales_region IS DISTINCT FROM c.region AND o.sales_subregion IS DISTINCT FROM c.subregion",
    ] {
        let m = mine_violation_sql(sql, &none);
        assert!(m.recognized.is_empty(), "should decline: {sql}");
        assert_eq!(m.declined[0].code, UnminedCode::UnsupportedPredicate, "{sql}");
    }

    // Mixed = and IS NOT DISTINCT FROM join keys.
    let mixed = mine_violation_sql(
        "SELECT o.id FROM orders o JOIN customers c ON o.a = c.a AND o.b IS NOT DISTINCT FROM c.b WHERE o.sales_region IS DISTINCT FROM c.region",
        &none,
    );
    assert!(mixed.recognized.is_empty());
    assert_eq!(mixed.declined[0].code, UnminedCode::NonKeyJoinCondition);

    // No WHERE clause.
    let no_where = mine_violation_sql(
        "SELECT o.id FROM orders o JOIN customers c ON o.customer_id = c.id",
        &none,
    );
    assert!(no_where.recognized.is_empty());
    assert_eq!(no_where.declined[0].code, UnminedCode::NoWhere);
}

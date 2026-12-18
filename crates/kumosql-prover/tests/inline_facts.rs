use kumosql_prover::{
    prove_equivalent, ProveOptions, ProverSchema, TableSchema, DECLARED_FACTS_NOTE,
};

/// Declared INT64 columns. Dropping DISTINCT over a key needs a declared type whose grouping
/// reflects value identity (a STRING key may carry a collation the schema cannot state).
fn int64(table: &str, columns: &[&str]) -> ProveOptions {
    ProveOptions::default().with_schema(ProverSchema::new().with_table(
        table,
        TableSchema::default().with_types(columns.iter().map(|c| (*c, "INT64"))),
    ))
}

#[test]
fn inline_facts_are_explicit_proof_assumptions() {
    for (left, right, opts, premise) in [
        (
            "SELECT DISTINCT id FROM orders",
            "SELECT id FROM orders",
            int64("orders", &["id"]).with_unique_key("orders", ["id"]),
            "(id) is unique in orders (declared key)",
        ),
        (
            "SELECT COUNT(id) AS n FROM orders",
            "SELECT COUNT(*) AS n FROM orders",
            ProveOptions::default().with_not_null("orders", ["id"]),
            "orders.id is NOT NULL (declared)",
        ),
    ] {
        assert!(!prove_equivalent(left, right, &ProveOptions::default()).proven());
        let result = prove_equivalent(left, right, &opts);
        assert!(result.proven(), "{result:?}");
        assert!(
            result.assumptions.iter().any(|a| a == premise),
            "{result:?}"
        );
        assert!(result.assumptions.iter().any(|a| a == DECLARED_FACTS_NOTE));
        assert!(result.conditions.is_empty());
    }
}

#[test]
fn a_proof_can_require_both_inline_facts() {
    let left = "SELECT DISTINCT id FROM orders WHERE id IS NOT NULL";
    let right = "SELECT id FROM orders";
    let key = int64("orders", &["id"]).with_unique_key("orders", ["id"]);
    let non_null = int64("orders", &["id"]).with_not_null("orders", ["id"]);
    assert!(!prove_equivalent(left, right, &key).proven());
    assert!(!prove_equivalent(left, right, &non_null).proven());

    let result = prove_equivalent(left, right, &key.with_not_null("orders", ["id"]));
    assert!(result.proven(), "{result:?}");
    for fact in ["(id) is unique in orders", "orders.id is NOT NULL"] {
        assert!(
            result.assumptions.iter().any(|a| a.contains(fact)),
            "{result:?}"
        );
    }
}

#[test]
fn a_composite_key_does_not_imply_individual_uniqueness_or_non_nullness() {
    let opts = int64("orders", &["tenant", "id"]).with_unique_key("orders", ["tenant", "id"]);
    let distinct = |cols: &str| {
        prove_equivalent(
            &format!("SELECT DISTINCT {cols} FROM orders"),
            &format!("SELECT {cols} FROM orders"),
            &opts,
        )
    };
    assert!(distinct("tenant, id").proven());
    assert!(!distinct("id").proven());
    assert!(!prove_equivalent(
        "SELECT COUNT(id) AS n FROM orders",
        "SELECT COUNT(*) AS n FROM orders",
        &opts
    )
    .proven());
}

#[test]
fn builders_merge_facts_without_inventing_a_column_inventory() {
    let schema = ProverSchema::new()
        .with_table("sales.Orders", TableSchema::new(["id", "amount"]))
        .with_not_null("sales.Orders", ["ID"])
        .with_unique_key("customers", ["ID"]);
    let opts = ProveOptions::default()
        .with_schema(schema)
        .with_unique_key("`sales.Orders`", ["ID"])
        .with_not_null("sales.Orders", ["id", "amount"])
        .with_not_null("customers", ["id"]);
    let schema = opts.schema.unwrap();
    assert_eq!(
        schema.table("sales.Orders"),
        Some(
            &TableSchema::new(["id", "amount"])
                .with_not_null(["id", "amount"])
                .with_unique_key(["id"])
        )
    );
    assert_eq!(schema.table("customers").unwrap().has_column("name"), None);
    assert!(schema.table("sales.orders").is_none());
    assert!(schema.table("other.sales.Orders").is_none());
}

#[test]
fn a_snapshot_read_gets_no_declared_facts() {
    // The declarations describe the current table. FOR SYSTEM_TIME AS OF reads an earlier
    // snapshot, which they need not describe.
    let opts = int64("orders", &["id"])
        .with_unique_key("orders", ["id"])
        .with_not_null("orders", ["id"]);
    for (left, right) in [
        ("SELECT DISTINCT id FROM orders", "SELECT id FROM orders"),
        (
            "SELECT id FROM orders WHERE id IS NOT NULL",
            "SELECT id FROM orders",
        ),
        (
            "SELECT COUNT(id) AS n FROM orders",
            "SELECT COUNT(*) AS n FROM orders",
        ),
    ] {
        assert!(prove_equivalent(left, right, &opts).proven(), "{left}");
        let snapshot = |sql: &str| {
            sql.replace(
                "FROM orders",
                "FROM orders FOR SYSTEM_TIME AS OF TIMESTAMP '2020-01-01'",
            )
        };
        let result = prove_equivalent(&snapshot(left), &snapshot(right), &opts);
        assert!(!result.proven(), "{left}: {result:?}");
    }
}

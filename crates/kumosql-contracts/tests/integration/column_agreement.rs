//! Manifest round-trip, strict validation, and sound join-shortcut rewriting tests.

use kumosql_contracts::{
    prove_equivalent_with_bridge, CarryReason, Contract, ContractSet, ProverBridge,
};
use kumosql_facts::{col, lit, AdmissionContext, Fact, Matching, Predicate, SelectionPolicy};
use kumosql_prover::{assess, decide, EquivalenceStatus, ProofOutcome, ProveOptions};

fn build_bridge(facts: impl IntoIterator<Item = Fact>) -> ProverBridge {
    let mut set = ContractSet::named("test");
    for f in facts {
        set.add(Contract::declared(f)).unwrap();
    }
    ProverBridge::from_contracts(
        &set,
        SelectionPolicy::contractual(),
        &AdmissionContext::new(),
    )
}

#[test]
fn manifest_column_agreement_round_trips_and_rejects_bad_inputs() {
    let ca = Fact::column_agreement(
        "sales.orders",
        ["tenant_id", "customer_id"],
        ["sales_region", "sales_subregion"],
    )
    .with_reference(
        "sales.customers",
        ["tenant_id", "customer_id"],
        ["region", "subregion"],
    )
    .source_filter(Predicate::eq(col("status"), lit("open")))
    .reference_filter(Predicate::eq(col("active"), lit(true)))
    .key_matching(Matching::NullSafe)
    .build()
    .unwrap();
    let ca_default = Fact::column_agreement("sales.orders", ["customer_id"], ["sales_region"])
        .with_reference("sales.customers", ["customer_id"], ["region"])
        .build()
        .unwrap();
    let mut set = ContractSet::named("m");
    set.add(Contract::declared(ca.clone()).label("ag_ns"))
        .unwrap();
    set.add(Contract::declared(ca_default.clone()).label("ag_sql"))
        .unwrap();
    let json = set.to_json().unwrap();
    assert!(json.contains("\"kind\": \"column_agreement\""));
    assert!(json.contains("\"key_matching\": \"null_safe\""));
    // Default `sql` key_matching is omitted on serialize.
    let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert!(parsed["contracts"][1]["fact"].get("key_matching").is_none());

    let back = ContractSet::from_json_named("m", &json).unwrap();
    assert_eq!(back, set);

    // Strict deserialization rejects unknown fields, wrong enums, missing keys, without leaking values.
    let bad_cases = [
        (
            r#"{"contracts":[{"fact":{"kind":"column_agreement","source":{"relation":"o","keys":["k"],"columns":["c"],"extra":1},"reference":{"relation":"r","keys":["k"],"columns":["c"]}}}]}"#,
            "contracts[0].fact.source.extra",
        ),
        (
            r#"{"contracts":[{"fact":{"kind":"column_agreement","source":{"relation":"o","keys":["k"],"columns":["c"]},"reference":{"relation":"r","keys":["k"],"columns":["c"]},"bogus":true}}]}"#,
            "contracts[0].fact.bogus",
        ),
        (
            r#"{"contracts":[{"fact":{"kind":"column_agreement","source":{"relation":"o","keys":["k"],"columns":["c"]},"reference":{"relation":"r","keys":["k"],"columns":["c"]},"key_matching":"secret_token"}}]}"#,
            "contracts[0].fact.key_matching",
        ),
        (
            r#"{"contracts":[{"fact":{"kind":"column_agreement","source":{"relation":"o","columns":["c"]},"reference":{"relation":"r","keys":["k"],"columns":["c"]}}}]}"#,
            "contracts[0].fact.source.keys",
        ),
        (
            r#"{"contracts":[{"fact":{"kind":"column_agreement","source":{"relation":"o","keys":["k"]},"reference":{"relation":"r","keys":["k"],"columns":["c"]}}}]}"#,
            "contracts[0].fact.source.columns",
        ),
    ];
    for (input, expected_path) in bad_cases {
        let err = ContractSet::from_json(input).unwrap_err();
        assert_eq!(err.path, expected_path, "{err}");
        assert!(!err.to_string().contains("secret_token"), "{err}");
    }
}

#[test]
fn left_join_shortcut_rewrites_aliases_and_preserves_output_names_and_admission() {
    let ca = Fact::column_agreement(
        "orders",
        ["customer_id"],
        ["sales_region", "sales_subregion"],
    )
    .with_reference("customers", ["customer_id"], ["region", "subregion"])
    .build()
    .unwrap();
    let uniq = Fact::unique("customers")
        .columns(["customer_id"])
        .build()
        .unwrap();
    let inc = Fact::inclusion("orders", ["customer_id"])
        .references("customers", ["customer_id"])
        .build()
        .unwrap();
    let nn = Fact::not_null("orders", "customer_id").build().unwrap();
    let bridge = build_bridge([ca.clone(), uniq.clone(), inc.clone(), nn.clone()]);
    assert!(bridge
        .carried()
        .iter()
        .any(|c| c.id == ca.id() && c.reason == CarryReason::ColumnAgreement));

    let left = "SELECT o.order_id, c.region, c.subregion AS sub FROM orders AS o LEFT JOIN customers AS c ON o.customer_id = c.customer_id WHERE o.amount > 0";
    let right = "SELECT o.order_id, o.sales_region AS region, o.sales_subregion AS sub FROM orders AS o WHERE o.amount > 0";
    let opts = ProveOptions::default();
    let res = prove_equivalent_with_bridge(left, right, &bridge, &opts);
    assert_eq!(
        res.result.status,
        EquivalenceStatus::Proven,
        "{:?}",
        res.result
    );
    assert_eq!(res.applied_shortcuts.len(), 1);
    assert!(res.rewritten_left.is_some());
    assert!(res.rewritten_right.is_none());
    let sc = &res.applied_shortcuts[0];
    assert!(sc.premises.contains(&ca.id()));
    assert!(sc.premises.contains(&uniq.id()));
    assert!(sc.premises.contains(&inc.id()));
    assert!(sc.premises.contains(&nn.id()));

    // Admission must fail closed (Conditional, not Unconditional) because shortcut rests on a contract.
    let assessment = assess(left, right, &res.result, &opts);
    assert_eq!(assessment.outcome, ProofOutcome::Conditional);
    let adm = decide(&assessment, &Default::default());
    assert!(!adm.permitted);
}

#[test]
fn inner_join_null_safe_and_scoped_shortcuts() {
    // Null-safe key matching needs NO NotNull fact on source_keys.
    let ca_ns = Fact::column_agreement("orders", ["customer_id"], ["sales_region"])
        .with_reference("customers", ["id"], ["region"])
        .key_matching(Matching::NullSafe)
        .build()
        .unwrap();
    let uniq = Fact::unique("customers").columns(["id"]).build().unwrap();
    let inc_ns = Fact::inclusion("orders", ["customer_id"])
        .references("customers", ["id"])
        .matching(Matching::NullSafe)
        .build()
        .unwrap();
    let bridge = build_bridge([ca_ns, uniq, inc_ns]);
    let left = "SELECT O.order_id, C.region FROM orders O INNER JOIN customers C ON O.customer_id IS NOT DISTINCT FROM C.id ORDER BY region";
    let right = "SELECT O.order_id, O.sales_region AS region FROM orders O ORDER BY region";
    let res = prove_equivalent_with_bridge(left, right, &bridge, &ProveOptions::default());
    assert_eq!(
        res.result.status,
        EquivalenceStatus::Proven,
        "{:?}",
        res.result
    );
    assert_eq!(res.applied_shortcuts.len(), 1);

    // Scoped contracts apply when the query guarantees matching scope conjuncts.
    let active_src = Predicate::eq(col("active"), lit(true));
    let active_ref = Predicate::eq(col("live"), lit(true));
    let ca_sc = Fact::column_agreement("orders", ["customer_id"], ["sales_region"])
        .with_reference("customers", ["id"], ["region"])
        .source_filter(active_src.clone())
        .reference_filter(active_ref.clone())
        .build()
        .unwrap();
    let uniq_sc = Fact::unique("customers")
        .columns(["id"])
        .filter(active_ref.clone())
        .build()
        .unwrap();
    let inc_sc = Fact::inclusion("orders", ["customer_id"])
        .references("customers", ["id"])
        .child_filter(active_src.clone())
        .parent_filter(active_ref)
        .build()
        .unwrap();
    let nn_sc = Fact::not_null("orders", "customer_id")
        .filter(active_src)
        .build()
        .unwrap();
    let scoped_bridge = build_bridge([ca_sc, uniq_sc, inc_sc, nn_sc]);
    let scoped_left = "SELECT o.order_id, c.region FROM orders o LEFT JOIN customers c ON o.customer_id = c.id AND c.live = TRUE WHERE o.active = TRUE";
    let scoped_right =
        "SELECT o.order_id, o.sales_region AS region FROM orders o WHERE o.active = TRUE";
    let scoped_res = prove_equivalent_with_bridge(
        scoped_left,
        scoped_right,
        &scoped_bridge,
        &ProveOptions::default(),
    );
    assert_eq!(
        scoped_res.result.status,
        EquivalenceStatus::Proven,
        "{:?}",
        scoped_res.result
    );
    assert_eq!(scoped_res.applied_shortcuts.len(), 1);

    // Without the scope filter on the query, shortcut must be skipped!
    let unscoped_q =
        "SELECT o.order_id, c.region FROM orders o LEFT JOIN customers c ON o.customer_id = c.id";
    let skipped_res = prove_equivalent_with_bridge(
        unscoped_q,
        scoped_right,
        &scoped_bridge,
        &ProveOptions::default(),
    );
    assert!(skipped_res.applied_shortcuts.is_empty());
    assert!(!skipped_res.skipped_shortcuts.is_empty());
}

#[test]
fn unsound_shortcuts_are_always_skipped() {
    let ca = Fact::column_agreement("orders", ["customer_id"], ["sales_region"])
        .with_reference("customers", ["id"], ["region"])
        .build()
        .unwrap();
    let uniq = Fact::unique("customers").columns(["id"]).build().unwrap();
    let inc = Fact::inclusion("orders", ["customer_id"])
        .references("customers", ["id"])
        .build()
        .unwrap();
    let nn = Fact::not_null("orders", "customer_id").build().unwrap();
    let right = "SELECT o.order_id, o.sales_region AS region FROM orders o";
    let left_ok =
        "SELECT o.order_id, c.region FROM orders o LEFT JOIN customers c ON o.customer_id = c.id";

    // Missing inclusion -> skipped for both LEFT and INNER JOIN.
    let no_inc = build_bridge([ca.clone(), uniq.clone(), nn.clone()]);
    let r1 = prove_equivalent_with_bridge(left_ok, right, &no_inc, &ProveOptions::default());
    assert!(r1.applied_shortcuts.is_empty() && !r1.skipped_shortcuts.is_empty());

    // Missing uniqueness -> skipped (fanout risk).
    let no_uniq = build_bridge([ca.clone(), inc.clone(), nn.clone()]);
    let r2 = prove_equivalent_with_bridge(left_ok, right, &no_uniq, &ProveOptions::default());
    assert!(r2.applied_shortcuts.is_empty() && !r2.skipped_shortcuts.is_empty());

    // Missing NotNull on Sql matching -> skipped.
    let no_nn = build_bridge([ca.clone(), uniq.clone(), inc.clone()]);
    let r3 = prove_equivalent_with_bridge(left_ok, right, &no_nn, &ProveOptions::default());
    assert!(r3.applied_shortcuts.is_empty() && !r3.skipped_shortcuts.is_empty());

    // Wildcard, uncovered column, unqualified column, whole-row ref -> skipped.
    let full = build_bridge([ca.clone(), uniq.clone(), inc.clone(), nn.clone()]);
    for bad_sql in [
        "SELECT * FROM orders o LEFT JOIN customers c ON o.customer_id = c.id",
        "SELECT o.order_id, c.* FROM orders o LEFT JOIN customers c ON o.customer_id = c.id",
        "SELECT o.order_id, c.region, c.tier FROM orders o LEFT JOIN customers c ON o.customer_id = c.id",
        "SELECT o.order_id, c.region FROM orders o LEFT JOIN customers c ON o.customer_id = c.id WHERE status = 'paid'",
        "SELECT o.order_id, TO_JSON_STRING(c) FROM orders o LEFT JOIN customers c ON o.customer_id = c.id",
    ] {
        let r = prove_equivalent_with_bridge(bad_sql, right, &full, &ProveOptions::default());
        assert!(r.applied_shortcuts.is_empty(), "should skip: {bad_sql}");
        assert!(!r.skipped_shortcuts.is_empty(), "should record skip: {bad_sql}");
    }

    // Exploratory policy never rewrites.
    let mut set = ContractSet::named("exp");
    for f in [ca, uniq, inc, nn] {
        set.add(Contract::declared(f)).unwrap();
    }
    let exp_bridge = ProverBridge::from_contracts(
        &set,
        SelectionPolicy::exploratory(),
        &AdmissionContext::new(),
    );
    let r_exp = prove_equivalent_with_bridge(left_ok, right, &exp_bridge, &ProveOptions::default());
    assert!(r_exp.applied_shortcuts.is_empty());
    assert!(r_exp.rewritten_left.is_none());
}

#[test]
fn column_agreement_yaml_manifest_roundtrip() {
    let fact = Fact::column_agreement("sales.orders", ["location_id"], ["sales_region"])
        .with_reference("core.locations", ["location_id"], ["region"])
        .build()
        .unwrap();
    let mut set = ContractSet::named("shortcuts");
    set.add(Contract::declared(fact).label("orders_location_region"))
        .unwrap();
    let yaml = set.to_yaml().unwrap();
    assert!(yaml.contains("column_agreement"));
    let parsed = ContractSet::from_yaml_named("shortcuts", &yaml).unwrap();
    assert_eq!(parsed.to_json().unwrap(), set.to_json().unwrap());
}

#[test]
fn shortcut_sees_columns_in_every_nested_expression() {
    let ca = Fact::column_agreement("orders", ["customer_id"], ["sales_region"])
        .with_reference("customers", ["customer_id"], ["region"])
        .build()
        .unwrap();
    let uniq = Fact::unique("customers")
        .columns(["customer_id"])
        .build()
        .unwrap();
    let inc = Fact::inclusion("orders", ["customer_id"])
        .references("customers", ["customer_id"])
        .build()
        .unwrap();
    let nn = Fact::not_null("orders", "customer_id").build().unwrap();
    let bridge = build_bridge([ca, uniq, inc, nn]);
    let join = "FROM orders o LEFT JOIN customers c ON o.customer_id = c.customer_id";
    let right = "SELECT o.order_id FROM orders o";
    let run = |select: &str| {
        let left = format!("SELECT {select} {join}");
        prove_equivalent_with_bridge(&left, right, &bridge, &ProveOptions::default())
    };
    // an array, struct or subscript used to recurse until the stack overflowed
    for covered in ["[c.region]", "STRUCT(c.region)", "[c.region][OFFSET(0)]"] {
        assert_eq!(run(covered).applied_shortcuts.len(), 1, "{covered}");
    }
    // an uncovered column in these positions used to be missed
    for uncovered in [
        "o.tag IN UNNEST(c.tags)",
        "MAX(o.amount HAVING MAX c.rank)",
        "INTERVAL c.days DAY",
    ] {
        assert!(run(uncovered).applied_shortcuts.is_empty(), "{uncovered}");
    }
}

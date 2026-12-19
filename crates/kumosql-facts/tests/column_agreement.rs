//! Column agreement: identity, validation and the reference semantics on small instances.

use kumosql_facts::{
    col, lit, row, AgreementMode, Fact, FactError, Instance, Predicate, Value, ViolationReason,
};

fn agreement() -> kumosql_facts::ColumnAgreementBuilder {
    Fact::column_agreement("ext_orders", ["location_id"])
        .references("dim_location", ["location_id"])
}

fn fact() -> Fact {
    agreement()
        .same_columns(["region", "subregion"])
        .build()
        .unwrap()
}

fn order(
    id: impl Into<Value>,
    region: impl Into<Value>,
    subregion: impl Into<Value>,
) -> kumosql_facts::Row {
    row([
        ("location_id", id.into()),
        ("region", region.into()),
        ("subregion", subregion.into()),
    ])
}

fn instance(orders: Vec<kumosql_facts::Row>, locations: Vec<kumosql_facts::Row>) -> Instance {
    Instance::new()
        .with_rows("ext_orders", orders)
        .with_rows("dim_location", locations)
}

#[test]
fn identity_ignores_column_order_but_keeps_pairing() {
    let a = fact();
    let b = agreement()
        .same_columns(["subregion", "region"])
        .build()
        .unwrap();
    assert_eq!(a.id(), b.id());
    assert_eq!(a.canonical_text(), b.canonical_text());
    // pairs stay aligned: swapping only the parent side is a different fact
    let crossed = agreement()
        .columns(["region", "subregion"], ["subregion", "region"])
        .build()
        .unwrap();
    assert_ne!(a.id(), crossed.id());
    // composite keys normalize as pairs too
    let k1 = Fact::column_agreement("c", ["a", "b"])
        .references("p", ["x", "y"])
        .same_columns(["v"])
        .build()
        .unwrap();
    let k2 = Fact::column_agreement("c", ["b", "a"])
        .references("p", ["y", "x"])
        .same_columns(["v"])
        .build()
        .unwrap();
    assert_eq!(k1.id(), k2.id());
    // the mode is part of the identity
    let matched = agreement()
        .same_columns(["region", "subregion"])
        .matched_only()
        .build()
        .unwrap();
    assert_ne!(a.id(), matched.id());
    assert_eq!(a.kind_name(), "column_agreement");
    assert!(a.canonical_text().starts_with("column_agreement("));
}

#[test]
fn identity_of_existing_kinds_is_unchanged() {
    // a fixed id for an existing kind: adding a kind must not move any old identity
    let unique = Fact::unique("orders")
        .columns(["order_id"])
        .build()
        .unwrap();
    assert_eq!(
        unique.canonical_text(),
        "unique(scope(\"orders\",true),[\"order_id\"],null_safe)"
    );
}

#[test]
fn validation_names_the_structural_problem() {
    let no_keys = Fact::column_agreement("c", Vec::<&str>::new())
        .references("p", Vec::<&str>::new())
        .same_columns(["v"])
        .build();
    assert!(matches!(no_keys, Err(FactError::EmptyColumns { .. })));
    let no_payload = Fact::column_agreement("c", ["k"])
        .references("p", ["k"])
        .build();
    assert!(matches!(no_payload, Err(FactError::EmptyColumns { .. })));
    let key_arity = Fact::column_agreement("c", ["k", "j"])
        .references("p", ["k"])
        .same_columns(["v"])
        .build();
    assert_eq!(
        key_arity,
        Err(FactError::AgreementArityMismatch {
            what: "key columns",
            child: 2,
            parent: 1
        })
    );
    let payload_arity = Fact::column_agreement("c", ["k"])
        .references("p", ["k"])
        .columns(["v", "w"], ["v"])
        .build();
    assert!(matches!(
        payload_arity,
        Err(FactError::AgreementArityMismatch {
            what: "payload columns",
            ..
        })
    ));
    let no_parent = Fact::column_agreement("c", ["k"])
        .same_columns(["v"])
        .build();
    assert!(matches!(no_parent, Err(FactError::BadName { .. })));
}

#[test]
fn serde_round_trip() {
    let f = agreement()
        .same_columns(["region"])
        .child_filter(Predicate::is_not_null(col("region")))
        .parent_filter(Predicate::eq(col("active"), lit(true)))
        .matched_only()
        .build()
        .unwrap();
    let text = serde_json::to_string(&f).unwrap();
    assert!(text.contains("\"fact\":\"column_agreement\""), "{text}");
    assert!(text.contains("\"mode\":\"matched_only\""), "{text}");
    let back: Fact = serde_json::from_str(&text).unwrap();
    assert_eq!(back, f);
    assert_eq!(back.id(), f.id());
}

#[test]
fn matched_rows_agree_null_safely() {
    let f = fact();
    // equal values and equal NULLs agree
    let ok = instance(
        vec![order(1, "north", Value::Null)],
        vec![order(1, "north", Value::Null)],
    );
    assert!(f.holds_in(&ok).unwrap());
    // a value against a NULL is a disagreement (`<>` would miss it)
    for (child, parent) in [
        (order(1, "north", Value::Null), order(1, "north", "east")),
        (order(1, "north", "east"), order(1, "north", Value::Null)),
        (order(1, "north", "east"), order(1, "south", "east")),
    ] {
        let v = f.check(&instance(vec![child], vec![parent])).unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].reason, ViolationReason::AgreementConflict);
        assert_eq!(v[0].rows, vec![0]);
    }
}

#[test]
fn unmatched_rows_must_be_null_under_left_join_only() {
    let left = fact();
    let matched_only = agreement()
        .same_columns(["region", "subregion"])
        .matched_only()
        .build()
        .unwrap();
    // no parent for key 2; and a NULL key never matches, even a NULL parent key
    let data = instance(
        vec![
            order(2, "north", Value::Null),
            order(Value::Null, "north", "east"),
        ],
        vec![
            order(1, "north", "east"),
            order(Value::Null, "north", "east"),
        ],
    );
    let v = left.check(&data).unwrap();
    assert_eq!(v.len(), 1);
    assert_eq!(v[0].reason, ViolationReason::UnmatchedPayload);
    assert_eq!(v[0].rows, vec![0, 1]);
    assert!(matched_only.holds_in(&data).unwrap());
    // an unmatched row with an all-NULL payload agrees with the outer join's NULLs
    let nulls = instance(vec![order(2, Value::Null, Value::Null)], vec![]);
    assert!(left.holds_in(&nulls).unwrap());
}

#[test]
fn every_matched_parent_row_must_agree() {
    // the parent key repeats (fan-out): one agreeing row does not excuse the other
    let f = fact();
    let data = instance(
        vec![order(1, "north", "east")],
        vec![order(1, "north", "east"), order(1, "north", "west")],
    );
    let v = f.check(&data).unwrap();
    assert_eq!(v[0].reason, ViolationReason::AgreementConflict);
    // duplicates that agree are fine: the fact says nothing about uniqueness
    let dup = instance(
        vec![order(1, "north", "east")],
        vec![order(1, "north", "east"), order(1, "north", "east")],
    );
    assert!(f.holds_in(&dup).unwrap());
}

#[test]
fn scopes_select_children_and_matchable_parents() {
    let active = |id: i64, region: &str, on: bool| {
        row([
            ("location_id", Value::Int(id)),
            ("region", Value::from(region)),
            ("active", Value::Bool(on)),
        ])
    };
    let f = agreement()
        .same_columns(["region"])
        .parent_filter(Predicate::eq(col("active"), lit(true)))
        .build()
        .unwrap();
    // the only parent row is out of scope: the child is unmatched and must be NULL
    let data = Instance::new()
        .with_rows(
            "ext_orders",
            vec![row([
                ("location_id", Value::Int(1)),
                ("region", Value::from("north")),
            ])],
        )
        .with_rows("dim_location", vec![active(1, "north", false)]);
    assert_eq!(
        f.check(&data).unwrap()[0].reason,
        ViolationReason::UnmatchedPayload
    );
    // an out-of-scope parent row that disagrees is never compared
    let data = Instance::new()
        .with_rows(
            "ext_orders",
            vec![row([
                ("location_id", Value::Int(1)),
                ("region", Value::from("north")),
            ])],
        )
        .with_rows(
            "dim_location",
            vec![active(1, "north", true), active(1, "south", false)],
        );
    assert!(f.holds_in(&data).unwrap());
    // a child scope exempts the rows outside it
    let scoped = agreement()
        .same_columns(["region"])
        .child_filter(Predicate::ne(col("location_id"), lit(2)))
        .build()
        .unwrap();
    let data = Instance::new()
        .with_rows(
            "ext_orders",
            vec![row([
                ("location_id", Value::Int(2)),
                ("region", Value::from("north")),
            ])],
        )
        .with_rows("dim_location", vec![]);
    assert!(scoped.holds_in(&data).unwrap());
}

#[test]
fn display_names_structure_only() {
    let text = fact().to_string();
    assert!(text.contains("left_join column agreement"), "{text}");
    assert!(
        text.contains("ext_orders") && text.contains("dim_location"),
        "{text}"
    );
    assert_eq!(AgreementMode::default(), AgreementMode::LeftJoin);
}

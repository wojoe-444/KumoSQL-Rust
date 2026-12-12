//! Fact validation, normalization and stable identity.

use kumosql_facts::{col, lit, Fact, FactError, Matching, Predicate, Scope, Value};

#[test]
fn equivalent_spellings_share_an_id() {
    let a = Fact::unique("orders").columns(["b", "a"]).build().unwrap();
    let b = Fact::unique("orders").columns(["a", "b"]).build().unwrap();
    assert_eq!(a.id(), b.id());
    let p = Predicate::eq(col("x"), lit(1)).and(Predicate::gt(col("y"), lit(2)));
    let q = Predicate::lt(lit(2), col("y"))
        .and(Predicate::eq(lit(1), col("x")))
        .and(Predicate::True);
    let f = |pred: Predicate| Fact::not_null("t", "c").filter(pred).build().unwrap().id();
    assert_eq!(f(p), f(q));
    // Double negation and nested junctions vanish.
    let n = Predicate::eq(col("x"), lit(1)).negate().negate();
    assert_eq!(f(n), f(Predicate::eq(col("x"), lit(1))));
    let nested = Predicate::all([
        Predicate::all([Predicate::is_null(col("a"))]),
        Predicate::is_null(col("a")),
    ]);
    assert_eq!(f(nested), f(Predicate::is_null(col("a"))));
    // IN lists are sets.
    assert_eq!(
        f(Predicate::in_list(col("x"), [2, 1, 2])),
        f(Predicate::in_list(col("x"), [1, 2]))
    );
}

#[test]
fn inclusion_pairs_stay_aligned_when_sorted() {
    let a = Fact::inclusion("c", ["y", "x"])
        .references("p", ["b", "a"])
        .build()
        .unwrap();
    let b = Fact::inclusion("c", ["x", "y"])
        .references("p", ["a", "b"])
        .build()
        .unwrap();
    assert_eq!(a.id(), b.id());
    let crossed = Fact::inclusion("c", ["x", "y"])
        .references("p", ["b", "a"])
        .build()
        .unwrap();
    assert_ne!(
        a.id(),
        crossed.id(),
        "different pairing is a different fact"
    );
}

#[test]
fn semantic_differences_change_the_id() {
    let base = Fact::unique("t").columns(["a"]).build().unwrap();
    let variants = [
        Fact::unique("t")
            .columns(["a"])
            .matching(Matching::Sql)
            .build()
            .unwrap(),
        Fact::unique("u").columns(["a"]).build().unwrap(),
        Fact::unique("t").columns(["b"]).build().unwrap(),
        Fact::unique("t")
            .columns(["a"])
            .filter(Predicate::is_null(col("z")))
            .build()
            .unwrap(),
        Fact::not_null("t", "a").build().unwrap(),
    ];
    for v in &variants {
        assert_ne!(base.id(), v.id());
    }
    let set = Fact::inclusion("c", ["a"])
        .references("p", ["a"])
        .build()
        .unwrap();
    let bag = Fact::inclusion("c", ["a"])
        .references("p", ["a"])
        .bag()
        .build()
        .unwrap();
    let ns = Fact::inclusion("c", ["a"])
        .references("p", ["a"])
        .matching(Matching::NullSafe)
        .build()
        .unwrap();
    assert!(set.id() != bag.id() && set.id() != ns.id());
    let strict = Fact::row_predicate("t", Predicate::True).build().unwrap();
    let lax = Fact::row_predicate("t", Predicate::True)
        .unknown_permitted()
        .build()
        .unwrap();
    assert_ne!(strict.id(), lax.id());
    // Literal types are not conflated: 1 vs '1'.
    let int = Fact::row_predicate("t", Predicate::eq(col("a"), lit(1)))
        .build()
        .unwrap();
    let text = Fact::row_predicate("t", Predicate::eq(col("a"), lit("1")))
        .build()
        .unwrap();
    assert_ne!(int.id(), text.id());
    // Not NOT is x, but NOT x is not x.
    let p = Predicate::eq(col("a"), lit(1));
    let pos = Fact::row_predicate("t", p.clone()).build().unwrap();
    let neg = Fact::row_predicate("t", p.negate()).build().unwrap();
    assert_ne!(pos.id(), neg.id());
}

#[test]
fn names_with_delimiters_cannot_collide() {
    let a = Fact::unique("t").columns(["a\",\"b"]).build().unwrap();
    let b = Fact::unique("t").columns(["a", "b"]).build().unwrap();
    assert_ne!(a.id(), b.id());
}

#[test]
fn id_is_pinned() {
    // Guards the identity version: changing canonical text must be a deliberate `fact2:` bump.
    let id = Fact::not_null("orders", "id").build().unwrap().id();
    assert!(id.as_str().starts_with("fact1:") && id.as_str().len() == "fact1:".len() + 32);
    let again = Fact::not_null("orders", "id").build().unwrap().id();
    assert_eq!(id, again);
    assert_eq!(
        Fact::not_null("orders", "id")
            .build()
            .unwrap()
            .canonical_text(),
        "not_null(scope(\"orders\",true),\"id\")"
    );
}

#[test]
fn custom_parameters_ignore_key_order() {
    let a = Fact::custom("acme/x")
        .parameters(serde_json::json!({"a": 1, "b": [1, 2]}))
        .build()
        .unwrap();
    let b = Fact::custom("acme/x")
        .parameters(serde_json::json!({"b": [1, 2], "a": 1}))
        .build()
        .unwrap();
    assert_eq!(a.id(), b.id());
    let c = Fact::custom("acme/x")
        .parameters(serde_json::json!({"b": [2, 1], "a": 1}))
        .build()
        .unwrap();
    assert_ne!(a.id(), c.id());
    let d = Fact::custom("acme/y")
        .parameters(serde_json::json!({"a": 1, "b": [1, 2]}))
        .build()
        .unwrap();
    assert_ne!(a.id(), d.id());
}

#[test]
fn ill_formed_facts_are_rejected() {
    assert_eq!(
        Fact::unique("t").build().unwrap_err(),
        FactError::EmptyColumns { what: "unique key" }
    );
    assert!(matches!(
        Fact::unique("t").columns(["a", "a"]).build().unwrap_err(),
        FactError::DuplicateColumn { .. }
    ));
    assert!(matches!(
        Fact::unique("").columns(["a"]).build().unwrap_err(),
        FactError::BadName { .. }
    ));
    assert!(matches!(
        Fact::not_null("t", "").build().unwrap_err(),
        FactError::BadName { .. }
    ));
    assert!(matches!(
        Fact::inclusion("c", ["a", "b"])
            .references("p", ["a"])
            .build()
            .unwrap_err(),
        FactError::ArityMismatch {
            child: 2,
            parent: 1
        }
    ));
    assert!(
        Fact::inclusion("c", ["a"]).build().is_err(),
        "parent is required"
    );
    assert_eq!(
        Fact::functional_dependency("t", ["a", "b"], ["a"])
            .build()
            .unwrap_err(),
        FactError::TrivialDependency
    );
    assert!(Fact::functional_dependency("t", ["a"], Vec::<&str>::new())
        .build()
        .is_err());
    assert_eq!(
        Fact::row_predicate("t", Predicate::in_list(col("a"), Vec::<Value>::new()))
            .build()
            .unwrap_err(),
        FactError::EmptyInList
    );
    assert!(Fact::custom("has space").build().is_err());
    assert!(Fact::custom("").build().is_err());
    assert!(Fact::custom("a/b").scope(Scope::all("")).build().is_err());
    assert!(Fact::unique("t")
        .columns(["a"])
        .filter(Predicate::is_null(col("")))
        .build()
        .is_err());
}

#[test]
fn fd_normalization_drops_determinant_overlap() {
    let a = Fact::functional_dependency("t", ["a"], ["a", "b"])
        .build()
        .unwrap();
    let b = Fact::functional_dependency("t", ["a"], ["b"])
        .build()
        .unwrap();
    assert_eq!(a.id(), b.id());
    // The empty determinant (constant column) differs from a keyed one.
    let c = Fact::functional_dependency("t", Vec::<&str>::new(), ["b"])
        .build()
        .unwrap();
    assert_ne!(b.id(), c.id());
}

#[test]
fn display_is_stable_and_human_readable() {
    let f = Fact::inclusion("orders", ["customer_id"])
        .references("customers", ["id"])
        .parent_filter(Predicate::eq(col("status"), lit("active")))
        .build()
        .unwrap();
    assert_eq!(
        f.to_string(),
        "set inclusion orders (customer_id) in customers WHERE status = 'active' (id) [sql matching]"
    );
}

#[test]
fn relations_and_kind_names() {
    let f = Fact::inclusion("orders", ["a"])
        .references("customers", ["a"])
        .build()
        .unwrap();
    let rels: Vec<&str> = f.relations().iter().map(|r| r.as_str()).collect();
    assert_eq!(rels, ["customers", "orders"]);
    assert_eq!(f.kind_name(), "inclusion");
    assert_eq!(
        Fact::custom("acme/x").build().unwrap().kind_name(),
        "acme/x"
    );
}

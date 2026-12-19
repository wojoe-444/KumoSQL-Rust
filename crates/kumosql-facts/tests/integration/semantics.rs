//! Reference semantics: positive and adversarial cases for every fact kind.

use kumosql_facts::{col, lit, row, Fact, Instance, Matching, Predicate, Row, ViolationReason};

fn r(cells: &[(&str, kumosql_facts::Value)]) -> Row {
    row(cells.iter().cloned())
}
use kumosql_facts::Value::{Int, Null};

fn s(v: &str) -> kumosql_facts::Value {
    kumosql_facts::Value::Str(v.to_owned())
}

#[test]
fn unique_null_matching_modes_differ() {
    let rows = vec![r(&[("k", Null)]), r(&[("k", Null)]), r(&[("k", Int(1))])];
    let inst = Instance::new().with_rows("t", rows);
    let sql = Fact::unique("t")
        .columns(["k"])
        .matching(Matching::Sql)
        .build()
        .unwrap();
    let null_safe = Fact::unique("t")
        .columns(["k"])
        .matching(Matching::NullSafe)
        .build()
        .unwrap();
    assert!(
        sql.holds_in(&inst).unwrap(),
        "SQL UNIQUE tolerates repeated NULL keys"
    );
    let v = null_safe.check(&inst).unwrap();
    assert_eq!(v.len(), 1);
    assert_eq!(v[0].rows, vec![0, 1]);
    assert_eq!(v[0].reason, ViolationReason::DuplicateKey);
}

#[test]
fn unique_composite_and_scoped() {
    let rows = vec![
        r(&[("a", Int(1)), ("b", Int(1)), ("live", Int(1))]),
        r(&[("a", Int(1)), ("b", Int(1)), ("live", Int(0))]),
        r(&[("a", Int(1)), ("b", Int(2)), ("live", Int(1))]),
    ];
    let inst = Instance::new().with_rows("t", rows);
    let all = Fact::unique("t").columns(["a", "b"]).build().unwrap();
    assert!(!all.holds_in(&inst).unwrap());
    let scoped = Fact::unique("t")
        .columns(["a", "b"])
        .filter(Predicate::eq(col("live"), lit(1)))
        .build()
        .unwrap();
    assert!(
        scoped.holds_in(&inst).unwrap(),
        "duplicate is outside the scope"
    );
    let single = Fact::unique("t")
        .columns(["a"])
        .filter(Predicate::eq(col("live"), lit(1)))
        .build()
        .unwrap();
    assert!(!single.holds_in(&inst).unwrap());
}

#[test]
fn scope_filter_unknown_is_out_of_scope() {
    // live IS NULL makes the filter UNKNOWN, which drops the row like WHERE does.
    let rows = vec![
        r(&[("a", Int(1)), ("live", Null)]),
        r(&[("a", Int(1)), ("live", Int(1))]),
    ];
    let inst = Instance::new().with_rows("t", rows);
    let f = Fact::unique("t")
        .columns(["a"])
        .filter(Predicate::eq(col("live"), lit(1)))
        .build()
        .unwrap();
    assert!(f.holds_in(&inst).unwrap());
}

#[test]
fn not_null_reports_rows_without_values() {
    let inst = Instance::new().with_rows("t", vec![r(&[("c", s("secret"))]), r(&[("c", Null)])]);
    let f = Fact::not_null("t", "c").build().unwrap();
    let v = f.check(&inst).unwrap();
    assert_eq!(v[0].rows, vec![1]);
    let dump = format!("{v:?}");
    assert!(
        !dump.contains("secret"),
        "violations must not carry row values"
    );
}

#[test]
fn row_predicate_unknown_handling() {
    let inst = Instance::new().with_rows("t", vec![r(&[("n", Int(5))]), r(&[("n", Null)])]);
    let pred = Predicate::ge(col("n"), lit(0));
    let strict = Fact::row_predicate("t", pred.clone()).build().unwrap();
    let check = Fact::row_predicate("t", pred.clone())
        .unknown_permitted()
        .build()
        .unwrap();
    assert_eq!(
        strict.check(&inst).unwrap()[0].rows,
        vec![1],
        "UNKNOWN violates by default"
    );
    assert!(
        check.holds_in(&inst).unwrap(),
        "UNKNOWN passes a Dataform-style condition"
    );
    let failing = Instance::new().with_rows("t", vec![r(&[("n", Int(-1))])]);
    assert!(!check.holds_in(&failing).unwrap());
}

#[test]
fn kleene_logic_in_predicates() {
    let row = r(&[("a", Null), ("b", Int(1))]);
    let ev = |p: Predicate| p.evaluate(&row).unwrap();
    use kumosql_facts::Truth::*;
    assert_eq!(ev(Predicate::eq(col("a"), lit(1))), Unknown);
    assert_eq!(ev(Predicate::eq(col("a"), lit(1)).negate()), Unknown);
    assert_eq!(
        ev(Predicate::eq(col("a"), lit(1)).and(Predicate::eq(col("b"), lit(2)))),
        False
    );
    assert_eq!(
        ev(Predicate::eq(col("a"), lit(1)).or(Predicate::eq(col("b"), lit(1)))),
        True
    );
    assert_eq!(ev(Predicate::not_distinct(col("a"), Null)), True);
    assert_eq!(ev(Predicate::distinct(col("a"), lit(1))), True);
    assert_eq!(ev(Predicate::is_not_null(col("a"))), False);
    // IN: NULL on either side gives UNKNOWN unless a value matches.
    assert_eq!(ev(Predicate::in_list(col("b"), [1, 2])), True);
    assert_eq!(ev(Predicate::in_list(col("b"), [2, 3])), False);
    assert_eq!(ev(Predicate::in_list(col("a"), [1, 2])), Unknown);
    let with_null = Predicate::in_list(col("b"), [Null, Int(7)]);
    assert_eq!(
        ev(with_null),
        Unknown,
        "x NOT matched, list holds NULL: UNKNOWN"
    );
    assert_eq!(ev(Predicate::in_list(col("b"), [Null, Int(1)])), True);
}

#[test]
fn predicate_errors_are_not_unknown() {
    let row = r(&[("a", Int(1))]);
    assert!(
        Predicate::eq(col("a"), lit("x")).evaluate(&row).is_err(),
        "type mismatch is an error"
    );
    assert!(Predicate::eq(col("missing"), lit(1))
        .evaluate(&row)
        .is_err());
    // A decided sibling does not mask an error.
    let p = Predicate::eq(col("a"), lit(2)).and(Predicate::eq(col("a"), lit("x")));
    assert!(p.evaluate(&row).is_err());
}

#[test]
fn functional_dependency_semantics() {
    let t = |rows: Vec<Row>| Instance::new().with_rows("t", rows);
    let fd = Fact::functional_dependency("t", ["a"], ["b"])
        .build()
        .unwrap();
    // Identical duplicate rows do not violate an FD.
    let dup = t(vec![
        r(&[("a", Int(1)), ("b", Int(2))]),
        r(&[("a", Int(1)), ("b", Int(2))]),
    ]);
    assert!(fd.holds_in(&dup).unwrap());
    // Conflict.
    let bad = t(vec![
        r(&[("a", Int(1)), ("b", Int(2))]),
        r(&[("a", Int(1)), ("b", Int(3))]),
    ]);
    assert_eq!(
        fd.check(&bad).unwrap()[0].reason,
        ViolationReason::DependencyConflict
    );
    // A group mixing NULL and a value violates (the HAVING COUNT(DISTINCT) trap).
    let mixed = t(vec![
        r(&[("a", Int(1)), ("b", Null)]),
        r(&[("a", Int(1)), ("b", Int(2))]),
    ]);
    assert!(!fd.holds_in(&mixed).unwrap());
    // All-NULL dependents agree.
    let nulls = t(vec![
        r(&[("a", Int(1)), ("b", Null)]),
        r(&[("a", Int(1)), ("b", Null)]),
    ]);
    assert!(fd.holds_in(&nulls).unwrap());
    // Determinant NULLs: grouped when null-safe, exempt under SQL matching.
    let nd = t(vec![
        r(&[("a", Null), ("b", Int(1))]),
        r(&[("a", Null), ("b", Int(2))]),
    ]);
    assert!(!fd.holds_in(&nd).unwrap());
    let sql = Fact::functional_dependency("t", ["a"], ["b"])
        .determinant_matching(Matching::Sql)
        .build()
        .unwrap();
    assert!(sql.holds_in(&nd).unwrap());
    // Empty determinant: the column is constant.
    let constant = Fact::functional_dependency("t", Vec::<&str>::new(), ["b"])
        .build()
        .unwrap();
    assert!(constant.holds_in(&dup).unwrap());
    assert!(!constant.holds_in(&bad).unwrap());
}

#[test]
fn fd_does_not_imply_uniqueness() {
    let inst = Instance::new().with_rows(
        "t",
        vec![
            r(&[("a", Int(1)), ("b", Int(2))]),
            r(&[("a", Int(1)), ("b", Int(2))]),
        ],
    );
    assert!(Fact::functional_dependency("t", ["a"], ["b"])
        .build()
        .unwrap()
        .holds_in(&inst)
        .unwrap());
    assert!(!Fact::unique("t")
        .columns(["a"])
        .build()
        .unwrap()
        .holds_in(&inst)
        .unwrap());
}

fn orders_customers(orders: &[(i64, Option<i64>)], customers: &[(i64, &str)]) -> Instance {
    Instance::new()
        .with_rows(
            "orders",
            orders
                .iter()
                .map(|(id, c)| r(&[("id", Int(*id)), ("customer_id", c.map_or(Null, Int))]))
                .collect(),
        )
        .with_rows(
            "customers",
            customers
                .iter()
                .map(|(id, st)| r(&[("id", Int(*id)), ("status", s(st))]))
                .collect(),
        )
}

#[test]
fn inclusion_set_and_null_matching() {
    let inst = orders_customers(&[(1, Some(10)), (2, None)], &[(10, "active")]);
    let sql = Fact::inclusion("orders", ["customer_id"])
        .references("customers", ["id"])
        .build()
        .unwrap();
    assert!(
        sql.holds_in(&inst).unwrap(),
        "a NULL child tuple is exempt under SQL matching"
    );
    let null_safe = Fact::inclusion("orders", ["customer_id"])
        .references("customers", ["id"])
        .matching(Matching::NullSafe)
        .build()
        .unwrap();
    let v = null_safe.check(&inst).unwrap();
    assert_eq!(v[0].rows, vec![1]);
    assert_eq!(v[0].reason, ViolationReason::MissingParent);
}

#[test]
fn inclusion_parent_need_not_be_unique_and_bag_differs() {
    // Parent duplicates are fine for set inclusion; counts matter for bag containment.
    let inst = orders_customers(
        &[(1, Some(10)), (2, Some(10)), (3, Some(10))],
        &[(10, "a"), (10, "a")],
    );
    let set = Fact::inclusion("orders", ["customer_id"])
        .references("customers", ["id"])
        .build()
        .unwrap();
    let bag = Fact::inclusion("orders", ["customer_id"])
        .references("customers", ["id"])
        .bag()
        .build()
        .unwrap();
    assert!(set.holds_in(&inst).unwrap());
    let v = bag.check(&inst).unwrap();
    assert_eq!(v[0].reason, ViolationReason::ExcessMultiplicity);
    assert_eq!(v[0].rows, vec![0, 1, 2]);
}

#[test]
fn scoped_inclusion_filtering_parent_can_destroy_it() {
    let inst = orders_customers(
        &[(1, Some(10)), (2, Some(20))],
        &[(10, "active"), (20, "churned")],
    );
    let all = Fact::inclusion("orders", ["customer_id"])
        .references("customers", ["id"])
        .build()
        .unwrap();
    assert!(all.holds_in(&inst).unwrap());
    let active_only = Fact::inclusion("orders", ["customer_id"])
        .references("customers", ["id"])
        .parent_filter(Predicate::eq(col("status"), lit("active")))
        .build()
        .unwrap();
    assert_eq!(active_only.check(&inst).unwrap()[0].rows, vec![1]);
    // Filtering the child keeps it true again.
    let scoped_child = Fact::inclusion("orders", ["customer_id"])
        .references("customers", ["id"])
        .parent_filter(Predicate::eq(col("status"), lit("active")))
        .child_filter(Predicate::eq(col("id"), lit(1)))
        .build()
        .unwrap();
    assert!(scoped_child.holds_in(&inst).unwrap());
}

#[test]
fn mutual_inclusion_does_not_establish_uniqueness() {
    let inst = Instance::new()
        .with_rows("a", vec![r(&[("k", Int(1))]), r(&[("k", Int(1))])])
        .with_rows("b", vec![r(&[("k", Int(1))])]);
    let ab = Fact::inclusion("a", ["k"])
        .references("b", ["k"])
        .build()
        .unwrap();
    let ba = Fact::inclusion("b", ["k"])
        .references("a", ["k"])
        .build()
        .unwrap();
    assert!(ab.holds_in(&inst).unwrap() && ba.holds_in(&inst).unwrap());
    assert!(!Fact::unique("a")
        .columns(["k"])
        .build()
        .unwrap()
        .holds_in(&inst)
        .unwrap());
}

#[test]
fn inclusion_composite_columns_are_positional() {
    let inst = Instance::new()
        .with_rows("c", vec![r(&[("x", Int(1)), ("y", Int(2))])])
        .with_rows("p", vec![r(&[("a", Int(2)), ("b", Int(1))])]);
    let aligned = Fact::inclusion("c", ["x", "y"])
        .references("p", ["b", "a"])
        .build()
        .unwrap();
    let swapped = Fact::inclusion("c", ["x", "y"])
        .references("p", ["a", "b"])
        .build()
        .unwrap();
    assert!(aligned.holds_in(&inst).unwrap());
    assert!(!swapped.holds_in(&inst).unwrap());
}

#[test]
fn check_errors_name_structure_only() {
    let inst = Instance::new().with_rows("t", vec![r(&[("a", s("hunter2"))])]);
    let e = Fact::not_null("t", "nope")
        .build()
        .unwrap()
        .check(&inst)
        .unwrap_err();
    assert!(e.to_string().contains("nope") && !e.to_string().contains("hunter2"));
    assert!(Fact::not_null("other", "a")
        .build()
        .unwrap()
        .check(&inst)
        .is_err());
    let custom = Fact::custom("acme/x").build().unwrap();
    assert!(custom.check(&inst).is_err());
    let mismatch = Fact::row_predicate("t", Predicate::eq(col("a"), lit(1)))
        .build()
        .unwrap();
    let e = mismatch.check(&inst).unwrap_err().to_string();
    assert!(!e.contains("hunter2"));
}

// ------------------------------------------------------------------------ arithmetic terms

#[test]
fn arithmetic_terms_follow_sql_null_and_overflow_rules() {
    use kumosql_facts::{add, sub, EvalError, Truth};
    let eq = Predicate::eq(add(col("a"), col("b")), col("c"));
    let at = |a, b, c| r(&[("a", a), ("b", b), ("c", c)]);
    assert_eq!(eq.evaluate(&at(Int(1), Int(2), Int(3))), Ok(Truth::True));
    assert_eq!(eq.evaluate(&at(Int(1), Int(2), Int(4))), Ok(Truth::False));
    // a NULL operand makes the sum NULL, the comparison UNKNOWN
    assert_eq!(eq.evaluate(&at(Null, Int(2), Int(3))), Ok(Truth::Unknown));
    assert_eq!(eq.evaluate(&at(Int(1), Int(2), Null)), Ok(Truth::Unknown));
    let diff = Predicate::ge(sub(col("a"), col("b")), lit(0));
    assert_eq!(diff.evaluate(&at(Int(1), Int(2), Null)), Ok(Truth::False));
    assert_eq!(diff.evaluate(&at(Int(2), Int(2), Null)), Ok(Truth::True));
    // BigQuery fails the query on INT64 overflow: no row is silently wrong
    assert_eq!(
        eq.evaluate(&at(Int(i64::MAX), Int(1), Int(0))),
        Err(EvalError::Overflow)
    );
    assert_eq!(
        diff.evaluate(&at(Int(i64::MIN), Int(1), Null)),
        Err(EvalError::Overflow)
    );
    // a sum of non-integers is a type error, never a guess
    assert!(matches!(
        eq.evaluate(&at(s("x"), Int(1), Int(1))),
        Err(EvalError::TypeMismatch { .. })
    ));
}

#[test]
fn arithmetic_terms_name_their_columns_and_have_a_stable_identity() {
    use kumosql_facts::{add, sub};
    let p = Predicate::eq(sub(add(col("a"), col("b")), lit(1)), col("c"));
    let names: Vec<String> = p.columns().iter().map(|c| c.as_str().to_owned()).collect();
    assert_eq!(names, ["a", "b", "c"]);
    // not commutative in the term: the operands keep their order
    let ab = Fact::row_predicate("t", Predicate::eq(sub(col("a"), col("b")), lit(0)))
        .build()
        .unwrap();
    let ba = Fact::row_predicate("t", Predicate::eq(sub(col("b"), col("a")), lit(0)))
        .build()
        .unwrap();
    assert_ne!(ab.id(), ba.id());
    let again = Fact::row_predicate("t", Predicate::eq(sub(col("a"), col("b")), lit(0)))
        .build()
        .unwrap();
    assert_eq!(ab.id(), again.id());
    // JSON round trip
    let json = serde_json::to_string(&ab).unwrap();
    assert!(
        json.contains(r#""term":"arith""#) && json.contains(r#""op":"sub""#),
        "{json}"
    );
    let back: Fact = serde_json::from_str(&json).unwrap();
    assert_eq!(back, ab);
}

#[test]
fn a_condition_with_arithmetic_is_never_refuted() {
    use kumosql_facts::{add, satisfiability, Satisfiability};
    // `a + b > 0 AND a + b < 0` cannot hold, but sums are opaque to the checker: it says "not
    // refuted" and never claims more
    let both = Predicate::all([
        Predicate::gt(add(col("a"), col("b")), lit(0)),
        Predicate::lt(add(col("a"), col("b")), lit(0)),
    ]);
    assert_eq!(satisfiability(&both), Satisfiability::NotRefuted);
    let rows = vec![r(&[("a", Int(1)), ("b", Int(1))])];
    let pos = Fact::row_predicate("t", Predicate::gt(add(col("a"), col("b")), lit(0)))
        .build()
        .unwrap();
    assert!(pos.holds_in(&Instance::new().with_rows("t", rows)).unwrap());
    // a sum is not read as proving a column non-null
    assert_eq!(
        satisfiability(&Predicate::is_null(add(col("a"), col("b")))),
        Satisfiability::NotRefuted
    );
}

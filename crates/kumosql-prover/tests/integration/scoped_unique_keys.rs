//! #401: a key unique only among active customers lets a `LEFT JOIN` filtered to exactly those
//! customers go, and nothing else.
//!
//! `customers` may hold several inactive rows per `customer_id`. Only the active rows are
//! declared unique, so a join that matches any customer can multiply orders, and a join that
//! matches only active customers cannot. Everything is in memory.

use kumosql_prover::search;
use kumosql_prover::*;

const BASE: &str = "SELECT o.order_id, o.amount FROM orders o";
const ACTIVE: &str = "SELECT o.order_id, o.amount FROM orders o \
                      LEFT JOIN customers c ON o.customer_id = c.customer_id AND c.status = 'active'";
const UNFILTERED: &str = "SELECT o.order_id, o.amount FROM orders o \
                          LEFT JOIN customers c ON o.customer_id = c.customer_id";

fn active_key() -> ScopedUniqueKey {
    ScopedUniqueKey::new(["customer_id"], ["status = 'active'"]).unwrap()
}

#[test]
fn premise_preserves_the_grouping_used_by_the_check() {
    let key = ScopedUniqueKey::new(["id"], ["active OR pending", "verified"]).unwrap();
    let different = ScopedUniqueKey::new(["id"], ["active OR pending AND verified"]).unwrap();
    let condition = "(active OR pending) AND (verified)";
    assert!(key.text("t").contains(condition));
    assert!(key.violation_sql("t").contains(condition));
    assert_ne!(key.text("t"), different.text("t"));
}

fn schema_with(key: Option<ScopedUniqueKey>) -> ProverSchema {
    let mut customers = TableSchema::new(["customer_id", "status", "region"]).with_types([
        ("customer_id", "INT64"),
        ("status", "STRING"),
        ("region", "STRING"),
    ]);
    if let Some(key) = key {
        customers = customers.with_scoped_unique_key(key);
    }
    ProverSchema::new()
        .with_table(
            "orders",
            TableSchema::new(["order_id", "customer_id", "amount"]).with_types([
                ("order_id", "INT64"),
                ("customer_id", "INT64"),
                ("amount", "INT64"),
            ]),
        )
        .with_table("customers", customers)
}

fn opts(schema: ProverSchema, counterexamples: bool) -> ProveOptions {
    ProveOptions {
        counterexamples,
        ..Default::default()
    }
    .with_schema(schema)
}

fn authorized() -> AdmissionPolicy {
    AdmissionPolicy {
        authorized_facts: true,
        accept_error_scope: false,
        authorized_column_types: false,
    }
}

fn premise(key: &ScopedUniqueKey) -> String {
    key.text("customers")
}

#[test]
fn filtered_join_is_removed_on_the_scoped_key() {
    let key = active_key();
    let opts = opts(schema_with(Some(key.clone())), false);
    for left in [
        ACTIVE.to_string(),
        // conjunct order and qualifier spelling do not matter
        "SELECT o.order_id, o.amount FROM orders o \
         LEFT JOIN customers c ON c.status = 'active' AND c.customer_id = o.customer_id"
            .to_string(),
        "SELECT o.order_id, o.amount FROM orders AS o \
         LEFT JOIN customers AS cust ON o.customer_id = cust.customer_id AND cust.STATUS = 'active'"
            .to_string(),
        // an extra filter on the joined table only removes matches
        format!("{ACTIVE} AND c.region = 'EU'"),
    ] {
        for (a, b) in [(left.as_str(), BASE), (BASE, left.as_str())] {
            let proof = prove_equivalent(a, b, &opts);
            assert_eq!(proof.status, EquivalenceStatus::Proven, "{a} vs {b}: {proof:#?}");
            assert!(
                proof.assumptions.contains(&premise(&key)),
                "{:?}",
                proof.assumptions
            );
            assert!(
                !proof
                    .assumptions
                    .iter()
                    .any(|a| a.contains("(declared key)")),
                "a scoped key is never a table key: {:?}",
                proof.assumptions
            );
        }
    }
    assert_eq!(
        premise(&key),
        "(customer_id) is unique in customers among the rows where status = 'active' (declared scoped key)"
    );

    // the premise is a declared fact: refused by default, admitted only when the caller
    // authorizes declared facts
    let proof = prove_equivalent(ACTIVE, BASE, &opts);
    let strict = proof.admission(ACTIVE, BASE, &opts, &AdmissionPolicy::default());
    assert!(!strict.permitted);
    assert!(strict
        .reasons
        .iter()
        .any(|r| r.code == AdmissionCode::ExternalPremise
            && r.detail.contains("declared scoped key")));
    let allowed = proof.admission(ACTIVE, BASE, &opts, &authorized());
    assert!(allowed.permitted, "{allowed:?}");
    assert!(allowed
        .reasons
        .iter()
        .any(|r| r.code == AdmissionCode::AuthorizedPremise
            && r.detail.contains("declared scoped key")));
}

#[test]
fn unfiltered_and_mismatched_joins_keep_the_join() {
    let opts = opts(schema_with(Some(active_key())), false);
    let on = "SELECT o.order_id, o.amount FROM orders o LEFT JOIN customers c ON o.customer_id = c.customer_id";
    for left in [
        UNFILTERED.to_string(),
        format!("{on} AND c.status = 'inactive'"),
        format!("{on} AND c.status <> 'active'"),
        format!("{on} AND c.status IN ('active', 'trial')"),
        format!("{on} AND (c.status = 'active' OR c.region = 'EU')"),
        format!("{on} AND c.region = 'active'"),
        format!("{on} AND c.status IS NOT NULL"),
        format!("{on} AND LOWER(c.status) = 'active'"),
        // the filter names the order's column, not the customer's
        format!("{on} AND CAST(o.amount AS STRING) = 'active'"),
        // the key column is not pinned with `=`
        "SELECT o.order_id, o.amount FROM orders o LEFT JOIN customers c \
         ON o.customer_id IS NOT DISTINCT FROM c.customer_id AND c.status = 'active'"
            .to_string(),
        "SELECT o.order_id, o.amount FROM orders o LEFT JOIN customers c \
         ON o.customer_id < c.customer_id AND c.status = 'active'"
            .to_string(),
        // the filter in WHERE reads the joined table outside the join
        format!("{UNFILTERED} WHERE c.status = 'active'"),
    ] {
        let proof = prove_equivalent(&left, BASE, &opts);
        assert!(!proof.proven(), "{left}: {proof:#?}");
    }
}

#[test]
fn a_partial_scope_or_partial_key_is_not_enough() {
    // two scope conjuncts: the join applies only one
    let two =
        ScopedUniqueKey::new(["customer_id"], ["status = 'active'", "region = 'EU'"]).unwrap();
    let opts2 = opts(schema_with(Some(two)), false);
    assert!(!prove_equivalent(ACTIVE, BASE, &opts2).proven());
    assert!(prove_equivalent(&format!("{ACTIVE} AND c.region = 'EU'"), BASE, &opts2).proven());

    // a two-column key with one column pinned
    let wide = ScopedUniqueKey::new(["customer_id", "region"], ["status = 'active'"]).unwrap();
    assert!(!prove_equivalent(ACTIVE, BASE, &opts(schema_with(Some(wide)), false)).proven());

    // a scope conjunct the query cannot spell without a qualifier never matches
    let qualified = ScopedUniqueKey::new(["customer_id"], ["c.status = 'active'"]).unwrap();
    assert!(!prove_equivalent(ACTIVE, BASE, &opts(schema_with(Some(qualified)), false)).proven());

    // no key at all
    assert!(!prove_equivalent(ACTIVE, BASE, &opts(schema_with(None), false)).proven());
}

#[test]
fn ambiguous_columns_and_tables_are_refused() {
    // both tables have a status column: an unqualified filter could be either one
    let mut schema = schema_with(Some(active_key()));
    schema.add_table(
        "orders",
        TableSchema::new(["status"]).with_types([("status", "STRING")]),
    );
    let ambiguous = "SELECT o.order_id, o.amount FROM orders o \
                     LEFT JOIN customers c ON o.customer_id = c.customer_id AND status = 'active'";
    let proof = prove_equivalent(ambiguous, BASE, &opts(schema, false));
    assert!(!proof.proven(), "{proof:#?}");

    // two tables called customers: the abbreviated name identifies neither
    let mut schema = ProverSchema::new().with_table(
        "orders",
        TableSchema::new(["order_id", "customer_id", "amount"]).with_types([
            ("order_id", "INT64"),
            ("customer_id", "INT64"),
            ("amount", "INT64"),
        ]),
    );
    for path in ["crm.customers", "billing.customers"] {
        schema.add_table(
            path,
            TableSchema::new(["customer_id", "status"])
                .with_types([("customer_id", "INT64"), ("status", "STRING")])
                .with_scoped_unique_key(active_key()),
        );
    }
    let proof = prove_equivalent(ACTIVE, BASE, &opts(schema, false));
    assert!(!proof.proven(), "{proof:#?}");
}

#[test]
fn a_scoped_key_is_never_a_table_key() {
    let mut schema = schema_with(Some(active_key()));
    schema.add_table(
        "orders",
        TableSchema::new(["order_id"])
            .with_not_null(["customer_id"])
            .with_foreign_key(["customer_id"], "customers", ["customer_id"]),
    );
    let opts = opts(schema.clone(), false);
    assert!(schema.table("customers").unwrap().unique_keys.is_empty());
    for (left, right) in [
        (
            "SELECT DISTINCT customer_id FROM customers",
            "SELECT customer_id FROM customers",
        ),
        (
            "SELECT DISTINCT customer_id FROM customers WHERE status = 'active'",
            "SELECT customer_id FROM customers WHERE status = 'active'",
        ),
        (
            "SELECT o.order_id FROM orders o JOIN customers c ON o.customer_id = c.customer_id",
            "SELECT o.order_id FROM orders o",
        ),
        (
            "SELECT o.order_id FROM orders o JOIN customers c \
             ON o.customer_id = c.customer_id AND c.status = 'active'",
            "SELECT o.order_id FROM orders o",
        ),
    ] {
        let proof = prove_equivalent(left, right, &opts);
        assert!(!proof.proven(), "{left}: {proof:#?}");
    }
}

/// A database the key allows: duplicate inactive rows, duplicate rows with no status, and (under
/// SQL matching) duplicate active rows with a NULL id.
fn customers_rows() -> Vec<Vec<Value>> {
    let row = |id: Option<i64>, status: Option<&str>| {
        vec![
            id.map_or(Value::Null, Value::Int),
            status.map_or(Value::Null, |s| Value::Str(s.into())),
            Value::Str("EU".into()),
        ]
    };
    vec![
        row(Some(1), Some("active")),
        row(Some(1), Some("inactive")),
        row(Some(1), Some("inactive")),
        row(Some(2), None),
        row(Some(2), None),
        row(Some(3), Some("active")),
        row(None, Some("active")),
        row(None, Some("active")),
    ]
}

fn database(customers: Vec<Vec<Value>>) -> Database {
    let mut db = Database::new();
    db.insert(
        "orders",
        Table {
            columns: vec!["order_id".into(), "customer_id".into(), "amount".into()],
            rows: [
                (10, Some(1)),
                (11, Some(2)),
                (12, None),
                (13, Some(3)),
                (14, Some(4)),
            ]
            .into_iter()
            .map(|(id, c)| {
                vec![
                    Value::Int(id),
                    c.map_or(Value::Null, Value::Int),
                    Value::Int(5),
                ]
            })
            .collect(),
        },
    );
    db.insert(
        "customers",
        Table {
            columns: vec!["customer_id".into(), "status".into(), "region".into()],
            rows: customers,
        },
    );
    db
}

fn bag(sql: &str, db: &Database) -> Vec<String> {
    let mut rows: Vec<String> = evaluate_sql(sql, db)
        .unwrap()
        .rows
        .iter()
        .map(|r| format!("{r:?}"))
        .collect();
    rows.sort();
    rows
}

fn holds(key: &ScopedUniqueKey, db: &Database) -> bool {
    evaluate_sql(&key.violation_sql("customers"), db)
        .unwrap()
        .rows
        .is_empty()
}

#[test]
fn null_semantics_and_duplicate_inactive_rows() {
    let db = database(customers_rows());
    let sql_key = active_key().sql_matching();
    // NULL ids repeat among active rows: allowed under SQL matching only
    assert!(holds(&sql_key, &db));
    assert!(!holds(&active_key(), &db));

    // the filtered join keeps every order once; the unfiltered one multiplies order 10
    assert_eq!(bag(ACTIVE, &db), bag(BASE, &db));
    assert_ne!(bag(UNFILTERED, &db), bag(BASE, &db));
    assert_eq!(bag(UNFILTERED, &db).len(), bag(BASE, &db).len() + 3);

    // `=` never matches a NULL key, so the SQL-matching key proves the same removal
    let opts = opts(schema_with(Some(sql_key.clone())), false);
    let proof = prove_equivalent(ACTIVE, BASE, &opts);
    assert!(proof.proven(), "{proof:#?}");
    assert!(proof.assumptions.contains(&premise(&sql_key)));
    assert!(
        premise(&sql_key).ends_with("(declared scoped key, rows with a NULL key column exempt)")
    );

    // the premise matters: a second active row for customer 1 breaks the key and the removal
    let mut broken = customers_rows();
    broken.push(vec![
        Value::Int(1),
        Value::Str("active".into()),
        Value::Str("US".into()),
    ]);
    let db = database(broken);
    assert!(!holds(&sql_key, &db));
    assert_ne!(bag(ACTIVE, &db), bag(BASE, &db));
}

#[test]
fn counterexamples_respect_the_scoped_key() {
    let key = active_key();
    let schema = schema_with(Some(key.clone()));
    let queries = [ACTIVE, BASE].map(|sql| kumosql_sql::parse_query(sql).unwrap());
    let refs: Vec<&kumosql_sql::ast::Query> = queries.iter().collect();
    let (specs, _) = search::infer_specs(&refs, Some(&schema)).unwrap();
    assert!(specs
        .iter()
        .any(|s| s.name == "customers" && s.scoped_unique_keys == vec![key.clone()]));
    let mut duplicate_active = customers_rows();
    duplicate_active.push(vec![
        Value::Int(3),
        Value::Str("active".into()),
        Value::Str("US".into()),
    ]);
    assert!(search::satisfies(
        &database(customers_rows()[..6].to_vec()),
        &specs
    ));
    assert!(!search::satisfies(&database(duplicate_active), &specs));

    // a join that may match inactive duplicates differs, and the witness meets the key
    let opts = opts(schema, true);
    for left in [
        UNFILTERED.to_string(),
        "SELECT o.order_id, o.amount FROM orders o \
         LEFT JOIN customers c ON o.customer_id = c.customer_id AND c.status = 'inactive'"
            .to_string(),
    ] {
        let proof = prove_equivalent(&left, BASE, &opts);
        assert_eq!(
            proof.status,
            EquivalenceStatus::NotEquivalent,
            "{left}: {proof:#?}"
        );
        let witness = proof.counterexample.expect("a checked witness");
        let mut db = Database::new();
        for (name, columns) in &witness.columns {
            let rows = witness.tables.get(name).cloned().unwrap_or_default();
            db.insert(
                name,
                Table {
                    columns: columns.clone(),
                    rows: rows
                        .iter()
                        .map(|r| columns.iter().map(|c| r[c].clone()).collect())
                        .collect(),
                },
            );
        }
        assert!(holds(&key, &db), "{left}: {db:?}");
    }
    // the filtered join is proven, never refuted
    assert!(prove_equivalent(ACTIVE, BASE, &opts).proven());
}

#[test]
fn the_oracle_skips_datasets_that_break_the_scoped_key() {
    let synthetic: SyntheticSchema = [
        (
            "orders".to_string(),
            [
                ("order_id", "INT64"),
                ("customer_id", "INT64"),
                ("amount", "INT64"),
            ]
            .into_iter()
            .map(|(c, t)| (c.to_string(), t.to_string()))
            .collect(),
        ),
        (
            "customers".to_string(),
            [("customer_id", "INT64"), ("status", "STRING")]
                .into_iter()
                .map(|(c, t)| (c.to_string(), t.to_string()))
                .collect(),
        ),
    ]
    .into_iter()
    .collect();
    let facts = ProverSchema::new().with_table(
        "customers",
        TableSchema::new(["customer_id", "status"]).with_scoped_unique_key(
            ScopedUniqueKey::new(["customer_id"], ["status IS NOT NULL"]).unwrap(),
        ),
    );
    let left = "SELECT o.order_id FROM orders o \
                LEFT JOIN customers c ON o.customer_id = c.customer_id AND c.status IS NOT NULL";
    let right = "SELECT o.order_id FROM orders o";
    let seeds: Vec<u64> = (0..64).collect();
    // without the key the generator does produce duplicates that multiply orders
    let unconstrained =
        check_result_equivalence_with_runner(left, right, &synthetic, None, &seeds, &BuiltinRunner);
    assert_eq!(
        unconstrained.status,
        ResultEquivalenceStatus::Different,
        "{unconstrained:?}"
    );
    // with it, those datasets are outside the premises and refute nothing
    let constrained = check_result_equivalence_with_runner(
        left,
        right,
        &synthetic,
        Some(&facts),
        &seeds,
        &BuiltinRunner,
    );
    assert_ne!(
        constrained.status,
        ResultEquivalenceStatus::Different,
        "{constrained:?}"
    );
}

#[test]
fn schema_json_round_trip_and_normalization() {
    assert!(ScopedUniqueKey::new(["id"], Vec::<String>::new()).is_none());
    assert!(ScopedUniqueKey::new(Vec::<String>::new(), ["a = 1"]).is_none());
    assert!(ScopedUniqueKey::new(["id", "ID"], ["a = 1"]).is_none());
    let schema = schema_with(Some(active_key().sql_matching()));
    let text = serde_json::to_string(&schema).unwrap();
    let back = ProverSchema::from_json(&text).unwrap();
    assert_eq!(
        back.table("customers").unwrap().scoped_unique_keys,
        vec![active_key().sql_matching()]
    );
    let proof = prove_equivalent(ACTIVE, BASE, &opts(back, false));
    assert!(proof.proven(), "{proof:#?}");
}

#[test]
fn adversarial_scope_and_pin_spellings_keep_the_join() {
    let opts = opts(schema_with(Some(active_key())), false);
    let mut schema = schema_with(Some(active_key()));
    schema.add_table(
        "orders",
        TableSchema::new(["status"]).with_types([("status", "STRING")]),
    );
    let with_status = self::opts(schema, false);
    let join = "SELECT o.order_id, o.amount FROM orders o LEFT JOIN customers c";
    for (left, right, o) in [
        // RAND() is drawn again for every pair, so several in-scope customers can match
        (
            format!("{join} ON c.customer_id = CAST(FLOOR(RAND() * 3) AS INT64) AND c.status = 'active'"),
            BASE.to_string(),
            &opts,
        ),
        // the pin compares the joined table with itself
        (
            format!("{join} ON c.customer_id = c.customer_id AND c.status = 'active'"),
            BASE.to_string(),
            &opts,
        ),
        // the joined table is still read under another spelling of its alias
        (
            "SELECT o.order_id, C.region FROM orders o LEFT JOIN customers c \
             ON o.customer_id = c.customer_id AND c.status = 'active'"
                .to_string(),
            "SELECT o.order_id, CAST(NULL AS STRING) AS region FROM orders o".to_string(),
            &opts,
        ),
        (
            "SELECT o.order_id, o.amount FROM orders o LEFT JOIN customers C \
             ON o.customer_id = c.customer_id AND c.status = 'active' WHERE C.region = 'EU'"
                .to_string(),
            BASE.to_string(),
            &opts,
        ),
        // the scope is applied to the preserved row, not the customer
        (
            format!("{join} ON o.customer_id = c.customer_id AND o.status = 'active'"),
            BASE.to_string(),
            &with_status,
        ),
        (
            "SELECT a.customer_id FROM customers a LEFT JOIN customers c \
             ON a.customer_id = c.customer_id AND a.status = 'active'"
                .to_string(),
            "SELECT a.customer_id FROM customers a".to_string(),
            &opts,
        ),
        // the scope conjunct is only implied after three-valued rewriting
        (
            format!("{join} ON o.customer_id = c.customer_id AND (c.status = 'active') IS NOT FALSE"),
            BASE.to_string(),
            &opts,
        ),
    ] {
        let proof = prove_equivalent(&left, &right, o);
        assert!(!proof.proven(), "{left}: {proof:#?}");
    }
}

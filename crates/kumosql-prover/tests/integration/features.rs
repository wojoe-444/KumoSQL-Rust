//! Feature tests: conditional proofs, counterexamples, difference surfaces, tie detection,
//! subquery lifting, containment, synthetic data and the oracle hook, plus scoping traps.

use std::collections::HashMap;
use std::sync::Arc;

use kumosql_prover::*;

fn prove(a: &str, b: &str) -> EquivalenceResult {
    prove_equivalent(a, b, &ProveOptions::default())
}

// ------------------------------------------------------------- scoping

#[test]
fn cte_and_alias_scoping() {
    // a CTE named like a table shadows it inside the WITH's query
    assert!(prove(
        "WITH t AS (SELECT 1 AS a) SELECT a FROM (SELECT a FROM t)",
        "SELECT 1 AS a"
    )
    .proven());
    assert!(!prove(
        "SELECT a FROM t",
        "WITH t AS (SELECT a FROM u) SELECT a FROM t"
    )
    .proven());
    // a nested WITH shadows an outer CTE of the same name
    let r = prove(
        "WITH c AS (SELECT a FROM t) SELECT a FROM (WITH c AS (SELECT a FROM u) SELECT a FROM c)",
        "SELECT a FROM u",
    );
    assert!(r.proven(), "{r:#?}");
    // an inner alias shadows the outer one: the subquery is not correlated
    assert!(prove(
        "SELECT a FROM t WHERE EXISTS (SELECT 1 FROM t WHERE t.b = 1)",
        "SELECT a FROM t WHERE EXISTS (SELECT 1 FROM t AS x WHERE x.b = 1)",
    )
    .proven());
    assert!(!prove(
        "SELECT a FROM t WHERE EXISTS (SELECT 1 FROM t WHERE t.b = 1)",
        "SELECT a FROM t WHERE EXISTS (SELECT 1 FROM u WHERE t.b = 1)",
    )
    .proven());
    // merging a derived table rewrites correlated references to it
    let r = prove(
        "SELECT s.a FROM (SELECT a FROM t WHERE b > 0) AS s WHERE EXISTS (SELECT 1 FROM u WHERE u.a = s.a)",
        "SELECT a FROM t WHERE b > 0 AND EXISTS (SELECT 1 FROM u WHERE u.a = t.a)",
    );
    assert!(r.proven(), "{r:#?}");
    // a GROUP BY name that may be an alias or a column is not guessed
    assert!(!prove(
        "SELECT b AS a, COUNT(*) AS n FROM t GROUP BY a",
        "SELECT b AS a, COUNT(*) AS n FROM t GROUP BY b",
    )
    .proven());
    // self joins: swapped roles are a different query
    assert!(!prove(
        "SELECT x.a FROM t x JOIN t y ON x.b = y.c",
        "SELECT x.a FROM t x JOIN t y ON y.b = x.c",
    )
    .proven());
    // USING keeps the left column for LEFT JOIN and the right one for RIGHT JOIN
    assert!(prove(
        "SELECT k FROM a LEFT JOIN b USING (k)",
        "SELECT a.k FROM a LEFT JOIN b ON a.k = b.k"
    )
    .proven());
    assert!(prove(
        "SELECT k FROM a RIGHT JOIN b USING (k)",
        "SELECT b.k FROM a RIGHT JOIN b ON a.k = b.k"
    )
    .proven());
    assert!(!prove(
        "SELECT k FROM a RIGHT JOIN b USING (k)",
        "SELECT a.k FROM a RIGHT JOIN b ON a.k = b.k"
    )
    .proven());
}

// ------------------------------------------------------------- conditional proofs

#[test]
fn conditional_proofs_carry_check_sql() {
    let o = ProveOptions {
        counterexamples: false,
        ..ProveOptions::default()
    };
    let smt = SmtOptions {
        counterexamples: false,
        ..SmtOptions::default()
    };
    let r = prove_equivalent_smt(
        "SELECT COUNT(score) AS n FROM d.t",
        "SELECT COUNT(*) AS n FROM d.t",
        &smt,
    );
    assert_eq!(r.status, SmtStatus::ProvenConditionally, "{r:#?}");
    assert_eq!(r.conditions.len(), 1);
    let c = &r.conditions[0];
    assert_eq!(c.kind, ConditionKind::NotNull);
    assert_eq!(
        c.check_sql,
        "SELECT COUNT(*) AS violations FROM `d.t` WHERE score IS NULL"
    );
    // the public prover never counts a conditional proof as proven
    let e = prove_equivalent(
        "SELECT COUNT(score) AS n FROM d.t",
        "SELECT COUNT(*) AS n FROM d.t",
        &o,
    );
    assert_eq!(e.status, EquivalenceStatus::Unknown);
    assert_eq!(e.conditions.len(), 1);

    // join elimination needs compatible declared comparisons and a unique key
    let schema = ProverSchema::new()
        .with_table(
            "orders",
            TableSchema::new(["id", "customer_id"]).with_types([("customer_id", "INT64")]),
        )
        .with_table(
            "customers",
            TableSchema::new(["id"]).with_types([("id", "INT64")]),
        );
    let r = prove_equivalent_smt(
        "SELECT o.id FROM orders o LEFT JOIN customers c ON o.customer_id = c.id",
        "SELECT o.id FROM orders o",
        &SmtOptions {
            schema: Some(&schema),
            ..smt
        },
    );
    assert_eq!(r.status, SmtStatus::ProvenConditionally, "{r:#?}");
    assert_eq!(r.conditions.len(), 1, "{:#?}", r.conditions);
    assert_eq!(r.conditions[0].kind, ConditionKind::Unique);
    assert!(r.conditions[0].check_sql.contains("HAVING COUNT(*) > 1"));
    for c in &r.conditions {
        assert!(kumosql_sql::parse_query(&c.check_sql).is_ok());
    }

    // a NOT NULL condition makes the filter redundant
    let r = prove_equivalent_smt(
        "SELECT a FROM t WHERE b IS NOT NULL",
        "SELECT a FROM t",
        &smt,
    );
    assert_eq!(r.status, SmtStatus::ProvenConditionally, "{r:#?}");
    assert_eq!(r.conditions[0].text, "t.b is NOT NULL");
}

#[test]
fn refuted_pairs_keep_their_conditions() {
    // with the search on, the counterexample wins, and it breaks the reported condition
    let r = prove_equivalent_smt(
        "SELECT a FROM t WHERE b IS NOT NULL",
        "SELECT a FROM t",
        &SmtOptions::default(),
    );
    assert_eq!(r.status, SmtStatus::NotEquivalent);
    let cx = r.counterexample.as_ref().unwrap();
    let rows = &cx.tables["t"];
    assert!(rows.iter().any(|row| row["b"] == Value::Null), "{cx:#?}");
    assert_eq!(r.conditions.len(), 1);
}

// ------------------------------------------------------------- counterexamples

#[test]
fn counterexamples_are_small_and_explained() {
    let r = prove(
        "SELECT a FROM t UNION ALL SELECT a FROM u",
        "SELECT a FROM t UNION DISTINCT SELECT a FROM u",
    );
    let cx = r.counterexample.expect("counterexample");
    let total: usize = cx.tables.values().map(Vec::len).sum();
    assert!(total <= 3, "{cx:#?}");
    assert!(cx.description.contains("no schema"));
    assert!(cx.as_with_clause().contains("UNION ALL") || total == 2);

    let schema = ProverSchema::new().with_table(
        "t",
        TableSchema::new(["a", "c"]).with_types([("a", "INT64"), ("c", "STRING")]),
    );
    let r = prove_equivalent(
        "SELECT COUNT(*) AS n FROM t",
        "SELECT COUNT(c) AS n FROM t",
        &ProveOptions::default().with_schema(schema),
    );
    assert_eq!(r.status, EquivalenceStatus::NotEquivalent);
    let cx = r.counterexample.unwrap();
    assert!(!cx.description.contains("no schema"));
    assert_eq!(cx.tables["t"].len(), 1);
    assert_eq!(cx.tables["t"][0]["c"], Value::Null);
}

// ------------------------------------------------------------- difference surfaces

#[test]
fn difference_surfaces() {
    let o = ProveOptions::default();
    let s = find_difference_surface(
        "SELECT id FROM orders WHERE amount > 100",
        "SELECT id FROM orders WHERE amount > 50",
        &o,
    )
    .unwrap();
    assert_eq!(s.kind, DifferenceKind::FilterDifference);
    assert_eq!(s.predicate_sql, "amount > 50 AND amount <= 100");
    assert!(s.verified && s.exact);
    assert_eq!(s.tables, vec!["orders".to_string()]);
    assert!(s
        .check_sql
        .as_deref()
        .unwrap()
        .starts_with("SELECT COUNT(*) AS differing_rows FROM `orders`"));

    let s = find_difference_surface(
        "SELECT id FROM orders WHERE status = 'open' AND customer_id IS NOT NULL",
        "SELECT id FROM orders WHERE status = 'open'",
        &o,
    )
    .unwrap();
    assert_eq!(s.predicate_sql, "customer_id IS NULL");
    assert!(s.verified);

    let s = find_difference_surface(
        "SELECT o.id FROM orders o JOIN customers c ON o.customer_id = c.id",
        "SELECT o.id FROM orders o LEFT JOIN customers c ON o.customer_id = c.id",
        &o,
    )
    .unwrap();
    assert_eq!(s.kind, DifferenceKind::UnmatchedJoinRows);
    assert!(s.describe().contains("no matching row in customers"));

    let s = find_difference_surface(
        "SELECT COUNT(x) AS n FROM t",
        "SELECT COUNT(*) AS n FROM t",
        &o,
    )
    .unwrap();
    assert_eq!(s.kind, DifferenceKind::NullValues);
    assert!(s.verified);
}

// ------------------------------------------------------------- ties

#[test]
fn tie_detection() {
    let keys: HashMap<String, Vec<Vec<String>>> = [(
        "shop.orders".to_string(),
        vec![vec!["order_id".to_string()]],
    )]
    .into_iter()
    .collect();
    let r = check_tie_determinism(
        "SELECT * FROM shop.orders QUALIFY ROW_NUMBER() OVER (PARTITION BY customer_id ORDER BY created_at DESC) = 1",
        &keys,
    );
    assert_eq!(r.findings.len(), 1, "{r:#?}");
    assert!(r.findings[0].fix.contains("unique key"));
    let r = check_tie_determinism(
        "SELECT * FROM shop.orders QUALIFY ROW_NUMBER() OVER (PARTITION BY customer_id ORDER BY created_at DESC, order_id) = 1",
        &keys,
    );
    assert!(r.deterministic(), "{r:#?}");
    assert_eq!(
        r.judged_assuming,
        vec!["(order_id) is unique in shop.orders (declared key)".to_string()]
    );
    let r = check_tie_determinism(
        "SELECT customer_id, LAST_VALUE(status) OVER (PARTITION BY customer_id ORDER BY day ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) AS last_status FROM shop.orders",
        &keys,
    );
    assert_eq!(r.findings.len(), 1);
    // the prover refuses tie-dependent windows but accepts ones a key decides
    assert!(!prove(
        "SELECT ROW_NUMBER() OVER (PARTITION BY customer_id ORDER BY created_at) AS rn FROM shop.orders",
        "SELECT ROW_NUMBER() OVER (PARTITION BY customer_id ORDER BY created_at) AS rn FROM shop.orders ",
    )
    .proven());
    let schema = ProverSchema::new().with_table(
        "shop.orders",
        TableSchema::default().with_unique_key(["order_id"]),
    );
    let r = prove_equivalent(
        "SELECT ROW_NUMBER() OVER (PARTITION BY customer_id ORDER BY order_id) AS rn FROM shop.orders WHERE x = 1 AND y = 2",
        "SELECT ROW_NUMBER() OVER (PARTITION BY customer_id ORDER BY order_id) AS rn FROM shop.orders WHERE y = 2 AND x = 1",
        &ProveOptions::default().with_schema(schema),
    );
    assert!(r.proven(), "{r:#?}");
    assert!(r.assumptions.iter().any(|a| a.contains("order_id")));
}

// ------------------------------------------------------------- lifting

#[test]
fn lifting_round_trips() {
    let cases = [
        "SELECT x.a FROM (SELECT a FROM t WHERE b > 1) AS x",
        "SELECT x.a, y.c FROM (SELECT a, k FROM t) AS x JOIN (SELECT k, c FROM u WHERE c IS NOT NULL) AS y ON x.k = y.k",
        "WITH base AS (SELECT a, k FROM t) SELECT s.a FROM (SELECT a FROM base WHERE k = 1) AS s",
        "SELECT a FROM (SELECT a FROM (SELECT a FROM t) AS i1) AS i2 UNION ALL SELECT a FROM (SELECT a FROM u) AS i3",
        "SELECT q.n FROM (SELECT k, COUNT(*) AS n FROM t GROUP BY k) AS q WHERE q.n > 1",
    ];
    for sql in cases {
        let before = count_inline_subqueries(sql);
        let r = lift_subqueries(sql);
        assert!(r.success(), "{sql}\n{r:#?}");
        assert_eq!(r.lifted_subqueries, before, "{sql}");
        assert_eq!(count_inline_subqueries(&r.sql), 0, "{}", r.sql);
        let proof = prove(sql, &r.sql);
        assert!(proof.proven(), "{sql}\n{}\n{proof:#?}", r.sql);
    }
}

// ------------------------------------------------------------- containment

#[test]
fn containment_for_reuse() {
    let r = check_containment(
        "SELECT o.id, o.amount FROM orders o JOIN customers c ON o.customer_id = c.id WHERE o.amount > 100 AND c.region = 'EU'",
        "SELECT o.id, o.amount FROM orders o JOIN customers c ON o.customer_id = c.id WHERE o.amount > 50",
        None,
    );
    assert!(r.contained(), "{r:#?}");
    let r = check_containment(
        "SELECT o.id FROM orders o WHERE o.amount > 50",
        "SELECT o.id FROM orders o WHERE o.amount > 100",
        None,
    );
    assert_eq!(r.status, ContainmentStatus::NotContained, "{r:#?}");
    assert!(r.counterexample.is_some());
    let r = check_containment(
        "SELECT region, SUM(amount) AS total FROM orders GROUP BY region HAVING SUM(amount) > 1000",
        "SELECT region, SUM(amount) AS total FROM orders GROUP BY region",
        None,
    );
    assert!(r.contained(), "{r:#?}");
}

// ------------------------------------------------------------- synthetic & oracle

#[test]
fn oracle_cannot_overturn_input_guards() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let disagree = move |sql: &str, _: &SyntheticDataset| -> Result<QueryOutput, RunnerError> {
        seen.fetch_add(1, Ordering::Relaxed);
        Ok(QueryOutput {
            columns: vec!["x".into()],
            rows: vec![vec![Value::Int(i64::from(sql.contains("WHERE")))]],
        })
    };
    let opts = ProveOptions {
        counterexamples: false,
        oracle: Some(Arc::new(disagree)),
        ..Default::default()
    }
    .with_schema(
        ProverSchema::new().with_table("t", TableSchema::new(["a"]).with_types([("a", "FLOAT64")])),
    );
    for right in [
        "SELECT t.missing AS x FROM t",
        "SELECT SUM(a) AS x FROM t",
        "SELECT a AS x FROM t UNION SELECT a AS x FROM t",
        "SELECT RAND() AS x FROM t",
        "SELECT a AS x FROM t LIMIT 1",
    ] {
        let result = prove_equivalent("SELECT a AS x FROM t WHERE a > 1", right, &opts);
        assert_eq!(result.status, EquivalenceStatus::Unknown, "{result:?}");
        assert_eq!(calls.load(Ordering::Relaxed), 0, "{right}");
    }
    let unresolved = prove_equivalent("SELECT a FROM u WHERE a > 1", "SELECT b FROM u", &opts);
    assert_eq!(unresolved.status, EquivalenceStatus::Unknown);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    let control = prove_equivalent(
        "SELECT a AS x FROM t WHERE a > 1",
        "SELECT a AS x FROM t",
        &opts,
    );
    assert_eq!(
        control.proof_method.as_deref(),
        Some("oracle execution"),
        "{control:?}"
    );
}

#[test]
fn oracle_hook() {
    // the static prover cannot tell a > 1 from a >= 2 without types; ask an evaluator
    let a = "SELECT a FROM t WHERE a > 1";
    let b = "SELECT a FROM t WHERE a >= 2";
    let base = ProveOptions {
        counterexamples: false,
        ..ProveOptions::default()
    };
    assert_eq!(
        prove_equivalent(a, b, &base).status,
        EquivalenceStatus::Unknown
    );
    let agreeing = ProveOptions {
        oracle: Some(Arc::new(BuiltinRunner)),
        ..base.clone()
    };
    let r = prove_equivalent(a, b, &agreeing);
    assert_eq!(
        r.status,
        EquivalenceStatus::Unknown,
        "agreement is not proof"
    );
    assert!(
        r.diagnostics
            .iter()
            .any(|d| d.contains("evidence, not proof")),
        "{r:#?}"
    );
    // an evaluator that sees FLOAT64 values separates them
    let floats = |sql: &str, d: &SyntheticDataset| -> Result<QueryOutput, RunnerError> {
        let mut db = d.to_database();
        for t in db.tables.values_mut() {
            t.rows.push(vec![Value::Float(1.5)]);
        }
        evaluate_sql(sql, &db)
            .map(QueryOutput::from)
            .map_err(|e| RunnerError::Failed(e.to_string()))
    };
    let separating = ProveOptions {
        oracle: Some(Arc::new(floats)),
        ..base
    };
    let r = prove_equivalent(a, b, &separating);
    assert_eq!(r.status, EquivalenceStatus::NotEquivalent, "{r:#?}");
    assert_eq!(r.proof_method.as_deref(), Some("oracle execution"));
    assert!(r.counterexample.is_some());
}

#[test]
fn synthetic_datasets_cover_edges() {
    let mut schema = SyntheticSchema::new();
    schema.insert(
        "t".into(),
        [
            ("i", "INT64"),
            ("s", "STRING"),
            ("d", "DATE"),
            ("b", "BOOL"),
            ("f", "FLOAT64"),
            ("n", "NUMERIC"),
        ]
        .into_iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect(),
    );
    let mut saw_null = false;
    let mut saw_boundary = false;
    let mut saw_dup = false;
    let mut saw_edge_string = false;
    for seed in 0..10 {
        let d = generate_synthetic_dataset(&schema, seed).unwrap();
        let t = &d.tables["t"];
        saw_null |= t.rows.iter().any(|r| r.iter().any(Value::is_null));
        saw_boundary |= t
            .rows
            .iter()
            .any(|r| matches!(r[0], Value::Int(i64::MAX) | Value::Int(i64::MIN)));
        saw_edge_string |= t
            .rows
            .iter()
            .any(|r| matches!(&r[1], Value::Str(s) if s.is_empty() || s == "b " || s == "café"));
        let keys: Vec<String> = t
            .rows
            .iter()
            .map(|r| kumosql_prover::eval::row_key(r))
            .collect();
        let unique: std::collections::HashSet<&String> = keys.iter().collect();
        saw_dup |= unique.len() < keys.len();
    }
    assert!(saw_null && saw_boundary && saw_dup && saw_edge_string);
    let r = check_result_equivalence(
        "SELECT i FROM t WHERE i > 0 AND b",
        "SELECT i FROM t WHERE b AND 0 < i",
        &schema,
        &[1, 2, 3],
    );
    assert!(r.equivalent(), "{}", r.reason);
}

// ------------------------------------------------------------- predicates

#[test]
fn predicate_prover_api() {
    let facts = PredicateFacts::default();
    let p = |s: &str| kumosql_sql::parse_expr(s).unwrap();
    assert!(kumosql_prover::logic::implies(&p("x > 10 AND y = 'a'"), &p("x > 5"), &facts).holds());
    assert!(kumosql_prover::logic::never_true(&p("x > 10 AND x < 5"), &facts).holds());
    assert!(kumosql_prover::logic::disjoint(&p("x IS NULL"), &p("x = 1"), &facts).holds());
    assert!(kumosql_prover::logic::equivalent_3vl(
        &p("NOT (x = 1 AND y = 2)"),
        &p("x <> 1 OR y <> 2"),
        &facts
    )
    .holds());
    assert!(
        !kumosql_prover::logic::equivalent_3vl(&p("x = 1 OR x <> 1"), &p("TRUE"), &facts).holds()
    );
    assert!(kumosql_prover::logic::filter_equivalent(
        &p("CASE WHEN x > 0 THEN y = 1 ELSE FALSE END"),
        &p("x > 0 AND y = 1"),
        &facts
    )
    .holds());
}

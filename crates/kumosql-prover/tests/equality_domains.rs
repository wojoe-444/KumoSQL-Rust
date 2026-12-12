use kumosql_prover::logic::{equivalent_3vl, filter_equivalent, implies, never_true};
use kumosql_prover::*;
use kumosql_sql::parse_expr;

fn schema(probe: &str, key: &str) -> ProverSchema {
    let mut s = ProverSchema::new();
    s.add_table(
        "t",
        TableSchema::new(["f", "x", "y"]).with_types([("f", probe), ("x", key), ("y", key)]),
    );
    s
}

fn check_queries(base: &str, s: &ProverSchema, proven: bool) {
    let left = format!("SELECT x FROM t WHERE {base}");
    let right = format!("{left} AND x=y");
    for schema in [None, Some(s)] {
        let expected = proven && schema.is_some();
        for (a, b) in [(&left, &right), (&right, &left)] {
            let result = prove_equivalent_smt(
                a,
                b,
                &SmtOptions {
                    schema,
                    counterexamples: false,
                    conditional: false,
                    ..Default::default()
                },
            );
            assert_eq!(
                result.status,
                if expected {
                    SmtStatus::Proven
                } else {
                    SmtStatus::Unknown
                },
                "{a} vs {b}: {result:?}"
            );
            let result = prove_equivalent(
                a,
                b,
                &ProveOptions {
                    schema: schema.cloned(),
                    counterexamples: false,
                    conditional: false,
                    ..Default::default()
                },
            );
            assert_eq!(
                result.status,
                if expected {
                    EquivalenceStatus::Proven
                } else {
                    EquivalenceStatus::Unknown
                },
                "{a} vs {b}: {result:?}"
            );
        }
    }
}

#[test]
fn mixed_numeric_chain() {
    // The second row also works without a halfway tie.
    for x in [1_i64 << 53, 1_i64 << 54] {
        let y = x + 1;
        let f = x as f64;
        assert!(f == x as f64 && f == y as f64 && x != y);
    }
    check_queries("f=x AND f=y", &schema("FLOAT64", "INT64"), false);
}

#[test]
fn collated_chain() {
    // Only the ASCII pair in this row needs case folding.
    let (f, x, y) = ("a", "A", "a");
    assert!(f.eq_ignore_ascii_case(x) && f.eq_ignore_ascii_case(y) && x != y);
    check_queries(
        "COLLATE(f,'und:ci')=x AND COLLATE(f,'und:ci')=y",
        &schema("STRING", "STRING"),
        false,
    );
}

#[test]
fn exact_chain() {
    check_queries("f=x AND f=y", &schema("INT64", "INT64"), true);
    check_queries("f=x AND f=y", &schema("NUMERIC", "INT64"), true);
}

#[test]
fn solver_domains() {
    let p = |sql: &str| parse_expr(sql).unwrap();
    let mut mixed = PredicateFacts::default();
    mixed.integer.extend(["x", "y"].map(String::from));
    for (probe, facts) in [
        ("f", PredicateFacts::default()),
        ("f", mixed.clone()),
        ("COLLATE(f,'und:ci')", PredicateFacts::default()),
    ] {
        let base = format!("{probe}=x AND {probe}=y");
        let a = p(&base);
        let b = p(&format!("{base} AND x=y"));
        for (l, r) in [(&a, &b), (&b, &a)] {
            assert!(matches!(
                filter_equivalent(l, r, &facts),
                Decision::Unknown(_)
            ));
            // With a NULL probe and unequal keys, NULL vs FALSE can also
            // produce a candidate independent of the mixed comparison.
            assert!(!equivalent_3vl(l, r, &facts).holds());
        }
        assert!(!implies(&a, &b, &facts).holds());
        assert!(implies(&b, &a, &facts).holds());
        assert!(implies(&a, &p(&format!("x={probe}")), &facts).holds());
        assert!(implies(&a, &p("x IS NOT NULL"), &facts).holds());
        assert!(never_true(&p(&format!("{base} AND x<>{probe}")), &facts).holds());
        assert!(!never_true(&p(&format!("{base} AND x<>y")), &facts).holds());
    }
    mixed.exact.insert("f".into());
    assert!(implies(&p("f=x AND f=y"), &p("x=y"), &mixed).holds());
}

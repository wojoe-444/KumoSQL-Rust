use kumosql_prover::logic::{equivalent_3vl, implies, never_true, Decision, PredicateFacts};
use kumosql_sql::{ast::Expr, parse_expr};

fn p(sql: &str) -> Expr {
    parse_expr(sql).unwrap()
}

fn ints() -> PredicateFacts {
    let mut f = PredicateFacts::default();
    f.integer.extend(["x", "y", "z"].map(String::from));
    f.exact = f.integer.clone();
    f
}

fn unknown(d: Decision) {
    assert!(matches!(d, Decision::Unknown(_)), "{d:?}")
}

#[test]
fn rounded_order() {
    let x = 1_i64 << 53;
    let y = x + 1;
    let f = x as f64;
    assert!(y as f64 <= f && f <= x as f64 && y > x);
    unknown(implies(&p("y<=f AND f<=x"), &p("y<=x"), &ints()));
}

#[test]
fn collated_order() {
    // y='a', f='a', x='A'. Only comparisons involving f inherit und:ci.
    unknown(implies(
        &p("y<=COLLATE(f,'und:ci') AND COLLATE(f,'und:ci')<=x"),
        &p("y<=x"),
        &PredicateFacts::default(),
    ));
}

#[test]
fn rounded_literals() {
    unknown(never_true(
        &p("f=9007199254740992 AND f=9007199254740993"),
        &ints(),
    ));
}

#[test]
fn collated_literals() {
    unknown(never_true(
        &p("COLLATE(f,'und:ci')='a' AND COLLATE(f,'und:ci')='A'"),
        &ints(),
    ));
}

#[test]
fn float_offset() {
    let x = 1_i64 << 53;
    let (y, z) = (x, x + 1);
    assert!(x as f64 + 1.0 == y as f64 && x as f64 + 1.0 == z as f64 && y != z);
    unknown(implies(&p("x+1.0=y AND x+1.0=z"), &p("y=z"), &ints()));
}

#[test]
fn fractional_offset() {
    let x = 1_i64 << 52;
    assert_eq!(x as f64 + 0.5, x as f64);
    unknown(never_true(&p("x+0.5=y"), &ints()));
}

#[test]
fn decimal_overflow() {
    let mut facts = PredicateFacts::default();
    facts.exact.extend(["x", "y"].map(String::from));
    // x=-5e28, y=5e28. Both fit NUMERIC, their distance exceeds Decimal::MAX.
    let sql =
        "x=NUMERIC '-50000000000000000000000000000' AND y=NUMERIC '50000000000000000000000000000'";
    assert_eq!(
        never_true(&p(sql), &facts),
        Decision::Unknown("inexact or overflowing difference constraint".into())
    );
}

#[test]
fn interval_null_predicates() {
    let f = PredicateFacts::default();
    for value in ["n", "(n + 1)", "CAST(NULL AS INT64)"] {
        let test = p(&format!("(INTERVAL {value} YEAR) IS NULL"));
        assert!(!never_true(&test, &f).holds(), "{value}");
        assert!(!equivalent_3vl(&test, &p("FALSE"), &f).holds());
    }
    assert!(never_true(&p("(INTERVAL 1 YEAR) IS NULL"), &f).holds());
}

#[test]
fn interval_null_public_proofs() {
    use kumosql_prover::*;
    let mut s = ProverSchema::new();
    s.add_table("t", TableSchema::new(["n"]).with_types([("n", "INT64")]));
    // With one NULL row, the nullable interval passes IS NULL and COUNT skips it.
    for schema in [None, Some(&s)] {
        let options = ProveOptions {
            schema: schema.cloned(),
            counterexamples: false,
            conditional: false,
            ..Default::default()
        };
        let smt = SmtOptions {
            schema,
            counterexamples: false,
            conditional: false,
            ..Default::default()
        };
        for (value, expected, expected_smt) in [
            ("n", EquivalenceStatus::Unknown, SmtStatus::Unknown),
            ("1", EquivalenceStatus::Proven, SmtStatus::Proven),
        ] {
            for (query, other) in [
                (
                    format!("SELECT n FROM t WHERE (INTERVAL {value} YEAR) IS NULL"),
                    "SELECT n FROM t WHERE FALSE",
                ),
                (
                    format!("SELECT COUNT(INTERVAL {value} YEAR) FROM t"),
                    "SELECT COUNT(*) FROM t",
                ),
            ] {
                for (a, b) in [(query.as_str(), other), (other, query.as_str())] {
                    let proof = prove_equivalent(a, b, &options);
                    let solver = prove_equivalent_smt(a, b, &smt);
                    assert_eq!(proof.status, expected, "{a} vs {b}");
                    assert_eq!(solver.status, expected_smt, "{a} vs {b}");
                }
            }
        }
    }
}

#[test]
fn public_static_proofs() {
    use kumosql_prover::*;
    let mut failures = Vec::new();
    for (ty, base, extra) in [
        (
            "STRING",
            "y IN (x, COLLATE('z','und:ci')) AND x < y AND y <> COLLATE('z','und:ci')",
            "FALSE",
        ),
        (
            "STRING",
            "x BETWEEN y AND COLLATE('z','und:ci') AND x < y",
            "FALSE",
        ),
        ("FLOAT64", "y<=f AND f<=x", "y<=x"),
        (
            "STRING",
            "y<=COLLATE(f,'und:ci') AND COLLATE(f,'und:ci')<=x",
            "y<=x",
        ),
        (
            "FLOAT64",
            "f=9007199254740992 AND f=9007199254740993",
            "FALSE",
        ),
        (
            "STRING",
            "COLLATE(f,'und:ci')='a' AND COLLATE(f,'und:ci')='A'",
            "FALSE",
        ),
        ("INT64", "x+1.0=y AND x+1.0=z", "y=z"),
        ("INT64", "x+0.5=y", "FALSE"),
    ] {
        let key = if ty == "STRING" { "STRING" } else { "INT64" };
        let mut s = ProverSchema::new();
        s.add_table(
            "t",
            TableSchema::new(["f", "x", "y", "z"]).with_types([
                ("f", ty),
                ("x", key),
                ("y", key),
                ("z", key),
            ]),
        );
        let left = format!("SELECT x FROM t WHERE {base}");
        let right = format!("{left} AND {extra}");
        for schema in [None, Some(&s)] {
            for (a, b) in [(&left, &right), (&right, &left)] {
                let smt = prove_equivalent_smt(
                    a,
                    b,
                    &SmtOptions {
                        schema,
                        counterexamples: false,
                        conditional: false,
                        ..Default::default()
                    },
                );
                let proof = prove_equivalent(
                    a,
                    b,
                    &ProveOptions {
                        schema: schema.cloned(),
                        counterexamples: false,
                        conditional: false,
                        ..Default::default()
                    },
                );
                if smt.status != SmtStatus::Unknown || proof.status != EquivalenceStatus::Unknown {
                    failures.push(format!(
                        "{a} vs {b}, typed={}, {:?} {:?}",
                        schema.is_some(),
                        smt.status,
                        proof.status
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn exact_controls_and_pair_identities() {
    let f = ints();
    for (a, b) in [
        ("TRUE", "0.3>0.29"),
        ("TRUE", "'A'<'a'"),
        ("y<=x AND x<=z", "y<=z"),
        ("x+1=y AND y<=z", "x<z"),
        ("x-BIGNUMERIC '0.5'=y", "FALSE"),
        ("x+1=y AND 1+x=z", "y=z"),
        ("x+NUMERIC '0.5'=y", "FALSE"),
        ("x+0.5=y", "x IS NOT NULL AND y IS NOT NULL"),
        ("y<=f", "f>=y"),
        ("NOT (f=y)", "y<>f"),
        ("f=9007199254740993", "9007199254740993=f"),
        ("x=9007199254740993", "x<>9007199254740992"),
    ] {
        assert!(implies(&p(a), &p(b), &f).holds(), "{a} => {b}")
    }
}

#[test]
fn literal_kinds_survive_normalization() {
    for sql in [
        "1e0+x=y AND 1e0+x=z",
        "x-(-1.0)=y AND x-(-1.0)=z",
        "x+1.0=y AND x+1=z",
    ] {
        unknown(implies(&p(sql), &p("y=z"), &ints()));
    }
    for sql in [
        "x=9007199254740992.0 AND x=9007199254740993",
        "f=-9007199254740992 AND f=-9007199254740993",
        "f=NUMERIC '9007199254740992' AND f=NUMERIC '9007199254740993'",
        "x+0.5=y AND x+NUMERIC '0.5'<>y",
        "x=9007199254740992 AND x=9007199254740993.0",
        "NOT (f>0) AND NOT (f<=0)",
    ] {
        unknown(never_true(&p(sql), &ints()));
    }
}

#[test]
fn indeterminate_edge_weights() {
    let mut facts = ints();
    facts.exact.insert("n".into());
    for sql in [
        "n+NUMERIC '50000000000000000000000000000'=NUMERIC '-50000000000000000000000000000'",
        "n+NUMERIC '0.1'=NUMERIC '50000000000000000000000000000'",
        "x<BIGNUMERIC '-79228162514264337593543950335'",
    ] {
        assert!(
            matches!(never_true(&p(sql), &facts), Decision::Unknown(reason) if reason.contains("constraint")),
            "{sql}"
        );
    }
}

#[test]
fn shared_collation_in() {
    // Binary x='A', y='a'. The last item gives the entire list und:ci.
    unknown(never_true(
        &p("y IN (x, COLLATE('z','und:ci')) AND x < y AND y <> COLLATE('z','und:ci')"),
        &PredicateFacts::default(),
    ));
}

#[test]
fn shared_collation_between() {
    // Binary x='A' sorts before y='a', but matches the lower bound under und:ci.
    unknown(never_true(
        &p("x BETWEEN y AND COLLATE('z','und:ci') AND x < y"),
        &PredicateFacts::default(),
    ));
}

#[test]
fn shared_domain_negations_and_integer_controls() {
    for (shared, split) in [
        (
            "y NOT IN (x, COLLATE('z','und:ci'))",
            "y<>x AND y<>COLLATE('z','und:ci')",
        ),
        (
            "x NOT BETWEEN y AND COLLATE('z','und:ci')",
            "NOT (x>=y AND x<=COLLATE('z','und:ci'))",
        ),
    ] {
        unknown(equivalent_3vl(
            &p(shared),
            &p(split),
            &PredicateFacts::default(),
        ));
    }
    for (shared, split) in [
        ("x NOT IN (y, z, NULL)", "NOT (x=y OR x=z OR NULL)"),
        ("x NOT BETWEEN y AND z", "NOT (x>=y AND x<=z)"),
    ] {
        assert!(equivalent_3vl(&p(shared), &p(split), &ints()).holds());
    }
}

#[test]
fn nan_distinct_order() {
    let facts = PredicateFacts::default();
    // Both NaN: same for DISTINCT, unequal and unordered otherwise.
    for same in ["f IS NOT DISTINCT FROM g", "NOT (g IS DISTINCT FROM f)"] {
        let premise = p(&format!("{same} AND f IS NOT NULL"));
        for conclusion in ["f<=g", "g>=f", "f=g", "NOT (f<>g)"] {
            unknown(implies(&premise, &p(conclusion), &facts));
        }
        assert!(implies(&premise, &p("g IS NOT NULL"), &facts).holds());
    }
    unknown(implies(&p("f<>g"), &p("f IS DISTINCT FROM g"), &facts));
    assert!(equivalent_3vl(
        &p("f IS NOT DISTINCT FROM g"),
        &p("NOT (f IS DISTINCT FROM g)"),
        &facts
    )
    .holds());
    assert!(never_true(&p("(f IS DISTINCT FROM g) IS NULL"), &facts).holds());
    assert!(implies(
        &p("x IS NOT DISTINCT FROM y AND x IS NOT NULL"),
        &p("x<=y"),
        &ints()
    )
    .holds());
}

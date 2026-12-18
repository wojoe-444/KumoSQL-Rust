use kumosql_prover::logic::{filter_equivalent, PredicateFacts};
use kumosql_prover::*;
use kumosql_sql::parse_expr;

fn schema() -> ProverSchema {
    let mut s = ProverSchema::new();
    s.add_table(
        "probes",
        TableSchema::new(["x", "f", "y"]).with_types([
            ("x", "INT64"),
            ("f", "FLOAT64"),
            ("y", "INT64"),
        ]),
    );
    s.add_table("dim", TableSchema::new(["k"]).with_types([("k", "INT64")]));
    s
}

fn query(value: &str) -> String {
    format!("SELECT a.x FROM probes a LEFT JOIN dim b ON {value}=b.k")
}

#[test]
fn retained_join_bags() {
    let x = 1_i64 << 53;
    let keys = [x, x + 1];
    assert_eq!(keys.iter().filter(|&&k| k as f64 == x as f64).count(), 2);
    assert_eq!(keys.iter().filter(|&&k| k == x).count(), 1);
    let s = schema();
    for schema in [Some(&s), None] {
        let opts = SmtOptions {
            schema,
            counterexamples: false,
            conditional: false,
            ..Default::default()
        };
        let public = ProveOptions {
            schema: schema.cloned(),
            counterexamples: false,
            conditional: false,
            ..Default::default()
        };
        let plain = query("a.x");
        for value in [
            "IF(TRUE,a.x,a.f)",
            "IF(FALSE,a.f,a.x)",
            "IF(TRUE,a.x,IF(FALSE,a.f,NULL))",
            "CASE WHEN TRUE THEN a.x WHEN FALSE THEN a.f ELSE a.x END",
            "COALESCE(a.x,IF(FALSE,a.f,NULL))",
            "CASE WHEN NULL THEN a.f ELSE a.x END",
        ] {
            let widened = query(value);
            for (a, b) in [(&widened, &plain), (&plain, &widened)] {
                let verdict = prove_equivalent(a, b, &public);
                assert_eq!(
                    verdict.status,
                    EquivalenceStatus::Unknown,
                    "{value}: {verdict:?}"
                );
                let r = prove_equivalent_smt(a, b, &opts);
                assert_eq!(r.status, SmtStatus::Unknown, "{value}: {r:?}");
            }
        }
    }
}

#[test]
fn canonical_retains_widening() {
    let s = schema();
    let opts = CanonOptions {
        schema: Some(&s),
        ..Default::default()
    };
    let norm = |v| canonicalize_sql(&query(v), &opts).unwrap().text;
    assert_ne!(norm("IF(TRUE,a.x,a.f)"), norm("a.x"));
}

#[test]
fn solver_retains_widening() {
    let e = |v| parse_expr(v).unwrap();
    let mut typed = PredicateFacts::default();
    typed.integer.extend(["a.x", "b.k"].map(String::from));
    let plain = e("a.x=b.k");
    for facts in [&PredicateFacts::default(), &typed] {
        for comparison in [
            "IF(TRUE,a.x,a.f)=b.k",
            "b.k=IF(FALSE,a.f,a.x)",
            "CASE WHEN TRUE THEN a.x ELSE a.f END=b.k",
            "IFNULL(a.x,a.f)=b.k AND a.x IS NOT NULL",
        ] {
            let widened = e(comparison);
            assert!(
                !filter_equivalent(&widened, &plain, facts).holds(),
                "{comparison}"
            );
            assert!(
                !filter_equivalent(&plain, &widened, facts).holds(),
                "{comparison}"
            );
        }
    }
}

#[test]
fn conditional_controls() {
    let s = schema();
    for schema in [Some(&s), None] {
        let opts = SmtOptions {
            schema,
            counterexamples: false,
            conditional: false,
            ..Default::default()
        };
        for (left, right) in [
            ("IF(TRUE,a.x,NULL)", "a.x"),
            ("IF(FALSE,a.x,a.x)", "a.x"),
            ("IF(TRUE,a.x,a.f)", "CASE WHEN TRUE THEN a.x ELSE a.f END"),
            ("IFNULL(a.x,a.f)", "COALESCE(a.x,a.f)"),
        ] {
            let result = prove_equivalent_smt(&query(left), &query(right), &opts);
            assert!(result.proven(), "{result:?}");
        }
        let result = prove_equivalent_smt(&query("IF(TRUE,a.x,a.y)"), &query("a.x"), &opts);
        assert_eq!(result.proven(), schema.is_some(), "{result:?}");
    }
}

#[test]
fn unreachable_coalesce_tail_still_sets_type() {
    for value in [
        "COALESCE(9007199254740992,a.f)",
        "IFNULL(9007199254740992,a.f)",
    ] {
        let r = prove_equivalent_smt(
            &query(value),
            &query("9007199254740992"),
            &SmtOptions {
                counterexamples: false,
                conditional: false,
                ..Default::default()
            },
        );
        assert_eq!(r.status, SmtStatus::Unknown, "{r:?}");
    }
}

#[test]
fn simple_case_keeps_its_common_comparison_domain() {
    // With x = 2^53, the simple CASE compares in FLOAT64 (a FLOAT64 WHEN value widens every
    // comparison) and matches 2^53 + 1; the searched CASE compares that pair as INT64.
    let s = schema();
    let simple =
        "SELECT CASE x WHEN 9007199254740993 THEN 1 WHEN 1.5 THEN 2 ELSE 0 END AS c FROM probes";
    let searched =
        "SELECT CASE WHEN x = 9007199254740993 THEN 1 WHEN x = 1.5 THEN 2 ELSE 0 END AS c FROM probes";
    for schema in [Some(s.clone()), None] {
        let opts = ProveOptions {
            schema,
            counterexamples: false,
            conditional: false,
            ..Default::default()
        };
        for (a, b) in [(simple, searched), (searched, simple)] {
            let verdict = prove_equivalent(a, b, &opts);
            assert!(!verdict.proven(), "{verdict:?}");
        }
        // WHEN values of one type still convert.
        for (a, b) in [
            (
                "SELECT CASE x WHEN 1 THEN 'a' WHEN -2 THEN 'b' END AS c FROM probes",
                "SELECT CASE WHEN x = 1 THEN 'a' WHEN x = -2 THEN 'b' END AS c FROM probes",
            ),
            (
                "SELECT CASE f WHEN 1.5 THEN 'a' WHEN NULL THEN 'b' WHEN 2.5 THEN 'c' END AS c FROM probes",
                "SELECT CASE WHEN f = 1.5 THEN 'a' WHEN f = NULL THEN 'b' WHEN f = 2.5 THEN 'c' END AS c FROM probes",
            ),
        ] {
            let verdict = prove_equivalent(a, b, &opts);
            assert!(verdict.proven(), "{verdict:?}");
        }
        // A literal of another type widens the comparison again.
        let verdict = prove_equivalent(
            "SELECT CASE x WHEN 1 THEN 'a' WHEN 2.5 THEN 'b' END AS c FROM probes",
            "SELECT CASE WHEN x = 1 THEN 'a' WHEN x = 2.5 THEN 'b' END AS c FROM probes",
            &opts,
        );
        assert!(!verdict.proven(), "{verdict:?}");
    }
}

/// A simple `CASE` and an `IN` list compare in the common supertype of the operand and every
/// value: with a FLOAT64 among them, 2^53 matches 2^53 + 1. The evaluator that checks
/// counterexamples must not compare such a pair as two INT64s.
#[test]
fn the_evaluator_keeps_the_shared_comparison_domain() {
    let mut s = ProverSchema::new();
    s.add_table(
        "probes",
        TableSchema::new(["x"]).with_types([("x", "INT64")]),
    );
    let public = ProveOptions {
        schema: Some(s),
        ..Default::default()
    };
    for (left, right) in [
        (
            "SELECT CASE 9007199254740992 WHEN 9007199254740993 THEN 1 WHEN 1.5 THEN 2 ELSE 0 END AS v",
            "SELECT 1 AS v",
        ),
        (
            "SELECT CASE x WHEN 9007199254740993 THEN 1 WHEN 1.5 THEN 2 ELSE 0 END AS v FROM probes",
            "SELECT CASE CAST(x AS FLOAT64) WHEN 9007199254740993 THEN 1 WHEN 1.5 THEN 2 ELSE 0 END AS v FROM probes",
        ),
        (
            "SELECT 9007199254740992 IN (9007199254740993, 1.5) AS v",
            "SELECT TRUE AS v",
        ),
        (
            "SELECT x FROM probes WHERE x IN (9007199254740993, 1.5)",
            "SELECT x FROM probes WHERE CAST(x AS FLOAT64) IN (9007199254740993, 1.5)",
        ),
    ] {
        let verdict = prove_equivalent(left, right, &public);
        assert_ne!(
            verdict.status,
            EquivalenceStatus::NotEquivalent,
            "{left} / {right}: {verdict:?}"
        );
    }
    let db = Database::default();
    assert!(evaluate_sql(
        "SELECT CASE 9007199254740992 WHEN 9007199254740993 THEN 1 WHEN 1.5 THEN 2 END",
        &db
    )
    .is_err());
    // Control: a genuine difference is still found.
    let verdict = prove_equivalent(
        "SELECT CASE x WHEN 3 THEN 1 WHEN 1.5 THEN 2 ELSE 0 END AS v FROM probes",
        "SELECT CASE x WHEN 3 THEN 1 ELSE 2 END AS v FROM probes",
        &public,
    );
    assert_eq!(
        verdict.status,
        EquivalenceStatus::NotEquivalent,
        "{verdict:?}"
    );
}

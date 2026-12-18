//! A refutation must come from a database that meets every declared fact. The counterexample
//! search generates NOT NULL, unique keys and foreign keys by construction; the synthetic oracle
//! datasets do the same. Neither may refute with a database that breaks a row condition or a
//! functional dependency.

use std::sync::Arc;

use kumosql_prover::*;

fn nonneg() -> ProverSchema {
    let mut t = TableSchema::new(["a"])
        .with_types([("a", "INT64")])
        .with_not_null(["a"]);
    t.row_conditions = vec![RowCondition::new("nonneg", None, "a >= 0").unwrap()];
    ProverSchema::new().with_table("t", t)
}

fn dependent() -> ProverSchema {
    let u = TableSchema::new(["k", "v"])
        .with_types([("k", "INT64"), ("v", "INT64")])
        .with_not_null(["k", "v"])
        .with_functional_dependency(FunctionalDependency::new(["k"], ["v"]));
    ProverSchema::new().with_table("u", u)
}

fn searched(schema: ProverSchema, a: &str, b: &str) -> EquivalenceResult {
    let opts = ProveOptions {
        schema: Some(schema),
        counterexamples: true,
        ..ProveOptions::default()
    };
    prove_equivalent(a, b, &opts)
}

fn oracled(schema: ProverSchema, a: &str, b: &str) -> EquivalenceResult {
    let opts = ProveOptions {
        schema: Some(schema),
        counterexamples: false,
        oracle: Some(Arc::new(BuiltinRunner)),
        oracle_seeds: (1..=8).collect(),
        ..ProveOptions::default()
    };
    prove_equivalent(a, b, &opts)
}

#[test]
fn the_search_respects_row_conditions() {
    for (a, b) in [
        ("SELECT ABS(a) AS a FROM t", "SELECT a FROM t"),
        ("SELECT a FROM t WHERE ABS(a) = a", "SELECT a FROM t"),
        (
            "SELECT a FROM t WHERE a * a >= 0",
            "SELECT a FROM t WHERE a + 1 > 0",
        ),
    ] {
        let r = searched(nonneg(), a, b);
        assert_ne!(
            r.status,
            EquivalenceStatus::NotEquivalent,
            "{a}\n vs {b}\n{r:#?}"
        );
    }
    // A difference that a database meeting the condition shows is still refuted.
    let r = searched(nonneg(), "SELECT a + 1 AS a FROM t", "SELECT a FROM t");
    assert_eq!(r.status, EquivalenceStatus::NotEquivalent, "{r:#?}");
}

#[test]
fn the_oracle_respects_row_conditions_and_dependencies() {
    let r = oracled(
        nonneg(),
        "SELECT GREATEST(a, 0) AS a FROM t",
        "SELECT a FROM t",
    );
    assert_ne!(r.status, EquivalenceStatus::NotEquivalent, "{r:#?}");
    let r = oracled(
        dependent(),
        "SELECT COUNT(*) AS n FROM (SELECT DISTINCT k, v FROM u) AS d",
        "SELECT COUNT(DISTINCT k) AS n FROM u",
    );
    assert_ne!(r.status, EquivalenceStatus::NotEquivalent, "{r:#?}");
}

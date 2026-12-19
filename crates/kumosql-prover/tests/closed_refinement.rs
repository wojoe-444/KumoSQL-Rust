//! Regression tests for the closed route after the refinement proof against the BigQuery
//! closed-query specification (`experiments/sql-foundations/kernel/ClosedRefinement.lean`).
//! Each refused pair was accepted by the bounded evaluator, but BigQuery may give it an error
//! outcome, rejects it statically, or leaves it outside the specified fragment, so the
//! closed route must not report it as proven.
use kumosql_prover::{closed_kernel_decides, prove_equivalent_smt, SmtOptions, SmtStatus};

fn closed_proof(l: &str, r: &str, names: bool) -> bool {
    let opts = SmtOptions {
        compare_names: names,
        conditional: false,
        counterexamples: false,
        ..Default::default()
    };
    let result = prove_equivalent_smt(l, r, &opts);
    result.status == SmtStatus::Proven
        && result.method.as_deref() == Some("closed query evaluation")
}

#[test]
fn refused_pairs() {
    let cases = [
        // An item may be evaluated, and overflow, on a row that WHERE discards.
        (
            "SELECT x + 9223372036854775807 AS x FROM (SELECT 1 AS x) a WHERE x > 1",
            "SELECT x AS x FROM (SELECT 1 AS x) a WHERE x > 1",
        ),
        // A failing constant subexpression may be evaluated with no rows at all.
        (
            "SELECT 9223372036854775807 + 1 AS x FROM (SELECT 1 AS y) a WHERE FALSE",
            "SELECT 1 AS x FROM (SELECT 1 AS y) a WHERE FALSE",
        ),
        // INT64 overflow is an error, not a wrapped value.
        (
            "SELECT 9223372036854775807 + 1 AS x",
            "SELECT 9223372036854775807 + 1 AS x",
        ),
        // `FALSE AND <error>` may fail or give FALSE.
        (
            "SELECT FALSE AND 9223372036854775807 + 1 > 0 AS b",
            "SELECT FALSE AS b",
        ),
        // WHERE without FROM is outside the specified fragment.
        ("SELECT 1 AS x WHERE TRUE", "SELECT 1 AS x"),
        // A bare name that is also a range variable.
        ("SELECT a AS y FROM (SELECT 1 AS a) a", "SELECT 1 AS y"),
        // Two range variables with the same name.
        (
            "SELECT 1 AS y FROM (SELECT 1 AS x) a, (SELECT 2 AS z) a",
            "SELECT 1 AS y",
        ),
        // A non-ASCII identifier (BigQuery's case folding is not modelled for it).
        ("SELECT 1 AS `é`", "SELECT 1 AS `é`"),
    ];
    for (index, (l, r)) in cases.into_iter().enumerate() {
        for names in [false, true] {
            assert_eq!(closed_kernel_decides(l, r, names), None, "case {index}");
            assert!(!closed_proof(l, r, names), "case {index}");
        }
    }
}

#[test]
fn decided_pairs() {
    let cases = [
        ("SELECT 1 + 1 AS a", "SELECT 2 AS a", true, 1),
        // Untyped NULL in a derived table is finalized to INT64 on both sides.
        (
            "SELECT x AS x FROM (SELECT NULL AS x) a",
            "SELECT NULL AS x",
            true,
            1,
        ),
        // NULL AND FALSE is FALSE, so WHERE keeps no row.
        (
            "SELECT x AS x FROM (SELECT 1 AS x) a WHERE NULL AND FALSE",
            "SELECT x AS x FROM (SELECT 1 AS x) a WHERE FALSE",
            true,
            0,
        ),
        (
            "SELECT 1 AS x UNION ALL SELECT 2 AS x",
            "SELECT 2 AS y UNION ALL SELECT 1 AS y",
            false,
            2,
        ),
    ];
    for (index, (l, r, names, rows)) in cases.into_iter().enumerate() {
        assert_eq!(
            closed_kernel_decides(l, r, names),
            Some(rows),
            "case {index}"
        );
        assert!(closed_proof(l, r, names), "case {index}");
    }
}

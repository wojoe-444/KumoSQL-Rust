//! `prove` on a pair that differs only in layout: the same query as an identical pair, also when
//! the prover alone cannot decide the text (a random value, a window over ties). Nothing runs SQL.

use kumosql_api::{prove, Envelope, ProofOutput};
use kumosql_prover::EquivalenceStatus;

fn run(left: &str, right: &str) -> Envelope<ProofOutput<EquivalenceStatus>> {
    prove(left, right, false).unwrap()
}

#[test]
fn layout_only_edits_of_volatile_queries_are_proven() {
    let pairs = [
        (
            "SELECT ROW_NUMBER() OVER (ORDER BY day) AS n, id FROM orders",
            "select row_number() over (order by day) as n,\n  id\nfrom orders\n",
        ),
        (
            "SELECT RAND() AS x, id FROM orders",
            "SELECT RAND()   AS x,\n\n  id FROM orders",
        ),
        (
            "SELECT id FROM orders LIMIT 1 -- daily",
            "SELECT id\nFROM orders\nLIMIT 1  --   daily",
        ),
    ];
    for (left, right) in pairs {
        let out = run(left, right).report;
        assert_eq!(out.status, EquivalenceStatus::Proven, "{right}: {out:?}");
        assert_eq!(out.method.as_deref(), Some("identical"), "{right}");
        assert!(out.unknown_reason.is_none(), "{right}");
        assert!(
            out.assumptions.iter().any(|a| a.contains("only in layout")),
            "{right}: {:?}",
            out.assumptions
        );
        // the premise must not claim more than it can, and admits no change on its own
        assert!(
            !out.assumptions.iter().any(|a| a.contains("byte-identical")),
            "{right}"
        );
        let same = run(left, left).report;
        assert_eq!(
            serde_json::to_value(out.admission).unwrap(),
            serde_json::to_value(same.admission).unwrap(),
            "{right}"
        );
        assert_eq!(out.proof_outcome, same.proof_outcome, "{right}");
    }
}

#[test]
fn changes_that_are_not_layout_stay_unproven() {
    let pairs = [
        // a real change
        (
            "SELECT ROW_NUMBER() OVER (ORDER BY day) AS n, id FROM orders",
            "SELECT ROW_NUMBER() OVER (ORDER BY id) AS n, id FROM orders",
        ),
        // whitespace inside a string literal
        (
            "SELECT RAND() AS x, 'a b' AS label FROM orders",
            "SELECT RAND() AS x, 'a  b' AS label FROM orders",
        ),
        // whitespace inside a quoted identifier
        (
            "SELECT RAND() AS x, `a b` FROM orders",
            "SELECT RAND() AS x, `a  b` FROM orders",
        ),
        // a line break that moves code into or out of a comment
        (
            "SELECT RAND() AS x FROM orders -- recent\nWHERE id > 1",
            "SELECT RAND() AS x FROM orders -- recent WHERE id > 1",
        ),
    ];
    for (left, right) in pairs {
        let out = run(left, right).report;
        assert_ne!(out.status, EquivalenceStatus::Proven, "{right}: {out:?}");
        assert_ne!(out.method.as_deref(), Some("identical"), "{right}");
    }
}

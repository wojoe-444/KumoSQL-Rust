//! The CLI and Python bindings serialize the same command envelopes.
use kumosql_cli::{prove, query_containment, rewrite};
use serde_json::to_value;

#[test]
fn conditional_and_scoped_proofs_are_reported_without_granting_permission() {
    let nan = to_value(
        prove(
            "SELECT x FROM t WHERE NOT (x < 0)",
            "SELECT x FROM t WHERE x >= 0",
            false,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(nan["status"], "unknown");
    assert_eq!(nan["proof_outcome"], "conditional");
    assert_eq!(nan["conditions"][0]["kind"], "not_nan");
    assert_eq!(nan["admission"]["permitted"], false);
    let scoped = to_value(
        prove(
            "SELECT a / b AS r FROM t WHERE 1 = 1",
            "SELECT a / b AS r FROM t",
            false,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(scoped["status"], "proven");
    assert_eq!(scoped["proof_outcome"], "scoped");
    assert_eq!(scoped["admission"]["permitted"], false);
    assert_eq!(scoped["admission"]["reasons"][0], "out_of_scope");
}

#[test]
fn containment_and_an_unchanged_rewrite_expose_distinct_decisions() {
    let query = "SELECT x FROM t";
    let contained = to_value(query_containment(query, query, false, false).unwrap()).unwrap();
    assert_eq!(contained["status"], "contained");
    assert_eq!(contained["admission"]["permitted"], false);
    let same = to_value(rewrite(query, &["remove_trivial_predicates".into()]).unwrap()).unwrap();
    assert_eq!(same["status"], "unchanged");
    assert_eq!(same["admission"]["permitted"], true);
    assert_eq!(same["admission"]["reasons"][0], "unchanged");
}

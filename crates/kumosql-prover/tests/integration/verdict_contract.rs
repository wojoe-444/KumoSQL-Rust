//! Offline examples for docs/equivalence-contract.md. Exercise public evidence
//! separately from observations the current prover cannot certify.
use kumosql_prover::{
    canonical::ERRORS_ASSUMPTION, check_containment, check_containment_with, check_tie_determinism,
    evaluate_sql, prove_equivalent, prove_equivalent_smt, ConditionKind, ContainmentSemantics,
    ContainmentStatus, Database, EquivalenceStatus, EvalError, ProveOptions, SearchConfig,
    SmtOptions, SmtStatus, TieKind, Value,
};
use std::time::Duration;

#[test]
fn a_schema_difference_needs_no_database_and_can_be_scoped_out() {
    let left = "SELECT a AS x FROM t";
    let right = "SELECT a AS y FROM t";
    let named = prove_equivalent(left, right, &ProveOptions::default());
    assert_eq!(named.status, EquivalenceStatus::NotEquivalent);
    assert!(named.counterexample.is_none());

    let positional = prove_equivalent(
        left,
        right,
        &ProveOptions {
            compare_names: false,
            ..Default::default()
        },
    );
    assert!(positional.proven());
    assert!(positional
        .assumptions
        .iter()
        .any(|a| a == ERRORS_ASSUMPTION));
}

#[test]
fn equal_rows_do_not_settle_empty_or_all_null_schemas() {
    let db = Database::default();
    for (left, right) in [
        (
            "SELECT 1 AS x FROM (SELECT 1) WHERE FALSE",
            "SELECT TRUE AS x FROM (SELECT 1) WHERE FALSE",
        ),
        ("SELECT 1 + NULL AS x", "SELECT (1 = NULL) AS x"),
    ] {
        assert_eq!(
            evaluate_sql(left, &db).unwrap(),
            evaluate_sql(right, &db).unwrap()
        );
        assert!(!prove_equivalent(left, right, &ProveOptions::default()).proven());
    }
    assert!(prove_equivalent(
        "SELECT 1 AS x FROM (SELECT 1) WHERE FALSE",
        "SELECT 2 AS x FROM (SELECT 1) WHERE FALSE",
        &ProveOptions::default()
    )
    .proven());
    // BigQuery refuses `WHERE` without `FROM`, so that spelling has no result to compare.
    assert!(!prove_equivalent(
        "SELECT 1 AS x WHERE FALSE",
        "SELECT 2 AS x WHERE FALSE",
        &ProveOptions::default()
    )
    .proven());
}

#[test]
fn a_duplicate_breaks_bag_containment_but_preserves_membership() {
    let rows = "SELECT a FROM t";
    let keys = "SELECT DISTINCT a FROM t";
    let bag = check_containment(rows, keys, None);
    assert_eq!(bag.status, ContainmentStatus::NotContained);
    let witness = bag.counterexample.unwrap();
    assert!(witness.left_rows.len() > witness.right_rows.len());
    assert!(witness
        .left_rows
        .iter()
        .all(|r| witness.right_rows.contains(r)));
    assert!(check_containment_with(
        rows,
        keys,
        None,
        ContainmentSemantics::Set,
        &SearchConfig::default()
    )
    .contained());
}

#[test]
fn a_sufficient_condition_can_coexist_with_a_refutation() {
    let left = "SELECT a FROM t WHERE b IS NOT NULL";
    let right = "SELECT a FROM t";
    let smt = prove_equivalent_smt(
        left,
        right,
        &SmtOptions {
            counterexamples: false,
            ..Default::default()
        },
    );
    assert_eq!(smt.status, SmtStatus::ProvenConditionally);
    assert_eq!(smt.conditions[0].kind, ConditionKind::NotNull);
    let public = prove_equivalent(
        left,
        right,
        &ProveOptions {
            counterexamples: false,
            ..Default::default()
        },
    );
    assert_eq!(public.status, EquivalenceStatus::Unknown);
    assert_eq!(public.conditions, smt.conditions);
    assert!(public.assumptions.is_empty());

    let searched = prove_equivalent(left, right, &ProveOptions::default());
    assert_eq!(searched.status, EquivalenceStatus::NotEquivalent);
    assert_eq!(searched.conditions, smt.conditions);
    let witness = searched.counterexample.unwrap();
    assert!(witness.tables["t"]
        .iter()
        .any(|row| row["b"] == Value::Null));
    assert!(witness.left_rows.len() < witness.right_rows.len());
}

#[test]
fn moving_division_out_of_a_guard_can_change_success() {
    let db = Database::default();
    let guarded = evaluate_sql("SELECT IF(x = 0, 0, 1 / x) AS v FROM (SELECT 0 AS x)", &db);
    assert_eq!(guarded.unwrap().rows.len(), 1);
    let eager = evaluate_sql("SELECT 1 / x AS v FROM (SELECT 0 AS x)", &db);
    assert!(matches!(eager, Err(EvalError::Runtime(_))));
}

#[test]
fn identical_text_is_one_query_but_does_not_settle_volatile_results() {
    // The same text is the same query: proven by reflexivity, with the premise that says so.
    let sql = "SELECT RAND() AS x";
    let result = prove_equivalent(sql, sql, &ProveOptions::default());
    assert_eq!(result.status, EquivalenceStatus::Proven);
    assert!(!result.timed_out);
    assert!(result
        .assumptions
        .iter()
        .any(|a| a == kumosql_prover::IDENTICAL_SOURCE_PREMISE));
    // Two textually different queries that draw their own values stay unresolved, and the
    // identical-text proof grants no permission to treat the draw as stable.
    let respelled = prove_equivalent(sql, "SELECT RAND()  AS x", &ProveOptions::default());
    assert_eq!(respelled.status, EquivalenceStatus::Unknown);
    assert!(!respelled.diagnostics.is_empty());
    let admission = result.admission(
        sql,
        sql,
        &ProveOptions::default(),
        &kumosql_prover::AdmissionPolicy {
            authorized_facts: true,
            accept_error_scope: true,
        },
    );
    assert!(!admission.permitted, "{admission:?}");
}

#[test]
fn limit_needs_a_deciding_order_even_for_bag_observers() {
    let keys = std::collections::HashMap::from([("t".into(), vec![vec!["id".into()]])]);
    let tied = check_tie_determinism("SELECT id FROM t ORDER BY score LIMIT 1", &keys);
    assert!(tied.findings.iter().any(|f| f.kind == TieKind::Limit));
    let decided = check_tie_determinism("SELECT id FROM t ORDER BY score, id LIMIT 1", &keys);
    assert!(decided.deterministic());
    assert!(!decided.judged_assuming.is_empty());
}

#[test]
fn distinct_groups_can_both_match_one_probe() {
    // Hand-checked witnesses only. ASCII folding models just this A/a
    // example, not a general implementation of GoogleSQL collation.
    let groups = ["A", "a"];
    assert_eq!(groups.iter().filter(|&&s| s == "a").count(), 1);
    assert_eq!(
        groups
            .iter()
            .filter(|s| s.eq_ignore_ascii_case("a"))
            .count(),
        2
    );

    let probe = 1_i64 << 53;
    let keys = [probe, probe + 1];
    assert_eq!(keys.iter().filter(|&&k| k == probe).count(), 1);
    assert_eq!(
        keys.iter().filter(|&&k| k as f64 == probe as f64).count(),
        2
    );
}

#[test]
fn timeout_is_distinct_from_a_semantic_refusal() {
    let sql = "SELECT x FROM t";
    let result = prove_equivalent(
        sql,
        "SELECT x FROM t WHERE x > 0",
        &ProveOptions {
            timeout: Some(Duration::ZERO),
            ..Default::default()
        },
    );
    assert_eq!(result.status, EquivalenceStatus::Unknown);
    assert!(result.timed_out);
    assert!(result.counterexample.is_none());
}

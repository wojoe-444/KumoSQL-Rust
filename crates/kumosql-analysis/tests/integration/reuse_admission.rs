//! Model reuse, replacement checks and shared-logic consumers decide automatic use with
//! `kumosql_prover::admission` (#302): a proof that rests on more than the queries themselves is
//! reported, not returned as a rewrite.

use std::collections::BTreeMap;

use kumosql_analysis::model_reuse::*;
use kumosql_analysis::shared_logic::verify_consumer;
use kumosql_prover::admission::{AdmissionCode, AdmissionPolicy, ProofOutcome};

fn options() -> ReuseOptions {
    ReuseOptions {
        schema: BTreeMap::from([(
            "orders".to_string(),
            ["id", "amount", "region", "customer"]
                .map(String::from)
                .to_vec(),
        )]),
        ..ReuseOptions::default()
    }
}

fn scoped() -> ReuseOptions {
    ReuseOptions {
        admission: AdmissionPolicy {
            authorized_facts: false,
            accept_error_scope: true,
            authorized_column_types: false,
        },
        ..options()
    }
}

const GRAIN_MODEL: &str = "SELECT region, customer, SUM(amount) AS total, COUNT(*) AS n FROM orders GROUP BY region, customer";
const GRAIN_QUERY: &str =
    "SELECT region, customer, SUM(amount) AS total FROM orders GROUP BY region, customer";

#[test]
fn a_reuse_whose_premises_are_discharged_is_rewritten_with_its_decision() {
    let reuse = rewrite_over_model(
        "SELECT id FROM orders WHERE amount > 0 AND region = 3",
        "SELECT id, amount, region FROM orders WHERE amount > 0",
        &options(),
    );
    assert!(reuse.rewritten(), "{reuse:#?}");
    // the scope note is discharged: no operation of either query can raise an error
    assert_eq!(reuse.outcome, Some(ProofOutcome::Scoped), "{reuse:#?}");
    assert!(reuse.admission.as_ref().unwrap().permitted);
    let json = serde_json::to_value(&reuse).unwrap();
    assert_eq!(json["admission"]["permitted"], serde_json::json!(true));
}

#[test]
fn a_sum_that_can_overflow_is_proven_but_not_admitted_by_default() {
    let strict = rewrite_over_model(GRAIN_QUERY, GRAIN_MODEL, &options());
    assert_eq!(strict.status, "proven_not_admitted", "{strict:#?}");
    assert!(!strict.rewritten());
    assert!(strict.sql.is_none());
    let admission = strict.admission.as_ref().unwrap();
    assert!(!admission.permitted);
    assert!(admission
        .reasons
        .iter()
        .any(|r| r.code == AdmissionCode::OutOfScope));

    let accepted = rewrite_over_model(GRAIN_QUERY, GRAIN_MODEL, &scoped());
    assert!(accepted.rewritten(), "{accepted:#?}");
    assert_eq!(accepted.strategy.as_deref(), Some("aggregate-same-grain"));
    assert!(accepted.sql.unwrap().contains("mv0.total"));
}

#[test]
fn an_ordered_query_is_never_admitted() {
    let query = "SELECT id FROM orders WHERE amount > 0 ORDER BY id";
    let model = "SELECT id, amount FROM orders WHERE amount > 0";
    for opts in [
        options(),
        ReuseOptions {
            admission: AdmissionPolicy {
                authorized_facts: true,
                accept_error_scope: true,
                authorized_column_types: false,
            },
            ..options()
        },
    ] {
        let reuse = rewrite_over_model(query, model, &opts);
        assert!(!reuse.rewritten(), "{reuse:#?}");
        if let Some(admission) = &reuse.admission {
            assert!(!admission.permitted);
        }
    }
}

#[test]
fn a_reuse_read_back_from_json_is_never_rewritten() {
    let reuse = rewrite_over_model(
        "SELECT id FROM orders WHERE amount > 0 AND region = 3",
        "SELECT id, amount, region FROM orders WHERE amount > 0",
        &options(),
    );
    assert!(reuse.rewritten());
    let text = serde_json::to_string(&reuse).unwrap();
    let back: ModelReuse = serde_json::from_str(&text).unwrap();
    assert_eq!(back.status, "rewritten");
    // the label alone is not a decision
    assert!(back.admission.is_none());
    assert!(!back.rewritten());
}

#[test]
fn a_replacement_resting_on_a_scope_is_proven_with_assumptions() {
    let strict = check_replacement(
        GRAIN_QUERY,
        GRAIN_MODEL,
        "SELECT mv0.region, mv0.customer, mv0.total FROM mv0",
        &options(),
    );
    assert_eq!(strict.status, "proven_with_assumptions", "{strict:#?}");
    assert!(!strict.admission.as_ref().unwrap().permitted);
    let accepted = check_replacement(
        GRAIN_QUERY,
        GRAIN_MODEL,
        "SELECT mv0.region, mv0.customer, mv0.total FROM mv0",
        &scoped(),
    );
    assert_eq!(accepted.status, "proven", "{accepted:#?}");
}

#[test]
fn a_declared_key_is_admitted_only_when_authorized() {
    let declared = |admission| ReuseOptions {
        not_null: BTreeMap::from([("orders".to_string(), vec!["id".to_string()])]),
        unique_keys: BTreeMap::from([("orders".to_string(), vec![vec!["id".to_string()]])]),
        admission,
        ..options()
    };
    let query = "SELECT DISTINCT id FROM orders";
    let model = "SELECT id, amount FROM orders";
    let replacement = "SELECT mv0.id FROM mv0";
    let strict = check_replacement(
        query,
        model,
        replacement,
        &declared(AdmissionPolicy::default()),
    );
    assert_eq!(strict.status, "proven_with_assumptions", "{strict:#?}");
    assert!(strict
        .admission
        .as_ref()
        .unwrap()
        .reasons
        .iter()
        .any(|r| r.code == AdmissionCode::ExternalPremise));
    // Authorizing the declared facts admits the key, but not the premise that the untyped key
    // compares by exact value (DISTINCT merges 'A' and 'a' under a case-insensitive collation;
    // F-01). Reuse options declare no column types, so that premise stays disclosed and external.
    let authorized = check_replacement(
        query,
        model,
        replacement,
        &declared(AdmissionPolicy {
            authorized_facts: true,
            accept_error_scope: false,
            authorized_column_types: false,
        }),
    );
    let premise = format!("orders.id {}", kumosql_prover::EXACT_VALUE_PREMISE);
    assert_eq!(
        authorized.status, "proven_with_assumptions",
        "{authorized:#?}"
    );
    assert!(authorized.assumptions.contains(&premise), "{authorized:#?}");
    let reasons = &authorized.admission.as_ref().unwrap().reasons;
    assert_eq!(reasons.len(), 1, "{reasons:#?}");
    assert_eq!(reasons[0].code, AdmissionCode::ExternalPremise);
    assert_eq!(reasons[0].detail, premise);
}

#[test]
fn a_shared_logic_consumer_is_ready_only_when_admitted() {
    let plain = verify_consumer(
        Some("SELECT id FROM t WHERE x = 1"),
        Some("SELECT id FROM t WHERE 1 = x"),
        "c",
    );
    assert_eq!(plain.label, "proven", "{plain:?}");
    let scoped = verify_consumer(
        Some("SELECT id, a + 1 AS b FROM t"),
        Some("SELECT id, 1 + a AS b FROM t"),
        "c",
    );
    assert_eq!(scoped.label, "proven_with_assumptions", "{scoped:?}");
    assert!(scoped.reason.contains("not admitted"), "{}", scoped.reason);
}

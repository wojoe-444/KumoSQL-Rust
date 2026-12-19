//! Finite public API controls for the dynamic identity proof.
use kumosql_prover::{
    assess, decide, prove_equivalent, AdmissionPolicy, Discharge, PremiseKind, ProofOutcome,
    ProveOptions, ProverSchema, TableSchema,
};

const TEMPLATE: &str = "SELECT a FROM t ${when(incremental(), \"WHERE x > 1\")}";
const PREMISE: &str =
    "a masked Dataform expression compiles to the same deterministic SQL on both sides";

#[test]
fn dynamic_success_discloses_the_compile_premise_and_cannot_authorize_a_rewrite() {
    let schema = ProverSchema::new().with_table("t", TableSchema::new(["a", "x"]));
    for schema in [None, Some(schema)] {
        let options = ProveOptions {
            schema,
            ..Default::default()
        };
        let result = prove_equivalent(TEMPLATE, TEMPLATE, &options);
        assert!(result.proven());
        assert_eq!(result.proof_method.as_deref(), Some("identical"));
        assert_eq!(result.assumptions.last().map(String::as_str), Some(PREMISE));
        let report = assess(TEMPLATE, TEMPLATE, &result, &options);
        assert_eq!(report.outcome, ProofOutcome::Conditional);
        assert!(report.premises.iter().any(|p| p.text == PREMISE
            && p.kind == PremiseKind::Unrecognized
            && p.discharge == Discharge::External));
        for authorized_facts in [false, true] {
            for accept_error_scope in [false, true] {
                let policy = AdmissionPolicy {
                    authorized_facts,
                    accept_error_scope,
                };
                assert!(!decide(&report, &policy).permitted);
            }
        }
    }
}

#[test]
fn mismatched_sources_and_volatile_identity_do_not_prove() {
    let options = ProveOptions::default();
    let other = TEMPLATE.replace("x > 1", "x > 2");
    assert!(!prove_equivalent(TEMPLATE, &other, &options).proven());
    let volatile = TEMPLATE.replace("SELECT a", "SELECT RAND()");
    // identical text is one query, proven by reflexivity; a respelling of it is not
    assert!(prove_equivalent(&volatile, &volatile, &options).proven());
    let respelled = volatile.replace("SELECT RAND()", "SELECT  RAND()");
    assert!(!prove_equivalent(&volatile, &respelled, &options).proven());
}

/// Finite observations for DisclosureExamples.lean. Emit the complete ordered
/// list on success and distinguish any refusal from the empty list.
#[test]
#[ignore = "development-only Lean replay"]
fn disclosure_observations() {
    for (i, (projection, same_tie_breaking)) in [
        ("a", false),
        ("CURRENT_TIMESTAMP()", false),
        ("my_ds.f(a)", false),
        ("CURRENT_TIMESTAMP(), my_ds.f(a), CURRENT_DATE()", false),
        ("ANY_VALUE(a)", false),
        ("ANY_VALUE(a)", true),
        ("ARRAY_AGG(a ORDER BY a)", false),
        ("ARRAY_AGG(a ORDER BY x)", true),
        ("RAND()", true),
        ("APPROX_COUNT_DISTINCT(a)", true),
        ("KEYS.NEW_KEYSET('AEAD_AES_GCM_256')", true),
        ("ANY_VALUE(a), ANY_VALUE(x), ANY_VALUE(a)", true),
    ]
    .into_iter()
    .enumerate()
    {
        let sql = TEMPLATE.replacen("SELECT a", &format!("SELECT {projection}"), 1);
        let opts = ProveOptions {
            same_tie_breaking,
            ..Default::default()
        };
        let result = prove_equivalent(&sql, &sql, &opts);
        let labels = result.proven().then_some(&result.assumptions);
        println!("DISCLOSURE {i} {same_tie_breaking} {projection:?} {labels:?}");
    }
}

#[test]
fn expired_dynamic_identity_cannot_prove_or_authorize() {
    use kumosql_prover::deadline;
    use std::time::Duration;

    for inherited in [true, false] {
        let _outer = deadline::scope(inherited.then_some(Duration::ZERO));
        let options = ProveOptions {
            timeout: (!inherited).then_some(Duration::ZERO),
            ..Default::default()
        };
        let result = prove_equivalent(TEMPLATE, TEMPLATE, &options);
        assert!(
            !result.proven(),
            "expired identity succeeded, inherited={inherited}"
        );
        assert!(result.timed_out);
        assert!(result.proof_method.is_none());
        assert!(result.conditions.is_empty() && result.assumptions.is_empty());
        let report = assess(TEMPLATE, TEMPLATE, &result, &options);
        assert!(!decide(&report, &AdmissionPolicy::default()).permitted);
    }
    assert!(!deadline::hit());
    assert!(prove_equivalent(TEMPLATE, TEMPLATE, &ProveOptions::default()).proven());
}

/// Identical statements the prover does not read as queries (VP-06) take the same
/// compilation premise as a dynamic query when they hold a masked SQLX expression.
#[test]
fn masked_identical_statements_disclose_the_compile_premise() {
    use kumosql_prover::prove_statements;

    let masked = [
        "DELETE FROM t WHERE x > ${dataform.projectConfig.vars.min}",
        "UPDATE t SET a = 1 ${when(incremental(), \"WHERE x > 1\")}",
        "INSERT INTO t (a) VALUES (${dataform.projectConfig.vars.min})",
        "SET @@query_label = ${constants.label}",
        "DELETE FROM t WHERE x > 1; DELETE FROM t WHERE x > ${constants.min}",
    ];
    for sql in masked {
        let options = ProveOptions::default();
        let result = prove_statements(sql, sql, &options);
        assert!(result.proven(), "{sql}: {result:?}");
        assert!(
            result.assumptions.iter().any(|a| a == PREMISE),
            "{sql}: {:?}",
            result.assumptions
        );
        assert!(result
            .diagnostics
            .iter()
            .any(|d| d == "masked SQLX expression"));
        let report = assess(sql, sql, &result, &options);
        assert_eq!(report.outcome, ProofOutcome::Conditional, "{sql}");
        for authorized_facts in [false, true] {
            for accept_error_scope in [false, true] {
                let policy = AdmissionPolicy {
                    authorized_facts,
                    accept_error_scope,
                };
                assert!(!decide(&report, &policy).permitted, "{sql}");
            }
        }
    }
    // A static reference resolves through the reference map, so it needs no compile premise.
    for sql in [
        "DELETE FROM t WHERE x > 1",
        "DELETE FROM t WHERE x IN (SELECT x FROM ${ref(\"u\")})",
    ] {
        let result = prove_statements(sql, sql, &ProveOptions::default());
        assert!(result.proven(), "{sql}: {result:?}");
        assert!(!result.assumptions.iter().any(|a| a == PREMISE), "{sql}");
    }
}

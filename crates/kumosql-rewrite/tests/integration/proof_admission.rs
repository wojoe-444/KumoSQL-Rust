//! #302: what a proof establishes is kept apart from permission to apply a rewrite. Every
//! outcome is classified once in `kumosql_prover::admission`, and every automatic edit in this
//! crate goes through that one decision. Offline only.

use std::sync::Arc;
use std::time::Duration;

use kumosql_prover::admission::{
    assess, decide, AdmissionCode, AdmissionPolicy, Discharge, PremiseKind, ProofOutcome,
    UnresolvedCause,
};
use kumosql_prover::{
    prove_equivalent, EquivalenceResult, EquivalenceStatus, ProveOptions, ProverSchema, TableSchema,
};
use kumosql_rewrite::{
    apply_rule, apply_rule_in, apply_rules_in, combine_steps, optimize, result_from_output,
    verify_rewrite, verify_rewrite_admitting, verify_rewrite_with, Catalog, OptimizeOptions,
    RewriteRule, RuleOutput, RuleRegistry, StatementRewrite, VerificationStatus,
};
use kumosql_sql::ast::*;

fn authorized() -> AdmissionPolicy {
    AdmissionPolicy {
        authorized_facts: true,
        ..AdmissionPolicy::default()
    }
}

fn error_scope() -> AdmissionPolicy {
    AdmissionPolicy {
        accept_error_scope: true,
        ..AdmissionPolicy::default()
    }
}

fn outcome(left: &str, right: &str, opts: &ProveOptions) -> (EquivalenceResult, ProofOutcome) {
    let result = prove_equivalent(left, right, opts);
    let assessment = assess(left, right, &result, opts);
    (result, assessment.outcome)
}

fn codes(
    left: &str,
    right: &str,
    opts: &ProveOptions,
    policy: &AdmissionPolicy,
) -> Vec<AdmissionCode> {
    let result = prove_equivalent(left, right, opts);
    let admission = result.admission(left, right, opts, policy);
    admission.reasons.iter().map(|r| r.code).collect()
}

/// `orders.id` is a declared unique key of declared type `INT64`.
fn keyed() -> ProveOptions {
    ProveOptions::default()
        .with_schema(ProverSchema::new().with_table(
            "orders",
            TableSchema::default().with_types([("id", "INT64")]),
        ))
        .with_unique_key("orders", ["id"])
}

/// The same key with no declared type: dropping `DISTINCT` over it also rests on the premise that
/// it compares by exact value (F-01), which authorizing the declared facts does not cover.
fn untyped_keyed() -> ProveOptions {
    ProveOptions::default().with_unique_key("orders", ["id"])
}

fn exact_value_premise() -> String {
    format!("orders.id {}", kumosql_prover::EXACT_VALUE_PREMISE)
}

// ------------------------------------------------------------------ outcomes

#[test]
fn an_error_free_canonical_proof_is_unconditional_and_permitted() {
    let (left, right) = (
        "SELECT id FROM t WHERE 1 = 1 AND id > 2",
        "SELECT id FROM t WHERE id > 2",
    );
    let opts = ProveOptions::default();
    let (result, outcome) = outcome(left, right, &opts);
    assert!(result.proven());
    assert_eq!(outcome, ProofOutcome::Unconditional);
    let assessment = assess(left, right, &result, &opts);
    let scope = assessment
        .premises
        .iter()
        .find(|p| p.kind == PremiseKind::SuccessfulResultsScope)
        .expect("the error note is classified");
    assert!(matches!(scope.discharge, Discharge::Proved(_)));
    let admission = decide(&assessment, &AdmissionPolicy::default());
    assert!(admission.permitted, "{admission:?}");
    assert_eq!(admission.reasons[0].code, AdmissionCode::Proven);
}

#[test]
fn script_failure_keeps_the_prefix_scope_and_the_unmet_condition() {
    let left = "SELECT a / b FROM t WHERE TRUE; SELECT a FROM t WHERE b IS NOT NULL";
    let right = "SELECT a / b FROM t; SELECT a FROM t";
    let options = ProveOptions {
        counterexamples: false,
        ..Default::default()
    };
    let result = kumosql_prover::prove_statements(left, right, &options);
    let assessment = assess(left, right, &result, &options);
    assert_eq!(assessment.outcome, ProofOutcome::Conditional, "{result:?}");
    assert_eq!(assessment.missing.len(), 1);
    assert!(assessment
        .premises
        .iter()
        .any(|p| p.kind == PremiseKind::SuccessfulResultsScope));
    assert!(!decide(&assessment, &error_scope()).permitted);
}

#[test]
fn queries_that_differ_only_in_parentheses_need_no_premise() {
    // `a / b` can fail and `x` may be a FLOAT64, yet removing grouping parentheses changes
    // neither: the parsed queries are the same computation
    let (left, right) = (
        "SELECT (a / b) AS r FROM t WHERE (x > 0)",
        "SELECT a / b AS r FROM t WHERE x > 0",
    );
    let opts = ProveOptions::default();
    let (result, same) = outcome(left, right, &opts);
    assert!(result.proven());
    assert_eq!(same, ProofOutcome::Unconditional);
    assert!(
        result
            .admission(left, right, &opts, &AdmissionPolicy::default())
            .permitted
    );
    // the same edit next to a real change is judged on the change
    let changed = "SELECT a / b AS r FROM t WHERE x > 0 AND 1 = 1";
    let (_, joint) = outcome(left, changed, &opts);
    assert_eq!(joint, ProofOutcome::Scoped);
}

#[test]
fn a_proof_over_a_failing_operation_is_scoped_to_successful_runs() {
    let (left, right) = (
        "SELECT a / b AS r FROM t WHERE 1 = 1",
        "SELECT a / b AS r FROM t",
    );
    let opts = ProveOptions::default();
    let (result, outcome) = outcome(left, right, &opts);
    assert!(result.proven(), "{result:#?}");
    assert_eq!(outcome, ProofOutcome::Scoped);
    assert_eq!(
        codes(left, right, &opts, &AdmissionPolicy::default()),
        [AdmissionCode::OutOfScope]
    );
    // the caller may explicitly accept the successful-results scope
    assert!(
        result
            .admission(left, right, &opts, &error_scope())
            .permitted
    );
    // and a declared-facts authorization does not stand in for it
    assert!(
        !result
            .admission(left, right, &opts, &authorized())
            .permitted
    );
}

#[test]
fn a_positional_proof_is_scoped_and_never_admitted() {
    let (left, right) = ("SELECT a AS x FROM t", "SELECT a AS y FROM t");
    let opts = ProveOptions {
        compare_names: false,
        ..Default::default()
    };
    let (result, outcome) = outcome(left, right, &opts);
    assert!(result.proven());
    assert_eq!(outcome, ProofOutcome::Scoped);
    let policy = AdmissionPolicy {
        authorized_facts: true,
        accept_error_scope: true,
        authorized_column_types: false,
    };
    let admission = result.admission(left, right, &opts, &policy);
    assert!(!admission.permitted);
    assert!(admission
        .reasons
        .iter()
        .any(|r| r.code == AdmissionCode::OutOfScope));
}

#[test]
fn a_declared_key_makes_the_proof_conditional_until_authorized() {
    let (left, right) = ("SELECT DISTINCT id FROM orders", "SELECT id FROM orders");
    let opts = keyed();
    let (result, outcome) = outcome(left, right, &opts);
    assert!(result.proven());
    assert_eq!(outcome, ProofOutcome::Conditional);
    let assessment = assess(left, right, &result, &opts);
    let key = assessment
        .premises
        .iter()
        .find(|p| p.text == "(id) is unique in orders (declared key)")
        .expect("the key is a listed premise");
    assert_eq!(key.kind, PremiseKind::DeclaredFact);
    assert_eq!(key.discharge, Discharge::External);
    assert!(codes(left, right, &opts, &AdmissionPolicy::default())
        .contains(&AdmissionCode::ExternalPremise));
    let admission = result.admission(left, right, &opts, &authorized());
    assert!(admission.permitted, "{admission:?}");
    assert!(admission
        .reasons
        .iter()
        .any(|r| r.code == AdmissionCode::AuthorizedPremise));

    // an untyped key proves too, but its comparison premise stays external when authorized
    let opts = untyped_keyed();
    let result = prove_equivalent(left, right, &opts);
    assert!(result.proven());
    assert_eq!(
        assess(left, right, &result, &opts).outcome,
        ProofOutcome::Conditional
    );
    let premise = assess(left, right, &result, &opts)
        .premises
        .into_iter()
        .find(|p| p.text == exact_value_premise())
        .expect("the comparison premise is listed");
    assert_eq!(premise.kind, PremiseKind::Unrecognized);
    assert_eq!(premise.discharge, Discharge::External);
    let admission = result.admission(left, right, &opts, &authorized());
    assert!(!admission.permitted, "{admission:?}");
    assert!(admission
        .reasons
        .iter()
        .any(|r| r.code == AdmissionCode::ExternalPremise && r.detail == exact_value_premise()));
}

#[test]
fn an_unmet_obligation_is_refused_even_when_facts_are_authorized() {
    let (left, right) = (
        "SELECT x FROM t WHERE NOT (x < 0)",
        "SELECT x FROM t WHERE x >= 0",
    );
    let opts = ProveOptions::default();
    let (result, outcome) = outcome(left, right, &opts);
    assert_eq!(result.status, EquivalenceStatus::Unknown);
    assert_eq!(outcome, ProofOutcome::Conditional);
    let assessment = assess(left, right, &result, &opts);
    assert_eq!(assessment.missing.len(), 1);
    assert!(!result.conditional_assumptions.is_empty());
    let admission = result.admission(left, right, &opts, &authorized());
    assert!(!admission.permitted);
    assert_eq!(admission.reasons[0].code, AdmissionCode::UnmetCondition);
    let json = serde_json::to_value(&assessment).unwrap();
    assert_eq!(json["outcome"], "conditional");
    assert_eq!(json["missing"][0]["kind"], "not_nan");
}

#[test]
fn a_checked_witness_takes_precedence_over_a_narrower_theorem() {
    let (left, right) = ("SELECT a FROM t WHERE b IS NOT NULL", "SELECT a FROM t");
    let opts = ProveOptions::default();
    let (result, outcome) = outcome(left, right, &opts);
    assert_eq!(result.status, EquivalenceStatus::NotEquivalent);
    assert!(result.counterexample.is_some());
    assert_eq!(outcome, ProofOutcome::WitnessedDifference);
    let assessment = assess(left, right, &result, &opts);
    assert!(assessment.missing.is_empty());
    let admission = decide(&assessment, &authorized());
    assert!(!admission.permitted);
    assert_eq!(admission.reasons[0].code, AdmissionCode::Witness);
}

#[test]
fn unresolved_causes_are_distinguished() {
    let opts = ProveOptions::default();
    let (bad, unsupported) = outcome("SELECT FROM WHERE", "SELECT 1", &opts);
    assert!(bad.unsupported);
    assert_eq!(unsupported, ProofOutcome::Unresolved);
    assert_eq!(
        assess("SELECT FROM WHERE", "SELECT 1", &bad, &opts).unresolved,
        Some(UnresolvedCause::Unsupported)
    );
    assert_eq!(
        codes("SELECT FROM WHERE", "SELECT 1", &opts, &authorized()),
        [AdmissionCode::Unsupported]
    );

    let (left, right) = ("SELECT a FROM t WHERE b > 1", "SELECT a FROM t WHERE b > 2");
    let quick = ProveOptions {
        timeout: Some(Duration::ZERO),
        ..Default::default()
    };
    let (late, timed_out) = outcome(left, right, &quick);
    assert!(late.timed_out, "{late:#?}");
    assert_eq!(timed_out, ProofOutcome::Unresolved);
    assert_eq!(
        assess(left, right, &late, &quick).unresolved,
        Some(UnresolvedCause::TimedOut)
    );
    assert_eq!(
        codes(left, right, &quick, &authorized()),
        [AdmissionCode::TimedOut]
    );
}

#[test]
fn an_unrecognized_premise_fails_closed() {
    let mut result = EquivalenceResult::unknown("hand built");
    result.status = EquivalenceStatus::Proven;
    result.assumptions = vec!["a premise this crate never records".to_string()];
    let opts = ProveOptions::default();
    let assessment = assess("SELECT a FROM t", "SELECT a FROM t", &result, &opts);
    assert_eq!(assessment.outcome, ProofOutcome::Conditional);
    assert_eq!(assessment.premises[0].kind, PremiseKind::Unrecognized);
    let policy = AdmissionPolicy {
        authorized_facts: true,
        accept_error_scope: true,
        authorized_column_types: false,
    };
    assert!(!decide(&assessment, &policy).permitted);
}

#[test]
fn a_bag_proof_cannot_authorize_reversing_the_final_order() {
    let left = "SELECT a FROM t ORDER BY a ASC";
    let right = "SELECT a FROM t ORDER BY a DESC";
    let options = ProveOptions::default();
    let proof = prove_equivalent(left, right, &options);
    assert!(proof.proven(), "{proof:?}");
    let assessment = assess(left, right, &proof, &options);
    assert!(assessment.observation.order_change_ignored);
    assert!(!decide(&assessment, &error_scope()).permitted);
    assert!(!kumosql_rewrite::query_optimizer::prove(
        left,
        right,
        &Catalog::default()
    ));
}

#[test]
fn tie_breaking_premises_and_tie_dependent_results_are_refused() {
    let opts = ProveOptions {
        same_tie_breaking: true,
        ..Default::default()
    };
    let (left, right) = (
        "SELECT id, ROW_NUMBER() OVER (ORDER BY score) AS n FROM t WHERE 1 = 1",
        "SELECT id, ROW_NUMBER() OVER (ORDER BY score) AS n FROM t",
    );
    let (result, outcome) = outcome(left, right, &opts);
    assert!(result.proven(), "{result:#?}");
    assert_eq!(outcome, ProofOutcome::Conditional);
    assert!(
        !result
            .admission(left, right, &opts, &authorized())
            .permitted
    );

    // the same LIMIT on both sides still picks among tied rows
    let (left, right) = (
        "SELECT id FROM t WHERE 1 = 1 ORDER BY score LIMIT 1",
        "SELECT id FROM t ORDER BY score LIMIT 1",
    );
    let plain = ProveOptions::default();
    let result = prove_equivalent(left, right, &plain);
    if result.proven() {
        let admission = result.admission(left, right, &plain, &authorized());
        assert!(!admission.permitted);
        assert!(admission
            .reasons
            .iter()
            .any(|r| r.code == AdmissionCode::OutOfScope));
    }
}

#[test]
fn a_declared_float_free_schema_discharges_the_nan_disclosure() {
    let schema = ProverSchema::new().with_table(
        "t",
        TableSchema::new(["a", "b"]).with_types([("a", "INT64"), ("b", "INT64")]),
    );
    let opts = ProveOptions::default().with_schema(schema);
    let (left, right) = (
        "SELECT a FROM t WHERE a > 1 AND a > 0",
        "SELECT a FROM t WHERE a > 1",
    );
    let result = prove_equivalent(left, right, &opts);
    assert!(result.proven(), "{result:#?}");
    let assessment = assess(left, right, &result, &opts);
    for p in &assessment.premises {
        assert_ne!(p.discharge, Discharge::External, "{p:?}");
    }
    assert!(
        result
            .admission(left, right, &opts, &AdmissionPolicy::default())
            .permitted
    );

    // without the declared types the same proof stays conditional on the NaN disclosure
    let untyped = ProveOptions::default();
    let result = prove_equivalent(left, right, &untyped);
    if result.proven() && result.assumptions.iter().any(|a| a.contains("NaN")) {
        assert!(
            !result
                .admission(left, right, &untyped, &AdmissionPolicy::default())
                .permitted
        );
    }
}

// ------------------------------------------------------------------ the rewrite gate

#[test]
fn unchanged_text_is_distinct_from_a_new_proof() {
    let sql = "SELECT a / b AS r FROM t";
    let same = verify_rewrite(sql, sql, None);
    assert_eq!(same.status, VerificationStatus::Unchanged);
    assert!(same.trusted());
    assert_eq!(same.admission.reasons[0].code, AdmissionCode::Unchanged);

    let changed = verify_rewrite(
        "SELECT id FROM t WHERE TRUE AND id > 2",
        "SELECT id FROM t WHERE id > 2",
        None,
    );
    assert_eq!(changed.status, VerificationStatus::Proven);
    assert!(changed.trusted());
    assert_eq!(changed.admission.reasons[0].code, AdmissionCode::Proven);
    let json = changed.to_json();
    assert_eq!(json["admission"]["permitted"], true);
    assert_eq!(
        json["checks"][0]["evidence"]["proofs"][0]["outcome"],
        "unconditional"
    );
}

#[test]
fn a_rule_output_is_permitted_end_to_end() {
    let result = apply_rule(
        "remove_trivial_predicates",
        "SELECT id FROM `p.d.t` WHERE 1 = 1 AND id > 2",
    )
    .unwrap();
    assert_eq!(result.verification.status, VerificationStatus::Proven);
    assert!(result.verification.admission.permitted);
    assert!(result.success());
}

#[test]
fn a_conditional_rewrite_is_refused_by_default_and_permitted_when_authorized() {
    let (before, after) = ("SELECT DISTINCT id FROM orders", "SELECT id FROM orders");
    let refused = verify_rewrite_with(before, after, None, &keyed());
    assert_eq!(refused.status, VerificationStatus::Unproven);
    assert!(!refused.trusted());
    assert!(refused
        .admission
        .reasons
        .iter()
        .any(|r| r.code == AdmissionCode::ExternalPremise && r.detail.contains("(declared key)")));
    let proof = &refused.to_json()["checks"][0];
    assert_eq!(proof["outcome"], "not_proven");
    assert_eq!(proof["evidence"]["proofs"][0]["outcome"], "conditional");
    assert_eq!(proof["evidence"]["proofs"][0]["permitted"], false);

    let permitted = verify_rewrite_admitting(before, after, None, &keyed(), &authorized());
    assert_eq!(permitted.status, VerificationStatus::Proven);
    assert!(permitted.trusted());

    // without the key's type the comparison premise is still refused
    let untyped = verify_rewrite_admitting(before, after, None, &untyped_keyed(), &authorized());
    assert_eq!(untyped.status, VerificationStatus::Unproven);
    assert!(!untyped.trusted());
    assert!(
        untyped
            .admission
            .reasons
            .iter()
            .any(|r| r.code == AdmissionCode::ExternalPremise
                && r.detail.contains(&exact_value_premise())),
        "{:?}",
        untyped.admission
    );
}

#[test]
fn a_scoped_rewrite_is_refused_by_default() {
    let (before, after) = (
        "SELECT a / b AS r FROM t WHERE 1 = 1",
        "SELECT a / b AS r FROM t",
    );
    let v = verify_rewrite(before, after, None);
    assert_eq!(v.status, VerificationStatus::Unproven, "{v:#?}");
    assert!(!v.trusted());
    let v = verify_rewrite_admitting(
        before,
        after,
        None,
        &ProveOptions::default(),
        &error_scope(),
    );
    assert!(v.trusted());
}

#[test]
fn pushing_a_fallible_join_filter_may_introduce_an_error() {
    use kumosql_eval::{evaluate, Database, EvalFailure, EvalOptions, Table, Value};
    // FJ-5 from #315. The empty left input never examines the ON predicate,
    // while the derived table evaluates DIV before joining.
    let before = "SELECT t.k, t.v, u.w FROM t LEFT JOIN u ON t.k = u.k AND DIV(1, u.w) = 1";
    let after = "SELECT t.k, t.v, p.w FROM t LEFT JOIN (SELECT * FROM u WHERE DIV(1, w) = 1) AS p ON t.k = p.k";
    let mut schema = ProverSchema::new();
    let mut db = Database::new();
    for (name, value, rows) in [
        ("t", "v", vec![]),
        ("u", "w", vec![vec![Value::Null, Value::Int64(0)]]),
    ] {
        let cols = [("k", "INT64"), (value, "INT64")];
        schema = schema.with_table(name, TableSchema::new(["k", value]).with_types(cols));
        db.add(name, Table::with_types(&cols, rows).unwrap());
    }
    let eval = EvalOptions::default();
    assert!(evaluate(before, &db, &eval).unwrap().rows.is_empty());
    assert!(matches!(
        evaluate(after, &db, &eval),
        Err(EvalFailure::RuntimeError(_))
    ));
    let opts = ProveOptions::default().with_schema(schema);
    let v = verify_rewrite_with(before, after, None, &opts);
    assert!(!v.trusted(), "{v:?}");
    assert!(
        v.admission
            .reasons
            .iter()
            .any(|r| r.code == AdmissionCode::OutOfScope),
        "{v:?}"
    );
    let record = &v.checks[0].evidence["proofs"][0];
    assert_eq!(record["outcome"], "scoped");
    assert_eq!(record["permitted"], false);
    assert_eq!(record["observation"]["names"], true);
}

/// Rewrites `SELECT DISTINCT` into `SELECT`: correct only under a unique key.
struct DropDistinct;

impl RewriteRule for DropDistinct {
    fn name(&self) -> &str {
        "test_drop_distinct"
    }
    fn summary(&self) -> &str {
        "Drops DISTINCT"
    }
    fn rewrite_statement(
        &self,
        statement: &mut Statement,
        _index: usize,
    ) -> Result<StatementRewrite, String> {
        let mut changed = 0;
        if let Statement::Query(q) = statement {
            if let SetExpr::Select(s) = &mut q.body {
                if std::mem::take(&mut s.distinct) {
                    changed += 1;
                }
            }
        }
        Ok(StatementRewrite::changed(changed))
    }
}

#[test]
fn a_mixed_pipeline_inherits_the_restriction_of_any_step() {
    let mut registry = RuleRegistry::builtin();
    registry.register(Arc::new(DropDistinct)).unwrap();
    let sql = "SELECT DISTINCT id FROM orders WHERE 1 = 1";
    let pipeline = apply_rules_in(
        &registry,
        &["remove_trivial_predicates", "test_drop_distinct"],
        sql,
    )
    .unwrap();
    assert!(pipeline.steps[0].success());
    assert!(!pipeline.steps[1].success());
    assert!(!pipeline.verification.trusted());
    assert!(!pipeline.success());

    // an unconditional step followed by one proven only under a declared key: the combined
    // chain inherits the refusal, and the end-to-end fallback (without the key) cannot
    // authorize it
    let first = result_from_output(
        "remove_trivial_predicates",
        sql,
        RuleOutput {
            sql: "SELECT DISTINCT id FROM orders".into(),
            statements: 1,
            changed_statements: 1,
            changes: 1,
            remaining: 0,
            diagnostics: Vec::new(),
        },
        &ProveOptions::default(),
    );
    assert!(first.success(), "{first:#?}");
    let second = result_from_output(
        "test_drop_distinct",
        "SELECT DISTINCT id FROM orders",
        RuleOutput {
            sql: "SELECT id FROM orders".into(),
            statements: 1,
            changed_statements: 1,
            changes: 1,
            remaining: 0,
            diagnostics: Vec::new(),
        },
        &keyed(),
    );
    assert!(!second.success());
    let chain = combine_steps(sql, vec![first, second]);
    assert!(!chain.verification.trusted());
    assert!(!chain.success());
}

#[test]
fn a_failed_rule_is_refused() {
    struct Fails;
    impl RewriteRule for Fails {
        fn name(&self) -> &str {
            "test_fails"
        }
        fn summary(&self) -> &str {
            "Errors"
        }
        fn rewrite_statement(
            &self,
            _statement: &mut Statement,
            _index: usize,
        ) -> Result<StatementRewrite, String> {
            Err("boom".into())
        }
    }
    let mut registry = RuleRegistry::builtin();
    registry.register(Arc::new(Fails)).unwrap();
    let result = apply_rule_in(&registry, "test_fails", "SELECT id FROM t").unwrap();
    assert!(!result.success());
    assert!(!result.verification.admission.permitted);
}

#[test]
fn the_optimizer_needs_authorization_for_catalog_facts() {
    let mut catalog = Catalog::with_columns([("orders", vec!["id", "v"])]);
    catalog
        .keys
        .insert("orders".into(), vec![vec!["id".to_string()]]);
    let sql = "SELECT DISTINCT id FROM orders";
    // an untyped key also rests on the premise that it compares by exact value (F-01), which
    // authorizing the catalog's facts does not cover
    let untyped = optimize(
        sql,
        &catalog,
        &OptimizeOptions {
            admission: authorized(),
            ..OptimizeOptions::default()
        },
    );
    assert!(untyped.sql.is_none(), "{untyped:?}");
    catalog.types.insert(
        "orders".into(),
        [("id".to_string(), "INT64".to_string())].into(),
    );
    let strict = optimize(sql, &catalog, &OptimizeOptions::default());
    assert!(strict.sql.is_none(), "{strict:?}");
    let trusting = optimize(
        sql,
        &catalog,
        &OptimizeOptions {
            admission: authorized(),
            ..OptimizeOptions::default()
        },
    );
    let flat = trusting
        .sql
        .as_deref()
        .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "));
    assert_eq!(
        flat.as_deref(),
        Some("SELECT id FROM orders"),
        "{trusting:?}"
    );
}

// ------------------------------------------------------------------ consumers

/// Production code that reads a proof status directly instead of the admission decision.
/// Every entry was audited (see docs/equivalence-contract.md, "Admission"); a new one must be
/// routed through `kumosql_prover::admission` or added here with its audit row.
const AUDITED: &[(&str, &str, usize)] = &[
    (
        "kumosql-rewrite/src/rewrite/lean.rs",
        "VerificationStatus::Proven",
        1,
    ),
    (
        "kumosql-rewrite/src/evidence_summary.rs",
        "VerificationStatus::Proven",
        2,
    ),
    (
        "kumosql-rewrite/src/rewrite.rs",
        "EquivalenceStatus::Proven",
        5,
    ),
    (
        "kumosql-rewrite/src/rewrite.rs",
        "VerificationStatus::Proven",
        5,
    ),
    (
        "kumosql-rewrite/src/synthetic_check.rs",
        "VerificationStatus::Proven",
        1,
    ),
    ("kumosql-rewrite/src/query_optimizer.rs", ".proven()", 1),
    ("kumosql-refactor/src/refactor.rs", ".proven()", 1),
    // The unit test in src/ checks that a proven label alone is refused.
    ("kumosql-refactor/src/materialization.rs", ".proven()", 1),
    (
        "kumosql-refactor/src/pipeline_equivalence.rs",
        ".proven()",
        1,
    ),
    // The fifth is the congruence route: its result is classified and decided like the others.
    (
        "kumosql-refactor/src/pipeline_equivalence.rs",
        "EquivalenceStatus::Proven",
        5,
    ),
    // The model check and the near-duplicate callers: each status is labelled by the admission of
    // the `decide_proof` call beside it, and only an admitted caller is offered as proven.
    (
        "kumosql-refactor/src/shared_models.rs",
        "EquivalenceStatus::Proven",
        4,
    ),
    // Sorts the near-duplicate groups, already labelled by admission, with the proven ones first.
    ("kumosql-refactor/src/shared_models.rs", ".proven()", 2),
    // The second and third are the congruence route (try it when the pair is unproven, keep its
    // result when proven), decided by the same `decide_proof` call.
    (
        "kumosql-refactor/src/table_minimizer.rs",
        "EquivalenceStatus::Proven",
        3,
    ),
    (
        "kumosql-analysis/src/model_reuse.rs",
        "EquivalenceStatus::Proven",
        3,
    ),
    // Only a proven pair of CTE bodies is shared; the reuse result built over it is decided by
    // `assess` on each body proof, combined with the reuse's own admission (`Shared::apply`).
    (
        "kumosql-analysis/src/model_reuse/shared_ctes.rs",
        "EquivalenceStatus::Proven",
        1,
    ),
    (
        "kumosql-analysis/src/shared_logic.rs",
        "EquivalenceStatus::Proven",
        1,
    ),
    (
        "kumosql-analysis/src/malloy_serving.rs",
        "EquivalenceStatus::Proven",
        1,
    ),
    (
        "kumosql-mcp/src/tools/compare.rs",
        "EquivalenceStatus::Proven",
        5,
    ),
    // Decided by `proven`, which offers the SQL as an answer only when the proof is admitted.
    (
        "kumosql-analysis/src/model_reuse/side_lookups.rs",
        "EquivalenceStatus::Proven",
        1,
    ),
    ("kumosql-api/src/proofs.rs", "EquivalenceStatus::Proven", 1),
    // Asks whether a proof is missing, to try the layout-only reading; `assess` decides after it.
    ("kumosql-api/src/proofs.rs", ".proven()", 1),
    // `prove-models`: keeps the attempt with the saved equivalences when the first gave no proof,
    // searches for a difference when there is none, and names the outcome beside the admission
    // that decides it. It applies no change.
    ("kumosql-api/src/prove_models.rs", ".proven()", 3),
    // Names the verdict of `prove-backend` beside its assumptions; it applies no change.
    (
        "kumosql-api/src/query_tools.rs",
        "EquivalenceStatus::Proven",
        1,
    ),
    ("kumosql-api/src/query_tools.rs", "SmtStatus::Proven", 2),
    // Names the verdict of `difference` and searches for a difference when there is no proof.
    ("kumosql-api/src/query_tools.rs", ".proven()", 2),
    // Reports the prover verdict of a metric pair as `equivalent` (with the facts it used); it
    // applies no change.
    (
        "kumosql-refactor/src/metric_proof/mod.rs",
        "EquivalenceStatus::Proven",
        1,
    ),
];

const PATTERNS: &[&str] = &[
    "EquivalenceStatus::Proven",
    "VerificationStatus::Proven",
    "SmtStatus::Proven",
    ".proven()",
];

#[test]
fn no_new_consumer_reads_a_proof_status_without_the_decision() {
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut found: Vec<(String, &str, usize)> = Vec::new();
    for krate in [
        "kumosql-rewrite",
        "kumosql-refactor",
        "kumosql-analysis",
        "kumosql-mcp",
        "kumosql-api",
        "kumosql-cli",
        "kumosql",
    ] {
        let src = crates.join(krate).join("src");
        let mut stack = vec![src];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                // A test-only module declaration can precede the entire implementation.
                // Include test helpers in src/ so it cannot hide later consumers.
                let relative = path
                    .strip_prefix(&crates)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                for pattern in PATTERNS {
                    let count = text
                        .lines()
                        .filter(|l| !l.trim_start().starts_with("//"))
                        .map(|l| l.matches(pattern).count())
                        .sum::<usize>();
                    if count > 0 {
                        found.push((relative.clone(), pattern, count));
                    }
                }
            }
        }
    }
    for (file, pattern, count) in &found {
        let allowed = AUDITED
            .iter()
            .find(|(f, p, _)| f == file && p == pattern)
            .map_or(0, |(_, _, n)| *n);
        assert!(
            *count <= allowed,
            "{file} reads `{pattern}` {count} time(s), {allowed} audited: route the new use \
             through kumosql_prover::admission (EquivalenceResult::admission, \
             Verification::trusted) or audit it"
        );
    }
}

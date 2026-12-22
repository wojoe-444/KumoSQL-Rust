//! Unchanged template expressions as shared opaque symbols (public API only).
use kumosql_prover::{
    assess, decide, prove_equivalent, prove_equivalent_shared, AdmissionPolicy, Discharge,
    EquivalenceResult, EquivalenceStatus, ProofOutcome, ProveOptions, ProverSchema, TableSchema,
    UnknownReasonCode,
};

fn options() -> ProveOptions {
    ProveOptions {
        schema: Some(
            ProverSchema::new()
                .with_table("orders", TableSchema::new(["id", "d", "amount", "k"]))
                .with_table("o", TableSchema::new(["id", "d", "amount", "k"])),
        ),
        ..Default::default()
    }
}

fn prove(left: &str, right: &str) -> EquivalenceResult {
    prove_equivalent_shared(left, right, &options())
}

const START: &str = "${helper.start()}";

const BEFORE: &str =
    "WITH recent AS (SELECT id, d, amount FROM orders WHERE d >= ${helper.start()}), \
     big AS (SELECT id, d, amount FROM recent WHERE amount > 10 AND amount > 5) \
     SELECT id, d FROM big";
const AFTER: &str =
    "WITH recent AS (SELECT id, d, amount FROM orders WHERE d >= ${helper.start()}), \
     big AS (SELECT id, d, amount FROM recent WHERE amount > 10) \
     SELECT id, d FROM big";

fn names(result: &EquivalenceResult, expression: &str) -> bool {
    result.assumptions.iter().any(|a| a.contains(expression))
}

#[test]
fn unrelated_refactor_proves_with_an_assumption_naming_the_expression() {
    // Today's behavior: a pair of differing dynamic templates is unknown.
    let plain = prove_equivalent(BEFORE, AFTER, &options());
    assert_eq!(plain.status, EquivalenceStatus::Unknown);
    let result = prove(BEFORE, AFTER);
    assert_eq!(
        result.status,
        EquivalenceStatus::Proven,
        "{}",
        result.reason
    );
    assert!(names(&result, START), "{:?}", result.assumptions);
    assert!(!result
        .assumptions
        .iter()
        .any(|a| a.contains("kumo_shared_")));
    assert!(result.verifier_sql.is_none());
    // The normalized text names the source expression, not the internal symbol.
    for text in [&result.normalized_left, &result.normalized_right]
        .into_iter()
        .flatten()
    {
        assert!(!text.contains("kumo_shared_"), "{text}");
    }
}

#[test]
fn the_proof_is_conditional_and_refused_by_the_strict_default() {
    let result = prove(BEFORE, AFTER);
    let report = assess(BEFORE, AFTER, &result, &options());
    assert_eq!(report.outcome, ProofOutcome::Conditional);
    assert!(report
        .premises
        .iter()
        .any(|p| p.text.contains(START) && p.discharge == Discharge::External));
    for authorized_facts in [false, true] {
        let policy = AdmissionPolicy {
            authorized_facts,
            accept_error_scope: true,
            authorized_column_types: false,
        };
        assert!(!decide(&report, &policy).permitted);
    }
}

#[test]
fn a_changed_helper_call_stays_unknown_and_names_the_expression() {
    let changed = BEFORE.replace("${helper.start()}", "${helper.start(7)}");
    let result = prove(BEFORE, &changed);
    assert_eq!(result.status, EquivalenceStatus::Unknown);
    assert!(
        result.reason.contains("helper.start(7)"),
        "{}",
        result.reason
    );
    assert!(
        result.reason.contains("helper.start()"),
        "{}",
        result.reason
    );
    let reason = result.unknown_reason.expect("typed reason");
    assert_eq!(reason.code, UnknownReasonCode::MaskedTemplate);
    assert!(reason.location.scope.contains("helper.start(7)"));
    assert!(reason.location.scope.contains("only on the"));
}

#[test]
fn an_expression_on_one_side_only_is_not_shared() {
    let result = prove(
        "SELECT id FROM orders WHERE d >= ${helper.start()}",
        "SELECT id FROM orders",
    );
    assert_eq!(result.status, EquivalenceStatus::Unknown);
    assert!(result.reason.contains(START));
}

#[test]
fn one_symbol_across_contexts_and_nothing_is_assumed_about_its_value() {
    // Used in a projection on one side and a filter on the other, the same text is one
    // symbol: both sides select the rows where the symbol equals itself.
    let left = "SELECT id, ${helper.start()} AS s FROM orders WHERE d >= ${helper.start()}";
    let right = "SELECT id, ${helper.start()} AS s FROM orders WHERE ${helper.start()} <= d";
    let result = prove(left, right);
    assert_eq!(
        result.status,
        EquivalenceStatus::Proven,
        "{}",
        result.reason
    );
    assert!(names(&result, START));
    // Different contexts of the same text never merge with another expression.
    let other = "SELECT id, ${helper.end()} AS s FROM orders WHERE ${helper.start()} <= d";
    assert_ne!(prove(left, other).status, EquivalenceStatus::Proven);
}

#[test]
fn a_pair_that_depends_on_the_value_is_not_proven() {
    // Equal for an integer value, different for 0.5: nothing is assumed about the value.
    for (a, b) in [
        (
            "SELECT id FROM orders WHERE ${helper.x()} > 0",
            "SELECT id FROM orders WHERE ${helper.x()} >= 1",
        ),
        (
            "SELECT id FROM orders WHERE k > ${helper.x()}",
            "SELECT id FROM orders WHERE k >= ${helper.x()} + 1",
        ),
    ] {
        let result = prove(a, b);
        assert_ne!(result.status, EquivalenceStatus::Proven, "{a} vs {b}");
        // A difference that exists only for some values is not a witnessed difference either.
        assert_ne!(
            result.status,
            EquivalenceStatus::NotEquivalent,
            "{a} vs {b}"
        );
        assert!(result.counterexample.is_none());
    }
}

#[test]
fn a_difference_unrelated_to_the_expression_is_still_not_proven() {
    let result = prove(
        "SELECT id FROM orders WHERE d >= ${helper.start()} AND amount > 10",
        "SELECT id FROM orders WHERE d >= ${helper.start()} AND amount > 11",
    );
    assert_ne!(result.status, EquivalenceStatus::Proven);
}

#[test]
fn file_dependent_expressions_are_never_shared_and_say_so() {
    for expression in [
        "${helper.col(self())}",
        "${ctx.name()}",
        "${name()}",
        "${helper.stamp(__filename)}",
        "${when(incremental(), 'x')}",
        "${helper.since(incremental())}",
        "${helper.today(new Date())}",
    ] {
        let left =
            format!("SELECT id FROM orders WHERE d >= {expression} AND amount > 10 AND amount > 5");
        let right = format!("SELECT id FROM orders WHERE d >= {expression} AND amount > 10");
        let result = prove(&left, &right);
        assert_eq!(result.status, EquivalenceStatus::Unknown, "{expression}");
        assert!(
            result.reason.contains("never shared"),
            "{expression}: {}",
            result.reason
        );
        assert!(!result.assumptions.iter().any(|a| a.contains("same single")));
        let reason = result.unknown_reason.expect("typed reason");
        assert_eq!(reason.code, UnknownReasonCode::MaskedTemplate);
        assert!(reason.location.scope.contains("not shared"), "{expression}");
    }
}

#[test]
fn a_file_dependent_expression_blocks_sharing_of_the_others() {
    let left = "SELECT id FROM orders WHERE d >= ${helper.start()} AND k = ${ctx.name()} AND amount > 5 AND amount > 10";
    let right =
        "SELECT id FROM orders WHERE d >= ${helper.start()} AND k = ${ctx.name()} AND amount > 10";
    let result = prove(left, right);
    assert_eq!(result.status, EquivalenceStatus::Unknown);
    assert!(result.reason.contains("ctx.name()"));
}

#[test]
fn a_literal_argument_that_spells_a_file_word_is_still_shared() {
    let result = prove(
        "SELECT id FROM orders WHERE k = ${helper.col('name')} AND amount > 5 AND amount > 10",
        "SELECT id FROM orders WHERE k = ${helper.col('name')} AND amount > 10",
    );
    assert_eq!(
        result.status,
        EquivalenceStatus::Proven,
        "{}",
        result.reason
    );
}

#[test]
fn a_template_inside_a_string_literal_is_never_substituted() {
    // One side holds the expression as a value, the other inside a literal: not the same value.
    let value = "SELECT id FROM orders WHERE k = ${helper.v()}";
    let text = "SELECT id FROM orders WHERE k = '${helper.v()}'";
    let result = prove(value, text);
    assert_ne!(result.status, EquivalenceStatus::Proven);
    assert!(result.reason.contains("helper.v()"), "{}", result.reason);
    // In a literal on both sides it stays masked: the pair is unknown, not substituted.
    let left = "SELECT id FROM orders WHERE k = '${helper.v()}' AND amount > 5 AND amount > 10";
    let right = "SELECT id FROM orders WHERE k = '${helper.v()}' AND amount > 10";
    let result = prove(left, right);
    assert_eq!(result.status, EquivalenceStatus::Unknown);
    assert!(!names(&result, "helper.v()"));
}

#[test]
fn table_positions_and_glued_text_are_not_scalar() {
    for (left, right) in [
        (
            "SELECT id FROM ${helper.tbl()} WHERE amount > 5 AND amount > 10",
            "SELECT id FROM ${helper.tbl()} WHERE amount > 10",
        ),
        (
            "SELECT id FROM orders WHERE amount > 5 AND amount > 10 AND k = a${helper.sfx()}",
            "SELECT id FROM orders WHERE amount > 10 AND k = a${helper.sfx()}",
        ),
        (
            "SELECT id FROM orders WHERE amount > 5 AND amount > 10 LIMIT ${helper.n()}",
            "SELECT id FROM orders WHERE amount > 10 LIMIT ${helper.n()}",
        ),
        (
            "SELECT id FROM orders WHERE amount > 5 AND amount > 10 ${helper.rest()}",
            "SELECT id FROM orders WHERE amount > 10 ${helper.rest()}",
        ),
    ] {
        let result = prove(left, right);
        assert_ne!(result.status, EquivalenceStatus::Proven, "{left}");
        assert!(!result.assumptions.iter().any(|a| a.contains("same single")));
    }
}

#[test]
fn identical_sources_and_relation_references_behave_as_before() {
    let same = "SELECT id FROM ${ref('orders')} WHERE d >= ${helper.start()}";
    let a = prove_equivalent(same, same, &options());
    let b = prove(same, same);
    assert_eq!(a.status, b.status);
    assert_eq!(a.assumptions, b.assumptions);
    let plain_l = "SELECT id FROM ${ref('orders')} WHERE amount > 5 AND amount > 10";
    let plain_r = "SELECT id FROM ${ref('orders')} WHERE amount > 10";
    let a = prove_equivalent(plain_l, plain_r, &options());
    let b = prove(plain_l, plain_r);
    assert_eq!(a.status, b.status);
    assert_eq!(a.assumptions, b.assumptions);
}

#[test]
fn a_shared_expression_beside_a_relation_reference_proves() {
    let result = prove(
        "SELECT id FROM ${ref('orders')} WHERE d >= ${helper.start()} AND amount > 5 AND amount > 10",
        "SELECT id FROM ${ref('orders')} WHERE d >= ${helper.start()} AND amount > 10",
    );
    assert_eq!(
        result.status,
        EquivalenceStatus::Proven,
        "{}",
        result.reason
    );
    assert!(names(&result, START));
}

#[test]
fn a_sqlx_model_with_blocks_proves_when_the_blocks_match() {
    let config = "config { type: \"view\" }\n";
    let result = prove(
        &format!("{config}SELECT id FROM orders WHERE d >= ${{helper.start()}} AND amount > 5 AND amount > 10"),
        &format!("{config}SELECT id FROM orders WHERE d >= ${{helper.start()}} AND amount > 10"),
    );
    assert_eq!(
        result.status,
        EquivalenceStatus::Proven,
        "{}",
        result.reason
    );
    assert!(names(&result, START));
    let changed = prove(
        &format!("{config}SELECT id FROM orders WHERE d >= ${{helper.start()}}"),
        "config { type: \"table\" }\nSELECT id FROM orders WHERE d >= ${helper.start()}",
    );
    assert_ne!(changed.status, EquivalenceStatus::Proven);
}

#[test]
fn the_assumption_is_a_user_assumption_with_its_own_code() {
    let result = prove(BEFORE, AFTER);
    let text = result
        .assumptions
        .iter()
        .find(|a| a.contains(START))
        .expect("assumption");
    let typed = kumosql_prover::assumptions::classify_text(text);
    assert_eq!(typed.category.as_str(), "user");
    assert_eq!(typed.code, "shared_template");
    assert_eq!(typed.subject.as_deref(), Some(START));
}

#[test]
fn the_budgeted_entry_point_applies_the_shared_layer() {
    let result = kumosql_prover::work::prove_equivalent(BEFORE, AFTER, &options());
    assert_eq!(
        result.status,
        EquivalenceStatus::Proven,
        "{}",
        result.reason
    );
    assert!(names(&result, START));
}

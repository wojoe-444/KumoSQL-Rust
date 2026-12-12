//! Runs the conditional-proof fixture corpus (`tests/fixtures/conditional_proofs.json`).
//!
//! The corpus, the runner and the way to reuse them are documented in
//! `tests/conditional_fixtures/README.md`. These tests check the corpus itself: every fixture claim
//! is re-derived with the in-repo evaluator, the required scenarios are all present, unsupported
//! execution is reported separately from verification, and the runner rejects mislabelled fixtures.

#[path = "conditional_fixtures/mod.rs"]
mod conditional_fixtures;

use conditional_fixtures::*;

#[test]
fn corpus_parses_and_every_required_scenario_is_present() {
    let corpus = load_corpus();
    for category in [
        Category::FdDuplicateRows,
        Category::NullableCompositeKey,
        Category::FilteredParent,
        Category::Fanout,
        Category::DisjointBranches,
        Category::OuterJoinNullExtension,
        Category::EmptyInput,
    ] {
        let cases: Vec<_> = corpus.in_category(category).collect();
        assert!(
            cases.iter().any(|c| c.validity == Validity::Valid),
            "{category:?} needs a valid case"
        );
        assert!(
            cases.iter().any(|c| c.validity == Validity::Invalid),
            "{category:?} needs an invalid case"
        );
    }
}

#[test]
fn every_fixture_claim_is_re_derived_by_execution() {
    let corpus = load_corpus();
    let reports = run_corpus(&corpus);
    let tally = assert_corpus_ok(&reports);
    for r in &reports {
        let prover = r
            .prover
            .as_ref()
            .map(ProverObservation::describe)
            .unwrap_or_else(|| "not run".into());
        eprintln!("{:?}  {}  [{prover}]", r.outcome, r.id);
    }
    eprintln!("{tally:?}");
    assert_eq!(tally.failed, 0);
    // the corpus must actually verify something, and the unsupported ones must be declared
    assert!(tally.verified >= 20, "{tally:?}");
    assert_eq!(
        tally.unsupported,
        corpus
            .cases
            .iter()
            .filter(|c| matches!(c.execution, ExecutionExpectation::Unsupported { .. }))
            .count()
    );
}

#[test]
fn unsupported_cases_are_never_counted_as_verified() {
    let corpus = load_corpus();
    let case = corpus.case("fd-row-number-latest-row-per-key").unwrap();
    let report = run_case(case);
    match report.outcome {
        Outcome::Unsupported { ref reasons } => {
            assert!(reasons.iter().any(|r| r.contains("window functions")));
        }
        other => panic!("expected Unsupported, got {other:?}"),
    }
    assert_eq!(tally(&[report]).verified, 0);
}

// ----------------------------------------------------------------------------------------------
// the runner must refuse fixtures that lie
// ----------------------------------------------------------------------------------------------

fn failing(case: &Case) -> Vec<String> {
    match run_case(case).outcome {
        Outcome::Failed { problems } => problems,
        other => panic!("expected a failure, got {other:?}"),
    }
}

#[test]
fn a_wrong_violates_label_fails() {
    let corpus = load_corpus();
    let mut case = corpus
        .case("fd-duplicate-rows-group-by-collapse")
        .unwrap()
        .clone();
    let witness = case
        .instances
        .iter_mut()
        .find(|i| i.id == "two-values-for-one-key")
        .unwrap();
    witness.violates.clear();
    witness.role = Role::Edge;
    assert!(failing(&case)
        .iter()
        .any(|p| p.contains("violation_sql says")));
}

#[test]
fn a_wrong_expected_bag_fails() {
    let corpus = load_corpus();
    let mut case = corpus
        .case("fanout-semi-join-to-inner-join")
        .unwrap()
        .clone();
    case.instances[0].proposed = Some(vec![vec![serde_json::json!(1)], vec![serde_json::json!(1)]]);
    assert!(failing(&case)
        .iter()
        .any(|p| p.contains("result bag differs")));
}

#[test]
fn a_role_that_contradicts_the_results_fails() {
    let corpus = load_corpus();
    let mut case = corpus
        .case("fd-is-not-a-key-distinct-removal")
        .unwrap()
        .clone();
    // the all-distinct instance is where the two queries agree
    case.instances[1].role = Role::Counterexample;
    assert!(failing(&case)
        .iter()
        .any(|p| p.contains("is a Counterexample but the queries agree")));
}

#[test]
fn a_valid_case_hiding_a_counterexample_fails() {
    // claim the invalid fd case is valid: an instance satisfying all premises still differs
    let corpus = load_corpus();
    let mut case = corpus
        .case("fd-is-not-a-key-distinct-removal")
        .unwrap()
        .clone();
    case.validity = Validity::Valid;
    case.instances[0].role = Role::Edge;
    case.premises[0].necessary = false;
    case.premises[0].unnecessary_reason = Some("pretend it is optional".into());
    let problems = failing(&case);
    assert!(
        problems
            .iter()
            .any(|p| p.contains("satisfy every premise and differ")),
        "{problems:?}"
    );
}

#[test]
fn an_unnecessary_premise_without_a_witness_fails() {
    let corpus = load_corpus();
    let mut case = corpus
        .case("fanout-semi-join-to-inner-join")
        .unwrap()
        .clone();
    // pretend a premise is required that no instance can witness: add one that always holds
    case.premises.push(Premise {
        id: "vacuous".into(),
        kind: PremiseKind::RowCondition,
        description: "always true".into(),
        violation_sql: "SELECT id FROM customers WHERE id IS NULL AND id IS NOT NULL".into(),
        necessary: true,
        unnecessary_reason: None,
        in_prover_schema: false,
    });
    assert!(failing(&case)
        .iter()
        .any(|p| p.contains("necessary premise vacuous has no witness")));
}

#[test]
fn silent_unsupported_execution_fails() {
    // an evaluator refusal that the fixture does not declare must never pass quietly
    let corpus = load_corpus();
    let mut case = corpus
        .case("fd-row-number-latest-row-per-key")
        .unwrap()
        .clone();
    case.execution = ExecutionExpectation::Supported;
    for i in &mut case.instances {
        i.original = Some(vec![]);
        i.proposed = Some(vec![]);
    }
    assert!(failing(&case)
        .iter()
        .any(|p| p.contains("refused a query the fixture declares supported")));
}

#[test]
fn a_stale_unsupported_declaration_fails() {
    let corpus = load_corpus();
    let mut case = corpus
        .case("fanout-semi-join-to-inner-join")
        .unwrap()
        .clone();
    case.execution = ExecutionExpectation::Unsupported {
        reason_contains: "window".into(),
    };
    assert!(failing(&case).iter().any(|p| p.contains("ran every query")));
}

#[test]
fn an_unsupported_case_with_the_wrong_reason_fails() {
    let corpus = load_corpus();
    let mut case = corpus
        .case("fd-row-number-latest-row-per-key")
        .unwrap()
        .clone();
    case.execution = ExecutionExpectation::Unsupported {
        reason_contains: "UNNEST".into(),
    };
    assert!(failing(&case)
        .iter()
        .any(|p| p.contains("not for the declared reason")));
}

#[test]
fn malformed_corpora_are_rejected_at_load() {
    assert!(parse_corpus("{").is_err());
    assert!(parse_corpus(r#"{"format_version": 99, "description": "", "cases": []}"#).is_err());
    let bad = CORPUS_JSON.replacen("\"role\": \"witness\"", "\"role\": \"support\"", 1);
    assert!(parse_corpus(&bad).is_err(), "a witness relabelled support");
}

// ----------------------------------------------------------------------------------------------
// rule-author harness
// ----------------------------------------------------------------------------------------------

#[test]
fn a_rule_assuming_every_premise_is_never_refuted_on_a_valid_case() {
    let corpus = load_corpus();
    let (findings, skipped) = check_rule(&corpus, |case| {
        if case.validity == Validity::Valid {
            RuleVerdict::Admits {
                assumes: case.premises.iter().map(|p| p.id.clone()).collect(),
            }
        } else {
            RuleVerdict::Abstains
        }
    });
    assert_eq!(findings, vec![]);
    assert_eq!(
        skipped,
        vec!["fd-row-number-latest-row-per-key".to_string()]
    );
}

#[test]
fn dropping_a_necessary_premise_is_caught_by_check_rule() {
    let corpus = load_corpus();
    let (findings, _) = check_rule(&corpus, |case| {
        if case.id == "disjoint-branches-union-distinct-to-all" {
            // forgets that each branch must be duplicate-free
            RuleVerdict::Admits {
                assumes: vec!["a_b_disjoint".into()],
            }
        } else {
            RuleVerdict::Abstains
        }
    });
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert!(findings[0].message.contains("duplicate-inside-a"));
}

#[test]
fn admitting_an_invalid_case_is_caught_by_check_rule() {
    let corpus = load_corpus();
    let (findings, _) = check_rule(&corpus, |case| {
        if case.id == "filtered-parent-unscoped-inclusion-is-insufficient" {
            RuleVerdict::Admits {
                assumes: case.premises.iter().map(|p| p.id.clone()).collect(),
            }
        } else {
            RuleVerdict::Abstains
        }
    });
    assert_eq!(findings.len(), 1);
    assert!(findings[0].message.contains("order-of-inactive-customer"));
}

#[test]
fn an_admission_on_an_unexecutable_case_is_skipped_not_endorsed() {
    let corpus = load_corpus();
    let (findings, skipped) = check_rule(&corpus, |case| {
        if case.id == "fd-row-number-latest-row-per-key" {
            RuleVerdict::Admits { assumes: vec![] }
        } else {
            RuleVerdict::Abstains
        }
    });
    assert_eq!(findings, vec![]);
    assert_eq!(
        skipped,
        vec!["fd-row-number-latest-row-per-key".to_string()]
    );
}

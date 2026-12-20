//! Assumption categories, the configurable admission policy and error preservation (#565).
//! Every test runs the real prover; no warehouse or credentials are needed.
use kumosql_prover::canonical::{ERRORS_ASSUMPTION, ROUTINE_ASSUMPTION};
use kumosql_prover::{
    assess_assumptions, prove_equivalent, AdmissionPolicy, AssumptionCategory, AssumptionPolicy,
    AssumptionReport, AssumptionStatus, EquivalenceResult, EquivalenceStatus, ProveOptions,
    ProverSchema, TableSchema,
};

fn schema() -> ProverSchema {
    ProverSchema::new().with_table(
        "shop.orders",
        TableSchema::new(["id", "a", "b", "code"])
            .with_types([
                ("id", "INT64"),
                ("a", "INT64"),
                ("b", "INT64"),
                ("code", "STRING"),
            ])
            .with_not_null(["id"]),
    )
}

fn run(left: &str, right: &str) -> (EquivalenceResult, AssumptionReport) {
    run_with(left, right, |_| {})
}

fn run_with(
    left: &str,
    right: &str,
    tweak: impl FnOnce(&mut EquivalenceResult),
) -> (EquivalenceResult, AssumptionReport) {
    let options = ProveOptions {
        schema: Some(schema()),
        ..ProveOptions::default()
    };
    let mut result = prove_equivalent(left, right, &options);
    tweak(&mut result);
    let report = assess_assumptions(left, right, &result, &options);
    (result, report)
}

fn policy(admit: &str, data: Option<&str>) -> AssumptionPolicy {
    AssumptionPolicy::parse(admit, data).unwrap()
}

#[test]
fn every_assumption_is_typed() {
    let (result, r) = run(
        "SELECT id FROM shop.orders WHERE id IS NOT NULL",
        "SELECT id FROM shop.orders",
    );
    assert!(result.proven(), "{result:?}");
    let all = r.assumptions();
    assert_eq!(all.len(), r.assessment.premises.len());
    for x in &all {
        assert!(!x.code.is_empty() && !x.text.is_empty());
    }
    assert!(all
        .iter()
        .any(|x| x.category == AssumptionCategory::Universal && x.code == "runtime_errors"));
    assert!(all
        .iter()
        .any(|x| x.category == AssumptionCategory::Data && x.code == "not_null"));
    assert!(all
        .iter()
        .any(|x| x.category == AssumptionCategory::Data && x.code == "declared_type"));
}

#[test]
fn subject_names_the_table_or_column() {
    let (_, r) = run(
        "SELECT id FROM shop.orders WHERE id IS NOT NULL",
        "SELECT id FROM shop.orders",
    );
    let all = r.assumptions();
    let not_null = all.iter().find(|x| x.code == "not_null").unwrap();
    assert_eq!(not_null.subject.as_deref(), Some("shop.orders.id"));
    let ty = all.iter().find(|x| x.code == "declared_type").unwrap();
    assert!(ty.subject.as_deref().unwrap().starts_with("shop.orders."));
    let errors = all.iter().find(|x| x.code == "runtime_errors").unwrap();
    assert_eq!(errors.subject, None);
}

#[test]
fn cte_rename_with_identical_division_drops_the_runtime_error_caveat() {
    let (result, r) = run(
        "WITH x AS (SELECT id, a / b AS r FROM shop.orders) SELECT id, r FROM x",
        "WITH y AS (SELECT id, a / b AS r FROM shop.orders) SELECT id, r FROM y",
    );
    assert!(result.proven(), "{result:?}");
    assert!(r.error_preservation.preserved, "{:?}", r.error_preservation);
    assert!(r.error_caveat_dropped());
    assert!(!r
        .assumptions()
        .iter()
        .any(|x| x.category == AssumptionCategory::Universal));
    let d = r.decide(&AssumptionPolicy::default());
    assert!(d.admission.permitted, "{d:?}");
    assert_eq!(d.rules, vec!["proof.unconditional"]);
    // The prover's own result and the verified decision are untouched.
    assert!(result.assumptions.iter().any(|t| t == ERRORS_ASSUMPTION));
    assert!(!r.assessment.premises.is_empty());
    let verified = kumosql_prover::decide(&r.assessment, &AdmissionPolicy::default());
    assert!(!verified.permitted);
}

#[test]
fn extraction_into_a_cte_with_identical_division_drops_the_caveat() {
    let (result, r) = run(
        "WITH t AS (SELECT id, a / b AS r FROM shop.orders) SELECT id, r FROM t",
        "SELECT id, a / b AS r FROM shop.orders",
    );
    assert!(result.proven(), "{result:?}");
    assert!(r.error_caveat_dropped(), "{:?}", r.error_preservation);
    assert!(r.decide(&AssumptionPolicy::default()).admission.permitted);
}

#[test]
fn division_moved_past_a_filter_keeps_the_caveat_and_says_why() {
    let (result, r) = run(
        "SELECT id, a / b AS r FROM shop.orders WHERE b <> 0",
        "SELECT id, r FROM (SELECT id, a / b AS r, b FROM shop.orders) WHERE b <> 0",
    );
    assert!(!r.error_preservation.preserved);
    assert!(r.error_preservation.reason.contains("division"));
    assert!(r.error_preservation.reason.contains("different rows"));
    assert_eq!(result.status, EquivalenceStatus::Proven, "{result:?}");
    assert!(!r.error_caveat_dropped());
    assert!(r
        .assumptions()
        .iter()
        .any(|x| x.code == "runtime_errors" && x.status == AssumptionStatus::Scope));
    let d = r.decide(&AssumptionPolicy::default());
    assert!(!d.admission.permitted);
    assert!(d.rules.iter().any(|x| x == "admit.universal"));
    let d = r.decide(&policy("universal", None));
    assert!(d.admission.permitted, "{d:?}");
    assert!(d.rules.iter().any(|x| x == "admit.universal"));
}

#[test]
fn cast_moved_into_a_join_condition_keeps_the_caveat() {
    let (_, r) = run(
        "SELECT o.id FROM shop.orders AS o JOIN shop.orders AS p ON o.id = p.id \
         WHERE CAST(p.code AS INT64) > 1",
        "SELECT o.id FROM shop.orders AS o JOIN shop.orders AS p ON o.id = p.id \
         AND CAST(p.code AS INT64) > 1",
    );
    assert!(
        !r.error_preservation.preserved,
        "{:?}",
        r.error_preservation
    );
    assert!(r.error_preservation.reason.contains("cast"));
}

#[test]
fn expression_duplicated_on_one_side_keeps_the_caveat() {
    let (_, r) = run(
        "SELECT id, a / b AS r FROM shop.orders",
        "SELECT id, a / b AS r FROM shop.orders WHERE a / b IS NOT NULL OR a / b IS NULL",
    );
    assert!(!r.error_preservation.preserved);
}

#[test]
fn caveat_stays_when_the_pair_is_not_the_same() {
    let (_, r) = run(
        "SELECT id, a / b AS r FROM shop.orders",
        "SELECT id, a / b AS r FROM shop.orders WHERE b <> 0",
    );
    assert!(!r.error_preservation.preserved);
    assert!(!r.error_caveat_dropped());
}

#[test]
fn execution_assumptions_need_the_execution_category() {
    let (result, r) = run(
        "SELECT id, my_fn(a) AS r FROM shop.orders",
        "SELECT id, my_fn(a) AS r FROM shop.orders WHERE a IS NOT NULL OR a IS NULL",
    );
    assert!(result.proven(), "{result:?}");
    let routine = r
        .assumptions()
        .into_iter()
        .find(|x| x.text == ROUTINE_ASSUMPTION)
        .expect("routine assumption");
    assert_eq!(routine.category, AssumptionCategory::Execution);
    assert_eq!(routine.code, "deterministic_routines");
    assert!(!r.decide(&AssumptionPolicy::default()).admission.permitted);
    // The universal caveat still blocks: the categories are independent.
    let d = r.decide(&policy("execution", None));
    assert!(!d.admission.permitted);
    assert!(d.rules.iter().any(|x| x == "admit.universal"));
    let d = r.decide(&policy("universal,execution", None));
    assert!(d.admission.permitted, "{d:?}");
    assert!(d.rules.iter().any(|x| x == "admit.execution"));
}

#[test]
fn data_rules() {
    let (result, r) = run(
        "SELECT id FROM shop.orders WHERE id IS NOT NULL",
        "SELECT id FROM shop.orders",
    );
    assert!(result.proven(), "{result:?}");
    let refuse = r.decide(&policy("universal", Some("refuse")));
    assert!(!refuse.admission.permitted);
    assert!(refuse.rules.iter().any(|x| x == "data.refuse"));
    let check = r.decide(&policy("universal", Some("require_check_sql")));
    assert!(!check.admission.permitted);
    assert!(check.rules.iter().any(|x| x == "data.require_check_sql"));
    let allow = r.decide(&policy("universal", Some("authorize")));
    assert!(allow.admission.permitted, "{allow:?}");
    assert!(allow.rules.iter().any(|x| x == "data.authorize"));
    // `admit data` is the same as `data: authorize`.
    assert!(
        r.decide(&policy("universal,data", None))
            .admission
            .permitted
    );
}

#[test]
fn unrecognized_premises_need_the_user_category() {
    let (result, r) = run_with(
        "SELECT id FROM shop.orders WHERE id > 1",
        "SELECT id FROM shop.orders WHERE id > 1 AND id > 1",
        |res| res.assumptions.push("the ledger is closed".into()),
    );
    assert!(result.proven());
    let x = r
        .assumptions()
        .into_iter()
        .find(|x| x.text == "the ledger is closed")
        .unwrap();
    assert_eq!(x.category, AssumptionCategory::User);
    assert_eq!(x.code, "unclassified");
    let base = "universal,data,execution";
    assert!(!r.decide(&policy(base, None)).admission.permitted);
    let with_user = r.decide(&policy(&format!("{base},user"), None));
    assert!(with_user.admission.permitted, "{with_user:?}");
    assert!(with_user.rules.iter().any(|x| x == "admit.user"));
}

#[test]
fn prover_data_premises_are_typed_as_data_and_admitted_only_with_data_policy() {
    use kumosql_prover::{
        assess, classify_text, PremiseKind, DECLARED_FACTS_NOTE, EXACT_VALUE_PREMISE,
    };

    let unique = classify_text("(id) is unique in proj.ds.orders (declared key)");
    assert_eq!(unique.category, AssumptionCategory::Data);
    assert_eq!(unique.code, "unique_key");
    assert_eq!(unique.subject.as_deref(), Some("proj.ds.orders"));

    let exact_text = format!("proj.ds.orders.id {EXACT_VALUE_PREMISE}");
    let exact = classify_text(&exact_text);
    assert_eq!(exact.category, AssumptionCategory::Data);
    assert_eq!(exact.code, "exact_value_comparison");
    assert_eq!(exact.subject.as_deref(), Some("proj.ds.orders.id"));

    let note = classify_text(DECLARED_FACTS_NOTE);
    assert_eq!(note.category, AssumptionCategory::Data);
    assert_eq!(note.code, "declared_facts");
    assert_eq!(note.subject, None);

    // Untyped declared key: the policy layer classifies all three notes as Data (admitted with
    // `universal,execution,data`, refused by default or `universal,execution`), while the raw
    // admission layer keeps the untyped exact-value premise unrecognized for rewrite safety.
    let left = "SELECT DISTINCT id FROM proj.ds.orders";
    let right = "SELECT id FROM proj.ds.orders";
    let opts = ProveOptions::default().with_unique_key("proj.ds.orders", ["id"]);
    let result = prove_equivalent(left, right, &opts);
    assert!(result.proven(), "{result:?}");

    let raw = assess(left, right, &result, &opts);
    assert!(raw
        .premises
        .iter()
        .any(|p| p.text == exact_text && p.kind == PremiseKind::Unrecognized));

    let report = assess_assumptions(left, right, &result, &opts);
    assert!(
        !report
            .assumptions()
            .iter()
            .any(|a| a.category == AssumptionCategory::User || a.code == "unclassified"),
        "{:?}",
        report.assumptions()
    );
    assert!(
        !report
            .decide(&AssumptionPolicy::default())
            .admission
            .permitted
    );
    assert!(
        !report
            .decide(&policy("universal,execution", None))
            .admission
            .permitted
    );
    let admitted = report.decide(&policy("universal,execution,data", None));
    assert!(admitted.admission.permitted, "{admitted:?}");
}

#[test]
fn policy_parsing_rejects_unknown_names() {
    assert!(AssumptionPolicy::parse("universal, execution", Some("require_check_sql")).is_ok());
    assert!(AssumptionPolicy::parse("everything", None).is_err());
    assert!(AssumptionPolicy::parse("", Some("sometimes")).is_err());
    assert_eq!(
        AssumptionPolicy::parse("", None).unwrap(),
        AssumptionPolicy::default()
    );
}

#[test]
fn a_witness_is_never_admitted_by_a_policy() {
    let (_, r) = run(
        "SELECT id FROM shop.orders WHERE a > 1",
        "SELECT id FROM shop.orders WHERE a > 2",
    );
    let all = AssumptionPolicy::parse("universal,execution,data,user", Some("authorize")).unwrap();
    assert!(!r.decide(&all).admission.permitted);
}

#[test]
fn guarded_division_keeps_the_runtime_error_caveat() {
    // On b = 0 the left succeeds and the right raises an error: not admitted as unconditional.
    let (_result, r) = run(
        "SELECT IF(b <> 0, a / b, NULL) AS r FROM shop.orders",
        "SELECT a / b AS r FROM shop.orders",
    );
    assert!(
        !r.error_preservation.preserved,
        "{:?}",
        r.error_preservation
    );
    assert!(!r.error_caveat_dropped());
    let d = r.decide(&AssumptionPolicy::default());
    assert!(!d.rules.iter().any(|x| x == "proof.unconditional"), "{d:?}");
    assert_ne!(
        r.outcome(),
        kumosql_prover::admission::ProofOutcome::Unconditional
    );
}

// ---------------------------------------------------------------- a star over an undeclared table

#[test]
fn the_star_assumption_is_a_data_assumption_about_the_table() {
    use kumosql_prover::{classify_text, star_columns_text};
    let text = star_columns_text("raw.events");
    let item = classify_text(&text);
    assert_eq!(item.category, AssumptionCategory::Data);
    assert_eq!(item.code, "star_columns");
    assert_eq!(item.subject.as_deref(), Some("raw.events"));
    assert_eq!(item.status, AssumptionStatus::External);
    for needle in [
        "raw.events",
        "same column list on both sides",
        "at run time",
    ] {
        assert!(text.contains(needle), "{text}");
    }
}

#[test]
fn a_proof_that_needs_the_shared_list_is_conditional_until_data_is_admitted() {
    use kumosql_prover::star_columns_text;
    let left = "SELECT * FROM raw.events WHERE a = 1 AND b = 2";
    let right = "SELECT * FROM raw.events WHERE b = 2 AND a = 1";
    let options = ProveOptions::default();
    let result = prove_equivalent(left, right, &options);
    assert_eq!(result.status, EquivalenceStatus::Proven);
    let report = assess_assumptions(left, right, &result, &options);
    assert!(
        report
            .decide(&AssumptionPolicy::default())
            .admission
            .permitted
    );
    let report = report.with_data_assumption(star_columns_text("raw.events"));
    // adding it twice is one assumption
    let report = report.with_data_assumption(star_columns_text("raw.events"));
    let star: Vec<_> = report
        .assumptions()
        .into_iter()
        .filter(|a| a.code == "star_columns")
        .collect();
    assert_eq!(star.len(), 1);
    let refused = report.decide(&AssumptionPolicy::default());
    assert!(!refused.admission.permitted);
    assert!(
        refused.rules.contains(&"data.refuse".to_string()),
        "{:?}",
        refused.rules
    );
    let admitted = report.decide(&AssumptionPolicy::parse("data", None).unwrap());
    assert!(admitted.admission.permitted, "{:?}", admitted.admission);
    assert!(admitted.rules.contains(&"data.authorize".to_string()));
    // the other categories do not admit it
    let other = report.decide(&AssumptionPolicy::parse("universal,execution,user", None).unwrap());
    assert!(!other.admission.permitted);
}

#[test]
fn an_unproven_pair_keeps_its_outcome_when_the_assumption_is_added() {
    use kumosql_prover::star_columns_text;
    let left = "SELECT * FROM t";
    let right = "SELECT t.* FROM t JOIN u USING (k)";
    let options = ProveOptions::default();
    let result = prove_equivalent(left, right, &options);
    assert_ne!(result.status, EquivalenceStatus::Proven);
    let plain = assess_assumptions(left, right, &result, &options);
    let outcome = plain.outcome();
    let with = plain.with_data_assumption(star_columns_text("t"));
    assert_eq!(with.outcome(), outcome);
}

#[test]
fn stable_per_query_calls_are_an_execution_assumption() {
    use kumosql_prover::admission::PremiseKind;
    use kumosql_prover::volatile::STABLE_QUERY_ASSUMPTION;
    for (left, right) in [
        (
            "SELECT id, CURRENT_DATE() AS d FROM shop.orders WHERE TRUE",
            "SELECT id, CURRENT_DATE() AS d FROM shop.orders",
        ),
        (
            "SELECT id FROM shop.orders WHERE CURRENT_TIMESTAMP() IS NOT NULL AND TRUE",
            "SELECT id FROM shop.orders WHERE CURRENT_TIMESTAMP() IS NOT NULL",
        ),
        (
            "SELECT id, SESSION_USER() AS who FROM shop.orders WHERE TRUE",
            "SELECT id, SESSION_USER() AS who FROM shop.orders",
        ),
    ] {
        let (result, r) = run(left, right);
        assert!(result.proven(), "{left}: {result:?}");
        let premise = r
            .assessment
            .premises
            .iter()
            .find(|p| p.text == STABLE_QUERY_ASSUMPTION)
            .expect("the proof records the stable-per-query assumption");
        assert_eq!(premise.kind, PremiseKind::StableQuery);
        let typed = r
            .assumptions()
            .into_iter()
            .find(|a| a.code == "stable_query")
            .unwrap();
        assert_eq!(typed.category, AssumptionCategory::Execution);
        assert_eq!(typed.status, AssumptionStatus::External);
        // refused by default, and by every policy that does not admit execution
        for admit in ["", "universal", "universal,data", "user,universal"] {
            let d = r.decide(&policy(admit, None));
            assert!(!d.admission.permitted, "{left} admit={admit}");
            assert!(
                d.rules.iter().any(|x| x == "admit.execution"),
                "{:?}",
                d.rules
            );
        }
        let d = r.decide(&policy("universal,execution", None));
        assert!(d.admission.permitted, "{left}: {:?}", d.admission);
        assert!(d.rules.iter().any(|x| x == "admit.execution"));
        assert!(d
            .admission
            .reasons
            .iter()
            .any(|x| x.detail == STABLE_QUERY_ASSUMPTION));
    }
    let typed = kumosql_prover::assumptions::classify_text(STABLE_QUERY_ASSUMPTION);
    assert_eq!(typed.code, "stable_query");
    assert_eq!(typed.category, AssumptionCategory::Execution);
}

#[test]
fn per_row_volatile_calls_are_never_admitted() {
    for call in ["RAND()", "GENERATE_UUID()"] {
        let sql = format!("SELECT id, {call} AS v FROM shop.orders");
        let (result, r) = run(&format!("{sql} WHERE TRUE"), &sql);
        assert!(!result.proven(), "{call}: {result:?}");
        let d = r.decide(&policy("universal,execution,data,user", None));
        assert!(!d.admission.permitted, "{call}");
    }
}

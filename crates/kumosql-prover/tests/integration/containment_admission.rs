//! Admission for containment (#302): a `Contained` status is evidence, the decision is
//! `kumosql_prover::containment::decide_containment`. Each test runs the real checker and reads
//! the decision through the public API. No warehouse or credentials are needed.
use kumosql_prover::admission::{
    assess, AdmissionCode, AdmissionPolicy, Discharge, PremiseKind, ProofOutcome, UnresolvedCause,
};
use kumosql_prover::canonical::{ERRORS_ASSUMPTION, NAN_ASSUMPTION};
use kumosql_prover::containment::{
    assess_containment, check_containment_with_ties, decide_containment, ContainmentDecision,
    ContainmentDirection, ContainmentPolicy, ContainmentResult,
};
use kumosql_prover::smt::SAME_TIE_BREAKING_ASSUMPTION;
use kumosql_prover::{
    check_containment, check_containment_with, prove_equivalent, ContainmentSemantics,
    ContainmentStatus, EquivalenceStatus, ProveOptions, ProverSchema, SearchConfig, TableSchema,
};

const BAG: ContainmentSemantics = ContainmentSemantics::Bag;
const SET: ContainmentSemantics = ContainmentSemantics::Set;

/// `t` and `u` with complete column lists of non-FLOAT64 types: the NaN note can be discharged.
fn typed() -> ProverSchema {
    ProverSchema::new()
        .with_table(
            "t",
            TableSchema::new(Vec::<&str>::new()).with_types([("a", "INT64"), ("b", "INT64")]),
        )
        .with_table(
            "u",
            TableSchema::new(Vec::<&str>::new()).with_types([("a", "INT64"), ("b", "INT64")]),
        )
}

fn check(
    narrow: &str,
    broad: &str,
    schema: Option<&ProverSchema>,
    semantics: ContainmentSemantics,
) -> ContainmentResult {
    check_containment_with(narrow, broad, schema, semantics, &SearchConfig::default())
}

fn positional(semantics: ContainmentSemantics) -> ContainmentPolicy {
    ContainmentPolicy {
        semantics,
        columns_by_position: true,
        ..ContainmentPolicy::default()
    }
}

fn codes(decision: &ContainmentDecision) -> Vec<AdmissionCode> {
    decision.admission.reasons.iter().map(|r| r.code).collect()
}

fn has_reason(decision: &ContainmentDecision, code: AdmissionCode, needle: &str) -> bool {
    decision
        .admission
        .reasons
        .iter()
        .any(|r| r.code == code && r.detail.contains(needle))
}

const NARROW: &str = "SELECT a, b FROM t WHERE a > 10";
const BROAD: &str = "SELECT a, b FROM t WHERE a > 5";

#[test]
fn stronger_filter_cannot_change_an_implicit_group_in_having() {
    use kumosql_prover::{evaluate_sql, Database, Table, Value};
    // For a = 8 and a = 12, only the narrower filter gives a count of one.
    let narrow = "SELECT 1 FROM t WHERE a > 10 HAVING COUNT(*) = 1";
    let broad = "SELECT 1 FROM t WHERE a > 5 HAVING COUNT(*) = 1";
    let mut db = Database::new();
    db.insert(
        "t",
        Table {
            columns: vec!["a".into()],
            rows: vec![vec![Value::Int(8)], vec![Value::Int(12)]],
        },
    );
    assert_eq!(evaluate_sql(narrow, &db).unwrap().rows.len(), 1);
    assert!(evaluate_sql(broad, &db).unwrap().rows.is_empty());
    for mode in [BAG, SET] {
        let r = check(narrow, broad, None, mode);
        assert!(!r.contained(), "{r:?}");
    }
}

#[test]
fn stronger_filter_cannot_change_a_window_in_star_replace() {
    for star in ["*", "t.*"] {
        let query =
            |cut| format!("SELECT {star} REPLACE (SUM(a) OVER () AS a) FROM t WHERE a > {cut}");
        for mode in [BAG, SET] {
            let r = check(&query(10), &query(5), None, mode);
            assert!(!r.contained(), "{r:?}");
        }
    }
}

#[test]
fn stronger_filter_discloses_facts_used_to_align_another_slot() {
    let schema = typed().with_table(
        "u",
        TableSchema::new(["a", "b"])
            .with_types([("a", "INT64"), ("b", "INT64")])
            .with_not_null(["b"]),
    );
    let narrow = "SELECT t.a, u.a FROM t LEFT JOIN u ON t.a = u.a OR u.b IS NULL WHERE t.b > 10";
    let broad = "SELECT t.a, u.a FROM t LEFT JOIN u ON t.a = u.a WHERE t.b > 5";
    for mode in [BAG, SET] {
        let r = check(narrow, broad, Some(&schema), mode);
        assert!(r.contained(), "{r:?}");
        assert!(
            r.assumptions
                .iter()
                .any(|t| t == "u.b is NOT NULL (declared)"),
            "{r:?}"
        );
        let d = r.decision(narrow, broad, Some(&schema), &positional(mode));
        assert!(!d.admission.permitted, "{d:?}");
        assert!(
            has_reason(&d, AdmissionCode::ExternalPremise, "u.b is NOT NULL"),
            "{d:?}"
        );
        let policy = ContainmentPolicy {
            admission: AdmissionPolicy {
                authorized_facts: true,
                accept_error_scope: true,
                authorized_column_types: false,
            },
            ..positional(mode)
        };
        let authorized = r.decision(narrow, broad, Some(&schema), &policy);
        assert!(authorized.admission.permitted, "{authorized:?}");
        assert!(!check(narrow, broad, Some(&typed()), mode).contained());
    }
}

#[test]
fn a_stronger_filter_is_admitted_by_position_with_its_premises_discharged() {
    let schema = typed();
    let r = check(NARROW, BROAD, Some(&schema), BAG);
    assert!(r.contained(), "{r:?}");
    assert!(r.assumptions.iter().any(|a| a == NAN_ASSUMPTION), "{r:?}");
    assert!(
        r.assumptions.iter().any(|a| a == ERRORS_ASSUMPTION),
        "{r:?}"
    );

    let d = r.decision(NARROW, BROAD, Some(&schema), &positional(BAG));
    let a = &d.assessment;
    assert_eq!(
        a.outcome,
        ProofOutcome::Scoped,
        "never unconditional: {a:?}"
    );
    assert_eq!(a.direction, ContainmentDirection::NarrowWithinBroad);
    assert_eq!(a.observation.semantics, BAG);
    assert!(!a.observation.names && !a.observation.types);
    assert!(a.deterministic);
    for text in [NAN_ASSUMPTION, ERRORS_ASSUMPTION] {
        let p = a.premises.iter().find(|p| p.text == text).expect(text);
        assert!(matches!(p.discharge, Discharge::Proved(_)), "{p:?}");
    }
    assert_eq!(a.external().count(), 0, "{a:?}");
    assert!(d.admission.permitted, "{d:?}");
    assert_eq!(codes(&d), [AdmissionCode::Proven]);

    // the default policy relies on names and types, which containment never compares
    let d = r.decision(NARROW, BROAD, Some(&schema), &ContainmentPolicy::default());
    assert!(!d.admission.permitted);
    assert_eq!(codes(&d), [AdmissionCode::OutOfScope]);
    assert!(has_reason(&d, AdmissionCode::OutOfScope, "column position"));

    // a bag proof serves a set use
    let d = r.decision(NARROW, BROAD, Some(&schema), &positional(SET));
    assert!(d.admission.permitted, "{d:?}");
}

#[test]
fn an_undischarged_nan_note_keeps_the_containment_conditional() {
    // no schema: nothing rules out FLOAT64, and no policy authorizes the NaN premise
    let r = check_containment(NARROW, BROAD, None);
    assert!(r.contained(), "{r:?}");
    let all = ContainmentPolicy {
        semantics: BAG,
        columns_by_position: true,
        admission: AdmissionPolicy {
            authorized_facts: true,
            accept_error_scope: true,
            authorized_column_types: false,
        },
    };
    let d = r.decision(NARROW, BROAD, None, &all);
    assert_eq!(d.assessment.outcome, ProofOutcome::Conditional);
    let nan = d
        .assessment
        .premises
        .iter()
        .find(|p| p.text == NAN_ASSUMPTION)
        .unwrap();
    assert_eq!(
        (nan.kind, &nan.discharge),
        (PremiseKind::NoNan, &Discharge::External)
    );
    assert!(!d.admission.permitted);
    assert!(has_reason(
        &d,
        AdmissionCode::ExternalPremise,
        NAN_ASSUMPTION
    ));
}

#[test]
fn typed_constructors_are_checked_before_discharging_nan() {
    let schema = typed();
    let query = |value: &str| kumosql_sql::parse_query(&format!("SELECT {value} AS k")).unwrap();
    for (value, safe) in [
        ("ARRAY<INT64>[1]", true),
        ("STRUCT<x INT64>(1)", true),
        ("ARRAY<FLOAT64>[1]", false),
        ("STRUCT<x FLOAT64>(1)", false),
        ("ARRAY<STRUCT<x FLOAT64>>[]", false),
        ("STRUCT<x INT64, y ARRAY<FLOAT64>>(1, [])", false),
        ("[1.0]", false),
    ] {
        assert_eq!(
            kumosql_prover::admission::query_has_no_float(&query(value), Some(&schema)),
            safe,
            "{value}"
        );
    }
}

#[test]
fn typed_projection_keeps_nan_external_for_containment() {
    let schema = typed();
    let narrow = "SELECT STRUCT<x FLOAT64>(1) AS k FROM t WHERE a > 10";
    let broad = "SELECT STRUCT<x FLOAT64>(1) AS k FROM t WHERE a > 5";
    let r = check(narrow, broad, Some(&schema), BAG);
    assert_eq!(r.status, ContainmentStatus::Contained, "{r:?}");
    let mut policy = positional(BAG);
    policy.admission.accept_error_scope = true;
    let d = r.decision(narrow, broad, Some(&schema), &policy);
    assert!(
        has_reason(&d, AdmissionCode::ExternalPremise, NAN_ASSUMPTION),
        "{d:?}"
    );
    assert!(!d.admission.permitted);
}

#[test]
fn an_operation_that_can_fail_scopes_the_containment_to_successful_runs() {
    // `CAST(b AS INT64)` fails on a STRING that is not a number. The narrow query can then raise
    // an error where the broad one returns rows: the proof covers only runs where both succeed.
    let schema = ProverSchema::new().with_table(
        "t",
        TableSchema::new(Vec::<&str>::new()).with_types([("a", "INT64"), ("b", "STRING")]),
    );
    let narrow = "SELECT a FROM t WHERE a > 10 AND CAST(b AS INT64) = 1";
    let broad = "SELECT a FROM t WHERE a > 5";
    let r = check(narrow, broad, Some(&schema), BAG);
    assert!(r.contained(), "{r:?}");
    let d = r.decision(narrow, broad, Some(&schema), &positional(BAG));
    let errors = d
        .assessment
        .premises
        .iter()
        .find(|p| p.text == ERRORS_ASSUMPTION)
        .unwrap();
    assert_eq!(errors.discharge, Discharge::Scope);
    assert_eq!(d.assessment.outcome, ProofOutcome::Scoped);
    assert!(!d.admission.permitted, "{d:?}");
    assert!(has_reason(
        &d,
        AdmissionCode::OutOfScope,
        "only inputs on which both queries succeed"
    ));

    let accepting = ContainmentPolicy {
        admission: AdmissionPolicy {
            accept_error_scope: true,
            ..AdmissionPolicy::default()
        },
        ..positional(BAG)
    };
    let d = r.decision(narrow, broad, Some(&schema), &accepting);
    assert!(d.admission.permitted, "{d:?}");
    assert!(has_reason(
        &d,
        AdmissionCode::AuthorizedPremise,
        ERRORS_ASSUMPTION
    ));
}

#[test]
fn an_interval_can_fail() {
    // `INTERVAL a YEAR` is out of range for a large `a`, so the narrow query can raise an error.
    let schema = typed();
    let broad = "SELECT a FROM t WHERE a > 5";
    for (condition, can_fail) in [
        ("INTERVAL a YEAR IS NOT NULL", true),
        ("b IS NOT NULL", false),
    ] {
        let narrow = format!("SELECT a FROM t WHERE a > 5 AND {condition}");
        let r = check(&narrow, broad, Some(&schema), BAG);
        assert!(r.contained(), "{r:?}");
        let d = r.decision(&narrow, broad, Some(&schema), &positional(BAG));
        let errors = d
            .assessment
            .premises
            .iter()
            .find(|p| p.text == ERRORS_ASSUMPTION)
            .unwrap();
        assert_eq!(errors.discharge == Discharge::Scope, can_fail, "{d:?}");
        assert_eq!(d.admission.permitted, !can_fail, "{d:?}");
    }
}

#[test]
fn bag_and_set_decisions_stay_apart() {
    let schema = typed();
    let plain = "SELECT a FROM t";
    let distinct = "SELECT DISTINCT a FROM t";

    // as bags: a checked witness (a repeated row), which refutes a bag use only
    let bag = check(plain, distinct, Some(&schema), BAG);
    assert_eq!(bag.status, ContainmentStatus::NotContained, "{bag:?}");
    let d = bag.decision(plain, distinct, Some(&schema), &positional(BAG));
    assert_eq!(d.assessment.outcome, ProofOutcome::WitnessedDifference);
    assert!(!d.admission.permitted);
    assert_eq!(codes(&d), [AdmissionCode::Witness]);
    let d = bag.decision(plain, distinct, Some(&schema), &positional(SET));
    assert!(!d.admission.permitted);
    assert!(has_reason(
        &d,
        AdmissionCode::OutOfScope,
        "bag containment only"
    ));

    // as sets: contained, which serves a set use and never a bag use
    let set = check(plain, distinct, Some(&schema), SET);
    assert!(set.contained(), "{set:?}");
    let d = set.decision(plain, distinct, Some(&schema), &positional(SET));
    assert!(d.admission.permitted, "{d:?}");
    let d = set.decision(plain, distinct, Some(&schema), &positional(BAG));
    assert!(!d.admission.permitted);
    assert!(has_reason(&d, AdmissionCode::OutOfScope, "multiplicities"));
}

#[test]
fn mutual_containment_is_not_equivalence() {
    let schema = typed();
    let plain = "SELECT a FROM t";
    let distinct = "SELECT DISTINCT a FROM t";
    // both directions are admitted as set containments...
    for (n, b) in [(plain, distinct), (distinct, plain)] {
        let r = check(n, b, Some(&schema), SET);
        assert!(r.contained(), "{n} in {b}: {r:?}");
        let d = r.decision(n, b, Some(&schema), &positional(SET));
        assert!(d.admission.permitted, "{n} in {b}: {d:?}");
    }
    // ...and the replacement is still refuted: the decision answers containment only
    let options = ProveOptions {
        schema: Some(schema.clone()),
        ..ProveOptions::default()
    };
    let eq = prove_equivalent(plain, distinct, &options);
    assert_eq!(eq.status, EquivalenceStatus::NotEquivalent, "{eq:?}");
    let admission = eq.admission(plain, distinct, &options, &AdmissionPolicy::default());
    assert!(!admission.permitted);
}

#[test]
fn an_equal_containment_is_positional_and_no_replacement() {
    let schema = typed();
    let (narrow, broad) = ("SELECT a AS x FROM t", "SELECT a AS y FROM t");
    let r = check(narrow, broad, Some(&schema), BAG);
    assert!(r.contained(), "{r:?}");
    assert_eq!(r.method.as_deref(), Some("equal"));
    let d = r.decision(narrow, broad, Some(&schema), &ContainmentPolicy::default());
    assert!(!d.admission.permitted);
    assert!(has_reason(&d, AdmissionCode::OutOfScope, "names and types"));
    let d = r.decision(narrow, broad, Some(&schema), &positional(BAG));
    assert!(d.admission.permitted, "{d:?}");
    assert_eq!(d.assessment.outcome, ProofOutcome::Scoped);

    // the names differ, so the same pair is no equivalence
    let options = ProveOptions {
        schema: Some(schema),
        ..ProveOptions::default()
    };
    let eq = prove_equivalent(narrow, broad, &options);
    assert_eq!(eq.status, EquivalenceStatus::NotEquivalent, "{eq:?}");
    assert!(
        !eq.admission(narrow, broad, &options, &AdmissionPolicy::default())
            .permitted
    );
}

#[test]
fn the_same_text_discharges_nothing_for_a_containment() {
    // Two runs of one query compared against each other: ties, draws and the clock can differ
    // between them. The equivalence classification discharges every premise of identical text,
    // which is right for an unchanged query and wrong for a containment.
    let schema = typed();
    let tied = "SELECT a FROM t ORDER BY b LIMIT 1";
    let authorized = ContainmentPolicy {
        admission: AdmissionPolicy {
            authorized_facts: true,
            accept_error_scope: true,
            authorized_column_types: false,
        },
        ..positional(BAG)
    };
    for same_tie_breaking in [false, true] {
        let r = check_containment_with_ties(
            tied,
            tied,
            Some(&schema),
            BAG,
            &SearchConfig::default(),
            same_tie_breaking,
        );
        // The checker proves this pair "equal" without recording any tie premise: only the
        // per-query tie check of the assessment stands between the proof and a permit.
        assert!(r.contained(), "{r:?}");
        let d = r.decision(tied, tied, Some(&schema), &authorized);
        assert!(!d.assessment.deterministic, "{d:?}");
        assert!(!d.assessment.deterministic_given_facts, "{d:?}");
        assert!(!d.admission.permitted, "{d:?}");
        assert!(has_reason(&d, AdmissionCode::OutOfScope, "breaks ties"));
        if let Some(p) = d
            .assessment
            .premises
            .iter()
            .find(|p| p.text == SAME_TIE_BREAKING_ASSUMPTION)
        {
            assert_eq!(p.discharge, Discharge::External);
        }
        // the equivalence classification of the same text calls it deterministic and leaves
        // nothing external: the shortcut this decision does not take
        let recorded = kumosql_prover::EquivalenceResult {
            status: EquivalenceStatus::Proven,
            assumptions: r.assumptions.clone(),
            ..kumosql_prover::EquivalenceResult::unknown("")
        };
        let options = ProveOptions {
            schema: Some(schema.clone()),
            ignore_row_order: true,
            compare_names: false,
            ..ProveOptions::default()
        };
        let same = assess(tied, tied, &recorded, &options);
        assert!(same.deterministic, "{same:?}");
        assert!(same.external().next().is_none(), "{same:?}");
    }

    // a volatile query is never admitted against itself
    let drawn = "SELECT a, RAND() AS r FROM t";
    let r = check(drawn, drawn, Some(&schema), BAG);
    let d = r.decision(drawn, drawn, Some(&schema), &positional(BAG));
    assert!(!d.admission.permitted, "{r:?} {d:?}");

    // a stable-call premise is typed `stable_query` (an execution assumption) and stays
    // external, identical sides or not: the default policy never admits it
    for (n, b) in [
        (
            "SELECT a FROM t WHERE a > 10 AND a < UNIX_DATE(CURRENT_DATE())",
            "SELECT a FROM t WHERE a > 5 AND a < UNIX_DATE(CURRENT_DATE())",
        ),
        (
            "SELECT a FROM t WHERE a < UNIX_DATE(CURRENT_DATE())",
            "SELECT a FROM t WHERE a < UNIX_DATE(CURRENT_DATE())",
        ),
    ] {
        let r = check(n, b, Some(&schema), BAG);
        let d = r.decision(n, b, Some(&schema), &positional(BAG));
        assert!(!d.admission.permitted, "{n}: {r:?} {d:?}");
        if r.contained() {
            assert!(
                d.assessment
                    .premises
                    .iter()
                    .any(|p| p.kind == PremiseKind::StableQuery
                        && p.discharge == Discharge::External),
                "{d:?}"
            );
            assert!(codes(&d).contains(&AdmissionCode::ExternalPremise), "{d:?}");
        }
    }
}

#[test]
fn a_declared_key_needs_authorization() {
    // The inner LIMIT keeps the same five rows in both queries only because `a` is unique.
    let keyed = ProverSchema::new().with_table(
        "t",
        TableSchema::new(Vec::<&str>::new())
            .with_types([("a", "INT64"), ("b", "INT64")])
            .with_unique_key(["a"]),
    );
    let narrow = "SELECT a FROM (SELECT a FROM t ORDER BY a LIMIT 5) WHERE a > 10";
    let broad = "SELECT a FROM (SELECT a FROM t ORDER BY a LIMIT 5) WHERE a > 5";
    let r = check(narrow, broad, Some(&keyed), BAG);
    assert!(r.contained(), "{r:?}");
    let d = r.decision(narrow, broad, Some(&keyed), &positional(BAG));
    assert_eq!(d.assessment.outcome, ProofOutcome::Conditional);
    assert!(!d.assessment.deterministic && d.assessment.deterministic_given_facts);
    assert!(!d.admission.permitted);
    assert!(has_reason(
        &d,
        AdmissionCode::ExternalPremise,
        "declared key"
    ));
    assert!(has_reason(&d, AdmissionCode::OutOfScope, "breaks ties"));

    let authorized = ContainmentPolicy {
        admission: AdmissionPolicy {
            authorized_facts: true,
            ..AdmissionPolicy::default()
        },
        ..positional(BAG)
    };
    let d = r.decision(narrow, broad, Some(&keyed), &authorized);
    assert!(d.admission.permitted, "{d:?}");
    assert!(has_reason(
        &d,
        AdmissionCode::AuthorizedPremise,
        "declared key"
    ));
}

#[test]
fn unresolved_pairs_name_their_cause() {
    let r = check_containment("SELECT FROM WHERE", "SELECT a FROM t", None);
    assert_eq!(r.status, ContainmentStatus::Unknown);
    assert!(r.unsupported, "{r:?}");
    let d = r.decision(
        "SELECT FROM WHERE",
        "SELECT a FROM t",
        None,
        &positional(BAG),
    );
    assert_eq!(d.assessment.outcome, ProofOutcome::Unresolved);
    assert_eq!(d.assessment.unresolved, Some(UnresolvedCause::Unsupported));
    assert_eq!(codes(&d), [AdmissionCode::Unsupported]);

    // (a < 5 OR a >= 5) is not TRUE for NaN: neither proved nor refuted
    let (n, b) = (
        "SELECT a FROM t WHERE a IS NOT NULL AND b > 10",
        "SELECT a FROM t WHERE (a < 5 OR a >= 5) AND b > 5",
    );
    let r = check_containment(n, b, None);
    assert_eq!(r.status, ContainmentStatus::Unknown, "{r:?}");
    assert!(!r.unsupported, "{r:?}");
    let d = r.decision(n, b, None, &positional(BAG));
    assert_eq!(d.assessment.unresolved, Some(UnresolvedCause::Inconclusive));
    assert_eq!(codes(&d), [AdmissionCode::Inconclusive]);
}

#[test]
fn unknown_schema_note_stays_external_for_both_admission_paths() {
    use kumosql_prover::{admission::decide, DECLARED_FACTS_NOTE};
    let sql = "SELECT 1 AS n";
    let opts = ProveOptions::default();
    let mut eq = prove_equivalent(sql, sql, &opts);
    let mut sub = check_containment(sql, sql, None);
    assert_eq!(eq.status, EquivalenceStatus::Proven);
    assert_eq!(sub.status, ContainmentStatus::Contained);
    // A supplied result can contain the note without the corresponding
    // schema registry. Even a permissive policy cannot authorize unknown text.
    eq.assumptions.push(DECLARED_FACTS_NOTE.to_string());
    sub.assumptions.push(DECLARED_FACTS_NOTE.to_string());
    let policy = AdmissionPolicy {
        authorized_facts: true,
        accept_error_scope: true,
        authorized_column_types: false,
    };
    let a = assess(sql, sql, &eq, &opts);
    let c = assess_containment(sql, sql, &sub, None);
    for premises in [&a.premises, &c.premises] {
        let note = premises
            .iter()
            .find(|p| p.text == DECLARED_FACTS_NOTE)
            .unwrap();
        assert_eq!(note.kind, PremiseKind::Unrecognized);
        assert_eq!(note.discharge, Discharge::External);
    }
    let eq_decision = decide(&a, &policy);
    let sub_decision = decide_containment(
        &c,
        &ContainmentPolicy {
            admission: policy,
            ..positional(BAG)
        },
    );
    for decision in [eq_decision, sub_decision] {
        assert!(!decision.permitted);
        assert!(decision
            .reasons
            .iter()
            .any(|r| r.code == AdmissionCode::ExternalPremise));
    }
}

#[test]
fn recognized_note_is_vacuous_only_without_actual_fact_use() {
    use kumosql_prover::DECLARED_FACTS_NOTE;
    let schema = typed().with_unique_key("t", ["a"]);
    let sql = "SELECT a FROM t";
    let mut sub = check_containment(sql, sql, Some(&schema));
    sub.assumptions = vec![DECLARED_FACTS_NOTE.to_string(); 2];
    let note = |r: &ContainmentResult| {
        let c = assess_containment(sql, sql, r, Some(&schema));
        let mut notes = c.premises.iter().filter(|p| p.text == DECLARED_FACTS_NOTE);
        let premise = notes.next().unwrap();
        assert!(notes.next().is_none());
        assert_eq!(premise.kind, PremiseKind::DeclaredFact);
        premise.discharge.clone()
    };
    assert!(matches!(note(&sub), Discharge::Proved(_)));
    sub.assumptions
        .push("(a) is unique in t (declared key)".to_string());
    assert_eq!(note(&sub), Discharge::External);
}

#[test]
fn a_witness_takes_precedence_over_recorded_premises() {
    let schema = typed();
    let (n, b) = (
        "SELECT a FROM t WHERE a > 5",
        "SELECT a FROM t WHERE a > 10",
    );
    let mut r = check(n, b, Some(&schema), BAG);
    assert_eq!(r.status, ContainmentStatus::NotContained, "{r:?}");
    assert!(r.counterexample.is_some());
    // even with premises attached by hand, the witness decides
    r.assumptions.push("an unrecognized premise".into());
    let d = r.decision(n, b, Some(&schema), &positional(BAG));
    assert_eq!(d.assessment.outcome, ProofOutcome::WitnessedDifference);
    assert_eq!(codes(&d), [AdmissionCode::Witness]);
}

#[test]
fn a_set_witness_refutes_a_bag_use_too() {
    let schema = typed();
    let (n, b) = (
        "SELECT a FROM t WHERE a > 5",
        "SELECT a FROM t WHERE a > 10",
    );
    let r = check(n, b, Some(&schema), SET);
    assert_eq!(r.status, ContainmentStatus::NotContained, "{r:?}");
    for semantics in [BAG, SET] {
        let d = r.decision(n, b, Some(&schema), &positional(semantics));
        assert_eq!(codes(&d), [AdmissionCode::Witness], "{semantics:?}");
    }
}

#[test]
fn the_decision_and_its_evidence_serialize() {
    let schema = typed();
    let r = check(NARROW, BROAD, Some(&schema), BAG);
    let json = serde_json::to_value(&r).unwrap();
    assert!(json.get("unsupported").is_none(), "{json}");

    let d = r.decision(NARROW, BROAD, Some(&schema), &positional(BAG));
    let json = serde_json::to_value(&d).unwrap();
    let a = &json["assessment"];
    assert_eq!(a["outcome"], "scoped");
    assert_eq!(a["direction"], "narrow_within_broad");
    assert_eq!(a["observation"]["semantics"], "bag");
    assert_eq!(a["observation"]["names"], false);
    assert_eq!(a["observation"]["types"], false);
    assert_eq!(a["method"], "stronger filter over the same rows");
    assert!(a["premises"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["text"] == NAN_ASSUMPTION && p["discharge"]["status"] == "proved"));
    assert_eq!(json["admission"]["permitted"], true);
    assert_eq!(json["admission"]["reasons"][0]["code"], "proven");

    let policy = serde_json::to_value(positional(SET)).unwrap();
    assert_eq!(policy["semantics"], "set");
    assert_eq!(policy["columns_by_position"], true);

    let unsupported = check_containment("SELECT FROM WHERE", "SELECT a FROM t", None);
    assert_eq!(
        serde_json::to_value(&unsupported).unwrap()["unsupported"],
        true
    );
}

#[test]
fn decide_reads_only_the_assessment() {
    // A caller can keep the assessment and decide again under another policy.
    let schema = typed();
    let r = check(NARROW, BROAD, Some(&schema), BAG);
    let assessment = assess_containment(NARROW, BROAD, &r, Some(&schema));
    assert!(!decide_containment(&assessment, &ContainmentPolicy::default()).permitted);
    assert!(decide_containment(&assessment, &positional(BAG)).permitted);
    assert_eq!(
        r.decision(NARROW, BROAD, Some(&schema), &positional(BAG)),
        ContainmentDecision {
            admission: decide_containment(&assessment, &positional(BAG)),
            assessment,
        }
    );
}

fn walk_examples() -> Vec<(&'static str, bool)> {
    vec![
        ("SELECT * FROM (SELECT 1 AS a) TABLESAMPLE SYSTEM (1 PERCENT)", true),
        ("SELECT * FROM (SELECT 1 AS a) TABLESAMPLE SYSTEM (0.5 PERCENT)", false),
        ("SELECT * FROM (SELECT 1 AS a) TABLESAMPLE SYSTEM (@rate PERCENT)", false),
        ("SELECT * FROM t TABLESAMPLE SYSTEM (0.5 PERCENT)", false),
        ("FROM t |> UNPIVOT (v FOR k IN (a AS 1, b AS 2))", true),
        ("FROM t |> UNPIVOT (v FOR k IN (a AS 1, b AS 0.5))", false),
        ("FROM t |> MATCH_RECOGNIZE (ORDER BY a COLLATE @coll MEASURES COUNT(*) AS n PATTERN (x))", false),
        ("FROM t |> MATCH_RECOGNIZE (ORDER BY a MEASURES COUNT(*) AS n PATTERN (x))", true),
        ("FROM t |> CALL my_tvf(1)", false),
        ("FROM t |> CALL COUNT(1)", false),
        ("SELECT * FROM (FROM t |> CALL my_tvf(1))", false),
        ("FROM t |> WHERE a > 1", true),
        ("FROM t |> WHERE a > 0.5", false),
        ("SELECT * REPLACE (0.5 AS a) FROM t", false),
        ("SELECT t.* REPLACE (1 AS a) FROM t", true),
        ("SELECT t.* REPLACE (CAST(1 AS FLOAT64) AS a) FROM t", false),
        ("WITH u AS (SELECT 1.5 AS a) SELECT * FROM u", false),
        ("SELECT 1 UNION ALL SELECT 1.5", false),
        ("SELECT (SELECT 1.5)", false),
        ("SELECT 1 FROM t JOIN u ON t.a = u.a / 2", false),
        ("SELECT SUM(a) OVER (ORDER BY b ROWS @n PRECEDING) FROM t", false),
        ("SELECT SUM(a) OVER (ORDER BY b ROWS 2 PRECEDING) FROM t", true),
    ]
}

#[test]
fn float_walk_checks_nested_inputs() {
    let schema = typed();
    let mut mismatches = Vec::new();
    for (sql, expected) in walk_examples() {
        let q = kumosql_sql::parse_query(sql).unwrap();
        if kumosql_prover::admission::query_has_no_float(&q, Some(&schema)) != expected {
            mismatches.push(sql);
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:?}");
}

#[test]
fn nested_physical_reads_require_nonfloating_declarations() {
    use kumosql_prover::admission::query_has_no_float;
    let missing = typed();
    let declared = |ty| {
        typed().with_table(
            "hidden",
            TableSchema::new(Vec::<&str>::new()).with_types([("id", ty)]),
        )
    };
    for sql in [
        "SELECT SUM(a) OVER (PARTITION BY (SELECT MAX(id) FROM hidden)) FROM t",
        "FROM t |> SELECT * REPLACE ((SELECT MAX(id) FROM hidden) AS a)",
        "SELECT * FROM (SELECT a FROM t) TABLESAMPLE SYSTEM ((SELECT id FROM hidden) PERCENT)",
    ] {
        let q = kumosql_sql::parse_query(sql).unwrap();
        assert!(!query_has_no_float(&q, Some(&missing)), "{sql}");
        assert!(!query_has_no_float(&q, Some(&declared("FLOAT64"))), "{sql}");
        assert!(query_has_no_float(&q, Some(&declared("INT64"))), "{sql}");
    }
}

#[test]
fn float_walk_keeps_supplied_nan_premises_external_on_either_side() {
    // Isolate admission with supplied evidence. The checker can also reject these
    // shapes earlier, before there is any successful verdict to assess.
    let schema = typed();
    let evidence = check(NARROW, BROAD, Some(&schema), BAG);
    assert!(evidence.contained());
    let mut policy = positional(BAG);
    policy.admission.accept_error_scope = true;
    for (sql, safe) in walk_examples() {
        for (left, right) in [(sql, BROAD), (NARROW, sql)] {
            let d = evidence.decision(left, right, Some(&schema), &policy);
            assert_eq!(
                has_reason(&d, AdmissionCode::ExternalPremise, NAN_ASSUMPTION),
                !safe,
                "{sql}: {d:?}"
            );
            if !safe {
                assert!(!d.admission.permitted);
            }
        }
    }
}

#[test]
#[ignore = "emit parsed queries and guard results for Lean"]
fn float_walk_observations() {
    let schema = typed();
    for (sql, _) in walk_examples() {
        let q = kumosql_sql::parse_query(sql).unwrap();
        let ok = kumosql_prover::admission::query_has_no_float(&q, Some(&schema));
        println!(
            "FLOATWALK {}",
            serde_json::to_string(&(&q, q.referenced_tables(), ok)).unwrap()
        );
    }
}

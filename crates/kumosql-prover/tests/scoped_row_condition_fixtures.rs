//! The scoped-row-condition proofs against the conditional-proof harness (#55): every admission is
//! checked against executed instances, every declared condition is replayed with its own
//! `check_sql`, and deliberately weakened declarations are caught.

#[path = "conditional_fixtures/mod.rs"]
mod conditional_fixtures;

use conditional_fixtures::*;
use kumosql_prover::eval::evaluate_sql;
use kumosql_prover::*;

const SCOPED: &str = include_str!("fixtures/scoped_row_conditions.json");

fn corpus() -> Corpus {
    parse_corpus(SCOPED).expect("scoped_row_conditions.json is valid")
}

/// The case's schema, optionally without one premise (a row condition by label, or a NOT NULL
/// column named `<table>_<column>_not_null`) and optionally with every condition weakened by
/// `tamper`.
fn schema_of(
    case: &Case,
    omit: Option<&str>,
    tamper: &dyn Fn(&mut RowCondition),
) -> Option<ProverSchema> {
    let mut schema = case.prover_schema()?;
    for table in schema.tables.values_mut() {
        table
            .row_conditions
            .retain(|c| Some(c.label.as_str()) != omit);
        for c in &mut table.row_conditions {
            tamper(c);
        }
    }
    if let Some(p) = omit {
        if let Some(rest) = p.strip_suffix("_not_null") {
            if let Some((table, column)) = rest.split_once('_') {
                if let Some(t) = schema.tables.get_mut(table) {
                    t.not_null.retain(|c| c != column);
                }
            }
        }
    }
    Some(schema)
}

fn rule(case: &Case, omit: Option<&str>, tamper: &dyn Fn(&mut RowCondition)) -> RuleVerdict {
    let Some(schema) = schema_of(case, omit, tamper) else {
        return RuleVerdict::Abstains;
    };
    let opts = SmtOptions {
        schema: Some(&schema),
        counterexamples: false,
        conditional: false,
        ..SmtOptions::default()
    };
    let r = prove_equivalent_smt(&case.rewrite.original, &case.rewrite.proposed, &opts);
    if r.status != SmtStatus::Proven {
        return RuleVerdict::Abstains;
    }
    RuleVerdict::Admits {
        assumes: case
            .premises
            .iter()
            .filter(|p| p.in_prover_schema && Some(p.id.as_str()) != omit)
            .map(|p| p.id.clone())
            .collect(),
    }
}

fn identity(_: &mut RowCondition) {}

#[test]
fn every_fixture_claim_is_re_derived_by_execution() {
    let corpus = corpus();
    let reports = run_corpus(&corpus);
    let tally = assert_corpus_ok(&reports);
    assert_eq!(tally.failed, 0, "{tally:?}");
    assert_eq!(tally.unsupported, 0, "{tally:?}");
    assert_eq!(tally.verified, corpus.cases.len());
}

#[test]
fn a_declared_condition_means_what_its_violation_sql_says() {
    // the condition's own zero-row check agrees with the fixture's premise on every instance
    for case in &corpus().cases {
        let schema = case.prover_schema().expect("schema");
        for (table, t) in &schema.tables {
            for c in &t.row_conditions {
                let premise = case
                    .premises
                    .iter()
                    .find(|p| p.id == c.label)
                    .unwrap_or_else(|| panic!("{}: no premise {}", case.id, c.label));
                for instance in &case.instances {
                    let db = case.database(instance).unwrap();
                    let violated = !evaluate_sql(&c.check_sql(table), &db)
                        .unwrap_or_else(|e| panic!("{}: {e}", case.id))
                        .rows
                        .is_empty();
                    assert_eq!(
                        violated,
                        instance.violates.contains(&premise.id),
                        "{} / {}: check_sql of {} disagrees with the fixture",
                        case.id,
                        instance.id,
                        c.label
                    );
                }
            }
        }
    }
}

#[test]
fn the_rule_admits_what_it_should_and_no_admission_is_refuted() {
    let corpus = corpus();
    let (findings, skipped) = check_rule(&corpus, |case| rule(case, None, &identity));
    assert_eq!(findings, vec![]);
    assert_eq!(skipped, Vec::<String>::new());
    // it must actually prove the valid cases ...
    for id in [
        "rc-paid-at-filter-absorption",
        "rc-scoped-coalesce-under-where",
        "rc-dead-case-arm-from-enum",
        "rc-safe-divide-positive-int-denominator",
        "rc-null-extended-alias-guarded-coalesce",
    ] {
        let case = corpus.case(id).unwrap();
        assert!(
            matches!(rule(case, None, &identity), RuleVerdict::Admits { .. }),
            "{id} should be proven"
        );
    }
    // ... and abstain on every invalid one
    for case in corpus
        .cases
        .iter()
        .filter(|c| c.validity == Validity::Invalid)
    {
        assert_eq!(
            rule(case, None, &identity),
            RuleVerdict::Abstains,
            "{}",
            case.id
        );
    }
}

#[test]
fn dropping_any_premise_never_leaves_an_unsound_admission() {
    // every premise is dropped in turn: the rule must abstain or only rest on what is left, and
    // the witness for the dropped premise refutes anything that wrongly still relied on it
    let corpus = corpus();
    for case in &corpus.cases {
        for premise in &case.premises {
            let (findings, _) = check_rule(&corpus, |c| {
                if c.id == case.id {
                    rule(c, Some(&premise.id), &identity)
                } else {
                    RuleVerdict::Abstains
                }
            });
            assert_eq!(findings, vec![], "{} without {}", case.id, premise.id);
        }
    }
    // and the premises that matter are really needed: without them the prover abstains
    for (id, needed) in [
        ("rc-paid-at-filter-absorption", "paid_has_paid_at"),
        ("rc-scoped-coalesce-under-where", "paid_has_paid_at"),
        ("rc-dead-case-arm-from-enum", "status_enum"),
        ("rc-safe-divide-positive-int-denominator", "qty_positive"),
        (
            "rc-null-extended-alias-guarded-coalesce",
            "customers_name_present",
        ),
        (
            "rc-null-extended-alias-guarded-coalesce",
            "customers_id_not_null",
        ),
    ] {
        let case = corpus.case(id).unwrap();
        assert_eq!(
            rule(case, Some(needed), &identity),
            RuleVerdict::Abstains,
            "{id} must not be proven without {needed}"
        );
    }
}

#[test]
fn weakened_declarations_are_caught_by_the_harness() {
    // Reading a CHECK that permits UNKNOWN as "TRUE", or dropping a condition's scope, would
    // prove the invalid cases; the harness refutes those admissions with executed instances.
    let corpus = corpus();
    let strengthen = |c: &mut RowCondition| c.unknown_permitted = false;
    let unscope = |c: &mut RowCondition| c.scope = None;
    for (id, tamper) in [
        (
            "rc-unknown-permitted-check-does-not-absorb-filter",
            &strengthen as &dyn Fn(&mut RowCondition),
        ),
        (
            "rc-enum-permitting-null-keeps-the-else-arm",
            &strengthen as &dyn Fn(&mut RowCondition),
        ),
        (
            "rc-unscoped-coalesce-needs-the-scope",
            &unscope as &dyn Fn(&mut RowCondition),
        ),
    ] {
        let (findings, _) = check_rule(&corpus, |c| {
            if c.id == id {
                rule(c, None, tamper)
            } else {
                RuleVerdict::Abstains
            }
        });
        assert_eq!(
            findings.len(),
            1,
            "{id}: the weakened reading must be refuted"
        );
        assert!(findings[0].message.contains("unsound admission"));
    }
}

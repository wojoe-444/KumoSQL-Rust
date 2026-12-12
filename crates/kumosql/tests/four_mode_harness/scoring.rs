//! Adversarial tests of the scoring review: evidence mode apart from scope and outcome, open
//! assumptions never credited as assertion-free, structural refutations checked from the text,
//! fail-closed contract and database checks, exact case for identity, and the legacy raw floor
//! kept apart from the credited metrics.
//!
//! Every prover here is a stand-in that answers what the test says, so a result the harness
//! should refuse to credit is shown to be refused whatever the real prover does.

use indexmap::IndexMap;
use kumosql::prover::canonical::{
    ERRORS_ASSUMPTION, NAN_ASSUMPTION, QUALIFIED_ASSUMPTION, ROUTINE_ASSUMPTION, USING_ASSUMPTION,
};
use kumosql::prover::eval::Table;
use kumosql::prover::smt::SAME_TIE_BREAKING_ASSUMPTION;
use kumosql::prover::{
    Counterexample, Database, EquivalenceResult, EquivalenceStatus, Value, DECLARED_FACTS_NOTE,
    EXACT_ARITHMETIC_ASSUMPTION, OPERAND_ASSUMPTION, ORDER_ASSUMPTION,
};
use serde_json::{json, Value as Json};

use crate::evidence::{classify, Basis, Credit, EvidenceMode};
use crate::facts::{build_database, contract_check, ContractCheck};
use crate::format::{self, Case, Mode};
use crate::modes::{self, run, ModeInput, Prover};
use crate::report;
use crate::score::{attribute, classify as score_classify, recheck, Outcome, Record, Witness};
use crate::witness::{self, Check};

// ---------------------------------------------------------------------------------- helpers

fn case(left: &str, right: &str, expected: &str, weakest: &str, extra: Json) -> Case {
    let mut v = json!({
        "id": "t", "family": "f", "split": "development", "notes": "n",
        "left_sql": left, "right_sql": right,
        "expected": expected, "weakest_mode": weakest,
        "schema": {"t": {"a": "INT64", "b": "INT64", "s": "STRING"}},
    });
    for (k, x) in extra.as_object().unwrap() {
        v[k] = x.clone();
    }
    format::parse_checked(&v.to_string(), "smoke").unwrap_or_else(|e| panic!("{e}"))
}

fn load_err(left: &str, right: &str, extra: Json) -> String {
    let mut v = json!({
        "id": "t", "family": "f", "split": "development", "notes": "n",
        "left_sql": left, "right_sql": right,
        "expected": "equivalent", "weakest_mode": "contracts",
        "schema": {"t": {"a": "INT64"}},
    });
    for (k, x) in extra.as_object().unwrap() {
        v[k] = x.clone();
    }
    format::parse_checked(&v.to_string(), "smoke").expect_err("the case must not load")
}

struct Stub<F: Fn(&ModeInput) -> EquivalenceResult>(F);

impl<F: Fn(&ModeInput) -> EquivalenceResult> Prover for Stub<F> {
    fn prove(&self, input: &ModeInput) -> EquivalenceResult {
        (self.0)(input)
    }
}

fn proven(assumptions: &[&str]) -> EquivalenceResult {
    let mut r = EquivalenceResult::unknown("proved");
    r.status = EquivalenceStatus::Proven;
    r.assumptions = assumptions.iter().map(|a| a.to_string()).collect();
    r
}

fn refuted(counterexample: Option<Counterexample>) -> EquivalenceResult {
    let mut r = EquivalenceResult::unknown("refuted");
    r.status = EquivalenceStatus::NotEquivalent;
    r.counterexample = counterexample;
    r
}

/// Every mode of a case, scored and attributed.
fn suite(case: &Case, prover: &dyn Prover) -> Vec<Record> {
    let mut records: Vec<Record> = Mode::ALL
        .iter()
        .map(|m| score_classify(case, *m, &run(prover, case, *m)))
        .collect();
    attribute(&mut records);
    records
}

/// The runs a mode could take: `contracts` is unsupported for a case that states no contract.
fn supported(records: Vec<Record>) -> Vec<Record> {
    records
        .into_iter()
        .filter(|r| !matches!(r.outcome, Outcome::Unsupported(_)))
        .collect()
}

fn at(records: &[Record], mode: Mode) -> &Record {
    records.iter().find(|r| r.mode == mode).unwrap()
}

fn proof_in_sql_mode(case: &Case, assumptions: &[&str]) -> Record {
    let p = Stub(|_: &ModeInput| proven(assumptions));
    score_classify(case, Mode::Sql, &run(&p, case, Mode::Sql))
}

type Rows<'a> = Vec<Vec<(&'a str, Value)>>;

fn counterexample(tables: Vec<(&str, Vec<&str>, Rows)>) -> Counterexample {
    let mut out = Counterexample {
        tables: IndexMap::new(),
        columns: IndexMap::new(),
        left_rows: Vec::new(),
        right_rows: Vec::new(),
        description: String::new(),
    };
    for (name, columns, rows) in tables {
        out.columns
            .insert(name.into(), columns.iter().map(|c| c.to_string()).collect());
        out.tables.insert(
            name.into(),
            rows.into_iter()
                .map(|row| {
                    row.into_iter()
                        .map(|(c, v)| (c.to_string(), v))
                        .collect::<IndexMap<_, _>>()
                })
                .collect(),
        );
    }
    out
}

fn one_row(columns: Vec<&str>, cells: Vec<(&str, Value)>) -> Counterexample {
    counterexample(vec![("t", columns, vec![cells])])
}

fn plus_one() -> Case {
    case(
        "SELECT a FROM t",
        "SELECT a + 1 AS a FROM t",
        "different",
        "sql",
        json!({}),
    )
}

fn schema_input(case: &Case) -> ModeInput {
    modes::input(case, Mode::Schema).unwrap()
}

// ----------------------------------------------------------------------------- identity case

#[test]
fn identity_keeps_the_case_of_names_and_literals() {
    let identity = |l: &str, r: &str| case(l, r, "equivalent", "sql", json!({})).identity;
    assert!(identity("SELECT a FROM t", "SELECT   a\n  FROM t"));
    // a literal or a name that differs only by case is a different query, never an identity pair
    assert!(!identity(
        "SELECT a FROM t WHERE s = 'A'",
        "SELECT a FROM t WHERE s = 'a'"
    ));
    assert!(!identity(
        "SELECT Name AS n FROM t",
        "SELECT name AS n FROM t"
    ));
    assert!(!identity("SELECT a AS X FROM t", "SELECT a AS x FROM t"));
    // whitespace inside a literal is part of it
    assert!(!identity("SELECT 'a  b' AS x", "SELECT 'a b' AS x"));
    assert!(identity("SELECT 'a  b' AS x", "SELECT   'a  b'   AS x"));
}

#[test]
fn an_identity_pair_is_left_out_of_substantive_coverage_but_a_case_only_pair_is_not() {
    let same = case(
        "SELECT a FROM t",
        "SELECT a  FROM t",
        "equivalent",
        "sql",
        json!({}),
    );
    let literal = case(
        "SELECT a FROM t WHERE s = 'A'",
        "SELECT a FROM t WHERE s = 'a'",
        "different",
        "sql",
        json!({}),
    );
    let p = Stub(|_: &ModeInput| EquivalenceResult::unknown("none"));
    let mut records = suite(&same, &p);
    records.extend(suite(&literal, &p));
    let text = report::summary(&records);
    assert!(text.contains("4 identity runs excluded"), "{text}");
    // the case-only pair is counted: one expected-different case per mode
    assert!(text.contains("refuted 0/1 expected-different"), "{text}");
}

// ------------------------------------------------------------------- assumptions and credit

#[test]
fn only_the_errors_scope_and_supplied_names_pass_as_harmless() {
    let none: Vec<String> = Vec::new();
    assert_eq!(classify(ERRORS_ASSUMPTION, &none), Basis::Scope);
    assert_eq!(
        classify(
            "shop.orders has exactly its declared columns (declared)",
            &none
        ),
        Basis::Schema
    );
    assert_eq!(
        classify("a and b have the same INT64 type (declared)", &none),
        Basis::Schema
    );
    // a NOT NULL fact is a contract even though its text ends in "(declared)"
    assert_eq!(
        classify("shop.orders.order_id is NOT NULL (declared)", &none),
        Basis::Declared
    );
    assert_eq!(classify(DECLARED_FACTS_NOTE, &none), Basis::Declared);
    assert_eq!(
        classify("(order_id) is unique in orders (declared key)", &none),
        Basis::Declared
    );
    assert_eq!(
        classify("o(c) references p(k) (declared foreign key)", &none),
        Basis::Declared
    );
    assert_eq!(
        classify("orders.amount holds INT64 values (declared type)", &none),
        Basis::Schema
    );
    for (text, kind) in [
        (NAN_ASSUMPTION, "nan"),
        (SAME_TIE_BREAKING_ASSUMPTION, "tie"),
        (ROUTINE_ASSUMPTION, "routine"),
        (EXACT_ARITHMETIC_ASSUMPTION, "arithmetic"),
        (OPERAND_ASSUMPTION, "arithmetic"),
        (ORDER_ASSUMPTION, "arithmetic"),
        (
            "NUMERIC and BIGNUMERIC operations are assumed to have no rounding or overflow",
            "arithmetic",
        ),
        (USING_ASSUMPTION, "resolution"),
        (QUALIFIED_ASSUMPTION, "resolution"),
    ] {
        assert_eq!(classify(text, &none), Basis::External(kind), "{text}");
        assert!(classify(text, &none).is_open());
    }
    // a text nobody has read is a premise, whatever words it contains
    for text in [
        "something new (declared)",
        "no runtime error can happen",
        "the proof is deterministic",
        "values are the same value",
    ] {
        assert_eq!(classify(text, &none), Basis::Unknown, "{text}");
    }
    // a discharge matches the exact text only
    let discharged = vec![NAN_ASSUMPTION.to_string()];
    assert_eq!(classify(NAN_ASSUMPTION, &discharged), Basis::Discharged);
    assert_eq!(
        classify(&NAN_ASSUMPTION.to_uppercase(), &discharged),
        Basis::Unknown
    );
    assert_eq!(
        classify(ROUTINE_ASSUMPTION, &discharged),
        Basis::External("routine")
    );
}

fn pair() -> Case {
    case(
        "SELECT a FROM t",
        "SELECT a FROM t WHERE 1 = 1",
        "equivalent",
        "sql",
        json!({}),
    )
}

#[test]
fn a_proof_that_lists_only_the_errors_scope_is_credited_and_scoped() {
    let r = proof_in_sql_mode(&pair(), &[ERRORS_ASSUMPTION]);
    assert_eq!(r.outcome, Outcome::Proved);
    assert_eq!(r.credit, Credit::Credited);
    assert_eq!(r.analyst_outcome, "scoped");
    assert_eq!(r.scope, "successful_results");
    assert_eq!(r.evidence_mode, Some(EvidenceMode::SqlOnly));
    assert!(r.credited_proof());
    assert_eq!(r.credited_class(), Some("proved"));
}

#[test]
fn an_unknown_or_external_assumption_keeps_a_proof_conditional_and_uncredited() {
    for text in [
        NAN_ASSUMPTION,
        SAME_TIE_BREAKING_ASSUMPTION,
        ROUTINE_ASSUMPTION,
        EXACT_ARITHMETIC_ASSUMPTION,
        OPERAND_ASSUMPTION,
        ORDER_ASSUMPTION,
        USING_ASSUMPTION,
        "an assumption this harness has never read",
    ] {
        let r = proof_in_sql_mode(&pair(), &[ERRORS_ASSUMPTION, text]);
        // what the prover answered is still a proof of the case, so the legacy floor holds
        assert_eq!(r.outcome, Outcome::Proved, "{text}");
        assert!(
            matches!(r.credit, Credit::Conditional(_)),
            "{text}: {:?}",
            r.credit
        );
        assert_eq!(r.analyst_outcome, "conditional", "{text}");
        assert_eq!(r.open_assumptions, vec![text.to_string()]);
        assert!(!r.credited_proof(), "{text}");
        assert_eq!(r.credited_class(), None);
        // the scope is a property of the theorem, apart from what the proof rests on
        assert_eq!(r.scope, "successful_results", "{text}");
        assert!(r.assumption_sources.contains("scope"));
        assert!(r.assumption_sources.contains("no_declared_facts"));
    }
}

#[test]
fn a_proof_that_does_not_state_its_scope_is_not_scoped() {
    let r = proof_in_sql_mode(&pair(), &[]);
    assert_eq!(r.outcome, Outcome::Proved);
    assert!(matches!(r.credit, Credit::Conditional(_)));
    assert_eq!(r.scope, "none");
    assert_eq!(r.analyst_outcome, "conditional");
}

#[test]
fn a_discharged_assumption_is_an_authorized_premise_not_an_assertion_free_proof() {
    let c = case(
        "SELECT a FROM t",
        "SELECT a FROM t WHERE 1 = 1",
        "equivalent",
        "sql",
        json!({"x_discharged_assumptions": [NAN_ASSUMPTION]}),
    );
    let r = proof_in_sql_mode(&c, &[ERRORS_ASSUMPTION, NAN_ASSUMPTION]);
    assert!(r.open_assumptions.is_empty());
    assert!(r.assumption_sources.contains("discharged"));
    assert_eq!(r.evidence_mode, Some(EvidenceMode::AuthorizedAssumptions));
    assert!(matches!(r.credit, Credit::Conditional(_)));
    assert_eq!(r.analyst_outcome, "conditional");
    // another assumption in the same proof is still open
    let r = proof_in_sql_mode(&c, &[ERRORS_ASSUMPTION, NAN_ASSUMPTION, ROUTINE_ASSUMPTION]);
    assert_eq!(r.open_assumptions, vec![ROUTINE_ASSUMPTION.to_string()]);
    assert!(load_err(
        "SELECT a FROM t",
        "SELECT a FROM t",
        json!({"x_discharged_assumptions": [" "]})
    )
    .contains("empty assumption"));
}

#[test]
fn the_raw_floor_keeps_what_the_credited_metrics_do_not_count() {
    let c = pair();
    let p = Stub(|_: &ModeInput| proven(&[ERRORS_ASSUMPTION, NAN_ASSUMPTION]));
    let records = supported(suite(&c, &p));
    assert!(records.iter().all(|r| r.outcome == Outcome::Proved));
    let raw = report::proposed_floor(&records);
    assert_eq!(raw["t"].len(), 3, "every raw proof stays protected");
    assert!(report::proposed_credited_floor(&records).is_empty());
    // the ledger says why, per pair
    let ledger = report::proposed_ledger(&records, &raw);
    assert_eq!(ledger["t"].len(), 3);
    assert!(ledger["t"]["sql"].contains("undischarged"), "{ledger:?}");
    // a raw floor that still holds does not hide the missing credit
    assert!(report::failures(&records, &raw).is_empty());
    let credited_was: report::Floor =
        serde_json::from_value(json!({"t": {"sql": "proved"}})).unwrap();
    let lost = report::credited_failures(&records, &credited_was);
    assert_eq!(lost.len(), 1, "{lost:?}");
    assert!(lost[0].starts_with("LOST-CREDIT t [sql]"), "{lost:?}");
}

#[test]
fn the_migration_is_explicit_every_raw_pair_is_credited_or_explained() {
    let c = pair();
    let p = Stub(|_: &ModeInput| proven(&[ERRORS_ASSUMPTION, NAN_ASSUMPTION]));
    let records = supported(suite(&c, &p));
    let raw = report::proposed_floor(&records);
    let empty = report::Floor::new();
    let none = report::Ledger::new();
    // nothing credited and nothing explained: three silent demotions
    let problems = report::migration_problems(&records, &raw, &empty, &none);
    assert_eq!(problems.len(), 3, "{problems:?}");
    assert!(problems.iter().all(|p| p.starts_with("UNLEDGERED ")));
    // the proposed ledger closes it
    let ledger = report::proposed_ledger(&records, &raw);
    assert!(report::migration_problems(&records, &raw, &empty, &ledger).is_empty());
    // a ledger line for a pair that is credited now is stale
    let credited_records = supported(suite(
        &c,
        &Stub(|_: &ModeInput| proven(&[ERRORS_ASSUMPTION])),
    ));
    let good = report::proposed_credited_floor(&credited_records);
    let problems = report::migration_problems(&credited_records, &raw, &good, &ledger);
    assert!(
        problems.iter().any(|p| p.starts_with("AMBIGUOUS ")),
        "{problems:?}"
    );
    let problems = report::migration_problems(&credited_records, &raw, &empty, &ledger);
    assert!(
        problems.iter().any(|p| p.starts_with("PROMOTE ")),
        "{problems:?}"
    );
    // credited without being protected raw, and a ledger line for nothing
    let problems = report::migration_problems(&records, &empty, &good, &ledger);
    assert!(
        problems.iter().any(|p| p.starts_with("CREDITED-NOT-RAW ")),
        "{problems:?}"
    );
    assert!(
        problems.iter().any(|p| p.starts_with("STALE ")),
        "{problems:?}"
    );
    // a ledger line with no reason does not parse
    assert!(report::parse_ledger(r#"{"t": {"sql": " "}}"#).is_err());
    assert!(report::parse_ledger(r#"{"t": {"nope": "why"}}"#).is_err());
}

#[test]
fn the_summary_and_report_keep_raw_and_credited_metrics_apart() {
    let c = pair();
    let records = suite(
        &c,
        &Stub(|_: &ModeInput| proven(&[ERRORS_ASSUMPTION, NAN_ASSUMPTION])),
    );
    let text = report::summary(&records);
    assert!(
        text.contains("raw (legacy floor): proved 1/1 expected-equivalent"),
        "{text}"
    );
    assert!(text.contains("credited: proved 0/1"), "{text}");
    assert!(text.contains("1 proof(s) conditional"), "{text}");
    let json = report::to_json(&records);
    assert_eq!(json["format"], "kumosql-four-mode-report-2");
    let run = &json["runs"][0];
    assert_eq!(run["outcome"], "proved");
    assert_eq!(run["credit"], "conditional");
    assert_eq!(run["analyst_outcome"], "conditional");
    assert_eq!(run["scope"], "successful_results");
    assert_eq!(run["evidence_mode"], "sql_only");
    assert_eq!(run["open_assumptions"], json!([NAN_ASSUMPTION]));
    assert!(run["credit_reason"]
        .as_str()
        .unwrap()
        .contains("undischarged"));
}

// ------------------------------------------------------------------------------ evidence mode

fn model_case() -> Case {
    case(
        "SELECT d.cid AS cid FROM analytics.dim AS d",
        "SELECT cid FROM analytics.dim",
        "equivalent",
        "sql",
        json!({
            "schema": {"shop.customers": {"cid": "INT64"}, "analytics.dim": {"cid": "INT64"}},
            "project_models": {"analytics.dim": "SELECT cid FROM shop.customers GROUP BY cid"},
            "contracts": [{"kind": "not_null", "table": "shop.customers", "columns": ["cid"]}],
        }),
    )
}

/// A prover that proves from `min` on, and lists the declared-facts note once it was given facts.
fn proves_from(min: Mode) -> impl Prover {
    Stub(move |i: &ModeInput| {
        if i.mode < min {
            EquivalenceResult::unknown("no proof")
        } else if i.mode == Mode::Contracts {
            proven(&[ERRORS_ASSUMPTION, DECLARED_FACTS_NOTE])
        } else {
            proven(&[ERRORS_ASSUMPTION])
        }
    })
}

fn evidence(records: &[Record]) -> Vec<(Option<EvidenceMode>, Option<Mode>, &'static str)> {
    records
        .iter()
        .filter(|r| r.outcome == Outcome::Proved)
        .map(|r| (r.evidence_mode, r.inherited_from, r.credit.class()))
        .collect()
}

#[test]
fn an_inherited_schema_only_proof_is_never_labeled_upstream_derived() {
    let c = model_case();
    assert!(!modes::input(&c, Mode::Project)
        .unwrap()
        .inlined_models
        .is_empty());
    let records = suite(&c, &proves_from(Mode::Schema));
    // the project run inlines the model, but the pair was already proven from names and types
    assert_eq!(
        evidence(&records),
        vec![
            (Some(EvidenceMode::NamesAndTypes), None, "credited"),
            (
                Some(EvidenceMode::NamesAndTypes),
                Some(Mode::Schema),
                "credited"
            ),
            // the contracts run lists the declared-facts note, which the pair did not need
            (
                Some(EvidenceMode::NamesAndTypes),
                Some(Mode::Schema),
                "credited"
            ),
        ]
    );
    assert!(records
        .iter()
        .all(|r| r.evidence_mode != Some(EvidenceMode::UpstreamDerived)));
}

#[test]
fn upstream_evidence_needs_a_model_actually_read_and_a_proof_no_weaker_mode_reached() {
    let c = model_case();
    let records = suite(&c, &proves_from(Mode::Project));
    assert_eq!(
        evidence(&records),
        vec![
            (Some(EvidenceMode::UpstreamDerived), None, "credited"),
            (
                Some(EvidenceMode::UpstreamDerived),
                Some(Mode::Project),
                "credited"
            ),
        ]
    );
    // a project run that inlines no model has no upstream evidence at all
    let plain = pair();
    let records = suite(&plain, &proves_from(Mode::Project));
    assert!(modes::input(&plain, Mode::Project)
        .unwrap()
        .inlined_models
        .is_empty());
    assert_eq!(
        at(&records, Mode::Project).evidence_mode,
        Some(EvidenceMode::NamesAndTypes)
    );
}

#[test]
fn a_proof_only_the_fourth_mode_reaches_rests_on_authorized_premises() {
    let c = model_case();
    let records = suite(&c, &proves_from(Mode::Contracts));
    let r = at(&records, Mode::Contracts);
    assert_eq!(r.evidence_mode, Some(EvidenceMode::AuthorizedAssumptions));
    assert_eq!(r.inherited_from, None);
    assert!(matches!(r.credit, Credit::Conditional(_)));
    assert_eq!(r.analyst_outcome, "conditional");
    assert!(r.assumption_sources.contains("declared_facts"));
    // the weaker modes' answers are not touched
    assert_eq!(
        at(&records, Mode::Sql).evidence_mode,
        Some(EvidenceMode::SqlOnly)
    );
    assert!(!at(&records, Mode::Project).credited_proof());
}

#[test]
fn a_sql_only_proof_is_sql_only_evidence_in_every_stronger_mode() {
    let records = suite(&model_case(), &proves_from(Mode::Sql));
    for r in &records {
        assert_eq!(
            r.evidence_mode,
            Some(EvidenceMode::SqlOnly),
            "{}",
            r.mode.name()
        );
        assert_eq!(r.credit, Credit::Credited);
    }
    assert_eq!(records[0].inherited_from, None);
    assert!(records[1..]
        .iter()
        .all(|r| r.inherited_from == Some(Mode::Sql)));
}

#[test]
fn an_inherited_proof_that_adds_an_open_premise_stays_conditional() {
    let c = model_case();
    let p = Stub(|i: &ModeInput| {
        if i.mode == Mode::Contracts {
            proven(&[ERRORS_ASSUMPTION, ROUTINE_ASSUMPTION])
        } else {
            proven(&[ERRORS_ASSUMPTION])
        }
    });
    let records = suite(&c, &p);
    assert_eq!(at(&records, Mode::Sql).credit, Credit::Credited);
    let r = at(&records, Mode::Contracts);
    assert_eq!(r.evidence_mode, Some(EvidenceMode::SqlOnly));
    assert!(matches!(r.credit, Credit::Conditional(_)), "{:?}", r.credit);
}

// -------------------------------------------------------------------- structural refutations

fn refute_all(case: &Case) -> Vec<Record> {
    supported(suite(case, &Stub(|_: &ModeInput| refuted(None))))
}

#[test]
fn a_structural_refutation_is_credited_only_when_the_text_shows_the_shapes_differ() {
    let arity = case(
        "SELECT a, b FROM t",
        "SELECT a FROM t",
        "different",
        "sql",
        json!({}),
    );
    for r in refute_all(&arity) {
        assert!(
            matches!(r.witness, Witness::Structural(_)),
            "{:?}",
            r.witness
        );
        assert_eq!(r.outcome, Outcome::Refuted);
        assert_eq!(r.credit, Credit::Credited);
        assert_eq!(r.analyst_outcome, "witnessed_difference");
        assert!(r.credited_refutation());
    }
    let names = case(
        "SELECT a AS x FROM t",
        "SELECT a AS y FROM t",
        "different",
        "sql",
        json!({}),
    );
    assert!(refute_all(&names)
        .iter()
        .all(|r| matches!(r.witness, Witness::Structural(_)) && r.credited_refutation()));
}

#[test]
fn a_refutation_with_no_counterexample_and_agreeing_shapes_is_unsupported_not_checked() {
    let same_shape = case(
        "SELECT a FROM t WHERE a > 1",
        "SELECT a FROM t WHERE a > 2",
        "different",
        "sql",
        json!({}),
    );
    for r in refute_all(&same_shape) {
        // raw: the prover said different and the case is different
        assert_eq!(r.outcome, Outcome::Refuted);
        assert!(
            matches!(r.witness, Witness::Unsupported(_)),
            "{:?}",
            r.witness
        );
        assert!(!r.witness.is_checked());
        assert!(matches!(r.credit, Credit::Unchecked(_)));
        assert_eq!(r.analyst_outcome, "unresolved");
        assert!(!r.credited_refutation());
        assert_eq!(r.credited_class(), None);
    }
    // names that differ only by case are not shape evidence either: an unaliased name may not be
    // the case the table declares
    let case_only = case(
        "SELECT a AS X FROM t",
        "SELECT a AS x FROM t WHERE a > 5",
        "different",
        "sql",
        json!({}),
    );
    let r = &refute_all(&case_only)[0];
    assert!(
        matches!(r.witness, Witness::Unsupported(_)),
        "{:?}",
        r.witness
    );
    // a side that does not parse, or one that reads a star, shows nothing
    for (l, rr) in [
        ("SELEC a FROM t", "SELECT a FROM t"),
        ("SELECT * FROM t", "SELECT a FROM t"),
    ] {
        let c = case(l, rr, "different", "sql", json!({}));
        let r = &refute_all(&c)[0];
        assert!(
            matches!(r.witness, Witness::Unsupported(_)),
            "{l}: {:?}",
            r.witness
        );
    }
}

#[test]
fn closed_queries_are_evaluated_and_agreement_refutes_the_refutation() {
    let differs = case(
        "SELECT 1 AS a",
        "SELECT 2 AS a",
        "different",
        "sql",
        json!({}),
    );
    assert!(refute_all(&differs)
        .iter()
        .all(|r| r.witness == Witness::Confirmed && r.credited_refutation()));
    let agrees = case(
        "SELECT 1 AS a",
        "SELECT 3 - 2 AS a",
        "different",
        "sql",
        json!({}),
    );
    for r in refute_all(&agrees) {
        assert!(matches!(r.witness, Witness::Failed(_)), "{:?}", r.witness);
        assert!(matches!(r.outcome, Outcome::Wrong(_)), "{:?}", r.outcome);
    }
}

#[test]
fn a_witness_the_evaluator_cannot_run_is_reported_apart_and_never_checked() {
    let windowed = case(
        "SELECT ROW_NUMBER() OVER (ORDER BY a) AS n FROM t",
        "SELECT 1 AS n FROM t",
        "different",
        "sql",
        json!({}),
    );
    let cex = one_row(
        vec!["a", "b", "s"],
        vec![
            ("a", Value::Int(1)),
            ("b", Value::Int(2)),
            ("s", Value::Str("x".into())),
        ],
    );
    let p = Stub(move |_: &ModeInput| refuted(Some(cex.clone())));
    let r = score_classify(&windowed, Mode::Schema, &run(&p, &windowed, Mode::Schema));
    assert!(
        matches!(r.witness, Witness::Unevaluable(_)),
        "{:?}",
        r.witness
    );
    assert_eq!(r.outcome, Outcome::Refuted);
    assert!(matches!(r.credit, Credit::Unchecked(_)));
    assert!(!r.credited_refutation());
    assert_eq!(r.analyst_outcome, "unresolved");
    // a timestamp column has no evaluator value: unsupported, and DATE granularity is not TIMESTAMP's
    let ts = case(
        "SELECT ts FROM t",
        "SELECT ts + INTERVAL 1 HOUR AS ts FROM t",
        "different",
        "sql",
        json!({"schema": {"t": {"ts": "TIMESTAMP"}}}),
    );
    let cex = one_row(vec!["ts"], vec![("ts", Value::Date(10))]);
    let p = Stub(move |_: &ModeInput| refuted(Some(cex.clone())));
    let r = score_classify(&ts, Mode::Schema, &run(&p, &ts, Mode::Schema));
    assert!(
        matches!(r.witness, Witness::Unsupported(_)),
        "{:?}",
        r.witness
    );
    assert!(!r.credited_refutation());
    // the summary reports the two kinds separately from the checked ones
    let text = report::summary(&[r]);
    assert!(
        text.contains("1 refutation(s) unchecked (0 not evaluable, 1 unsupported)"),
        "{text}"
    );
}

// --------------------------------------------------------------- counterexamples fail closed

#[test]
fn a_counterexample_that_checks_is_confirmed() {
    let c = plus_one();
    let cex = one_row(
        vec!["a", "b", "s"],
        vec![("a", Value::Int(1)), ("b", Value::Null), ("s", Value::Null)],
    );
    assert_eq!(recheck(&c, &schema_input(&c), &cex), Witness::Confirmed);
    // an integer fits a FLOAT64 column
    let f = case(
        "SELECT a FROM t",
        "SELECT a + 1 AS a FROM t",
        "different",
        "sql",
        json!({"schema": {"t": {"a": "FLOAT64"}}}),
    );
    let cex = one_row(vec!["a"], vec![("a", Value::Int(1))]);
    assert_eq!(recheck(&f, &schema_input(&f), &cex), Witness::Confirmed);
}

#[test]
fn a_missing_cell_is_never_read_as_null() {
    let c = plus_one();
    let cex = one_row(vec!["a", "b", "s"], vec![("a", Value::Int(1))]);
    let Witness::Failed(why) = recheck(&c, &schema_input(&c), &cex) else {
        panic!("a missing cell must fail the counterexample");
    };
    assert!(why.contains("missing cell"), "{why}");
    let extra = one_row(
        vec!["a", "b", "s"],
        vec![
            ("a", Value::Int(1)),
            ("b", Value::Null),
            ("s", Value::Null),
            ("z", Value::Null),
        ],
    );
    assert!(matches!(
        recheck(&c, &schema_input(&c), &extra),
        Witness::Failed(_)
    ));
    // rows of a table that lists no columns
    let mut stray = one_row(
        vec!["a", "b", "s"],
        vec![("a", Value::Int(1)), ("b", Value::Null), ("s", Value::Null)],
    );
    stray.tables.insert("u".into(), vec![IndexMap::new()]);
    assert!(matches!(
        recheck(&c, &schema_input(&c), &stray),
        Witness::Failed(_)
    ));
    // and the run that scores it is wrong, not credited
    let p = Stub(move |_: &ModeInput| {
        refuted(Some(one_row(
            vec!["a", "b", "s"],
            vec![("a", Value::Int(1))],
        )))
    });
    let r = score_classify(&c, Mode::Schema, &run(&p, &c, Mode::Schema));
    assert!(matches!(r.outcome, Outcome::Wrong(_)), "{:?}", r.outcome);
    assert!(!r.credited_refutation());
}

#[test]
fn incompatible_types_fail_the_counterexample() {
    let c = plus_one();
    for bad in [
        ("a", Value::Str("1".into())),
        ("a", Value::Bool(true)),
        ("a", Value::Float(1.5)),
        ("s", Value::Int(1)),
    ] {
        let cells = vec![("a", Value::Int(1)), ("b", Value::Null), ("s", Value::Null)]
            .into_iter()
            .map(|(k, v)| if k == bad.0 { bad.clone() } else { (k, v) })
            .collect();
        let cex = one_row(vec!["a", "b", "s"], cells);
        let Witness::Failed(why) = recheck(&c, &schema_input(&c), &cex) else {
            panic!("{bad:?} fits no declared type");
        };
        assert!(why.contains(bad.1.type_name()), "{why}");
    }
    // without a schema nothing declares a type, so nothing is judged
    let sql = modes::input(&c, Mode::Sql).unwrap();
    let cex = one_row(vec!["a"], vec![("a", Value::Int(1))]);
    assert_eq!(recheck(&c, &sql, &cex), Witness::Confirmed);
}

#[test]
fn case_distinct_tables_keep_their_own_rows_in_every_mode() {
    let c = case(
        "SELECT a FROM t",
        "SELECT a FROM T",
        "different",
        "sql",
        json!({
            "schema": {"t": {"a": "INT64"}, "T": {"a": "STRING"}},
            "contracts": [{"kind": "not_null", "table": "T", "columns": ["A"]}]
        }),
    );
    let cex = counterexample(vec![
        ("t", vec!["a"], vec![vec![("a", Value::Null)]]),
        ("T", vec!["a"], vec![vec![("a", Value::Str("x".into()))]]),
    ]);
    for mode in Mode::ALL {
        let input = modes::input(&c, mode).unwrap();
        assert_eq!(recheck(&c, &input, &cex), Witness::Confirmed, "{mode:?}");
        if let Some(schema) = input.schema {
            assert_eq!(schema.table("T").unwrap().type_of("a"), Some("STRING"));
            assert_eq!(schema.table("t").unwrap().type_of("a"), Some("INT64"));
            assert!(schema.table("t").unwrap().not_null.is_empty());
            assert_eq!(
                schema.table("T").unwrap().not_null.len(),
                usize::from(mode == Mode::Contracts)
            );
        }
    }
    let duplicate = counterexample(vec![
        ("t", vec!["a"], vec![vec![("a", Value::Int(1))]]),
        ("`t`", vec!["a"], vec![vec![("a", Value::Int(7))]]),
    ]);
    assert!(matches!(
        recheck(&c, &schema_input(&c), &duplicate),
        Witness::Failed(why) if why.contains("duplicate table key")
    ));
    let mut bad = cex;
    bad.tables["T"][0]["a"] = Value::Int(1);
    assert!(matches!(
        recheck(&c, &schema_input(&c), &bad),
        Witness::Failed(_)
    ));
    let columns = counterexample(vec![(
        "t",
        vec!["a", "A"],
        vec![vec![("a", Value::Int(1)), ("A", Value::Int(2))]],
    )]);
    assert!(matches!(
        recheck(&c, &schema_input(&c), &columns),
        Witness::Failed(_)
    ));
    assert!(build_database(vec![
        ("shop.Orders", vec!["a".to_string()], vec![]),
        ("`shop.Orders`", vec!["a".to_string()], vec![]),
    ])
    .unwrap_err()
    .contains("duplicate"));
    assert!(build_database(vec![(
        "t",
        vec!["a".to_string()],
        vec![vec![Value::Null, Value::Null]]
    )])
    .is_err());
}

fn fk_case() -> Case {
    case(
        "SELECT order_id FROM orders",
        "SELECT o.order_id AS order_id FROM orders AS o",
        "equivalent",
        "contracts",
        json!({
            "schema": {
                "orders": {"order_id": "INT64", "customer_id": "INT64"},
                "customers": {"customer_id": "INT64"}
            },
            "x_contracts": {"foreign_keys": {"orders": [
                {"columns": ["customer_id"], "parent": "customers", "parent_columns": ["customer_id"]}
            ]}},
        }),
    )
}

fn orders(rows: Vec<Vec<Value>>) -> (&'static str, Vec<String>, Vec<Vec<Value>>) {
    (
        "orders",
        vec!["order_id".into(), "customer_id".into()],
        rows,
    )
}

fn customers(rows: Vec<Vec<Value>>) -> (&'static str, Vec<String>, Vec<Vec<Value>>) {
    ("customers", vec!["customer_id".into()], rows)
}

#[test]
fn a_missing_foreign_key_parent_breaks_the_contract_when_a_child_row_needs_one() {
    let c = fk_case();
    let child = vec![vec![Value::Int(1), Value::Int(5)]];
    // no parent table at all: the child row is orphaned
    let db = build_database(vec![orders(child.clone())]).unwrap();
    assert!(
        contract_check(&c, &db).is_broken(),
        "{:?}",
        contract_check(&c, &db)
    );
    // an empty parent table is the same
    let db = build_database(vec![orders(child.clone()), customers(vec![])]).unwrap();
    assert!(contract_check(&c, &db).is_broken());
    // a NULL foreign key needs no parent, and neither does a table with no rows
    let db = build_database(vec![orders(vec![vec![Value::Int(1), Value::Null]])]).unwrap();
    assert_eq!(contract_check(&c, &db), ContractCheck::Holds);
    let db = build_database(vec![orders(vec![])]).unwrap();
    assert_eq!(contract_check(&c, &db), ContractCheck::Holds);
    // a parent that holds the key
    let db = build_database(vec![orders(child), customers(vec![vec![Value::Int(5)]])]).unwrap();
    assert_eq!(contract_check(&c, &db), ContractCheck::Holds);
}

#[test]
fn foreign_keys_use_the_complete_schema_even_for_sparse_witnesses() {
    let mut c = fk_case();
    let columns = c.schema["customers"].clone();
    c.schema.insert("shop.customers".into(), columns.clone());
    c.schema.insert("Customers".into(), columns.clone());
    let child = orders(vec![vec![Value::Int(1), Value::Int(5)]]);
    let parent = |name| (name, vec!["customer_id".into()], vec![vec![Value::Int(5)]]);
    for other in ["shop.customers", "Customers"] {
        let db = build_database(vec![child.clone(), parent(other)]).unwrap();
        assert!(contract_check(&c, &db).is_broken(), "{other}");
    }
    let db = build_database(vec![child.clone(), parent("customers")]).unwrap();
    c.contracts.foreign_keys["orders"][0].parent = "shop.customers".into();
    assert!(contract_check(&c, &db).is_broken());
    c.schema.shift_remove("customers");
    assert_eq!(contract_check(&c, &db), ContractCheck::Holds);
    c.schema.insert("other.customers".into(), columns);
    assert!(matches!(
        contract_check(&c, &db),
        ContractCheck::Unresolved(_)
    ));
    let db = build_database(vec![child, parent("shop.customers")]).unwrap();
    assert_eq!(contract_check(&c, &db), ContractCheck::Holds);
}

#[test]
fn witness_references_resolve_before_type_checking_or_evaluation() {
    let c = case(
        "SELECT a FROM shop.t",
        "SELECT a FROM other.t",
        "different",
        "schema",
        json!({"schema": {"shop.t":{"a":"INT64"}, "other.t":{"a":"INT64"}}}),
    );
    let input = schema_input(&c);
    let rows = |name| counterexample(vec![(name, vec!["a"], vec![vec![("a", Value::Int(1))]])]);
    assert!(
        matches!(recheck(&c, &input, &rows("t")), Witness::Failed(why) if why.contains("ambiguous"))
    );
    assert_eq!(recheck(&c, &input, &rows("shop.t")), Witness::Confirmed);
    let c = case(
        "SELECT a FROM t",
        "SELECT a FROM shop.t",
        "equivalent",
        "schema",
        json!({"schema": {"shop.t":{"a":"INT64"}}}),
    );
    let input = schema_input(&c);
    let duplicate = counterexample(vec![
        ("t", vec!["a"], vec![]),
        ("shop.t", vec!["a"], vec![]),
    ]);
    assert!(
        matches!(recheck(&c, &input, &duplicate), Witness::Failed(why) if why.contains("duplicate"))
    );
    let invalid = one_row(vec!["a"], vec![("a", Value::Str("x".into()))]);
    assert!(matches!(recheck(&c, &input, &invalid), Witness::Failed(why) if why.contains("INT64")));
}

#[test]
fn a_contract_the_database_cannot_resolve_is_unresolved_never_kept() {
    let c = fk_case();
    let child = vec![vec![Value::Int(1), Value::Int(5)]];
    // Neither qualified name supplies the exact declared parent.
    let db = build_database(vec![
        orders(child.clone()),
        (
            "a.customers",
            vec!["customer_id".into()],
            vec![vec![Value::Int(5)]],
        ),
        (
            "b.customers",
            vec!["customer_id".into()],
            vec![vec![Value::Int(5)]],
        ),
    ])
    .unwrap();
    assert!(contract_check(&c, &db).is_broken());
    // the parent lacks the key column
    let db = build_database(vec![
        orders(child.clone()),
        ("customers", vec!["other".into()], vec![vec![Value::Int(5)]]),
    ])
    .unwrap();
    assert!(matches!(
        contract_check(&c, &db),
        ContractCheck::Unresolved(_)
    ));
    // the child lacks the foreign-key column
    let db = build_database(vec![(
        "orders",
        vec!["order_id".into()],
        vec![vec![Value::Int(1)]],
    )])
    .unwrap();
    assert!(matches!(
        contract_check(&c, &db),
        ContractCheck::Unresolved(_)
    ));
    // a row shorter than its columns is not a row
    let mut db = Database::new();
    db.insert(
        "orders",
        Table {
            columns: vec!["order_id".into(), "customer_id".into()],
            rows: vec![vec![Value::Int(1)]],
        },
    );
    assert!(matches!(
        contract_check(&c, &db),
        ContractCheck::Unresolved(_)
    ));
    // a broken contract is reported before an unresolved one
    let db = build_database(vec![
        orders(child),
        customers(vec![]),
        ("x.customers", vec!["customer_id".into()], vec![]),
    ])
    .unwrap();
    assert!(matches!(
        contract_check(&c, &db),
        ContractCheck::Broken(_) | ContractCheck::Unresolved(_)
    ));
}

#[test]
fn a_counterexample_that_breaks_or_cannot_show_a_contract_is_not_credited() {
    let c = fk_case();
    let broken = counterexample(vec![(
        "orders",
        vec!["order_id", "customer_id"],
        vec![vec![
            ("order_id", Value::Int(1)),
            ("customer_id", Value::Int(5)),
        ]],
    )]);
    let input = modes::input(&c, Mode::Contracts).unwrap();
    let Witness::Failed(why) = recheck(&c, &input, &broken) else {
        panic!("an orphaned child row breaks the foreign key");
    };
    assert!(why.contains("contract"), "{why}");
    let mut unrelated = counterexample(vec![
        (
            "orders",
            vec!["order_id", "customer_id"],
            vec![vec![
                ("order_id", Value::Int(1)),
                ("customer_id", Value::Int(5)),
            ]],
        ),
        (
            "a.customers",
            vec!["customer_id"],
            vec![vec![("customer_id", Value::Int(5))]],
        ),
        (
            "b.customers",
            vec!["customer_id"],
            vec![vec![("customer_id", Value::Int(5))]],
        ),
    ]);
    let r = recheck(&c, &input, &unrelated);
    assert!(
        matches!(&r, Witness::Failed(why) if why.contains("no parent row")),
        "{r:?}"
    );
    assert!(!r.is_checked());
    // A present parent without its key column cannot establish the contract.
    unrelated
        .columns
        .insert("customers".into(), vec!["other".into()]);
    let r = recheck(&c, &input, &unrelated);
    assert!(matches!(r, Witness::Unsupported(_)), "{r:?}");
    assert!(!r.is_checked());
}

// -------------------------------------------------------------------- fixture witnesses

fn witnessed(rows: Json) -> Case {
    case(
        "SELECT a FROM t",
        "SELECT a + 1 AS a FROM t",
        "different",
        "sql",
        json!({
            "schema": {"t": {"a": "INT64", "b": "STRING"}},
            "witness": {"tables": {"t": rows}, "left_bag": [[1]], "right_bag": [[2]]},
        }),
    )
}

fn mismatch(c: &Case) -> String {
    match witness::check(c) {
        Check::Mismatch(why) => why,
        Check::Confirmed => panic!("the witness must not be confirmed"),
        Check::Unevaluable(why) => panic!("unevaluable instead of a mismatch: {why}"),
        Check::Absent => panic!("no witness"),
    }
}

#[test]
fn a_fixture_witness_is_built_strictly() {
    assert!(matches!(
        witness::check(&witnessed(json!([{"a": 1, "b": "x"}]))),
        Check::Confirmed
    ));
    assert!(matches!(
        witness::check(&witnessed(json!([{"a": 1, "b": null}]))),
        Check::Confirmed
    ));
    // a missing cell is a defect, not a NULL
    assert!(mismatch(&witnessed(json!([{"a": 1}]))).contains("no value"));
    // a value of another type is not coerced
    assert!(mismatch(&witnessed(json!([{"a": "1", "b": "x"}]))).contains("incompatible types"));
    assert!(mismatch(&witnessed(json!([{"a": 1, "b": 5}]))).contains("incompatible types"));
    assert!(mismatch(&witnessed(json!([{"a": 1.5, "b": "x"}]))).contains("incompatible types"));
    assert!(mismatch(&witnessed(json!([{"a": true, "b": "x"}]))).contains("incompatible types"));
    // a column repeated under another case is two values for one cell
    assert!(mismatch(&witnessed(json!([{"a": 1, "A": 2, "b": "x"}]))).contains("another case"));
}

#[test]
fn fixture_tables_keep_case_and_reject_duplicate_normalized_keys() {
    let make = |other: &str| {
        case(
            "SELECT a FROM t",
            "SELECT a FROM T",
            "different",
            "sql",
            json!({
                "schema": {"t": {"a": "INT64"}, "T": {"a": "INT64"}},
                "witness": {
                    "tables": {"t": [{"a": 1}], (other): [{"a": 7}]},
                    "left_bag": [[1]], "right_bag": [[7]],
                },
            }),
        )
    };
    assert!(matches!(witness::check(&make("T")), Check::Confirmed));
    assert!(mismatch(&make("`t`")).contains("duplicate"));
}

#[test]
fn nan_and_infinity_are_float_witness_values_and_other_types_are_unrepresentable() {
    let c = case(
        "SELECT x FROM t",
        "SELECT x + 1 AS x FROM t",
        "different",
        "sql",
        json!({
            "schema": {"t": {"x": "FLOAT64"}},
            "witness": {"tables": {"t": [{"x": "NaN"}, {"x": 1.5}]}, "left_bag": [[1.5], ["NaN"]], "right_bag": [[2.5], ["NaN"]]},
        }),
    );
    // the evaluator decides; the cell itself is accepted
    assert!(
        !matches!(witness::check(&c), Check::Mismatch(ref why) if why.contains("incompatible"))
    );
    let ts = case(
        "SELECT ts FROM t",
        "SELECT ts AS ts FROM t WHERE FALSE",
        "different",
        "sql",
        json!({
            "schema": {"t": {"ts": "TIMESTAMP"}},
            "witness": {"tables": {"t": [{"ts": "2020-01-01T00:00:00Z"}]}, "left_bag": [["2020-01-01T00:00:00Z"]], "right_bag": []},
        }),
    );
    assert!(matches!(witness::check(&ts), Check::Unevaluable(_)));
}

// ------------------------------------------------------------------- names and identity

#[test]
fn only_inlining_modes_reject_a_case_collision_in_project_sources() {
    let model = case(
        "SELECT a FROM dim",
        "SELECT a FROM dim",
        "equivalent",
        "sql",
        json!({
            "schema": {"src": {"a": "INT64"}, "dim": {"a": "INT64"}},
            "project_models": {"dim": "SELECT a FROM SRC UNION ALL SELECT a FROM src"},
            "contracts": [{"kind":"not_null", "table":"src", "columns":["a"]}]
        }),
    );
    assert!(model.name_gaps.is_empty());
    assert!(modes::input(&model, Mode::Sql).is_ok());
    assert!(modes::input(&model, Mode::Schema).is_ok());
    for mode in [Mode::Project, Mode::Contracts] {
        assert!(matches!(modes::input(&model, mode), Err(why) if why.contains("collide")));
    }
}

#[test]
fn a_qualified_physical_table_cannot_be_inlined_as_a_shorter_model() {
    let c = case(
        "SELECT a FROM other.dim",
        "SELECT a FROM dim",
        "different",
        "sql",
        json!({
            "schema": {"src":{"a":"INT64"}, "dim":{"a":"INT64"}},
            "project_models": {"dim":"SELECT a FROM src"},
            "contracts": [{"kind":"not_null", "table":"src", "columns":["a"]}]
        }),
    );
    assert!(modes::input(&c, Mode::Schema).is_ok());
    for mode in [Mode::Project, Mode::Contracts] {
        assert!(matches!(modes::input(&c, mode), Err(why) if why.contains("other.dim")));
    }
}

#[test]
fn an_ambiguous_table_name_is_unsupported_and_a_resolvable_one_is_not() {
    let ambiguous = case(
        "SELECT a FROM orders",
        "SELECT a FROM orders WHERE TRUE",
        "equivalent",
        "sql",
        json!({"schema": {"a.orders": {"a": "INT64"}, "b.orders": {"a": "INT64"}}}),
    );
    assert!(
        ambiguous.name_gaps.iter().any(|g| g.contains("ambiguous")),
        "{:?}",
        ambiguous.name_gaps
    );
    assert!(modes::input(&ambiguous, Mode::Sql).is_err());
    for sql in ["SELECT a FROM a.orders", "SELECT a FROM b.orders"] {
        let fine = case(
            sql,
            "SELECT a FROM a.orders",
            "equivalent",
            "sql",
            json!({"schema": {"a.orders": {"a": "INT64"}, "b.orders": {"a": "INT64"}}}),
        );
        assert!(fine.name_gaps.is_empty(), "{sql}: {:?}", fine.name_gaps);
    }
    let unique = case(
        "SELECT a FROM orders",
        "SELECT a FROM shop.orders",
        "equivalent",
        "sql",
        json!({"schema": {"shop.orders": {"a": "INT64"}}}),
    );
    assert!(unique.name_gaps.is_empty());
}

#[test]
fn a_foreign_key_between_columns_of_different_types_does_not_load() {
    let why = load_err(
        "SELECT a FROM t",
        "SELECT a FROM t",
        json!({
            "schema": {"t": {"a": "INT64"}, "p": {"k": "STRING"}},
            "x_contracts": {"foreign_keys": {"t": [{"columns": ["a"], "parent": "p", "parent_columns": ["k"]}]}},
        }),
    );
    assert!(why.contains("incompatible types"), "{why}");
    // aliases of one type are one type
    let ok = format::parse_checked(
        &json!({
            "id": "t", "family": "f", "split": "development", "notes": "n",
            "left_sql": "SELECT a FROM t", "right_sql": "SELECT a FROM t",
            "expected": "equivalent", "weakest_mode": "contracts",
            "schema": {"t": {"a": "INTEGER"}, "p": {"k": "INT64"}},
            "x_contracts": {"foreign_keys": {"t": [{"columns": ["a"], "parent": "p", "parent_columns": ["k"]}]}},
        })
        .to_string(),
        "smoke",
    );
    assert!(ok.is_ok(), "{ok:?}");
}

// -------------------------------------------------------------------------- proofs and names

#[test]
fn a_proof_of_a_pair_whose_shapes_provably_differ_is_wrong() {
    let always = Stub(|_: &ModeInput| proven(&[ERRORS_ASSUMPTION]));
    for (l, r) in [
        ("SELECT a, b FROM t", "SELECT a FROM t"),
        ("SELECT a AS x FROM t", "SELECT a AS y FROM t"),
    ] {
        let c = case(l, r, "equivalent", "sql", json!({}));
        let rec = score_classify(&c, Mode::Sql, &run(&always, &c, Mode::Sql));
        assert!(
            matches!(rec.outcome, Outcome::Wrong(_)),
            "{l} / {r}: {:?}",
            rec.outcome
        );
        assert_eq!(rec.labels, "differ");
        assert!(!rec.credited_proof());
    }
}

#[test]
fn a_proof_whose_labels_differ_only_by_case_is_not_credited_as_exact() {
    let c = case(
        "SELECT a AS X FROM t",
        "SELECT a AS x FROM t WHERE TRUE",
        "equivalent",
        "sql",
        json!({}),
    );
    let rec = proof_in_sql_mode(&c, &[ERRORS_ASSUMPTION]);
    assert_eq!(rec.outcome, Outcome::Proved);
    assert_eq!(rec.labels, "case_only");
    let Credit::Conditional(why) = &rec.credit else {
        panic!("{:?}", rec.credit);
    };
    assert!(why.contains("case-insensitively"), "{why}");
    assert_eq!(rec.analyst_outcome, "conditional");
    // identical labels, case included, are credited
    let exact = proof_in_sql_mode(&pair(), &[ERRORS_ASSUMPTION]);
    assert_eq!(exact.labels, "same");
    // a star says nothing about names, and is not demoted for it
    let star = case(
        "SELECT * FROM t",
        "SELECT * FROM t WHERE TRUE",
        "equivalent",
        "sql",
        json!({}),
    );
    assert_eq!(
        proof_in_sql_mode(&star, &[ERRORS_ASSUMPTION]).labels,
        "unknown"
    );
}

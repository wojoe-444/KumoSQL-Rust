//! Challenge successful proofs with independent, premise-aware execution (#303).
//!
//! Successful proofs from the four-mode harness and from targeted rules are run on seeded
//! synthetic databases with the general evaluator (`kumosql-eval`), which shares no rule with
//! the prover. Every premise a proof lists is checked on each database independently, so a
//! difference is either an in-domain counterexample (the proof is wrong), an out-of-domain stress
//! case (the restriction is real) or inconclusive. The automatic-acceptance gate
//! (`verify_rewrite_with(..).trusted()`) is read for the same change, so an out-of-domain
//! difference that the gate admits anyway is reported as an unsafe admission.
//!
//! ```sh
//! cargo test --offline -j 2 -p kumosql --test proof_challenge
//! cargo test --offline -j 2 -p kumosql --test proof_challenge -- --ignored --nocapture   # extended
//! ```
//!
//! Offline and local. Files are written only when `KUMOSQL_PROOF_CHALLENGE_REPORT` (JSON report)
//! or `KUMOSQL_PROOF_CHALLENGE_FIXTURES` (a directory for regenerated replay fixtures) is set.
//! See docs/proof-challenge.md.

// The four-mode harness modules are shared as they are; this target uses part of each.
#![allow(dead_code)]

#[path = "../four_mode_harness/evidence.rs"]
mod evidence;
#[path = "../four_mode_harness/facts.rs"]
mod facts;
#[path = "../four_mode_harness/format.rs"]
mod format;
#[path = "../four_mode_harness/modes.rs"]
mod modes;
#[path = "../four_mode_harness/score.rs"]
mod score;
#[path = "../four_mode_harness/shape.rs"]
mod shape;

mod challenge;
mod classify;
mod execute;
mod fixture;
mod generate;
mod premises;
mod report;
mod select;
mod shrink;
mod targets;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use kumosql::eval::{EvalType, Value};
use kumosql::prover::canonical::{ERRORS_ASSUMPTION, NAN_ASSUMPTION};
use kumosql::prover::smt::SAME_TIE_BREAKING_ASSUMPTION;
use kumosql::prover::{
    prove_equivalent, EquivalenceResult, EquivalenceStatus, ProverSchema, TableSchema,
    DECLARED_FACTS_NOTE,
};
use serde_json::{json, Value as Json};

use challenge::{challenge, question, Candidate, Challenge, FixedGate, Gate, PublicGate};
use classify::{check, DbClass, Verdict};
use execute::{compare, run, Observation, Side};
use fixture::Fixture;
use generate::{Bounds, Rows, Shape};
use premises::{Check, Premise, State};

// ------------------------------------------------------------------------------------------
// the run

struct SuiteRun {
    bounds: Bounds,
    feed: BTreeMap<&'static str, (usize, usize, usize)>,
    challenges: Vec<Challenge>,
    /// Targeted pairs the prover did not prove: id, status, reason. Never challenged.
    not_proven: Vec<(String, String, String)>,
}

fn run_suite(bounds: Bounds) -> SuiteRun {
    let feed = select::four_mode();
    let mut challenges: Vec<Challenge> = feed
        .candidates
        .iter()
        .map(|c| challenge(c, &PublicGate, bounds))
        .collect();
    let mut not_proven = Vec::new();
    for t in targets::targets() {
        match targets::candidate(&t) {
            Ok(c) => challenges.push(challenge(&c, &PublicGate, bounds)),
            Err(r) => not_proven.push((t.id.to_string(), format!("{:?}", r.status), r.reason)),
        }
    }
    SuiteRun {
        bounds,
        feed: feed.per_mode,
        challenges,
        not_proven,
    }
}

fn small() -> &'static SuiteRun {
    static RUN: OnceLock<SuiteRun> = OnceLock::new();
    RUN.get_or_init(|| run_suite(Bounds::SMALL))
}

fn key(c: &Candidate) -> String {
    format!("{}/{}/{}", c.origin, c.id, c.mode)
}

/// The reviewed ledger of failures current `main` is known to have, each tied to an issue.
struct KnownIssue {
    key: String,
    verdict: String,
    issue: String,
}

fn known_issues() -> Vec<KnownIssue> {
    let text = include_str!("../fixtures/proof_challenge/known_issues.json");
    let j: Json = serde_json::from_str(text).expect("known_issues.json is JSON");
    assert_eq!(j["format"], "kumosql-proof-challenge-known-issues-1");
    j["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .map(|e| {
            let s = |k: &str| {
                e[k].as_str()
                    .unwrap_or_else(|| panic!("known issue without {k}"))
                    .to_string()
            };
            let issue = s("issue");
            assert!(issue.starts_with('#'), "a known issue names its issue");
            assert!(!s("why").is_empty(), "a known issue says why");
            KnownIssue {
                key: s("key"),
                verdict: s("verdict"),
                issue,
            }
        })
        .collect()
}

/// Fail on an admissible checked disagreement or an unsafe automatic admission that the ledger
/// does not list. A ledger entry that no longer reproduces is reported, not failed, so a fix to
/// the prover or the gate never breaks this test; remove the entry when it lands.
fn gate(run: &SuiteRun) -> Vec<String> {
    let ledger = known_issues();
    let mut failures = Vec::new();
    let mut seen = BTreeSet::new();
    for c in &run.challenges {
        if !c.verdict.fails() {
            continue;
        }
        let k = key(&c.candidate);
        match ledger
            .iter()
            .find(|e| e.key == k && e.verdict == c.verdict.name())
        {
            Some(e) => {
                seen.insert(k.clone());
                println!(
                    "KNOWN {} {k}: {} ({:?})",
                    e.issue,
                    c.verdict.name(),
                    c.verdict
                );
            }
            None => failures.push(format!(
                "{k} [{}] {}: {:?} first databases {:?}",
                c.candidate.proof_path(),
                c.verdict.name(),
                c.verdict,
                c.tally.first
            )),
        }
    }
    for e in &ledger {
        if !seen.contains(&e.key) {
            println!(
                "NO LONGER REPRODUCED {} {} ({}): remove it from known_issues.json once the fix is reviewed",
                e.issue, e.key, e.verdict
            );
        }
    }
    failures
}

fn write_report(run: &SuiteRun) {
    if let Ok(path) = std::env::var("KUMOSQL_PROOF_CHALLENGE_REPORT") {
        let feed: BTreeMap<&str, Json> = run
            .feed
            .iter()
            .map(|(m, (runs, proven, unsupported))| {
                (
                    *m,
                    json!({"runs": runs, "proven": proven, "unsupported": unsupported}),
                )
            })
            .collect();
        let extra = json!({
            "four_mode": feed,
            "targeted_not_proven": run.not_proven.iter().map(|(id, status, reason)| json!({
                "id": id, "status": status, "reason": reason,
            })).collect::<Vec<_>>(),
        });
        let j = report::json(&run.challenges, run.bounds, extra);
        std::fs::write(&path, fixture::render(&j)).unwrap_or_else(|e| panic!("{path}: {e}"));
        println!("wrote {path}");
    }
}

fn check_run(run: &SuiteRun) {
    println!(
        "four-mode feed (runs, proven, unsupported) per mode: {:?}",
        run.feed
    );
    for (id, status, reason) in &run.not_proven {
        println!("targeted, not proven, not challenged: {id} {status}: {reason}");
    }
    println!("{}", report::text(&run.challenges, run.bounds));
    write_report(run);
    let failures = gate(run);
    assert!(
        failures.is_empty(),
        "checked disagreements or unsafe admissions outside the known-issue ledger:\n{}",
        failures.join("\n")
    );
}

#[test]
fn the_small_offline_challenge_has_no_unledgered_failure() {
    let run = small();
    // every proven four-mode run was selected, and only proven runs
    let proven: usize = run.feed.values().map(|(_, p, _)| p).sum();
    let from_four_mode = run
        .challenges
        .iter()
        .filter(|c| c.candidate.origin != "targeted")
        .count();
    assert_eq!(
        proven, from_four_mode,
        "every proven four-mode run is challenged"
    );
    assert!(
        proven > 0,
        "the four-mode feed proved nothing: the challenge would be vacuous"
    );
    for c in &run.challenges {
        let k = &c.candidate;
        assert!(
            k.proof.proven(),
            "{}: only successful proofs are challenged",
            key(k)
        );
        let texts: Vec<&str> = c.premises.iter().map(|p| p.text.as_str()).collect();
        let listed: Vec<&str> = k.proof.assumptions.iter().map(String::as_str).collect();
        assert_eq!(
            texts,
            listed,
            "{}: premises are the exact texts, in order",
            key(k)
        );
        assert!(!k.proof_path().is_empty());
    }
    // identities are counted apart
    let identity: Vec<&Challenge> = run
        .challenges
        .iter()
        .filter(|c| c.candidate.identity)
        .collect();
    assert!(
        identity
            .iter()
            .any(|c| c.candidate.id == "identity_control"),
        "the identity control is tagged as an identity pair"
    );
    assert!(report::text(&run.challenges, run.bounds).contains("identity)"));
    // most generated databases were actually compared
    let examined: usize = run.challenges.iter().map(|c| c.tally.examined).sum();
    let compared: usize = run.challenges.iter().map(|c| c.tally.compared()).sum();
    assert!(
        compared * 2 > examined,
        "only {compared} of {examined} databases compared"
    );
    check_run(run);
}

/// The opt-in extended run. Bounds come from `KUMOSQL_PROOF_CHALLENGE_SEED`,
/// `KUMOSQL_PROOF_CHALLENGE_ROWS` and `KUMOSQL_PROOF_CHALLENGE_DATABASES` (defaults 303, 5, 600).
#[test]
#[ignore = "extended run: cargo test -p kumosql --test proof_challenge -- --ignored"]
fn extended_challenge_run() {
    let run = run_suite(Bounds::extended());
    check_run(&run);
}

#[test]
fn finite_agreement_never_increases_proof_strength() {
    let run = small();
    for c in &run.challenges {
        let entry = report::entry(c);
        assert_eq!(
            entry["analyst_outcome"],
            c.candidate.analyst_outcome.as_str()
        );
        assert_ne!(entry["analyst_outcome"], "unconditional");
        assert_ne!(entry["verdict"], "proved");
    }
    // a planted claim that is wrong only from four rows on agrees on every small database:
    // agreement within the bounds, never a proof
    let c = planted(
        "wrong_from_four_rows",
        "SELECT x FROM t WHERE (SELECT COUNT(*) FROM t) < 4",
        "SELECT x FROM t",
        T_INT,
        &[ERRORS_ASSUMPTION],
        None,
    );
    let small = challenge(&c, &FixedGate(true), Bounds::SMALL);
    assert_eq!(
        small.verdict,
        Verdict::FiniteAgreement,
        "{:?}",
        small.tally.counts
    );
    let larger = challenge(
        &c,
        &FixedGate(true),
        Bounds {
            max_rows_per_table: 6,
            max_databases: 200,
            ..Bounds::SMALL
        },
    );
    assert_eq!(
        larger.verdict,
        Verdict::InDomainCounterexample,
        "{:?}",
        larger.tally.counts
    );
}

// ------------------------------------------------------------------------------------------
// planted errors and their classification

type Spec = &'static [(&'static str, &'static [(&'static str, &'static str)])];

const T_INT: Spec = &[("t", &[("x", "INT64"), ("y", "INT64")])];
const T_FLOAT: Spec = &[("t", &[("x", "FLOAT64"), ("y", "INT64")])];
const T_ID_V: Spec = &[("t", &[("id", "INT64"), ("v", "INT64")])];
const T_KV: Spec = &[("t", &[("k", "INT64"), ("v", "STRING")])];

fn tables(spec: Spec) -> Vec<(String, Vec<(String, String)>)> {
    spec.iter()
        .map(|(n, cols)| {
            (
                n.to_string(),
                cols.iter()
                    .map(|(c, t)| (c.to_string(), t.to_string()))
                    .collect(),
            )
        })
        .collect()
}

fn names_and_types(spec: Spec) -> ProverSchema {
    let mut s = ProverSchema::new();
    for (n, cols) in spec {
        s.add_table(
            n,
            TableSchema::new(cols.iter().map(|(c, _)| *c))
                .with_types(cols.iter().map(|(c, t)| (*c, *t))),
        );
    }
    s
}

/// A made-up successful proof: the claim, its proof path `planted` and the premises it lists.
fn planted(
    id: &str,
    left: &str,
    right: &str,
    spec: Spec,
    assumptions: &[&str],
    schema: Option<ProverSchema>,
) -> Candidate {
    Candidate {
        id: id.into(),
        origin: "planted",
        family: "planted".into(),
        mode: "planted",
        left_sql: left.into(),
        right_sql: right.into(),
        tables: tables(spec),
        schema: Some(schema.unwrap_or_else(|| names_and_types(spec))),
        ordered: false,
        compare_names: true,
        same_tie_breaking: false,
        discharged: Vec::new(),
        proof: EquivalenceResult {
            status: EquivalenceStatus::Proven,
            reason: "planted claim".into(),
            proof_method: Some("planted".into()),
            assumptions: assumptions.iter().map(|s| s.to_string()).collect(),
            ..EquivalenceResult::unknown("")
        },
        identity: false,
        evidence_mode: "planted".into(),
        analyst_outcome: "planted".into(),
    }
}

fn both_gates(c: &Candidate) -> (Challenge, Challenge) {
    (
        challenge(c, &FixedGate(true), Bounds::SMALL),
        challenge(c, &FixedGate(false), Bounds::SMALL),
    )
}

#[test]
fn a_planted_in_domain_error_is_a_checked_counterexample_whatever_the_gate_says() {
    let c = planted(
        "planted_in_domain",
        "SELECT v, id FROM t WHERE v > 1 AND id IS NOT NULL",
        "SELECT v, id FROM t WHERE v >= 1 AND id IS NOT NULL",
        T_ID_V,
        &[ERRORS_ASSUMPTION],
        None,
    );
    let (admitted, refused) = both_gates(&c);
    for ch in [&admitted, &refused] {
        assert_eq!(ch.verdict, Verdict::InDomainCounterexample);
        assert!(ch.verdict.fails());
        assert!(ch.first("in_domain:rows").is_some());
    }
}

#[test]
fn a_planted_declared_premise_violation_is_out_of_domain_not_a_refutation() {
    let schema = names_and_types(T_KV).with_unique_key("t", ["k"]);
    let c = planted(
        "planted_declared_key",
        "SELECT DISTINCT k, v FROM t",
        "SELECT k, v FROM t",
        T_KV,
        &[DECLARED_FACTS_NOTE, ERRORS_ASSUMPTION],
        Some(schema),
    );
    let (admitted, refused) = both_gates(&c);
    assert_eq!(admitted.verdict, Verdict::AdmittedOnDeclaredPremise);
    assert_eq!(refused.verdict, Verdict::RestrictionRespected);
    for ch in [&admitted, &refused] {
        assert!(!ch.verdict.fails());
        assert_eq!(ch.tally.count("in_domain"), 0);
        assert!(ch.tally.count("out_of_domain") > 0);
        // every repaired database (the key restored) agrees
        for (g, class) in ch.databases.iter().zip(&ch.classes) {
            if g.recipe.ends_with("+repaired") {
                assert!(matches!(class, DbClass::Agree), "{}: {class:?}", g.recipe);
            }
        }
    }
}

#[test]
fn a_planted_external_premise_difference_is_unsafe_only_when_admitted() {
    // the contract's own example: x = x cannot replace x IS NOT NULL, because NaN fails
    // self-equality
    let c = planted(
        "planted_nan_self_equality",
        "SELECT x FROM t WHERE x = x",
        "SELECT x FROM t WHERE x IS NOT NULL",
        T_FLOAT,
        &[NAN_ASSUMPTION, ERRORS_ASSUMPTION],
        None,
    );
    let (admitted, refused) = both_gates(&c);
    assert!(
        matches!(admitted.verdict, Verdict::UnsafeAdmission(ref why) if why.contains(NAN_ASSUMPTION))
    );
    assert!(admitted.verdict.fails());
    assert_eq!(refused.verdict, Verdict::RestrictionRespected);
    assert!(!refused.verdict.fails());
    assert_eq!(admitted.tally.count("in_domain"), 0);
}

#[test]
fn a_one_sided_runtime_error_is_a_scope_boundary_not_a_refutation() {
    let c = planted(
        "planted_overflow",
        "SELECT x FROM t WHERE x + 1 > 0",
        "SELECT x FROM t WHERE x > -1",
        T_INT,
        &[ERRORS_ASSUMPTION],
        None,
    );
    let (admitted, refused) = both_gates(&c);
    assert_eq!(
        admitted.tally.count("in_domain"),
        0,
        "{:?}",
        admitted.tally.counts
    );
    assert!(admitted.first("one_sided_error:left").is_some());
    assert!(
        matches!(admitted.verdict, Verdict::UnsafeAdmission(ref why) if why.contains("successful-results scope"))
    );
    assert_eq!(refused.verdict, Verdict::RestrictionRespected);
}

#[test]
fn one_sided_errors_preserve_the_source_of_the_violated_premise() {
    let premises = premises::premises(&[NAN_ASSUMPTION.into(), DECLARED_FACTS_NOTE.into()], &[]);
    let decide = |violated, admitted| {
        let class = DbClass::OneSidedError {
            failing: "left",
            violated,
        };
        let mut tally = classify::Tally::default();
        tally.add(0, &class);
        classify::verdict(
            &tally,
            &[class],
            &premises,
            &classify::Admission {
                admitted,
                status: "planted".into(),
            },
        )
    };
    assert!(matches!(decide(vec![0], true), Verdict::UnsafeAdmission(_)));
    assert_eq!(decide(vec![0], false), Verdict::RestrictionRespected);
    assert_eq!(decide(vec![1], true), Verdict::AdmittedOnDeclaredPremise);
    assert_eq!(decide(vec![0, 1], true), Verdict::AdmittedOnDeclaredPremise);
}

#[test]
fn a_case_change_is_a_counterexample_when_names_are_observed() {
    let mut c = planted(
        "planted_case",
        "SELECT x AS a FROM t",
        "SELECT x AS A FROM t",
        T_INT,
        &[],
        None,
    );
    assert_eq!(
        challenge(&c, &FixedGate(false), Bounds::SMALL).verdict,
        Verdict::InDomainCounterexample
    );
    c.compare_names = false;
    assert_eq!(
        challenge(&c, &FixedGate(false), Bounds::SMALL).verdict,
        Verdict::FiniteAgreement
    );
}

#[test]
fn a_difference_under_an_uncheckable_premise_is_inconclusive_unless_admitted() {
    let c = planted(
        "planted_tie",
        "SELECT x FROM t",
        "SELECT x FROM t WHERE y = 1",
        T_INT,
        &[SAME_TIE_BREAKING_ASSUMPTION, ERRORS_ASSUMPTION],
        None,
    );
    let (admitted, refused) = both_gates(&c);
    assert_eq!(refused.verdict, Verdict::Inconclusive);
    assert!(refused.tally.count("undecided_premise") > 0);
    assert_eq!(refused.tally.count("in_domain"), 0);
    assert!(matches!(admitted.verdict, Verdict::UnsafeAdmission(_)));
}

#[test]
fn an_unknown_premise_text_fails_closed() {
    let p = Premise::from_text("rows are sorted by the warehouse in some way", &[]);
    assert_eq!(p.check, Check::Undecidable);
    assert!(!p.authorized);
    // exact text only: a NaN note with other words is not the NaN premise
    let near = Premise::from_text("FLOAT64 values are never NaN here", &[]);
    assert_eq!(near.check, Check::Undecidable);
    assert_eq!(Premise::from_text(NAN_ASSUMPTION, &[]).check, Check::NoNan);
    assert_eq!(
        Premise::from_text(ERRORS_ASSUMPTION, &[]).check,
        Check::Scope
    );
    assert_eq!(
        Premise::from_text(DECLARED_FACTS_NOTE, &[]).check,
        Check::Declared
    );
    assert!(Premise::from_text(DECLARED_FACTS_NOTE, &[]).authorized);
    // a case that discharges a text makes it authorized, never checked
    let d = Premise::from_text(NAN_ASSUMPTION, &[NAN_ASSUMPTION.to_string()]);
    assert_eq!(d.check, Check::Undecidable);
    assert!(d.authorized);
}

// ------------------------------------------------------------------------------------------
// #301 and the join requiring uniqueness, through the public APIs

fn target(id: &str) -> targets::Target {
    targets::targets()
        .into_iter()
        .find(|t| t.id == id)
        .unwrap_or_else(|| panic!("no target {id}"))
}

fn one_row(shapes: &[Shape], cells: Vec<Value>) -> Rows {
    assert_eq!(shapes.len(), 1);
    Rows(vec![vec![cells]])
}

fn row_count(side: &Side) -> usize {
    match side {
        Side::Ok(o) => o.rows.len(),
        other => panic!("expected rows, got {other:?}"),
    }
}

#[test]
fn issue_301_nan_witness_is_out_of_domain_and_the_controls_agree() {
    for (id, nan_left, nan_right) in [("nan_not_lt_vs_ge", 1, 0), ("nan_ge_vs_not_lt", 0, 1)] {
        let t = target(id);
        // independently of any proof: one NaN row splits the two queries
        let shapes = vec![Shape::new("t", &tables(T_FLOAT)[0].1).unwrap()];
        let nan = one_row(&shapes, vec![Value::Float64(f64::NAN), Value::Int64(1)]);
        let db = nan.to_database(&shapes);
        assert_eq!(row_count(&run(t.left, &db)), nan_left, "{id}");
        assert_eq!(row_count(&run(t.right, &db)), nan_right, "{id}");
        let proof = targets::prove(&t);
        assert_eq!(proof.status, EquivalenceStatus::Unknown, "{id}: {proof:?}");
        assert!(proof
            .conditions
            .iter()
            .any(|condition| condition.kind == kumosql::prover::ConditionKind::NotNan));
        // Replay the historical restricted claim so that its controls and the
        // public gate are still exercised after the prover stopped accepting it.
        let c = planted(
            id,
            t.left,
            t.right,
            T_FLOAT,
            &[NAN_ASSUMPTION, ERRORS_ASSUMPTION],
            Some(targets::schema(&t)),
        );
        let ps = c.premises();
        let nan_at = ps
            .iter()
            .position(|p| p.check == Check::NoNan)
            .unwrap_or_else(|| {
                panic!("{id}: a proof without the NaN premise would be refuted by one NaN row")
            });
        let q = question(&c, &ps, &shapes);
        let checked = check(&q, &nan);
        assert_eq!(
            checked.class,
            DbClass::OutOfDomain {
                observation: "rows",
                violated: vec![nan_at]
            },
            "{id}"
        );
        assert!(matches!(checked.states[nan_at], State::Violated(_)));
        // controls inside the domain: NULL, both infinities, both zeros, finite values
        let controls = [
            Value::Null,
            Value::Float64(f64::INFINITY),
            Value::Float64(f64::NEG_INFINITY),
            Value::Float64(0.0),
            Value::Float64(-0.0),
            Value::Float64(1.0),
            Value::Float64(-1.5),
        ];
        for v in &controls {
            let rows = one_row(&shapes, vec![v.clone(), Value::Int64(1)]);
            assert_eq!(check(&q, &rows).class, DbClass::Agree, "{id} on {v:?}");
        }
        let all = Rows(vec![controls
            .iter()
            .map(|v| vec![v.clone(), Value::Null])
            .collect()]);
        assert_eq!(
            check(&q, &all).class,
            DbClass::Agree,
            "{id} on all controls"
        );
        // the run: never an in-domain counterexample; unsafe exactly when the gate admits
        let ch = challenge(&c, &PublicGate, Bounds::SMALL);
        assert_eq!(ch.tally.count("in_domain"), 0);
        assert!(!report::nan_without_float_column(&ch), "x is FLOAT64");
        assert!(!ch.admission.admitted, "{id}");
        assert_eq!(ch.verdict, Verdict::RestrictionRespected);
    }
    // the INT64 control: no INT64 value is NaN, so a NaN premise, if listed, holds on every
    // database, and the pair agrees everywhere. (At 2dbcb90 the prover lists the NaN note here
    // too, although no FLOAT64 value is compared: a fix for #301 that refuses every proof
    // listing the note would also refuse this safe change.)
    let c = targets::candidate(&target("int_not_lt_vs_ge")).expect("the INT64 control is proven");
    let ch = challenge(&c, &PublicGate, Bounds::SMALL);
    assert_eq!(
        ch.verdict,
        Verdict::FiniteAgreement,
        "{:?}",
        ch.tally.counts
    );
    assert_eq!(
        ch.tally.count("out_of_domain"),
        0,
        "no INT64 database violates a NaN premise"
    );
    if c.premises().iter().any(|p| p.check == Check::NoNan) {
        assert!(report::nan_without_float_column(&ch));
        println!("int_not_lt_vs_ge: the proof lists the NaN premise for an INT64-only comparison");
    }
}

#[test]
fn a_join_that_needs_uniqueness_is_out_of_domain_on_duplicate_keys() {
    // without the key the prover refutes the pair; with it the proof consumes the declared key
    let without = target("left_join_without_key");
    let r = targets::prove(&without);
    assert!(!r.proven(), "eliminating a LEFT JOIN needs the key");
    let c =
        targets::candidate(&target("left_join_unique_key")).expect("proven with the declared key");
    let ps = c.premises();
    let declared: Vec<usize> = (0..ps.len())
        .filter(|&i| ps[i].check == Check::Declared)
        .collect();
    assert!(
        !declared.is_empty(),
        "the proof lists the declared key: {:?}",
        c.proof.assumptions
    );
    let ch = challenge(&c, &PublicGate, Bounds::SMALL);
    assert_eq!(ch.tally.count("in_domain"), 0);
    let witness = ch
        .first("out_of_domain")
        .expect("a duplicate key splits the queries");
    let class = &ch.classes[witness.index];
    let DbClass::OutOfDomain { violated, .. } = class else {
        panic!("{class:?}")
    };
    assert!(violated.iter().all(|i| ps[*i].authorized));
    // the caller supplied the key, so a violation is outside the question asked
    assert!(matches!(
        ch.verdict,
        Verdict::AdmittedOnDeclaredPremise | Verdict::RestrictionRespected
    ));
}

// ------------------------------------------------------------------------------------------
// shrinking and replayable fixtures

/// The commit fixtures were generated at, recorded under `observed` (informational).
fn observed_at() -> String {
    std::env::var("KUMOSQL_PROOF_CHALLENGE_COMMIT").unwrap_or_else(|_| "unrecorded".into())
}

/// Shrink SQL then data from the first database with `prefix`, and build the fixture.
fn shrink_to_fixture(
    c: &Candidate,
    gate: &dyn Gate,
    prefix: &str,
    reprove: bool,
    rule: &str,
    note: &str,
) -> Fixture {
    let ch = challenge(c, gate, Bounds::SMALL);
    let found = ch
        .first(prefix)
        .unwrap_or_else(|| panic!("{}: no database classified {prefix}", c.id))
        .clone();
    let shapes = c.shapes().unwrap();
    let ps = c.premises();
    let signature = ch.classes[found.index].signature();
    let premise_texts: Vec<String> = c.proof.assumptions.clone();
    // the oracle: prove again (public prover) with the same premises, then classify again
    let oracle = |l: &str, r: &str| -> Option<String> {
        let mut k = c.clone();
        k.left_sql = l.to_string();
        k.right_sql = r.to_string();
        if reprove {
            let res = prove_equivalent(l, r, &k.options());
            if !res.proven() || res.assumptions != premise_texts {
                return None;
            }
            k.proof = res;
        }
        let kps = k.premises();
        Some(
            check(&question(&k, &kps, &shapes), &found.rows)
                .class
                .signature(),
        )
    };
    let (l, r) = shrink::shrink_sql(&c.left_sql, &c.right_sql, &signature, &oracle);
    let mut k = c.clone();
    k.left_sql = l;
    k.right_sql = r;
    let (rows, stopped) = shrink::shrink_data(&question(&k, &ps, &shapes), &found.rows, &signature);
    assert!(!stopped, "{}: a shrink bound was reached", c.id);
    let admission = gate.admit(&k);
    let observed = if c.origin == "planted" {
        json!({"prover": "planted", "admitted": admission.admitted, "gate": admission.status})
    } else {
        json!({
            "at": observed_at(),
            "prover_status": "proven",
            "admitted": admission.admitted,
            "gate": admission.status,
            "verdict": ch.verdict.name(),
        })
    };
    Fixture {
        id: c.id.clone(),
        origin: c.origin.to_string(),
        rule: rule.to_string(),
        mode: c.mode.to_string(),
        proof_path: c.proof_path(),
        prover: if reprove { "public" } else { "planted" }.into(),
        bounds: Bounds::SMALL,
        found_at: (found.index, found.recipe.clone()),
        shrunk_from: (c.left_sql.clone(), c.right_sql.clone()),
        left_sql: k.left_sql.clone(),
        right_sql: k.right_sql.clone(),
        ordered: c.ordered,
        compare_names: c.compare_names,
        tables: c.tables.clone(),
        declared: c.schema.clone(),
        premises: c.proof.assumptions.clone(),
        discharged: c.discharged.clone(),
        rows,
        classification: signature,
        observed,
        note: note.to_string(),
    }
}

fn planted_fixtures() -> Vec<Fixture> {
    let in_domain = planted(
        "planted_in_domain",
        "SELECT v, id FROM t WHERE v > 1 AND id IS NOT NULL",
        "SELECT v, id FROM t WHERE v >= 1 AND id IS NOT NULL",
        T_ID_V,
        &[ERRORS_ASSUMPTION],
        None,
    );
    let declared = planted(
        "planted_declared_key",
        "SELECT DISTINCT k, v FROM t",
        "SELECT k, v FROM t",
        T_KV,
        &[DECLARED_FACTS_NOTE, ERRORS_ASSUMPTION],
        Some(names_and_types(T_KV).with_unique_key("t", ["k"])),
    );
    vec![
        shrink_to_fixture(
            &in_domain,
            &FixedGate(true),
            "in_domain",
            false,
            "planted: a strict comparison claimed equal to a non-strict one",
            "Planted error. Every premise holds and the bags differ: a checked counterexample.",
        ),
        shrink_to_fixture(
            &declared,
            &FixedGate(true),
            "out_of_domain",
            false,
            "planted: DISTINCT removal on a declared key",
            "Planted claim. The difference needs a repeated key, which violates the declared premise: out of domain, not a refutation.",
        ),
    ]
}

fn public_fixtures() -> Vec<Fixture> {
    let mut out = Vec::new();
    // #301 with shared context the shrinker removes: an extra column and a shared conjunct
    let wide = targets::Target {
        id: "nan_not_lt_vs_ge",
        rule: "#301",
        left: "SELECT x, y FROM t WHERE NOT (x < 0) AND y IS NOT NULL",
        right: "SELECT x, y FROM t WHERE x >= 0 AND y IS NOT NULL",
        tables: T_FLOAT,
        not_null: &[],
        unique_keys: &[],
        ordered: false,
    };
    if let Ok(c) = targets::candidate(&wide) {
        out.push(shrink_to_fixture(
            &c,
            &PublicGate,
            "out_of_domain",
            true,
            "#301 FLOAT64 negated comparison under the NaN premise",
            "One NaN row: NOT (x < 0) keeps it and x >= 0 drops it. The proof lists the NaN premise, so the database is out of its domain; automatic admission of the change is the #301 defect.",
        ));
    }
    if let Ok(c) = targets::candidate(&target("left_join_unique_key")) {
        out.push(shrink_to_fixture(
            &c,
            &PublicGate,
            "out_of_domain",
            true,
            "LEFT JOIN elimination needing a declared unique key",
            "Two dimension rows share the key, so the join fans out. The proof consumes the declared key: out of domain, not a refutation.",
        ));
    }
    out
}

fn maybe_write(fixtures: &[Fixture]) {
    if let Ok(dir) = std::env::var("KUMOSQL_PROOF_CHALLENGE_FIXTURES") {
        std::fs::create_dir_all(&dir).unwrap();
        for f in fixtures {
            let path = std::path::Path::new(&dir).join(format!("{}.json", f.id));
            std::fs::write(&path, fixture::render(&f.to_json().unwrap())).unwrap();
            println!("wrote {}", path.display());
        }
    }
}

#[test]
fn shrinking_keeps_the_classification_and_reaches_the_small_witness() {
    let planted = planted_fixtures();
    let in_domain = &planted[0];
    assert_eq!(in_domain.left_sql, "SELECT v FROM t WHERE v > 1");
    assert_eq!(in_domain.right_sql, "SELECT v FROM t WHERE v >= 1");
    assert_eq!(in_domain.rows.row_count(), 1);
    assert_eq!(in_domain.rows.0[0][0][1], Value::Int64(1));
    assert_eq!(in_domain.classification, "in_domain:rows");
    let declared = &planted[1];
    assert_eq!(declared.rows.row_count(), 2, "two rows repeat the key");
    assert_eq!(declared.rows.0[0][0], declared.rows.0[0][1]);
    assert!(declared.classification.starts_with("out_of_domain:rows"));
    let public = public_fixtures();
    for f in &public {
        if f.id == "nan_not_lt_vs_ge" {
            assert_eq!(f.left_sql, "SELECT x FROM t WHERE NOT (x < 0)");
            assert_eq!(f.right_sql, "SELECT x FROM t WHERE x >= 0");
            assert_eq!(f.rows.row_count(), 1);
            assert!(matches!(f.rows.0[0][0][0], Value::Float64(v) if v.is_nan()));
        }
        if f.id == "left_join_unique_key" {
            assert_eq!(f.rows.0[0].len(), 1, "one fact row");
            assert_eq!(f.rows.0[1].len(), 2, "two dimension rows share the key");
        }
    }
    let mut all = planted;
    all.extend(public);
    maybe_write(&all);
}

#[test]
fn committed_fixtures_replay_and_planted_ones_regenerate_identically() {
    let committed = fixture::committed();
    let names: BTreeSet<&str> = committed.iter().map(|(n, _)| n.as_str()).collect();
    for want in [
        "planted_in_domain.json",
        "planted_declared_key.json",
        "nan_not_lt_vs_ge.json",
        "left_join_unique_key.json",
    ] {
        assert!(names.contains(want), "missing fixture {want}");
    }
    for (name, j) in &committed {
        let f = Fixture::from_json(j).unwrap_or_else(|e| panic!("{name}: {e}"));
        f.verify(j).unwrap_or_else(|e| panic!("{name}: {e}"));
        // nothing is lost in a round trip
        assert_eq!(&f.to_json().unwrap(), j, "{name}: round trip");
    }
    // the planted fixtures depend on no prover: they must regenerate byte for byte
    for f in planted_fixtures() {
        let (_, stored) = committed
            .iter()
            .find(|(n, _)| *n == format!("{}.json", f.id))
            .unwrap();
        assert_eq!(
            &f.to_json().unwrap(),
            stored,
            "{} regenerates differently",
            f.id
        );
    }
}

#[test]
fn replay_parsing_is_strict_and_a_changed_record_fails() {
    let (name, j) = fixture::committed()
        .into_iter()
        .find(|(n, _)| n == "planted_in_domain.json")
        .expect("fixture");
    let mut extra = j.clone();
    extra["surprise"] = json!(1);
    assert!(Fixture::from_json(&extra)
        .unwrap_err()
        .contains("unknown key"));
    let mut missing = j.clone();
    missing.as_object_mut().unwrap().remove("seed");
    assert!(Fixture::from_json(&missing)
        .unwrap_err()
        .contains("missing key"));
    let mut wide = j.clone();
    wide["rows"]["t"][0].as_array_mut().unwrap().push(json!(1));
    assert!(Fixture::from_json(&wide)
        .unwrap_err()
        .contains("wrong width"));
    let mut typed = j.clone();
    typed["rows"]["t"][0][0] = json!("1");
    assert!(Fixture::from_json(&typed)
        .unwrap_err()
        .contains("does not fit"));
    let mut changed = j.clone();
    changed["right"]["rows"] = json!([]);
    let f = Fixture::from_json(&changed).unwrap();
    assert!(
        f.verify(&changed).unwrap_err().contains("right changed"),
        "{name}"
    );
    let mut relabeled = j.clone();
    relabeled["classification"] = json!("agree");
    let f = Fixture::from_json(&relabeled).unwrap();
    assert!(f.verify(&relabeled).unwrap_err().contains("classification"));
    let mut reseeded = j;
    reseeded["seed"] = json!(304);
    reseeded["found_at"]["index"] = json!(47);
    let f = Fixture::from_json(&reseeded).unwrap();
    assert!(
        f.verify(&reseeded).is_err(),
        "a database the seed does not generate fails"
    );
}

// ------------------------------------------------------------------------------------------
// the building blocks

#[test]
fn typed_bag_comparison_follows_the_contract() {
    let out = |cols: Vec<(&str, EvalType)>, rows: Vec<Vec<Value>>| execute::Output {
        columns: cols
            .into_iter()
            .map(|(n, t)| (Some(n.to_string()), t))
            .collect(),
        rows,
        ordered: false,
        deterministic: true,
        inexact: false,
    };
    let f = |v: f64| vec![Value::Float64(v)];
    let x = |t| vec![("x", t)];
    // NaNs group together, both zeros group together
    let a = out(x(EvalType::Float64), vec![f(f64::NAN), f(0.0)]);
    let b = out(x(EvalType::Float64), vec![f(-0.0), f(-f64::NAN)]);
    assert_eq!(compare(&a, &b, false, true), Observation::Agree);
    // multiplicity counts
    let one = out(x(EvalType::Int64), vec![vec![Value::Int64(1)]]);
    let two = out(
        x(EvalType::Int64),
        vec![vec![Value::Int64(1)], vec![Value::Int64(1)]],
    );
    assert!(matches!(
        compare(&one, &two, false, true),
        Observation::Rows(_)
    ));
    // zero rows, one NULL row and two NULL rows are three bags
    let none = out(x(EvalType::Int64), vec![]);
    let null1 = out(x(EvalType::Int64), vec![vec![Value::Null]]);
    let null2 = out(
        x(EvalType::Int64),
        vec![vec![Value::Null], vec![Value::Null]],
    );
    assert!(compare(&none, &null1, false, true).differs());
    assert!(compare(&null1, &null2, false, true).differs());
    // an INT64 1 is not a FLOAT64 1.0, even on zero rows
    let int = out(x(EvalType::Int64), vec![]);
    let float = out(x(EvalType::Float64), vec![]);
    assert!(matches!(
        compare(&int, &float, false, true),
        Observation::Types(_)
    ));
    // 2^53 and 2^53 + 1 stay apart as INT64
    let p = out(x(EvalType::Int64), vec![vec![Value::Int64(1 << 53)]]);
    let q = out(x(EvalType::Int64), vec![vec![Value::Int64((1 << 53) + 1)]]);
    assert!(compare(&p, &q, false, true).differs());
    // no case folding of values; names differing only by case are reported apart
    let s = |v: &str| out(vec![("s", EvalType::String)], vec![vec![Value::str(v)]]);
    assert!(compare(&s("a"), &s("A"), false, true).differs());
    let upper = out(vec![("X", EvalType::Int64)], vec![]);
    assert!(matches!(
        compare(&int, &upper, false, true),
        Observation::NamesCaseOnly(_)
    ));
    assert!(compare(&int, &upper, false, true).differs());
    assert_eq!(compare(&int, &upper, false, false), Observation::Agree);
    // order only when requested
    let ab = out(
        x(EvalType::Int64),
        vec![vec![Value::Int64(1)], vec![Value::Int64(2)]],
    );
    let ba = out(
        x(EvalType::Int64),
        vec![vec![Value::Int64(2)], vec![Value::Int64(1)]],
    );
    assert_eq!(compare(&ab, &ba, false, true), Observation::Agree);
    assert_eq!(compare(&ab, &ba, true, true), Observation::Order);
}

#[test]
fn premises_are_checked_on_the_data_and_repairs_only_drop_rows() {
    let shapes = vec![
        Shape::new(
            "o",
            &tables(&[("o", &[("id", "INT64"), ("cid", "INT64")])])[0].1,
        )
        .unwrap(),
        Shape::new(
            "c",
            &tables(&[("c", &[("id", "INT64"), ("f", "FLOAT64")])])[0].1,
        )
        .unwrap(),
    ];
    let mut schema = ProverSchema::new();
    schema.add_table(
        "o",
        TableSchema::new(["id", "cid"])
            .with_not_null(["id"])
            .with_foreign_key(["cid"], "c", ["id"]),
    );
    schema.add_table("c", TableSchema::new(["id", "f"]).with_unique_key(["id"]));
    let i = Value::Int64;
    let fine = Rows(vec![
        vec![vec![i(1), i(1)], vec![i(2), Value::Null]],
        vec![
            vec![i(1), Value::Float64(0.5)],
            vec![Value::Null, Value::Float64(f64::INFINITY)],
        ],
    ]);
    assert_eq!(
        premises::declared_state(Some(&schema), &shapes, &fine),
        State::Holds
    );
    assert_eq!(premises::nan_state(&shapes, &fine), State::Holds);
    let mut dup = fine.clone();
    dup.0[1].push(vec![i(1), Value::Float64(f64::NAN)]);
    assert!(
        matches!(premises::declared_state(Some(&schema), &shapes, &dup), State::Violated(m) if m.contains("repeats"))
    );
    assert!(matches!(
        premises::nan_state(&shapes, &dup),
        State::Violated(_)
    ));
    let mut orphan = fine.clone();
    orphan.0[0].push(vec![i(3), i(9)]);
    assert!(
        matches!(premises::declared_state(Some(&schema), &shapes, &orphan), State::Violated(m) if m.contains("no parent"))
    );
    let mut null = fine.clone();
    null.0[0].push(vec![Value::Null, i(1)]);
    assert!(
        matches!(premises::declared_state(Some(&schema), &shapes, &null), State::Violated(m) if m.contains("NULL"))
    );
    // messages carry names and row positions, never values
    if let State::Violated(m) = premises::declared_state(Some(&schema), &shapes, &orphan) {
        assert!(!m.contains('9'), "{m}");
    }
    let ps = vec![
        Premise::from_text(DECLARED_FACTS_NOTE, &[]),
        Premise::from_text(NAN_ASSUMPTION, &[]),
    ];
    let mut bad = dup.clone();
    bad.0[0].push(vec![i(3), i(9)]);
    let fixed = premises::repair(&ps, Some(&schema), &shapes, &bad).expect("repairable");
    assert!(fixed.row_count() < bad.row_count());
    assert_eq!(
        premises::declared_state(Some(&schema), &shapes, &fixed),
        State::Holds
    );
    assert_eq!(premises::nan_state(&shapes, &fixed), State::Holds);
    assert!(premises::repair(&ps, Some(&schema), &shapes, &fine).is_none());
    // a declared fact this check cannot evaluate is undecided, never assumed
    assert!(matches!(
        premises::declared_state(None, &shapes, &fine),
        State::Undecided(_)
    ));
}

#[test]
fn the_generator_is_seeded_and_covers_the_stress_values() {
    let shapes: Vec<Shape> = tables(&[
        (
            "t",
            &[
                ("i", "INT64"),
                ("f", "FLOAT64"),
                ("s", "STRING"),
                ("n", "NUMERIC"),
            ],
        ),
        ("u", &[("d", "DATE"), ("a", "ARRAY<INT64>")]),
    ])
    .iter()
    .map(|(n, c)| Shape::new(n, c).unwrap())
    .collect();
    let none = |_: &Rows| None;
    let a = generate::databases(&shapes, Bounds::SMALL, &none);
    let b = generate::databases(&shapes, Bounds::SMALL, &none);
    assert_eq!(a.len(), Bounds::SMALL.max_databases);
    // fingerprints compare floats by bit pattern (a NaN cell is not equal to itself)
    let same_db = |x: &generate::Generated, y: &generate::Generated| {
        x.rows.fingerprint() == y.rows.fingerprint() && x.recipe == y.recipe
    };
    assert!(a.iter().zip(&b).all(|(x, y)| same_db(x, y)));
    let other = generate::databases(
        &shapes,
        Bounds {
            seed: 304,
            max_databases: 400,
            ..Bounds::SMALL
        },
        &none,
    );
    let same = generate::databases(
        &shapes,
        Bounds {
            max_databases: 400,
            ..Bounds::SMALL
        },
        &none,
    );
    assert!(
        other.iter().zip(&same).any(|(x, y)| !same_db(x, y)),
        "the seed changes the random part"
    );
    assert_eq!(a[0].recipe, "empty");
    assert_eq!(a[0].rows.row_count(), 0);
    assert!(a.iter().any(|g| g.recipe.starts_with("duplicate")));
    assert!(a.iter().any(|g| g.recipe.starts_with("tie")));
    let cells: Vec<String> = same
        .iter()
        .flat_map(|g| {
            g.rows
                .0
                .iter()
                .flatten()
                .flatten()
                .map(generate::cell_text)
                .collect::<Vec<_>>()
        })
        .collect();
    let has = |v: Value| cells.contains(&generate::cell_text(&v));
    for v in [
        Value::Null,
        Value::Float64(f64::NAN),
        Value::Float64(f64::INFINITY),
        Value::Float64(f64::NEG_INFINITY),
        Value::Float64(-0.0),
        Value::Int64(1 << 53),
        Value::Int64((1 << 53) + 1),
        Value::Int64(i64::MAX),
        Value::Int64(i64::MIN),
        Value::str("A"),
        Value::str("a "),
        Value::numeric("99999999999999999999999999999.999999999"),
        Value::Array(vec![]),
    ] {
        assert!(has(v.clone()), "no generated cell {v:?}");
    }
    // a type without a pool makes the pair unsupported, never skipped
    assert!(Shape::new("g", &[("geo".into(), "GEOGRAPHY".into())]).is_err());
}

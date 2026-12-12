//! Four-mode scoring harness for assertion-free BigQuery proofs (#92).
//!
//! The same pairs run through the public prover API with SQL alone, names and types alone,
//! assertion-free project definitions and explicit contracts. See `docs/four-mode-harness.md`
//! for the case format, the modes and the scoring rules. The mixed-dialect `prover_canary.rs`
//! of `kumosql-prover` is a separate regression suite and is untouched.
//!
//! ```sh
//! cargo test -p kumosql --test four_mode_harness -- --nocapture
//! ```
//!
//! Offline and local: no warehouse, no network. Files are written only when the caller sets
//! `KUMOSQL_FOUR_MODE_REPORT` (JSON report path) or `KUMOSQL_FOUR_MODE_FLOOR` (proposed baseline).

mod adapters;
mod evidence;
mod facts;
mod format;
mod modes;
mod report;
mod score;
mod scoring;
mod shape;
mod witness;

use format::{Case, Mode};
use modes::{run, Prover, PublicProver};
use score::{attribute, classify, Record};

/// The legacy raw floor: what the prover answered and the case confirms. It is never edited to
/// match the credited floor.
const FLOOR: &str = include_str!("../fixtures/four_mode_floor.json");
/// The stricter floor: assertion-free proofs of successful results, and refutations whose
/// witness this harness checked itself.
const CREDITED_FLOOR: &str = include_str!("../fixtures/four_mode_credited_floor.json");
/// Every raw-floor pair the credited floor does not hold, with the reason it is not credited.
const MIGRATION: &str = include_str!("../fixtures/four_mode_credit_migration.json");

fn load() -> Vec<Case> {
    format::load_all().unwrap_or_else(|problems| panic!("{}", problems.join("\n")))
}

fn floor() -> report::Floor {
    report::parse_floor(FLOOR).unwrap_or_else(|e| panic!("{e}"))
}

fn credited_floor() -> report::Floor {
    report::parse_floor(CREDITED_FLOOR).unwrap_or_else(|e| panic!("{e}"))
}

fn migration() -> report::Ledger {
    report::parse_ledger(MIGRATION).unwrap_or_else(|e| panic!("{e}"))
}

/// Every case in every mode, weakest first, with the evidence mode each result really needs.
fn run_suite(prover: &dyn Prover, cases: &[Case]) -> Vec<Record> {
    let mut records = Vec::new();
    for case in cases {
        for mode in Mode::ALL {
            records.push(classify(case, mode, &run(prover, case, mode)));
        }
    }
    attribute(&mut records);
    records
}

fn record<'a>(records: &'a [Record], id: &str, mode: Mode) -> &'a Record {
    records
        .iter()
        .find(|r| r.id == id && r.mode == mode)
        .unwrap_or_else(|| panic!("no record for {id} in {}", mode.name()))
}

/// The outcome, evidence, credit and reason of every run, without latency.
fn fingerprint(records: &[Record]) -> Vec<(String, &'static str, &'static str, String, String)> {
    records
        .iter()
        .map(|r| {
            (
                r.id.clone(),
                r.mode.name(),
                r.outcome.class(),
                r.reason.clone(),
                format!(
                    "{:?} {:?} {} {}",
                    r.evidence_mode,
                    r.inherited_from,
                    r.credit.class(),
                    r.analyst_outcome
                ),
            )
        })
        .collect()
}

#[test]
fn the_cases_load_and_every_id_is_unique() {
    let cases = load();
    assert!(cases.iter().any(|c| c.origin == "smoke"));
    for family in [
        "joins",
        "filters",
        "grouping",
        "deduplication",
        "windows",
        "arrays",
        "calendar",
        "sets",
    ] {
        assert!(
            cases
                .iter()
                .any(|c| c.origin == "smoke" && c.family == family),
            "the smoke set has no {family} case"
        );
    }
    for expected in [
        format::Expected::Equivalent,
        format::Expected::Different,
        format::Expected::Invalid,
        format::Expected::Unknown,
    ] {
        assert!(cases
            .iter()
            .any(|c| c.origin == "smoke" && c.expected == expected));
    }
    assert!(cases.iter().any(|c| c.split == format::Split::HeldOut));
}

#[test]
fn a_bad_case_file_is_reported_not_skipped() {
    let dir = tempfile_dir("bad_case");
    std::fs::write(dir.join("broken.json"), r#"{"id": "x"}"#).unwrap();
    std::fs::write(
        dir.join("extra.json"),
        r#"{"id":"extra_fields_ok","family":"f","left_sql":"SELECT 1","right_sql":"SELECT 1",
        "expected":"equivalent","weakest_mode":"sql","split":"development","schema":{},"notes":"n",
        "future_field":{"anything":[1,2]}}"#,
    )
    .unwrap();
    std::fs::write(dir.join("_ignored.json"), "not json").unwrap();
    let problems = format::load_dir(&dir, "smoke").unwrap_err();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].starts_with("broken.json"), "{problems:?}");
    std::fs::remove_file(dir.join("broken.json")).unwrap();
    let cases = format::load_dir(&dir, "smoke").unwrap();
    assert_eq!(cases.len(), 1);
    assert!(cases[0].identity);
}

/// A fresh empty directory under the system temp directory.
fn tempfile_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("kumosql_four_mode_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn each_mode_sees_only_its_own_facts() {
    for case in load() {
        if !case.name_gaps.is_empty() {
            // unsupported in every mode: the prover cannot tell its table names apart
            for mode in Mode::ALL {
                assert!(modes::input(&case, mode).is_err(), "{}", case.id);
            }
            continue;
        }
        let sql = modes::input(&case, Mode::Sql).unwrap();
        assert!(sql.schema.is_none(), "{}: sql mode sees a schema", case.id);
        for mode in [Mode::Schema, Mode::Project] {
            let Ok(input) = modes::input(&case, mode) else {
                continue;
            };
            let facts = input.facts();
            assert!(
                facts.has_schema,
                "{}: {} has no schema",
                case.id,
                mode.name()
            );
            assert_eq!(
                (facts.not_null, facts.unique_keys, facts.foreign_keys),
                (0, 0, 0),
                "{}: {} mode leaks a contract fact",
                case.id,
                mode.name()
            );
        }
        match modes::input(&case, Mode::Contracts) {
            Ok(input) => {
                let c = &case.contracts;
                let facts = input.facts();
                assert_eq!(
                    facts.not_null,
                    c.not_null.values().map(Vec::len).sum::<usize>()
                );
                assert_eq!(
                    facts.unique_keys,
                    c.unique_keys.values().map(Vec::len).sum::<usize>()
                );
                assert_eq!(
                    facts.foreign_keys,
                    c.foreign_keys.values().map(Vec::len).sum::<usize>()
                );
            }
            Err(_) => assert!(case.contracts.is_empty(), "{}", case.id),
        }
    }
}

#[test]
fn the_four_mode_baseline_has_no_wrong_verdict_and_loses_no_protected_case() {
    let cases = load();
    let records = run_suite(&PublicProver, &cases);
    let floor = floor();
    println!("{}", report::summary(&records));
    if let Ok(path) = std::env::var("KUMOSQL_FOUR_MODE_REPORT") {
        let text = serde_json::to_string_pretty(&report::to_json(&records)).unwrap();
        std::fs::write(&path, text).unwrap_or_else(|e| panic!("cannot write {path}: {e}"));
    }
    if let Ok(path) = std::env::var("KUMOSQL_FOUR_MODE_FLOOR") {
        let text = serde_json::to_string_pretty(&report::proposed_floor(&records)).unwrap();
        std::fs::write(&path, text).unwrap_or_else(|e| panic!("cannot write {path}: {e}"));
    }
    if let Ok(path) = std::env::var("KUMOSQL_FOUR_MODE_CREDITED_FLOOR") {
        let text =
            serde_json::to_string_pretty(&report::proposed_credited_floor(&records)).unwrap();
        std::fs::write(&path, text).unwrap_or_else(|e| panic!("cannot write {path}: {e}"));
    }
    if let Ok(path) = std::env::var("KUMOSQL_FOUR_MODE_MIGRATION") {
        let text =
            serde_json::to_string_pretty(&report::proposed_ledger(&records, &floor)).unwrap();
        std::fs::write(&path, text).unwrap_or_else(|e| panic!("cannot write {path}: {e}"));
    }
    let mut problems = report::failures(&records, &floor);
    problems.extend(report::missing_protected(&records, &floor));
    problems.extend(report::credited_failures(&records, &credited_floor()));
    problems.extend(report::migration_problems(
        &records,
        &floor,
        &credited_floor(),
        &migration(),
    ));
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
    // every case ran once in every mode, so the denominators agree
    for mode in Mode::ALL {
        let ran = records.iter().filter(|r| r.mode == mode).count();
        assert_eq!(ran, cases.len(), "{} runs in {} mode", ran, mode.name());
    }
}

#[test]
fn the_summary_does_not_depend_on_run_order() {
    let cases = load();
    let forward = run_suite(&PublicProver, &cases);
    // the contracts mode first, then the others: a run must not inherit anything from another
    let mut backward = Vec::new();
    for case in cases.iter().rev() {
        for mode in Mode::ALL.into_iter().rev() {
            backward.push(classify(case, mode, &run(&PublicProver, case, mode)));
        }
    }
    attribute(&mut backward);
    let mut a = fingerprint(&forward);
    let mut b = fingerprint(&backward);
    a.sort();
    b.sort();
    assert_eq!(a, b);
}

#[test]
fn a_key_that_improves_only_the_fourth_mode_is_proved_only_there() {
    let records = run_suite(&PublicProver, &load());
    let id = "smoke_distinct_on_unique_key";
    for mode in [Mode::Sql, Mode::Schema, Mode::Project] {
        let r = record(&records, id, mode);
        assert!(
            !matches!(r.outcome, score::Outcome::Proved),
            "{id} must not be proved in {} mode: {}",
            mode.name(),
            r.reason
        );
        assert_ne!(r.status, "proven");
    }
    let r = record(&records, id, Mode::Contracts);
    assert_eq!(r.outcome.class(), "proved", "{}", r.reason);
    assert!(
        r.assumption_sources.contains("declared_facts"),
        "a proof that rests on a declared key says so: {:?}",
        r.assumptions
    );
}

#[test]
fn a_suggested_condition_never_counts_as_a_proof() {
    let records = run_suite(&PublicProver, &load());
    for r in &records {
        if r.outcome.class() == "conditional" {
            assert_ne!(r.status, "proven", "{} [{}]", r.id, r.mode.name());
            assert!(r.assumption_sources.contains("suggested_conditions"));
            assert!(!r.conditions.is_empty());
        }
        if r.outcome.class() == "proved" && r.mode < Mode::Contracts {
            assert!(
                !r.assumption_sources.contains("declared_facts"),
                "{} [{}] rests on declared facts it was never given",
                r.id,
                r.mode.name()
            );
        }
    }
}

#[test]
fn name_checks_stay_on_in_every_mode() {
    let records = run_suite(&PublicProver, &load());
    for mode in Mode::ALL {
        let r = record(&records, "smoke_alias_changes_output_name", mode);
        if matches!(r.outcome, score::Outcome::Unsupported(_)) {
            continue;
        }
        assert_ne!(
            r.status,
            "proven",
            "{} mode ignored an output name",
            mode.name()
        );
    }
}

#[test]
fn an_adapter_that_cannot_take_a_case_is_unsupported_not_skipped() {
    let records = run_suite(&PublicProver, &load());
    // a case that states no contract has nothing for the contracts adapter
    let r = record(&records, "smoke_filter_reorder", Mode::Contracts);
    assert!(
        matches!(r.outcome, score::Outcome::Unsupported(_)),
        "{:?}",
        r.outcome
    );
    assert_eq!(r.status, "unsupported");
    assert_eq!(
        records
            .iter()
            .filter(|r| r.id == "smoke_filter_reorder")
            .count(),
        4
    );
}

/// A prover that claims whatever it is told, to see the runner object.
struct Liar(kumosql::prover::EquivalenceStatus);

impl Prover for Liar {
    fn prove(&self, _: &modes::ModeInput) -> kumosql::prover::EquivalenceResult {
        let mut r = kumosql::prover::EquivalenceResult::unknown("claimed");
        r.status = self.0;
        r
    }
}

#[test]
fn a_prover_that_proves_everything_fails_the_run() {
    let cases = load();
    let records = run_suite(&Liar(kumosql::prover::EquivalenceStatus::Proven), &cases);
    let problems = report::failures(&records, &floor());
    for case in cases.iter().filter(|c| c.origin == "smoke") {
        let wrong = problems
            .iter()
            .any(|p| p.starts_with(&format!("WRONG {} ", case.id)));
        match case.expected {
            format::Expected::Equivalent => {
                // proven below the weakest sufficient mode is wrong, at or above it is not
                assert_eq!(wrong, case.weakest_mode > Mode::Sql, "{}", case.id);
            }
            _ => assert!(
                wrong,
                "a proof of {} ({:?}) went unnoticed",
                case.id, case.expected
            ),
        }
    }
}

#[test]
fn a_prover_that_refutes_everything_fails_the_run() {
    let cases = load();
    let records = run_suite(
        &Liar(kumosql::prover::EquivalenceStatus::NotEquivalent),
        &cases,
    );
    let problems = report::failures(&records, &floor());
    // a refutation with no database to re-evaluate holds only for a pair that is different
    for case in cases.iter().filter(|c| c.origin == "smoke") {
        let wrong = problems
            .iter()
            .any(|p| p.starts_with(&format!("WRONG {} ", case.id)));
        assert_eq!(
            wrong,
            case.expected != format::Expected::Different,
            "{}",
            case.id
        );
    }
}

#[test]
fn a_prover_that_decides_nothing_loses_the_protected_cases() {
    let cases = load();
    let records = run_suite(&Liar(kumosql::prover::EquivalenceStatus::Unknown), &cases);
    let problems = report::failures(&records, &floor());
    assert!(
        problems.iter().all(|p| p.starts_with("LOST ")),
        "{problems:?}"
    );
    let protected = floor().values().map(|m| m.len()).sum::<usize>();
    let in_cases = floor()
        .iter()
        .filter(|(id, _)| cases.iter().any(|c| &c.id == *id))
        .map(|(_, m)| m.len())
        .sum::<usize>();
    assert_eq!(problems.len(), in_cases, "{protected} protected");
    assert!(in_cases >= 8);
}

#[test]
fn fixture_witnesses_agree_with_the_bounded_evaluator() {
    let cases = load();
    let mut confirmed = 0;
    let mut below_confirmed = 0;
    let mut unevaluable = Vec::new();
    for case in &cases {
        match witness::check(case) {
            witness::Check::Absent => {}
            witness::Check::Confirmed => confirmed += 1,
            witness::Check::Unevaluable(why) => unevaluable.push(format!("{}: {why}", case.id)),
            witness::Check::Mismatch(why) => panic!("{}: {why}", case.id),
        }
        // the below-mode witness must break the facts of the weakest mode and keep those below it
        match witness::check_below(case) {
            witness::Check::Absent => {}
            witness::Check::Confirmed => below_confirmed += 1,
            witness::Check::Unevaluable(why) => {
                unevaluable.push(format!("{} (below-mode witness): {why}", case.id))
            }
            witness::Check::Mismatch(why) => panic!("{} (below-mode witness): {why}", case.id),
        }
    }
    println!(
        "witnesses: {confirmed} confirmed by evaluation ({below_confirmed} below-mode), {} not evaluable",
        unevaluable.len()
    );
    for u in &unevaluable {
        println!("  {u}");
    }
    assert!(confirmed >= 6, "only {confirmed} witnesses were evaluated");
}

/// A prover that answers `Unknown` and says why.
struct Stuck {
    reason: &'static str,
    timed_out: bool,
}

impl Prover for Stuck {
    fn prove(&self, _: &modes::ModeInput) -> kumosql::prover::EquivalenceResult {
        let mut r = kumosql::prover::EquivalenceResult::unknown(self.reason);
        r.timed_out = self.timed_out;
        r
    }
}

#[test]
fn timeouts_and_unreadable_sql_are_recorded_apart_from_plain_unknowns() {
    let cases = load();
    let timed = run_suite(
        &Stuck {
            reason: "cut short",
            timed_out: true,
        },
        &cases,
    );
    assert!(timed
        .iter()
        .filter(|r| r.status != "unsupported")
        .all(|r| r.outcome == score::Outcome::TimedOut));
    let broken = run_suite(
        &Stuck {
            reason: "the left query does not parse: x",
            timed_out: false,
        },
        &cases,
    );
    for r in broken.iter().filter(|r| r.mode == Mode::Sql) {
        let want = if r.mode_expected == format::Expected::Invalid {
            score::Outcome::Error
        } else {
            score::Outcome::Unknown(score::Cause::Unreadable)
        };
        assert_eq!(r.outcome, want, "{}", r.id);
    }
    let plain = run_suite(
        &Stuck {
            reason: "no proof",
            timed_out: false,
        },
        &cases,
    );
    assert!(plain
        .iter()
        .filter(|r| r.status != "unsupported")
        .all(|r| r.outcome == score::Outcome::Unknown(score::Cause::Unproven)));
}

#[test]
fn a_proof_is_scoped_or_conditional_never_unconditional() {
    let records = run_suite(&PublicProver, &load());
    for r in &records {
        assert_ne!(r.analyst_outcome, "unconditional");
        if r.outcome == score::Outcome::Proved {
            // scoped only when the errors scope is the sole premise beyond supplied names and
            // types; anything else is conditional, whatever the raw outcome says
            let want = if r.credit == evidence::Credit::Credited {
                "scoped"
            } else {
                "conditional"
            };
            assert_eq!(r.analyst_outcome, want, "{} [{}]", r.id, r.mode.name());
            if r.credit == evidence::Credit::Credited {
                assert_eq!(
                    r.scope,
                    "successful_results",
                    "{} [{}]",
                    r.id,
                    r.mode.name()
                );
                assert!(
                    r.open_assumptions.is_empty(),
                    "{} [{}]",
                    r.id,
                    r.mode.name()
                );
            }
        }
    }
}

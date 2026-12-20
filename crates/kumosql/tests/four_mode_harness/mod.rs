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
mod certificates;
pub(crate) mod evidence;
pub(crate) mod facts;
pub(crate) mod format;
pub(crate) mod modes;
mod report;
pub(crate) mod score;
mod scoring;
pub(crate) mod shape;
pub(crate) mod witness;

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

/// The two #171 synthetic pairs and controls around them, as harness cases. They are not part
/// of the benchmark: they only show that the certificate path counts what it should.
fn certificate_controls() -> Vec<Case> {
    let case = |id: &str, left: &str, right: &str, expected: &str, schema: serde_json::Value| {
        let text = serde_json::json!({
            "id": id, "family": "certificate_control", "left_sql": left, "right_sql": right,
            "expected": expected, "weakest_mode": "schema", "split": "development",
            "schema": schema, "notes": "Synthetic control for #177, reasoned by hand.",
        });
        format::parse_checked(&text.to_string(), "smoke").unwrap()
    };
    let orders = serde_json::json!({"orders": {"id": "INT64", "k": "INT64"}});
    let joined =
        serde_json::json!({"orders": {"id": "INT64", "k": "INT64"}, "dim": {"k": "INT64"}});
    let qualified = serde_json::json!({"shop.orders": {"id": "INT64", "k": "INT64"}, "shop.dim": {"k": "INT64"}});
    vec![
        case(
            "control_grouped_left",
            "SELECT o.id FROM orders o LEFT JOIN (SELECT k FROM dim GROUP BY k) d ON o.k = d.k",
            "SELECT o.id FROM orders o",
            "equivalent",
            joined.clone(),
        ),
        // the simpler side first: only the right-to-left direction can record
        case(
            "control_weaker_filter",
            "SELECT id FROM orders WHERE k > 10",
            "SELECT id FROM orders WHERE k > 10 AND k > 5",
            "equivalent",
            orders.clone(),
        ),
        // equivalent, but no v1 certificate rule covers it
        case(
            "control_outside_scope",
            "SELECT id FROM orders WHERE k > 10",
            "SELECT id FROM orders WHERE 10 < k",
            "equivalent",
            orders.clone(),
        ),
        // the stronger conjunct dropped: different, so nothing may certify it
        case(
            "control_stronger_filter_dropped",
            "SELECT id FROM orders WHERE k > 5 AND k > 10",
            "SELECT id FROM orders WHERE k > 5",
            "different",
            orders,
        ),
        // the grouped pair over dataset-qualified tables declared with the same names
        case(
            "control_grouped_left_qualified",
            "SELECT o.id FROM shop.orders o LEFT JOIN (SELECT k FROM shop.dim GROUP BY k) d ON o.k = d.k",
            "SELECT o.id FROM shop.orders o",
            "equivalent",
            qualified,
        ),
        // qualified SQL against unqualified declarations: the prover may resolve by suffix, a
        // certificate looks names up exactly, so this must never certify
        case(
            "control_qualified_sql_unqualified_schema",
            "SELECT id FROM shop.orders WHERE k > 10 AND k > 5",
            "SELECT id FROM shop.orders WHERE k > 10",
            "equivalent",
            joined,
        ),
    ]
}

fn certificate_schema(tables: &[(&str, &[(&str, &str)])]) -> kumosql::prover::ProverSchema {
    let mut schema = kumosql::prover::ProverSchema::new();
    for (table, columns) in tables {
        schema.add_table(
            table,
            kumosql::prover::TableSchema::new(columns.iter().map(|(c, _)| *c))
                .with_types(columns.iter().copied()),
        );
    }
    schema
}

/// Where a control certified, whether in the denominator (proven) or outside it (unproven).
type Certified<'a> = (
    certificates::Direction,
    &'a kumosql::prover::certificate::Certificate,
    &'a str,
    &'a str,
);

fn certified<'a>(
    coverage: &'a certificates::Coverage,
    id: &str,
    mode: Mode,
) -> Option<Certified<'a>> {
    use certificates::Path;
    if let Some(e) = coverage
        .entries
        .iter()
        .find(|e| e.id == id && e.mode == mode)
    {
        let Path::Replayed { direction, .. } = &e.path else {
            return None;
        };
        let (cert, before, after, _) = e.bound.as_ref()?;
        return Some((*direction, cert, before, after));
    }
    let u = coverage
        .unproved
        .iter()
        .find(|u| u.id == id && u.mode == mode)?;
    u.replays.then_some((
        u.direction,
        &u.certificate,
        u.before.as_str(),
        u.after.as_str(),
    ))
}

fn control_coverage() -> (Vec<Case>, certificates::Coverage) {
    let cases = certificate_controls();
    let records = run_suite(&PublicProver, &cases);
    let coverage = certificates::measure(&cases, &records);
    (cases, coverage)
}

#[test]
fn certificate_coverage_controls_are_live() {
    use certificates::{Direction, Path};
    use kumosql::prover::certificate::replay;
    let (cases, coverage) = control_coverage();
    println!("{}", coverage.summary());
    assert!(coverage.problems().is_empty(), "{:?}", coverage.problems());
    let path = |id: &str, mode: Mode| {
        coverage
            .entries
            .iter()
            .find(|e| e.id == id && e.mode == mode)
            .map(|e| &e.path)
    };
    // in scope with a schema: recorded and replayed in the direction the rule allows. The prover
    // need not prove an in-scope pair; if it does not, the certificate is reported outside the
    // denominator rather than credited, so look in both places.
    for mode in [Mode::Schema, Mode::Project] {
        for id in ["control_grouped_left", "control_grouped_left_qualified"] {
            let found = certified(&coverage, id, mode);
            assert!(
                matches!(found, Some((Direction::LeftToRight, ..))),
                "{id} {mode:?}"
            );
        }
        let filter = certified(&coverage, "control_weaker_filter", mode);
        assert!(
            matches!(filter, Some((Direction::RightToLeft, ..))),
            "{mode:?}"
        );
        // the weaker-filter pair is proven, so it is in the denominator and credited there
        assert!(
            matches!(
                path("control_weaker_filter", mode),
                Some(Path::Replayed { .. })
            ),
            "{mode:?}"
        );
        assert_eq!(
            path("control_outside_scope", mode),
            Some(&Path::OutsideScope),
            "a proven pair outside the rules is a gap, not a certificate"
        );
        // exact table lookup: a suffix match is never certified, proven or not. The harness takes
        // the case (no name gap), so the check is not vacuous.
        let suffix = cases
            .iter()
            .find(|c| c.id == "control_qualified_sql_unqualified_schema")
            .unwrap();
        assert!(modes::input(suffix, mode).is_ok());
        assert!(certified(&coverage, "control_qualified_sql_unqualified_schema", mode).is_none());
        if let Some(p) = path("control_qualified_sql_unqualified_schema", mode) {
            assert_eq!(p, &Path::OutsideScope);
        }
        assert!(!coverage
            .unproved
            .iter()
            .any(|u| u.id == "control_qualified_sql_unqualified_schema"));
    }
    // without a schema nothing records, so a proof there is a gap and never certified
    for e in coverage.entries.iter().filter(|e| e.mode == Mode::Sql) {
        assert_eq!(e.path, Path::NoSchema, "{}", e.id);
    }
    // a different pair is neither proven nor certified; only in-scope controls may be certified
    // without a proof, and problems() already required each to replay and be equivalent
    assert!(coverage
        .entries
        .iter()
        .all(|e| e.id != "control_stronger_filter_dropped"));
    for u in &coverage.unproved {
        assert!(
            [
                "control_grouped_left",
                "control_grouped_left_qualified",
                "control_weaker_filter"
            ]
            .contains(&u.id.as_str()),
            "{}",
            u.id
        );
    }
    // the certificates equal, as parsed JSON values, the committed fixtures the #171 Lean trial
    // reads. This is not byte equality: the files' whitespace and line endings are not compared,
    // and the Lean adapter decodes the JSON rather than hashing the file.
    let fixture = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap();
    for (id, text) in [
        (
            "control_grouped_left",
            include_str!("../../../kumosql-prover/tests/fixtures/grouped_left_certificate.json"),
        ),
        (
            "control_weaker_filter",
            include_str!("../../../kumosql-prover/tests/fixtures/filter_certificate.json"),
        ),
    ] {
        let (_, cert, before, after) = certified(&coverage, id, Mode::Schema).unwrap();
        assert_eq!(serde_json::to_value(cert).unwrap(), fixture(text), "{id}");
        // and they bind their inputs: swapped or foreign SQL is refused
        let options = kumosql::prover::ProveOptions {
            schema: modes::input(cases.iter().find(|c| c.id == id).unwrap(), Mode::Schema)
                .unwrap()
                .schema,
            ..Default::default()
        };
        assert!(replay(cert, after, before, &options).is_err(), "{id}");
        assert!(
            replay(cert, before, "SELECT id FROM orders", &options).is_err(),
            "{id}"
        );
    }
    // the qualified certificate binds qualified names: it is not the unqualified one, and it
    // does not replay on the unqualified SQL and schema
    let (_, plain, plain_before, plain_after) =
        certified(&coverage, "control_grouped_left", Mode::Schema).unwrap();
    let (_, shop, shop_before, shop_after) =
        certified(&coverage, "control_grouped_left_qualified", Mode::Schema).unwrap();
    assert!(
        plain != shop,
        "qualified and plain certificates must differ"
    );
    let joined = certificate_schema(&[
        ("orders", &[("id", "INT64"), ("k", "INT64")]),
        ("dim", &[("k", "INT64")]),
    ]);
    let qualified = certificate_schema(&[
        ("shop.orders", &[("id", "INT64"), ("k", "INT64")]),
        ("shop.dim", &[("k", "INT64")]),
    ]);
    let with = |schema: &kumosql::prover::ProverSchema| kumosql::prover::ProveOptions {
        schema: Some(schema.clone()),
        ..Default::default()
    };
    replay(shop, shop_before, shop_after, &with(&qualified)).unwrap();
    assert!(replay(shop, plain_before, plain_after, &with(&joined)).is_err());
    assert!(replay(shop, shop_before, shop_after, &with(&joined)).is_err());
    assert!(replay(plain, plain_before, plain_after, &with(&qualified)).is_err());
    // exact lookup, checked directly so the harness's own name checks cannot make it vacuous:
    // qualified SQL never records against unqualified declarations, nor the reverse
    use kumosql::prover::certificate::record;
    assert!(record(shop_before, shop_after, &with(&joined)).is_err());
    assert!(record(plain_before, plain_after, &with(&qualified)).is_err());
    assert!(record(
        "SELECT id FROM shop.orders WHERE k > 10 AND k > 5",
        "SELECT id FROM shop.orders WHERE k > 10",
        &with(&joined)
    )
    .is_err());
    // mismatched options: names off, ordered rows, extended syntax, tie breaking, no schema
    replay(plain, plain_before, plain_after, &with(&joined)).unwrap();
    let changes: [fn(&mut kumosql::prover::ProveOptions); 5] = [
        |o: &mut kumosql::prover::ProveOptions| o.compare_names = false,
        |o: &mut kumosql::prover::ProveOptions| o.ignore_row_order = false,
        |o: &mut kumosql::prover::ProveOptions| o.extended_syntax = true,
        |o: &mut kumosql::prover::ProveOptions| o.same_tie_breaking = true,
        |o: &mut kumosql::prover::ProveOptions| o.schema = None,
    ];
    for change in changes {
        let mut options = with(&joined);
        change(&mut options);
        assert!(replay(plain, plain_before, plain_after, &options).is_err());
    }
    // mismatched schema: another type, another column order, a missing table. An unrelated
    // extra table is not bound, so it does not change the certificate.
    for schema in [
        certificate_schema(&[
            ("orders", &[("id", "INT64"), ("k", "STRING")]),
            ("dim", &[("k", "INT64")]),
        ]),
        certificate_schema(&[
            ("orders", &[("k", "INT64"), ("id", "INT64")]),
            ("dim", &[("k", "INT64")]),
        ]),
        certificate_schema(&[
            ("orders", &[("id", "INT64"), ("k", "INT64")]),
            ("dim", &[("k", "STRING")]),
        ]),
        certificate_schema(&[("orders", &[("id", "INT64"), ("k", "INT64")])]),
    ] {
        assert!(replay(plain, plain_before, plain_after, &with(&schema)).is_err());
    }
    let extra = certificate_schema(&[
        ("orders", &[("id", "INT64"), ("k", "INT64")]),
        ("dim", &[("k", "INT64")]),
        ("unrelated", &[("x", "STRING")]),
    ]);
    replay(plain, plain_before, plain_after, &with(&extra)).unwrap();
}

#[test]
fn coverage_problems_catch_unreplayable_or_unsafe_recordings() {
    use certificates::Path;
    let (_, mut coverage) = control_coverage();
    assert!(coverage.problems().is_empty());
    // a recording for an unproven run that does not replay
    let index = coverage
        .unproved
        .iter()
        .position(|u| u.id == "control_grouped_left")
        .or((!coverage.unproved.is_empty()).then_some(0));
    if let Some(i) = index {
        coverage.unproved[i].replays = false;
        assert_eq!(coverage.problems().len(), 1, "{:?}", coverage.problems());
        coverage.unproved[i].replays = true;
        // and one for a pair that is not expected equivalent
        coverage.unproved[i].expected = format::Expected::Different;
        assert_eq!(coverage.problems().len(), 1, "{:?}", coverage.problems());
        coverage.unproved[i].expected = format::Expected::Equivalent;
    } else {
        // the prover now proves every in-scope control: build the unproven entry by hand
        let (_, cert, before, after) =
            certified(&coverage, "control_grouped_left", Mode::Schema).unwrap();
        let fake = certificates::Unproved {
            id: "control_grouped_left".into(),
            mode: Mode::Schema,
            expected: format::Expected::Equivalent,
            status: "unknown",
            direction: certificates::Direction::LeftToRight,
            certificate: cert.clone(),
            before: before.into(),
            after: after.into(),
            replays: false,
        };
        coverage.unproved.push(fake);
        assert_eq!(coverage.problems().len(), 1, "{:?}", coverage.problems());
        coverage.unproved.pop();
    }
    assert!(coverage.problems().is_empty());
    // a proven run whose recording does not replay
    let e = coverage
        .entries
        .iter_mut()
        .find(|e| matches!(e.path, Path::Replayed { .. }))
        .unwrap();
    e.path = Path::ReplayFailed {
        direction: certificates::Direction::RightToLeft,
    };
    assert_eq!(coverage.problems().len(), 1, "{:?}", coverage.problems());
    // an empty denominator
    coverage.entries.clear();
    assert_eq!(
        coverage.problems(),
        vec!["no successful verdict to measure".to_string()]
    );
}

/// The fixed benchmark directories, read without the override `corpus_dir` honors.
fn fixed_benchmark_dirs() -> [(std::path::PathBuf, &'static str); 2] {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    [
        (format::smoke_dir(), "smoke"),
        (
            root.join("../kumosql-prover/tests/fixtures/bigquery_v1"),
            "corpus",
        ),
    ]
}

/// The committed case inventory of the fixed benchmark: origin -> case ids. It is pinned apart
/// from the directories, so a case file deleted from disk is still expected. Regenerate it only
/// as a reviewed change when cases are added or removed on purpose.
const INVENTORY: &str = include_str!("../fixtures/certificate_coverage_inventory.json");

type Inventory = std::collections::BTreeMap<String, std::collections::BTreeSet<String>>;

fn inventory() -> Inventory {
    serde_json::from_str(INVENTORY).expect("certificate_coverage_inventory.json")
}

fn benchmark_problems_with(
    cases: &[Case],
    dirs: &[(std::path::PathBuf, &'static str)],
    override_set: bool,
    inventory: &Inventory,
) -> Vec<String> {
    let dirs: Vec<(&std::path::Path, &'static str)> =
        dirs.iter().map(|(d, o)| (d.as_path(), *o)).collect();
    let floor = floor();
    certificates::benchmark_problems(
        &dirs,
        override_set,
        inventory,
        cases,
        floor.keys().map(String::as_str),
    )
}

fn benchmark_problems(
    cases: &[Case],
    dirs: &[(std::path::PathBuf, &'static str)],
    override_set: bool,
) -> Vec<String> {
    benchmark_problems_with(cases, dirs, override_set, &inventory())
}

#[test]
fn the_coverage_baseline_fails_closed_on_a_missing_or_incomplete_benchmark() {
    let override_set = std::env::var_os("KUMOSQL_FOUR_MODE_CORPUS").is_some();
    let cases = load();
    let dirs = fixed_benchmark_dirs();
    let ok = benchmark_problems(&cases, &dirs, override_set);
    assert!(ok.is_empty(), "{ok:?}");
    // an override is refused
    assert!(!benchmark_problems(&cases, &dirs, true).is_empty());
    // an absent corpus directory, which `corpus_dir` would silently skip
    let absent = [
        dirs[0].clone(),
        (dirs[1].0.join("no_such_directory"), "corpus"),
    ];
    assert!(benchmark_problems(&cases, &absent, false)
        .iter()
        .any(|p| p.contains("is missing")));
    // the corpus not loaded at all, as `load_all` does when the directory is absent
    let smoke_only: Vec<Case> = load_dir_smoke_only(&cases);
    let problems = benchmark_problems(&smoke_only, &dirs, false);
    assert!(
        problems.iter().any(|p| p.contains("was not loaded")),
        "{problems:?}"
    );
    // one corpus case and one protected smoke case dropped
    for origin in ["corpus", "smoke"] {
        let dropped = cases.iter().position(|c| c.origin == origin).unwrap();
        let mut partial = load();
        let gone = partial.remove(dropped).id;
        let problems = benchmark_problems(&partial, &dirs, false);
        assert!(problems.iter().any(|p| p.contains(&gone)), "{problems:?}");
    }
    let protected_smoke = floor()
        .keys()
        .find(|id| cases.iter().any(|c| &c.id == *id && c.origin == "smoke"))
        .unwrap()
        .clone();
    let partial: Vec<Case> = load()
        .into_iter()
        .filter(|c| c.id != protected_smoke)
        .collect();
    assert!(benchmark_problems(&partial, &dirs, false)
        .iter()
        .any(|p| p == &format!("protected case {protected_smoke} is missing")));
    // the inventory is the whole benchmark, origins included
    let pinned = inventory();
    assert_eq!(
        pinned.keys().map(String::as_str).collect::<Vec<_>>(),
        ["corpus", "smoke"]
    );
    assert_eq!(
        pinned.values().map(|ids| ids.len()).sum::<usize>(),
        cases.len()
    );
    // a case file removed from disk is no longer listed or loaded, so the directory check sees
    // agreement; with no directory check at all, the inventory alone still reports an
    // unprotected case of either origin as missing
    let protected = floor();
    for origin in ["corpus", "smoke"] {
        let gone = cases
            .iter()
            .find(|c| c.origin == origin && !protected.contains_key(&c.id))
            .unwrap_or_else(|| panic!("no unprotected {origin} case"))
            .id
            .clone();
        let partial: Vec<Case> = load().into_iter().filter(|c| c.id != gone).collect();
        let problems = benchmark_problems_with(&partial, &[], false, &pinned);
        assert_eq!(
            problems,
            vec![format!("inventory {origin} case {gone} is missing")],
            "{origin}"
        );
    }
    // and a case the inventory does not list is reported, as is an origin it does not know
    let mut short = pinned.clone();
    let extra = short.get_mut("corpus").unwrap().pop_first().unwrap();
    assert_eq!(
        benchmark_problems_with(&cases, &[], false, &short),
        vec![format!("corpus case {extra} is not in the inventory")]
    );
    let mut no_smoke = pinned.clone();
    no_smoke.remove("smoke");
    assert!(benchmark_problems_with(&cases, &[], false, &no_smoke)
        .iter()
        .any(|p| p.contains("outside the inventory")));
    assert!(!benchmark_problems_with(&cases, &[], false, &Inventory::new()).is_empty());
}

fn load_dir_smoke_only(cases: &[Case]) -> Vec<Case> {
    let keep: std::collections::BTreeSet<&str> = cases
        .iter()
        .filter(|c| c.origin == "smoke")
        .map(|c| c.id.as_str())
        .collect();
    load()
        .into_iter()
        .filter(|c| keep.contains(c.id.as_str()))
        .collect()
}

#[test]
fn independent_proof_path_coverage_of_proven_verdicts() {
    let cases = load();
    let problems = benchmark_problems(
        &cases,
        &fixed_benchmark_dirs(),
        std::env::var_os("KUMOSQL_FOUR_MODE_CORPUS").is_some(),
    );
    assert!(
        problems.is_empty(),
        "not the fixed benchmark:\n{}",
        problems.join("\n")
    );
    let records = run_suite(&PublicProver, &cases);
    let coverage = certificates::measure(&cases, &records);
    println!("{}", coverage.summary());
    if let Ok(path) = std::env::var("KUMOSQL_GROUP_DISTINCT_REPORT") {
        let report = certificates::group_distinct_report(&cases, &records);
        std::fs::write(path, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
    }
    if let Ok(path) = std::env::var("KUMOSQL_CERTIFICATE_COVERAGE_REPORT") {
        let text = serde_json::to_string_pretty(&coverage.to_json(true)).unwrap();
        std::fs::write(&path, text).unwrap_or_else(|e| panic!("cannot write {path}: {e}"));
    }
    // a non-vacuous denominator over the whole benchmark
    assert_eq!(coverage.runs, cases.len() * Mode::ALL.len());
    let proven = records.iter().filter(|r| r.status == "proven").count();
    assert_eq!(coverage.entries.len(), proven);
    // every proven run lands in exactly one class
    let classes = [
        "rust_replayed",
        "rust_replay_failed",
        "gap_no_schema",
        "gap_outside_certificate_scope",
    ];
    assert_eq!(
        classes.iter().map(|c| coverage.count(c)).sum::<usize>(),
        proven
    );
    // every recording replays, proven or not; no recording for a pair not expected equivalent;
    // and the denominator is not empty
    let problems = coverage.problems();
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

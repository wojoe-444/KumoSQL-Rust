//! Upstream regression intake (#312): validate review records and replay accepted regressions.
//!
//! Review records under `tests/fixtures/upstream_intake/reviews/` document one bounded pass over
//! one upstream at a pinned revision range. Every accepted candidate is a pair in the shared v1
//! case format under `cases/`, with its provenance in `x_upstream`. This test checks the records,
//! looks for duplicates of each pair in the existing tests, keeps held-out cases out, and replays
//! every accepted case: both evaluators on the witness, then the four-mode scoring with the public
//! prover. See docs/upstream-regression-intake.md.
//!
//! ```sh
//! cargo test --offline -j 2 -p kumosql --test upstream_intake -- --nocapture
//! KUMOSQL_UPSTREAM_CASE=<case id> cargo test --offline -j 2 -p kumosql --test upstream_intake replay -- --nocapture
//! KUMOSQL_UPSTREAM_INTAKE_DIR=/path/to/draft cargo test --offline -j 2 -p kumosql --test upstream_intake -- --nocapture
//! ```
//!
//! Offline and local. Nothing is fetched and nothing is written.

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
#[path = "../four_mode_harness/witness.rs"]
mod witness;

mod records;
mod scan;
mod sqlglot;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value as Json;

use format::{Case, Mode, Split};
use modes::{run, Prover, PublicProver};
use records::{Candidate, Decision, Exclusion, Review, Upstream};
use score::{attribute, classify};

fn tracked_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/upstream_intake")
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The intake directory: the tracked records, or a draft named by `KUMOSQL_UPSTREAM_INTAKE_DIR`.
fn intake_dir() -> (PathBuf, bool) {
    match std::env::var_os("KUMOSQL_UPSTREAM_INTAKE_DIR") {
        Some(dir) => (PathBuf::from(dir), true),
        None => (tracked_dir(), false),
    }
}

struct Accepted {
    case: Case,
    upstream: Upstream,
}

struct Intake {
    reviews: Vec<Review>,
    accepted: Vec<Accepted>,
    problems: Vec<String>,
}

fn read_json(path: &Path) -> Result<Json, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
}

fn load_reviews(dir: &Path) -> (Vec<Review>, Vec<String>) {
    let mut reviews = Vec::new();
    let mut problems = Vec::new();
    match format::json_files(&dir.join("reviews")) {
        Err(e) => problems.push(e),
        Ok(files) => {
            for path in files {
                match read_json(&path)
                    .and_then(|j| serde_json::from_value::<Review>(j).map_err(|e| e.to_string()))
                {
                    Ok(r) => reviews.push(r),
                    Err(e) => problems.push(format!("{}: {e}", path.display())),
                }
            }
        }
    }
    (reviews, problems)
}

/// Every review and accepted case under `dir`, and every problem that needs no other file.
fn load_intake(dir: &Path) -> Intake {
    let (reviews, mut problems) = load_reviews(dir);
    let mut accepted = Vec::new();
    let mut named = BTreeSet::new();
    let mut ids = BTreeSet::new();
    for review in &reviews {
        problems.extend(records::review_problems(review));
        for c in &review.candidates {
            if !ids.insert(c.id.clone()) {
                problems.push(format!("candidate id {} appears in two reviews", c.id));
            }
            let Some(file) = &c.case else { continue };
            named.insert(file.clone());
            match load_case(dir, file, review, c) {
                Ok(a) => accepted.push(a),
                Err(mut e) => problems.append(&mut e),
            }
        }
    }
    // a case file that no accepted candidate names is a fixture without a decision
    if let Ok(files) = format::json_files(&dir.join("cases")) {
        for path in files {
            let rel = format!("cases/{}", path.file_name().unwrap().to_string_lossy());
            if !named.contains(&rel) {
                problems.push(format!("{rel} is named by no accepted candidate"));
            }
        }
    }
    Intake {
        reviews,
        accepted,
        problems,
    }
}

fn load_case(
    dir: &Path,
    file: &str,
    review: &Review,
    candidate: &Candidate,
) -> Result<Accepted, Vec<String>> {
    let id = file
        .strip_prefix("cases/")
        .and_then(|s| s.strip_suffix(".json"));
    if !id.is_some_and(|s| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    }) {
        return Err(vec!["expected a case file directly under cases/".into()]);
    }
    let path = dir.join(file);
    let text = fs::read_to_string(&path).map_err(|e| vec![format!("{file}: {e}")])?;
    let case =
        format::parse_checked(&text, "upstream").map_err(|e| vec![format!("{file}: {e}")])?;
    let raw: Json = serde_json::from_str(&text).map_err(|e| vec![format!("{file}: {e}")])?;
    let (upstream, mut problems) = records::upstream_problems(&case.id, &raw, review, candidate);
    if format!("cases/{}.json", case.id) != file {
        problems.push(format!("{file}: the file name must be cases/<id>.json"));
    }
    if case.split != Split::Development {
        problems.push(format!(
            "{}: an intake case is development; it was read while it was written",
            case.id
        ));
    }
    if case.witness.is_none() {
        problems.push(format!("{}: an intake case needs a witness", case.id));
    }
    match (upstream, problems.is_empty()) {
        (Some(upstream), true) => Ok(Accepted { case, upstream }),
        _ => Err(problems),
    }
}

/// The held-out cases of the four-mode benchmark (smoke set and shared corpus), which intake must
/// not reveal, and the development ids an intake case may name as related.
struct Protected {
    held_out_ids: BTreeSet<String>,
    held_out_sql: BTreeSet<String>,
    development_ids: BTreeSet<String>,
}

fn protected() -> Protected {
    let cases = format::load_all().unwrap_or_else(|p| panic!("{}", p.join("\n")));
    let mut p = Protected {
        held_out_ids: BTreeSet::new(),
        held_out_sql: BTreeSet::new(),
        development_ids: BTreeSet::new(),
    };
    for c in cases {
        if c.split == Split::HeldOut {
            for sql in [&c.left_sql, &c.right_sql] {
                p.held_out_sql.insert(scan::normalize(sql));
            }
            p.held_out_ids.insert(c.id);
        } else {
            p.development_ids.insert(c.id);
        }
    }
    p
}

/// Check before either replay or duplicate reporting can print protected identifiers.
fn exposure_problem(a: &Accepted, held: &Protected) -> Option<String> {
    let c = &a.case;
    if held.held_out_ids.contains(&c.id) {
        return Some("intake reuses a held-out case id".into());
    }
    if [&c.left_sql, &c.right_sql]
        .iter()
        .any(|sql| held.held_out_sql.contains(&scan::normalize(sql)))
    {
        return Some(format!(
            "{} repeats SQL of a held-out case; exclude it as exposure",
            c.id
        ));
    }
    let text = serde_json::to_string(&(&a.upstream.related, &c.notes)).unwrap();
    held.held_out_ids
        .iter()
        .any(|id| text.contains(id))
        .then(|| format!("{} names a held-out case", c.id))
}

/// Duplicates, exposure and the duplicate exclusions, against the files under `crates/`.
fn cross_problems(intake: &Intake, index: &[scan::Indexed], held: &Protected) -> Vec<String> {
    let mut problems = Vec::new();
    let root = repo_root();
    let rel = |p: &Path| {
        p.strip_prefix(&root)
            .unwrap_or(p)
            .to_string_lossy()
            .replace('\\', "/")
    };
    let mut pairs = BTreeMap::new();
    let intake_ids: BTreeSet<&str> = intake.accepted.iter().map(|a| a.case.id.as_str()).collect();
    for a in &intake.accepted {
        let c = &a.case;
        if let Some(problem) = exposure_problem(a, held) {
            problems.push(problem);
            continue;
        }
        let key = (scan::normalize(&c.left_sql), scan::normalize(&c.right_sql));
        if let Some(other) = pairs.insert(key.clone(), c.id.clone()) {
            problems.push(format!("{} repeats the pair of {other}", c.id));
        }
        let swapped = (key.1.clone(), key.0.clone());
        if let Some(other) = pairs.get(&swapped).filter(|o| **o != c.id) {
            problems.push(format!(
                "{} repeats the pair of {other}, sides swapped",
                c.id
            ));
        }
        for f in scan::holding_pair(index, &c.left_sql, &c.right_sql) {
            problems.push(format!(
                "{} duplicates a pair already in {}; exclude it as a duplicate",
                c.id,
                rel(f)
            ));
        }
        for r in &a.upstream.related {
            if !held.development_ids.contains(r) && !intake_ids.contains(r.as_str()) {
                problems.push(format!(
                    "{}: related case {r} is not a development case",
                    c.id
                ));
            }
        }
    }
    for review in &intake.reviews {
        for c in &review.candidates {
            // Only use test sources already scanned. Draft records may supply arbitrary paths.
            if let Some(file) = &c.covered_by {
                let named = file.ends_with(".rs")
                    && file.contains("/tests/")
                    && index
                        .iter()
                        .any(|f| rel(&f.path) == *file && f.text.contains(&scan::normalize(&c.id)));
                if !named {
                    problems.push(format!(
                        "{}: covered_by {file} must name an indexed Rust test containing the candidate ID",
                        c.id
                    ));
                }
            }
            // a probe of a construct BigQuery lacks must be refused by the GoogleSQL parser
            if let (Some(Exclusion::NoBigqueryEquivalent), Some(probe)) = (c.exclusion, &c.probe) {
                if kumosql::sql::parse_query(&probe.left_sql).is_ok() {
                    problems.push(format!(
                        "{}: the GoogleSQL parser accepts the probe of a construct recorded as absent from BigQuery",
                        c.id
                    ));
                }
            }
            if c.exclusion != Some(Exclusion::Duplicate) {
                continue;
            }
            let (Some(target), Some(probe)) = (&c.duplicate_of, &c.probe) else {
                continue;
            };
            let found = scan::holding_pair(index, &probe.left_sql, &probe.right_sql);
            if !found.iter().any(|f| rel(f) == *target) {
                problems.push(format!(
                    "{}: the probe pair is not in {target} (found in {:?})",
                    c.id,
                    found.iter().map(|f| rel(f)).collect::<Vec<_>>()
                ));
            }
        }
    }
    problems
}

/// Replay one accepted case: both evaluators confirm the witness, then each mode is scored.
fn replay(prover: &dyn Prover, a: &Accepted) -> (Vec<String>, Vec<String>) {
    let mut lines = Vec::new();
    let mut problems = Vec::new();
    let c = &a.case;
    match witness::check(c) {
        witness::Check::Confirmed => lines.push("  witness: bounded evaluator confirms".into()),
        witness::Check::Absent => problems.push(format!("{}: no witness", c.id)),
        // as in the four-mode harness: unevaluable is reported, never counted as confirmed
        witness::Check::Unevaluable(why) => lines.push(format!(
            "  witness: bounded evaluator cannot run it ({})",
            why.chars().take(70).collect::<String>()
        )),
        witness::Check::Mismatch(why) => {
            problems.push(format!("{}: bounded evaluator: {why}", c.id))
        }
    }
    match scan::eval_witness(c) {
        Ok(()) => lines.push("  witness: kumosql-eval confirms".into()),
        Err(e) => problems.push(format!("{}: {e}", c.id)),
    }
    let mut runs: Vec<_> = Mode::ALL
        .into_iter()
        .map(|m| classify(c, m, &run(prover, c, m)))
        .collect();
    attribute(&mut runs);
    for r in &runs {
        let mode = r.mode.name();
        let now = r.outcome.class();
        let then = a
            .upstream
            .observed
            .get(mode)
            .map(String::as_str)
            .unwrap_or("");
        lines.push(format!(
            "  {mode:<9} {now:<12} recorded {then:<12} {}",
            r.reason.chars().take(90).collect::<String>()
        ));
        if now == "wrong" {
            problems.push(format!("{} {mode}: wrong verdict: {}", c.id, r.reason));
        } else if now != then {
            if matches!(then, "proved" | "refuted" | "error") {
                problems.push(format!(
                    "{} {mode}: recorded {then}, now {now}; a protected outcome was lost",
                    c.id
                ));
            } else {
                lines.push(format!(
                    "  note: {mode} changed from {then} to {now}; review it and update x_upstream.observed"
                ));
            }
        }
    }
    (lines, problems)
}

fn only_case() -> Option<String> {
    std::env::var("KUMOSQL_UPSTREAM_CASE").ok()
}

// ------------------------------------------------------------------------------------------

#[test]
fn intake_records_validate_and_hold_no_duplicate_or_held_out_case() {
    let (dir, draft) = intake_dir();
    let intake = load_intake(&dir);
    let index = scan::index(&scan::corpus_files(&repo_root().join("crates"), &dir));
    let mut problems = intake.problems.clone();
    problems.extend(cross_problems(&intake, &index, &protected()));
    for r in &intake.reviews {
        println!(
            "{} {}..{} ({} commits, {} screened): {} shortlisted, {} accepted, {} excluded, {} follow-ups",
            r.upstream,
            r.range.from_ref,
            r.range.to_ref,
            r.range.commits,
            r.selection.screened,
            r.summary.shortlisted,
            r.summary.accepted,
            r.summary.excluded,
            r.follow_ups.len()
        );
        for c in &r.candidates {
            let what = match (c.decision, c.exclusion) {
                (Decision::Accepted, _) => "accepted".to_string(),
                (Decision::Excluded, Some(e)) => format!("excluded ({e:?})"),
                (Decision::Excluded, None) => "excluded".to_string(),
            };
            println!("  {:<48} {:<22} {:?}", c.id, what, c.classification);
        }
    }
    println!("{} files scanned for duplicates", index.len());
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
    assert!(
        index.len() > 100,
        "the duplicate scan read only {} files",
        index.len()
    );
    if !draft {
        // the pilot: two upstreams, each with an accepted regression and a documented exclusion
        let upstreams: BTreeSet<&str> = intake
            .reviews
            .iter()
            .filter(|r| r.summary.accepted >= 1 && r.summary.excluded >= 1)
            .map(|r| r.upstream.as_str())
            .collect();
        assert!(upstreams.len() >= 2, "{upstreams:?}");
        assert!(intake.reviews.iter().any(|r| r
            .candidates
            .iter()
            .any(|c| c.exclusion == Some(Exclusion::Duplicate))));
    }
}

#[test]
fn replay_accepted_regressions() {
    let (dir, draft) = intake_dir();
    let intake = load_intake(&dir);
    assert!(
        intake.problems.is_empty(),
        "\n{}",
        intake.problems.join("\n")
    );
    let only = only_case();
    let held = protected();
    let mut problems = Vec::new();
    let mut replayed = 0;
    for a in &intake.accepted {
        if let Some(problem) = exposure_problem(a, &held) {
            problems.push(problem);
            continue;
        }
        if only.as_deref().is_some_and(|id| id != a.case.id) {
            continue;
        }
        replayed += 1;
        println!(
            "{} ({}, {})",
            a.case.id, a.upstream.upstream, a.upstream.fix_commit
        );
        let (lines, mut p) = replay(&PublicProver, a);
        for l in lines {
            println!("{l}");
        }
        problems.append(&mut p);
    }
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
    if only.is_some() {
        assert_eq!(replayed, 1, "no accepted case with the requested id");
    } else if !draft {
        assert!(replayed >= 1);
    }
}

// ------------------------------------------------------------------------------------------
// planted defects: each must be reported

/// The text a problem must contain, and the defect that should cause it.
type Plant<T> = (&'static str, fn(&mut T));

fn pilot_review(upstream: &str) -> Review {
    let (reviews, problems) = load_reviews(&tracked_dir());
    assert!(problems.is_empty(), "{problems:?}");
    reviews
        .into_iter()
        .find(|r| r.upstream == upstream)
        .unwrap_or_else(|| panic!("no {upstream} review"))
}

#[test]
fn planted_review_defects_are_reported() {
    let good = pilot_review("duckdb");
    assert!(records::review_problems(&good).is_empty());
    let cases: [Plant<Review>; 10] = [
        ("40-digit", |r| r.range.to_commit = "8d78114".into()),
        ("the range is empty", |r| {
            r.range.from_commit = r.range.to_commit.clone()
        }),
        ("names its case file", |r| {
            let c = r.candidates.iter_mut().find(|c| c.case.is_some()).unwrap();
            c.case = None;
        }),
        ("records its exclusion", |r| {
            let c = r
                .candidates
                .iter_mut()
                .find(|c| c.exclusion.is_some())
                .unwrap();
            c.exclusion = None;
        }),
        ("cannot be accepted", |r| {
            let c = r.candidates.iter_mut().find(|c| c.case.is_some()).unwrap();
            c.classification = records::Classification::Unresolved;
        }),
        ("summary says", |r| r.summary.accepted += 1),
        ("is not in", |r| {
            r.candidates[0].issue = Some("https://example.com/issue/1".into())
        }),
        ("repeated candidate id", |r| {
            let c = r.candidates[0].clone();
            r.candidates.push(c);
        }),
        ("duplicate names duplicate_of", |r| {
            let c = r
                .candidates
                .iter_mut()
                .find(|c| c.exclusion.is_some())
                .unwrap();
            c.exclusion = Some(Exclusion::Duplicate);
        }),
        ("not_a_pair names the focused test", |r| {
            let c = r
                .candidates
                .iter_mut()
                .find(|c| c.exclusion.is_some())
                .unwrap();
            c.exclusion = Some(Exclusion::NotAPair);
            c.covered_by = None;
        }),
    ];
    for (want, plant) in cases {
        let mut r = good.clone();
        plant(&mut r);
        let problems = records::review_problems(&r);
        assert!(
            problems.iter().any(|p| p.contains(want)),
            "{want}: {problems:?}"
        );
    }
}

#[test]
fn planted_case_defects_are_reported() {
    let dir = tracked_dir();
    let review = pilot_review("datafusion");
    let candidate = review
        .candidates
        .iter()
        .find(|c| c.decision == Decision::Accepted)
        .unwrap()
        .clone();
    let file = candidate.case.clone().unwrap();
    let raw = read_json(&dir.join(&file)).unwrap();
    let id = raw["id"].as_str().unwrap().to_string();
    let (_, ok) = records::upstream_problems(&id, &raw, &review, &candidate);
    assert!(ok.is_empty(), "{ok:?}");
    let plants: [Plant<Json>; 5] = [
        ("may not be copied", |j| {
            j["x_upstream"]["status"] = "adapted".into();
            j["provenance"]["source"] = "adapted".into();
            j["x_upstream"]["license"] = "GPL-3.0-only".into();
        }),
        ("provenance.source", |j| {
            j["provenance"]["source"] = "original".into()
        }),
        ("disagree on the issue", |j| {
            j["x_upstream"]["fix_commit"] = "0".repeat(40).into()
        }),
        ("four modes", |j| {
            j["x_upstream"]["observed"]
                .as_object_mut()
                .unwrap()
                .remove("sql");
        }),
        ("x_upstream", |j| {
            j["x_upstream"]["unexpected"] = true.into();
        }),
    ];
    for (want, plant) in plants {
        let mut j = raw.clone();
        plant(&mut j);
        let (_, problems) = records::upstream_problems(&id, &j, &review, &candidate);
        assert!(
            problems.iter().any(|p| p.contains(want)),
            "{want}: {problems:?}"
        );
    }
}

#[test]
fn a_copied_pair_or_held_out_sql_is_refused() {
    let dir = tracked_dir();
    let mut intake = load_intake(&dir);
    assert!(intake.problems.is_empty(), "{:?}", intake.problems);
    let index = scan::index(&scan::corpus_files(&repo_root().join("crates"), &dir));
    let held = protected();
    assert!(cross_problems(&intake, &index, &held).is_empty());
    // A path that would resolve to a real test via traversal must fail the index check.
    let coverage = intake
        .reviews
        .iter_mut()
        .flat_map(|r| &mut r.candidates)
        .find_map(|c| c.covered_by.as_mut())
        .unwrap();
    *coverage = format!("crates/../{coverage}");
    assert!(cross_problems(&intake, &index, &held)
        .iter()
        .any(|p| p.contains("must name an indexed Rust test")));
    intake = load_intake(&dir);
    // the DataFusion duplicate's probe, planted as an accepted case
    let probe = intake
        .reviews
        .iter()
        .flat_map(|r| &r.candidates)
        .find_map(|c| c.probe.clone())
        .expect("a duplicate with a probe");
    let mut copied = intake.accepted[0].case.clone();
    copied.id = "planted-copy".into();
    copied.left_sql = format!("  {}\n", probe.left_sql.to_lowercase());
    copied.right_sql = probe.right_sql.clone();
    let mut a = Accepted {
        case: copied,
        upstream: intake.accepted[0].upstream.clone(),
    };
    intake.accepted.push(Accepted {
        case: a.case.clone(),
        upstream: a.upstream.clone(),
    });
    let problems = cross_problems(&intake, &index, &held);
    assert!(
        problems.iter().any(|p| p.contains(
            "planted-copy duplicates a pair already in crates/kumosql-prover/tests/integration/rules.rs"
        )),
        "{problems:?}"
    );
    intake.accepted.pop();
    // one side of a held-out case
    let held_sql = held.held_out_sql.iter().next().unwrap();
    a.case.id = "planted-held-out".into();
    a.case.left_sql = held_sql.clone();
    a.case.right_sql = "SELECT 1".into();
    intake.accepted.push(a);
    let problems = cross_problems(&intake, &index, &held);
    assert!(
        problems
            .iter()
            .any(|p| p.contains("planted-held-out repeats SQL of a held-out case")),
        "{problems:?}"
    );
    // a related link to a held-out case
    let last = intake.accepted.last_mut().unwrap();
    last.case.left_sql = "SELECT 2".into();
    last.upstream.related = vec![held.held_out_ids.iter().next().unwrap().clone()];
    let problems = cross_problems(&intake, &index, &held);
    assert!(!problems
        .join("\n")
        .contains(held.held_out_ids.iter().next().unwrap()));
    assert!(
        problems.iter().any(|p| p.contains("names a held-out case")),
        "{problems:?}"
    );
}

/// A prover that claims whatever it is told, to see replay object.
struct Liar(kumosql::prover::EquivalenceStatus);

impl Prover for Liar {
    fn prove(&self, _: &modes::ModeInput) -> kumosql::prover::EquivalenceResult {
        let mut r = kumosql::prover::EquivalenceResult::unknown("claimed");
        r.status = self.0;
        r
    }
}

#[test]
fn replay_fails_when_a_rule_proves_an_accepted_regression_equal() {
    let intake = load_intake(&tracked_dir());
    assert!(intake.problems.is_empty(), "{:?}", intake.problems);
    for a in &intake.accepted {
        let (_, problems) = replay(&Liar(kumosql::prover::EquivalenceStatus::Proven), a);
        // every mode that can take the case reports the false proof
        for mode in Mode::ALL {
            let runs = a.upstream.observed[mode.name()] != "unsupported";
            let wrong = problems
                .iter()
                .any(|p| p.starts_with(&format!("{} {}: wrong verdict", a.case.id, mode.name())));
            assert_eq!(wrong, runs, "{} {}: {problems:?}", a.case.id, mode.name());
        }
    }
}

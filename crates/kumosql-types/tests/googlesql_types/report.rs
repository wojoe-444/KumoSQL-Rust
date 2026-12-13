//! Denominators, the machine-readable baseline and the guard against new wrong answers and lost
//! correct columns.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use kumosql_googlesql_fixtures::case::sha256_hex;
use kumosql_googlesql_fixtures::pin::{PIN_COMMIT, UPSTREAM_REPOSITORY};
use kumosql_googlesql_fixtures::Split;
use serde::Serialize;
use serde_json::{json, Value as Json};

use crate::bench::{
    CaseResult, ColumnOutcome, NameVerdict, QueryOutcome, Run, SCHEME, SCORER_VERSION,
};
use crate::tags;

/// Query, column and name counts for one slice. Every key is present, zeros included.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Counts {
    pub queries: usize,
    pub columns: usize,
    pub query_outcomes: BTreeMap<&'static str, usize>,
    pub column_outcomes: BTreeMap<&'static str, usize>,
    /// Columns whose label is a partial `ARRAY<>` (a subset of `columns`).
    pub partial_label_columns: usize,
    pub names: BTreeMap<&'static str, usize>,
}

impl Default for Counts {
    fn default() -> Self {
        Counts {
            queries: 0,
            columns: 0,
            query_outcomes: QueryOutcome::ALL.iter().map(|o| (o.as_str(), 0)).collect(),
            column_outcomes: ColumnOutcome::ALL.iter().map(|o| (o.as_str(), 0)).collect(),
            partial_label_columns: 0,
            names: NameVerdict::ALL.iter().map(|n| (n.as_str(), 0)).collect(),
        }
    }
}

impl Counts {
    fn add_query(&mut self, case: &CaseResult) {
        self.queries += 1;
        *self
            .query_outcomes
            .get_mut(case.outcome.as_str())
            .expect("key") += 1;
    }

    fn add_column(&mut self, column: &crate::bench::ColumnResult) {
        self.columns += 1;
        *self
            .column_outcomes
            .get_mut(column.outcome.as_str())
            .expect("key") += 1;
        *self.names.get_mut(column.name.as_str()).expect("key") += 1;
        if column.partial_label {
            self.partial_label_columns += 1;
        }
    }

    fn add_case(&mut self, case: &CaseResult) {
        self.add_query(case);
        case.columns.iter().for_each(|c| self.add_column(c));
    }

    pub fn column(&self, outcome: ColumnOutcome) -> usize {
        self.column_outcomes[outcome.as_str()]
    }

    pub fn query(&self, outcome: QueryOutcome) -> usize {
        self.query_outcomes[outcome.as_str()]
    }

    /// Columns with a claimed type (correct, incorrect or unverifiable).
    pub fn claimed(&self) -> usize {
        ColumnOutcome::ALL
            .iter()
            .filter(|o| o.claimed())
            .map(|o| self.column(*o))
            .sum()
    }

    fn line(&self) -> String {
        let c = |o| self.column(o);
        let q = |o| self.query(o);
        format!(
            "queries {:>5}: C {:>5} I {:>3} U {:>5} S {:>4} F {:>2} | columns {:>6}: C {:>6} I {:>4} U {:>5} V {:>4} S {:>5} F {:>2} | partial labels {:>4} | names ok {:>5} case {:>3} mismatch {:>4}",
            self.queries,
            q(QueryOutcome::Correct),
            q(QueryOutcome::Incorrect),
            q(QueryOutcome::Unknown),
            q(QueryOutcome::Unsupported),
            q(QueryOutcome::Failed),
            self.columns,
            c(ColumnOutcome::Correct),
            c(ColumnOutcome::Incorrect),
            c(ColumnOutcome::Unknown),
            c(ColumnOutcome::Unverifiable),
            c(ColumnOutcome::Unsupported),
            c(ColumnOutcome::Failed),
            self.partial_label_columns,
            self.names["match"],
            self.names["case_only"],
            self.names["mismatch"],
        )
    }
}

/// Every slice of a run.
#[derive(Clone, Debug, Serialize)]
pub struct Summary {
    pub totals: Counts,
    pub by_split: BTreeMap<&'static str, Counts>,
    pub by_reason: BTreeMap<&'static str, Counts>,
    /// Column slices; a query is in a tag's slice when one of its columns has the tag.
    pub by_tag: BTreeMap<&'static str, Counts>,
    pub by_family: BTreeMap<String, Counts>,
    pub excluded: BTreeMap<String, usize>,
}

pub fn summarize(run: &Run) -> Summary {
    summarize_cases(
        run.cases.iter(),
        run.excluded.iter().map(|e| e.reason.as_str()),
    )
}

pub fn summarize_cases<'a>(
    cases: impl Iterator<Item = &'a CaseResult>,
    excluded: impl Iterator<Item = &'a str>,
) -> Summary {
    let mut s = Summary {
        totals: Counts::default(),
        by_split: BTreeMap::new(),
        by_reason: BTreeMap::new(),
        by_tag: tags::ALL.iter().map(|t| (*t, Counts::default())).collect(),
        by_family: BTreeMap::new(),
        excluded: BTreeMap::new(),
    };
    for case in cases {
        s.totals.add_case(case);
        s.by_split
            .entry(case.split.as_str())
            .or_default()
            .add_case(case);
        s.by_reason.entry(case.reason).or_default().add_case(case);
        s.by_family
            .entry(case.family.clone())
            .or_default()
            .add_case(case);
        let mut case_tags = BTreeSet::new();
        for column in &case.columns {
            for tag in &column.tags {
                s.by_tag.get_mut(tag).expect("known tag").add_column(column);
                case_tags.insert(*tag);
            }
        }
        for tag in case_tags {
            s.by_tag.get_mut(tag).expect("known tag").add_query(case);
        }
    }
    for reason in excluded {
        *s.excluded.entry(reason.to_string()).or_default() += 1;
    }
    s
}

/// The digest of the scored files: SHA-256 of `name sha256\n` lines in name order.
pub fn files_digest(run: &Run) -> String {
    let mut lines: Vec<String> = run
        .files
        .iter()
        .map(|f| format!("{} {}\n", f.name, f.sha256))
        .collect();
    lines.sort();
    sha256_hex(lines.concat().as_bytes())
}

fn splits(run: &Run) -> Vec<&'static str> {
    let set: BTreeSet<Split> = run.files.iter().map(|f| f.split).collect();
    set.into_iter().map(Split::as_str).collect()
}

fn header(run: &Run) -> Json {
    json!({
        "benchmark": "kumosql-types googlesql-types",
        "scorer_version": SCORER_VERSION,
        "system": run.system,
        "fixtures": {
            "repository": UPSTREAM_REPOSITORY,
            "commit": PIN_COMMIT,
            "scheme": SCHEME.as_str(),
            "rule": SCHEME.rule(),
            "splits": splits(run),
            "files": run.files.len(),
            "files_digest": files_digest(run),
        },
        "legend": {
            "C": "correct", "I": "incorrect", "U": "unknown", "V": "unverifiable (partial ARRAY<> label)",
            "S": "unsupported (declined or width unknown)", "F": "failed (crash or no result)"
        },
    })
}

/// The development baseline: every slice, every file with its hash, every wrong column, and one
/// outcome string per case (a letter per column, in position order).
pub fn baseline_json(run: &Run) -> Json {
    let summary = summarize(run);
    let mut out = header(run);
    let files: BTreeMap<&str, Json> = run
        .files
        .iter()
        .map(|f| {
            let mut counts = Counts::default();
            run.cases
                .iter()
                .filter(|c| c.file == f.stem)
                .for_each(|c| counts.add_case(c));
            let excluded = run.excluded.iter().filter(|e| e.file == f.stem).count();
            (
                f.name.as_str(),
                json!({
                    "sha256": f.sha256,
                    "family": f.family,
                    "split": f.split.as_str(),
                    "queries": counts.queries,
                    "columns": counts.columns,
                    "excluded_cases": excluded,
                    "column_outcomes": compact(&counts),
                }),
            )
        })
        .collect();
    let incorrect: Vec<Json> = run
        .cases
        .iter()
        .flat_map(|case| {
            case.columns
                .iter()
                .filter(|c| c.outcome == ColumnOutcome::Incorrect)
                .map(move |c| {
                    json!({
                        "id": case.id,
                        "position": c.position,
                        "expected": c.expected,
                        "predicted": c.predicted,
                        "detail": c.detail.as_ref().or(case.detail.as_ref()),
                    })
                })
        })
        .collect();
    let cases: BTreeMap<&str, String> = run
        .cases
        .iter()
        .map(|c| (c.id.as_str(), c.letters()))
        .collect();
    let obj = out.as_object_mut().expect("object");
    obj.insert(
        "summary".into(),
        serde_json::to_value(&summary).expect("json"),
    );
    obj.insert("files".into(), json!(files));
    obj.insert("incorrect".into(), json!(incorrect));
    obj.insert("cases".into(), json!(cases));
    out
}

fn compact(counts: &Counts) -> String {
    ColumnOutcome::ALL
        .iter()
        .map(|o| format!("{}{}", o.letter(), counts.column(*o)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The key a held-out case is stored under: the first 16 hex digits of SHA-256 of its ID, so the
/// baseline guards every held-out column without listing case names.
pub fn hidden_key(id: &str) -> String {
    sha256_hex(format!("kumosql-types-heldout:{id}").as_bytes())[..16].to_string()
}

/// The held-out record: aggregate slices and hashed per-case outcome strings, no case names, no
/// files, no wrong-column list.
pub fn heldout_json(run: &Run, variants: &BTreeMap<&'static str, Counts>) -> Json {
    let summary = summarize(run);
    let mut out = header(run);
    // The first Rust baseline predates the SQL exposure documented in #311.
    out["rust_split_exposure"] = json!("tuned-on-test");
    let cases: BTreeMap<String, String> = run
        .cases
        .iter()
        .map(|c| (hidden_key(&c.id), c.letters()))
        .collect();
    let obj = out.as_object_mut().expect("object");
    obj.insert(
        "summary".into(),
        json!({
            "totals": summary.totals,
            "by_reason": summary.by_reason,
            "by_tag": summary.by_tag,
            "excluded": summary.excluded,
            "variants": variants,
        }),
    );
    obj.insert("cases".into(), json!(cases));
    out
}

/// What changed against a baseline.
#[derive(Debug, Default)]
pub struct Guard {
    pub problems: Vec<String>,
    /// `(case key, position)` of columns now incorrect that were not.
    pub new_incorrect: Vec<(String, usize)>,
    /// `(case key, position)` of columns correct in the baseline and not now.
    pub lost_correct: Vec<(String, usize)>,
    pub missing_cases: Vec<String>,
    pub new_cases: Vec<String>,
    /// Columns that moved to correct, or from incorrect to anything else.
    pub improved: usize,
    /// Other changes (between unknown, unverifiable, unsupported and failed).
    pub other_changes: usize,
}

impl Guard {
    pub fn ok(&self) -> bool {
        self.problems.is_empty()
            && self.new_incorrect.is_empty()
            && self.lost_correct.is_empty()
            && self.missing_cases.is_empty()
            && self.new_cases.is_empty()
    }

    /// A report; `show_keys` lists the affected cases (off for held-out runs).
    pub fn report(&self, show_keys: bool) -> String {
        let mut s = String::new();
        let _ = writeln!(
            s,
            "baseline guard: {} problems, {} new incorrect columns, {} lost correct columns, {} missing cases, {} new cases, {} improved columns, {} other changes",
            self.problems.len(),
            self.new_incorrect.len(),
            self.lost_correct.len(),
            self.missing_cases.len(),
            self.new_cases.len(),
            self.improved,
            self.other_changes
        );
        for p in &self.problems {
            let _ = writeln!(s, "  problem: {p}");
        }
        if show_keys {
            for (id, pos) in &self.new_incorrect {
                let _ = writeln!(s, "  new incorrect: {id} column {pos}");
            }
            for (id, pos) in &self.lost_correct {
                let _ = writeln!(s, "  lost correct: {id} column {pos}");
            }
            for id in &self.missing_cases {
                let _ = writeln!(s, "  missing case: {id}");
            }
            for id in &self.new_cases {
                let _ = writeln!(s, "  new case: {id}");
            }
        }
        if self.improved > 0 && self.ok() {
            let _ = writeln!(
                s,
                "  improvements found: refresh the baseline (see docs/googlesql-types-benchmark.md)"
            );
        }
        s
    }
}

/// Compares a run's per-case outcome strings with a baseline's. `key` maps a case ID to the
/// baseline's key (the ID itself, or [`hidden_key`] for held-out).
pub fn guard(run: &Run, baseline: &Json, key: impl Fn(&str) -> String) -> Guard {
    let mut g = Guard::default();
    if baseline["scorer_version"] != json!(SCORER_VERSION) {
        g.problems.push(format!(
            "baseline scorer_version {} is not {SCORER_VERSION}",
            baseline["scorer_version"]
        ));
    }
    if baseline["fixtures"]["commit"] != json!(PIN_COMMIT) {
        g.problems
            .push("baseline is for another fixture commit".into());
    }
    if baseline["fixtures"]["files_digest"] != json!(files_digest(run)) {
        g.problems
            .push("baseline is for other fixture files (files_digest differs)".into());
    }
    let Some(old) = baseline["cases"].as_object() else {
        g.problems.push("baseline has no cases".into());
        return g;
    };
    let current: BTreeMap<String, String> = run
        .cases
        .iter()
        .map(|c| (key(&c.id), c.letters()))
        .collect();
    for (id, was) in old {
        let was = was.as_str().unwrap_or_default();
        let Some(now) = current.get(id) else {
            g.missing_cases.push(id.clone());
            continue;
        };
        let was: Vec<Option<ColumnOutcome>> = was.chars().map(ColumnOutcome::from_letter).collect();
        let now: Vec<Option<ColumnOutcome>> = now.chars().map(ColumnOutcome::from_letter).collect();
        if was.len() != now.len() {
            g.problems.push(format!(
                "{id}: {} columns in the baseline, {} now",
                was.len(),
                now.len()
            ));
            continue;
        }
        for (pos, (w, n)) in was.iter().zip(&now).enumerate() {
            let (Some(w), Some(n)) = (w, n) else {
                g.problems.push(format!("{id}: unreadable outcome letter"));
                continue;
            };
            use ColumnOutcome::*;
            match (w, n) {
                (a, b) if a == b => {}
                (_, Incorrect) => g.new_incorrect.push((id.clone(), pos)),
                (Correct, _) => g.lost_correct.push((id.clone(), pos)),
                (_, Correct) | (Incorrect, _) => g.improved += 1,
                _ => g.other_changes += 1,
            }
        }
    }
    for id in current.keys() {
        if !old.contains_key(id) {
            g.new_cases.push(id.clone());
        }
    }
    g
}

/// A plain-text report of a run.
pub fn text(run: &Run, show_families: bool, show_incorrect: bool) -> String {
    let s = summarize(run);
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} on GoogleSQL compliance headers ({} @ {}), scheme {}: {} files, digest {}",
        run.system,
        UPSTREAM_REPOSITORY,
        &PIN_COMMIT[..7],
        SCHEME.as_str(),
        run.files.len(),
        &files_digest(run)[..16]
    );
    let _ = writeln!(
        out,
        "  legend: C correct, I incorrect, U unknown, V unverifiable, S unsupported, F failed"
    );
    let _ = writeln!(out, "  {:<28} {}", "total", s.totals.line());
    for (k, c) in &s.by_split {
        let _ = writeln!(out, "  {:<28} {}", format!("split {k}"), c.line());
    }
    for (k, c) in &s.by_reason {
        let _ = writeln!(out, "  {:<28} {}", format!("reason {k}"), c.line());
    }
    for (k, c) in &s.by_tag {
        let _ = writeln!(out, "  {:<28} {}", format!("tag {k}"), c.line());
    }
    if show_families {
        for (k, c) in &s.by_family {
            let _ = writeln!(out, "  {:<28} {}", format!("family {k}"), c.line());
        }
    }
    let excluded: usize = s.excluded.values().sum();
    let _ = writeln!(out, "  excluded cases {excluded}: {:?}", s.excluded);
    if show_incorrect {
        for case in &run.cases {
            for c in case
                .columns
                .iter()
                .filter(|c| c.outcome == ColumnOutcome::Incorrect)
            {
                let _ = writeln!(
                    out,
                    "  INCORRECT {} column {}: expected {}, predicted {} ({})",
                    case.id,
                    c.position,
                    c.expected,
                    c.predicted.as_deref().unwrap_or("?"),
                    c.detail.as_deref().or(case.detail.as_deref()).unwrap_or("")
                );
            }
            if case.outcome == QueryOutcome::Failed {
                let _ = writeln!(
                    out,
                    "  FAILED {}: {}",
                    case.id,
                    case.detail.as_deref().unwrap_or("")
                );
            }
        }
    }
    out
}

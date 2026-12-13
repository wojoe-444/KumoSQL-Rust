//! Summaries of a run: per split, per family and split, held-out with and without overlapping
//! cases, exclusions by reason, and every wrong answer with its replay command.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use kumosql_googlesql_fixtures::Split;
use serde_json::json;

use super::score::{CaseResult, Run};

/// The scored columns, in report order.
pub const CLASSES: [&str; 10] = [
    "exact",
    "disagreement",
    "unexpected_error",
    "error_code_differs",
    "divergence",
    "refusal",
    "undetermined",
    "timeout",
    "crash",
    "skipped",
];

/// Counts of one group of cases.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tally {
    pub scored: usize,
    pub by_class: BTreeMap<&'static str, usize>,
    pub exact_error: usize,
    pub exact_ulp: usize,
    pub excluded: usize,
}

impl Tally {
    pub fn add(&mut self, r: &CaseResult) {
        if !r.outcome.is_scored() {
            self.excluded += 1;
            return;
        }
        self.scored += 1;
        *self.by_class.entry(r.outcome.class()).or_default() += 1;
        match r.outcome.label().as_str() {
            "exact_error" => self.exact_error += 1,
            "exact_ulp" => self.exact_ulp += 1,
            _ => {}
        }
    }

    pub fn get(&self, class: &str) -> usize {
        self.by_class.get(class).copied().unwrap_or(0)
    }

    pub fn wrong(&self) -> usize {
        [
            "disagreement",
            "unexpected_error",
            "error_code_differs",
            "crash",
        ]
        .iter()
        .map(|c| self.get(c))
        .sum()
    }

    fn row(&self, label: &str) -> String {
        let pct = if self.scored == 0 {
            0.0
        } else {
            100.0 * self.get("exact") as f64 / self.scored as f64
        };
        let mut s = format!(
            "{label:<34} {:>6} {:>6} {:>5.1}%",
            self.scored,
            self.get("exact"),
            pct
        );
        for c in &CLASSES[1..] {
            let _ = write!(s, " {:>6}", self.get(c));
        }
        let _ = write!(s, " {:>6}", self.excluded);
        s
    }

    fn json(&self) -> serde_json::Value {
        json!({
            "scored": self.scored,
            "classes": CLASSES.iter().map(|c| (c.to_string(), self.get(c))).collect::<BTreeMap<_, _>>(),
            "exact_error": self.exact_error,
            "exact_ulp": self.exact_ulp,
            "excluded": self.excluded,
        })
    }
}

fn header() -> String {
    let mut s = format!("{:<34} {:>6} {:>6} {:>6}", "group", "scored", "exact", "");
    for c in &CLASSES[1..] {
        let short: String = c.chars().take(6).collect();
        let _ = write!(s, " {short:>6}");
    }
    let _ = write!(s, " {:>6}", "exclud");
    s
}

pub fn by_split(run: &Run) -> BTreeMap<Split, Tally> {
    let mut out: BTreeMap<Split, Tally> = BTreeMap::new();
    for r in &run.results {
        out.entry(r.split).or_default().add(r);
    }
    out
}

/// Held-out tallies without the cases that carry an overlap label.
pub fn held_out_without_overlap(run: &Run) -> Tally {
    let mut t = Tally::default();
    for r in run
        .results
        .iter()
        .filter(|r| r.split == Split::HeldOut && r.overlap.is_empty())
    {
        t.add(r);
    }
    t
}

pub fn by_family(run: &Run) -> BTreeMap<(String, Split), Tally> {
    let mut out: BTreeMap<(String, Split), Tally> = BTreeMap::new();
    for r in &run.results {
        out.entry((r.family.clone(), r.split)).or_default().add(r);
    }
    out
}

pub fn excluded_by_reason(run: &Run) -> BTreeMap<(String, Split), usize> {
    let mut out = BTreeMap::new();
    for r in run.results.iter().filter(|r| !r.outcome.is_scored()) {
        *out.entry((r.outcome.label(), r.split)).or_default() += 1;
    }
    out
}

/// Refusal and skip messages, most frequent first (digits collapsed so similar messages group).
pub fn reasons(run: &Run, class: &str, limit: usize) -> Vec<(usize, String)> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for r in run.results.iter().filter(|r| r.outcome.class() == class) {
        let mut key: String = r.detail.chars().take(90).collect();
        key = key
            .chars()
            .map(|c| if c.is_ascii_digit() { '#' } else { c })
            .collect();
        *counts.entry(key).or_default() += 1;
    }
    let mut v: Vec<(usize, String)> = counts.into_iter().map(|(k, n)| (n, k)).collect();
    v.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    v.truncate(limit);
    v
}

/// The command that replays one case from a local checkout.
pub fn replay_command(case_id: &str) -> String {
    format!(
        "KUMOSQL_GOOGLESQL_CHECKOUT=/path/to/googlesql KUMOSQL_CONFORMANCE_CASES='{case_id}' \
         cargo test -p kumosql-eval --test googlesql_conformance replay -- --ignored --nocapture"
    )
}

/// A plain-text report.
pub fn text(run: &Run, title: &str) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "{title}");
    let _ = writeln!(s, "\n{}", header());
    let splits = by_split(run);
    let mut all = Tally::default();
    for r in &run.results {
        all.add(r);
    }
    for (split, t) in &splits {
        let _ = writeln!(s, "{}", t.row(&format!("split {}", split.as_str())));
    }
    let _ = writeln!(
        s,
        "{}",
        held_out_without_overlap(run).row("split heldout, no overlap labels")
    );
    let _ = writeln!(s, "{}", all.row("all files"));
    for (split, t) in &splits {
        let _ = writeln!(
            s,
            "  {}: wrong {}, exact errors {}, exact within {} ULP {}",
            split.as_str(),
            t.wrong(),
            t.exact_error,
            super::compare::MAX_ULPS,
            t.exact_ulp
        );
    }

    let _ = writeln!(s, "\nBy family and split\n{}", header());
    for ((family, split), t) in by_family(run) {
        if t.scored > 0 {
            let _ = writeln!(s, "{}", t.row(&format!("{family} ({})", split.as_str())));
        }
    }

    let _ = writeln!(s, "\nExcluded (outside the scored subset)");
    for ((label, split), n) in excluded_by_reason(run) {
        let _ = writeln!(s, "  {label:<40} {:<8} {n:>6}", split.as_str());
    }

    for class in ["refusal", "skipped"] {
        let _ = writeln!(s, "\nMost frequent {class} messages");
        for (n, msg) in reasons(run, class, 25) {
            let _ = writeln!(s, "  {n:>5}  {msg}");
        }
    }

    let wrong: Vec<&CaseResult> = run
        .results
        .iter()
        .filter(|r| r.outcome.is_wrong() || r.outcome.class() == "timeout")
        .collect();
    let _ = writeln!(s, "\nWrong answers, crashes and timeouts: {}", wrong.len());
    for r in wrong {
        let _ = writeln!(
            s,
            "  {} [{}{}] {}\n      {}",
            r.id,
            r.split.as_str(),
            if r.overlap.is_empty() {
                String::new()
            } else {
                format!(", {}", r.overlap.join(", "))
            },
            r.outcome.label(),
            r.detail
        );
    }
    let _ = writeln!(
        s,
        "\nReplay one case: {}",
        replay_command("<file>/<case name>")
    );
    s
}

/// A JSON report: totals and one entry per scored case (case ID, split, family, overlap, outcome,
/// detail). Details hold public fixture text and evaluator messages only.
pub fn json(run: &Run) -> serde_json::Value {
    let splits: BTreeMap<&str, serde_json::Value> = by_split(run)
        .iter()
        .map(|(s, t)| (s.as_str(), t.json()))
        .collect();
    let families: Vec<serde_json::Value> = by_family(run)
        .iter()
        .map(|((f, s), t)| json!({"family": f, "split": s.as_str(), "tally": t.json()}))
        .collect();
    let excluded: Vec<serde_json::Value> = excluded_by_reason(run)
        .iter()
        .map(|((l, s), n)| json!({"reason": l, "split": s.as_str(), "cases": n}))
        .collect();
    let cases: Vec<serde_json::Value> = run
        .results
        .iter()
        .filter(|r| r.outcome.is_scored())
        .map(|r| {
            json!({
                "id": r.id,
                "split": r.split.as_str(),
                "family": r.family,
                "overlap": r.overlap,
                "outcome": r.outcome.label(),
                "detail": r.detail,
            })
        })
        .collect();
    json!({
        "scheme": super::score::SCHEME.as_str(),
        "splits": splits,
        "held_out_without_overlap": held_out_without_overlap(run).json(),
        "families": families,
        "excluded": excluded,
        "cases": cases,
    })
}

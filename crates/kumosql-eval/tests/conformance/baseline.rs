//! The checked-in baseline: per-file denominators and the outcome of every scored case that is not
//! a plain exact match. A case missing from the listing was exact.
//!
//! Any difference fails the comparison, in either direction: a new wrong answer, a case that moves
//! from exact to refused or skipped, a changed denominator, and also an improvement (so that the
//! baseline stays an exact record). Regenerate it with `KUMOSQL_CONFORMANCE_BLESS=1` on the opt-in
//! full run and review the diff.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use kumosql_googlesql_fixtures::pin::PIN_COMMIT;
use kumosql_googlesql_fixtures::Split;

use super::score::{Run, SCHEME};

pub const PATH: &str = "tests/conformance/baseline.tsv";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileLine {
    pub split: Split,
    pub cases: usize,
    pub scored: usize,
    pub exact: usize,
}

#[derive(Clone, Debug, Default)]
pub struct Baseline {
    pub files: BTreeMap<String, FileLine>,
    pub cases: BTreeMap<String, String>,
}

/// The checked-in baseline.
pub fn load() -> Baseline {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(PATH);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    parse(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

pub fn parse(text: &str) -> Result<Baseline, String> {
    let mut b = Baseline::default();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split('\t').collect();
        let bad = || format!("line {}: cannot read {line:?}", n + 1);
        match parts.as_slice() {
            ["file", stem, split, cases, scored, exact] => {
                let num = |s: &str| s.parse::<usize>().map_err(|_| bad());
                b.files.insert(
                    stem.to_string(),
                    FileLine {
                        split: Split::parse(split).ok_or_else(bad)?,
                        cases: num(cases)?,
                        scored: num(scored)?,
                        exact: num(exact)?,
                    },
                );
            }
            ["case", id, label] => {
                b.cases.insert(id.to_string(), label.to_string());
            }
            _ => return Err(bad()),
        }
    }
    Ok(b)
}

/// The baseline text of a full run.
pub fn render(run: &Run, note: &str) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "# KumoSQL-Rust reference-evaluator conformance baseline: GoogleSQL compliance tests at {PIN_COMMIT},"
    );
    let _ = writeln!(
        s,
        "# split scheme `{}`. See docs/googlesql-conformance.md. {note}",
        SCHEME.as_str()
    );
    let _ = writeln!(
        s,
        "# file<TAB>stem<TAB>split<TAB>cases<TAB>scored<TAB>exact"
    );
    let _ = writeln!(
        s,
        "# case<TAB>case id<TAB>outcome (every scored case except plain exact matches)"
    );
    let mut files = run.files.clone();
    files.sort_by(|a, b| a.stem.cmp(&b.stem));
    for f in &files {
        let _ = writeln!(
            s,
            "file\t{}\t{}\t{}\t{}\t{}",
            f.stem,
            f.split.as_str(),
            f.cases,
            f.scored,
            f.exact
        );
    }
    let mut cases: Vec<(&str, String)> = run
        .results
        .iter()
        .filter(|r| r.outcome.is_listed())
        .map(|r| (r.id.as_str(), r.outcome.label()))
        .collect();
    cases.sort();
    for (id, label) in cases {
        let _ = writeln!(s, "case\t{id}\t{label}");
    }
    s
}

/// Differences between a run and the baseline. With `all_files`, files the run did not score are
/// differences too; otherwise only the run's files are compared (the offline sample).
pub fn diff(baseline: &Baseline, run: &Run, all_files: bool) -> Vec<String> {
    let mut out = Vec::new();
    let stems: BTreeSet<&str> = run.files.iter().map(|f| f.stem.as_str()).collect();
    for f in &run.files {
        let now = FileLine {
            split: f.split,
            cases: f.cases,
            scored: f.scored,
            exact: f.exact,
        };
        match baseline.files.get(&f.stem) {
            None => out.push(format!("file {}: not in the baseline", f.stem)),
            Some(was) if *was != now => out.push(format!(
                "file {}: was {} cases, {} scored, {} exact ({}); now {} cases, {} scored, {} exact ({})",
                f.stem,
                was.cases,
                was.scored,
                was.exact,
                was.split.as_str(),
                now.cases,
                now.scored,
                now.exact,
                now.split.as_str()
            )),
            _ => {}
        }
    }
    if all_files {
        for stem in baseline.files.keys() {
            if !stems.contains(stem.as_str()) {
                out.push(format!("file {stem}: in the baseline but not scored"));
            }
        }
    }
    let file_of = |id: &str| id.split('/').next().unwrap_or(id).to_string();
    let mut seen = BTreeSet::new();
    for r in run.results.iter().filter(|r| r.outcome.is_scored()) {
        seen.insert(r.id.as_str());
        let now = r.outcome.label();
        let was = baseline.cases.get(&r.id).cloned();
        let was_text = was.clone().unwrap_or_else(|| "exact".into());
        let same = match &was {
            Some(w) => *w == now,
            None => !r.outcome.is_listed(),
        };
        if !same {
            let direction = if r.outcome.is_exact() {
                "improved"
            } else if was.is_none() {
                "REGRESSED"
            } else {
                "changed"
            };
            out.push(format!(
                "case {}: {direction}: was {was_text}, now {now}{}",
                r.id,
                if r.detail.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", r.detail)
                }
            ));
        }
    }
    for (id, label) in &baseline.cases {
        if stems.contains(file_of(id).as_str()) && !seen.contains(id.as_str()) {
            out.push(format!("case {id}: was {label}, now not scored"));
        }
        if all_files && !stems.contains(file_of(id).as_str()) {
            out.push(format!("case {id}: was {label}, its file was not scored"));
        }
    }
    out
}

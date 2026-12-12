//! The reproducible local summary, the protected-case baseline and the JSON report.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::Duration;

use serde_json::{json, Value as Json};

use crate::format::{Expected, Mode};
use crate::score::{Cause, Outcome, Record};

/// Case id -> mode name -> the outcome class that must not be lost (`proved` or `refuted`).
pub type Floor = BTreeMap<String, BTreeMap<String, String>>;

pub fn parse_floor(text: &str) -> Result<Floor, String> {
    let floor: Floor = serde_json::from_str(text).map_err(|e| format!("floor: {e}"))?;
    for (id, modes) in &floor {
        for (mode, class) in modes {
            if Mode::parse(mode).is_none() {
                return Err(format!("floor {id}: unknown mode {mode}"));
            }
            if class != "proved" && class != "refuted" {
                return Err(format!(
                    "floor {id}/{mode}: {class} is not proved or refuted"
                ));
            }
        }
    }
    Ok(floor)
}

/// Every protected (case, mode) pair that no longer reaches its recorded class, and every
/// run that is simply wrong.
pub fn failures(records: &[Record], floor: &Floor) -> Vec<String> {
    let mut out = Vec::new();
    for r in records {
        if let Outcome::Wrong(why) = &r.outcome {
            out.push(format!("WRONG {} [{}]: {why}", r.id, r.mode.name()));
        }
        if let Some(class) = floor.get(&r.id).and_then(|m| m.get(r.mode.name())) {
            if r.outcome.class() != class {
                out.push(format!(
                    "LOST {} [{}]: protected as {class}, now {} ({})",
                    r.id,
                    r.mode.name(),
                    r.outcome.class(),
                    r.reason
                ));
            }
        }
    }
    out
}

/// Protected pairs whose id the loaded cases do not contain. Only ids of the smoke set must
/// exist: the shared corpus may be absent from a checkout.
pub fn missing_protected(records: &[Record], floor: &Floor) -> Vec<String> {
    floor
        .iter()
        .filter(|(id, _)| id.starts_with("smoke_") && !records.iter().any(|r| &r.id == *id))
        .map(|(id, _)| format!("MISSING {id}: protected but not loaded"))
        .collect()
}

/// The baseline the current records would justify (`proved` and `refuted` only).
pub fn proposed_floor(records: &[Record]) -> Floor {
    let mut floor = Floor::new();
    for r in records {
        if matches!(r.outcome, Outcome::Proved | Outcome::Refuted) {
            floor
                .entry(r.id.clone())
                .or_default()
                .insert(r.mode.name().into(), r.outcome.class().into());
        }
    }
    floor
}

#[derive(Default, Clone)]
struct Counts {
    cases: usize,
    proved: usize,
    refuted: usize,
    refuted_below: usize,
    conditional: usize,
    unknown: BTreeMap<&'static str, usize>,
    error: usize,
    unsupported: usize,
    timed_out: usize,
    wrong: usize,
    expected_equivalent: usize,
    expected_different: usize,
}

impl Counts {
    fn add(&mut self, r: &Record) {
        self.cases += 1;
        match r.expected {
            Expected::Equivalent => self.expected_equivalent += 1,
            Expected::Different => self.expected_different += 1,
            _ => {}
        }
        match &r.outcome {
            Outcome::Proved => self.proved += 1,
            Outcome::Refuted => self.refuted += 1,
            Outcome::RefutedBelowWeakest => self.refuted_below += 1,
            Outcome::Conditional => self.conditional += 1,
            Outcome::Unknown(cause) => *self.unknown.entry(cause.name()).or_default() += 1,
            Outcome::Error => self.error += 1,
            Outcome::Unsupported(_) => self.unsupported += 1,
            Outcome::TimedOut => self.timed_out += 1,
            Outcome::Wrong(_) => self.wrong += 1,
        }
    }

    fn unknown_total(&self) -> usize {
        self.unknown.values().sum()
    }

    fn unknown_text(&self) -> String {
        if self.unknown.is_empty() {
            return "0".into();
        }
        let parts: Vec<String> = [Cause::Unreadable, Cause::Timeout, Cause::Unproven]
            .iter()
            .filter_map(|c| {
                self.unknown
                    .get(c.name())
                    .map(|n| format!("{}:{n}", c.name()))
            })
            .collect();
        format!("{} ({})", self.unknown_total(), parts.join(" "))
    }
}

pub fn percentile(sorted: &[Duration], p: f64) -> Duration {
    if sorted.is_empty() {
        return Duration::ZERO;
    }
    let rank = ((sorted.len() as f64 - 1.0) * p).ceil() as usize;
    sorted[rank.min(sorted.len() - 1)]
}

/// A text table: per split and mode, one row per family with the denominators.
pub fn summary(records: &[Record]) -> String {
    let mut out = String::new();
    let substantive: Vec<&Record> = records.iter().filter(|r| !r.identity).collect();
    let identity = records.len() - substantive.len();
    let distinct: std::collections::BTreeSet<&str> =
        records.iter().map(|r| r.id.as_str()).collect();
    let _ = writeln!(
        out,
        "four-mode proof harness: {} cases x 4 modes ({} runs); {} identity runs excluded from substantive coverage",
        distinct.len(),
        records.len(),
        identity
    );
    let mut splits: Vec<&str> = substantive.iter().map(|r| r.split).collect();
    splits.sort();
    splits.dedup();
    for split in splits {
        for mode in Mode::ALL {
            let mut families: BTreeMap<&str, Counts> = BTreeMap::new();
            let mut total = Counts::default();
            let mut times = Vec::new();
            for r in substantive
                .iter()
                .filter(|r| r.split == split && r.mode == mode)
            {
                families.entry(r.family.as_str()).or_default().add(r);
                total.add(r);
                times.push(r.latency);
            }
            times.sort();
            let _ = writeln!(
                out,
                "\n[{split}] mode {:<9} latency p50 {:?} p95 {:?}",
                mode.name(),
                percentile(&times, 0.5),
                percentile(&times, 0.95)
            );
            let _ = writeln!(
                out,
                "  {:<14} {:>5} {:>6} {:>7} {:>9} {:>7} {:>22} {:>5} {:>7} {:>5} {:>5}",
                "family",
                "cases",
                "proved",
                "refuted",
                "refut<wk",
                "cond.",
                "unknown",
                "error",
                "unsupp.",
                "timeo",
                "wrong"
            );
            let mut rows: Vec<(&str, &Counts)> = families.iter().map(|(k, v)| (*k, v)).collect();
            rows.push(("TOTAL", &total));
            for (name, c) in rows {
                let _ = writeln!(
                    out,
                    "  {:<14} {:>5} {:>6} {:>7} {:>9} {:>7} {:>22} {:>5} {:>7} {:>5} {:>5}",
                    name,
                    c.cases,
                    c.proved,
                    c.refuted,
                    c.refuted_below,
                    c.conditional,
                    c.unknown_text(),
                    c.error,
                    c.unsupported,
                    c.timed_out,
                    c.wrong
                );
            }
            let _ = writeln!(
                out,
                "  proved {}/{} expected-equivalent, refuted {}/{} expected-different",
                total.proved, total.expected_equivalent, total.refuted, total.expected_different
            );
        }
    }
    out
}

pub fn to_json(records: &[Record]) -> Json {
    let runs: Vec<Json> = records
        .iter()
        .map(|r| {
            json!({
                "id": r.id,
                "family": r.family,
                "split": r.split,
                "origin": r.origin,
                "identity": r.identity,
                "expected": format!("{:?}", r.expected).to_lowercase(),
                "weakest_mode": r.weakest_mode.name(),
                "mode": r.mode.name(),
                "mode_expected": format!("{:?}", r.mode_expected).to_lowercase(),
                "status": r.status,
                "outcome": r.outcome.class(),
                "unknown_cause": match &r.outcome { Outcome::Unknown(c) => Json::from(c.name()), _ => Json::Null },
                "detail": match &r.outcome {
                    Outcome::Wrong(w) | Outcome::Unsupported(w) => Json::from(w.as_str()),
                    _ => Json::Null,
                },
                "reason": r.reason,
                "proof_method": r.proof_method,
                "assumptions": r.assumptions,
                "assumption_sources": r.assumption_sources,
                "conditions": r.conditions,
                "analyst_outcome": r.analyst_outcome,
                "scope": r.scope,
                "witness_check": r.witness.name(),
                "latency_micros": r.latency.as_micros() as u64,
            })
        })
        .collect();
    json!({ "format": "kumosql-four-mode-report-1", "runs": runs })
}

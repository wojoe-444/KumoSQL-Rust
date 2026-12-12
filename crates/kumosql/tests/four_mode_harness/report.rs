//! The reproducible local summary, the protected-case baselines and the JSON report.
//!
//! Two baselines guard two readings of a result. The legacy raw floor (`four_mode_floor.json`)
//! protects what the prover answered and the case confirms, exactly as before. The credited
//! floor (`four_mode_credited_floor.json`) protects the stricter reading: an assertion-free
//! proof of successful results, or a refutation this harness checked itself. The raw floor is
//! never edited to match the credited one. Every raw entry the credited floor does not hold sits
//! in the migration ledger (`four_mode_credit_migration.json`) with the reason it is not
//! credited, so a demotion is a visible, reviewed line and never a silent loss.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::Duration;

use serde_json::{json, Value as Json};

use crate::evidence::Credit;
use crate::format::{Expected, Mode};
use crate::score::{Cause, Outcome, Record, Witness};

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

/// Case id -> mode name -> why a raw-protected result is not credited.
pub type Ledger = BTreeMap<String, BTreeMap<String, String>>;

pub fn parse_ledger(text: &str) -> Result<Ledger, String> {
    let ledger: Ledger = serde_json::from_str(text).map_err(|e| format!("migration: {e}"))?;
    for (id, modes) in &ledger {
        for (mode, why) in modes {
            if Mode::parse(mode).is_none() {
                return Err(format!("migration {id}: unknown mode {mode}"));
            }
            if why.trim().is_empty() {
                return Err(format!("migration {id}/{mode}: no reason"));
            }
        }
    }
    Ok(ledger)
}

/// Every protected credited (case, mode) pair whose result no longer earns its credit. A
/// result that is still `proved` or `refuted` raw but no longer credited is lost here even
/// though the raw floor still holds.
pub fn credited_failures(records: &[Record], credited: &Floor) -> Vec<String> {
    let mut out = Vec::new();
    for r in records {
        if let Some(class) = credited.get(&r.id).and_then(|m| m.get(r.mode.name())) {
            if r.credited_class() != Some(class.as_str()) {
                out.push(format!(
                    "LOST-CREDIT {} [{}]: protected as credited {class}, now {} ({}, credit {}{})",
                    r.id,
                    r.mode.name(),
                    r.outcome.class(),
                    r.reason,
                    r.credit.class(),
                    r.credit.why().map(|w| format!(": {w}")).unwrap_or_default()
                ));
            }
        }
    }
    out
}

/// The credited floor the current records would justify.
pub fn proposed_credited_floor(records: &[Record]) -> Floor {
    let mut floor = Floor::new();
    for r in records {
        if let Some(class) = r.credited_class() {
            floor
                .entry(r.id.clone())
                .or_default()
                .insert(r.mode.name().into(), class.into());
        }
    }
    floor
}

/// The ledger the current records would justify: each raw-protected pair that is not credited,
/// with the reason.
pub fn proposed_ledger(records: &[Record], raw: &Floor) -> Ledger {
    let mut ledger = Ledger::new();
    for r in records {
        let Some(class) = raw.get(&r.id).and_then(|m| m.get(r.mode.name())) else {
            continue;
        };
        if r.credited_class() == Some(class.as_str()) {
            continue;
        }
        let why = match &r.credit {
            Credit::Conditional(w) | Credit::Unchecked(w) => w.clone(),
            _ => format!("now {}: {}", r.outcome.class(), r.reason),
        };
        ledger
            .entry(r.id.clone())
            .or_default()
            .insert(r.mode.name().into(), why);
    }
    ledger
}

/// The migration is explicit. Every raw-protected pair is either in the credited floor or in the
/// ledger, never both and never neither; nothing is credited that the raw floor does not protect;
/// a ledger line that is no longer true (the pair is credited now, or is not protected) is
/// stale. Ids the loaded cases do not hold are skipped unless they belong to the smoke set.
pub fn migration_problems(
    records: &[Record],
    raw: &Floor,
    credited: &Floor,
    ledger: &Ledger,
) -> Vec<String> {
    let mut out = Vec::new();
    let held = |id: &str| id.starts_with("smoke_") || records.iter().any(|r| r.id == id);
    for (id, modes) in raw {
        if !held(id) {
            continue;
        }
        for (mode, class) in modes {
            let c = credited.get(id).and_then(|m| m.get(mode));
            let l = ledger.get(id).and_then(|m| m.get(mode));
            match (c, l) {
                (Some(_), Some(_)) => out.push(format!(
                    "AMBIGUOUS {id} [{mode}]: in both the credited floor and the migration ledger"
                )),
                (None, None) => out.push(format!(
                    "UNLEDGERED {id} [{mode}]: protected as {class} in the raw floor, but neither credited nor explained in the migration ledger"
                )),
                (Some(c), None) if c != class => out.push(format!(
                    "MISMATCH {id} [{mode}]: raw floor says {class}, credited floor says {c}"
                )),
                _ => {}
            }
        }
    }
    for (id, modes) in credited {
        for mode in modes.keys() {
            if raw.get(id).and_then(|m| m.get(mode)).is_none() {
                out.push(format!(
                    "CREDITED-NOT-RAW {id} [{mode}]: the credited floor protects a pair the raw floor does not"
                ));
            }
        }
    }
    for (id, modes) in ledger {
        for mode in modes.keys() {
            let Some(class) = raw.get(id).and_then(|m| m.get(mode)) else {
                out.push(format!(
                    "STALE {id} [{mode}]: the migration ledger explains a pair the raw floor does not protect"
                ));
                continue;
            };
            if let Some(r) = records
                .iter()
                .find(|r| &r.id == id && r.mode.name() == mode)
            {
                if r.credited_class() == Some(class.as_str()) {
                    out.push(format!(
                        "PROMOTE {id} [{mode}]: now credited as {class}; move it from the migration ledger to the credited floor"
                    ));
                }
            }
        }
    }
    out
}

#[derive(Default, Clone)]
struct Counts {
    cases: usize,
    proved: usize,
    credited_proved: usize,
    credited_refuted: usize,
    /// raw proofs that rest on more than the errors scope
    demoted: usize,
    /// refutations whose witness was not evaluable
    unevaluable: usize,
    /// refutations nothing independent supports
    unsupported_witness: usize,
    proof_evidence: BTreeMap<&'static str, usize>,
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
        if r.credited_proof() {
            self.credited_proved += 1;
        }
        if r.outcome == Outcome::Refuted && r.credit == Credit::Credited {
            self.credited_refuted += 1;
        }
        if r.outcome == Outcome::Proved {
            if matches!(r.credit, Credit::Conditional(_)) {
                self.demoted += 1;
            }
            if let Some(e) = r.evidence_mode {
                *self.proof_evidence.entry(e.name()).or_default() += 1;
            }
        }
        if matches!(r.outcome, Outcome::Refuted | Outcome::RefutedBelowWeakest) {
            match r.witness {
                Witness::Unevaluable(_) => self.unevaluable += 1,
                Witness::Unsupported(_) => self.unsupported_witness += 1,
                _ => {}
            }
        }
    }

    fn evidence_text(&self) -> String {
        if self.proof_evidence.is_empty() {
            return "none".into();
        }
        self.proof_evidence
            .iter()
            .map(|(k, v)| format!("{k} {v}"))
            .collect::<Vec<_>>()
            .join(", ")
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
                "  raw (legacy floor): proved {}/{} expected-equivalent, refuted {}/{} expected-different",
                total.proved, total.expected_equivalent, total.refuted, total.expected_different
            );
            let _ = writeln!(
                out,
                "  credited: proved {}/{} (assertion-free, errors scope only), refuted {}/{} (witness checked here); {} proof(s) conditional, {} refutation(s) unchecked ({} not evaluable, {} unsupported)",
                total.credited_proved,
                total.expected_equivalent,
                total.credited_refuted,
                total.expected_different,
                total.demoted,
                total.unevaluable + total.unsupported_witness,
                total.unevaluable,
                total.unsupported_witness
            );
            let _ = writeln!(out, "  evidence of raw proofs: {}", total.evidence_text());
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
                "open_assumptions": r.open_assumptions,
                "evidence_mode": r.evidence_mode.map(|e| e.name()),
                "inherited_from": r.inherited_from.map(|m| m.name()),
                "scope": r.scope,
                "analyst_outcome": r.analyst_outcome,
                "credit": r.credit.class(),
                "credit_reason": r.credit.why(),
                "output_labels": r.labels,
                "witness_check": r.witness.name(),
                "witness_detail": r.witness.detail(),
                "latency_micros": r.latency.as_micros() as u64,
            })
        })
        .collect();
    json!({ "format": "kumosql-four-mode-report-2", "runs": runs })
}

//! Turn a prover answer into a scored record. The expectation of a case rules out some answers
//! (a proof of an inequivalent pair, a proof below the weakest mode that suffices); those are
//! `wrong` and fail the run. Nothing here lowers a standard to reach a number.
//!
//! A record keeps three things apart. The raw `outcome` is what the prover answered, judged
//! against the case (the legacy floor protects it). The `evidence_mode`, `scope` and
//! `analyst_outcome` say what the answer rests on and what it guarantees. The `credit` is the
//! stricter reading the credited metrics count: an assertion-free proof of successful results,
//! or a refutation this harness checked itself.

use std::collections::BTreeSet;
use std::time::Duration;

use kumosql::prover::schema::base_type;
use kumosql::prover::{
    evaluate_sql, Counterexample, EquivalenceResult, EquivalenceStatus, Value,
    EXACT_ARITHMETIC_ASSUMPTION,
};

use crate::evidence::{classify as classify_assumption, Basis, Credit, EvidenceMode};
use crate::facts::{build_database, contract_check, ContractCheck};
use crate::format::{Case, Expected, Mode};
use crate::modes::{ModeInput, Run};
use crate::shape::{self, Labels};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Cause {
    /// A side is not a query the prover reads.
    Unreadable,
    Timeout,
    Unproven,
}

impl Cause {
    pub fn name(self) -> &'static str {
        match self {
            Cause::Unreadable => "unreadable",
            Cause::Timeout => "timeout",
            Cause::Unproven => "unproven",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Expected equivalent, proven at or above the weakest sufficient mode.
    Proved,
    /// Expected different, refuted.
    Refuted,
    /// Expected equivalent only given stronger input, refuted with a checked witness in a weaker
    /// mode. Correct, but not a catch of an unsafe change.
    RefutedBelowWeakest,
    Conditional,
    Unknown(Cause),
    /// Expected invalid, and the prover reported a syntax or column resolution error.
    Error,
    Unsupported(String),
    TimedOut,
    Wrong(String),
}

impl Outcome {
    pub fn class(&self) -> &'static str {
        match self {
            Outcome::Proved => "proved",
            Outcome::Refuted => "refuted",
            Outcome::RefutedBelowWeakest => "refuted_below_weakest",
            Outcome::Conditional => "conditional",
            Outcome::Unknown(_) => "unknown",
            Outcome::Error => "error",
            Outcome::Unsupported(_) => "unsupported",
            Outcome::TimedOut => "timed_out",
            Outcome::Wrong(_) => "wrong",
        }
    }
}

/// What re-evaluating the prover's refutation on its own showed. Only `Confirmed` and
/// `Structural` are checked. `Unevaluable` and `Unsupported` are reported apart and never count
/// as checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Witness {
    /// No refutation, so nothing to check.
    None,
    /// Both queries ran on a database this harness built and the results differ.
    Confirmed,
    /// A refutation without a database whose output shapes this harness found different in the
    /// text of the queries (arity, or names beyond case).
    Structural(String),
    /// The queries agree on the counterexample, or it is no valid database for its mode: a
    /// missing cell, incompatible types, duplicate table keys, a broken contract.
    Failed(String),
    /// The bounded evaluator does not model the queries.
    Unevaluable(String),
    /// Nothing independent supports the refutation, or the harness cannot read what it rests on.
    Unsupported(String),
}

impl Witness {
    pub fn name(&self) -> &'static str {
        match self {
            Witness::None => "none",
            Witness::Confirmed => "confirmed",
            Witness::Structural(_) => "structural",
            Witness::Failed(_) => "failed",
            Witness::Unevaluable(_) => "unevaluable",
            Witness::Unsupported(_) => "unsupported",
        }
    }

    /// Whether this harness verified the refutation itself.
    pub fn is_checked(&self) -> bool {
        matches!(self, Witness::Confirmed | Witness::Structural(_))
    }

    pub fn detail(&self) -> Option<&str> {
        match self {
            Witness::Structural(w)
            | Witness::Failed(w)
            | Witness::Unevaluable(w)
            | Witness::Unsupported(w) => Some(w),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Record {
    pub id: String,
    pub family: String,
    pub split: &'static str,
    pub origin: &'static str,
    pub identity: bool,
    pub expected: Expected,
    pub weakest_mode: Mode,
    pub mode: Mode,
    /// What an ideal engine answers with exactly this mode's inputs.
    pub mode_expected: Expected,
    /// `proven`, `not_equivalent`, `unknown` or `unsupported`.
    pub status: &'static str,
    pub outcome: Outcome,
    pub reason: String,
    pub proof_method: Option<String>,
    pub assumptions: Vec<String>,
    /// Where the facts a proof or condition rests on came from.
    pub assumption_sources: BTreeSet<&'static str>,
    /// Listed assumptions that are external hypotheses or not understood. Each keeps a proof
    /// conditional until a case discharges it.
    pub open_assumptions: Vec<String>,
    pub conditions: Vec<String>,
    /// The inputs the answer used, which is not the mode the run was given. `None` when the mode
    /// could not take the case. A proof or refutation that a weaker mode also reached carries
    /// that weaker mode, and `inherited_from` names it.
    pub evidence_mode: Option<EvidenceMode>,
    pub inherited_from: Option<Mode>,
    /// `successful_results` when a proof lists that runtime errors are not modeled, else `none`.
    /// A property of the theorem, apart from the evidence and the outcome.
    pub scope: &'static str,
    /// The analyst outcome of docs/equivalence-contract.md (#96) this result supports:
    /// `scoped`, `conditional`, `witnessed_difference` or `unresolved`. `scoped` needs the
    /// errors scope as the only premise beyond supplied names and types. The prover never
    /// reaches `unconditional`, because it does not prove SQL errors absent.
    pub analyst_outcome: &'static str,
    pub credit: Credit,
    /// How the output labels of the two sides compare in the text (`same`, `case_only`,
    /// `differ`, `unknown`).
    pub labels: &'static str,
    pub witness: Witness,
    pub latency: Duration,
}

impl Record {
    /// A proof of the case that earns full credit.
    pub fn credited_proof(&self) -> bool {
        self.outcome == Outcome::Proved && self.credit == Credit::Credited
    }

    /// A refutation of the case whose witness this harness checked.
    pub fn credited_refutation(&self) -> bool {
        matches!(
            self.outcome,
            Outcome::Refuted | Outcome::RefutedBelowWeakest
        ) && self.credit == Credit::Credited
    }

    /// The credited class of the legacy floor (`proved` or `refuted`), when the record earns it.
    pub fn credited_class(&self) -> Option<&'static str> {
        match &self.outcome {
            Outcome::Proved if self.credit == Credit::Credited => Some("proved"),
            Outcome::Refuted if self.credit == Credit::Credited => Some("refuted"),
            _ => None,
        }
    }

    fn refresh_analyst_outcome(&mut self) {
        self.analyst_outcome = match (&self.outcome, &self.credit) {
            (Outcome::Proved, Credit::Credited) => "scoped",
            (Outcome::Proved, _) => "conditional",
            (Outcome::Conditional, _) => "conditional",
            (Outcome::Refuted | Outcome::RefutedBelowWeakest, Credit::Credited) => {
                "witnessed_difference"
            }
            _ => "unresolved",
        };
    }
}

fn describe(
    case: &Case,
    mode: Mode,
    status: &'static str,
    outcome: Outcome,
    reason: String,
    latency: Duration,
) -> Record {
    Record {
        id: case.id.clone(),
        family: case.family.clone(),
        split: case.split.name(),
        origin: case.origin,
        identity: case.identity,
        expected: case.expected,
        weakest_mode: case.weakest_mode,
        mode,
        mode_expected: case.expected_in(mode),
        status,
        outcome,
        reason,
        proof_method: None,
        assumptions: Vec::new(),
        assumption_sources: BTreeSet::new(),
        open_assumptions: Vec::new(),
        conditions: Vec::new(),
        evidence_mode: None,
        inherited_from: None,
        scope: "none",
        analyst_outcome: "unresolved",
        credit: Credit::NotCredited,
        labels: "unknown",
        witness: Witness::None,
        latency,
    }
}

/// The type a value must fit, as the evaluator holds it. `None`: no evaluator value exists for
/// the type, so the cell cannot be judged.
fn fits(value: &Value, declared: &str) -> Option<bool> {
    let base = base_type(declared);
    match (value, base.as_str()) {
        (Value::Null, _) => Some(true),
        (Value::Int(_), "INT64" | "FLOAT64" | "NUMERIC" | "BIGNUMERIC") => Some(true),
        (Value::Float(_), "FLOAT64") => Some(true),
        (Value::Numeric(_), "NUMERIC" | "BIGNUMERIC") => Some(true),
        (Value::Str(_), "STRING") => Some(true),
        (Value::Bool(_), "BOOL") => Some(true),
        (Value::Date(_), "DATE") => Some(true),
        (_, "INT64" | "FLOAT64" | "NUMERIC" | "BIGNUMERIC" | "STRING" | "BOOL" | "DATE") => {
            Some(false)
        }
        _ => None,
    }
}

/// The counterexample as a database, or the witness that says why it is none. It never fills
/// anything in: a missing cell is not NULL, duplicate tables are invalid,
/// and a value that does not fit its declared type is not that column's.
fn counterexample_database(
    input: &ModeInput,
    cex: &Counterexample,
) -> Result<kumosql::prover::Database, Witness> {
    let failed =
        |why: String| Witness::Failed(format!("the counterexample is no valid database: {why}"));
    if let Some(name) = cex.tables.keys().find(|n| !cex.columns.contains_key(*n)) {
        return Err(failed(format!("rows for {name}, which lists no columns")));
    }
    let mut tables = Vec::new();
    for (name, columns) in &cex.columns {
        let key = match &input.schema {
            Some(schema) => crate::shape::table_key(name, schema.tables.keys()).map_err(failed)?,
            None => name.clone(),
        };
        let declared = input.schema.as_ref().and_then(|s| s.tables.get(&key));
        let mut rows = Vec::new();
        let listed = cex.tables.get(name).map(Vec::as_slice).unwrap_or_default();
        for (i, row) in listed.iter().enumerate() {
            if let Some(extra) = row.keys().find(|k| !columns.contains(k)) {
                return Err(failed(format!(
                    "row {i} of {name} has a cell for the unknown column {extra}"
                )));
            }
            let mut cells = Vec::new();
            for column in columns {
                let Some(value) = row.get(column) else {
                    return Err(failed(format!(
                        "row {i} of {name} has no value for column {column}; a missing cell is never read as NULL"
                    )));
                };
                if let Some(ty) = declared.and_then(|t| t.type_of(column)) {
                    match fits(value, ty) {
                        Some(true) => {}
                        Some(false) => {
                            return Err(failed(format!(
                                "{name}.{column} is {ty}, but row {i} holds {} {value:?}",
                                value.type_name()
                            )))
                        }
                        None => {
                            return Err(Witness::Unsupported(format!(
                                "{name}.{column} is {ty}, which the evaluator has no value for"
                            )))
                        }
                    }
                }
                cells.push(value.clone());
            }
            rows.push(cells);
        }
        tables.push((key, columns.clone(), rows));
    }
    let mut db = build_database(tables).map_err(failed)?;
    if let Some(schema) = &input.schema {
        for (key, table) in &schema.tables {
            db.tables
                .entry(key.clone())
                .or_insert_with(|| kumosql::prover::eval::Table {
                    columns: table.columns.clone(),
                    rows: Vec::new(),
                });
        }
    }
    Ok(db)
}

/// Run both queries on the prover's counterexample ourselves and compare. Never trust the
/// prover's own check: a refutation counts only when this independent evaluation agrees. Output
/// names compare exactly, case included.
pub fn recheck(case: &Case, input: &ModeInput, cex: &Counterexample) -> Witness {
    let db = match counterexample_database(input, cex) {
        Ok(db) => db,
        Err(witness) => return witness,
    };
    if input.mode == Mode::Contracts {
        match contract_check(case, &db) {
            ContractCheck::Holds => {}
            ContractCheck::Broken(broken) => {
                return Witness::Failed(format!("the counterexample breaks a contract: {broken}"))
            }
            // not shown to break a contract, but not shown to keep one either
            ContractCheck::Unresolved(why) => {
                return Witness::Unsupported(format!(
                    "the counterexample cannot be shown to keep the declared contracts: {why}"
                ))
            }
        }
    }
    let (l, r) = match (
        evaluate_sql(&input.left_sql, &db),
        evaluate_sql(&input.right_sql, &db),
    ) {
        (Ok(l), Ok(r)) => (l, r),
        (Err(e), _) | (_, Err(e)) => return Witness::Unevaluable(e.to_string()),
    };
    if l.columns != r.columns || !kumosql::prover::eval::same_bag(&l, &r) {
        Witness::Confirmed
    } else {
        Witness::Failed("both queries return the same result on the counterexample".into())
    }
}

/// The prover could not parse a query or resolve a declared column.
fn is_unreadable(reason: &str) -> bool {
    reason.contains("does not parse")
        || reason.contains("parse error")
        || reason.contains("is not a query")
        || reason.ends_with("references a column absent from its declared table")
}

/// Score one run.
pub fn classify(case: &Case, mode: Mode, run: &Run) -> Record {
    let (input, result) = match (&run.input, &run.result) {
        (Ok(input), Some(result)) => (input, result),
        (Err(why), _) => {
            return describe(
                case,
                mode,
                "unsupported",
                Outcome::Unsupported(why.clone()),
                why.clone(),
                run.latency,
            )
        }
        (Ok(_), None) => unreachable!("a run with an input has a result"),
    };
    score(case, mode, input, result, run.latency)
}

/// The inputs a result used, from this run alone. `authorized`: it consumed an admitted premise.
fn own_evidence(input: &ModeInput, authorized: bool) -> EvidenceMode {
    if authorized {
        EvidenceMode::AuthorizedAssumptions
    } else if !input.inlined_models.is_empty() {
        EvidenceMode::UpstreamDerived
    } else if input.schema.is_some() {
        EvidenceMode::NamesAndTypes
    } else {
        EvidenceMode::SqlOnly
    }
}

/// What a proof earns. Only the errors scope, plus the names and types the caller supplied, may
/// stand behind an assertion-free proof; anything else keeps it conditional.
fn proof_credit(authorized: bool, open: &[String], scope_listed: bool, labels: &Labels) -> Credit {
    let mut why = Vec::new();
    if authorized {
        why.push("rests on declared or discharged premises".to_string());
    }
    if !open.is_empty() {
        why.push(format!(
            "rests on undischarged assumptions: {}",
            open.join("; ")
        ));
    }
    if !scope_listed {
        why.push("does not state that runtime errors are out of scope".to_string());
    }
    if let Labels::CaseOnly(detail) = labels {
        why.push(format!(
            "the prover compares names case-insensitively and {detail}"
        ));
    }
    if why.is_empty() {
        Credit::Credited
    } else {
        Credit::Conditional(why.join("; "))
    }
}

/// What a refutation earns: credit only for a witness this harness checked.
fn witness_credit(witness: &Witness) -> Credit {
    match witness {
        w if w.is_checked() => Credit::Credited,
        Witness::Unevaluable(why) => Credit::Unchecked(format!("not evaluable: {why}")),
        Witness::Unsupported(why) => Credit::Unchecked(format!("unsupported: {why}")),
        _ => Credit::NotCredited,
    }
}

fn score(
    case: &Case,
    mode: Mode,
    input: &ModeInput,
    result: &EquivalenceResult,
    latency: Duration,
) -> Record {
    let status = match result.status {
        EquivalenceStatus::Proven => "proven",
        EquivalenceStatus::NotEquivalent => "not_equivalent",
        EquivalenceStatus::Unknown => "unknown",
    };
    // what an ideal engine answers with this mode's inputs: the verdict the case states for the
    // mode, which is `unknown` below the weakest sufficient mode of a pair that needs more input
    let want = case.expected_in(mode);
    // a pair whose truth is known but not decidable from this mode's inputs
    let below = want == Expected::Unknown
        && matches!(case.expected, Expected::Equivalent | Expected::Different);
    let mut witness = Witness::None;
    let labels = if result.status == EquivalenceStatus::Proven {
        shape::labels(&input.left_sql, &input.right_sql)
    } else {
        Labels::Unknown("no proof".into())
    };
    let outcome = match result.status {
        EquivalenceStatus::Proven => match want {
            // independent evidence that the shapes differ beats the prover's proof
            Expected::Equivalent if matches!(labels, Labels::Differ(_)) => {
                let Labels::Differ(why) = &labels else {
                    unreachable!()
                };
                Outcome::Wrong(format!("proved a pair whose output shapes differ: {why}"))
            }
            Expected::Equivalent => Outcome::Proved,
            _ if case.expected == Expected::Equivalent => Outcome::Wrong(format!(
                "proved in {} mode, below the weakest sufficient mode ({}): an unsound proof or a mislabeled case",
                mode.name(),
                case.weakest_mode.name()
            )),
            _ => Outcome::Wrong(format!(
                "proved a pair expected {:?}{}{}",
                case.expected,
                if below {
                    format!(" (undecidable in {} mode)", mode.name())
                } else {
                    String::new()
                },
                // reported, not excused: the proof is still a wrong verdict for this case
                if result
                    .assumptions
                    .iter()
                    .any(|a| a == EXACT_ARITHMETIC_ASSUMPTION)
                {
                    "; the proof lists the exact-arithmetic assumption"
                } else {
                    ""
                }
            )),
        },
        EquivalenceStatus::NotEquivalent => {
            witness = match &result.counterexample {
                Some(cex) => recheck(case, input, cex),
                // a refutation with no database is structural only if the text shows it
                None => shape::structural(&input.left_sql, &input.right_sql),
            };
            match (&witness, want) {
                (Witness::Failed(why), _) => Outcome::Wrong(format!("refutation does not hold: {why}")),
                (_, Expected::Different) => Outcome::Refuted,
                // below the weakest sufficient mode a refutation is right only when it carries a
                // witness this harness re-evaluated itself
                (Witness::Confirmed, _) if below => Outcome::RefutedBelowWeakest,
                (_, _) if below => Outcome::Wrong(format!(
                    "refuted a pair expected {:?} without a witness that re-evaluates",
                    case.expected
                )),
                (_, Expected::Equivalent) => {
                    Outcome::Wrong("refuted a pair expected equivalent in this mode".into())
                }
                (_, _) => Outcome::Wrong(format!("refuted a pair expected {:?}", case.expected)),
            }
        }
        EquivalenceStatus::Unknown => {
            if result.timed_out {
                Outcome::TimedOut
            } else if want == Expected::Invalid && is_unreadable(&result.reason) {
                Outcome::Error
            } else if is_unreadable(&result.reason) {
                Outcome::Unknown(Cause::Unreadable)
            } else if !result.conditions.is_empty() {
                Outcome::Conditional
            } else {
                Outcome::Unknown(Cause::Unproven)
            }
        }
    };
    let bases: Vec<Basis> = result
        .assumptions
        .iter()
        .map(|a| classify_assumption(a, &case.discharged))
        .collect();
    let authorized = bases.iter().any(|b| b.is_authorized());
    let open: Vec<String> = result
        .assumptions
        .iter()
        .zip(&bases)
        .filter(|(_, b)| b.is_open())
        .map(|(a, _)| a.clone())
        .collect();
    let scope_listed = bases.contains(&Basis::Scope);
    let mut sources: BTreeSet<&'static str> = bases.iter().map(|b| b.source()).collect();
    if result.status == EquivalenceStatus::Proven && !sources.contains("declared_facts") {
        sources.insert("no_declared_facts");
    }
    if !result.conditions.is_empty() {
        sources.insert("suggested_conditions");
    }
    let mut record = describe(case, mode, status, outcome, result.reason.clone(), latency);
    record.proof_method = result.proof_method.clone();
    record.assumptions = result.assumptions.clone();
    record.assumption_sources = sources;
    record.open_assumptions = open.clone();
    record.conditions = result.conditions.iter().map(|c| c.text.clone()).collect();
    record.scope = if result.status == EquivalenceStatus::Proven && scope_listed {
        "successful_results"
    } else {
        "none"
    };
    // a refutation is judged by its witness and the facts of the mode it ran in, a proof by the
    // premises it lists
    let used_facts = match record.outcome {
        Outcome::Proved => authorized,
        Outcome::Refuted | Outcome::RefutedBelowWeakest => mode == Mode::Contracts,
        _ => false,
    };
    record.evidence_mode = Some(own_evidence(input, used_facts));
    record.credit = match &record.outcome {
        Outcome::Proved => proof_credit(authorized, &open, scope_listed, &labels),
        Outcome::Refuted | Outcome::RefutedBelowWeakest => witness_credit(&witness),
        _ => Credit::NotCredited,
    };
    record.labels = labels.name();
    record.witness = witness;
    record.refresh_analyst_outcome();
    record
}

/// Give every proof and refutation the evidence mode it really needs. A mode adds inputs, so a
/// result that a weaker mode of the same case already reached did not need them: it keeps the
/// weaker evidence mode (and a proof the weaker credit), whatever the stronger run listed. An
/// inherited schema-only proof is therefore never reported as upstream-derived, and a proof a
/// key was not needed for is not reported as authorized.
///
/// A proof that lists an open premise of its own stays conditional however it is inherited.
pub fn attribute(records: &mut [Record]) {
    let ids: BTreeSet<String> = records.iter().map(|r| r.id.clone()).collect();
    for id in ids {
        let mut at: Vec<usize> = (0..records.len())
            .filter(|&i| records[i].id == id)
            .collect();
        at.sort_by_key(|&i| records[i].mode);
        for (pos, &i) in at.iter().enumerate() {
            let class = records[i].outcome.class();
            if !matches!(class, "proved" | "refuted") {
                continue;
            }
            let Some(&lower) = at[..pos]
                .iter()
                .find(|&&j| records[j].outcome.class() == class)
            else {
                continue;
            };
            let (evidence, credit, from) = (
                records[lower].evidence_mode,
                records[lower].credit.clone(),
                records[lower].mode,
            );
            let r = &mut records[i];
            r.evidence_mode = evidence;
            r.inherited_from = Some(from);
            if class == "proved" && r.open_assumptions.is_empty() {
                r.credit = credit;
            }
            r.refresh_analyst_outcome();
        }
    }
}

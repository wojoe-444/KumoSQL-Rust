//! Turn a prover answer into a scored record. The expectation of a case rules out some answers
//! (a proof of an inequivalent pair, a proof below the weakest mode that suffices); those are
//! `wrong` and fail the run. Nothing here lowers a standard to reach a number.

use std::collections::BTreeSet;
use std::time::Duration;

use kumosql::prover::eval::Table;
use kumosql::prover::{
    evaluate_sql, Counterexample, Database, EquivalenceResult, EquivalenceStatus, Value,
    DECLARED_FACTS_NOTE, EXACT_ARITHMETIC_ASSUMPTION, OPERAND_ASSUMPTION, ORDER_ASSUMPTION,
};

use crate::format::{Case, Expected, Mode};
use crate::modes::{ModeInput, Run};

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
    /// Expected invalid, and the prover said a side does not parse.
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

/// What re-evaluating the prover's counterexample on its own showed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Witness {
    /// No refutation, so nothing to check.
    None,
    /// Both queries ran on the counterexample database and differ.
    Confirmed,
    /// A refutation without a database: the output columns differ.
    Structural,
    /// The queries agree on the counterexample, or it breaks a contract of the mode.
    Failed(String),
    /// The bounded evaluator does not model the queries.
    Unevaluable(String),
}

impl Witness {
    pub fn name(&self) -> &'static str {
        match self {
            Witness::None => "none",
            Witness::Confirmed => "confirmed",
            Witness::Structural => "structural",
            Witness::Failed(_) => "failed",
            Witness::Unevaluable(_) => "unevaluable",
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
    /// `proven`, `not_equivalent`, `unknown` or `unsupported`.
    pub status: &'static str,
    pub outcome: Outcome,
    pub reason: String,
    pub proof_method: Option<String>,
    pub assumptions: Vec<String>,
    /// Where the facts a proof or condition rests on came from.
    pub assumption_sources: BTreeSet<&'static str>,
    pub conditions: Vec<String>,
    /// The analyst outcome of docs/equivalence-contract.md (#96) this result supports:
    /// `scoped`, `conditional`, `witnessed_difference` or `unresolved`. The prover never
    /// reaches `unconditional`, because it does not prove SQL errors absent.
    pub analyst_outcome: &'static str,
    /// `successful_results` when the proof lists that runtime errors are not modeled.
    pub scope: &'static str,
    pub witness: Witness,
    pub latency: Duration,
}

const MODELING: &[&str] = &[
    EXACT_ARITHMETIC_ASSUMPTION,
    OPERAND_ASSUMPTION,
    ORDER_ASSUMPTION,
];

/// Where one assumption came from.
pub fn source_of(assumption: &str) -> &'static str {
    if assumption == DECLARED_FACTS_NOTE {
        // the note the prover adds when keys, NOT NULL or foreign keys were declared
        "declared_facts"
    } else if assumption.ends_with("(declared)") {
        // "T has exactly its declared columns": names and types, not a contract
        "schema"
    } else if MODELING.contains(&assumption)
        || assumption.to_lowercase().contains("same type")
        || assumption.contains("never NaN")
        || assumption.contains("runtime error")
        || assumption.contains("errors")
        || assumption.contains("deterministic")
        || assumption.contains("same value")
    {
        "modeling"
    } else {
        "other"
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
        status,
        outcome,
        reason,
        proof_method: None,
        assumptions: Vec::new(),
        assumption_sources: BTreeSet::new(),
        conditions: Vec::new(),
        analyst_outcome: "unresolved",
        scope: "none",
        witness: Witness::None,
        latency,
    }
}

fn find_table<'a>(db: &'a Database, name: &str) -> Option<&'a Table> {
    let wanted = name.to_lowercase();
    if let Some(t) = db.tables.get(&wanted) {
        return Some(t);
    }
    let mut found = None;
    for (key, t) in &db.tables {
        if key.ends_with(&format!(".{wanted}")) || wanted.ends_with(&format!(".{key}")) {
            if found.is_some() {
                return None;
            }
            found = Some(t);
        }
    }
    found
}

fn column_index(table: &Table, column: &str) -> Option<usize> {
    table
        .columns
        .iter()
        .position(|c| c.eq_ignore_ascii_case(column))
}

/// The first explicit contract the counterexample database breaks, if any.
fn broken_contract(case: &Case, db: &Database) -> Option<String> {
    let c = &case.contracts;
    for (table, columns) in &c.not_null {
        let Some(t) = find_table(db, table) else {
            continue;
        };
        for column in columns {
            let Some(i) = column_index(t, column) else {
                continue;
            };
            if t.rows.iter().any(|r| r[i].is_null()) {
                return Some(format!("NULL in {table}.{column}, declared NOT NULL"));
            }
        }
    }
    for (table, keys) in &c.unique_keys {
        let Some(t) = find_table(db, table) else {
            continue;
        };
        for key in keys {
            let idx: Option<Vec<usize>> = key.iter().map(|k| column_index(t, k)).collect();
            let Some(idx) = idx else { continue };
            let mut seen = BTreeSet::new();
            for row in &t.rows {
                let tuple: Vec<String> = idx.iter().map(|&i| row[i].group_key()).collect();
                if !seen.insert(tuple) {
                    return Some(format!("duplicate key {key:?} in {table}"));
                }
            }
        }
    }
    for (table, fks) in &c.foreign_keys {
        let Some(t) = find_table(db, table) else {
            continue;
        };
        for fk in fks {
            let Some(parent) = find_table(db, &fk.parent) else {
                continue;
            };
            let child: Option<Vec<usize>> = fk.columns.iter().map(|k| column_index(t, k)).collect();
            let par: Option<Vec<usize>> = fk
                .parent_columns
                .iter()
                .map(|k| column_index(parent, k))
                .collect();
            let (Some(child), Some(par)) = (child, par) else {
                continue;
            };
            let parents: BTreeSet<Vec<String>> = parent
                .rows
                .iter()
                .map(|r| par.iter().map(|&i| r[i].group_key()).collect())
                .collect();
            for row in &t.rows {
                if child.iter().any(|&i| row[i].is_null()) {
                    continue;
                }
                let tuple: Vec<String> = child.iter().map(|&i| row[i].group_key()).collect();
                if !parents.contains(&tuple) {
                    return Some(format!(
                        "{table}.{:?} has no parent row in {}",
                        fk.columns, fk.parent
                    ));
                }
            }
        }
    }
    None
}

/// Run both queries on the prover's counterexample ourselves and compare. Never trust the
/// prover's own check: a refutation counts only when this independent evaluation agrees.
pub fn recheck(case: &Case, input: &ModeInput, cex: &Counterexample) -> Witness {
    let mut db = Database::new();
    for (name, columns) in &cex.columns {
        let rows = cex
            .tables
            .get(name)
            .map(|rows| {
                rows.iter()
                    .map(|row| {
                        columns
                            .iter()
                            .map(|c| row.get(c).cloned().unwrap_or(Value::Null))
                            .collect::<Vec<_>>()
                    })
                    .collect()
            })
            .unwrap_or_default();
        db.insert(
            name,
            Table {
                columns: columns.clone(),
                rows,
            },
        );
    }
    if input.mode == Mode::Contracts {
        if let Some(broken) = broken_contract(case, &db) {
            return Witness::Failed(format!("the counterexample breaks a contract: {broken}"));
        }
    }
    let (l, r) = match (
        evaluate_sql(&input.left_sql, &db),
        evaluate_sql(&input.right_sql, &db),
    ) {
        (Ok(l), Ok(r)) => (l, r),
        (Err(e), _) | (_, Err(e)) => return Witness::Unevaluable(e.to_string()),
    };
    let names_differ = l.columns.len() != r.columns.len()
        || l.columns
            .iter()
            .zip(&r.columns)
            .any(|(a, b)| !a.eq_ignore_ascii_case(b));
    if names_differ || !kumosql::prover::eval::same_bag(&l, &r) {
        Witness::Confirmed
    } else {
        Witness::Failed("both queries return the same result on the counterexample".into())
    }
}

/// The prover could not read a side as a query: a syntax error, or text that is no query.
fn is_unreadable(reason: &str) -> bool {
    reason.contains("does not parse")
        || reason.contains("parse error")
        || reason.contains("is not a query")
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
    let below = mode < case.weakest_mode;
    let mut witness = Witness::None;
    let outcome = match result.status {
        EquivalenceStatus::Proven => match case.expected {
            Expected::Equivalent if below => Outcome::Wrong(format!(
                "proved in {} mode, below the weakest sufficient mode ({}): an unsound proof or a mislabeled case",
                mode.name(),
                case.weakest_mode.name()
            )),
            Expected::Equivalent => Outcome::Proved,
            other => Outcome::Wrong(format!("proved a pair expected {other:?}")),
        },
        EquivalenceStatus::NotEquivalent => {
            witness = match &result.counterexample {
                Some(cex) => recheck(case, input, cex),
                None => Witness::Structural,
            };
            match (&witness, case.expected) {
                (Witness::Failed(why), _) => Outcome::Wrong(format!("refutation does not hold: {why}")),
                (_, Expected::Different) => Outcome::Refuted,
                // below the weakest sufficient mode a refutation is right only when it carries a
                // witness this harness re-evaluated itself
                (Witness::Confirmed, Expected::Equivalent) if below => Outcome::RefutedBelowWeakest,
                (_, Expected::Equivalent) if below => Outcome::Wrong(
                    "refuted a pair expected equivalent without a witness that re-evaluates".into(),
                ),
                (_, Expected::Equivalent) => {
                    Outcome::Wrong("refuted a pair expected equivalent in this mode".into())
                }
                (_, other) => Outcome::Wrong(format!("refuted a pair expected {other:?}")),
            }
        }
        EquivalenceStatus::Unknown => {
            if result.timed_out {
                Outcome::TimedOut
            } else if case.expected == Expected::Invalid && is_unreadable(&result.reason) {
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
    let mut sources: BTreeSet<&'static str> =
        result.assumptions.iter().map(|a| source_of(a)).collect();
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
    record.conditions = result.conditions.iter().map(|c| c.text.clone()).collect();
    record.scope = if result.status == EquivalenceStatus::Proven
        && result
            .assumptions
            .iter()
            .any(|a| a == kumosql::prover::canonical::ERRORS_ASSUMPTION)
    {
        "successful_results"
    } else {
        "none"
    };
    record.analyst_outcome = match &record.outcome {
        // a proof that consumed declared facts is conditional on them
        Outcome::Proved if record.assumption_sources.contains("declared_facts") => "conditional",
        Outcome::Proved => "scoped",
        Outcome::Conditional => "conditional",
        Outcome::Refuted | Outcome::RefutedBelowWeakest => "witnessed_difference",
        _ => "unresolved",
    };
    record.witness = witness;
    record
}

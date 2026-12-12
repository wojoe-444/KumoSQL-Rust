//! Classify a rewrite step from three independent observations: what the step claimed, what
//! `kumosql_prover::prove_equivalent` concluded, and what `kumosql_eval` returns on synthetic databases.
//!
//! Correctness findings are kept apart:
//!
//! * `false_proof`: KumoSQL proved the pair (or its rewrite verification called the step proven), yet an
//!   error-free database inside every disclosed assumption separates the two sides.
//! * `bad_witness`: KumoSQL refuted the pair with a counterexample on which `kumosql_eval` returns the same
//!   bag for both sides.
//! * `unsafe_marked_safe`: a rule claimed to preserve the result and a database separates the sides.
//! * `identity_violation`: the TLP identity failed for a total, deterministic predicate (an evaluator or
//!   generator defect).
//! * `evaluator_failure`: the evaluator rejected generated SQL as invalid (analysis error).
//! * `needs_review`: a proof with an assumption this harness cannot check was separated.
//!
//! A proof whose disclosed NaN assumption the separating database violates is not a false proof; it is
//! reported as `proven_under_violated_assumption`.

use std::time::Duration;

use chrono::NaiveDate;
use kumosql_eval::{Numeric, Value};
use kumosql_prover::{
    prove_equivalent, EquivalenceStatus, ProveOptions, ProverSchema, TableSchema,
};

use super::data::{columns_of, Db, Ty, T_COLUMNS, U_COLUMNS};
use super::expr::Expr;
use super::oracle::{run, Bag, Run, Source};
use super::rules::Claim;

/// The prover's NaN disclosure (`kumosql_prover::canonical::NAN_ASSUMPTION`).
pub const NAN_ASSUMPTION: &str = "FLOAT64 values are never NaN";
/// The prover's error disclosure: runtime errors are not modeled. A compared database here ran without error.
pub const ERRORS_ASSUMPTION_PREFIX: &str = "runtime errors";

pub fn prover_schema() -> ProverSchema {
    let table = |cols: &[(&str, Ty)]| {
        TableSchema::new(cols.iter().map(|(c, _)| *c))
            .with_types(cols.iter().map(|(c, ty)| (*c, ty.sql())))
    };
    ProverSchema::new()
        .with_table("t", table(&T_COLUMNS))
        .with_table("u", table(&U_COLUMNS))
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProverVerdict {
    Proven {
        method: String,
        assumptions: Vec<String>,
    },
    /// Refuted with a counterexample database (or the reason it could not be read as one of ours).
    Refuted {
        witness: Result<Db, String>,
        method: String,
    },
    /// Refuted without a database (for example by the output columns).
    RefutedWithoutWitness {
        reason: String,
    },
    Unknown {
        reason: String,
        timed_out: bool,
    },
}

impl ProverVerdict {
    pub fn label(&self) -> &'static str {
        match self {
            ProverVerdict::Proven { .. } => "proven",
            ProverVerdict::Refuted { .. } => "refuted",
            ProverVerdict::RefutedWithoutWitness { .. } => "refuted_without_witness",
            ProverVerdict::Unknown {
                timed_out: true, ..
            } => "timeout",
            ProverVerdict::Unknown { .. } => "unknown",
        }
    }
}

pub fn prove(left: &str, right: &str, timeout: Duration) -> ProverVerdict {
    let mut opts = ProveOptions::default().with_schema(prover_schema());
    opts.timeout = Some(timeout);
    let result = prove_equivalent(left, right, &opts);
    match result.status {
        EquivalenceStatus::Proven => ProverVerdict::Proven {
            method: result.proof_method.unwrap_or_default(),
            assumptions: result.assumptions,
        },
        EquivalenceStatus::NotEquivalent => match &result.counterexample {
            Some(cex) => ProverVerdict::Refuted {
                witness: witness_db(&cex.tables),
                method: result.proof_method.unwrap_or_default(),
            },
            None => ProverVerdict::RefutedWithoutWitness {
                reason: result.reason,
            },
        },
        EquivalenceStatus::Unknown => ProverVerdict::Unknown {
            reason: result.reason,
            timed_out: result.timed_out,
        },
    }
}

type ProverTables =
    indexmap::IndexMap<String, Vec<indexmap::IndexMap<String, kumosql_prover::Value>>>;

/// Read a prover counterexample as a database of `t` and `u`. A value of the wrong type is an error, never a
/// silent conversion (an INT64 witness in a FLOAT64 column converts exactly).
pub fn witness_db(tables: &ProverTables) -> Result<Db, String> {
    use kumosql_prover::Value as P;
    let mut db = Db::default();
    for (name, rows) in tables {
        let table = match name
            .rsplit('.')
            .next()
            .unwrap_or(name)
            .to_ascii_lowercase()
            .as_str()
        {
            "t" => "t",
            "u" => "u",
            "t0" => continue,
            other => return Err(format!("counterexample table {other} is not t or u")),
        };
        for row in rows {
            let mut out = Vec::new();
            for (c, ty) in columns_of(table) {
                let cell = row
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(c))
                    .map(|(_, v)| v.clone())
                    .unwrap_or(P::Null);
                let v = match (ty, cell) {
                    (_, P::Null) => Value::Null,
                    (Ty::Bool, P::Bool(b)) => Value::Bool(b),
                    (Ty::Int, P::Int(i)) => Value::Int64(i),
                    (Ty::Float, P::Int(i)) if (i as f64) as i64 == i => Value::Float64(i as f64),
                    (Ty::Float, P::Float(f)) => Value::Float64(f),
                    (Ty::Numeric, P::Int(i)) => Value::Numeric(Numeric::from_i64(i)),
                    (Ty::Numeric, P::Numeric(d)) => {
                        Value::Numeric(d.to_string().parse::<Numeric>()?)
                    }
                    (Ty::Str, P::Str(s)) => Value::String(s),
                    (Ty::Date, P::Date(days)) => Value::Date(
                        NaiveDate::from_ymd_opt(1970, 1, 1)
                            .unwrap()
                            .checked_add_signed(chrono::Duration::days(days as i64))
                            .ok_or("date out of range")?,
                    ),
                    (ty, other) => {
                        return Err(format!(
                            "{table}.{c}: {} value in a {} column",
                            other.type_name(),
                            ty.sql()
                        ))
                    }
                };
                out.push(v);
            }
            db.rows_mut(table).push(out);
        }
    }
    Ok(db)
}

/// Both sides run on each database; only error-free, deterministic runs are compared.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Execution {
    pub databases: usize,
    pub compared: usize,
    pub runtime_errors: usize,
    /// Of the runtime errors: only one side failed.
    pub one_sided_errors: usize,
    pub unsupported: usize,
    pub nondeterministic: usize,
    pub analysis_errors: Vec<String>,
    pub difference: Option<Difference>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Difference {
    pub db: Db,
    pub left: Bag,
    pub right: Bag,
}

pub fn execute(left: &str, right: &str, dbs: &[Db]) -> Execution {
    let mut out = Execution {
        databases: dbs.len(),
        ..Execution::default()
    };
    for db in dbs {
        let (a, b) = (run(left, db), run(right, db));
        match (&a, &b) {
            (Run::Analysis(m), _) | (_, Run::Analysis(m)) => out.analysis_errors.push(m.clone()),
            (Run::Unsupported(_), _) | (_, Run::Unsupported(_)) => out.unsupported += 1,
            (Run::Runtime(_), Run::Runtime(_)) => out.runtime_errors += 1,
            (Run::Runtime(_), _) | (_, Run::Runtime(_)) => {
                out.runtime_errors += 1;
                out.one_sided_errors += 1;
            }
            (Run::Rows(_, x), Run::Rows(_, y)) if !x.is_empty() || !y.is_empty() => {
                out.nondeterministic += 1
            }
            (Run::Rows(x, _), Run::Rows(y, _)) => {
                out.compared += 1;
                if x != y && out.difference.is_none() {
                    out.difference = Some(Difference {
                        db: db.clone(),
                        left: x.clone(),
                        right: y.clone(),
                    });
                }
            }
        }
    }
    out
}

/// A prover counterexample replayed on `kumosql_eval`.
#[derive(Debug, Clone, PartialEq)]
pub enum Replay {
    Separates {
        left: Bag,
        right: Bag,
    },
    Agrees(Bag),
    /// The witness could not be loaded, or a side failed or was unsupported on it.
    Failed(String),
}

pub fn replay(left: &str, right: &str, witness: &Result<Db, String>) -> Replay {
    let db = match witness {
        Ok(db) => db,
        Err(e) => return Replay::Failed(format!("unloadable: {e}")),
    };
    match (run(left, db), run(right, db)) {
        (Run::Rows(a, _), Run::Rows(b, _)) if a == b => Replay::Agrees(a),
        (Run::Rows(a, _), Run::Rows(b, _)) => Replay::Separates { left: a, right: b },
        (a, b) => Replay::Failed(format!("{} / {}", label(&a), label(&b))),
    }
}

fn label(r: &Run) -> String {
    match r {
        Run::Rows(..) => "rows".into(),
        Run::Runtime(m) => format!("runtime error: {m}"),
        Run::Analysis(m) => format!("analysis error: {m}"),
        Run::Unsupported(m) => format!("unsupported: {m}"),
    }
}

/// Can some compared or ordered FLOAT64 value be NaN on `db`? Stored NaNs, and any FLOAT64 subexpression of
/// `pred` that is NaN (or cannot be evaluated) on some source row. Conservative: it errs towards "yes", so a
/// separated proof is called false only when NaN is ruled out.
pub fn nan_possible(source: Source, pred: &Expr, db: &Db) -> bool {
    if db.has_nan() {
        return true;
    }
    let mut floats = Vec::new();
    pred.walk(&mut |e| {
        if e.ty() == Ty::Float && !matches!(e, Expr::Col { .. }) {
            floats.push(e.sql());
        }
    });
    floats.iter().any(|sql| {
        let q = format!(
            "SELECT COUNTIF(IS_NAN({sql})) AS n FROM {}",
            source.from("t")
        );
        match run(&q, db) {
            Run::Rows(bag, _) => bag.json.first().and_then(|r| r[0].as_i64()) != Some(0),
            _ => true,
        }
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FindingKind {
    FalseProof,
    BadWitness,
    UnsafeMarkedSafe,
    IdentityViolation,
    EvaluatorFailure,
    NeedsReview,
}

impl FindingKind {
    pub fn name(self) -> &'static str {
        match self {
            FindingKind::FalseProof => "false_proof",
            FindingKind::BadWitness => "bad_witness",
            FindingKind::UnsafeMarkedSafe => "unsafe_marked_safe",
            FindingKind::IdentityViolation => "identity_violation",
            FindingKind::EvaluatorFailure => "evaluator_failure",
            FindingKind::NeedsReview => "needs_review",
        }
    }

    pub fn parse(s: &str) -> Option<FindingKind> {
        [
            FindingKind::FalseProof,
            FindingKind::BadWitness,
            FindingKind::UnsafeMarkedSafe,
            FindingKind::IdentityViolation,
            FindingKind::EvaluatorFailure,
            FindingKind::NeedsReview,
        ]
        .into_iter()
        .find(|k| k.name() == s)
    }
}

/// The classification of one step.
#[derive(Debug, Clone, PartialEq)]
pub struct Classified {
    pub findings: Vec<FindingKind>,
    /// `agreed`, `agreed_unverified`, `detected`, `undetected` or `inconclusive`.
    pub outcome: &'static str,
    /// `proven`, `proven_under_violated_assumption`, `refuted_replayed`, `refuted_bad_witness`,
    /// `refuted_unreplayable`, `refuted_without_witness`, `unknown`, `timeout`.
    pub prover: &'static str,
    /// The database that shows the difference (execution first, else the replayed witness).
    pub witness: Option<Difference>,
}

/// Pure classification, so planted verdicts can test it. `step_is_proof` marks a claim that comes from
/// KumoSQL's own verification (a separated trusted rewrite is then a false proof, not just an unsafe rule).
pub fn classify(
    claim: Claim,
    step_is_proof: bool,
    verdict: &ProverVerdict,
    replayed: Option<&Replay>,
    exec: &Execution,
    nan_on: &dyn Fn(&Db) -> bool,
) -> Classified {
    let mut findings = Vec::new();
    if !exec.analysis_errors.is_empty() {
        findings.push(FindingKind::EvaluatorFailure);
    }
    let mut witness = exec.difference.clone();
    let prover = match (verdict, replayed) {
        (ProverVerdict::Proven { assumptions, .. }, _) => match &exec.difference {
            Some(d) => {
                let nan = assumptions.iter().any(|a| a == NAN_ASSUMPTION) && nan_on(&d.db);
                let unchecked = assumptions
                    .iter()
                    .any(|a| a != NAN_ASSUMPTION && !a.starts_with(ERRORS_ASSUMPTION_PREFIX));
                if nan {
                    "proven_under_violated_assumption"
                } else if unchecked {
                    findings.push(FindingKind::NeedsReview);
                    "proven_under_unchecked_assumption"
                } else {
                    findings.push(FindingKind::FalseProof);
                    "false_proof"
                }
            }
            None => "proven",
        },
        (ProverVerdict::Refuted { witness: w, .. }, Some(Replay::Separates { left, right })) => {
            if witness.is_none() {
                witness = Some(Difference {
                    db: w.clone().expect("replayed witness loads"),
                    left: left.clone(),
                    right: right.clone(),
                });
            }
            "refuted_replayed"
        }
        (ProverVerdict::Refuted { .. }, Some(Replay::Agrees(_))) => {
            findings.push(FindingKind::BadWitness);
            "refuted_bad_witness"
        }
        (ProverVerdict::Refuted { .. }, _) => "refuted_unreplayable",
        (v @ ProverVerdict::RefutedWithoutWitness { .. }, _)
        | (v @ ProverVerdict::Unknown { .. }, _) => v.label(),
    };
    let differs = witness.is_some();
    if differs && claim == Claim::Safe {
        if step_is_proof {
            // The rewrite verification's own assumptions are not visible here: a NaN on the witness makes the
            // separated verification a case for review rather than a false proof.
            let in_domain = !nan_on(&witness.as_ref().expect("differs").db);
            if prover == "proven_under_violated_assumption" {
            } else if in_domain {
                findings.push(FindingKind::FalseProof);
            } else {
                findings.push(FindingKind::NeedsReview);
            }
        } else {
            findings.push(FindingKind::UnsafeMarkedSafe);
        }
    }
    let outcome = match (claim, differs) {
        (_, true) => "detected",
        (Claim::Safe, false) if exec.compared > 0 => "agreed",
        (Claim::Mutant, false) if exec.compared > 0 => "undetected",
        (Claim::Unverified, false) if exec.compared > 0 => "agreed_unverified",
        _ => "inconclusive",
    };
    findings.sort();
    findings.dedup();
    Classified {
        findings,
        outcome,
        prover,
        witness,
    }
}

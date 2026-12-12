//! Independent execution of both sides with the general evaluator, `kumosql-eval`.
//!
//! The prover is not consulted here. `kumosql-eval` is a separate crate that depends on
//! `kumosql-core` and the `kumosql-sql` parser only; it shares no rule, canonical form,
//! predicate solver or bounded evaluator with `kumosql-prover`. The shared dependencies are
//! the parser and AST (`kumosql-sql`) and the common core types (`kumosql-core`): a parser defect
//! that misreads both queries the same way can hide a difference from both.
//!
//! The observation follows docs/equivalence-contract.md: the ordered output schema (arity,
//! exact names, evaluator types) and a bag of typed rows, or a sequence when the caller asked
//! for row order. Values compare by `kumosql_eval::group_key`, which groups NaNs together and
//! both zeros together and nothing else: no tolerance, no case folding, no implicit cast.

use std::collections::BTreeMap;

use kumosql::eval::{
    evaluate, group_key, Database, EvalFailure, EvalOptions, EvalType, Key, Value,
};

/// A fixed clock: both sides see the same evaluation time. A proof that relies on a shared clock
/// lists that premise, and the challenge cannot check it, so it never relies on this value.
pub const NOW_MICROS: i64 = 1_704_067_200_000_000;

#[derive(Debug, Clone)]
pub struct Output {
    pub columns: Vec<(Option<String>, EvalType)>,
    pub rows: Vec<Vec<Value>>,
    pub ordered: bool,
    pub deterministic: bool,
    pub inexact: bool,
}

/// What one side did on one database.
#[derive(Debug, Clone)]
pub enum Side {
    Ok(Output),
    /// A SQL runtime error (division by zero, overflow, failed cast, ...).
    Error(String),
    /// BigQuery would reject the query before running it.
    Invalid(String),
    /// The evaluator declines the construct. Nothing is learned.
    Unsupported(String),
}

impl Side {
    pub fn kind(&self) -> &'static str {
        match self {
            Side::Ok(_) => "ok",
            Side::Error(_) => "runtime_error",
            Side::Invalid(_) => "analysis_error",
            Side::Unsupported(_) => "unsupported",
        }
    }
}

pub fn options() -> EvalOptions {
    EvalOptions {
        now_micros: Some(NOW_MICROS),
        ..EvalOptions::default()
    }
}

pub fn run(sql: &str, db: &Database) -> Side {
    match evaluate(sql, db, &options()) {
        Ok(r) => Side::Ok(Output {
            columns: r.columns,
            rows: r.rows,
            ordered: r.ordered,
            deterministic: r.deterministic,
            inexact: r.inexact,
        }),
        Err(EvalFailure::RuntimeError(m)) => Side::Error(m),
        Err(EvalFailure::AnalysisError(m)) => Side::Invalid(m),
        Err(EvalFailure::Unsupported(m)) => Side::Unsupported(m),
    }
}

/// How the requested observation compares on one database where both sides succeeded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Observation {
    Agree,
    /// Arity differs.
    Arity,
    /// Exact output names differ beyond case.
    Names(String),
    /// Exact output names differ by case only. The prover compares lower-cased names, so this is
    /// a documented gap of the observation, reported apart and never a refutation by itself.
    NamesCaseOnly(String),
    /// Output column types differ.
    Types(String),
    /// The typed bags differ (a value or a multiplicity).
    Rows(String),
    /// Row order was requested; the bags agree and the sequences do not.
    Order,
}

impl Observation {
    pub fn name(&self) -> &'static str {
        match self {
            Observation::Agree => "agree",
            Observation::Arity => "arity",
            Observation::Names(_) => "names",
            Observation::NamesCaseOnly(_) => "names_case_only",
            Observation::Types(_) => "types",
            Observation::Rows(_) => "rows",
            Observation::Order => "order",
        }
    }

    /// A difference the requested observation can see.
    pub fn differs(&self) -> bool {
        !matches!(self, Observation::Agree | Observation::NamesCaseOnly(_))
    }
}

pub fn row_key(row: &[Value]) -> Vec<Key> {
    row.iter().map(group_key).collect()
}

fn bag(rows: &[Vec<Value>]) -> BTreeMap<Vec<Key>, usize> {
    let mut out = BTreeMap::new();
    for row in rows {
        *out.entry(row_key(row)).or_insert(0) += 1;
    }
    out
}

/// Compare two successful outputs. `ordered`: the caller asked for row order.
pub fn compare(left: &Output, right: &Output, ordered: bool, compare_names: bool) -> Observation {
    if left.columns.len() != right.columns.len() {
        return Observation::Arity;
    }
    let mut case_only = None;
    if compare_names {
        for (i, ((l, _), (r, _))) in left.columns.iter().zip(&right.columns).enumerate() {
            if l == r {
                continue;
            }
            match (l, r) {
                (Some(a), Some(b)) if a.eq_ignore_ascii_case(b) => {
                    case_only.get_or_insert_with(|| format!("column {i}: {a} against {b}"));
                }
                _ => {
                    return Observation::Names(format!("column {i}: {l:?} against {r:?}"));
                }
            }
        }
    }
    for (i, ((_, l), (_, r))) in left.columns.iter().zip(&right.columns).enumerate() {
        if l != r {
            return Observation::Types(format!("column {i}: {l} against {r}"));
        }
    }
    let (lb, rb) = (bag(&left.rows), bag(&right.rows));
    if lb != rb {
        let only_left = lb.iter().filter(|(k, n)| rb.get(*k) != Some(n)).count();
        let only_right = rb.iter().filter(|(k, n)| lb.get(*k) != Some(n)).count();
        return Observation::Rows(format!(
            "{} and {} rows; {only_left} left and {only_right} right row values differ in count",
            left.rows.len(),
            right.rows.len()
        ));
    }
    if ordered {
        let same = left
            .rows
            .iter()
            .zip(&right.rows)
            .all(|(a, b)| row_key(a) == row_key(b));
        if !same {
            return Observation::Order;
        }
    }
    match case_only {
        Some(why) => Observation::NamesCaseOnly(why),
        None => Observation::Agree,
    }
}

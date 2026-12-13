//! Bounded checks of rewrite identities sampled from Calcite, SQLSolver and VeriEQL (#315).
//!
//! [`model`] is a small bag model written for this experiment. [`rules`] states each sampled
//! identity twice: as BigQuery SQL on synthetic tables, and as a pair of model queries.
//! [`check`] runs a pair on every database within a bound and reports exactly what it
//! observed. A bounded check is evidence for the bound only, never a proof. See the README.

pub mod model;
pub mod rules;

use model::{databases, Bag, Eval};
use rules::Pair;

/// One database and what each side returned on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Witness {
    pub tables: Vec<(&'static str, Bag)>,
    pub left: Eval,
    pub right: Eval,
}

fn value(v: &model::V) -> String {
    match v {
        None => "NULL".into(),
        Some(i64::MAX) => "MAX".into(),
        Some(i) => i.to_string(),
    }
}

fn bag(rows: &[model::Row]) -> String {
    let rows: Vec<String> = rows
        .iter()
        .map(|r| format!("({})", r.iter().map(value).collect::<Vec<_>>().join(", ")))
        .collect();
    format!("[{}]", rows.join(", "))
}

impl std::fmt::Display for Eval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Eval::Rows(rows) => f.write_str(&bag(rows)),
            Eval::Outcomes(all) => {
                let all: Vec<String> = all.iter().map(|b| bag(b)).collect();
                write!(f, "one of {{{}}}", all.join(", "))
            }
            Eval::Error(why) => write!(f, "error ({why})"),
            Eval::Unmodelled(why) => write!(f, "unmodelled ({why})"),
        }
    }
}

/// `t[(1, NULL)] u[] => left | right`, with `MAX` for `i64::MAX`.
impl std::fmt::Display for Witness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (name, rows) in &self.tables {
            write!(f, "{name}{} ", bag(rows))?;
        }
        write!(f, "=> {} | {}", self.left, self.right)
    }
}

/// Everything a bounded run observed.
#[derive(Clone, Debug, Default)]
pub struct Report {
    /// Databases in the bound.
    pub databases: usize,
    /// Skipped: the database breaks the pair's stated premise.
    pub outside_premise: usize,
    /// Skipped: the model does not decide BigQuery's answer.
    pub unmodelled: usize,
    /// Both sides returned the same bag, or the same set of possible bags.
    pub equal: usize,
    /// Both sides failed.
    pub both_error: usize,
    /// Both sides returned rows, and they differ.
    pub rows_differ: usize,
    /// Only the original failed: the rewrite removes an error.
    pub left_error_only: usize,
    /// Only the rewrite failed: the rewrite introduces an error.
    pub right_error_only: usize,
    pub first_rows_difference: Option<Witness>,
    pub first_left_error_only: Option<Witness>,
    pub first_right_error_only: Option<Witness>,
}

impl Report {
    /// No database in the bound tells the sides apart, errors included.
    pub fn agrees(&self) -> bool {
        self.rows_differ == 0 && self.left_error_only == 0 && self.right_error_only == 0
    }

    /// The sides agree on every database where neither fails.
    pub fn agrees_without_errors(&self) -> bool {
        self.rows_differ == 0
    }
}

/// Run `pair` on every database in its bound, smallest first.
pub fn check(pair: &Pair) -> Report {
    let domains = (pair.tables)();
    let mut report = Report::default();
    for db in databases(&domains) {
        report.databases += 1;
        if let Some(premise) = pair.premise {
            if !premise(&db) {
                report.outside_premise += 1;
                continue;
            }
        }
        let left = (pair.left)(&db);
        let right = (pair.right)(&db);
        let witness = || Witness {
            tables: domains
                .iter()
                .map(|d| d.name)
                .zip(db.iter().cloned())
                .collect(),
            left: left.clone(),
            right: right.clone(),
        };
        match (&left, &right) {
            (Eval::Unmodelled(_), _) | (_, Eval::Unmodelled(_)) => report.unmodelled += 1,
            (Eval::Error(_), Eval::Error(_)) => report.both_error += 1,
            (Eval::Error(_), _) => {
                report.left_error_only += 1;
                report.first_left_error_only.get_or_insert_with(witness);
            }
            (_, Eval::Error(_)) => {
                report.right_error_only += 1;
                report.first_right_error_only.get_or_insert_with(witness);
            }
            (l, r) if l == r => report.equal += 1,
            _ => {
                report.rows_differ += 1;
                report.first_rows_difference.get_or_insert_with(witness);
            }
        }
    }
    report
}

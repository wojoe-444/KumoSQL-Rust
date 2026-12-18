//! Greedy shrinking of a failing case: the rule chain, the source, the predicate and the database are made
//! smaller while a caller-supplied check (same failure class) keeps holding. Candidates are well typed by
//! construction, so validity is preserved; the check re-runs the evaluator (and the prover when the class
//! depends on it) on every candidate.

use std::time::{Duration, Instant};

use super::data::{columns_of, pool, pool_index, Db};
use super::expr::Expr;
use super::oracle::{Source, Variant};

#[derive(Debug, Clone, PartialEq)]
pub struct Subject {
    pub source: Source,
    pub variant: Variant,
    pub pred: Expr,
    pub chain: Vec<&'static str>,
    pub db: Db,
}

impl Subject {
    pub fn weight(&self) -> (usize, usize, usize) {
        (self.chain.len(), self.pred.size(), self.db.total_rows())
    }
}

/// Shrinking stops after `max_attempts` candidate checks, so the result depends only on the start and the
/// check, never on machine speed or load.
#[derive(Debug, Clone, Copy)]
pub struct ShrinkBudget {
    pub max_attempts: usize,
    /// An optional wall-clock cap for exploratory runs. Off in every committed budget: a shrink cut short by
    /// the clock stops at a load-dependent subject.
    pub time: Option<Duration>,
}

#[derive(Debug, Clone)]
pub struct Shrunk {
    pub subject: Subject,
    pub attempts: usize,
    pub accepted: usize,
    /// A bound stopped shrinking before a fixed point (the result is then not 1-minimal).
    pub exhausted: bool,
    /// The start did not show the failure: nothing was shrunk.
    pub not_reproducible: bool,
}

struct State<'a> {
    current: Subject,
    attempts: usize,
    accepted: usize,
    exhausted: bool,
    started: Instant,
    budget: ShrinkBudget,
    check: &'a mut dyn FnMut(&Subject) -> bool,
}

impl State<'_> {
    fn out_of_budget(&mut self) -> bool {
        let late = self.budget.time.is_some_and(|t| self.started.elapsed() > t);
        if self.attempts >= self.budget.max_attempts || late {
            self.exhausted = true;
        }
        self.exhausted
    }

    /// Try candidates in order; accept the first that keeps the failure. Returns whether one was accepted.
    fn first(&mut self, candidates: Vec<Subject>) -> bool {
        for c in candidates {
            if self.out_of_budget() {
                return false;
            }
            if c == self.current {
                continue;
            }
            self.attempts += 1;
            if (self.check)(&c) {
                self.current = c;
                self.accepted += 1;
                return true;
            }
        }
        false
    }
}

fn chain_candidates(s: &Subject) -> Vec<Subject> {
    (0..s.chain.len())
        .filter(|_| s.chain.len() > 1)
        .map(|k| {
            let mut c = s.clone();
            c.chain.remove(k);
            c
        })
        .collect()
}

fn shape_candidates(s: &Subject) -> Vec<Subject> {
    let mut out = Vec::new();
    if s.source == Source::LeftJoin && !s.pred.reads_u() {
        let mut c = s.clone();
        c.source = Source::Table;
        c.db.u.clear();
        out.push(c);
    }
    if s.variant != Variant::Where {
        out.push(Subject {
            variant: Variant::Where,
            ..s.clone()
        });
    }
    if s.source == Source::Table && !s.db.u.is_empty() {
        let mut c = s.clone();
        c.db.u.clear();
        out.push(c);
    }
    out
}

fn row_candidates(s: &Subject) -> Vec<Subject> {
    let mut out = Vec::new();
    for table in ["t", "u"] {
        let n = s.db.rows(table).len();
        if n >= 4 {
            for half in [0..n / 2, n / 2..n] {
                let mut c = s.clone();
                c.db.rows_mut(table).drain(half);
                out.push(c);
            }
        }
        for k in (0..n).rev() {
            let mut c = s.clone();
            c.db.rows_mut(table).remove(k);
            out.push(c);
        }
    }
    out
}

fn pred_candidates(s: &Subject) -> Vec<Subject> {
    let mut preds: Vec<Expr> = s.pred.shrink_candidates();
    preds.sort_by_key(Expr::size);
    preds.dedup();
    preds
        .into_iter()
        .map(|p| Subject {
            pred: p,
            ..s.clone()
        })
        .collect()
}

fn cell_candidates(s: &Subject) -> Vec<Subject> {
    let mut out = Vec::new();
    for table in ["t", "u"] {
        for (r, row) in s.db.rows(table).iter().enumerate() {
            for (c, (_, ty)) in columns_of(table).iter().enumerate() {
                let current = pool_index(*ty, &row[c]).unwrap_or(usize::MAX);
                for (k, simpler) in pool(*ty).into_iter().enumerate() {
                    if k >= current {
                        break;
                    }
                    let mut cand = s.clone();
                    cand.db.rows_mut(table)[r][c] = simpler;
                    out.push(cand);
                }
            }
        }
    }
    out
}

pub fn shrink(
    start: Subject,
    check: &mut dyn FnMut(&Subject) -> bool,
    budget: ShrinkBudget,
) -> Shrunk {
    if !check(&start) {
        return Shrunk {
            subject: start,
            attempts: 1,
            accepted: 0,
            exhausted: false,
            not_reproducible: true,
        };
    }
    let mut st = State {
        current: start,
        attempts: 1,
        accepted: 0,
        exhausted: false,
        started: Instant::now(),
        budget,
        check,
    };
    let passes: [fn(&Subject) -> Vec<Subject>; 5] = [
        chain_candidates,
        shape_candidates,
        row_candidates,
        pred_candidates,
        cell_candidates,
    ];
    loop {
        let mut progress = false;
        for pass in passes {
            while !st.out_of_budget() && st.first(pass(&st.current)) {
                progress = true;
            }
        }
        if !progress || st.exhausted {
            break;
        }
    }
    Shrunk {
        subject: st.current,
        attempts: st.attempts,
        accepted: st.accepted,
        exhausted: st.exhausted,
        not_reproducible: false,
    }
}

/// No single row of `t` or `u` can be removed without losing the failure (a check of 1-minimality on rows).
pub fn rows_are_minimal(s: &Subject, check: &mut dyn FnMut(&Subject) -> bool) -> bool {
    row_candidates(s)
        .iter()
        .filter(|c| c.db.total_rows() + 1 == s.db.total_rows())
        .all(|c| !check(c))
}

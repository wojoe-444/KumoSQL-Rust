//! Predicate meanings read back as SQL and compared with the prover's implication.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::sqlutil;
use kumosql_pipeline::table_profile::meaning_tree;
use kumosql_prover::logic::{self, Decision, PredicateFacts, RowAxiom};
use kumosql_sql::ast::{BinaryOperator, Expr, Literal};

use super::MetricDiffOptions;

/// The answer to "does A imply B": only `Holds` is a proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Proof {
    Holds,
    /// The prover found no proof (it has a candidate counterexample).
    Fails,
    /// No answer.
    Unknown,
}

impl From<&Decision> for Proof {
    fn from(d: &Decision) -> Self {
        match d {
            Decision::Holds => Proof::Holds,
            Decision::Fails(_) => Proof::Fails,
            Decision::Unknown(_) => Proof::Unknown,
        }
    }
}

/// A predicate meaning as an expression whose placeholders are shared by the whole comparison:
/// the same source column has the same placeholder on both sides.
#[derive(Debug, Clone)]
pub(crate) struct Parsed {
    pub expr: Expr,
    /// The meaning tokens (`col:...`) the predicate reads.
    pub columns: BTreeSet<String>,
}

pub(crate) struct Prover<'o> {
    options: &'o MetricDiffOptions,
    tokens: BTreeMap<String, usize>,
}

fn placeholder(index: usize) -> String {
    format!("__kumo_m{index}")
}

fn with_prefix(set: &BTreeSet<String>) -> BTreeSet<String> {
    set.iter()
        .map(|c| {
            if c.starts_with("col:") {
                c.clone()
            } else {
                format!("col:{c}")
            }
        })
        .collect()
}

impl<'o> Prover<'o> {
    pub fn new(options: &'o MetricDiffOptions) -> Self {
        Prover {
            options,
            tokens: BTreeMap::new(),
        }
    }

    /// The predicate as an expression, or `None` for text that is not a parseable predicate
    /// (`opaque:...`, `const:...`).
    pub fn parse(&mut self, text: &str) -> Option<Parsed> {
        if text.starts_with("const:") || text.starts_with("opaque:") {
            return None;
        }
        let (mut tree, tokens) = meaning_tree(text)?;
        let mut global: Vec<usize> = Vec::with_capacity(tokens.len());
        for token in &tokens {
            let next = self.tokens.len();
            global.push(*self.tokens.entry(token.clone()).or_insert(next));
        }
        sqlutil::transform_bottom_up(&mut tree, &mut |e| {
            if let Expr::Identifier(id) = e {
                if let Some(local) = id
                    .value
                    .strip_prefix("__kumo_m")
                    .and_then(|i| i.parse::<usize>().ok())
                {
                    if let Some(g) = global.get(local) {
                        id.value = placeholder(*g);
                    }
                }
            }
        });
        Some(Parsed {
            expr: tree,
            columns: tokens.into_iter().collect(),
        })
    }

    fn facts(&self) -> PredicateFacts {
        let mut facts = PredicateFacts::default();
        // The prover reads `col = 'word'` (a lowercase ASCII word) as a label that is distinct
        // from every other word under binary and case-insensitive collation, which makes
        // `status IN ('a', 'b')` against `status != 'c'` decidable. It does so only when a row
        // premise is present, so one that says nothing (`TRUE` for every row, about no column)
        // switches the reading on without assuming anything. Other string comparisons (mixed
        // case, ordering) stay undecided.
        facts.row_axioms.push(RowAxiom {
            label: None,
            scope: None,
            predicate: Expr::Literal(Literal::Bool(true)),
            unknown_permitted: false,
            present_when: None,
        });
        let (not_null, integer, exact) = (
            with_prefix(&self.options.not_null),
            with_prefix(&self.options.integer),
            with_prefix(&self.options.exact),
        );
        for (token, index) in &self.tokens {
            let name = placeholder(*index);
            if not_null.contains(token) {
                facts.not_null.insert(name.clone());
            }
            if integer.contains(token) {
                facts.integer.insert(name.clone());
                facts.exact.insert(name.clone());
            }
            if exact.contains(token) {
                facts.exact.insert(name);
            }
        }
        facts
    }

    /// `a` implies `b`: every row `a` keeps, `b` keeps.
    pub fn implies(&self, a: &Expr, b: &Expr) -> Proof {
        Proof::from(&logic::implies(a, b, &self.facts()))
    }

    /// No row makes both TRUE.
    pub fn disjoint(&self, a: &Expr, b: &Expr) -> Proof {
        Proof::from(&logic::disjoint(a, b, &self.facts()))
    }

    /// The two expressions are the same value in every row.
    pub fn value_equivalent(&self, a: &Expr, b: &Expr) -> Proof {
        Proof::from(&logic::value_equivalent(a, b, &self.facts()))
    }
}

/// The conjunction of the expressions, `TRUE` for none.
pub(crate) fn conjunction<'a>(parts: impl IntoIterator<Item = &'a Expr>) -> Expr {
    let mut iter = parts.into_iter();
    let nested = |e: &Expr| Expr::Nested(Box::new(e.clone()));
    let Some(first) = iter.next() else {
        return Expr::Literal(Literal::Bool(true));
    };
    iter.fold(nested(first), |acc, next| {
        Expr::binary(acc, BinaryOperator::And, nested(next))
    })
}

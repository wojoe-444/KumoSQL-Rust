//! Which columns a predicate forces to be non-`NULL`.
//!
//! `WHERE` keeps a row only when the condition is `TRUE`. Under Kleene logic a comparison with a
//! `NULL` operand is `UNKNOWN`, so `WHERE x > 0` can only keep rows where `x` is not `NULL`. The
//! analysis is conservative: it returns columns that **must** be non-`NULL` whenever the
//! predicate has the given truth value, and may miss some.

use std::collections::BTreeSet;

use crate::ident::Column;
use crate::predicate::{CmpOp, Predicate, Term};
use crate::value::Value;

/// Columns that are non-`NULL` in every row for which `p` is `TRUE`.
pub(crate) fn non_null_when_true(p: &Predicate) -> BTreeSet<Column> {
    non_null(p, true)
}

fn column_of(t: &Term) -> Option<&Column> {
    match t {
        Term::Column { name } => Some(name),
        // A sum is read as nothing: fewer columns are proved non-NULL, never more.
        Term::Value { .. } | Term::Arith { .. } => None,
    }
}

fn is_null_literal(t: &Term) -> bool {
    matches!(t, Term::Value { value: Value::Null })
}

fn is_non_null_literal(t: &Term) -> bool {
    matches!(t, Term::Value { value } if !value.is_null())
}

fn non_null(p: &Predicate, when: bool) -> BTreeSet<Column> {
    let mut out = BTreeSet::new();
    match p {
        Predicate::True | Predicate::False => {}
        Predicate::Compare { cmp, left, right } => match cmp {
            // TRUE and FALSE both need two non-NULL operands; a NULL one gives UNKNOWN.
            CmpOp::Eq | CmpOp::Ne | CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge => {
                out.extend(column_of(left).cloned());
                out.extend(column_of(right).cloned());
            }
            CmpOp::NotDistinct | CmpOp::Distinct => {
                // `x IS NOT DISTINCT FROM v` is TRUE exactly when x and v agree; `IS DISTINCT`
                // is its negation.
                let equal_is_what_holds = (*cmp == CmpOp::NotDistinct) == when;
                for (a, b) in [(left, right), (right, left)] {
                    if let Some(c) = column_of(a) {
                        if equal_is_what_holds && is_non_null_literal(b) {
                            // x agrees with a non-NULL literal.
                            out.insert(c.clone());
                        }
                        if !equal_is_what_holds && is_null_literal(b) {
                            // x differs from NULL.
                            out.insert(c.clone());
                        }
                    }
                }
            }
        },
        Predicate::IsNull { term } => {
            // `x IS NULL` is FALSE exactly when x is not NULL.
            if !when {
                out.extend(column_of(term).cloned());
            }
        }
        Predicate::In { term, values } => {
            // TRUE needs a match (so a non-NULL term). FALSE needs a non-NULL term unless the
            // list is empty, where even NULL is "not in".
            if when || !values.is_empty() {
                out.extend(column_of(term).cloned());
            }
        }
        Predicate::Not { operand } => return non_null(operand, !when),
        Predicate::And { operands } => {
            if when {
                // TRUE: every operand is TRUE.
                for o in operands {
                    out.extend(non_null(o, true));
                }
            } else {
                // FALSE: some operand is FALSE, we do not know which.
                return intersect(operands.iter().map(|o| non_null(o, false)));
            }
        }
        Predicate::Or { operands } => {
            if when {
                return intersect(operands.iter().map(|o| non_null(o, true)));
            }
            for o in operands {
                out.extend(non_null(o, false));
            }
        }
    }
    out
}

fn intersect(mut sets: impl Iterator<Item = BTreeSet<Column>>) -> BTreeSet<Column> {
    let Some(mut acc) = sets.next() else {
        return BTreeSet::new();
    };
    for s in sets {
        acc = acc.intersection(&s).cloned().collect();
    }
    acc
}

/// Columns the condition pins to one non-`NULL` literal: `x = 5` or `x IS NOT DISTINCT FROM 5`
/// as a top-level conjunct.
pub(crate) fn constant_columns(conjuncts: &[Predicate]) -> Vec<Column> {
    let mut out = Vec::new();
    for c in conjuncts {
        if let Predicate::Compare {
            cmp: CmpOp::Eq | CmpOp::NotDistinct,
            left,
            right,
        } = c
        {
            for (a, b) in [(left, right), (right, left)] {
                if let Some(col) = column_of(a) {
                    if is_non_null_literal(b) && !out.contains(col) {
                        out.push(col.clone());
                    }
                }
            }
        }
    }
    out
}

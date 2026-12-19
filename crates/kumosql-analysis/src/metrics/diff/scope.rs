//! Comparing the conditions that decide which rows reach the aggregate: the row scope and the
//! time window of two definitions, and the condition inside the aggregate.
//!
//! The comparison is by meaning, through the prover's implication, never by text or by clause:
//!
//! 1. Each side's conditions are its conjuncts (the row scope and time window, which are in
//!    conjunctive normal form already). A conjunct of one side is *covered* when the other
//!    side's whole scope (all its conjuncts together) is proven to imply it. A covered conjunct
//!    is never reported: it adds nothing the other side does not already require.
//! 2. A conjunct that is not covered is *uncovered*. An uncovered conjunct is paired with a
//!    conjunct of the other side that reads some of the same source columns and is either
//!    uncovered too or *implied only* (covered, but with no equivalent conjunct on the first
//!    side: `status != 'c'` next to `status IN ('a', 'b')`). Pairs are chosen greedily, both
//!    uncovered first, in an order that does not depend on which side is A, so swapping the
//!    sides swaps the result exactly. A pair is a `row_scope_conflict` (or a `time_window`
//!    difference when either is a date or timestamp condition) with the relation computed from
//!    the implications between the two conjuncts: `subset`, `superset`, `disjoint`,
//!    `overlapping` or `unknown`.
//! 3. An uncovered conjunct left without a partner is `row_scope_extra` (A) or
//!    `row_scope_missing` (B); a date or timestamp one is a `time_window` difference with only
//!    one side.
//!
//! Only a proof counts as "covered" or "equivalent". When the prover cannot decide (a condition
//! outside its fragment, an unparseable condition, its budget) the result is never read as
//! equal: the pair or conjunct is reported and the relation is `unknown`.

use std::collections::BTreeSet;

use kumosql_sql::ast::Expr;

use super::proof::{conjunction, Parsed, Proof};
use super::types::*;
use super::{kind_severity, readable, short_model, Ctx};
use crate::metrics::definition::*;

/// One conjunct of a side's scope.
pub(super) struct Item {
    text: String,
    parsed: Option<Parsed>,
    predicate: ScopedPredicate,
    time: bool,
}

pub(super) fn parse_predicate(ctx: &mut Ctx, p: &ScopedPredicate) -> Option<Parsed> {
    ctx.prover.parse(&p.predicate)
}

fn items_of(ctx: &mut Ctx, def: &MetricDefinition) -> Vec<Item> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for (list, time) in [(&def.row_scope, false), (&def.time_window, true)] {
        for p in list {
            if seen.insert(p.predicate.clone()) {
                out.push(Item {
                    text: p.predicate.clone(),
                    parsed: parse_predicate(ctx, p),
                    predicate: p.clone(),
                    time,
                });
            }
        }
    }
    out.sort_by(|a, b| a.text.cmp(&b.text));
    out
}

/// The whole scope of one side as one expression, and whether a conjunct had to be left out
/// because it could not be read.
fn premise(items: &[Item]) -> (Expr, bool) {
    let exprs: Vec<&Expr> = items
        .iter()
        .filter_map(|i| i.parsed.as_ref().map(|p| &p.expr))
        .collect();
    (
        conjunction(exprs.iter().copied()),
        exprs.len() != items.len(),
    )
}

/// Whether `premise` (the other side's scope) implies `target`.
fn covered(ctx: &Ctx, others: &[Item], (premise, dropped): &(Expr, bool), target: &Item) -> Proof {
    if others.iter().any(|o| o.text == target.text) {
        return Proof::Holds;
    }
    let Some(t) = &target.parsed else {
        return Proof::Unknown;
    };
    match ctx.prover.implies(premise, &t.expr) {
        // A conjunct left out of the premise might have implied it.
        Proof::Fails if *dropped => Proof::Unknown,
        other => other,
    }
}

fn equivalent(ctx: &Ctx, a: &Item, b: &Item) -> bool {
    if a.text == b.text {
        return true;
    }
    match (&a.parsed, &b.parsed) {
        (Some(x), Some(y)) => {
            ctx.prover.implies(&x.expr, &y.expr) == Proof::Holds
                && ctx.prover.implies(&y.expr, &x.expr) == Proof::Holds
        }
        _ => false,
    }
}

/// How two conditions relate, seen from `a`. Unparseable conditions are `Unknown`.
pub(super) fn relation(ctx: &Ctx, a: Option<&Parsed>, b: Option<&Parsed>) -> PredicateRelation {
    let (Some(a), Some(b)) = (a, b) else {
        return PredicateRelation::Unknown;
    };
    let ab = ctx.prover.implies(&a.expr, &b.expr);
    let ba = ctx.prover.implies(&b.expr, &a.expr);
    let disjoint = ctx.prover.disjoint(&a.expr, &b.expr);
    match (ab, ba, disjoint) {
        (Proof::Holds, Proof::Holds, _) => PredicateRelation::Unknown,
        (_, _, Proof::Holds) => PredicateRelation::Disjoint,
        // One direction is proven; the other is not proven (the prover may answer "unknown" for
        // string labels), so the pair is reported as stricter-or-equal, never as equal.
        (Proof::Holds, _, _) => PredicateRelation::Subset,
        (_, Proof::Holds, _) => PredicateRelation::Superset,
        (Proof::Fails, Proof::Fails, Proof::Fails) => PredicateRelation::Overlapping,
        _ => PredicateRelation::Unknown,
    }
}

pub(super) fn predicate_side(p: &ScopedPredicate) -> DifferenceSide {
    DifferenceSide {
        fragment: p.predicate.clone(),
        location: p.location.clone(),
        origin_model: Some(p.origin_model.clone()),
        clause: Some(p.origin),
    }
}

fn clause_name(origin: PredicateOrigin) -> &'static str {
    match origin {
        PredicateOrigin::Where => "WHERE",
        PredicateOrigin::JoinOn => "a join's ON",
        PredicateOrigin::InnerJoin => "an inner join",
        PredicateOrigin::Qualify => "QUALIFY",
        PredicateOrigin::Having => "HAVING",
        PredicateOrigin::Aggregate => "the aggregate",
        PredicateOrigin::DataSourceFilter => "a data source filter",
    }
}

fn where_written(p: &ScopedPredicate) -> String {
    format!(
        "{} of `{}`",
        clause_name(p.origin),
        short_model(&p.origin_model)
    )
}

fn relation_phrase(relation: PredicateRelation) -> &'static str {
    match relation {
        PredicateRelation::Subset => "every row A keeps, B keeps too (A is stricter)",
        PredicateRelation::Superset => "every row B keeps, A keeps too (B is stricter)",
        PredicateRelation::Disjoint => "no row satisfies both",
        PredicateRelation::Overlapping => {
            "neither implies the other and they were not proven disjoint"
        }
        PredicateRelation::Unknown => "which one implies the other could not be decided",
    }
}

/// A difference between two conditions that read the same columns.
pub(super) fn conflict(
    kind: DifferenceKind,
    a: &ScopedPredicate,
    b: &ScopedPredicate,
    relation: PredicateRelation,
) -> MetricDifference {
    let what = if a.origin == PredicateOrigin::Aggregate || b.origin == PredicateOrigin::Aggregate {
        "aggregates only rows where"
    } else {
        "keeps only rows where"
    };
    MetricDifference {
        kind,
        severity: kind_severity(kind),
        left: Some(predicate_side(a)),
        right: Some(predicate_side(b)),
        explanation: format!(
            "A {what} `{}` ({}) but B has `{}` ({}); {}.",
            readable(&a.predicate),
            where_written(a),
            readable(&b.predicate),
            where_written(b),
            relation_phrase(relation)
        ),
        relation: Some(relation),
        nested: Vec::new(),
        grain_rollup: None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Side {
    A,
    B,
}

/// A condition only one side has. `undecided`: it could not be decided whether the other side's
/// conditions already imply it.
pub(super) fn one_sided(
    side: Side,
    p: &ScopedPredicate,
    undecided: bool,
    time: bool,
) -> MetricDifference {
    let (name, other) = match side {
        Side::A => ("A", "B"),
        Side::B => ("B", "A"),
    };
    let kind = match (time, side) {
        (true, _) => DifferenceKind::TimeWindow,
        (false, Side::A) => DifferenceKind::RowScopeExtra,
        (false, Side::B) => DifferenceKind::RowScopeMissing,
    };
    let verb = if p.origin == PredicateOrigin::Aggregate {
        "aggregates only rows where"
    } else if time {
        "limits the time window to"
    } else {
        "excludes rows unless"
    };
    let tail = if undecided {
        format!(
            "{other} does not, and it could not be decided whether {other}'s other conditions imply it"
        )
    } else {
        format!("{other} does not")
    };
    let relation = if undecided {
        Some(PredicateRelation::Unknown)
    } else if time {
        Some(match side {
            Side::A => PredicateRelation::Subset,
            Side::B => PredicateRelation::Superset,
        })
    } else {
        None
    };
    let described = DifferenceSide {
        fragment: p.predicate.clone(),
        location: p.location.clone(),
        origin_model: Some(p.origin_model.clone()),
        clause: Some(p.origin),
    };
    let (left, right) = match side {
        Side::A => (Some(described), None),
        Side::B => (None, Some(described)),
    };
    MetricDifference {
        kind,
        severity: kind_severity(kind),
        left,
        right,
        explanation: format!(
            "{name} {verb} `{}` ({}); {tail}.",
            readable(&p.predicate),
            where_written(p)
        ),
        relation,
        nested: Vec::new(),
        grain_rollup: None,
    }
}

/// One candidate pairing of an A conjunct with a B conjunct.
struct Edge {
    priority: u8,
    key: (String, String),
    a: usize,
    b: usize,
}

fn share_columns(a: &Item, b: &Item) -> bool {
    match (&a.parsed, &b.parsed) {
        (Some(x), Some(y)) => !x.columns.is_disjoint(&y.columns),
        // Two conditions that cannot be read cannot be told apart: pair them (relation unknown).
        (None, None) => true,
        _ => false,
    }
}

/// Whether it is open that the other side's conditions imply `target`: the prover could not
/// decide and the condition cannot be read, or a condition of the other side could not be read
/// and might have implied it. A readable condition the prover merely cannot refute (it never
/// refutes a string comparison) is reported as one-sided: not proven implied is a difference.
fn undecided(target: &Item, cover: Proof, dropped: bool) -> bool {
    cover == Proof::Unknown && (target.parsed.is_none() || dropped)
}

/// The differences between the row scopes and time windows of two definitions.
pub(super) fn diff_scope(
    ctx: &mut Ctx,
    a: &MetricDefinition,
    b: &MetricDefinition,
) -> Vec<MetricDifference> {
    let items_a = items_of(ctx, a);
    let items_b = items_of(ctx, b);
    let premise_a = premise(&items_a);
    let premise_b = premise(&items_b);

    let cover_a: Vec<Proof> = items_a
        .iter()
        .map(|i| covered(ctx, &items_b, &premise_b, i))
        .collect();
    let cover_b: Vec<Proof> = items_b
        .iter()
        .map(|i| covered(ctx, &items_a, &premise_a, i))
        .collect();

    // Covered conjuncts with an equivalent on the other side are "matched": they are the same
    // condition. The others are implied only.
    let matched_a: Vec<bool> = items_a
        .iter()
        .enumerate()
        .map(|(i, x)| cover_a[i] == Proof::Holds && items_b.iter().any(|y| equivalent(ctx, x, y)))
        .collect();
    let matched_b: Vec<bool> = items_b
        .iter()
        .enumerate()
        .map(|(j, y)| cover_b[j] == Proof::Holds && items_a.iter().any(|x| equivalent(ctx, x, y)))
        .collect();

    let mut edges: Vec<Edge> = Vec::new();
    for (i, x) in items_a.iter().enumerate() {
        for (j, y) in items_b.iter().enumerate() {
            let a_unc = cover_a[i] != Proof::Holds;
            let b_unc = cover_b[j] != Proof::Holds;
            let a_open = a_unc || !matched_a[i];
            let b_open = b_unc || !matched_b[j];
            if !(a_unc || b_unc) || !a_open || !b_open || !share_columns(x, y) {
                continue;
            }
            let (lo, hi) = if x.text <= y.text {
                (x.text.clone(), y.text.clone())
            } else {
                (y.text.clone(), x.text.clone())
            };
            edges.push(Edge {
                priority: if a_unc && b_unc { 0 } else { 1 },
                key: (lo, hi),
                a: i,
                b: j,
            });
        }
    }
    edges.sort_by(|p, q| {
        (p.priority, &p.key, items_a[p.a].time, items_b[p.b].time).cmp(&(
            q.priority,
            &q.key,
            items_a[q.a].time,
            items_b[q.b].time,
        ))
    });

    let mut paired_a = vec![false; items_a.len()];
    let mut paired_b = vec![false; items_b.len()];
    let mut out = Vec::new();
    for e in &edges {
        if paired_a[e.a] || paired_b[e.b] {
            continue;
        }
        paired_a[e.a] = true;
        paired_b[e.b] = true;
        let (x, y) = (&items_a[e.a], &items_b[e.b]);
        let kind = if x.time || y.time {
            DifferenceKind::TimeWindow
        } else {
            DifferenceKind::RowScopeConflict
        };
        let rel = relation(ctx, x.parsed.as_ref(), y.parsed.as_ref());
        out.push(conflict(kind, &x.predicate, &y.predicate, rel));
    }
    for (i, x) in items_a.iter().enumerate() {
        if cover_a[i] != Proof::Holds && !paired_a[i] {
            out.push(one_sided(
                Side::A,
                &x.predicate,
                undecided(x, cover_a[i], premise_b.1),
                x.time,
            ));
        }
    }
    for (j, y) in items_b.iter().enumerate() {
        if cover_b[j] != Proof::Holds && !paired_b[j] {
            out.push(one_sided(
                Side::B,
                &y.predicate,
                undecided(y, cover_b[j], premise_a.1),
                y.time,
            ));
        }
    }
    out
}

//! Differences of the diff that the project's facts make vacuous.
//!
//! A difference is vacuous only when the prover shows it: a condition that holds for every row
//! (given the facts) filters nothing; two conditions that imply each other keep the same rows; a
//! `COALESCE` on a column that is never NULL replaces nothing. Anything the prover cannot decide
//! stays a difference. The facts that carry each proof are the smallest set found by dropping each
//! in turn.

use kumosql_analysis::metrics::{DifferenceKind, MetricDefinition, MetricDiff, MetricDifference};
use kumosql_prover::logic::{implies, Decision};
use kumosql_sql::ast::{Expr, Literal};

use super::facts::{PredicateWorld, ProofFacts};
use super::types::VacuousDifference;

fn holds(d: Decision) -> bool {
    matches!(d, Decision::Holds)
}

/// What a null-handling difference is about, read from the fragments the diff writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NullAspect {
    MeasureDefault,
    Other,
}

fn null_aspect(d: &MetricDifference) -> NullAspect {
    let text = |s: &Option<kumosql_analysis::metrics::DifferenceSide>| {
        s.as_ref().map(|s| s.fragment.clone()).unwrap_or_default()
    };
    let (l, r) = (text(&d.left), text(&d.right));
    if l.contains("(measure")
        || r.contains("(measure")
        || l.starts_with("measure")
        || r.starts_with("measure")
    {
        NullAspect::MeasureDefault
    } else {
        NullAspect::Other
    }
}

/// The plain source column a definition's measure is, when it is one.
fn plain_measure(def: &MetricDefinition) -> Option<&str> {
    let m = def.measure.as_ref()?;
    (m.expression.starts_with("col:") && m.sources.len() == 1 && m.sources[0] == m.expression)
        .then_some(m.expression.as_str())
}

pub(crate) fn vacuous_differences(
    diff: &MetricDiff,
    left: &MetricDefinition,
    right: &MetricDefinition,
    facts: &ProofFacts,
) -> Vec<VacuousDifference> {
    let mut world = PredicateWorld::new(facts);
    let mut out = Vec::new();
    for (index, d) in diff.differences.iter().enumerate() {
        let found = match d.kind {
            DifferenceKind::RowScopeExtra | DifferenceKind::RowScopeMissing => {
                one_sided(&mut world, d)
            }
            DifferenceKind::RowScopeConflict => conflict(&mut world, d),
            DifferenceKind::NullHandling => null_default(&world, d, left, right),
            _ => None,
        };
        if let Some((chosen, explanation)) = found {
            out.push(VacuousDifference {
                difference: index,
                kind: d.kind,
                facts: world.used(facts, &chosen),
                explanation,
            });
        }
    }
    out
}

/// A condition on one side only that holds for every row, so it filters nothing.
fn one_sided(world: &mut PredicateWorld, d: &MetricDifference) -> Option<(Vec<usize>, String)> {
    let side = d.left.as_ref().or(d.right.as_ref())?;
    let predicate = world.parse(&side.fragment)?;
    let always = Expr::Literal(Literal::Bool(true));
    let chosen = world.needed(&|f| holds(implies(&always, &predicate, f)))?;
    let readable = readable(&side.fragment);
    let explanation = if chosen.is_empty() {
        format!("the condition `{readable}` holds for every row, so it filters nothing")
    } else {
        format!(
            "the condition `{readable}` is vacuous: it holds for every row given the facts used, so it filters nothing"
        )
    };
    Some((chosen, explanation))
}

/// Two different conditions that keep the same rows under the facts.
fn conflict(world: &mut PredicateWorld, d: &MetricDifference) -> Option<(Vec<usize>, String)> {
    let (a, b) = (d.left.as_ref()?, d.right.as_ref()?);
    let (pa, pb) = (world.parse(&a.fragment)?, world.parse(&b.fragment)?);
    let chosen = world.needed(&|f| holds(implies(&pa, &pb, f)) && holds(implies(&pb, &pa, f)))?;
    Some((
        chosen,
        format!(
            "`{}` and `{}` keep the same rows given the facts used",
            readable(&a.fragment),
            readable(&b.fragment)
        ),
    ))
}

/// A `COALESCE` inside the aggregate on a measure that is never NULL replaces nothing.
fn null_default(
    world: &PredicateWorld,
    d: &MetricDifference,
    left: &MetricDefinition,
    right: &MetricDefinition,
) -> Option<(Vec<usize>, String)> {
    if null_aspect(d) != NullAspect::MeasureDefault {
        return None;
    }
    let mut chosen = Vec::new();
    for def in [left, right] {
        if def.null_handling.measure_default.is_none() {
            continue;
        }
        let token = plain_measure(def)?;
        let item = world.not_null_item(token)?;
        if !chosen.contains(&item) {
            chosen.push(item);
        }
    }
    if chosen.is_empty() {
        return None;
    }
    chosen.sort();
    Some((
        chosen,
        "the COALESCE is vacuous: the column it guards is declared NOT NULL, so its default is never used"
            .into(),
    ))
}

/// `col:proj.raw.orders.status` as `orders.status`, for sentences.
fn readable(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("col:") {
        out.push_str(&rest[..at]);
        let tail = &rest[at + 4..];
        let end = tail
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-'))
            .unwrap_or(tail.len());
        let parts: Vec<&str> = tail[..end].split('.').collect();
        out.push_str(&parts[parts.len().saturating_sub(2)..].join("."));
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

//! Explaining the difference between two metric definitions.
//!
//! [`diff_metrics`] compares two [`MetricDefinition`]s part by part and lists what differs, in
//! the terms a reviewer uses reading two metrics side by side: the aggregate, the measure, the
//! rows the metric reads, a ratio's numerator and denominator, the scale, `NULL` handling, the
//! grain, the time window and fan-out.
//!
//! The diff is **minimal**: a condition both sides require is never reported, and neither are
//! forms with equal meaning (`COUNTIF(p)` and `SUM(IF(p, 1, 0))` are one definition already). The
//! conditions are compared by meaning, with the prover's implication (the module `scope`
//! describes the algorithm), never by text or by the clause they were written in.
//!
//! The diff is a statement about *definitions*. `equal_definitions` means nothing differs and
//! nothing is unresolved; it is not a proof that two columns hold equal values. A pair the prover
//! cannot decide is reported with relation `unknown`, never treated as equal.

mod proof;
mod render;
mod scope;
mod types;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use kumosql_pipeline::table_profile::normal_meaning;
use regex::Regex;

use super::definition::*;
use super::rational::Rat;
use proof::{Proof, Prover};
use scope::{diff_scope, Side};

pub use render::render_markdown;
pub use types::*;

/// What a difference of each kind is worth by default. Documented in
/// `docs/metric-consistency.md`.
pub(crate) fn kind_severity(kind: DifferenceKind) -> Severity {
    match kind {
        DifferenceKind::DistinctVsRows
        | DifferenceKind::AggregateFunction
        | DifferenceKind::MeasureExpression
        | DifferenceKind::RowScopeExtra
        | DifferenceKind::RowScopeMissing
        | DifferenceKind::RowScopeConflict
        | DifferenceKind::RatioNumerator
        | DifferenceKind::RatioDenominator
        | DifferenceKind::Scale
        | DifferenceKind::Grain
        | DifferenceKind::TimeWindow => Severity::High,
        DifferenceKind::ZeroDenominator
        | DifferenceKind::NullHandling
        | DifferenceKind::Fanout
        | DifferenceKind::Unresolved => Severity::Medium,
    }
}

/// The last segment of a model key (`proj.core.orders` is `orders`).
pub(crate) fn short_model(key: &str) -> &str {
    key.rsplit('.').next().unwrap_or(key)
}

/// A meaning text for people: `col:proj.raw.orders.status` as `orders.status`.
pub(crate) fn readable(text: &str) -> String {
    static COLUMN: OnceLock<Regex> = OnceLock::new();
    let re = COLUMN.get_or_init(|| {
        Regex::new(r"col:([A-Za-z0-9_\-]+(?:\.[A-Za-z0-9_\-]+)*)").expect("a valid pattern")
    });
    re.replace_all(text, |caps: &regex::Captures<'_>| {
        let parts: Vec<&str> = caps[1].split('.').collect();
        parts[parts.len().saturating_sub(2)..].join(".")
    })
    .into_owned()
}

pub(crate) struct Ctx<'o> {
    pub prover: Prover<'o>,
}

/// `(kind, left fragment, right fragment)`: what makes two differences the same finding.
type Key = (DifferenceKind, Option<String>, Option<String>);

fn key_of(d: &MetricDifference) -> Key {
    (
        d.kind,
        d.left.as_ref().map(|s| s.fragment.clone()),
        d.right.as_ref().map(|s| s.fragment.clone()),
    )
}

/// Compare two definitions with no assumptions about the data.
pub fn diff_metrics(a: &MetricDefinition, b: &MetricDefinition) -> MetricDiff {
    diff_metrics_with(a, b, &MetricDiffOptions::default())
}

/// Compare two definitions; `options` states what the prover may assume about source columns.
pub fn diff_metrics_with(
    a: &MetricDefinition,
    b: &MetricDefinition,
    options: &MetricDiffOptions,
) -> MetricDiff {
    let mut ctx = Ctx {
        prover: Prover::new(options),
    };
    let differences = diff_definitions(&mut ctx, a, b, &BTreeSet::new());
    MetricDiff {
        left: ColumnRef {
            model: a.model.clone(),
            column: a.column.clone(),
        },
        right: ColumnRef {
            model: b.model.clone(),
            column: b.column.clone(),
        },
        equal_definitions: differences.is_empty() && a.fully_resolved() && b.fully_resolved(),
        differences,
    }
}

fn sort_differences(list: &mut [MetricDifference]) {
    list.sort_by(|x, y| {
        (
            x.kind,
            x.left.as_ref().map(|s| &s.fragment),
            x.right.as_ref().map(|s| &s.fragment),
            &x.explanation,
        )
            .cmp(&(
                y.kind,
                y.left.as_ref().map(|s| &s.fragment),
                y.right.as_ref().map(|s| &s.fragment),
                &y.explanation,
            ))
    });
}

// ------------------------------------------------------------------- shapes

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Ratio,
    Aggregate,
    Row,
}

fn shape(d: &MetricDefinition) -> Shape {
    if d.ratio.is_some() {
        Shape::Ratio
    } else if d.aggregate.is_some() {
        Shape::Aggregate
    } else {
        Shape::Row
    }
}

fn shape_phrase(s: Shape) -> &'static str {
    match s {
        Shape::Ratio => "a ratio of two values",
        Shape::Aggregate => "a single aggregate",
        Shape::Row => "a row-level value, not aggregated",
    }
}

fn function_name(f: &AggregateFunction) -> String {
    match f {
        AggregateFunction::Sum => "SUM".into(),
        AggregateFunction::Count => "COUNT".into(),
        AggregateFunction::Avg => "AVG".into(),
        AggregateFunction::Min => "MIN".into(),
        AggregateFunction::Max => "MAX".into(),
        AggregateFunction::AnyValue => "ANY_VALUE".into(),
        AggregateFunction::ApproxCountDistinct => "APPROX_COUNT_DISTINCT".into(),
        AggregateFunction::ApproxQuantiles => "APPROX_QUANTILES".into(),
        AggregateFunction::Other(name) => name.clone(),
    }
}

fn measure_expr(d: &MetricDefinition) -> Option<&str> {
    d.measure.as_ref().map(|m| m.expression.as_str())
}

fn aggregate_text(d: &MetricDefinition) -> String {
    match &d.aggregate {
        Some(agg) => format!(
            "{}({}{})",
            function_name(&agg.function),
            if agg.distinct { "DISTINCT " } else { "" },
            measure_expr(d).unwrap_or("*")
        ),
        None => measure_expr(d).unwrap_or("?").to_string(),
    }
}

/// A definition as one SQL-ish line (for the side of a ratio).
fn describe(d: &MetricDefinition) -> String {
    match shape(d) {
        Shape::Ratio => {
            let r = d.ratio.as_ref().expect("a ratio");
            format!(
                "({}) / ({})",
                describe(&r.numerator),
                describe(&r.denominator)
            )
        }
        Shape::Aggregate => match &d.conditional {
            Some(c) => format!("{} FILTER (WHERE {})", aggregate_text(d), c.predicate),
            None => aggregate_text(d),
        },
        Shape::Row => aggregate_text(d),
    }
}

fn item_side(d: &MetricDefinition, fragment: String) -> DifferenceSide {
    DifferenceSide {
        fragment,
        location: d.location.clone(),
        origin_model: Some(d.model.clone()),
        clause: None,
    }
}

/// A part of the column's own `SELECT` item: its own location when known, else the item's.
fn part_side(
    d: &MetricDefinition,
    fragment: String,
    location: Option<&SourceLocation>,
) -> DifferenceSide {
    DifferenceSide {
        location: location.cloned().or_else(|| d.location.clone()),
        ..item_side(d, fragment)
    }
}

fn difference(
    kind: DifferenceKind,
    left: Option<DifferenceSide>,
    right: Option<DifferenceSide>,
    explanation: String,
) -> MetricDifference {
    MetricDifference {
        kind,
        severity: kind_severity(kind),
        left,
        right,
        explanation,
        relation: None,
        nested: Vec::new(),
        grain_rollup: None,
    }
}

// -------------------------------------------------------------- the diff

fn diff_definitions(
    ctx: &mut Ctx,
    a: &MetricDefinition,
    b: &MetricDefinition,
    inherited: &BTreeSet<Key>,
) -> Vec<MetricDifference> {
    // The rows and shape the value is computed over. The sides of a ratio that read the same
    // rows as the ratio do not report them again.
    let mut context = Vec::new();
    context.extend(diff_unresolved(a, b));
    context.extend(diff_scope(ctx, a, b));
    context.extend(diff_grain(a, b));
    context.extend(diff_fanout(a, b));
    let mut keys = inherited.clone();
    keys.extend(context.iter().map(key_of));
    context.retain(|d| !inherited.contains(&key_of(d)));

    let mut out = context;
    let (sa, sb) = (shape(a), shape(b));
    if sa != sb {
        out.push(difference(
            DifferenceKind::AggregateFunction,
            Some(item_side(a, describe(a))),
            Some(item_side(b, describe(b))),
            format!("A is {}; B is {}.", shape_phrase(sa), shape_phrase(sb)),
        ));
    } else {
        match sa {
            Shape::Aggregate => diff_aggregate(ctx, a, b, &mut out),
            Shape::Row => diff_measure(ctx, a, b, &mut out),
            Shape::Ratio => diff_ratio(ctx, a, b, &keys, &mut out),
        }
    }
    diff_scale(a, b, &mut out);
    diff_null_handling(a, b, &mut out);
    sort_differences(&mut out);
    out
}

// ------------------------------------------------------------ unresolved

/// The reasons of a definition's unresolved parts, by part. An unknown grain counts even when
/// nothing says so in `unresolved`.
fn unresolved_of(d: &MetricDefinition) -> BTreeMap<(String, String), String> {
    let mut map = BTreeMap::new();
    for u in &d.unresolved {
        map.insert(
            (u.part.clone(), without_origin(&u.reason)),
            u.reason.clone(),
        );
    }
    if let MetricGrain::Unknown(reason) = &d.grain {
        if !d.unresolved.iter().any(|u| u.part == "grain") {
            map.insert(("grain".into(), without_origin(reason)), reason.clone());
        }
    }
    map
}

/// `right_or_full_join (in proj.core.orders)` as `right_or_full_join`: the same problem in two
/// models is one problem.
fn without_origin(reason: &str) -> String {
    match reason.rfind(" (in ") {
        Some(at) if reason.ends_with(')') => reason[..at].to_string(),
        _ => reason.to_string(),
    }
}

fn diff_unresolved(a: &MetricDefinition, b: &MetricDefinition) -> Vec<MetricDifference> {
    let (ua, ub) = (unresolved_of(a), unresolved_of(b));
    let keys: BTreeSet<&(String, String)> = ua.keys().chain(ub.keys()).collect();
    let mut out = Vec::new();
    for key in keys {
        let (part, reason) = key;
        let fragment = |written: &String| format!("{part}: {written}");
        let (in_a, in_b) = (ua.get(key), ub.get(key));
        let explanation = match (in_a, in_b) {
            (Some(_), Some(_)) => format!(
                "The `{part}` part could not be read on either side ({reason}), so it was not compared."
            ),
            (Some(_), None) => format!(
                "The `{part}` part of A could not be read ({reason}), so it was not compared."
            ),
            _ => format!(
                "The `{part}` part of B could not be read ({reason}), so it was not compared."
            ),
        };
        out.push(difference(
            DifferenceKind::Unresolved,
            in_a.map(|r| item_side(a, fragment(r))),
            in_b.map(|r| item_side(b, fragment(r))),
            explanation,
        ));
    }
    out
}

// ------------------------------------------------------------- aggregates

fn is_opaque(expr: &str) -> bool {
    expr.starts_with("opaque:")
}

/// Whether two measure expressions are the same value in every row: equal text, or proven by
/// the prover.
fn same_measure(ctx: &mut Ctx, a: &str, b: &str) -> bool {
    if a == b || normal_meaning(Some(a)) == normal_meaning(Some(b)) {
        return true;
    }
    match (ctx.prover.parse(a), ctx.prover.parse(b)) {
        (Some(x), Some(y)) => ctx.prover.value_equivalent(&x.expr, &y.expr) == Proof::Holds,
        _ => false,
    }
}

fn expr_phrase(expr: &str) -> String {
    if expr == "*" {
        "every row".into()
    } else {
        format!("`{}`", readable(expr))
    }
}

fn diff_measure(
    ctx: &mut Ctx,
    a: &MetricDefinition,
    b: &MetricDefinition,
    out: &mut Vec<MetricDifference>,
) {
    let (Some(ma), Some(mb)) = (&a.measure, &b.measure) else {
        return;
    };
    // An expression that could not be resolved is already reported as unresolved.
    if is_opaque(&ma.expression) || is_opaque(&mb.expression) {
        return;
    }
    if same_measure(ctx, &ma.expression, &mb.expression) {
        return;
    }
    out.push(difference(
        DifferenceKind::MeasureExpression,
        Some(part_side(a, ma.expression.clone(), ma.location.as_ref())),
        Some(part_side(b, mb.expression.clone(), mb.location.as_ref())),
        format!(
            "A measures {}; B measures {}.",
            expr_phrase(&ma.expression),
            expr_phrase(&mb.expression)
        ),
    ));
}

fn diff_aggregate(
    ctx: &mut Ctx,
    a: &MetricDefinition,
    b: &MetricDefinition,
    out: &mut Vec<MetricDifference>,
) {
    let (Some(x), Some(y)) = (&a.aggregate, &b.aggregate) else {
        return;
    };
    let (ta, tb) = (aggregate_text(a), aggregate_text(b));
    let rows = |d: &MetricDefinition| measure_expr(d) == Some("*");
    let mut skip_measure = false;
    if x.function != y.function {
        let mut d = difference(
            DifferenceKind::AggregateFunction,
            Some(item_side(a, ta.clone())),
            Some(item_side(b, tb.clone())),
            format!(
                "A aggregates with `{}`; B aggregates with `{}`.",
                function_name(&x.function),
                function_name(&y.function)
            ),
        );
        let approximate = |f: &AggregateFunction| {
            matches!(
                f,
                AggregateFunction::AnyValue
                    | AggregateFunction::ApproxCountDistinct
                    | AggregateFunction::ApproxQuantiles
            )
        };
        if approximate(&x.function) || approximate(&y.function) {
            // An arbitrary or approximate value against an exact one.
            d.severity = Severity::Medium;
        }
        out.push(d);
    } else if x.distinct != y.distinct {
        let (distinct_side, plain_side, distinct_text, plain_text) = if x.distinct {
            ("A", "B", &ta, &tb)
        } else {
            ("B", "A", &tb, &ta)
        };
        out.push(difference(
            DifferenceKind::DistinctVsRows,
            Some(item_side(a, ta.clone())),
            Some(item_side(b, tb.clone())),
            format!(
                "{distinct_side} aggregates distinct values (`{}`) while {plain_side} aggregates every row (`{}`), so repeated values count once in {distinct_side} only.",
                readable(distinct_text),
                readable(plain_text)
            ),
        ));
        // `COUNT(DISTINCT id)` against `COUNT(*)`: the distinct-or-rows difference says it all.
        skip_measure = rows(a) || rows(b);
    }
    if !skip_measure {
        diff_measure(ctx, a, b, out);
    }
    diff_conditional(ctx, a, b, out);
}

fn diff_conditional(
    ctx: &mut Ctx,
    a: &MetricDefinition,
    b: &MetricDefinition,
    out: &mut Vec<MetricDifference>,
) {
    match (&a.conditional, &b.conditional) {
        (None, None) => {}
        (Some(p), None) => out.push(scope::one_sided(Side::A, p, false, false)),
        (None, Some(p)) => out.push(scope::one_sided(Side::B, p, false, false)),
        (Some(p), Some(q)) => {
            if p.predicate == q.predicate {
                return;
            }
            let (x, y) = (
                ctx.prover.parse(&p.predicate),
                ctx.prover.parse(&q.predicate),
            );
            if let (Some(x), Some(y)) = (&x, &y) {
                if ctx.prover.implies(&x.expr, &y.expr) == Proof::Holds
                    && ctx.prover.implies(&y.expr, &x.expr) == Proof::Holds
                {
                    return;
                }
            }
            let rel = scope::relation(ctx, x.as_ref(), y.as_ref());
            out.push(scope::conflict(DifferenceKind::RowScopeConflict, p, q, rel));
        }
    }
}

// ----------------------------------------------------------------- ratios

fn zero_name(z: ZeroDenominator) -> &'static str {
    match z {
        ZeroDenominator::Error => "error",
        ZeroDenominator::Null => "NULL",
        ZeroDenominator::Zero => "0",
        ZeroDenominator::IeeeSpecial => "IEEE special value",
        ZeroDenominator::Unknown => "unknown",
    }
}

fn zero_phrase(z: ZeroDenominator) -> &'static str {
    match z {
        ZeroDenominator::Error => "fails with a division-by-zero error",
        ZeroDenominator::Null => "returns NULL",
        ZeroDenominator::Zero => "returns 0",
        ZeroDenominator::IeeeSpecial => "returns an IEEE infinity or NaN",
        ZeroDenominator::Unknown => "has no determined behavior",
    }
}

fn diff_ratio(
    ctx: &mut Ctx,
    a: &MetricDefinition,
    b: &MetricDefinition,
    keys: &BTreeSet<Key>,
    out: &mut Vec<MetricDifference>,
) {
    let (Some(ra), Some(rb)) = (&a.ratio, &b.ratio) else {
        return;
    };
    for (kind, name, left, right) in [
        (
            DifferenceKind::RatioNumerator,
            "numerators",
            &ra.numerator,
            &rb.numerator,
        ),
        (
            DifferenceKind::RatioDenominator,
            "denominators",
            &ra.denominator,
            &rb.denominator,
        ),
    ] {
        let nested = diff_definitions(ctx, left, right, keys);
        if nested.is_empty() {
            continue;
        }
        let more = match nested.len() {
            1 => String::new(),
            n => format!(" ({} more inside)", n - 1),
        };
        let mut d = difference(
            kind,
            Some(item_side(left, describe(left))),
            Some(item_side(right, describe(right))),
            format!("The {name} differ: {}{more}", nested[0].explanation),
        );
        d.severity = nested
            .iter()
            .map(|n| n.severity)
            .max()
            .unwrap_or(d.severity);
        d.nested = nested;
        out.push(d);
    }
    let (za, zb) = (ra.zero_denominator, rb.zero_denominator);
    if za != zb || za == ZeroDenominator::Unknown {
        let explanation = if za == ZeroDenominator::Unknown || zb == ZeroDenominator::Unknown {
            "What a zero denominator yields could not be determined on at least one side.".into()
        } else {
            format!(
                "When the denominator is zero, A {} and B {}.",
                zero_phrase(za),
                zero_phrase(zb)
            )
        };
        out.push(difference(
            DifferenceKind::ZeroDenominator,
            Some(item_side(a, zero_name(za).into())),
            Some(item_side(b, zero_name(zb).into())),
            explanation,
        ));
    }
}

// ------------------------------------------------------------------ scale

fn rounding_text(r: &Option<Rounding>) -> String {
    match r {
        None => "no rounding".into(),
        Some(r) => format!(
            "{}(value, {})",
            match r.function {
                RoundingFunction::Round => "ROUND",
                RoundingFunction::Trunc => "TRUNC",
                RoundingFunction::Ceil => "CEIL",
                RoundingFunction::Floor => "FLOOR",
            },
            r.digits
        ),
    }
}

fn diff_scale(a: &MetricDefinition, b: &MetricDefinition, out: &mut Vec<MetricDifference>) {
    let (x, y) = (&a.scale, &b.scale);
    if x.multiplier != y.multiplier {
        out.push(difference(
            DifferenceKind::Scale,
            Some(item_side(a, format!("multiplier {}", x.multiplier))),
            Some(item_side(b, format!("multiplier {}", y.multiplier))),
            format!(
                "A multiplies the value by {}; B multiplies it by {} (a percentage against a fraction, or another unit).",
                x.multiplier, y.multiplier
            ),
        ));
    }
    if x.offset != y.offset {
        out.push(difference(
            DifferenceKind::Scale,
            Some(item_side(a, format!("offset {}", x.offset))),
            Some(item_side(b, format!("offset {}", y.offset))),
            format!("A adds {} to the value; B adds {}.", x.offset, y.offset),
        ));
    }
    if x.rounding != y.rounding {
        let mut d = difference(
            DifferenceKind::Scale,
            Some(item_side(a, rounding_text(&x.rounding))),
            Some(item_side(b, rounding_text(&y.rounding))),
            format!(
                "A uses {}; B uses {}.",
                rounding_text(&x.rounding),
                rounding_text(&y.rounding)
            ),
        );
        // Rounding alone moves the value by at most one unit of the last digit.
        d.severity = Severity::Low;
        out.push(d);
    }
}

// ---------------------------------------------------------- null handling

fn same_literal(a: &str, b: &str) -> bool {
    match (Rat::parse_text(a.trim()), Rat::parse_text(b.trim())) {
        (Some(x), Some(y)) => x == y,
        _ => a.trim().eq_ignore_ascii_case(b.trim()),
    }
}

fn default_text(d: &Option<String>, what: &str) -> String {
    match d {
        Some(v) => format!("COALESCE({what}, {v})"),
        None => format!("{what} as is"),
    }
}

fn no_match_name(r: NoMatchResult) -> &'static str {
    match r {
        NoMatchResult::Zero => "0",
        NoMatchResult::Null => "NULL",
    }
}

fn defaults_differ(p: &Option<String>, q: &Option<String>) -> bool {
    match (p, q) {
        (None, None) => false,
        (Some(p), Some(q)) => !same_literal(p, q),
        _ => true,
    }
}

fn diff_null_handling(a: &MetricDefinition, b: &MetricDefinition, out: &mut Vec<MetricDifference>) {
    let (x, y) = (&a.null_handling, &b.null_handling);
    let (ga, gb) = (a.aggregate.as_ref(), b.aggregate.as_ref());
    let same_function = matches!((ga, gb), (Some(p), Some(q)) if p.function == q.function);

    if let (Some(ga), Some(gb)) = (ga, gb) {
        if defaults_differ(&x.measure_default, &y.measure_default) {
            let explanation = match (&x.measure_default, &y.measure_default) {
                (Some(v), None) => format!(
                    "A replaces a NULL measure with {v} before aggregating; B does not, which changes AVG and COUNT(x) as well as an all-NULL SUM."
                ),
                (None, Some(v)) => format!(
                    "B replaces a NULL measure with {v} before aggregating; A does not, which changes AVG and COUNT(x) as well as an all-NULL SUM."
                ),
                (Some(p), Some(q)) => format!(
                    "A replaces a NULL measure with {p} and B with {q} before aggregating."
                ),
                (None, None) => String::new(),
            };
            let mut d = difference(
                DifferenceKind::NullHandling,
                Some(item_side(a, default_text(&x.measure_default, "measure"))),
                Some(item_side(b, default_text(&y.measure_default, "measure"))),
                explanation,
            );
            // `SUM(COALESCE(x, 0))` differs from `SUM(x)` only for a group whose values are all
            // NULL.
            let zero_sum = |g: &Aggregate, v: &Option<String>| {
                g.function == AggregateFunction::Sum
                    && v.as_deref().is_none_or(|v| same_literal(v, "0"))
            };
            if zero_sum(ga, &x.measure_default) && zero_sum(gb, &y.measure_default) {
                d.severity = Severity::Low;
            }
            out.push(d);
        }
    }
    if defaults_differ(&x.result_default, &y.result_default) {
        let explanation = match (&x.result_default, &y.result_default) {
            (Some(v), None) => format!("A returns {v} where the result is NULL; B returns NULL."),
            (None, Some(v)) => format!("B returns {v} where the result is NULL; A returns NULL."),
            (Some(p), Some(q)) => {
                format!("A returns {p} where the result is NULL; B returns {q}.")
            }
            (None, None) => String::new(),
        };
        out.push(difference(
            DifferenceKind::NullHandling,
            Some(item_side(a, default_text(&x.result_default, "result"))),
            Some(item_side(b, default_text(&y.result_default, "result"))),
            explanation,
        ));
    }
    // What an aggregate yields with nothing to aggregate follows from the function and the
    // condition: it is compared only when those agree, or it would restate another difference.
    if same_function
        && a.conditional.is_some() == b.conditional.is_some()
        && x.no_match_result != y.no_match_result
    {
        out.push(difference(
            DifferenceKind::NullHandling,
            Some(item_side(
                a,
                format!("no match: {}", no_match_name(x.no_match_result)),
            )),
            Some(item_side(
                b,
                format!("no match: {}", no_match_name(y.no_match_result)),
            )),
            format!(
                "For a group with no matching rows A returns {}; B returns {}.",
                no_match_name(x.no_match_result),
                no_match_name(y.no_match_result)
            ),
        ));
    }
    if same_function {
        if let (Some(p), Some(q)) = (x.empty_input_result, y.empty_input_result) {
            if p != q {
                out.push(difference(
                    DifferenceKind::NullHandling,
                    Some(item_side(a, format!("empty input: {}", no_match_name(p)))),
                    Some(item_side(b, format!("empty input: {}", no_match_name(q)))),
                    format!(
                        "Over an empty input A returns {}; B returns {}.",
                        no_match_name(p),
                        no_match_name(q)
                    ),
                ));
            }
        }
    }
}

// ------------------------------------------------------------------ grain

fn grain_keys(g: &MetricGrain) -> Option<BTreeSet<String>> {
    match g {
        MetricGrain::Table => Some(BTreeSet::new()),
        MetricGrain::Keys(keys) => Some(keys.iter().cloned().collect()),
        MetricGrain::Unknown(_) => None,
    }
}

fn grain_text(keys: &BTreeSet<String>) -> String {
    if keys.is_empty() {
        "no GROUP BY (one row)".into()
    } else {
        keys.iter().cloned().collect::<Vec<_>>().join(", ")
    }
}

fn grain_phrase(keys: &BTreeSet<String>) -> String {
    if keys.is_empty() {
        "the whole table".into()
    } else {
        format!("`{}`", readable(&grain_text(keys)))
    }
}

fn diff_grain(a: &MetricDefinition, b: &MetricDefinition) -> Vec<MetricDifference> {
    // An unknown grain is reported as unresolved.
    let (Some(ka), Some(kb)) = (grain_keys(&a.grain), grain_keys(&b.grain)) else {
        return Vec::new();
    };
    if ka == kb {
        return Vec::new();
    }
    let rollup = if ka.is_superset(&kb) {
        GrainRollup::LeftFiner
    } else if ka.is_subset(&kb) {
        GrainRollup::RightFiner
    } else {
        GrainRollup::Incomparable
    };
    let sentence = match rollup {
        GrainRollup::LeftFiner => "A is finer and rolls up to B's grain",
        GrainRollup::RightFiner => "B is finer and rolls up to A's grain",
        GrainRollup::Incomparable => "neither grain rolls up to the other",
    };
    let mut d = difference(
        DifferenceKind::Grain,
        Some(item_side(a, grain_text(&ka))),
        Some(item_side(b, grain_text(&kb))),
        format!(
            "A is computed per {}; B per {}; {sentence}.",
            grain_phrase(&ka),
            grain_phrase(&kb)
        ),
    );
    d.grain_rollup = Some(rollup);
    d.severity = if rollup == GrainRollup::Incomparable {
        Severity::High
    } else {
        Severity::Medium
    };
    vec![d]
}

// ----------------------------------------------------------------- fan-out

fn fanout_side(risks: &[&FanoutRisk]) -> Option<DifferenceSide> {
    let first = risks.first()?;
    let mut parts: Vec<String> = risks
        .iter()
        .map(|r| format!("{} ({}; keys: {})", r.join, r.reason, r.keys.join(", ")))
        .collect();
    parts.sort();
    Some(DifferenceSide {
        fragment: parts.join("; "),
        location: first.location.clone(),
        origin_model: Some(first.origin_model.clone()),
        clause: None,
    })
}

fn diff_fanout(a: &MetricDefinition, b: &MetricDefinition) -> Vec<MetricDifference> {
    fn group(d: &MetricDefinition) -> BTreeMap<String, Vec<&FanoutRisk>> {
        let mut map: BTreeMap<String, Vec<&FanoutRisk>> = BTreeMap::new();
        for risk in &d.fanout_risk {
            map.entry(risk.join.clone()).or_default().push(risk);
        }
        map
    }
    let (ga, gb) = (group(a), group(b));
    let joins: BTreeSet<&String> = ga.keys().chain(gb.keys()).collect();
    let signature = |risks: &[&FanoutRisk]| -> BTreeSet<(String, Vec<String>)> {
        risks
            .iter()
            .map(|r| (r.reason.clone(), r.keys.clone()))
            .collect()
    };
    let mut out = Vec::new();
    for join in joins {
        let (ra, rb) = (
            ga.get(join).map(Vec::as_slice).unwrap_or(&[]),
            gb.get(join).map(Vec::as_slice).unwrap_or(&[]),
        );
        if signature(ra) == signature(rb) {
            continue;
        }
        let short = join.rsplit('.').next().unwrap_or(join);
        let explanation = match (ra.is_empty(), rb.is_empty()) {
            (false, true) => format!(
                "A can repeat rows through its join to `{short}` ({}); B has no such risk.",
                ra[0].reason
            ),
            (true, false) => format!(
                "B can repeat rows through its join to `{short}` ({}); A has no such risk.",
                rb[0].reason
            ),
            _ => format!(
                "A and B can both repeat rows through the join to `{short}`, for different reasons ({} against {}).",
                ra[0].reason, rb[0].reason
            ),
        };
        out.push(difference(
            DifferenceKind::Fanout,
            fanout_side(ra),
            fanout_side(rb),
            explanation,
        ));
    }
    out
}

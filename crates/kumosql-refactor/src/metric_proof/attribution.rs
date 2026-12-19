//! Per-difference attribution: for each difference of the diff, one read-only query that turns
//! that difference off alone and compares the adjusted metric with the other side, next to the
//! unchanged comparison.
//!
//! Both sides are rebuilt from their metric definitions over their source table: the aggregate,
//! what it aggregates, the condition inside it, the rows it reads, the grain keys, the `NULL`
//! handling and the scale are written back as SQL, and one part of one side is changed to what the
//! other side has. A metric the definition cannot rebuild (a ratio, a join, an unresolved part) gets
//! an entry with a typed reason instead of SQL.

use std::collections::BTreeSet;

use kumosql_analysis::metrics::{
    AggregateFunction, DifferenceKind, MetricDefinition, MetricDiff, MetricDifference, MetricGrain,
    PredicateOrigin, RoundingFunction, ScopedPredicate,
};
use kumosql_pipeline::sqlutil;
use kumosql_pipeline::table_profile::meaning_tree;
use kumosql_prover::util::quote_ident;
use kumosql_prover::{ResolutionKind, UnknownReasonCode};
use kumosql_sql::ast::{Expr, Ident};
use kumosql_sql::printer::expr_to_sql;

use super::grain::{typed, GrainPlan};
use super::sqlgen;
use super::types::{
    AdjustedSide, AttributionBlock, AttributionQuery, BlockedAttribution, GapOptions,
};

/// The kinds of difference an attribution query is made for.
fn eligible(kind: DifferenceKind) -> bool {
    matches!(
        kind,
        DifferenceKind::RowScopeExtra
            | DifferenceKind::RowScopeMissing
            | DifferenceKind::RowScopeConflict
            | DifferenceKind::DistinctVsRows
            | DifferenceKind::NullHandling
            | DifferenceKind::Scale
    )
}

struct Blocked {
    kind: AttributionBlock,
    detail: String,
}

fn blocked(kind: AttributionBlock, detail: impl Into<String>) -> Blocked {
    Blocked {
        kind,
        detail: detail.into(),
    }
}

impl Blocked {
    fn entry(self, index: usize, d: &MetricDifference) -> AttributionQuery {
        let code = match self.kind {
            AttributionBlock::NoSharedGrain => UnknownReasonCode::InvalidRequest,
            AttributionBlock::Unresolved => UnknownReasonCode::MissingSchema,
            _ => UnknownReasonCode::UnsupportedSyntax,
        };
        AttributionQuery {
            difference: index,
            kind: d.kind,
            neutralizes: d.explanation.clone(),
            adjusted_side: None,
            adjustment: String::new(),
            sql: None,
            blocked: Some(BlockedAttribution {
                kind: self.kind,
                reason: typed(
                    code,
                    ResolutionKind::ReviseInput,
                    "attribution",
                    self.detail,
                ),
            }),
        }
    }
}

/// What the attribution needs of the proof.
pub(crate) struct Inputs<'a> {
    pub diff: &'a MetricDiff,
    pub left: &'a MetricDefinition,
    pub right: &'a MetricDefinition,
    pub plan: &'a GrainPlan,
    pub options: &'a GapOptions,
}

pub(crate) fn queries(inputs: &Inputs<'_>) -> Vec<AttributionQuery> {
    let mut out = Vec::new();
    for (index, d) in inputs.diff.differences.iter().enumerate() {
        if !eligible(d.kind) {
            continue;
        }
        out.push(match one(inputs, index, d) {
            Ok(q) => q,
            Err(b) => b.entry(index, d),
        });
    }
    out
}

fn one(
    inputs: &Inputs<'_>,
    index: usize,
    d: &MetricDifference,
) -> Result<AttributionQuery, Blocked> {
    let GrainPlan::Comparable { keys, .. } = inputs.plan else {
        return Err(blocked(
            AttributionBlock::NoSharedGrain,
            "the two metrics have no shared grain to compare at",
        ));
    };
    let meanings: Vec<String> = keys.iter().map(|k| k.meaning.clone()).collect();
    let (side, adjusted, adjustment) = neutralize(d, inputs.left, inputs.right)?;
    let pin = inputs.options.snapshot.as_ref();
    let build = |def: &MetricDefinition| -> Result<String, Blocked> {
        let select = rebuild(def, &meanings)?;
        sqlgen::pinned(&select, pin).map_err(|e| {
            blocked(
                AttributionBlock::SqlRefused,
                format!("the snapshot could not be pinned: {e}"),
            )
        })
    };
    let left = build(inputs.left)?;
    let right = build(inputs.right)?;
    let adjusted_select = build(&adjusted)?;
    let label = format!("neutralized_difference_{}", index + 1);
    let body = sqlgen::attribution(
        &left,
        &right,
        &adjusted_select,
        side == AdjustedSide::Left,
        meanings.len(),
        inputs.options.tolerance.as_ref(),
        &label,
    );
    let comment: String = format!(
        "-- neutralizes difference #{} ({}): {}",
        index + 1,
        d.kind.name(),
        d.explanation
    )
    .chars()
    .map(|c| if c.is_control() { ' ' } else { c })
    .collect();
    let sql = format!("{comment}\n{body}");
    sqlgen::check_read_only(&sql).map_err(|e| {
        blocked(
            AttributionBlock::SqlRefused,
            format!("the generated query is not accepted as one read-only query: {e}"),
        )
    })?;
    Ok(AttributionQuery {
        difference: index,
        kind: d.kind,
        neutralizes: d.explanation.clone(),
        adjusted_side: Some(side),
        adjustment,
        sql: Some(sql),
        blocked: None,
    })
}

// ------------------------------------------------------------------------------ neutralizing

fn predicate(text: &str, origin: PredicateOrigin) -> ScopedPredicate {
    ScopedPredicate {
        predicate: text.to_string(),
        origin,
        origin_model: String::new(),
        location: None,
    }
}

/// The side to change, the changed definition and what the change is, in words.
fn neutralize(
    d: &MetricDifference,
    left: &MetricDefinition,
    right: &MetricDefinition,
) -> Result<(AdjustedSide, MetricDefinition, String), Blocked> {
    let fragment = |s: &Option<kumosql_analysis::metrics::DifferenceSide>| {
        s.as_ref().map(|s| s.fragment.clone())
    };
    match d.kind {
        DifferenceKind::RowScopeExtra | DifferenceKind::RowScopeMissing => {
            // the condition is on one side; the other side gets it
            let (have, side, target) = if d.kind == DifferenceKind::RowScopeExtra {
                (&d.left, AdjustedSide::Right, right)
            } else {
                (&d.right, AdjustedSide::Left, left)
            };
            let p = have.as_ref().ok_or_else(|| {
                blocked(
                    AttributionBlock::NotNeutralizable,
                    "the condition is missing",
                )
            })?;
            let mut adjusted = target.clone();
            if p.clause == Some(PredicateOrigin::Aggregate) && adjusted.conditional.is_none() {
                adjusted.conditional = Some(predicate(&p.fragment, PredicateOrigin::Aggregate));
            } else {
                adjusted
                    .row_scope
                    .push(predicate(&p.fragment, PredicateOrigin::Where));
            }
            let who = if side == AdjustedSide::Left { "A" } else { "B" };
            Ok((
                side,
                adjusted,
                format!("{who} also applies the condition {}", readable(&p.fragment)),
            ))
        }
        DifferenceKind::RowScopeConflict => {
            let (a, b) = (
                fragment(&d.left).ok_or_else(|| missing())?,
                fragment(&d.right).ok_or_else(|| missing())?,
            );
            // B reads A's condition in place of its own
            let mut adjusted = right.clone();
            let mut replaced = false;
            for p in adjusted.row_scope.iter_mut() {
                if p.predicate == b {
                    p.predicate = a.clone();
                    replaced = true;
                }
            }
            if let Some(c) = adjusted.conditional.as_mut() {
                if c.predicate == b {
                    c.predicate = a.clone();
                    replaced = true;
                }
            }
            if !replaced {
                return Err(blocked(
                    AttributionBlock::NotNeutralizable,
                    "B's condition is not one the rebuilt query can replace",
                ));
            }
            Ok((
                AdjustedSide::Right,
                adjusted,
                format!(
                    "B uses the condition {} in place of {}",
                    readable(&a),
                    readable(&b)
                ),
            ))
        }
        DifferenceKind::DistinctVsRows => {
            let (la, ra) = (left.aggregate.as_ref(), right.aggregate.as_ref());
            let (Some(la), Some(ra)) = (la, ra) else {
                return Err(blocked(
                    AttributionBlock::NotNeutralizable,
                    "a side is not an aggregate",
                ));
            };
            if la.distinct == ra.distinct {
                return Err(blocked(
                    AttributionBlock::NotNeutralizable,
                    "both sides count the same way",
                ));
            }
            // the side that counts distinct values counts rows instead
            let (side, mut adjusted) = if la.distinct {
                (AdjustedSide::Left, left.clone())
            } else {
                (AdjustedSide::Right, right.clone())
            };
            if let Some(a) = adjusted.aggregate.as_mut() {
                a.distinct = false;
            }
            let who = if side == AdjustedSide::Left { "A" } else { "B" };
            Ok((
                side,
                adjusted,
                format!("{who} counts every row, as the other side does"),
            ))
        }
        DifferenceKind::NullHandling => null_handling(d, left, right),
        DifferenceKind::Scale => {
            let text = fragment(&d.left).unwrap_or_default();
            let mut adjusted = right.clone();
            let what = if text.starts_with("multiplier") {
                adjusted.scale.multiplier = left.scale.multiplier.clone();
                "the same multiplier"
            } else if text.starts_with("offset") {
                adjusted.scale.offset = left.scale.offset.clone();
                "the same offset"
            } else {
                adjusted.scale.rounding = left.scale.rounding.clone();
                "the same rounding"
            };
            Ok((
                AdjustedSide::Right,
                adjusted,
                format!("B uses {what} as A (the other part of the scale is unchanged)"),
            ))
        }
        _ => Err(blocked(
            AttributionBlock::NotNeutralizable,
            "no attribution is made for this kind of difference",
        )),
    }
}

fn missing() -> Blocked {
    blocked(
        AttributionBlock::NotNeutralizable,
        "a side of the difference is missing",
    )
}

fn null_handling(
    d: &MetricDifference,
    left: &MetricDefinition,
    right: &MetricDefinition,
) -> Result<(AdjustedSide, MetricDefinition, String), Blocked> {
    let text = [&d.left, &d.right]
        .iter()
        .filter_map(|s| s.as_ref().map(|s| s.fragment.clone()))
        .collect::<Vec<_>>()
        .join(" | ");
    let mut adjusted = right.clone();
    let what = if text.contains("(measure") || text.contains("measure as is") {
        adjusted.null_handling.measure_default = left.null_handling.measure_default.clone();
        "the same default for a NULL measure"
    } else if text.contains("(result") || text.contains("result as is") {
        adjusted.null_handling.result_default = left.null_handling.result_default.clone();
        "the same default for a NULL result"
    } else if text.contains("no match") {
        adjusted.null_handling.no_match_result = left.null_handling.no_match_result;
        "the same value for a group with no matching row"
    } else {
        return Err(blocked(
            AttributionBlock::NotNeutralizable,
            "what an aggregate yields over no rows follows from the aggregate and cannot be changed alone",
        ));
    };
    Ok((AdjustedSide::Right, adjusted, format!("B uses {what} as A")))
}

fn readable(text: &str) -> String {
    format!("`{text}`")
}

// ------------------------------------------------------------------------------ rebuilding

/// `(table, column)` of a source column meaning.
fn column_of(token: &str) -> Option<(String, String)> {
    let (table, column) = token.strip_prefix("col:")?.rsplit_once('.')?;
    let plain = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    };
    (plain(table) && plain(column)).then(|| (table.to_string(), column.to_string()))
}

/// A predicate meaning as SQL over the columns of one table; its tables are added to `tables`.
fn predicate_sql(text: &str, tables: &mut BTreeSet<String>) -> Result<String, Blocked> {
    let unreadable = || {
        blocked(
            AttributionBlock::NotPlainColumns,
            format!("the condition {text} is not over plain source columns"),
        )
    };
    let (mut tree, tokens) = meaning_tree(text).ok_or_else(unreadable)?;
    let mut columns: Vec<String> = Vec::new();
    for t in &tokens {
        let (table, column) = column_of(t).ok_or_else(unreadable)?;
        tables.insert(table);
        columns.push(column);
    }
    sqlutil::transform_bottom_up(&mut tree, &mut |e| {
        if let Expr::Identifier(id) = e {
            if let Some(i) = id
                .value
                .strip_prefix("__kumo_m")
                .and_then(|i| i.parse::<usize>().ok())
            {
                if let Some(column) = columns.get(i) {
                    *id = Ident {
                        value: column.clone(),
                        quoted: true,
                    };
                }
            }
        }
    });
    Ok(expr_to_sql(&tree))
}

fn literal(text: &str) -> String {
    let t = text.trim();
    if let Some((n, d)) = t.split_once('/') {
        format!("({n}.0 / {d}.0)")
    } else if t.starts_with('-') {
        format!("({t})")
    } else {
        t.to_string()
    }
}

/// The metric as one `SELECT` over its source table, grouped by the shared keys.
fn rebuild(def: &MetricDefinition, keys: &[String]) -> Result<String, Blocked> {
    if def.ratio.is_some() {
        return Err(blocked(
            AttributionBlock::Ratio,
            format!(
                "{}.{} is a ratio; the parts of a ratio are not rebuilt",
                def.model, def.column
            ),
        ));
    }
    if !def.unresolved.is_empty() || matches!(def.grain, MetricGrain::Unknown(_)) {
        return Err(blocked(
            AttributionBlock::Unresolved,
            format!(
                "{}.{} has parts that could not be read",
                def.model, def.column
            ),
        ));
    }
    if !def.fanout_risk.is_empty() {
        return Err(blocked(
            AttributionBlock::NotOneTable,
            format!("{}.{} reads through a join", def.model, def.column),
        ));
    }
    let Some(aggregate) = &def.aggregate else {
        return Err(blocked(
            AttributionBlock::NotOneTable,
            format!("{}.{} is not an aggregate", def.model, def.column),
        ));
    };
    let mut tables: BTreeSet<String> = BTreeSet::new();
    let measure = match &def.measure {
        Some(m) if m.expression == "*" => None,
        Some(m) => {
            let (table, column) = column_of(&m.expression).ok_or_else(|| {
                blocked(
                    AttributionBlock::NotPlainColumns,
                    format!("the measure {} is not a plain source column", m.expression),
                )
            })?;
            tables.insert(table);
            Some(quote_ident(&column))
        }
        None => {
            return Err(blocked(
                AttributionBlock::Unresolved,
                "the metric has no measure",
            ))
        }
    };
    let condition = def
        .conditional
        .as_ref()
        .map(|c| predicate_sql(&c.predicate, &mut tables))
        .transpose()?;
    let mut filters = Vec::new();
    for p in &def.row_scope {
        filters.push(format!("({})", predicate_sql(&p.predicate, &mut tables)?));
    }
    let mut key_items = Vec::new();
    for (i, meaning) in keys.iter().enumerate() {
        let (table, column) = column_of(meaning).ok_or_else(|| {
            blocked(
                AttributionBlock::NotPlainColumns,
                format!("the grain key {meaning} is not a plain source column"),
            )
        })?;
        tables.insert(table);
        key_items.push((quote_ident(&column), super::grain::key_name(i)));
    }
    let table = match tables.len() {
        1 => tables.into_iter().next().unwrap_or_default(),
        0 => {
            return Err(blocked(
                AttributionBlock::NotOneTable,
                "the metric reads no source column",
            ))
        }
        _ => {
            return Err(blocked(
                AttributionBlock::NotOneTable,
                format!(
                    "{}.{} reads more than one table, and the rebuilt query reads one",
                    def.model, def.column
                ),
            ))
        }
    };

    let measure = match (&measure, &def.null_handling.measure_default) {
        (Some(m), Some(d)) => Some(format!("COALESCE({m}, {})", literal(d))),
        (m, _) => m.clone(),
    };
    let distinct = if aggregate.distinct { "DISTINCT " } else { "" };
    let else_value = match def.null_handling.no_match_result {
        kumosql_analysis::metrics::NoMatchResult::Zero
            if aggregate.function == AggregateFunction::Sum =>
        {
            "0"
        }
        _ => "NULL",
    };
    let need = |m: &Option<String>| {
        m.clone().ok_or_else(|| {
            blocked(
                AttributionBlock::NotNeutralizable,
                "this aggregate needs a measured column",
            )
        })
    };
    let function = |name: &str, m: &Option<String>| -> Result<String, Blocked> {
        let m = need(m)?;
        let inner = match &condition {
            None => m,
            Some(p) => format!("IF({p}, {m}, {else_value})"),
        };
        Ok(format!("{name}({distinct}{inner})"))
    };
    let mut value = match aggregate.function {
        AggregateFunction::Count => match (&measure, &condition) {
            (None, None) if !aggregate.distinct => "COUNT(*)".to_string(),
            (None, Some(p)) if !aggregate.distinct => format!("COUNTIF({p})"),
            (None, _) => {
                return Err(blocked(
                    AttributionBlock::NotNeutralizable,
                    "a distinct count needs a measured column",
                ))
            }
            (Some(m), None) => format!("COUNT({distinct}{m})"),
            (Some(m), Some(p)) => format!("COUNT({distinct}IF({p}, {m}, NULL))"),
        },
        AggregateFunction::Sum => function("SUM", &measure)?,
        AggregateFunction::Avg => function("AVG", &measure)?,
        AggregateFunction::Min => function("MIN", &measure)?,
        AggregateFunction::Max => function("MAX", &measure)?,
        _ => {
            return Err(blocked(
                AttributionBlock::NotNeutralizable,
                "this aggregate is not rebuilt",
            ))
        }
    };
    if let Some(d) = &def.null_handling.result_default {
        value = format!("COALESCE({value}, {})", literal(d));
    }
    if def.scale.multiplier != "1" {
        value = format!("{} * ({value})", literal(&def.scale.multiplier));
    }
    if def.scale.offset != "0" {
        value = format!("({value}) + {}", literal(&def.scale.offset));
    }
    if let Some(r) = &def.scale.rounding {
        value = match (r.function, r.digits) {
            (RoundingFunction::Round, n) => format!("ROUND({value}, {n})"),
            (RoundingFunction::Trunc, n) => format!("TRUNC({value}, {n})"),
            (RoundingFunction::Ceil, 0) => format!("CEIL({value})"),
            (RoundingFunction::Floor, 0) => format!("FLOOR({value})"),
            _ => {
                return Err(blocked(
                    AttributionBlock::NotNeutralizable,
                    "CEIL and FLOOR with digits are not rebuilt",
                ))
            }
        };
    }

    let mut items: Vec<String> = key_items
        .iter()
        .map(|(c, n)| format!("{c} AS {n}"))
        .collect();
    items.push(format!("{value} AS value"));
    let mut sql = format!("SELECT {} FROM {}", items.join(", "), sqlgen::table(&table));
    if !filters.is_empty() {
        sql.push_str(&format!(" WHERE {}", filters.join(" AND ")));
    }
    if !key_items.is_empty() {
        let names: Vec<&str> = key_items.iter().map(|(_, n)| n.as_str()).collect();
        sql.push_str(&format!(" GROUP BY {}", names.join(", ")));
    }
    Ok(sql)
}

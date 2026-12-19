//! Closed queries: queries that read no table, parameter or function, only literals, derived
//! tables, filters, `UNION ALL` and integer/boolean arithmetic (`SELECT * FROM (SELECT 1 AS a
//! UNION ALL SELECT 2) WHERE a > 1`, or what a `VALUES` list becomes).
//!
//! Their result does not depend on any data, so two of them are equivalent exactly when the
//! evaluator's results are the same bag and their inferred output column types match (including
//! for empty or all-`NULL` results). The evaluator refuses what it does not model exactly and
//! raises overflow and division errors, and the whitelist below keeps to constructs it models, so
//! a match is a proof and any doubt is Unknown.

use kumosql_sql::ast::*;

use crate::eval::{evaluate_query, same_bag, Database, Relation};

fn closed_expr(e: &Expr) -> bool {
    match e {
        Expr::Nested(inner) => closed_expr(inner),
        Expr::Literal(Literal::Int(_) | Literal::Bool(_) | Literal::Null | Literal::String(_)) => {
            true
        }
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => true,
        Expr::UnaryOp {
            op: UnaryOperator::Minus | UnaryOperator::Not,
            expr,
        } => closed_expr(expr),
        Expr::IsNull { expr, .. } => closed_expr(expr),
        Expr::BinaryOp { left, op, right } => {
            matches!(
                op,
                BinaryOperator::Plus
                    | BinaryOperator::Minus
                    | BinaryOperator::Multiply
                    | BinaryOperator::Eq
                    | BinaryOperator::NotEq
                    | BinaryOperator::Lt
                    | BinaryOperator::LtEq
                    | BinaryOperator::Gt
                    | BinaryOperator::GtEq
                    | BinaryOperator::And
                    | BinaryOperator::Or
            ) && closed_expr(left)
                && closed_expr(right)
        }
        _ => false,
    }
}

fn closed_select(s: &Select) -> bool {
    !s.distinct
        && s.select_as.is_none()
        && s.group_by.is_none()
        && s.having.is_none()
        && s.qualify.is_none()
        && s.window.is_empty()
        && s.projection.iter().all(|i| match i {
            SelectItem::Expr { expr, .. } => closed_expr(expr),
            SelectItem::Wildcard(o) => o.except.is_empty() && o.replace.is_empty(),
            SelectItem::QualifiedWildcard { .. } => false,
        })
        && s.from.iter().all(|t| {
            t.joins.is_empty()
                && matches!(&t.relation, TableFactor::Derived { subquery, sample: None, .. } if is_closed(subquery))
        })
        && s.where_clause.as_ref().is_none_or(closed_expr)
}

fn closed_set_expr(b: &SetExpr) -> bool {
    match b {
        SetExpr::Select(s) => closed_select(s),
        SetExpr::Query(q) => is_closed(q),
        SetExpr::SetOperation {
            op: SetOperator::Union,
            quantifier: SetQuantifier::All,
            corresponding: None,
            left,
            right,
            ..
        } => closed_set_expr(left) && closed_set_expr(right),
        _ => false,
    }
}

/// Whether the query is a closed query (see the module documentation).
pub(crate) fn is_closed(q: &Query) -> bool {
    q.with.is_none()
        && q.pipes.is_empty()
        && q.order_by.is_empty()
        && q.limit.is_none()
        && closed_set_expr(&q.body)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClosedType {
    Int64,
    Bool,
    String,
    /// Untyped SQL `NULL` literal (unifies with any concrete type in `UNION ALL` / comparisons).
    Null,
}

impl ClosedType {
    /// BigQuery assigns untyped `NULL` output columns the type `INT64`.
    fn finalized(self) -> Self {
        match self {
            ClosedType::Null => ClosedType::Int64,
            other => other,
        }
    }
}

struct SourceScope {
    alias: Option<String>,
    columns: Vec<(String, ClosedType)>,
}

fn unify_type(a: ClosedType, b: ClosedType) -> Option<ClosedType> {
    match (a, b) {
        (ClosedType::Null, t) | (t, ClosedType::Null) => Some(t),
        (x, y) if x == y => Some(x),
        _ => None,
    }
}

fn resolve_column(parts: &[String], sources: &[SourceScope]) -> Option<ClosedType> {
    match parts {
        [alias, col] => {
            let alias = alias.to_lowercase();
            let col = col.to_lowercase();
            let matching_sources: Vec<&SourceScope> = sources
                .iter()
                .filter(|s| s.alias.as_deref() == Some(alias.as_str()))
                .collect();
            let [src] = matching_sources.as_slice() else {
                return None;
            };
            let hits: Vec<ClosedType> = src
                .columns
                .iter()
                .filter(|(c, _)| *c == col)
                .map(|(_, t)| *t)
                .collect();
            match hits.as_slice() {
                [t] => Some(*t),
                _ => None,
            }
        }
        [col] => {
            let col = col.to_lowercase();
            let mut hits = Vec::new();
            for src in sources {
                for (c, t) in &src.columns {
                    if *c == col {
                        hits.push(*t);
                    }
                }
            }
            match hits.as_slice() {
                [t] => Some(*t),
                _ => None,
            }
        }
        _ => None,
    }
}

fn infer_expr(e: &Expr, sources: &[SourceScope]) -> Option<ClosedType> {
    match e {
        Expr::Nested(inner) => infer_expr(inner, sources),
        Expr::Literal(Literal::Int(_)) => Some(ClosedType::Int64),
        Expr::Literal(Literal::Bool(_)) => Some(ClosedType::Bool),
        Expr::Literal(Literal::String(_)) => Some(ClosedType::String),
        Expr::Literal(Literal::Null) => Some(ClosedType::Null),
        Expr::Identifier(id) => resolve_column(std::slice::from_ref(&id.value), sources),
        Expr::CompoundIdentifier(parts) => {
            let names: Vec<String> = parts.iter().map(|i| i.value.clone()).collect();
            resolve_column(&names, sources)
        }
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => matches!(
            infer_expr(expr, sources)?,
            ClosedType::Int64 | ClosedType::Null
        )
        .then_some(ClosedType::Int64),
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => matches!(
            infer_expr(expr, sources)?,
            ClosedType::Bool | ClosedType::Null
        )
        .then_some(ClosedType::Bool),
        Expr::IsNull { expr, .. } => {
            infer_expr(expr, sources)?;
            Some(ClosedType::Bool)
        }
        Expr::BinaryOp { left, op, right } => {
            let lt = infer_expr(left, sources)?;
            let rt = infer_expr(right, sources)?;
            match op {
                BinaryOperator::Plus | BinaryOperator::Minus | BinaryOperator::Multiply => {
                    (matches!(lt, ClosedType::Int64 | ClosedType::Null)
                        && matches!(rt, ClosedType::Int64 | ClosedType::Null))
                    .then_some(ClosedType::Int64)
                }
                BinaryOperator::And | BinaryOperator::Or => {
                    (matches!(lt, ClosedType::Bool | ClosedType::Null)
                        && matches!(rt, ClosedType::Bool | ClosedType::Null))
                    .then_some(ClosedType::Bool)
                }
                BinaryOperator::Eq
                | BinaryOperator::NotEq
                | BinaryOperator::Lt
                | BinaryOperator::LtEq
                | BinaryOperator::Gt
                | BinaryOperator::GtEq => unify_type(lt, rt).map(|_| ClosedType::Bool),
                _ => None,
            }
        }
        _ => None,
    }
}

fn infer_select(s: &Select) -> Option<Vec<(String, ClosedType)>> {
    let mut sources = Vec::with_capacity(s.from.len());
    for t in &s.from {
        if !t.joins.is_empty() {
            return None;
        }
        let TableFactor::Derived {
            subquery,
            alias,
            sample: None,
        } = &t.relation
        else {
            return None;
        };
        let columns = infer_query(subquery)?;
        sources.push(SourceScope {
            alias: alias.as_ref().map(|a| a.value.to_lowercase()),
            columns,
        });
    }
    if let Some(where_clause) = &s.where_clause {
        if !matches!(
            infer_expr(where_clause, &sources)?,
            ClosedType::Bool | ClosedType::Null
        ) {
            return None;
        }
    }
    let mut out = Vec::new();
    for item in &s.projection {
        match item {
            SelectItem::Expr { expr, .. } => {
                let ty = infer_expr(expr, &sources)?;
                let name = item
                    .output_name()
                    .map(|n| n.to_lowercase())
                    .unwrap_or_default();
                out.push((name, ty));
            }
            SelectItem::Wildcard(o) if o.except.is_empty() && o.replace.is_empty() => {
                if sources.is_empty() {
                    return None;
                }
                for src in &sources {
                    out.extend(src.columns.iter().cloned());
                }
            }
            _ => return None,
        }
    }
    Some(out)
}

fn infer_set_expr(b: &SetExpr) -> Option<Vec<(String, ClosedType)>> {
    match b {
        SetExpr::Select(s) => infer_select(s),
        SetExpr::Query(q) => infer_query(q),
        SetExpr::SetOperation {
            op: SetOperator::Union,
            quantifier: SetQuantifier::All,
            corresponding: None,
            left,
            right,
            ..
        } => {
            let l = infer_set_expr(left)?;
            let r = infer_set_expr(right)?;
            if l.len() != r.len() {
                return None;
            }
            l.into_iter()
                .zip(r)
                .map(|((name, lt), (_, rt))| Some((name, unify_type(lt, rt)?)))
                .collect()
        }
        _ => None,
    }
}

fn infer_query(q: &Query) -> Option<Vec<(String, ClosedType)>> {
    if !is_closed(q) {
        return None;
    }
    infer_set_expr(&q.body)
}

/// The kinds of the non-NULL values of each column, to compare result types.
fn kinds(r: &Relation) -> Vec<Vec<&'static str>> {
    (0..r.columns.len())
        .map(|c| {
            let mut k: Vec<&'static str> = r
                .rows
                .iter()
                .filter(|row| !row[c].is_null())
                .map(|row| row[c].type_name())
                .collect();
            k.sort_unstable();
            k.dedup();
            k
        })
        .collect()
}

/// `Some(reason)` when both queries are closed and the decision of the translated kernel
/// ([`crate::closed_lower::decide_queries`], over [`crate::closed_kernel`]) accepts them.
///
/// The kernel decision is the correctness argument: `ClosedRefinement.lean` proves that each of
/// its successes is an equivalence in the independent BigQuery specification. The bounded
/// evaluator still runs first, only because it enforces the step budget and the deadline
/// polls; it can turn a success into Unknown but never cause one. The kernel refuses more than
/// the evaluator (whatever BigQuery leaves undetermined), so debug builds only check that a
/// kernel success agrees with the evaluator's row count.
pub(crate) fn prove_closed(l: &Query, r: &Query, compare_names: bool) -> Option<String> {
    let legacy = legacy_prove_closed(l, r, compare_names)?;
    let rows = crate::closed_lower::decide_queries(l, r, compare_names);
    debug_assert!(
        rows.is_none_or(|n| closed_reason(n) == legacy),
        "closed kernel and bounded evaluator disagree"
    );
    rows.map(closed_reason)
}

/// Test hook for the closed-route fixtures: the kernel decision alone
/// (`closed_lower::decide_queries`) on two SQL texts, `None` when either does not parse. The
/// closed route also requires the bounded evaluator to accept.
#[doc(hidden)]
pub fn closed_kernel_decides(l: &str, r: &str, compare_names: bool) -> Option<usize> {
    let l = kumosql_sql::parse_query(l).ok()?;
    let r = kumosql_sql::parse_query(r).ok()?;
    crate::closed_lower::decide_queries(&l, &r, compare_names)
}

fn closed_reason(rows: usize) -> String {
    format!("both queries read no data and return the same {rows} row(s)")
}

/// `Some(reason)` when both queries are closed and the evaluator returns the same bag, with the
/// same inferred column types and runtime value types, for both.
fn legacy_prove_closed(l: &Query, r: &Query, compare_names: bool) -> Option<String> {
    let l_schema = infer_query(l)?;
    let r_schema = infer_query(r)?;
    let l_types: Vec<ClosedType> = l_schema.into_iter().map(|(_, t)| t.finalized()).collect();
    let r_types: Vec<ClosedType> = r_schema.into_iter().map(|(_, t)| t.finalized()).collect();
    if l_types != r_types {
        return None;
    }
    let db = Database::new();
    let a = evaluate_query(l, &db).ok()?;
    let b = evaluate_query(r, &db).ok()?;
    if (compare_names && a.columns != b.columns) || !same_bag(&a, &b) {
        return None;
    }
    if !a.rows.is_empty() && kinds(&a) != kinds(&b) {
        return None;
    }
    Some(format!(
        "both queries read no data and return the same {} row(s)",
        a.rows.len()
    ))
}

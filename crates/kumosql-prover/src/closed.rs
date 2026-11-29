//! Closed queries: queries that read no table, parameter or function, only literals, derived
//! tables, filters, `UNION ALL` and integer/boolean arithmetic (`SELECT * FROM (SELECT 1 AS a
//! UNION ALL SELECT 2) WHERE a > 1`, or what a `VALUES` list becomes).
//!
//! Their result does not depend on any data, so two of them are equivalent exactly when the
//! evaluator's results are the same bag. The evaluator refuses what it does not model exactly
//! and raises overflow and division errors, and the whitelist below keeps to constructs it
//! models, so a match is a proof and any doubt is Unknown.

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
        && s.where_clause.as_ref().map_or(true, closed_expr)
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

/// `Some(reason)` when both queries are closed and the evaluator returns the same bag, with the
/// same value types, for both.
pub(crate) fn prove_closed(l: &Query, r: &Query, compare_names: bool) -> Option<String> {
    if !is_closed(l) || !is_closed(r) {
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

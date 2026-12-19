//! Lowering from the parsed query to the closed IR of `closed_kernel`, refusing everything
//! outside the closed fragment: a `WITH`, `ORDER BY`, `LIMIT` or pipe; `DISTINCT`, `SELECT AS`,
//! grouping, `HAVING`, `QUALIFY` or a named window; a join, sample or non-derived `FROM` item;
//! set operations other than positional `UNION ALL`; a `*` with `EXCEPT`/`REPLACE` or a
//! qualifier; and any expression other than INT64, BOOL, STRING and NULL literals, column
//! references, unary minus, `NOT`, `IS [NOT] NULL`, `+ - *`, comparisons, `AND` and `OR`.
//!
//! Kernel Rust (see `closed_kernel`): `--kernel` translates this module together with Lean
//! mirrors of exactly the `kumosql_sql::ast` types it imports.

use kumosql_sql::ast::{
    BinaryOperator, Expr, Ident, Literal, Query, Select, SelectItem, SetExpr, SetOperator,
    SetQuantifier, StringLiteral, TableFactor, TableWithJoins, UnaryOperator, WildcardOptions,
};

use crate::closed_kernel::{decide, CBinOp, CExpr, CItem, CQuery, CSelect, CSource};

/// Names compare case-insensitively: the IR holds them in lower case.
fn lower_ident(id: &Ident) -> String {
    id.value.to_lowercase()
}

fn string_value(s: &StringLiteral) -> String {
    s.value.clone()
}

fn plain_wildcard(o: &WildcardOptions) -> bool {
    o.except.is_empty() && o.replace.is_empty()
}

fn lower_binop(op: BinaryOperator) -> Option<CBinOp> {
    match op {
        BinaryOperator::Plus => Some(CBinOp::Add),
        BinaryOperator::Minus => Some(CBinOp::Sub),
        BinaryOperator::Multiply => Some(CBinOp::Mul),
        BinaryOperator::Eq => Some(CBinOp::Eq),
        BinaryOperator::NotEq => Some(CBinOp::NotEq),
        BinaryOperator::Lt => Some(CBinOp::Lt),
        BinaryOperator::LtEq => Some(CBinOp::LtEq),
        BinaryOperator::Gt => Some(CBinOp::Gt),
        BinaryOperator::GtEq => Some(CBinOp::GtEq),
        BinaryOperator::And => Some(CBinOp::And),
        BinaryOperator::Or => Some(CBinOp::Or),
        _ => None,
    }
}

fn lower_literal(lit: &Literal) -> Option<CExpr> {
    match lit {
        Literal::Null => Some(CExpr::Null),
        Literal::Bool(b) => Some(CExpr::Bool(*b)),
        Literal::Int(text) => Some(CExpr::Int(text.clone())),
        Literal::String(s) => Some(CExpr::Str(string_value(s))),
        _ => None,
    }
}

/// A closed expression. Parentheses disappear.
pub fn lower_expr(e: &Expr) -> Option<CExpr> {
    match e {
        Expr::Nested(inner) => lower_expr(inner),
        Expr::Literal(lit) => lower_literal(lit),
        Expr::Identifier(id) => Some(CExpr::Column(vec![lower_ident(id)])),
        Expr::CompoundIdentifier(parts) => {
            Some(CExpr::Column(parts.iter().map(lower_ident).collect()))
        }
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => {
            let x = lower_expr(expr)?;
            Some(CExpr::Neg(Box::new(x)))
        }
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => {
            let x = lower_expr(expr)?;
            Some(CExpr::Not(Box::new(x)))
        }
        Expr::IsNull { expr, negated } => {
            let x = lower_expr(expr)?;
            Some(CExpr::IsNull(Box::new(x), *negated))
        }
        Expr::BinaryOp { left, op, right } => {
            let o = lower_binop(*op)?;
            let l = lower_expr(left)?;
            let r = lower_expr(right)?;
            Some(CExpr::Binary(Box::new(l), o, Box::new(r)))
        }
        _ => None,
    }
}

/// The name an unaliased item gets: the last part of a column reference, through parentheses.
fn implicit_name(e: &Expr) -> Option<String> {
    match e {
        Expr::Identifier(id) => Some(id.value.clone()),
        Expr::CompoundIdentifier(parts) => parts.last().map(|p| p.value.clone()),
        Expr::Nested(inner) => implicit_name(inner),
        _ => None,
    }
}

fn lower_item(item: &SelectItem) -> Option<CItem> {
    match item {
        SelectItem::Expr { expr, alias } => {
            let x = lower_expr(expr)?;
            let name = match alias {
                Some(a) => a.value.clone(),
                None => implicit_name(expr).unwrap_or_default(),
            };
            Some(CItem::Expr(name.to_lowercase(), x))
        }
        SelectItem::Wildcard(o) => plain_wildcard(o).then_some(CItem::Star),
        SelectItem::QualifiedWildcard { .. } => None,
    }
}

fn lower_items(items: &[SelectItem]) -> Option<Vec<CItem>> {
    match items {
        [] => Some(Vec::new()),
        [item, rest @ ..] => {
            let head = lower_item(item)?;
            let tail = lower_items(rest)?;
            Some(vec![head].into_iter().chain(tail).collect())
        }
    }
}

fn lower_filter(w: &Option<Expr>) -> Option<Option<CExpr>> {
    match w {
        None => Some(None),
        Some(e) => {
            let x = lower_expr(e)?;
            Some(Some(x))
        }
    }
}

fn lower_sources(from: &[TableWithJoins]) -> Option<Vec<CSource>> {
    match from {
        [] => Some(Vec::new()),
        [first, rest @ ..] => {
            let TableWithJoins { relation, joins } = first;
            if !joins.is_empty() {
                return None;
            }
            let source = match relation {
                TableFactor::Derived {
                    subquery,
                    alias,
                    sample: None,
                } => {
                    let query = lower_query(subquery)?;
                    CSource {
                        alias: alias.as_ref().map(lower_ident),
                        query,
                    }
                }
                _ => return None,
            };
            let tail = lower_sources(rest)?;
            Some(vec![source].into_iter().chain(tail).collect())
        }
    }
}

fn lower_select(s: &Select) -> Option<CSelect> {
    let Select {
        distinct,
        select_as,
        projection,
        from,
        where_clause,
        group_by,
        having,
        qualify,
        window,
    } = s;
    if *distinct
        || select_as.is_some()
        || group_by.is_some()
        || having.is_some()
        || qualify.is_some()
        || !window.is_empty()
    {
        return None;
    }
    let sources = lower_sources(from)?;
    let filter = lower_filter(where_clause)?;
    let items = lower_items(projection)?;
    Some(CSelect {
        from: sources,
        filter,
        items,
    })
}

fn lower_set(body: &SetExpr) -> Option<CQuery> {
    match body {
        SetExpr::Select(s) => {
            let sel = lower_select(s)?;
            Some(CQuery::Select(sel))
        }
        SetExpr::Query(q) => lower_query(q),
        SetExpr::SetOperation {
            op: SetOperator::Union,
            quantifier: SetQuantifier::All,
            mode: None,
            corresponding: None,
            left,
            right,
        } => {
            let l = lower_set(left)?;
            let r = lower_set(right)?;
            Some(CQuery::UnionAll(Box::new(l), Box::new(r)))
        }
        _ => None,
    }
}

/// The closed IR of a query, or `None` when it is not closed.
pub fn lower_query(q: &Query) -> Option<CQuery> {
    let Query {
        with,
        body,
        order_by,
        limit,
        pipes,
    } = q;
    if with.is_some() || !order_by.is_empty() || limit.is_some() || !pipes.is_empty() {
        return None;
    }
    lower_set(body)
}

/// The closed decision on two parsed queries: lower both, then [`decide`].
pub fn decide_queries(l: &Query, r: &Query, compare_names: bool) -> Option<usize> {
    let lk = lower_query(l)?;
    let rk = lower_query(r)?;
    decide(&lk, &rk, compare_names)
}

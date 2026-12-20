//! Small helpers over the `kumosql-sql` syntax tree shared by the prover's modules.

use kumosql_sql::ast::*;
use kumosql_sql::printer::{expr_to_sql, ident_to_sql};

use crate::volatile::is_aggregate_call;

/// The conjuncts of `a AND b AND c` (through parentheses).
pub fn split_conjuncts(expr: &Expr) -> Vec<Expr> {
    let mut out = Vec::new();
    fn go(e: &Expr, out: &mut Vec<Expr>) {
        match e {
            Expr::Nested(inner) => go(inner, out),
            Expr::BinaryOp {
                left,
                op: BinaryOperator::And,
                right,
            } => {
                go(left, out);
                go(right, out);
            }
            other => out.push(other.clone()),
        }
    }
    go(expr, &mut out);
    out
}

/// The disjuncts of `a OR b OR c` (through parentheses).
pub fn split_disjuncts(expr: &Expr) -> Vec<Expr> {
    let mut out = Vec::new();
    fn go(e: &Expr, out: &mut Vec<Expr>) {
        match e {
            Expr::Nested(inner) => go(inner, out),
            Expr::BinaryOp {
                left,
                op: BinaryOperator::Or,
                right,
            } => {
                go(left, out);
                go(right, out);
            }
            other => out.push(other.clone()),
        }
    }
    go(expr, &mut out);
    out
}

/// `a AND b AND ...` (left-deep), or `None` for no conjuncts.
pub fn join_with(items: Vec<Expr>, op: BinaryOperator) -> Option<Expr> {
    let mut iter = items.into_iter();
    let first = iter.next()?;
    Some(iter.fold(first, |acc, e| Expr::binary(acc, op, e)))
}

pub fn and_all(items: Vec<Expr>) -> Option<Expr> {
    join_with(items, BinaryOperator::And)
}

pub fn or_all(items: Vec<Expr>) -> Option<Expr> {
    join_with(items, BinaryOperator::Or)
}

pub fn bool_lit(value: bool) -> Expr {
    Expr::Literal(Literal::Bool(value))
}

pub fn is_true_lit(e: &Expr) -> bool {
    matches!(e.unnested(), Expr::Literal(Literal::Bool(true)))
}

pub fn is_false_lit(e: &Expr) -> bool {
    matches!(e.unnested(), Expr::Literal(Literal::Bool(false)))
}

pub fn is_null_lit(e: &Expr) -> bool {
    matches!(e.unnested(), Expr::Literal(Literal::Null))
}

/// A conditional can select a branch without converting its value when all
/// non-NULL results are the same expression, or all are known INT64.
/// Unreachable results also participate in BigQuery supertype selection.
pub(crate) fn unchanged_branches<'a>(
    results: impl Iterator<Item = &'a Expr> + Clone,
    mut integer_column: impl FnMut(&Expr) -> bool,
) -> bool {
    let mut values = results.filter(|e| !is_null_lit(e)).map(Expr::unnested);
    let mut check = values.clone();
    let Some(first) = check.next() else {
        return true;
    };
    check.all(|e| e == first)
        || values.all(|e| match e {
            Expr::Literal(Literal::Int(_)) => true,
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => integer_column(e),
            _ => false,
        })
}

/// A literal whose value is known to be non-NULL.
pub fn is_non_null_literal(e: &Expr) -> bool {
    match e.unnested() {
        Expr::Literal(Literal::Null) => false,
        // INTERVAL accepts an expression and propagates NULL from its value.
        Expr::Literal(Literal::Interval(i)) => is_non_null_literal(&i.value),
        Expr::Literal(_) => true,
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => matches!(
            expr.unnested(),
            Expr::Literal(
                Literal::Int(_) | Literal::Float(_) | Literal::Numeric(_) | Literal::BigNumeric(_)
            )
        ),
        _ => false,
    }
}

pub fn is_constant(e: &Expr) -> bool {
    match e.unnested() {
        Expr::Literal(Literal::Interval(i)) => is_constant(&i.value),
        Expr::Literal(_) | Expr::Parameter(_) => true,
        Expr::UnaryOp { expr, .. } => is_constant(expr),
        _ => false,
    }
}

/// One-line SQL for an expression.
pub fn sql(e: &Expr) -> String {
    expr_to_sql(e)
}

/// An identifier quoted as GoogleSQL needs it.
pub fn quote_ident(name: &str) -> String {
    ident_to_sql(&Ident::new(name))
}

/// A table path quoted part by part.
pub fn quote_path(path: &str) -> String {
    kumosql_sql::quote_backtick_ident_escaped(&TableName::parse(path).dotted())
}

/// Whether an expression holds an aggregate call outside any subquery (window calls excluded).
pub fn contains_aggregate(e: &Expr) -> bool {
    let mut found = false;
    visit_shallow(e, &mut |x| {
        if let Expr::Function(f) = x {
            if is_aggregate_call(f) {
                found = true;
            }
        }
    });
    found
}

/// Whether an expression holds a window call outside any subquery.
pub fn contains_window(e: &Expr) -> bool {
    let mut found = false;
    visit_shallow(e, &mut |x| {
        if let Expr::Function(f) = x {
            if f.over.is_some() {
                found = true;
            }
        }
    });
    found
}

/// Whether an expression holds a subquery.
pub fn contains_subquery(e: &Expr) -> bool {
    let mut found = false;
    visit_shallow(e, &mut |x| {
        if matches!(
            x,
            Expr::Subquery(_)
                | Expr::Exists(_)
                | Expr::InSubquery { .. }
                | Expr::ArraySubquery(_)
                | Expr::LikeQuantified {
                    patterns: LikePatterns::Subquery(_),
                    ..
                }
        ) {
            found = true;
        }
    });
    found
}

/// Visit every expression node of `e` without entering subqueries.
pub fn visit_shallow(e: &Expr, f: &mut dyn FnMut(&Expr)) {
    fn go(e: &Expr, f: &mut dyn FnMut(&Expr)) {
        f(e);
        match e {
            Expr::Subquery(_) | Expr::Exists(_) | Expr::ArraySubquery(_) => {}
            Expr::InSubquery { expr, .. } => go(expr, f),
            Expr::LikeQuantified { expr, patterns, .. } => {
                go(expr, f);
                match patterns {
                    LikePatterns::List(list) => list.iter().for_each(|x| go(x, f)),
                    LikePatterns::Unnest(x) => go(x, f),
                    LikePatterns::Subquery(_) => {}
                }
            }
            other => {
                for child in children(other) {
                    go(child, f);
                }
            }
        }
    }
    go(e, f);
}

/// The direct sub-expressions of an expression (subquery bodies excluded).
pub fn children(e: &Expr) -> Vec<&Expr> {
    let mut out: Vec<&Expr> = Vec::new();
    match e {
        Expr::Identifier(_)
        | Expr::CompoundIdentifier(_)
        | Expr::Parameter(_)
        | Expr::Default
        | Expr::Subquery(_)
        | Expr::Exists(_)
        | Expr::ArraySubquery(_) => {}
        Expr::Literal(Literal::Interval(i)) => out.push(&i.value),
        Expr::Literal(_) => {}
        Expr::UnaryOp { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::IsBool { expr, .. }
        | Expr::Nested(expr)
        | Expr::FieldAccess { expr, .. } => out.push(expr),
        Expr::NamedArg { value, .. } => out.push(value),
        Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            out.push(left);
            out.push(right);
        }
        Expr::InList { expr, list, .. } => {
            out.push(expr);
            out.extend(list.iter());
        }
        Expr::InSubquery { expr, .. } => out.push(expr),
        Expr::InUnnest { expr, array, .. } => {
            out.push(expr);
            out.push(array);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            out.push(expr);
            out.push(low);
            out.push(high);
        }
        Expr::Like { expr, pattern, .. } => {
            out.push(expr);
            out.push(pattern);
        }
        Expr::LikeQuantified { expr, patterns, .. } => {
            out.push(expr);
            match patterns {
                LikePatterns::List(list) => out.extend(list.iter()),
                LikePatterns::Unnest(x) => out.push(x),
                LikePatterns::Subquery(_) => {}
            }
        }
        Expr::Case {
            operand,
            branches,
            else_result,
        } => {
            if let Some(o) = operand {
                out.push(o);
            }
            for b in branches {
                out.push(&b.condition);
                out.push(&b.result);
            }
            if let Some(x) = else_result {
                out.push(x);
            }
        }
        Expr::Cast {
            expr,
            format,
            time_zone,
            ..
        } => {
            out.push(expr);
            out.extend(format.iter().map(|b| b.as_ref()));
            out.extend(time_zone.iter().map(|b| b.as_ref()));
        }
        Expr::Extract {
            part,
            expr,
            time_zone,
        } => {
            out.push(part);
            out.push(expr);
            out.extend(time_zone.iter().map(|b| b.as_ref()));
        }
        Expr::Struct { fields, .. } => out.extend(fields.iter().map(|f| &f.expr)),
        Expr::Tuple(items)
        | Expr::Array {
            elements: items, ..
        } => out.extend(items.iter()),
        Expr::Subscript { expr, index, .. } => {
            out.push(expr);
            out.push(index);
        }
        Expr::Function(func) => {
            for a in &func.args {
                if let FunctionArg::Expr(x) = a {
                    out.push(x);
                }
            }
            if let Some(h) = &func.having {
                out.push(&h.expr);
            }
            out.extend(func.order_by.iter().map(|o| &o.expr));
            if let Some(l) = &func.limit {
                out.push(l);
            }
            if let Some(WindowType::Spec(spec)) = &func.over {
                out.extend(spec.partition_by.iter());
                out.extend(spec.order_by.iter().map(|o| &o.expr));
            }
        }
        Expr::ScalarWith { bindings, body } => {
            out.extend(bindings.iter().map(|(_, x)| x));
            out.push(body);
        }
        Expr::Lambda { body, .. } => out.push(body),
    }
    out
}

/// The text of a short-circuit-free expression that can never raise an error: column references,
/// literals, parameters and their comparisons and logical combinations.
pub fn cannot_fail(e: &Expr) -> bool {
    match e.unnested() {
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Parameter(_) => true,
        // INTERVAL can wrap an arbitrary expression (e.g. 1/0) or fail text/range parsing.
        Expr::Literal(Literal::Interval(_)) => false,
        Expr::Literal(_) => true,
        Expr::IsNull { expr, .. } | Expr::IsBool { expr, .. } => cannot_fail(expr),
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => cannot_fail(expr),
        Expr::BinaryOp { left, op, right } => {
            matches!(
                op,
                BinaryOperator::And
                    | BinaryOperator::Or
                    | BinaryOperator::Eq
                    | BinaryOperator::NotEq
                    | BinaryOperator::Lt
                    | BinaryOperator::LtEq
                    | BinaryOperator::Gt
                    | BinaryOperator::GtEq
                    | BinaryOperator::Concat
            ) && cannot_fail(left)
                && cannot_fail(right)
        }
        Expr::IsDistinctFrom { left, right, .. } => cannot_fail(left) && cannot_fail(right),
        Expr::InList { expr, list, .. } => cannot_fail(expr) && list.iter().all(cannot_fail),
        Expr::Function(f) => {
            let name = f.upper_name();
            matches!(name.as_str(), "COALESCE" | "IFNULL" | "COUNT" | "COUNTIF")
                && f.over.is_none()
                && f.having.is_none()
                && f.order_by.is_empty()
                && f.limit.is_none()
                && f.args.iter().all(|a| match a {
                    FunctionArg::Expr(x) => cannot_fail(x),
                    FunctionArg::Wildcard => true,
                    _ => false,
                })
        }
        _ => false,
    }
}

/// `(first part, rest)` of a column reference: `t.a` -> `("t", ["a"])`, `a` -> `("a", [])`.
pub fn column_parts(e: &Expr) -> Option<Vec<String>> {
    match e {
        Expr::Identifier(i) => Some(vec![i.value.clone()]),
        Expr::CompoundIdentifier(parts) => Some(parts.iter().map(|p| p.value.clone()).collect()),
        _ => None,
    }
}

/// Every table a query reads (CTE names excluded), as lower-case keys.
pub fn table_keys(query: &Query) -> Vec<String> {
    query
        .referenced_tables()
        .iter()
        .map(TableName::key)
        .collect()
}

/// Deduplicate preserving order.
pub fn dedup<T: PartialEq + Clone>(items: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut out: Vec<T> = Vec::new();
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

/// sha256 hex of a text (fingerprints of canonical forms).
pub fn fingerprint(text: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(text.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kumosql_sql::parse_expr;

    #[test]
    fn conjuncts_through_parentheses() {
        let e = parse_expr("(a = 1 AND (b = 2)) AND c").unwrap();
        let parts: Vec<String> = split_conjuncts(&e).iter().map(sql).collect();
        assert_eq!(parts, vec!["a = 1", "b = 2", "c"]);
    }

    #[test]
    fn aggregate_detection_skips_subqueries_and_windows() {
        assert!(contains_aggregate(&parse_expr("SUM(a) + 1").unwrap()));
        assert!(!contains_aggregate(&parse_expr("SUM(a) OVER ()").unwrap()));
        assert!(!contains_aggregate(
            &parse_expr("(SELECT MAX(x) FROM t)").unwrap()
        ));
        assert!(contains_window(
            &parse_expr("ROW_NUMBER() OVER (ORDER BY a)").unwrap()
        ));
        assert!(contains_subquery(
            &parse_expr("a IN (SELECT b FROM u)").unwrap()
        ));
    }

    #[test]
    fn safe_expressions() {
        assert!(cannot_fail(&parse_expr("a = 1 AND b IS NULL").unwrap()));
        assert!(!cannot_fail(&parse_expr("a / b").unwrap()));
        assert!(!cannot_fail(&parse_expr("INTERVAL (1 / 0) DAY").unwrap()));
        assert!(!cannot_fail(&parse_expr("INTERVAL a DAY").unwrap()));
        assert!(!cannot_fail(
            &parse_expr("COUNT(a HAVING MAX (1 / 0))").unwrap()
        ));
        assert!(!cannot_fail(
            &parse_expr("COUNT(a ORDER BY (1 / 0))").unwrap()
        ));
        assert!(cannot_fail(&parse_expr("COUNT(a)").unwrap()));
    }

    #[test]
    fn constant_intervals_and_quoted_paths() {
        assert!(!is_constant(&parse_expr("INTERVAL a DAY").unwrap()));
        assert!(is_constant(&parse_expr("INTERVAL 1 DAY").unwrap()));
        assert_eq!(quote_path("p.d.t"), "`p.d.t`");
        assert_eq!(quote_path("p.d.t\\y"), "`p.d.t\\\\y`");
        assert_eq!(quote_path("`p.d.t\nname`"), "`p.d.t\\nname`");
        assert_eq!(quote_path("`p.d.t\rname`"), "`p.d.t\\rname`");
    }
}

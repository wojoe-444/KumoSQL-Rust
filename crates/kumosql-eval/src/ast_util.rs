//! Walking `kumosql-sql` expressions at one query level: direct children, column paths, aggregate and window calls.

use kumosql_sql::{
    walk_query, Expr, FrameBound, Function, FunctionArg, LikePatterns, Literal, OrderByExpr, Query,
    TableFactor, Visitor, WindowSpec, WindowType,
};

/// The identity of an AST node during one compilation (its address).
pub(crate) fn addr(e: &Expr) -> usize {
    e as *const Expr as usize
}

/// `a.b.c` as names, for an identifier chain or a field access on one; `None` for anything else.
pub(crate) fn path_parts(e: &Expr) -> Option<Vec<String>> {
    match e {
        Expr::Identifier(i) => Some(vec![i.value.clone()]),
        Expr::CompoundIdentifier(parts) => Some(parts.iter().map(|p| p.value.clone()).collect()),
        Expr::FieldAccess { expr, field } => {
            let mut left = path_parts(expr)?;
            left.push(field.value.clone());
            Some(left)
        }
        _ => None,
    }
}

/// Names BigQuery calls aggregate functions (when written without `OVER`).
pub(crate) const AGGREGATES: &[&str] = &[
    "COUNT",
    "COUNTIF",
    "COUNT_IF",
    "SUM",
    "AVG",
    "MIN",
    "MAX",
    "ANY_VALUE",
    "ARRAY_AGG",
    "STRING_AGG",
    "ARRAY_CONCAT_AGG",
    "LOGICAL_AND",
    "LOGICAL_OR",
    "BIT_AND",
    "BIT_OR",
    "BIT_XOR",
    "STDDEV",
    "STDDEV_POP",
    "STDDEV_SAMP",
    "VARIANCE",
    "VAR_POP",
    "VAR_SAMP",
    "CORR",
    "COVAR_POP",
    "COVAR_SAMP",
    "APPROX_COUNT_DISTINCT",
    "APPROX_QUANTILES",
    "APPROX_TOP_COUNT",
    "APPROX_TOP_SUM",
    "MAX_BY",
    "MIN_BY",
    "ST_UNION_AGG",
    "ST_EXTENT",
    "ST_CENTROID_AGG",
    "ARRAY_UNION_AGG",
    "JSON_AGG",
    "HLL_COUNT.INIT",
    "HLL_COUNT.MERGE",
    "HLL_COUNT.MERGE_PARTIAL",
    "AVG_DISTINCT",
];

/// The upper-cased name without a `SAFE.` prefix, and whether it had one.
pub(crate) fn function_name(f: &Function) -> (String, bool) {
    let parts: Vec<String> = f
        .name
        .0
        .iter()
        .map(|p| p.value.to_ascii_uppercase())
        .collect();
    if parts.len() >= 2 && parts[0] == "SAFE" {
        return (parts[1..].join("."), true);
    }
    (parts.join("."), false)
}

pub(crate) fn is_aggregate_call(f: &Function) -> bool {
    if f.over.is_some() {
        return false;
    }
    let (name, _) = function_name(f);
    AGGREGATES.contains(&name.as_str())
}

pub(crate) fn is_window_call(f: &Function) -> bool {
    f.over.is_some()
}

fn spec_exprs<'a>(spec: &'a WindowSpec, out: &mut Vec<&'a Expr>) {
    out.extend(spec.partition_by.iter());
    out.extend(spec.order_by.iter().map(|o| &o.expr));
    if let Some(frame) = &spec.frame {
        for b in std::iter::once(&frame.start).chain(frame.end.iter()) {
            if let FrameBound::Preceding(e) | FrameBound::Following(e) = b {
                out.push(e);
            }
        }
    }
}

/// The direct expression children of a node at the same query level (subqueries are not entered).
pub(crate) fn children(e: &Expr) -> Vec<&Expr> {
    let mut out: Vec<&Expr> = Vec::new();
    match e {
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Parameter(_) | Expr::Default => {}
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
                LikePatterns::List(l) => out.extend(l.iter()),
                LikePatterns::Unnest(a) => out.push(a),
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
            if let Some(e) = else_result {
                out.push(e);
            }
        }
        Expr::Cast {
            expr,
            format,
            time_zone,
            ..
        } => {
            out.push(expr);
            if let Some(f) = format {
                out.push(f);
            }
            if let Some(t) = time_zone {
                out.push(t);
            }
        }
        Expr::Extract {
            part,
            expr,
            time_zone,
        } => {
            out.push(part);
            out.push(expr);
            if let Some(t) = time_zone {
                out.push(t);
            }
        }
        Expr::Struct { fields, .. } => out.extend(fields.iter().map(|f| &f.expr)),
        Expr::Tuple(items) => out.extend(items.iter()),
        Expr::Array { elements, .. } => out.extend(elements.iter()),
        Expr::ArraySubquery(_) | Expr::Subquery(_) | Expr::Exists(_) => {}
        Expr::Subscript { expr, index, .. } => {
            out.push(expr);
            out.push(index);
        }
        Expr::Function(f) => function_children(f, &mut out),
        Expr::ScalarWith { bindings, body } => {
            out.extend(bindings.iter().map(|(_, e)| e));
            out.push(body);
        }
        Expr::Lambda { body, .. } => out.push(body),
    }
    out
}

pub(crate) fn function_children<'a>(f: &'a Function, out: &mut Vec<&'a Expr>) {
    for a in &f.args {
        if let FunctionArg::Expr(e) = a {
            out.push(e);
        }
    }
    if let Some(h) = &f.having {
        out.push(&h.expr);
    }
    out.extend(f.order_by.iter().map(|o| &o.expr));
    if let Some(l) = &f.limit {
        out.push(l);
    }
    if let Some(WindowType::Spec(spec)) = &f.over {
        spec_exprs(spec, out);
    }
}

/// Mutable direct children (same level as [`children`]).
pub(crate) fn children_mut(e: &mut Expr) -> Vec<&mut Expr> {
    let mut out: Vec<&mut Expr> = Vec::new();
    match e {
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Parameter(_) | Expr::Default => {}
        Expr::Literal(Literal::Interval(i)) => out.push(&mut i.value),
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
            out.extend(list.iter_mut());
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
                LikePatterns::List(l) => out.extend(l.iter_mut()),
                LikePatterns::Unnest(a) => out.push(a),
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
                out.push(&mut b.condition);
                out.push(&mut b.result);
            }
            if let Some(e) = else_result {
                out.push(e);
            }
        }
        Expr::Cast {
            expr,
            format,
            time_zone,
            ..
        } => {
            out.push(expr);
            if let Some(f) = format {
                out.push(f);
            }
            if let Some(t) = time_zone {
                out.push(t);
            }
        }
        Expr::Extract {
            part,
            expr,
            time_zone,
        } => {
            out.push(part);
            out.push(expr);
            if let Some(t) = time_zone {
                out.push(t);
            }
        }
        Expr::Struct { fields, .. } => out.extend(fields.iter_mut().map(|f| &mut f.expr)),
        Expr::Tuple(items) => out.extend(items.iter_mut()),
        Expr::Array { elements, .. } => out.extend(elements.iter_mut()),
        Expr::ArraySubquery(_) | Expr::Subquery(_) | Expr::Exists(_) => {}
        Expr::Subscript { expr, index, .. } => {
            out.push(expr);
            out.push(index);
        }
        Expr::Function(f) => {
            for a in f.args.iter_mut() {
                if let FunctionArg::Expr(e) = a {
                    out.push(e);
                }
            }
            if let Some(h) = &mut f.having {
                out.push(&mut h.expr);
            }
            out.extend(f.order_by.iter_mut().map(|o: &mut OrderByExpr| &mut o.expr));
            if let Some(l) = &mut f.limit {
                out.push(l);
            }
            if let Some(WindowType::Spec(spec)) = &mut f.over {
                out.extend(spec.partition_by.iter_mut());
                out.extend(spec.order_by.iter_mut().map(|o| &mut o.expr));
            }
        }
        Expr::ScalarWith { bindings, body } => {
            out.extend(bindings.iter_mut().map(|(_, e)| e));
            out.push(body);
        }
        Expr::Lambda { body, .. } => out.push(body),
    }
    out
}

/// Whether a node is (or wraps) a query: its children are another query level.
pub(crate) fn has_query(e: &Expr) -> bool {
    matches!(
        e,
        Expr::Subquery(_) | Expr::Exists(_) | Expr::ArraySubquery(_) | Expr::InSubquery { .. }
    ) || matches!(
        e,
        Expr::LikeQuantified {
            patterns: LikePatterns::Subquery(_),
            ..
        }
    )
}

/// The aggregate and window calls of this query level, in order (an aggregate inside a window function's arguments
/// or specification is found; nothing inside a subquery is).
pub(crate) fn collect<'a>(e: &'a Expr, aggs: &mut Vec<&'a Expr>, wins: &mut Vec<&'a Expr>) {
    match e {
        Expr::Subquery(_) | Expr::Exists(_) | Expr::ArraySubquery(_) => {}
        Expr::Function(f) if is_window_call(f) => {
            wins.push(e);
            let mut kids = Vec::new();
            function_children(f, &mut kids);
            for k in kids {
                collect(k, aggs, wins);
            }
        }
        Expr::Function(f) if is_aggregate_call(f) => aggs.push(e),
        other => {
            for c in children(other) {
                collect(c, aggs, wins);
            }
        }
    }
}

pub(crate) fn contains_aggregate(e: &Expr) -> bool {
    let (mut a, mut w) = (Vec::new(), Vec::new());
    collect(e, &mut a, &mut w);
    !a.is_empty()
}

pub(crate) fn contains_window(e: &Expr) -> bool {
    let (mut a, mut w) = (Vec::new(), Vec::new());
    collect(e, &mut a, &mut w);
    !w.is_empty()
}

/// Whether any column reference (outside subqueries) occurs.
pub(crate) fn has_column(e: &Expr) -> bool {
    if path_parts(e).is_some() {
        return true;
    }
    children(e).into_iter().any(has_column)
}

/// Apply `f` top-down at this query level; a node `f` replaces is not entered.
pub(crate) fn transform_level(e: &mut Expr, f: &mut dyn FnMut(&mut Expr) -> bool) {
    if f(e) {
        return;
    }
    for c in children_mut(e) {
        transform_level(c, f);
    }
}

/// Whether a query reads a table of this unqualified name anywhere inside.
pub(crate) fn references_table(q: &Query, name: &str) -> bool {
    struct Finder<'n> {
        name: &'n str,
        found: bool,
    }
    impl Visitor for Finder<'_> {
        fn visit_table_factor(&mut self, factor: &TableFactor) {
            if let TableFactor::Table { name, .. } = factor {
                let parts = name.parts();
                if parts.len() == 1 && parts[0].eq_ignore_ascii_case(self.name) {
                    self.found = true;
                }
            }
        }
    }
    let mut finder = Finder { name, found: false };
    walk_query(q, &mut finder);
    finder.found
}

/// Volatile calls never match each other in GROUP BY.
pub(crate) fn is_volatile(e: &Expr) -> bool {
    match e {
        Expr::Function(f) => {
            let (name, _) = function_name(f);
            matches!(
                name.as_str(),
                "RAND"
                    | "GENERATE_UUID"
                    | "CURRENT_TIMESTAMP"
                    | "CURRENT_DATE"
                    | "CURRENT_DATETIME"
                    | "CURRENT_TIME"
            )
        }
        _ => false,
    }
}

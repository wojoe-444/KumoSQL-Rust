//! Shared helpers over the `kumosql-sql` syntax tree: normalized printing, canonical operand
//! order, conjunct splitting, column references, aggregate and window detection, and a
//! placeholder mechanism that lets a meaning string ("col:d.orders.amount") stand inside an
//! expression and print as itself.

use std::collections::BTreeSet;
use std::sync::OnceLock;

use kumosql_sql::ast::*;
use kumosql_sql::printer::{expr_to_sql, query_to_sql_compact};
use regex::Regex;
use sha2::{Digest, Sha256};

/// The first 16 hex characters of the SHA-256 of `text`: a short stable digest.
pub fn digest16(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))[..16].to_string()
}

/// A digest of `text` with `len` hex characters (at most 64).
pub fn digest(text: &str, len: usize) -> String {
    let full = hex::encode(Sha256::digest(text.as_bytes()));
    full[..len.min(full.len())].to_string()
}

/// Date parts that GoogleSQL spells as bare words inside function calls.
pub const DATE_PARTS: [&str; 21] = [
    "MICROSECOND",
    "MILLISECOND",
    "NANOSECOND",
    "SECOND",
    "MINUTE",
    "HOUR",
    "DAY",
    "DAYOFWEEK",
    "DAYOFYEAR",
    "WEEK",
    "ISOWEEK",
    "MONTH",
    "QUARTER",
    "YEAR",
    "ISOYEAR",
    "DATE",
    "TIME",
    "DATETIME",
    "DECADE",
    "CENTURY",
    "MILLENNIUM",
];

/// The argument position of the date part of a function, when it has one.
pub fn date_part_position(upper_name: &str) -> Option<usize> {
    Some(match upper_name {
        "DATE_TRUNC" | "DATETIME_TRUNC" | "TIMESTAMP_TRUNC" | "TIME_TRUNC" | "LAST_DAY" => 1,
        "DATE_DIFF" | "DATETIME_DIFF" | "TIMESTAMP_DIFF" | "TIME_DIFF" => 2,
        _ => return None,
    })
}

/// Whether `e` is a date-part word (`MONTH`, `WEEK(MONDAY)`).
pub fn is_date_part(e: &Expr) -> bool {
    match e {
        Expr::Identifier(i) => DATE_PARTS.contains(&i.value.to_ascii_uppercase().as_str()),
        Expr::Function(f) => matches!(f.upper_name().as_str(), "WEEK" | "ISOWEEK"),
        _ => false,
    }
}

/// Aggregates (BigQuery's built-in aggregate functions).
pub const AGGREGATES: &[&str] = &[
    "ANY_VALUE",
    "APPROX_COUNT_DISTINCT",
    "APPROX_QUANTILES",
    "APPROX_TOP_COUNT",
    "APPROX_TOP_SUM",
    "ARRAY_AGG",
    "ARRAY_CONCAT_AGG",
    "AVG",
    "BIT_AND",
    "BIT_OR",
    "BIT_XOR",
    "CORR",
    "COUNT",
    "COUNTIF",
    "COVAR_POP",
    "COVAR_SAMP",
    "GROUPING",
    "HLL_COUNT.INIT",
    "HLL_COUNT.MERGE",
    "HLL_COUNT.MERGE_PARTIAL",
    "LOGICAL_AND",
    "LOGICAL_OR",
    "MAX",
    "MAX_BY",
    "MIN",
    "MIN_BY",
    "STDDEV",
    "STDDEV_POP",
    "STDDEV_SAMP",
    "STRING_AGG",
    "SUM",
    "VARIANCE",
    "VAR_POP",
    "VAR_SAMP",
];

/// The function name without a `SAFE.` prefix, upper case.
pub fn base_function_name(f: &Function) -> String {
    let upper = f.upper_name();
    upper
        .strip_prefix("SAFE.")
        .map(str::to_string)
        .unwrap_or(upper)
}

/// Whether a call is an aggregate (and not a window call).
pub fn is_aggregate_call(f: &Function) -> bool {
    f.over.is_none() && AGGREGATES.contains(&base_function_name(f).as_str())
}

/// Whether a call is a window call (`... OVER (...)`).
pub fn is_window_call(f: &Function) -> bool {
    f.over.is_some()
}

/// Whether an expression holds an aggregate call, outside window calls and subqueries.
pub fn has_aggregate(e: &Expr) -> bool {
    match e {
        Expr::Function(f) if f.over.is_some() => false,
        Expr::Function(f) if is_aggregate_call(f) => true,
        _ => children(e).into_iter().any(has_aggregate),
    }
}

/// Whether an expression holds a window call outside subqueries.
pub fn has_window(e: &Expr) -> bool {
    match e {
        Expr::Function(f) if f.over.is_some() => true,
        _ => children(e).into_iter().any(has_window),
    }
}

/// Whether an expression holds a subquery of any kind.
pub fn has_subquery(e: &Expr) -> bool {
    kumosql_prover::util::contains_subquery(e)
}

/// The direct sub-expressions of an expression (subquery bodies excluded).
pub fn children(e: &Expr) -> Vec<&Expr> {
    kumosql_prover::util::children(e)
}

/// Mutable direct sub-expressions of an expression (subquery bodies excluded), in the same
/// order as [`children`].
pub fn children_mut(e: &mut Expr) -> Vec<&mut Expr> {
    let mut out: Vec<&mut Expr> = Vec::new();
    match e {
        Expr::Identifier(_)
        | Expr::CompoundIdentifier(_)
        | Expr::Parameter(_)
        | Expr::Default
        | Expr::Subquery(_)
        | Expr::Exists(_)
        | Expr::ArraySubquery(_) => {}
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
                LikePatterns::List(list) => out.extend(list.iter_mut()),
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
                out.push(&mut b.condition);
                out.push(&mut b.result);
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
            out.extend(format.iter_mut().map(|b| b.as_mut()));
            out.extend(time_zone.iter_mut().map(|b| b.as_mut()));
        }
        Expr::Extract {
            part,
            expr,
            time_zone,
        } => {
            out.push(part);
            out.push(expr);
            out.extend(time_zone.iter_mut().map(|b| b.as_mut()));
        }
        Expr::Struct { fields, .. } => out.extend(fields.iter_mut().map(|f| &mut f.expr)),
        Expr::Tuple(items)
        | Expr::Array {
            elements: items, ..
        } => out.extend(items.iter_mut()),
        Expr::Subscript { expr, index, .. } => {
            out.push(expr);
            out.push(index);
        }
        Expr::Function(func) => {
            let func = func.as_mut();
            for a in &mut func.args {
                if let FunctionArg::Expr(x) = a {
                    out.push(x);
                }
            }
            if let Some(h) = &mut func.having {
                out.push(&mut h.expr);
            }
            out.extend(func.order_by.iter_mut().map(|o| &mut o.expr));
            if let Some(l) = &mut func.limit {
                out.push(l);
            }
            if let Some(WindowType::Spec(spec)) = &mut func.over {
                out.extend(spec.partition_by.iter_mut());
                out.extend(spec.order_by.iter_mut().map(|o| &mut o.expr));
            }
        }
        Expr::ScalarWith { bindings, body } => {
            out.extend(bindings.iter_mut().map(|(_, x)| x));
            out.push(body);
        }
        Expr::Lambda { body, .. } => out.push(body),
    }
    out
}

/// Every node of an expression, pre-order, not entering subqueries.
pub fn walk<'e>(e: &'e Expr, f: &mut dyn FnMut(&'e Expr)) {
    f(e);
    for child in children(e) {
        walk(child, f);
    }
}

/// Number of nodes of an expression (not entering subqueries).
pub fn node_count(e: &Expr) -> usize {
    1 + children(e).into_iter().map(node_count).sum::<usize>()
}

/// Apply `f` top-down; when it returns `true` the node was replaced and is not descended into.
pub fn transform_top_down(e: &mut Expr, f: &mut dyn FnMut(&mut Expr) -> bool) {
    if f(e) {
        return;
    }
    for child in children_mut(e) {
        transform_top_down(child, f);
    }
}

/// Apply `f` bottom-up (children first).
pub fn transform_bottom_up(e: &mut Expr, f: &mut dyn FnMut(&mut Expr)) {
    for child in children_mut(e) {
        transform_bottom_up(child, f);
    }
    f(e);
}

/// Strip wrapping parentheses.
pub fn unparen(e: &Expr) -> &Expr {
    e.unnested()
}

/// The conjuncts of a condition, through parentheses.
pub fn split_and(e: &Expr) -> Vec<&Expr> {
    let e = e.unnested();
    if let Expr::BinaryOp {
        left,
        op: BinaryOperator::And,
        right,
    } = e
    {
        let mut out = split_and(left);
        out.extend(split_and(right));
        return out;
    }
    vec![e]
}

/// The conjuncts of an optional condition.
pub fn split_and_opt(e: Option<&Expr>) -> Vec<&Expr> {
    e.map(split_and).unwrap_or_default()
}

/// `a AND b AND ...` (left-deep), `None` for no items.
pub fn and_all(items: Vec<Expr>) -> Option<Expr> {
    let mut iter = items.into_iter();
    let first = iter.next()?;
    Some(iter.fold(first, |acc, item| {
        Expr::binary(acc, BinaryOperator::And, item)
    }))
}

/// The name parts of a column reference: `a`, `t.a`, `t.s.f`, and `(t.s).f` field accesses on
/// a column. `None` for anything else.
pub fn column_parts(e: &Expr) -> Option<Vec<String>> {
    match e {
        Expr::Identifier(i) => Some(vec![i.value.clone()]),
        Expr::CompoundIdentifier(parts) => Some(parts.iter().map(|p| p.value.clone()).collect()),
        Expr::FieldAccess { expr, field } => {
            let mut parts = column_parts(expr.unnested())?;
            parts.push(field.value.clone());
            Some(parts)
        }
        _ => None,
    }
}

/// `(qualifier, name)` of a plain column: `a` -> `("", "a")`, `t.a` -> `("t", "a")`.
/// Longer paths return the last two parts.
pub fn column_qualifier_and_name(e: &Expr) -> Option<(String, String)> {
    let parts = column_parts(e)?;
    match parts.len() {
        0 => None,
        1 => Some((String::new(), parts[0].clone())),
        n => Some((parts[n - 2].clone(), parts[n - 1].clone())),
    }
}

/// Whether `e` is a column reference (an identifier or a path of identifiers).
pub fn is_column(e: &Expr) -> bool {
    matches!(e, Expr::Identifier(_) | Expr::CompoundIdentifier(_))
}

/// Visit every column reference of an expression (not entering subqueries), skipping date-part
/// words in date functions and `EXTRACT` parts. A field access on a column is one column.
pub fn visit_columns<'e>(e: &'e Expr, f: &mut dyn FnMut(&'e Expr)) {
    match e {
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => f(e),
        Expr::FieldAccess { expr, .. } if column_parts(expr.unnested()).is_some() => f(e),
        Expr::Extract {
            expr, time_zone, ..
        } => {
            visit_columns(expr, f);
            if let Some(tz) = time_zone {
                visit_columns(tz, f);
            }
        }
        Expr::Function(func) => {
            let position = date_part_position(&func.upper_name());
            for (i, arg) in func.args.iter().enumerate() {
                if let FunctionArg::Expr(x) = arg {
                    if Some(i) == position && is_date_part(x) {
                        continue;
                    }
                    visit_columns(x, f);
                }
            }
            if let Some(h) = &func.having {
                visit_columns(&h.expr, f);
            }
            for o in &func.order_by {
                visit_columns(&o.expr, f);
            }
            if let Some(l) = &func.limit {
                visit_columns(l, f);
            }
            if let Some(WindowType::Spec(spec)) = &func.over {
                for p in &spec.partition_by {
                    visit_columns(p, f);
                }
                for o in &spec.order_by {
                    visit_columns(&o.expr, f);
                }
            }
        }
        other => {
            for child in children(other) {
                visit_columns(child, f);
            }
        }
    }
}

/// Every column reference of an expression (see [`visit_columns`]).
pub fn columns_of(e: &Expr) -> Vec<&Expr> {
    let mut out = Vec::new();
    visit_columns(e, &mut |c| out.push(c));
    out
}

/// Replace every column reference (see [`visit_columns`]) by what `f` returns, stopping at the
/// first error.
pub fn replace_columns<E>(
    e: &mut Expr,
    f: &mut dyn FnMut(&Expr) -> Result<Expr, E>,
) -> Result<(), E> {
    match e {
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
            *e = f(e)?;
            Ok(())
        }
        Expr::FieldAccess { expr, .. } if column_parts(expr.unnested()).is_some() => {
            *e = f(e)?;
            Ok(())
        }
        Expr::Extract {
            expr, time_zone, ..
        } => {
            replace_columns(expr, f)?;
            if let Some(tz) = time_zone {
                replace_columns(tz, f)?;
            }
            Ok(())
        }
        Expr::Function(func) => {
            let position = date_part_position(&func.upper_name());
            let func = func.as_mut();
            for (i, arg) in func.args.iter_mut().enumerate() {
                if let FunctionArg::Expr(x) = arg {
                    if Some(i) == position && is_date_part(x) {
                        continue;
                    }
                    replace_columns(x, f)?;
                }
            }
            if let Some(h) = &mut func.having {
                replace_columns(&mut h.expr, f)?;
            }
            for o in &mut func.order_by {
                replace_columns(&mut o.expr, f)?;
            }
            if let Some(l) = &mut func.limit {
                replace_columns(l, f)?;
            }
            if let Some(WindowType::Spec(spec)) = &mut func.over {
                for p in &mut spec.partition_by {
                    replace_columns(p, f)?;
                }
                for o in &mut spec.order_by {
                    replace_columns(&mut o.expr, f)?;
                }
            }
            Ok(())
        }
        other => {
            for child in children_mut(other) {
                replace_columns(child, f)?;
            }
            Ok(())
        }
    }
}

/// Upper-case every function name of an expression (in place).
pub fn upper_functions(e: &mut Expr) {
    transform_bottom_up(e, &mut |x| match x {
        Expr::Function(f) => {
            for part in &mut f.name.0 {
                if !part.quoted {
                    part.value = part.value.to_ascii_uppercase();
                }
            }
            // A date part is a keyword, not a column: `DATE_TRUNC(d, month)` reads `MONTH`.
            if let Some(position) = date_part_position(&f.upper_name()) {
                if let Some(FunctionArg::Expr(Expr::Identifier(i))) = f.args.get_mut(position) {
                    if DATE_PARTS.contains(&i.value.to_ascii_uppercase().as_str()) && !i.quoted {
                        i.value = i.value.to_ascii_uppercase();
                    }
                }
            }
        }
        Expr::Extract { part, .. } => {
            if let Expr::Identifier(i) = part.as_mut() {
                if !i.quoted {
                    i.value = i.value.to_ascii_uppercase();
                }
            }
        }
        _ => {}
    });
}

/// One-line SQL with function names upper-cased.
pub fn normalized_sql(e: &Expr) -> String {
    let mut copy = e.clone();
    upper_functions(&mut copy);
    expr_to_sql(&copy)
}

/// One-line SQL of a query with function names upper-cased and unquoted identifiers lower-cased
/// (except table names, which keep their case).
pub fn plain_query_sql(q: &Query) -> String {
    let mut copy = q.clone();
    kumosql_sql::ast::walk_query_exprs_mut(&mut copy, &mut |x| {
        normalize_identifiers(x);
    });
    query_to_sql_compact(&copy)
}

fn normalize_identifiers(x: &mut Expr) {
    match x {
        Expr::Identifier(i) if !i.quoted => i.value = i.value.to_lowercase(),
        Expr::CompoundIdentifier(parts) => {
            for p in parts.iter_mut().filter(|p| !p.quoted) {
                p.value = p.value.to_lowercase();
            }
        }
        Expr::FieldAccess { field, .. } if !field.quoted => {
            field.value = field.value.to_lowercase()
        }
        Expr::Function(f) => {
            for part in &mut f.name.0 {
                if !part.quoted {
                    part.value = part.value.to_ascii_uppercase();
                }
            }
        }
        _ => {}
    }
}

// --------------------------------------------------------------------- placeholders

static VAR_TOKEN: OnceLock<Regex> = OnceLock::new();

fn var_token() -> &'static Regex {
    VAR_TOKEN.get_or_init(|| Regex::new(r"__kumo_v(\d+)__").expect("valid regex"))
}

/// Raw texts standing inside expressions as placeholder identifiers.
#[derive(Debug, Default, Clone)]
pub struct Vars {
    texts: Vec<String>,
}

impl Vars {
    pub fn new() -> Self {
        Vars::default()
    }

    /// A placeholder expression that prints as `text`.
    pub fn var(&mut self, text: impl Into<String>) -> Expr {
        let index = self.texts.len();
        self.texts.push(text.into());
        Expr::Identifier(Ident::new(format!("__kumo_v{index}__")))
    }

    /// The text a placeholder stands for.
    pub fn text_of(&self, e: &Expr) -> Option<&str> {
        if let Expr::Identifier(i) = e {
            let caps = var_token().captures(&i.value)?;
            if caps.get(0)?.as_str() != i.value {
                return None;
            }
            let index: usize = caps[1].parse().ok()?;
            return self.texts.get(index).map(String::as_str);
        }
        None
    }

    /// Replace placeholder tokens in printed text.
    pub fn substitute(&self, text: &str) -> String {
        var_token()
            .replace_all(text, |caps: &regex::Captures| {
                let index: usize = caps[1].parse().unwrap_or(usize::MAX);
                self.texts.get(index).cloned().unwrap_or_default()
            })
            .into_owned()
    }

    /// Normalized one-line SQL with placeholders replaced.
    pub fn render(&self, e: &Expr) -> String {
        self.substitute(&normalized_sql(e))
    }

    /// The canonical text of an expression: operands of `=`/`!=`, `AND`/`OR` chains and `IN`
    /// lists in text order, `<`/`<=` written as `>`/`>=`. Iterated to a fixed point.
    pub fn canon_sql(&self, e: &Expr) -> String {
        let mut current = e.clone();
        upper_functions(&mut current);
        let mut text = self.substitute(&expr_to_sql(&current));
        for _ in 0..6 {
            transform_bottom_up(&mut current, &mut |x| canon_pass(x, self));
            let again = self.substitute(&expr_to_sql(&current));
            if again == text {
                break;
            }
            text = again;
        }
        text
    }
}

/// One bottom-up step of [`Vars::canon_sql`]: order `=`/`!=` operands (constants last), flip `<`/`<=`, sort `AND`/`OR` chains and `IN` lists.
pub fn canon_pass(node: &mut Expr, vars: &Vars) {
    let key = |e: &Expr| vars.substitute(&expr_to_sql(e));
    match node {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq | BinaryOperator::NotEq,
            right,
        } => {
            if (kumosql_prover::util::is_constant(left), key(left))
                > (kumosql_prover::util::is_constant(right), key(right))
            {
                std::mem::swap(left, right);
            }
        }
        Expr::BinaryOp {
            left,
            op: op @ (BinaryOperator::Lt | BinaryOperator::LtEq),
            right,
        } => {
            std::mem::swap(left, right);
            *op = if *op == BinaryOperator::Lt {
                BinaryOperator::Gt
            } else {
                BinaryOperator::GtEq
            };
        }
        Expr::BinaryOp { op, .. } if matches!(op, BinaryOperator::And | BinaryOperator::Or) => {
            let kind = *op;
            let mut operands: Vec<Expr> = Vec::new();
            flatten(node, kind, &mut operands);
            let mut keyed: Vec<(String, Expr)> =
                operands.into_iter().map(|o| (key(&o), o)).collect();
            keyed.sort_by(|a, b| a.0.cmp(&b.0));
            let mut iter = keyed.into_iter().map(|(_, e)| e);
            if let Some(first) = iter.next() {
                *node = iter.fold(first, |acc, item| Expr::binary(acc, kind, item));
            }
        }
        Expr::InList { list, .. } => {
            list.sort_by_key(|a| key(a));
        }
        _ => {}
    }
}

fn flatten(e: &Expr, kind: BinaryOperator, out: &mut Vec<Expr>) {
    match e {
        Expr::BinaryOp { left, op, right } if *op == kind => {
            flatten(left, kind, out);
            flatten(right, kind, out);
        }
        other => out.push(other.clone()),
    }
}

/// The canonical text of an expression without placeholders.
pub fn canon_sql(e: &Expr) -> String {
    Vars::new().canon_sql(e)
}

// --------------------------------------------------------------------- queries

/// The output names of a `SELECT`'s items: alias or implicit name, `*` for stars, `""` for an
/// unnamed expression.
pub fn select_item_names(select: &Select) -> Vec<String> {
    select
        .projection
        .iter()
        .map(|item| {
            if item.is_star() {
                "*".to_string()
            } else {
                item.output_name().unwrap_or_default()
            }
        })
        .collect()
}

/// The first `SELECT` of a query body, through parentheses and set operations.
pub fn first_select(q: &Query) -> Option<&Select> {
    fn go(body: &SetExpr) -> Option<&Select> {
        match body {
            SetExpr::Select(s) => Some(s),
            SetExpr::Query(q) => first_select(q),
            SetExpr::SetOperation { left, .. } => go(left),
            SetExpr::From(_) => None,
        }
    }
    go(&q.body)
}

/// The single `SELECT` a query is, when it is just one (no set operation, no pipes).
pub fn single_select(q: &Query) -> Option<&Select> {
    if !q.pipes.is_empty() {
        return None;
    }
    match &q.body {
        SetExpr::Select(s) => Some(s),
        SetExpr::Query(inner) if q.with.is_none() && q.limit.is_none() && q.order_by.is_empty() => {
            single_select(inner)
        }
        _ => None,
    }
}

/// Where a select sits, for reports: `query`, `cte:<name>`, `subquery:<alias>` (or
/// `subquery:<anonymous>` for a scalar or `IN` subquery and a parenthesized branch),
/// `nested:union` / `nested:intersect` / `nested:except` for a branch of a set operation,
/// `nested:exists`, `nested:array`.
#[derive(Debug, Clone)]
pub struct SelectSite<'a> {
    pub select: &'a Select,
    pub location: String,
    /// Addresses of the enclosing selects, outermost first.
    pub ancestors: Vec<usize>,
    /// CTE names visible at the select (lower case).
    pub visible_ctes: BTreeSet<String>,
    /// The bodies of the visible CTEs, innermost definition winning (lower-case names).
    pub cte_bodies: std::collections::BTreeMap<String, &'a Query>,
    /// The `WITH` of the query whose body is exactly this select (sqlglot keeps it on the select).
    pub with: Option<&'a With>,
    /// The query whose body is exactly this select (its `ORDER BY` and `LIMIT`).
    pub query: Option<&'a Query>,
}

/// The address of a node, for identity maps.
pub fn addr<T>(x: &T) -> usize {
    x as *const T as usize
}

/// Every `SELECT` of a query with its location, its enclosing selects and the CTEs visible at
/// it. Pre-order: a select comes before the selects nested in it.
pub fn select_sites(q: &Query) -> Vec<SelectSite<'_>> {
    let mut out = Vec::new();
    let mut walker = SiteWalker {
        out: &mut out,
        stack: Vec::new(),
        ctes: Vec::new(),
    };
    walker.query(q, "query".to_string());
    out
}

struct SiteWalker<'a, 'o> {
    out: &'o mut Vec<SelectSite<'a>>,
    stack: Vec<usize>,
    ctes: Vec<Vec<(String, &'a Query)>>,
}

impl<'a, 'o> SiteWalker<'a, 'o> {
    fn visible(&self) -> BTreeSet<String> {
        self.ctes.iter().flatten().map(|(n, _)| n.clone()).collect()
    }

    fn bodies(&self) -> std::collections::BTreeMap<String, &'a Query> {
        let mut out = std::collections::BTreeMap::new();
        for scope in &self.ctes {
            for (n, q) in scope {
                out.insert(n.clone(), *q);
            }
        }
        out
    }

    fn query(&mut self, q: &'a Query, location: String) {
        let mut pushed = false;
        if let Some(with) = &q.with {
            self.ctes.push(
                with.ctes
                    .iter()
                    .map(|c| (c.name.value.to_lowercase(), c.query.as_ref()))
                    .collect(),
            );
            pushed = true;
            // sqlglot keeps the WITH on the select it precedes: its CTE bodies sit inside it.
            let owner = match &q.body {
                SetExpr::Select(s) if q.pipes.is_empty() => Some(addr(s.as_ref())),
                _ => None,
            };
            if let Some(owner) = owner {
                self.stack.push(owner);
            }
            for cte in &with.ctes {
                self.query(&cte.query, format!("cte:{}", cte.name.value));
            }
            if owner.is_some() {
                self.stack.pop();
            }
        }
        match &q.body {
            SetExpr::Select(s) if q.pipes.is_empty() => {
                self.select(s, location, q.with.as_ref(), Some(q));
            }
            body => self.set_expr(body, location),
        }
        for pipe in &q.pipes {
            self.pipe(pipe);
        }
        for o in &q.order_by {
            self.expr(&o.expr);
        }
        if pushed {
            self.ctes.pop();
        }
    }

    fn pipe(&mut self, pipe: &'a PipeOperator) {
        match pipe {
            PipeOperator::Where(e) => self.expr(e),
            PipeOperator::Join(j) => self.join(j),
            PipeOperator::SetOperation { queries, .. } => {
                for q in queries {
                    self.query(q, "nested:pipe".to_string());
                }
            }
            _ => {}
        }
    }

    fn set_expr(&mut self, body: &'a SetExpr, location: String) {
        match body {
            SetExpr::Select(s) => self.select(s, location, None, None),
            SetExpr::Query(q) => self.query(q, location),
            SetExpr::SetOperation {
                op, left, right, ..
            } => {
                let branch = format!("nested:{}", op.keyword().to_lowercase());
                for side in [left, right] {
                    match side.as_ref() {
                        SetExpr::Query(q) => self.query(q, "subquery:<anonymous>".to_string()),
                        other => self.set_expr(other, branch.clone()),
                    }
                }
            }
            SetExpr::From(items) => {
                for t in items {
                    self.table_with_joins(t);
                }
            }
        }
    }

    fn select(
        &mut self,
        s: &'a Select,
        location: String,
        with: Option<&'a With>,
        query: Option<&'a Query>,
    ) {
        self.out.push(SelectSite {
            select: s,
            location,
            ancestors: self.stack.clone(),
            visible_ctes: self.visible(),
            cte_bodies: self.bodies(),
            with,
            query,
        });
        self.stack.push(addr(s));
        for item in &s.projection {
            match item {
                SelectItem::Expr { expr, .. } => self.expr(expr),
                SelectItem::Wildcard(o) | SelectItem::QualifiedWildcard { options: o, .. } => {
                    for r in &o.replace {
                        self.expr(&r.expr);
                    }
                }
            }
        }
        for t in &s.from {
            self.table_with_joins(t);
        }
        for e in s
            .where_clause
            .iter()
            .chain(s.having.iter())
            .chain(s.qualify.iter())
        {
            self.expr(e);
        }
        if let Some(GroupBy::Items(items)) = &s.group_by {
            for item in items {
                self.group_item(item);
            }
        }
        self.stack.pop();
    }

    fn group_item(&mut self, item: &'a GroupByItem) {
        match item {
            GroupByItem::Expr(e) => self.expr(e),
            GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
                for e in es {
                    self.expr(e);
                }
            }
            GroupByItem::GroupingSets(items) => {
                for i in items {
                    self.group_item(i);
                }
            }
            GroupByItem::Empty => {}
        }
    }

    fn table_with_joins(&mut self, t: &'a TableWithJoins) {
        self.factor(&t.relation);
        for j in &t.joins {
            self.join(j);
        }
    }

    fn join(&mut self, j: &'a Join) {
        self.factor(&j.relation);
        if let JoinConstraint::On(e) = &j.constraint {
            self.expr(e);
        }
    }

    fn factor(&mut self, f: &'a TableFactor) {
        match f {
            TableFactor::Derived {
                subquery, alias, ..
            } => {
                let name = alias
                    .as_ref()
                    .map(|a| a.value.clone())
                    .unwrap_or_else(|| "<anonymous>".to_string());
                self.query(subquery, format!("subquery:{name}"));
            }
            TableFactor::NestedJoin { table, .. } => self.table_with_joins(table),
            TableFactor::Unnest { array, .. } => self.expr(array),
            TableFactor::Pivot { table, .. }
            | TableFactor::Unpivot { table, .. }
            | TableFactor::MatchRecognize { table, .. }
            | TableFactor::Align { table, .. } => self.factor(table),
            TableFactor::TableFunction { function, .. } => {
                for a in &function.args {
                    if let FunctionArg::Expr(e) = a {
                        self.expr(e);
                    }
                }
            }
            TableFactor::Table { .. } => {}
        }
    }

    fn expr(&mut self, e: &'a Expr) {
        match e {
            Expr::Subquery(q) => self.query(q, "subquery:<anonymous>".to_string()),
            Expr::Exists(q) => self.query(q, "nested:exists".to_string()),
            Expr::ArraySubquery(q) => self.query(q, "nested:array".to_string()),
            Expr::InSubquery { expr, subquery, .. } => {
                self.expr(expr);
                self.query(subquery, "subquery:<anonymous>".to_string());
            }
            Expr::LikeQuantified {
                expr,
                patterns: LikePatterns::Subquery(q),
                ..
            } => {
                self.expr(expr);
                self.query(q, "subquery:<anonymous>".to_string());
            }
            other => {
                for child in children(other) {
                    self.expr(child);
                }
            }
        }
    }
}

/// Number of syntax nodes of a select, counted the way sqlglot counts a tree: every expression
/// node, every table reference, join and clause.
pub fn select_node_count(s: &Select) -> usize {
    let mut n = 1;
    for item in &s.projection {
        n += 1;
        match item {
            SelectItem::Expr { expr, alias } => {
                n += query_expr_nodes(expr) + usize::from(alias.is_some());
            }
            SelectItem::Wildcard(o) | SelectItem::QualifiedWildcard { options: o, .. } => {
                n += o.except.len()
                    + o.replace
                        .iter()
                        .map(|r| query_expr_nodes(&r.expr) + 1)
                        .sum::<usize>();
            }
        }
    }
    for t in &s.from {
        n += 1 + twj_nodes(t);
    }
    for e in s
        .where_clause
        .iter()
        .chain(s.having.iter())
        .chain(s.qualify.iter())
    {
        n += 1 + query_expr_nodes(e);
    }
    match &s.group_by {
        Some(GroupBy::Items(items)) => {
            n += 1;
            for item in items {
                n += group_nodes(item);
            }
        }
        Some(GroupBy::All) => n += 1,
        None => {}
    }
    n
}

fn group_nodes(item: &GroupByItem) -> usize {
    match item {
        GroupByItem::Expr(e) => query_expr_nodes(e),
        GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
            1 + es.iter().map(query_expr_nodes).sum::<usize>()
        }
        GroupByItem::GroupingSets(items) => 1 + items.iter().map(group_nodes).sum::<usize>(),
        GroupByItem::Empty => 1,
    }
}

fn twj_nodes(t: &TableWithJoins) -> usize {
    let mut n = factor_nodes(&t.relation);
    for j in &t.joins {
        n += 1 + factor_nodes(&j.relation);
        match &j.constraint {
            JoinConstraint::On(e) => n += query_expr_nodes(e),
            JoinConstraint::Using(cols) => n += cols.len(),
            JoinConstraint::None => {}
        }
    }
    n
}

fn factor_nodes(f: &TableFactor) -> usize {
    match f {
        TableFactor::Table { name, alias, .. } => 1 + name.0.len() + usize::from(alias.is_some()),
        TableFactor::Derived {
            subquery, alias, ..
        } => 1 + query_nodes(subquery) + usize::from(alias.is_some()),
        TableFactor::Unnest { array, alias, .. } => {
            1 + query_expr_nodes(array) + usize::from(alias.is_some())
        }
        TableFactor::NestedJoin { table, .. } => 1 + twj_nodes(table),
        TableFactor::Pivot { table, .. }
        | TableFactor::Unpivot { table, .. }
        | TableFactor::MatchRecognize { table, .. }
        | TableFactor::Align { table, .. } => 2 + factor_nodes(table),
        TableFactor::TableFunction { function, .. } => {
            1 + function
                .args
                .iter()
                .map(|a| match a {
                    FunctionArg::Expr(e) => query_expr_nodes(e),
                    _ => 1,
                })
                .sum::<usize>()
        }
    }
}

/// Nodes of a whole query (CTEs and nested selects included).
pub fn query_nodes(q: &Query) -> usize {
    let mut n = 1;
    if let Some(with) = &q.with {
        for cte in &with.ctes {
            n += 2 + query_nodes(&cte.query);
        }
    }
    n += set_nodes(&q.body);
    n += q
        .order_by
        .iter()
        .map(|o| 1 + query_expr_nodes(&o.expr))
        .sum::<usize>();
    if let Some(l) = &q.limit {
        n += 1 + query_expr_nodes(&l.count);
    }
    n
}

fn set_nodes(body: &SetExpr) -> usize {
    match body {
        SetExpr::Select(s) => select_node_count(s),
        SetExpr::Query(q) => 1 + query_nodes(q),
        SetExpr::SetOperation { left, right, .. } => 1 + set_nodes(left) + set_nodes(right),
        SetExpr::From(items) => items.iter().map(twj_nodes).sum(),
    }
}

/// Nodes of an expression, subqueries included; a column path counts one node per part plus
/// the column, as sqlglot does.
pub fn query_expr_nodes(e: &Expr) -> usize {
    match e {
        Expr::Identifier(_) => 2,
        Expr::CompoundIdentifier(parts) => 1 + parts.len(),
        Expr::Subquery(q) | Expr::Exists(q) | Expr::ArraySubquery(q) => 1 + query_nodes(q),
        Expr::InSubquery { expr, subquery, .. } => {
            1 + query_expr_nodes(expr) + query_nodes(subquery)
        }
        Expr::LikeQuantified {
            expr,
            patterns: LikePatterns::Subquery(q),
            ..
        } => 1 + query_expr_nodes(expr) + query_nodes(q),
        Expr::Function(f) => {
            1 + children(e).into_iter().map(query_expr_nodes).sum::<usize>()
                + f.args
                    .iter()
                    .filter(|a| !matches!(a, FunctionArg::Expr(_)))
                    .count()
        }
        other => {
            1 + children(other)
                .into_iter()
                .map(query_expr_nodes)
                .sum::<usize>()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kumosql_sql::parse_expr;

    #[test]
    fn canonical_text_orders_operands() {
        let a = canon_sql(&parse_expr("b = a AND 3 < x").unwrap());
        let b = canon_sql(&parse_expr("x > 3 AND a = b").unwrap());
        assert_eq!(a, b);
        assert_eq!(
            canon_sql(&parse_expr("x IN (3, 1, 2)").unwrap()),
            "x IN (1, 2, 3)"
        );
    }

    #[test]
    fn placeholders_print_as_their_text() {
        let mut vars = Vars::new();
        let v = vars.var("col:d.t.a");
        let e = Expr::binary(
            Expr::function("sum", vec![v]),
            BinaryOperator::Plus,
            Expr::Literal(Literal::int(1)),
        );
        assert_eq!(vars.render(&e), "SUM(col:d.t.a) + 1");
    }

    #[test]
    fn date_parts_are_not_columns() {
        let e = parse_expr("DATE_TRUNC(d, MONTH) + EXTRACT(YEAR FROM x)").unwrap();
        let cols: Vec<String> = columns_of(&e).into_iter().map(expr_to_sql).collect();
        assert_eq!(cols, vec!["d", "x"]);
    }

    #[test]
    fn aggregates_skip_windows() {
        assert!(has_aggregate(&parse_expr("SUM(a) + 1").unwrap()));
        assert!(!has_aggregate(&parse_expr("SUM(SUM(a)) OVER ()").unwrap()));
        assert!(has_window(&parse_expr("ROW_NUMBER() OVER ()").unwrap()));
    }
}

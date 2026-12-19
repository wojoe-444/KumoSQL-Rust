//! The closed-query decision over a small IR: column typing, exact evaluation and result
//! comparison. `closed_lower` builds the IR from parsed SQL and `closed::prove_closed` reports
//! what [`decide`] returns.
//!
//! The rules follow the independent BigQuery specification in
//! `experiments/sql-foundations/bigquery` (namespace `BqClosed`), and
//! `experiments/sql-foundations/kernel/ClosedRefinement.lean` proves that every success of
//! [`decide`] on lowered queries is an equivalence there. Where BigQuery leaves an outcome open
//! (an item evaluated on a row `WHERE` discards, a constant folded before any row exists), the
//! decision refuses unless every allowed outcome agrees.
//!
//! This module is kernel Rust: it stays inside the subset that
//! `experiments/proof-coverage` translates to Lean with `--kernel` (see KERNEL.md there), and the
//! committed translation must match it byte for byte. Keep every function total and pure: no
//! indexing, no `unwrap`, no unchecked arithmetic, structural recursion only.

use std::cmp::Ordering;

/// The type of a closed column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CType {
    Int64,
    Bool,
    Str,
    /// An untyped `NULL`: it unifies with every other type.
    Null,
}

/// A closed value. The derived order (variant, then payload) is only used to sort rows.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum CValue {
    Null,
    Bool(bool),
    Int(i64),
    Str(String),
}

/// The binary operators of the closed fragment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CBinOp {
    Add,
    Sub,
    Mul,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    And,
    Or,
}

/// A closed scalar expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CExpr {
    Null,
    Bool(bool),
    /// An `INT64` literal, parsed when lowered.
    Int(i64),
    Str(String),
    /// A column reference by lower-case name parts (`a` or `t.a`).
    Column(Vec<String>),
    Neg(Box<CExpr>),
    Not(Box<CExpr>),
    /// `IS NULL`, or `IS NOT NULL` when the flag is set.
    IsNull(Box<CExpr>, bool),
    Binary(Box<CExpr>, CBinOp, Box<CExpr>),
}

/// A select item: an expression with its lower-case output name (`None` for an anonymous
/// column), or a plain `*`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CItem {
    Expr(Option<String>, CExpr),
    Star,
}

/// A derived table in `FROM`, with its lower-case alias.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CSource {
    pub alias: Option<String>,
    pub query: CQuery,
}

/// `SELECT items FROM sources WHERE filter`. Several sources form a cross product.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CSelect {
    pub from: Vec<CSource>,
    pub filter: Option<CExpr>,
    pub items: Vec<CItem>,
}

/// A closed query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CQuery {
    Select(CSelect),
    /// A parenthesized query: its untyped `NULL` columns become `INT64`.
    Paren(Box<CQuery>),
    UnionAll(Box<CQuery>, Box<CQuery>),
}

/// One `FROM` item as name resolution sees it: its alias and its named, typed columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeSource {
    pub alias: Option<String>,
    pub cols: Vec<(Option<String>, CType)>,
}

/// One `FROM` item in one row of the product: its alias and its named cells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowSource {
    pub alias: Option<String>,
    pub cols: Vec<(Option<String>, CValue)>,
}

/// One row of a `FROM` clause: every source with its cells, in order.
pub type Env = Vec<RowSource>;

// ------------------------------------------------------------------ names

fn named(name: &Option<String>, wanted: &str) -> bool {
    name.as_deref() == Some(wanted)
}

/// The output names of a query, `None` for an anonymous column. `*` names every column of
/// every `FROM` item; `UNION ALL` takes the names of its left input.
pub fn query_names(q: &CQuery) -> Vec<Option<String>> {
    match q {
        CQuery::Select(s) => {
            let CSelect {
                from,
                filter: _,
                items,
            } = s;
            let star = from_names(from);
            items
                .iter()
                .flat_map(|i| match i {
                    CItem::Expr(name, _) => vec![name.clone()],
                    CItem::Star => star.clone(),
                })
                .collect()
        }
        CQuery::Paren(inner) => query_names(inner),
        CQuery::UnionAll(left, _) => query_names(left),
    }
}

fn from_names(from: &[CSource]) -> Vec<Option<String>> {
    match from {
        [] => Vec::new(),
        [first, rest @ ..] => {
            let CSource { alias: _, query } = first;
            let head = query_names(query);
            let tail = from_names(rest);
            head.into_iter().chain(tail).collect()
        }
    }
}

fn from_aliases(from: &[CSource]) -> Vec<String> {
    match from {
        [] => Vec::new(),
        [first, rest @ ..] => {
            let tail = from_aliases(rest);
            match &first.alias {
                Some(a) => vec![a.clone()].into_iter().chain(tail).collect(),
                None => tail,
            }
        }
    }
}

fn all_distinct(names: &[String]) -> bool {
    match names {
        [] => true,
        [first, rest @ ..] => !rest.contains(first) && all_distinct(rest),
    }
}

fn type_hits(s: &TypeSource, column: &str) -> Vec<CType> {
    s.cols
        .iter()
        .filter(|(n, _)| named(n, column))
        .map(|(_, t)| *t)
        .collect()
}

fn type_has_column(s: &TypeSource, column: &str) -> bool {
    s.cols.iter().any(|(n, _)| named(n, column))
}

/// The type a reference names. A bare name must not be a range variable and must name one
/// column over all sources; in `t.a`, `t` must not be a column name and must be the alias of
/// one source, which has one column `a`. Anything else is refused.
pub fn resolve_type(scope: &[TypeSource], parts: &[String]) -> Option<CType> {
    match parts {
        [column] => {
            if scope.iter().any(|s| named(&s.alias, column)) {
                return None;
            }
            let hits: Vec<CType> = scope.iter().flat_map(|s| type_hits(s, column)).collect();
            match hits.as_slice() {
                [t] => Some(*t),
                _ => None,
            }
        }
        [alias, column] => {
            if scope.iter().any(|s| type_has_column(s, alias)) {
                return None;
            }
            let owners: Vec<&TypeSource> =
                scope.iter().filter(|s| named(&s.alias, alias)).collect();
            match owners.as_slice() {
                [owner] => match type_hits(owner, column).as_slice() {
                    [t] => Some(*t),
                    _ => None,
                },
                _ => None,
            }
        }
        _ => None,
    }
}

fn value_hits(s: &RowSource, column: &str) -> Vec<CValue> {
    s.cols
        .iter()
        .filter(|(n, _)| named(n, column))
        .map(|(_, v)| v.clone())
        .collect()
}

fn value_has_column(s: &RowSource, column: &str) -> bool {
    s.cols.iter().any(|(n, _)| named(n, column))
}

/// The value a reference names in one row, by the rules of [`resolve_type`].
pub fn resolve_value(env: &[RowSource], parts: &[String]) -> Option<CValue> {
    match parts {
        [column] => {
            if env.iter().any(|s| named(&s.alias, column)) {
                return None;
            }
            let hits: Vec<CValue> = env.iter().flat_map(|s| value_hits(s, column)).collect();
            match hits.as_slice() {
                [v] => Some(v.clone()),
                _ => None,
            }
        }
        [alias, column] => {
            if env.iter().any(|s| value_has_column(s, alias)) {
                return None;
            }
            let owners: Vec<&RowSource> = env.iter().filter(|s| named(&s.alias, alias)).collect();
            match owners.as_slice() {
                [owner] => match value_hits(owner, column).as_slice() {
                    [v] => Some(v.clone()),
                    _ => None,
                },
                _ => None,
            }
        }
        _ => None,
    }
}

// ------------------------------------------------------------------ types

/// BigQuery gives an untyped `NULL` output column the type `INT64`.
pub fn finalized(t: CType) -> CType {
    match t {
        CType::Null => CType::Int64,
        other => other,
    }
}

/// The common type of two comparison operands.
pub fn unify(a: CType, b: CType) -> Option<CType> {
    match (a, b) {
        (CType::Null, t) | (t, CType::Null) => Some(t),
        (x, y) if x == y => Some(x),
        _ => None,
    }
}

/// The `UNION ALL` column type: the supertype of both inputs, which is never an untyped
/// `NULL` (two untyped `NULL`s give `INT64`).
pub fn supertype(a: CType, b: CType) -> Option<CType> {
    let t = unify(a, b)?;
    Some(finalized(t))
}

fn numeric(t: CType) -> bool {
    matches!(t, CType::Int64 | CType::Null)
}

fn boolean(t: CType) -> bool {
    matches!(t, CType::Bool | CType::Null)
}

fn binary_type(op: CBinOp, lt: CType, rt: CType) -> Option<CType> {
    match op {
        CBinOp::Add | CBinOp::Sub | CBinOp::Mul => {
            (numeric(lt) && numeric(rt)).then_some(CType::Int64)
        }
        CBinOp::And | CBinOp::Or => (boolean(lt) && boolean(rt)).then_some(CType::Bool),
        CBinOp::Eq | CBinOp::NotEq | CBinOp::Lt | CBinOp::LtEq | CBinOp::Gt | CBinOp::GtEq => {
            unify(lt, rt).map(|_| CType::Bool)
        }
    }
}

/// The type of an expression over the given sources.
pub fn infer_expr(e: &CExpr, scope: &[TypeSource]) -> Option<CType> {
    match e {
        CExpr::Null => Some(CType::Null),
        CExpr::Bool(_) => Some(CType::Bool),
        CExpr::Int(_) => Some(CType::Int64),
        CExpr::Str(_) => Some(CType::Str),
        CExpr::Column(parts) => resolve_type(scope, parts),
        CExpr::Neg(inner) => {
            let t = infer_expr(inner, scope)?;
            numeric(t).then_some(CType::Int64)
        }
        CExpr::Not(inner) => {
            let t = infer_expr(inner, scope)?;
            boolean(t).then_some(CType::Bool)
        }
        CExpr::IsNull(inner, _) => {
            let _ = infer_expr(inner, scope)?;
            Some(CType::Bool)
        }
        CExpr::Binary(left, op, right) => {
            let lt = infer_expr(left, scope)?;
            let rt = infer_expr(right, scope)?;
            binary_type(*op, lt, rt)
        }
    }
}

fn star_types(scope: &[TypeSource]) -> Vec<CType> {
    scope
        .iter()
        .flat_map(|s| s.cols.iter().map(|(_, t)| *t))
        .collect()
}

fn infer_items(items: &[CItem], scope: &[TypeSource]) -> Option<Vec<CType>> {
    match items {
        [] => Some(Vec::new()),
        [CItem::Expr(_, e), rest @ ..] => {
            let t = infer_expr(e, scope)?;
            let tail = infer_items(rest, scope)?;
            Some(vec![t].into_iter().chain(tail).collect())
        }
        [CItem::Star, rest @ ..] => {
            let tail = infer_items(rest, scope)?;
            Some(star_types(scope).into_iter().chain(tail).collect())
        }
    }
}

/// The scope of a `FROM` clause. A derived table's columns are typed: an untyped `NULL`
/// column becomes `INT64`.
fn infer_sources(from: &[CSource]) -> Option<Vec<TypeSource>> {
    match from {
        [] => Some(Vec::new()),
        [first, rest @ ..] => {
            let CSource { alias, query } = first;
            let types = infer_query(query)?;
            let tail = infer_sources(rest)?;
            let cols: Vec<(Option<String>, CType)> = query_names(query)
                .into_iter()
                .zip(types.into_iter().map(finalized))
                .collect();
            let source = TypeSource {
                alias: alias.clone(),
                cols,
            };
            Some(vec![source].into_iter().chain(tail).collect())
        }
    }
}

fn supertypes(a: &[CType], b: &[CType]) -> Option<Vec<CType>> {
    match (a, b) {
        ([], []) => Some(Vec::new()),
        ([x, xs @ ..], [y, ys @ ..]) => {
            let t = supertype(*x, *y)?;
            let tail = supertypes(xs, ys)?;
            Some(vec![t].into_iter().chain(tail).collect())
        }
        _ => None,
    }
}

/// The output column types of a closed query, before an untyped `NULL` column becomes
/// `INT64`. `None` refuses the query: an empty select list, `*` or `WHERE` without `FROM`,
/// a repeated range variable, an unresolved or ambiguous name, or a type error.
pub fn infer_query(q: &CQuery) -> Option<Vec<CType>> {
    match q {
        CQuery::Select(s) => {
            let CSelect {
                from,
                filter,
                items,
            } = s;
            let no_from = from.is_empty()
                && (filter.is_some() || items.iter().any(|i| matches!(i, CItem::Star)));
            if items.is_empty() || no_from || !all_distinct(&from_aliases(from)) {
                return None;
            }
            let scope = infer_sources(from)?;
            if let Some(f) = filter {
                let t = infer_expr(f, &scope)?;
                if !boolean(t) {
                    return None;
                }
            }
            infer_items(items, &scope)
        }
        CQuery::Paren(inner) => {
            let types = infer_query(inner)?;
            Some(types.into_iter().map(finalized).collect())
        }
        CQuery::UnionAll(left, right) => {
            let a = infer_query(left)?;
            let b = infer_query(right)?;
            supertypes(&a, &b)
        }
    }
}

// ------------------------------------------------------------------ values

fn digit_value(c: char) -> Option<i64> {
    match c {
        '0' => Some(0),
        '1' => Some(1),
        '2' => Some(2),
        '3' => Some(3),
        '4' => Some(4),
        '5' => Some(5),
        '6' => Some(6),
        '7' => Some(7),
        '8' => Some(8),
        '9' => Some(9),
        'a' | 'A' => Some(10),
        'b' | 'B' => Some(11),
        'c' | 'C' => Some(12),
        'd' | 'D' => Some(13),
        'e' | 'E' => Some(14),
        'f' | 'F' => Some(15),
        _ => None,
    }
}

/// Accumulate digits; any overflow fails.
fn parse_digits(chars: &[char], radix: i64, acc: i64) -> Option<i64> {
    match chars {
        [] => Some(acc),
        [c, rest @ ..] => {
            let d = digit_value(*c)?;
            if d >= radix {
                return None;
            }
            let shifted = acc.checked_mul(radix)?;
            let next = shifted.checked_add(d)?;
            parse_digits(rest, radix, next)
        }
    }
}

/// At least one digit of the radix.
fn parse_radix(chars: &[char], radix: i64) -> Option<i64> {
    if chars.is_empty() {
        return None;
    }
    parse_digits(chars, radix, 0)
}

/// The value of an integer literal as written: `0x`/`0X` hexadecimal or decimal digits, with
/// no sign. Out of range literals are refused.
pub fn parse_int_literal(text: &str) -> Option<i64> {
    let hex = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X"));
    match hex {
        Some(digits) => {
            let chars: Vec<char> = digits.chars().collect();
            parse_radix(&chars, 16)
        }
        None => {
            let chars: Vec<char> = text.chars().collect();
            parse_radix(&chars, 10)
        }
    }
}

/// A condition's truth value: `None` for `NULL`. Other values are an error.
fn truth(v: &CValue) -> Option<Option<bool>> {
    match v {
        CValue::Null => Some(None),
        CValue::Bool(b) => Some(Some(*b)),
        _ => None,
    }
}

fn negate(v: CValue) -> Option<CValue> {
    match v {
        CValue::Null => Some(CValue::Null),
        CValue::Int(i) => i.checked_neg().map(CValue::Int),
        _ => None,
    }
}

fn not(v: CValue) -> Option<CValue> {
    match v {
        CValue::Null => Some(CValue::Null),
        CValue::Bool(b) => Some(CValue::Bool(!b)),
        _ => None,
    }
}

fn arith(op: CBinOp, a: CValue, b: CValue) -> Option<CValue> {
    match (a, b) {
        (CValue::Int(x), CValue::Int(y)) => match op {
            CBinOp::Add => x.checked_add(y).map(CValue::Int),
            CBinOp::Sub => x.checked_sub(y).map(CValue::Int),
            CBinOp::Mul => x.checked_mul(y).map(CValue::Int),
            _ => None,
        },
        (CValue::Null, CValue::Null)
        | (CValue::Null, CValue::Int(_))
        | (CValue::Int(_), CValue::Null) => Some(CValue::Null),
        _ => None,
    }
}

fn compare_values(op: CBinOp, a: CValue, b: CValue) -> Option<CValue> {
    let ord = match (a, b) {
        (CValue::Null, _) | (_, CValue::Null) => return Some(CValue::Null),
        (CValue::Int(x), CValue::Int(y)) => x.cmp(&y),
        (CValue::Str(x), CValue::Str(y)) => x.cmp(&y),
        (CValue::Bool(x), CValue::Bool(y)) => x.cmp(&y),
        _ => return None,
    };
    let holds = match op {
        CBinOp::Eq => ord == Ordering::Equal,
        CBinOp::NotEq => ord != Ordering::Equal,
        CBinOp::Lt => ord == Ordering::Less,
        CBinOp::LtEq => ord != Ordering::Greater,
        CBinOp::Gt => ord == Ordering::Greater,
        CBinOp::GtEq => ord != Ordering::Less,
        _ => return None,
    };
    Some(CValue::Bool(holds))
}

/// Both operands are evaluated before the operator applies, so an error on either side is an
/// error even where the other side would decide `AND` or `OR`.
fn binary(op: CBinOp, a: CValue, b: CValue) -> Option<CValue> {
    match op {
        CBinOp::And => {
            let x = truth(&a)?;
            let y = truth(&b)?;
            Some(match (x, y) {
                (Some(false), _) | (_, Some(false)) => CValue::Bool(false),
                (Some(true), Some(true)) => CValue::Bool(true),
                _ => CValue::Null,
            })
        }
        CBinOp::Or => {
            let x = truth(&a)?;
            let y = truth(&b)?;
            Some(match (x, y) {
                (Some(true), _) | (_, Some(true)) => CValue::Bool(true),
                (Some(false), Some(false)) => CValue::Bool(false),
                _ => CValue::Null,
            })
        }
        CBinOp::Add | CBinOp::Sub | CBinOp::Mul => arith(op, a, b),
        CBinOp::Eq | CBinOp::NotEq | CBinOp::Lt | CBinOp::LtEq | CBinOp::Gt | CBinOp::GtEq => {
            compare_values(op, a, b)
        }
    }
}

/// The value of an expression in one row. `None` is an evaluation error.
pub fn eval_expr(e: &CExpr, env: &[RowSource]) -> Option<CValue> {
    match e {
        CExpr::Null => Some(CValue::Null),
        CExpr::Bool(b) => Some(CValue::Bool(*b)),
        CExpr::Int(i) => Some(CValue::Int(*i)),
        CExpr::Str(s) => Some(CValue::Str(s.clone())),
        CExpr::Column(parts) => resolve_value(env, parts),
        CExpr::Neg(inner) => {
            let v = eval_expr(inner, env)?;
            negate(v)
        }
        CExpr::Not(inner) => {
            let v = eval_expr(inner, env)?;
            not(v)
        }
        CExpr::IsNull(inner, negated) => {
            let v = eval_expr(inner, env)?;
            Some(CValue::Bool((v == CValue::Null) != *negated))
        }
        CExpr::Binary(left, op, right) => {
            let a = eval_expr(left, env)?;
            let b = eval_expr(right, env)?;
            binary(*op, a, b)
        }
    }
}

fn column_free(e: &CExpr) -> bool {
    match e {
        CExpr::Column(_) => false,
        CExpr::Neg(inner) | CExpr::Not(inner) | CExpr::IsNull(inner, _) => column_free(inner),
        CExpr::Binary(left, _, right) => column_free(left) && column_free(right),
        _ => true,
    }
}

/// Every column-free subexpression evaluates without a row. BigQuery may fold such a
/// subexpression before reading any row, so its error is possible even when no row exists.
fn constants_ok(e: &CExpr) -> bool {
    let here = !column_free(e) || eval_expr(e, &Vec::new()).is_some();
    let below = match e {
        CExpr::Neg(inner) | CExpr::Not(inner) | CExpr::IsNull(inner, _) => constants_ok(inner),
        CExpr::Binary(left, _, right) => constants_ok(left) && constants_ok(right),
        _ => true,
    };
    here && below
}

/// Whether a row passes the `WHERE` clause: only `TRUE` passes, and a non-Boolean is an error.
fn passes(filter: &Option<CExpr>, env: &[RowSource]) -> Option<bool> {
    match filter {
        None => Some(true),
        Some(f) => {
            let v = eval_expr(f, env)?;
            let t = truth(&v)?;
            Some(t == Some(true))
        }
    }
}

fn star_values(env: &[RowSource]) -> Vec<CValue> {
    env.iter()
        .flat_map(|s| s.cols.iter().map(|(_, v)| v.clone()))
        .collect()
}

fn project(items: &[CItem], env: &[RowSource]) -> Option<Vec<CValue>> {
    match items {
        [] => Some(Vec::new()),
        [CItem::Expr(_, e), rest @ ..] => {
            let v = eval_expr(e, env)?;
            let tail = project(rest, env)?;
            Some(vec![v].into_iter().chain(tail).collect())
        }
        [CItem::Star, rest @ ..] => {
            let tail = project(rest, env)?;
            Some(star_values(env).into_iter().chain(tail).collect())
        }
    }
}

/// The rows a `SELECT` returns. Every item is evaluated on every row of the product, kept or
/// not: BigQuery may evaluate an item before `WHERE` discards its row, so an error there is a
/// possible outcome.
fn select_rows(filter: &Option<CExpr>, items: &[CItem], envs: &[Env]) -> Option<Vec<Vec<CValue>>> {
    match envs {
        [] => Some(Vec::new()),
        [env, rest @ ..] => {
            let keep = passes(filter, env)?;
            let row = project(items, env)?;
            let tail = select_rows(filter, items, rest)?;
            if keep {
                Some(vec![row].into_iter().chain(tail).collect())
            } else {
                Some(tail)
            }
        }
    }
}

fn row_source(alias: &Option<String>, names: &[Option<String>], row: &[CValue]) -> RowSource {
    RowSource {
        alias: alias.clone(),
        cols: names.iter().cloned().zip(row.iter().cloned()).collect(),
    }
}

fn prepend(source: RowSource, env: &[RowSource]) -> Env {
    vec![source]
        .into_iter()
        .chain(env.iter().cloned())
        .collect()
}

/// The rows of a `FROM` product, each with every source: the first source's rows in order,
/// each combined with every row of the rest.
fn eval_from(from: &[CSource]) -> Option<Vec<Env>> {
    match from {
        [] => Some(vec![Vec::new()]),
        [first, rest @ ..] => {
            let CSource { alias, query } = first;
            let rows = eval_query(query)?;
            let envs = eval_from(rest)?;
            let names = query_names(query);
            Some(
                rows.iter()
                    .flat_map(|row| {
                        envs.iter()
                            .map(|env| prepend(row_source(alias, &names, row), env))
                    })
                    .collect(),
            )
        }
    }
}

/// The rows of a closed query. `None` is a possible evaluation error or a refused construct.
pub fn eval_query(q: &CQuery) -> Option<Vec<Vec<CValue>>> {
    match q {
        CQuery::Select(s) => {
            let CSelect {
                from,
                filter,
                items,
            } = s;
            let envs = eval_from(from)?;
            let filter_ok = match filter {
                Some(f) => constants_ok(f),
                None => true,
            };
            let items_ok = items.iter().all(|i| match i {
                CItem::Expr(_, e) => constants_ok(e),
                CItem::Star => true,
            });
            if !(filter_ok && items_ok) {
                return None;
            }
            select_rows(filter, items, &envs)
        }
        CQuery::Paren(inner) => eval_query(inner),
        CQuery::UnionAll(left, right) => {
            let a = eval_query(left)?;
            let b = eval_query(right)?;
            Some(a.into_iter().chain(b).collect())
        }
    }
}

// ------------------------------------------------------------------ decision

fn sorted_rows(rows: &[Vec<CValue>]) -> Vec<Vec<CValue>> {
    let mut out = rows.to_vec();
    out.sort();
    out
}

/// Whether two row lists hold the same rows the same number of times.
pub fn same_bag(a: &[Vec<CValue>], b: &[Vec<CValue>]) -> bool {
    sorted_rows(a) == sorted_rows(b)
}

/// `Some(row count)` when both queries type, their finalized column types agree, both evaluate
/// with no possible error, their names agree when `compare_names` is set and their rows form
/// the same bag.
pub fn decide(l: &CQuery, r: &CQuery, compare_names: bool) -> Option<usize> {
    let lt: Vec<CType> = infer_query(l)?.into_iter().map(finalized).collect();
    let rt: Vec<CType> = infer_query(r)?.into_iter().map(finalized).collect();
    if lt != rt {
        return None;
    }
    let a = eval_query(l)?;
    let b = eval_query(r)?;
    if compare_names && query_names(l) != query_names(r) {
        return None;
    }
    if !same_bag(&a, &b) {
        return None;
    }
    Some(a.len())
}

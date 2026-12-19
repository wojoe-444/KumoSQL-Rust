//! The closed-query decision over a small IR: column typing, exact evaluation and result
//! comparison. `closed_lower` builds the IR from parsed SQL and `closed::prove_closed` reports
//! what [`decide`] returns.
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
    /// An integer literal as written (decimal or `0x` hexadecimal). It is parsed when evaluated.
    Int(String),
    Str(String),
    /// A column reference by lower-case name parts (`a` or `t.a`).
    Column(Vec<String>),
    Neg(Box<CExpr>),
    Not(Box<CExpr>),
    /// `IS NULL`, or `IS NOT NULL` when the flag is set.
    IsNull(Box<CExpr>, bool),
    Binary(Box<CExpr>, CBinOp, Box<CExpr>),
}

/// A select item: an expression with its lower-case output name, or a plain `*`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CItem {
    Expr(String, CExpr),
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
    UnionAll(Box<CQuery>, Box<CQuery>),
}

/// An output column and its inferred type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CColumn {
    pub name: String,
    pub ty: CType,
}

/// The names one `FROM` source makes visible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub alias: Option<String>,
    pub names: Vec<String>,
}

/// A query result: column names and rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relation {
    pub names: Vec<String>,
    pub rows: Vec<Vec<CValue>>,
}

/// One row of a `FROM` clause: the cells of each source in order.
pub type Env = Vec<Vec<CValue>>;

// ------------------------------------------------------------------ names

/// The positions of `column` in `names`.
fn column_hits(names: &[String], column: &str) -> Vec<usize> {
    names
        .iter()
        .enumerate()
        .filter(|(_, n)| *n == column)
        .map(|(i, _)| i)
        .collect()
}

/// The source and column a reference names: the one source with the alias and its one column of
/// that name, or the one column of that name over all sources. Anything else is refused.
pub fn resolve(scopes: &[Scope], parts: &[String]) -> Option<(usize, usize)> {
    match parts {
        [alias, column] => {
            let owners: Vec<usize> = scopes
                .iter()
                .enumerate()
                .filter(|(_, s)| s.alias.as_ref() == Some(alias))
                .map(|(i, _)| i)
                .collect();
            let [owner] = owners.as_slice() else {
                return None;
            };
            let scope = scopes.get(*owner)?;
            match column_hits(&scope.names, column).as_slice() {
                [hit] => Some((*owner, *hit)),
                _ => None,
            }
        }
        [column] => {
            let hits: Vec<(usize, usize)> = scopes
                .iter()
                .enumerate()
                .flat_map(|(i, s)| {
                    column_hits(&s.names, column)
                        .into_iter()
                        .map(move |c| (i, c))
                })
                .collect();
            match hits.as_slice() {
                [hit] => Some(*hit),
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

/// The common type of two branches or comparison operands.
pub fn unify(a: CType, b: CType) -> Option<CType> {
    match (a, b) {
        (CType::Null, t) | (t, CType::Null) => Some(t),
        (x, y) if x == y => Some(x),
        _ => None,
    }
}

fn numeric(t: CType) -> bool {
    matches!(t, CType::Int64 | CType::Null)
}

fn boolean(t: CType) -> bool {
    matches!(t, CType::Bool | CType::Null)
}

fn type_at(types: &[Vec<CType>], at: (usize, usize)) -> Option<CType> {
    let (source, column) = at;
    let cells = types.get(source)?;
    cells.get(column).copied()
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

/// The type of an expression over sources with the given column types.
pub fn infer_expr(e: &CExpr, scopes: &[Scope], types: &[Vec<CType>]) -> Option<CType> {
    match e {
        CExpr::Null => Some(CType::Null),
        CExpr::Bool(_) => Some(CType::Bool),
        CExpr::Int(_) => Some(CType::Int64),
        CExpr::Str(_) => Some(CType::Str),
        CExpr::Column(parts) => {
            let at = resolve(scopes, parts)?;
            type_at(types, at)
        }
        CExpr::Neg(inner) => {
            let t = infer_expr(inner, scopes, types)?;
            numeric(t).then_some(CType::Int64)
        }
        CExpr::Not(inner) => {
            let t = infer_expr(inner, scopes, types)?;
            boolean(t).then_some(CType::Bool)
        }
        CExpr::IsNull(inner, _) => {
            let _ = infer_expr(inner, scopes, types)?;
            Some(CType::Bool)
        }
        CExpr::Binary(left, op, right) => {
            let lt = infer_expr(left, scopes, types)?;
            let rt = infer_expr(right, scopes, types)?;
            binary_type(*op, lt, rt)
        }
    }
}

fn scope_of(alias: &Option<String>, columns: &[CColumn]) -> Scope {
    Scope {
        alias: alias.clone(),
        names: columns.iter().map(|c| c.name.clone()).collect(),
    }
}

fn item_columns(item: &CItem, scopes: &[Scope], types: &[Vec<CType>]) -> Option<Vec<CColumn>> {
    match item {
        CItem::Expr(name, e) => {
            let ty = infer_expr(e, scopes, types)?;
            Some(vec![CColumn {
                name: name.clone(),
                ty,
            }])
        }
        CItem::Star => {
            if scopes.is_empty() {
                return None;
            }
            Some(
                scopes
                    .iter()
                    .zip(types)
                    .flat_map(|(s, ts)| {
                        s.names.iter().zip(ts).map(|(n, t)| CColumn {
                            name: n.clone(),
                            ty: *t,
                        })
                    })
                    .collect(),
            )
        }
    }
}

fn infer_items(items: &[CItem], scopes: &[Scope], types: &[Vec<CType>]) -> Option<Vec<CColumn>> {
    match items {
        [] => Some(Vec::new()),
        [item, rest @ ..] => {
            let head = item_columns(item, scopes, types)?;
            let tail = infer_items(rest, scopes, types)?;
            Some(head.into_iter().chain(tail).collect())
        }
    }
}

/// The column types of every derived table, with the names they make visible.
fn infer_sources(from: &[CSource]) -> Option<Vec<(Scope, Vec<CType>)>> {
    match from {
        [] => Some(Vec::new()),
        [first, rest @ ..] => {
            let CSource { alias, query } = first;
            let columns = infer_query(query)?;
            let tail = infer_sources(rest)?;
            let types: Vec<CType> = columns.iter().map(|c| c.ty).collect();
            Some(
                vec![(scope_of(alias, &columns), types)]
                    .into_iter()
                    .chain(tail)
                    .collect(),
            )
        }
    }
}

fn merge_columns(l: &[CColumn], r: &[CColumn]) -> Option<Vec<CColumn>> {
    match (l, r) {
        ([], []) => Some(Vec::new()),
        ([a, ls @ ..], [b, rs @ ..]) => {
            let ty = unify(a.ty, b.ty)?;
            let tail = merge_columns(ls, rs)?;
            Some(
                vec![CColumn {
                    name: a.name.clone(),
                    ty,
                }]
                .into_iter()
                .chain(tail)
                .collect(),
            )
        }
        _ => None,
    }
}

/// The output columns of a closed query with their types. `None` refuses the query.
pub fn infer_query(q: &CQuery) -> Option<Vec<CColumn>> {
    match q {
        CQuery::Select(s) => {
            let CSelect {
                from,
                filter,
                items,
            } = s;
            let sources = infer_sources(from)?;
            let scopes: Vec<Scope> = sources.iter().map(|(sc, _)| sc.clone()).collect();
            let types: Vec<Vec<CType>> = sources.iter().map(|(_, ts)| ts.clone()).collect();
            if let Some(f) = filter {
                let t = infer_expr(f, &scopes, &types)?;
                if !boolean(t) {
                    return None;
                }
            }
            infer_items(items, &scopes, &types)
        }
        CQuery::UnionAll(left, right) => {
            let lc = infer_query(left)?;
            let rc = infer_query(right)?;
            merge_columns(&lc, &rc)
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

/// Accumulate digits the way `i64::from_str_radix` does: a negative number is built by
/// subtraction, so `i64::MIN` is representable, and any overflow fails.
fn parse_digits(chars: &[char], radix: i64, negative: bool, acc: i64) -> Option<i64> {
    match chars {
        [] => Some(acc),
        [c, rest @ ..] => {
            let d = digit_value(*c)?;
            if d >= radix {
                return None;
            }
            let shifted = acc.checked_mul(radix)?;
            let next = if negative {
                shifted.checked_sub(d)
            } else {
                shifted.checked_add(d)
            }?;
            parse_digits(rest, radix, negative, next)
        }
    }
}

/// `i64::from_str_radix` for radix 10 or 16: an optional sign, then at least one digit.
fn parse_radix(chars: &[char], radix: i64) -> Option<i64> {
    match chars {
        [] | ['+'] | ['-'] => None,
        ['+', rest @ ..] => parse_digits(rest, radix, false, 0),
        ['-', rest @ ..] => parse_digits(rest, radix, true, 0),
        _ => parse_digits(chars, radix, false, 0),
    }
}

/// The value of an integer literal as written: `0x`/`0X` hexadecimal or decimal. Out of range
/// literals are refused.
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

fn value_at(row: &[Vec<CValue>], at: (usize, usize)) -> Option<CValue> {
    let (source, column) = at;
    let cells = row.get(source)?;
    cells.get(column).cloned()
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
        (CValue::Null, _) | (_, CValue::Null) => Some(CValue::Null),
        (CValue::Int(x), CValue::Int(y)) => match op {
            CBinOp::Add => x.checked_add(y).map(CValue::Int),
            CBinOp::Sub => x.checked_sub(y).map(CValue::Int),
            CBinOp::Mul => x.checked_mul(y).map(CValue::Int),
            _ => None,
        },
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
pub fn eval_expr(e: &CExpr, scopes: &[Scope], row: &[Vec<CValue>]) -> Option<CValue> {
    match e {
        CExpr::Null => Some(CValue::Null),
        CExpr::Bool(b) => Some(CValue::Bool(*b)),
        CExpr::Int(text) => {
            let i = parse_int_literal(text)?;
            Some(CValue::Int(i))
        }
        CExpr::Str(s) => Some(CValue::Str(s.clone())),
        CExpr::Column(parts) => {
            let at = resolve(scopes, parts)?;
            value_at(row, at)
        }
        CExpr::Neg(inner) => {
            let v = eval_expr(inner, scopes, row)?;
            negate(v)
        }
        CExpr::Not(inner) => {
            let v = eval_expr(inner, scopes, row)?;
            not(v)
        }
        CExpr::IsNull(inner, negated) => {
            let v = eval_expr(inner, scopes, row)?;
            Some(CValue::Bool((v == CValue::Null) != *negated))
        }
        CExpr::Binary(left, op, right) => {
            let a = eval_expr(left, scopes, row)?;
            let b = eval_expr(right, scopes, row)?;
            binary(*op, a, b)
        }
    }
}

/// Whether a row passes the `WHERE` clause: only `TRUE` passes, and a non-Boolean is an error.
fn passes(filter: &Option<CExpr>, scopes: &[Scope], row: &[Vec<CValue>]) -> Option<bool> {
    match filter {
        None => Some(true),
        Some(f) => {
            let v = eval_expr(f, scopes, row)?;
            let t = truth(&v)?;
            Some(t == Some(true))
        }
    }
}

fn keep_rows(filter: &Option<CExpr>, scopes: &[Scope], rows: &[Env]) -> Option<Vec<Env>> {
    match rows {
        [] => Some(Vec::new()),
        [row, rest @ ..] => {
            let keep = passes(filter, scopes, row)?;
            let tail = keep_rows(filter, scopes, rest)?;
            if keep {
                Some(vec![row.clone()].into_iter().chain(tail).collect())
            } else {
                Some(tail)
            }
        }
    }
}

fn item_names(item: &CItem, scopes: &[Scope]) -> Vec<String> {
    match item {
        CItem::Expr(name, _) => vec![name.clone()],
        CItem::Star => scopes.iter().flat_map(|s| s.names.clone()).collect(),
    }
}

fn item_values(item: &CItem, scopes: &[Scope], row: &[Vec<CValue>]) -> Option<Vec<CValue>> {
    match item {
        CItem::Expr(_, e) => {
            let v = eval_expr(e, scopes, row)?;
            Some(vec![v])
        }
        CItem::Star => Some(row.concat()),
    }
}

fn project_row(items: &[CItem], scopes: &[Scope], row: &[Vec<CValue>]) -> Option<Vec<CValue>> {
    match items {
        [] => Some(Vec::new()),
        [item, rest @ ..] => {
            let head = item_values(item, scopes, row)?;
            let tail = project_row(rest, scopes, row)?;
            Some(head.into_iter().chain(tail).collect())
        }
    }
}

fn project_rows(items: &[CItem], scopes: &[Scope], rows: &[Env]) -> Option<Vec<Vec<CValue>>> {
    match rows {
        [] => Some(Vec::new()),
        [row, rest @ ..] => {
            let head = project_row(items, scopes, row)?;
            let tail = project_rows(items, scopes, rest)?;
            Some(vec![head].into_iter().chain(tail).collect())
        }
    }
}

fn snoc(env: &[Vec<CValue>], cells: &[CValue]) -> Env {
    let mut out = env.to_vec();
    out.push(cells.to_vec());
    out
}

/// Every combination of the rows so far with one row of the next source, in order.
fn product(acc: &[Env], rows: &[Vec<CValue>]) -> Vec<Env> {
    acc.iter()
        .flat_map(|a| rows.iter().map(move |r| snoc(a, r)))
        .collect()
}

/// Every derived table's result, with the names it makes visible.
fn eval_sources(from: &[CSource]) -> Option<Vec<(Scope, Vec<Vec<CValue>>)>> {
    match from {
        [] => Some(Vec::new()),
        [first, rest @ ..] => {
            let CSource { alias, query } = first;
            let rel = eval_query(query)?;
            let tail = eval_sources(rest)?;
            let scope = Scope {
                alias: alias.clone(),
                names: rel.names,
            };
            Some(vec![(scope, rel.rows)].into_iter().chain(tail).collect())
        }
    }
}

/// The result of a closed query. `None` is an evaluation error or a refused construct.
pub fn eval_query(q: &CQuery) -> Option<Relation> {
    match q {
        CQuery::Select(s) => {
            let CSelect {
                from,
                filter,
                items,
            } = s;
            let sources = eval_sources(from)?;
            let scopes: Vec<Scope> = sources.iter().map(|(sc, _)| sc.clone()).collect();
            let rows = sources
                .iter()
                .fold(vec![Vec::new()], |acc, (_, rs)| product(&acc, rs));
            let kept = keep_rows(filter, &scopes, &rows)?;
            let names: Vec<String> = items.iter().flat_map(|i| item_names(i, &scopes)).collect();
            let out = project_rows(items, &scopes, &kept)?;
            Some(Relation { names, rows: out })
        }
        CQuery::UnionAll(left, right) => {
            let a = eval_query(left)?;
            let b = eval_query(right)?;
            if a.names.len() != b.names.len() {
                return None;
            }
            Some(Relation {
                names: a.names,
                rows: a.rows.into_iter().chain(b.rows).collect(),
            })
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

/// `Some(row count)` when both queries type, their finalized column types agree, both evaluate,
/// their names agree when `compare_names` is set and their rows form the same bag.
pub fn decide(l: &CQuery, r: &CQuery, compare_names: bool) -> Option<usize> {
    let lc = infer_query(l)?;
    let rc = infer_query(r)?;
    let lt: Vec<CType> = lc.iter().map(|c| finalized(c.ty)).collect();
    let rt: Vec<CType> = rc.iter().map(|c| finalized(c.ty)).collect();
    if lt != rt {
        return None;
    }
    let a = eval_query(l)?;
    let b = eval_query(r)?;
    if compare_names && a.names != b.names {
        return None;
    }
    if !same_bag(&a.rows, &b.rows) {
        return None;
    }
    Some(a.rows.len())
}

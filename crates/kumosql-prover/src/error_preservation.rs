//! Error-preservation analysis: do two queries raise runtime errors on the same inputs?
//!
//! A proof compares the results of the inputs on which both queries succeed
//! ([`crate::canonical::ERRORS_ASSUMPTION`]). That caveat is moot when the two queries evaluate
//! the same potentially failing expressions over the same rows, because then each fails exactly
//! when the other does. [`analyze`] decides this conservatively and structurally.
//!
//! Both queries are brought to one form: CTEs are inlined, passthrough derived tables are
//! merged into their consumer, and table qualifiers become positions, so renaming a CTE or an
//! alias changes nothing. Then every *failing site* is collected: an expression node that is not
//! on the list of operations that cannot fail ([`crate::admission::query_cannot_fail`]), such
//! as a division, an arithmetic operation that may overflow, a `CAST`, a `LIKE`, a scalar
//! subquery or a function call. A site is identified by its normalized operands and by its
//! scope: the FROM clause (including join conditions and derived tables), WHERE, GROUP BY,
//! HAVING, QUALIFY, windows, `DISTINCT`, `ORDER BY` and `LIMIT` of the SELECT that evaluates it.
//! The queries preserve errors only when, after this normalization, they are structurally
//! identical (so no guard such as `IF`, `CASE` or `COALESCE`, and no unused column, differs).
//! A query pair whose only difference is a CTE rename, or a subquery extracted into a CTE or
//! derived table that is read back column for column, normalizes to the same form. The site
//! multisets are compared only to explain why two different queries do not preserve errors.
//!
//! This is why a filter moved past a division, a cast moved from a filter into a join condition,
//! or an expression computed on one side only all keep the caveat: the site's scope or count
//! differs. Anything the analysis does not understand (recursive CTEs, pipe syntax, pivots,
//! table functions, a scalar subquery that can itself fail, ...) is "not preserved": it never
//! drops the caveat by guessing.
//!
//! Limits: operands are compared as normalized syntax, so `a + b` and `b + a` are different
//! sites; BigQuery gives no guarantee when a failing expression is evaluated, so the analysis
//! assumes only that the same expression over the same rows behaves the same way in both queries.

use kumosql_sql::ast::*;
use serde::{Deserialize, Serialize};

use crate::admission::query_cannot_fail;

/// Whether this expression node alone (its children are judged separately) cannot raise an SQL
/// error. This is the node list of [`query_cannot_fail`], kept here so the verified admission
/// code stays untouched; a node missing here is only ever treated as failing, which is safe.
fn expr_cannot_fail(e: &Expr) -> bool {
    match e {
        Expr::Identifier(_)
        | Expr::CompoundIdentifier(_)
        | Expr::Literal(_)
        | Expr::Nested(_)
        | Expr::IsNull { .. }
        | Expr::IsBool { .. }
        | Expr::IsDistinctFrom { .. }
        | Expr::InList { .. }
        | Expr::InSubquery { .. }
        | Expr::InUnnest { .. }
        | Expr::Between { .. }
        | Expr::Case { .. }
        | Expr::Exists(_) => true,
        Expr::UnaryOp { op, .. } => *op == UnaryOperator::Not,
        Expr::BinaryOp { op, .. } => matches!(
            op,
            BinaryOperator::And
                | BinaryOperator::Or
                | BinaryOperator::Eq
                | BinaryOperator::NotEq
                | BinaryOperator::Lt
                | BinaryOperator::LtEq
                | BinaryOperator::Gt
                | BinaryOperator::GtEq
        ),
        Expr::Function(f) => {
            f.over.is_none()
                && f.limit.is_none()
                && matches!(
                    f.upper_name().as_str(),
                    "COUNT"
                        | "COUNTIF"
                        | "MIN"
                        | "MAX"
                        | "COALESCE"
                        | "IFNULL"
                        | "IF"
                        | "LOGICAL_AND"
                        | "LOGICAL_OR"
                )
        }
        _ => false,
    }
}

/// Why both queries do (or may not) fail on the same inputs.
pub const PRESERVED_REASON: &str =
    "both queries evaluate the same potentially failing expressions over the same rows";
const UNANALYZED_REASON: &str = "the structure of a query could not be analyzed for runtime errors";

/// The verdict of [`analyze`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorPreservation {
    /// Both queries fail on exactly the same inputs: the runtime-error caveat does not apply.
    pub preserved: bool,
    /// Why, in generic terms (no SQL text).
    pub reason: String,
}

impl Default for ErrorPreservation {
    fn default() -> Self {
        ErrorPreservation::unanalyzed()
    }
}

impl ErrorPreservation {
    fn yes() -> Self {
        ErrorPreservation {
            preserved: true,
            reason: PRESERVED_REASON.to_string(),
        }
    }

    pub(crate) fn no(reason: impl Into<String>) -> Self {
        ErrorPreservation {
            preserved: false,
            reason: reason.into(),
        }
    }

    /// The verdict for a pair that could not be read.
    pub(crate) fn unanalyzed() -> Self {
        Self::no(UNANALYZED_REASON)
    }
}

/// Decide whether `left` and `right` raise runtime errors on the same inputs.
pub fn analyze(left: &Query, right: &Query) -> ErrorPreservation {
    let (Some(l), Some(r)) = (prepare(left, &[]), prepare(right, &[])) else {
        return ErrorPreservation::unanalyzed();
    };
    let (mut ls, mut rs) = (Vec::new(), Vec::new());
    if sites(&l, &mut ls).is_none() || sites(&r, &mut rs).is_none() {
        return ErrorPreservation::unanalyzed();
    }
    ls.sort();
    rs.sort();
    if ls.is_empty() && rs.is_empty() {
        // Neither query has an expression that can fail.
        return ErrorPreservation::yes();
    }
    if ls == rs {
        // The same expressions in the same scopes is not enough: a guard (`IF`, `CASE`,
        // `COALESCE`) or an unused column can make one side skip an evaluation the other does.
        // Only structurally identical queries are known to fail on the same inputs.
        if format!("{l:?}") == format!("{r:?}") {
            return ErrorPreservation::yes();
        }
        return ErrorPreservation::no(
            "the two queries evaluate the same potentially failing expressions, but their \
             structure differs, so one may guard, prune or reorder an evaluation the other \
             performs",
        );
    }
    let nodes = |s: &[Site]| -> Vec<(String, &'static str)> {
        let mut v: Vec<_> = s.iter().map(|x| (x.node.clone(), x.kind)).collect();
        v.sort();
        v
    };
    let (ln, rn) = (nodes(&ls), nodes(&rs));
    if ln == rn {
        let kind = first_difference(&ls, &rs);
        return ErrorPreservation::no(format!(
            "a {kind} is evaluated over different rows on the two sides: a filter, join, \
             grouping or source differs"
        ));
    }
    let (mut lu, mut ru) = (ln.clone(), rn.clone());
    lu.dedup();
    ru.dedup();
    if lu == ru {
        let kind = first_difference_nodes(&ln, &rn);
        return ErrorPreservation::no(format!(
            "a {kind} is evaluated a different number of times on the two sides"
        ));
    }
    let kind = first_difference_nodes(&ln, &rn);
    ErrorPreservation::no(format!(
        "the two queries evaluate different potentially failing expressions ({kind})"
    ))
}

/// One potentially failing expression and the scope that evaluates it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Site {
    node: String,
    scope: String,
    kind: &'static str,
}

fn first_difference(a: &[Site], b: &[Site]) -> &'static str {
    a.iter()
        .find(|x| !b.contains(x))
        .or_else(|| b.iter().find(|x| !a.contains(x)))
        .map_or("potentially failing expression", |s| s.kind)
}

fn first_difference_nodes(
    a: &[(String, &'static str)],
    b: &[(String, &'static str)],
) -> &'static str {
    let mut rest = b.to_vec();
    for x in a {
        match rest.iter().position(|y| y == x) {
            Some(i) => {
                rest.remove(i);
            }
            None => return x.1,
        }
    }
    rest.first()
        .map_or("potentially failing expression", |x| x.1)
}

fn kind_of(e: &Expr) -> &'static str {
    match e {
        Expr::BinaryOp {
            op: BinaryOperator::Divide,
            ..
        } => "division",
        Expr::BinaryOp {
            op: BinaryOperator::Plus | BinaryOperator::Minus | BinaryOperator::Multiply,
            ..
        } => "arithmetic operation",
        Expr::Cast { safe: false, .. } => "cast",
        Expr::Cast { .. } => "safe cast",
        Expr::Function(_) => "function call",
        Expr::Subquery(_) | Expr::ArraySubquery(_) => "subquery",
        Expr::Like { .. } | Expr::LikeQuantified { .. } => "LIKE",
        _ => "potentially failing expression",
    }
}

// ------------------------------------------------------------------ normal form

type Env = [(String, Query)];

fn lower(i: &Ident) -> String {
    i.value.to_ascii_lowercase()
}

/// The query with CTEs inlined, passthrough derived tables merged and qualifiers positional.
fn prepare(q: &Query, env: &Env) -> Option<Query> {
    if !q.pipes.is_empty() {
        return None;
    }
    let mut env: Vec<(String, Query)> = env.to_vec();
    if let Some(with) = &q.with {
        if with.recursive {
            return None;
        }
        for (i, cte) in with.ctes.iter().enumerate() {
            let body = prepare(&cte.query, &env)?;
            let name = lower(&cte.name);
            if !referenced(q, i, &name) {
                // An unused CTE is dropped, so it must not hide a failing expression.
                let mut found = Vec::new();
                sites(&body, &mut found)?;
                if !found.is_empty() {
                    return None;
                }
            }
            env.retain(|(n, _)| *n != name);
            env.push((name, body));
        }
    }
    if let Some(inner) = collapse_consumer(q, &env) {
        return inner;
    }
    let mut out = q.clone();
    out.with = None;
    out.body = prepare_set(&q.body, &env)?;
    Some(out)
}

/// Does the query (the CTEs after number `i`, or its body) read the relation `name`?
fn referenced(q: &Query, i: usize, name: &str) -> bool {
    struct Refs<'a> {
        name: &'a str,
        hit: bool,
    }
    impl Visitor for Refs<'_> {
        fn visit_table_factor(&mut self, f: &TableFactor) {
            if let TableFactor::Table { name, .. } = f {
                if let [only] = name.0.as_slice() {
                    self.hit |= lower(only) == self.name;
                }
            }
        }
    }
    let mut probe = q.clone();
    if let Some(with) = &mut probe.with {
        with.ctes.drain(..=i);
    }
    let mut v = Refs { name, hit: false };
    walk_query(&probe, &mut v);
    v.hit
}

/// `SELECT <every output column of R, in order, same names> FROM R` with no other clause reads
/// exactly what `R` yields: the query is `R` itself. This is the one merge that lets a
/// subquery extracted into a CTE or derived table equal the original.
fn collapse_consumer(q: &Query, env: &Env) -> Option<Option<Query>> {
    if !q.order_by.is_empty() || q.limit.is_some() || !q.pipes.is_empty() {
        return None;
    }
    let SetExpr::Select(s) = &q.body else {
        return None;
    };
    if s.distinct
        || s.select_as.is_some()
        || s.where_clause.is_some()
        || s.group_by.is_some()
        || s.having.is_some()
        || s.qualify.is_some()
        || !s.window.is_empty()
        || s.from.len() != 1
        || !s.from[0].joins.is_empty()
    {
        return None;
    }
    let (inner, alias) = match &s.from[0].relation {
        TableFactor::Table {
            name,
            alias,
            system_time: None,
            sample: None,
        } => {
            let [only] = name.0.as_slice() else {
                return None;
            };
            let key = lower(only);
            let (_, body) = env.iter().rev().find(|(n, _)| *n == key)?;
            (body.clone(), alias.clone().unwrap_or_else(|| only.clone()))
        }
        TableFactor::Derived {
            subquery,
            alias: Some(alias),
            sample: None,
        } => (prepare(subquery, env).ok_or(()).ok()?, alias.clone()),
        _ => return None,
    };
    let SetExpr::Select(inner_select) = &inner.body else {
        return None;
    };
    let names: Vec<String> = inner_select
        .projection
        .iter()
        .map(|item| match item {
            SelectItem::Expr { alias: Some(a), .. } => Some(lower(a)),
            SelectItem::Expr {
                expr: Expr::Identifier(i),
                alias: None,
            } => Some(lower(i)),
            SelectItem::Expr {
                expr: Expr::CompoundIdentifier(p),
                alias: None,
            } => p.last().map(lower),
            _ => None,
        })
        .collect::<Option<_>>()?;
    if names.len() != s.projection.len() {
        return None;
    }
    for (item, want) in s.projection.iter().zip(&names) {
        let ok = match item {
            SelectItem::Expr {
                expr: Expr::Identifier(i),
                alias: None,
            } => lower(i) == *want,
            SelectItem::Expr {
                expr: Expr::CompoundIdentifier(p),
                alias: None,
            } => matches!(p.as_slice(), [q, c] if lower(q) == lower(&alias) && lower(c) == *want),
            _ => false,
        };
        if !ok {
            return None;
        }
    }
    Some(Some(inner))
}

fn prepare_set(body: &SetExpr, env: &Env) -> Option<SetExpr> {
    Some(match body {
        SetExpr::Select(s) => SetExpr::Select(Box::new(prepare_select(s, env)?)),
        SetExpr::Query(q) => SetExpr::Query(Box::new(prepare(q, env)?)),
        SetExpr::SetOperation {
            op,
            quantifier,
            mode,
            corresponding,
            left,
            right,
        } => SetExpr::SetOperation {
            op: *op,
            quantifier: *quantifier,
            mode: *mode,
            corresponding: corresponding.clone(),
            left: Box::new(prepare_set(left, env)?),
            right: Box::new(prepare_set(right, env)?),
        },
        SetExpr::From(_) => return None,
    })
}

fn prepare_select(s: &Select, env: &Env) -> Option<Select> {
    let mut s = s.clone();
    for twj in &mut s.from {
        prepare_twj(twj, env)?;
    }
    // An expression subquery that can fail is out of reach; one that names a CTE would need
    // the inlining that only table factors get.
    let mut stored = Vec::new();
    take_derived(&mut s, &mut stored);
    let probe = Query::from_select(s.clone());
    let mut scan = SubqueryScan {
        ok: true,
        found: false,
    };
    walk_query(&probe, &mut scan);
    let ok = scan.ok && !(scan.found && !env.is_empty());
    put_derived(&mut s, &mut stored);
    if !ok {
        return None;
    }
    positional_qualifiers(&mut s)?;
    Some(s)
}

struct SubqueryScan {
    ok: bool,
    found: bool,
}

impl Visitor for SubqueryScan {
    fn visit_expr(&mut self, e: &Expr) {
        if let Expr::Subquery(q)
        | Expr::Exists(q)
        | Expr::ArraySubquery(q)
        | Expr::InSubquery { subquery: q, .. } = e
        {
            self.found = true;
            self.ok &= query_cannot_fail(q);
        }
    }
}

fn prepare_twj(twj: &mut TableWithJoins, env: &Env) -> Option<()> {
    prepare_factor(&mut twj.relation, env)?;
    for join in &mut twj.joins {
        prepare_factor(&mut join.relation, env)?;
    }
    Some(())
}

fn prepare_factor(f: &mut TableFactor, env: &Env) -> Option<()> {
    match f {
        TableFactor::Table {
            name,
            alias,
            system_time,
            sample,
        } => {
            if system_time.is_some() || sample.is_some() {
                return None;
            }
            if let [only] = name.0.as_slice() {
                let key = lower(only);
                if let Some((_, body)) = env.iter().rev().find(|(n, _)| *n == key) {
                    let alias = alias.clone().or_else(|| Some(only.clone()));
                    *f = merge_passthrough(body, alias.clone()).unwrap_or(TableFactor::Derived {
                        subquery: Box::new(body.clone()),
                        alias,
                        sample: None,
                    });
                }
            }
            Some(())
        }
        TableFactor::Derived {
            subquery,
            alias,
            sample,
        } => {
            if sample.is_some() {
                return None;
            }
            let body = prepare(subquery, env)?;
            let alias = alias.clone();
            *f = merge_passthrough(&body, alias.clone()).unwrap_or(TableFactor::Derived {
                subquery: Box::new(body),
                alias,
                sample: None,
            });
            Some(())
        }
        TableFactor::Unnest { .. } => Some(()),
        TableFactor::NestedJoin { table, alias } => {
            if alias.is_some() {
                return None;
            }
            prepare_twj(table, env)
        }
        _ => None,
    }
}

/// `SELECT cols FROM one_relation` with no filter, grouping, distinct, ordering or limit and
/// only plain column or star output reads exactly the rows of that relation: use it directly.
fn merge_passthrough(q: &Query, alias: Option<Ident>) -> Option<TableFactor> {
    if q.with.is_some() || !q.order_by.is_empty() || q.limit.is_some() || !q.pipes.is_empty() {
        return None;
    }
    let SetExpr::Select(s) = &q.body else {
        return None;
    };
    if s.distinct
        || s.select_as.is_some()
        || s.where_clause.is_some()
        || s.group_by.is_some()
        || s.having.is_some()
        || s.qualify.is_some()
        || !s.window.is_empty()
        || s.from.len() != 1
        || !s.from[0].joins.is_empty()
    {
        return None;
    }
    let plain = s.projection.iter().all(|item| match item {
        SelectItem::Wildcard(o) => *o == WildcardOptions::default(),
        SelectItem::Expr {
            expr: Expr::Identifier(_) | Expr::CompoundIdentifier(_),
            alias: None,
        } => true,
        _ => false,
    });
    if !plain {
        return None;
    }
    let mut relation = s.from[0].relation.clone();
    match &relation {
        TableFactor::Table {
            system_time: None,
            sample: None,
            ..
        }
        | TableFactor::Derived { sample: None, .. } => {}
        _ => return None,
    }
    relation.set_alias(alias);
    Some(relation)
}

/// Move every derived table's query out of `s` (leaving an empty query) so the select's own
/// expressions can be walked alone.
fn take_derived(s: &mut Select, out: &mut Vec<Query>) {
    fn factor(f: &mut TableFactor, out: &mut Vec<Query>) {
        match f {
            TableFactor::Derived { subquery, .. } => {
                let empty = Box::new(Query::from_select(Select::new(Vec::new())));
                out.push(*std::mem::replace(subquery, empty));
            }
            TableFactor::NestedJoin { table, .. } => twj(table, out),
            _ => {}
        }
    }
    fn twj(t: &mut TableWithJoins, out: &mut Vec<Query>) {
        factor(&mut t.relation, out);
        for j in &mut t.joins {
            factor(&mut j.relation, out);
        }
    }
    for t in &mut s.from {
        twj(t, out);
    }
}

/// Undo [`take_derived`].
fn put_derived(s: &mut Select, stored: &mut Vec<Query>) {
    fn factor(f: &mut TableFactor, it: &mut std::vec::IntoIter<Query>) {
        match f {
            TableFactor::Derived { subquery, .. } => {
                if let Some(q) = it.next() {
                    **subquery = q;
                }
            }
            TableFactor::NestedJoin { table, .. } => twj(table, it),
            _ => {}
        }
    }
    fn twj(t: &mut TableWithJoins, it: &mut std::vec::IntoIter<Query>) {
        factor(&mut t.relation, it);
        for j in &mut t.joins {
            factor(&mut j.relation, it);
        }
    }
    let mut it = std::mem::take(stored).into_iter();
    for t in &mut s.from {
        twj(t, &mut it);
    }
}

/// Rename each table or derived-table alias of `s` to its position and rewrite the qualifiers
/// of its expressions to match. `None` when two relations answer to one name.
fn positional_qualifiers(s: &mut Select) -> Option<()> {
    fn leaves<'a>(t: &'a mut TableWithJoins, out: &mut Vec<&'a mut TableFactor>) {
        out.push(&mut t.relation);
        for j in &mut t.joins {
            out.push(&mut j.relation);
        }
    }
    let mut stored = Vec::new();
    take_derived(s, &mut stored);
    let mut names: Vec<(String, String)> = Vec::new();
    {
        let mut factors: Vec<&mut TableFactor> = Vec::new();
        for t in &mut s.from {
            leaves(t, &mut factors);
        }
        for (idx, f) in factors.into_iter().enumerate() {
            let own = match f {
                TableFactor::Table { name, alias, .. } => Some(
                    alias
                        .as_ref()
                        .map_or_else(|| name.base_name(), |a| a.value.clone()),
                ),
                TableFactor::Derived { alias, .. } => alias.as_ref().map(|a| a.value.clone()),
                TableFactor::Unnest { .. } | TableFactor::NestedJoin { .. } => None,
                _ => None,
            };
            if let Some(own) = own {
                let new = format!("__r{idx}");
                let own = own.to_ascii_lowercase();
                if names.iter().any(|(n, _)| *n == own) {
                    put_derived(s, &mut stored);
                    return None;
                }
                names.push((own, new.clone()));
                f.set_alias(Some(Ident::new(new)));
            }
        }
    }
    let mut probe = Query::from_select(std::mem::replace(s, Select::new(Vec::new())));
    walk_query_exprs_mut(&mut probe, &mut |e| match e {
        Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
            let head = parts[0].value.to_ascii_lowercase();
            if let Some((_, new)) = names.iter().find(|(n, _)| *n == head) {
                parts[0] = Ident::new(new.clone());
            }
        }
        _ => {}
    });
    let SetExpr::Select(back) = probe.body else {
        return None;
    };
    *s = *back;
    put_derived(s, &mut stored);
    Some(())
}

// ------------------------------------------------------------------ failing sites

fn sites(q: &Query, out: &mut Vec<Site>) -> Option<()> {
    // ORDER BY and LIMIT must not themselves fail: their rows are not tracked.
    let mut shell = Select::new(Vec::new());
    shell.from = Vec::new();
    let mut probe = Query::from_select(shell);
    probe.order_by = q.order_by.clone();
    probe.limit = q.limit.clone();
    let mut v = Collect::default();
    walk_query(&probe, &mut v);
    if !v.ok || !v.found.is_empty() {
        return None;
    }
    set_sites(&q.body, q, out)
}

fn set_sites(body: &SetExpr, q: &Query, out: &mut Vec<Site>) -> Option<()> {
    match body {
        SetExpr::Select(s) => select_sites(s, q, out),
        SetExpr::Query(inner) => sites(inner, out),
        SetExpr::SetOperation { left, right, .. } => {
            set_sites(left, q, out)?;
            set_sites(right, q, out)
        }
        SetExpr::From(_) => None,
    }
}

fn select_sites(s: &Select, q: &Query, out: &mut Vec<Site>) -> Option<()> {
    let mut own = s.clone();
    let mut derived = Vec::new();
    take_derived(&mut own, &mut derived);
    // The scope keeps the derived tables in place: the rows they yield are part of it.
    let mut scope_select = s.clone();
    scope_select.projection = Vec::new();
    let scope = format!("{scope_select:?}|{:?}|{:?}", q.order_by, q.limit);
    let mut v = Collect::default();
    walk_query(&Query::from_select(own), &mut v);
    if !v.ok {
        return None;
    }
    for (node, kind) in v.found {
        out.push(Site {
            node,
            scope: scope.clone(),
            kind,
        });
    }
    for d in &derived {
        sites(d, out)?;
    }
    Some(())
}

#[derive(Default)]
struct Collect {
    ok: bool,
    found: Vec<(String, &'static str)>,
    started: bool,
}

impl Visitor for Collect {
    fn visit_query(&mut self, q: &Query) {
        if !self.started {
            self.started = true;
            self.ok = true;
        }
        if !q.pipes.is_empty() {
            self.ok = false;
        }
    }

    fn visit_table_factor(&mut self, f: &TableFactor) {
        if !matches!(
            f,
            TableFactor::Table {
                system_time: None,
                sample: None,
                ..
            } | TableFactor::Derived { sample: None, .. }
                | TableFactor::Unnest { .. }
                | TableFactor::NestedJoin { .. }
        ) {
            self.ok = false;
        }
    }

    fn visit_expr(&mut self, e: &Expr) {
        if let Expr::Subquery(q)
        | Expr::Exists(q)
        | Expr::ArraySubquery(q)
        | Expr::InSubquery { subquery: q, .. } = e
        {
            self.ok &= query_cannot_fail(q);
        }
        if !expr_cannot_fail(e) {
            self.found.push((format!("{e:?}"), kind_of(e)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(l: &str, r: &str) -> ErrorPreservation {
        analyze(
            &kumosql_sql::parse_query(l).unwrap(),
            &kumosql_sql::parse_query(r).unwrap(),
        )
    }

    #[test]
    fn identical_failing_expressions_are_preserved() {
        let v = run(
            "SELECT a / b AS r FROM shop.orders WHERE a > 0",
            "SELECT a / b AS r FROM shop.orders WHERE a > 0",
        );
        assert!(v.preserved, "{v:?}");
    }

    #[test]
    fn cte_rename_is_preserved() {
        let v = run(
            "WITH x AS (SELECT a / b AS r FROM shop.orders) SELECT r FROM x",
            "WITH y AS (SELECT a / b AS r FROM shop.orders) SELECT r FROM y",
        );
        assert!(v.preserved, "{v:?}");
    }

    #[test]
    fn extraction_into_a_cte_is_preserved() {
        let v = run(
            "WITH t AS (SELECT a / b AS r FROM shop.orders) SELECT r FROM t",
            "SELECT a / b AS r FROM shop.orders",
        );
        assert!(v.preserved, "{v:?}");
    }

    #[test]
    fn passthrough_cte_is_merged() {
        let v = run(
            "WITH t AS (SELECT * FROM shop.orders) SELECT t.a / t.b AS r FROM t",
            "SELECT o.a / o.b AS r FROM shop.orders AS o",
        );
        assert!(v.preserved, "{v:?}");
    }

    #[test]
    fn division_moved_past_a_filter_is_not_preserved() {
        let v = run(
            "WITH t AS (SELECT a / b AS r, b FROM shop.orders) SELECT r FROM t WHERE b <> 0",
            "SELECT a / b AS r FROM shop.orders WHERE b <> 0",
        );
        assert!(!v.preserved);
        assert!(v.reason.contains("division"), "{v:?}");
        assert!(v.reason.contains("different rows"), "{v:?}");
    }

    #[test]
    fn cast_moved_into_a_join_condition_is_not_preserved() {
        let v = run(
            "SELECT o.id FROM shop.orders AS o JOIN shop.items AS i ON o.id = i.order_id \
             WHERE CAST(i.code AS INT64) > 1",
            "SELECT o.id FROM shop.orders AS o JOIN shop.items AS i ON o.id = i.order_id \
             AND CAST(i.code AS INT64) > 1",
        );
        assert!(!v.preserved);
        assert!(v.reason.contains("cast"), "{v:?}");
    }

    #[test]
    fn expression_duplicated_on_one_side_is_not_preserved() {
        let v = run(
            "SELECT a / b AS r FROM shop.orders",
            "SELECT a / b AS r, a / b AS s FROM shop.orders",
        );
        assert!(!v.preserved);
        assert!(v.reason.contains("different number of times"), "{v:?}");
    }

    #[test]
    fn guarded_division_is_not_preserved() {
        let r = run(
            "SELECT IF(b <> 0, a / b, NULL) AS r FROM shop.orders",
            "SELECT a / b AS r FROM shop.orders",
        );
        assert!(!r.preserved, "{r:?}");
    }

    #[test]
    fn guard_added_above_a_derived_table_is_not_preserved() {
        let r = run(
            "SELECT IF(b <> 0, r, NULL) AS v FROM (SELECT a / b AS r, b FROM shop.orders)",
            "SELECT r AS v FROM (SELECT a / b AS r, b FROM shop.orders)",
        );
        assert!(!r.preserved, "{r:?}");
    }

    #[test]
    fn unused_cte_with_a_failing_expression_is_not_preserved() {
        let r = run(
            "WITH u AS (SELECT a / b AS r FROM shop.orders) SELECT a FROM shop.orders",
            "SELECT a FROM shop.orders",
        );
        assert!(!r.preserved, "{r:?}");
    }

    #[test]
    fn different_operands_are_not_preserved() {
        let v = run(
            "SELECT a / b AS r FROM shop.orders",
            "SELECT a / c AS r FROM shop.orders",
        );
        assert!(!v.preserved);
    }

    #[test]
    fn different_source_rows_are_not_preserved() {
        let v = run(
            "SELECT a / b AS r FROM shop.orders",
            "SELECT a / b AS r FROM shop.orders WHERE a > 0",
        );
        assert!(!v.preserved);
    }

    #[test]
    fn unsupported_structure_is_not_preserved() {
        let v = run(
            "WITH RECURSIVE t AS (SELECT 1 AS n) SELECT n FROM t",
            "WITH RECURSIVE t AS (SELECT 1 AS n) SELECT n FROM t",
        );
        assert!(!v.preserved);
    }
}

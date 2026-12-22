//! Syntax-tree helpers the rules share: where a statement keeps its query, every table reference
//! with the position it sits in, nested `WITH` detection, CTE dependency checks and a walk over
//! every query of a statement.

use std::collections::BTreeMap;

use kumosql_prover::volatile::Nondeterminism;
use kumosql_sql::ast::*;

/// The query a statement's rewrite may change: the statement itself, the `AS` query of
/// `CREATE TABLE/VIEW`, or the source of `INSERT ... SELECT`.
pub(crate) fn statement_query(statement: &Statement) -> Option<&Query> {
    if matches!(
        statement,
        Statement::CreateTableFunction(_) | Statement::ExportData(_)
    ) {
        None
    } else {
        statement.query_ref()
    }
}

pub(crate) fn statement_query_mut(statement: &mut Statement) -> Option<&mut Query> {
    if matches!(
        statement,
        Statement::CreateTableFunction(_) | Statement::ExportData(_)
    ) {
        None
    } else {
        statement.query_mut()
    }
}

/// `UPDATE`, `DELETE` and `MERGE`: their rewrites are not proven, so rules leave them alone.
pub(crate) fn is_dml(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_)
    )
}

/// The one-part name of a table reference as written (`a`), or `None` for a qualified one.
pub(crate) fn one_part(name: &ObjectName) -> Option<String> {
    let parts = name.parts();
    if parts.len() == 1 {
        parts.into_iter().next()
    } else {
        None
    }
}

// ------------------------------------------------------------------ table references

/// Where a table reference sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RefCtx {
    /// Inside the body of root CTE number `i` (nested scopes included).
    pub root_cte: Option<usize>,
    /// Inside the body of a CTE of a nested `WITH`.
    pub nested_cte: bool,
    /// A plain `FROM`/`JOIN` relation with nothing but an alias (no `FOR SYSTEM_TIME`,
    /// `TABLESAMPLE`, `PIVOT`, pipe operator or `TABLE` argument).
    pub plain: bool,
    /// A `TABLE name` argument of a function.
    pub table_arg: bool,
}

/// Call `f` on every table reference of `query`, in a fixed order, with where it sits.
pub(crate) fn walk_refs_mut(query: &mut Query, f: &mut dyn FnMut(&mut TableFactor, &RefCtx)) {
    let base = RefCtx {
        root_cte: None,
        nested_cte: false,
        plain: true,
        table_arg: false,
    };
    if let Some(with) = &mut query.with {
        for (index, cte) in with.ctes.iter_mut().enumerate() {
            let ctx = RefCtx {
                root_cte: Some(index),
                ..base
            };
            refs_query(&mut cte.query, &ctx, f);
        }
    }
    refs_query_body(query, &base, f);
}

/// Every table reference of `query` with its context, in [`walk_refs_mut`] order.
pub(crate) fn collect_refs(query: &Query) -> Vec<(ObjectName, Option<Ident>, RefCtx)> {
    let mut copy = query.clone();
    let mut out = Vec::new();
    walk_refs_mut(&mut copy, &mut |factor, ctx| {
        if let TableFactor::Table { name, alias, .. } = factor {
            out.push((name.clone(), alias.clone(), *ctx));
        }
    });
    out
}

fn refs_query(query: &mut Query, ctx: &RefCtx, f: &mut dyn FnMut(&mut TableFactor, &RefCtx)) {
    if let Some(with) = &mut query.with {
        let inner = RefCtx {
            nested_cte: true,
            ..*ctx
        };
        for cte in &mut with.ctes {
            refs_query(&mut cte.query, &inner, f);
        }
    }
    refs_query_body(query, ctx, f);
}

fn refs_query_body(query: &mut Query, ctx: &RefCtx, f: &mut dyn FnMut(&mut TableFactor, &RefCtx)) {
    refs_set_expr(&mut query.body, ctx, f);
    for o in &mut query.order_by {
        refs_expr(&mut o.expr, ctx, f);
    }
    if let Some(limit) = &mut query.limit {
        refs_expr(&mut limit.count, ctx, f);
        if let Some(o) = &mut limit.offset {
            refs_expr(o, ctx, f);
        }
    }
    let piped = RefCtx {
        plain: false,
        ..*ctx
    };
    for pipe in &mut query.pipes {
        match pipe {
            PipeOperator::Where(e) => refs_expr(e, ctx, f),
            PipeOperator::Select { items, .. }
            | PipeOperator::Extend(items)
            | PipeOperator::Window(items) => refs_items(items, ctx, f),
            PipeOperator::Set(assignments) => {
                for a in assignments {
                    refs_expr(&mut a.value, ctx, f);
                }
            }
            PipeOperator::Aggregate {
                items, group_by, ..
            } => {
                for item in items.iter_mut().chain(group_by.iter_mut()) {
                    refs_expr(&mut item.expr, ctx, f);
                }
            }
            PipeOperator::Join(join) => {
                refs_factor(&mut join.relation, &piped, f);
                if let JoinConstraint::On(e) = &mut join.constraint {
                    refs_expr(e, ctx, f);
                }
            }
            PipeOperator::OrderBy(items) => {
                for o in items {
                    refs_expr(&mut o.expr, ctx, f);
                }
            }
            PipeOperator::Limit(limit) => refs_expr(&mut limit.count, ctx, f),
            PipeOperator::SetOperation { queries, .. } => {
                for q in queries {
                    refs_query(q, ctx, f);
                }
            }
            PipeOperator::Call { function, .. } => refs_function(function, ctx, f),
            PipeOperator::Assert { condition, payload } => {
                refs_expr(condition, ctx, f);
                for e in payload {
                    refs_expr(e, ctx, f);
                }
            }
            _ => {}
        }
    }
}

fn refs_items(
    items: &mut [SelectItem],
    ctx: &RefCtx,
    f: &mut dyn FnMut(&mut TableFactor, &RefCtx),
) {
    for item in items {
        match item {
            SelectItem::Expr { expr, .. } => refs_expr(expr, ctx, f),
            SelectItem::Wildcard(o) => {
                for r in &mut o.replace {
                    refs_expr(&mut r.expr, ctx, f);
                }
            }
            SelectItem::QualifiedWildcard { qualifier, options } => {
                refs_expr(qualifier, ctx, f);
                for r in &mut options.replace {
                    refs_expr(&mut r.expr, ctx, f);
                }
            }
        }
    }
}

fn refs_set_expr(body: &mut SetExpr, ctx: &RefCtx, f: &mut dyn FnMut(&mut TableFactor, &RefCtx)) {
    match body {
        SetExpr::Select(s) => {
            refs_items(&mut s.projection, ctx, f);
            for t in &mut s.from {
                refs_twj(t, ctx, f);
            }
            for e in s
                .where_clause
                .iter_mut()
                .chain(s.having.iter_mut())
                .chain(s.qualify.iter_mut())
            {
                refs_expr(e, ctx, f);
            }
            if let Some(GroupBy::Items(items)) = &mut s.group_by {
                for item in items {
                    refs_group_item(item, ctx, f);
                }
            }
            for w in &mut s.window {
                for e in &mut w.spec.partition_by {
                    refs_expr(e, ctx, f);
                }
                for o in &mut w.spec.order_by {
                    refs_expr(&mut o.expr, ctx, f);
                }
            }
        }
        SetExpr::Query(q) => refs_query(q, ctx, f),
        SetExpr::SetOperation { left, right, .. } => {
            refs_set_expr(left, ctx, f);
            refs_set_expr(right, ctx, f);
        }
        SetExpr::From(from) => {
            let piped = RefCtx {
                plain: false,
                ..*ctx
            };
            for t in from {
                refs_twj(t, &piped, f);
            }
        }
    }
}

fn refs_group_item(
    item: &mut GroupByItem,
    ctx: &RefCtx,
    f: &mut dyn FnMut(&mut TableFactor, &RefCtx),
) {
    match item {
        GroupByItem::Expr(e) => refs_expr(e, ctx, f),
        GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
            for e in es {
                refs_expr(e, ctx, f);
            }
        }
        GroupByItem::GroupingSets(items) => {
            for i in items {
                refs_group_item(i, ctx, f);
            }
        }
        GroupByItem::Empty => {}
    }
}

fn refs_twj(t: &mut TableWithJoins, ctx: &RefCtx, f: &mut dyn FnMut(&mut TableFactor, &RefCtx)) {
    refs_factor(&mut t.relation, ctx, f);
    for join in &mut t.joins {
        refs_factor(&mut join.relation, ctx, f);
        if let JoinConstraint::On(e) = &mut join.constraint {
            refs_expr(e, ctx, f);
        }
    }
}

fn refs_factor(
    factor: &mut TableFactor,
    ctx: &RefCtx,
    f: &mut dyn FnMut(&mut TableFactor, &RefCtx),
) {
    let not_plain = RefCtx {
        plain: false,
        ..*ctx
    };
    match factor {
        TableFactor::Table {
            system_time,
            sample,
            ..
        } => {
            if let Some(e) = system_time {
                refs_expr(e, ctx, f);
            }
            let here = if system_time.is_some() || sample.is_some() {
                not_plain
            } else {
                *ctx
            };
            f(factor, &here);
        }
        TableFactor::Derived { subquery, .. } => refs_query(subquery, ctx, f),
        TableFactor::Unnest { array, .. } => refs_expr(array, ctx, f),
        TableFactor::TableFunction { function, .. } => refs_function(function, ctx, f),
        TableFactor::NestedJoin { table, .. } => refs_twj(table, ctx, f),
        TableFactor::Pivot {
            table,
            aggregates,
            value_column,
            values,
            ..
        } => {
            refs_factor(table, &not_plain, f);
            for a in aggregates.iter_mut().chain(values.iter_mut()) {
                refs_expr(&mut a.expr, ctx, f);
            }
            refs_expr(value_column, ctx, f);
        }
        TableFactor::Unpivot { table, .. } => refs_factor(table, &not_plain, f),
        TableFactor::MatchRecognize { table, spec, .. } => {
            refs_factor(table, &not_plain, f);
            for e in spec.exprs_mut() {
                refs_expr(e, ctx, f);
            }
        }
        TableFactor::Align { table, spec, .. } => {
            refs_factor(table, &not_plain, f);
            for e in spec.exprs_mut() {
                refs_expr(e, ctx, f);
            }
        }
    }
}

fn refs_function(
    function: &mut Function,
    ctx: &RefCtx,
    f: &mut dyn FnMut(&mut TableFactor, &RefCtx),
) {
    let arg_ctx = RefCtx {
        plain: false,
        table_arg: true,
        ..*ctx
    };
    for arg in &mut function.args {
        match arg {
            FunctionArg::Expr(e) => refs_expr(e, ctx, f),
            FunctionArg::Table(name) => {
                let mut factor = TableFactor::table(name.clone(), None);
                f(&mut factor, &arg_ctx);
                if let TableFactor::Table { name: renamed, .. } = factor {
                    *name = renamed;
                }
            }
            _ => {}
        }
    }
    if let Some(h) = &mut function.having {
        refs_expr(&mut h.expr, ctx, f);
    }
    for o in &mut function.order_by {
        refs_expr(&mut o.expr, ctx, f);
    }
    if let Some(l) = &mut function.limit {
        refs_expr(l, ctx, f);
    }
    if let Some(WindowType::Spec(spec)) = &mut function.over {
        for e in &mut spec.partition_by {
            refs_expr(e, ctx, f);
        }
        for o in &mut spec.order_by {
            refs_expr(&mut o.expr, ctx, f);
        }
    }
}

/// Table references inside an expression: subqueries and `TABLE` arguments.
fn refs_expr(expr: &mut Expr, ctx: &RefCtx, f: &mut dyn FnMut(&mut TableFactor, &RefCtx)) {
    match expr {
        Expr::Subquery(q) | Expr::Exists(q) | Expr::ArraySubquery(q) => refs_query(q, ctx, f),
        Expr::InSubquery {
            expr: e, subquery, ..
        } => {
            refs_expr(e, ctx, f);
            refs_query(subquery, ctx, f);
        }
        Expr::LikeQuantified {
            expr: e, patterns, ..
        } => {
            refs_expr(e, ctx, f);
            match patterns {
                LikePatterns::Subquery(q) => refs_query(q, ctx, f),
                LikePatterns::Unnest(a) => refs_expr(a, ctx, f),
                LikePatterns::List(list) => {
                    for x in list {
                        refs_expr(x, ctx, f);
                    }
                }
            }
        }
        Expr::Function(function) => refs_function(function, ctx, f),
        _ => {
            for child in expr_children_mut(expr) {
                refs_expr(child, ctx, f);
            }
        }
    }
}

/// The direct sub-expressions of an expression (not those inside subqueries or functions).
pub(crate) fn expr_children_mut(expr: &mut Expr) -> Vec<&mut Expr> {
    if matches!(expr, Expr::Function(_)) {
        Vec::new()
    } else {
        expr.children_mut()
    }
}

// ------------------------------------------------------------------ queries

/// Call `f` on every query of `query` (itself last), CTE bodies, derived tables and expression
/// subqueries included, children before parents.
pub(crate) fn for_each_query_mut(query: &mut Query, f: &mut dyn FnMut(&mut Query)) {
    let _ = kumosql_sql::visit_queries_mut_cf(query, &mut |q| {
        f(q);
        std::ops::ControlFlow::<()>::Continue(())
    });
}

/// [`for_each_query_mut`] over a statement's query (and the queries of DML predicates).
pub(crate) fn for_each_statement_query_mut(
    statement: &mut Statement,
    f: &mut dyn FnMut(&mut Query),
) {
    if let Some(q) = statement_query_mut(statement) {
        for_each_query_mut(q, f);
    }
}

/// The `SELECT`s of a query's body (through set operations, not into parenthesized queries).
pub(crate) fn body_selects_mut(body: &mut SetExpr) -> Vec<&mut Select> {
    match body {
        SetExpr::Select(s) => vec![&mut **s],
        SetExpr::SetOperation { left, right, .. } => {
            let mut out = body_selects_mut(left);
            out.extend(body_selects_mut(right));
            out
        }
        SetExpr::Query(_) | SetExpr::From(_) => Vec::new(),
    }
}

/// The join constraints of a `FROM` list (nested joins included).
pub(crate) fn join_constraints_mut(from: &mut [TableWithJoins]) -> Vec<&mut JoinConstraint> {
    fn twj<'a>(t: &'a mut TableWithJoins, out: &mut Vec<&'a mut JoinConstraint>) {
        factor(&mut t.relation, out);
        for join in &mut t.joins {
            factor(&mut join.relation, out);
            out.push(&mut join.constraint);
        }
    }
    fn factor<'a>(f: &'a mut TableFactor, out: &mut Vec<&'a mut JoinConstraint>) {
        match f {
            TableFactor::NestedJoin { table, .. } => twj(table, out),
            TableFactor::Pivot { table, .. }
            | TableFactor::Unpivot { table, .. }
            | TableFactor::MatchRecognize { table, .. }
            | TableFactor::Align { table, .. } => factor(table, out),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for t in from {
        twj(t, &mut out);
    }
    out
}

// ------------------------------------------------------------------ WITH checks

/// Whether a `WITH` other than the root one appears anywhere in the query.
pub(crate) fn has_nested_with(query: &Query) -> bool {
    struct Count(usize);
    impl Visitor for Count {
        fn visit_query(&mut self, q: &Query) {
            if q.with.is_some() {
                self.0 += 1;
            }
        }
    }
    let mut count = Count(0);
    walk_query(query, &mut count);
    let root = usize::from(query.with.is_some());
    count.0 > root
}

/// Undefined or forward references in a statement's root CTE list.
pub(crate) fn cte_dependency_errors(statement: &Statement) -> Vec<String> {
    let Some(query) = statement_query(statement) else {
        return Vec::new();
    };
    let Some(with) = &query.with else {
        return Vec::new();
    };
    let positions: BTreeMap<String, usize> = with
        .ctes
        .iter()
        .enumerate()
        .map(|(i, c)| (c.name.value.clone(), i))
        .collect();
    let mut errors: Vec<String> = Vec::new();
    for (name, _, ctx) in collect_refs(query) {
        if ctx.table_arg {
            continue;
        }
        let Some(name) = one_part(&name) else {
            continue;
        };
        if name.starts_with("__lifted_subquery_") && !positions.contains_key(&name) {
            push_unique(
                &mut errors,
                format!("lifted CTE `{name}` is referenced but not defined"),
            );
            continue;
        }
        let Some(&position) = positions.get(&name) else {
            continue;
        };
        let (Some(owner), false) = (ctx.root_cte, ctx.nested_cte) else {
            continue;
        };
        let owner_name = &with.ctes[owner].name.value;
        if name == *owner_name && with.recursive {
            continue;
        }
        if position >= owner {
            push_unique(
                &mut errors,
                format!("CTE `{name}` is referenced before it is defined by `{owner_name}`"),
            );
        }
    }
    errors
}

fn push_unique(list: &mut Vec<String>, item: String) {
    if !list.contains(&item) {
        list.push(item);
    }
}

/// Whether a bare identifier spelled `name` is used as a value outside root CTE `skip`
/// (a table passed to a function by name).
pub(crate) fn named_as_value(query: &Query, name: &str, skip: Option<usize>) -> bool {
    let count = |q: &Query| -> usize {
        let mut n = 0;
        let _ = kumosql_sql::visit_query_exprs_cf(q, &mut |e| {
            if matches!(e, Expr::Identifier(i) if i.value == name) {
                n += 1;
            }
            std::ops::ControlFlow::<()>::Continue(())
        });
        n
    };
    let skipped = skip
        .and_then(|i| query.with.as_ref()?.ctes.get(i))
        .map(|cte| count(&cte.query))
        .unwrap_or(0);
    let mut seen = 0;
    kumosql_sql::visit_query_exprs_cf(query, &mut |e| {
        if matches!(e, Expr::Identifier(i) if i.value == name) {
            seen += 1;
            if seen > skipped {
                return std::ops::ControlFlow::Break(());
            }
        }
        std::ops::ControlFlow::Continue(())
    })
    .is_break()
}

/// Whether a query holds pipe syntax anywhere.
pub(crate) fn uses_pipe_syntax(statement: &Statement) -> bool {
    struct Pipes(bool);
    impl Visitor for Pipes {
        fn visit_query(&mut self, q: &Query) {
            if q.is_pipe() {
                self.0 = true;
            }
        }
    }
    let mut p = Pipes(false);
    walk_statement(statement, &mut p);
    p.0
}

/// Split an `AND` chain into its conjuncts, as written.
pub(crate) fn conjuncts(expr: &Expr) -> Vec<Expr> {
    let parts = expr.split_chain_as_written(BinaryOperator::And);
    parts.into_iter().cloned().collect()
}

/// `a AND b AND ...`, parenthesizing `OR` operands, or `None` for no conjuncts.
pub(crate) fn and_all(items: Vec<Expr>) -> Option<Expr> {
    Expr::and_all(items.into_iter().map(Expr::parenthesized_if_or))
}

/// Why two evaluations of what was scanned can differ within one run, or `None`. Routine calls,
/// `LIMIT` and where a table is read from are the caller's question.
pub fn value_variation(scan: &Nondeterminism) -> Option<String> {
    let ties = scan.positional_windows.first().or(scan.row_frames.first());
    scan.blocking()
        .into_iter()
        .next()
        .or_else(|| (scan.stable.first()).map(|s| format!("value nondeterminism: {s}")))
        .or_else(|| ties.map(|s| format!("depends on how ties are broken: {s}")))
}

/// Whether an expression holds a function call whose value changes between evaluations or
/// depends on the order of rows (`RAND()`, `CURRENT_TIMESTAMP()`, `ANY_VALUE`, ...).
pub(crate) fn expr_is_volatile(expr: &Expr) -> bool {
    value_variation(&kumosql_prover::volatile::scan_expr(expr)).is_some()
}

/// [`expr_is_volatile`] for a whole query.
pub(crate) fn query_is_volatile(query: &Query) -> bool {
    value_variation(&kumosql_prover::volatile::scan_query(query)).is_some()
}

/// Whether an expression holds a subquery.
pub(crate) fn has_subquery(expr: &Expr) -> bool {
    kumosql_prover::util::contains_subquery(expr)
}

/// Whether an expression holds an aggregate call.
pub(crate) fn has_aggregate(expr: &Expr) -> bool {
    kumosql_prover::util::contains_aggregate(expr)
}

/// Whether an expression holds a window call.
pub(crate) fn has_window(expr: &Expr) -> bool {
    kumosql_prover::util::contains_window(expr)
}

/// The column parts of a column reference (`a`, `t.a`), or `None`.
pub(crate) fn column_parts(expr: &Expr) -> Option<Vec<String>> {
    match expr {
        Expr::Identifier(i) => Some(vec![i.value.clone()]),
        Expr::CompoundIdentifier(parts) => Some(parts.iter().map(|p| p.value.clone()).collect()),
        _ => None,
    }
}

/// Call `f` on every column reference of an expression that belongs to the expression's own
/// scope (not those inside subqueries).
pub(crate) fn for_each_column_mut(expr: &mut Expr, f: &mut dyn FnMut(&mut Expr)) {
    kumosql_sql::walk_expr_mut(expr, false, &mut |e| {
        if matches!(e, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
            f(e)
        }
    });
}

/// The column references of an expression's own scope.
pub(crate) fn columns_of(expr: &Expr) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let _ = kumosql_sql::walk_expr_cf(expr, false, &mut |e| {
        if let Some(p) = column_parts(e) {
            out.push(p);
        }
        std::ops::ControlFlow::<()>::Continue(())
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_class_of_the_prover_scan_counts_as_variation() {
        // no `..`: a class added to the scan fails to build here until it is placed
        let Nondeterminism {
            per_row: _,
            stable: _,
            order_dependent: _,
            approximate: _,
            positional_windows: _,
            row_frames: _,
            sampling: _,
            system: _,
            // judged by the callers that doubt routines or `LIMIT`
            routines: _,
            inner_limits: _,
        } = Nondeterminism::default();
        let site = || vec!["f()".to_string()];
        let mut scans: [Nondeterminism; 8] = Default::default();
        scans[0].per_row = site();
        scans[1].stable = site();
        scans[2].order_dependent = site();
        scans[3].approximate = site();
        scans[4].positional_windows = site();
        scans[5].row_frames = site();
        scans[6].sampling = true;
        scans[7].system = site();
        for scan in scans {
            assert!(value_variation(&scan).is_some(), "{scan:?}");
        }
        assert_eq!(value_variation(&Nondeterminism::default()), None);
    }
}

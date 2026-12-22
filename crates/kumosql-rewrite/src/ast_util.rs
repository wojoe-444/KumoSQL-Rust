//! Syntax-tree helpers the rules share: where a statement keeps its query, every table reference
//! with the position it sits in, nested `WITH` detection, CTE dependency checks and a walk over
//! every query of a statement.

use std::collections::BTreeMap;
use std::ops::ControlFlow;

use kumosql_prover::volatile::Nondeterminism;
use kumosql_sql::ast::*;
use kumosql_sql::expr_walk::PartMut;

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
    let _ = PartMut::Query(query).visit_parts::<()>(&mut |child| {
        match child {
            PartMut::With(with) => {
                for (index, cte) in with.ctes.iter_mut().enumerate() {
                    let ctx = RefCtx {
                        root_cte: Some(index),
                        ..base
                    };
                    refs_in(PartMut::Query(&mut cte.query), ctx, f);
                }
            }
            child => refs_in_child(false, child, base, f),
        }
        ControlFlow::Continue(())
    });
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

/// Every table reference inside one node, which sits at `ctx`.
fn refs_in(part: PartMut<'_>, ctx: RefCtx, f: &mut dyn FnMut(&mut TableFactor, &RefCtx)) {
    match part {
        PartMut::TableArg(name) => {
            // `TABLE t` is a read of t: visit it as a table factor and write back a rename
            let mut factor = TableFactor::table(name.clone(), None);
            let here = RefCtx {
                plain: false,
                table_arg: true,
                ..ctx
            };
            f(&mut factor, &here);
            if let TableFactor::Table { name: renamed, .. } = factor {
                *name = renamed;
            }
        }
        PartMut::Factor(factor @ TableFactor::Table { .. }) => {
            let _ = PartMut::Factor(factor).visit_parts::<()>(&mut |child| {
                refs_in(child, ctx, f);
                ControlFlow::Continue(())
            });
            let versioned = matches!(factor, TableFactor::Table { system_time, sample, .. }
                if system_time.is_some() || sample.is_some());
            let here = RefCtx {
                plain: ctx.plain && !versioned,
                ..ctx
            };
            f(factor, &here);
        }
        part => {
            let lists_plain = matches!(
                part,
                PartMut::Select(_) | PartMut::Factor(TableFactor::NestedJoin { .. })
            );
            let ctx = RefCtx {
                nested_cte: ctx.nested_cte || matches!(part, PartMut::With(_)),
                ..ctx
            };
            let _ = part.visit_parts::<()>(&mut |child| {
                refs_in_child(lists_plain, child, ctx, f);
                ControlFlow::Continue(())
            });
        }
    }
}

/// A `FROM` item is plain only where a `SELECT` or a parenthesized join lists it: a pipe
/// query's own factors and the input of a `PIVOT`-like operator are not.
fn refs_in_child(
    lists_plain: bool,
    child: PartMut<'_>,
    ctx: RefCtx,
    f: &mut dyn FnMut(&mut TableFactor, &RefCtx),
) {
    let plain = ctx.plain && (lists_plain || !matches!(child, PartMut::Factor(_)));
    refs_in(child, RefCtx { plain, ..ctx }, f);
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

    #[test]
    fn every_reference_is_listed_in_order_with_where_it_sits() {
        let refs = |sql: &str| -> Vec<String> {
            let query = kumosql_sql::parse_query(sql).unwrap();
            collect_refs(&query)
                .into_iter()
                .map(|(name, _, ctx)| {
                    let mut text = name.parts().join(".");
                    if let Some(i) = ctx.root_cte {
                        text += &format!(" cte{i}");
                    }
                    for (on, word) in [
                        (ctx.nested_cte, " nested"),
                        (ctx.plain, " plain"),
                        (ctx.table_arg, " arg"),
                    ] {
                        text += if on { word } else { "" };
                    }
                    text
                })
                .collect()
        };
        assert_eq!(
            refs(
                "WITH c AS (WITH n AS (SELECT 1 AS k FROM a) SELECT k FROM n), d AS (SELECT 1 FROM b) \
                 SELECT (SELECT MAX(k) FROM p) FROM c JOIN (d CROSS JOIN e) ON c.k IN (SELECT k FROM o) \
                 WHERE EXISTS (SELECT 1 FROM w) GROUP BY (SELECT k FROM g) HAVING (SELECT TRUE FROM h) \
                 ORDER BY (SELECT k FROM s)"
            ),
            [
                "a cte0 nested plain",
                "n cte0 plain",
                "b cte1 plain",
                "p plain",
                "c plain",
                "d plain",
                "e plain",
                "o plain",
                "w plain",
                "h plain",
                "g plain",
                "s plain"
            ]
        );
        // a version, a sample, a pivoted input, a TABLE argument and a pipe query's own tables
        assert_eq!(
            refs("SELECT 1 FROM a FOR SYSTEM_TIME AS OF (SELECT MAX(ts) FROM v), b TABLESAMPLE SYSTEM (1 PERCENT)"),
            ["v plain", "a", "b"]
        );
        assert_eq!(
            refs("SELECT 1 FROM (SELECT x, y FROM a) PIVOT(SUM(x) FOR y IN (1, 2)), b"),
            ["a", "b plain"]
        );
        assert_eq!(
            refs("SELECT 1 FROM f(TABLE a, (SELECT 1 FROM b))"),
            ["a arg", "b plain"]
        );
        assert_eq!(
            refs("FROM a |> JOIN b USING (k) |> WHERE k IN (SELECT k FROM c)"),
            ["a", "b", "c plain"]
        );
    }
}

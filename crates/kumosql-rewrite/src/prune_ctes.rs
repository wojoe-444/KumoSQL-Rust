//! Drop the columns of a CTE that nothing reads.
//!
//! `WITH r AS (SELECT a, b, c FROM t) SELECT a, b FROM r` becomes
//! `WITH r AS (SELECT a, b FROM t) SELECT a, b FROM r`. CTEs are visited from the last to the
//! first, so a column that only a dropped column read goes too.
//!
//! "Read" is deliberately broad: a column stays when its name appears anywhere outside its own
//! CTE, whatever table it belongs to there. A CTE is left alone when:
//!
//! * the `WITH` is `RECURSIVE`, the query has a nested `WITH` or pipe syntax, or a name is read
//!   before its definition;
//! * its body is not one plain `SELECT`: `DISTINCT`, a set operation (positional columns),
//!   `SELECT AS STRUCT/VALUE`, a `*` item, `GROUP BY ALL` or two columns of one name;
//! * a reader takes its columns without naming them: `*` or `x.*`, a `NATURAL` join, the whole
//!   row as a value (`TO_JSON_STRING(r)`, `SELECT r`), a `TABLE` argument, `PIVOT` and other
//!   operators that are not a plain `FROM`/`JOIN`.
//!
//! A column that decides which or how many rows the CTE returns stays: one its own `GROUP BY`,
//! `HAVING`, `QUALIFY` or `ORDER BY` names (by alias or ordinal; later ordinals are renumbered),
//! the last aggregate of a query without `GROUP BY`, a call that may be a user-defined aggregate
//! there, `UNNEST`, and the last window function a `QUALIFY` needs. At least one column stays.

use std::collections::BTreeSet;

use kumosql_prover::volatile::{classify, is_aggregate_name, Volatility};
use kumosql_sql::ast::*;

use crate::ast_util::{collect_refs, has_nested_with, one_part};
use crate::engine::{RewriteRule, StatementRewrite};

/// Drop unused CTE columns.
#[derive(Debug, Clone, Copy, Default)]
pub struct PruneUnusedCteColumnsRule;

impl RewriteRule for PruneUnusedCteColumnsRule {
    fn name(&self) -> &str {
        "prune_unused_cte_columns"
    }

    fn summary(&self) -> &str {
        "Drop CTE columns that no reader names"
    }

    fn keep_sqlx_expressions(&self) -> bool {
        true
    }

    fn rewrite_statement(
        &self,
        statement: &mut Statement,
        _index: usize,
    ) -> Result<StatementRewrite, String> {
        if !crate::ast_util::cte_dependency_errors(statement).is_empty() {
            return Ok(StatementRewrite::none());
        }
        let Some(query) = crate::ast_util::statement_query_mut(statement) else {
            return Ok(StatementRewrite::none());
        };
        Ok(StatementRewrite::changed(prune_cte_columns(query)))
    }
}

/// Drop the unused columns of the root CTEs of `query`; how many were dropped.
pub(crate) fn prune_cte_columns(query: &mut Query) -> usize {
    let Some(with) = &query.with else {
        return 0;
    };
    if with.recursive || has_nested_with(query) || has_pipes(query) {
        return 0;
    }
    let names: Vec<String> = with
        .ctes
        .iter()
        .map(|c| c.name.value.to_lowercase())
        .collect();
    if names.iter().collect::<BTreeSet<_>>().len() != names.len() {
        return 0;
    }
    (0..names.len())
        .rev()
        .map(|index| prune_one(query, index, &names[index]))
        .sum()
}

fn has_pipes(query: &Query) -> bool {
    struct Pipes(bool);
    impl Visitor for Pipes {
        fn visit_query(&mut self, q: &Query) {
            self.0 |= !q.pipes.is_empty() || matches!(q.body, SetExpr::From(_));
        }
    }
    let mut found = Pipes(false);
    walk_query(query, &mut found);
    found.0
}

/// Prune CTE `index`, named `name` (lower case).
fn prune_one(query: &mut Query, index: usize, name: &str) -> usize {
    let Some(cte) = query.with.as_ref().and_then(|w| w.ctes.get(index)) else {
        return 0;
    };
    let SetExpr::Select(select) = &cte.query.body else {
        return 0;
    };
    if select.distinct
        || select.select_as.is_some()
        || matches!(select.group_by, Some(GroupBy::All))
    {
        return 0;
    }
    let mut columns = Vec::with_capacity(select.projection.len());
    for item in &select.projection {
        let SelectItem::Expr { expr, .. } = item else {
            return 0;
        };
        columns.push((item.output_name().map(|n| n.to_lowercase()), expr));
    }
    let named: Vec<&String> = columns.iter().filter_map(|(n, _)| n.as_ref()).collect();
    if named.iter().collect::<BTreeSet<_>>().len() != named.len() {
        return 0;
    }
    let Some(used) = names_read(query, index, name) else {
        return 0;
    };
    let cte = &query.with.as_ref().expect("checked").ctes[index];

    // what the CTE's own clauses name, by alias or by ordinal
    let mut own = BTreeSet::new();
    let mut ordinals = BTreeSet::new();
    let mut clauses: Vec<&Expr> = Vec::new();
    clauses.extend(&select.having);
    clauses.extend(&select.qualify);
    for window in &select.window {
        clauses.extend(&window.spec.partition_by);
        clauses.extend(window.spec.order_by.iter().map(|o| &o.expr));
    }
    if let Some(GroupBy::Items(items)) = &select.group_by {
        for item in items {
            match item {
                GroupByItem::Expr(e) => {
                    ordinals.extend(ordinal(e));
                    clauses.push(e);
                }
                // an ordinal inside a grouping set is not renumbered here
                other => {
                    let mut numbered = false;
                    group_exprs(other, &mut |e| {
                        numbered |= ordinal(e).is_some();
                        identifiers(e, &mut own);
                    });
                    if numbered {
                        return 0;
                    }
                }
            }
        }
    }
    for o in &cte.query.order_by {
        ordinals.extend(ordinal(&o.expr));
        clauses.push(&o.expr);
    }
    for e in clauses {
        identifiers(e, &mut own);
    }

    let grouped = select.group_by.is_some();
    let mut keep: Vec<bool> = columns
        .iter()
        .enumerate()
        .map(|(i, (name, expr))| {
            let named = name
                .as_ref()
                .is_some_and(|n| used.contains(n) || own.contains(n));
            named
                || ordinals.contains(&(i as i64 + 1))
                || has_call(expr, |f| f == "UNNEST" || f == "EXPLODE")
                // without GROUP BY a user-defined aggregate would make this one row
                || (!grouped && may_be_aggregate(expr))
        })
        .collect();
    // without GROUP BY the aggregates make the query return one row
    if !grouped {
        keep_one(&mut keep, &columns, is_aggregate);
    }
    // QUALIFY needs a window function in itself or in the SELECT list
    if select.qualify.as_ref().is_some_and(|q| !has_window(q)) {
        keep_one(&mut keep, &columns, has_window);
    }
    if !keep.iter().any(|k| *k) {
        keep[0] = true;
    }
    let dropped = keep.iter().filter(|k| !**k).count();
    if dropped == 0 {
        return 0;
    }

    let renumber = |e: &mut Expr| {
        if let Some(n) = ordinal(e) {
            if n >= 1 && (n as usize) <= keep.len() {
                let new = keep[..n as usize].iter().filter(|k| **k).count();
                *e = Expr::Literal(Literal::int(new as i64));
            }
        }
    };
    let cte = &mut query.with.as_mut().expect("checked").ctes[index];
    for o in &mut cte.query.order_by {
        renumber(&mut o.expr);
    }
    let SetExpr::Select(select) = &mut cte.query.body else {
        unreachable!("checked above");
    };
    if let Some(GroupBy::Items(items)) = &mut select.group_by {
        for item in items {
            if let GroupByItem::Expr(e) = item {
                renumber(e);
            }
        }
    }
    let mut kept = keep.iter();
    select
        .projection
        .retain(|_| *kept.next().expect("one flag per item"));
    dropped
}

/// Every name read outside CTE `index`, lower case. `None` when a reader takes columns without
/// naming them.
fn names_read(query: &Query, index: usize, name: &str) -> Option<BTreeSet<String>> {
    // the range variables the CTE is read under, itself included
    let mut aliases = BTreeSet::from([name.to_string()]);
    let mut read = false;
    let mut used = BTreeSet::new();
    for (table, alias, ctx) in collect_refs(query) {
        match one_part(&table) {
            Some(part) if part.to_lowercase() == name => {
                // in its own body or before it, the name is some other table
                if !ctx.plain || ctx.table_arg || ctx.root_cte.is_some_and(|i| i <= index) {
                    return None;
                }
                read = true;
                aliases.extend(alias.map(|a| a.value.to_lowercase()));
            }
            Some(_) => {}
            // `FROM r, r.items`: an array path reads a column
            None => used.extend(table.parts().iter().map(|p| p.to_lowercase())),
        }
    }
    if !read {
        return None;
    }

    let mut outside = query.clone();
    outside.with.as_mut()?.ctes.drain(..=index);

    struct Readers<'a> {
        name: &'a str,
        aliases: &'a BTreeSet<String>,
        used: &'a mut BTreeSet<String>,
        unnamed: bool,
    }
    impl Visitor for Readers<'_> {
        fn visit_select(&mut self, select: &Select) {
            let reads = select.from.iter().any(|t| reads_table(t, self.name));
            for item in &select.projection {
                match item {
                    SelectItem::Wildcard(_) => self.unnamed |= reads,
                    SelectItem::QualifiedWildcard { qualifier, .. } => {
                        let mut parts = BTreeSet::new();
                        identifiers(qualifier, &mut parts);
                        self.unnamed |= !parts.is_disjoint(self.aliases);
                    }
                    SelectItem::Expr { .. } => {}
                }
            }
            for twj in &select.from {
                self.joins(twj);
            }
        }
    }
    impl Readers<'_> {
        fn joins(&mut self, twj: &TableWithJoins) {
            if let TableFactor::NestedJoin { table, .. } = &twj.relation {
                self.joins(table);
            }
            for join in &twj.joins {
                self.unnamed |= join.natural;
                if let JoinConstraint::Using(columns) = &join.constraint {
                    self.used
                        .extend(columns.iter().map(|c| c.value.to_lowercase()));
                }
                if let TableFactor::NestedJoin { table, .. } = &join.relation {
                    self.joins(table);
                }
            }
        }
    }
    let mut readers = Readers {
        name,
        aliases: &aliases,
        used: &mut used,
        unnamed: false,
    };
    walk_query(&outside, &mut readers);
    if readers.unnamed {
        return None;
    }

    let mut whole_row = false;
    outside.walk_exprs(|e| {
        match e {
            Expr::Identifier(i) => whole_row |= aliases.contains(&i.value.to_lowercase()),
            _ => {}
        }
        identifier(e, &mut used);
    });
    (!whole_row).then_some(used)
}

fn reads_table(twj: &TableWithJoins, name: &str) -> bool {
    std::iter::once(&twj.relation)
        .chain(twj.joins.iter().map(|j| &j.relation))
        .any(|factor| match factor {
            TableFactor::Table { name: table, .. } => {
                one_part(table).is_some_and(|p| p.to_lowercase() == name)
            }
            TableFactor::NestedJoin { table, .. } => reads_table(table, name),
            _ => false,
        })
}

/// The name parts of `e` itself (a quoted `` `a.b` `` counts as both).
fn identifier(e: &Expr, names: &mut BTreeSet<String>) {
    let parts: &[Ident] = match e {
        Expr::Identifier(i) => std::slice::from_ref(i),
        Expr::CompoundIdentifier(parts) => parts,
        _ => return,
    };
    for part in parts {
        names.extend(part.value.split('.').map(str::to_lowercase));
    }
}

/// [`identifier`] over `e` and everything in it, subqueries included.
fn identifiers(e: &Expr, names: &mut BTreeSet<String>) {
    let probe = Query::from_select(Select::new(vec![SelectItem::expr(e.clone(), None)]));
    probe.walk_exprs(|e| identifier(e, names));
}

fn group_exprs(item: &GroupByItem, f: &mut dyn FnMut(&Expr)) {
    match item {
        GroupByItem::Expr(e) => f(e),
        GroupByItem::Rollup(es) | GroupByItem::Cube(es) => es.iter().for_each(f),
        GroupByItem::GroupingSets(items) => {
            for i in items {
                group_exprs(i, f);
            }
        }
        GroupByItem::Empty => {}
    }
}

fn ordinal(e: &Expr) -> Option<i64> {
    match e {
        Expr::Literal(literal) => (1..=10_000).find(|n| *literal == Literal::int(*n)),
        _ => None,
    }
}

/// Whether a function call of `expr` (subqueries aside) satisfies `test` by its upper-case name.
fn has_call(expr: &Expr, test: impl Fn(&str) -> bool) -> bool {
    let mut found = false;
    expr.walk_shallow(&mut |e| {
        if let Expr::Function(f) = e {
            found |= test(&f.upper_name());
        }
        true
    });
    found
}

/// A built-in aggregate call that is not a window call.
fn is_aggregate(expr: &Expr) -> bool {
    let mut found = false;
    expr.walk_shallow(&mut |e| {
        if let Expr::Function(f) = e {
            found |= f.over.is_none() && is_aggregate_name(&f.upper_name());
        }
        true
    });
    found
}

/// A call that is not known to be scalar: it may be a user-defined aggregate.
fn may_be_aggregate(expr: &Expr) -> bool {
    let mut found = false;
    expr.walk_shallow(&mut |e| {
        if let Expr::Function(f) = e {
            let name = f.upper_name();
            found |= f.over.is_none()
                && !is_aggregate_name(&name)
                && classify(&name) == Volatility::Routine;
        }
        true
    });
    found
}

fn has_window(expr: &Expr) -> bool {
    let mut found = false;
    expr.walk_shallow(&mut |e| {
        if let Expr::Function(f) = e {
            found |= f.over.is_some();
        }
        true
    });
    found
}

/// When no kept column satisfies `test` but some column does, keep the first that does.
fn keep_one(keep: &mut [bool], columns: &[(Option<String>, &Expr)], test: fn(&Expr) -> bool) {
    if columns
        .iter()
        .zip(keep.iter())
        .any(|(c, k)| *k && test(c.1))
    {
        return;
    }
    if let Some(i) = columns.iter().position(|c| test(c.1)) {
        keep[i] = true;
    }
}

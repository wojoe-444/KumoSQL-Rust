//! Rules for a derived table that is a `UNION ALL` of plain selects.
//!
//! * **Unused column pruning.** A column of `(SELECT a, b FROM t UNION ALL SELECT a, b FROM u) AS d`
//!   that the reading query never names is dropped from every branch. The branches keep their rows
//!   (`UNION ALL`, no `DISTINCT`), so the other columns do not change; only a branch column that
//!   cannot raise an error is dropped.
//! * **Aggregate pull-up.** `SELECT k, SUM(c) FROM (SELECT k, COUNT(x) AS c FROM t GROUP BY k UNION
//!   ALL SELECT k, COUNT(x) FROM u GROUP BY k) AS d GROUP BY k` reads the same rows as `SELECT k,
//!   COUNT(x) FROM (SELECT k, x FROM t UNION ALL SELECT k, x FROM u) AS d GROUP BY k`. A count is
//!   the sum of the counts of its parts, a minimum the minimum of the minimums. The rule is
//!   deliberately narrow:
//!   * the outer aggregate is `SUM` over a branch `COUNT`, `MIN` over `MIN` or `MAX` over `MAX`,
//!     with no `DISTINCT`, ordering, limit or window (`COUNT(DISTINCT x)` is not additive);
//!   * the outer query groups by key columns of the branches (a `SUM` of counts over no groups is
//!     `NULL`, a `COUNT` is `0`, so a global aggregate stays as written);
//!   * no other use of a branch aggregate column (a filter on a count filters groups, not rows) and
//!     no aggregate over a key column (it sums once per group, not once per row);
//!   * `SUM`, `AVG` and the like are not pulled up: partial integer sums can overflow where the
//!     total does not, and float sums depend on the order of the additions.

use std::collections::HashSet;

use super::*;
use crate::util::contains_subquery;
use crate::volatile::{is_aggregate_call, scan_expr};

/// The branches of a `UNION ALL` of plain selects, in order (one select is one branch).
fn union_all_branches(body: &SetExpr) -> Option<Vec<&Select>> {
    match body {
        SetExpr::Select(s) => Some(vec![s]),
        SetExpr::SetOperation {
            op: SetOperator::Union,
            quantifier: SetQuantifier::All,
            mode: None,
            corresponding: None,
            left,
            right,
        } => {
            let mut out = union_all_branches(left)?;
            out.extend(union_all_branches(right)?);
            Some(out)
        }
        _ => None,
    }
}

/// A derived table that is a `UNION ALL` of two or more selects with explicit columns: its alias
/// and branches.
fn union_source(factor: &TableFactor) -> Option<(String, Vec<&Select>)> {
    let TableFactor::Derived {
        subquery,
        alias: Some(alias),
        sample: None,
    } = factor
    else {
        return None;
    };
    if subquery.with.is_some()
        || !subquery.order_by.is_empty()
        || subquery.limit.is_some()
        || !subquery.pipes.is_empty()
    {
        return None;
    }
    let branches = union_all_branches(&subquery.body)?;
    if branches.len() < 2 {
        return None;
    }
    let width = branches[0].projection.len();
    let plain = branches.iter().all(|b| {
        !b.distinct
            && b.select_as.is_none()
            && b.qualify.is_none()
            && b.window.is_empty()
            && b.projection.len() == width
            && b.projection
                .iter()
                .all(|i| matches!(i, SelectItem::Expr { .. }))
    });
    // names come from the first branch; they must be explicit and distinct
    let names = column_names(branches[0])?;
    let mut seen = HashSet::new();
    (plain && names.iter().all(|n| seen.insert(n.clone()))).then(|| (alias.value.clone(), branches))
}

/// The explicit lower-case names of a select's columns.
fn column_names(s: &Select) -> Option<Vec<String>> {
    s.projection
        .iter()
        .map(|i| match i {
            SelectItem::Expr {
                alias: Some(alias), ..
            } => Some(alias.value.to_lowercase()),
            _ => None,
        })
        .collect()
}

fn item_expr(s: &Select, position: usize) -> &Expr {
    match &s.projection[position] {
        SelectItem::Expr { expr, .. } => expr,
        _ => unreachable!("union branches hold expression items only"),
    }
}

/// A projected expression whose evaluation cannot fail, so dropping it changes nothing.
fn droppable(e: &Expr) -> bool {
    if cannot_fail(e) {
        return true;
    }
    match e.unnested() {
        Expr::Function(f) => {
            matches!(f.upper_name().as_str(), "MIN" | "MAX")
                && is_plain_call(f)
                && f.args.len() == 1
                && matches!(&f.args[0], FunctionArg::Expr(x) if cannot_fail(x))
        }
        _ => false,
    }
}

/// A projected expression that can leave branch `b` without changing which rows `b` returns: it
/// cannot fail, and the branch's row shape does not depend on it. `GROUP BY ALL` groups by the
/// projected columns that are not aggregates, and an aggregate makes a select without `GROUP BY`
/// or `HAVING` return one grand-total row (`SELECT 1 AS k, COUNT(*) AS c FROM t` is one row,
/// `SELECT 1 AS k FROM t` one row per row of `t`), so neither may be dropped there.
fn droppable_from(b: &Select, e: &Expr) -> bool {
    droppable(e)
        && !matches!(b.group_by, Some(GroupBy::All))
        && (b.group_by.is_some() || b.having.is_some() || !contains_aggregate(e))
}

/// A call without `DISTINCT`, null treatment, `HAVING`, ordering, limit or window.
fn is_plain_call(f: &Function) -> bool {
    !f.distinct
        && f.null_treatment.is_none()
        && f.having.is_none()
        && f.order_by.is_empty()
        && f.limit.is_none()
        && f.over.is_none()
}

/// What a select reads of the derived table `alias`: the lower-case names of the columns it names;
/// `whole` when it can read the whole row (`alias`, `alias.*`).
struct Reads {
    alias: String,
    columns: HashSet<String>,
    whole: bool,
}

impl Visitor for Reads {
    fn visit_expr(&mut self, e: &Expr) {
        match e {
            Expr::Identifier(id) if id.value.eq_ignore_ascii_case(&self.alias) => self.whole = true,
            Expr::CompoundIdentifier(parts)
                if parts
                    .first()
                    .is_some_and(|p| p.value.eq_ignore_ascii_case(&self.alias)) =>
            {
                match parts.get(1) {
                    Some(column) => {
                        self.columns.insert(column.value.to_lowercase());
                    }
                    None => self.whole = true,
                }
            }
            _ => {}
        }
    }

    fn visit_select(&mut self, s: &Select) {
        for item in &s.projection {
            if let SelectItem::QualifiedWildcard { qualifier, .. } = item {
                match qualifier {
                    Expr::Identifier(q) if !q.value.eq_ignore_ascii_case(&self.alias) => {}
                    _ => self.whole = true,
                }
            }
        }
    }
}

/// The columns of `alias` that `s` reads, or `None` when it may read the whole row.
pub(super) fn columns_read(
    s: &Select,
    order_by: &[OrderByExpr],
    alias: &str,
) -> Option<HashSet<String>> {
    if s.projection
        .iter()
        .any(|i| matches!(i, SelectItem::Wildcard(_)))
    {
        return None;
    }
    let mut reads = Reads {
        alias: alias.to_string(),
        columns: HashSet::new(),
        whole: false,
    };
    walk_select(s, &mut reads);
    for o in order_by {
        walk_expr(&o.expr, &mut reads);
    }
    (!reads.whole).then_some(reads.columns)
}

/// How a branch column of a `UNION ALL` of grouped selects is built.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    /// A `GROUP BY` key in every branch.
    Key,
    /// `COUNT`, `MIN` or `MAX` of an argument in every branch.
    Aggregate(Kind),
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// `COUNT(*)` (`star`) or `COUNT(expr)`.
    Count {
        star: bool,
    },
    Min,
    Max,
}

/// The aggregate a branch item is, when it is one of the supported plain calls, with its argument.
fn branch_aggregate(e: &Expr) -> Option<(Kind, Option<&Expr>)> {
    let Expr::Function(f) = e else {
        return None;
    };
    if !is_plain_call(f) || f.args.len() != 1 {
        return None;
    }
    let arg = match &f.args[0] {
        FunctionArg::Wildcard => None,
        FunctionArg::Expr(x) => Some(x),
        _ => return None,
    };
    if let Some(x) = arg {
        if contains_aggregate(x)
            || contains_window(x)
            || contains_subquery(x)
            || !scan_expr(x).blocking().is_empty()
        {
            return None;
        }
    }
    match (f.upper_name().as_str(), arg) {
        ("COUNT", None) => Some((Kind::Count { star: true }, None)),
        ("COUNT", Some(x)) => Some((Kind::Count { star: false }, Some(x))),
        ("MIN", Some(x)) => Some((Kind::Min, Some(x))),
        ("MAX", Some(x)) => Some((Kind::Max, Some(x))),
        _ => None,
    }
}

/// The group keys of a branch as expressions; `None` for anything but a plain `GROUP BY` list.
fn branch_keys(b: &Select) -> Option<Vec<&Expr>> {
    let Some(GroupBy::Items(items)) = &b.group_by else {
        return None;
    };
    let keys: Option<Vec<&Expr>> = items
        .iter()
        .map(|i| match i {
            GroupByItem::Expr(e) => Some(e),
            _ => None,
        })
        .collect();
    keys.filter(|k| !k.is_empty())
}

/// Rewrites the aggregates and key reads of the outer query of a pull-up; `go` fails (and the
/// caller keeps nothing) on any use the rule does not cover.
struct Rewrite<'x> {
    alias: &'x str,
    names: &'x [String],
    new_names: &'x [String],
    roles: &'x [Role],
    used: HashSet<usize>,
}

impl Rewrite<'_> {
    /// The position of the union column `alias.column` names.
    fn column(&self, e: &Expr) -> Option<usize> {
        match e {
            Expr::CompoundIdentifier(parts)
                if parts.len() == 2 && parts[0].value.eq_ignore_ascii_case(self.alias) =>
            {
                let column = parts[1].value.to_lowercase();
                self.names.iter().position(|n| *n == column)
            }
            _ => None,
        }
    }

    fn go(&mut self, e: &mut Expr) -> bool {
        use kumosql_sql::{visit_expr_mut_top_down, TopDown};
        visit_expr_mut_top_down(e, false, &mut |e| match e {
            Expr::Function(f) if is_aggregate_call(f) => {
                let Some(FunctionArg::Expr(arg)) = f.args.first() else {
                    return TopDown::Break(());
                };
                let Some(p) = self.column(arg) else {
                    return TopDown::Break(());
                };
                let Role::Aggregate(kind) = self.roles[p] else {
                    return TopDown::Break(());
                };
                let fits = f.args.len() == 1
                    && is_plain_call(f)
                    && matches!(
                        (f.upper_name().as_str(), kind),
                        ("SUM", Kind::Count { .. }) | ("MIN", Kind::Min) | ("MAX", Kind::Max)
                    );
                if !fits {
                    return TopDown::Break(());
                }
                let read = compound(self.alias, &self.new_names[p]);
                match kind {
                    Kind::Count { star: true } => {
                        f.name = ObjectName::new(["COUNT"]);
                        f.args = vec![FunctionArg::Wildcard];
                    }
                    Kind::Count { star: false } => {
                        f.name = ObjectName::new(["COUNT"]);
                        f.args = vec![FunctionArg::Expr(read)];
                        self.used.insert(p);
                    }
                    Kind::Min | Kind::Max => {
                        f.args = vec![FunctionArg::Expr(read)];
                        self.used.insert(p);
                    }
                }
                TopDown::Skip
            }
            Expr::Identifier(id) if id.value.eq_ignore_ascii_case(self.alias) => TopDown::Break(()),
            Expr::CompoundIdentifier(parts)
                if parts
                    .first()
                    .is_some_and(|p| p.value.eq_ignore_ascii_case(self.alias)) =>
            {
                match self.column(e) {
                    Some(p) if self.roles[p] == Role::Key => {
                        self.used.insert(p);
                        TopDown::Skip
                    }
                    _ => TopDown::Break(()),
                }
            }
            _ => TopDown::Descend,
        })
        .is_continue()
    }
}

impl Canon<'_> {
    /// Drop the columns of a `UNION ALL` derived table that the select never reads.
    pub(super) fn prune_union_columns(&mut self, s: &mut Select, order_by: &[OrderByExpr]) {
        if !self.unresolved.is_empty() || !is_flat(s) {
            return;
        }
        for i in 0..s.from.len() {
            let Some((alias, branches)) = union_source(&s.from[i].relation) else {
                continue;
            };
            let Some(names) = column_names(branches[0]) else {
                continue;
            };
            let Some(read) = columns_read(s, order_by, &alias) else {
                continue;
            };
            let mut keep: Vec<bool> = (0..names.len())
                .map(|p| {
                    read.contains(&names[p])
                        || !branches.iter().all(|b| droppable_from(b, item_expr(b, p)))
                })
                .collect();
            if keep.iter().all(|k| *k) {
                continue;
            }
            if !keep.iter().any(|k| *k) {
                keep[0] = true;
            }
            let pruned: Vec<Select> = branches
                .iter()
                .map(|b| {
                    let mut nb = (*b).clone();
                    nb.projection = b
                        .projection
                        .iter()
                        .zip(&keep)
                        .filter(|(_, k)| **k)
                        .map(|(item, _)| item.clone())
                        .collect();
                    nb
                })
                .collect();
            let body = self.union_of(pruned);
            if let TableFactor::Derived { subquery, .. } = &mut s.from[i].relation {
                subquery.body = body;
            }
            self.step("unused UNION ALL columns pruned");
        }
    }

    fn union_of(&mut self, branches: Vec<Select>) -> SetExpr {
        let mut iter = branches.into_iter().map(|b| SetExpr::Select(Box::new(b)));
        let first = iter.next().expect("a branch");
        iter.fold(first, |acc, b| {
            self.canonical_set_op(SetOperator::Union, SetQuantifier::All, acc, b)
        })
    }

    /// Read `SUM(c)` over `COUNT` branches (and `MIN`, `MAX`) as the aggregate over the union of
    /// the branches' rows. See the module documentation.
    pub(super) fn pull_up_union_aggregates(
        &mut self,
        s: &mut Select,
        order_by: &mut [OrderByExpr],
    ) {
        if !self.unresolved.is_empty()
            || s.select_as.is_some()
            || s.qualify.is_some()
            || !s.window.is_empty()
            || s.from.len() != 1
            || !s.from[0].joins.is_empty()
        {
            return;
        }
        let Some((alias, branches)) = union_source(&s.from[0].relation) else {
            return;
        };
        let Some(names) = column_names(branches[0]) else {
            return;
        };
        // the outer query groups by key columns of the union
        let Some(GroupBy::Items(outer_keys)) = &s.group_by else {
            return;
        };
        if outer_keys.is_empty() {
            return;
        }
        let branch_key_lists: Vec<Option<Vec<&Expr>>> =
            branches.iter().map(|b| branch_keys(b)).collect();
        if branches.iter().zip(&branch_key_lists).any(|(b, keys)| {
            keys.as_ref()
                .is_none_or(|keys| keys.iter().any(|key| !cannot_fail(key)))
                || b.having.is_some()
                || b.from.is_empty()
        }) {
            return;
        }

        // what every branch column is
        let mut roles: Vec<Role> = Vec::new();
        let mut arguments: Vec<Vec<Expr>> = Vec::new();
        for p in 0..names.len() {
            let exprs: Vec<&Expr> = branches.iter().map(|b| item_expr(b, p)).collect();
            let is_key = exprs.iter().zip(&branch_key_lists).all(|(e, keys)| {
                keys.as_ref().is_some_and(|k| k.contains(e))
                    && !contains_aggregate(e)
                    && !contains_subquery(e)
                    && scan_expr(e).blocking().is_empty()
            });
            let aggregates: Option<Vec<(Kind, Option<&Expr>)>> =
                exprs.iter().map(|e| branch_aggregate(e)).collect();
            match aggregates {
                _ if is_key => {
                    roles.push(Role::Key);
                    arguments.push(Vec::new());
                }
                Some(aggs) if aggs.iter().all(|a| a.0 == aggs[0].0) => {
                    roles.push(Role::Aggregate(aggs[0].0));
                    arguments.push(
                        aggs.iter()
                            .map(|(_, arg)| {
                                arg.cloned()
                                    .unwrap_or_else(|| Expr::Literal(Literal::int(1)))
                            })
                            .collect(),
                    );
                }
                _ => {
                    roles.push(Role::Other);
                    arguments.push(Vec::new());
                }
            }
        }

        let mut rewrite = Rewrite {
            alias: &alias,
            names: &names,
            // an aggregate's argument keeps its own column name, as the plain union of rows names
            // it; any other argument keeps the name of the branch column
            new_names: &(0..names.len())
                .map(|p| match (roles[p], arguments[p].first()) {
                    (Role::Aggregate(_), Some(arg)) => match column_parts(arg.unnested()) {
                        Some(parts) if parts.len() == 2 => parts[1].to_lowercase(),
                        _ => names[p].clone(),
                    },
                    _ => names[p].clone(),
                })
                .collect::<Vec<_>>(),
            roles: &roles,
            used: HashSet::new(),
        };
        // every grouping column of the outer query is a key column
        for item in outer_keys {
            let GroupByItem::Expr(e) = item else {
                return;
            };
            match rewrite.column(e) {
                Some(p) if roles[p] == Role::Key => {
                    rewrite.used.insert(p);
                }
                _ => return,
            }
        }
        // rewrite every expression of the outer query; nothing is kept unless all of it fits
        let mut projection = s.projection.clone();
        let mut where_clause = s.where_clause.clone();
        let mut having = s.having.clone();
        let mut ordering: Vec<OrderByExpr> = order_by.to_vec();
        let mut exprs: Vec<&mut Expr> = Vec::new();
        for item in &mut projection {
            match item {
                SelectItem::Expr { expr, .. } => exprs.push(expr),
                _ => return,
            }
        }
        exprs.extend(where_clause.iter_mut());
        exprs.extend(having.iter_mut());
        exprs.extend(ordering.iter_mut().map(|o| &mut o.expr));
        for e in exprs {
            if contains_subquery(e) || contains_window(e) || !rewrite.go(e) {
                return;
            }
        }
        let used = rewrite.used;
        let new_names = rewrite.new_names;
        if (0..names.len()).any(|p| {
            roles[p] == Role::Other
                && branches
                    .iter()
                    .any(|branch| !droppable(item_expr(branch, p)))
        }) {
            return;
        }
        // the union of the branches' rows holds each key and each argument the query reads; the
        // star count needs no column
        let emitted: Vec<usize> = (0..names.len())
            .filter(|p| match roles[*p] {
                Role::Aggregate(Kind::Count { star: true }) | Role::Other => false,
                _ => used.contains(p),
            })
            .collect();
        let columns: Vec<String> = emitted
            .iter()
            .map(|p| match roles[*p] {
                Role::Key => names[*p].clone(),
                _ => new_names[*p].clone(),
            })
            .collect();
        let mut seen = HashSet::new();
        if emitted.is_empty() || !columns.iter().all(|c| seen.insert(c.clone())) {
            return;
        }
        let rows: Vec<Select> = branches
            .iter()
            .enumerate()
            .map(|(b, branch)| {
                let mut nb = (*branch).clone();
                nb.projection = emitted
                    .iter()
                    .zip(&columns)
                    .map(|(p, name)| SelectItem::Expr {
                        expr: match roles[*p] {
                            Role::Key => item_expr(branch, *p).clone(),
                            _ => arguments[*p][b].clone(),
                        },
                        alias: Some(Ident::new(name.clone())),
                    })
                    .collect();
                nb.group_by = None;
                nb.having = None;
                nb
            })
            .collect();
        let body = self.union_of(rows);
        s.projection = projection;
        s.where_clause = where_clause;
        s.having = having;
        for (slot, o) in order_by.iter_mut().zip(ordering) {
            *slot = o;
        }
        if let TableFactor::Derived { subquery, .. } = &mut s.from[0].relation {
            subquery.body = body;
        }
        self.step("aggregate pulled up across UNION ALL");
    }
}

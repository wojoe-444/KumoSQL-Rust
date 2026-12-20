//! Re-aggregation, nested `DISTINCT`, self joins on a unique key and a numbering window over a
//! unique partition.
//!
//! * **Rollup.** `SELECT g(d.k), SUM(d.s), SUM(d.n), MIN(d.lo), MAX(d.hi) FROM (SELECT k, j,
//!   SUM(x) AS s, COUNT(*) AS n, MIN(x) AS lo, MAX(x) AS hi FROM t WHERE p GROUP BY k, j) AS d
//!   GROUP BY g(d.k)` is `SELECT g(k), SUM(x), COUNT(*), MIN(x), MAX(x) FROM t WHERE p GROUP BY
//!   g(k)`: `SUM`, `MIN` and `MAX` are associative and ignore NULLs, so the total of partial totals
//!   over any partition of a group's rows is the total over its rows, and a `COUNT` (or `COUNTIF`)
//!   is the `SUM` of the partial counts. *Side conditions:* the derived table is one plain select
//!   with a plain, non-empty `GROUP BY` and no `DISTINCT`, `HAVING`, `QUALIFY`, window, `ORDER BY`,
//!   `LIMIT` or non-deterministic call; the outer select reads it alone, aggregates or groups, and
//!   has no window, `QUALIFY` or subquery; outside an aggregate the outer select reads only
//!   grouping-key columns of the derived table, and every key it reads compares by value identity
//!   (the premise of the grouping-key rules); each outer aggregate is `SUM` of a partial `SUM`
//!   (whose argument is not visibly `FLOAT64`: an undeclared type records the exact-operand
//!   premise), `SUM` of a partial `COUNT`/`COUNTIF` in a grouped select (every group then holds at
//!   least one partial count, so the sum is never NULL), `COALESCE(SUM(count), 0)` in a select
//!   without `GROUP BY` (the sum of no counts is NULL where the count is 0), `MIN` of a partial
//!   `MIN`, `MAX` of a partial `MAX`, or `MIN`, `MAX` or `COUNT(DISTINCT ...)` of key columns.
//!   Nothing else is decomposed: `COUNT(DISTINCT)`, `AVG`, `STDDEV` and other aggregates of
//!   partial results stay unmerged.
//! * **Nested `DISTINCT`.** A `DISTINCT` inside a derived table that a deduplicating select reads
//!   through inner joins and row-wise filters and projections is dropped: deduplicating once at
//!   the end gives the same set. A select deduplicates when it is `SELECT DISTINCT`, or groups or
//!   aggregates with only duplicate-insensitive aggregates (`MIN`, `MAX`, or `DISTINCT` ones). A
//!   `DISTINCT` under `COUNT(*)`, `SUM` or any other bag aggregate is never dropped. *Side
//!   conditions:* no window, `QUALIFY`, subquery or per-row volatile call in the outer select; the
//!   derived table has no `ORDER BY` or `LIMIT`. A select that only projects every column of one
//!   `DISTINCT` derived table, each once, takes the `DISTINCT` over: the derived table's rows were
//!   already distinct, so the projection keeps them distinct.
//! * **Self join on a unique key.** `FROM t AS a JOIN t AS b ON a.k = b.k` with `(k)` a declared
//!   unique key matches every row of `a` whose key is not NULL with exactly itself, so `b` is `a`
//!   filtered to `a.k IS NOT NULL` (the filter goes when `k` is declared NOT NULL). A `LEFT JOIN t
//!   AS b ON a.k = b.k` whose `ON` is exactly the key equalities, over a key declared NOT NULL,
//!   always matches the same row, so `b` is `a`. Every key column is compared with `=` between the
//!   two reads of the same base table, with a declared exact type; a key that is not declared
//!   unique (duplicates multiply rows), a nullable key under a `LEFT JOIN`, and any extra `ON`
//!   condition of the `LEFT JOIN` keep the join.
//! * **Numbering over a unique partition.** `QUALIFY ROW_NUMBER() OVER (PARTITION BY p ...) = 1`
//!   (or `RANK`, `DENSE_RANK`) over one base table keeps every row when `p` covers a declared
//!   unique key whose columns are declared NOT NULL and compare by value identity: each partition
//!   has one row. A NULL key would gather several rows into one partition, so a nullable key keeps
//!   the filter.

use super::*;
use crate::util::contains_subquery;

/// What an output column of a grouped derived table is.
#[derive(Debug, Clone)]
enum Column {
    /// A grouping key.
    Key(Expr),
    /// A plain aggregate call.
    Agg(Function),
    Other,
}

/// An aggregate call without a modifier a re-aggregation would have to preserve.
fn plain_aggregate(f: &Function) -> bool {
    crate::volatile::is_aggregate_call(f)
        && f.over.is_none()
        && f.null_treatment.is_none()
        && f.having.is_none()
        && f.order_by.is_empty()
        && f.limit.is_none()
}

fn single_arg(f: &Function) -> Option<&Expr> {
    match f.args.as_slice() {
        [FunctionArg::Expr(e)] => Some(e),
        _ => None,
    }
}

/// `SUM`/`COUNT`/`COUNTIF` without `DISTINCT`, or `MIN`/`MAX`: a partial aggregate that rolls up.
fn rollable(f: &Function) -> bool {
    if !plain_aggregate(f) {
        return false;
    }
    match f.upper_name().as_str() {
        "SUM" | "COUNTIF" => !f.distinct && single_arg(f).is_some(),
        "COUNT" => {
            !f.distinct
                && (matches!(f.args.as_slice(), [FunctionArg::Wildcard]) || single_arg(f).is_some())
        }
        "MIN" | "MAX" => single_arg(f).is_some(),
        _ => false,
    }
}

fn simple_operand(e: &Expr) -> Expr {
    if matches!(
        e,
        Expr::Identifier(_)
            | Expr::CompoundIdentifier(_)
            | Expr::Literal(_)
            | Expr::Function(_)
            | Expr::Nested(_)
    ) {
        e.clone()
    } else {
        Expr::Nested(Box::new(e.clone()))
    }
}

fn derived_column<'e>(e: &'e Expr, alias: &str) -> Option<&'e str> {
    match e.unnested() {
        Expr::CompoundIdentifier(parts) if parts.len() == 2 && parts[0].value == alias => {
            Some(parts[1].value.as_str())
        }
        _ => None,
    }
}

fn is_zero(e: &Expr) -> bool {
    matches!(e.unnested(), Expr::Literal(Literal::Int(n)) if n == "0")
}

fn volatile_free(e: &Expr) -> bool {
    let found = crate::volatile::scan_expr(e);
    found.per_row.is_empty() && found.routines.is_empty() && found.system.is_empty()
}

/// The derived table's columns when it is a plain grouped select that rolls up.
fn grouped_columns(q: &Query) -> Option<(&Select, Vec<(String, Column)>)> {
    if q.with.is_some() || !q.order_by.is_empty() || q.limit.is_some() || !q.pipes.is_empty() {
        return None;
    }
    let SetExpr::Select(inner) = &q.body else {
        return None;
    };
    if inner.distinct
        || inner.select_as.is_some()
        || inner.having.is_some()
        || inner.qualify.is_some()
        || !inner.window.is_empty()
        || inner.from.is_empty()
    {
        return None;
    }
    let Some(GroupBy::Items(items)) = &inner.group_by else {
        return None;
    };
    let keys: Option<Vec<&Expr>> = items
        .iter()
        .map(|i| match i {
            GroupByItem::Expr(e) => Some(e),
            _ => None,
        })
        .collect();
    let keys = keys?;
    if keys.is_empty() {
        return None;
    }
    let scan = crate::volatile::scan_query(q);
    if !scan.per_row.is_empty() || !scan.routines.is_empty() || scan.sampling {
        return None;
    }
    let mut columns: Vec<(String, Column)> = Vec::new();
    for item in &inner.projection {
        let SelectItem::Expr {
            expr,
            alias: Some(name),
        } = item
        else {
            return None;
        };
        if columns.iter().any(|(n, _)| *n == name.value) || contains_window(expr) {
            return None;
        }
        let column = if keys.iter().any(|k| k.unnested() == expr.unnested()) {
            Column::Key(expr.clone())
        } else {
            match expr.unnested() {
                Expr::Function(f) if rollable(f) => Column::Agg((**f).clone()),
                _ => Column::Other,
            }
        };
        columns.push((name.value.clone(), column));
    }
    Some((inner, columns))
}

/// How the outer select rolls the derived table up.
struct Rollup<'c> {
    alias: String,
    columns: &'c [(String, Column)],
    grouped: bool,
    /// Grouping keys read by the outer select.
    keys: Vec<Expr>,
    /// Partial `SUM`s merged (their argument types decide a premise).
    sums: Vec<Expr>,
}

impl Rollup<'_> {
    fn column(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|(n, _)| n == name).map(|(_, c)| c)
    }

    fn key(&mut self, e: &Expr) -> Option<Expr> {
        let name = derived_column(e, &self.alias)?;
        let Some(Column::Key(k)) = self.column(name).cloned() else {
            return None;
        };
        self.keys.push(k.clone());
        Some(simple_operand(&k))
    }

    /// The partial aggregate an outer argument names.
    fn partial(&self, e: &Expr) -> Option<Function> {
        let name = derived_column(e, &self.alias)?;
        match self.column(name)? {
            Column::Agg(f) => Some(f.clone()),
            _ => None,
        }
    }

    fn expr(&mut self, e: &Expr) -> Option<Expr> {
        if contains_subquery(e) || contains_window(e) {
            return None;
        }
        // the sum of no counts is NULL, the count of no rows 0
        if let Expr::Function(f) = e.unnested() {
            if f.upper_name() == "COALESCE" && plain_call(f) {
                if let [FunctionArg::Expr(sum), FunctionArg::Expr(zero)] = f.args.as_slice() {
                    if is_zero(zero) {
                        if let Expr::Function(g) = sum.unnested() {
                            if let Some(counted) = self.sum_of_counts(g) {
                                return Some(counted);
                            }
                        }
                    }
                }
            }
            if crate::volatile::is_aggregate_call(f) {
                return self.aggregate(f);
            }
        }
        if let Some(parts) = column_parts(e.unnested()) {
            if parts.first().is_some_and(|p| *p == self.alias) {
                return self.key(e);
            }
            return Some(e.clone());
        }
        if matches!(e, Expr::Identifier(id) if id.value == self.alias) {
            return None;
        }
        let mut copy = e.clone();
        for child in children_mut(&mut copy) {
            let new = self.expr(child)?;
            *child = new;
        }
        Some(copy)
    }

    /// `SUM(d.n)` of a partial `COUNT`/`COUNTIF`, as the count itself.
    fn sum_of_counts(&self, g: &Function) -> Option<Expr> {
        if g.upper_name() != "SUM" || g.distinct || !plain_aggregate(g) {
            return None;
        }
        let f = self.partial(single_arg(g)?)?;
        matches!(f.upper_name().as_str(), "COUNT" | "COUNTIF").then(|| Expr::Function(Box::new(f)))
    }

    fn aggregate(&mut self, g: &Function) -> Option<Expr> {
        if !plain_aggregate(g) {
            return None;
        }
        let name = g.upper_name();
        if let Some(arg) = single_arg(g) {
            if let Some(f) = self.partial(arg) {
                let inner = f.upper_name();
                return match (name.as_str(), inner.as_str()) {
                    ("SUM", "SUM") if !g.distinct => {
                        if let Some(x) = single_arg(&f) {
                            self.sums.push(x.clone());
                        }
                        Some(Expr::Function(Box::new(f)))
                    }
                    ("SUM", "COUNT" | "COUNTIF") if !g.distinct && self.grouped => {
                        Some(Expr::Function(Box::new(f)))
                    }
                    ("MIN", "MIN") | ("MAX", "MAX") => Some(Expr::Function(Box::new(f))),
                    _ => None,
                };
            }
        }
        // an aggregate of keys only: the key values of the groups are those of the rows
        let key_only = matches!(name.as_str(), "MIN" | "MAX") || (name == "COUNT" && g.distinct);
        if !key_only {
            return None;
        }
        let mut copy = g.clone();
        for a in &mut copy.args {
            match a {
                FunctionArg::Expr(x) => *x = self.expr(x)?,
                _ => return None,
            }
        }
        Some(Expr::Function(Box::new(copy)))
    }
}

fn plain_call(f: &Function) -> bool {
    f.over.is_none()
        && f.null_treatment.is_none()
        && f.having.is_none()
        && f.order_by.is_empty()
        && f.limit.is_none()
        && !f.distinct
}

/// An aggregate whose value does not change when duplicate input rows are removed.
fn duplicate_insensitive(f: &Function) -> bool {
    plain_aggregate(f)
        && (matches!(f.upper_name().as_str(), "MIN" | "MAX")
            || (f.distinct
                && matches!(
                    f.upper_name().as_str(),
                    "COUNT" | "SUM" | "AVG" | "ARRAY_AGG" | "STRING_AGG"
                )
                && f.order_by.is_empty()))
}

fn aggregate_calls(e: &Expr, out: &mut Vec<Function>) {
    if let Expr::Function(f) = e {
        if crate::volatile::is_aggregate_call(f) && f.over.is_none() {
            out.push((**f).clone());
            return;
        }
    }
    for c in crate::util::children(e) {
        aggregate_calls(c, out);
    }
}

/// Every expression of a select outside its `FROM`.
fn select_exprs(s: &Select) -> Vec<&Expr> {
    let mut out: Vec<&Expr> = Vec::new();
    for item in &s.projection {
        if let SelectItem::Expr { expr, .. } = item {
            out.push(expr);
        }
    }
    out.extend(s.where_clause.iter());
    out.extend(s.having.iter());
    out.extend(s.qualify.iter());
    if let Some(GroupBy::Items(items)) = &s.group_by {
        for i in items {
            if let GroupByItem::Expr(e) = i {
                out.push(e);
            }
        }
    }
    out
}

/// A select that reads its rows as a set: removing duplicate input rows does not change it.
fn deduplicates(s: &Select) -> bool {
    let exprs = select_exprs(s);
    let mut calls = Vec::new();
    for e in &exprs {
        aggregate_calls(e, &mut calls);
    }
    let grouped = matches!(&s.group_by, Some(GroupBy::Items(items))
        if !items.is_empty() && items.iter().all(|i| matches!(i, GroupByItem::Expr(_))));
    if s.distinct {
        return calls.iter().all(duplicate_insensitive);
    }
    if s.group_by.is_some() && !grouped {
        return false;
    }
    (grouped || !calls.is_empty()) && calls.iter().all(duplicate_insensitive)
}

impl Canon<'_> {
    /// Merge a select that re-aggregates a grouped derived table into it (see the module doc).
    pub(super) fn merge_rollup(
        &mut self,
        s: &mut Select,
        order_by: &mut [OrderByExpr],
    ) -> CResult<bool> {
        if s.select_as.is_some()
            || s.qualify.is_some()
            || !s.window.is_empty()
            || s.projection
                .iter()
                .any(|i| !matches!(i, SelectItem::Expr { alias: Some(_), .. }))
        {
            return Ok(false);
        }
        let [TableWithJoins {
            relation:
                TableFactor::Derived {
                    subquery,
                    alias: Some(alias),
                    sample: None,
                },
            joins,
        }] = s.from.as_slice()
        else {
            return Ok(false);
        };
        if !joins.is_empty() {
            return Ok(false);
        }
        let grouped = match &s.group_by {
            None => false,
            Some(GroupBy::Items(items))
                if !items.is_empty() && items.iter().all(|i| matches!(i, GroupByItem::Expr(_))) =>
            {
                true
            }
            _ => return Ok(false),
        };
        let exprs = select_exprs(s);
        let aggregates = exprs.iter().any(|e| contains_aggregate(e));
        if !grouped && !aggregates {
            return Ok(false);
        }
        if exprs.iter().any(|e| !volatile_free(e)) {
            return Ok(false);
        }
        let alias = alias.value.clone();
        let Some((inner, columns)) = grouped_columns(subquery) else {
            return Ok(false);
        };
        let inner = inner.clone();
        let mut roll = Rollup {
            alias: alias.clone(),
            columns: &columns,
            grouped,
            keys: Vec::new(),
            sums: Vec::new(),
        };
        let mut candidate = s.clone();
        for item in &mut candidate.projection {
            if let SelectItem::Expr { expr, .. } = item {
                let Some(new) = roll.expr(expr) else {
                    return Ok(false);
                };
                *expr = new;
            }
        }
        if let Some(GroupBy::Items(items)) = &mut candidate.group_by {
            for item in items {
                if let GroupByItem::Expr(e) = item {
                    if contains_aggregate(e) {
                        return Ok(false);
                    }
                    let Some(new) = roll.expr(e) else {
                        return Ok(false);
                    };
                    *e = new;
                }
            }
        }
        let outer_filter = match &s.where_clause {
            Some(w) if contains_aggregate(w) => return Ok(false),
            Some(w) => match roll.expr(w) {
                Some(new) => Some(new),
                None => return Ok(false),
            },
            None => None,
        };
        if let Some(h) = &mut candidate.having {
            let Some(new) = roll.expr(h) else {
                return Ok(false);
            };
            *h = new;
        }
        let mut new_order: Vec<OrderByExpr> = order_by.to_vec();
        for o in &mut new_order {
            let Some(new) = roll.expr(&o.expr) else {
                return Ok(false);
            };
            o.expr = new;
        }
        // every key read must group by value identity
        let mut premises = Vec::new();
        for k in &roll.keys {
            match self.key_premise(k) {
                Some(p) => premises.push(p),
                None => return Ok(false),
            }
        }
        // re-associating a SUM rounds differently over FLOAT64
        if !roll.sums.is_empty() {
            let mut probe = inner.clone();
            probe.projection = roll
                .sums
                .iter()
                .map(|x| SelectItem::Expr {
                    expr: Expr::function("SUM", vec![x.clone()]),
                    alias: None,
                })
                .collect();
            probe.having = None;
            match crate::input_checks::reductions(&probe, self.opts.schema, &|_| false) {
                crate::exact::Class::Exact => {}
                crate::exact::Class::Assumed => {
                    premises.push(crate::exact::OPERAND_ASSUMPTION.to_string())
                }
                crate::exact::Class::Reject => return Ok(false),
            }
        }
        candidate.from = inner.from.clone();
        let mut conds: Vec<Expr> = inner.where_clause.clone().into_iter().collect();
        conds.extend(outer_filter);
        candidate.where_clause = match and_all(conds) {
            Some(e) => Some(self.norm_expr(e)?),
            None => None,
        };
        let mut projection = Vec::new();
        for item in std::mem::take(&mut candidate.projection) {
            projection.push(match item {
                SelectItem::Expr { expr, alias } => SelectItem::Expr {
                    expr: self.norm_expr(expr)?,
                    alias,
                },
                other => other,
            });
        }
        candidate.projection = projection;
        if let Some(GroupBy::Items(items)) = &mut candidate.group_by {
            for item in items.iter_mut() {
                if let GroupByItem::Expr(e) = item {
                    *e = self.norm_expr(e.clone())?;
                }
            }
        }
        if let Some(h) = candidate.having.take() {
            candidate.having = Some(self.norm_expr(h)?);
        }
        for (slot, new) in order_by.iter_mut().zip(new_order) {
            *slot = OrderByExpr {
                expr: self.norm_expr(new.expr)?,
                ..new
            };
        }
        *s = candidate;
        self.aliases.remove(&alias);
        for p in premises {
            self.assume(p);
        }
        self.step("aggregate over a grouped derived table rolled up into one aggregate");
        Ok(true)
    }

    /// Drop a `DISTINCT` inside a derived table read by a deduplicating select, or move it out
    /// of a derived table whose every column the select projects once (see the module doc).
    pub(super) fn collapse_nested_distinct(&mut self, s: &mut Select) -> bool {
        if s.select_as.is_some()
            || s.qualify.is_some()
            || !s.window.is_empty()
            || !is_flat(s)
            || s.projection
                .iter()
                .any(|i| !matches!(i, SelectItem::Expr { .. }))
        {
            return false;
        }
        let exprs = select_exprs(s);
        if exprs
            .iter()
            .any(|e| contains_window(e) || contains_subquery(e) || !volatile_free(e))
        {
            return false;
        }
        let distinct_inner = |f: &TableFactor| -> bool {
            let TableFactor::Derived {
                subquery,
                alias: Some(_),
                sample: None,
            } = f
            else {
                return false;
            };
            if subquery.with.is_some()
                || !subquery.order_by.is_empty()
                || subquery.limit.is_some()
                || !subquery.pipes.is_empty()
            {
                return false;
            }
            matches!(&subquery.body, SetExpr::Select(i) if i.distinct && i.select_as.is_none())
        };
        let clear = |f: &mut TableFactor| {
            if let TableFactor::Derived { subquery, .. } = f {
                if let SetExpr::Select(i) = &mut subquery.body {
                    i.distinct = false;
                }
            }
        };
        if deduplicates(s) {
            let mut changed = false;
            for t in &mut s.from {
                if distinct_inner(&t.relation) {
                    clear(&mut t.relation);
                    changed = true;
                }
            }
            if changed {
                self.step("DISTINCT inside a derived table read by a deduplicating select dropped");
            }
            return changed;
        }
        // a projection of every column of one distinct derived table, each once
        if s.distinct || s.group_by.is_some() || exprs.iter().any(|e| contains_aggregate(e)) {
            return false;
        }
        let [t] = s.from.as_slice() else {
            return false;
        };
        if !distinct_inner(&t.relation) {
            return false;
        }
        let TableFactor::Derived {
            subquery,
            alias: Some(alias),
            ..
        } = &t.relation
        else {
            return false;
        };
        let Some(columns) = output_columns(subquery) else {
            return false;
        };
        let mut read: Vec<String> = Vec::new();
        for item in &s.projection {
            let SelectItem::Expr { expr, .. } = item else {
                return false;
            };
            let Some(name) = derived_column(expr, &alias.value) else {
                return false;
            };
            read.push(name.to_string());
        }
        let mut sorted_read = read.clone();
        sorted_read.sort();
        let mut sorted_columns = columns.clone();
        sorted_columns.sort();
        if columns.iter().any(String::is_empty)
            || sorted_read != sorted_columns
            || sorted_read.windows(2).any(|w| w[0] == w[1])
        {
            return false;
        }
        clear(&mut s.from[0].relation);
        s.distinct = true;
        self.step("DISTINCT of a derived table read column for column moved to the select");
        true
    }

    /// Remove a self join on a declared unique key (see the module doc).
    pub(super) fn eliminate_self_joins(&mut self, s: &mut Select, order_by: &mut [OrderByExpr]) {
        if self.opts.schema.is_none()
            || s.projection
                .iter()
                .any(|i| !matches!(i, SelectItem::Expr { .. }))
        {
            return;
        }
        for _ in 0..8 {
            let found = self
                .self_left_join(s)
                .map(|(t, j, a, b, facts)| (Some((t, j)), a, b, facts, Vec::new()))
                .or_else(|| {
                    self.self_inner_join(s)
                        .map(|(a, b, facts, keys)| (None, a, b, facts, keys))
                });
            let Some((left, a, b, facts, keys)) = found else {
                return;
            };
            match left {
                Some((t, j)) => {
                    s.from[t].joins.remove(j);
                }
                None => {
                    // all inner: one FROM item per table, every condition in WHERE
                    let mut items = Vec::new();
                    let mut conds: Vec<Expr> = s.where_clause.take().into_iter().collect();
                    for t in std::mem::take(&mut s.from) {
                        items.push(t.relation);
                        for j in t.joins {
                            if let JoinConstraint::On(on) = j.constraint {
                                conds.push(on);
                            }
                            items.push(j.relation);
                        }
                    }
                    s.from = items
                        .into_iter()
                        .filter(|f| factor_aliases(f) != [b.clone()])
                        .map(|relation| TableWithJoins {
                            relation,
                            joins: Vec::new(),
                        })
                        .collect();
                    // each key equality becomes a NULL test (or nothing on a NOT NULL key)
                    let mut kept = Vec::new();
                    for c in conds.iter().flat_map(split_conjuncts) {
                        if keys.iter().any(|(eq, _)| *eq == c) {
                            continue;
                        }
                        kept.push(c);
                    }
                    for (_, test) in &keys {
                        kept.extend(test.clone());
                    }
                    s.where_clause = and_all(kept);
                }
            }
            rename_alias_reads(s, order_by, &b, &a);
            self.aliases.remove(&b);
            for f in facts {
                self.assume(f);
            }
            self.step("self join on a declared unique key eliminated");
        }
    }

    /// The columns of a declared unique key of the base table behind `a` and `b` that `pairs`
    /// equate between the two reads, with the facts that make the equality an identity match.
    fn self_join_key(
        &self,
        a: &str,
        b: &str,
        conjuncts: &[Expr],
    ) -> Option<(Vec<String>, Vec<String>, Vec<Expr>)> {
        let (table_key, table) = self.table_of(a)?;
        let (other_key, _) = self.table_of(b)?;
        if table_key != other_key {
            return None;
        }
        let mut pinned: Vec<String> = Vec::new();
        let mut used: Vec<Expr> = Vec::new();
        let mut facts: Vec<String> = Vec::new();
        for c in conjuncts {
            let Expr::BinaryOp {
                left,
                op: BinaryOperator::Eq,
                right,
            } = c.unnested()
            else {
                continue;
            };
            let (Some(l), Some(r)) = (
                column_parts(left.unnested()),
                column_parts(right.unnested()),
            ) else {
                continue;
            };
            if l.len() != 2 || r.len() != 2 || l[1] != r[1] {
                continue;
            }
            let same = (l[0] == a && r[0] == b) || (l[0] == b && r[0] == a);
            if !same {
                continue;
            }
            let Some(types) = self.join_comparison(left, right, JoinNeed::Both) else {
                continue;
            };
            facts.extend(types);
            pinned.push(l[1].clone());
            used.push(c.clone());
        }
        let key = table.key_within(&pinned)?.clone();
        facts.push(format!(
            "({}) is unique in {table_key} (declared key)",
            key.join(", ")
        ));
        let used: Vec<Expr> = used
            .into_iter()
            .filter(|c| {
                column_parts(match c.unnested() {
                    Expr::BinaryOp { left, .. } => left.unnested(),
                    other => other,
                })
                .is_some_and(|p| key.contains(&p[1]))
            })
            .collect();
        Some((key, crate::util::dedup(facts), used))
    }

    /// `x JOIN t AS a ... LEFT JOIN t AS b ON a.k = b.k` over a NOT NULL unique key `k`:
    /// `(from item, join, a, b, facts)`.
    fn self_left_join(&self, s: &Select) -> Option<(usize, usize, String, String, Vec<String>)> {
        for (ti, t) in s.from.iter().enumerate() {
            let mut earlier: Vec<String> = Vec::new();
            if is_base(&t.relation) {
                earlier.extend(factor_aliases(&t.relation));
            }
            for (ji, j) in t.joins.iter().enumerate() {
                let right = factor_aliases(&j.relation);
                if j.kind == JoinKind::Left
                    && !j.natural
                    && is_base(&j.relation)
                    && right.len() == 1
                {
                    if let JoinConstraint::On(on) = &j.constraint {
                        let b = &right[0];
                        let conjuncts = split_conjuncts(on);
                        for a in &earlier {
                            let Some((key, mut facts, used)) = self.self_join_key(a, b, &conjuncts)
                            else {
                                continue;
                            };
                            // nothing but the key equalities, each column once
                            if used.len() != conjuncts.len() || used.len() != key.len() {
                                continue;
                            }
                            let (table_key, table) = self.table_of(a)?;
                            if !key.iter().all(|c| table.is_not_null(c)) {
                                continue;
                            }
                            for c in &key {
                                facts.push(format!("{table_key}.{c} is NOT NULL (declared)"));
                            }
                            return Some((ti, ji, a.clone(), b.clone(), facts));
                        }
                    }
                }
                if is_base(&j.relation) {
                    earlier.extend(right);
                }
            }
        }
        None
    }

    /// Two reads of one base table in an all-inner `FROM` equated on a unique key:
    /// `(a, b, facts, [(key equality, its NULL test)])`.
    #[allow(clippy::type_complexity)]
    fn self_inner_join(
        &self,
        s: &Select,
    ) -> Option<(String, String, Vec<String>, Vec<(Expr, Option<Expr>)>)> {
        let mut bases: Vec<String> = Vec::new();
        let mut conjuncts: Vec<Expr> = s
            .where_clause
            .as_ref()
            .map(split_conjuncts)
            .unwrap_or_default();
        for t in &s.from {
            for (f, join) in std::iter::once((&t.relation, None))
                .chain(t.joins.iter().map(|j| (&j.relation, Some(j))))
            {
                match join {
                    Some(j)
                        if j.natural || !matches!(j.kind, JoinKind::Inner | JoinKind::Cross) =>
                    {
                        return None
                    }
                    Some(j) => match &j.constraint {
                        JoinConstraint::On(on) => conjuncts.extend(split_conjuncts(on)),
                        JoinConstraint::None => {}
                        JoinConstraint::Using(_) => return None,
                    },
                    None => {}
                }
                match f {
                    TableFactor::Table { .. } if is_base(f) => bases.extend(factor_aliases(f)),
                    TableFactor::Derived { .. } => {}
                    _ => return None,
                }
            }
        }
        for (i, a) in bases.iter().enumerate() {
            for b in &bases[i + 1..] {
                let Some((key, mut facts, used)) = self.self_join_key(a, b, &conjuncts) else {
                    continue;
                };
                let (table_key, table) = self.table_of(a)?;
                let mut tests = Vec::new();
                for c in &key {
                    let eq = used
                        .iter()
                        .find(|u| {
                            matches!(u.unnested(), Expr::BinaryOp { left, .. }
                                if column_parts(left.unnested()).is_some_and(|p| p[1] == *c))
                        })?
                        .clone();
                    let test = if table.is_not_null(c) {
                        facts.push(format!("{table_key}.{c} is NOT NULL (declared)"));
                        None
                    } else {
                        Some(Expr::IsNull {
                            expr: Box::new(compound(a, c)),
                            negated: true,
                        })
                    };
                    tests.push((eq, test));
                }
                // a second equality on the same key column is a plain condition once b is a
                return Some((a.clone(), b.clone(), facts, tests));
            }
        }
        None
    }

    /// Drop `QUALIFY` conjuncts that number rows within partitions of one row (see the module
    /// doc).
    pub(super) fn unique_partition_qualify(&mut self, s: &mut Select) {
        let Some(qualify) = &s.qualify else {
            return;
        };
        if self.opts.schema.is_none()
            || s.group_by.is_some()
            || s.having.is_some()
            || select_exprs(s).iter().any(|e| contains_aggregate(e))
        {
            return;
        }
        let [TableWithJoins { relation, joins }] = s.from.as_slice() else {
            return;
        };
        if !joins.is_empty() || !is_base(relation) {
            return;
        }
        let aliases = factor_aliases(relation);
        let [alias] = aliases.as_slice() else {
            return;
        };
        let alias = alias.clone();
        let Some((table_key, table)) = self.table_of(&alias) else {
            return;
        };
        let mut facts: Vec<String> = Vec::new();
        let mut kept: Vec<Expr> = Vec::new();
        let mut dropped = false;
        for c in split_conjuncts(qualify) {
            let single = (|| {
                let Expr::BinaryOp {
                    left,
                    op: BinaryOperator::Eq,
                    right,
                } = c.unnested()
                else {
                    return None;
                };
                let call = if is_one_literal(right) {
                    left
                } else if is_one_literal(left) {
                    right
                } else {
                    return None;
                };
                let Expr::Function(f) = call.unnested() else {
                    return None;
                };
                if !matches!(
                    f.upper_name().as_str(),
                    "ROW_NUMBER" | "RANK" | "DENSE_RANK"
                ) || !f.args.is_empty()
                {
                    return None;
                }
                let Some(WindowType::Spec(spec)) = &f.over else {
                    return None;
                };
                if spec.base.is_some() {
                    return None;
                }
                let partition: Vec<String> = spec
                    .partition_by
                    .iter()
                    .filter_map(|p| {
                        column_parts(p.unnested())
                            .filter(|parts| parts.len() == 2 && parts[0] == alias)
                            .map(|parts| parts[1].clone())
                    })
                    .collect();
                let key = table.key_within(&partition)?;
                let mut found = vec![format!(
                    "({}) is unique in {table_key} (declared key)",
                    key.join(", ")
                )];
                for k in key {
                    if !table.is_not_null(k) {
                        return None;
                    }
                    found.push(format!("{table_key}.{k} is NOT NULL (declared)"));
                    found.push(self.key_premise(&compound(&alias, k))?);
                }
                Some(found)
            })();
            match single {
                Some(f) => {
                    facts.extend(f);
                    dropped = true;
                }
                None => kept.push(c),
            }
        }
        if !dropped {
            return;
        }
        s.qualify = and_all(kept);
        for f in facts {
            self.assume(f);
        }
        self.step("numbering window over a declared unique partition keeps every row");
    }
}

fn is_one_literal(e: &Expr) -> bool {
    matches!(e.unnested(), Expr::Literal(Literal::Int(n)) if n == "1")
}

/// Read every `b.c` (in nested queries too) as `a.c`.
fn rename_alias_reads(s: &mut Select, order_by: &mut [OrderByExpr], b: &str, a: &str) {
    let mut rename = |e: &mut Expr| {
        walk_expr_mut(e, true, &mut |x| {
            if let Expr::CompoundIdentifier(parts) = x {
                if parts.len() >= 2 && parts[0].value == b {
                    parts[0] = Ident::new(a);
                }
            }
        });
    };
    for item in &mut s.projection {
        if let SelectItem::Expr { expr, .. } = item {
            rename(expr);
        }
    }
    for e in s
        .where_clause
        .iter_mut()
        .chain(s.having.iter_mut())
        .chain(s.qualify.iter_mut())
    {
        rename(e);
    }
    if let Some(GroupBy::Items(items)) = &mut s.group_by {
        for item in items {
            match item {
                GroupByItem::Expr(e) => rename(e),
                GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
                    es.iter_mut().for_each(&mut rename)
                }
                _ => {}
            }
        }
    }
    for t in &mut s.from {
        if let TableFactor::Unnest { array, .. } = &mut t.relation {
            rename(array);
        }
        for j in &mut t.joins {
            if let JoinConstraint::On(e) = &mut j.constraint {
                rename(e);
            }
            if let TableFactor::Unnest { array, .. } = &mut j.relation {
                rename(array);
            }
        }
    }
    for o in order_by {
        rename(&mut o.expr);
    }
}

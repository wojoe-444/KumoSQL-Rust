//! A numbered window filtered in an outer query read as `QUALIFY`.
//!
//! `SELECT cols FROM (SELECT ..., ROW_NUMBER() OVER w AS rn FROM t) AS d WHERE rn = 1` keeps the
//! rows `QUALIFY ROW_NUMBER() OVER w = 1` keeps: both number the rows after `WHERE`, `GROUP BY`
//! and `HAVING`, then filter on the number. The rewrite is exact under these conditions:
//!
//! * the outer select reads the derived table alone and only filters on `rn = 1` (nothing else
//!   in `WHERE`, no `DISTINCT`, grouping, aggregate or window above it, which would run before
//!   the filter in the merged form), and projects plain columns of it other than `rn`;
//! * the inner select has no `DISTINCT` (it runs after `QUALIFY`, before an outer filter), no
//!   `QUALIFY` of its own, no `GROUP BY ALL` (dropping a column would change its keys), no
//!   `ORDER BY` or `LIMIT`, and the counter is one window call;
//! * no name the window reads is also an alias of the merged projection (in `QUALIFY` a bare
//!   name could then mean the alias).
//!
//! The rewrite changes no row-selection: the window keeps its `PARTITION BY` and `ORDER BY`, so
//! whether ties make the result nondeterministic is judged on the merged form exactly as on
//! the spelled-out `QUALIFY` form.

use super::*;

fn is_one(e: &Expr) -> bool {
    matches!(e.unnested(), Expr::Literal(Literal::Int(n)) if n == "1")
}

/// `rn = 1` or `1 = rn` over the derived table `alias`: the counter's column name.
fn counter_filter(filter: &Expr, alias: &str) -> Option<String> {
    let Expr::BinaryOp {
        left,
        op: BinaryOperator::Eq,
        right,
    } = filter.unnested()
    else {
        return None;
    };
    let target = if is_one(right) {
        left
    } else if is_one(left) {
        right
    } else {
        return None;
    };
    match target.unnested() {
        Expr::CompoundIdentifier(parts)
            if parts.len() == 2 && parts[0].value.eq_ignore_ascii_case(alias) =>
        {
            Some(parts[1].value.clone())
        }
        _ => None,
    }
}

/// The bare names (and first path parts) an expression reads.
fn read_names(e: &Expr) -> Vec<String> {
    let mut out = Vec::new();
    crate::util::visit_shallow(e, &mut |x| match x {
        Expr::Identifier(i) => out.push(i.value.to_ascii_lowercase()),
        Expr::CompoundIdentifier(p) => {
            if let Some(f) = p.first() {
                out.push(f.value.to_ascii_lowercase());
            }
        }
        _ => {}
    });
    out
}

/// A positional or ranking window call that numbers from 1.
fn ranking_call(e: &Expr) -> bool {
    matches!(e.unnested(), Expr::Function(f)
        if f.over.is_some()
            && matches!(f.upper_name().as_str(), "ROW_NUMBER" | "RANK" | "DENSE_RANK"))
}

impl Canon<'_> {
    /// Merge the derived table of `SELECT cols FROM (SELECT ..., W AS rn ...) AS d WHERE rn = 1`
    /// into one select with `QUALIFY W = 1`. `true` when the select changed.
    pub(super) fn absorb_rank_filter(
        &mut self,
        s: &mut Select,
        order_by: &mut [OrderByExpr],
    ) -> CResult<bool> {
        if s.distinct
            || s.select_as.is_some()
            || s.group_by.is_some()
            || s.having.is_some()
            || s.qualify.is_some()
            || !s.window.is_empty()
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
        if !joins.is_empty() || subquery.with.is_some() {
            return Ok(false);
        }
        let alias = alias.value.clone();
        let Some(counter) = s
            .where_clause
            .as_ref()
            .and_then(|w| counter_filter(w, &alias))
        else {
            return Ok(false);
        };
        if !subquery.order_by.is_empty() || subquery.limit.is_some() || !subquery.pipes.is_empty() {
            return Ok(false);
        }
        let SetExpr::Select(inner) = &subquery.body else {
            return Ok(false);
        };
        if inner.distinct
            || inner.select_as.is_some()
            || inner.qualify.is_some()
            || !inner.window.is_empty()
            || matches!(inner.group_by, Some(GroupBy::All))
        {
            return Ok(false);
        }
        // the inner columns by name; every one is an expression with a unique name
        let mut columns: Vec<(String, Expr)> = Vec::new();
        for item in &inner.projection {
            let SelectItem::Expr { expr, .. } = item else {
                return Ok(false);
            };
            let Some(name) = item.output_name().filter(|n| !n.is_empty()) else {
                return Ok(false);
            };
            if columns.iter().any(|(n, _)| n.eq_ignore_ascii_case(&name)) {
                return Ok(false);
            }
            columns.push((name, expr.clone()));
        }
        let Some((_, window)) = columns
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(&counter))
            .cloned()
        else {
            return Ok(false);
        };
        if !ranking_call(&window) {
            return Ok(false);
        }
        // `* EXCEPT (rn)` (or `d.* EXCEPT (rn)`) lists the derived table's other columns
        let mut s_expanded = s.clone();
        let mut expanded = Vec::new();
        for item in std::mem::take(&mut s_expanded.projection) {
            let options = match &item {
                SelectItem::Wildcard(o) => o,
                SelectItem::QualifiedWildcard {
                    qualifier: Expr::Identifier(q),
                    options,
                } if q.value.eq_ignore_ascii_case(&alias) => options,
                _ => {
                    expanded.push(item);
                    continue;
                }
            };
            let excluded = |n: &str| {
                options
                    .except
                    .iter()
                    .any(|e| e.value.eq_ignore_ascii_case(n))
            };
            if !options.replace.is_empty()
                || !excluded(&counter)
                || options.except.iter().any(|e| {
                    !columns
                        .iter()
                        .any(|(n, _)| n.eq_ignore_ascii_case(&e.value))
                })
            {
                return Ok(false);
            }
            for (name, _) in columns.iter().filter(|(n, _)| !excluded(n)) {
                expanded.push(SelectItem::Expr {
                    expr: Expr::CompoundIdentifier(vec![
                        Ident::new(alias.clone()),
                        Ident::new(name.clone()),
                    ]),
                    alias: Some(Ident::new(name.clone())),
                });
            }
        }
        s_expanded.projection = expanded;
        // grouping and `HAVING` may name select aliases or positions: keep the projection whole
        if inner.group_by.is_some() || inner.having.is_some() {
            let ordinal = |e: &Expr| matches!(e.unnested(), Expr::Literal(Literal::Int(_)));
            let positional = match &inner.group_by {
                Some(GroupBy::Items(items)) => items
                    .iter()
                    .any(|i| !matches!(i, GroupByItem::Expr(e) if !ordinal(e))),
                _ => false,
            };
            let mut read: Vec<String> = Vec::new();
            for item in &s_expanded.projection {
                if let SelectItem::Expr {
                    expr: Expr::CompoundIdentifier(parts),
                    ..
                } = item
                {
                    if let Some(name) = parts.get(1) {
                        read.push(name.value.to_ascii_lowercase());
                    }
                }
            }
            read.sort();
            read.dedup();
            if positional || read.len() + 1 != columns.len() {
                return Ok(false);
            }
        }
        // the outer projection: plain columns of the derived table, never the counter
        let mut candidate = s_expanded.clone();
        candidate.where_clause = None;
        for item in &mut candidate.projection {
            let SelectItem::Expr { expr, alias: out } = item else {
                return Ok(false);
            };
            let Expr::CompoundIdentifier(parts) = expr.unnested() else {
                return Ok(false);
            };
            if parts.len() != 2
                || !parts[0].value.eq_ignore_ascii_case(&alias)
                || parts[1].value.eq_ignore_ascii_case(&counter)
            {
                return Ok(false);
            }
            if out.is_none() {
                *out = Some(parts[1].clone());
            }
        }
        let lookup = |name: &str| -> Option<Expr> {
            if name.eq_ignore_ascii_case(&counter) {
                return None;
            }
            columns
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|(_, e)| e.clone())
        };
        let mut new_order: Vec<OrderByExpr> = order_by.to_vec();
        if !Self::replace_alias_reads(&mut candidate, &mut new_order, &alias, &lookup) {
            return Ok(false);
        }
        // the window reads input columns; a bare name that is also an output alias could
        // resolve to the alias in QUALIFY
        let window_names = read_names(&window);
        for item in &candidate.projection {
            let SelectItem::Expr {
                expr,
                alias: Some(out),
            } = item
            else {
                continue;
            };
            let own = matches!(expr.unnested(), Expr::Identifier(id)
                if id.value.eq_ignore_ascii_case(&out.value));
            if !own
                && window_names
                    .iter()
                    .any(|n| n.eq_ignore_ascii_case(&out.value))
            {
                return Ok(false);
            }
        }
        candidate.from = inner.from.clone();
        candidate.where_clause = inner.where_clause.clone();
        candidate.group_by = inner.group_by.clone();
        candidate.having = inner.having.clone();
        candidate.qualify = Some(self.norm_expr(Expr::BinaryOp {
            left: Box::new(window),
            op: BinaryOperator::Eq,
            right: Box::new(Expr::Literal(Literal::Int("1".into()))),
        })?);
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
        for (slot, new) in order_by.iter_mut().zip(new_order) {
            *slot = new;
        }
        *s = candidate;
        self.aliases.remove(&alias);
        self.step("filter on a numbering window of a derived table read as QUALIFY");
        Ok(true)
    }
}

fn is_int(e: &Expr, n: &str) -> bool {
    matches!(e.unnested(), Expr::Literal(Literal::Int(v)) if v == n)
}

/// `ROW_NUMBER() OVER w <= 1` (or `< 2`, or the mirrored forms) as `= 1`: a number from a
/// positional or ranking window is at least 1, so the filters keep the same rows.
fn first_only(e: &Expr) -> Option<Expr> {
    let Expr::BinaryOp { left, op, right } = e.unnested() else {
        return None;
    };
    let (call, bound_ok) = match op {
        BinaryOperator::LtEq if ranking_call(left) && is_int(right, "1") => (left, true),
        BinaryOperator::Lt if ranking_call(left) && is_int(right, "2") => (left, true),
        BinaryOperator::GtEq if ranking_call(right) && is_int(left, "1") => (right, true),
        BinaryOperator::Gt if ranking_call(right) && is_int(left, "2") => (right, true),
        _ => return None,
    };
    bound_ok.then(|| Expr::BinaryOp {
        left: call.clone(),
        op: BinaryOperator::Eq,
        right: Box::new(Expr::Literal(Literal::Int("1".into()))),
    })
}

impl Canon<'_> {
    /// Read each `QUALIFY` conjunct that keeps the first-numbered row as `= 1`.
    pub(super) fn first_row_filters(&mut self, qualify: Expr) -> CResult<Expr> {
        let parts = crate::util::split_conjuncts(&qualify);
        let mut changed = false;
        let parts: Vec<Expr> = parts
            .into_iter()
            .map(|p| match first_only(&p) {
                Some(new) => {
                    changed = true;
                    new
                }
                None => p,
            })
            .collect();
        if !changed {
            return Ok(qualify);
        }
        self.step("QUALIFY on the first number of a ranking window written as = 1");
        let joined = crate::util::and_all(parts).expect("a conjunct");
        self.norm_expr(joined)
    }
}

//! Unread aggregates of a grouped derived table.
//!
//! `SELECT k FROM (SELECT k, SUM(x) AS s FROM t GROUP BY k) AS d` returns one row per group of `t`
//! whether or not `d` computes `s`, so an aggregate the reading query never names is dropped. An
//! ungrouped derived table needs no rule (it is merged into its reader); a grouped one keeps its
//! own select, so without this rule a dropped aggregate output would be a difference.
//!
//! The grouping is what fixes the rows, so it is left as written:
//!
//! * the `GROUP BY`, `HAVING` and `WHERE` clauses do not change, and no output they name by alias
//!   is dropped;
//! * without `GROUP BY`, an aggregate output is what makes the select return one row, so at least
//!   one stays (`SELECT COUNT(*) FROM (SELECT SUM(x) AS s FROM t) AS d` counts one row);
//! * only a plain aggregate call is dropped: a group key, a window, a subquery or a
//!   row-multiplying call stays. That the dropped aggregate could have raised an error is reported
//!   by the error-preservation check, as for any dropped expression.

use std::collections::HashSet;

use super::union_rules::columns_read;
use super::*;
use crate::util::contains_subquery;
use crate::volatile::is_aggregate_call;

/// The names of bare (unqualified) column references, over-approximating what reads an output.
#[derive(Default)]
struct BareNames(HashSet<String>);

impl Visitor for BareNames {
    fn visit_expr(&mut self, e: &Expr) {
        match e {
            Expr::Identifier(id) => {
                self.0.insert(id.value.to_lowercase());
            }
            // a field path of an unqualified column starts with the column
            Expr::CompoundIdentifier(parts) => {
                self.0.extend(parts.first().map(|p| p.value.to_lowercase()));
            }
            _ => {}
        }
    }
}

/// An aggregate that can go without changing which rows its grouped select returns. Group keys
/// stay: dropping one could let a roll-up fire whose premises the pair as written does not need.
fn removable(e: &Expr) -> bool {
    !contains_window(e)
        && !contains_subquery(e)
        && matches!(e.unnested(), Expr::Function(f) if is_aggregate_call(f))
}

/// The select of `factor` when it is a grouped derived table whose outputs are all named.
fn grouped_derived(factor: &TableFactor) -> Option<(&str, &Query, &Select)> {
    let TableFactor::Derived {
        subquery,
        alias: Some(alias),
        sample: None,
    } = factor
    else {
        return None;
    };
    // An `ORDER BY` without a limit picks no rows. An ordinal in it still points at a select item.
    if subquery.with.is_some()
        || subquery
            .order_by
            .iter()
            .any(|o| matches!(o.expr, Expr::Literal(_)))
        || subquery.limit.is_some()
        || !subquery.pipes.is_empty()
    {
        return None;
    }
    let SetExpr::Select(select) = &subquery.body else {
        return None;
    };
    if select.distinct
        || select.select_as.is_some()
        || select.qualify.is_some()
        || !select.window.is_empty()
    {
        return None;
    }
    let mut seen = HashSet::new();
    let named = select.projection.iter().all(|item| {
        matches!(item, SelectItem::Expr { alias: Some(a), .. } if seen.insert(a.value.to_lowercase()))
    });
    let grouped = match &select.group_by {
        // An ordinal key still points at a select item, so no item may move.
        Some(GroupBy::Items(items)) => !items
            .iter()
            .any(|i| matches!(i, GroupByItem::Expr(Expr::Literal(_)))),
        Some(GroupBy::All) => false,
        None => select
            .projection
            .iter()
            .any(|i| matches!(i, SelectItem::Expr { expr, .. } if contains_aggregate(expr))),
    };
    (named && grouped).then_some((alias.value.as_str(), &**subquery, &**select))
}

impl Canon<'_> {
    /// Drop the aggregates of a grouped derived table that `s` never reads. True when one was.
    pub(super) fn prune_grouped_outputs(
        &mut self,
        s: &mut Select,
        order_by: &[OrderByExpr],
    ) -> bool {
        // A `USING` or `NATURAL` join reads columns it does not name as expressions.
        let by_name = |t: &TableWithJoins| {
            t.joins
                .iter()
                .any(|j| j.natural || matches!(j.constraint, JoinConstraint::Using(_)))
        };
        if !self.unresolved.is_empty() || s.from.iter().any(by_name) {
            return false;
        }
        let mut changed = false;
        for i in 0..s.from.len() {
            for j in 0..=s.from[i].joins.len() {
                let factor = match j {
                    0 => &s.from[i].relation,
                    _ => &s.from[i].joins[j - 1].relation,
                };
                let Some(mut pruned) = self.without_unread(s, order_by, factor) else {
                    continue;
                };
                self.step("unread outputs of a grouped derived table dropped");
                // Without aggregates the select may now read as `SELECT DISTINCT`.
                self.group_by_and_distinct(&mut pruned);
                let factor = match j {
                    0 => &mut s.from[i].relation,
                    _ => &mut s.from[i].joins[j - 1].relation,
                };
                if let TableFactor::Derived { subquery, .. } = factor {
                    subquery.body = SetExpr::Select(Box::new(pruned));
                    changed = true;
                }
            }
        }
        changed
    }

    fn without_unread(
        &self,
        s: &Select,
        order_by: &[OrderByExpr],
        factor: &TableFactor,
    ) -> Option<Select> {
        let (alias, subquery, inner) = grouped_derived(factor)?;
        let read = columns_read(s, order_by, alias)?;
        let mut bare = BareNames::default();
        walk_select(s, &mut bare);
        for o in order_by {
            walk_expr(&o.expr, &mut bare);
        }
        if let Some(GroupBy::Items(items)) = &inner.group_by {
            for item in items {
                if let GroupByItem::Expr(e) = item {
                    walk_expr(e, &mut bare);
                }
            }
        }
        if let Some(having) = &inner.having {
            walk_expr(having, &mut bare);
        }
        for o in &subquery.order_by {
            walk_expr(&o.expr, &mut bare);
        }
        let mut keep: Vec<bool> = inner
            .projection
            .iter()
            .map(|item| match item {
                SelectItem::Expr {
                    expr,
                    alias: Some(a),
                } => {
                    let name = a.value.to_lowercase();
                    read.contains(&name) || bare.0.contains(&name) || !removable(expr)
                }
                _ => true,
            })
            .collect();
        let aggregate = |item: &SelectItem| matches!(item, SelectItem::Expr { expr, .. } if contains_aggregate(expr));
        if inner.group_by.is_none()
            && !inner
                .projection
                .iter()
                .zip(&keep)
                .any(|(item, k)| *k && aggregate(item))
        {
            keep[inner.projection.iter().position(aggregate)?] = true;
        }
        if !keep.iter().any(|k| *k) {
            *keep.first_mut()? = true;
        }
        if keep.iter().all(|k| *k) {
            return None;
        }
        let mut pruned = inner.clone();
        pruned.projection = inner
            .projection
            .iter()
            .zip(&keep)
            .filter(|(_, k)| **k)
            .map(|(item, _)| item.clone())
            .collect();
        Some(pruned)
    }
}

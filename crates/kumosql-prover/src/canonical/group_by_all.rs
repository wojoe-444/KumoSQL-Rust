//! `GROUP BY ALL` read as the explicit list it stands for.
//!
//! `GROUP BY ALL` groups by every select item that is not an aggregate or a window function (or
//! an expression over one). Where that list is certain, the canonical form is the explicit
//! `GROUP BY` of those expressions, so the two spellings compare as one. The expansion is exact
//! only under these conditions; anything else stays `GROUP BY ALL`, which no other rule reads:
//!
//! * every select item is an expression (a `*` adds columns the rule cannot see);
//! * at least one item is a grouping key (without one the query is a grand-total aggregate, and
//!   a select that lists only aggregates is not rewritten);
//! * no key is a constant (`GROUP BY 1` would be an ordinal, and a constant key still makes the
//!   select a grouped one), contains a subquery, or is nondeterministic or a routine call;
//! * no name a key reads is also an alias of another select item: an explicit `GROUP BY` name
//!   resolves to the alias first, so `SELECT a AS b, b AS a ... GROUP BY ALL` is not `GROUP BY a, b`;
//! * an item with an aggregate or a window function anywhere in it is never a key, as in the
//!   engine, so the keys are those of the explicit list a reader would write.

use super::*;
use crate::util::{contains_aggregate, contains_subquery, contains_window, is_constant};
use crate::volatile::scan_expr;

/// The names (first path parts) an expression reads as columns.
fn read_names(e: &Expr, out: &mut Vec<String>) {
    crate::util::visit_shallow(e, &mut |x| match x {
        Expr::Identifier(i) => out.push(i.value.to_ascii_lowercase()),
        Expr::CompoundIdentifier(parts) => {
            if let Some(first) = parts.first() {
                out.push(first.value.to_ascii_lowercase());
            }
        }
        _ => {}
    });
}

/// The explicit grouping keys `GROUP BY ALL` stands for, or `None` when the select has none or
/// the expansion is not certain.
pub(super) fn keys(s: &Select) -> Option<Vec<Expr>> {
    if !matches!(s.group_by, Some(GroupBy::All)) {
        return None;
    }
    let mut keys: Vec<Expr> = Vec::new();
    for item in &s.projection {
        let SelectItem::Expr { expr, .. } = item else {
            return None;
        };
        if contains_aggregate(expr) || contains_window(expr) {
            continue;
        }
        if is_constant(expr)
            || contains_subquery(expr)
            || matches!(expr.unnested(), Expr::Literal(_) | Expr::Parameter(_))
        {
            return None;
        }
        let found = scan_expr(expr);
        if !found.per_row.is_empty()
            || !found.routines.is_empty()
            || !found.system.is_empty()
            || found.sampling
        {
            return None;
        }
        if !keys.iter().any(|k| k == expr) {
            keys.push(expr.clone());
        }
    }
    if keys.is_empty() {
        return None;
    }
    // a name that is also an alias would resolve to the alias in an explicit list
    for (i, item) in s.projection.iter().enumerate() {
        let SelectItem::Expr { expr, alias } = item else {
            return None;
        };
        let Some(alias) = alias else { continue };
        let own_column = matches!(expr.unnested(), Expr::Identifier(id)
            if id.value.eq_ignore_ascii_case(&alias.value));
        if own_column {
            continue;
        }
        let _ = i;
        let mut names = Vec::new();
        for k in &keys {
            read_names(k, &mut names);
        }
        if names.iter().any(|n| n.eq_ignore_ascii_case(&alias.value)) {
            return None;
        }
    }
    Some(keys)
}

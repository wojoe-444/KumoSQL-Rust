//! Joins with a derived table that only test for the existence of a match.
//!
//! * **Semi join.** `FROM a JOIN (SELECT k FROM t GROUP BY k) AS d ON a.k = d.k` keeps a row of `a`
//!   once if some row of `d` matches and never otherwise, *because `d` has one row per `k` and the
//!   `ON` compares every key column with `=`* (so no row of `a` can match twice, and a NULL key
//!   matches nothing, as in `EXISTS (... WHERE a.k = t.k)`). It is read as `WHERE EXISTS (SELECT 1
//!   FROM (...) AS d WHERE a.k = d.k)` and the derived table is merged into the subquery.
//! * **Anti join.** `FROM a LEFT JOIN d ON on WHERE d.m IS NULL` keeps exactly the padded rows,
//!   those with no matching row of `d`, when `d.m` is never NULL in a matched row (the `ON`
//!   compares `d.m`, which is not TRUE for a NULL, or `d.m` is a non-NULL constant). That is
//!   `WHERE NOT EXISTS (SELECT 1 FROM d WHERE on)`, and no multiplicity is involved: the matched
//!   rows are all filtered out.
//!
//! In both rules nothing else may read `d`. Dropping duplicate elimination inside `EXISTS`
//! also requires that every representative of a group give the same match decision.

use super::union_rules::columns_read;
use super::*;
use crate::comparison::{compare, Domain, Relation};

#[derive(Clone, Copy)]
pub(super) enum JoinNeed {
    Coverage,
    Multiplicity,
    Both,
}

/// `d.column` as the lower-case column name.
fn d_column(e: &Expr, d: &str) -> Option<String> {
    match e.unnested() {
        Expr::CompoundIdentifier(parts) if parts.len() == 2 && parts[0].value == d => {
            Some(parts[1].value.to_lowercase())
        }
        _ => None,
    }
}

fn is_comparison_op(op: BinaryOperator) -> bool {
    matches!(
        op,
        BinaryOperator::Eq
            | BinaryOperator::NotEq
            | BinaryOperator::Lt
            | BinaryOperator::LtEq
            | BinaryOperator::Gt
            | BinaryOperator::GtEq
    )
}

/// The derived table's select when it is one plain select with named columns.
fn plain_select(q: &Query) -> Option<&Select> {
    if q.with.is_some() || !q.order_by.is_empty() || q.limit.is_some() || !q.pipes.is_empty() {
        return None;
    }
    let SetExpr::Select(s) = &q.body else {
        return None;
    };
    (s.select_as.is_none() && s.qualify.is_none() && s.window.is_empty()).then_some(&**s)
}

/// A `GROUP BY` that is not a plain list of grouping expressions (`ROLLUP`, `CUBE`, `GROUPING SETS`,
/// `()`, `ALL`): it can add grand-total rows with NULL keys that no input row produces, or a row
/// from an empty input, so a derived table with one is not read as a match test.
fn has_special_grouping(q: &Query) -> bool {
    let SetExpr::Select(s) = &q.body else {
        return false;
    };
    match &s.group_by {
        None => false,
        Some(GroupBy::Items(items)) => !items.iter().all(|i| matches!(i, GroupByItem::Expr(_))),
        Some(GroupBy::All) => true,
    }
}

fn column_expr<'a>(s: &'a Select, name: &str) -> Option<&'a Expr> {
    s.projection.iter().find_map(|item| match item {
        SelectItem::Expr {
            expr,
            alias: Some(alias),
        } if alias.value.eq_ignore_ascii_case(name) => Some(expr),
        _ => None,
    })
}

/// Every row of the derived table is determined by the columns in `compared`, so a row that
/// equates all of them matches at most one row: the table is grouped by (or `DISTINCT` over)
/// exactly columns of `compared`, except for constants.
fn unique_on(q: &Query, compared: &HashSet<String>) -> bool {
    let Some(s) = plain_select(q) else {
        return false;
    };
    let named: Option<Vec<(&String, &Expr)>> = s
        .projection
        .iter()
        .map(|i| match i {
            SelectItem::Expr {
                expr,
                alias: Some(alias),
            } => Some((&alias.value, expr)),
            _ => None,
        })
        .collect();
    let Some(named) = named else {
        return false;
    };
    let is_compared = |e: &Expr| {
        named
            .iter()
            .any(|(n, x)| *x == e && compared.contains(&n.to_lowercase()))
    };
    match &s.group_by {
        Some(GroupBy::Items(items)) if !s.distinct && !items.is_empty() => items.iter().all(|i| {
            matches!(i, GroupByItem::Expr(g)
                if !contains_aggregate(g) && !contains_window(g) && is_compared(g))
        }),
        None if s.distinct && s.having.is_none() => named.iter().all(|(n, x)| {
            matches!(x.unnested(), Expr::Literal(_)) || compared.contains(&n.to_lowercase())
        }),
        _ => false,
    }
}

/// Structural preconditions only. Matching must also be invariant within each group.
fn can_drop_grouping(s: &Select) -> bool {
    let aggregate_free = s.having.is_none()
        && s.projection.iter().all(|i| match i {
            SelectItem::Expr { expr, .. } => !contains_aggregate(expr) && !contains_window(expr),
            _ => false,
        });
    // Only a plain list of grouping expressions can go. ROLLUP, CUBE, GROUPING SETS and `()`
    // add grand-total rows (NULL keys) that no input row produces, and `()` makes a row out
    // of an empty input, so dropping them would change which rows the derived table has.
    let grouped = matches!(&s.group_by, Some(GroupBy::Items(items))
            if !items.is_empty() && items.iter().all(|i| matches!(i, GroupByItem::Expr(_))));
    let other_grouping = s.group_by.is_some() && !grouped;
    aggregate_free && !other_grouping && (grouped || s.distinct)
}

/// A conversion found by [`Canon::semi_or_anti`].
struct Conversion {
    table: usize,
    join: usize,
    exists: Expr,
    /// Indices of the `WHERE` conjuncts that were the `IS NULL` tests.
    tests: Vec<usize>,
    assumptions: Vec<String>,
}

impl Canon<'_> {
    /// A `LEFT JOIN` of a derived table that matches at most one row of it per row before it,
    /// because the table has one row per value of the columns the `ON` pins with `=`
    /// ([`unique_on`]) and each of those comparisons can equate only one of its values. Such a
    /// join neither adds nor drops rows, so it can go when nothing else reads the table (the
    /// caller checks that). Any other `ON` conjunct only removes matches.
    pub(super) fn unique_derived_lookup(
        &self,
        subquery: &Query,
        alias: &str,
        on: &Expr,
    ) -> Option<Vec<String>> {
        let inner = plain_select(subquery)?;
        let mut pinned = HashSet::new();
        let mut facts = Vec::new();
        for c in split_conjuncts(on) {
            let Expr::BinaryOp {
                left,
                op: BinaryOperator::Eq,
                right,
            } = c.unnested()
            else {
                continue;
            };
            for (key, probe) in [(left, right), (right, left)] {
                let Some(column) = d_column(key, alias) else {
                    continue;
                };
                if reads_alias(probe, alias) {
                    continue;
                }
                let Some(types) = column_expr(inner, &column)
                    .and_then(|k| self.join_comparison(k, probe, JoinNeed::Multiplicity))
                else {
                    continue;
                };
                facts.extend(types);
                pinned.insert(column);
            }
        }
        unique_on(subquery, &pinned).then_some(facts)
    }

    /// Read the joins described in the module documentation as `EXISTS` / `NOT EXISTS`.
    pub(super) fn derived_joins_to_exists(&mut self, s: &mut Select, order_by: &[OrderByExpr]) {
        loop {
            let found = (0..s.from.len())
                .flat_map(|t| (0..s.from[t].joins.len()).map(move |j| (t, j)))
                .find_map(|(t, j)| self.semi_or_anti(s, order_by, t, j));
            let Some(found) = found else {
                return;
            };
            s.from[found.table].joins.remove(found.join);
            let parts = s
                .where_clause
                .as_ref()
                .map(split_conjuncts)
                .unwrap_or_default();
            let mut kept: Vec<Expr> = parts
                .into_iter()
                .enumerate()
                .filter(|(i, _)| !found.tests.contains(i))
                .map(|(_, e)| e)
                .collect();
            kept.push(found.exists);
            s.where_clause = and_all(kept);
            for fact in found.assumptions {
                self.assume(fact);
            }
            self.step("join with a derived table that only tests for a match read as EXISTS");
        }
    }

    fn semi_or_anti(
        &self,
        s: &Select,
        order_by: &[OrderByExpr],
        table: usize,
        join: usize,
    ) -> Option<Conversion> {
        let j = &s.from[table].joins[join];
        // a RIGHT or FULL join fills earlier tables with NULLs: a filter on them would drop those
        // rows, which the join itself kept
        if s.from[table]
            .joins
            .iter()
            .any(|other| matches!(other.kind, JoinKind::Right | JoinKind::Full))
        {
            return None;
        }
        let JoinConstraint::On(on) = &j.constraint else {
            return None;
        };
        let TableFactor::Derived {
            subquery,
            alias: Some(alias),
            sample: None,
        } = &j.relation
        else {
            return None;
        };
        if j.natural || has_special_grouping(subquery) {
            return None;
        }
        let d = alias.value.clone();
        let on_parts = split_conjuncts(on);
        let where_parts = s
            .where_clause
            .as_ref()
            .map(split_conjuncts)
            .unwrap_or_default();
        let mut tests: Vec<usize> = Vec::new();
        let mut assumptions: Vec<String> = Vec::new();
        let negated = match j.kind {
            JoinKind::Inner => {
                let inner = plain_select(subquery)?;
                // Two TRUE matches must imply group equivalence. Coercing an INT64 key to
                // FLOAT64, for example, can make two groups equal to the same probe value.
                // The entire ON moves into EXISTS. Even after covering the key, an
                // unchecked residual can lose a coercion when its IF/CASE is folded.
                let compared = on_parts
                    .iter()
                    .map(|p| match p.unnested() {
                        Expr::BinaryOp {
                            left,
                            op: BinaryOperator::Eq,
                            right,
                        } => {
                            let (column, probe) = match (d_column(left, &d), d_column(right, &d)) {
                                (Some(c), None) if !reads_alias(right, &d) => (c, right),
                                (None, Some(c)) if !reads_alias(left, &d) => (c, left),
                                _ => return None,
                            };
                            assumptions.extend(self.join_comparison(
                                column_expr(inner, &column)?,
                                probe,
                                JoinNeed::Multiplicity,
                            )?);
                            Some(column)
                        }
                        _ => None,
                    })
                    .collect::<Option<HashSet<_>>>()?;
                if !unique_on(subquery, &compared) {
                    return None;
                }
                false
            }
            JoinKind::Left => {
                let mut tested: Vec<String> = Vec::new();
                for (i, part) in where_parts.iter().enumerate() {
                    if let Expr::IsNull {
                        expr,
                        negated: false,
                    } = part.unnested()
                    {
                        if let Some(c) = d_column(expr, &d) {
                            tests.push(i);
                            tested.push(c);
                        }
                    }
                }
                let compared = |c: &str| {
                    on_parts.iter().any(|p| match p.unnested() {
                        Expr::BinaryOp { left, op, right } if is_comparison_op(*op) => {
                            d_column(left, &d).as_deref() == Some(c)
                                || d_column(right, &d).as_deref() == Some(c)
                        }
                        _ => false,
                    })
                };
                let constant = |c: &str| {
                    plain_select(subquery)
                        .and_then(|q| column_expr(q, c))
                        .is_some_and(|e| is_non_null_literal(e.unnested()))
                };
                if !tested.iter().any(|c| compared(c) || constant(c)) {
                    return None;
                }
                true
            }
            _ => return None,
        };
        // nothing but the ON condition and the tests may read the derived table
        let mut probe = s.clone();
        probe.from[table].joins.remove(join);
        probe.where_clause = and_all(
            where_parts
                .iter()
                .enumerate()
                .filter(|(i, _)| !tests.contains(i))
                .map(|(_, e)| e.clone())
                .collect(),
        );
        if !columns_read(&probe, order_by, &d)?.is_empty() {
            return None;
        }
        // The semi join already checked every comparison. The anti join's
        // NULL marker proves only that a matched row is filtered out.
        let mut source = (**subquery).clone();
        if let Some(s) = plain_select(subquery).filter(|s| can_drop_grouping(s)) {
            let facts = if negated {
                self.anti_group_facts(s, on, &d)
            } else {
                Some(Vec::new())
            };
            if let (Some(facts), SetExpr::Select(inner)) = (facts, &mut source.body) {
                assumptions.extend(facts);
                inner.group_by = None;
                inner.distinct = false;
            }
        }
        let mut inner = Select::new(vec![SelectItem::expr(Expr::Literal(Literal::int(1)), None)]);
        inner.from = vec![TableWithJoins {
            relation: TableFactor::Derived {
                subquery: Box::new(source),
                alias: Some(alias.clone()),
                sample: None,
            },
            joins: Vec::new(),
        }];
        inner.where_clause = Some(on.clone());
        let exists = Expr::Exists(Box::new(Query::from_select(inner)));
        Some(Conversion {
            table,
            join,
            exists: if negated {
                Expr::UnaryOp {
                    op: UnaryOperator::Not,
                    expr: Box::new(exists),
                }
            } else {
                exists
            },
            tests,
            assumptions,
        })
    }

    /// Sufficient conditions for exposing all rows to the anti join's ON.
    /// Check original projections before folding or inlining can hide a coercion.
    fn anti_group_facts(&self, s: &Select, on: &Expr, d: &str) -> Option<Vec<String>> {
        let mut facts = Vec::new();
        for item in &s.projection {
            let SelectItem::Expr {
                expr,
                alias: Some(name),
            } = item
            else {
                return None;
            };
            if matches!(expr.unnested(), Expr::Literal(_)) {
                continue;
            }
            if let Some(GroupBy::Items(items)) = &s.group_by {
                if !items
                    .iter()
                    .any(|i| matches!(i, GroupByItem::Expr(g) if g == expr))
                {
                    return None;
                }
            }
            let (column, ty) = self.join_key_type(expr)?;
            let domain = Domain::from_base_type(&ty);
            if ty == "STRING" {
                // Direct STRING equality inherits the key's nonempty collation.
                // With binary grouping the spellings are already identical.
                // No residual may inspect the chosen spelling (e.g. LENGTH).
                let Expr::BinaryOp {
                    left,
                    op: BinaryOperator::Eq,
                    right,
                } = on.unnested()
                else {
                    return None;
                };
                let probe =
                    [(left, right), (right, left)]
                        .into_iter()
                        .find_map(|(key, probe)| {
                            (d_column(key, d)? == name.value.to_lowercase()).then_some(probe)
                        })?;
                let (other, other_ty) = self.join_key_type(probe)?;
                if other_ty != ty {
                    return None;
                }
                facts.push(format!(
                    "direct STRING equality between {column} and {other} (declared)"
                ));
            } else if domain != Domain::Float64
                && compare(domain, domain, domain, Relation::Grouping)
                    .reflects_identity
                    .established()
            {
                facts.push(format!(
                    "group column {column} has exact type {ty} (declared)"
                ));
            } else {
                return None;
            }
        }
        Some(facts)
    }

    /// Keep the #91 admission boundary. The legacy schema lacks resolved
    /// comparison types for mixed operands and a collation for STRING.
    pub(super) fn join_comparison(
        &self,
        key: &Expr,
        probe: &Expr,
        need: JoinNeed,
    ) -> Option<[String; 2]> {
        let (k, kt) = self.join_key_type(key)?;
        let (p, pt) = self.join_key_type(probe)?;
        let key_domain = Domain::from_base_type(&kt);
        let probe_domain = Domain::from_base_type(&pt);
        if key_domain != probe_domain || matches!(key_domain, Domain::Unknown | Domain::Float64) {
            return None;
        }
        let g = compare(key_domain, probe_domain, key_domain, Relation::SqlEquality);
        let admitted = match need {
            JoinNeed::Coverage => g.coverage_compatible.established(),
            JoinNeed::Multiplicity => g.at_most_one_group.established(),
            JoinNeed::Both => {
                g.coverage_compatible.established() && g.at_most_one_group.established()
            }
        };
        admitted.then(|| {
            [
                crate::schema::column_type_premise(&k, &kt),
                crate::schema::column_type_premise(&p, &pt),
            ]
        })
    }

    fn join_key_type(&self, expr: &Expr) -> Option<(String, String)> {
        let Expr::CompoundIdentifier(parts) = expr.unnested() else {
            return None;
        };
        let [alias, column] = parts.as_slice() else {
            return None;
        };
        let (table_name, table) = self.table_of(&alias.value)?;
        let name = column.value.to_lowercase();
        let kind = table.base_type_of(&name)?;
        Some((format!("{table_name}.{name}"), kind))
    }
}

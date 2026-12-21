//! Shared superset models for near-duplicate SELECTs.
//!
//! [`kumosql_analysis::duplicates::find_near_duplicates`] clusters SELECTs that drifted apart: one
//! gained a filter, another an extra column, a third a different constant. Its suggested
//! `shared_sql` is a heuristic; nothing here reads it. [`plan_with`] builds the superset again from the
//! variants' own ASTs, and every caller it proposes is checked by the prover before it is offered
//! (see [`super::near_duplicate_supersets`] and the table minimizer's factor moves).
//!
//! One plan covers the four absorbable cluster shapes the same way:
//!
//! - the shared model keeps the FROM clause (and GROUP BY) every variant has, and only the WHERE
//!   conjuncts every variant has;
//! - it returns the union of the variants' columns, plus every column a variant's own filters
//!   (`residual filters`) read;
//! - when every variant has a residual filter, the shared model keeps their disjunction (written as
//!   `col IN (v1, v2)` when each is `col = <literal>`), so a `literal_parameters` cluster shares one
//!   narrowed model;
//! - each caller is `SELECT <its columns> FROM <shared> WHERE <its residual filters>`.
//!
//! The plan refuses shapes where filtering after the fact changes the rows: DISTINCT, windows,
//! QUALIFY, ORDER BY / LIMIT, and grouped variants whose filters differ.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

use kumosql_sql::ast::*;
use kumosql_sql::expr_walk::{expr_any, visit_expr_mut_top_down, TopDown};
use kumosql_sql::printer::expr_to_sql;

/// Why no superset was planned. The text names no SQL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PlanRefusal {
    /// Fewer than two variants.
    TooFew,
    /// A variant is not one plain SELECT (set operation, pipe syntax).
    NotSingleSelect,
    /// A variant has its own WITH clause.
    HasWith,
    /// A variant has ORDER BY or LIMIT.
    Ordered,
    /// A variant is DISTINCT, has a window, QUALIFY or HAVING, or a named WINDOW.
    NotFilterable,
    /// The variants do not read the same FROM clause (and GROUP BY).
    DifferentSources,
    /// A grouped variant has filters the others do not.
    GroupedFilters,
    /// A variant returns `*` or a column with no name.
    UnnamedColumn,
    /// Two variants return a column of one name with different definitions.
    ConflictingColumn,
    /// A residual filter has a subquery or a column the plan cannot name.
    UnsupportedFilter,
    /// The variants are the same SELECT: nothing to share.
    Identical,
}

impl PlanRefusal {
    pub fn code(self) -> &'static str {
        match self {
            PlanRefusal::TooFew => "too_few_variants",
            PlanRefusal::NotSingleSelect => "not_single_select",
            PlanRefusal::HasWith => "has_with",
            PlanRefusal::Ordered => "ordered",
            PlanRefusal::NotFilterable => "not_filterable",
            PlanRefusal::DifferentSources => "different_sources",
            PlanRefusal::GroupedFilters => "grouped_filters",
            PlanRefusal::UnnamedColumn => "unnamed_column",
            PlanRefusal::ConflictingColumn => "conflicting_column",
            PlanRefusal::UnsupportedFilter => "unsupported_filter",
            PlanRefusal::Identical => "identical",
        }
    }

    pub fn reason(self) -> &'static str {
        match self {
            PlanRefusal::TooFew => "a superset needs at least two variants",
            PlanRefusal::NotSingleSelect => "a variant is not one plain SELECT",
            PlanRefusal::HasWith => "a variant has its own WITH clause",
            PlanRefusal::Ordered => "a variant has ORDER BY or LIMIT",
            PlanRefusal::NotFilterable => {
                "a variant is DISTINCT or has a window, QUALIFY or HAVING, so filtering its superset afterwards changes rows"
            }
            PlanRefusal::DifferentSources => "the variants do not read the same FROM and GROUP BY",
            PlanRefusal::GroupedFilters => {
                "the variants aggregate and differ in their filters, so a shared superset would change the groups"
            }
            PlanRefusal::UnnamedColumn => "a variant returns * or an unnamed column",
            PlanRefusal::ConflictingColumn => {
                "two variants return a column of one name with different definitions"
            }
            PlanRefusal::UnsupportedFilter => {
                "a variant's own filter has a subquery or a column reference the plan cannot name"
            }
            PlanRefusal::Identical => "the variants are the same SELECT",
        }
    }
}

/// A planned superset and the thin callers that read it.
#[derive(Debug, Clone, PartialEq)]
pub struct SupersetPlan {
    /// The shared superset model.
    pub shared: Query,
    /// The shared model's output columns, in order.
    pub columns: Vec<String>,
    /// One thin query per variant, in variant order, reading the shared model by the target name.
    pub callers: Vec<Query>,
    /// Each variant's own filters, as the thin caller writes them.
    pub residuals: Vec<Vec<String>>,
    /// The disjunction of the variants' own filters kept in the shared model, when every variant
    /// has one.
    pub widened: Option<String>,
}

fn plain_select(q: &Query) -> Result<&Select, PlanRefusal> {
    if !q.pipes.is_empty() {
        return Err(PlanRefusal::NotSingleSelect);
    }
    if q.with.is_some() {
        return Err(PlanRefusal::HasWith);
    }
    if !q.order_by.is_empty() || q.limit.is_some() {
        return Err(PlanRefusal::Ordered);
    }
    match &q.body {
        SetExpr::Select(s) => Ok(s),
        _ => Err(PlanRefusal::NotSingleSelect),
    }
}

fn windowed(e: &Expr) -> bool {
    expr_any(
        e,
        false,
        |x| matches!(x, Expr::Function(f) if f.over.is_some()),
    )
}

fn has_subquery(e: &Expr) -> bool {
    expr_any(e, false, |x| {
        matches!(
            x,
            Expr::Subquery(_)
                | Expr::Exists(_)
                | Expr::ArraySubquery(_)
                | Expr::InSubquery { .. }
                | Expr::LikeQuantified {
                    patterns: LikePatterns::Subquery(_),
                    ..
                }
        )
    })
}

fn text(e: &Expr) -> String {
    expr_to_sql(e)
}

fn from_text(s: &Select) -> String {
    let mut probe = Select::new(vec![SelectItem::Expr {
        expr: Expr::Literal(Literal::Int("1".into())),
        alias: None,
    }]);
    probe.from = s.from.clone();
    probe.group_by = s.group_by.clone();
    kumosql_sql::query_to_sql(&Query::from_select(probe))
}

/// The aliases a SELECT's FROM clause binds (lower case): each factor's alias, else a table's
/// last name part.
fn bound_aliases(s: &Select) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut add = |f: &TableFactor| match f {
        TableFactor::Table { name, alias, .. } => {
            let a = alias
                .as_ref()
                .map(|a| a.value.clone())
                .or_else(|| name.parts().last().cloned())
                .unwrap_or_default();
            out.insert(a.to_lowercase());
        }
        TableFactor::Derived { alias: Some(a), .. } => {
            out.insert(a.value.to_lowercase());
        }
        _ => {}
    };
    for twj in &s.from {
        add(&twj.relation);
        for j in &twj.joins {
            add(&j.relation);
        }
    }
    out
}

/// The column references of a filter: `(printed reference, column name)`.
fn column_refs(e: &Expr, aliases: &BTreeSet<String>) -> Result<Vec<(String, String)>, PlanRefusal> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut bad = false;
    let _ = kumosql_sql::expr_walk::walk_expr_cf::<()>(e, false, &mut |x| {
        match x {
            Expr::Identifier(i) => {
                out.push((text(x), i.value.clone()));
            }
            Expr::CompoundIdentifier(parts) => {
                if parts.len() == 2 && aliases.contains(&parts[0].value.to_lowercase()) {
                    out.push((text(x), parts[1].value.clone()));
                } else {
                    bad = true;
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    });
    if bad {
        return Err(PlanRefusal::UnsupportedFilter);
    }
    Ok(out)
}

/// `(column reference, literal values)` when `e` is `ref = literal`, `literal = ref` or
/// `ref IN (literals)`.
fn literal_choice(e: &Expr) -> Option<(String, Vec<Expr>)> {
    let is_ref = |x: &Expr| matches!(x, Expr::Identifier(_) | Expr::CompoundIdentifier(_));
    let is_lit = |x: &Expr| x.is_non_null_literal();
    match e.unnested() {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } => {
            if is_ref(left) && is_lit(right) {
                Some((text(left), vec![(**right).clone()]))
            } else if is_lit(left) && is_ref(right) {
                Some((text(right), vec![(**left).clone()]))
            } else {
                None
            }
        }
        Expr::InList {
            expr,
            list,
            negated: false,
        } if is_ref(expr) && list.iter().all(is_lit) => Some((text(expr), list.clone())),
        _ => None,
    }
}

/// How the shared model keeps the variants' own filters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Widen {
    /// `col IN (v1, v2)` when every variant filters one column by constants, else as
    /// [`Widen::Disjunction`].
    InList,
    /// `(filters of the first) OR (filters of the second) ...`.
    Disjunction,
    /// Not at all: the shared model keeps only the common filters.
    Off,
}

/// The disjunction of every variant's own filters, as one filter of the shared model.
fn widened(residuals: &[Vec<Expr>], widen: Widen) -> Option<Expr> {
    if widen == Widen::Off || residuals.iter().any(Vec::is_empty) {
        return None;
    }
    let choices: Option<Vec<(String, Vec<Expr>)>> = if widen == Widen::InList {
        residuals
            .iter()
            .map(|r| (r.len() == 1).then(|| literal_choice(&r[0])).flatten())
            .collect()
    } else {
        None
    };
    if let Some(choices) = choices {
        let refs: BTreeSet<&String> = choices.iter().map(|(r, _)| r).collect();
        if refs.len() == 1 {
            let column = match residuals[0][0].unnested() {
                Expr::BinaryOp { left, right, .. } => {
                    if matches!(**left, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
                        (**left).clone()
                    } else {
                        (**right).clone()
                    }
                }
                Expr::InList { expr, .. } => (**expr).clone(),
                other => other.clone(),
            };
            let mut seen = BTreeSet::new();
            let mut list = Vec::new();
            for (_, values) in choices {
                for v in values {
                    if seen.insert(text(&v)) {
                        list.push(v);
                    }
                }
            }
            return Some(Expr::InList {
                expr: Box::new(column),
                list,
                negated: false,
            });
        }
    }
    Expr::or_all(residuals.iter().map(|r| {
        let joined = Expr::and_all(r.iter().cloned()).expect("non-empty");
        Expr::Nested(Box::new(joined))
    }))
}

/// Shared precomputed state for building superset plans across different [`Widen`] modes.
struct PlanContext<'a> {
    first: &'a Select,
    shared_filters: Vec<Expr>,
    residuals: Vec<Vec<Expr>>,
    items: Vec<(String, String, SelectItem)>,
    columns: Vec<String>,
    callers: Vec<Query>,
    residual_texts: Vec<Vec<String>>,
}

impl<'a> PlanContext<'a> {
    fn new(variants: &'a [Query], target: &ObjectName) -> Result<Self, PlanRefusal> {
        if variants.len() < 2 {
            return Err(PlanRefusal::TooFew);
        }
        let selects: Vec<&Select> = variants
            .iter()
            .map(plain_select)
            .collect::<Result<_, _>>()?;
        for s in &selects {
            if s.distinct
                || s.select_as.is_some()
                || s.having.is_some()
                || s.qualify.is_some()
                || !s.window.is_empty()
                || s.projection.iter().any(|i| match i {
                    SelectItem::Expr { expr, .. } => windowed(expr),
                    _ => false,
                })
            {
                return Err(PlanRefusal::NotFilterable);
            }
            if s.from.is_empty() {
                return Err(PlanRefusal::DifferentSources);
            }
        }
        let first_from = from_text(selects[0]);
        if selects[1..].iter().any(|s| from_text(s) != first_from) {
            return Err(PlanRefusal::DifferentSources);
        }
        let grouped = selects[0].group_by.is_some()
            || selects.iter().any(|s| {
                s.projection.iter().any(|i| match i {
                    SelectItem::Expr { expr, .. } => kumosql_pipeline::sqlutil::has_aggregate(expr),
                    _ => false,
                })
            });
        // conjuncts with precomputed printed text (avoids re-printing the same expr 3 times)
        let conjuncts: Vec<Vec<(Expr, String)>> = selects
            .iter()
            .map(|s| {
                s.where_clause
                    .as_ref()
                    .map(|w| {
                        w.split_conjuncts()
                            .into_iter()
                            .map(|c| {
                                let t = text(c);
                                (c.clone(), t)
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            })
            .collect();
        let mut common: BTreeSet<&str> = conjuncts[0].iter().map(|(_, t)| t.as_str()).collect();
        for c in &conjuncts[1..] {
            let next: BTreeSet<&str> = c.iter().map(|(_, t)| t.as_str()).collect();
            common.retain(|k| next.contains(k));
        }
        let shared_filters: Vec<Expr> = conjuncts[0]
            .iter()
            .filter(|(_, t)| common.contains(t.as_str()))
            .map(|(e, _)| e.clone())
            .collect();
        let residuals: Vec<Vec<Expr>> = conjuncts
            .iter()
            .map(|c| {
                let mut seen: BTreeSet<&str> = BTreeSet::new();
                c.iter()
                    .filter(|(_, t)| !common.contains(t.as_str()) && seen.insert(t.as_str()))
                    .map(|(e, _)| e.clone())
                    .collect()
            })
            .collect();
        if grouped && residuals.iter().any(|r| !r.is_empty()) {
            return Err(PlanRefusal::GroupedFilters);
        }
        // the union of the columns, keyed by lower-case name
        let mut items: Vec<(String, String, SelectItem)> = Vec::new();
        let mut outputs: Vec<Vec<String>> = Vec::new();
        for s in &selects {
            let mut mine: Vec<String> = Vec::new();
            let mut mine_lower: BTreeSet<String> = BTreeSet::new();
            for item in &s.projection {
                let SelectItem::Expr { expr, .. } = item else {
                    return Err(PlanRefusal::UnnamedColumn);
                };
                let Some(name) = item.output_name().filter(|n| !n.is_empty()) else {
                    return Err(PlanRefusal::UnnamedColumn);
                };
                let lower = name.to_lowercase();
                if !mine_lower.insert(lower.clone()) {
                    return Err(PlanRefusal::UnnamedColumn);
                }
                let printed = text(expr);
                match items.iter().find(|(n, _, _)| *n == lower) {
                    Some((_, existing, _)) if *existing != printed => {
                        return Err(PlanRefusal::ConflictingColumn)
                    }
                    Some(_) => {}
                    None => items.push((lower, printed, item.clone())),
                }
                mine.push(name);
            }
            outputs.push(mine);
        }
        // the columns each residual filter reads, named in the shared model
        let aliases = bound_aliases(selects[0]);
        let mut names: BTreeMap<String, String> = BTreeMap::new();
        for (index, residual) in residuals.iter().enumerate() {
            if residual.is_empty() {
                continue;
            }
            let own_aliases = bound_aliases(selects[index]);
            for filter in residual {
                if has_subquery(filter) || windowed(filter) {
                    return Err(PlanRefusal::UnsupportedFilter);
                }
                for (printed, column) in column_refs(filter, &own_aliases)? {
                    if names.contains_key(&printed) {
                        continue;
                    }
                    let lower = column.to_lowercase();
                    let reuse = items
                        .iter()
                        .find(|(n, p, _)| *n == lower && *p == printed)
                        .map(|(n, _, _)| n.clone());
                    let name = match reuse {
                        Some(n) => n,
                        None => {
                            let mut candidate = lower.clone();
                            let mut n = 1;
                            while items.iter().any(|(x, _, _)| *x == candidate) {
                                n += 1;
                                candidate = format!("{lower}_{n}");
                            }
                            let source = parse_ref(&printed, &aliases)?;
                            items.push((
                                candidate.clone(),
                                printed.clone(),
                                SelectItem::Expr {
                                    expr: source,
                                    alias: (candidate != lower || column != lower)
                                        .then(|| Ident::new(candidate.clone())),
                                },
                            ));
                            candidate
                        }
                    };
                    names.insert(printed, name);
                }
            }
        }
        if residuals.iter().all(Vec::is_empty) && outputs.iter().collect::<BTreeSet<_>>().len() == 1
        {
            return Err(PlanRefusal::Identical);
        }
        let columns: Vec<String> = items.iter().map(|(n, _, _)| n.clone()).collect();
        // the callers (identical across all Widen modes)
        let mut callers = Vec::with_capacity(residuals.len());
        let mut residual_texts = Vec::with_capacity(residuals.len());
        for (index, residual) in residuals.iter().enumerate() {
            let projection = outputs[index]
                .iter()
                .map(|name| SelectItem::Expr {
                    expr: Expr::Identifier(Ident::new(name.clone())),
                    alias: None,
                })
                .collect();
            let mut select = Select::new(projection);
            select.from = vec![TableWithJoins {
                relation: TableFactor::table(target.clone(), None),
                joins: Vec::new(),
            }];
            let rewritten: Vec<Expr> = residual
                .iter()
                .map(|f| {
                    let mut f = f.clone();
                    let _ = visit_expr_mut_top_down::<()>(&mut f, false, &mut |x| {
                        if matches!(x, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
                            if let Some(n) = names.get(&text(x)) {
                                *x = Expr::Identifier(Ident::new(n.clone()));
                            }
                            return TopDown::Skip;
                        }
                        TopDown::Descend
                    });
                    f
                })
                .collect();
            residual_texts.push(rewritten.iter().map(text).collect());
            select.where_clause = Expr::and_all(rewritten);
            callers.push(Query::from_select(select));
        }
        Ok(PlanContext {
            first: selects[0],
            shared_filters,
            residuals,
            items,
            columns,
            callers,
            residual_texts,
        })
    }

    fn build(&self, widen: Widen) -> SupersetPlan {
        let widen = widened(&self.residuals, widen);
        let mut shared = self.first.clone();
        shared.projection = self.items.iter().map(|(_, _, item)| item.clone()).collect();
        let mut filters = self.shared_filters.clone();
        if let Some(w) = &widen {
            filters.push(w.clone());
        }
        shared.where_clause = Expr::and_all(filters);
        SupersetPlan {
            shared: Query::from_select(shared),
            columns: self.columns.clone(),
            callers: self.callers.clone(),
            residuals: self.residual_texts.clone(),
            widened: widen.as_ref().map(text),
        }
    }
}

/// Every distinct plan ([`plan_with`]), most narrowed first: the IN list, the disjunction, then none.
pub fn plans(variants: &[Query], target: &ObjectName) -> Result<Vec<SupersetPlan>, PlanRefusal> {
    let ctx = PlanContext::new(variants, target)?;
    let mut out: Vec<SupersetPlan> = Vec::new();
    let widers: &[Widen] = if ctx.residuals.iter().any(Vec::is_empty) {
        &[Widen::Off]
    } else {
        &[Widen::InList, Widen::Disjunction, Widen::Off]
    };
    for &widen in widers {
        let plan = ctx.build(widen);
        if !out.contains(&plan) {
            out.push(plan);
        }
    }
    Ok(out)
}

/// The superset of `variants` and one thin caller per variant reading it as `target`, keeping
/// the variants' own filters in the shared model as `widen` says.
#[cfg(test)]
pub fn plan_with(
    variants: &[Query],
    target: &ObjectName,
    widen: Widen,
) -> Result<SupersetPlan, PlanRefusal> {
    Ok(PlanContext::new(variants, target)?.build(widen))
}

fn parse_ref(printed: &str, _aliases: &BTreeSet<String>) -> Result<Expr, PlanRefusal> {
    let parts: Vec<&str> = printed.split('.').collect();
    match parts.as_slice() {
        [one] => Ok(Expr::Identifier(Ident::new(one.trim_matches('`')))),
        [q, c] => Ok(Expr::CompoundIdentifier(vec![
            Ident::new(q.trim_matches('`')),
            Ident::new(c.trim_matches('`')),
        ])),
        _ => Err(PlanRefusal::UnsupportedFilter),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(sql: &str) -> Query {
        crate::sqltools::single_query(sql).expect("parses")
    }

    fn target() -> ObjectName {
        ObjectName::new(["shared_orders"])
    }

    fn sql(query: &Query) -> String {
        crate::sqltools::print(query)
    }

    #[test]
    fn extra_columns_share_the_union() {
        let plan = plan_with(
            &[
                q("SELECT id, amount FROM shop.orders WHERE amount > 0"),
                q("SELECT id, amount, status FROM shop.orders WHERE amount > 0"),
            ],
            &target(),
            Widen::InList,
        )
        .unwrap();
        assert_eq!(plan.columns, vec!["id", "amount", "status"]);
        assert!(sql(&plan.shared).contains("amount > 0"));
        assert!(!sql(&plan.callers[0]).contains("WHERE"));
        assert!(sql(&plan.callers[0]).contains("shared_orders"));
        assert_eq!(plan.widened, None);
    }

    #[test]
    fn literal_parameters_widen_to_an_in_list() {
        let plan = plan_with(
            &[
                q("SELECT o.id, o.amount FROM shop.orders AS o WHERE o.status = 'paid' AND o.amount > 0"),
                q("SELECT o.id, o.amount FROM shop.orders AS o WHERE o.status = 'refunded' AND o.amount > 0"),
            ],
            &target(),
            Widen::InList,
        )
        .unwrap();
        let shared = sql(&plan.shared);
        assert!(shared.contains("IN ('paid', 'refunded')"), "{shared}");
        assert!(plan.columns.contains(&"status".to_string()));
        assert_eq!(plan.residuals[0], vec!["status = 'paid'"]);
        assert_eq!(plan.residuals[1], vec!["status = 'refunded'"]);
    }

    #[test]
    fn refusals() {
        let t = target();
        assert_eq!(
            plan_with(
                &[
                    q("SELECT DISTINCT id FROM a"),
                    q("SELECT DISTINCT id, x FROM a")
                ],
                &t,
                Widen::InList
            ),
            Err(PlanRefusal::NotFilterable)
        );
        assert_eq!(
            plan_with(
                &[q("SELECT id FROM a"), q("SELECT id FROM b")],
                &t,
                Widen::InList
            ),
            Err(PlanRefusal::DifferentSources)
        );
        assert_eq!(
            plan_with(
                &[
                    q("SELECT r, SUM(x) AS s FROM a GROUP BY r"),
                    q("SELECT r, SUM(x) AS s FROM a WHERE y = 1 GROUP BY r")
                ],
                &t,
                Widen::InList
            ),
            Err(PlanRefusal::GroupedFilters)
        );
        assert_eq!(
            plan_with(
                &[q("SELECT x + 1 AS v FROM a"), q("SELECT x + 2 AS v FROM a")],
                &t,
                Widen::InList
            ),
            Err(PlanRefusal::ConflictingColumn)
        );
        assert_eq!(
            plan_with(
                &[q("SELECT id FROM a"), q("SELECT id FROM a")],
                &t,
                Widen::InList
            ),
            Err(PlanRefusal::Identical)
        );
        assert_eq!(
            plan_with(
                &[
                    q("SELECT id FROM a WHERE id IN (SELECT id FROM b)"),
                    q("SELECT id FROM a")
                ],
                &t,
                Widen::InList
            ),
            Err(PlanRefusal::UnsupportedFilter)
        );
    }
}

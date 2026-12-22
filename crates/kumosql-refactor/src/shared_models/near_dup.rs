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
//!   (`residual filters`) read. When two variants define one column name differently,
//!   [`plans_for_report`] keeps each definition under its own generated name and each caller
//!   selects its one back under the original name;
//! - with [`plans_for_report`], variants may be DISTINCT: the shared model keeps every row and
//!   each DISTINCT caller removes the duplicates itself, after its own filters;
//! - with [`plans_for_report`], aggregated variants may differ in their filters or HAVING: see
//!   `near_dup/regroup.rs`;
//! - when every variant has a residual filter, the shared model keeps their disjunction (written as
//!   `col IN (v1, v2)` when each is `col = <literal>`), so a `literal_parameters` cluster shares one
//!   narrowed model;
//! - each caller is `SELECT <its columns> FROM <shared> WHERE <its residual filters>`.
//!
//! The plan refuses shapes where filtering after the fact changes the rows: windows, QUALIFY,
//! ORDER BY / LIMIT, and (for [`plans`]) DISTINCT, HAVING and grouped variants whose filters
//! differ.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

use kumosql_sql::ast::*;
use kumosql_sql::expr_walk::{expr_any, visit_expr_mut_top_down, TopDown};
use kumosql_sql::printer::expr_to_sql;

mod regroup;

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
    /// A variant has a window, QUALIFY, HAVING, a named WINDOW or SELECT AS, or is DISTINCT
    /// where the callers may not keep it.
    NotFilterable,
    /// The variants do not read the same FROM clause (and GROUP BY).
    DifferentSources,
    /// A grouped variant has filters the others do not.
    GroupedFilters,
    /// Some variants aggregate and others do not.
    MixedAggregation,
    /// Grouped variants whose filters differ, with an aggregate or GROUP BY that cannot be
    /// combined again from finer groups.
    NotReaggregable,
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
            PlanRefusal::MixedAggregation => "mixed_aggregation",
            PlanRefusal::NotReaggregable => "not_reaggregable",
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
                "a variant has a window function, QUALIFY, HAVING or SELECT AS, so filtering a shared superset afterwards could change rows"
            }
            PlanRefusal::DifferentSources => "the variants do not read the same FROM and GROUP BY",
            PlanRefusal::GroupedFilters => {
                "the variants aggregate and differ in their filters, so a shared superset would change the groups"
            }
            PlanRefusal::MixedAggregation => "some variants aggregate and others do not",
            PlanRefusal::NotReaggregable => {
                "the variants differ in their filters or HAVING, and an aggregate or GROUP BY of one cannot be combined again from finer groups (such as COUNT or SUM of DISTINCT values, STRING_AGG or ROLLUP)"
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
    /// What each caller rests on if it is not proved (FLOAT64 sums added again, AVG rebuilt).
    pub notes: Vec<Vec<String>>,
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

/// Which shapes beyond the plain ones a plan may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Shapes {
    /// Keep two definitions of one column name under distinct generated names.
    rename_conflicts: bool,
    /// Share the rows before DISTINCT, and keep it in the callers that have it.
    distinct: bool,
    /// Group finer than aggregated variants, and filter and combine in the callers.
    regroup: bool,
}

fn aggregates(s: &Select) -> bool {
    s.group_by.is_some()
        || s.projection.iter().any(|i| match i {
            SelectItem::Expr { expr, .. } => kumosql_pipeline::sqlutil::has_aggregate(expr),
            _ => false,
        })
}

/// The SELECT with `GROUP BY` positions and output names replaced by the expressions they name,
/// so that reordering or renaming the columns cannot change the groups.
fn resolved_groups(s: &Select) -> Select {
    let mut out = s.clone();
    if out.group_by == Some(GroupBy::All) {
        let keys: Vec<GroupByItem> = s
            .projection
            .iter()
            .filter_map(|p| match p {
                SelectItem::Expr { expr, .. }
                    if !kumosql_pipeline::sqlutil::has_aggregate(expr) =>
                {
                    Some(GroupByItem::Expr(expr.clone()))
                }
                _ => None,
            })
            .collect();
        if !keys.is_empty() {
            out.group_by = Some(GroupBy::Items(keys));
        }
    }
    let Some(GroupBy::Items(items)) = &mut out.group_by else {
        return out;
    };
    for item in items {
        let GroupByItem::Expr(e) = item else { continue };
        let named = match e {
            Expr::Literal(Literal::Int(n)) => n
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .and_then(|n| s.projection.get(n)),
            Expr::Identifier(i) => s.projection.iter().find(|p| {
                p.output_name()
                    .is_some_and(|n| n.eq_ignore_ascii_case(&i.value))
            }),
            _ => None,
        };
        if let Some(SelectItem::Expr { expr, .. }) = named {
            *e = expr.clone();
        }
    }
    out
}

/// Every column name the variants return or read (lower case), which a generated name must not
/// take.
fn taken_names(selects: &[&Select]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for s in selects {
        let mut read = |e: &Expr| {
            let _ = kumosql_sql::expr_walk::walk_expr_cf::<()>(e, false, &mut |x| {
                match x {
                    Expr::Identifier(i) => {
                        out.insert(i.value.to_lowercase());
                    }
                    Expr::CompoundIdentifier(parts) => {
                        out.extend(parts.iter().map(|p| p.value.to_lowercase()));
                    }
                    _ => {}
                }
                ControlFlow::Continue(())
            });
        };
        for item in &s.projection {
            if let SelectItem::Expr { expr, .. } = item {
                read(expr);
            }
        }
        if let Some(w) = &s.where_clause {
            read(w);
        }
        out.extend(
            s.projection
                .iter()
                .filter_map(|i| i.output_name())
                .map(|n| n.to_lowercase()),
        );
    }
    out
}

/// `expr AS name`, without the alias when the expression is already named so.
fn aliased(expr: Expr, name: &str) -> SelectItem {
    let bare = SelectItem::Expr {
        expr: expr.clone(),
        alias: None,
    };
    if bare.output_name().is_some_and(|n| n == name) {
        return bare;
    }
    SelectItem::Expr {
        expr,
        alias: Some(Ident::new(name)),
    }
}

/// `base`, or `base_2`, `base_3`, ... : the first no shared column has.
fn free_name(base: &str, items: &[(String, String, SelectItem)]) -> String {
    let mut candidate = base.to_string();
    let mut n = 1;
    while items.iter().any(|(x, _, _)| *x == candidate) {
        n += 1;
        candidate = format!("{base}_{n}");
    }
    candidate
}

/// A GROUP BY entry that cannot be read as another column's name: its position when it could.
fn unambiguous_group(group: Expr, items: &[(String, String, SelectItem)]) -> Expr {
    let Expr::Identifier(i) = &group else {
        return group;
    };
    let printed = text(&group);
    let shadowed = items
        .iter()
        .any(|(n, p, _)| n.eq_ignore_ascii_case(&i.value) && *p != printed);
    match items.iter().position(|(_, p, _)| *p == printed) {
        Some(position) if shadowed => Expr::Literal(Literal::Int((position + 1).to_string())),
        _ => group,
    }
}

/// Write the combining caller `r` into `select`: `parts` are the shared names of its columns.
fn regrouped_caller(
    select: &mut Select,
    r: &regroup::Regrouped,
    parts: &[(String, String)],
    keys: &[String],
    target: &ObjectName,
) {
    let mut shared: BTreeMap<String, String> = BTreeMap::new();
    for (n, (name, _)) in parts.iter().enumerate() {
        shared.insert(regroup::part_name(n), name.clone());
    }
    for (n, name) in keys.iter().enumerate() {
        shared.insert(regroup::key_name(n), name.clone());
    }
    // GROUP BY and HAVING may read an output name before a column: qualify those
    let renamed: BTreeSet<String> = r
        .outputs
        .iter()
        .filter(|(e, name)| {
            !matches!(e, Expr::Identifier(i)
                if shared.get(&i.value).is_some_and(|s| s.eq_ignore_ascii_case(name)))
        })
        .map(|(_, name)| name.to_lowercase())
        .collect();
    let read = |e: &Expr, qualify: bool| {
        let mut e = e.clone();
        let _ = visit_expr_mut_top_down::<()>(&mut e, false, &mut |x| {
            let Expr::Identifier(i) = x else {
                return TopDown::Descend;
            };
            if let Some(name) = shared.get(&i.value) {
                *x = match target.parts().last() {
                    Some(table) if qualify && renamed.contains(&name.to_lowercase()) => {
                        Expr::CompoundIdentifier(vec![
                            Ident::new(table.clone()),
                            Ident::new(name.clone()),
                        ])
                    }
                    _ => Expr::Identifier(Ident::new(name.clone())),
                };
            }
            TopDown::Skip
        });
        e
    };
    select.projection = r
        .outputs
        .iter()
        .map(|(e, name)| aliased(read(e, false), name))
        .collect();
    let mut groups: Vec<Expr> = Vec::new();
    for g in &r.group_by {
        let g = read(g, true);
        if !groups.contains(&g) {
            groups.push(g);
        }
    }
    select.group_by = (!groups.is_empty())
        .then(|| GroupBy::Items(groups.into_iter().map(GroupByItem::Expr).collect()));
    select.having = r.having.as_ref().map(|h| read(h, true));
    if let Some(filter) = &r.filter {
        let filters = select.where_clause.take();
        select.where_clause = Expr::and_all(filters.into_iter().chain([read(filter, false)]));
    }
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
    /// The first variant, with its `GROUP BY` written out as expressions.
    first: Select,
    shared_filters: Vec<Expr>,
    residuals: Vec<Vec<Expr>>,
    items: Vec<(String, String, SelectItem)>,
    columns: Vec<String>,
    callers: Vec<Query>,
    residual_texts: Vec<Vec<String>>,
    notes: Vec<Vec<String>>,
    variants: std::marker::PhantomData<&'a Query>,
}

impl<'a> PlanContext<'a> {
    fn new(
        variants: &'a [Query],
        target: &ObjectName,
        shapes: Shapes,
    ) -> Result<Self, PlanRefusal> {
        if variants.len() < 2 {
            return Err(PlanRefusal::TooFew);
        }
        let selects: Vec<&Select> = variants
            .iter()
            .map(plain_select)
            .collect::<Result<_, _>>()?;
        for s in &selects {
            if (s.distinct && !shapes.distinct)
                || s.select_as.is_some()
                || (s.having.is_some() && !(shapes.regroup && aggregates(s)))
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
        let resolved: Vec<Select> = selects.iter().map(|s| resolved_groups(s)).collect();
        let first_from = from_text(&resolved[0]);
        if resolved[1..].iter().any(|s| from_text(s) != first_from) {
            return Err(PlanRefusal::DifferentSources);
        }
        let grouped = aggregates(selects[0]);
        if selects[1..].iter().any(|s| aggregates(s) != grouped) {
            return Err(PlanRefusal::MixedAggregation);
        }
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
        let filtered = residuals.iter().any(|r| !r.is_empty());
        if grouped && filtered && !shapes.regroup {
            return Err(PlanRefusal::GroupedFilters);
        }
        // grouped variants whose rows or groups differ are grouped finer and combined again
        let regroup = grouped && (filtered || selects.iter().any(|s| s.having.is_some()));
        let mut group_keys: Vec<Expr> = Vec::new();
        let mut extra: BTreeMap<String, Expr> = BTreeMap::new();
        let mut regrouped: Vec<regroup::Regrouped> = Vec::new();
        if regroup {
            group_keys = regroup::keys(&resolved[0])?;
            let printed: Vec<String> = group_keys.iter().map(text).collect();
            let aliases = bound_aliases(selects[0]);
            for (index, residual) in residuals.iter().enumerate() {
                let own_aliases = bound_aliases(selects[index]);
                for filter in residual {
                    if has_subquery(filter) || windowed(filter) {
                        return Err(PlanRefusal::UnsupportedFilter);
                    }
                    for (reference, _) in column_refs(filter, &own_aliases)? {
                        if !printed.contains(&reference) && !extra.contains_key(&reference) {
                            let expr = parse_ref(&reference, &aliases)?;
                            extra.insert(reference, expr);
                        }
                    }
                }
            }
            for (index, s) in resolved.iter().enumerate() {
                let fixed = regroup::pinned(&residuals[index]);
                // one group over all rows must still return a row when none is left
                let single_row = extra.keys().all(|c| fixed.values.contains(c))
                    && (!group_keys.is_empty() || extra.is_empty());
                let null_row = !group_keys.is_empty()
                    && extra
                        .keys()
                        .all(|c| fixed.values.contains(c) || fixed.nulls.contains(c));
                regrouped.push(if single_row {
                    regroup::variant(s, &printed, true)?
                } else {
                    // the prover follows combined groups better than a group fixed by IS NULL
                    match regroup::variant(s, &printed, false) {
                        Err(_) if null_row => regroup::variant(s, &printed, true)?,
                        combined => combined?,
                    }
                });
            }
            // an aggregate HAVING reads is often one a caller returns: share that column
            let returned: BTreeMap<String, String> = regrouped
                .iter()
                .flat_map(|r| &r.parts)
                .filter(|p| !p.having)
                .map(|p| (text(&p.expr), p.name.clone()))
                .collect();
            for part in regrouped.iter_mut().flat_map(|r| &mut r.parts) {
                if let Some(name) = returned.get(&text(&part.expr)).filter(|_| part.having) {
                    part.name = name.clone();
                }
            }
        }
        // the columns every variant needs: (lower-case name, name, printed expression, item)
        let needed: Vec<Vec<SelectItem>> = if regroup {
            regrouped
                .iter()
                .map(|r| {
                    r.parts
                        .iter()
                        .map(|p| aliased(p.expr.clone(), &p.name))
                        .collect()
                })
                .collect()
        } else {
            selects.iter().map(|s| s.projection.clone()).collect()
        };
        let mut returned: Vec<Vec<(String, String, String, &SelectItem)>> = Vec::new();
        for projection in &needed {
            let mut mine = Vec::new();
            let mut mine_lower: BTreeSet<String> = BTreeSet::new();
            for item in projection {
                let SelectItem::Expr { expr, .. } = item else {
                    return Err(PlanRefusal::UnnamedColumn);
                };
                let Some(name) = item.output_name().filter(|n| !n.is_empty()) else {
                    return Err(PlanRefusal::UnnamedColumn);
                };
                let lower = name.to_lowercase();
                // two parts of one caller may prefer one name: they are renamed below
                if !mine_lower.insert(lower.clone()) && !regroup {
                    return Err(PlanRefusal::UnnamedColumn);
                }
                mine.push((lower, name, text(expr), item));
            }
            returned.push(mine);
        }
        let mut definitions: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for (lower, _, printed, _) in returned.iter().flatten() {
            definitions.entry(lower).or_default().insert(printed);
        }
        let conflicting: BTreeSet<&str> = definitions
            .iter()
            .filter(|(_, d)| d.len() > 1)
            .map(|(n, _)| *n)
            .collect();
        if !conflicting.is_empty() && !shapes.rename_conflicts {
            return Err(PlanRefusal::ConflictingColumn);
        }
        // the union of the columns; a name with two definitions gets one generated name each
        let mut taken = taken_names(&selects);
        let mut items: Vec<(String, String, SelectItem)> = Vec::new();
        let mut outputs: Vec<Vec<(String, String)>> = Vec::new();
        for mine in &returned {
            let mut reads = Vec::with_capacity(mine.len());
            for (lower, name, printed, item) in mine {
                let renamed = conflicting.contains(lower.as_str());
                let found = items
                    .iter()
                    .find(|(n, p, _)| p == printed && (renamed || n == lower))
                    .filter(|(n, _, _)| !renamed || n.starts_with(&format!("{lower}_")))
                    .map(|(n, _, _)| n.clone());
                let shared = match found {
                    Some(n) => n,
                    None if !renamed => {
                        items.push((lower.clone(), printed.clone(), (*item).clone()));
                        lower.clone()
                    }
                    None => {
                        let mut n = 1;
                        let generated = loop {
                            let candidate = format!("{lower}_{n}");
                            if taken.insert(candidate.clone()) {
                                break candidate;
                            }
                            n += 1;
                        };
                        let SelectItem::Expr { expr, .. } = item else {
                            return Err(PlanRefusal::UnnamedColumn);
                        };
                        items.push((
                            generated.clone(),
                            printed.clone(),
                            SelectItem::Expr {
                                expr: expr.clone(),
                                alias: Some(Ident::new(generated.clone())),
                            },
                        ));
                        generated
                    }
                };
                reads.push((shared, name.clone()));
            }
            outputs.push(reads);
        }
        // the group keys, which callers combine by
        let mut shared_keys: Vec<String> = Vec::new();
        for key in &group_keys {
            let printed = text(key);
            let existing = items
                .iter()
                .find(|(_, p, _)| *p == printed)
                .map(|(n, _, _)| n.clone());
            let name = match existing {
                Some(n) => n,
                None => {
                    let base = match key {
                        Expr::Identifier(i) => i.value.to_lowercase(),
                        Expr::CompoundIdentifier(parts) => parts
                            .last()
                            .map_or_else(|| "key".into(), |i| i.value.to_lowercase()),
                        _ => "key".into(),
                    };
                    let name = free_name(&base, &items);
                    items.push((name.clone(), printed, aliased(key.clone(), &name)));
                    name
                }
            };
            shared_keys.push(name);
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
                            let candidate = free_name(&lower, &items);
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
        if residuals.iter().all(Vec::is_empty)
            && !regroup
            && outputs.iter().collect::<BTreeSet<_>>().len() == 1
            && selects.iter().all(|s| s.distinct == selects[0].distinct)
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
                .map(|(shared, name)| {
                    let renamed = !shared.eq_ignore_ascii_case(name);
                    SelectItem::Expr {
                        expr: Expr::Identifier(Ident::new(if renamed {
                            shared.clone()
                        } else {
                            name.clone()
                        })),
                        alias: renamed.then(|| Ident::new(name.clone())),
                    }
                })
                .collect();
            let mut select = Select::new(projection);
            select.distinct = selects[index].distinct;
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
            if let Some(r) = regrouped.get(index) {
                regrouped_caller(&mut select, r, &outputs[index], &shared_keys, target);
            }
            callers.push(Query::from_select(select));
        }
        let mut first = resolved[0].clone();
        first.distinct = false;
        if regroup {
            // HAVING is the callers'; the shared model also groups by the filtered columns
            first.having = None;
            let groups: Vec<GroupByItem> = group_keys
                .iter()
                .cloned()
                .chain(extra.into_values())
                .map(|g| GroupByItem::Expr(unambiguous_group(g, &items)))
                .collect();
            first.group_by = (!groups.is_empty()).then_some(GroupBy::Items(groups));
        }
        let notes = (0..residuals.len())
            .map(|i| {
                regrouped.get(i).map_or_else(Vec::new, |r| {
                    r.notes.iter().map(|n| n.to_string()).collect()
                })
            })
            .collect();
        Ok(PlanContext {
            first,
            shared_filters,
            residuals,
            items,
            columns,
            callers,
            residual_texts,
            notes,
            variants: std::marker::PhantomData,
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
            notes: self.notes.clone(),
            widened: widen.as_ref().map(text),
        }
    }
}

/// Every distinct plan ([`plan_with`]), most narrowed first: the IN list, the disjunction, then none.
pub fn plans(variants: &[Query], target: &ObjectName) -> Result<Vec<SupersetPlan>, PlanRefusal> {
    all_plans(&PlanContext::new(variants, target, Shapes::default())?)
}

/// [`plans`] that also shares a column name with two definitions, DISTINCT variants, and
/// aggregated variants with different filters (see the module documentation).
/// Every caller still has to be proved.
pub(crate) fn plans_for_report(
    variants: &[Query],
    target: &ObjectName,
) -> Result<Vec<SupersetPlan>, PlanRefusal> {
    let shapes = Shapes {
        rename_conflicts: true,
        distinct: true,
        regroup: true,
    };
    all_plans(&PlanContext::new(variants, target, shapes)?)
}

fn all_plans(ctx: &PlanContext<'_>) -> Result<Vec<SupersetPlan>, PlanRefusal> {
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
    Ok(PlanContext::new(variants, target, Shapes::default())?.build(widen))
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

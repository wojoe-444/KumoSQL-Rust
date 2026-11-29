//! Join ordering and cardinality estimation for select-project-join queries.
//!
//! * [`parse_join_query`]: the join graph of a query (relations, per-relation filters, equi-join
//!   edges, residual multi-relation predicates).
//! * [`Statistics`]: offline statistics gathered from the data itself (never from query results):
//!   per table a row count and a uniform sample, preceded by the rows whose unique key is a
//!   frequent join value, stored in full; per join-key domain (columns joined to each other, by
//!   union-find) bins over the key values, the most frequent values getting a bin each and the
//!   rest split into ranges of equal total frequency; per key column and bin the number of rows
//!   and of distinct values. Saved as versioned, validated, gzip-compressed JSON that the Python
//!   implementation reads and writes too ([`Statistics::save`], [`Statistics::load`]).
//! * [`FactorEstimator`]: estimates for connected sub-joins (FactorJoin, Wu et al., SIGMOD 2023,
//!   simplified to sample-based per-bin filter rates): a relation's filtered size comes from its
//!   filters run on the stored rows; lookups (a relation joined through one unique column) fold
//!   into the relation they describe, repeatedly, so a filter crosses joins; each equivalence
//!   class of joined columns is joined bin by bin, rows spread evenly over the distinct values
//!   of a bin; classes are independent.
//! * [`optimize`]: DPccp over connected sub-graph / complement pairs (no cross products) under
//!   the `cout` or `hash` cost model; very large graphs fall back to [`greedy`].
//! * [`query_features`], [`query_over_view_features`], [`build_features`]: scan, join and write
//!   work of a query, of the query over a stored view, and of building the view.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_sql::ast::*;
use kumosql_sql::printer::expr_to_sql;
use serde::{Deserialize, Serialize};

use crate::sqlutil;

// ------------------------------------------------------------------ the join graph

/// An equi-join edge `left.left_col = right.right_col`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Edge {
    pub left: String,
    pub left_col: String,
    pub right: String,
    pub right_col: String,
}

impl Edge {
    pub fn other(&self, alias: &str) -> &str {
        if alias == self.left {
            &self.right
        } else {
            &self.left
        }
    }

    pub fn col(&self, alias: &str) -> &str {
        if alias == self.left {
            &self.left_col
        } else {
            &self.right_col
        }
    }
}

/// The join graph of one query.
#[derive(Debug, Clone, PartialEq)]
pub struct JoinQuery {
    pub sql: String,
    /// alias -> table (lower case).
    pub tables: BTreeMap<String, String>,
    /// alias -> single-relation predicates.
    pub filters: BTreeMap<String, Vec<Expr>>,
    pub edges: Vec<Edge>,
    /// Predicates over several relations, with the relations they read.
    pub residual: Vec<(BTreeSet<String>, Expr)>,
    pub select: Vec<SelectItem>,
    pub group_by: Option<GroupBy>,
    pub having: Option<Expr>,
    pub order_by: Vec<OrderByExpr>,
    pub limit: Option<Limit>,
}

impl JoinQuery {
    pub fn aliases(&self) -> Vec<String> {
        self.tables.keys().cloned().collect()
    }

    pub fn neighbours(&self, alias: &str) -> BTreeSet<String> {
        self.edges
            .iter()
            .filter(|e| e.left == alias || e.right == alias)
            .map(|e| e.other(alias).to_string())
            .collect()
    }

    pub fn edges_between(&self, left: &BTreeSet<String>, right: &BTreeSet<String>) -> Vec<&Edge> {
        self.edges
            .iter()
            .filter(|e| {
                (left.contains(&e.left) && right.contains(&e.right))
                    || (left.contains(&e.right) && right.contains(&e.left))
            })
            .collect()
    }

    pub fn edges_within(&self, subset: &BTreeSet<String>) -> Vec<&Edge> {
        self.edges
            .iter()
            .filter(|e| subset.contains(&e.left) && subset.contains(&e.right))
            .collect()
    }

    pub fn is_connected(&self, subset: &BTreeSet<String>) -> bool {
        let Some(first) = subset.iter().next() else {
            return false;
        };
        let mut seen = BTreeSet::from([first.clone()]);
        let mut todo = vec![first.clone()];
        while let Some(current) = todo.pop() {
            for next in self.neighbours(&current) {
                if subset.contains(&next) && seen.insert(next.clone()) {
                    todo.push(next);
                }
            }
        }
        seen == *subset
    }
}

fn lower_columns(e: &mut Expr) {
    sqlutil::transform_bottom_up(e, &mut |x| match x {
        Expr::Identifier(i) => i.value = i.value.to_lowercase(),
        Expr::CompoundIdentifier(parts) => {
            for p in parts.iter_mut() {
                p.value = p.value.to_lowercase();
            }
        }
        _ => {}
    });
}

fn qualifier_of(e: &Expr) -> Option<(String, String)> {
    match e.unnested() {
        Expr::CompoundIdentifier(p) if p.len() == 2 => {
            Some((p[0].value.clone(), p[1].value.clone()))
        }
        _ => None,
    }
}

/// Parse a select-project-join query into a join graph.
pub fn parse_join_query(sql: &str) -> Result<JoinQuery, String> {
    let q =
        kumosql_sql::parse_query(sql.trim().trim_end_matches(';')).map_err(|e| e.to_string())?;
    let SetExpr::Select(select) = &q.body else {
        return Err("only SELECT queries are supported".into());
    };
    if q.with.is_some() {
        return Err("only SELECT queries are supported".into());
    }
    let mut tables = BTreeMap::new();
    let mut nodes: Vec<Expr> = sqlutil::split_and_opt(select.where_clause.as_ref())
        .into_iter()
        .cloned()
        .collect();
    for t in &select.from {
        for (factor, join) in std::iter::once((&t.relation, None))
            .chain(t.joins.iter().map(|j| (&j.relation, Some(j))))
        {
            let TableFactor::Table { name, alias, .. } = factor else {
                return Err("derived tables are not supported".into());
            };
            let table = name
                .parts()
                .last()
                .cloned()
                .unwrap_or_default()
                .to_lowercase();
            let alias = alias
                .as_ref()
                .map(|a| a.value.to_lowercase())
                .unwrap_or_else(|| table.clone());
            tables.insert(alias, table);
            if let Some(Join {
                constraint: JoinConstraint::On(on),
                ..
            }) = join
            {
                nodes.extend(sqlutil::split_and(on).into_iter().cloned());
            }
        }
    }
    let single = if tables.len() == 1 {
        tables.keys().next().cloned()
    } else {
        None
    };
    let mut filters: BTreeMap<String, Vec<Expr>> =
        tables.keys().map(|a| (a.clone(), Vec::new())).collect();
    let mut edges = Vec::new();
    let mut residual = Vec::new();
    for mut node in nodes {
        lower_columns(&mut node);
        let refs: BTreeSet<String> = sqlutil::columns_of(&node)
            .iter()
            .filter_map(|c| qualifier_of(c).map(|(t, _)| t).or_else(|| single.clone()))
            .collect();
        if let Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } = node.unnested()
        {
            if let (Some((lt, lc)), Some((rt, rc))) = (qualifier_of(left), qualifier_of(right)) {
                if lt != rt && tables.contains_key(&lt) && tables.contains_key(&rt) {
                    edges.push(Edge {
                        left: lt,
                        left_col: lc,
                        right: rt,
                        right_col: rc,
                    });
                    continue;
                }
            }
        }
        if refs.len() == 1 {
            let alias = refs.into_iter().next().expect("one");
            if let Some(list) = filters.get_mut(&alias) {
                list.push(node);
                continue;
            }
            return Err(format!("unknown relation {alias}"));
        }
        if refs.is_empty() {
            continue;
        }
        residual.push((refs, node));
    }
    Ok(JoinQuery {
        sql: sql.to_string(),
        tables,
        filters,
        edges,
        residual,
        select: select.projection.clone(),
        group_by: select.group_by.clone(),
        having: select.having.clone(),
        order_by: q.order_by.clone(),
        limit: q.limit.clone(),
    })
}

// ------------------------------------------------------------------ statistics, predicates, estimator

mod estimator;
mod predicates;
mod scalar;
mod stats;

pub use estimator::{Estimator, FactorEstimator};
pub use predicates::passing_rows;
pub use scalar::Scalar;
pub use stats::{
    collect_statistics, key_domains, table_data, Binning, Domain, KeyStats, Statistics,
    StatsOptions, TableData, TableStats, STATS_VERSION,
};

// ------------------------------------------------------------------ planner

/// A join tree.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub aliases: BTreeSet<String>,
    pub card: f64,
    pub cost: f64,
    pub left: Option<Box<Plan>>,
    pub right: Option<Box<Plan>>,
}

impl Plan {
    fn leaf(alias: &str, card: f64) -> Self {
        Plan {
            aliases: BTreeSet::from([alias.to_string()]),
            card,
            cost: 0.0,
            left: None,
            right: None,
        }
    }

    pub fn is_leaf(&self) -> bool {
        self.left.is_none()
    }

    /// Every join of the tree, children first.
    pub fn joins(&self) -> Vec<&Plan> {
        match (&self.left, &self.right) {
            (Some(l), Some(r)) => {
                let mut out = l.joins();
                out.extend(r.joins());
                out.push(self);
                out
            }
            _ => Vec::new(),
        }
    }
}

impl std::fmt::Display for Plan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.left, &self.right) {
            (Some(l), Some(r)) => write!(f, "({l} ⋈ {r})"),
            _ => write!(
                f,
                "{}",
                self.aliases.iter().next().cloned().unwrap_or_default()
            ),
        }
    }
}

fn join_cost(model: &str, out: f64, left: &Plan, right: &Plan) -> (f64, bool) {
    let swap = left.card < right.card;
    if model == "cout" {
        return (out, swap);
    }
    let (small, big) = if left.card <= right.card {
        (left.card, right.card)
    } else {
        (right.card, left.card)
    };
    (out + big + 2.0 * small, swap)
}

/// The cheapest bushy join tree without cross products (DPccp); greedy above 14 relations.
pub fn optimize(
    query: &JoinQuery,
    card: &mut dyn FnMut(&BTreeSet<String>) -> f64,
    model: &str,
) -> Result<Plan, String> {
    let aliases = query.aliases();
    let n = aliases.len();
    if n == 0 {
        return Err("no relations".into());
    }
    if n > 14 {
        return greedy(query, card, model);
    }
    let set_of = |mask: usize| -> BTreeSet<String> {
        (0..n)
            .filter(|i| mask & (1 << i) != 0)
            .map(|i| aliases[i].clone())
            .collect()
    };
    let mut best: BTreeMap<usize, Plan> = BTreeMap::new();
    for (i, a) in aliases.iter().enumerate() {
        let c = card(&BTreeSet::from([a.clone()])).max(0.0);
        best.insert(1 << i, Plan::leaf(a, c));
    }
    let full = (1usize << n) - 1;
    let mut masks: Vec<usize> = (1..=full).filter(|m| m.count_ones() >= 2).collect();
    masks.sort_by_key(|m| m.count_ones());
    for mask in masks {
        let set = set_of(mask);
        if !query.is_connected(&set) {
            continue;
        }
        let out = card(&set).max(0.0);
        let mut chosen: Option<Plan> = None;
        let mut sub = (mask - 1) & mask;
        while sub > 0 {
            let other = mask & !sub;
            if sub < other {
                if let (Some(l), Some(r)) = (best.get(&sub), best.get(&other)) {
                    if !query.edges_between(&l.aliases, &r.aliases).is_empty() {
                        let (step, swap) = join_cost(model, out, l, r);
                        let cost = l.cost + r.cost + step;
                        if chosen.as_ref().map_or(true, |c| cost < c.cost) {
                            let (left, right) = if swap {
                                (r.clone(), l.clone())
                            } else {
                                (l.clone(), r.clone())
                            };
                            chosen = Some(Plan {
                                aliases: set.clone(),
                                card: out,
                                cost,
                                left: Some(Box::new(left)),
                                right: Some(Box::new(right)),
                            });
                        }
                    }
                }
            }
            sub = (sub - 1) & mask;
        }
        if let Some(p) = chosen {
            best.insert(mask, p);
        }
    }
    best.remove(&full)
        .ok_or_else(|| "join graph is not connected".to_string())
}

/// Greedy operator ordering: repeatedly join the pair with the smallest result.
pub fn greedy(
    query: &JoinQuery,
    card: &mut dyn FnMut(&BTreeSet<String>) -> f64,
    model: &str,
) -> Result<Plan, String> {
    let mut plans: Vec<Plan> = query
        .aliases()
        .iter()
        .map(|a| Plan::leaf(a, card(&BTreeSet::from([a.clone()])).max(0.0)))
        .collect();
    while plans.len() > 1 {
        let mut best: Option<((f64, f64), usize, usize, bool)> = None;
        for i in 0..plans.len() {
            for j in i + 1..plans.len() {
                if query
                    .edges_between(&plans[i].aliases, &plans[j].aliases)
                    .is_empty()
                {
                    continue;
                }
                let union: BTreeSet<String> =
                    plans[i].aliases.union(&plans[j].aliases).cloned().collect();
                let out = card(&union).max(0.0);
                let (step, swap) = join_cost(model, out, &plans[i], &plans[j]);
                if best.as_ref().map_or(true, |b| (out, step) < b.0) {
                    best = Some(((out, step), i, j, swap));
                }
            }
        }
        let Some(((out, step), i, j, swap)) = best else {
            return Err("join graph is not connected".into());
        };
        let (a, b) = (plans[i].clone(), plans[j].clone());
        let (left, right) = if swap {
            (b.clone(), a.clone())
        } else {
            (a.clone(), b.clone())
        };
        let merged = Plan {
            aliases: a.aliases.union(&b.aliases).cloned().collect(),
            card: out,
            cost: a.cost + b.cost + step,
            left: Some(Box::new(left)),
            right: Some(Box::new(right)),
        };
        plans = plans
            .into_iter()
            .enumerate()
            .filter(|(k, _)| *k != i && *k != j)
            .map(|(_, p)| p)
            .collect();
        plans.push(merged);
    }
    plans.pop().ok_or_else(|| "no relations".into())
}

/// Cost of a fixed plan under another cardinality function (e.g. true sizes).
pub fn plan_cost(plan: &Plan, card: &mut dyn FnMut(&BTreeSet<String>) -> f64, model: &str) -> f64 {
    let (Some(l), Some(r)) = (&plan.left, &plan.right) else {
        return 0.0;
    };
    let left = Plan {
        card: card(&l.aliases),
        ..(**l).clone()
    };
    let right = Plan {
        card: card(&r.aliases),
        ..(**r).clone()
    };
    let (step, _) = join_cost(model, card(&plan.aliases), &left, &right);
    plan_cost(l, card, model) + plan_cost(r, card, model) + step
}

/// The query with its FROM clause rewritten as the plan's explicit join tree.
pub fn to_sql(query: &JoinQuery, plan: &Plan) -> String {
    let mut used: BTreeSet<usize> = BTreeSet::new();
    fn build(query: &JoinQuery, p: &Plan, used: &mut BTreeSet<usize>) -> String {
        let (Some(l), Some(r)) = (&p.left, &p.right) else {
            let alias = p.aliases.iter().next().cloned().unwrap_or_default();
            return format!("`{}` AS `{alias}`", query.tables[&alias]);
        };
        let mut left = build(query, l, used);
        let mut right = build(query, r, used);
        let mut conds: Vec<String> = query
            .edges_between(&l.aliases, &r.aliases)
            .iter()
            .map(|e| {
                format!(
                    "`{}`.`{}` = `{}`.`{}`",
                    e.left, e.left_col, e.right, e.right_col
                )
            })
            .collect();
        for (k, (refs, node)) in query.residual.iter().enumerate() {
            if !used.contains(&k) && refs.is_subset(&p.aliases) {
                used.insert(k);
                conds.push(expr_to_sql(node));
            }
        }
        if !l.is_leaf() {
            left = format!("({left})");
        }
        if !r.is_leaf() {
            right = format!("({right})");
        }
        let on = if conds.is_empty() {
            "TRUE".to_string()
        } else {
            conds.join(" AND ")
        };
        format!("{left} JOIN {right} ON {on}")
    }
    let tree = build(query, plan, &mut used);
    let filters: Vec<String> = query.filters.values().flatten().map(expr_to_sql).collect();
    let select = if query.select.is_empty() {
        "COUNT(*)".to_string()
    } else {
        let s = Select::new(query.select.clone());
        let text = kumosql_sql::printer::query_to_sql_compact(&Query::from_select(s));
        text.trim_start_matches("SELECT ").to_string()
    };
    let mut sql = format!("SELECT {select} FROM {tree}");
    if !filters.is_empty() {
        sql.push_str(&format!(" WHERE {}", filters.join(" AND ")));
    }
    if let Some(GroupBy::Items(items)) = &query.group_by {
        let g: Vec<String> = items
            .iter()
            .filter_map(|i| match i {
                GroupByItem::Expr(e) => Some(expr_to_sql(e)),
                _ => None,
            })
            .collect();
        sql.push_str(&format!(" GROUP BY {}", g.join(", ")));
    }
    if let Some(h) = &query.having {
        sql.push_str(&format!(" HAVING {}", expr_to_sql(h)));
    }
    if !query.order_by.is_empty() {
        let o: Vec<String> = query
            .order_by
            .iter()
            .map(|o| {
                format!(
                    "{}{}",
                    expr_to_sql(&o.expr),
                    if o.asc == Some(false) { " DESC" } else { "" }
                )
            })
            .collect();
        sql.push_str(&format!(" ORDER BY {}", o.join(", ")));
    }
    if let Some(l) = &query.limit {
        sql.push_str(&format!(" LIMIT {}", expr_to_sql(&l.count)));
    }
    sql
}

// ------------------------------------------------------------------ view cost

/// The alias of the stored view in a contracted query.
pub const VIEW: &str = "__stored_view__";

/// Columns of `alias` that the query's filters, joins, residual predicates and outputs read.
pub fn columns_used(query: &JoinQuery, alias: &str) -> BTreeSet<String> {
    let mut used = BTreeSet::new();
    let single = query.tables.len() == 1;
    let mut take = |e: &Expr, any: bool| {
        for c in sqlutil::columns_of(e) {
            match qualifier_of(c) {
                Some((t, n)) if t == alias => {
                    used.insert(n);
                }
                None if any || single => {
                    if let Some(p) = sqlutil::column_parts(c).and_then(|p| p.last().cloned()) {
                        used.insert(p.to_lowercase());
                    }
                }
                _ => {}
            }
        }
    };
    for f in query.filters.get(alias).into_iter().flatten() {
        take(f, true);
    }
    for (refs, node) in &query.residual {
        if refs.contains(alias) {
            take(node, false);
        }
    }
    for item in &query.select {
        if let SelectItem::Expr { expr, .. } = item {
            take(expr, false);
        }
    }
    for e in &query.edges {
        if e.left == alias || e.right == alias {
            used.insert(e.col(alias).to_string());
        }
    }
    used
}

fn width(query: &JoinQuery, alias: &str) -> f64 {
    columns_used(query, alias).len().max(1) as f64
}

/// Scan and join work of `query` as written.
pub fn query_features(
    query: &JoinQuery,
    estimator: &mut dyn Estimator,
    rows: &BTreeMap<String, f64>,
) -> Result<BTreeMap<String, f64>, String> {
    let mut card = |s: &BTreeSet<String>| estimator.estimate(query, s);
    let plan = optimize(query, &mut card, "cout")?;
    let join = plan_cost(&plan, &mut card, "cout");
    let scan: f64 = query
        .tables
        .iter()
        .map(|(a, t)| rows.get(t).copied().unwrap_or(0.0) * width(query, a))
        .sum();
    Ok(BTreeMap::from([
        ("scan".into(), scan),
        ("join".into(), join),
        ("query".into(), 1.0),
    ]))
}

/// The query with the aliases in `group` replaced by one leaf (the stored view).
pub fn contract(query: &JoinQuery, group: &BTreeSet<String>) -> JoinQuery {
    let mut tables: BTreeMap<String, String> = query
        .tables
        .iter()
        .filter(|(a, _)| !group.contains(*a))
        .map(|(a, t)| (a.clone(), t.clone()))
        .collect();
    tables.insert(VIEW.into(), VIEW.into());
    let edges = query
        .edges
        .iter()
        .filter_map(|e| {
            let left = if group.contains(&e.left) {
                VIEW.to_string()
            } else {
                e.left.clone()
            };
            let right = if group.contains(&e.right) {
                VIEW.to_string()
            } else {
                e.right.clone()
            };
            (left != right).then(|| Edge {
                left,
                left_col: e.left_col.clone(),
                right,
                right_col: e.right_col.clone(),
            })
        })
        .collect();
    JoinQuery {
        filters: tables.keys().map(|a| (a.clone(), Vec::new())).collect(),
        tables,
        edges,
        residual: Vec::new(),
        ..query.clone()
    }
}

/// Scan and join work of `query` when the join of `group` is read from a stored view.
pub fn query_over_view_features(
    query: &JoinQuery,
    group: &BTreeSet<String>,
    estimator: &mut dyn Estimator,
    rows: &BTreeMap<String, f64>,
    view_rows: f64,
) -> Result<BTreeMap<String, f64>, String> {
    let contracted = contract(query, group);
    let mut card = |subset: &BTreeSet<String>| {
        let mut real = BTreeSet::new();
        for a in subset {
            if a == VIEW {
                real.extend(group.iter().cloned());
            } else {
                real.insert(a.clone());
            }
        }
        estimator.estimate(query, &real)
    };
    let plan = optimize(&contracted, &mut card, "cout")?;
    let join = plan_cost(&plan, &mut card, "cout");
    let view_width: f64 = group.iter().map(|a| width(query, a)).sum::<f64>().max(1.0);
    let scan: f64 = query
        .tables
        .iter()
        .filter(|(a, _)| !group.contains(*a))
        .map(|(a, t)| rows.get(t).copied().unwrap_or(0.0) * width(query, a))
        .sum();
    Ok(BTreeMap::from([
        ("scan".into(), scan + view_rows * view_width),
        ("join".into(), join),
        ("query".into(), 1.0),
    ]))
}

/// Work of storing `view`: scan, join and write.
pub fn build_features(
    view: &JoinQuery,
    estimator: &mut dyn Estimator,
    rows: &BTreeMap<String, f64>,
) -> Result<BTreeMap<String, f64>, String> {
    let all: BTreeSet<String> = view.tables.keys().cloned().collect();
    let size = estimator.estimate(view, &all);
    let mut card = |s: &BTreeSet<String>| estimator.estimate(view, s);
    let plan = optimize(view, &mut card, "cout")?;
    let join = plan_cost(&plan, &mut card, "cout");
    let scan: f64 = view
        .tables
        .iter()
        .map(|(a, t)| rows.get(t).copied().unwrap_or(0.0) * width(view, a))
        .sum();
    Ok(BTreeMap::from([
        ("scan".into(), scan),
        ("join".into(), join),
        ("write".into(), size * view.select.len().max(1) as f64),
        ("query".into(), 1.0),
        ("rows".into(), size),
    ]))
}

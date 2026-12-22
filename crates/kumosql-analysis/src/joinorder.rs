//! Join ordering and cardinality estimation for select-project-join queries.
//!
//! * [`parse_join_query`]: the join graph of a query (relations, per-relation filters, equi-join
//!   edges, residual multi-relation predicates). Only queries whose joins can be reordered
//!   without changing the result are accepted (inner / cross joins of plain tables); outer joins,
//!   `USING`, `NATURAL` and the like are refused with a reason.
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
//!   [`to_sql`] / [`try_to_sql`] rewrite the FROM and WHERE clauses of the original statement.
//! * [`query_features`], [`query_over_view_features`], [`build_features`]: scan, join and write
//!   work of a query, of the query over a stored view, and of building the view.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_prover::volatile::{scan_query, value_variation, Nondeterminism};
use kumosql_sql::ast::*;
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

/// A column as `(qualifier, name)`.
pub(crate) type JoinColumn = (String, String);

/// The columns that `pairs` set equal, directly or through others: one sorted list per class.
pub(crate) fn equal_columns(
    pairs: impl IntoIterator<Item = (JoinColumn, JoinColumn)>,
) -> Vec<Vec<JoinColumn>> {
    fn root(parent: &mut BTreeMap<JoinColumn, JoinColumn>, x: JoinColumn) -> JoinColumn {
        parent.entry(x.clone()).or_insert_with(|| x.clone());
        let mut current = x;
        loop {
            let up = parent[&current].clone();
            if up == current {
                return current;
            }
            current = up;
        }
    }
    let mut parent = BTreeMap::new();
    for (left, right) in pairs {
        let (a, b) = (root(&mut parent, left), root(&mut parent, right));
        parent.insert(a, b);
    }
    let columns: Vec<JoinColumn> = parent.keys().cloned().collect();
    let mut classes: BTreeMap<JoinColumn, Vec<JoinColumn>> = BTreeMap::new();
    for column in columns {
        let class = root(&mut parent, column.clone());
        classes.entry(class).or_default().push(column);
    }
    classes.into_values().collect()
}

/// `(t, a)` of `t.a`.
pub(crate) fn qualifier_of(e: &Expr) -> Option<(String, String)> {
    match e.unnested() {
        Expr::CompoundIdentifier(p) if p.len() == 2 => {
            Some((p[0].value.clone(), p[1].value.clone()))
        }
        _ => None,
    }
}

/// The select-project-join shape of a query, read once for [`parse_join_query`] and again for
/// [`try_to_sql`], so both see the same relations and conjuncts.
struct Scan {
    query: Query,
    /// alias -> table (lower case).
    tables: BTreeMap<String, String>,
    /// alias -> the table factor as written (schema path, alias case, ...).
    factors: BTreeMap<String, TableFactor>,
    /// Aliases in FROM order.
    order: Vec<String>,
    /// The WHERE conjuncts, then the ON conjuncts, as written.
    nodes: Vec<Expr>,
}

fn scan(sql: &str) -> Result<Scan, String> {
    let q =
        kumosql_sql::parse_query(sql.trim().trim_end_matches(';')).map_err(|e| e.to_string())?;
    if q.with.is_some() || q.is_pipe() {
        return Err("only plain SELECT queries are supported".into());
    }
    let SetExpr::Select(select) = &q.body else {
        return Err("only SELECT queries are supported".into());
    };
    let mut tables = BTreeMap::new();
    let mut factors = BTreeMap::new();
    let mut order = Vec::new();
    let mut nodes: Vec<Expr> = sqlutil::split_and_opt(select.where_clause.as_ref())
        .into_iter()
        .cloned()
        .collect();
    for t in &select.from {
        for (factor, join) in std::iter::once((&t.relation, None))
            .chain(t.joins.iter().map(|j| (&j.relation, Some(j))))
        {
            if let Some(join) = join {
                // Only inner joins can be reordered without changing the result; an outer join
                // decides which rows survive, USING / NATURAL merge columns.
                match join.kind {
                    JoinKind::Inner | JoinKind::Cross => {}
                    JoinKind::Left | JoinKind::Right | JoinKind::Full => {
                        return Err("outer joins are not supported: reordering them changes \
                                    the result"
                            .into());
                    }
                }
                if join.natural {
                    return Err("NATURAL JOIN is not supported; write the join with ON".into());
                }
                if matches!(join.constraint, JoinConstraint::Using(_)) {
                    return Err("JOIN ... USING is not supported; write the join with ON".into());
                }
            }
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
            if tables.insert(alias.clone(), table).is_some() {
                return Err(format!("relation name {alias} is used twice"));
            }
            factors.insert(alias.clone(), factor.clone());
            order.push(alias);
            if let Some(Join {
                constraint: JoinConstraint::On(on),
                ..
            }) = join
            {
                nodes.extend(sqlutil::split_and(on).into_iter().cloned());
            }
        }
    }
    Ok(Scan {
        query: q.clone(),
        tables,
        factors,
        order,
        nodes,
    })
}

/// `left.col = right.col` between two different relations of `tables`, from a lower-cased node.
fn edge_of(node: &Expr, tables: &BTreeMap<String, String>) -> Option<Edge> {
    let Expr::BinaryOp {
        left,
        op: BinaryOperator::Eq,
        right,
    } = node.unnested()
    else {
        return None;
    };
    let ((lt, lc), (rt, rc)) = (qualifier_of(left)?, qualifier_of(right)?);
    (lt != rt && tables.contains_key(&lt) && tables.contains_key(&rt)).then_some(Edge {
        left: lt,
        left_col: lc,
        right: rt,
        right_col: rc,
    })
}

/// Parse a select-project-join query into a join graph.
///
/// Only queries whose joins can be reordered without changing their result are accepted: plain
/// tables joined by inner / cross joins, comma lists and WHERE. Outer joins, `JOIN ... USING`,
/// `NATURAL JOIN`, derived tables, CTEs, set operations and pipe syntax are refused here, before
/// any planning.
pub fn parse_join_query(sql: &str) -> Result<JoinQuery, String> {
    let scan = scan(sql)?;
    let SetExpr::Select(select) = &scan.query.body else {
        return Err("only SELECT queries are supported".into());
    };
    let tables = scan.tables.clone();
    let single = if tables.len() == 1 {
        tables.keys().next().cloned()
    } else {
        None
    };
    let mut filters: BTreeMap<String, Vec<Expr>> =
        tables.keys().map(|a| (a.clone(), Vec::new())).collect();
    let mut edges = Vec::new();
    let mut residual = Vec::new();
    for mut node in scan.nodes.iter().cloned() {
        lower_columns(&mut node);
        let refs: BTreeSet<String> = sqlutil::columns_of(&node)
            .iter()
            .filter_map(|c| qualifier_of(c).map(|(t, _)| t).or_else(|| single.clone()))
            .collect();
        if let Some(edge) = edge_of(&node, &tables) {
            edges.push(edge);
            continue;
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
            // Estimation reads no relation for it; `to_sql` keeps it in the WHERE clause.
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
        order_by: scan.query.order_by.clone(),
        limit: scan.query.limit.clone(),
    })
}

// ------------------------------------------------------------------ statistics, predicates, estimator

mod estimator;
mod legacy;
mod predicates;
mod scalar;
mod stats;

pub use estimator::{Estimator, FactorEstimator};
pub use predicates::passing_rows;
pub use scalar::Scalar;
pub use stats::{
    collect_statistics, collect_statistics_with, key_domains, table_data, Binning, CollectOptions,
    Domain, KeyStats, Statistics, StatsOptions, TableData, TableStats, STATS_VERSION,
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
                        if chosen.as_ref().is_none_or(|c| cost < c.cost) {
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
                if best.as_ref().is_none_or(|b| (out, step) < b.0) {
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

/// The query with the plan's explicit join tree.
///
/// The original statement is edited as a syntax tree, so DISTINCT,
/// QUALIFY, windows, GROUP BY (ALL, ROLLUP, ...), HAVING, ORDER BY (NULLS FIRST / LAST,
/// COLLATE), LIMIT / OFFSET, the select list and table names as written (schema paths, aliases,
/// time travel) are kept. The equi-joins move into the ON clauses of the plan; every other
/// predicate (constants, unqualified columns, several relations, subqueries) stays in WHERE.
///
/// When the plan cannot be applied safely (see [`try_to_sql`]) the original SQL is returned
/// unchanged, which is always correct; use [`try_to_sql`] to learn why.
pub fn to_sql(query: &JoinQuery, plan: &Plan) -> String {
    try_to_sql(query, plan).unwrap_or_else(|_| query.sql.clone())
}

struct JoinConditionScope<'a> {
    aliases: &'a BTreeSet<&'a str>,
    needs_original_scope: bool,
}

impl Visitor for JoinConditionScope<'_> {
    fn visit_expr(&mut self, expr: &Expr) {
        if let Some(parts) = expr.column_parts() {
            self.needs_original_scope |=
                parts.len() < 2 || !self.aliases.contains(parts[0].to_lowercase().as_str());
        }
    }

    fn visit_query(&mut self, _: &Query) {
        self.needs_original_scope = true;
    }
}

/// [`to_sql`], or why the plan cannot be applied: the plan does not cover exactly the query's
/// relations, the query no longer matches its text, or a rewrite may change name binding, evaluation,
/// or output column order.
pub fn try_to_sql(query: &JoinQuery, plan: &Plan) -> Result<String, String> {
    let scan = scan(&query.sql)?;
    if scan.tables != query.tables {
        return Err("the join graph does not match the query text".into());
    }
    let aliases: BTreeSet<String> = scan.tables.keys().cloned().collect();
    if plan.aliases != aliases {
        return Err("the plan does not cover the query's relations".into());
    }
    if aliases.len() > 1 {
        // one value per query run is the same value under any join order
        let scan = Nondeterminism {
            stable: Vec::new(),
            ..scan_query(&scan.query)
        };
        if value_variation(&scan).is_some() || !scan.routines.is_empty() {
            return Err("volatile and unknown routines cannot be reordered safely".into());
        }
    }
    // Moving an ON predicate into WHERE can give an unqualified name or correlated query a
    // wider scope. With three or more relations we cannot assume it binds the same way.
    if aliases.len() > 2 {
        if let SetExpr::Select(select) = &scan.query.body {
            let mut names = scan.order.iter().map(String::as_str);
            for table in &select.from {
                let mut bound: BTreeSet<&str> = names.next().into_iter().collect();
                for join in &table.joins {
                    bound.extend(names.next());
                    if let JoinConstraint::On(on) = &join.constraint {
                        let mut scope = JoinConditionScope {
                            aliases: &bound,
                            needs_original_scope: false,
                        };
                        walk_expr(on, &mut scope);
                        if scope.needs_original_scope {
                            return Err(
                                "an ON predicate may bind differently outside its original join"
                                    .into(),
                            );
                        }
                    }
                }
            }
        }
    }
    // Split the conjuncts the way parse_join_query did.
    let mut edges: Vec<(Edge, Expr)> = Vec::new();
    let mut kept: Vec<Expr> = Vec::new();
    for node in &scan.nodes {
        let mut lowered = node.clone();
        lower_columns(&mut lowered);
        match edge_of(&lowered, &scan.tables) {
            Some(edge) => edges.push((edge, node.clone())),
            None => kept.push(node.clone()),
        }
    }
    if edges.iter().map(|(e, _)| e).ne(query.edges.iter()) {
        return Err("the join graph does not match the query text".into());
    }

    fn build(
        p: &Plan,
        factors: &BTreeMap<String, TableFactor>,
        edges: &[(Edge, Expr)],
        leaves: &mut Vec<String>,
    ) -> Result<TableWithJoins, String> {
        let (Some(l), Some(r)) = (&p.left, &p.right) else {
            let alias = match p.aliases.iter().collect::<Vec<_>>().as_slice() {
                [alias] => (*alias).clone(),
                _ => return Err("the plan has a leaf that is not one relation".into()),
            };
            leaves.push(alias.clone());
            let relation = factors
                .get(&alias)
                .cloned()
                .ok_or_else(|| format!("unknown relation {alias}"))?;
            return Ok(TableWithJoins {
                relation,
                joins: Vec::new(),
            });
        };
        if !l.aliases.is_disjoint(&r.aliases) || l.aliases.union(&r.aliases).ne(p.aliases.iter()) {
            return Err("the plan joins overlapping relations".into());
        }
        let mut left = build(l, factors, edges, leaves)?;
        let right = build(r, factors, edges, leaves)?;
        let conds: Vec<Expr> = edges
            .iter()
            .filter(|(e, _)| {
                (l.aliases.contains(&e.left) && r.aliases.contains(&e.right))
                    || (l.aliases.contains(&e.right) && r.aliases.contains(&e.left))
            })
            .map(|(_, expr)| expr.clone())
            .collect();
        let relation = if right.joins.is_empty() {
            right.relation
        } else {
            TableFactor::NestedJoin {
                table: Box::new(right),
                alias: None,
            }
        };
        let (kind, constraint) = match sqlutil::and_all(conds) {
            Some(on) => (JoinKind::Inner, JoinConstraint::On(on)),
            None => (JoinKind::Cross, JoinConstraint::None),
        };
        left.joins.push(Join {
            kind,
            natural: false,
            relation,
            constraint,
        });
        Ok(left)
    }

    let mut leaves = Vec::new();
    let from = build(plan, &scan.factors, &edges, &mut leaves)?;
    let mut sorted = leaves.clone();
    sorted.sort();
    if sorted.windows(2).any(|w| w[0] == w[1]) || sorted.len() != aliases.len() {
        return Err("the plan lists a relation twice".into());
    }

    let mut rewritten = scan.query;
    let SetExpr::Select(select) = &mut rewritten.body else {
        return Err("only SELECT queries are supported".into());
    };
    if leaves != scan.order
        && select
            .projection
            .iter()
            .any(|i| matches!(i, SelectItem::Wildcard(_)))
    {
        return Err(
            "SELECT * lists the columns in FROM order and the plan changes that order".into(),
        );
    }
    select.from = vec![from];
    select.where_clause = sqlutil::and_all(kept);
    Ok(kumosql_sql::printer::query_to_sql_compact(&rewritten))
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

/// Rows times used columns of each table of `query` outside `skip`.
fn scan_work(query: &JoinQuery, rows: &BTreeMap<String, f64>, skip: &BTreeSet<String>) -> f64 {
    query
        .tables
        .iter()
        .filter(|(a, _)| !skip.contains(*a))
        .map(|(a, t)| rows.get(t).copied().unwrap_or(0.0) * width(query, a))
        .sum()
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
    Ok(BTreeMap::from([
        ("scan".into(), scan_work(query, rows, &BTreeSet::new())),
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
    let scan = scan_work(query, rows, group);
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
    let mut features = query_features(view, estimator, rows)?;
    let all: BTreeSet<String> = view.tables.keys().cloned().collect();
    let size = estimator.estimate(view, &all);
    features.insert("write".into(), size * view.select.len().max(1) as f64);
    features.insert("rows".into(), size);
    Ok(features)
}

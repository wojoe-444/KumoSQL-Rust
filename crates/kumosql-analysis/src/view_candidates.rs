//! Find views worth materializing for a workload, and pick a few.
//!
//! [`mine`] reads each query's join graph (tables, the equalities between columns of different
//! tables, closed under transitivity) and counts every connected set of two to four tables that
//! several queries share, whatever their aliases or filters. A candidate is that join, exposing
//! every column of its tables that any query reads. [`select`] keeps the views that save the most
//! joins across the workload (greedy; each query is served by its best view).
//!
//! A view is the join itself, so what sits above the join does not change a candidate. Queries
//! with a non-recursive `WITH` (the main query and each CTE are mined; a CTE's own name is not a
//! table), window functions, `QUALIFY` and `LIMIT` are mined like any other. The reuse engine
//! cannot prove a rewrite of such a query over a view (a filter, window or limit above the view
//! would change meaning if moved), so the candidate keeps the query in `queries` and lists the
//! features in [`Candidate::rewrite_limits`]: the view is proposed, an unsafe rewrite is not.
//!
//! Every query that cannot be read is reported in [`Mined::skips`] with a typed [`SKIP_CODES`]
//! code and its name, never its SQL.
//!
//! The candidates are only proposals: [`crate::model_reuse::rewrite_over_model`] decides whether a
//! query can read one, and only a proven rewrite counts.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use kumosql_sql::ast::*;
use serde::{Deserialize, Serialize};

use crate::model_reuse::{read_for_mining, read_for_mining_query, ReadQuery, ReuseOptions};
use crate::sqlutil;

/// Views over more tables than this are not proposed.
pub const MAX_TABLES: usize = 4;

/// Why a workload query was not mined, as a stable code.
pub const SKIP_CODES: [&str; 15] = [
    "parse_error",
    "not_a_single_query",
    "recursive_cte",
    "set_operation",
    "pipe_syntax",
    "no_from",
    "outer_join",
    "using_join",
    "derived_table",
    "subquery",
    "unnest",
    "star",
    "unresolved_columns",
    "grouping",
    "named_window",
];

/// The query features that keep a rewrite over a view from being proven.
pub const REWRITE_LIMITS: [&str; 4] = ["limit", "qualify", "window", "with"];

/// A query that was not mined.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Skip {
    /// The model or workload key.
    pub query: String,
    /// One of [`SKIP_CODES`].
    pub code: String,
}

/// Candidates plus what was read and what was skipped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mined {
    pub candidates: Vec<Candidate>,
    /// Queries that could not be read, sorted by query name.
    pub skips: Vec<Skip>,
    /// Queries looked at.
    pub queries: usize,
}

impl Mined {
    /// Number of skipped queries per code.
    pub fn skipped_by_code(&self) -> BTreeMap<String, usize> {
        let mut counts = BTreeMap::new();
        for skip in &self.skips {
            *counts.entry(skip.code.clone()).or_default() += 1;
        }
        counts
    }
}

/// The skip code of a block-reading failure: grouping extensions share one code.
fn skip_code(code: &str) -> &'static str {
    SKIP_CODES
        .iter()
        .find(|c| **c == code)
        .copied()
        .unwrap_or(match code {
            "group_by_all" | "grouping_extension" => "grouping",
            _ => "unresolved_columns",
        })
}

/// A join, independent of aliases: its tables in a canonical order and the column equalities.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Shape {
    pub tables: Vec<String>,
    /// `(position, position, column, column)` with `i < j`.
    pub edges: Vec<(usize, usize, String, String)>,
}

/// The join graph of one query.
#[derive(Debug, Clone, Default)]
pub struct Graph {
    /// alias -> table.
    pub tables: BTreeMap<String, String>,
    /// Equal columns, as `(alias, column)`.
    pub classes: Vec<BTreeSet<(String, String)>>,
    /// alias -> columns the query reads.
    pub columns: BTreeMap<String, BTreeSet<String>>,
}

/// A candidate view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub shape: Shape,
    /// Per position: columns exposed.
    pub columns: Vec<BTreeSet<String>>,
    pub queries: BTreeSet<String>,
    /// For the queries in `queries` that use `WITH`, window functions, `QUALIFY` or `LIMIT`:
    /// the features ([`REWRITE_LIMITS`]) that keep a rewrite of the query over this view from
    /// being proven. The view is still proposed for them; no rewrite is.
    #[serde(default)]
    pub rewrite_limits: BTreeMap<String, BTreeSet<String>>,
}

impl Candidate {
    pub fn size(&self) -> usize {
        self.shape.tables.len()
    }

    pub fn sql(&self) -> String {
        let names: Vec<String> = (0..self.size()).map(|i| format!("t{i}")).collect();
        let items: Vec<String> = (0..self.size())
            .flat_map(|i| {
                let n = names[i].clone();
                self.columns[i]
                    .iter()
                    .map(move |c| format!("{n}.{c} AS {n}_{c}"))
                    .collect::<Vec<_>>()
            })
            .collect();
        let sources: Vec<String> = self
            .shape
            .tables
            .iter()
            .enumerate()
            .map(|(i, t)| format!("{t} AS {}", names[i]))
            .collect();
        let condition: Vec<String> = self
            .shape
            .edges
            .iter()
            .map(|(i, j, ci, cj)| format!("{}.{ci} = {}.{cj}", names[*i], names[*j]))
            .collect();
        let mut sql = format!("SELECT {} FROM {}", items.join(", "), sources.join(", "));
        if !condition.is_empty() {
            sql.push_str(&format!(" WHERE {}", condition.join(" AND ")));
        }
        sql
    }
}

fn parts(e: &Expr) -> Option<(String, String)> {
    match e.unnested() {
        Expr::CompoundIdentifier(p) if p.len() == 2 => {
            Some((p[0].value.clone(), p[1].value.clone()))
        }
        _ => None,
    }
}

/// The join graph of the query's own SELECT, or `None` when the query cannot be read (see
/// [`Mined::skips`]). A query with CTEs has one graph per CTE as well; [`mine`] reads them all.
pub fn graph_of(sql: &str, schema: &BTreeMap<String, Vec<String>>) -> Option<Graph> {
    graphs_of(sql, schema).ok()?.0.into_iter().next()
}

/// Every join graph of a query (its own SELECT, then one per CTE that could be read) and the
/// features that keep a rewrite over a view from being proven, or the [`SKIP_CODES`] code of why
/// the query cannot be read.
pub fn graphs_of(
    sql: &str,
    schema: &BTreeMap<String, Vec<String>>,
) -> Result<(Vec<Graph>, BTreeSet<&'static str>), &'static str> {
    let options = ReuseOptions {
        schema: schema.clone(),
        ..ReuseOptions::default()
    };
    let read = read_for_mining(sql, &options).map_err(skip_code)?;
    Ok((
        read.units.into_iter().map(graph_from).collect(),
        read.features,
    ))
}

fn graph_from(read: ReadQuery) -> Graph {
    let tables: BTreeMap<String, String> = read.tables.into_iter().collect();
    let mut parents: BTreeMap<(String, String), (String, String)> = BTreeMap::new();
    fn find(
        parents: &mut BTreeMap<(String, String), (String, String)>,
        x: (String, String),
    ) -> (String, String) {
        parents.entry(x.clone()).or_insert_with(|| x.clone());
        let mut current = x;
        loop {
            let p = parents[&current].clone();
            if p == current {
                return current;
            }
            current = p;
        }
    }
    for c in &read.conjuncts {
        if let Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } = c.unnested()
        {
            if let (Some(a), Some(b)) = (parts(left), parts(right)) {
                if a.0 != b.0 {
                    let ra = find(&mut parents, a);
                    let rb = find(&mut parents, b);
                    parents.insert(ra, rb);
                }
            }
        }
    }
    let mut groups: BTreeMap<(String, String), BTreeSet<(String, String)>> = BTreeMap::new();
    let keys: Vec<(String, String)> = parents.keys().cloned().collect();
    for column in keys {
        let root = find(&mut parents, column.clone());
        groups.entry(root).or_default().insert(column);
    }
    let mut columns: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for root in &read.roots {
        for c in sqlutil::columns_of(root) {
            if let Some((t, n)) = parts(c) {
                columns.entry(t).or_default().insert(n);
            }
        }
    }
    // A CTE's name is not a table: its columns are not part of any join shape, but equalities
    // that pass through it still tie the real tables together (the classes were closed first).
    let classes = groups
        .into_values()
        .map(|members| {
            members
                .into_iter()
                .filter(|(alias, _)| tables.contains_key(alias))
                .collect::<BTreeSet<_>>()
        })
        .filter(|members| !members.is_empty())
        .collect();
    columns.retain(|alias, _| tables.contains_key(alias));
    Graph {
        tables,
        classes,
        columns,
    }
}

fn subsets(graph: &Graph, max_tables: usize) -> BTreeSet<BTreeSet<String>> {
    let mut neighbours: BTreeMap<String, BTreeSet<String>> = graph
        .tables
        .keys()
        .map(|a| (a.clone(), BTreeSet::new()))
        .collect();
    for members in &graph.classes {
        let aliases: BTreeSet<String> = members.iter().map(|(a, _)| a.clone()).collect();
        for a in &aliases {
            if let Some(n) = neighbours.get_mut(a) {
                n.extend(aliases.iter().filter(|x| *x != a).cloned());
            }
        }
    }
    let mut seen = BTreeSet::new();
    let mut frontier: Vec<BTreeSet<String>> = graph
        .tables
        .keys()
        .map(|a| BTreeSet::from([a.clone()]))
        .collect();
    for _ in 0..max_tables.saturating_sub(1) {
        let mut grown: BTreeSet<BTreeSet<String>> = BTreeSet::new();
        for subset in &frontier {
            let reach: BTreeSet<String> = subset
                .iter()
                .flat_map(|a| neighbours[a].iter().cloned())
                .collect();
            for alias in reach.difference(subset) {
                let mut s = subset.clone();
                s.insert(alias.clone());
                grown.insert(s);
            }
        }
        seen.extend(grown.iter().cloned());
        frontier = grown.into_iter().collect();
    }
    seen
}

fn all_orders(items: &[String]) -> Vec<Vec<String>> {
    if items.len() <= 1 {
        return vec![items.to_vec()];
    }
    let mut out = Vec::new();
    for i in 0..items.len() {
        let mut rest = items.to_vec();
        let head = rest.remove(i);
        for mut tail in all_orders(&rest) {
            tail.insert(0, head.clone());
            out.push(tail);
        }
    }
    out
}

fn shape(graph: &Graph, aliases: &BTreeSet<String>) -> (Shape, Vec<String>) {
    let sorted: Vec<String> = aliases.iter().cloned().collect();
    let mut best: Option<(Shape, Vec<String>)> = None;
    for order in all_orders(&sorted) {
        let position: BTreeMap<&String, usize> =
            order.iter().enumerate().map(|(i, a)| (a, i)).collect();
        let mut edges = BTreeSet::new();
        for members in &graph.classes {
            let mut inside: Vec<(usize, String)> = members
                .iter()
                .filter_map(|(a, c)| position.get(a).map(|p| (*p, c.clone())))
                .collect();
            inside.sort();
            for pair in inside.windows(2) {
                if pair[0].0 != pair[1].0 {
                    edges.insert((pair[0].0, pair[1].0, pair[0].1.clone(), pair[1].1.clone()));
                }
            }
        }
        let candidate = Shape {
            tables: order.iter().map(|a| graph.tables[a].clone()).collect(),
            edges: edges.into_iter().collect(),
        };
        if best.as_ref().is_none_or(|(b, _)| candidate < *b) {
            best = Some((candidate, order));
        }
    }
    best.expect("at least one order")
}

fn connected(shape: &Shape) -> bool {
    let mut reached = BTreeSet::from([0usize]);
    let mut changed = true;
    while changed {
        changed = false;
        for (i, j, _, _) in &shape.edges {
            if reached.contains(i) != reached.contains(j) {
                reached.insert(*i);
                reached.insert(*j);
                changed = true;
            }
        }
    }
    reached.len() == shape.tables.len()
}

/// Every shape of two to `max_tables` joined tables in the query, with one alias placement each.
pub fn shapes_of(graph: &Graph, max_tables: usize) -> BTreeMap<Shape, Vec<String>> {
    let mut found = BTreeMap::new();
    for aliases in subsets(graph, max_tables) {
        let (s, order) = shape(graph, &aliases);
        if connected(&s) {
            found.entry(s).or_insert(order);
        }
    }
    found
}

/// Candidate views: every join shape at least `min_support` queries share.
pub fn mine(
    queries: &BTreeMap<String, String>,
    schema: &BTreeMap<String, Vec<String>>,
    min_support: usize,
    max_tables: usize,
) -> Vec<Candidate> {
    mine_report(queries, schema, min_support, max_tables).candidates
}

fn short_table_index(schema: &BTreeMap<String, Vec<String>>) -> HashMap<String, (&str, &[String])> {
    let mut index: HashMap<String, (&str, &[String])> = HashMap::new();
    for (table, cols) in schema {
        let short = table
            .rsplit('.')
            .next()
            .unwrap_or(table)
            .to_ascii_lowercase();
        index
            .entry(short)
            .or_insert((table.as_str(), cols.as_slice()));
    }
    index
}

fn narrow_options(q: &Query, short_index: &HashMap<String, (&str, &[String])>) -> ReuseOptions {
    let mut schema: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for t in q.referenced_tables() {
        let short = t.name.to_ascii_lowercase();
        if let Some(&(full_name, cols)) = short_index.get(&short) {
            schema
                .entry(full_name.to_string())
                .or_insert_with(|| cols.to_vec());
        }
    }
    ReuseOptions {
        schema,
        ..ReuseOptions::default()
    }
}

/// [`mine`], plus the queries that were looked at and the ones that could not be read.
pub fn mine_report(
    queries: &BTreeMap<String, String>,
    schema: &BTreeMap<String, Vec<String>>,
    min_support: usize,
    max_tables: usize,
) -> Mined {
    let mut candidates: BTreeMap<Shape, Candidate> = BTreeMap::new();
    let mut skips = Vec::new();
    let short_index = short_table_index(schema);
    for (name, sql) in queries {
        let statements = match kumosql_sql::parse_statements(sql) {
            Ok(s) => s,
            Err(_) => {
                skips.push(Skip {
                    query: name.clone(),
                    code: "parse_error".to_string(),
                });
                continue;
            }
        };
        let Ok([Statement::Query(q)]) = <[Statement; 1]>::try_from(statements) else {
            skips.push(Skip {
                query: name.clone(),
                code: "not_a_single_query".to_string(),
            });
            continue;
        };
        let options = narrow_options(&q, &short_index);
        let read = match read_for_mining_query(*q, &options).map_err(skip_code) {
            Ok(read) => read,
            Err(code) => {
                skips.push(Skip {
                    query: name.clone(),
                    code: code.to_string(),
                });
                continue;
            }
        };
        let graphs: Vec<Graph> = read.units.into_iter().map(graph_from).collect();
        record_graphs(&mut candidates, name, &graphs, &read.features, max_tables);
    }
    finalize_mined(candidates, skips, queries.len(), min_support)
}

/// [`mine_report`] reusing already-parsed queries when available.
pub(crate) fn mine_report_parsed(
    queries: &[(&String, &String)],
    parsed: &BTreeMap<String, Query>,
    schema: &BTreeMap<String, Vec<String>>,
    min_support: usize,
    max_tables: usize,
) -> Mined {
    let mut candidates: BTreeMap<Shape, Candidate> = BTreeMap::new();
    let mut skips = Vec::new();
    let short_index = short_table_index(schema);
    for &(name, sql) in queries {
        let read = if let Some(q) = parsed.get(name) {
            let options = narrow_options(q, &short_index);
            read_for_mining_query(q.clone(), &options).map_err(skip_code)
        } else {
            match kumosql_sql::parse_statements(sql) {
                Ok(stmts) => match <[Statement; 1]>::try_from(stmts) {
                    Ok([Statement::Query(q)]) => {
                        let options = narrow_options(&q, &short_index);
                        read_for_mining_query(*q, &options).map_err(skip_code)
                    }
                    _ => Err("not_a_single_query"),
                },
                Err(_) => Err("parse_error"),
            }
        };
        let read = match read {
            Ok(r) => r,
            Err(code) => {
                skips.push(Skip {
                    query: name.clone(),
                    code: code.to_string(),
                });
                continue;
            }
        };
        let graphs: Vec<Graph> = read.units.into_iter().map(graph_from).collect();
        record_graphs(&mut candidates, name, &graphs, &read.features, max_tables);
    }
    finalize_mined(candidates, skips, queries.len(), min_support)
}

fn record_graphs(
    candidates: &mut BTreeMap<Shape, Candidate>,
    name: &str,
    graphs: &[Graph],
    features: &BTreeSet<&'static str>,
    max_tables: usize,
) {
    for graph in graphs {
        for (s, order) in shapes_of(graph, max_tables) {
            let candidate = candidates.entry(s.clone()).or_insert_with(|| Candidate {
                columns: vec![BTreeSet::new(); s.tables.len()],
                shape: s.clone(),
                queries: BTreeSet::new(),
                rewrite_limits: BTreeMap::new(),
            });
            candidate.queries.insert(name.to_string());
            if !features.is_empty() {
                candidate.rewrite_limits.insert(
                    name.to_string(),
                    features.iter().map(|f| f.to_string()).collect(),
                );
            }
            for (position, alias) in order.iter().enumerate() {
                if let Some(cols) = graph.columns.get(alias) {
                    candidate.columns[position].extend(cols.iter().cloned());
                }
            }
        }
    }
}

fn finalize_mined(
    candidates: BTreeMap<Shape, Candidate>,
    mut skips: Vec<Skip>,
    queries_count: usize,
    min_support: usize,
) -> Mined {
    let mut kept: Vec<(Candidate, String)> = candidates
        .into_values()
        .filter(|c| c.queries.len() >= min_support)
        .map(|mut c| {
            for (i, j, ci, cj) in c.shape.edges.clone() {
                c.columns[i].insert(ci);
                c.columns[j].insert(cj);
            }
            let sql = c.sql();
            (c, sql)
        })
        .collect();
    kept.sort_by(|(a, a_sql), (b, b_sql)| {
        let sa = a.queries.len() * (a.size() - 1);
        let sb = b.queries.len() * (b.size() - 1);
        sb.cmp(&sa)
            .then(b.size().cmp(&a.size()))
            .then(a_sql.cmp(b_sql))
    });
    skips.sort();
    Mined {
        candidates: kept.into_iter().map(|(c, _)| c).collect(),
        skips,
        queries: queries_count,
    }
}

/// Greedy choice of `budget` views: each query is served by its largest chosen view.
pub fn select(candidates: &[Candidate], budget: usize) -> Vec<Candidate> {
    let mut best: BTreeMap<String, usize> = BTreeMap::new();
    let mut chosen = Vec::new();
    let mut pool: Vec<(Candidate, usize)> = candidates
        .iter()
        .map(|c| (c.clone(), c.sql().len()))
        .collect();
    while !pool.is_empty() && chosen.len() < budget {
        let gains: Vec<(usize, usize)> = pool
            .iter()
            .enumerate()
            .map(|(index, (c, _))| {
                let gain = c
                    .queries
                    .iter()
                    .map(|q| (c.size() - 1).saturating_sub(*best.get(q).unwrap_or(&0)))
                    .sum();
                (gain, index)
            })
            .collect();
        let Some(&(gain, index)) = gains.iter().max_by(|a, b| {
            let (ca, la) = &pool[a.1];
            let (cb, lb) = &pool[b.1];
            a.0.cmp(&b.0)
                .then(ca.size().cmp(&cb.size()))
                .then(lb.cmp(la))
                .then(b.1.cmp(&a.1))
        }) else {
            break;
        };
        if gain == 0 {
            break;
        }
        let (pick, _) = pool.remove(index);
        for q in &pick.queries {
            let entry = best.entry(q.clone()).or_insert(0);
            *entry = (*entry).max(pick.size() - 1);
        }
        chosen.push(pick);
    }
    chosen
}

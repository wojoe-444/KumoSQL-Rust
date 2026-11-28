//! Join ordering and cardinality estimation for select-project-join queries.
//!
//! * [`parse_join_query`]: the join graph of a query (relations, per-relation filters, equi-join
//!   edges, residual multi-relation predicates).
//! * [`Statistics`]: offline statistics gathered from the data itself (never from query results):
//!   per table a row count and a uniform sample; per join-key domain (columns joined to each
//!   other, by union-find) bins over the key values, the most frequent values getting a bin each
//!   and the rest split into ranges of equal total frequency; per key column and bin the number of
//!   rows and of distinct values.
//! * [`FactorEstimator`]: estimates for connected sub-joins (FactorJoin, Wu et al., SIGMOD 2023,
//!   simplified to sample-based per-bin filter rates): a relation's filtered size comes from its
//!   filters run on the stored rows; each equivalence class of joined columns is joined bin by
//!   bin, rows spread evenly over the distinct values of a bin; classes are independent.
//! * [`optimize`]: DPccp over connected sub-graph / complement pairs (no cross products) under
//!   the `cout` or `hash` cost model; very large graphs fall back to [`greedy`].
//! * [`query_features`], [`query_over_view_features`], [`build_features`]: scan, join and write
//!   work of a query, of the query over a stored view, and of building the view.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_eval::{evaluate, Database, EvalOptions, EvalType, Table, Value};
use kumosql_sql::ast::*;
use kumosql_sql::printer::expr_to_sql;
use rand::seq::SliceRandom;
use rand::SeedableRng;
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

// ------------------------------------------------------------------ statistics

/// A stored scalar.
#[derive(Debug, Clone, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Scalar {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
}

impl Scalar {
    fn key(&self) -> String {
        match self {
            Scalar::Null => "n".into(),
            Scalar::Bool(b) => format!("b{b}"),
            Scalar::Int(i) => format!("i{i:020}"),
            Scalar::Float(f) => format!("f{f}"),
            Scalar::Str(s) => format!("s{s}"),
        }
    }

    fn to_value(&self) -> Value {
        match self {
            Scalar::Null => Value::Null,
            Scalar::Bool(b) => Value::Bool(*b),
            Scalar::Int(i) => Value::Int64(*i),
            Scalar::Float(f) => Value::Float64(*f),
            Scalar::Str(s) => Value::String(s.clone()),
        }
    }

    fn eval_type(&self) -> Option<EvalType> {
        match self {
            Scalar::Null => None,
            Scalar::Bool(_) => Some(EvalType::Bool),
            Scalar::Int(_) => Some(EvalType::Int64),
            Scalar::Float(_) => Some(EvalType::Float64),
            Scalar::Str(_) => Some(EvalType::String),
        }
    }

    fn cmp_order(&self, other: &Scalar) -> std::cmp::Ordering {
        match (self, other) {
            (Scalar::Int(a), Scalar::Int(b)) => a.cmp(b),
            (Scalar::Int(a), Scalar::Float(b)) => (*a as f64)
                .partial_cmp(b)
                .unwrap_or(std::cmp::Ordering::Equal),
            (Scalar::Float(a), Scalar::Int(b)) => a
                .partial_cmp(&(*b as f64))
                .unwrap_or(std::cmp::Ordering::Equal),
            (Scalar::Float(a), Scalar::Float(b)) => {
                a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal)
            }
            _ => self.key().cmp(&other.key()),
        }
    }
}

/// A join-key domain: the frequent values with a bin each, and range bounds for the rest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Domain {
    pub name: String,
    /// value key -> bin id.
    pub heavy: BTreeMap<String, usize>,
    /// Upper bounds of the range bins (values sorted).
    pub bounds: Vec<Scalar>,
    pub nbins: usize,
}

impl Domain {
    pub fn bin(&self, value: &Scalar) -> Option<usize> {
        if *value == Scalar::Null {
            return None;
        }
        if let Some(b) = self.heavy.get(&value.key()) {
            return Some(*b);
        }
        let i = self
            .bounds
            .partition_point(|b| b.cmp_order(value) == std::cmp::Ordering::Less);
        Some(self.heavy.len() + i.min(self.bounds.len().saturating_sub(1)))
    }
}

/// Rows and distinct values per bin of one key column.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeyStats {
    pub domain: String,
    pub count: Vec<f64>,
    pub distinct: Vec<f64>,
    /// Bin of each stored row (`None` for NULL).
    pub sample_bins: Vec<Option<usize>>,
}

/// Statistics of one table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableStats {
    pub name: String,
    pub rows: u64,
    pub columns: Vec<String>,
    /// A uniform sample (the whole table when small).
    pub sample: Vec<Vec<Scalar>>,
    /// Table rows each stored row stands for.
    pub weight: f64,
    pub keys: BTreeMap<String, KeyStats>,
}

impl TableStats {
    pub fn exact(&self) -> bool {
        self.weight == 1.0
    }
}

/// Everything an estimator needs at planning time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Statistics {
    pub tables: BTreeMap<String, TableStats>,
    pub domains: BTreeMap<String, Domain>,
}

impl Statistics {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    pub fn from_json(text: &str) -> Result<Statistics, String> {
        serde_json::from_str(text).map_err(|e| format!("not a statistics file: {e}"))
    }

    pub fn save(&self, path: &std::path::Path) -> std::io::Result<()> {
        std::fs::write(path, self.to_json())
    }

    pub fn load(path: &std::path::Path) -> Result<Statistics, String> {
        Statistics::from_json(&std::fs::read_to_string(path).map_err(|e| e.to_string())?)
    }
}

/// Join-key domains: columns joined to each other share one, by union-find.
pub fn key_domains(
    pairs: &[((String, String), (String, String))],
) -> BTreeMap<(String, String), String> {
    let mut parent: BTreeMap<(String, String), (String, String)> = BTreeMap::new();
    fn find(
        parent: &mut BTreeMap<(String, String), (String, String)>,
        x: (String, String),
    ) -> (String, String) {
        parent.entry(x.clone()).or_insert_with(|| x.clone());
        let mut current = x;
        loop {
            let p = parent[&current].clone();
            if p == current {
                return current;
            }
            current = p;
        }
    }
    for (a, b) in pairs {
        let (ra, rb) = (find(&mut parent, a.clone()), find(&mut parent, b.clone()));
        if ra != rb {
            parent.insert(ra, rb);
        }
    }
    let members: Vec<(String, String)> = parent.keys().cloned().collect();
    members
        .into_iter()
        .map(|m| {
            let root = find(&mut parent, m.clone());
            (m, format!("{}.{}", root.0, root.1))
        })
        .collect()
}

/// Table data for [`collect_statistics`]: columns and rows.
pub type TableData = (Vec<String>, Vec<Vec<Scalar>>);

/// Options of [`collect_statistics`].
#[derive(Debug, Clone)]
pub struct StatsOptions {
    pub sample_size: usize,
    pub nbins: usize,
    pub heavy: usize,
    pub seed: u64,
}

impl Default for StatsOptions {
    fn default() -> Self {
        StatsOptions {
            sample_size: 2000,
            nbins: 32,
            heavy: 8,
            seed: 0,
        }
    }
}

/// Gather statistics from the data of `tables`, binning the key columns of `joins`
/// (`(table, column)` pairs that are joined to each other).
pub fn collect_statistics(
    tables: &BTreeMap<String, TableData>,
    joins: &[((String, String), (String, String))],
    options: &StatsOptions,
) -> Statistics {
    let domains_of = key_domains(joins);
    let mut by_domain: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for (member, domain) in &domains_of {
        by_domain
            .entry(domain.clone())
            .or_default()
            .push(member.clone());
    }
    let column_values = |table: &str, column: &str| -> Vec<Scalar> {
        tables
            .get(table)
            .and_then(|(cols, rows)| {
                let i = cols.iter().position(|c| c.eq_ignore_ascii_case(column))?;
                Some(
                    rows.iter()
                        .map(|r| r.get(i).cloned().unwrap_or(Scalar::Null))
                        .collect(),
                )
            })
            .unwrap_or_default()
    };
    let mut domains = BTreeMap::new();
    for (name, members) in &by_domain {
        let mut freq: BTreeMap<String, (Scalar, usize)> = BTreeMap::new();
        for (t, c) in members {
            for v in column_values(t, c) {
                if v != Scalar::Null {
                    freq.entry(v.key()).or_insert((v, 0)).1 += 1;
                }
            }
        }
        let mut by_count: Vec<(String, Scalar, usize)> = freq
            .iter()
            .map(|(k, (v, n))| (k.clone(), v.clone(), *n))
            .collect();
        by_count.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
        let heavy_n = options.heavy.min(options.nbins / 2).min(by_count.len());
        let heavy: BTreeMap<String, usize> = by_count
            .iter()
            .take(heavy_n)
            .enumerate()
            .map(|(i, (k, _, _))| (k.clone(), i))
            .collect();
        let mut rest: Vec<(Scalar, usize)> = by_count
            .iter()
            .skip(heavy_n)
            .map(|(_, v, n)| (v.clone(), *n))
            .collect();
        rest.sort_by(|a, b| a.0.cmp_order(&b.0));
        let ranges = (options.nbins - heavy_n).max(1);
        let total: usize = rest.iter().map(|(_, n)| n).sum();
        let per = (total as f64 / ranges as f64).max(1.0);
        let mut bounds = Vec::new();
        let mut acc = 0.0;
        for (v, n) in &rest {
            acc += *n as f64;
            if acc >= per * (bounds.len() + 1) as f64 && bounds.len() + 1 < ranges {
                bounds.push(v.clone());
            }
        }
        if let Some((last, _)) = rest.last() {
            bounds.push(last.clone());
        }
        let nbins = heavy.len() + bounds.len().max(1);
        domains.insert(
            name.clone(),
            Domain {
                name: name.clone(),
                heavy,
                bounds,
                nbins,
            },
        );
    }
    let mut rng = rand::rngs::StdRng::seed_from_u64(options.seed);
    let mut out = BTreeMap::new();
    for (name, (columns, rows)) in tables {
        let (sample, weight) = if rows.len() <= options.sample_size {
            (rows.clone(), 1.0)
        } else {
            let mut indexes: Vec<usize> = (0..rows.len()).collect();
            indexes.shuffle(&mut rng);
            indexes.truncate(options.sample_size);
            indexes.sort_unstable();
            (
                indexes.iter().map(|i| rows[*i].clone()).collect(),
                rows.len() as f64 / options.sample_size as f64,
            )
        };
        let mut keys = BTreeMap::new();
        for (i, column) in columns.iter().enumerate() {
            let Some(domain_name) = domains_of
                .get(&(name.clone(), column.to_lowercase()))
                .or_else(|| domains_of.get(&(name.clone(), column.clone())))
            else {
                continue;
            };
            let domain = &domains[domain_name];
            let mut count = vec![0.0; domain.nbins];
            let mut distinct_sets: Vec<BTreeSet<String>> = vec![BTreeSet::new(); domain.nbins];
            for row in rows {
                let v = row.get(i).cloned().unwrap_or(Scalar::Null);
                if let Some(b) = domain.bin(&v) {
                    let b = b.min(domain.nbins - 1);
                    count[b] += 1.0;
                    distinct_sets[b].insert(v.key());
                }
            }
            let sample_bins = sample
                .iter()
                .map(|r| {
                    domain
                        .bin(r.get(i).unwrap_or(&Scalar::Null))
                        .map(|b| b.min(domain.nbins - 1))
                })
                .collect();
            keys.insert(
                column.to_lowercase(),
                KeyStats {
                    domain: domain_name.clone(),
                    count,
                    distinct: distinct_sets.iter().map(|s| s.len() as f64).collect(),
                    sample_bins,
                },
            );
        }
        out.insert(
            name.clone(),
            TableStats {
                name: name.clone(),
                rows: rows.len() as u64,
                columns: columns.iter().map(|c| c.to_lowercase()).collect(),
                sample,
                weight,
                keys,
            },
        );
    }
    Statistics {
        tables: out,
        domains,
    }
}

// ------------------------------------------------------------------ predicates

/// Which stored rows of a table pass all `filters` (run on the pure-Rust evaluator).
pub fn passing_rows(ts: &TableStats, alias: &str, filters: &[Expr]) -> Option<Vec<bool>> {
    if filters.is_empty() {
        return None;
    }
    let types: Vec<(String, EvalType)> = ts
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let t = ts
                .sample
                .iter()
                .find_map(|r| r.get(i).and_then(Scalar::eval_type))
                .unwrap_or(EvalType::String);
            (c.clone(), t)
        })
        .collect();
    let mut columns = types.clone();
    columns.push(("__kumo_row".into(), EvalType::Int64));
    let rows: Vec<Vec<Value>> = ts
        .sample
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let mut values: Vec<Value> = r
                .iter()
                .zip(types.iter())
                .map(|(s, (_, t))| match (s.to_value(), t) {
                    (Value::Int64(x), EvalType::Float64) => Value::Float64(x as f64),
                    (v, _) => v,
                })
                .collect();
            values.push(Value::Int64(i as i64));
            values
        })
        .collect();
    let mut db = Database::new();
    db.add("__kumo_sample", Table::new(columns, rows));
    let condition = filters
        .iter()
        .map(|f| format!("({})", expr_to_sql(f)))
        .collect::<Vec<_>>()
        .join(" AND ");
    let sql =
        format!("SELECT __kumo_row, COALESCE({condition}, FALSE) FROM __kumo_sample AS {alias}");
    let result = evaluate(&sql, &db, &EvalOptions::default()).ok()?;
    let mut out = vec![false; ts.sample.len()];
    for row in result.rows {
        if let (Value::Int64(i), Value::Bool(b)) = (&row[0], &row[1]) {
            out[*i as usize] = *b;
        }
    }
    Some(out)
}

// ------------------------------------------------------------------ estimator

/// A cardinality function for sub-joins.
pub trait Estimator {
    fn estimate(&mut self, query: &JoinQuery, subset: &BTreeSet<String>) -> f64;
}

#[derive(Debug, Clone)]
struct Rel {
    rows: f64,
    /// column -> (count per bin, distinct per bin).
    bins: BTreeMap<String, (Vec<f64>, Vec<f64>)>,
}

/// Binned join estimates from [`Statistics`] (see the module docs).
pub struct FactorEstimator<'s> {
    stats: &'s Statistics,
    shrink: f64,
    rels: BTreeMap<String, Rel>,
    cache: BTreeMap<Vec<String>, f64>,
    query_sql: Option<String>,
}

impl<'s> FactorEstimator<'s> {
    pub fn new(stats: &'s Statistics) -> Self {
        FactorEstimator {
            stats,
            shrink: 4.0,
            rels: BTreeMap::new(),
            cache: BTreeMap::new(),
            query_sql: None,
        }
    }

    fn rel(&mut self, query: &JoinQuery, alias: &str) -> Rel {
        if let Some(r) = self.rels.get(alias) {
            return r.clone();
        }
        let table = &query.tables[alias];
        let Some(ts) = self.stats.tables.get(table) else {
            return Rel {
                rows: 0.0,
                bins: BTreeMap::new(),
            };
        };
        let filters = query.filters.get(alias).cloned().unwrap_or_default();
        let passed = passing_rows(ts, alias, &filters);
        let n = ts.sample.len().max(1) as f64;
        let hits = passed
            .as_ref()
            .map_or(n, |p| p.iter().filter(|x| **x).count() as f64);
        let overall = if passed.is_none() {
            1.0
        } else if hits > 0.0 {
            hits / n
        } else {
            (0.5 / n).min(1.0)
        };
        let rows = ts.rows as f64 * overall;
        let mut bins = BTreeMap::new();
        for (column, ks) in &ts.keys {
            let mut count = Vec::with_capacity(ks.count.len());
            let mut distinct = Vec::with_capacity(ks.count.len());
            for b in 0..ks.count.len() {
                let (mut in_bin, mut pass_bin) = (0.0, 0.0);
                for (i, sb) in ks.sample_bins.iter().enumerate() {
                    if *sb == Some(b) {
                        in_bin += 1.0;
                        if passed.as_ref().map_or(true, |p| p[i]) {
                            pass_bin += 1.0;
                        }
                    }
                }
                let share = if passed.is_none() {
                    1.0
                } else {
                    (pass_bin + self.shrink * overall) / (in_bin + self.shrink)
                };
                let c = ks.count[b] * share;
                count.push(c);
                distinct.push(ks.distinct[b].min(c.max(if c > 0.0 { 1.0 } else { 0.0 })));
            }
            bins.insert(column.clone(), (count, distinct));
        }
        let rel = Rel { rows, bins };
        self.rels.insert(alias.to_string(), rel.clone());
        rel
    }

    fn classes(query: &JoinQuery, subset: &BTreeSet<String>) -> Vec<Vec<(String, String)>> {
        let pairs: Vec<((String, String), (String, String))> = query
            .edges_within(subset)
            .iter()
            .map(|e| {
                (
                    (e.left.clone(), e.left_col.clone()),
                    (e.right.clone(), e.right_col.clone()),
                )
            })
            .collect();
        let mut classes: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        for (member, domain) in key_domains(&pairs) {
            classes.entry(domain).or_default().push(member);
        }
        classes.into_values().collect()
    }
}

impl Estimator for FactorEstimator<'_> {
    fn estimate(&mut self, query: &JoinQuery, subset: &BTreeSet<String>) -> f64 {
        if self.query_sql.as_deref() != Some(query.sql.as_str()) {
            self.query_sql = Some(query.sql.clone());
            self.rels.clear();
            self.cache.clear();
        }
        let key: Vec<String> = subset.iter().cloned().collect();
        if let Some(v) = self.cache.get(&key) {
            return *v;
        }
        let rels: BTreeMap<String, Rel> = subset
            .iter()
            .map(|a| (a.clone(), self.rel(query, a)))
            .collect();
        let mut est: f64 = rels.values().map(|r| r.rows).product();
        for members in Self::classes(query, subset) {
            if est == 0.0 {
                break;
            }
            let vecs: Vec<(Vec<f64>, Vec<f64>)> = members
                .iter()
                .map(|(a, c)| {
                    rels[a].bins.get(c).cloned().unwrap_or_else(|| {
                        let r = rels[a].rows;
                        (vec![r], vec![r.max(1.0)])
                    })
                })
                .collect();
            let k = vecs.len() as i32;
            let nb = vecs.iter().map(|v| v.0.len()).min().unwrap_or(0);
            let mut total = 0.0;
            for b in 0..nb {
                let mut prod = 1.0;
                let mut dmax: f64 = 0.0;
                for (count, distinct) in &vecs {
                    if count[b] <= 0.0 {
                        prod = 0.0;
                        break;
                    }
                    prod *= count[b];
                    dmax = dmax.max(distinct[b]);
                }
                if prod > 0.0 {
                    total += prod / dmax.max(1.0).powi(k - 1);
                }
            }
            let denom: f64 = members.iter().map(|(a, _)| rels[a].rows).product();
            est = if denom == 0.0 {
                0.0
            } else {
                est * total / denom
            };
        }
        for (refs, _) in &query.residual {
            if refs.is_subset(subset) {
                est /= 3.0;
            }
        }
        self.cache.insert(key, est);
        est
    }
}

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

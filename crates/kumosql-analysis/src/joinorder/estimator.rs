//! Cardinality estimates for connected sub-joins of a join query.
//!
//! [`FactorEstimator`] works from [`Statistics`] only:
//!
//! * a relation's filtered size comes from running its filters on the stored rows (a sample,
//!   plus rows stored in full for frequent keys);
//! * lookup relations are folded into the relation they describe. When a relation joins the
//!   rest of the sub-join through one column only, and that column is unique in it
//!   (`company_name.id`, `title.id`), it acts as a filter on its partner. Each stored row of the
//!   partner is weighted by whether its key passes the lookup's filters: known exactly when the
//!   key's row is stored, otherwise taken from the share that passes in the key's bin. That
//!   carries a filter across a join, so "movies made by one company" also changes the movie bins
//!   that the company's movies fall in. Folding repeats, so `kind_type` folds into `title`,
//!   which then folds into `movie_companies`;
//! * each set of columns that the remaining sub-join sets equal (an equivalence class, so
//!   `a.x = b.y AND b.y = c.z` is one three-way class) is joined bin by bin. Inside a bin, rows
//!   are assumed spread evenly over the distinct key values, which is exact for the frequent
//!   values that have a bin of their own;
//! * within each bin, the share of stored rows that pass (shrunk towards the overall share)
//!   scales that bin;
//! * different equivalence classes are treated as independent.
//!
//! The binned join follows FactorJoin (Wu et al., SIGMOD 2023), simplified to sample-based
//! per-bin filter rates instead of learned single-table models.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

use kumosql_sql::ast::Expr;
use kumosql_sql::printer::expr_to_sql;

use super::predicates::passing_in;
use super::{JoinQuery, Statistics, TableStats};

/// A cardinality function for sub-joins.
pub trait Estimator {
    fn estimate(&mut self, query: &JoinQuery, subset: &BTreeSet<String>) -> f64;
}

/// One lookup folded into a relation: the lookup's alias and unique column, the column of the
/// relation it joins, and the lookups folded into the lookup itself.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Fold {
    lookup: String,
    lookup_col: String,
    own_col: String,
    spec: Vec<Fold>,
}

type Spec = Vec<Fold>;

#[derive(Debug)]
struct Rel {
    /// Filtered size.
    rows: f64,
    /// Pass weight of each stored row.
    weights: Vec<f64>,
    /// key column -> (rows, distinct values) per bin.
    bins: BTreeMap<String, (Vec<f64>, Vec<f64>)>,
    /// key column -> share of rows passing, per bin.
    rates: BTreeMap<String, Vec<f64>>,
}

/// What a folded lookup does to the relation it is folded into.
struct FoldData {
    own_col: String,
    /// Weight of each stored row.
    per_row: Vec<f64>,
    /// Share of each bin of `own_col` that finds a partner passing the lookup's filters.
    per_bin: Vec<f64>,
}

/// Binned join estimates from [`Statistics`] (see the module docs).
pub struct FactorEstimator<'s> {
    stats: &'s Statistics,
    shrink: f64,
    fold: bool,
    query_sql: Option<String>,
    rels: HashMap<(String, Spec), Rc<Rel>>,
    est_cache: HashMap<Vec<String>, f64>,
    pass_cache: HashMap<(String, Vec<String>), Option<Rc<Vec<bool>>>>,
    unique: HashMap<(String, String), bool>,
    lookup: HashMap<(String, Spec, String), Rc<HashMap<String, f64>>>,
}

impl<'s> FactorEstimator<'s> {
    pub fn new(stats: &'s Statistics) -> Self {
        Self::with_options(stats, 4.0, true)
    }

    /// `shrink` pulls a bin's pass rate towards the table's overall rate (the weight of that
    /// prior, in sampled rows); `fold` turns lookup folding on or off.
    pub fn with_options(stats: &'s Statistics, shrink: f64, fold: bool) -> Self {
        FactorEstimator {
            stats,
            shrink,
            fold,
            query_sql: None,
            rels: HashMap::new(),
            est_cache: HashMap::new(),
            pass_cache: HashMap::new(),
            unique: HashMap::new(),
            lookup: HashMap::new(),
        }
    }

    // -- helpers -------------------------------------------------------------

    fn reset_for(&mut self, query: &JoinQuery) {
        if self.query_sql.as_deref() != Some(query.sql.as_str()) {
            self.query_sql = Some(query.sql.clone());
            self.rels.clear();
            self.est_cache.clear();
            self.lookup.clear();
        }
    }

    /// Whether every value of the column occurs once (every row is its own distinct key).
    fn is_unique(&mut self, table: &str, col: &str) -> bool {
        let key = (table.to_string(), col.to_string());
        if let Some(hit) = self.unique.get(&key) {
            return *hit;
        }
        let hit = self
            .stats
            .tables
            .get(table)
            .and_then(|ts| ts.keys.get(col))
            .is_some_and(|ks| {
                ks.count.iter().zip(&ks.distinct).all(|(c, d)| c == d)
                    && ks.count.iter().sum::<f64>() > 0.0
            });
        self.unique.insert(key, hit);
        hit
    }

    /// Which stored rows pass the filters (`None`: no filter, or none can be evaluated).
    fn local_pass(
        &mut self,
        ts: &TableStats,
        alias: &str,
        nodes: &[Expr],
    ) -> Option<Rc<Vec<bool>>> {
        if nodes.is_empty() {
            return None;
        }
        let mut sqls: Vec<String> = nodes.iter().map(expr_to_sql).collect();
        sqls.sort();
        let key = (ts.name.clone(), sqls);
        if let Some(hit) = self.pass_cache.get(&key) {
            return hit.clone();
        }
        let passed = passing_in(&ts.columns, &ts.sample, alias, nodes).map(Rc::new);
        if self.pass_cache.len() > 512 {
            self.pass_cache.clear();
        }
        self.pass_cache.insert(key, passed.clone());
        passed
    }

    /// Share of rows passing when no sampled row does: half a row, or the single predicates'
    /// product when smaller.
    fn zero_hit_rate(ts: &TableStats, alias: &str, nodes: &[Expr]) -> f64 {
        let uniform = &ts.sample[ts.pinned.min(ts.sample.len())..];
        let n = uniform.len().max(1) as f64;
        let mut prod = 1.0;
        for p in nodes {
            let Some(passed) = passing_in(&ts.columns, uniform, alias, std::slice::from_ref(p))
            else {
                continue; // a filter that cannot be evaluated says nothing
            };
            let hits = passed.iter().filter(|x| **x).count();
            prod *= if hits > 0 { hits as f64 } else { 0.5 } / n;
        }
        f64::min(prod, 0.5 / n)
    }

    /// Weight of each key value of a lookup: 1 if its row passes the lookup's filters, else 0.
    fn lookup_weights(
        &mut self,
        query: &JoinQuery,
        alias: &str,
        spec: &Spec,
        col: &str,
    ) -> Rc<HashMap<String, f64>> {
        let key = (alias.to_string(), spec.clone(), col.to_string());
        if let Some(hit) = self.lookup.get(&key) {
            return hit.clone();
        }
        let rel = self.rel(query, alias, spec);
        let mut out = HashMap::new();
        if let Some(ts) = self.stats.tables.get(&query.tables[alias]) {
            if let Some(ci) = ts.column(col) {
                for (row, w) in ts.sample.iter().zip(&rel.weights) {
                    if let Some(v) = row.get(ci).filter(|v| !v.is_null()) {
                        out.insert(v.key(), *w);
                    }
                }
            }
        }
        let out = Rc::new(out);
        self.lookup.insert(key, out.clone());
        out
    }

    // -- single relations ----------------------------------------------------

    /// The relation `alias` with the lookups of `spec` folded into it.
    fn rel(&mut self, query: &JoinQuery, alias: &str, spec: &Spec) -> Rc<Rel> {
        let ck = (alias.to_string(), spec.clone());
        if let Some(hit) = self.rels.get(&ck) {
            return hit.clone();
        }
        let stats = self.stats;
        let Some(ts) = query.tables.get(alias).and_then(|t| stats.tables.get(t)) else {
            let empty = Rc::new(Rel {
                rows: 0.0,
                weights: Vec::new(),
                bins: BTreeMap::new(),
                rates: BTreeMap::new(),
            });
            self.rels.insert(ck, empty.clone());
            return empty;
        };
        let nodes: &[Expr] = query.filters.get(alias).map_or(&[], |v| v.as_slice());
        let passed = self.local_pass(ts, alias, nodes);
        let local: Vec<f64> = match &passed {
            None => vec![1.0; ts.sample.len()],
            Some(p) => p.iter().map(|b| if *b { 1.0 } else { 0.0 }).collect(),
        };

        // One factor per folded lookup: per stored row, and per bin of our column.
        let mut folds: Vec<FoldData> = Vec::new();
        for f in spec {
            let look = self.lookup_weights(query, &f.lookup, &f.spec, &f.lookup_col);
            let b_rel = self.rel(query, &f.lookup, &f.spec);
            let (Some(b_ts), Some(own_ks), Some(own_ci)) = (
                stats.tables.get(&query.tables[&f.lookup]),
                ts.keys.get(&f.own_col),
                ts.column(&f.own_col),
            ) else {
                continue;
            };
            let Some(b_ks) = b_ts.keys.get(&f.lookup_col) else {
                continue;
            };
            let domain = &stats.domains[&own_ks.domain];
            let rates = b_rel.rates.get(&f.lookup_col);
            let nb = domain.nbins;
            let (d_own, d_b) = (&own_ks.distinct, &b_ks.distinct);
            // Keys of ours that the lookup lacks never match: per bin, at most (lookup's
            // distinct keys / our distinct keys) of our rows find a partner.
            let partner_share = |bn: usize| -> f64 {
                rates.map_or(0.0, |r| r[bn] * f64::min(1.0, d_b[bn] / d_own[bn]))
            };
            let unknown: Vec<f64> = (0..nb)
                .map(|bn| {
                    if b_ts.exact()
                        || b_ks.exact_bins.contains(&bn)
                        || rates.is_none()
                        || d_own[bn] <= 0.0
                    {
                        0.0
                    } else {
                        partner_share(bn)
                    }
                })
                .collect();
            let per_row: Vec<f64> = ts
                .sample
                .iter()
                .enumerate()
                .map(|(i, row)| {
                    let v = &row[own_ci];
                    match own_ks.sample_bins[i] {
                        Some(bn) if !v.is_null() => {
                            look.get(&v.key()).copied().unwrap_or(unknown[bn])
                        }
                        _ => 0.0,
                    }
                })
                .collect();
            // per bin: exact for frequent values (a bin each), the lookup's pass share otherwise
            let mut per_bin = unknown.clone();
            if b_ts.exact() && rates.is_some() {
                per_bin = (0..nb)
                    .map(|bn| {
                        if d_own[bn] > 0.0 {
                            partner_share(bn)
                        } else {
                            0.0
                        }
                    })
                    .collect();
            }
            for (v, bn) in &domain.heavy {
                if let Some(w) = look.get(&v.key()) {
                    per_bin[*bn] = *w;
                }
            }
            folds.push(FoldData {
                own_col: f.own_col.clone(),
                per_row,
                per_bin,
            });
        }
        let combine = |skip: Option<usize>| -> Vec<f64> {
            let mut out = local.clone();
            for (k, fd) in folds.iter().enumerate() {
                if Some(k) != skip {
                    for (w, f) in out.iter_mut().zip(&fd.per_row) {
                        *w *= f;
                    }
                }
            }
            out
        };
        let weights = combine(None);
        let pinned = ts.pinned.min(weights.len());
        let uni: f64 = weights[pinned..].iter().sum();
        let mut rows = weights[..pinned].iter().sum::<f64>() + uni * ts.weight;
        if uni == 0.0 && !ts.exact() {
            // Nothing sampled survives: the local filters' rate times each fold's share
            // computed on the key bins (independence between them).
            let k_uni: f64 = local[pinned..].iter().sum();
            let local_pinned: f64 = local[..pinned].iter().sum();
            let local_rows = if nodes.is_empty() {
                ts.rows as f64
            } else if k_uni > 0.0 {
                local_pinned + k_uni * ts.weight
            } else {
                local_pinned
                    + Self::zero_hit_rate(ts, alias, nodes) * (ts.rows as f64 - ts.pinned as f64)
            };
            rows = local_rows;
            for fd in &folds {
                let mass = if k_uni > 0.0 {
                    // where the locally passing sampled rows fall among the key bins
                    let bins_of = &ts.keys[&fd.own_col].sample_bins;
                    (pinned..ts.sample.len())
                        .filter(|i| local[*i] != 0.0)
                        .filter_map(|i| bins_of[i].map(|b| fd.per_bin[b]))
                        .sum::<f64>()
                        / k_uni
                } else {
                    let count = &ts.keys[&fd.own_col].count;
                    let total: f64 = count.iter().sum();
                    count
                        .iter()
                        .zip(&fd.per_bin)
                        .map(|(c, f)| c * f)
                        .sum::<f64>()
                        / if total == 0.0 { 1.0 } else { total }
                };
                rows *= mass;
            }
            // Never certain of zero from a sample: at most half a sampled row.
            let floor = if folds.iter().any(|f| !f.per_row.is_empty()) || nodes.is_empty() {
                f64::min(local_rows, 0.5 * ts.weight)
            } else {
                0.0
            };
            rows = rows.max(floor);
        }
        let sel = if ts.rows > 0 {
            rows / ts.rows as f64
        } else {
            0.0
        };
        let cols: BTreeSet<String> = query
            .edges
            .iter()
            .filter(|e| e.left == alias || e.right == alias)
            .map(|e| e.col(alias).to_string())
            .collect();
        let mut bins = BTreeMap::new();
        let mut rates_out = BTreeMap::new();
        let filtered = passed.is_some() || !spec.is_empty();
        for col in cols {
            let Some(ks) = ts.keys.get(&col) else {
                continue; // no key statistics: the estimate treats the column as unbinned
            };
            let nb = ks.count.len();
            if !filtered {
                bins.insert(col.clone(), (ks.count.clone(), ks.distinct.clone()));
                rates_out.insert(col, vec![1.0; nb]);
                continue;
            }
            let own = folds.iter().position(|f| f.own_col == col);
            let w_col = match own {
                Some(k) => combine(Some(k)),
                None => weights.clone(),
            };
            let (mut seen, mut hit) = (vec![0.0; nb], vec![0.0; nb]);
            for (i, (b, w)) in ks.sample_bins.iter().zip(&w_col).enumerate() {
                if let Some(b) = b {
                    let rw = ts.row_weight(i);
                    seen[*b] += rw;
                    hit[*b] += w * rw;
                }
            }
            let prior = if ts.exact() {
                0.0
            } else {
                self.shrink * ts.weight
            };
            let mut base_sel = sel;
            if let Some(k) = own {
                // the shrink target excludes the fold applied per bin below
                let total: f64 = ks.count.iter().sum();
                let mass = ks
                    .count
                    .iter()
                    .zip(&folds[k].per_bin)
                    .map(|(c, f)| c * f)
                    .sum::<f64>()
                    / if total == 0.0 { 1.0 } else { total };
                if mass > 0.0 {
                    base_sel = f64::min(sel / mass, 1.0);
                }
            }
            let (mut count, mut distinct, mut rate) = (Vec::new(), Vec::new(), Vec::new());
            for b in 0..nb {
                let (c, d) = (ks.count[b], ks.distinct[b]);
                if c <= 0.0 {
                    count.push(0.0);
                    distinct.push(0.0);
                    rate.push(0.0);
                    continue;
                }
                let mut r = if ks.exact_bins.contains(&b) || ts.exact() {
                    if seen[b] > 0.0 {
                        hit[b] / seen[b]
                    } else {
                        0.0
                    }
                } else if seen[b] + prior > 0.0 {
                    (hit[b] + prior * base_sel) / (seen[b] + prior)
                } else {
                    base_sel
                };
                if let Some(k) = own {
                    r *= folds[k].per_bin[b];
                }
                let r = r.clamp(0.0, 1.0);
                let cc = c * r;
                let dd = if d > 0.0 {
                    d * (1.0 - (1.0 - r).powf(c / d))
                } else {
                    0.0
                };
                count.push(cc);
                distinct.push(dd.min(cc).max(0.0));
                rate.push(r);
            }
            bins.insert(col.clone(), (count, distinct));
            rates_out.insert(col, rate);
        }
        let rel = Rc::new(Rel {
            rows,
            weights,
            bins,
            rates: rates_out,
        });
        self.rels.insert(ck, rel.clone());
        rel
    }

    // -- sub-joins -------------------------------------------------------------

    /// The sets of columns that the sub-join's edges set equal, one set per equivalence class.
    fn classes(query: &JoinQuery, subset: &BTreeSet<String>) -> Vec<Vec<(String, String)>> {
        let mut parent: BTreeMap<(String, String), (String, String)> = BTreeMap::new();
        fn find(
            parent: &mut BTreeMap<(String, String), (String, String)>,
            x: (String, String),
        ) -> (String, String) {
            parent.entry(x.clone()).or_insert_with(|| x.clone());
            let mut cur = x;
            loop {
                let p = parent[&cur].clone();
                if p == cur {
                    return cur;
                }
                cur = p;
            }
        }
        for e in query.edges_within(subset) {
            let a = find(&mut parent, (e.left.clone(), e.left_col.clone()));
            let b = find(&mut parent, (e.right.clone(), e.right_col.clone()));
            if a != b {
                parent.insert(a, b);
            }
        }
        let members: Vec<(String, String)> = parent.keys().cloned().collect();
        let mut classes: BTreeMap<(String, String), Vec<(String, String)>> = BTreeMap::new();
        for m in members {
            let root = find(&mut parent, m.clone());
            classes.entry(root).or_default().push(m);
        }
        classes
            .into_values()
            .map(|mut m| {
                m.sort();
                m
            })
            .collect()
    }

    /// Fold every lookup of the sub-join into the relation it describes: the relations left,
    /// the equivalence classes left, and what is folded into each relation.
    fn fold_plan(
        &mut self,
        query: &JoinQuery,
        subset: &BTreeSet<String>,
    ) -> (
        BTreeSet<String>,
        Vec<Vec<(String, String)>>,
        BTreeMap<String, Spec>,
    ) {
        let mut classes = Self::classes(query, subset);
        let mut specs: BTreeMap<String, Spec> =
            subset.iter().map(|a| (a.clone(), Vec::new())).collect();
        let mut live: BTreeSet<String> = subset.clone();
        let mut changed = self.fold;
        while changed {
            changed = false;
            for b in live.clone() {
                let mine: Vec<usize> = (0..classes.len())
                    .filter(|i| classes[*i].iter().any(|(a, _)| *a == b))
                    .collect();
                if mine.len() != 1 {
                    continue;
                }
                let ci = mine[0];
                let b_cols: BTreeSet<&String> = classes[ci]
                    .iter()
                    .filter(|(a, _)| *a == b)
                    .map(|(_, c)| c)
                    .collect();
                if b_cols.len() != 1 {
                    continue;
                }
                let b_col = (*b_cols.iter().next().expect("one")).clone();
                if !self.is_unique(&query.tables[&b], &b_col) {
                    continue;
                }
                let others: Vec<(String, String)> = classes[ci]
                    .iter()
                    .filter(|(a, _)| *a != b)
                    .cloned()
                    .collect();
                if others.is_empty() {
                    continue;
                }
                // fold into the partner that has the most other joins, then a non-unique key
                let mut chosen: Option<((usize, bool, String), (String, String))> = None;
                for m in &others {
                    let n_other = classes
                        .iter()
                        .enumerate()
                        .filter(|(i, c)| *i != ci && c.iter().any(|(x, _)| *x == m.0))
                        .count();
                    let links = (
                        n_other,
                        !self.is_unique(&query.tables[&m.0], &m.1),
                        m.0.clone(),
                    );
                    if chosen.as_ref().map_or(true, |(best, _)| links > *best) {
                        chosen = Some((links, m.clone()));
                    }
                }
                let (_, (a, a_col)) = chosen.expect("others is not empty");
                if !self.joins_one_domain(query, &b, &b_col, &a, &a_col) {
                    continue;
                }
                let mut b_spec = specs[&b].clone();
                b_spec.sort();
                specs.get_mut(&a).expect("known").push(Fold {
                    lookup: b.clone(),
                    lookup_col: b_col,
                    own_col: a_col,
                    spec: b_spec,
                });
                classes[ci] = others;
                live.remove(&b);
                classes.retain(|c| c.len() > 1);
                changed = true;
                break;
            }
        }
        let specs = live
            .iter()
            .map(|a| {
                let mut s = specs[a].clone();
                s.sort();
                (a.clone(), s)
            })
            .collect();
        (live, classes, specs)
    }

    /// Whether both key columns have statistics over one domain (folding needs matching bins).
    fn joins_one_domain(
        &self,
        query: &JoinQuery,
        b: &str,
        b_col: &str,
        a: &str,
        a_col: &str,
    ) -> bool {
        let key = |alias: &str, col: &str| {
            query
                .tables
                .get(alias)
                .and_then(|t| self.stats.tables.get(t))
                .and_then(|ts| ts.keys.get(col))
        };
        match (key(b, b_col), key(a, a_col)) {
            (Some(kb), Some(ka)) => kb.domain == ka.domain && kb.count.len() == ka.count.len(),
            _ => false,
        }
    }
}

impl Estimator for FactorEstimator<'_> {
    fn estimate(&mut self, query: &JoinQuery, subset: &BTreeSet<String>) -> f64 {
        self.reset_for(query);
        let cache_key: Vec<String> = subset.iter().cloned().collect();
        if let Some(v) = self.est_cache.get(&cache_key) {
            return *v;
        }
        let (live, classes, specs) = self.fold_plan(query, subset);
        let rels: BTreeMap<String, Rc<Rel>> = live
            .iter()
            .map(|a| (a.clone(), self.rel(query, a, &specs[a])))
            .collect();
        let mut est: f64 = rels.values().map(|r| r.rows).product();
        for members in &classes {
            if est == 0.0 {
                break;
            }
            let vecs: Vec<(Vec<f64>, Vec<f64>)> = members
                .iter()
                .map(|(a, c)| {
                    rels[a].bins.get(c).cloned().unwrap_or_else(|| {
                        // no statistics for this key: as if every row had its own value
                        let r = rels[a].rows;
                        (vec![r], vec![r.max(1.0)])
                    })
                })
                .collect();
            let k = vecs.len() as i32;
            let nb = vecs.iter().map(|v| v.0.len()).min().unwrap_or(0);
            let mut total = 0.0;
            for b in 0..nb {
                let (mut prod, mut dmax) = (1.0f64, 0.0f64);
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
        self.est_cache.insert(cache_key, est);
        est
    }
}

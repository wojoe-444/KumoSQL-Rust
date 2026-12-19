//! Soundness of propagation, checked against the reference evaluator.
//!
//! Each trial draws a small random database, executes a random chain of projections, filters and
//! groupings (or a union of two such chains) on it with an independent executor written here,
//! assumes **every** fact of a large universe that happens to hold on the inputs, propagates, and
//! then checks that every fact the propagator derived about the produced relations holds in the
//! executed rows. A single violation fails the test and prints the step, the fact and the rule.
//!
//! The executor shares nothing with the rules except the predicate evaluator, which is itself the
//! specification of three-valued truth in this crate.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_facts::propagation::*;
use kumosql_facts::*;

// ---------------------------------------------------------------------------------- randomness

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

// ---------------------------------------------------------------------------------- data

type Rows = Vec<Row>;

fn cell(v: Option<i64>) -> Value {
    v.map_or(Value::Null, Value::Int)
}

fn make_row(cols: &[String], values: Vec<Option<i64>>) -> Row {
    cols.iter()
        .cloned()
        .zip(values.into_iter().map(cell))
        .map(|(c, v)| (Column::new(c), v))
        .collect()
}

/// Rows whose columns follow random "styles": random, unique, functions of the first column,
/// constants. Styles are what make keys, dependencies and constants hold often enough to test.
fn gen_rows(rng: &mut Rng, cols: &[String], max_rows: usize, first_pool: Option<&[i64]>) -> Rows {
    let n = rng.below(max_rows + 1);
    let styles: Vec<usize> = cols.iter().map(|_| rng.below(5)).collect();
    let offset = rng.below(3) as i64;
    let mut rows = Vec::new();
    for i in 0..n {
        let mut values: Vec<Option<i64>> = Vec::new();
        for (j, style) in styles.iter().enumerate() {
            let null = rng.chance(12);
            let v = match (j, style) {
                (0, _) if first_pool.is_some() => {
                    let pool = first_pool.unwrap();
                    if pool.is_empty() {
                        rng.below(4) as i64
                    } else {
                        *rng.pick(pool)
                    }
                }
                (0, 1) => i as i64 + offset,
                (0, _) | (_, 0) => rng.below(4) as i64,
                (_, 1) => i as i64 + offset,
                (_, 2) => values[0].map_or(0, |a| (a * 2) % 3),
                _ => 1,
            };
            values.push(if null { None } else { Some(v) });
        }
        rows.push(make_row(cols, values));
    }
    rows
}

fn names(cols: &[&str]) -> Vec<String> {
    cols.iter().map(|c| (*c).to_owned()).collect()
}

// ---------------------------------------------------------------------------------- executor

fn exec_filter(rows: &Rows, p: &Predicate) -> Rows {
    rows.iter()
        .filter(|r| p.evaluate(r).unwrap() == Truth::True)
        .cloned()
        .collect()
}

fn exec_dedup(rows: &Rows) -> Rows {
    let mut out: Rows = Vec::new();
    for r in rows {
        if !out.contains(r) {
            out.push(r.clone());
        }
    }
    out
}

fn exec_project(rows: &Rows, map: &[(String, ProjectSource)]) -> Rows {
    rows.iter()
        .map(|r| {
            map.iter()
                .map(|(out, src)| {
                    let v = match src {
                        ProjectSource::Column(c) => r[&Column::new(c.clone())].clone(),
                        // an unmodeled expression: src + 1
                        ProjectSource::Plus1(c) => match &r[&Column::new(c.clone())] {
                            Value::Int(i) => Value::Int(i + 1),
                            other => other.clone(),
                        },
                    };
                    (Column::new(out.clone()), v)
                })
                .collect()
        })
        .collect()
}

#[derive(Clone)]
enum ProjectSource {
    Column(String),
    Plus1(String),
}

fn exec_group(rows: &Rows, keys: &[String], out_keys: &[Option<String>], n: &str, m: &str) -> Rows {
    let mut groups: Vec<(Vec<Value>, Vec<&Row>)> = Vec::new();
    for r in rows {
        let key: Vec<Value> = keys
            .iter()
            .map(|k| r[&Column::new(k.clone())].clone())
            .collect();
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, members)) => members.push(r),
            None => groups.push((key, vec![r])),
        }
    }
    if keys.is_empty() && groups.is_empty() {
        groups.push((Vec::new(), Vec::new()));
    }
    groups
        .into_iter()
        .map(|(key, members)| {
            let mut row = Row::new();
            for (value, out) in key.into_iter().zip(out_keys) {
                if let Some(o) = out {
                    row.insert(Column::new(o.clone()), value);
                }
            }
            row.insert(Column::new(n), Value::Int(members.len() as i64));
            let max = members
                .iter()
                .filter_map(|r| match r.values().next() {
                    Some(Value::Int(i)) => Some(*i),
                    _ => None,
                })
                .max();
            row.insert(Column::new(m), cell(max));
            row
        })
        .collect()
}

// ---------------------------------------------------------------------------------- facts

fn subsets(cols: &[&str], max_len: usize) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for mask in 1u32..(1 << cols.len()) {
        let s: Vec<String> = (0..cols.len())
            .filter(|i| mask & (1 << i) != 0)
            .map(|i| cols[i].to_owned())
            .collect();
        if s.len() <= max_len {
            out.push(s);
        }
    }
    out
}

fn predicate_pool(cols: &[&str]) -> Vec<Predicate> {
    let c0 = cols[0];
    let c1 = cols[1 % cols.len()];
    vec![
        Predicate::gt(col(c0), lit(0)),
        Predicate::le(col(c0), lit(1)),
        Predicate::ge(col(c0), lit(2)),
        Predicate::eq(col(c1), lit(1)),
        Predicate::in_list(col(c1), [1, 2]),
        Predicate::ne(col(c0), col(c1)),
        Predicate::is_not_null(col(c0)),
        Predicate::any([
            Predicate::le(col(c0), lit(1)),
            Predicate::eq(col(c1), lit(2)),
        ]),
        Predicate::not_distinct(col(c1), lit(1)),
    ]
}

/// A broad universe of facts about `rel` (columns `cols`) and its relation to `other`.
fn universe(rel: &str, cols: &[&str], other: Option<(&str, &[&str])>) -> Vec<Fact> {
    let mut out = Vec::new();
    let pool = predicate_pool(cols);
    let scopes: Vec<Predicate> = std::iter::once(Predicate::True)
        .chain(pool.iter().take(4).cloned())
        .collect();
    for scope in &scopes {
        for c in cols {
            out.push(
                Fact::not_null(rel, *c)
                    .filter(scope.clone())
                    .build()
                    .unwrap(),
            );
        }
        for key in subsets(cols, 2) {
            for m in [Matching::Sql, Matching::NullSafe] {
                out.push(
                    Fact::unique(rel)
                        .columns(key.clone())
                        .matching(m)
                        .filter(scope.clone())
                        .build()
                        .unwrap(),
                );
            }
        }
        for det in std::iter::once(Vec::new()).chain(subsets(cols, 2)) {
            for dep in cols {
                if det.iter().any(|d| d == dep) {
                    continue;
                }
                for m in [Matching::Sql, Matching::NullSafe] {
                    out.push(
                        Fact::functional_dependency(rel, det.clone(), [*dep])
                            .determinant_matching(m)
                            .filter(scope.clone())
                            .build()
                            .unwrap(),
                    );
                }
            }
        }
        for p in &pool {
            for permitted in [false, true] {
                let b = Fact::row_predicate(rel, p.clone()).filter(scope.clone());
                out.push(
                    if permitted { b.unknown_permitted() } else { b }
                        .build()
                        .unwrap(),
                );
            }
        }
    }
    if let Some((o, ocols)) = other {
        let child_filters = [Predicate::True, pool[0].clone(), pool[3].clone()];
        let parent_filters = [Predicate::True, Predicate::gt(col(ocols[0]), lit(0))];
        let pairs: Vec<(Vec<&str>, Vec<&str>)> = vec![
            (vec![cols[0]], vec![ocols[0]]),
            (vec![cols[1 % cols.len()]], vec![ocols[0]]),
            (
                vec![cols[0], cols[1 % cols.len()]],
                vec![ocols[0], ocols[1 % ocols.len()]],
            ),
        ];
        for (cc, pc) in &pairs {
            if cc.len() != pc.len() || (cc.len() == 2 && cc[0] == cc[1]) {
                continue;
            }
            for cf in &child_filters {
                for pf in &parent_filters {
                    for m in [Matching::Sql, Matching::NullSafe] {
                        for bag in [false, true] {
                            let mk = |child: &str,
                                      ccols: &[&str],
                                      parent: &str,
                                      pcols: &[&str],
                                      cf: &Predicate,
                                      pf: &Predicate| {
                                let mut b = Fact::inclusion(child, ccols.iter().copied())
                                    .child_filter(cf.clone())
                                    .references(parent, pcols.iter().copied())
                                    .parent_filter(pf.clone())
                                    .matching(m);
                                if bag {
                                    b = b.bag();
                                }
                                b.build().unwrap()
                            };
                            out.push(mk(rel, cc, o, pc, cf, pf));
                            out.push(mk(o, pc, rel, cc, &Predicate::True, &Predicate::True));
                        }
                    }
                }
            }
        }
        // self inclusion
        if cols.len() > 1 {
            out.push(
                Fact::inclusion(rel, [cols[0]])
                    .references(rel, [cols[1]])
                    .build()
                    .unwrap(),
            );
        }
    }
    out
}

/// Disjoint keys between `r` and `t` (the union's base tables): aligned and crossed column
/// pairs, composite keys, both matchings, and a scoped side.
fn disjoint_universe() -> Vec<Fact> {
    let mut out = Vec::new();
    let pairs: [(&[&str], &[&str]); 5] = [
        (&["a"], &["a"]),
        (&["b"], &["b"]),
        (&["a"], &["b"]),
        (&["a", "b"], &["a", "b"]),
        (&["c", "a"], &["c", "a"]),
    ];
    for (lc, rc) in pairs {
        for m in [Matching::Sql, Matching::NullSafe] {
            out.push(
                Fact::disjoint_keys("r", lc.iter().copied())
                    .from_keys_of("t", rc.iter().copied())
                    .matching(m)
                    .build()
                    .unwrap(),
            );
        }
    }
    out.push(
        Fact::disjoint_keys("r", ["a"])
            .from_keys_of("t", ["a"])
            .left_filter(Predicate::gt(col("b"), lit(0)))
            .build()
            .unwrap(),
    );
    out
}

fn holding(facts: &[Fact], inst: &Instance) -> Vec<Fact> {
    facts
        .iter()
        .filter(|f| f.holds_in(inst).unwrap_or(false))
        .cloned()
        .collect()
}

// ---------------------------------------------------------------------------------- chains

#[derive(Default)]
struct Stats {
    trials: usize,
    derived_checked: usize,
    by_rule: BTreeMap<String, usize>,
    dropped: BTreeMap<String, usize>,
}

impl Stats {
    fn merge(&mut self, other: Stats) {
        self.trials += other.trials;
        self.derived_checked += other.derived_checked;
        for (k, v) in other.by_rule {
            *self.by_rule.entry(k).or_default() += v;
        }
        for (k, v) in other.dropped {
            *self.dropped.entry(k).or_default() += v;
        }
    }
}

struct Chain {
    steps: Vec<Step>,
    instance: Instance,
    last: String,
}

/// Executes a random chain of single-input steps starting at `start` (rows `rows`).
#[allow(clippy::too_many_arguments)]
fn gen_chain(
    rng: &mut Rng,
    start: &str,
    start_cols: Vec<String>,
    rows: Rows,
    len: usize,
    tag: &str,
    only_arity_preserving: bool,
    mut instance: Instance,
) -> (Chain, Vec<String>) {
    let mut steps = Vec::new();
    let mut cur = start.to_owned();
    let mut cols = start_cols;
    let mut rows = rows;
    for hop in 0..len {
        let out = format!("{tag}{hop}");
        let kind = if only_arity_preserving {
            1
        } else {
            rng.below(3)
        };
        match kind {
            // projection
            0 => {
                let k = 1 + rng.below(cols.len());
                let mut chosen: Vec<String> = Vec::new();
                for _ in 0..k {
                    chosen.push(rng.pick(&cols).clone());
                }
                let mut bindings = Vec::new();
                let mut map = Vec::new();
                for (i, src) in chosen.iter().enumerate() {
                    let o = format!("{out}_{i}");
                    bindings.push(ColumnBinding::direct(o.clone(), src.clone()));
                    map.push((o, ProjectSource::Column(src.clone())));
                }
                if rng.chance(30) {
                    let src = rng.pick(&cols).clone();
                    let o = format!("{out}_z");
                    bindings.push(ColumnBinding::opaque(o.clone(), "plus one", [src.clone()]));
                    map.push((o, ProjectSource::Plus1(src)));
                }
                let mut step = ProjectStep::new(cur.clone(), out.clone());
                step.columns = bindings;
                rows = exec_project(&rows, &map);
                cols = map.iter().map(|(o, _)| o.clone()).collect();
                steps.push(Step::from(step));
            }
            // filter
            1 => {
                let col_refs: Vec<&str> = cols.iter().map(String::as_str).collect();
                let pool = predicate_pool(&col_refs);
                let p = rng.pick(&pool).clone();
                let roll = rng.below(10);
                let step = if roll < 6 {
                    rows = exec_filter(&rows, &p);
                    FilterStep::where_clause(cur.clone(), out.clone(), p)
                } else if roll < 8 {
                    // The real condition is stronger than the one the step states.
                    let extra = rng.pick(&pool).clone();
                    rows = exec_filter(&rows, &Predicate::all([p.clone(), extra]));
                    FilterStep::where_clause(cur.clone(), out.clone(), p).incomplete()
                } else if roll < 9 {
                    // LIMIT-like: an arbitrary prefix of the rows.
                    let keep = rng.below(rows.len() + 1);
                    rows.truncate(keep);
                    FilterStep::subset(cur.clone(), out.clone())
                } else {
                    rows = exec_dedup(&rows);
                    FilterStep::subset(cur.clone(), out.clone()).distinct_over(cols.clone())
                };
                steps.push(Step::from(step));
            }
            // grouping
            2 => {
                let nkeys = rng.below(3).min(cols.len());
                let mut keys: Vec<String> = Vec::new();
                while keys.len() < nkeys {
                    let k = rng.pick(&cols).clone();
                    if !keys.contains(&k) {
                        keys.push(k);
                    }
                }
                let mut step = GroupStep::new(cur.clone(), out.clone());
                let mut out_keys = Vec::new();
                let mut new_cols = Vec::new();
                for (i, k) in keys.iter().enumerate() {
                    if rng.chance(85) {
                        let o = format!("{out}_k{i}");
                        step = step.key(GroupKey::column(k.clone(), o.clone()));
                        out_keys.push(Some(o.clone()));
                        new_cols.push(o);
                    } else {
                        step = step.key(GroupKey::hidden(Some(Column::new(k.clone()))));
                        out_keys.push(None);
                    }
                }
                let (n, m) = (format!("{out}_n"), format!("{out}_m"));
                step = step.aggregate(n.clone()).aggregate(m.clone());
                // `m` aggregates the first column of each row.
                let first = cols[0].clone();
                let with_first: Rows = rows
                    .iter()
                    .map(|r| {
                        let mut r2 = Row::new();
                        r2.insert(
                            Column::new("_first"),
                            r[&Column::new(first.clone())].clone(),
                        );
                        r2.extend(r.clone());
                        r2
                    })
                    .collect();
                rows = exec_group(&with_first, &keys, &out_keys, &n, &m);
                new_cols.push(n);
                new_cols.push(m);
                cols = new_cols;
                steps.push(Step::from(step));
            }
            _ => unreachable!(),
        }
        instance = instance.with_rows(out.clone(), rows.clone());
        cur = out;
    }
    (
        Chain {
            steps,
            instance,
            last: cur,
        },
        cols,
    )
}

fn derived_about(graph: &FactGraph, relations: &BTreeSet<String>) -> Vec<Fact> {
    graph
        .ids()
        .filter_map(|id| graph.fact(id))
        .filter(|f| f.relations().iter().any(|r| relations.contains(r.as_str())))
        .cloned()
        .collect()
}

/// Runs the propagator and checks every fact about a produced relation. Returns violations.
fn check_plan(
    propagator: &Propagator,
    steps: &[Step],
    given: &[Fact],
    instance: &Instance,
    produced: &BTreeSet<String>,
    stats: &mut Stats,
) -> Vec<String> {
    let mut graph = FactGraph::new();
    for f in given {
        graph.assume(f.clone()).unwrap();
    }
    let mut plan = PropagationPlan::new();
    plan.extend(steps.iter().cloned());
    let report = propagator.run(&plan, &mut graph);
    let mut problems = Vec::new();
    for r in report.refused() {
        problems.push(format!("refused {}: {}", r.description, r.error));
    }
    for d in report.dropped() {
        *stats.dropped.entry(d.reason.code().to_owned()).or_default() += 1;
    }
    for step in &report.steps {
        for d in &step.derived {
            *stats.by_rule.entry(d.rule.clone()).or_default() += 1;
            if d.premises
                .iter()
                .any(|p| matches!(graph.fact(p), Some(Fact::DisjointKeys(_))))
            {
                *stats
                    .by_rule
                    .entry(format!("{} from disjoint_keys", d.rule))
                    .or_default() += 1;
            }
        }
    }
    for fact in derived_about(&graph, produced) {
        if graph.is_given(&fact.id()) {
            continue;
        }
        stats.derived_checked += 1;
        match fact.check(instance) {
            Ok(v) if v.is_empty() => {}
            other => {
                let rules: Vec<String> = graph
                    .derivations(&fact.id())
                    .iter()
                    .map(|d| d.rule.clone())
                    .collect();
                problems.push(format!(
                    "UNSOUND: `{fact}` via {rules:?} does not hold ({:?}); steps: {}",
                    other.map(|v| v.len()),
                    serde_json::to_string(steps).unwrap()
                ));
            }
        }
    }
    problems
}

fn base_instance(rng: &mut Rng) -> (Instance, Vec<String>) {
    let r_cols = names(&["a", "b", "c"]);
    let s_cols = names(&["x", "y"]);
    // Sometimes S.x is drawn from R.a and sometimes R.a from S.x, so inclusions hold now and then.
    let (r_rows, s_rows);
    if rng.chance(50) {
        let r = gen_rows(rng, &r_cols, 5, None);
        let pool: Vec<i64> = r
            .iter()
            .filter_map(|row| match &row[&Column::new("a")] {
                Value::Int(i) => Some(*i),
                _ => None,
            })
            .collect();
        s_rows = gen_rows(rng, &s_cols, 5, Some(&pool));
        r_rows = r;
    } else {
        let s = gen_rows(rng, &s_cols, 5, None);
        let pool: Vec<i64> = s
            .iter()
            .filter_map(|row| match &row[&Column::new("x")] {
                Value::Int(i) => Some(*i),
                _ => None,
            })
            .collect();
        r_rows = gen_rows(rng, &r_cols, 5, Some(&pool));
        s_rows = s;
    }
    (
        Instance::new()
            .with_rows("r", r_rows)
            .with_rows("s", s_rows),
        r_cols,
    )
}

const TRIALS: usize = 300;

struct ChainCase {
    inst: Instance,
    chain: Chain,
    produced: BTreeSet<String>,
}

fn gen_chain_case(rng: &mut Rng) -> ChainCase {
    let (inst, r_cols) = base_instance(rng);
    let rows = inst.rows(&Relation::new("r")).unwrap().to_vec();
    let len = 1 + rng.below(3);
    let (chain, _) = gen_chain(rng, "r", r_cols, rows, len, "h", false, inst.clone());
    let produced: BTreeSet<String> = (0..len).map(|i| format!("h{i}")).collect();
    ChainCase {
        inst,
        chain,
        produced,
    }
}

fn run_chains(propagator: &Propagator, seed: u64, stats: &mut Stats) -> Vec<String> {
    let mut rng = Rng(seed);
    let mut problems = Vec::new();
    let facts = universe("r", &["a", "b", "c"], Some(("s", &["x", "y"])));
    for _ in 0..TRIALS {
        let case = gen_chain_case(&mut rng);
        let given = holding(&facts, &case.inst);
        stats.trials += 1;
        problems.extend(check_plan(
            propagator,
            &case.chain.steps,
            &given,
            &case.chain.instance,
            &case.produced,
            stats,
        ));
        if !problems.is_empty() {
            break;
        }
    }
    problems
}

fn run_chains_parallel(seed: u64, stats: &mut Stats) -> Vec<String> {
    let mut rng = Rng(seed);
    let facts = universe("r", &["a", "b", "c"], Some(("s", &["x", "y"])));
    let cases: Vec<ChainCase> = (0..TRIALS).map(|_| gen_chain_case(&mut rng)).collect();
    let workers = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .min(8)
        .min(cases.len().max(1));
    let chunk_size = cases.len().div_ceil(workers).max(1);
    let results: Vec<(Vec<String>, Stats)> = std::thread::scope(|s| {
        let facts_ref = &facts;
        let handles: Vec<_> = cases
            .chunks(chunk_size)
            .map(|chunk| {
                s.spawn(move || {
                    let propagator = Propagator::new();
                    let mut local_stats = Stats::default();
                    let mut local_problems = Vec::new();
                    for case in chunk {
                        let given = holding(facts_ref, &case.inst);
                        local_stats.trials += 1;
                        local_problems.extend(check_plan(
                            &propagator,
                            &case.chain.steps,
                            &given,
                            &case.chain.instance,
                            &case.produced,
                            &mut local_stats,
                        ));
                        if !local_problems.is_empty() {
                            break;
                        }
                    }
                    (local_problems, local_stats)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let mut problems = Vec::new();
    for (p, st) in results {
        stats.merge(st);
        problems.extend(p);
    }
    problems
}

struct UnionCase {
    inst: Instance,
    steps: Vec<Step>,
    instance: Instance,
    produced: BTreeSet<String>,
}

fn gen_union_case(rng: &mut Rng) -> UnionCase {
    let (inst, r_cols) = base_instance(rng);
    let mut t_rows = gen_rows(rng, &r_cols, 5, None);
    let mut r_rows = inst.rows(&Relation::new("r")).unwrap().to_vec();
    if rng.chance(40) {
        // Partitioned: r keeps `a <= 1`, t keeps `a >= 2`, so a key on `a` can be disjoint.
        r_rows = exec_filter(&r_rows, &Predicate::le(col("a"), lit(1)));
        t_rows = exec_filter(&t_rows, &Predicate::ge(col("a"), lit(2)));
    } else if rng.chance(50) {
        // Partitioned on `a` with NULL keys kept on both sides: disjoint under SQL matching
        // only, and no row condition tells the branches apart.
        let keep = |p: Predicate| Predicate::any([p, Predicate::is_null(col("a"))]);
        r_rows = exec_filter(&r_rows, &keep(Predicate::le(col("a"), lit(1))));
        t_rows = exec_filter(&t_rows, &keep(Predicate::ge(col("a"), lit(2))));
        // One NULL key on each side, so a null-safe key of each branch still holds while
        // `UNION ALL` has two NULL keys.
        for rows in [&mut r_rows, &mut t_rows] {
            if let Some(first) = rows.first_mut() {
                first.insert(Column::new("a"), Value::Null);
            }
        }
    }
    let inst = inst
        .with_rows("r", r_rows.clone())
        .with_rows("t", t_rows.clone());
    // Each branch: 0-1 arity-preserving filters, then a projection to two columns.
    let mut steps = Vec::new();
    let mut instance = inst.clone();
    let mut branch_rels = Vec::new();
    for (tag, start, rows) in [("p", "r", r_rows), ("q", "t", t_rows)] {
        let nfilters = rng.below(2);
        let (chain, cols) = gen_chain(
            rng,
            start,
            r_cols.clone(),
            rows,
            nfilters,
            tag,
            true,
            instance.clone(),
        );
        instance = chain.instance.clone();
        steps.extend(chain.steps.clone());
        // project to two columns, possibly the same column twice
        let rows_now = instance
            .rows(&Relation::new(chain.last.clone()))
            .unwrap()
            .to_vec();
        let c0 = rng.pick(&cols).clone();
        let c1 = rng.pick(&cols).clone();
        let rel = format!("{tag}_branch");
        let map = vec![
            (format!("{rel}_0"), ProjectSource::Column(c0.clone())),
            (format!("{rel}_1"), ProjectSource::Column(c1.clone())),
        ];
        let mut proj = ProjectStep::new(chain.last.clone(), rel.clone());
        proj = proj
            .column(format!("{rel}_0"), c0)
            .column(format!("{rel}_1"), c1);
        steps.push(Step::from(proj));
        instance = instance.with_rows(rel.clone(), exec_project(&rows_now, &map));
        branch_rels.push(rel);
    }
    let swap = rng.chance(30);
    let distinct = rng.chance(20);
    let mut u = UnionStep::new("u", ["k", "v"]);
    let mut union_rows: Rows = Vec::new();
    for (i, rel) in branch_rels.iter().enumerate() {
        let (first, second) = if swap && i == 1 { (1, 0) } else { (0, 1) };
        u = u.branch(
            rel.clone(),
            [format!("{rel}_{first}"), format!("{rel}_{second}")],
        );
        for r in instance.rows(&Relation::new(rel.clone())).unwrap() {
            let mut row = Row::new();
            row.insert(
                Column::new("k"),
                r[&Column::new(format!("{rel}_{first}"))].clone(),
            );
            row.insert(
                Column::new("v"),
                r[&Column::new(format!("{rel}_{second}"))].clone(),
            );
            union_rows.push(row);
        }
    }
    if distinct {
        u = u.distinct();
        union_rows = exec_dedup(&union_rows);
    }
    steps.push(Step::from(u));
    instance = instance.with_rows("u", union_rows);

    let mut produced: BTreeSet<String> = steps
        .iter()
        .map(|s| s.output().as_str().to_owned())
        .collect();
    produced.insert("u".to_owned());
    UnionCase {
        inst,
        steps,
        instance,
        produced,
    }
}

fn run_unions(propagator: &Propagator, seed: u64, stats: &mut Stats) -> Vec<String> {
    let mut rng = Rng(seed);
    let mut problems = Vec::new();
    let mut facts = universe("r", &["a", "b", "c"], Some(("s", &["x", "y"])));
    facts.extend(universe("t", &["a", "b", "c"], Some(("s", &["x", "y"]))));
    facts.extend(disjoint_universe());
    for _ in 0..TRIALS {
        let case = gen_union_case(&mut rng);
        let given = holding(&facts, &case.inst);
        stats.trials += 1;
        problems.extend(check_plan(
            propagator,
            &case.steps,
            &given,
            &case.instance,
            &case.produced,
            stats,
        ));
        if !problems.is_empty() {
            break;
        }
    }
    problems
}

fn run_unions_parallel(seed: u64, stats: &mut Stats) -> Vec<String> {
    let mut rng = Rng(seed);
    let mut facts = universe("r", &["a", "b", "c"], Some(("s", &["x", "y"])));
    facts.extend(universe("t", &["a", "b", "c"], Some(("s", &["x", "y"]))));
    facts.extend(disjoint_universe());
    let cases: Vec<UnionCase> = (0..TRIALS).map(|_| gen_union_case(&mut rng)).collect();
    let workers = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .min(8)
        .min(cases.len().max(1));
    let chunk_size = cases.len().div_ceil(workers).max(1);
    let results: Vec<(Vec<String>, Stats)> = std::thread::scope(|s| {
        let facts_ref = &facts;
        let handles: Vec<_> = cases
            .chunks(chunk_size)
            .map(|chunk| {
                s.spawn(move || {
                    let propagator = Propagator::new();
                    let mut local_stats = Stats::default();
                    let mut local_problems = Vec::new();
                    for case in chunk {
                        let given = holding(facts_ref, &case.inst);
                        local_stats.trials += 1;
                        local_problems.extend(check_plan(
                            &propagator,
                            &case.steps,
                            &given,
                            &case.instance,
                            &case.produced,
                            &mut local_stats,
                        ));
                        if !local_problems.is_empty() {
                            break;
                        }
                    }
                    (local_problems, local_stats)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let mut problems = Vec::new();
    for (p, st) in results {
        stats.merge(st);
        problems.extend(p);
    }
    problems
}

#[test]
fn every_derived_fact_holds_on_executed_single_input_chains() {
    let mut stats = Stats::default();
    let problems = run_chains_parallel(0x9E37_79B9_7F4A_7C15, &mut stats);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    // The test must not pass vacuously.
    assert!(
        stats.derived_checked > 5_000,
        "only {} facts checked",
        stats.derived_checked
    );
    for rule in [
        "project/unique",
        "project/not_null",
        "project/functional_dependency",
        "project/inclusion",
        "project/row_predicate",
        "filter/unique",
        "filter/inclusion",
        "filter/where",
        "filter/where_not_null",
        "filter/constant_column",
        "filter/distinct",
        "group/key_unique",
        "group/key_determines",
        "group/unique",
        "group/inclusion",
    ] {
        assert!(
            stats.by_rule.get(rule).copied().unwrap_or(0) > 20,
            "rule {rule} fired {:?} times",
            stats.by_rule.get(rule)
        );
    }
    for reason in [
        "hidden_column",
        "parent_filter_may_destroy_inclusion",
        "opaque_expression",
    ] {
        assert!(
            stats.dropped.contains_key(reason),
            "never dropped for {reason}"
        );
    }
}

#[test]
fn every_derived_fact_holds_on_executed_unions() {
    let mut stats = Stats::default();
    let problems = run_unions_parallel(0xD1B5_4A32_D192_ED03, &mut stats);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    assert!(
        stats.derived_checked > 3_000,
        "only {} facts checked",
        stats.derived_checked
    );
    for rule in [
        "union/not_null",
        "union/row_predicate_disjunction",
        "union/unique_disjoint",
        "union/inclusion_all_branches",
        "union/inclusion_into_branch",
        "union/distinct",
    ] {
        assert!(
            stats.by_rule.get(rule).copied().unwrap_or(0) > 5,
            "rule {rule} fired {:?} times",
            stats.by_rule.get(rule)
        );
    }
    assert!(stats.dropped.contains_key("branches_not_disjoint"));
    // Disjoint-keys facts are carried to the branches and separate them.
    for rule in [
        "filter/disjoint_keys",
        "project/disjoint_keys",
        "union/unique_disjoint from disjoint_keys",
    ] {
        assert!(
            stats.by_rule.get(rule).copied().unwrap_or(0) > 5,
            "rule {rule} fired {:?} times",
            stats.by_rule.get(rule)
        );
    }
}

// ---------------------------------------------------------------------------------- the harness bites

fn rename_relation(fact: &Fact, from: &Relation, to: &Relation) -> Fact {
    let fix = |s: &Scope| {
        let mut s = s.clone();
        if s.relation == *from {
            s.relation = to.clone();
        }
        s
    };
    match fact {
        Fact::Unique(f) => Fact::Unique(UniqueFact {
            scope: fix(&f.scope),
            ..f.clone()
        }),
        Fact::NotNull(f) => Fact::NotNull(NotNullFact {
            scope: fix(&f.scope),
            ..f.clone()
        }),
        Fact::RowPredicate(f) => Fact::RowPredicate(RowPredicateFact {
            scope: fix(&f.scope),
            ..f.clone()
        }),
        Fact::FunctionalDependency(f) => Fact::FunctionalDependency(FunctionalDependencyFact {
            scope: fix(&f.scope),
            ..f.clone()
        }),
        Fact::Inclusion(f) => Fact::Inclusion(InclusionFact {
            child: fix(&f.child),
            parent: fix(&f.parent),
            ..f.clone()
        }),
        other => other.clone(),
    }
}

/// A filter rule that renames every fact blindly: wrong for inclusions into a filtered relation.
struct NaiveFilter;

impl PropagationRule for NaiveFilter {
    fn name(&self) -> &'static str {
        "naive"
    }
    fn handles(&self, step: &Step) -> bool {
        matches!(step, Step::Filter(_))
    }
    fn propagate(&self, step: &Step, inputs: &[InputFact], out: &mut Outcome) {
        let Step::Filter(s) = step else { return };
        for f in inputs {
            out.derive(
                rename_relation(&f.fact, &s.input, &s.output),
                "naive/rename",
                [f.id.clone()],
            );
        }
    }
}

#[test]
fn the_harness_catches_an_unsound_rule() {
    let mut stats = Stats::default();
    let problems = run_chains(&Propagator::new().with_rule(NaiveFilter), 7, &mut stats);
    assert!(
        problems
            .iter()
            .any(|p| p.contains("UNSOUND") && p.contains("naive/rename")),
        "the naive rule was not caught: {problems:?}"
    );
}

/// A union rule that claims uniqueness without disjointness.
struct NaiveUnion;

impl PropagationRule for NaiveUnion {
    fn name(&self) -> &'static str {
        "naive_union"
    }
    fn handles(&self, step: &Step) -> bool {
        matches!(step, Step::Union(_))
    }
    fn propagate(&self, step: &Step, inputs: &[InputFact], out: &mut Outcome) {
        let Step::Union(u) = step else { return };
        for f in inputs {
            let Fact::Unique(k) = &f.fact else { continue };
            let Some(b) = u.branches.iter().find(|b| b.relation == k.scope.relation) else {
                continue;
            };
            let cols: Option<Vec<Column>> = k
                .columns
                .iter()
                .map(|c| {
                    b.columns
                        .iter()
                        .position(|x| x == c)
                        .map(|i| u.columns[i].clone())
                })
                .collect();
            if let Some(columns) = cols {
                if k.scope.filter.is_always() {
                    out.derive(
                        Fact::Unique(UniqueFact {
                            scope: Scope::all(u.output.clone()),
                            columns,
                            matching: k.matching,
                        }),
                        "naive_union/unique",
                        [f.id.clone()],
                    );
                }
            }
        }
    }
}

#[test]
fn the_harness_catches_union_uniqueness_without_disjointness() {
    let mut stats = Stats::default();
    let problems = run_unions(&Propagator::new().with_rule(NaiveUnion), 11, &mut stats);
    assert!(
        problems.iter().any(|p| p.contains("naive_union/unique")),
        "the naive union rule was not caught: {problems:?}"
    );
}

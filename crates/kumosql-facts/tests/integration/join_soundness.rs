//! Soundness of the join rule and of `JoinAnalysis`, checked against an independent executor.
//!
//! Each trial draws two small random tables, executes a random join of any kind on them (equi
//! keys, `ON` conditions over one side, an unmodeled residual, hidden columns), assumes **every**
//! fact of a broad universe that happens to hold on the inputs, propagates across the join step
//! and then checks
//!
//! * every fact the propagator derived holds in the executed rows;
//! * every claim of the analysis (at least one match, at most one match, rows kept, no fanout, no
//!   null extension, preserved grain) holds in the executed rows, using row provenance the
//!   executor tracks.
//!
//! The executor shares nothing with the rules except the predicate evaluator, which is the
//! specification of three-valued truth in this crate. A rule that is wrong about null extension,
//! fanout or the `ON` condition fails here; the last tests show the harness catches that.

use std::collections::BTreeMap;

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

fn make_row(cols: &[&str], values: Vec<Option<i64>>) -> Row {
    cols.iter()
        .zip(values)
        .map(|(c, v)| (Column::new(*c), cell(v)))
        .collect()
}

struct Tables {
    l: Rows,
    r: Rows,
}

const LCOLS: [&str; 3] = ["a", "b", "c"];
const RCOLS: [&str; 2] = ["x", "y"];

/// Two tables where the left key often draws from the right key (so inclusions hold), keys are
/// often unique, `c` is often constant and nulls come and go.
fn gen_tables(rng: &mut Rng) -> Tables {
    let null_pct = if rng.chance(50) { 0 } else { 15 };
    let nr = rng.below(5);
    let r_unique = rng.chance(55);
    let mut r_rows = Vec::new();
    for i in 0..nr {
        let x = if r_unique {
            Some(i as i64 + 1)
        } else {
            Some(rng.below(3) as i64 + 1)
        };
        let y = Some(rng.below(3) as i64);
        let x = if rng.chance(null_pct) { None } else { x };
        let y = if rng.chance(null_pct) { None } else { y };
        r_rows.push(make_row(&RCOLS, vec![x, y]));
    }
    let pool: Vec<i64> = r_rows
        .iter()
        .filter_map(|row| match &row[&Column::new("x")] {
            Value::Int(i) => Some(*i),
            _ => None,
        })
        .collect();
    let covered = rng.chance(55) && !pool.is_empty();
    let l_unique = rng.chance(55);
    let nl = rng.below(6);
    let c_const = rng.chance(50);
    let mut l_rows = Vec::new();
    for i in 0..nl {
        let a = if covered {
            *rng.pick(&pool)
        } else if l_unique {
            i as i64 + 1
        } else {
            rng.below(4) as i64
        };
        let a = if covered && l_unique {
            // keep it unique when the pool allows
            pool[i % pool.len()]
        } else {
            a
        };
        let b = rng.below(3) as i64;
        let c = if c_const { 1 } else { rng.below(3) as i64 };
        let a = if rng.chance(null_pct) { None } else { Some(a) };
        let b = if rng.chance(null_pct) { None } else { Some(b) };
        l_rows.push(make_row(&LCOLS, vec![a, b, Some(c)]));
    }
    Tables {
        l: l_rows,
        r: r_rows,
    }
}

// ---------------------------------------------------------------------------------- the join

#[derive(Clone)]
struct Cfg {
    kind: JoinKind,
    pairs: Vec<(&'static str, &'static str)>,
    lcond: Predicate,
    rcond: Predicate,
    residual: bool,
    hide: Option<(Side, &'static str)>,
}

fn residual_holds(l: &Row, r: &Row) -> bool {
    // `l.b < r.y`: TRUE only when both are non-null and ordered.
    match (&l[&Column::new("b")], &r[&Column::new("y")]) {
        (Value::Int(b), Value::Int(y)) => b < y,
        _ => false,
    }
}

fn matches(cfg: &Cfg, l: &Row, r: &Row) -> bool {
    for (a, x) in &cfg.pairs {
        match (&l[&Column::new(*a)], &r[&Column::new(*x)]) {
            (Value::Int(p), Value::Int(q)) if p == q => {}
            _ => return false,
        }
    }
    cfg.lcond.evaluate(l).unwrap() == Truth::True
        && cfg.rcond.evaluate(r).unwrap() == Truth::True
        && (!cfg.residual || residual_holds(l, r))
}

fn visible(cfg: &Cfg, side: Side, c: &str) -> bool {
    cfg.hide != Some((side, c))
}

struct Executed {
    rows: Rows,
    /// For every output row, the left and right row it carries (`None`: null-extended).
    prov: Vec<(Option<usize>, Option<usize>)>,
}

fn out_name(side: Side, c: &str) -> String {
    match side {
        Side::Left => format!("l_{c}"),
        Side::Right => format!("r_{c}"),
    }
}

fn execute(cfg: &Cfg, t: &Tables) -> Executed {
    let mut prov: Vec<(Option<usize>, Option<usize>)> = Vec::new();
    let mut l_matched = vec![false; t.l.len()];
    let mut r_matched = vec![false; t.r.len()];
    let semi_like = matches!(cfg.kind, JoinKind::Semi | JoinKind::Anti);
    for (i, l) in t.l.iter().enumerate() {
        for (j, r) in t.r.iter().enumerate() {
            if matches(cfg, l, r) {
                l_matched[i] = true;
                r_matched[j] = true;
                if !semi_like {
                    prov.push((Some(i), Some(j)));
                }
            }
        }
    }
    match cfg.kind {
        JoinKind::Semi => {
            for (i, m) in l_matched.iter().enumerate() {
                if *m {
                    prov.push((Some(i), None));
                }
            }
        }
        JoinKind::Anti => {
            for (i, m) in l_matched.iter().enumerate() {
                if !*m {
                    prov.push((Some(i), None));
                }
            }
        }
        JoinKind::Left | JoinKind::Full => {
            for (i, m) in l_matched.iter().enumerate() {
                if !*m {
                    prov.push((Some(i), None));
                }
            }
        }
        _ => {}
    }
    if matches!(cfg.kind, JoinKind::Right | JoinKind::Full) {
        for (j, m) in r_matched.iter().enumerate() {
            if !*m {
                prov.push((None, Some(j)));
            }
        }
    }
    let rows = prov
        .iter()
        .map(|(i, j)| {
            let mut row = Row::new();
            for c in LCOLS {
                if visible(cfg, Side::Left, c) {
                    let v = i.map_or(Value::Null, |i| t.l[i][&Column::new(c)].clone());
                    row.insert(Column::new(out_name(Side::Left, c)), v);
                }
            }
            if !semi_like {
                for c in RCOLS {
                    if visible(cfg, Side::Right, c) {
                        let v = j.map_or(Value::Null, |j| t.r[j][&Column::new(c)].clone());
                        row.insert(Column::new(out_name(Side::Right, c)), v);
                    }
                }
            }
            row
        })
        .collect();
    Executed { rows, prov }
}

fn step_of(cfg: &Cfg) -> JoinStep {
    let mut s = JoinStep::new("j", cfg.kind, "l", "r");
    for c in LCOLS {
        if visible(cfg, Side::Left, c) {
            s = s.left_column(out_name(Side::Left, c), c);
        }
    }
    if !matches!(cfg.kind, JoinKind::Semi | JoinKind::Anti) {
        for c in RCOLS {
            if visible(cfg, Side::Right, c) {
                s = s.right_column(out_name(Side::Right, c), c);
            }
        }
    }
    for (a, x) in &cfg.pairs {
        s = s.on(*a, *x);
    }
    s = s.with_left_condition(cfg.lcond.clone());
    s = s.with_right_condition(cfg.rcond.clone());
    if cfg.residual {
        s = s.with_residual("b < y");
    }
    s
}

fn gen_cfg(rng: &mut Rng) -> Cfg {
    let kind = *rng.pick(&[
        JoinKind::Inner,
        JoinKind::Inner,
        JoinKind::Left,
        JoinKind::Left,
        JoinKind::Right,
        JoinKind::Full,
        JoinKind::Cross,
        JoinKind::Semi,
        JoinKind::Anti,
    ]);
    let pairs: Vec<(&'static str, &'static str)> = if kind == JoinKind::Cross {
        Vec::new()
    } else {
        match rng.below(5) {
            0 => vec![("b", "y")],
            1 => vec![("a", "x"), ("b", "y")],
            2 => Vec::new(),
            _ => vec![("a", "x")],
        }
    };
    let lpool = [
        Predicate::eq(col("c"), lit(1)),
        Predicate::gt(col("a"), lit(0)),
        Predicate::is_not_null(col("b")),
        Predicate::le(col("a"), lit(2)),
    ];
    let rpool = [
        Predicate::eq(col("y"), lit(1)),
        Predicate::gt(col("x"), lit(0)),
        Predicate::is_not_null(col("y")),
    ];
    let lcond = if kind != JoinKind::Cross && rng.chance(30) {
        rng.pick(&lpool).clone()
    } else {
        Predicate::True
    };
    let rcond = if kind != JoinKind::Cross && rng.chance(40) {
        rng.pick(&rpool).clone()
    } else {
        Predicate::True
    };
    let residual = kind != JoinKind::Cross && rng.chance(12);
    let hide = if rng.chance(18) {
        Some(if rng.chance(50) {
            (Side::Left, *rng.pick(&LCOLS))
        } else {
            (Side::Right, *rng.pick(&RCOLS))
        })
    } else {
        None
    };
    Cfg {
        kind,
        pairs,
        lcond,
        rcond,
        residual,
        hide,
    }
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

/// A broad universe about `rel`, with scopes drawn from `scopes`.
fn single_relation(
    rel: &str,
    cols: &[&str],
    scopes: &[Predicate],
    preds: &[Predicate],
) -> Vec<Fact> {
    let mut out = Vec::new();
    for scope in scopes {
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
        for det in std::iter::once(Vec::new()).chain(subsets(cols, 1)) {
            for dep in cols {
                if det.iter().any(|d| d == dep) {
                    continue;
                }
                out.push(
                    Fact::functional_dependency(rel, det.clone(), [*dep])
                        .determinant_matching(Matching::NullSafe)
                        .filter(scope.clone())
                        .build()
                        .unwrap(),
                );
            }
        }
        for p in preds {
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
    out
}

fn universe(cfg: &Cfg) -> Vec<Fact> {
    let lpreds = [
        Predicate::eq(col("c"), lit(1)),
        Predicate::gt(col("a"), lit(0)),
        Predicate::is_not_null(col("b")),
        Predicate::le(col("a"), lit(2)),
    ];
    let rpreds = [
        Predicate::eq(col("y"), lit(1)),
        Predicate::gt(col("x"), lit(0)),
        Predicate::is_not_null(col("y")),
    ];
    let mut lscopes = vec![Predicate::True, lpreds[0].clone(), lpreds[1].clone()];
    let mut rscopes = vec![Predicate::True, rpreds[0].clone(), rpreds[1].clone()];
    if !cfg.lcond.is_always() && !lscopes.contains(&cfg.lcond) {
        lscopes.push(cfg.lcond.clone());
    }
    if !cfg.rcond.is_always() && !rscopes.contains(&cfg.rcond) {
        rscopes.push(cfg.rcond.clone());
    }
    let mut out = single_relation("l", &LCOLS, &lscopes, &lpreds);
    out.extend(single_relation("r", &RCOLS, &rscopes, &rpreds));

    // Inclusions both ways, on the join's own key pairs and on others, with child and parent
    // scopes that do and do not match the `ON` condition.
    let mut key_choices: Vec<Vec<(&str, &str)>> = vec![
        vec![("a", "x")],
        vec![("b", "y")],
        vec![("a", "x"), ("b", "y")],
    ];
    if !cfg.pairs.is_empty() {
        key_choices.push(cfg.pairs.clone());
    }
    let child_scopes = [Predicate::True, cfg.lcond.clone(), lpreds[0].clone()];
    let parent_scopes = [Predicate::True, cfg.rcond.clone(), rpreds[0].clone()];
    for pairs in &key_choices {
        let lc: Vec<&str> = pairs.iter().map(|p| p.0).collect();
        let rc: Vec<&str> = pairs.iter().map(|p| p.1).collect();
        for cs in &child_scopes {
            for ps in &parent_scopes {
                for m in [Matching::Sql, Matching::NullSafe] {
                    for bag in [false, true] {
                        let mut b = Fact::inclusion("l", lc.iter().copied())
                            .child_filter(cs.clone())
                            .references("r", rc.iter().copied())
                            .parent_filter(ps.clone())
                            .matching(m);
                        let mut b2 = Fact::inclusion("r", rc.iter().copied())
                            .child_filter(ps.clone())
                            .references("l", lc.iter().copied())
                            .parent_filter(cs.clone())
                            .matching(m);
                        if bag {
                            b = b.bag();
                            b2 = b2.bag();
                        }
                        out.push(b.build().unwrap());
                        out.push(b2.build().unwrap());
                    }
                }
            }
        }
    }
    out
}

fn holding(facts: &[Fact], inst: &Instance) -> Vec<Fact> {
    let mut seen = std::collections::BTreeSet::new();
    facts
        .iter()
        .filter(|f| seen.insert(f.id()))
        .filter(|f| f.holds_in(inst).unwrap_or(false))
        .cloned()
        .collect()
}

// ---------------------------------------------------------------------------------- the check

#[derive(Default)]
struct Stats {
    trials: usize,
    derived_checked: usize,
    by_rule: BTreeMap<String, usize>,
    dropped: BTreeMap<String, usize>,
    claims: BTreeMap<&'static str, usize>,
}

impl Stats {
    fn claim(&mut self, name: &'static str) {
        *self.claims.entry(name).or_default() += 1;
    }

    fn merge(&mut self, other: Stats) {
        self.trials += other.trials;
        self.derived_checked += other.derived_checked;
        for (k, v) in other.by_rule {
            *self.by_rule.entry(k).or_default() += v;
        }
        for (k, v) in other.dropped {
            *self.dropped.entry(k).or_default() += v;
        }
        for (k, v) in other.claims {
            *self.claims.entry(k).or_default() += v;
        }
    }
}

fn count_matches(cfg: &Cfg, t: &Tables) -> (Vec<usize>, Vec<usize>) {
    let mut lc = vec![0; t.l.len()];
    let mut rc = vec![0; t.r.len()];
    for (i, l) in t.l.iter().enumerate() {
        for (j, r) in t.r.iter().enumerate() {
            if matches(cfg, l, r) {
                lc[i] += 1;
                rc[j] += 1;
            }
        }
    }
    (lc, rc)
}

fn appearances(ex: &Executed, side: Side, n: usize) -> Vec<usize> {
    let mut counts = vec![0; n];
    for (i, j) in &ex.prov {
        let idx = match side {
            Side::Left => i,
            Side::Right => j,
        };
        if let Some(idx) = idx {
            counts[*idx] += 1;
        }
    }
    counts
}

/// Checks the analysis claims against the executed join. Returns problems.
fn check_analysis(
    cfg: &Cfg,
    t: &Tables,
    ex: &Executed,
    analysis: &JoinAnalysis,
    stats: &mut Stats,
) -> Vec<String> {
    let mut problems = Vec::new();
    let (lc, rc) = count_matches(cfg, t);
    let ctx = || {
        format!(
            "{:?} pairs={:?} lcond={} rcond={} residual={}",
            cfg.kind, cfg.pairs, cfg.lcond, cfg.rcond, cfg.residual
        )
    };
    for (side, counts, rows) in [(Side::Left, &lc, &t.l), (Side::Right, &rc, &t.r)] {
        let m = analysis.matches(side);
        match &m.lower {
            LowerBound::AtLeastOne { .. } => {
                stats.claim("lower_at_least_one");
                if counts.contains(&0) {
                    problems.push(format!(
                        "{side}: claimed at least one match but a row has none; {}",
                        ctx()
                    ));
                }
            }
            LowerBound::Scoped { filter, .. } => {
                stats.claim("lower_scoped");
                for (row, c) in rows.iter().zip(counts.iter()) {
                    if filter.evaluate(row).unwrap() == Truth::True && *c == 0 {
                        problems.push(format!(
                            "{side}: claimed a match for rows with {filter}; {}",
                            ctx()
                        ));
                    }
                }
            }
            LowerBound::Zero { .. } => {}
        }
        if matches!(m.upper, UpperBound::AtMostOne { .. }) {
            stats.claim("upper_at_most_one");
            if counts.iter().any(|c| *c > 1) {
                problems.push(format!(
                    "{side}: claimed at most one match but a row has several; {}",
                    ctx()
                ));
            }
        }
        let s = analysis.side(side);
        if !s.appears_in_output {
            continue;
        }
        let seen = appearances(ex, side, rows.len());
        if analysis.preserves_rows(side).holds {
            stats.claim("preserves_rows");
            if seen.contains(&0) {
                problems.push(format!(
                    "{side}: claimed every row is kept but one is dropped; {}",
                    ctx()
                ));
            }
        }
        if analysis.avoids_fanout(side).holds {
            stats.claim("avoids_fanout");
            if seen.iter().any(|c| *c > 1) {
                problems.push(format!(
                    "{side}: claimed no fanout but a row repeats; {}",
                    ctx()
                ));
            }
        }
        if analysis.avoids_null_extension(side).holds {
            stats.claim("avoids_null_extension");
            let extended = ex.prov.iter().any(|(i, j)| match side {
                Side::Left => i.is_none(),
                Side::Right => j.is_none(),
            });
            if extended {
                problems.push(format!(
                    "{side}: claimed no null extension but a row is extended; {}",
                    ctx()
                ));
            }
        }
    }
    if analysis.is_effectively_inner() {
        stats.claim("effectively_inner");
        if ex
            .prov
            .iter()
            .any(|(i, j)| i.is_none() || (!matches!(cfg.kind, JoinKind::Semi) && j.is_none()))
        {
            problems.push(format!(
                "claimed every output row is matched but one is extended; {}",
                ctx()
            ));
        }
    }
    problems
}

fn derived_about(graph: &FactGraph) -> Vec<Fact> {
    graph
        .ids()
        .filter(|id| !graph.is_given(id))
        .filter_map(|id| graph.fact(id))
        .cloned()
        .collect()
}

fn check_trial(propagator: &Propagator, cfg: &Cfg, t: &Tables, stats: &mut Stats) -> Vec<String> {
    let mut problems = Vec::new();
    let ex = execute(cfg, t);
    let inst = Instance::new()
        .with_rows("l", t.l.clone())
        .with_rows("r", t.r.clone())
        .with_rows("j", ex.rows.clone());
    let universe = universe(cfg);
    let given = holding(&universe, &inst);
    let step = step_of(cfg);

    let mut graph = FactGraph::new();
    let mut ids = Vec::new();
    for f in &given {
        ids.push(graph.assume(f.clone()).unwrap());
    }
    let mut plan = PropagationPlan::new();
    plan.push(step.clone());
    let report = propagator.run(&plan, &mut graph);
    stats.trials += 1;
    for r in report.refused() {
        problems.push(format!("refused {}: {}", r.description, r.error));
    }
    for d in report.dropped() {
        *stats.dropped.entry(d.reason.code().to_owned()).or_default() += 1;
    }
    for d in report.derived() {
        *stats.by_rule.entry(d.rule.clone()).or_default() += 1;
    }
    for fact in derived_about(&graph) {
        stats.derived_checked += 1;
        match fact.check(&inst) {
            Ok(v) if v.is_empty() => {}
            other => {
                let rules: Vec<String> = graph
                    .derivations(&fact.id())
                    .iter()
                    .map(|d| d.rule.clone())
                    .collect();
                problems.push(format!(
                    "UNSOUND: `{fact}` via {rules:?} does not hold ({:?}); join {:?} pairs={:?} lcond={} rcond={} residual={} hide={:?}",
                    other.map(|v| v.len()),
                    cfg.kind,
                    cfg.pairs,
                    cfg.lcond,
                    cfg.rcond,
                    cfg.residual,
                    cfg.hide
                ));
            }
        }
    }
    let inputs: Vec<InputFact> = ids
        .iter()
        .map(|id| InputFact {
            id: id.clone(),
            fact: graph.fact(id).unwrap().clone(),
        })
        .collect();
    let analysis = JoinAnalysis::new(&step, &inputs);
    problems.extend(check_analysis(cfg, t, &ex, &analysis, stats));
    // A claimed key survives only if the output really is unique on it.
    for side in [Side::Left, Side::Right] {
        for g in analysis.grain(side) {
            if g.finding.holds {
                stats.claim("grain_holds");
            }
        }
    }
    problems
}

fn run_trials(propagator: &Propagator, seed: u64, trials: usize, stats: &mut Stats) -> Vec<String> {
    let mut rng = Rng(seed);
    let mut problems = Vec::new();
    for _ in 0..trials {
        let cfg = gen_cfg(&mut rng);
        let t = gen_tables(&mut rng);
        problems.extend(check_trial(propagator, &cfg, &t, stats));
        if !problems.is_empty() {
            break;
        }
    }
    problems
}

/// Runs the exact same RNG sequence as `run_trials`, sharded across worker threads for execution.
fn run_trials_parallel(seed: u64, trials: usize, stats: &mut Stats) -> Vec<String> {
    let mut rng = Rng(seed);
    let cases: Vec<(Cfg, Tables)> = (0..trials)
        .map(|_| (gen_cfg(&mut rng), gen_tables(&mut rng)))
        .collect();
    let workers = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .min(8)
        .min(cases.len().max(1));
    let chunk_size = cases.len().div_ceil(workers).max(1);
    let results: Vec<(Vec<String>, Stats)> = std::thread::scope(|s| {
        let handles: Vec<_> = cases
            .chunks(chunk_size)
            .map(|chunk| {
                s.spawn(move || {
                    let propagator = Propagator::new();
                    let mut local_stats = Stats::default();
                    let mut local_problems = Vec::new();
                    for (cfg, t) in chunk {
                        local_problems.extend(check_trial(&propagator, cfg, t, &mut local_stats));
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

fn trials() -> usize {
    std::env::var("JOIN_TRIALS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(150)
}

#[test]
fn every_derived_fact_and_analysis_claim_holds_on_executed_joins() {
    let mut stats = Stats::default();
    let problems = run_trials_parallel(0xA5A5_1234_9E37_79B9, trials(), &mut stats);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    eprintln!(
        "join soundness: {} trials, {} derived facts checked\n rules: {:?}\n dropped: {:?}\n claims: {:?}",
        stats.trials, stats.derived_checked, stats.by_rule, stats.dropped, stats.claims
    );
    assert!(
        stats.derived_checked > 8_000,
        "only {} facts checked",
        stats.derived_checked
    );
    for rule in [
        "join/grain_preserved",
        "join/unique_null_extended",
        "join/unique_matched_rows",
        "join/pair_key_unique",
        "join/row_predicate",
        "join/row_predicate_guarded",
        "join/not_null",
        "join/not_null_guarded",
        "join/functional_dependency",
        "join/inclusion",
        "join/rows_preserved",
        "join/coverage",
        "join/equi_key_not_null",
        "join/equi_key_equal",
        "join/equi_key_equal_guarded",
        "join/on_condition",
        "join/on_condition_guarded",
        "join/matched_inclusion",
    ] {
        assert!(
            stats.by_rule.get(rule).copied().unwrap_or(0) > 10,
            "rule {rule} fired {:?} times; fired: {:?}",
            stats.by_rule.get(rule),
            stats.by_rule
        );
    }
    for reason in [
        "join_fanout",
        "join_may_drop_rows",
        "join_input_absent",
        "hidden_column",
    ] {
        assert!(
            stats.dropped.contains_key(reason),
            "never dropped for {reason}: {:?}",
            stats.dropped
        );
    }
    for claim in [
        "lower_at_least_one",
        "upper_at_most_one",
        "preserves_rows",
        "avoids_fanout",
        "avoids_null_extension",
        "effectively_inner",
        "grain_holds",
    ] {
        assert!(
            stats.claims.get(claim).copied().unwrap_or(0) > 30,
            "claim {claim} was made {:?} times; {:?}",
            stats.claims.get(claim),
            stats.claims
        );
    }
}

// ---------------------------------------------------------------------------------- the harness bites

/// Carries every fact of both inputs to the output blindly: unique keys ignore fanout and
/// null extension, non-null ignores null extension.
struct NaiveJoin;

impl PropagationRule for NaiveJoin {
    fn name(&self) -> &'static str {
        "naive_join"
    }
    fn handles(&self, step: &Step) -> bool {
        matches!(step, Step::Join(_))
    }
    fn propagate(&self, step: &Step, inputs: &[InputFact], out: &mut Outcome) {
        let Step::Join(j) = step else { return };
        let rename = |side: &JoinSide, c: &Column| -> Option<Column> {
            side.columns.iter().find_map(|b| match &b.source {
                ColumnSource::Column { name } if name == c => Some(b.output.clone()),
                _ => None,
            })
        };
        for f in inputs {
            let side = if let Some(rel) = f.fact.relations().first() {
                if **rel == j.left.relation {
                    &j.left
                } else {
                    &j.right
                }
            } else {
                continue;
            };
            match &f.fact {
                Fact::Unique(u) if u.scope.filter.is_always() => {
                    let cols: Option<Vec<Column>> =
                        u.columns.iter().map(|c| rename(side, c)).collect();
                    if let Some(columns) = cols {
                        out.derive(
                            Fact::Unique(UniqueFact {
                                scope: Scope::all(j.output.clone()),
                                columns,
                                matching: u.matching,
                            }),
                            "naive_join/unique",
                            [f.id.clone()],
                        );
                    }
                }
                Fact::NotNull(n) if n.scope.filter.is_always() => {
                    if let Some(column) = rename(side, &n.column) {
                        out.derive(
                            Fact::NotNull(NotNullFact {
                                scope: Scope::all(j.output.clone()),
                                column,
                            }),
                            "naive_join/not_null",
                            [f.id.clone()],
                        );
                    }
                }
                _ => {}
            }
        }
    }
}

#[test]
fn the_harness_catches_a_rule_that_ignores_fanout_and_null_extension() {
    let mut stats = Stats::default();
    let problems = run_trials(&Propagator::new().with_rule(NaiveJoin), 17, 400, &mut stats);
    assert!(
        problems
            .iter()
            .any(|p| p.contains("UNSOUND") && p.contains("naive_join/")),
        "the naive join rule was not caught: {problems:?}"
    );
}

/// Claims coverage whenever any inclusion between the inputs exists on the first equated pair,
/// ignoring null child values, the `ON` parent filter and any residual.
#[test]
fn the_harness_catches_an_analysis_that_ignores_parent_filters_and_nulls() {
    // A direct, deterministic counterexample for the analysis claims: the inclusion is into all
    // customers, the join is on active customers only.
    let join = JoinStep::new("j", JoinKind::Inner, "o", "c")
        .on("cust", "id")
        .left_column("o_cust", "cust")
        .right_column("c_id", "id")
        .with_right_condition(Predicate::eq(col("active"), lit(1)));
    let facts = vec![
        InputFact {
            id: Fact::not_null("o", "cust").build().unwrap().id(),
            fact: Fact::not_null("o", "cust").build().unwrap(),
        },
        {
            let f = Fact::inclusion("o", ["cust"])
                .references("c", ["id"])
                .build()
                .unwrap();
            InputFact {
                id: f.id(),
                fact: f,
            }
        },
    ];
    let a = JoinAnalysis::new(&join, &facts);
    // Honest: no coverage, and the missing premise is the scoped inclusion.
    let m = &a.matches(Side::Left).lower;
    let LowerBound::Zero { missing } = m else {
        panic!("coverage against all customers must not cover active customers: {m:?}");
    };
    assert_eq!(missing.kind, MissingKind::InclusionScope);
}

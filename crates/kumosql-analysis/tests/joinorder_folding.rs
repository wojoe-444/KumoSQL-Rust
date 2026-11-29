//! Lookup folding, stored rows for frequent unique keys, predicates under SQL's three-valued
//! logic, and the planner: the behaviours of the Python `kumosql.joinorder` test-suite, run
//! offline on the pure-Rust evaluator instead of DuckDB.

#![allow(clippy::type_complexity)]

use std::collections::{BTreeMap, BTreeSet, HashMap};

use kumosql_analysis::joinorder::*;
use kumosql_eval::{evaluate, Database, EvalOptions, Table, Value};

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn unit(&mut self) -> f64 {
        (self.next() % 1_000_000) as f64 / 1_000_000.0
    }
}

fn int(i: i64) -> Scalar {
    Scalar::Int(i)
}

fn text(s: &str) -> Scalar {
    Scalar::Str(s.to_string())
}

fn names(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn pair(a: (&str, &str), b: (&str, &str)) -> ((String, String), (String, String)) {
    (
        (a.0.to_string(), a.1.to_string()),
        (b.0.to_string(), b.1.to_string()),
    )
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

/// The evaluator's database holding the same rows as `tables`.
fn database(tables: &BTreeMap<String, TableData>) -> Database {
    let mut db = Database::new();
    for (name, (columns, rows)) in tables {
        let types: Vec<(String, kumosql_eval::EvalType)> = columns
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let t = rows
                    .iter()
                    .find_map(|r| r[i].eval_type())
                    .expect("a non-null value per column");
                (c.clone(), t)
            })
            .collect();
        let values = rows
            .iter()
            .map(|r| r.iter().map(Scalar::to_value).collect())
            .collect();
        db.add(name, Table::new(types, values));
    }
    db
}

fn count(db: &Database, sql: &str) -> f64 {
    let result = evaluate(sql, db, &EvalOptions::default()).expect(sql);
    match &result.rows[0][0] {
        Value::Int64(i) => *i as f64,
        other => panic!("not a count: {other:?}"),
    }
}

/// Statistics that store every row, for the oracle below.
fn full_stats(
    tables: &BTreeMap<String, TableData>,
    joins: &[((String, String), (String, String))],
) -> Statistics {
    collect_statistics_with(
        tables,
        joins,
        &CollectOptions {
            sample_rows: 1_000_000,
            ..CollectOptions::default()
        },
    )
}

/// The true size of a sub-join: the filters run on every row, then an independent hash join.
fn exact_count(q: &JoinQuery, full: &Statistics, subset: &BTreeSet<String>) -> f64 {
    let col = |a: &str, c: &str| full.tables[&q.tables[a]].column(c).expect("column");
    let rows: BTreeMap<String, Vec<&Vec<Scalar>>> = subset
        .iter()
        .map(|a| {
            let ts = &full.tables[&q.tables[a]];
            let pass = passing_rows(ts, a, &q.filters[a]);
            let kept = ts
                .sample
                .iter()
                .enumerate()
                .filter(|(i, _)| pass.as_ref().map_or(true, |p| p[*i]))
                .map(|(_, r)| r)
                .collect();
            (a.clone(), kept)
        })
        .collect();
    let mut order: Vec<String> = vec![subset.iter().next().expect("a relation").clone()];
    while order.len() < subset.len() {
        let next = subset
            .iter()
            .find(|a| !order.contains(a) && order.iter().any(|o| q.neighbours(o).contains(*a)))
            .expect("connected")
            .clone();
        order.push(next);
    }
    let mut tuples: Vec<Vec<&Vec<Scalar>>> = rows[&order[0]].iter().map(|r| vec![*r]).collect();
    for k in 1..order.len() {
        let a = &order[k];
        // (position of the earlier relation, its column, our column) for each edge back
        let mut conns: Vec<(usize, usize, usize)> = Vec::new();
        for e in q.edges_within(subset) {
            let (mine, theirs, their_col, my_col) = if e.left == *a {
                (&e.right, &e.right, &e.right_col, &e.left_col)
            } else if e.right == *a {
                (&e.left, &e.left, &e.left_col, &e.right_col)
            } else {
                continue;
            };
            if let Some(p) = order[..k].iter().position(|o| o == mine) {
                conns.push((p, col(theirs, their_col), col(a, my_col)));
            }
        }
        let (p0, c0, a0) = conns[0];
        let mut index: HashMap<String, Vec<&Vec<Scalar>>> = HashMap::new();
        for r in &rows[a] {
            if !r[a0].is_null() {
                index.entry(r[a0].key()).or_default().push(*r);
            }
        }
        let mut next = Vec::new();
        for t in &tuples {
            let v = &t[p0][c0];
            if v.is_null() {
                continue;
            }
            for r in index.get(&v.key()).into_iter().flatten() {
                let all = conns[1..]
                    .iter()
                    .all(|(p, ec, ac)| !t[*p][*ec].is_null() && t[*p][*ec].key() == r[*ac].key());
                if all {
                    let mut joined = t.clone();
                    joined.push(*r);
                    next.push(joined);
                }
            }
        }
        tuples = next;
    }
    tuples.len() as f64
}

// ------------------------------------------------------------------ lookup folding

/// "Movies made by one company": the company filter must move the estimate of a join it is not
/// part of. The Python suite's own scenario.
fn company_data() -> BTreeMap<String, TableData> {
    let company: Vec<Vec<Scalar>> = (0..50)
        .map(|i| vec![int(i), text(if i == 0 { "big" } else { "other" })])
        .collect();
    let movie_company: Vec<Vec<Scalar>> = (0..2000)
        .map(|m| vec![int(m), int(if m < 100 { 0 } else { 1 + m % 49 })])
        .collect();
    let mut links = Vec::new();
    for m in 0..2000 {
        // the big company's movies are linked many times, the others rarely
        let n = if m < 100 {
            20
        } else if m % 10 == 0 {
            1
        } else {
            0
        };
        for j in 0..n {
            links.push(vec![int(m), int(j)]);
        }
    }
    BTreeMap::from([
        ("company".into(), (names(&["id", "name"]), company)),
        (
            "movie_company".into(),
            (names(&["movie_id", "company_id"]), movie_company),
        ),
        ("movie_link".into(), (names(&["movie_id", "other"]), links)),
    ])
}

const COMPANY_SQL: &str = "SELECT COUNT(*) FROM company AS c, movie_company AS mc, movie_link AS ml WHERE c.id = mc.company_id AND mc.movie_id = ml.movie_id AND c.name = 'big'";

#[test]
fn lookup_filters_fold_into_the_table_they_describe() {
    let tables = company_data();
    let joins = [
        pair(("movie_company", "company_id"), ("company", "id")),
        pair(("movie_company", "movie_id"), ("movie_link", "movie_id")),
    ];
    let q = parse_join_query(COMPANY_SQL).unwrap();
    let all = set(&["c", "mc", "ml"]);
    let truth = exact_count(&q, &full_stats(&tables, &joins), &all);
    assert_eq!(truth, 2000.0);
    let stats = collect_statistics_with(
        &tables,
        &joins,
        &CollectOptions {
            sample_rows: 10_000,
            heavy_bins: 0,
            range_bins: 20,
            ..CollectOptions::default()
        },
    );
    let folded = FactorEstimator::new(&stats).estimate(&q, &all);
    let plain = FactorEstimator::with_options(&stats, 4.0, false).estimate(&q, &all);
    assert!((folded / truth - 1.0).abs() < 0.2, "folded {folded}");
    // without folding, independence underestimates
    assert!(plain < truth / 3.0, "plain {plain}");
}

/// kind_type folds into title, which then folds into movie_companies: a filter crosses two
/// joins, which one level of folding cannot do.
fn chain_data() -> BTreeMap<String, TableData> {
    let kinds = ["movie", "tv", "video"];
    let kind_type: Vec<Vec<Scalar>> = kinds
        .iter()
        .enumerate()
        .map(|(i, k)| vec![int(i as i64), text(k)])
        .collect();
    let title: Vec<Vec<Scalar>> = (0..3000)
        .map(|id| vec![int(id), int(if id < 300 { 0 } else { 1 + id % 2 })])
        .collect();
    let mut mc = Vec::new();
    for id in 0..3000 {
        // movies have many companies, everything else almost none
        let n = if id < 300 {
            10
        } else if id % 11 == 0 {
            1
        } else {
            0
        };
        for j in 0..n {
            mc.push(vec![int(id), int(j)]);
        }
    }
    BTreeMap::from([
        ("kind_type".into(), (names(&["id", "kind"]), kind_type)),
        ("title".into(), (names(&["id", "kind_id"]), title)),
        (
            "movie_companies".into(),
            (names(&["movie_id", "company_id"]), mc),
        ),
    ])
}

const CHAIN_SQL: &str = "SELECT COUNT(*) FROM kind_type AS kt, title AS t, movie_companies AS mc WHERE kt.id = t.kind_id AND t.id = mc.movie_id AND kt.kind = 'movie'";

#[test]
fn folding_repeats_so_a_filter_crosses_two_joins() {
    let tables = chain_data();
    let joins = [
        pair(("title", "kind_id"), ("kind_type", "id")),
        pair(("title", "id"), ("movie_companies", "movie_id")),
    ];
    let q = parse_join_query(CHAIN_SQL).unwrap();
    let all = set(&["kt", "t", "mc"]);
    let truth = exact_count(&q, &full_stats(&tables, &joins), &all);
    assert_eq!(truth, 3000.0);
    let stats = collect_statistics_with(
        &tables,
        &joins,
        &CollectOptions {
            sample_rows: 10_000,
            heavy_bins: 0,
            range_bins: 20,
            ..CollectOptions::default()
        },
    );
    let folded = FactorEstimator::new(&stats).estimate(&q, &all);
    let plain = FactorEstimator::with_options(&stats, 4.0, false).estimate(&q, &all);
    assert!((folded / truth - 1.0).abs() < 0.2, "folded {folded}");
    assert!(plain < truth / 2.0, "plain {plain}");
    // the two-way sub-join carries the filter too: 300 'movie' titles
    let two = FactorEstimator::new(&stats).estimate(&q, &set(&["kt", "t"]));
    assert!((two / 300.0 - 1.0).abs() < 0.1, "{two}");
}

#[test]
fn a_lookup_that_is_not_unique_is_not_folded() {
    // `ml.movie_id` is not unique, so nothing folds and fold on/off agree.
    let tables = company_data();
    let stats = collect_statistics_with(
        &tables,
        &[pair(
            ("movie_company", "movie_id"),
            ("movie_link", "movie_id"),
        )],
        &CollectOptions {
            sample_rows: 10_000,
            ..CollectOptions::default()
        },
    );
    let q = parse_join_query(
        "SELECT COUNT(*) FROM movie_company AS mc, movie_link AS ml WHERE mc.movie_id = ml.movie_id AND ml.other < 5",
    )
    .unwrap();
    let both = set(&["mc", "ml"]);
    let on = FactorEstimator::new(&stats).estimate(&q, &both);
    let off = FactorEstimator::with_options(&stats, 4.0, false).estimate(&q, &both);
    assert!((on - off).abs() < 1e-9, "{on} {off}");
}

// ------------------------------------------------------------------ stored frequent keys

fn skewed_data() -> BTreeMap<String, TableData> {
    let mut rng = Lcg(7);
    let users: Vec<Vec<Scalar>> = (0..300)
        .map(|i| vec![int(i), int(rng.below(41) as i64)])
        .collect();
    // skewed ownership: user 0 owns many posts
    let posts: Vec<Vec<Scalar>> = (0..1200)
        .map(|i| {
            let owner = if i % 4 == 0 { 0 } else { rng.below(300) as i64 };
            vec![
                int(i),
                int(owner),
                text(["ab", "ba", "aa"][rng.below(3) as usize]),
            ]
        })
        .collect();
    BTreeMap::from([
        ("users".into(), (names(&["id", "rep"]), users)),
        ("posts".into(), (names(&["id", "owner", "title"]), posts)),
    ])
}

fn skewed_stats(tables: &BTreeMap<String, TableData>) -> Statistics {
    collect_statistics_with(
        tables,
        &[pair(("posts", "owner"), ("users", "id"))],
        &CollectOptions {
            sample_rows: 100,
            heavy_bins: 3,
            range_bins: 10,
            ..CollectOptions::default()
        },
    )
}

#[test]
fn rows_with_a_frequent_unique_key_are_stored_in_full() {
    let tables = skewed_data();
    let stats = skewed_stats(&tables);
    let users = &stats.tables["users"];
    assert_eq!(users.pinned, 3);
    assert_eq!(users.sample.len(), 3 + 100);
    // user 0 owns a quarter of the posts, so it is one of the frequent keys
    let id = users.column("id").unwrap();
    let pinned_ids: Vec<&Scalar> = users.sample[..users.pinned]
        .iter()
        .map(|r| &r[id])
        .collect();
    assert!(pinned_ids.contains(&&int(0)), "{pinned_ids:?}");
    assert!((users.weight - (300.0 - 3.0) / 100.0).abs() < 1e-9);
    assert!(!users.exact());
    // the bins of the frequent keys are exact, and every stored row has a bin
    let ks = &users.keys["id"];
    assert_eq!(ks.exact_bins.len(), 3);
    assert!(ks.sample_bins.iter().all(Option::is_some));
    // `posts.owner` is not unique: nothing is pinned there, and it is only sampled
    let posts = &stats.tables["posts"];
    assert_eq!(posts.pinned, 0);
    assert_eq!(posts.sample.len(), 100);
    assert!((posts.weight - 12.0).abs() < 1e-9);
    assert!(posts.keys["owner"].exact_bins.is_empty());
    // a table that fits in the sample is stored whole and nothing is pinned
    let small = collect_statistics_with(
        &tables,
        &[pair(("posts", "owner"), ("users", "id"))],
        &CollectOptions {
            sample_rows: 500,
            heavy_bins: 3,
            range_bins: 10,
            ..CollectOptions::default()
        },
    );
    assert_eq!(small.tables["users"].pinned, 0);
    assert!(small.tables["users"].exact());
}

#[test]
fn a_filter_on_a_very_active_user_is_estimated_from_the_stored_row() {
    let tables = skewed_data();
    let sql = "SELECT COUNT(*) FROM users AS u, posts AS p WHERE p.owner = u.id AND u.id = 0";
    let q = parse_join_query(sql).unwrap();
    let joins = [pair(("posts", "owner"), ("users", "id"))];
    let truth = exact_count(&q, &full_stats(&tables, &joins), &set(&["u", "p"]));
    assert!(truth >= 300.0);
    let stats = skewed_stats(&tables);
    let est = FactorEstimator::new(&stats).estimate(&q, &set(&["u", "p"]));
    assert!((est / truth - 1.0).abs() < 0.25, "est {est} vs {truth}");
}

// ------------------------------------------------------------------ predicates

#[test]
fn predicates_follow_sql_three_valued_logic() {
    let rows: Vec<Vec<Scalar>> = vec![
        vec![int(1), text("zxy"), int(0), int(4), text("yes")],
        vec![int(3), text("zxy"), int(0), int(4), text("yes")], // a not in (1, 2)
        vec![int(1), text("zx"), int(0), int(4), text("yes")],  // b does not match
        vec![int(1), text("zxy"), Scalar::Null, int(4), text("yes")], // c IS NULL
        vec![int(1), text("zxy"), int(0), int(4), Scalar::Null], // e <> 'no' is unknown
    ];
    let tables = BTreeMap::from([("t".to_string(), (names(&["a", "b", "c", "d", "e"]), rows))]);
    let stats = collect_statistics_with(&tables, &[], &CollectOptions::default());
    let q = parse_join_query(
        "SELECT * FROM t WHERE t.a IN (1, 2) AND t.b LIKE '%x_' AND NOT t.c IS NULL AND t.d BETWEEN 3 AND 5 AND t.e <> 'no'",
    )
    .unwrap();
    let passed = passing_rows(&stats.tables["t"], "t", &q.filters["t"]).unwrap();
    assert_eq!(passed, vec![true, false, false, false, false]);

    // OR and NOT keep UNKNOWN apart from FALSE
    let rows: Vec<Vec<Scalar>> = vec![
        vec![int(1), Scalar::Null],
        vec![int(2), Scalar::Null],
        vec![int(2), int(5)],
        vec![Scalar::Null, int(5)],
    ];
    let tables = BTreeMap::from([("t".to_string(), (names(&["a", "c"]), rows))]);
    let stats = collect_statistics_with(&tables, &[], &CollectOptions::default());
    let or = parse_join_query("SELECT * FROM t WHERE t.a = 1 OR t.c > 0").unwrap();
    assert_eq!(
        passing_rows(&stats.tables["t"], "t", &or.filters["t"]).unwrap(),
        vec![true, false, true, true]
    );
    let not = parse_join_query("SELECT * FROM t WHERE NOT (t.a = 1)").unwrap();
    assert_eq!(
        passing_rows(&stats.tables["t"], "t", &not.filters["t"]).unwrap(),
        vec![false, true, true, false]
    );
    // a filter the evaluator cannot run is not guessed at
    let odd = parse_join_query("SELECT * FROM t WHERE t.a = NO_SUCH_FUNCTION(1)").unwrap();
    assert!(passing_rows(&stats.tables["t"], "t", &odd.filters["t"]).is_none());
}

#[test]
fn no_sampled_row_passing_gives_half_a_sampled_row_not_zero() {
    let tables = skewed_data();
    // sampled (not exact) posts, and a filter nothing matches
    let stats = collect_statistics_with(
        &tables,
        &[pair(("posts", "owner"), ("users", "id"))],
        &CollectOptions {
            sample_rows: 100,
            heavy_bins: 0,
            range_bins: 10,
            ..CollectOptions::default()
        },
    );
    let q = parse_join_query("SELECT COUNT(*) FROM posts AS p WHERE p.title = 'zz'").unwrap();
    let est = FactorEstimator::new(&stats).estimate(&q, &set(&["p"]));
    // half a sampled row: 0.5 * (1200 / 100) = 6, at most
    assert!(est > 0.0 && est <= 6.0 + 1e-9, "{est}");
}

// ------------------------------------------------------------------ the planner

const SIX: &str = "SELECT 1 FROM a, b, c, d, e, f WHERE a.x = b.x AND b.y = c.y AND c.z = d.z AND b.w = e.w AND e.v = f.v AND a.u = e.u";

fn brute_cost(
    q: &JoinQuery,
    card: &mut dyn FnMut(&BTreeSet<String>) -> f64,
    subset: &BTreeSet<String>,
) -> f64 {
    if subset.len() == 1 {
        return 0.0;
    }
    let items: Vec<String> = subset.iter().cloned().collect();
    let mut best: Option<f64> = None;
    for mask in 1..(1usize << items.len()) - 1 {
        let left: BTreeSet<String> = (0..items.len())
            .filter(|i| mask >> i & 1 == 1)
            .map(|i| items[i].clone())
            .collect();
        let right: BTreeSet<String> = subset.difference(&left).cloned().collect();
        if !left.contains(&items[0])
            || !q.is_connected(&left)
            || !q.is_connected(&right)
            || q.edges_between(&left, &right).is_empty()
        {
            continue;
        }
        let cost = brute_cost(q, card, &left) + brute_cost(q, card, &right) + card(subset);
        best = Some(best.map_or(cost, |b| b.min(cost)));
    }
    best.expect("a connected subset splits")
}

#[test]
fn dpccp_finds_the_cheapest_bushy_tree() {
    let q = parse_join_query(SIX).unwrap();
    let all: BTreeSet<String> = q.tables.keys().cloned().collect();
    let mut rng = Lcg(3);
    for _ in 0..20 {
        let weights: BTreeMap<String, f64> =
            q.tables.keys().map(|a| (a.clone(), rng.unit())).collect();
        let mut noise: HashMap<Vec<String>, f64> = HashMap::new();
        let mut card = |s: &BTreeSet<String>| {
            let key: Vec<String> = s.iter().cloned().collect();
            *noise
                .entry(key)
                .or_insert_with(|| rng.unit() * 100.0 * s.iter().map(|a| weights[a]).sum::<f64>())
        };
        let plan = optimize(&q, &mut card, "cout").unwrap();
        let brute = brute_cost(&q, &mut card, &all);
        assert!(
            (plan.cost - brute).abs() < 1e-6 * brute.max(1.0),
            "{} vs {brute}",
            plan.cost
        );
        let replay = plan_cost(&plan, &mut card, "cout");
        assert!((replay - plan.cost).abs() < 1e-6 * brute.max(1.0));
        assert_eq!(greedy(&q, &mut card, "cout").unwrap().aliases, all);
    }
}

const STAR: &str = "SELECT COUNT(*) FROM users AS u, posts AS p, comments AS c, votes AS v WHERE p.owner = u.id AND c.user_id = u.id AND v.post_id = p.id AND u.rep > 10 AND c.score = 0 AND p.title LIKE 'a%'";

fn star_data(
    n_users: i64,
    n_posts: i64,
    n_comments: i64,
    n_votes: i64,
) -> BTreeMap<String, TableData> {
    let mut rng = Lcg(11);
    let users: Vec<Vec<Scalar>> = (0..n_users)
        .map(|i| vec![int(i), int(rng.below(41) as i64)])
        .collect();
    let posts: Vec<Vec<Scalar>> = (0..1200)
        .map(|i| {
            let owner = if i % 4 == 0 { 0 } else { rng.below(300) as i64 };
            vec![
                int(i),
                int(owner),
                text(["ab", "ba", "aa"][rng.below(3) as usize]),
            ]
        })
        .collect();
    let comments: Vec<Vec<Scalar>> = (0..n_comments)
        .map(|i| {
            vec![
                int(i),
                int(rng.below(n_users as u64) as i64),
                int(rng.below(3) as i64),
            ]
        })
        .collect();
    let votes: Vec<Vec<Scalar>> = (0..n_votes)
        .map(|i| vec![int(i), int(rng.below(n_posts as u64) as i64)])
        .collect();
    BTreeMap::from([
        ("users".into(), (names(&["id", "rep"]), users)),
        ("posts".into(), (names(&["id", "owner", "title"]), posts)),
        (
            "comments".into(),
            (names(&["id", "user_id", "score"]), comments),
        ),
        ("votes".into(), (names(&["id", "post_id"]), votes)),
    ])
}

fn star_joins() -> Vec<((String, String), (String, String))> {
    vec![
        pair(("posts", "owner"), ("users", "id")),
        pair(("comments", "user_id"), ("users", "id")),
        pair(("votes", "post_id"), ("posts", "id")),
    ]
}

#[test]
fn a_forced_plan_gives_the_same_answer() {
    let tables = star_data(40, 120, 150, 200);
    let db = database(&tables);
    let q = parse_join_query(STAR).unwrap();
    let all = set(&["u", "p", "c", "v"]);
    let expected = exact_count(&q, &full_stats(&tables, &star_joins()), &all);
    assert!(expected > 0.0);
    // any order is the same answer: the optimiser's, and a bushy tree forced by the sizes
    let plan = optimize(&q, &mut |s| s.len() as f64, "cout").unwrap();
    assert_eq!(count(&db, &to_sql(&q, &plan)), expected);
    let mut bushy_card = |s: &BTreeSet<String>| {
        let cheap = [set(&["c", "u"]), set(&["p", "v"])];
        if s.len() == 1 || cheap.iter().any(|c| c == s) {
            1.0
        } else {
            1000.0 * s.len() as f64
        }
    };
    let bushy = optimize(&q, &mut bushy_card, "cout").unwrap();
    let (l, r) = (bushy.left.as_ref().unwrap(), bushy.right.as_ref().unwrap());
    assert!(!l.is_leaf() && !r.is_leaf(), "{bushy}");
    let sql = to_sql(&q, &bushy);
    assert!(sql.contains('('), "{sql}");
    assert_eq!(count(&db, &sql), expected, "{sql}");
}

/// Every connected sub-join, as the sets of aliases.
fn connected_subsets(q: &JoinQuery) -> Vec<BTreeSet<String>> {
    let aliases = q.aliases();
    (1..(1usize << aliases.len()))
        .map(|m| {
            (0..aliases.len())
                .filter(|i| m >> i & 1 == 1)
                .map(|i| aliases[i].clone())
                .collect::<BTreeSet<_>>()
        })
        .filter(|s| q.is_connected(s))
        .collect()
}

#[test]
fn estimates_stay_close_to_the_true_sub_join_sizes() {
    let tables = star_data(300, 1200, 2000, 3000);
    let q = parse_join_query(STAR).unwrap();
    let full = full_stats(&tables, &star_joins());
    let stats = collect_statistics_with(
        &tables,
        &star_joins(),
        &CollectOptions {
            sample_rows: 500,
            heavy_bins: 5,
            range_bins: 10,
            ..CollectOptions::default()
        },
    );
    assert_eq!(stats.tables["users"].pinned, 0); // users fit in the sample
    let mut est = FactorEstimator::new(&stats);
    let subsets = connected_subsets(&q);
    assert!(subsets.len() >= 10);
    for s in subsets {
        let truth = exact_count(&q, &full, &s);
        let guess = est.estimate(&q, &s);
        assert!(guess > 0.0, "{s:?}");
        if s.len() == 1 && s.contains("u") {
            assert!((guess - truth).abs() < 1e-9, "whole table stored: exact");
        }
        let q_error = guess.max(1.0) / truth.max(1.0);
        assert!(q_error < 5.0 && q_error > 0.2, "{s:?}: {guess} vs {truth}");
    }
}

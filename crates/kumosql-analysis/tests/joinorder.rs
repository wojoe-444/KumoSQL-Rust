use std::collections::{BTreeMap, BTreeSet};

use kumosql_analysis::joinorder::*;

const SQL: &str = "SELECT t.title FROM title t, movie_companies mc, company c WHERE t.id = mc.movie_id AND mc.company_id = c.id AND c.country = 'us' AND t.year > 2000";

fn data() -> BTreeMap<String, TableData> {
    let int = Scalar::Int;
    let title: Vec<Vec<Scalar>> = (0..100)
        .map(|i| vec![int(i), Scalar::Str(format!("t{i}")), int(1990 + (i % 20))])
        .collect();
    let company: Vec<Vec<Scalar>> = (0..10)
        .map(|i| {
            vec![
                int(i),
                Scalar::Str(if i < 3 { "us".into() } else { "fr".into() }),
            ]
        })
        .collect();
    let mc: Vec<Vec<Scalar>> = (0..300).map(|i| vec![int(i % 100), int(i % 10)]).collect();
    BTreeMap::from([
        (
            "title".to_string(),
            (vec!["id".into(), "title".into(), "year".into()], title),
        ),
        (
            "company".to_string(),
            (vec!["id".into(), "country".into()], company),
        ),
        (
            "movie_companies".to_string(),
            (vec!["movie_id".into(), "company_id".into()], mc),
        ),
    ])
}

fn joins() -> Vec<((String, String), (String, String))> {
    vec![
        (
            ("title".into(), "id".into()),
            ("movie_companies".into(), "movie_id".into()),
        ),
        (
            ("movie_companies".into(), "company_id".into()),
            ("company".into(), "id".into()),
        ),
    ]
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[test]
fn parses_the_join_graph() {
    let q = parse_join_query(SQL).unwrap();
    assert_eq!(q.tables.len(), 3);
    assert_eq!(q.edges.len(), 2);
    assert_eq!(q.filters["c"].len(), 1);
    assert_eq!(q.filters["t"].len(), 1);
    assert!(q.is_connected(&set(&["t", "mc", "c"])));
    assert!(!q.is_connected(&set(&["t", "c"])));
    assert!(parse_join_query("SELECT * FROM (SELECT 1) AS x").is_err());
}

#[test]
fn estimates_are_exact_on_full_statistics_for_single_tables_and_close_for_joins() {
    let stats = collect_statistics(&data(), &joins(), &StatsOptions::default());
    let q = parse_join_query(SQL).unwrap();
    let mut est = FactorEstimator::new(&stats);
    assert!((est.estimate(&q, &set(&["c"])) - 3.0).abs() < 1e-9);
    assert!((est.estimate(&q, &set(&["t"])) - 45.0).abs() < 1e-9);
    // true |mc ⋈ c(us)| = 90
    let two = est.estimate(&q, &set(&["mc", "c"]));
    assert!(two > 45.0 && two < 180.0, "{two}");
    let all = est.estimate(&q, &set(&["t", "mc", "c"]));
    assert!(all > 0.0 && all <= two, "{all}");
}

#[test]
fn statistics_round_trip_through_json() {
    let stats = collect_statistics(&data(), &joins(), &StatsOptions::default());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stats.json");
    stats.save(&path).unwrap();
    let back = Statistics::load(&path).unwrap();
    assert_eq!(back.tables.len(), 3);
    assert_eq!(back.tables["title"].rows, 100);
    assert_eq!(back.domains.len(), stats.domains.len());
    assert!(Statistics::from_json("{nope").is_err());
}

#[test]
fn planner_finds_a_cheap_tree_and_writes_sql() {
    let stats = collect_statistics(&data(), &joins(), &StatsOptions::default());
    let q = parse_join_query(SQL).unwrap();
    let mut est = FactorEstimator::new(&stats);
    let mut card = |s: &BTreeSet<String>| est.estimate(&q, s);
    let plan = optimize(&q, &mut card, "cout").unwrap();
    assert_eq!(plan.aliases.len(), 3);
    assert_eq!(plan.joins().len(), 2);
    let g = greedy(&q, &mut card, "cout").unwrap();
    assert!(plan.cost <= g.cost + 1e-9);
    let cost = plan_cost(&plan, &mut card, "hash");
    assert!(cost > 0.0);
    let sql = to_sql(&q, &plan);
    assert!(sql.contains(" JOIN ") && sql.contains("WHERE"), "{sql}");
    assert!(kumosql_sql::parse_query(&sql).is_ok(), "{sql}");
    let disconnected = parse_join_query("SELECT 1 FROM a, b").unwrap();
    let mut flat = |_: &BTreeSet<String>| 1.0;
    assert!(optimize(&disconnected, &mut flat, "cout").is_err());
}

#[test]
fn view_features_shrink_the_join_work() {
    let stats = collect_statistics(&data(), &joins(), &StatsOptions::default());
    let q = parse_join_query(SQL).unwrap();
    let rows: BTreeMap<String, f64> = stats
        .tables
        .iter()
        .map(|(k, t)| (k.clone(), t.rows as f64))
        .collect();
    let mut est = FactorEstimator::new(&stats);
    let base = query_features(&q, &mut est, &rows).unwrap();
    let group = set(&["mc", "c"]);
    let over = query_over_view_features(&q, &group, &mut est, &rows, 300.0).unwrap();
    assert!(over["join"] <= base["join"], "{base:?} {over:?}");
    assert!(columns_used(&q, "mc").contains("company_id"));
    let view = parse_join_query("SELECT mc.movie_id, c.country FROM movie_companies mc JOIN company c ON mc.company_id = c.id").unwrap();
    let built = build_features(&view, &mut est, &rows).unwrap();
    assert!(built["rows"] > 0.0 && built["write"] >= built["rows"]);
}

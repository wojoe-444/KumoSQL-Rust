//! Statistics files written by the Python `kumosql.joinorder` (DuckDB-collected, baseline
//! KumoSQL 6ab36e9a) load here, and the estimates and plan costs computed from them match the
//! numbers the Python estimator and planner gave for the same files.
//!
//! The fixtures in `tests/data` come from the Python implementation; to regenerate, run its
//! `collect_statistics` on the scenarios named by the `label`s below and record
//! `FactorEstimator.estimate` for every connected sub-join (folding on and off) and
//! `plan_cost(optimize(...))` under both cost models.

#![allow(clippy::type_complexity)]

use std::collections::BTreeSet;
use std::path::PathBuf;

use kumosql_analysis::joinorder::*;
use serde_json::Value as Json;

fn data(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("data")
        .join(name)
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-6 * a.abs().max(b.abs()).max(1.0)
}

#[test]
fn estimates_and_plan_costs_match_the_python_implementation() {
    let records: Json =
        serde_json::from_str(&std::fs::read_to_string(data("python_estimates.json")).unwrap())
            .unwrap();
    let records = records.as_array().unwrap();
    assert_eq!(records.len(), 5);
    let mut checked = 0;
    for record in records {
        let label = record["label"].as_str().unwrap();
        let stats = Statistics::load(&data(record["stats"].as_str().unwrap()))
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        let q = parse_join_query(record["sql"].as_str().unwrap()).unwrap();
        for fold in [true, false] {
            let mut est = FactorEstimator::with_options(&stats, 4.0, fold);
            for item in record["estimates"].as_array().unwrap() {
                if item["fold"].as_bool().unwrap() != fold {
                    continue;
                }
                let subset: BTreeSet<String> = item["subset"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|s| s.as_str().unwrap().to_string())
                    .collect();
                let want = item["estimate"].as_f64().unwrap();
                let got = est.estimate(&q, &subset);
                assert!(
                    close(got, want),
                    "{label} fold={fold} {subset:?}: rust {got} python {want}"
                );
                checked += 1;
            }
            for model in ["cout", "hash"] {
                let key = format!("{}_{model}", if fold { "fold" } else { "plain" });
                let want = record["plans"][&key].as_f64().unwrap();
                let mut card = |s: &BTreeSet<String>| est.estimate(&q, s);
                let plan = optimize(&q, &mut card, model).unwrap();
                let got = plan_cost(&plan, &mut card, model);
                assert!(close(got, want), "{label} {key}: rust {got} python {want}");
                assert!(
                    close(plan.cost, want),
                    "{label} {key}: plan.cost {}",
                    plan.cost
                );
            }
        }
    }
    assert!(checked >= 40, "{checked} estimates compared");
}

#[test]
fn the_python_files_carry_what_the_scenarios_built() {
    let sampled = Statistics::load(&data("python_stats_sampled.json.gz")).unwrap();
    let users = &sampled.tables["users"];
    // Python stored the four most frequent user ids in full, and sampled the other 296
    assert_eq!((users.rows, users.pinned, users.sample.len()), (300, 4, 64));
    assert!((users.weight - (300.0 - 4.0) / 60.0).abs() < 1e-9);
    assert_eq!(users.keys["id"].exact_bins.len(), 4);
    let id = users.column("id").unwrap();
    assert!(users.sample[..4].iter().any(|r| r[id] == Scalar::Int(0)));
    let posts = &sampled.tables["posts"];
    // `posts.id` is a unique key too (votes join it), so its frequent ids are stored as well
    assert_eq!((posts.pinned, posts.sample.len()), (4, 64));
    let lookup = Statistics::load(&data("python_stats_lookup.json.gz")).unwrap();
    assert!(lookup.tables["company"].exact());
    assert_eq!(lookup.domains["company.id"].binning, Binning::Range);
}

// ------------------------------------------------------------------ collection parity

fn int(i: i64) -> Scalar {
    Scalar::Int(i)
}

fn pair(a: (&str, &str), b: (&str, &str)) -> ((String, String), (String, String)) {
    (
        (a.0.to_string(), a.1.to_string()),
        (b.0.to_string(), b.1.to_string()),
    )
}

fn table(columns: &[&str], rows: Vec<Vec<Scalar>>) -> TableData {
    (columns.iter().map(|c| c.to_string()).collect(), rows)
}

fn assert_same(collected: &Statistics, from_python: &Statistics) {
    assert_eq!(collected.domains, from_python.domains);
    assert_eq!(
        collected.tables.keys().collect::<Vec<_>>(),
        from_python.tables.keys().collect::<Vec<_>>()
    );
    for (name, theirs) in &from_python.tables {
        let ours = &collected.tables[name];
        assert_eq!(ours.rows, theirs.rows, "{name} rows");
        assert_eq!(ours.columns, theirs.columns, "{name} columns");
        assert_eq!(ours.pinned, theirs.pinned, "{name} pinned");
        assert_eq!(ours.weight, theirs.weight, "{name} weight");
        assert_eq!(ours.sample, theirs.sample, "{name} sample");
        assert_eq!(ours.keys, theirs.keys, "{name} keys");
    }
    assert_eq!(collected, from_python);
}

#[test]
fn collecting_the_lookup_scenario_gives_what_python_collected() {
    let company = (0..30)
        .map(|i| {
            vec![
                int(i),
                Scalar::Str(if i == 0 { "big" } else { "other" }.into()),
            ]
        })
        .collect();
    let movie_company = (0..600)
        .map(|m| vec![int(m), int(if m < 60 { 0 } else { 1 + m % 29 })])
        .collect();
    let mut links = Vec::new();
    for m in 0..600 {
        let n = if m < 60 {
            8
        } else if m % 10 == 0 {
            1
        } else {
            0
        };
        links.extend((0..n).map(|j| vec![int(m), int(j)]));
    }
    let tables = [
        ("company".to_string(), table(&["id", "name"], company)),
        (
            "movie_company".to_string(),
            table(&["movie_id", "company_id"], movie_company),
        ),
        (
            "movie_link".to_string(),
            table(&["movie_id", "other"], links),
        ),
    ]
    .into_iter()
    .collect();
    let collected = collect_statistics_with(
        &tables,
        &[
            pair(("movie_company", "company_id"), ("company", "id")),
            pair(("movie_company", "movie_id"), ("movie_link", "movie_id")),
        ],
        &CollectOptions {
            sample_rows: 10_000,
            heavy_bins: 0,
            range_bins: 8,
            ..CollectOptions::default()
        },
    );
    assert_same(
        &collected,
        &Statistics::load(&data("python_stats_lookup.json.gz")).unwrap(),
    );
}

#[test]
fn collecting_the_chain_scenario_gives_what_python_collected() {
    let kind_type = vec![
        vec![int(0), Scalar::Str("movie".into())],
        vec![int(1), Scalar::Str("tv".into())],
        vec![int(2), Scalar::Str("video".into())],
    ];
    let title = (0..600)
        .map(|i| {
            vec![
                int(i),
                int(if i < 60 { 0 } else { 1 + i % 2 }),
                int(1990 + i % 30),
            ]
        })
        .collect();
    let mut mc = Vec::new();
    for i in 0..600 {
        let n = if i < 60 {
            5
        } else if i % 11 == 0 {
            1
        } else {
            0
        };
        mc.extend((0..n).map(|j| vec![int(i), int(j)]));
    }
    let tables = [
        ("kind_type".to_string(), table(&["id", "kind"], kind_type)),
        (
            "title".to_string(),
            table(&["id", "kind_id", "year"], title),
        ),
        (
            "movie_companies".to_string(),
            table(&["movie_id", "company_id"], mc),
        ),
    ]
    .into_iter()
    .collect();
    let collected = collect_statistics_with(
        &tables,
        &[
            pair(("title", "kind_id"), ("kind_type", "id")),
            pair(("title", "id"), ("movie_companies", "movie_id")),
        ],
        &CollectOptions {
            sample_rows: 10_000,
            heavy_bins: 0,
            range_bins: 8,
            ..CollectOptions::default()
        },
    );
    assert_same(
        &collected,
        &Statistics::load(&data("python_stats_chain.json.gz")).unwrap(),
    );
}

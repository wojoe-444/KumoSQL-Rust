//! The prover canary of the Python reference (`tests/fixtures/prover_canary.json`, copied unchanged): about a dozen
//! real pairs per benchmark family (TPC-H, Calcite, TPC-C, Spark) that the SQLSolver suites prove, and the pairs those
//! suites must never prove.
//!
//! Unknown is always allowed; wrong never is. So the canary asserts that
//!
//! * no must-not-prove pair is proven, in either direction (an unsound proof);
//! * no pair the suites prove is refuted (an unsound counterexample);
//! * every pair this prover proves today is still proven (the floor below), so a regression shows up here.
//!
//! The pairs are written for MySQL, Spark and Calcite. The prover reads BigQuery; with `extended_syntax` it also reads
//! the Spark/Calcite constructs that desugar to BigQuery (`LEFT SEMI/ANTI JOIN`, `VALUES` tables, `SUBSTRING ... FROM
//! ... FOR`), so every pair is run in both modes. For Calcite 14 the proof floor uses the GoogleSQL spelling
//! `EXCEPT DISTINCT` after checking the original syntax is rejected. Pairs relying on MySQL semantics (decimal `/` and
//! literal arithmetic, `DATE(...) + INTERVAL '3' MONTH`, a literal GROUP BY ordinal) are not equivalent in BigQuery
//! or not valid there, and stay Unknown with the reasons printed by the run.

use std::collections::BTreeMap;

use kumosql_prover::{
    prove_equivalent, EquivalenceStatus, ProveOptions, ProverSchema, TableSchema,
};
use serde_json::Value;

/// The pairs (family, index) this prover proves reading BigQuery only; anything else in the `proven` lists is
/// Unknown there.
const PROVEN_FLOOR: &[(&str, &[u64])] = &[
    ("calcite", &[0, 4, 5, 6, 7, 10, 14]),
    ("spark", &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]),
    ("tpcc", &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]),
    ("tpch", &[2, 12]),
];

/// The same with `extended_syntax`.
const PROVEN_FLOOR_EXTENDED: &[(&str, &[u64])] = &[
    ("calcite", &[0, 2, 3, 4, 5, 6, 7, 10, 11, 13, 14, 15]),
    ("spark", &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]),
    ("tpcc", &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]),
    ("tpch", &[2, 12, 19]),
];

fn canary() -> Value {
    serde_json::from_str(include_str!("fixtures/prover_canary.json")).unwrap()
}

/// The fixture's name for a table and every other case-spelling of it in the family's pairs.
fn spellings(family: &Value, table: &str) -> Vec<String> {
    let word = regex::Regex::new(&format!(r"(?i)\b{}\b", regex::escape(table))).unwrap();
    let mut out = vec![table.to_string()];
    for list in ["proven", "must_not_prove"] {
        for case in pairs(family, list) {
            for side in ["left", "right"] {
                for found in word.find_iter(case[side].as_str().unwrap()) {
                    if !out.iter().any(|s| s == found.as_str()) {
                        out.push(found.as_str().to_string());
                    }
                }
            }
        }
    }
    out
}

/// The family's tables as declared facts: columns with their types, NOT NULL columns, the primary key and every
/// unique key (as the reference passes them).
fn options(family: &Value, extended: bool) -> ProveOptions {
    let mut schema = ProverSchema::new();
    for (name, table) in family["tables"].as_object().unwrap() {
        let columns: Vec<(&str, &str, bool)> = table["columns"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c[0].as_str().unwrap(),
                    c[1].as_str().unwrap(),
                    c[2].as_bool().unwrap(),
                )
            })
            .collect();
        let mut t = TableSchema::new(columns.iter().map(|c| c.0))
            .with_types(columns.iter().map(|c| (c.0, c.1)))
            .with_not_null(columns.iter().filter(|c| c.2).map(|c| c.0));
        let primary: Vec<&str> = table["primary_key"]
            .as_array()
            .map(|k| k.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if !primary.is_empty() {
            t = t.with_unique_key(primary);
        }
        for key in table["unique"].as_array().unwrap() {
            t = t.with_unique_key(key.as_array().unwrap().iter().filter_map(Value::as_str));
        }
        // The suites' table names are case-insensitive (MySQL, Spark, Calcite: `DEPT` is `dept`).
        // BigQuery's are not, and the prover keeps a table's facts to the spelling they were
        // declared for. So the fixture's facts are declared once per spelling its pairs use.
        for spelling in spellings(family, name) {
            schema.add_table(&spelling, t.clone());
        }
    }
    let mut options = ProveOptions::default().with_schema(schema);
    // the suites compare result bags, not output column names
    options.compare_names = false;
    options.extended_syntax = extended;
    options
}

fn pairs<'a>(family: &'a Value, list: &str) -> Vec<&'a Value> {
    family[list]
        .as_array()
        .map(|a| a.iter().collect())
        .unwrap_or_default()
}

#[test]
fn the_canary_is_the_pinned_one() {
    let data = canary();
    let families = data["families"].as_object().unwrap();
    let sizes: BTreeMap<&str, (usize, usize)> = families
        .iter()
        .map(|(name, f)| {
            (
                name.as_str(),
                (pairs(f, "proven").len(), pairs(f, "must_not_prove").len()),
            )
        })
        .collect();
    assert_eq!(
        sizes,
        BTreeMap::from([
            ("calcite", (14, 0)),
            ("spark", (14, 4)),
            ("tpcc", (14, 0)),
            ("tpch", (7, 0))
        ])
    );
}

/// Every family under both syntax settings.
fn modes(data: &Value) -> Vec<(&String, &Value, bool)> {
    let mut out = Vec::new();
    for extended in [false, true] {
        for (name, family) in data["families"].as_object().unwrap() {
            out.push((name, family, extended));
        }
    }
    out
}

#[test]
fn a_pair_that_must_stay_unproven_is_never_proven() {
    let data = canary();
    let mut checked = 0;
    for (name, family, extended) in modes(&data) {
        let options = options(family, extended);
        for case in pairs(family, "must_not_prove") {
            let (left, right) = (
                case["left"].as_str().unwrap(),
                case["right"].as_str().unwrap(),
            );
            for (a, b) in [(left, right), (right, left)] {
                let result = prove_equivalent(a, b, &options);
                assert_ne!(
                    result.status,
                    EquivalenceStatus::Proven,
                    "{name} pair {} was proved (extended syntax: {extended}): {}\n{result:#?}",
                    case["index"],
                    case["reason"]
                );
            }
            checked += 1;
        }
    }
    assert_eq!(checked, 8);
}

#[test]
fn the_pairs_the_suites_prove_are_proven_or_unknown_never_refuted() {
    run_proven(false, PROVEN_FLOOR);
}

#[test]
fn the_pairs_the_suites_prove_with_spark_and_calcite_syntax() {
    run_proven(true, PROVEN_FLOOR_EXTENDED);
}

fn run_proven(extended: bool, floor: &[(&str, &[u64])]) {
    let data = canary();
    let floor: BTreeMap<&str, &[u64]> = floor.iter().copied().collect();
    let mut proven: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut unknown = Vec::new();
    for (name, family) in data["families"].as_object().unwrap() {
        let options = options(family, extended);
        for case in pairs(family, "proven") {
            let index = case["index"].as_u64().unwrap();
            let left = case["left"].as_str().unwrap();
            let right = case["right"].as_str().unwrap();
            let result = prove_equivalent(left, right, &options);
            // Calcite defaults EXCEPT to DISTINCT. Require GoogleSQL to reject
            // the original spelling and prove the same pair with it explicit.
            let result = if name == "calcite" && index == 14 {
                assert_eq!(result.status, EquivalenceStatus::Unknown);
                assert!(result.reason.contains("invalid set operator quantifier"));
                let google_sql =
                    |sql: &str| sql.replace(" EXCEPT SELECT ", " EXCEPT DISTINCT SELECT ");
                prove_equivalent(&google_sql(left), &google_sql(right), &options)
            } else {
                result
            };
            match result.status {
                EquivalenceStatus::Proven => {
                    assert!(
                        !result.assumptions.is_empty(),
                        "{name} {index}: a proof lists what it rests on"
                    );
                    proven.entry(name.clone()).or_default().push(index);
                }
                EquivalenceStatus::NotEquivalent => {
                    panic!("{name} pair {index} is equivalent but was refuted:\n{result:#?}")
                }
                _ => unknown.push(format!("{name} {index}: {}", result.reason)),
            }
        }
    }
    for (name, want) in &floor {
        let got = proven.get(*name).cloned().unwrap_or_default();
        for index in *want {
            assert!(
                got.contains(index),
                "{name} pair {index} is no longer proven (proven now: {got:?})"
            );
        }
    }
    let total: usize = proven.values().map(Vec::len).sum();
    let floor_total: usize = floor.values().map(|v| v.len()).sum();
    assert!(total >= floor_total, "{total} proven, floor {floor_total}");
    assert_eq!(total + unknown.len(), 49, "{unknown:#?}");
    eprintln!(
        "shared prover canary (extended syntax: {extended}): {total} proven, {} unknown",
        unknown.len()
    );
    for pair in unknown {
        eprintln!("  {pair}");
    }
}

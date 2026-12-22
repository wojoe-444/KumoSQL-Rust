//! Work budgets make a reduction reproducible, and the proof cache makes a second run on an
//! unchanged project reuse its proofs.

use std::collections::BTreeMap;
use std::sync::Arc;

use indexmap::IndexMap;
use kumosql_pipeline::SourceSchema;
use kumosql_prover::ProofCache;
use kumosql_refactor::project_reduction::{reduce_queries, ProjectReduction, ReduceOptions};
use serde_json::Value;

fn source_schema() -> SourceSchema {
    let mut cols = IndexMap::new();
    cols.insert("order_id".to_string(), "INT64".to_string());
    cols.insert("customer_id".to_string(), "INT64".to_string());
    cols.insert("amount".to_string(), "INT64".to_string());
    cols.insert("status".to_string(), "STRING".to_string());
    BTreeMap::from([("raw_orders".to_string(), cols)])
}

fn queries() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "paid",
            "SELECT order_id, customer_id, amount FROM raw_orders WHERE status = 'paid'",
        ),
        (
            "doubled",
            "SELECT order_id, customer_id, amount * 2 AS doubled FROM paid",
        ),
        (
            "big",
            "SELECT order_id, doubled FROM doubled WHERE doubled > 10 AND TRUE",
        ),
        (
            "report",
            "SELECT customer_id, COUNT(*) AS orders FROM (SELECT DISTINCT order_id, customer_id FROM big_orders) GROUP BY customer_id",
        ),
        ("big_orders", "SELECT order_id, customer_id FROM paid WHERE amount > 5"),
        ("unused", "SELECT order_id FROM raw_orders"),
    ]
}

fn options(work_budget: Option<u64>) -> ReduceOptions {
    ReduceOptions {
        // the time limit is far away: only the work budget stops the search
        max_seconds: 3600.0,
        work_budget,
        admission: kumosql_prover::admission::AdmissionPolicy {
            authorized_facts: false,
            accept_error_scope: true,
            authorized_column_types: false,
        },
        ..ReduceOptions::default()
    }
}

fn run(options: &ReduceOptions) -> ProjectReduction {
    reduce_queries(
        queries(),
        &["report".to_string(), "big".to_string()],
        Some(source_schema()),
        options,
    )
    .unwrap()
}

/// The whole report, as the CLI prints it, except the wall-clock `seconds`.
fn output(reduction: &ProjectReduction) -> String {
    let mut json = reduction.to_json();
    json.as_object_mut().unwrap().remove("seconds");
    serde_json::to_string(&json).unwrap()
}

#[test]
fn equal_inputs_and_work_budget_give_byte_identical_output() {
    let full = run(&options(Some(u64::MAX / 2)));
    assert!(full.verified, "{:?}", full.notes);
    assert!(
        full.work_units > 4,
        "the search did no work: {}",
        full.work_units
    );
    assert!(full.stopped.is_empty(), "{}", full.stopped);

    let mut cut_somewhere = false;
    for budget in [
        0,
        1,
        full.work_units / 4,
        full.work_units / 2,
        full.work_units.saturating_sub(1),
        full.work_units,
    ] {
        let first = run(&options(Some(budget)));
        let second = run(&options(Some(budget)));
        assert_eq!(output(&first), output(&second), "budget {budget}");
        assert_eq!(first.patch(), second.patch(), "budget {budget}");
        assert_eq!(first.moves, second.moves, "budget {budget}");
        // a budget never makes the answer unverified or unproved: it only stops the search
        assert!(first.verified, "budget {budget}: {:?}", first.notes);
        assert!(first.work_units <= budget, "budget {budget}");
        cut_somewhere |= first.stopped == "work limit";
    }
    assert!(cut_somewhere, "no budget stopped the search");
    // a budget that covers the search changes nothing
    let unbudgeted = run(&options(None));
    assert_eq!(
        unbudgeted.patch(),
        run(&options(Some(full.work_units))).patch()
    );
    assert_eq!(unbudgeted.moves, full.moves);
}

#[test]
fn a_smaller_budget_keeps_a_prefix_of_the_proved_moves() {
    let full = run(&options(Some(u64::MAX / 2)));
    let half = run(&options(Some(full.work_units / 2)));
    assert!(half.moves.len() <= full.moves.len());
    assert_eq!(half.moves, full.moves[..half.moves.len()]);
}

#[test]
fn a_second_run_on_an_unchanged_project_reuses_cached_proofs() {
    let dir = std::env::temp_dir().join(format!("kumosql_reduce_cache_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let with_cache = || ReduceOptions {
        proof_cache: Some(Arc::new(ProofCache::open(&dir).unwrap())),
        ..options(Some(u64::MAX / 2))
    };
    let cold = run(&with_cache());
    let cold_stats = cold.proof_cache.expect("cache statistics");
    assert!(cold_stats.lookups > 0);
    assert!(cold_stats.stored > 0, "{cold_stats:?}");

    let warm = run(&with_cache());
    let warm_stats = warm.proof_cache.expect("cache statistics");
    assert!(warm_stats.hits > 0, "{warm_stats:?}");
    assert!(warm_stats.hit_rate() > 0.0);
    assert!(warm_stats.hits >= cold_stats.stored.min(warm_stats.lookups) / 2);
    // the same answer, the same accounting: a warm cache does not change what a budget buys
    assert_eq!(warm.patch(), cold.patch());
    assert_eq!(warm.moves, cold.moves);
    assert_eq!(warm.work_units, cold.work_units);
    let mut json: Value = warm.to_json();
    assert_eq!(json["proof_cache"]["hits"], warm_stats.hits);
    assert!(json["proof_cache"]["hit_rate"].as_f64().unwrap() > 0.0);
    json.as_object_mut().unwrap().remove("seconds");

    // and under a budget that cuts the search, a warm cache cuts it at the same place
    let budget = cold.work_units / 2;
    let cold_cut = run(&options(Some(budget)));
    let warm_cut = run(&ReduceOptions {
        proof_cache: Some(Arc::new(ProofCache::open(&dir).unwrap())),
        ..options(Some(budget))
    });
    assert_eq!(cold_cut.patch(), warm_cut.patch());
    assert_eq!(cold_cut.moves, warm_cut.moves);
    assert_eq!(cold_cut.stopped, warm_cut.stopped);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_changed_project_does_not_reuse_stale_proofs() {
    let dir = std::env::temp_dir().join(format!("kumosql_reduce_stale_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cached = || ReduceOptions {
        proof_cache: Some(Arc::new(ProofCache::open(&dir).unwrap())),
        ..options(None)
    };
    let cold = run(&cached());
    assert!(cold.proof_cache.unwrap().stored > 0);
    // change a query: its proofs are new questions, so they are computed, not read
    let mut changed = queries();
    changed[0].1 = "SELECT order_id, customer_id, amount FROM raw_orders WHERE status = 'shipped'";
    let again = reduce_queries(
        changed,
        &["report".to_string(), "big".to_string()],
        Some(source_schema()),
        &cached(),
    )
    .unwrap();
    assert!(again.verified, "{:?}", again.notes);
    let stats = again.proof_cache.unwrap();
    assert!(stats.misses > 0, "{stats:?}");
    assert!(stats.hit_rate() < 1.0, "{stats:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_proved_output_carries_a_record_and_equal_runs_give_equal_records() {
    let reduction = run(&options(None));
    let json = reduction.to_json();
    let proved: Vec<&Value> = json["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["label"] == "proven" || c["label"] == "proven_with_assumptions")
        .filter(|c| c["proof"] == "direct" || !c["chain"].as_array().unwrap().is_empty())
        .collect();
    assert!(!proved.is_empty(), "{json}");
    for check in &proved {
        let record = &check["record"];
        assert_eq!(
            record["schema"], "kumosql/output-proof-record/v1",
            "{check}"
        );
        assert_eq!(record["method"], check["proof"]);
        assert_eq!(record["before_fingerprint"].as_str().unwrap().len(), 64);
        assert_eq!(record["after_fingerprint"].as_str().unwrap().len(), 64);
    }
    assert_eq!(run(&options(None)).to_json()["checks"], json["checks"]);
}

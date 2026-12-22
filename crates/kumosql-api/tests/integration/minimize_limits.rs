//! `minimize --work-budget` and `--proof-cache`: reproducible output and a reusable cache.

use std::path::PathBuf;

use kumosql_api::{run, Request};
use serde_json::{json, Value};

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("kumosql_minimize_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn tables() -> String {
    json!({
        "paid": "SELECT order_id, customer_id, amount FROM raw_orders WHERE status = 'paid'",
        "big": "SELECT order_id, amount FROM paid WHERE amount > 10 AND TRUE",
        "report": "SELECT customer_id, COUNT(*) AS orders FROM (SELECT DISTINCT order_id, customer_id FROM paid) GROUP BY customer_id",
        "unused": "SELECT order_id FROM raw_orders"
    })
    .to_string()
}

fn minimize(work_budget: Option<u64>, proof_cache: Option<PathBuf>) -> Value {
    let output = run(
        &Request::Minimize {
            tables: None,
            tables_json: Some(tables()),
            compiled: None,
            protect: vec!["report".into(), "big".into()],
            factor: false,
            lower_score_only: false,
            max_seconds: None,
            max_steps: None,
            timeout_seconds: None,
            work_budget,
            resume: None,
            proof_cache,
            max_sql_bytes: None,
            admit: Default::default(),
            rules: Default::default(),
            same_tie_breaking: false,
            schema: None,
            congruence: Default::default(),
        },
        false,
    );
    assert_eq!(output.exit_code, 0, "{}", output.stdout);
    let mut doc: Value = serde_json::from_str(&output.stdout).unwrap();
    // the wall-clock time is the one field that depends on the machine
    doc.as_object_mut().unwrap().remove("seconds");
    doc
}

#[test]
fn without_the_flags_nothing_is_reported_or_cached() {
    let doc = minimize(None, None);
    assert!(doc.get("work_budget").is_none(), "{doc}");
    assert!(doc.get("work_units").is_none(), "{doc}");
    assert!(doc.get("proof_cache").is_none(), "{doc}");
}

#[test]
fn equal_inputs_and_work_budget_give_byte_identical_output() {
    let full = minimize(Some(u64::MAX / 2), None);
    let units = full["work_units"].as_u64().unwrap();
    assert!(units > 0, "{full}");
    assert_eq!(full["work_budget"], u64::MAX / 2);
    for budget in [0, 1, units / 2, units] {
        let first = minimize(Some(budget), None);
        let second = minimize(Some(budget), None);
        assert_eq!(first.to_string(), second.to_string(), "budget {budget}");
        assert!(first["work_units"].as_u64().unwrap() <= budget);
        assert_eq!(first["work_budget"], budget);
    }
    // a budget with room to spare changes nothing
    let roomy = minimize(Some(units * 2), None);
    assert_eq!(roomy["moves"], full["moves"]);
    assert_eq!(roomy["tables"], full["tables"]);
}

#[test]
fn a_second_run_reuses_cached_proofs_and_reports_the_hit_rate() {
    let scratch = Scratch::new("cache");
    let dir = scratch.0.join("proofs");
    let cold = minimize(Some(u64::MAX / 2), Some(dir.clone()));
    assert!(
        cold["proof_cache"]["stored"].as_u64().unwrap() > 0,
        "{cold}"
    );
    let warm = minimize(Some(u64::MAX / 2), Some(dir.clone()));
    let stats = &warm["proof_cache"];
    assert!(stats["hits"].as_u64().unwrap() > 0, "{warm}");
    assert!(stats["hit_rate"].as_f64().unwrap() > 0.0, "{warm}");
    // the same answer and the same accounting with a cold and a warm cache
    assert_eq!(warm["tables"], cold["tables"]);
    assert_eq!(warm["moves"], cold["moves"]);
    assert_eq!(warm["work_units"], cold["work_units"]);
}

#[test]
fn a_cache_folder_that_is_a_file_is_refused() {
    let scratch = Scratch::new("badcache");
    let file = scratch.0.join("not_a_folder");
    std::fs::write(&file, "x").unwrap();
    let output = run(
        &Request::Minimize {
            tables: None,
            tables_json: Some(tables()),
            compiled: None,
            protect: vec!["report".into()],
            factor: false,
            lower_score_only: false,
            max_seconds: None,
            max_steps: None,
            timeout_seconds: None,
            work_budget: None,
            resume: None,
            proof_cache: Some(file),
            max_sql_bytes: None,
            admit: Default::default(),
            rules: Default::default(),
            same_tie_breaking: false,
            schema: None,
            congruence: Default::default(),
        },
        false,
    );
    assert_ne!(output.exit_code, 0);
}

#[test]
fn a_proved_output_carries_a_record_that_names_both_texts() {
    let doc = minimize(None, None);
    let proved = doc["proofs"]
        .as_object()
        .unwrap()
        .values()
        .find(|p| p["status"] == "proved")
        .unwrap_or_else(|| panic!("no proved output: {doc}"));
    let record = &proved["record"];
    assert_eq!(record["schema"], "kumosql/output-proof-record/v1");
    assert_eq!(record["kumosql_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(record["method"], proved["proof"]);
    let before = record["before_fingerprint"].as_str().unwrap();
    let after = record["after_fingerprint"].as_str().unwrap();
    assert_eq!(before.len(), 64);
    assert_eq!(after.len(), 64);
    // the record holds no SQL
    assert!(!record.to_string().contains("SELECT"), "{record}");
    // an output that was not changed has no proof to record
    for proof in doc["proofs"].as_object().unwrap().values() {
        if proof["status"] != "proved" {
            assert!(proof.get("record").is_none(), "{proof}");
        }
    }
    // equal inputs, equal record
    assert_eq!(minimize(None, None)["proofs"], doc["proofs"]);
}

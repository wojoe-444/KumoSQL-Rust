//! The cap on one table's SQL (`max_sql_bytes`) and the full rejection histogram of `minimize` and
//! `reduce`, through the library entry points. Projects are invented and written to throwaway
//! folders; nothing touches the network.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_api::{config_report, Command, ConfigOverrides, LoadedConfig, Request};
use serde_json::{json, Value};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Dir {
        let dir = std::env::temp_dir().join(format!(
            "kumosql-size-cap-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.0.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn tables() -> String {
    json!({
        "stage": "SELECT id, amount, status FROM raw.orders WHERE status = 'paid'",
        "copy": "SELECT id, amount, status FROM raw.orders WHERE status = 'paid'",
        "unused": "SELECT id FROM raw.orders",
        "report": "SELECT s.id, c.amount FROM stage AS s JOIN copy AS c ON c.id = s.id WHERE s.amount > 10",
    })
    .to_string()
}

fn orders_schema() -> String {
    json!({"raw.orders": {"fields": [
        {"name": "id", "type": "INT64"},
        {"name": "amount", "type": "INT64"},
        {"name": "status", "type": "STRING"},
    ]}})
    .to_string()
}

fn minimize_request(max_sql_bytes: Option<usize>) -> Request {
    Request::Minimize {
        tables: None,
        tables_json: Some(tables()),
        compiled: None,
        protect: vec!["report".into()],
        factor: false,
        lower_score_only: false,
        max_seconds: None,
        max_steps: None,
        timeout_seconds: None,
        max_sql_bytes,
        work_budget: None,
        resume: None,
        proof_cache: None,
        admit: Default::default(),
        rules: Default::default(),
        same_tie_breaking: false,
        schema: None,
        congruence: Default::default(),
    }
}

fn minimize(max_sql_bytes: Option<usize>) -> (i32, Value) {
    let out = kumosql_api::run_with_schema_text(
        &minimize_request(max_sql_bytes),
        false,
        Some(&orders_schema()),
    );
    let doc = serde_json::from_str(&out.stdout).unwrap_or_else(|_| panic!("{}", out.stdout));
    (out.exit_code, doc)
}

fn project(dir: &Dir) {
    dir.write(
        "definitions/orders.sqlx",
        "config {\n  type: \"declaration\",\n  database: \"proj\",\n  schema: \"raw\",\n  name: \"orders\"\n}\n",
    );
    dir.write(
        "definitions/stage.sqlx",
        "config { type: \"view\", schema: \"core\" }\nSELECT id, amount, status FROM ${ref(\"orders\")} WHERE status = 'paid'\n",
    );
    dir.write(
        "definitions/unused.sqlx",
        "config { type: \"view\", schema: \"core\" }\nSELECT id FROM ${ref(\"orders\")}\n",
    );
    dir.write(
        "definitions/report.sqlx",
        "config { type: \"table\", schema: \"core\" }\nSELECT id, amount FROM ${ref(\"stage\")} WHERE amount > 10\n",
    );
}

fn reduce_request(dir: &Dir, max_sql_bytes: Option<usize>) -> Request {
    Request::Reduce {
        project_dir: dir.0.clone(),
        compiled: None,
        keep: vec!["report".into()],
        keep_assertions: false,
        strict: false,
        no_rewrite: false,
        no_factor: false,
        new_table_type: "view".into(),
        max_seconds: None,
        timeout_seconds: None,
        work_budget: None,
        max_attempts: None,
        max_sql_bytes,
        resume: None,
        proof_cache: None,
        include_generated: false,
        keep_args: Default::default(),
        admission: Default::default(),
        schema: None,
    }
}

fn reduce(dir: &Dir, max_sql_bytes: Option<usize>) -> (i32, Value) {
    let out = kumosql_api::run_with_schema_text(
        &reduce_request(dir, max_sql_bytes),
        false,
        Some(&orders_schema()),
    );
    let mut doc: Value =
        serde_json::from_str(&out.stdout).unwrap_or_else(|_| panic!("{}", out.stdout));
    if let Some(map) = doc.as_object_mut() {
        map.remove("seconds");
    }
    (out.exit_code, doc)
}

fn histogram_is_consistent(doc: &Value) {
    let rejections = &doc["rejections"];
    let counts: Vec<(String, u64)> = rejections["by_reason"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["code"].as_str().unwrap().to_string(),
                r["count"].as_u64().unwrap(),
            )
        })
        .collect();
    let sum: u64 = counts.iter().map(|(_, n)| n).sum();
    assert_eq!(rejections["total"], doc["rejected"], "{rejections}");
    assert_eq!(rejections["total"].as_u64().unwrap(), sum, "{rejections}");
    assert!(counts.iter().all(|(_, n)| *n > 0));
    assert!(
        counts
            .windows(2)
            .all(|w| w[0].1 > w[1].1 || (w[0].1 == w[1].1 && w[0].0 < w[1].0)),
        "{counts:?}"
    );
    let known = kumosql_refactor::table_minimizer::rejection_codes();
    assert!(
        counts.iter().all(|(c, _)| known.contains(&c.as_str())),
        "{counts:?}"
    );
    let schema: Value = serde_json::from_str(Command::Reduce.json_schema()).unwrap();
    let listed: Vec<&str> = schema["$defs"]["rejections"]["properties"]["by_reason"]["items"]
        ["properties"]["code"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap())
        .collect();
    let mut known_sorted = known.clone();
    known_sorted.sort_unstable();
    let mut listed_sorted = listed.clone();
    listed_sorted.sort_unstable();
    assert_eq!(known_sorted, listed_sorted, "the schema lists every code");
}

#[test]
fn minimize_reports_the_default_cap_and_a_histogram_that_totals_every_rejection() {
    let (code, doc) = minimize(None);
    assert_eq!(code, 0, "{doc}");
    assert_eq!(doc["max_sql_bytes"], 200_000);
    assert_eq!(doc["rejected"], 0);
    assert_eq!(doc["rejections"], json!({"total": 0, "by_reason": []}));
    assert!(doc["moves"].as_array().unwrap().len() >= 2, "{doc}");
    histogram_is_consistent(&doc);
    // naming the default changes nothing but nothing
    let (_, explicit) = minimize(Some(200_000));
    let strip = |mut d: Value| {
        d.as_object_mut().unwrap().remove("seconds");
        d
    };
    assert_eq!(strip(doc), strip(explicit));
}

#[test]
fn a_tight_cap_rejects_every_move_as_too_large_and_the_histogram_counts_them() {
    let (code, doc) = minimize(Some(10));
    assert_eq!(code, 0, "{doc}");
    assert_eq!(doc["max_sql_bytes"], 10);
    assert!(doc["moves"].as_array().unwrap().is_empty(), "{doc}");
    let rejected = doc["rejected"].as_u64().unwrap();
    assert!(rejected > 0);
    assert_eq!(
        doc["rejections"],
        json!({"total": rejected, "by_reason": [{"code": "sql_too_large", "count": rejected}]})
    );
    // the samples keep their text
    assert_eq!(doc["rejected_moves"][0]["why"], "the SQL grew too large");
    histogram_is_consistent(&doc);
    // equal inputs, equal document
    let (_, again) = minimize(Some(10));
    let strip = |mut d: Value| {
        d.as_object_mut().unwrap().remove("seconds");
        d
    };
    assert_eq!(strip(doc), strip(again));
}

#[test]
fn a_loose_cap_admits_the_moves_a_tight_cap_rejects() {
    let (_, tight) = minimize(Some(10));
    let (_, loose) = minimize(Some(5_000));
    assert!(tight["moves"].as_array().unwrap().is_empty());
    assert!(!loose["moves"].as_array().unwrap().is_empty(), "{loose}");
    assert_eq!(loose["rejections"]["total"], loose["rejected"]);
    assert_eq!(loose["max_sql_bytes"], 5_000);
}

#[test]
fn a_cap_outside_the_range_is_a_bad_argument_error() {
    for bad in [0usize, 67_108_865, usize::MAX] {
        let (code, doc) = minimize(Some(bad));
        assert_eq!(code, 2, "{bad}: {doc}");
        assert_eq!(doc["error"]["kind"], "bad_arguments", "{bad}");
        let message = doc["error"]["message"].as_str().unwrap();
        assert!(message.contains("--max-sql-bytes"), "{message}");
        assert!(message.contains("67108864"), "{message}");
    }
    let dir = Dir::new();
    project(&dir);
    for bad in [0usize, 67_108_865] {
        let (code, doc) = reduce(&dir, Some(bad));
        assert_eq!(code, 2, "{bad}: {doc}");
        assert_eq!(doc["error"]["kind"], "bad_arguments", "{bad}");
    }
    // the edges are accepted
    assert_eq!(minimize(Some(1)).0, 0);
    assert_eq!(minimize(Some(67_108_864)).0, 0);
}

#[test]
fn reduce_reports_the_cap_in_effect_and_every_rejection() {
    let dir = Dir::new();
    project(&dir);
    let (code, default) = reduce(&dir, None);
    assert_eq!(code, 0, "{default}");
    assert_eq!(default["max_sql_bytes"], 200_000);
    assert_eq!(default["verified"], true);
    histogram_is_consistent(&default);

    let (code, tight) = reduce(&dir, Some(20));
    assert_eq!(code, 0, "{tight}");
    assert_eq!(tight["max_sql_bytes"], 20);
    assert_eq!(
        tight["verified"], true,
        "a tight cap never leaves an unproved patch"
    );
    let rejected = tight["rejected"].as_u64().unwrap();
    assert!(rejected > 0, "{tight}");
    assert_eq!(
        tight["rejections"],
        json!({"total": rejected, "by_reason": [{"code": "sql_too_large", "count": rejected}]})
    );
    // more rejections than samples are possible; the samples are a subset
    assert!(tight["rejected_moves"].as_array().unwrap().len() as u64 <= rejected);
    histogram_is_consistent(&tight);
    // determinism
    let (_, again) = reduce(&dir, Some(20));
    assert_eq!(tight, again);
    // the dry run leaves the project as written
    assert!(dir.0.join("definitions/unused.sqlx").is_file());
}

#[test]
fn a_loose_cap_reduces_more_than_a_tight_one() {
    let dir = Dir::new();
    project(&dir);
    let (_, tight) = reduce(&dir, Some(20));
    let (_, loose) = reduce(&dir, Some(100_000));
    assert!(
        loose["moves"].as_array().unwrap().len() > tight["moves"].as_array().unwrap().len(),
        "{tight}\n{loose}"
    );
    assert_eq!(loose["max_sql_bytes"], 100_000);
}

#[test]
fn the_config_key_is_read_checked_and_listed() {
    let loaded =
        LoadedConfig::parse("kumosql.yaml", PathBuf::new(), "max_sql_bytes: 300000\n").unwrap();
    assert_eq!(loaded.settings.max_sql_bytes, Some(300_000));
    for bad in ["0", "-1", "67108865", "lots"] {
        let error = LoadedConfig::parse(
            "kumosql.yaml",
            PathBuf::new(),
            &format!("max_sql_bytes: {bad}\n"),
        )
        .unwrap_err();
        assert!(
            error.message.contains("kumosql.yaml"),
            "{bad}: {}",
            error.message
        );
    }
    let report = config_report(Some(&loaded), &ConfigOverrides::default(), true).unwrap();
    let doc = serde_json::to_value(&report).unwrap();
    assert_eq!(doc["settings"]["max_sql_bytes"], 300_000);
    assert_eq!(doc["origins"]["max_sql_bytes"], "file");
    // the key is left out when the file does not set it
    let none = config_report(None, &ConfigOverrides::default(), true).unwrap();
    assert!(serde_json::to_value(&none).unwrap()["settings"]
        .get("max_sql_bytes")
        .is_none());
}

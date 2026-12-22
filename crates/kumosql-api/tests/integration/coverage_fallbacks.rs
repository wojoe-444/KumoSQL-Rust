//! Coverage and fallbacks of `overlap`, `rollups`, `view-candidates`, `advisor` and
//! `repeated-work`, through `kumosql_api::run`.
//!
//! Everything is local: the projects are throwaway folders and nothing touches the network.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_api::{run, run_with_schema_text, FloatArg, Request};
use serde_json::Value;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Dir {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "kumosql-coverage-fallbacks-{}-{}",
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

const SCHEMA: &str = r#"{
  "proj.raw.orders": {"fields": [
    {"name": "customer_id", "type": "INT64"},
    {"name": "amount", "type": "FLOAT64"},
    {"name": "status", "type": "STRING"},
    {"name": "region_id", "type": "INT64"}
  ]},
  "proj.raw.customers": {"fields": [
    {"name": "id", "type": "INT64"},
    {"name": "region", "type": "STRING"}
  ]}
}"#;

/// `state_totals` is a plain grouping of the source; `target` also asks for a column that is in
/// no schema.
fn project() -> Dir {
    let dir = Dir::new();
    dir.write(
        "workflow_settings.yaml",
        "defaultProject: proj\ndefaultDataset: core\n",
    );
    dir.write(
        "definitions/state_totals.sqlx",
        "config { type: \"table\" }\nselect region_id, sum(amount) as total from proj.raw.orders group by region_id\n",
    );
    dir.write(
        "definitions/target.sqlx",
        "config { type: \"table\" }\nselect region_id, sum(amount) as total, max(mystery) as extra from proj.raw.orders group by region_id\n",
    );
    dir.write(
        "definitions/by_status.sqlx",
        "config { type: \"table\" }\nselect region_id, status, sum(amount) as total from proj.raw.orders group by region_id, status\n",
    );
    dir
}

fn document(request: &Request, schema: Option<&str>) -> Value {
    let output = run_with_schema_text(request, false, schema);
    assert_eq!(
        output.exit_code, 0,
        "{:?}\n{}",
        output.stderr, output.stdout
    );
    serde_json::from_str(&output.stdout).unwrap()
}

fn overlap(dir: &Dir, min_coverage: Option<f64>) -> Request {
    Request::Overlap {
        project_dir: dir.0.clone(),
        compiled: None,
        model: Some("target".into()),
        sql: None,
        assume_grain: Vec::new(),
        min_coverage: min_coverage.map(|v| FloatArg::from_f64(v).unwrap()),
        scope: Default::default(),
        schema: None,
    }
}

fn rollups(dir: &Dir, min_coverage: Option<f64>) -> Request {
    Request::Rollups {
        project_dir: dir.0.clone(),
        compiled: None,
        model: Some("target".into()),
        sql: None,
        mappings: Vec::new(),
        assume_grain: Vec::new(),
        min_coverage: min_coverage.map(|v| FloatArg::from_f64(v).unwrap()),
        scope: Default::default(),
        schema: None,
    }
}

fn find<'a>(items: &'a Value, key: &str, table: &str) -> &'a Value {
    items
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m[key].as_str().is_some_and(|t| t.ends_with(table)))
        .unwrap_or_else(|| panic!("no {table} in {items}"))
}

// ---------------------------------------------------------------- overlap and rollups

#[test]
fn overlap_reports_coverage_and_does_not_call_a_partial_comparison_a_full_match() {
    let dir = project();
    let doc = document(&overlap(&dir, None), Some(SCHEMA));
    let m = find(&doc["matches"], "table", "state_totals");
    assert_eq!(m["kind"], "known_columns_match", "{m:#}");
    assert_eq!(m["coverage"]["known_columns"], 2);
    assert_eq!(m["coverage"]["total_columns"], 3);
    assert_eq!(m["unknown_columns"], serde_json::json!(["extra"]));
    // never part of the output: SQL text
    assert!(!doc.to_string().to_lowercase().contains("select "));
    // deterministic
    assert_eq!(doc, document(&overlap(&dir, None), Some(SCHEMA)));
}

#[test]
fn overlap_min_coverage_skips_the_table_and_is_validated() {
    let dir = project();
    let doc = document(&overlap(&dir, Some(0.9)), Some(SCHEMA));
    let m = find(&doc["matches"], "table", "state_totals");
    assert_eq!(m["kind"], "unknown", "{m:#}");
    assert_eq!(m["coverage"], Value::Null);
    assert_eq!(doc["skipped"]["incomplete_lineage"], 2);

    let output = run_with_schema_text(&overlap(&dir, Some(1.5)), false, Some(SCHEMA));
    assert_eq!(output.exit_code, 2, "{}", output.stdout);
    assert!(
        output.stdout.contains("--min-coverage"),
        "{}",
        output.stdout
    );
}

#[test]
fn rollups_report_coverage_too() {
    let dir = project();
    let doc = document(&rollups(&dir, None), Some(SCHEMA));
    let items = &doc["rollups"];
    assert!(!items.as_array().unwrap().is_empty(), "{doc:#}");
    let m = find(items, "table", "by_status");
    assert_eq!(m["coverage"]["known_columns"], 1, "{m:#}");
    assert_eq!(m["coverage"]["total_columns"], 2, "{m:#}");
    assert_eq!(m["unknown_columns"], serde_json::json!(["extra"]));
    for item in items.as_array().unwrap() {
        if item["derivability"] != "unknown" {
            assert!(item["coverage"].is_object(), "{item:#}");
            assert!(item["unknown_columns"].is_array(), "{item:#}");
        }
    }
    let output = run_with_schema_text(&rollups(&dir, Some(-0.1)), false, Some(SCHEMA));
    assert_eq!(output.exit_code, 2, "{}", output.stdout);
}

// ---------------------------------------------------------------- view-candidates

fn view_candidates(workload: &str) -> Value {
    document(
        &Request::ViewCandidates {
            project_dir: None,
            compiled: None,
            workload: None,
            workload_json: Some(workload.into()),
            min_support: 2,
            max_tables: 4,
            budget: None,
            schema: None,
        },
        None,
    )
}

#[test]
fn view_candidates_widen_shapes_and_type_every_skip() {
    let doc = view_candidates(
        r#"{
          "a_cte": "WITH paid AS (SELECT o.id FROM orders AS o JOIN customers AS c ON o.customer_id = c.id) SELECT id FROM paid",
          "b_window": "SELECT o.id, ROW_NUMBER() OVER (PARTITION BY c.region ORDER BY o.id) AS n FROM orders AS o JOIN customers AS c ON o.customer_id = c.id",
          "c_limit": "SELECT o.id FROM orders AS o JOIN customers AS c ON o.customer_id = c.id LIMIT 10",
          "d_right": "SELECT o.id FROM orders AS o RIGHT JOIN customers AS c ON o.customer_id = c.id",
          "e_recursive": "WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r) SELECT n FROM r"
        }"#,
    );
    let candidates = doc["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 1, "{doc:#}");
    let queries: Vec<&str> = candidates[0]["queries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|q| q.as_str().unwrap())
        .collect();
    assert_eq!(queries, ["a_cte", "b_window", "c_limit"]);
    // the view is kept; no rewrite over it is proposed for the queries with a limit
    assert_eq!(
        candidates[0]["rewrite_limits"]["b_window"],
        serde_json::json!(["window"])
    );
    assert_eq!(
        candidates[0]["rewrite_limits"]["c_limit"],
        serde_json::json!(["limit"])
    );
    assert_eq!(doc["queries"], 5);
    assert_eq!(
        doc["skip_reasons"],
        serde_json::json!([
            {"query": "d_right", "code": "outer_join"},
            {"query": "e_recursive", "code": "recursive_cte"},
        ])
    );
    assert_eq!(
        doc["skipped_by_code"],
        serde_json::json!({"outer_join": 1, "recursive_cte": 1})
    );
    // typed codes and keys only: no SQL
    assert!(!doc["skip_reasons"].to_string().contains("customers"));
}

// ---------------------------------------------------------------- advisor

#[test]
fn the_advisor_returns_static_advice_without_any_job_history() {
    let dir = Dir::new();
    dir.write(
        "workflow_settings.yaml",
        "defaultProject: proj\ndefaultDataset: core\n",
    );
    dir.write(
        "definitions/orphan.sqlx",
        "config { type: \"table\" }\nselect customer_id from proj.raw.orders\n",
    );
    let output = run_with_schema_text(
        &Request::Advisor {
            project_dir: dir.0.clone(),
            compiled: None,
            jobs: None,
            sizes: None,
            refresh_per_day: None,
            days: None,
            budget_bytes: None,
            limit: None,
            static_limits: Default::default(),
            inputs: Default::default(),
            schema: None,
        },
        false,
        Some(SCHEMA),
    );
    assert_eq!(
        output.exit_code, 0,
        "{:?}\n{}",
        output.stderr, output.stdout
    );
    let doc: Value = serde_json::from_str(&output.stdout).unwrap();
    assert_eq!(doc["jobs_loaded"], 0);
    let advice = &doc["static_advice"];
    assert_eq!(advice["basis"], "static");
    let items = advice["items"].as_array().unwrap();
    assert!(!items.is_empty(), "{advice:#}");
    for item in items {
        assert_eq!(item["evidence"]["basis"], "static", "{item:#}");
    }
    assert_eq!(items[0]["kind"], "unread_model");
    assert_eq!(items[0]["models"], serde_json::json!(["proj.core.orphan"]));
}

// ---------------------------------------------------------------- repeated-work

#[test]
fn repeated_work_clusters_a_join_of_several_tables() {
    let dir = Dir::new();
    dir.write(
        "workflow_settings.yaml",
        "defaultProject: proj\ndefaultDataset: core\n",
    );
    for (name, extra) in [
        ("m_a", "o.amount"),
        ("m_b", "o.status"),
        ("m_c", "c.region"),
    ] {
        dir.write(
            &format!("definitions/{name}.sqlx"),
            &format!(
                "config {{ type: \"table\" }}\nselect {extra} from proj.raw.orders o join proj.raw.customers c on o.customer_id = c.id\n"
            ),
        );
    }
    let output = run(
        &Request::RepeatedWork {
            jobs: None,
            project_dir: dir.0.clone(),
            compiled: None,
            min_nodes: 1_000,
            similarity: FloatArg::from_f64(0.7).unwrap(),
            min_readers: 3,
            schema: None,
        },
        false,
    );
    assert_eq!(
        output.exit_code, 0,
        "{:?}\n{}",
        output.stderr, output.stdout
    );
    let doc: Value = serde_json::from_str(&output.stdout).unwrap();
    let joins: Vec<&Value> = doc["opportunities"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| o["kind"] == "repeated_join")
        .collect();
    assert_eq!(joins.len(), 1, "{doc:#}");
    assert_eq!(joins[0]["tables"].as_array().unwrap().len(), 2);
    assert_eq!(
        joins[0]["join_keys"],
        serde_json::json!(["proj.raw.customers.id = proj.raw.orders.customer_id"])
    );
    assert_eq!(joins[0]["models"].as_array().unwrap().len(), 3);
}

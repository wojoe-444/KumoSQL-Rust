//! `minimize` takes a compiled graph like `reduce` does: the columns it resolves for the tables
//! the given tables read (and do not define) let a fold through that needed `--schema`, and
//! `column_sources` says where each table's columns came from. Offline.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_api::{run_with_schema_text, Request};
use serde_json::{json, Value};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn graph_file() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "kumosql-minimize-compiled-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let target =
        |schema: &str, name: &str| json!({"database": "acme", "schema": schema, "name": name});
    let graph = json!({
        "tables": [{
            "type": "view",
            "target": target("core", "stage"),
            "fileName": "definitions/stage.sqlx",
            "query": "SELECT id, amount FROM `acme.raw.orders`",
            "dependencyTargets": [target("raw", "orders")]
        }],
        "declarations": [{"target": target("raw", "orders"), "fileName": "definitions/orders.sqlx"}]
    });
    let path = dir.join("graph.json");
    std::fs::write(&path, graph.to_string()).unwrap();
    path
}

/// `mid` reads `stage`, which the caller does not give: only the graph says what it holds.
fn tables() -> String {
    json!({
        "mid": "SELECT * FROM acme.core.stage WHERE amount > 0",
        "report": "SELECT * FROM mid",
    })
    .to_string()
}

fn request(compiled: Option<PathBuf>) -> Request {
    Request::Minimize {
        tables: None,
        tables_json: Some(tables()),
        compiled,
        protect: vec!["report".into()],
        factor: false,
        lower_score_only: false,
        max_seconds: None,
        max_steps: None,
        timeout_seconds: None,
        work_budget: None,
        resume: None,
        proof_cache: None,
        max_sql_bytes: None,
        admit: Default::default(),
        rules: Default::default(),
        same_tie_breaking: false,
        schema: None,
        congruence: Default::default(),
    }
}

fn run(request: &Request, schema: Option<&str>) -> Value {
    let out = run_with_schema_text(request, false, schema);
    assert_eq!(out.exit_code, 0, "{}", out.stdout);
    serde_json::from_str(&out.stdout).unwrap_or_else(|_| panic!("{}", out.stdout))
}

#[test]
fn a_compiled_graph_lets_a_fold_through_that_needed_a_schema() {
    let without = run(&request(None), None);
    assert_eq!(without["moves"], json!([]));
    assert_eq!(
        without["column_sources"],
        json!({"declared": 0, "compiled": 0, "inferred": 0, "unknown": 1})
    );
    let with = run(&request(Some(graph_file())), None);
    assert_eq!(with["moves"], json!(["fold mid into report"]), "{with}");
    assert_eq!(
        with["column_sources"],
        json!({"declared": 0, "compiled": 1, "inferred": 0, "unknown": 0})
    );
    assert!(
        with["proofs"]["report"]["status"]
            .as_str()
            .is_some_and(|s| s.starts_with("proved")),
        "{with}"
    );
}

#[test]
fn a_schema_wins_over_the_compiled_graph() {
    let schema = json!({"acme.core.stage": {"fields": [
        {"name": "id", "type": "INT64"}, {"name": "amount", "type": "INT64"},
    ]}})
    .to_string();
    let doc = run(&request(Some(graph_file())), Some(&schema));
    assert_eq!(doc["moves"], json!(["fold mid into report"]), "{doc}");
    assert_eq!(
        doc["column_sources"],
        json!({"declared": 1, "compiled": 0, "inferred": 0, "unknown": 0})
    );
}

#[test]
fn a_missing_graph_is_a_bad_input_error() {
    let out = run_with_schema_text(
        &request(Some(PathBuf::from("no-such-graph.json"))),
        false,
        None,
    );
    assert_ne!(out.exit_code, 0);
}

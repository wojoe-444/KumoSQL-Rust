//! Check SQL for the data assumptions of a proof: `assumption_sql` of `prove`.

use std::path::PathBuf;

use kumosql_api::{run, run_with_schema_text, Request};
use serde_json::Value;

const TABLE_MAP: &str = r#"{"shop.orders": {"fields": [
  {"name":"order_id","type":"INT64"},{"name":"amount","type":"NUMERIC"},{"name":"status","type":"STRING"}]}}"#;

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("kumosql_asql_{name}_{}", std::process::id()));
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

fn prove(
    left: &str,
    right: &str,
    schema: Option<&str>,
    contracts: Option<PathBuf>,
    as_of: Option<&str>,
) -> Value {
    let request = Request::ProveWithContracts {
        left: left.into(),
        right: right.into(),
        same_tie_breaking: false,
        contracts,
        schema: None,
        admission: Default::default(),
        as_of: as_of.map(str::to_string),
        record: None,
        assume_assertions: false,
        search: Default::default(),
        terms: Default::default(),
    };
    let output = run_with_schema_text(&request, false, schema);
    assert_eq!(output.exit_code, 0, "{}", output.stdout);
    serde_json::from_str(&output.stdout).unwrap()
}

const STAR_LEFT: &str = "SELECT * FROM shop.orders WHERE status = 'ok' AND amount > 0";
const STAR_RIGHT: &str = "SELECT * FROM shop.orders WHERE amount > 0 AND status = 'ok'";

fn checks(doc: &Value) -> &Vec<Value> {
    doc["assumption_sql"]
        .as_array()
        .unwrap_or_else(|| panic!("{doc}"))
}

// every data and execution assumption has exactly one check, linked by code, subject and text
fn assert_linked(doc: &Value) {
    let details = doc["assumption_details"].as_array().unwrap();
    let wanted: Vec<&Value> = details
        .iter()
        .filter(|a| a["category"] == "data" || a["category"] == "execution")
        .collect();
    let found = checks(doc);
    assert_eq!(found.len(), wanted.len(), "{doc}");
    for a in wanted {
        let c = found
            .iter()
            .find(|c| c["text"] == a["text"])
            .unwrap_or_else(|| panic!("no check for {a}"));
        assert_eq!(c["code"], a["code"]);
        assert_eq!(c["subject"], a["subject"]);
        assert_eq!(c["category"], a["category"]);
        // a statement or an explanation, never neither
        assert!(
            c.get("sql").is_some() ^ c.get("explanation").is_some(),
            "{c}"
        );
        if let Some(sql) = c["sql"].as_str() {
            kumosql_sql::validate_readonly_query(sql).unwrap();
        }
    }
}

#[test]
fn declared_columns_get_an_information_schema_check() {
    let doc = prove(STAR_LEFT, STAR_RIGHT, Some(TABLE_MAP), None, None);
    assert_eq!(doc["status"], "proven", "{doc}");
    assert_linked(&doc);
    let columns = checks(&doc)
        .iter()
        .find(|c| c["code"] == "declared_columns")
        .unwrap();
    assert_eq!(columns["subject"], "shop.orders");
    assert_eq!(columns["pinned"], false);
    assert_eq!(columns["expect"], "no_rows");
    let sql = columns["sql"].as_str().unwrap();
    assert!(sql.contains("INFORMATION_SCHEMA.COLUMNS"), "{sql}");
    for column in ["order_id", "amount", "status"] {
        assert!(sql.contains(&format!("'{column}'")), "{sql}");
    }
    // no data values of the queries leak into the statement
    assert!(!sql.contains("'ok'"), "{sql}");
}

#[test]
fn a_star_over_an_undeclared_table_is_explained() {
    let doc = prove(STAR_LEFT, STAR_RIGHT, None, None, None);
    assert_linked(&doc);
    let star = checks(&doc)
        .iter()
        .find(|c| c["code"] == "star_columns")
        .unwrap();
    assert!(star.get("sql").is_none());
    assert!(star["explanation"]
        .as_str()
        .unwrap()
        .contains("column list"));
}

#[test]
fn execution_assumptions_are_explained_not_queried() {
    let doc = prove(
        "SELECT SUM(amount) AS s FROM shop.orders WHERE status = 'ok' AND amount > 0",
        "SELECT SUM(amount) AS s FROM shop.orders WHERE amount > 0 AND status = 'ok'",
        Some(
            r#"{"shop.orders": {"fields": [{"name":"amount","type":"FLOAT64"},{"name":"status","type":"STRING"}]}}"#,
        ),
        None,
        None,
    );
    assert_linked(&doc);
    let execution: Vec<&Value> = checks(&doc)
        .iter()
        .filter(|c| c["category"] == "execution")
        .collect();
    assert!(!execution.is_empty(), "{doc}");
    for c in execution {
        assert!(c.get("sql").is_none(), "{c}");
        assert!(c["explanation"].as_str().unwrap().contains("execution"));
    }
}

#[test]
fn a_proof_without_data_or_execution_assumptions_has_no_checks() {
    let doc = prove("SELECT 1 AS a", "SELECT 1 AS a", None, None, None);
    assert!(doc.get("assumption_sql").is_none(), "{doc}");
}

#[test]
fn an_unparseable_pin_is_a_bad_argument() {
    let request = Request::ProveWithContracts {
        left: "SELECT 1 AS a".into(),
        right: "SELECT 1 AS a".into(),
        same_tie_breaking: false,
        contracts: None,
        schema: None,
        admission: Default::default(),
        as_of: Some("1; DROP TABLE x".into()),
        record: None,
        assume_assertions: false,
        search: Default::default(),
        terms: Default::default(),
    };
    let output = run(&request, false);
    assert_eq!(output.exit_code, 2, "{}", output.stdout);
}

#[test]
fn contract_keys_get_statements_and_the_pin_covers_the_table_reads() {
    let scratch = Scratch::new("keys");
    let contracts = scratch.0.join("contracts.json");
    std::fs::write(
        &contracts,
        r#"{"schema":"kumosql/contracts/v1","contracts":[
          {"id":"customers_key","fact":{"kind":"unique","relation":"shop.customers","columns":["id"]}}]}"#,
    )
    .unwrap();
    let left =
        "SELECT o.id FROM shop.orders AS o LEFT JOIN shop.customers AS c ON o.customer_id = c.id";
    let right = "SELECT o.id FROM shop.orders AS o";
    for as_of in [None, Some("2026-01-05 10:00:00 UTC"), Some("auto")] {
        let doc = prove(left, right, None, Some(contracts.clone()), as_of);
        assert_linked(&doc);
        let key = checks(&doc)
            .iter()
            .find(|c| c["code"] == "contract_declaration")
            .unwrap_or_else(|| panic!("{doc}"));
        let sql = key["sql"].as_str().unwrap();
        assert_eq!(key["subject"], "shop.customers");
        assert_eq!(key["expect"], "zero_violations");
        assert_eq!(key["pinned"], as_of.is_some());
        assert_eq!(
            sql.contains("FOR SYSTEM_TIME AS OF"),
            as_of.is_some(),
            "{sql}"
        );
    }
}

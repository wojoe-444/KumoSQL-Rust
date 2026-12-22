//! `semantic-parity` on a replacement that is the legacy query: decided at once, shaped like any
//! other equivalent report, and never at the expense of a query whose result can change between
//! runs. Nothing runs SQL.

use kumosql_api::{run, Request};
use serde_json::Value;

const SQL: &str = "SELECT order_id, SUM(amount) AS total FROM orders GROUP BY order_id";

fn parity(legacy: &str, replacement: &str, columns: Option<&[&str]>) -> Value {
    let output = run(
        &Request::SemanticParity {
            legacy_sql: legacy.into(),
            replacement_sql: Some(replacement.into()),
            columns: columns.map(|c| c.iter().map(|s| s.to_string()).collect()),
            star: None,
            workbook: None,
            contracts: None,
            schema: None,
            same_tie_breaking: false,
            congruence: false,
            shared_choice: false,
            admission: Default::default(),
            reconcile: Default::default(),
            models: None,
            now: None,
        },
        false,
    );
    assert_eq!(output.exit_code, 0, "{}", output.stdout);
    serde_json::from_str(&output.stdout).unwrap()
}

fn keys(doc: &Value) -> Vec<&str> {
    doc.as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect()
}

#[test]
fn identical_queries_are_an_equivalent_report() {
    let doc = parity(SQL, SQL, None);
    assert_eq!(doc["status"], "equivalent", "{doc:#}");
    assert_eq!(doc["proof_status"], "proven");
    assert_eq!(doc["admission_permitted"], true);
    assert_eq!(doc["admission_rules"][0], "proof.unconditional");
    assert!(doc["proof_reason"]
        .as_str()
        .unwrap()
        .starts_with("the two sources are identical"));
    assert_eq!(
        doc["derivation_sql"],
        "SELECT order_id, total FROM replacement"
    );
    assert_eq!(
        doc["masked_columns"],
        serde_json::json!(["order_id", "total"])
    );
    assert_eq!(doc["assumptions"], serde_json::json!([]));
    assert_eq!(doc["unknown"], serde_json::json!([]));
    assert!(doc["reconciliation_sql"].is_null());
    assert!(doc.get("unknown_reason").is_none());
}

#[test]
fn an_identical_report_has_the_keys_of_a_derived_one() {
    let identical = parity(SQL, SQL, None);
    let derived = parity(
        "SELECT order_id, amount AS net FROM orders",
        "SELECT order_id, amount AS gross FROM orders",
        None,
    );
    assert_eq!(derived["status"], "equivalent", "{derived:#}");
    assert_eq!(keys(&identical), keys(&derived));
}

#[test]
fn layout_comments_and_keyword_case_do_not_matter() {
    let doc = parity(
        SQL,
        "select order_id, -- the key\n  sum(amount) /* measure */ as total\n from orders\n group by order_id ;",
        None,
    );
    assert_eq!(doc["status"], "equivalent", "{doc:#}");
    assert!(doc["proof_reason"]
        .as_str()
        .unwrap()
        .contains("identical after parsing"));
}

#[test]
fn an_identical_pair_honors_the_column_mask() {
    let doc = parity(SQL, SQL, Some(&["total"]));
    assert_eq!(doc["status"], "equivalent", "{doc:#}");
    assert_eq!(doc["masked_columns"], serde_json::json!(["total"]));
    assert_eq!(doc["ignored_columns"], serde_json::json!(["order_id"]));
    assert_eq!(doc["derivation_sql"], "SELECT total FROM replacement");
}

#[test]
fn identical_queries_with_a_random_value_are_not_shortcut() {
    let sql = "SELECT order_id, RAND() AS noise FROM orders";
    let doc = parity(sql, sql, None);
    assert_ne!(doc["status"], "equivalent", "{doc:#}");
    assert!(!doc["proof_reason"]
        .as_str()
        .unwrap_or("")
        .starts_with("the two sources are identical"));
}

#[test]
fn a_different_query_is_still_derived() {
    let doc = parity(
        "SELECT order_id, amount AS net FROM orders",
        "SELECT order_id, amount AS gross FROM orders",
        None,
    );
    assert_eq!(doc["status"], "equivalent", "{doc:#}");
    assert!(doc["derivation_sql"]
        .as_str()
        .unwrap()
        .contains("gross AS net"));
}

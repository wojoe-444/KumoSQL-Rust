//! `rewrite --admit` and the `unadmitted` rewrite: a change that was found but is not admitted
//! is shown with its missing premises and a check query, and never as `sql`.

use std::process::Command;

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

/// Inlining is proved only for inputs on which the division does not fail.
const DIVIDE: &str = "WITH r AS (SELECT order_id, amount / qty AS unit FROM shop.orders) \
                      SELECT order_id, unit FROM r";

fn run(sql: &str, extra: &[&str]) -> Value {
    let out = Command::new(BIN)
        .args(["rewrite", "--no-config", sql])
        .args(extra)
        .env_remove("RUST_BACKTRACE")
        .output()
        .expect("kumosql binary runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("JSON document")
}

fn applied(doc: &Value) -> Vec<&str> {
    doc["applied_rules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r.as_str().unwrap())
        .collect()
}

/// `(code, admit)` of each missing premise.
fn missing(doc: &Value) -> Vec<(String, Value)> {
    doc["unadmitted"]["missing_premises"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["code"].as_str().unwrap().to_string(), m["admit"].clone()))
        .collect()
}

/// The unadmitted rewrite exists, is not the proven `sql`, and comes with a check query.
fn assert_unadmitted(doc: &Value) {
    let unadmitted = &doc["unadmitted"];
    let candidate = unadmitted["sql"].as_str().expect("unproven SQL");
    assert_ne!(doc["sql"].as_str().unwrap(), candidate);
    assert!(!applied(doc).contains(&"inline_single_use_ctes"), "{doc}");
    let check = unadmitted["check_sql"].as_str().expect("check query");
    assert!(check.ends_with("WHERE NOT equivalent"), "{check}");
}

#[test]
fn an_unadmitted_inlining_is_shown_with_its_premise_and_check() {
    let doc = run(DIVIDE, &[]);
    assert_unadmitted(&doc);
    assert!(doc["sql"].as_str().unwrap().starts_with("WITH r AS"));
    assert_eq!(doc["unadmitted"]["status"], "not_admitted");
    assert_eq!(
        missing(&doc),
        [("runtime_errors".into(), "universal".into())]
    );
    assert_eq!(doc["unadmitted"]["admit"], serde_json::json!(["universal"]));
    // the skipped entry stays free of query text
    let skipped = &doc["skipped_rules"];
    assert_eq!(skipped[0]["status"], "unproven");
    assert!(!skipped.to_string().contains("SELECT"), "{skipped}");
}

#[test]
fn admit_universal_makes_the_same_sql_the_proven_output() {
    let candidate = run(DIVIDE, &[])["unadmitted"]["sql"].clone();
    let doc = run(DIVIDE, &["--admit", "universal"]);
    assert_eq!(doc["status"], "proven");
    assert_eq!(doc["sql"], candidate);
    assert!(applied(&doc).contains(&"inline_single_use_ctes"));
    assert!(doc.get("unadmitted").is_none(), "{doc}");
    assert!(doc["assumptions"][0]
        .as_str()
        .unwrap()
        .starts_with("runtime errors"));
    assert!(doc["admission"]["reasons"]
        .as_array()
        .unwrap()
        .contains(&"authorized_premise".into()));
}

#[test]
fn another_category_does_not_admit_it() {
    for admit in ["execution", "data", "execution,data"] {
        let doc = run(DIVIDE, &["--admit", admit]);
        assert_unadmitted(&doc);
    }
}

#[test]
fn stable_query_calls_need_execution() {
    let sql = "WITH r AS (SELECT order_id, CURRENT_DATE() AS d FROM shop.orders) \
               SELECT order_id, d FROM r";
    let doc = run(sql, &["--admit", "universal"]);
    assert_unadmitted(&doc);
    assert_eq!(missing(&doc), [("stable_query".into(), "execution".into())]);
    let doc = run(sql, &["--admit", "universal,execution"]);
    assert!(applied(&doc).contains(&"inline_single_use_ctes"), "{doc}");
    assert!(doc.get("unadmitted").is_none());
}

#[test]
fn a_volatile_call_is_never_admitted() {
    let sql = "WITH r AS (SELECT order_id, RAND() AS d FROM shop.orders) SELECT order_id, d FROM r";
    let doc = run(sql, &["--admit", "universal,execution,data"]);
    assert_unadmitted(&doc);
    assert_eq!(doc["unadmitted"]["status"], "unproven");
    assert_eq!(doc["unadmitted"]["admit"], serde_json::json!([]));
}

#[test]
fn a_tie_dependent_window_comes_with_a_tie_check() {
    let sql = "WITH o AS (SELECT * FROM t) SELECT customer_id, order_id FROM o \
               QUALIFY ROW_NUMBER() OVER (PARTITION BY customer_id ORDER BY ordered_at DESC) = 1";
    let doc = run(sql, &["--admit", "universal,execution,data"]);
    assert_unadmitted(&doc);
    assert_eq!(doc["unadmitted"]["status"], "unproven");
    assert_eq!(missing(&doc), [("tie_breaking".into(), Value::Null)]);
    let tie = doc["unadmitted"]["tie_check_sql"][0]
        .as_str()
        .expect("tie check");
    assert!(tie.contains("GROUP BY 1, 2"), "{tie}");
    assert!(tie.contains("HAVING COUNT(*) > 1"), "{tie}");
}

#[test]
fn a_premise_no_category_grants_says_so() {
    let sql = "WITH o AS (SELECT * FROM `demo.raw.orders`), \
               s AS (SELECT store_id, store_name FROM `demo.raw.stores`) \
               SELECT order_id, store_name FROM o JOIN s USING (store_id)";
    let doc = run(sql, &["--admit", "universal,execution,data"]);
    assert_unadmitted(&doc);
    assert_eq!(missing(&doc), [("using_column_types".into(), Value::Null)]);
}

#[test]
fn an_admitted_rewrite_has_no_unadmitted_entry() {
    let doc = run("SELECT order_id FROM shop.orders WHERE 1 = 1", &[]);
    assert_eq!(doc["status"], "proven");
    assert!(doc.get("unadmitted").is_none(), "{doc}");
}

#[test]
fn admit_user_is_refused() {
    let out = Command::new(BIN)
        .args(["rewrite", "--no-config", "SELECT 1", "--admit", "user"])
        .output()
        .expect("kumosql binary runs");
    assert_eq!(out.status.code(), Some(2));
}

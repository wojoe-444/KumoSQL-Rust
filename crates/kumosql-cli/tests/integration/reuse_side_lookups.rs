//! `model-reuse` over a model that `LEFT JOIN`s a side table the query does not read: proven when
//! that table has one row per join key, and otherwise offered unproven with a check.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as Process;

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const QUERY: &str = "SELECT id, name FROM customers";
const PER_KEY: &str = "SELECT customer_id, MAX(created_at) AS last_at FROM orders \
                       GROUP BY customer_id";

fn schema() -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("kumosql-reuse-side-lookup-tests");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("schema-{}.sql", std::process::id()));
    fs::write(
        &path,
        "CREATE TABLE customers (id INT64, name STRING);\n\
         CREATE TABLE orders (id INT64, customer_id INT64, created_at TIMESTAMP);\n",
    )
    .unwrap();
    path
}

fn reuse(query: &str, model: &str, extra: &[&str]) -> Value {
    let out = Process::new(BIN)
        .args(["--no-config", "model-reuse", query, model, "--schema"])
        .arg(schema())
        .args(extra)
        .output()
        .unwrap();
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)))
}

/// A model with the side table `body` as a CTE, joined on `on`.
fn model(body: &str, join: &str, on: &str) -> String {
    format!(
        "WITH side AS ({body}) SELECT c.id, c.name, s.customer_id AS seen FROM customers c \
         {join} side s ON {on}"
    )
}

#[test]
pub(crate) fn a_side_table_with_one_row_per_key_is_reused() {
    let admit: &[&str] = &["--admit", "universal"];
    let distinct = "SELECT DISTINCT customer_id FROM orders";
    let inline = format!(
        "SELECT c.id, c.name, s.last_at FROM customers c LEFT JOIN ({PER_KEY}) s \
         ON s.customer_id = c.id"
    );
    for model in [
        model(PER_KEY, "LEFT JOIN", "s.customer_id = c.id"),
        model(distinct, "LEFT JOIN", "c.id = s.customer_id"),
        inline,
    ] {
        let doc = reuse(QUERY, &model, admit);
        assert_eq!(doc["status"], "rewritten", "{doc:#}");
        assert_eq!(doc["sql"], "SELECT mv0.id, mv0.name FROM mv0", "{doc:#}");
        assert!(doc.get("unproven").is_none(), "{doc:#}");
    }
    // dropping the join is a proof on successful runs only, which needs admitting
    let doc = reuse(
        QUERY,
        &model(PER_KEY, "LEFT JOIN", "s.customer_id = c.id"),
        &[],
    );
    assert_eq!(doc["status"], "proven_not_admitted", "{doc:#}");
    assert!(doc["sql"].is_null(), "{doc:#}");
}

#[test]
fn a_side_table_that_may_repeat_rows_is_only_offered_unproven() {
    let admit: &[&str] = &["--admit", "universal"];
    let cases = [
        // grouped by more than the join key
        (
            "SELECT customer_id FROM orders GROUP BY customer_id, created_at",
            "s.customer_id = c.id",
        ),
        (
            "SELECT DISTINCT customer_id, id FROM orders",
            "s.customer_id = c.id",
        ),
        // the condition does not pin the key
        (PER_KEY, "s.customer_id + 1 = c.id"),
        (PER_KEY, "s.customer_id > c.id"),
        // grouping sets add rows with a NULL key
        (
            "SELECT customer_id FROM orders GROUP BY ROLLUP(customer_id)",
            "s.customer_id = c.id",
        ),
        (
            "SELECT customer_id FROM orders GROUP BY GROUPING SETS ((customer_id), ())",
            "s.customer_id = c.id",
        ),
    ];
    for (body, on) in cases {
        let doc = reuse(QUERY, &model(body, "LEFT JOIN", on), admit);
        assert_ne!(doc["status"], "rewritten", "{body} {on}: {doc:#}");
        assert!(doc["sql"].is_null(), "{body} {on}: {doc:#}");
        let unproven = &doc["unproven"];
        assert_eq!(
            unproven["sql"], "SELECT mv0.id, mv0.name FROM mv0",
            "{body} {on}: {doc:#}"
        );
        let check = unproven["checks"][0].as_str().unwrap();
        assert!(
            check.contains("LEFT JOIN side") && check.ends_with("AS violations"),
            "{check}"
        );
    }
    // a base table lookup with no declared key is the same case
    let doc = reuse(
        QUERY,
        "SELECT c.id, c.name, o.created_at FROM customers c LEFT JOIN orders o \
         ON o.customer_id = c.id",
        admit,
    );
    assert_eq!(doc["reason_code"], "left_join_not_unique", "{doc:#}");
    assert!(doc["sql"].is_null(), "{doc:#}");
    assert!(doc["unproven"]["checks"][0].is_string(), "{doc:#}");
}

#[test]
fn a_join_the_rows_depend_on_is_not_removed() {
    let admit: &[&str] = &["--admit", "universal"];
    let inner = model(PER_KEY, "JOIN", "s.customer_id = c.id");
    let filtered = format!(
        "{} WHERE s.customer_id IS NOT NULL",
        model(PER_KEY, "LEFT JOIN", "s.customer_id = c.id")
    );
    // which rows the side table keeps differs from one run to the next: a count proves nothing
    let volatile = model(
        "SELECT customer_id FROM orders WHERE RAND() < 0.5",
        "LEFT JOIN",
        "s.customer_id = c.id",
    );
    for model in [inner, filtered, volatile] {
        let doc = reuse(QUERY, &model, admit);
        assert_ne!(doc["status"], "rewritten", "{model}: {doc:#}");
        assert!(doc["sql"].is_null(), "{model}: {doc:#}");
        assert!(doc.get("unproven").is_none(), "{model}: {doc:#}");
    }
    // a query that reads a side column is not answered without the join
    let doc = reuse(
        "SELECT id, name, seen FROM customers",
        &model(PER_KEY, "LEFT JOIN", "s.customer_id = c.id"),
        admit,
    );
    assert!(doc["sql"].is_null(), "{doc:#}");
    assert!(doc.get("unproven").is_none(), "{doc:#}");
}

/// A proof that was found and not admitted is not a dead end: the SQL, what is missing and a
/// check come with it, while `sql` stays null.
#[test]
fn a_proof_that_is_not_admitted_comes_with_its_sql_and_check() {
    let model = model(PER_KEY, "LEFT JOIN", "s.customer_id = c.id");
    let doc = reuse(QUERY, &model, &[]);
    assert_eq!(doc["status"], "proven_not_admitted", "{doc:#}");
    assert!(doc["sql"].is_null(), "{doc:#}");
    let offer = &doc["unproven"];
    assert_eq!(offer["sql"], "SELECT mv0.id, mv0.name FROM mv0", "{doc:#}");
    assert!(
        offer["inlined_sql"].as_str().unwrap().contains("LEFT JOIN"),
        "{doc:#}"
    );
    let missing = offer["missing"].as_array().unwrap();
    assert_eq!(missing.len(), 1, "{doc:#}");
    assert_eq!(missing[0]["admit"], "universal", "{doc:#}");
    let check = offer["checks"][0].as_str().unwrap();
    assert!(
        check.starts_with("WITH kumosql_current AS (") && check.contains("AS violations"),
        "{check}"
    );
    // the category named is the one that admits it
    let doc = reuse(QUERY, &model, &["--admit", "universal"]);
    assert_eq!(doc["status"], "rewritten", "{doc:#}");
    assert!(doc.get("unproven").is_none(), "{doc:#}");

    // no category proves the order of the rows, also over a CTE read as a shared relation
    let grouped = "SELECT customer_id, COUNT(*) AS n FROM orders GROUP BY customer_id";
    for (query, model) in [
        (format!("{QUERY} ORDER BY id"), model),
        (
            format!("WITH t AS ({grouped}) SELECT customer_id FROM t ORDER BY customer_id"),
            format!("WITH s AS ({grouped}) SELECT customer_id, n FROM s"),
        ),
    ] {
        let doc = reuse(&query, &model, &["--admit", "universal,data"]);
        assert_eq!(doc["status"], "proven_not_admitted", "{query}: {doc:#}");
        assert!(doc["sql"].is_null(), "{query}: {doc:#}");
        let offer = &doc["unproven"];
        for missing in offer["missing"].as_array().unwrap() {
            assert!(missing["admit"].is_null(), "{query}: {doc:#}");
        }
        assert!(offer["checks"][0].is_string(), "{query}: {doc:#}");
        // the offered SQL names real relations only
        assert!(!offer.to_string().contains("__kumo"), "{query}: {doc:#}");
    }
}

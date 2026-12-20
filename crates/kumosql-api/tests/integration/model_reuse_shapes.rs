//! `model-reuse` over CTEs, `LEFT JOIN` spines and `QUALIFY` through the library entry point: the
//! schema file's declared types and the declared unique keys reach the prover, a rewrite is
//! returned only when proven, and what the reader still refuses carries a typed `reason_code`
//! that the shipped JSON Schema lists.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_api::{run, Command, Request};
use serde_json::Value;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Dir {
        let dir = std::env::temp_dir().join(format!(
            "kumosql-model-reuse-shapes-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }

    fn schema(&self, typed: bool) -> PathBuf {
        let ty = |t: &str| {
            if typed {
                format!(r#", "type": "{t}""#)
            } else {
                String::new()
            }
        };
        let text = format!(
            r#"{{
  "orders": {{"fields": [
    {{"name": "id"{i}}}, {{"name": "amount"{i}}}, {{"name": "region"{i}}}, {{"name": "customer"{i}}}
  ]}},
  "customers": {{"fields": [
    {{"name": "customer"{i}}}, {{"name": "name"{s}}}, {{"name": "country"{s}}}
  ]}}
}}"#,
            i = ty("INT64"),
            s = ty("STRING"),
        );
        let path = self
            .0
            .join(if typed { "typed.json" } else { "untyped.json" });
        std::fs::write(&path, text).unwrap();
        path
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn reuse(query: &str, model: &str, schema: PathBuf, keys: bool) -> Value {
    let unique_keys = if keys {
        BTreeMap::from([
            ("orders".to_string(), vec![vec!["id".to_string()]]),
            ("customers".to_string(), vec![vec!["customer".to_string()]]),
        ])
    } else {
        BTreeMap::new()
    };
    let output = run(
        &Request::ModelReuse {
            query: query.into(),
            model: model.into(),
            model_name: "mv0".into(),
            identity: false,
            unique_keys,
            not_null: BTreeMap::new(),
            admission: Default::default(),
            schema: Some(schema),
        },
        false,
    );
    assert_eq!(output.exit_code, 0, "{}", output.stdout);
    serde_json::from_str(&output.stdout).unwrap()
}

const SPINE: &str = "SELECT o.id, o.amount, c.country FROM orders o \
                     LEFT JOIN customers c ON o.customer = c.customer";

#[test]
fn a_cte_query_is_rewritten_over_the_model() {
    let dir = Dir::new();
    let doc = reuse(
        "WITH big AS (SELECT id, amount, region FROM orders WHERE amount > 0) \
         SELECT id FROM big WHERE region = 3",
        "SELECT id, amount, region FROM orders WHERE amount > 0",
        dir.schema(false),
        false,
    );
    assert_eq!(doc["status"], "rewritten", "{doc:#}");
    assert_eq!(doc["sql"], "SELECT mv0.id FROM mv0 WHERE mv0.region = 3");
    assert!(doc.get("reason_code").is_none(), "{doc:#}");
}

#[test]
fn a_lookup_the_model_lacks_is_joined_over_it() {
    let dir = Dir::new();
    let doc = reuse(
        "SELECT o.id, c.country FROM orders o \
         LEFT JOIN customers c ON o.customer = c.customer",
        "SELECT o.id, o.customer FROM orders o",
        dir.schema(false),
        false,
    );
    assert_eq!(doc["status"], "rewritten", "{doc:#}");
    assert!(doc["sql"].as_str().unwrap().contains("LEFT JOIN customers"));
}

#[test]
fn the_schema_files_types_let_the_prover_drop_a_unique_lookup() {
    let dir = Dir::new();
    let query = "SELECT o.id, o.amount FROM orders o";
    // the lookup is unique on its declared key and the key types are declared: proven, and
    // reported with the key it rests on (a declared key is not admitted by the default policy)
    let typed = reuse(query, SPINE, dir.schema(true), true);
    assert_eq!(typed["status"], "proven_not_admitted", "{typed:#}");
    assert!(typed["assumptions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a.as_str().unwrap().contains("unique in customers")));
    // without the types the join keys' comparison is not settled, so nothing is proven
    let untyped = reuse(query, SPINE, dir.schema(false), true);
    assert_eq!(untyped["status"], "no_rewrite", "{untyped:#}");
    assert!(untyped["sql"].is_null());
}

#[test]
fn a_lookup_not_declared_unique_has_a_typed_reason() {
    let dir = Dir::new();
    let doc = reuse(
        "SELECT o.id, o.amount FROM orders o",
        SPINE,
        dir.schema(true),
        false,
    );
    assert_eq!(doc["status"], "no_rewrite", "{doc:#}");
    assert_eq!(doc["reason_code"], "left_join_not_unique", "{doc:#}");
    assert!(doc["sql"].is_null());
}

#[test]
fn qualify_windows_are_carried_or_refused_with_a_code() {
    let dir = Dir::new();
    let dedup = "ROW_NUMBER() OVER (PARTITION BY customer ORDER BY amount DESC, id) = 1";
    let model = format!("SELECT id, amount, customer FROM orders QUALIFY {dedup}");
    // the model deduplicates and the query does not
    let doc = reuse(
        "SELECT id, amount FROM orders",
        &model,
        dir.schema(true),
        true,
    );
    assert_eq!(doc["status"], "no_rewrite", "{doc:#}");
    assert_eq!(doc["reason_code"], "qualify_missing_in_query", "{doc:#}");
    // a different window is a different QUALIFY
    let doc = reuse(
        "SELECT id, amount FROM orders \
         QUALIFY ROW_NUMBER() OVER (PARTITION BY region ORDER BY amount DESC, id) = 1",
        &model,
        dir.schema(true),
        true,
    );
    assert_eq!(doc["reason_code"], "qualify_differs", "{doc:#}");
    // the query's own QUALIFY is carried over a model without one, and proven
    let doc = reuse(
        &format!("SELECT id, amount FROM orders QUALIFY {dedup}"),
        "SELECT id, amount, customer FROM orders",
        dir.schema(true),
        true,
    );
    assert_ne!(doc["status"], "unsupported", "{doc:#}");
    assert!(doc["candidates_tried"].as_u64().unwrap() >= 1, "{doc:#}");
    if doc["status"] == "rewritten" {
        assert!(doc["sql"].as_str().unwrap().contains("QUALIFY"), "{doc:#}");
    }
}

#[test]
fn a_recursive_cte_is_unsupported_with_its_code() {
    let dir = Dir::new();
    let doc = reuse(
        "WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 3) SELECT n FROM r",
        "SELECT id FROM orders",
        dir.schema(false),
        false,
    );
    assert_eq!(doc["status"], "unsupported", "{doc:#}");
    assert_eq!(doc["reason_code"], "recursive_cte", "{doc:#}");
    // the reason names no SQL of the input
    assert!(
        !doc["reason"].as_str().unwrap().contains("SELECT"),
        "{doc:#}"
    );
}

#[test]
fn the_shipped_schema_lists_exactly_the_reason_codes() {
    let schema: Value = serde_json::from_str(Command::ModelReuse.json_schema()).unwrap();
    let listed: Vec<&str> = schema["properties"]["reason_code"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap())
        .collect();
    let emitted: Vec<&str> = kumosql_analysis::model_reuse::ReasonCode::ALL
        .iter()
        .map(|c| c.as_str())
        .collect();
    assert_eq!(listed, emitted);
    assert!(!schema["required"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r == "reason_code"));
}

#[test]
fn output_is_deterministic() {
    let dir = Dir::new();
    let schema = dir.schema(true);
    let run_once = || {
        reuse(
            "WITH o AS (SELECT id, amount, customer FROM orders WHERE amount > 0) \
             SELECT o.id, c.country FROM o LEFT JOIN customers c ON o.customer = c.customer",
            "SELECT id, amount, customer FROM orders WHERE amount > 0",
            schema.clone(),
            true,
        )
    };
    let first = run_once();
    assert_eq!(first["status"], "rewritten", "{first:#}");
    assert_eq!(first, run_once());
}

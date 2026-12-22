//! `simplify-fd` with wildcards (`*`, `t.*`, `* EXCEPT`) read through a schema file: the columns
//! are expanded from the declared schema before the analysis, and a wildcard whose columns are
//! not known declines with a typed reason. Nothing runs SQL.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_api::{run, Command, JsonInput, ParityCoreRequest, RepresentativeKind, Request};
use serde_json::{json, Value};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// A schema file under the system temp folder; removed when dropped.
struct SchemaFile(PathBuf);

impl SchemaFile {
    fn new() -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "kumosql_simplify_wildcards_{}_{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("schema.json");
        let schema = json!({
            "orders": {"fields": [
                {"name": "order_id", "type": "INT64"},
                {"name": "customer_id", "type": "INT64"},
                {"name": "region", "type": "STRING"}
            ]},
            "customers": {"fields": [
                {"name": "customer_id", "type": "INT64"},
                {"name": "name", "type": "STRING"}
            ]}
        });
        std::fs::write(&path, serde_json::to_string(&schema).unwrap()).unwrap();
        SchemaFile(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for SchemaFile {
    fn drop(&mut self) {
        if let Some(dir) = self.0.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// `orders.order_id` is a unique key; `customer_id` determines `region`.
const FACTS: &str = r#"{
  "orders": {
    "unique_keys": [["order_id"]],
    "not_null": ["order_id"],
    "functional_dependencies": [{"determinant": ["customer_id"], "dependent": ["region"]}]
  }
}"#;

fn simplify(sql: &str, schema: Option<&Path>) -> Value {
    let output = run(
        &Request::ParityCore(ParityCoreRequest::SimplifyFd {
            sql: sql.into(),
            fds: Some(JsonInput::Text(FACTS.into())),
            contracts: None,
            representative: RepresentativeKind::Auto,
            distinct: true,
            partition_by: true,
            schema: schema.map(Path::to_path_buf),
        }),
        false,
    );
    assert_eq!(output.exit_code, 0, "{}", output.stdout);
    let doc: Value = serde_json::from_str(&output.stdout).unwrap();
    assert_eq!(doc["schema"], Command::SimplifyFd.schema_id());
    doc
}

#[test]
fn a_star_over_a_declared_table_is_expanded_and_simplified() {
    let schema = SchemaFile::new();
    let doc = simplify("SELECT DISTINCT * FROM orders", Some(schema.path()));
    assert_eq!(doc["changed"], true, "{doc:#}");
    assert_eq!(
        doc["sql"],
        "SELECT order_id, customer_id, region FROM orders"
    );
    assert_eq!(doc["applied"][0]["kind"], "distinct_removed_by_key");
    assert_eq!(doc["declined"], json!([]));
    let assumptions = doc["assumptions"].as_array().unwrap();
    assert!(
        assumptions
            .iter()
            .any(|a| a.as_str().unwrap().contains("SELECT * over table orders")),
        "{doc:#}"
    );
}

#[test]
fn qualified_stars_and_except_are_expanded_in_schema_order() {
    let schema = SchemaFile::new();
    let doc = simplify(
        "SELECT DISTINCT o.* EXCEPT (region) FROM orders AS o",
        Some(schema.path()),
    );
    assert_eq!(doc["changed"], true, "{doc:#}");
    assert_eq!(
        doc["sql"],
        "SELECT o.order_id, o.customer_id FROM orders AS o"
    );

    let doc = simplify(
        "SELECT DISTINCT * EXCEPT (order_id) FROM orders",
        Some(schema.path()),
    );
    assert_eq!(doc["changed"], true, "{doc:#}");
    assert_eq!(doc["applied"][0]["kind"], "distinct_to_group_by");
    assert_eq!(
        doc["sql"],
        "SELECT customer_id, MAX(region) AS region FROM orders GROUP BY customer_id"
    );
}

#[test]
fn a_star_inside_a_cte_is_expanded_and_the_outer_star_is_kept() {
    let schema = SchemaFile::new();
    let doc = simplify(
        "WITH o AS (SELECT DISTINCT * FROM orders) SELECT * FROM o",
        Some(schema.path()),
    );
    assert_eq!(doc["changed"], true, "{doc:#}");
    assert_eq!(
        doc["sql"],
        "WITH o AS (SELECT order_id, customer_id, region FROM orders) SELECT * FROM o"
    );

    let doc = simplify(
        "WITH o AS (SELECT order_id, customer_id, region FROM orders) SELECT DISTINCT c.name, o.* FROM customers AS c JOIN o ON c.customer_id = o.customer_id",
        Some(schema.path()),
    );
    // Neither side declares a key or dependency the join needs here: no rewrite, no decline.
    assert_eq!(doc["changed"], false, "{doc:#}");
    assert_eq!(doc["declined"], json!([]), "{doc:#}");
}

#[test]
fn a_star_over_a_cte_is_expanded_where_a_rewrite_needs_it() {
    let schema = SchemaFile::new();
    let doc = simplify(
        "WITH k AS (SELECT customer_id AS id, name FROM customers) SELECT DISTINCT p.order_id, p.customer_id, p.region, k.* FROM orders AS p JOIN k ON p.customer_id = k.id",
        Some(schema.path()),
    );
    assert_eq!(doc["changed"], true, "{doc:#}");
    let sql = doc["sql"].as_str().unwrap();
    assert!(!sql.contains("k.*"), "{sql}");
    assert!(sql.contains("k.id, k.name"), "{sql}");
}

#[test]
fn without_a_schema_the_wildcard_declines_with_a_typed_reason() {
    let doc = simplify("SELECT DISTINCT * FROM orders", None);
    assert_eq!(doc["changed"], false, "{doc:#}");
    assert_eq!(doc["sql"], "SELECT DISTINCT * FROM orders");
    let declined = &doc["declined"][0];
    assert_eq!(declined["code"], "missing_schema", "{doc:#}");
    let reason = declined["reason"].as_str().unwrap();
    assert!(reason.contains("table 'orders'"), "{reason}");
    // The reason names the table, never the query text.
    assert!(!reason.contains("DISTINCT"), "{reason}");
}

#[test]
fn a_table_the_schema_lacks_is_named() {
    let schema = SchemaFile::new();
    let doc = simplify(
        "SELECT DISTINCT * FROM orders AS o JOIN shipments AS s ON o.order_id = s.order_id",
        Some(schema.path()),
    );
    assert_eq!(doc["changed"], false, "{doc:#}");
    assert_eq!(doc["declined"][0]["code"], "unsupported_syntax");

    let doc = simplify(
        "SELECT DISTINCT o.order_id, o.customer_id, o.region, s.* FROM orders AS o JOIN shipments AS s ON o.order_id = s.order_id",
        Some(schema.path()),
    );
    assert_eq!(doc["changed"], false, "{doc:#}");
    assert_eq!(doc["declined"][0]["code"], "missing_schema", "{doc:#}");
    assert!(
        doc["declined"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("does not declare table 'shipments'"),
        "{doc:#}"
    );
}

#[test]
fn queries_without_a_wildcard_are_unchanged() {
    let schema = SchemaFile::new();
    for schema in [None, Some(schema.path())] {
        let doc = simplify("SELECT DISTINCT order_id, region FROM orders", schema);
        assert_eq!(doc["changed"], true, "{doc:#}");
        assert_eq!(doc["sql"], "SELECT order_id, region FROM orders");
        assert_eq!(doc["declined"], json!([]));
        assert!(
            doc["assumptions"]
                .as_array()
                .unwrap()
                .iter()
                .all(|a| !a.as_str().unwrap().contains("SELECT * over")),
            "{doc:#}"
        );
        assert!(doc["declined"].as_array().unwrap().is_empty());
    }
}

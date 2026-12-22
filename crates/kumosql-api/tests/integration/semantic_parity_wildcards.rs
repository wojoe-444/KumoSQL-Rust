//! `semantic-parity` with wildcards (`*`, `t.*`, `EXCEPT`, `REPLACE`) read through a schema file,
//! and the typed reason of every input it cannot compare, through the API. Nothing runs SQL.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_api::{run, Request};
use serde_json::{json, Value};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// A schema file under the system temp folder; removed when dropped.
struct SchemaFile(PathBuf);

impl SchemaFile {
    fn new() -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("kumosql_wildcards_{}_{id}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("schema.json");
        let schema = json!({
            "orders": {"fields": [
                {"name": "order_id", "type": "INT64"},
                {"name": "customer_id", "type": "INT64"},
                {"name": "amount", "type": "INT64"},
                {"name": "secret", "type": "STRING"}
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

const EXPLICIT: &str = "SELECT order_id, customer_id, amount FROM orders";

fn parity(legacy: &str, replacement: &str, schema: Option<&Path>) -> Value {
    let output = run(
        &Request::SemanticParity {
            legacy_sql: legacy.into(),
            replacement_sql: Some(replacement.into()),
            columns: None,
            star: None,
            workbook: None,
            contracts: None,
            schema: schema.map(Path::to_path_buf),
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

#[test]
fn wildcards_match_the_explicit_column_list() {
    let schema = SchemaFile::new();
    for legacy in [
        "SELECT * EXCEPT (secret) FROM orders",
        "SELECT o.* EXCEPT (secret) FROM orders AS o",
    ] {
        let doc = parity(legacy, EXPLICIT, Some(schema.path()));
        assert_eq!(doc["status"], "equivalent", "{legacy}: {doc:#}");
        assert!(doc.get("unknown_reason").is_none());
    }
    let doc = parity(
        "SELECT * EXCEPT (secret) REPLACE (amount * 2 AS amount) FROM orders",
        "SELECT order_id, customer_id, amount * 2 AS amount FROM orders",
        Some(schema.path()),
    );
    assert_eq!(doc["proof_status"], "proven", "{doc:#}");
    assert_eq!(doc["breaks"], json!([]));
}

#[test]
fn a_replace_that_changes_a_value_is_a_formula_drift() {
    let schema = SchemaFile::new();
    let doc = parity(
        "SELECT * EXCEPT (secret) FROM orders",
        "SELECT * EXCEPT (secret) REPLACE (amount * 2 AS amount) FROM orders",
        Some(schema.path()),
    );
    assert_ne!(doc["status"], "equivalent", "{doc:#}");
    assert_eq!(doc["breaks"][0]["kind"], "formula_drift");
    assert_eq!(doc["breaks"][0]["column"], "amount");
}

#[test]
fn without_a_schema_the_wildcard_is_not_guessed_at() {
    let doc = parity("SELECT * EXCEPT (secret) FROM orders", EXPLICIT, None);
    assert_eq!(doc["status"], "unknown");
    assert_eq!(doc["unknown_reason"]["code"], "missing_schema");
    assert_eq!(doc["unknown_reason"]["resolution"]["kind"], "schema_column");
    let text = doc["unknown_reason"].to_string().to_lowercase();
    assert!(!text.contains("select"), "no SQL in the reason: {text}");
}

#[test]
fn each_input_problem_has_its_own_reason_code() {
    let schema = SchemaFile::new();
    for (legacy, code) in [
        (
            "SELECT * EXCEPT (missing_col) FROM orders",
            "missing_schema",
        ),
        (
            "SELECT * REPLACE (1 AS missing_col) FROM orders",
            "missing_schema",
        ),
        ("SELECT o.* FROM orders AS p", "invalid_request"),
        (
            "SELECT * EXCEPT (order_id, customer_id, amount, secret) FROM orders",
            "invalid_request",
        ),
        ("SELECT order_id FROM orders LIMIT 1", "unsupported_syntax"),
        (
            "SELECT order_id FROM orders UNION ALL SELECT order_id FROM orders",
            "unsupported_syntax",
        ),
        (
            "SELECT order_id FROM orders; SELECT order_id FROM orders",
            "statement_mismatch",
        ),
        ("SELECT order_id FROM orders WHERE (", "parse_error"),
    ] {
        let doc = parity(legacy, EXPLICIT, Some(schema.path()));
        assert_eq!(doc["status"], "unknown", "{legacy}: {doc:#}");
        assert_eq!(doc["unknown_reason"]["code"], code, "{legacy}: {doc:#}");
        assert!(
            doc["unknown_reason"]["location"]["scope"]
                .as_str()
                .unwrap()
                .starts_with("legacy SQL"),
            "{legacy}: {doc:#}"
        );
    }
}

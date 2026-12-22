//! `--known-differences` on `semantic-parity` and `reconcile-sql`, through the API. Nothing runs
//! SQL; the invented tables are in the schema fixture.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_api::{run, FloatArg, ReconcileFlags, Request};
use serde_json::Value;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn schema() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../kumosql-cli/tests/fixtures/parity_analysis/schema.json")
}

/// A file with `text` under the system temp folder; removed when dropped.
struct Written(PathBuf);

impl Written {
    fn new(name: &str, text: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("kumosql_known_{}_{id}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        Written(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Written {
    fn drop(&mut self) {
        if let Some(dir) = self.0.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn parity(known: Option<&Path>, replacement: &str) -> (i32, Value) {
    let output = run(
        &Request::SemanticParity {
            legacy_sql: "SELECT id, amount AS net_sales, status FROM proj.raw.orders".into(),
            replacement_sql: Some(replacement.into()),
            columns: None,
            star: None,
            workbook: None,
            contracts: None,
            schema: Some(schema()),
            same_tie_breaking: false,
            congruence: false,
            shared_choice: false,
            admission: Default::default(),
            reconcile: ReconcileFlags {
                known_differences: known.map(Path::to_path_buf),
                ..Default::default()
            },
            models: None,
            now: None,
        },
        false,
    );
    (
        output.exit_code,
        serde_json::from_str(&output.stdout).unwrap(),
    )
}

const REPLACEMENT: &str = "SELECT id, amount AS net_sales FROM proj.raw.orders";

#[test]
fn parity_reports_a_known_difference_with_the_entry_id() {
    let file = Written::new(
        "known.yaml",
        "known_differences:\n  - id: status_dropped\n    columns: [status]\n    reason: Status moved to a separate model.\n    owner: orders-team\n",
    );
    let (code, plain) = parity(None, REPLACEMENT);
    assert_eq!(code, 0, "{plain}");
    assert_eq!(plain["status"], "broken");
    assert!(plain.get("known_differences").is_none());

    let (code, doc) = parity(Some(file.path()), REPLACEMENT);
    assert_eq!(code, 0, "{doc}");
    assert_eq!(doc["status"], "known_difference", "{doc}");
    let known = &doc["known_differences"];
    assert_eq!(known["applied"][0]["id"], "status_dropped");
    assert_eq!(known["applied"][0]["owner"], "orders-team");
    assert_eq!(known["stale"], serde_json::json!([]));
    assert_eq!(doc["admission_permitted"], false);
}

#[test]
fn parity_keeps_the_failure_for_a_difference_outside_the_entries() {
    // `net_sales` is not the same measure on both sides, and only `status` is a known difference.
    let file = Written::new(
        "known.json",
        r#"[{"id": "status_dropped", "columns": ["status"]}]"#,
    );
    let (code, doc) = parity(
        Some(file.path()),
        "SELECT id, amount * 2 AS net_sales FROM proj.raw.orders",
    );
    assert_eq!(code, 0, "{doc}");
    assert_eq!(doc["status"], "broken", "{doc}");
    assert!(!doc["breaks"].as_array().unwrap().is_empty());
}

#[test]
fn a_bad_file_is_an_input_error_that_does_not_echo_it() {
    let file = Written::new(
        "known.yaml",
        "- id: leaky\n  columns: [status]\n  predicate: \"l.note = 'PRIVATE_VALUE_7'; DROP TABLE t\"\n",
    );
    let (code, doc) = parity(Some(file.path()), REPLACEMENT);
    assert_ne!(code, 0, "{doc}");
    assert_eq!(doc["error"]["kind"], "bad_input", "{doc}");
    assert!(!doc.to_string().contains("PRIVATE_VALUE_7"), "{doc}");
    assert!(doc["error"]["message"].as_str().unwrap().contains("leaky"));

    let (code, doc) = parity(Some(Path::new("no_such_known_file.yaml")), REPLACEMENT);
    assert_ne!(code, 0);
    assert_eq!(doc["error"]["kind"], "not_found", "{doc}");
}

fn reconcile(known: Option<&Path>, old_model: Option<&str>) -> (i32, Value) {
    let output = run(
        &Request::ReconcileSql {
            left: "proj.raw.orders".into(),
            right: "SELECT id, customer_id, amount, status FROM proj.raw.orders".into(),
            keys: vec!["id".into()],
            ignore: vec![],
            include_samples: false,
            sample_limit: 5,
            standalone: false,
            float_tolerance: FloatArg::from_f64(1e-12).unwrap(),
            float_relative: FloatArg::from_f64(1e-9).unwrap(),
            tolerance: None,
            as_of: None,
            known_differences: known.map(Path::to_path_buf),
            old_model: old_model.map(str::to_string),
            new_model: None,
            mapping: Default::default(),
            schema: Some(schema()),
        },
        false,
    );
    (
        output.exit_code,
        serde_json::from_str(&output.stdout).unwrap(),
    )
}

#[test]
fn reconcile_sql_writes_the_magnitude_check_and_reports_stale_entries() {
    let file = Written::new(
        "known.yaml",
        "- id: status_drift\n  columns: [status]\n  expected: {max_row_share: 0.02, max_rows: 500}\n- id: region_rollup\n  columns: [region]\n- id: other_pair\n  columns: [status]\n  models: {old: proj.raw.carts, new: proj.raw.carts_v2}\n",
    );
    let (code, plain) = reconcile(None, None);
    assert_eq!(code, 0, "{plain}");
    assert!(plain.get("known_differences").is_none());
    assert!(!plain["sql"].as_str().unwrap().contains("k1_within"));

    let (code, doc) = reconcile(Some(file.path()), None);
    assert_eq!(code, 0, "{doc}");
    let sql = doc["sql"].as_str().unwrap();
    kumosql_sql::validate_readonly_query(sql).unwrap();
    assert!(sql.contains("AS k1_within"), "{sql}");
    assert!(sql.contains("<= 500"), "{sql}");
    assert!(sql.contains("<= 0.02 * COUNTIF"), "{sql}");
    let known = &doc["known_differences"];
    assert_eq!(known["entries"], 3);
    assert_eq!(known["applied"][0]["id"], "status_drift");
    assert_eq!(known["checks"][0]["id"], "status_drift");
    assert_eq!(
        known["checks"][0]["columns"],
        serde_json::json!(["k1_rows", "k1_within"])
    );
    // No compared column is `region`, so that entry can match nothing here.
    assert_eq!(known["stale"], serde_json::json!(["region_rollup"]));
    assert_eq!(known["not_applicable"], serde_json::json!(["other_pair"]));

    // Naming the old model applies the entry that was about it.
    let (code, doc) = reconcile(Some(file.path()), Some("proj.raw.carts"));
    assert_eq!(code, 0, "{doc}");
    assert_eq!(
        doc["known_differences"]["applied"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

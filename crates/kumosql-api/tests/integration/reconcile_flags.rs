//! `--as-of`, `--key` and `--float-tolerance` on `semantic-parity`, and `--as-of` on
//! `reconcile-sql`. Nothing runs SQL; the invented tables are in the schema fixture.

use std::path::PathBuf;

use kumosql_api::{run, ReconcileFlags, Request};
use serde_json::Value;

fn schema() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../kumosql-cli/tests/fixtures/parity_analysis/schema.json")
}

fn parity(flags: ReconcileFlags) -> (i32, Value) {
    let output = run(
        &Request::SemanticParity {
            legacy_sql: "SELECT id, CAST(amount AS FLOAT64) AS net_sales FROM proj.raw.orders"
                .into(),
            replacement_sql: Some("SELECT id, amount AS raw_amount FROM proj.raw.orders".into()),
            columns: None,
            star: None,
            workbook: None,
            contracts: None,
            schema: Some(schema()),
            same_tie_breaking: false,
            congruence: false,
            shared_choice: false,
            admission: Default::default(),
            reconcile: flags,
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

#[test]
fn semantic_parity_without_flags_keeps_its_reconciliation_sql() {
    let (code, doc) = parity(ReconcileFlags::default());
    assert_eq!(code, 0, "{doc}");
    let sql = doc["reconciliation_sql"].as_str().unwrap();
    assert!(
        sql.starts_with("SELECT COUNTIF(COALESCE(left_counts.row_count, 0)"),
        "{sql}"
    );
    assert!(sql.contains("legacy_only_rows"));
    assert!(!sql.contains("--") && !sql.contains("SYSTEM_TIME"));
}

#[test]
fn semantic_parity_snapshot_pins_every_read_and_keeps_the_counts() {
    let (code, doc) = parity(ReconcileFlags {
        as_of: Some("2026-04-01 00:00:00 UTC".into()),
        ..Default::default()
    });
    assert_eq!(code, 0, "{doc}");
    let sql = doc["reconciliation_sql"].as_str().unwrap();
    kumosql_sql::validate_readonly_query(sql).unwrap();
    assert!(sql.contains("legacy_only_rows"));
    assert!(
        sql.starts_with("-- snapshot: FOR SYSTEM_TIME AS OF TIMESTAMP '2026-04-01 00:00:00 UTC'")
    );
    assert!(sql.matches("FOR SYSTEM_TIME AS OF TIMESTAMP").count() >= 3);
}

#[test]
fn semantic_parity_key_and_tolerance() {
    let (code, doc) = parity(ReconcileFlags {
        as_of: Some("auto".into()),
        key: vec!["id".into()],
        float_tolerance: Some("rel:1e-6".into()),
        ..Default::default()
    });
    assert_eq!(code, 0, "{doc}");
    let sql = doc["reconciliation_sql"].as_str().unwrap();
    kumosql_sql::validate_readonly_query(sql).unwrap();
    assert!(sql.contains("-- key: `id`"));
    assert!(sql.contains("FOR SYSTEM_TIME AS OF CURRENT_TIMESTAMP()"));
    // The schema does not type the output column, so the tolerance is not applied to it.
    assert!(sql.contains("compared exactly because their type is unknown: `net_sales`"));
}

#[test]
fn semantic_parity_refuses_bad_flags_without_sql() {
    for flags in [
        ReconcileFlags {
            float_tolerance: Some("1e-6".into()),
            ..Default::default()
        },
        ReconcileFlags {
            as_of: Some("yesterday".into()),
            ..Default::default()
        },
        ReconcileFlags {
            key: vec!["id".into()],
            float_tolerance: Some("pct:3".into()),
            ..Default::default()
        },
    ] {
        let (code, doc) = parity(flags);
        assert_ne!(code, 0, "{doc}");
    }
}

fn reconcile(as_of: Option<&str>) -> Value {
    let output = run(
        &Request::ReconcileSql {
            left: "proj.raw.orders".into(),
            right: "SELECT id, customer_id, amount, status FROM proj.raw.orders".into(),
            keys: vec!["id".into()],
            ignore: vec![],
            include_samples: false,
            sample_limit: 5,
            standalone: false,
            float_tolerance: kumosql_api::FloatArg::from_f64(1e-12).unwrap(),
            float_relative: kumosql_api::FloatArg::from_f64(1e-9).unwrap(),
            tolerance: None,
            mapping: Default::default(),
            schema: Some(schema()),
            as_of: as_of.map(str::to_string),
            known_differences: None,
            old_model: None,
            new_model: None,
        },
        false,
    );
    assert_eq!(output.exit_code, 0, "{}", output.stdout);
    serde_json::from_str(&output.stdout).unwrap()
}

#[test]
fn reconcile_sql_without_as_of_is_unchanged() {
    let doc = reconcile(None);
    let sql = doc["sql"].as_str().unwrap();
    assert!(sql.starts_with("WITH kumo_l AS ("), "{sql}");
    assert!(!sql.contains("SYSTEM_TIME"));
}

#[test]
fn reconcile_sql_as_of_pins_both_sides() {
    let doc = reconcile(Some("@as_of"));
    let sql = doc["sql"].as_str().unwrap();
    kumosql_sql::validate_readonly_query(sql).unwrap();
    assert!(
        sql.starts_with("-- snapshot: FOR SYSTEM_TIME AS OF @as_of\n"),
        "{sql}"
    );
    assert_eq!(
        sql.matches("FOR SYSTEM_TIME AS OF @as_of").count(),
        3,
        "{sql}"
    );
    assert!(doc["notes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n.as_str().unwrap().contains("FOR SYSTEM_TIME AS OF @as_of")));
    // The comparison itself is the same as without the pin.
    let plain = reconcile(None);
    assert_eq!(doc["compared"], plain["compared"]);
    assert_eq!(doc["keys"], plain["keys"]);
}

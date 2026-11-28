//! Audit-column proposals: a load timestamp that changed on every row while nothing else did is
//! proposed, never applied.
//!
//! Snapshots, fingerprint comparisons and reconcile runs are real tables on the pure-Rust
//! evaluator; the fingerprint and comparison SQL is the BigQuery SQL `compare-outputs` writes.

use std::collections::BTreeMap;

use kumosql_analysis::audit_columns::*;
use kumosql_analysis::data_profile::{table_from_records, Executor, LocalExecutor, Record};
use kumosql_analysis::fingerprint::{
    audit_column_suggestions, audit_suggestion_lines, compare_tables_sql, join_snapshots,
    summarize_comparison, table_fingerprint_sql,
};
use kumosql_analysis::reconcile::{reconcile, ReconcileExecutor, ReconcileOptions};
use serde_json::{json, Value as Json};

/// `n` orders loaded on `day`; with `stamp_rows`, the other rows keep the load time of day 2.
fn load(
    ex: &mut LocalExecutor,
    name: &str,
    day: u32,
    amounts: &[(i64, f64)],
    stamp_rows: Option<&[i64]>,
    n: i64,
) {
    let amounts: BTreeMap<i64, f64> = amounts.iter().cloned().collect();
    let rows: Vec<Record> = (1..=n)
        .map(|i| {
            let stamped = stamp_rows.map_or(true, |s| s.contains(&i));
            let loaded = format!("2026-11-{:02} 03:00:00", if stamped { day } else { 2 });
            [
                ("id".to_string(), json!(i)),
                (
                    "amount".to_string(),
                    json!(amounts.get(&i).copied().unwrap_or(i as f64 * 10.0)),
                ),
                ("status".to_string(), json!("paid")),
                ("_loaded_at".to_string(), json!(loaded)),
            ]
            .into_iter()
            .collect()
        })
        .collect();
    let (nodes, table) = table_from_records(&rows);
    ex.add_table(name, nodes, table);
}

/// `load` with the load time stored as text. The evaluator has no `TO_JSON_STRING` of a
/// TIMESTAMP or a FLOAT64 yet (amounts are whole numbers here), and fingerprint results carry no
/// types anyway: their proposals read the name.
fn load_text(ex: &mut LocalExecutor, name: &str, day: u32, amounts: &[(i64, i64)], n: i64) {
    use kumosql_analysis::data_profile::Node;
    use kumosql_eval::{EvalType, Table, Value};
    let amounts: BTreeMap<i64, i64> = amounts.iter().cloned().collect();
    let rows = (1..=n)
        .map(|i| {
            vec![
                Value::Int64(i),
                Value::Int64(amounts.get(&i).copied().unwrap_or(i * 10)),
                Value::String("paid".into()),
                Value::String(format!("2026-11-{day:02} 03:00:00")),
            ]
        })
        .collect();
    let columns = vec![
        ("id".to_string(), EvalType::Int64),
        ("amount".to_string(), EvalType::Int64),
        ("status".to_string(), EvalType::String),
        ("_loaded_at".to_string(), EvalType::String),
    ];
    let nodes = vec![
        Node::scalar("id", "INT64"),
        Node::scalar("amount", "INT64"),
        Node::scalar("status", "STRING"),
        Node::scalar("_loaded_at", "STRING"),
    ];
    ex.add_table(name, nodes, Table::new(columns, rows));
}

fn snapshot(ex: &mut LocalExecutor, name: &str) -> (Rows, BTreeMap<String, String>) {
    let rows = ex.run(&format!("SELECT * FROM `{name}`")).unwrap();
    let types = ex
        .columns(&format!("`{name}`"))
        .unwrap()
        .into_iter()
        .map(|c| (c.name, c.r#type))
        .collect();
    (rows_by_key(&rows, &["id"]).unwrap(), types)
}

// ------------------------------------------------------------------ row snapshots

#[test]
fn one_pair_of_snapshots_is_low_confidence() {
    let mut ex = LocalExecutor::new();
    load(&mut ex, "s1", 2, &[], None, 5);
    load(&mut ex, "s2", 3, &[], None, 5);
    let ((first, types), (second, _)) = (snapshot(&mut ex, "s1"), snapshot(&mut ex, "s2"));
    assert_eq!(types["_loaded_at"], "TIMESTAMP");
    let found = propose_from_rows(&first, &second, &types, MIN_ROWS);
    assert_eq!(found.len(), 1, "{found:?}");
    let c = &found[0];
    assert_eq!(
        (c.column.as_str(), c.confidence.as_str(), c.pairs),
        ("_loaded_at", "low", 1)
    );
    assert_eq!(c.evidence, "rows");
    assert!(c.reason.contains("every one of 5 rows"));
    assert!(!c.applied());
    assert_eq!(c.to_json("python")["applied"], false);
    assert_eq!(
        c.to_json("python")["suggested"],
        "ignore_columns=[\"_loaded_at\"]"
    );
    // Without types the values say it: every one an ISO timestamp.
    assert_eq!(
        propose_from_rows(&first, &second, &BTreeMap::new(), MIN_ROWS).len(),
        1
    );
}

#[test]
fn two_consecutive_agreeing_pairs_are_high_confidence() {
    let mut ex = LocalExecutor::new();
    for (name, day) in [("s1", 2), ("s2", 3), ("s3", 4)] {
        load(&mut ex, name, day, &[], None, 5);
    }
    let types = snapshot(&mut ex, "s1").1;
    let snaps: Vec<Rows> = ["s1", "s2", "s3"]
        .iter()
        .map(|n| snapshot(&mut ex, n).0)
        .collect();
    let found = propose_from_snapshots(&snaps, &types, MIN_ROWS);
    assert_eq!(found.len(), 1);
    assert_eq!((found[0].confidence.as_str(), found[0].pairs), ("high", 2));
    assert!(found[0].reason.contains("earlier pair"));
    // Only the last two pairs count: an earlier pair that disagrees leaves the proposal low.
    load(&mut ex, "s0", 1, &[(3, 0.0)], None, 5);
    let s0 = snapshot(&mut ex, "s0").0;
    let low = propose_from_snapshots(&[s0, snaps[0].clone(), snaps[1].clone()], &types, MIN_ROWS);
    assert_eq!(low.len(), 1);
    assert_eq!(low[0].confidence, "low");
    assert!(propose_from_snapshots(&snaps[..1], &types, MIN_ROWS).is_empty());
}

#[test]
fn a_column_that_changed_on_only_some_rows_is_not_proposed() {
    let mut ex = LocalExecutor::new();
    load(&mut ex, "s1", 2, &[], None, 5);
    load(&mut ex, "s2", 3, &[], Some(&[1, 2, 3]), 5);
    let ((first, types), (second, _)) = (snapshot(&mut ex, "s1"), snapshot(&mut ex, "s2"));
    assert!(propose_from_rows(&first, &second, &types, MIN_ROWS).is_empty());
}

#[test]
fn nothing_is_proposed_when_another_column_also_changed() {
    let mut ex = LocalExecutor::new();
    load(&mut ex, "s1", 2, &[], None, 5);
    load(&mut ex, "s2", 3, &[(4, 99.0)], None, 5);
    let ((first, types), (second, _)) = (snapshot(&mut ex, "s1"), snapshot(&mut ex, "s2"));
    assert!(propose_from_rows(&first, &second, &types, MIN_ROWS).is_empty());
    // A non-timestamp column that changed on every row is a real difference, not a load time.
    let shifted: Rows = first
        .iter()
        .map(|(k, r)| {
            let mut r = r.clone();
            r.insert("amount".into(), json!(r["amount"].as_f64().unwrap() + 1.0));
            (k.clone(), r)
        })
        .collect();
    assert!(propose_from_rows(&first, &shifted, &types, MIN_ROWS).is_empty());
    // Different keys, or too few rows, propose nothing either.
    let mut more = second.clone();
    more.insert("[99]".into(), second["[1]"].clone());
    assert!(propose_from_rows(&first, &more, &types, MIN_ROWS).is_empty());
    let one = |rows: &Rows| -> Rows {
        rows.iter()
            .take(1)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    };
    assert!(propose_from_rows(&one(&first), &one(&second), &types, MIN_ROWS).is_empty());
    // A repeated key is refused when the snapshot is built.
    let rows = vec![
        [("id".to_string(), json!(1))].into_iter().collect(),
        [("id".to_string(), json!(1))].into_iter().collect(),
    ];
    assert!(rows_by_key(&rows, &["id"]).is_err());
}

#[test]
fn timestamp_like_uses_type_then_values_then_name() {
    assert!(timestamp_like("anything", "TIMESTAMP WITH TIME ZONE", &[]));
    assert!(timestamp_like("x", "DATETIME", &[]));
    assert!(
        !timestamp_like("_loaded_at", "BIGINT", &[]),
        "a known non-time type is never proposed"
    );
    assert!(timestamp_like("etl_load_date", "DATE", &[]));
    assert!(!timestamp_like("order_date", "DATE", &[]));
    assert!(timestamp_like("ingested_at", "", &[]) && timestamp_like("etl_updated_at", "", &[]));
    assert!(!timestamp_like("amount", "", &[]));
    assert!(timestamp_like(
        "x",
        "",
        &[&json!("2026-11-02T03:00:00Z"), &Json::Null]
    ));
    assert!(
        !timestamp_like("loaded_at", "", &[&json!("yesterday")]),
        "values come before the name"
    );
    assert!(suggestion(&["x"], "elsewhere").is_err());
    assert_eq!(
        suggestion(&["a", "b"], "reconcile").unwrap(),
        "--ignore a,b"
    );
    assert_eq!(
        suggestion(&["a", "b"], "compare-outputs").unwrap(),
        "--ignore-column a --ignore-column b"
    );
}

// ------------------------------------------------------------------ fingerprint comparisons

fn columns() -> Vec<String> {
    ["id", "amount", "status", "_loaded_at"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

fn labelled(ex: &mut LocalExecutor, sql: &str) -> Vec<BTreeMap<String, Json>> {
    kumosql_sql::validate_readonly_query(sql).unwrap();
    ex.run(sql)
        .unwrap_or_else(|e| panic!("{e}\n{sql}"))
        .into_iter()
        .map(|mut r| {
            r.insert("model".into(), json!("orders"));
            r
        })
        .collect()
}

#[test]
fn a_comparison_proposes_from_checksums_and_a_second_run_confirms() {
    let mut ex = LocalExecutor::new();
    for (name, day) in [("b1", 2), ("a1", 3), ("b2", 4), ("a2", 5)] {
        load_text(&mut ex, name, day, &[], 5);
    }
    let cols = columns();
    let none = BTreeMap::new();
    let first = labelled(
        &mut ex,
        &compare_tables_sql("b1", "a1", Some(&cols), None, None, &none),
    );
    let diffs = summarize_comparison(&first);
    assert_eq!(diffs.len(), 1);
    assert_eq!(diffs[0].status, "mismatch");
    assert_eq!(diffs[0].mismatched_columns, vec!["_loaded_at".to_string()]);
    let found = propose_from_comparison(&first, MIN_ROWS);
    let low = &found["orders"][0];
    assert_eq!(
        (low.confidence.as_str(), low.evidence.as_str()),
        ("low", "checksums")
    );
    assert!(low.reason.contains("cannot show that every row changed"));
    assert_eq!(low.to_json("compare-outputs")["model"], "orders");
    let second = labelled(
        &mut ex,
        &compare_tables_sql("b2", "a2", Some(&cols), None, None, &none),
    );
    let high = confirm_by_model(&found, &propose_from_comparison(&second, MIN_ROWS));
    assert_eq!(
        (
            high["orders"][0].confidence.as_str(),
            high["orders"][0].pairs
        ),
        ("high", 2)
    );
    // Another column differing too: no proposal for that model.
    load_text(&mut ex, "a3", 3, &[(2, 0)], 5);
    let mixed = labelled(
        &mut ex,
        &compare_tables_sql("b1", "a3", Some(&cols), None, None, &none),
    );
    assert!(propose_from_comparison(&mixed, MIN_ROWS).is_empty());
}

#[test]
fn fingerprint_snapshots_and_the_summarize_lines() {
    let mut ex = LocalExecutor::new();
    for (name, day) in [("t0", 1), ("t1", 2), ("t2", 3)] {
        load_text(&mut ex, name, day, &[], 5);
    }
    let cols = columns();
    let none = BTreeMap::new();
    let mut snaps = Vec::new();
    for name in ["t0", "t1", "t2"] {
        // saved to a file and read back, as `compare-outputs summarize` reads them
        let rows = labelled(
            &mut ex,
            &table_fingerprint_sql(name, Some(&cols), None, None, &none),
        );
        let text = serde_json::to_string(&rows).unwrap();
        snaps.push(serde_json::from_str::<Vec<BTreeMap<String, Json>>>(&text).unwrap());
    }
    let joined = join_snapshots(&snaps[1], &snaps[2]);
    assert_eq!(
        propose_from_comparison(&joined, MIN_ROWS)
            .keys()
            .collect::<Vec<_>>(),
        ["orders"]
    );
    // One pair: a low-confidence suggestion; the comparison itself is unchanged (a mismatch).
    let diffs = summarize_comparison(&joined);
    assert_eq!(diffs[0].status, "mismatch");
    let lines = audit_suggestion_lines(&audit_column_suggestions(&snaps[1], Some(&snaps[2]), None));
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0]
        .starts_with("suggestion: orders: _loaded_at looks like an audit column (low confidence"));
    assert!(
        lines[0].contains("--ignore-column _loaded_at") && lines[0].contains("Nothing was applied")
    );
    // The snapshot before the first one makes the two pairs consecutive: high confidence.
    let confirmed = audit_suggestion_lines(&audit_column_suggestions(
        &snaps[1],
        Some(&snaps[2]),
        Some(&snaps[0]),
    ));
    assert!(
        confirmed[0].contains("(high confidence, two runs agree)"),
        "{confirmed:?}"
    );
    // Compare results confirmed by earlier compare results.
    let results = join_snapshots(&snaps[1], &snaps[2]);
    let earlier = join_snapshots(&snaps[0], &snaps[1]);
    let again = audit_column_suggestions(&results, None, Some(&earlier));
    assert_eq!(again["orders"][0].confidence, "high");
}

// ------------------------------------------------------------------ reconcile

#[test]
fn reconcile_suggests_ignore_in_its_result_and_applies_nothing() {
    let mut ex = LocalExecutor::new();
    load(&mut ex, "orders_v1", 2, &[], None, 40);
    // one real difference in 40 keys, under the 5% the rule allows
    load(&mut ex, "orders_v2", 9, &[(5, 51.0)], None, 40);
    let result = reconcile(
        "orders_v1",
        "orders_v2",
        &["id"],
        &mut ex,
        &ReconcileOptions::default(),
    )
    .unwrap();
    let data = result.to_json();
    let suggested = data["audit_column_suggestions"].as_array().unwrap();
    assert_eq!(suggested.len(), 1, "{data}");
    let s = &suggested[0];
    assert_eq!(
        (&s["column"], &s["confidence"], &s["evidence"]),
        (&json!("_loaded_at"), &json!("low"), &json!("counts"))
    );
    assert_eq!(s["suggested"], "--ignore _loaded_at");
    assert_eq!(s["applied"], false);
    assert!(s["reason"]
        .as_str()
        .unwrap()
        .contains("known-difference rule would explain whole rows"));
    // Nothing was applied: the column is still compared and every row still counts as different.
    assert!(data["compared_columns"]
        .as_array()
        .unwrap()
        .contains(&json!("_loaded_at")));
    assert_eq!(data["ignored_columns"], json!([]));
    assert_eq!(data["column_mismatches"]["_loaded_at"], 40);
    assert_eq!(data["unexplained_rows"], 40);
    // Following the suggestion by hand leaves the one real difference.
    let ignoring = ReconcileOptions {
        ignore: vec!["_loaded_at".into()],
        ..ReconcileOptions::default()
    };
    let followed = reconcile("orders_v1", "orders_v2", &["id"], &mut ex, &ignoring).unwrap();
    assert_eq!(followed.unexplained_rows, 1);
    assert!(followed.audit_column_suggestions.is_empty());
}

#[test]
fn reconcile_proposes_nothing_for_partial_or_mixed_differences() {
    let mut ex = LocalExecutor::new();
    load(&mut ex, "l1", 2, &[], None, 40);
    let first_30: Vec<i64> = (1..=30).collect();
    load(&mut ex, "r1", 9, &[], Some(&first_30), 40); // the load time differs on 30 of 40 keys only
    let options = ReconcileOptions::default();
    assert!(reconcile("l1", "r1", &["id"], &mut ex, &options)
        .unwrap()
        .audit_column_suggestions
        .is_empty());
    load(&mut ex, "r2", 9, &[(1, 0.0), (2, 0.0), (3, 0.0)], None, 40); // so do 3 amounts (7.5%)
    assert!(reconcile("l1", "r2", &["id"], &mut ex, &options)
        .unwrap()
        .audit_column_suggestions
        .is_empty());
    // The rule on counts alone: a non-timestamp column is never proposed, and the share is a
    // parameter.
    let counts = |n: u64, name: &str| BTreeMap::from([(name.to_string(), n)]);
    assert!(propose_from_reconcile(
        &[("batch".into(), "BIGINT".into())],
        &counts(100, "batch"),
        100,
        DEFAULT_SHARE,
        MIN_ROWS
    )
    .unwrap()
    .is_empty());
    let ts = [("_loaded_at".to_string(), "TIMESTAMP".to_string())];
    assert_eq!(
        propose_from_reconcile(&ts, &counts(96, "_loaded_at"), 100, DEFAULT_SHARE, MIN_ROWS)
            .unwrap()[0]["column"],
        "_loaded_at"
    );
    assert!(
        propose_from_reconcile(&ts, &counts(96, "_loaded_at"), 100, 0.99, MIN_ROWS)
            .unwrap()
            .is_empty()
    );
    assert!(propose_from_reconcile(&ts, &counts(96, "_loaded_at"), 100, 0.4, MIN_ROWS).is_err());
    assert!(
        propose_from_reconcile(&ts, &counts(1, "_loaded_at"), 1, DEFAULT_SHARE, MIN_ROWS)
            .unwrap()
            .is_empty()
    );
}

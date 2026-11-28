//! Saved equivalence declarations and crosswalk records (`/api/equivalences`, Settings > Solver).
//!
//! The store is [`kumosql_analysis::equivalences`]: the same `equivalences.json` (the `equal`
//! declarations a proof may assume) and `crosswalk.json` (the `differs` and `missing` records,
//! never read by a proof) in the data folder that KumoSQL (Python), the command line and the agent
//! server read and write. This module only adapts it to the UI's JSON requests and `String`
//! errors, so every rule (validation, conflicts, one-space-indented files written atomically, a file
//! that does not parse read as no entries) is the analysis crate's.
//!
//! * `GET /api/equivalences` ([`listing`]): `{"equivalences": [equal...], "crosswalk": [differs
//!   and missing...]}`, each entry with its `label`.
//! * `POST /api/equivalences` ([`add`]): save one entry.
//! * `POST /api/equivalences/remove`: `{"entry": ...}` removes exactly that entry, as `GET` listed
//!   it ([`remove_entry`], a row's Remove button); otherwise `{"right", "left"?, "status"?}`
//!   removes every entry of one status for a table ([`remove_status`]: `equal` when `status` is
//!   left out, every status when it is `null`), as `equivalence remove` does.

use std::path::Path;

use kumosql_analysis::equivalences as store;
use serde_json::Value;

pub use kumosql_analysis::equivalences::{
    ColumnPair, Equivalence, CROSSWALK_FILE, EQUAL_FILE, MAX_DECLARATIONS, MAX_EVIDENCE,
    MAX_EXPLANATION, STATUSES,
};

fn message(error: store::EquivalenceError) -> String {
    error.0
}

/// Validate one entry.
pub fn parse(item: &Value) -> Result<Equivalence, String> {
    store::parse(item).map_err(message)
}

/// The `equal` declarations: the only entries a proof may assume.
pub fn load(dir: &Path) -> Vec<Equivalence> {
    store::load(dir)
}

/// Every saved entry: the `equal` declarations, then the `differs` and `missing` records.
pub fn load_all(dir: &Path) -> Vec<Equivalence> {
    store::load_all(dir)
}

/// Save an entry; one that repeats or contradicts a saved one is refused.
pub fn add(dir: &Path, item: &Value) -> Result<Equivalence, String> {
    store::add(dir, item).map_err(message)
}

fn table<'a>(value: &'a Value, what: &str) -> Result<&'a str, String> {
    value
        .as_str()
        .ok_or_else(|| format!("{what} must be a table name"))
}

/// Remove the entries for `right` (for a table with no counterpart, the table it names). A
/// string `left` keeps only the entries from that table. `status`: `None` (left out of the
/// request) is `equal`, `Some(null)` every status, otherwise that status only.
pub fn remove_status(
    dir: &Path,
    right: &Value,
    left: &Value,
    status: Option<&Value>,
) -> Result<bool, String> {
    let right = table(right, "right")?;
    let left = match left {
        Value::Null => None,
        other => Some(table(other, "left")?),
    };
    let wanted = match status {
        None => Some("equal".to_string()),
        Some(Value::Null) => None,
        Some(value) => Some(store::status(value).map_err(message)?),
    };
    store::remove(dir, right, left, wanted.as_deref()).map_err(message)
}

/// [`remove_status`] with `null` meaning `equal` (the command line's `--status` left out).
pub fn remove(dir: &Path, right: &Value, left: &Value, status: &Value) -> Result<bool, String> {
    remove_status(dir, right, left, Some(status).filter(|s| !s.is_null()))
}

/// Remove exactly the one saved entry `entry` is (as [`load_all`] lists it); `false` when no
/// saved entry is exactly `entry` (it was removed or changed meanwhile).
pub fn remove_entry(dir: &Path, entry: &Value) -> Result<bool, String> {
    store::remove_entry(dir, entry).map_err(message)
}

/// `GET /api/equivalences`: the equal declarations and the crosswalk records, kept apart.
pub fn listing(dir: &Path) -> Value {
    store::listing(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn crosswalk(d: &Path) {
        add(
            d,
            &json!({"left": "old.orders", "right": "mart.orders", "columns": [["amt", "amount"]]}),
        )
        .unwrap();
        add(d, &json!({"left": "old.orders", "right": "mart.orders", "columns": [["ts", "ts_est"]], "status": "differs",
                       "explanation": "timezone_utc_vs_est", "evidence": "SELECT 1", "verified_at": "2026-11-20"})).unwrap();
        add(d, &json!({"left": "old.orders", "right": "mart.orders", "columns": [["note", "note_text"]], "status": "differs"})).unwrap();
        add(d, &json!({"left": "old.orders", "right": "mart.orders", "columns": [["legacy", null]], "status": "missing"})).unwrap();
        add(d, &json!({"left": "old.weekly", "right": null, "status": "missing", "explanation": "retired"})).unwrap();
    }

    #[test]
    fn saves_lists_and_removes() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let added = add(
            d,
            &json!({"left": "p.d.a", "right": "p.d.b", "columns": [["x", "y"]]}),
        )
        .unwrap();
        assert_eq!(added.right.as_deref(), Some("p.d.b"));
        assert_eq!(listing(d)["equivalences"][0]["right"], "p.d.b");
        assert!(remove(d, &json!("p.d.b"), &Value::Null, &Value::Null).unwrap());
        assert_eq!(listing(d)["equivalences"], json!([]));
    }

    #[test]
    fn crosswalk_records_are_kept_apart_and_removed_one_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        crosswalk(d);
        let listed = listing(d);
        assert_eq!(
            listed["equivalences"][0]["label"],
            "old.orders ≡ mart.orders (amt = amount)"
        );
        let records = listed["crosswalk"].as_array().unwrap().clone();
        let statuses: Vec<&str> = records
            .iter()
            .filter_map(|r| r["status"].as_str())
            .collect();
        assert_eq!(statuses, ["differs", "differs", "missing", "missing"]);
        assert_eq!(
            records[0]["label"],
            "old.orders differs from mart.orders (ts vs ts_est) [timezone_utc_vs_est]"
        );
        assert_eq!(
            (&records[0]["evidence"], &records[0]["verified_at"]),
            (&json!("SELECT 1"), &json!("2026-11-20"))
        );
        assert_eq!(records[3]["label"], "old.weekly has no counterpart");
        assert!(records[3]["right"].is_null());
        assert!(remove_entry(d, &records[0]).unwrap());
        assert!(!remove_entry(d, &records[0]).unwrap(), "already gone");
        let after = listing(d);
        let columns: Vec<&Value> = after["crosswalk"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| &r["columns"])
            .collect();
        assert_eq!(
            columns,
            [
                &json!([["note", "note_text"]]),
                &json!([["legacy", null]]),
                &json!([])
            ]
        );
        assert_eq!(after["equivalences"].as_array().unwrap().len(), 1);
        assert!(remove_entry(
            d,
            &json!({"left": "a", "right": "a", "columns": [["x", "y"]]})
        )
        .is_err());
        // a repeated or contradicting entry is refused
        assert!(add(
            d,
            &json!({"left": "old.orders", "right": "mart.orders", "columns": [["amt", "x"]]})
        )
        .is_err());
        assert!(add(
            d,
            &json!({"left": "old.weekly", "right": "new.weekly", "whole": true})
        )
        .is_err());
    }

    #[test]
    fn removing_by_table_takes_one_status_unless_status_is_null() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        crosswalk(d);
        let statuses = |d: &Path| -> Vec<String> {
            load_all(d)
                .into_iter()
                .map(|e| e.status)
                .collect::<Vec<_>>()
        };
        // left out: equal only (the older form of the request)
        assert!(remove_status(d, &json!("mart.orders"), &Value::Null, None).unwrap());
        assert_eq!(statuses(d), ["differs", "differs", "missing", "missing"]);
        assert!(remove_status(
            d,
            &json!("mart.orders"),
            &json!("old.orders"),
            Some(&json!("missing"))
        )
        .unwrap());
        assert_eq!(statuses(d), ["differs", "differs", "missing"]);
        // null: every status of that table
        assert!(remove_status(d, &json!("mart.orders"), &Value::Null, Some(&Value::Null)).unwrap());
        assert_eq!(statuses(d), ["missing"]);
        // the table with no counterpart is removed by its own name
        assert!(remove_status(
            d,
            &json!("old.weekly"),
            &Value::Null,
            Some(&json!("missing"))
        )
        .unwrap());
        assert!(load_all(d).is_empty());
        for (right, left, status) in [
            (json!(7), Value::Null, None),
            (json!("t"), json!(["x"]), None),
            (json!("t"), Value::Null, Some(json!("maybe"))),
            (json!("t"), Value::Null, Some(json!(3))),
        ] {
            assert!(remove_status(d, &right, &left, status.as_ref()).is_err());
        }
    }

    #[test]
    fn the_files_are_the_analysis_crates_and_kumosqls() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        crosswalk(d);
        // equal declarations and crosswalk records are kept in separate files, one-space indented
        let equal = std::fs::read_to_string(d.join(EQUAL_FILE)).unwrap();
        let records = std::fs::read_to_string(d.join(CROSSWALK_FILE)).unwrap();
        assert!(equal.starts_with("[\n {"), "{equal}");
        assert!(!equal.contains("differs") && records.contains("differs"));
        assert_eq!(
            store::load_all(d),
            load_all(d),
            "the analysis crate reads what the UI wrote"
        );
        // a file KumoSQL (Python) wrote: two-space indent, ASCII escapes; one bad entry reads as none
        std::fs::write(
            d.join(EQUAL_FILE),
            "[\n  {\"left\": \"a.b\", \"right\": \"c.d\", \"columns\": [[\"x\", \"y\"]], \"whole\": false, \"status\": \"equal\", \"explanation\": null, \"evidence\": \"caf\\u00e9\", \"verified_at\": null}\n]",
        )
        .unwrap();
        assert_eq!(load(d)[0].evidence.as_deref(), Some("café"));
        std::fs::write(
            d.join(EQUAL_FILE),
            r#"[{"left": "a.b", "right": "c.d", "whole": true}, {"left": "x"}]"#,
        )
        .unwrap();
        assert!(load(d).is_empty());
    }

    #[test]
    fn invalid_entries_are_refused() {
        for bad in [
            json!({"left": "a", "right": "b"}),
            json!({"left": "a", "right": "b", "whole": true, "explanation": "x"}),
            json!({"left": "a", "right": "b", "columns": [["x", "y"]], "verified_at": "2026-02-30"}),
            json!({"left": "a", "right": "b", "columns": [["x", "y"], ["x", "z"]]}),
            json!({"left": "-", "right": "", "status": "missing"}),
            json!({"left": "a", "right": "b", "status": "maybe", "columns": [["x", "y"]]}),
        ] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
    }
}

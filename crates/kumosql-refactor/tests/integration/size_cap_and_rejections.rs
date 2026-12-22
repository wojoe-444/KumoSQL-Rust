//! The cap on one table's SQL is an option with the old limit as its default, and the search
//! counts every rejected move by a stable reason code.

use kumosql_refactor::project_reduction::{reduce_queries, ReduceOptions};
use kumosql_refactor::table_minimizer::{
    effective_max_sql_bytes, minimize_tables, MinimizeOptions, TableMinimization,
    MAX_SQL_BYTES_CEILING, MAX_SQL_CHARS,
};
use serde_json::{json, Map, Value};

fn sources() -> Map<String, Value> {
    json!({"raw.orders": {"columns": {"id": "INT64", "amount": "INT64", "status": "STRING"}, "key": ["id"]}})
        .as_object()
        .unwrap()
        .clone()
}

fn input() -> Vec<(String, String)> {
    [
        ("stage", "SELECT id, amount, status FROM raw.orders WHERE status = 'paid'"),
        ("copy", "SELECT id, amount, status FROM raw.orders WHERE status = 'paid'"),
        ("unused", "SELECT id FROM raw.orders"),
        ("report", "SELECT s.id, c.amount FROM stage AS s JOIN copy AS c ON c.id = s.id WHERE s.amount > 10"),
    ]
    .iter()
    .map(|(n, s)| (n.to_string(), s.to_string()))
    .collect()
}

fn minimize(max_sql_bytes: Option<usize>) -> Result<TableMinimization, String> {
    let options = MinimizeOptions {
        sources: sources(),
        max_seconds: Some(120.0),
        max_sql_bytes,
        ..MinimizeOptions::default()
    };
    minimize_tables(&input(), &["report".into()], &options).map_err(|e| e.0)
}

fn count_of(result: &TableMinimization, code: &str) -> usize {
    result
        .rejections
        .by_reason
        .iter()
        .find(|r| r.code == code)
        .map_or(0, |r| r.count)
}

fn assert_consistent(result: &TableMinimization) {
    let sum: usize = result.rejections.by_reason.iter().map(|r| r.count).sum();
    assert_eq!(result.rejections.total, result.rejected);
    assert_eq!(result.rejections.total, sum);
    assert!(result.rejections.by_reason.iter().all(|r| r.count > 0));
    let sorted =
        result.rejections.by_reason.windows(2).all(|w| {
            w[0].count > w[1].count || (w[0].count == w[1].count && w[0].code < w[1].code)
        });
    assert!(sorted, "{:?}", result.rejections);
}

#[test]
fn the_default_cap_is_the_old_limit_and_is_reported() {
    assert_eq!(MAX_SQL_CHARS, 200_000);
    assert_eq!(effective_max_sql_bytes(None).unwrap(), 200_000);
    let default = minimize(None).unwrap();
    let explicit = minimize(Some(MAX_SQL_CHARS)).unwrap();
    assert_eq!(default.max_sql_bytes, 200_000);
    assert_eq!(default.to_json()["max_sql_bytes"], 200_000);
    // naming the default changes nothing
    assert_eq!(default.tables, explicit.tables);
    assert_eq!(default.moves, explicit.moves);
    assert_eq!(default.rejections, explicit.rejections);
    assert!(default.improved());
    assert_eq!(count_of(&default, "sql_too_large"), 0);
    assert_consistent(&default);
}

#[test]
fn a_tight_cap_rejects_every_move_with_the_size_reason_and_counts_it() {
    let result = minimize(Some(1)).unwrap();
    assert_eq!(result.max_sql_bytes, 1);
    assert!(result.rejected > 0);
    assert!(!result.improved());
    assert!(result.moves.is_empty());
    assert_consistent(&result);
    let json = result.to_json();
    assert_eq!(
        json["rejections"],
        json!({"total": result.rejected, "by_reason": [{"code": "sql_too_large", "count": result.rejected}]})
    );
    assert_eq!(json["max_sql_bytes"], 1);
    // the samples keep their text, unchanged
    let sample = &json["rejected_moves"][0];
    assert_eq!(sample["why"], "the SQL grew too large");
}

/// `d` and `g` are folded into `report` by moves the prover proves, but only with the declared key
/// of `raw.orders`: the default admission refuses a proof that rests on a declared fact.
fn keyed() -> Vec<(String, String)> {
    [
        ("d", "SELECT DISTINCT id FROM raw.orders"),
        (
            "g",
            "SELECT id, MAX(amount) AS amount FROM raw.orders GROUP BY id",
        ),
        (
            "report",
            "SELECT d.id, g.amount FROM d JOIN g ON g.id = d.id",
        ),
    ]
    .iter()
    .map(|(n, s)| (n.to_string(), s.to_string()))
    .collect()
}

fn minimize_keyed(max_sql_bytes: Option<usize>) -> TableMinimization {
    let options = MinimizeOptions {
        sources: sources(),
        max_seconds: Some(120.0),
        max_sql_bytes,
        ..MinimizeOptions::default()
    };
    minimize_tables(&keyed(), &["report".into()], &options).unwrap()
}

#[test]
fn a_loose_cap_admits_a_move_a_tight_cap_rejects() {
    let default = minimize_keyed(None);
    assert_eq!(default.moves, ["fold g into report"]);
    let tight = minimize_keyed(Some(120));
    assert!(tight.moves.is_empty());
    assert_eq!(tight.max_sql_bytes, 120);
    assert_eq!(count_of(&tight, "sql_too_large"), tight.rejected);
    // a cap above every table the search builds is the default
    let loose = minimize_keyed(Some(1_000));
    assert_eq!(loose.moves, default.moves);
    assert_eq!(loose.tables, default.tables);
    assert_eq!(loose.rejections, default.rejections);
}

#[test]
fn the_histogram_names_each_reason_most_frequent_first_and_is_deterministic() {
    // the default rejects four moves for the proof they rest on (a declared key)
    let default = minimize_keyed(None);
    assert_eq!(
        default.to_json()["rejections"],
        json!({"total": 4, "by_reason": [{"code": "proof_external_premise", "count": 4}]})
    );
    assert_consistent(&default);
    // a cap between the sizes of two candidates: two are too large, two reach the prover, one of
    // them with only the local proof
    let mixed = minimize_keyed(Some(150));
    assert_eq!(
        mixed.to_json()["rejections"],
        json!({"total": 4, "by_reason": [
            {"code": "sql_too_large", "count": 2},
            {"code": "proof_external_premise", "count": 1},
            {"code": "proof_inconclusive", "count": 1},
        ]})
    );
    assert_consistent(&mixed);
    // equal inputs give an equal histogram, however often it is run
    for cap in [None, Some(150), Some(120)] {
        assert_eq!(
            minimize_keyed(cap).to_json()["rejections"],
            minimize_keyed(cap).to_json()["rejections"]
        );
    }
    // the totals cover every rejected move, not just the samples
    assert!(mixed.rejected_moves.len() <= mixed.rejections.total);
    // no SQL or table name reaches a code
    for reason in &mixed.rejections.by_reason {
        assert!(
            reason
                .code
                .chars()
                .all(|c| c.is_ascii_lowercase() || c == '_'),
            "{}",
            reason.code
        );
    }
}

#[test]
fn a_cap_outside_the_range_is_refused() {
    for bad in [0, MAX_SQL_BYTES_CEILING + 1, usize::MAX] {
        assert!(effective_max_sql_bytes(Some(bad)).is_err(), "{bad}");
        assert!(minimize(Some(bad)).is_err(), "{bad}");
    }
    assert_eq!(effective_max_sql_bytes(Some(1)).unwrap(), 1);
    assert_eq!(
        effective_max_sql_bytes(Some(MAX_SQL_BYTES_CEILING)).unwrap(),
        MAX_SQL_BYTES_CEILING
    );
}

#[test]
fn a_resumed_search_has_the_histogram_of_an_uninterrupted_one() {
    let base = |attempts: u64, resume| MinimizeOptions {
        sources: sources(),
        max_seconds: Some(120.0),
        max_attempts: Some(attempts),
        max_sql_bytes: Some(1),
        resume,
        ..MinimizeOptions::default()
    };
    let run =
        |options: &MinimizeOptions| minimize_tables(&input(), &["report".into()], options).unwrap();
    let whole = run(&base(4, None));
    let first = run(&base(2, None));
    let resumed = run(&base(4, Some(first.search.clone())));
    assert_eq!(first.rejections.total, first.rejected);
    assert_eq!(resumed.rejections, whole.rejections);
    assert_consistent(&resumed);
    // a state of another cap is not resumed
    let other = MinimizeOptions {
        max_sql_bytes: Some(2),
        ..base(4, Some(first.search.clone()))
    };
    assert!(minimize_tables(&input(), &["report".into()], &other).is_err());
}

#[test]
fn a_saved_state_without_reasons_counts_its_rejections_as_unclassified() {
    let first = {
        let options = MinimizeOptions {
            sources: sources(),
            max_attempts: Some(2),
            max_sql_bytes: Some(1),
            ..MinimizeOptions::default()
        };
        minimize_tables(&input(), &["report".into()], &options).unwrap()
    };
    let mut saved = first.search.to_json();
    saved.as_object_mut().unwrap().remove("rejection_counts");
    let saved = kumosql_refactor::table_minimizer::SearchState::from_json(&saved).unwrap();
    let options = MinimizeOptions {
        sources: sources(),
        max_attempts: Some(2),
        max_sql_bytes: Some(1),
        resume: Some(saved),
        ..MinimizeOptions::default()
    };
    let resumed = minimize_tables(&input(), &["report".into()], &options).unwrap();
    assert_eq!(count_of(&resumed, "unclassified"), first.rejected);
    assert_consistent(&resumed);
}

fn project() -> Vec<(String, String)> {
    [
        (
            "stage",
            "SELECT id, amount, status FROM orders WHERE status = 'paid'",
        ),
        ("unused", "SELECT id FROM orders"),
        ("report", "SELECT id, amount FROM stage WHERE amount > 10"),
    ]
    .iter()
    .map(|(n, s)| (n.to_string(), s.to_string()))
    .collect()
}

fn schema() -> kumosql_pipeline::SourceSchema {
    let mut cols = indexmap::IndexMap::new();
    for name in ["id", "amount"] {
        cols.insert(name.to_string(), "INT64".to_string());
    }
    cols.insert("status".to_string(), "STRING".to_string());
    std::collections::BTreeMap::from([("orders".to_string(), cols)])
}

#[test]
fn reduce_reports_the_cap_and_the_full_histogram() {
    let run = |cap: Option<usize>| {
        let options = ReduceOptions {
            max_seconds: 600.0,
            max_sql_bytes: cap,
            ..ReduceOptions::default()
        };
        reduce_queries(project(), &["report".to_string()], Some(schema()), &options).unwrap()
    };
    let default = run(None);
    let json = default.to_json();
    assert_eq!(json["max_sql_bytes"], 200_000);
    assert_eq!(default.rejections.total, default.rejected);
    assert_eq!(json["rejections"]["total"], default.rejected);

    let tight = run(Some(1));
    assert_eq!(tight.max_sql_bytes, 1);
    assert!(tight.rejected > 0);
    assert_eq!(tight.rejections.total, tight.rejected);
    assert_eq!(tight.rejections.by_reason.len(), 1);
    assert_eq!(tight.rejections.by_reason[0].code, "sql_too_large");
    // more moves are rejected than the samples keep
    assert!(tight.rejected_moves.len() <= tight.rejected);
    // the same input twice gives the same histogram
    assert_eq!(
        run(Some(1)).to_json()["rejections"],
        tight.to_json()["rejections"]
    );

    let bad = ReduceOptions {
        max_sql_bytes: Some(0),
        ..ReduceOptions::default()
    };
    assert!(reduce_queries(project(), &["report".to_string()], Some(schema()), &bad).is_err());
}

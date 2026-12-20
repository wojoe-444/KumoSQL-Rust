//! Folding a table into a reader that reads it more than once gives that reader one shared WITH
//! table, not a copy of the folded body at every read. A reader that reads it once keeps the
//! derived table. Every fold is still proved.

use kumosql_refactor::sqltools::inline_into;
use kumosql_refactor::table_minimizer::{minimize_tables, MinimizeOptions, TableMinimization};
use serde_json::{json, Map, Value};

const STAGE: &str =
    "SELECT status, MAX(amount) AS total, COUNT(*) AS n FROM raw.orders WHERE id > 0 GROUP BY status";

fn sources() -> Map<String, Value> {
    json!({"raw.orders": {"columns": {"id": "INT64", "amount": "INT64", "status": "STRING"}}})
        .as_object()
        .unwrap()
        .clone()
}

fn run(tables: &[(&str, &str)], protected: &[&str]) -> TableMinimization {
    let tables: Vec<(String, String)> = tables
        .iter()
        .map(|(n, s)| (n.to_string(), s.to_string()))
        .collect();
    let protected: Vec<String> = protected.iter().map(|p| p.to_string()).collect();
    let options = MinimizeOptions {
        sources: sources(),
        max_seconds: Some(120.0),
        ..MinimizeOptions::default()
    };
    minimize_tables(&tables, &protected, &options).unwrap()
}

fn count(text: &str, needle: &str) -> usize {
    text.matches(needle).count()
}

fn resolve(name: &str) -> Option<String> {
    ["raw.orders", "stage"]
        .into_iter()
        .find(|k| k.eq_ignore_ascii_case(name))
        .map(str::to_string)
}

#[test]
fn a_reader_joining_a_folded_table_twice_gets_one_shared_with_table() {
    let report = "SELECT a.status, a.total, b.n FROM stage AS a JOIN stage AS b ON a.status = b.status WHERE a.total > 10";
    let result = run(&[("stage", STAGE), ("report", report)], &["report"]);
    assert_eq!(result.moves, ["fold stage into report (shared WITH)"]);
    assert!(
        result.score <= result.original_score,
        "{} > {}",
        result.score,
        result.original_score
    );
    assert!(
        result.proofs.values().all(|p| p.holds()),
        "{:?}",
        result.proofs
    );
    assert_eq!(result.removed, ["stage"]);
    let sql = &result.tables["report"];
    assert_eq!(count(sql, "WITH"), 1, "{sql}");
    assert_eq!(
        count(sql, "MAX(amount)"),
        1,
        "the body is written once: {sql}"
    );
    assert_eq!(count(sql, "FROM raw.orders"), 1, "{sql}");
    // smaller than the same fold with a copy of the body at each read
    let copies = inline_into(report, "stage", STAGE, &resolve).unwrap();
    assert_eq!(count(&copies, "MAX(amount)"), 2);
    assert!(
        sql.len() < copies.len(),
        "{} !< {}",
        sql.len(),
        copies.len()
    );
}

#[test]
fn the_shared_table_joins_the_readers_own_with_clause() {
    let report = "WITH big AS (SELECT status FROM stage WHERE total > 10) SELECT a.status, b.n FROM big AS a JOIN stage AS b ON a.status = b.status";
    let result = run(&[("stage", STAGE), ("report", report)], &["report"]);
    assert!(
        result.proofs.values().all(|p| p.holds()),
        "{:?}",
        result.proofs
    );
    let sql = &result.tables["report"];
    assert_eq!(count(sql, "WITH"), 1, "one WITH clause: {sql}");
    assert_eq!(count(sql, "MAX(amount)"), 1, "{sql}");
}

#[test]
fn the_same_tables_give_the_same_answer_every_time() {
    let report =
        "SELECT a.status, a.total, b.n FROM stage AS a JOIN stage AS b ON a.status = b.status";
    let first = run(&[("stage", STAGE), ("report", report)], &["report"]);
    let second = run(&[("stage", STAGE), ("report", report)], &["report"]);
    assert_eq!(first.tables, second.tables);
    assert_eq!(first.moves, second.moves);
}

#[test]
fn excluding_a_fold_also_excludes_its_shared_with_form() {
    let report = "SELECT a.status, a.total, b.n FROM stage AS a JOIN stage AS b ON a.status = b.status WHERE a.total > 10";
    let tables: Vec<(String, String)> = [("stage", STAGE), ("report", report)]
        .iter()
        .map(|(n, s)| (n.to_string(), s.to_string()))
        .collect();
    let options = MinimizeOptions {
        sources: sources(),
        max_seconds: Some(120.0),
        // the one-table fold and the all-tables fold (which is a move of its own)
        exclude_moves: vec![
            "fold stage into report".into(),
            "fold every unprotected table into its readers".into(),
        ],
        ..MinimizeOptions::default()
    };
    let result = minimize_tables(&tables, &["report".to_string()], &options).unwrap();
    assert!(result.moves.is_empty(), "{:?}", result.moves);
    assert_eq!(result.tables["report"], report);
    assert!(
        result
            .excluded_moves
            .iter()
            .all(|m| m["status"] == "excluded"),
        "{:?}",
        result.excluded_moves
    );
}

#[test]
fn a_state_saved_before_shared_with_tables_is_refused() {
    let report = "SELECT a.status, b.n FROM stage AS a JOIN stage AS b ON a.status = b.status";
    let first = run(&[("stage", STAGE), ("report", report)], &["report"]);
    let mut saved = first.search.clone();
    saved.problem = "0".repeat(64);
    let tables: Vec<(String, String)> = [("stage", STAGE), ("report", report)]
        .iter()
        .map(|(n, s)| (n.to_string(), s.to_string()))
        .collect();
    let options = MinimizeOptions {
        sources: sources(),
        resume: Some(saved),
        ..MinimizeOptions::default()
    };
    let error = minimize_tables(&tables, &["report".to_string()], &options).unwrap_err();
    assert!(
        error.0.contains("belongs to other tables or options"),
        "{}",
        error.0
    );
    // its own state resumes
    let again = MinimizeOptions {
        sources: sources(),
        resume: Some(first.search.clone()),
        ..MinimizeOptions::default()
    };
    let resumed = minimize_tables(&tables, &["report".to_string()], &again).unwrap();
    assert_eq!(resumed.tables, first.tables);
}

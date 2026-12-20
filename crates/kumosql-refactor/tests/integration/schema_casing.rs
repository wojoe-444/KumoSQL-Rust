//! Column names are case-insensitive in BigQuery: a schema that spells a column or a table
//! differently from the SQL describes the same column or table, not a second one and not a clash.
//! SQL that itself defines two output columns differing only in case is still not folded.

use kumosql_pipeline::SourceSchema;
use kumosql_refactor::project_reduction::{reduce_queries, ProjectReduction, ReduceOptions};
use kumosql_refactor::table_minimizer::{minimize_tables, MinimizeOptions, TableMinimization};
use serde_json::{json, Value};

const JOIN: &str =
    "SELECT s.UserId, c.amount FROM p.d.stage AS s JOIN p.d.copy AS c ON c.userid = s.userid";

fn schema(table: &str, columns: &[(&str, &str)]) -> SourceSchema {
    let mut s = SourceSchema::new();
    s.insert(
        table.to_string(),
        columns
            .iter()
            .map(|(c, t)| (c.to_string(), t.to_string()))
            .collect(),
    );
    s
}

/// Two identical stages that spell the schema's `UserId` as `userid` and `USERID`, and a report
/// that joins them.
fn models(report: &str) -> Vec<(String, String)> {
    vec![
        (
            "p.d.stage".to_string(),
            "SELECT userid, amount FROM p.raw.events WHERE amount > 0".to_string(),
        ),
        (
            "p.d.copy".to_string(),
            "SELECT USERID, amount FROM p.raw.events WHERE amount > 0".to_string(),
        ),
        ("p.d.report".to_string(), report.to_string()),
    ]
}

fn reduce(table: &str) -> ProjectReduction {
    reduce_queries(
        models(JOIN),
        &["p.d.report".to_string()],
        Some(schema(table, &[("UserId", "INT64"), ("Amount", "INT64")])),
        &ReduceOptions {
            max_seconds: 60.0,
            ..ReduceOptions::default()
        },
    )
    .unwrap()
}

fn minimize(table: &str) -> TableMinimization {
    let sources: Value = json!({table: {"columns": {"UserId": "INT64", "Amount": "INT64"}}});
    let options = MinimizeOptions {
        sources: sources.as_object().unwrap().clone(),
        max_seconds: Some(60.0),
        ..MinimizeOptions::default()
    };
    minimize_tables(&models(JOIN), &["p.d.report".to_string()], &options).unwrap()
}

fn assert_folded(moves: &[String], rejections: &Value) {
    assert_eq!(
        moves,
        [
            "merge p.d.stage into p.d.copy",
            "fold p.d.copy into p.d.report"
        ]
    );
    assert_eq!(rejections["total"], 0, "{rejections}");
}

#[test]
fn reduce_matches_a_schema_column_to_sql_that_spells_it_differently() {
    let r = reduce("p.raw.events");
    assert!(r.verified, "{}", r.to_json());
    assert_folded(&r.moves, &r.to_json()["rejections"]);
    let sql = r.to_json()["patch"].to_string() + &r.to_json()["diff"].to_string();
    assert!(!sql.contains("ambiguous"), "{sql}");
}

#[test]
fn reduce_takes_a_schema_table_spelled_differently_from_the_sql_as_one_table() {
    let r = reduce("P.Raw.Events");
    assert!(r.verified, "{}", r.to_json());
    assert_folded(&r.moves, &r.to_json()["rejections"]);
}

#[test]
fn minimize_matches_a_schema_column_to_sql_that_spells_it_differently() {
    let r = minimize("p.raw.events");
    let j = r.to_json();
    let moves: Vec<String> = serde_json::from_value(j["moves"].clone()).unwrap();
    assert_folded(&moves, &j["rejections"]);
    assert_eq!(r.proofs["p.d.report"].status, "proved");
}

#[test]
fn minimize_takes_a_schema_table_spelled_differently_from_the_sql_as_one_table() {
    let r = minimize("P.RAW.events");
    let j = r.to_json();
    let moves: Vec<String> = serde_json::from_value(j["moves"].clone()).unwrap();
    assert_folded(&moves, &j["rejections"]);
}

#[test]
fn a_source_that_lists_a_column_in_two_spellings_keeps_one_entry() {
    let sources: Value = json!({"p.raw.events": {"columns": {
        "UserId": "INT64", "userid": "INT64", "Amount": "INT64"
    }}});
    let options = MinimizeOptions {
        sources: sources.as_object().unwrap().clone(),
        max_seconds: Some(60.0),
        ..MinimizeOptions::default()
    };
    let r = minimize_tables(&models(JOIN), &["p.d.report".to_string()], &options).unwrap();
    let j = r.to_json();
    let moves: Vec<String> = serde_json::from_value(j["moves"].clone()).unwrap();
    assert_folded(&moves, &j["rejections"]);
}

fn clash_options() -> MinimizeOptions {
    let sources: Value =
        json!({"p.raw.events": {"columns": {"UserId": "INT64", "Amount": "INT64"}}});
    MinimizeOptions {
        sources: sources.as_object().unwrap().clone(),
        max_seconds: Some(60.0),
        ..MinimizeOptions::default()
    }
}

fn folds(stage: &str) -> bool {
    let input = vec![
        ("p.d.stage".to_string(), stage.to_string()),
        (
            "p.d.report".to_string(),
            "SELECT a FROM p.d.stage".to_string(),
        ),
    ];
    let r = minimize_tables(&input, &["p.d.report".to_string()], &clash_options()).unwrap();
    r.moves.iter().any(|m| m.contains("fold p.d.stage"))
}

#[test]
fn sql_that_defines_two_columns_differing_only_in_case_is_still_flagged() {
    // control: the same stage with distinct names folds into its reader
    assert!(folds("SELECT userid AS a, amount AS b FROM p.raw.events"));
    // `a` and `A` are one name in BigQuery, so the stage is not folded away
    assert!(!folds("SELECT userid AS a, amount AS A FROM p.raw.events"));
}

#[test]
fn reduce_ignores_uppercase_schema_entries_for_project_models() {
    let mut s = schema("P.RAW.EVENTS", &[("UserId", "INT64"), ("Amount", "INT64")]);
    // Warehouse snapshots commonly include materialized models with uppercase names.
    s.insert(
        "P.D.STAGE".to_string(),
        [
            ("UserId".to_string(), "INT64".to_string()),
            ("Amount".to_string(), "INT64".to_string()),
        ]
        .into_iter()
        .collect(),
    );
    s.insert(
        "P.D.COPY".to_string(),
        [
            ("UserId".to_string(), "INT64".to_string()),
            ("Amount".to_string(), "INT64".to_string()),
        ]
        .into_iter()
        .collect(),
    );
    let r = reduce_queries(
        models(JOIN),
        &["p.d.report".to_string()],
        Some(s),
        &ReduceOptions {
            max_seconds: 60.0,
            ..ReduceOptions::default()
        },
    )
    .unwrap();
    assert!(r.verified, "{}", r.to_json());
    assert_folded(&r.moves, &r.to_json()["rejections"]);
}

#[test]
fn genuine_same_project_model_case_collision_is_still_flagged() {
    let input = vec![
        (
            "p.d.stage".to_string(),
            "SELECT userid, amount FROM p.raw.events WHERE amount > 0".to_string(),
        ),
        (
            "p.d.Stage".to_string(),
            "SELECT userid, amount FROM p.raw.events WHERE amount > 1".to_string(),
        ),
        (
            "p.d.report".to_string(),
            "SELECT userid, amount FROM p.d.stage".to_string(),
        ),
    ];
    let r = minimize_tables(&input, &["p.d.report".to_string()], &clash_options()).unwrap();
    let j = r.to_json();
    assert!(
        j["rejections"]["by_reason"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|item| item["code"] == "ambiguous_names")
            || r.moves.is_empty(),
        "{j}"
    );
}

#[test]
fn unchanged_unrelated_model_with_unknown_columns_does_not_block_folding() {
    let input = vec![
        (
            "p.d.stage".to_string(),
            "SELECT id, amount FROM p.raw.orders WHERE amount > 0".to_string(),
        ),
        (
            "p.d.report".to_string(),
            "SELECT id, amount FROM p.d.stage".to_string(),
        ),
        (
            "p.d.unrelated".to_string(),
            "SELECT * FROM p.raw.mystery_source".to_string(),
        ),
    ];
    let options = MinimizeOptions {
        max_seconds: Some(60.0),
        ..MinimizeOptions::default()
    };
    let r = minimize_tables(
        &input,
        &["p.d.report".to_string(), "p.d.unrelated".to_string()],
        &options,
    )
    .unwrap();
    assert_eq!(r.moves, ["fold p.d.stage into p.d.report"]);
    assert_eq!(r.proofs["p.d.unrelated"].status, "unchanged");
    assert_eq!(r.to_json()["rejections"]["total"], 0);
}

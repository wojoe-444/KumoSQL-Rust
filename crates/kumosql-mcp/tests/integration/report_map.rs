//! The `report_map` MCP tool, offline, on the synthetic report-map fixture.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use kumosql_mcp::project::{Project, Settings};
use kumosql_pipeline::{load_sqlx_project, SchemaFile};
use serde_json::{json, Value};

use super::common::call;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../kumosql-analysis/tests/fixtures/report_map")
}

/// The server as `--malloy` starts it, on the fixture.
fn project(malloy: Vec<PathBuf>) -> Project {
    let root = fixture();
    let schema = SchemaFile::load(root.join("schema.json")).unwrap();
    let pipeline = load_sqlx_project(&root, Some(schema.to_source_schema())).unwrap();
    let settings = Settings {
        root: Some(root),
        malloy,
        ..Settings::default()
    };
    Project::new(pipeline, Arc::new(settings))
}

#[test]
fn report_map_answers_every_fixture_report_within_the_bound() {
    let p = project(vec![fixture().join("malloy")]);
    for report in [
        "daily_sales",
        "web_traffic",
        "cash_movements",
        "regional_orders",
    ] {
        let (answer, failed) = call(
            &p,
            "report_map",
            json!({"report": report, "schema": "schema.json", "include_sql": true, "max_bytes": 20000}),
        );
        assert!(!failed, "{report}: {answer}");
        assert!(answer.to_string().len() <= 20_000, "{report}: {answer}");
        assert_eq!(answer["executed"], false, "{report}: {answer}");
        assert_eq!(
            answer["draft_check"]["compiles"], true,
            "{report}: {answer}"
        );
        let sql = answer["reconciliation"]["sql"]
            .as_str()
            .unwrap_or_else(|| panic!("{report}: no comparison query: {answer}"));
        kumosql_sql::validation::validate_generated_readonly_query(sql)
            .unwrap_or_else(|e| panic!("{report}: the query must come whole: {e}\n{sql}"));

        // the default answer stays small and says how to get the SQL
        let (small, failed) = call(
            &p,
            "report_map",
            json!({"report": report, "schema": "schema.json"}),
        );
        assert!(!failed, "{report}: {small}");
        assert!(small["answer"].is_string(), "{report}: {small}");
        assert!(
            small["reconciliation"]["sql"].is_null(),
            "{report}: {small}"
        );
    }
}

#[test]
fn report_map_explains_a_missing_schema_and_refuses_what_it_cannot_read() {
    let p = project(vec![fixture().join("malloy")]);
    let (answer, failed) = call(
        &p,
        "report_map",
        json!({"report": "daily_sales", "max_bytes": 20000}),
    );
    assert!(!failed, "{answer}");
    assert!(
        answer["reconciliation"]["missing_input"]
            .as_str()
            .unwrap()
            .contains("schema"),
        "{answer}"
    );

    let refused = |args: Value, message: &str| {
        let (answer, failed) = call(&p, "report_map", args.clone());
        assert!(failed, "{args}: {answer}");
        assert!(answer.to_string().contains(message), "{args}: {answer}");
    };
    refused(json!({"report": "nothing"}), "not a model of the project");
    refused(
        json!({"report": "daily_sales", "models": "no_such_folder"}),
        "no such folder",
    );
    refused(
        json!({"report": "daily_sales", "models": "../../../src"}),
        "no such folder",
    );
    refused(json!({"report": "daily_sales", "top": 0}), "top");

    // without --malloy the folder has to be named
    let bare = project(Vec::new());
    let (answer, failed) = call(&bare, "report_map", json!({"report": "daily_sales"}));
    assert!(failed, "{answer}");
    let (answer, failed) = call(
        &bare,
        "report_map",
        json!({"report": "daily_sales", "models": "malloy"}),
    );
    assert!(!failed, "{answer}");
}

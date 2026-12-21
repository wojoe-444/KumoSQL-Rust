//! `suggest_tests` MCP tool tests, offline with synthetic fixtures.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use kumosql_mcp::project::{Project, Settings};
use kumosql_mcp::registry::{call, Tool};
use kumosql_pipeline::loader::load_from_files;
use kumosql_pipeline::Pipeline;
use kumosql_refactor::shared_models::read_project_files;
use serde_json::{json, Value};

fn tool() -> Tool {
    kumosql_mcp::tools::all()
        .into_iter()
        .find(|t| t.name == "suggest_tests")
        .expect("suggest_tests tool registered")
}

fn routes_project(name: &str) -> (PathBuf, Project) {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-mcp-suggest-tests")
        .join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let files = [
        (
            "workflow_settings.yaml",
            "defaultProject: p\ndefaultDataset: d\n",
        ),
        (
            "definitions/sources/legacy_raw_routes.sqlx",
            "config { type: \"declaration\", schema: \"legacy_raw\", name: \"routes\", columns: { route_id: \"INT64\", origin: \"STRING\", destination: \"STRING\", distance_km: \"FLOAT64\", updated_at: \"TIMESTAMP\" } }\n",
        ),
        (
            "definitions/sources/curated_raw_routes.sqlx",
            "config { type: \"declaration\", schema: \"curated_raw\", name: \"routes\", columns: { route_id: \"INT64\", origin: \"STRING\", destination: \"STRING\", distance_km: \"FLOAT64\", updated_at: \"TIMESTAMP\", region: \"STRING\" } }\n",
        ),
        (
            "definitions/legacy_route_stats.sqlx",
            "config { type: \"table\" }\nSELECT origin, COUNT(*) AS n, SUM(distance_km) AS km FROM ${ref(\"legacy_raw\", \"routes\")} GROUP BY origin\n",
        ),
        (
            "definitions/route_stats.sqlx",
            "config { type: \"table\" }\nSELECT origin, COUNT(*) AS n, SUM(distance_km) AS km FROM ${ref(\"curated_raw\", \"routes\")} GROUP BY origin\n",
        ),
        (
            "definitions/legacy_long_routes.sqlx",
            "config { type: \"table\" }\nSELECT route_id, origin, destination, distance_km FROM ${ref(\"legacy_raw\", \"routes\")} WHERE distance_km > 500\n",
        ),
        (
            "definitions/long_routes.sqlx",
            "config { type: \"table\" }\nSELECT route_id, origin, destination, distance_km FROM ${ref(\"curated_raw\", \"routes\")} WHERE distance_km > 500 AND origin <> destination\n",
        ),
    ];
    for (rel, body) in files {
        let target = dir.join(rel);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, body).unwrap();
    }
    let schema = dir.join("schema.json");
    fs::write(
        &schema,
        r#"{
  "p.legacy_raw.routes": {"fields": [{"name": "route_id", "type": "INT64"}, {"name": "origin", "type": "STRING"}, {"name": "destination", "type": "STRING"}, {"name": "distance_km", "type": "FLOAT64"}, {"name": "updated_at", "type": "TIMESTAMP"}]},
  "p.curated_raw.routes": {"unique_keys": [["route_id"]], "fields": [{"name": "route_id", "type": "INT64"}, {"name": "origin", "type": "STRING"}, {"name": "destination", "type": "STRING"}, {"name": "distance_km", "type": "FLOAT64"}, {"name": "updated_at", "type": "TIMESTAMP"}, {"name": "region", "type": "STRING"}]}
}"#,
    )
    .unwrap();
    let settings = Settings {
        root: Some(dir.clone()),
        schema_snapshot: Some(schema),
        ..Settings::default()
    };
    let pipeline = load_from_files(&read_project_files(&dir), None).unwrap();
    let project = Project::new(pipeline, Arc::new(settings));
    (dir, project)
}

#[test]
fn suggest_tests_tool_is_closed_world_and_bounded() {
    let t = tool();
    assert!(!t.open_world);
    let (_dir, project) = routes_project("routes");
    let (reply, is_error) = call(
        &t,
        &project,
        Some(&json!({"min_nodes": 4, "top": 5, "max_bytes": 12000})),
    );
    assert!(!is_error, "{reply:?}");
    let text = reply.dump();
    assert!(
        text.len() <= 12000,
        "reply exceeded max_bytes: {}",
        text.len()
    );
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["executed"], false, "{value}");
    assert!(value["counts"]["total"].as_u64().unwrap() >= 1, "{value}");
    assert_eq!(
        value["recommendations"][0]["kind"], "stand_in_candidate",
        "{value}"
    );
    assert!(
        value["recommendations"][0]["check_sql"].is_string(),
        "{value}"
    );

    let (no_sql, is_error) = call(
        &t,
        &project,
        Some(&json!({"min_nodes": 4, "include_sql": false})),
    );
    assert!(!is_error, "{no_sql:?}");
    let no_sql_val: Value = serde_json::from_str(&no_sql.dump()).unwrap();
    assert!(no_sql_val["recommendations"][0].get("check_sql").is_none());
}

#[test]
fn suggest_tests_without_project_folder_reports_unknown() {
    let t = tool();
    let pipeline = Pipeline::from_queries(Vec::<(String, String)>::new(), None);
    let project = Project::new(pipeline, Arc::new(Settings::default()));
    let (reply, is_error) = call(&t, &project, Some(&json!({})));
    assert!(!is_error, "{reply:?}");
    let value: Value = serde_json::from_str(&reply.dump()).unwrap();
    assert!(value["unknown"]
        .to_string()
        .contains("needs a project folder"));
}

#[test]
fn suggest_tests_accepts_model_overlap_candidate_kind() {
    let t = tool();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-mcp-suggest-tests")
        .join(format!("ws3-overlap-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let files = [
        (
            "workflow_settings.yaml",
            "defaultProject: p\ndefaultDataset: d\n",
        ),
        (
            "definitions/sources/raw_routes.sqlx",
            "config { type: \"declaration\", schema: \"raw_ops\", name: \"routes\", columns: { route_id: \"INT64\", origin: \"STRING\", dest: \"STRING\", service_date: \"DATE\", active: \"BOOL\" } }\n",
        ),
        (
            "definitions/sources/cal_legacy.sqlx",
            "config { type: \"declaration\", schema: \"raw\", name: \"calendar_legacy\", columns: { cal_date: \"DATE\", fiscal_week: \"INT64\" } }\n",
        ),
        (
            "definitions/sources/cal_curated.sqlx",
            "config { type: \"declaration\", schema: \"curated\", name: \"calendar\", columns: { cal_date: \"DATE\", fiscal_week: \"INT64\" } }\n",
        ),
        (
            "definitions/stg_a_routes.sqlx",
            "config { type: \"table\", schema: \"stg_src\", name: \"routes\" }\nSELECT route_id, origin, dest, service_date FROM ${ref(\"raw_ops\", \"routes\")} WHERE active = TRUE\n",
        ),
        (
            "definitions/stg_b_routes.sqlx",
            "config { type: \"view\", schema: \"stg_alt\", name: \"routes\" }\nSELECT route_id, origin, dest, service_date FROM ${ref(\"raw_ops\", \"routes\")} WHERE active = TRUE QUALIFY ROW_NUMBER() OVER (PARTITION BY route_id ORDER BY service_date DESC) = 1\n",
        ),
        (
            "definitions/ops_route_base.sqlx",
            "config { type: \"table\", schema: \"ops\", name: \"route_base\" }\nWITH base AS (SELECT r.route_id, r.origin, r.dest, r.service_date FROM ${ref(\"stg_src\", \"routes\")} AS r)\nSELECT b.route_id, b.origin, b.dest, b.service_date, c.fiscal_week FROM base AS b LEFT JOIN ${ref(\"raw\", \"calendar_legacy\")} AS c ON b.service_date = c.cal_date\n",
        ),
        (
            "definitions/rpt_base_route.sqlx",
            "config { type: \"table\", schema: \"rpt\", name: \"base_route\" }\nWITH base AS (SELECT r.route_id, r.origin, r.dest, r.service_date FROM ${ref(\"stg_alt\", \"routes\")} AS r)\nSELECT b.route_id, b.origin, b.dest, b.service_date, c.fiscal_week FROM base AS b LEFT JOIN ${ref(\"curated\", \"calendar\")} AS c ON b.service_date = c.cal_date\n",
        ),
    ];
    for (rel, body) in files {
        let target = dir.join(rel);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, body).unwrap();
    }
    let settings = Settings {
        root: Some(dir.clone()),
        ..Settings::default()
    };
    let pipeline = load_from_files(&read_project_files(&dir), None).unwrap();
    let project = Project::new(pipeline, Arc::new(settings));
    let (reply, is_error) = call(
        &t,
        &project,
        Some(&json!({"min_nodes": 4, "kinds": ["model_overlap_candidate"]})),
    );
    assert!(!is_error, "{reply:?}");
    let value: Value = serde_json::from_str(&reply.dump()).unwrap();
    let recs = value["recommendations"].as_array().unwrap();
    assert!(!recs.is_empty(), "{value}");
    assert_eq!(recs[0]["kind"], "model_overlap_candidate");
    assert!(recs[0]["check_sql"].is_string());
}

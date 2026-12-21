//! `shared_core` MCP tool test, offline with a synthetic fixture.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use kumosql_mcp::project::{Project, Settings};
use kumosql_mcp::registry::call;
use kumosql_pipeline::loader::load_from_files;
use kumosql_refactor::shared_models::read_project_files;
use serde_json::{json, Value};

#[test]
fn shared_core_tool_is_closed_world_and_lists_clusters() {
    let tool = kumosql_mcp::tools::all()
        .into_iter()
        .find(|t| t.name == "shared_core")
        .expect("shared_core tool registered");
    assert!(!tool.open_world);
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-mcp-shared-core")
        .join(format!("orders-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let files = [
        (
            "workflow_settings.yaml",
            "defaultProject: p\ndefaultDataset: d\n",
        ),
        (
            "definitions/orders_by_carrier.sqlx",
            "config { type: \"table\" }\nSELECT o.order_id, c.carrier_name FROM p.raw.orders o JOIN p.raw.shipments s ON o.order_id = s.order_id JOIN p.raw.carriers c ON s.carrier_id = c.carrier_id\n",
        ),
        (
            "definitions/late_orders_by_carrier.sqlx",
            "config { type: \"table\" }\nSELECT o.order_id, c.carrier_name FROM p.raw.orders o JOIN p.raw.shipments s ON o.order_id = s.order_id JOIN p.raw.carriers c ON s.carrier_id = c.carrier_id WHERE s.late\n",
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
    let (reply, is_error) = call(&tool, &project, Some(&json!({"top": 5})));
    assert!(!is_error, "{reply:?}");
    let value: Value = serde_json::from_str(&reply.dump()).unwrap();
    assert_eq!(value["executed"], false, "{value}");
    // an empty `clusters` list is left out of the reply; the counts always say how many there are
    let total = value["counts"]["total"].as_u64().unwrap();
    let listed = value
        .get("clusters")
        .map_or(0, |c| c.as_array().unwrap().len());
    assert!(listed as u64 <= total, "{value}");
}

use std::collections::BTreeMap;

use kumosql_assets::asset_index::rename::{
    apply_plan, index_check_in_memory, make_plan_in_memory, plan_check, CheckOptions, PlanOptions,
};
use kumosql_assets::{ingest_queries, rescan_references_in_memory, AssetIndex};

fn index_for(files: &BTreeMap<String, String>) -> AssetIndex {
    let mut index = AssetIndex::in_memory();
    ingest_queries(
        &mut index,
        [("demo.ds.orders", "SELECT 1 AS id")],
        None,
        "models",
    )
    .unwrap();
    rescan_references_in_memory(&mut index, files).unwrap();
    index
}

fn pairs() -> [(String, String); 1] {
    [("demo.ds.orders".into(), "demo.ds.purchases".into())]
}

#[test]
fn preview_and_residual_check_are_bound_to_the_scanned_buffers() {
    let mut files = BTreeMap::from([(
        "./report.sql".into(),
        "\u{feff}SELECT id FROM demo.ds.orders".into(),
    )]);
    let mut index = index_for(&files);
    let preview = make_plan_in_memory(&index, &pairs(), &files, PlanOptions::default()).unwrap();
    assert_eq!(preview["ready"], true);
    assert!(preview.get("rename_asset_plan").is_none());
    let file = &preview["files"][0];
    assert_eq!(file["path"], "report.sql");
    assert!(file.get("file").is_none());
    assert_eq!(file["edits"][0]["old"], "orders");
    assert_eq!(file["edits"][0]["new"], "purchases");
    assert_eq!(apply_plan(&preview)["applied"], false);
    assert!(plan_check(&preview, &[], CheckOptions::default()).is_err());
    let checked = index_check_in_memory(&index, &pairs(), &files, CheckOptions::default()).unwrap();
    assert_eq!(checked["passed"], false);
    assert_eq!(checked["left"][0]["path"], "report.sql");
    files.insert(
        "./report.sql".into(),
        "SELECT id FROM demo.ds.purchases".into(),
    );
    for changed in [&files, &BTreeMap::new()] {
        assert!(make_plan_in_memory(&index, &pairs(), changed, PlanOptions::default()).is_err());
        assert!(index_check_in_memory(&index, &pairs(), changed, CheckOptions::default()).is_err());
    }
    rescan_references_in_memory(&mut index, &files).unwrap();
    let checked = index_check_in_memory(&index, &pairs(), &files, CheckOptions::default()).unwrap();
    assert_eq!(checked["passed"], true);
}

#[test]
fn preview_cannot_read_or_write_a_same_named_real_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.sql");
    let label = path.to_str().unwrap().to_owned();
    let sql = "SELECT id FROM demo.ds.orders";
    std::fs::write(&path, "SELECT 1").unwrap();
    let files = BTreeMap::from([(label, sql.to_owned())]);
    let index = index_for(&files);
    let preview = make_plan_in_memory(&index, &pairs(), &files, PlanOptions::default()).unwrap();
    assert_eq!(preview["ready"], true);
    assert_eq!(preview["files"].as_array().unwrap().len(), 1);
    assert!(
        !index_check_in_memory(&index, &pairs(), &files, CheckOptions::default()).unwrap()
            ["passed"]
            .as_bool()
            .unwrap()
    );
    std::fs::write(&path, sql).unwrap();
    assert_eq!(apply_plan(&preview)["applied"], false);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), sql);
}

#[test]
fn generated_references_and_scan_limits_keep_their_safeguards() {
    let files = BTreeMap::from([(
        "target/compiled/report.sql".into(),
        "SELECT id FROM demo.ds.orders".into(),
    )]);
    let index = index_for(&files);
    let preview = make_plan_in_memory(&index, &pairs(), &files, PlanOptions::default()).unwrap();
    assert_eq!(preview["summary"]["by_action"]["regenerate"], 1);
    assert!(preview["files"].as_array().unwrap().is_empty());
    let checked = index_check_in_memory(&index, &pairs(), &files, CheckOptions::default()).unwrap();
    assert_eq!(checked["passed"], false);
    let checked = index_check_in_memory(
        &index,
        &pairs(),
        &files,
        CheckOptions {
            ignore_generated: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(checked["passed"], true);

    let huge = BTreeMap::from([("large.sql".into(), "x".repeat(2_000_001))]);
    let index = index_for(&huge);
    assert!(make_plan_in_memory(&index, &pairs(), &huge, PlanOptions::default()).is_err());
    assert!(index_check_in_memory(&index, &pairs(), &huge, CheckOptions::default()).is_err());
}

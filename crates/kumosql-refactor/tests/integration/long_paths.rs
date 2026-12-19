//! Projects below directory chains longer than Windows' 260-character path limit: the project is
//! loaded, reduced, patched, and the result read back, all through long paths. On other platforms
//! the same test runs without a limit and only checks the same behavior.

use std::path::{Path, PathBuf};

use kumosql_core::fs_paths;
use kumosql_pipeline::loader::load_sqlx_project;
use kumosql_refactor::project_reduction::{reduce_project, ReduceOptions};
use kumosql_refactor::shared_models::read_project_files;
use serde_json::json;
use tempfile::TempDir;

const LONG_NAME: &str = "a_directory_name_that_is_long_on_purpose_for_the_path_limit";

fn long_root(base: &Path) -> PathBuf {
    let mut root = base.to_path_buf();
    for _ in 0..4 {
        root.push(LONG_NAME);
    }
    root
}

fn put(root: &Path, relative: &str, text: &str) -> PathBuf {
    let path = root.join(relative);
    fs_paths::create_dir_all(path.parent().unwrap()).unwrap();
    fs_paths::write(&path, text).unwrap();
    path
}

fn options() -> ReduceOptions {
    ReduceOptions {
        source_columns: json!({"p.raw.orders": {"columns": {"id": "INT64", "amount": "INT64", "status": "STRING"}}})
            .as_object()
            .unwrap()
            .clone(),
        max_seconds: 120.0,
        ..ReduceOptions::default()
    }
}

#[test]
fn a_project_over_260_characters_loads_reduces_and_applies() {
    let base = TempDir::new().unwrap();
    let root = long_root(base.path());
    put(
        &root,
        "workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: d\n",
    );
    put(
        &root,
        "definitions/orders.sqlx",
        "config { type: \"declaration\", database: \"p\", schema: \"raw\", name: \"orders\" }\n",
    );
    put(
        &root,
        "definitions/report.sqlx",
        "config { type: \"table\" }\nSELECT id, amount FROM ${ref(\"orders\")} WHERE amount > 10\n",
    );
    // the deepest file: a model nested below a second long chain, over 260 characters in all
    let mut nested = String::from("definitions");
    for _ in 0..3 {
        nested.push('/');
        nested.push_str(LONG_NAME);
    }
    let unused = put(
        &root,
        &format!("{nested}/unused.sqlx"),
        "config { type: \"table\" }\nSELECT id FROM ${ref(\"orders\")}\n",
    );
    assert!(
        unused.to_string_lossy().len() > 260,
        "{} characters",
        unused.to_string_lossy().len()
    );

    // load
    let pipeline = load_sqlx_project(&root, None).unwrap();
    assert!(
        pipeline.models.contains_key("p.d.unused"),
        "{:?}",
        pipeline.models.keys().collect::<Vec<_>>()
    );
    let before = read_project_files(&root);
    assert_eq!(before.len(), 4, "{:?}", before.keys().collect::<Vec<_>>());

    // reduce: the unused model is dropped
    let reduction = reduce_project(&root, &["report".into()], &options()).unwrap();
    assert!(
        reduction.verified,
        "{}",
        serde_json::to_string_pretty(&reduction.to_json()).unwrap()
    );
    let deleted: Vec<&str> = reduction
        .files
        .iter()
        .filter(|f| f.action == "delete")
        .map(|f| f.path.as_str())
        .collect();
    assert_eq!(deleted.len(), 1, "{deleted:?}");
    assert!(deleted[0].ends_with("/unused.sqlx"), "{deleted:?}");

    // apply and verify the files on disk
    reduction.apply(&root).unwrap();
    assert!(!fs_paths::exists(&unused));
    let after = read_project_files(&root);
    assert!(after.keys().all(|k| !k.ends_with("unused.sqlx")));
    assert!(after["definitions/report.sqlx"].contains("amount > 10"));
    let mut surviving: Vec<_> = after.keys().cloned().collect();
    surviving.sort();
    assert!(surviving.contains(&"definitions/orders.sqlx".to_string()));

    // a stale file is refused and the message names the project path, never the \\?\ form
    put(
        &root,
        "definitions/report.sqlx",
        "config { type: \"table\" }\nSELECT 1 AS id\n",
    );
    let error = reduction.apply(&root).unwrap_err();
    assert!(!error.0.contains(r"\\?\"), "{}", error.0);
    assert!(error.0.contains("definitions/"), "{}", error.0);
}

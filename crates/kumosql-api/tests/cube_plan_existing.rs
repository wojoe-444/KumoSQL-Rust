//! `kumosql cube-plan --project ...`: the aggregate models of a project as the baseline of a
//! plan, reported as reuse, extend and new. Names are invented.

use std::path::Path;

use kumosql_api::{run, CostOptions, ExistingCubeOptions, Request};
use serde_json::{json, Value};

fn write(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A fresh folder under the target directory, removed when dropped.
struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let path =
            Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("cube_plan_existing_{name}"));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Scratch(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn project(dir: &Path) {
    write(
        dir,
        "workflow_settings.yaml",
        "defaultProject: proj\ndefaultDataset: mart\n",
    );
    write(
        dir,
        "definitions/sales.sqlx",
        "config { type: \"declaration\", schema: \"raw\", name: \"sales\" }\n",
    );
    write(
        dir,
        "definitions/agg/daily.sqlx",
        "config { type: \"table\", schema: \"agg\", tags: [\"shared_cube\"] }\n\
         SELECT channel, SUM(amount) AS net_sales, COUNT(*) AS n\n\
         FROM ${ref(\"raw\", \"sales\")} GROUP BY channel\n",
    );
    write(
        dir,
        "definitions/reports/web.sqlx",
        "config { type: \"table\", schema: \"reports\" }\n\
         SELECT net_sales FROM ${ref(\"agg\", \"daily\")} WHERE channel = 'web'\n",
    );
}

fn request() -> String {
    json!({
        "request": "kumosql/cube-plan-request/v1",
        "tables": [{"name": "sales", "rows": 1000000, "distinct": {"channel": 3, "region": 5}}],
        "outputs": [
            {"id": "net_by_channel", "fact": "sales", "group_by": ["sales.channel"],
             "measures": [{"name": "net", "agg": "sum", "column": "sales.amount"}]},
            {"id": "net_by_region", "fact": "sales", "group_by": ["sales.region"],
             "measures": [{"name": "net", "agg": "sum", "column": "sales.amount"}]}
        ]
    })
    .to_string()
}

fn plan(existing: ExistingCubeOptions) -> (Value, i32) {
    let output = run(
        &Request::CubePlanJson {
            json: request(),
            contracts: None,
            policy: None,
            cost: CostOptions::default(),
            existing,
        },
        false,
    );
    (
        serde_json::from_str(&output.stdout).unwrap(),
        output.exit_code,
    )
}

#[test]
fn selected_models_become_the_baseline_and_the_plan_is_a_delta() {
    let dir = Scratch::new("t1");
    project(&dir.0);
    let (doc, code) = plan(ExistingCubeOptions {
        project: Some(dir.0.clone()),
        tags: vec!["shared_cube".into()],
        ..Default::default()
    });
    assert_eq!(code, 0, "{doc:#}");
    let delta = &doc["delta"];
    assert_eq!(delta["reuse"][0]["output"], "net_by_channel");
    assert_eq!(delta["reuse"][0]["cube"], "proj.agg.daily");
    assert!(delta["reuse"][0]["proof"]["sql"]
        .as_str()
        .unwrap()
        .contains("GROUP BY"));
    // region is not in the cube's grain: extend it, and the reader of the cube is named
    let extend = &delta["extend"][0];
    assert_eq!(extend["adds"]["grain_columns"], json!(["sales.region"]));
    assert_eq!(extend["impact"]["kind"], "row_count_changes");
    assert_eq!(
        extend["impact"]["readers"],
        json!([{"model": "proj.reports.web", "effect": "row_count_changes"}])
    );
    assert_eq!(delta["new"], json!([]));
    assert_eq!(doc["outputs"][0]["source"], "proj.agg.daily");
    // the project is read, never written, and the document is deterministic
    let (again, _) = plan(ExistingCubeOptions {
        project: Some(dir.0.clone()),
        tags: vec!["shared_cube".into()],
        ..Default::default()
    });
    assert_eq!(again, doc);
}

#[test]
fn nothing_selected_makes_every_output_new() {
    let dir = Scratch::new("t2");
    project(&dir.0);
    let (doc, code) = plan(ExistingCubeOptions {
        project: Some(dir.0.clone()),
        schemas: vec!["no_such_schema".into()],
        ..Default::default()
    });
    assert_eq!(code, 0, "{doc:#}");
    assert_eq!(doc["delta"]["reuse"], json!([]));
    assert_eq!(doc["delta"]["new"].as_array().unwrap().len(), 2);
}

#[test]
fn a_project_and_a_selection_go_together() {
    let dir = Scratch::new("t3");
    project(&dir.0);
    for existing in [
        ExistingCubeOptions {
            project: Some(dir.0.clone()),
            ..Default::default()
        },
        ExistingCubeOptions {
            tags: vec!["shared_cube".into()],
            ..Default::default()
        },
    ] {
        let (doc, code) = plan(existing);
        assert_ne!(code, 0);
        assert_eq!(doc["schema"], "kumosql/error/v1");
    }
}

#[test]
fn without_existing_cubes_the_document_has_no_delta() {
    let (doc, code) = plan(ExistingCubeOptions::default());
    assert_eq!(code, 0);
    assert!(doc.get("delta").is_none());
}

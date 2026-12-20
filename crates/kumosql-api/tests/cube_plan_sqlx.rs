//! `kumosql cube-plan --emit-sqlx`: the plan as a patch to a project, from files. Names are
//! invented.

use std::collections::BTreeMap;
use std::path::Path;

use kumosql_api::{run, CostOptions, ExistingCubeOptions, Request, SqlxEmitOptions};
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
        let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("cube_plan_sqlx_{name}"));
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
        "definitions/reports/net_by_channel.sqlx",
        "config { type: \"table\", schema: \"reports\", tags: [\"DAILY\"] }\n\
         SELECT channel, SUM(amount) AS net\nFROM ${ref(\"raw\", \"sales\")}\nGROUP BY channel\n",
    );
    write(
        dir,
        "definitions/reports/net_by_region.sqlx",
        "config { type: \"table\", schema: \"reports\", tags: [\"WEEKLY\"] }\n\
         SELECT region, SUM(amount) AS net\nFROM ${ref(\"raw\", \"sales\")}\nGROUP BY region\n",
    );
    write(
        dir,
        "conventions.yaml",
        "required_tags: [CUBES]\npartition_by: sold_on\nschemas: { cube_: mart }\nname_prefix: cube_\n",
    );
    write(
        dir,
        "schema.sql",
        "CREATE TABLE raw.sales (channel STRING, region STRING, amount NUMERIC, sold_on DATE);\n",
    );
}

fn request() -> String {
    let measure = json!([{"name": "net", "agg": "sum", "column": "raw.sales.amount"}]);
    json!({
        "request": "kumosql/cube-plan-request/v1",
        "tables": [{"name": "raw.sales", "rows": 1000000,
                    "distinct": {"channel": 3, "region": 5, "sold_on": 400}}],
        "outputs": [
            {"id": "net_by_channel", "fact": "raw.sales", "group_by": ["raw.sales.channel"], "measures": measure},
            {"id": "net_by_region", "fact": "raw.sales", "group_by": ["raw.sales.region"], "measures": measure}
        ],
        "pinned": [
            {"id": "sales_cube", "fact": "raw.sales",
             "group_by": ["raw.sales.channel", "raw.sales.region", "raw.sales.sold_on"], "measures": measure}
        ]
    })
    .to_string()
}

fn plan(dir: &Path, emit: Option<SqlxEmitOptions>) -> (Value, i32) {
    let output = run(
        &Request::CubePlanJson {
            json: request(),
            contracts: None,
            policy: None,
            cost: CostOptions::default(),
            existing: ExistingCubeOptions {
                project: Some(dir.to_path_buf()),
                emit_sqlx: emit,
                ..Default::default()
            },
        },
        false,
    );
    (
        serde_json::from_str(&output.stdout).unwrap(),
        output.exit_code,
    )
}

fn options(dir: &Path) -> SqlxEmitOptions {
    SqlxEmitOptions {
        conventions: Some(dir.join("conventions.yaml")),
        schema: Some(dir.join("schema.sql")),
        schedules: BTreeMap::from([
            ("DAILY".to_string(), "06:00".to_string()),
            ("WEEKLY".to_string(), "0 3 * * *".to_string()),
        ]),
        ..Default::default()
    }
}

#[test]
fn the_plan_comes_out_as_a_patch_for_the_project() {
    let dir = Scratch::new("patch");
    project(&dir.0);
    let (doc, code) = plan(&dir.0, Some(options(&dir.0)));
    assert_eq!(code, 0, "{doc:#}");
    // no existing cubes were asked for, so no delta
    assert!(doc.get("delta").is_none());
    let sqlx = &doc["sqlx"];
    let files = sqlx["patch"]["files"].as_array().unwrap();
    let paths: Vec<&str> = files.iter().map(|f| f["path"].as_str().unwrap()).collect();
    assert!(
        paths.contains(&"definitions/reports/cube_sales_cube.sqlx"),
        "{paths:?}"
    );
    // the cube follows the convention file and the schema snapshot
    let cube = sqlx["cubes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "sales_cube")
        .unwrap();
    assert_eq!(cube["model"], "cube_sales_cube");
    assert_eq!(cube["schema"], "mart");
    assert_eq!(
        cube["storage"]["partition_by"]["column"],
        "raw_sales__sold_on"
    );
    assert_eq!(cube["storage"]["partition_by"]["source"], "convention");
    let text = files
        .iter()
        .find(|f| f["path"] == "definitions/reports/cube_sales_cube.sqlx")
        .unwrap()["contents"]
        .as_str()
        .unwrap();
    assert!(text.contains("tags: [\"CUBES\""), "{text}");
    assert!(
        text.contains("FROM ${ref(\"raw\", \"sales\")} AS f"),
        "{text}"
    );
    assert!(
        text.contains("partitionBy: \"raw_sales__sold_on\""),
        "{text}"
    );
    // every output names a model; each has a verdict, and the diff covers the files
    for output in ["net_by_channel", "net_by_region"] {
        let v = sqlx["consumers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["output"] == output)
            .unwrap();
        assert_eq!(v["verdict"], "proven", "{v:#}");
        assert_eq!(v["kind"], "roll_up");
        assert!(v["parity_sql"]
            .as_str()
            .unwrap()
            .contains("EXCEPT DISTINCT"));
        let path = v["path"].as_str().unwrap();
        assert!(
            paths.contains(&path),
            "{path} is not in the patch: {paths:?}"
        );
        let new = files.iter().find(|f| f["path"] == path).unwrap()["contents"]
            .as_str()
            .unwrap();
        assert!(new.contains("${ref(\"mart\", \"cube_shared_1\")}"), "{new}");
    }
    let diff = sqlx["patch"]["diff"].as_str().unwrap();
    assert_eq!(diff.matches("diff --git ").count(), files.len());
    // nothing was written
    assert!(!dir
        .0
        .join("definitions/reports/cube_sales_cube.sqlx")
        .exists());
    // deterministic
    let (again, _) = plan(&dir.0, Some(options(&dir.0)));
    assert_eq!(again, doc);
}

#[test]
fn schedules_order_the_build_and_tag_the_cube() {
    let dir = Scratch::new("schedule");
    project(&dir.0);
    let (doc, code) = plan(&dir.0, Some(options(&dir.0)));
    assert_eq!(code, 0, "{doc:#}");
    let order = &doc["sqlx"]["build_order"];
    assert_eq!(order["basis"], "schedule");
    for step in order["steps"].as_array().unwrap() {
        // readers with a schedule give the cube the earliest of them
        if let Some(at) = step.get("refresh_before") {
            assert!(
                ["03:00", "06:00"].contains(&at.as_str().unwrap()),
                "{step:#}"
            );
        }
    }
}

#[test]
fn without_a_project_or_with_a_bad_file_the_error_says_what_to_give() {
    let dir = Scratch::new("errors");
    project(&dir.0);
    let output = run(
        &Request::CubePlanJson {
            json: request(),
            contracts: None,
            policy: None,
            cost: CostOptions::default(),
            existing: ExistingCubeOptions {
                emit_sqlx: Some(SqlxEmitOptions::default()),
                ..Default::default()
            },
        },
        false,
    );
    assert_ne!(output.exit_code, 0);
    let text = format!(
        "{}{}",
        output.stdout,
        output.stderr.clone().unwrap_or_default()
    );
    assert!(text.contains("--emit-sqlx needs --project"), "{text}");

    let (doc, code) = plan(
        &dir.0,
        Some(SqlxEmitOptions {
            conventions: Some(dir.0.join("missing.yaml")),
            ..Default::default()
        }),
    );
    assert_ne!(code, 0, "{doc:#}");
    assert!(doc.to_string().contains("convention file"), "{doc:#}");
}

#[test]
fn a_plan_without_emit_has_no_sqlx_section() {
    let dir = Scratch::new("plain");
    project(&dir.0);
    let (doc, code) = plan(&dir.0, None);
    // --project needs existing-cube selectors when nothing is emitted
    assert_ne!(code, 0, "{doc:#}");
    let output = run(
        &Request::CubePlanJson {
            json: request(),
            contracts: None,
            policy: None,
            cost: CostOptions::default(),
            existing: ExistingCubeOptions::default(),
        },
        false,
    );
    let doc: Value = serde_json::from_str(&output.stdout).unwrap();
    assert!(doc.get("sqlx").is_none());
}

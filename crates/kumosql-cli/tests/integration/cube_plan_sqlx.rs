//! `cube-plan --emit-sqlx`: the flags, the config file's defaults, and the output against the
//! strict schema. Names are invented.

use std::path::{Path, PathBuf};
use std::process::Command as Process;

use kumosql_cli::Command;
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn write(root: &Path, path: &str, text: &str) {
    let full = root.join(path);
    std::fs::create_dir_all(full.parent().unwrap()).unwrap();
    std::fs::write(full, text).unwrap();
}

fn project(name: &str) -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("kumosql-cube-sqlx-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    write(
        &root,
        "dataform/workflow_settings.yaml",
        "defaultProject: acme\ndefaultDataset: analytics\n",
    );
    write(
        &root,
        "dataform/definitions/sales.sqlx",
        "config { type: \"declaration\", schema: \"shop\", name: \"sales\" }\n",
    );
    write(
        &root,
        "dataform/definitions/by_channel.sqlx",
        "config { type: \"table\", schema: \"analytics\", tags: [\"DAILY\"] }\nSELECT channel, SUM(amount) AS net\nFROM ${ref(\"shop\", \"sales\")}\nGROUP BY channel\n",
    );
    write(
        &root,
        "dataform/definitions/by_region.sqlx",
        "config { type: \"table\", schema: \"analytics\", tags: [\"NIGHTLY\"] }\nSELECT region, SUM(amount) AS net\nFROM ${ref(\"shop\", \"sales\")}\nGROUP BY region\n",
    );
    write(
        &root,
        "rules/conventions.yaml",
        "required_tags: [cubes]\npartition_by: sold_on\ncluster_by: [region]\n",
    );
    write(
        &root,
        "schema.sql",
        "CREATE TABLE shop.sales (channel STRING, region STRING, amount NUMERIC, sold_on DATE);\n",
    );
    let measure = json!([{"name": "net", "agg": "sum", "column": "shop.sales.amount"}]);
    let request = json!({
        "request": "kumosql/cube-plan-request/v1",
        "tables": [{"name": "shop.sales", "rows": 1000000,
                    "distinct": {"channel": 3, "region": 5000, "sold_on": 400}}],
        "outputs": [
            {"id": "by_channel", "fact": "shop.sales", "group_by": ["shop.sales.channel"], "measures": measure},
            {"id": "by_region", "fact": "shop.sales", "group_by": ["shop.sales.region"], "measures": measure}
        ],
        "pinned": [{"id": "sales_cube", "fact": "shop.sales",
                    "group_by": ["shop.sales.channel", "shop.sales.region", "shop.sales.sold_on"],
                    "measures": measure}]
    });
    write(&root, "request.json", &request.to_string());
    root
}

fn run(dir: &Path, args: &[&str]) -> (String, String, Option<i32>) {
    let out = Process::new(BIN)
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    (
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
        out.status.code(),
    )
}

fn validate(stdout: &str) -> Value {
    let doc: Value = serde_json::from_str(stdout).unwrap();
    let schema: Value = serde_json::from_str(Command::CubePlan.json_schema()).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    if let Err(err) = validator.validate(&doc) {
        panic!("cube-plan output failed validation: {err}\n{doc:#}");
    }
    doc
}

#[test]
fn the_flags_write_the_plan_as_a_patch_and_the_output_validates() {
    let root = project("flags");
    let (out, err, code) = run(
        &root,
        &[
            "cube-plan",
            "request.json",
            "--project",
            "dataform",
            "--emit-sqlx",
            "--conventions",
            "rules/conventions.yaml",
            "--schema",
            "schema.sql",
            "--schedule",
            "DAILY=06:00",
            "--schedule",
            "NIGHTLY=30 2 * * *",
        ],
    );
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = validate(&out);
    let sqlx = &doc["sqlx"];
    assert_eq!(sqlx["build_order"]["basis"], "schedule");
    let cube = sqlx["cubes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "sales_cube")
        .unwrap();
    // the convention names the partition and cluster columns; the cube is read by a NIGHTLY model
    assert_eq!(cube["storage"]["partition_by"]["source"], "convention");
    assert_eq!(
        cube["storage"]["cluster_by"][0]["column"],
        "shop_sales__region"
    );
    let diff = sqlx["patch"]["diff"].as_str().unwrap();
    assert!(
        diff.contains("partitionBy: \"shop_sales__sold_on\""),
        "{diff}"
    );
    assert!(
        diff.contains("tags: [\"NIGHTLY\", \"cubes\"]") || diff.contains("tags: [\"NIGHTLY\""),
        "{diff}"
    );
    assert!(
        sqlx["consumers"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["verdict"] == "proven"),
        "{sqlx:#}"
    );
    // nothing was written to the project
    assert!(!root
        .join("dataform/definitions/cube_sales_cube.sqlx")
        .exists());
    assert!(!root.join("dataform/definitions/sales_cube.sqlx").exists());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_project_is_planned_from_its_own_models() {
    let root = project("from-models");
    write(
        &root,
        "dataform/definitions/names.sqlx",
        "config { type: \"table\", schema: \"analytics\" }\nSELECT channel, region FROM ${ref(\"shop\", \"sales\")}\n",
    );
    let args = ["cube-plan", "--project", "dataform", "--from-models"];
    let (out, err, code) = run(&root, &args);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = validate(&out);
    let ids = |rows: &Value| -> Vec<String> {
        let rows = rows.as_array().unwrap().iter();
        rows.map(|o| o["id"].as_str().unwrap().to_string())
            .collect()
    };
    let expected = ["acme.analytics.by_channel", "acme.analytics.by_region"];
    assert_eq!(ids(&doc["outputs"]), expected);
    assert_eq!(ids(&doc["derived"]["request"]["outputs"]), expected);
    let left_out = &doc["derived"]["not_outputs"];
    assert_eq!(left_out[0]["model"], "acme.analytics.names");
    assert_eq!(left_out.as_array().unwrap().len(), 1, "{left_out:#}");

    // the request it made is one to edit and plan again
    write(
        &root,
        "derived.json",
        &doc["derived"]["request"].to_string(),
    );
    let (again, err, code) = run(&root, &["cube-plan", "derived.json"]);
    assert_eq!(code, Some(0), "{err}");
    let again = validate(&again);
    assert!(again.get("derived").is_none());
    for key in ["outputs", "intermediates", "naive_cost", "planned_cost"] {
        assert!(!doc[key].is_null(), "{key}: {doc:#}");
        assert_eq!(again[key], doc[key], "{key}");
    }

    // the plan can be written to the same project
    let (out, err, code) = run(&root, &[&args[..], &["--emit-sqlx"]].concat());
    assert_eq!(code, Some(0), "{err}");
    let doc = validate(&out);
    assert_eq!(doc["sqlx"]["consumers"].as_array().unwrap().len(), 2);

    for (args, says) in [
        (&["cube-plan", "--from-models"][..], "--project"),
        (
            &[&args[..], &["request.json"]].concat(),
            "conflicting arguments",
        ),
    ] {
        let (out, _, code) = run(&root, args);
        assert_eq!(code, Some(2), "{out}");
        assert!(out.contains(says), "{out}");
    }
}

#[test]
fn the_config_file_supplies_conventions_schema_and_schedules() {
    let root = project("config");
    write(
        &root,
        "kumosql.yaml",
        "conventions: rules/conventions.yaml\nschema: schema.sql\nschedules: { DAILY: \"06:00\", NIGHTLY: \"02:30\" }\n",
    );
    let (out, err, code) = run(
        &root,
        &[
            "cube-plan",
            "request.json",
            "--project",
            "dataform",
            "--emit-sqlx",
        ],
    );
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = validate(&out);
    let sqlx = &doc["sqlx"];
    assert_eq!(sqlx["build_order"]["basis"], "schedule");
    assert_eq!(
        sqlx["cubes"][0]["storage"]["partition_by"]["column"],
        "shop_sales__sold_on"
    );
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn emit_sqlx_needs_a_project_and_a_plan_without_it_has_no_sqlx() {
    let root = project("needs");
    let (_, err, code) = run(&root, &["cube-plan", "request.json", "--emit-sqlx"]);
    assert_ne!(code, Some(0));
    assert!(err.contains("--project"), "{err}");
    let (_, err, code) = run(
        &root,
        &[
            "cube-plan",
            "request.json",
            "--project",
            "dataform",
            "--conventions",
            "x.yaml",
        ],
    );
    assert_ne!(code, Some(0));
    assert!(err.contains("--emit-sqlx"), "{err}");
    let (out, err, code) = run(&root, &["cube-plan", "request.json"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(validate(&out).get("sqlx").is_none());
    std::fs::remove_dir_all(&root).unwrap();
}

//! Integration tests for `kumosql untangle` against its draft 2020-12 JSON Schema.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

struct Run {
    stdout: String,
    stderr: String,
    code: i32,
}

fn kumosql<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> Run {
    with_stdin(args, b"")
}

fn with_stdin<S: AsRef<std::ffi::OsStr>>(args: &[S], input: &[u8]) -> Run {
    let mut child = Command::new(BIN)
        .args(args)
        .env_remove("RUST_BACKTRACE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("kumosql binary runs");
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    Run {
        stdout: String::from_utf8(out.stdout).expect("stdout is UTF-8"),
        stderr: String::from_utf8(out.stderr).expect("stderr is UTF-8"),
        code: out.status.code().expect("exited"),
    }
}

fn schema_of(command: &str) -> Value {
    let run = kumosql(&["schema", command]);
    assert_eq!(run.code, 0, "kumosql schema {command}: {}", run.stderr);
    serde_json::from_str(&run.stdout).expect("schema is JSON")
}

fn checked(run: &Run, command: &str) -> Value {
    assert_eq!(
        run.code, 0,
        "stderr: {}\nstdout: {}",
        run.stderr, run.stdout
    );
    assert!(run.stderr.is_empty(), "stderr: {}", run.stderr);
    assert!(run.stdout.ends_with('\n'));
    assert!(!run.stdout.contains('\r'));
    let doc: Value = serde_json::from_str(&run.stdout).expect("valid JSON");
    let schema = schema_of(command);
    jsonschema::meta::validate(&schema).expect("valid draft 2020-12 schema");
    let validator = jsonschema::validator_for(&schema).expect("schema compiles");
    let errors: Vec<String> = validator
        .iter_errors(&doc)
        .map(|e| format!("{e} at {}", e.instance_path()))
        .collect();
    assert!(
        errors.is_empty(),
        "{command} document failed schema validation:\n{}\n{}",
        errors.join("\n"),
        run.stdout
    );
    let version = env!("CARGO_PKG_VERSION");
    let head = if run.stdout.starts_with("{\n") {
        format!(
            "{{\n  \"schema\": \"kumosql/{command}/v1\",\n  \"kumosql_version\": \"{version}\",\n"
        )
    } else {
        format!("{{\"schema\":\"kumosql/{command}/v1\",\"kumosql_version\":\"{version}\",")
    };
    assert!(run.stdout.starts_with(&head), "{}", run.stdout);
    doc
}

fn write_files(dir: &Path, files: &[(&str, &str)]) {
    for (rel, content) in files {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
}

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-untangle-tests")
            .join(format!("{name}-{}", std::process::id()));
        if dir.exists() {
            fs::remove_dir_all(&dir).unwrap();
        }
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn untangle_scores_project_with_usage_tags_paths_and_compare() {
    let tmp = TempDir::new("scores");
    let base = tmp.path().join("base");
    let head = tmp.path().join("head");
    let usage_csv = tmp.path().join("usage.csv");
    let usage_json = tmp.path().join("usage.json");
    let schema_ddl = tmp.path().join("schema.sql");

    write_files(
        &base,
        &[
            (
                "workflow_settings.yaml",
                "defaultProject: p\ndefaultDataset: d\n",
            ),
            (
                "definitions/orders.sqlx",
                r#"config { type: "declaration", schema: "raw", name: "orders" }"#,
            ),
            (
                "definitions/sales_a.sqlx",
                r#"config { type: "table" }
SELECT customer_id, SUM(amount) AS revenue
FROM ${ref("orders")}
WHERE status = 'paid'
GROUP BY customer_id"#,
            ),
            (
                "definitions/sales_b.sqlx",
                r#"config { type: "table" }
SELECT customer_id, SUM(amount) AS revenue
FROM ${ref("orders")}
WHERE status = 'paid'
GROUP BY customer_id"#,
            ),
            (
                "definitions/unused_view.sqlx",
                r#"config { type: "view" }
SELECT order_id, amount FROM ${ref("orders")}"#,
            ),
        ],
    );

    write_files(
        &head,
        &[
            (
                "workflow_settings.yaml",
                "defaultProject: p\ndefaultDataset: d\n",
            ),
            (
                "definitions/orders.sqlx",
                r#"config { type: "declaration", schema: "raw", name: "orders" }"#,
            ),
            (
                "definitions/core_sales.sqlx",
                r#"config { type: "table" }
SELECT customer_id, SUM(amount) AS revenue
FROM ${ref("orders")}
WHERE status = 'paid'
GROUP BY customer_id"#,
            ),
            (
                "definitions/generated/sales_cube.sqlx",
                r#"config { type: "table", tags: ["cube_gen"] }
SELECT customer_id, revenue FROM ${ref("core_sales")}"#,
            ),
        ],
    );

    fs::write(
        &usage_csv,
        "table_name,query_count_last_10_days,report_views,dashboard_views\n\
         sales_a,12,2,0\n\
         sales_b,8,0,1\n\
         core_sales,5,0,0\n\
         sales_cube,20,1,3\n",
    )
    .unwrap();
    fs::write(
        &usage_json,
        r#"{"rows":[
            {"table":"sales_a","queries":12,"report_views":2,"dashboard_views":0},
            {"table":"sales_b","reads":8,"report_views":0,"dashboard_views":1},
            {"model":"core_sales","query_count":5},
            {"target":"sales_cube","query_count":20,"report_views":1,"dashboard_views":3}
        ]}"#,
    )
    .unwrap();
    let ddl = "CREATE TABLE `p.raw.orders` (order_id INT64, customer_id INT64, amount FLOAT64, status STRING);\n";
    fs::write(&schema_ddl, ddl).unwrap();

    // Base + usage CSV + pretty + offline.
    let run_csv = kumosql(&[
        "untangle",
        base.to_str().unwrap(),
        "--usage",
        usage_csv.to_str().unwrap(),
        "--schema",
        schema_ddl.to_str().unwrap(),
        "--offline",
        "--pretty",
    ]);
    let doc_csv = checked(&run_csv, "untangle");
    assert!(doc_csv["diff"].is_null());
    assert!(doc_csv["compare_report"].is_null());
    assert!(doc_csv["components"]["duplication"].as_f64().unwrap() > 0.0);
    assert!(doc_csv["usage_rollup"].is_object());
    assert!(doc_csv["findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["kind"] == "orphan_model"));

    // Usage JSON and stdin schema match the CSV + file schema output identically (compact).
    let run_a = kumosql(&[
        "untangle",
        base.to_str().unwrap(),
        "--usage",
        usage_csv.to_str().unwrap(),
        "--schema",
        schema_ddl.to_str().unwrap(),
    ]);
    let run_b = with_stdin(
        &[
            "untangle",
            base.to_str().unwrap(),
            "--usage",
            usage_json.to_str().unwrap(),
            "--schema",
            "-",
        ],
        ddl.as_bytes(),
    );
    let doc_a = checked(&run_a, "untangle");
    let doc_b = checked(&run_b, "untangle");
    assert_eq!(doc_a, doc_b);
    assert_eq!(run_a.stdout.matches('\n').count(), 1);

    // Compare mode with --generated-tag and --generated-path.
    let run_cmp = kumosql(&[
        "untangle",
        base.to_str().unwrap(),
        "--compare",
        head.to_str().unwrap(),
        "--usage",
        usage_csv.to_str().unwrap(),
        "--generated-tag",
        "cube_gen",
        "--generated-path",
        "definitions/generated/",
    ]);
    let doc_cmp = checked(&run_cmp, "untangle");
    assert_eq!(doc_cmp["diff"]["improved"], Value::Bool(true));
    assert!(doc_cmp["diff"]["total_delta"].as_f64().unwrap() < 0.0);
    let head_cube = doc_cmp["compare_report"]["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["model"] == "p.d.sales_cube")
        .expect("sales_cube present in compare_report");
    assert_eq!(head_cube["generated"], Value::Bool(true));

    // Absolute paths must not appear in output.
    assert!(!run_cmp.stdout.contains(tmp.path().to_str().unwrap()));
}

#[test]
fn untangle_reports_missing_and_invalid_usage_safely() {
    let tmp = TempDir::new("errors");
    let project = tmp.path().join("proj");
    write_files(
        &project,
        &[
            (
                "workflow_settings.yaml",
                "defaultProject: p\ndefaultDataset: d\n",
            ),
            (
                "definitions/orders.sqlx",
                r#"config { type: "table" } SELECT 1 AS id"#,
            ),
        ],
    );
    let missing_dir = tmp.path().join("missing_dir");
    let run_missing = kumosql(&["untangle", missing_dir.to_str().unwrap()]);
    assert_eq!(run_missing.code, 2);
    let err_doc = serde_json::from_str::<Value>(&run_missing.stdout).unwrap();
    assert_eq!(err_doc["schema"], "kumosql/error/v1");
    assert_eq!(err_doc["error"]["kind"], "not_found");

    let bad_usage = tmp.path().join("bad_usage.csv");
    fs::write(&bad_usage, "table,query_count\nprivate_table_marker,bad\n").unwrap();
    let run_bad = kumosql(&[
        "untangle",
        project.to_str().unwrap(),
        "--usage",
        bad_usage.to_str().unwrap(),
    ]);
    assert_eq!(run_bad.code, 2);
    assert!(!run_bad.stdout.contains("private_table_marker"));
    assert!(!run_bad.stderr.contains("private_table_marker"));
    assert!(!run_bad.stdout.contains(tmp.path().to_str().unwrap()));
}

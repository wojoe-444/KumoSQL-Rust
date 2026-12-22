//! Exercise file, text and stdin through the real CLI. The working directory deliberately
//! contains the missing import, so an accidental file fallback changes the result.
use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::Value;

fn run(args: &[&str], stdin: &[u8], code: i32) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_kumosql"))
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/serve"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    assert_eq!(output.stderr.is_empty(), code == 0);
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(doc["kumosql_version"], env!("CARGO_PKG_VERSION"));
    if code != 0 {
        assert_eq!(doc["schema"], "kumosql/error/v1");
        assert!(!doc.to_string().contains("private_input"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("private_input"));
    }
    doc
}

const RUN: &str = include_str!("../fixtures/serve/runs.malloy");
const MODEL: &str = include_str!("../fixtures/serve/model.malloy");
const SQL: &str = "SELECT COUNT(*) AS order_count FROM proj.raw.orders";

#[test]
fn named_imports_match_file_documents() {
    let buffer = format!("model.malloy={MODEL}");
    let memory = ["--name", "runs.malloy", "--buffer", &buffer];
    for (command, path, extra, schema) in [
        (&["malloy"][..], ".", &[][..], "malloy"),
        (
            &["malloy", "resolve"][..],
            ".",
            &["orders", "region_name", "amount"][..],
            "malloy-resolve",
        ),
        (
            &["serve"][..],
            "runs.malloy",
            &["--target", "order_counts", "--target-sql", SQL][..],
            "serve",
        ),
    ] {
        let file = run(&[command, &[path], extra].concat(), &[], 0);
        assert_eq!(file["schema"], format!("kumosql/{schema}/v1"));
        let inline = run(
            &[command, &["--text", RUN], &memory, extra].concat(),
            &[],
            0,
        );
        let piped = run(
            &[command, &["--stdin"], &memory, extra].concat(),
            RUN.as_bytes(),
            0,
        );
        assert_eq!(inline, file);
        assert_eq!(piped, file);
    }
}

#[test]
fn missing_evidence_stays_unknown() {
    for args in [
        &["malloy", "--text", RUN][..],
        &[
            "serve",
            "--text",
            RUN,
            "--target",
            "counts",
            "--equivalence",
        ][..],
    ] {
        let doc = run(args, &[], 0);
        assert!(doc["unknown"]
            .as_array()
            .unwrap()
            .iter()
            .any(|u| u["what"].as_str().unwrap().contains("import")));
    }
    let fields = run(
        &["malloy", "resolve", "--text", MODEL, "orders", "amount"],
        &[],
        0,
    );
    assert_eq!(fields["results"][0]["status"], "unverified");
    let doc = run(
        &[
            "serve",
            "--text",
            MODEL,
            "--target",
            "counts",
            "--equivalence",
        ],
        &[],
        0,
    );
    assert_eq!(doc["equivalence"]["status"], "unknown");
}

#[test]
fn errors_are_bounded_and_redacted() {
    for args in [
        &["malloy", "--text", "private_input", "--name", "../x.malloy"][..],
        &[
            "malloy",
            "--text",
            "private_input",
            "--buffer",
            "main.malloy=duplicate",
        ][..],
        &[
            "serve",
            "--text",
            MODEL,
            "--target",
            "counts",
            "--project",
            ".",
            "--target-sql",
            "private_input",
        ][..],
    ] {
        assert_eq!(run(args, &[], 2)["error"]["kind"], "bad_arguments");
    }
    for bytes in [vec![0xff], vec![b'x'; 1_000_001]] {
        assert_eq!(
            run(&["malloy", "--stdin"], &bytes, 2)["error"]["kind"],
            "bad_input"
        );
    }
    let file = run(&["malloy", ".", "--schema", "missing.json"], &[], 2);
    assert_eq!(
        file,
        run(
            &["malloy", "--text", MODEL, "--schema", "missing.json"],
            &[],
            2
        )
    );
}

#[test]
fn inline_models_take_schema_text_from_stdin() {
    let ddl = b"CREATE TABLE proj.raw.orders (id INT64, region_id INT64, amount NUMERIC)";
    let args = ["malloy", "resolve", "--text", MODEL, "orders", "amount"];
    assert_eq!(run(&args, &[], 0)["results"][0]["status"], "unverified");
    let with_schema = run(&[&args[..], &["--schema", "-"]].concat(), ddl, 0);
    assert_ne!(with_schema["results"][0]["status"], "unverified");
    let doc = run(&["malloy", "--stdin", "--schema", "-"], b"private_input", 2);
    assert_eq!(doc["error"]["kind"], "bad_arguments");
}

#[test]
fn serve_truncates_times_with_column_types_from_the_schema() {
    let text = "source: events is bigquery.table('proj.raw.events') extend {\n  dimension: event_month is event_date.month\n}\nrun: events -> { group_by: event_month, created_at.week; aggregate: n is count() }\n";
    let args = ["serve", "--text", text, "--target", "summary"];
    let doc = run(&args, &[], 0);
    assert_eq!(doc["runs"][0]["status"], "unknown");
    assert!(doc["runs"][0]["reason"]
        .as_str()
        .unwrap()
        .contains("needs the value's type (DATE or TIMESTAMP); pass `--schema`"));
    let ddl = b"CREATE TABLE proj.raw.events (event_date DATE, created_at TIMESTAMP)";
    let doc = run(&[&args[..], &["--schema", "-"]].concat(), ddl, 0);
    let run0 = &doc["runs"][0];
    assert_eq!(run0["status"], "compiled", "{run0}");
    let sql = run0["compiled_sql"].as_str().unwrap();
    assert!(
        sql.contains("DATE_TRUNC(base.event_date, MONTH) AS event_month"),
        "{sql}"
    );
    assert!(
        sql.contains("TIMESTAMP_TRUNC(base.created_at, WEEK) AS created_at"),
        "{sql}"
    );
    assert_eq!(run0["output_columns"][0]["type"], "DATE");
    assert_eq!(run0["output_columns"][1]["type"], "TIMESTAMP");
}

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "kumosql-malloy-text-{label}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn serve_target_sql_defaults_target_and_resolves_parent_imports() {
    let outer = TempDir::new("serve-parent");
    std::fs::write(
        outer.path().join("outside.malloy"),
        "source: secret is bigquery.table('proj.raw.secret') extend { primary_key: id }\n",
    )
    .unwrap();
    let root = outer.path().join("project");
    let models = root.join("models");
    let cubes = root.join("semantic").join("cubes");
    std::fs::create_dir_all(&models).unwrap();
    std::fs::create_dir_all(&cubes).unwrap();
    std::fs::write(
        models.join("orders.malloy"),
        r#"
source: orders is bigquery.table('proj.raw.orders') extend {
  primary_key: order_id
}
source: regions is bigquery.table('proj.raw.regions') extend {
  primary_key: id
}
"#,
    )
    .unwrap();
    let run_file = cubes.join("orders_summary.malloy");
    std::fs::write(
        &run_file,
        r#"
import "../../models/orders.malloy"
run: orders extend {
  join_one: regions with region_id
  dimension: region_name is regions.name
  where: status != 'cancelled'
} -> {
  group_by: region_name
  aggregate: total_amount is amount.sum()
}
"#,
    )
    .unwrap();

    // --target-sql without --target defaults logical target to "target_sql",
    // and --models-root enables parent imports inside the root boundary.
    let target_sql = "SELECT r.name AS region_name, COALESCE(SUM(o.amount), 0) AS total_amount FROM `proj.raw.orders` o LEFT JOIN `proj.raw.regions` r ON o.region_id = r.id WHERE COALESCE(o.status != 'cancelled', TRUE) GROUP BY region_name";
    let doc = run(
        &[
            "serve",
            run_file.to_str().unwrap(),
            "--models-root",
            root.to_str().unwrap(),
            "--target-sql",
            target_sql,
            "--equivalence",
            "--synthetic",
        ],
        &[],
        0,
    );
    assert_eq!(doc["schema"], "kumosql/serve/v1");
    assert_eq!(doc["target"], "target_sql");
    assert_eq!(doc["runs"][0]["status"], "compiled", "{doc}");
    assert!(doc["equivalence"].is_object(), "{doc}");

    // Escaping outside --models-root fails with exit 2.
    let outside_run = outer.path().join("outside.malloy");
    let err = run(
        &[
            "serve",
            outside_run.to_str().unwrap(),
            "--models-root",
            root.to_str().unwrap(),
            "--target-sql",
            "SELECT 1",
        ],
        &[],
        2,
    );
    assert_eq!(err["error"]["kind"], "bad_input");

    // --project and --target-sql together return a clear sanitized conflict error without echoing SQL.
    let conflict = run(
        &[
            "serve",
            run_file.to_str().unwrap(),
            "--project",
            root.to_str().unwrap(),
            "--target-sql",
            "SELECT secret_col FROM private_table",
        ],
        &[],
        2,
    );
    assert_eq!(conflict["error"]["kind"], "bad_arguments");
    let msg = conflict["error"]["message"].as_str().unwrap_or("");
    assert!(msg.contains("--project"), "{msg}");
    assert!(msg.contains("--target-sql"), "{msg}");
    assert!(!msg.contains("secret_col"), "{msg}");

    // --project enclosing run_file also anchors parent imports.
    std::fs::write(
        root.join("workflow_settings.yaml"),
        "defaultProject: proj\ndefaultDataset: ds\n",
    )
    .unwrap();
    let defs = root.join("definitions");
    std::fs::create_dir_all(&defs).unwrap();
    std::fs::write(
        defs.join("summary.sqlx"),
        "config { type: \"table\", schema: \"ds\", name: \"summary\" }\nSELECT region_name, total_amount FROM proj.raw.orders\n",
    )
    .unwrap();
    let proj_doc = run(
        &[
            "serve",
            run_file.to_str().unwrap(),
            "--project",
            root.to_str().unwrap(),
            "--target",
            "proj.ds.summary",
        ],
        &[],
        0,
    );
    assert_eq!(proj_doc["runs"][0]["status"], "compiled", "{proj_doc}");
}

#[test]
fn check_malloy_cli_reports_findings_and_respects_models_root() {
    let dir = TempDir::new("check-malloy");
    let models = dir.path().join("models");
    let nested = dir.path().join("semantic").join("cubes");
    std::fs::create_dir_all(&models).unwrap();
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(
        models.join("base.malloy"),
        r#"
source: items is bigquery.table('proj.ds.items') extend {
  dimension: label is name
}
"#,
    )
    .unwrap();
    let file = nested.join("orders.malloy");
    std::fs::write(
        &file,
        r#"
import "../../models/base.malloy"
source: orders is bigquery.table('proj.ds.orders') extend {
  primary_key: order_id
  join_one: items with item_id
  dimension: missing_col is nonexistent_col
}
"#,
    )
    .unwrap();
    let schema = dir.path().join("schema.sql");
    std::fs::write(
        &schema,
        "CREATE TABLE proj.ds.orders (order_id INT64, item_id INT64);\nCREATE TABLE proj.ds.items (id INT64, name STRING);\n",
    )
    .unwrap();

    let doc = run(
        &[
            "check-malloy",
            file.to_str().unwrap(),
            "--models-root",
            dir.path().to_str().unwrap(),
            "--schema",
            schema.to_str().unwrap(),
        ],
        &[],
        0,
    );
    assert_eq!(doc["schema"], "kumosql/check-malloy/v1");
    assert_eq!(doc["evidence"]["schema_snapshot"], true);
    let findings = doc["findings"].as_array().unwrap();
    assert!(
        findings.iter().any(|f| f["check"] == "join_without_key"),
        "expected join_without_key finding: {doc}"
    );
    assert!(
        findings.iter().any(|f| f["check"] == "missing_column"),
        "expected missing_column finding: {doc}"
    );
    // Validate output strictly against the embedded JSON Schema.
    let schema_out = Command::new(env!("CARGO_BIN_EXE_kumosql"))
        .args(["schema", "check-malloy"])
        .output()
        .unwrap();
    assert_eq!(schema_out.status.code(), Some(0), "{schema_out:?}");
    let schema_doc: Value = serde_json::from_slice(&schema_out.stdout).unwrap();
    jsonschema::meta::validate(&schema_doc).unwrap();
    let validator = jsonschema::validator_for(&schema_doc).unwrap();
    assert!(
        validator.is_valid(&doc),
        "schema errors: {:?}",
        validator.iter_errors(&doc).collect::<Vec<_>>()
    );
}

#[test]
fn check_malloy_reports_one_cycle_through_a_chain_of_sources() {
    let dir = TempDir::new("check-cycle");
    let file = dir.path().join("chain.malloy");
    let n = 50;
    let text: String = (0..n)
        .map(|i| format!("source: s{i:05} is s{:05}\n", (i + 1) % n))
        .collect();
    std::fs::write(&file, text).unwrap();
    let doc = run(&["check-malloy", file.to_str().unwrap()], &[], 0);
    let findings = doc["findings"].as_array().unwrap();
    assert_eq!(
        findings
            .iter()
            .filter(|f| f["check"] == "join_cycle")
            .count(),
        1
    );
}

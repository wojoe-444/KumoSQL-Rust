//! `kumosql job-lineage-compare`: the JSON document validates against its schema, equals the
//! library's output, is deterministic, reads CSV and JSON lines with a column mapping, and never
//! writes a user name.

use std::path::{Path, PathBuf};
use std::process::Command as Process;

use kumosql_cli::{Command, Request};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/job_lineage")
}

fn cli(args: &[&str]) -> (String, String, Option<i32>) {
    let out = Process::new(BIN).args(args).output().unwrap();
    (
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
        out.status.code(),
    )
}

fn assert_valid(stdout: &str) -> Value {
    let doc: Value = serde_json::from_str(stdout).unwrap();
    assert_eq!(doc["schema"], Command::JobLineageCompare.schema_id());
    let schema: Value = serde_json::from_str(Command::JobLineageCompare.json_schema()).unwrap();
    assert_eq!(schema["properties"]["schema"]["const"], doc["schema"]);
    jsonschema::meta::validate(&schema).unwrap();
    let v = jsonschema::validator_for(&schema).unwrap();
    if let Err(err) = v.validate(&doc) {
        panic!("output failed schema validation: {err}\n{doc:#}");
    }
    doc
}

#[test]
fn the_csv_comparison_validates_and_equals_the_library() {
    let project = fixture().join("project");
    let schema = fixture().join("schema.json");
    let jobs = fixture().join("jobs.csv");
    let args = [
        "job-lineage-compare",
        project.to_str().unwrap(),
        "--schema",
        schema.to_str().unwrap(),
        "--job-lineage",
        jobs.to_str().unwrap(),
        "--from",
        "2026-11-01",
        "--to",
        "2026-12-01",
        "--offline",
    ];
    let (out, err, code) = cli(&args);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(&out);
    assert_eq!(doc["input"]["rows_outside_window"], 1);
    assert_eq!(doc["unexplained_reads"]["tables"]["count"], 2);
    assert_eq!(doc["unexplained_reads"]["columns"]["count"], 1);
    assert_eq!(
        doc["unexplained_reads"]["columns"]["examples"][0]["column"],
        "note"
    );
    assert_eq!(doc["unexercised_edges"]["tables"]["unexercised"], 1);
    assert_eq!(
        doc["unexercised_edges"]["tables"]["examples"][0]["source"],
        "acme.raw.customers"
    );
    for user in ["ann@example.test", "bob@example.test"] {
        assert!(!out.contains(user));
    }

    let api = kumosql_cli::run(
        &Request::JobLineageCompare {
            compiled: None,
            project_dir: project.clone(),
            job_lineage: vec![jobs.clone()],
            mapping: Vec::new(),
            window_start: Some("2026-11-01".into()),
            window_end: Some("2026-12-01".into()),
            examples: None,
            schema: Some(schema.clone()),
        },
        false,
    );
    assert_eq!(out, api.stdout);
    let (again, _, _) = cli(&args);
    assert_eq!(out, again, "the output is byte-identical between runs");
}

#[test]
fn json_lines_with_a_column_mapping_give_the_same_comparison() {
    let project = fixture().join("project");
    let schema = fixture().join("schema.json");
    let csv = fixture().join("jobs.csv");
    let jsonl = fixture().join("jobs.jsonl");
    let (p, s) = (project.to_str().unwrap(), schema.to_str().unwrap());
    let (a, err, code) = cli(&[
        "job-lineage-compare",
        p,
        "--schema",
        s,
        "--job-lineage",
        csv.to_str().unwrap(),
    ]);
    assert_eq!(code, Some(0), "{err}");
    let (b, err, code) = cli(&[
        "job-lineage-compare",
        p,
        "--schema",
        s,
        "--job-lineage",
        jsonl.to_str().unwrap(),
        "--map",
        "job_id=id",
        "--map",
        "table=tbl",
        "--map",
        "column=cols",
        "--map",
        "user=who",
        "--map",
        "time=ts",
    ]);
    assert_eq!(code, Some(0), "{err}\n{b}");
    let (a, b) = (assert_valid(&a), assert_valid(&b));
    assert_eq!(b["input"]["formats"][0], "jsonl");
    // the JSON lines export has no destination column: edges are matched by source
    assert_eq!(b["unexercised_edges"]["matching"], "by_source");
    assert_eq!(
        a["unexplained_reads"]["tables"],
        b["unexplained_reads"]["tables"]
    );
    assert_eq!(
        a["unexplained_reads"]["columns"],
        b["unexplained_reads"]["columns"]
    );
}

#[test]
fn a_missing_mapped_column_and_parquet_are_refused_without_echoing_values() {
    let project = fixture().join("project");
    let jobs = fixture().join("jobs.csv");
    let (out, _, code) = cli(&[
        "job-lineage-compare",
        project.to_str().unwrap(),
        "--job-lineage",
        jobs.to_str().unwrap(),
        "--map",
        "table=no_such_column",
    ]);
    assert_eq!(code, Some(2));
    assert!(out.contains("no_such_column"));
    assert!(!out.contains("acme.raw.orders"));
    let dir = std::env::temp_dir().join("kumosql_job_lineage_parquet");
    std::fs::create_dir_all(&dir).unwrap();
    let parquet = dir.join("lineage.parquet");
    std::fs::write(&parquet, b"PAR1").unwrap();
    let (out, _, code) = cli(&[
        "job-lineage-compare",
        project.to_str().unwrap(),
        "--job-lineage",
        parquet.to_str().unwrap(),
    ]);
    assert_eq!(code, Some(2));
    assert!(out.contains("Parquet"));
    let (_, _, code) = cli(&[
        "job-lineage-compare",
        project.to_str().unwrap(),
        "--job-lineage",
        jobs.to_str().unwrap(),
        "--from",
        "tomorrow",
    ]);
    assert_eq!(code, Some(2));
    let (_, _, code) = cli(&["job-lineage-compare", project.to_str().unwrap()]);
    assert_eq!(code, Some(2));
}

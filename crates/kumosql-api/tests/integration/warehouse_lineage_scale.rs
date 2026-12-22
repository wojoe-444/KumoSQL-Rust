//! `warehouse-lineage` at scale through the API: streamed job-history files in three forms, target
//! cones, shared and compact output, capped job ids and the JSON-lines record stream.

use std::path::{Path, PathBuf};

use kumosql_api::{
    run, warehouse_lineage_with, Output, ParityCoreRequest, Request, WarehouseChains,
    WarehouseFormat, WarehouseOutputOptions, WarehouseRowView, WAREHOUSE_LINEAGE_RECORDS_SCHEMA,
};
use serde_json::{json, Value};

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("kumosql_wl_scale_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, text).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn job(id: &str, destination: &str, query: &str) -> Value {
    json!({
        "job_id": id,
        "project_id": "p",
        "creation_time": "2026-11-10T06:00:00Z",
        "start_time": "2026-11-10T06:00:00Z",
        "end_time": "2026-11-10T06:10:00Z",
        "statement_type": "CREATE_TABLE_AS_SELECT",
        "destination_table": destination,
        "query": query,
    })
}

/// Chains of raw -> staging -> mart tables, a hub read by several marts, one table with many
/// writers, and each scheduled query run three times.
fn history() -> Vec<Value> {
    let mut rows = Vec::new();
    for run in 0..3 {
        for i in 0..12 {
            rows.push(job(
                &format!("stage_{i}_run{run}"),
                &format!("p.staging.s{i}"),
                &format!("CREATE OR REPLACE TABLE p.staging.s{i} AS SELECT id, v + {run} AS v FROM p.raw.r{i}"),
            ));
            rows.push(job(
                &format!("mart_{i}_run{run}"),
                &format!("p.mart.m{i}"),
                &format!("CREATE OR REPLACE TABLE p.mart.m{i} AS SELECT a.id, a.v + h.w AS v FROM p.staging.s{i} a JOIN p.raw.hub h USING (id) WHERE a.v > {run}"),
            ));
        }
    }
    for i in 0..14 {
        let mut insert = job(
            &format!("big_{i:02}"),
            "p.mart.big",
            &format!("INSERT INTO p.mart.big (id) SELECT id FROM p.raw.src{i}"),
        );
        insert["statement_type"] = json!("INSERT");
        rows.push(insert);
    }
    rows
}

fn jsonl(rows: &[Value]) -> String {
    rows.iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

fn csv(rows: &[Value]) -> String {
    let columns = [
        "job_id",
        "project_id",
        "creation_time",
        "start_time",
        "end_time",
        "statement_type",
        "destination_table",
        "query",
    ];
    let quote = |cell: &str| format!("\"{}\"", cell.replace('"', "\"\""));
    let mut text = columns.join(",") + "\n";
    for row in rows {
        let cells: Vec<String> = columns
            .iter()
            .map(|c| quote(row[*c].as_str().unwrap_or_default()))
            .collect();
        text.push_str(&cells.join(","));
        text.push('\n');
    }
    text
}

fn request(jobs: &Path, targets: &[&str], output: WarehouseOutputOptions) -> Request {
    Request::ParityCore(ParityCoreRequest::WarehouseLineage {
        procedures: Vec::new(),
        files: Default::default(),
        compiled: None,
        jobs: vec![jobs.to_path_buf()],
        project: None,
        columns: None,
        roots: vec!["p.raw.*".into()],
        targets: targets.iter().map(|t| t.to_string()).collect(),
        rows: WarehouseRowView::PerWriter,
        window_start: None,
        window_end: None,
        schema: None,
        output,
    })
}

fn document(output: Output) -> Value {
    assert_eq!(output.exit_code, 0, "{}", output.stdout);
    serde_json::from_str(&output.stdout).unwrap_or_else(|_| panic!("{}", output.stdout))
}

fn lines(output: Output) -> Vec<Value> {
    assert_eq!(output.exit_code, 0, "{}", output.stdout);
    assert!(output.stdout.ends_with('\n'));
    output
        .stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|_| panic!("{l}")))
        .collect()
}

fn defaults() -> WarehouseOutputOptions {
    WarehouseOutputOptions::default()
}

fn jsonl_format() -> WarehouseOutputOptions {
    WarehouseOutputOptions {
        format: WarehouseFormat::Jsonl,
        ..defaults()
    }
}

#[test]
fn json_lines_csv_and_array_exports_build_the_same_document() {
    let scratch = Scratch::new("forms");
    let rows = history();
    let forms = [
        scratch.write("jobs.jsonl", &jsonl(&rows)),
        scratch.write("jobs.json", &serde_json::to_string_pretty(&rows).unwrap()),
        scratch.write("jobs.csv", &csv(&rows)),
    ];
    let mut documents: Vec<Value> = forms
        .iter()
        .map(|path| document(run(&request(path, &[], defaults()), false)))
        .collect();
    for doc in &mut documents {
        doc["inputs"]["job_sources"] = json!([]); // the file names differ
    }
    assert_eq!(documents[0], documents[1]);
    assert_eq!(documents[0], documents[2]);
    // three runs of each scheduled query fold into one writer
    let sales = documents[0]["columns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["table"] == "p.mart.m3" && r["column"] == "id")
        .unwrap();
    assert_eq!(sales["writer_runs"], 3);
    assert_eq!(sales["writer_job_id"], "mart_3_run2");
    // 12 staging, 12 mart, 1 many-writer table; folded runs count once
    assert_eq!(documents[0]["inputs"]["jobs"], 12 + 12 + 14);
}

#[test]
fn a_target_cone_equals_the_full_document_filtered() {
    let scratch = Scratch::new("cone");
    let path = scratch.write("jobs.jsonl", &jsonl(&history()));
    let full = document(run(&request(&path, &[], defaults()), false));
    for pattern in [
        "p.mart.m5",
        "p.mart.m1*",
        "p.staging.s2",
        "p.mart.big",
        "p.nothing.*",
    ] {
        let targeted = document(run(&request(&path, &[pattern], defaults()), false));
        let wanted = |table: &str| {
            let regex = pattern.replace('.', r"\.").replace('*', ".*");
            regex_lite_match(&regex, table)
        };
        let columns: Vec<&Value> = full["columns"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| wanted(r["table"].as_str().unwrap()))
            .collect();
        let got: Vec<&Value> = targeted["columns"].as_array().unwrap().iter().collect();
        assert_eq!(got, columns, "{pattern}");
        // table rows of the cone, the same as the full document's but for the row counts
        let reached: std::collections::BTreeSet<&str> = columns
            .iter()
            .flat_map(|r| {
                std::iter::once(r["table"].as_str().unwrap())
                    .chain(
                        r["sources"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|s| s["table"].as_str().unwrap()),
                    )
                    .chain(
                        r["chain"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|s| s["table"].as_str().unwrap()),
                    )
                    .chain(
                        r["ends"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|s| s["table"].as_str().unwrap()),
                    )
            })
            .collect();
        let tables: Vec<Value> = full["tables"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| {
                let name = t["table"].as_str().unwrap();
                reached.contains(name) || wanted(name)
            })
            .map(|t| {
                let mut t = t.clone();
                if !wanted(t["table"].as_str().unwrap()) {
                    t["column_rows"] = json!(0);
                    t["complete_rows"] = json!(0);
                }
                t
            })
            .collect();
        assert_eq!(targeted["tables"], Value::Array(tables), "{pattern}");
    }
}

/// `*` matches any run of characters, as the lineage patterns do; a tiny matcher for the test.
fn regex_lite_match(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split(".*").collect();
    let unescape = |s: &str| s.replace(r"\.", ".");
    let mut rest = text;
    for (i, part) in parts.iter().enumerate() {
        let part = unescape(part);
        if i == 0 {
            match rest.strip_prefix(part.as_str()) {
                Some(r) => rest = r,
                None => return false,
            }
        } else if i == parts.len() - 1 {
            return rest.ends_with(part.as_str());
        } else {
            match rest.find(part.as_str()) {
                Some(at) => rest = &rest[at + part.len()..],
                None => return false,
            }
        }
    }
    rest.is_empty()
}

#[test]
fn the_default_output_is_the_document_the_function_returns() {
    let scratch = Scratch::new("default");
    let path = scratch.write("jobs.jsonl", &jsonl(&history()));
    let output = document(run(&request(&path, &["p.mart.m1"], defaults()), false));
    let direct = warehouse_lineage_with(
        std::slice::from_ref(&path),
        None,
        None,
        &["p.raw.*".to_string()],
        &["p.mart.m1".to_string()],
        WarehouseRowView::PerWriter,
        None,
        None,
        None,
        &defaults(),
    )
    .unwrap();
    assert_eq!(output, direct.to_value());
    // the additive fields are absent unless asked for
    assert!(output.get("chain_steps").is_none());
    assert!(output["columns"][0].get("chain_refs").is_none());
    assert!(output["tables"]
        .as_array()
        .unwrap()
        .iter()
        .all(|t| t.get("readers_total").is_none()));
}

#[test]
fn a_detail_lists_a_capped_number_of_job_ids() {
    let scratch = Scratch::new("cap");
    let path = scratch.write("jobs.jsonl", &jsonl(&history()));
    let detail = |cap: Option<usize>| {
        let doc = document(run(
            &request(
                &path,
                &["p.mart.big"],
                WarehouseOutputOptions {
                    detail_job_ids: cap,
                    ..defaults()
                },
            ),
            false,
        ));
        doc["tables"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["table"] == "p.mart.big")
            .unwrap()["detail"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let default = detail(None);
    assert!(default.contains("big_09 and 4 more)"), "{default}");
    assert!(!default.contains("big_10"));
    assert!(detail(Some(0)).contains("(14 jobs)"));
    assert!(detail(Some(20)).contains("big_13)"));
}

#[test]
fn shared_and_compact_output_are_smaller_and_say_what_they_dropped() {
    let scratch = Scratch::new("shape");
    let path = scratch.write("jobs.jsonl", &jsonl(&history()));
    let size = |output: &Output| output.stdout.len();
    let inline = run(&request(&path, &["p.mart.m4"], defaults()), false);
    let shared = run(
        &request(
            &path,
            &["p.mart.m4"],
            WarehouseOutputOptions {
                chains: WarehouseChains::Shared,
                ..defaults()
            },
        ),
        false,
    );
    let compact = run(
        &request(
            &path,
            &["p.mart.m4"],
            WarehouseOutputOptions {
                compact: true,
                detail_job_ids: Some(3),
                ..defaults()
            },
        ),
        false,
    );
    assert!(
        size(&compact) < size(&inline),
        "{} {}",
        size(&compact),
        size(&inline)
    );
    let shared = document(shared);
    assert!(!shared["chain_steps"].as_array().unwrap().is_empty());
    for row in shared["columns"].as_array().unwrap() {
        assert!(row["chain"].as_array().unwrap().is_empty());
        for reference in row["chain_refs"].as_array().unwrap() {
            let id = reference["step"].as_u64().unwrap() as usize;
            assert_eq!(shared["chain_steps"][id]["id"], id);
        }
    }
    let compact = document(compact);
    let hub = compact["tables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["table"] == "p.raw.hub")
        .unwrap();
    assert_eq!(hub["readers"].as_array().unwrap().len(), 3);
    assert_eq!(hub["readers_total"], 12);
    assert!(compact["columns"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["chain"].as_array().unwrap().is_empty()));
}

#[test]
fn json_lines_records_match_the_document_and_the_schema() {
    let scratch = Scratch::new("records");
    let path = scratch.write("jobs.jsonl", &jsonl(&history()));
    let shared = WarehouseOutputOptions {
        chains: WarehouseChains::Shared,
        ..jsonl_format()
    };
    let output = run(&request(&path, &["p.mart.m2", "p.mart.m3"], shared), false);
    let again = run(&request(&path, &["p.mart.m2", "p.mart.m3"], shared), false);
    assert_eq!(output.stdout, again.stdout, "deterministic");
    let records = lines(output);

    let doc = document(run(
        &request(
            &path,
            &["p.mart.m2", "p.mart.m3"],
            WarehouseOutputOptions {
                chains: WarehouseChains::Shared,
                ..defaults()
            },
        ),
        false,
    ));
    let strip = |record: &Value| {
        let mut record = record.clone();
        record.as_object_mut().unwrap().remove("record");
        record
    };
    let of = |kind: &str| -> Vec<Value> {
        records
            .iter()
            .filter(|r| r["record"] == kind)
            .map(strip)
            .collect()
    };
    assert_eq!(records[0]["record"], "header");
    assert_eq!(records[0]["schema"], "kumosql/warehouse-lineage-records/v1");
    assert_eq!(records[1]["record"], "inputs");
    assert_eq!(records[2]["record"], "summary");
    assert_eq!(of("inputs"), vec![doc["inputs"].clone()]);
    assert_eq!(of("summary"), vec![doc["summary"].clone()]);
    assert_eq!(Value::Array(of("table")), doc["tables"]);
    assert_eq!(Value::Array(of("column")), doc["columns"]);
    assert_eq!(Value::Array(of("chain_step")), doc["chain_steps"]);

    // every record has the shape the records schema gives it
    let schema: Value = serde_json::from_str(WAREHOUSE_LINEAGE_RECORDS_SCHEMA).unwrap();
    for record in &records {
        let kind = record["record"].as_str().unwrap();
        let shape = &schema["$defs"][format!("{kind}_record")];
        assert!(shape.is_object(), "{kind}");
        for key in shape["required"].as_array().unwrap() {
            assert!(record.get(key.as_str().unwrap()).is_some(), "{kind}: {key}");
        }
        for key in record.as_object().unwrap().keys() {
            assert!(
                shape["properties"].get(key).is_some(),
                "{kind}: unexpected {key}"
            );
        }
    }
}

#[test]
fn the_records_schema_is_the_document_schema_with_a_record_field() {
    let records: Value = serde_json::from_str(WAREHOUSE_LINEAGE_RECORDS_SCHEMA).unwrap();
    let document: Value = serde_json::from_str(
        &std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("schemas/v1/warehouse-lineage.schema.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let tagged = |kind: &str, shape: &Value| {
        let mut shape = shape.clone();
        let object = shape.as_object_mut().unwrap();
        let mut required = vec![json!("record")];
        required.extend(object["required"].as_array().unwrap().iter().cloned());
        object.insert("required".into(), Value::Array(required));
        let mut properties = serde_json::Map::new();
        properties.insert("record".into(), json!({"const": kind}));
        properties.extend(object["properties"].as_object().unwrap().clone());
        object.insert("properties".into(), Value::Object(properties));
        shape
    };
    let defs = &records["$defs"];
    assert_eq!(
        defs["inputs_record"],
        tagged("inputs", &document["properties"]["inputs"])
    );
    assert_eq!(
        defs["summary_record"],
        tagged("summary", &document["properties"]["summary"])
    );
    assert_eq!(
        defs["table_record"],
        tagged("table", &document["properties"]["tables"]["items"])
    );
    assert_eq!(
        defs["column_record"],
        tagged("column", &document["properties"]["columns"]["items"])
    );
    assert_eq!(
        defs["chain_step_record"],
        tagged("chain_step", &document["$defs"]["shared_chain_step"])
    );
    for (name, shape) in document["$defs"].as_object().unwrap() {
        assert_eq!(&defs[name], shape, "{name}");
    }
    // the document schema names every field the rows can carry
    assert!(document["properties"]["columns"]["items"]["properties"]
        .get("chain_refs")
        .is_some());
    assert!(document["properties"].get("chain_steps").is_some());
    assert!(document["properties"]["tables"]["items"]["properties"]
        .get("readers_total")
        .is_some());
}

#[test]
fn a_bad_option_or_file_is_an_error_not_a_record_stream() {
    let scratch = Scratch::new("errors");
    let path = scratch.write(
        "jobs.jsonl",
        "{\"query\": \"SELECT secret FROM t\"}\nnot json\n",
    );
    let out = run(&request(&path, &[], jsonl_format()), false);
    assert_ne!(out.exit_code, 0);
    let doc: Value = serde_json::from_str(&out.stdout).unwrap();
    assert!(doc["error"]["message"]
        .as_str()
        .unwrap()
        .contains("could not be read"));
    assert!(!out.stdout.contains("secret"));
    assert!(WarehouseChains::parse("sideways").is_err());
    assert!(WarehouseFormat::parse("xml").is_err());
    assert_eq!(
        WarehouseFormat::parse("jsonl").unwrap(),
        WarehouseFormat::Jsonl
    );
}

use super::{checked, compact, fixture, input_error, kumosql, ok, schema_of, Run};
use serde_json::{json, Value};

#[test]
fn jobs_extend_a_declared_source_and_identify_its_writer() {
    let graph = fixture("lineage/graph.json");
    let plain = kumosql(&["lineage", "--compiled-graph", &graph]);
    compact(&plain);
    let doc = checked(&plain, "lineage");
    assert_eq!(doc["complete"], true);
    assert_eq!(doc["node_identities"], json!({}));
    let rows = doc["column_lineage"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    let total = &rows[0];
    assert_eq!(total["node"], "proj.core.totals");
    assert_eq!(total["column"], "revenue");
    assert_eq!(total["transform"], "aggregated");
    assert_eq!(total["status"], "traced");
    assert_eq!(
        total["sources"],
        json!([{"node":"proj.stage.paid","column":"amount"}])
    );

    let history = fixture("lineage/history.json");
    let args = ["lineage", "--compiled-graph", &graph, "--jobs", &history];
    let enriched = kumosql(&args);
    compact(&enriched);
    assert_eq!(enriched.stdout, kumosql(&args).stdout);
    let doc = checked(&enriched, "lineage");
    assert_eq!(
        doc["node_identities"]["proj.stage.paid"],
        json!({"job_id":"paid_orders","step":1})
    );
    let rows = doc["column_lineage"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0], *total);
    assert_eq!(rows[1]["node"], "proj.stage.paid");
    assert_eq!(
        rows[1]["sources"],
        json!([{"node":"proj.raw.orders","column":"amount"}])
    );
    assert_eq!(rows[1]["filters"][0]["kind"], "where");

    let folder = kumosql(&[
        "lineage",
        "--compiled-graph",
        &graph,
        "--jobs",
        &fixture("lineage/jobs"),
        "--offline",
        "--pretty",
    ]);
    ok(&folder);
    assert!(folder.stdout.starts_with("{\n"));
    // The manifest of the folder lists scripts, and the history lists runs.
    let mut listed = checked(&folder, "lineage");
    assert_eq!(listed["jobs_read"], json!({"scripts": 1}));
    assert_eq!(doc["jobs_read"]["rows"], 1);
    listed["jobs_read"] = doc["jobs_read"].clone();
    assert_eq!(listed, doc);

    let mut invalid = doc;
    invalid["column_lineage"][0]["sources"][0]["column"] = json!(123);
    let validator = jsonschema::validator_for(&schema_of("lineage")).unwrap();
    assert!(!validator.is_valid(&invalid));
}

#[test]
fn competing_jobs_are_both_traced() {
    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("competing.json");
    let history = json!([
        {"job_id":"first","destination_table":"proj.stage.paid","query":"SELECT amount FROM `proj.raw.orders`"},
        {"job_id":"second","destination_table":"proj.stage.paid","query":"SELECT total AS amount FROM `proj.raw.orders`"}
    ]);
    std::fs::write(&path, history.to_string()).unwrap();
    let run = kumosql(&[
        "lineage",
        "--compiled-graph",
        &fixture("lineage/graph.json"),
        "--jobs",
        &path.to_string_lossy(),
    ]);
    compact(&run);
    let doc = checked(&run, "lineage");
    // both writers are traced and the declaration resolves to their union; the union is an
    // info note, so no gap is left
    assert_eq!(doc["complete"], true);
    assert_eq!(doc["gaps"], json!({}));
    assert_eq!(
        doc["node_identities"],
        json!({"proj.stage.paid": {"job_id": "first", "step": 1}})
    );
    let rows = doc["column_lineage"].as_array().unwrap();
    let paid = rows
        .iter()
        .find(|r| r["node"] == "proj.stage.paid" && r["column"] == "amount")
        .expect("the declared table has lineage");
    let sources: Vec<&str> = paid["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["column"].as_str().unwrap())
        .collect();
    assert_eq!(sources, ["amount", "total"]);
}

#[test]
fn schema_expands_stars_without_hiding_compilation_errors() {
    let graph = fixture("lineage/partial.json");
    let plain = kumosql(&["lineage", "--compiled-graph", &graph]);
    compact(&plain);
    let partial = checked(&plain, "lineage");
    assert_eq!(partial["gaps"]["unexpanded_star"], 1);
    let expanded = kumosql(&[
        "lineage",
        "--compiled-graph",
        &graph,
        "--schema",
        &fixture("schema.json"),
    ]);
    compact(&expanded);
    let doc = checked(&expanded, "lineage");
    assert_eq!(doc["complete"], false);
    assert_eq!(doc["gaps"], json!({"compilation_error": 1}));
    assert!(doc["column_lineage"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["column"] == "amount"));
    assert!(!expanded.stdout.contains("private"));
}

#[test]
fn errors_are_structured_and_keep_inputs_private() {
    for args in [
        vec!["lineage", "--jobs", "jobs.json"],
        // the query is read from stdin, so the schema cannot be
        vec!["lineage", "--schema", "-"],
        vec![
            "lineage",
            "SELECT 'private'",
            "--compiled-graph",
            "graph.json",
        ],
    ] {
        let run = kumosql(&args);
        input_error(&run, "bad_arguments");
        assert!(!run.stdout.contains("private") && !run.stderr.contains("private"));
    }
    for (file, kind) in [
        ("missing.json", "not_found"),
        ("lineage/jobs", "not_readable"),
        ("lineage/history.json", "bad_input"),
        ("schema.json", "bad_input"),
        ("lineage/jobs/paid.sql", "bad_input"),
    ] {
        let run = kumosql(&["lineage", "--compiled-graph", &fixture(file)]);
        input_error(&run, kind);
        assert!(!run.stdout.contains("SELECT") && !run.stderr.contains("SELECT"));
    }
    for (flag, file, kind) in [
        ("--jobs", "missing.json", "not_found"),
        ("--jobs", "lineage/invalid-jobs.json", "bad_input"),
        ("--jobs", "bad_schema.json", "bad_input"),
        ("--schema", "bad_schema.json", "bad_schema_file"),
    ] {
        let run = kumosql(&[
            "lineage",
            "--compiled-graph",
            &fixture("lineage/graph.json"),
            flag,
            &fixture(file),
        ]);
        input_error(&run, kind);
        for text in [&run.stdout, &run.stderr] {
            assert!(
                !text.contains("private") && !text.contains("fixtures"),
                "{text}"
            );
        }
    }
}

fn ndjson_lines(run: &Run, command: &str) -> Vec<Value> {
    ok(run);
    assert!(!run.stdout.contains("\n\n"));
    let schema = schema_of("lineage");
    let validator = jsonschema::validator_for(&schema).unwrap();
    run.stdout
        .lines()
        .map(|line| {
            let record: Value = serde_json::from_str(line).expect("each line is a JSON object");
            let errors: Vec<String> = validator
                .iter_errors(&record)
                .map(|e| format!("{} at {}", e, e.instance_path()))
                .collect();
            assert!(errors.is_empty(), "{}\n{line}", errors.join("\n"));
            assert_eq!(record["command"], command);
            record
        })
        .collect()
}

#[test]
fn a_model_query_reports_its_neighborhood_and_what_it_analyzed() {
    let graph = fixture("lineage/targeted.json");
    let args = [
        "lineage",
        "--compiled-graph",
        &graph,
        "--model",
        "fct_sales",
        "--column",
        "doubled",
    ];
    let run = kumosql(&args);
    compact(&run);
    assert_eq!(run.stdout, kumosql(&args).stdout);
    let doc = checked(&run, "lineage");
    assert_eq!(doc["target"]["model"], "acme.shop.fct_sales");
    assert_eq!(doc["target"]["models_analyzed"], 3);
    assert_eq!(doc["target"]["models_total"], 5);
    assert_eq!(doc["edges"].as_array().unwrap().len(), 3);
    // the unparseable model is not an ancestor or a descendant, so it is never read
    assert_eq!(doc["complete"], true);
    assert_eq!(doc["gaps"], json!({}));
    let whole = kumosql(&["lineage", "--compiled-graph", &graph]);
    assert_eq!(checked(&whole, "lineage")["complete"], false);

    let shallow = kumosql(&[
        "lineage",
        "--compiled-graph",
        &graph,
        "--model",
        "fct_sales",
        "--depth",
        "1",
    ]);
    let doc = checked(&shallow, "lineage");
    assert_eq!(
        doc["target"]["upstream_models"],
        json!(["acme.shop.stg_orders"])
    );
    assert_eq!(
        doc["target"]["downstream_models"],
        json!(["acme.shop.rpt_daily"])
    );

    let counts = kumosql(&[
        "lineage",
        "--compiled-graph",
        &graph,
        "--model",
        "fct_sales",
        "--summary",
    ]);
    let doc = checked(&counts, "lineage");
    assert_eq!(doc["column_lineage"], json!([]));
    assert!(doc.get("edges").is_none());
    assert_eq!(
        doc["summary"]["downstream"]["by_transform"]["aggregated"],
        1
    );
}

#[test]
fn edges_stream_as_one_record_per_line() {
    let graph = fixture("lineage/targeted.json");
    let run = kumosql(&[
        "lineage",
        "--compiled-graph",
        &graph,
        "--model",
        "fct_sales",
        "--format",
        "ndjson",
    ]);
    let records = ndjson_lines(&run, "lineage");
    // every column of the model: three feed it through stg_orders (which three more feed) and
    // two of its columns build rpt_daily columns
    assert_eq!(records.len(), 8);
    assert!(records.iter().all(|r| r["record"] == "edge"));
    let whole = kumosql(&["lineage", "--compiled-graph", &graph, "--format", "ndjson"]);
    assert!(ndjson_lines(&whole, "lineage").len() >= 6);

    // a record that breaks the published shape is rejected
    let validator = jsonschema::validator_for(&schema_of("lineage")).unwrap();
    let mut broken = records[0].clone();
    broken["transform"] = json!("magic");
    assert!(!validator.is_valid(&broken));
    let mut extra = records[0].clone();
    extra["unexpected"] = json!(1);
    assert!(!validator.is_valid(&extra));
}

#[test]
fn bad_targets_and_combinations_are_argument_errors() {
    let graph = fixture("lineage/targeted.json");
    for extra in [
        vec!["--model", "nope"],
        vec!["--model", "fct_sales", "--column", "missing"],
    ] {
        let mut args = vec!["lineage", "--compiled-graph", graph.as_str()];
        args.extend(extra);
        input_error(&kumosql(&args), "bad_arguments");
    }
    for extra in [
        vec!["--column", "doubled"],
        vec!["--depth", "1"],
        vec!["--summary", "--format", "ndjson"],
        vec!["--model", "fct_sales", "--format", "xml"],
    ] {
        let mut args = vec!["lineage", "--compiled-graph", graph.as_str()];
        args.extend(extra);
        assert_ne!(kumosql(&args).code, 0);
    }
    // a model needs a compiled graph
    input_error(
        &kumosql(&["lineage", "select 1", "--model", "x"]),
        "bad_arguments",
    );
}

#[test]
fn impact_by_column_merges_project_jobs_and_readers() {
    let project = fixture("lineage/project");
    let usage = fixture("lineage/usage.csv");
    let jobs = fixture("lineage/job-summary.json");
    let args = [
        "impact",
        &project,
        "--target",
        "shop.stg_orders.amount",
        "--usage",
        &usage,
        "--jobs",
        &jobs,
    ];
    let run = kumosql(&args);
    compact(&run);
    assert_eq!(run.stdout, kumosql(&args).stdout);
    let doc = checked(&run, "impact");
    let column = &doc["column_impact"];
    assert_eq!(column["target"]["node"], "shop.stg_orders");
    assert_eq!(column["edges"].as_array().unwrap().len(), 3);
    assert_eq!(
        column["summary"]["downstream"]["by_source"],
        json!({"jobs": 1, "project": 2})
    );
    assert_eq!(
        column["summary"]["consumers"]["by_source"],
        json!({"bi": 1, "jobs": 1})
    );

    let counts = kumosql(&[
        "impact",
        &project,
        "--target",
        "shop.stg_orders.amount",
        "--usage",
        &usage,
        "--summary",
    ]);
    let doc = checked(&counts, "impact");
    assert!(doc["column_impact"].get("edges").is_none());
    assert_eq!(doc["column_impact"]["summary"]["downstream"]["edges"], 2);

    let records = kumosql(&[
        "impact",
        &project,
        "--table",
        "shop.stg_orders",
        "--column",
        "amount",
        "--usage",
        &usage,
        "--format",
        "ndjson",
    ]);
    let lines = ndjson_lines(&records, "impact");
    let kinds: Vec<&str> = lines
        .iter()
        .map(|l| l["record"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["edge", "edge", "consumer", "consumer"]);

    input_error(
        &kumosql(&[
            "impact",
            &project,
            "--table",
            "shop.stg_orders",
            "--format",
            "ndjson",
        ]),
        "bad_arguments",
    );
    input_error(
        &kumosql(&["impact", &project, "--target", "stg_orders"]),
        "bad_arguments",
    );
    assert_ne!(kumosql(&["impact", &project]).code, 0);
}

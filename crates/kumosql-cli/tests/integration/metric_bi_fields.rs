//! `kumosql metric-candidates --assets`: the calculated fields of Tableau workbooks are compared
//! with the warehouse columns. The output validates against the schema, equals the library's,
//! is deterministic, lists what could not be read, and rejects a bad path.

use std::path::{Path, PathBuf};
use std::process::Command as Process;

use kumosql_cli::{Command, Request};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/metric_bi")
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
    assert_eq!(doc["schema"], Command::MetricCandidates.schema_id());
    let schema: Value = serde_json::from_str(Command::MetricCandidates.json_schema()).unwrap();
    jsonschema::meta::validate(&schema).unwrap();
    let v = jsonschema::validator_for(&schema).unwrap();
    if let Err(err) = v.validate(&doc) {
        panic!("output failed schema validation: {err}\n{doc:#}");
    }
    doc
}

fn key(id: &Value) -> String {
    match id["kind"].as_str().unwrap() {
        "column" => format!(
            "{}.{}",
            id["model"].as_str().unwrap().rsplit('.').next().unwrap(),
            id["column"].as_str().unwrap()
        ),
        _ => format!(
            "{}#{}",
            id["asset"].as_str().unwrap(),
            id["field"].as_str().unwrap()
        ),
    }
}

fn run(extra: &[&str]) -> (String, Value) {
    let project = fixture().join("project");
    let schema = fixture().join("schema.json");
    let workbooks = fixture().join("workbooks");
    let mut args = vec![
        "metric-candidates",
        project.to_str().unwrap(),
        "--schema",
        schema.to_str().unwrap(),
        "--no-config",
        "--assets",
        workbooks.to_str().unwrap(),
    ];
    args.extend_from_slice(extra);
    let (out, err, code) = cli(&args);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(&out);
    (out, doc)
}

fn cluster_of<'a>(doc: &'a Value, members: &[&str]) -> &'a Value {
    doc["clusters"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| {
            let keys: Vec<String> = c["members"].as_array().unwrap().iter().map(key).collect();
            members.iter().all(|m| keys.iter().any(|k| k == m))
        })
        .unwrap_or_else(|| panic!("no cluster with {members:?}"))
}

#[test]
fn a_workbook_field_clusters_with_the_warehouse_column_and_the_diff_names_where_it_is_written() {
    let (out, doc) = run(&[]);
    let cluster = cluster_of(
        &doc,
        &[
            "refund_stats.refund_rate",
            "workbooks/refund_dashboard.twb#Calc_RefundRate",
        ],
    );
    let id = cluster["id"].as_str().unwrap();
    let diffs: Vec<&Value> = doc["differences"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["cluster"] == id)
        .collect();
    let d = diffs
        .iter()
        .find(|d| {
            [&d["a"], &d["b"]]
                .iter()
                .any(|m| key(m) == "workbooks/refund_dashboard.twb#Calc_RefundRate")
        })
        .expect("a diff of the pair");
    let kinds: Vec<&str> = d["diff"]["differences"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["kind"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"ratio_denominator"), "{kinds:?}");
    // Where the workbook side is written: the file, the data source, the sheet and the field.
    let (bi, _) = if d["a_location"].is_object() {
        (&d["a_location"], &d["b_location"])
    } else {
        (&d["b_location"], &d["a_location"])
    };
    assert_eq!(bi["asset"], "workbooks/refund_dashboard.twb");
    assert_eq!(bi["data_source"], "Orders");
    assert_eq!(bi["field"], "Calc_RefundRate");
    assert_eq!(bi["caption"], "Refund Rate");
    assert_eq!(bi["sheets"][0], "Refunds by Day");
    assert!(bi["line"].as_u64().unwrap() > 1);
    // The output is deterministic and equals the library's.
    let (again, _) = run(&[]);
    assert_eq!(out, again);
    let api = kumosql_cli::run(
        &Request::MetricCandidates {
            usage: Vec::new(),
            project_dir: fixture().join("project"),
            compiled: None,
            select: Vec::new(),
            tags: Vec::new(),
            folders: Vec::new(),
            candidate_threshold: None,
            split_threshold: None,
            abbreviations: Vec::new(),
            compare_within_model: false,
            assume_grain: Vec::new(),
            assets: vec![fixture().join("workbooks")],
            malloy: Vec::new(),
            config: None,
            schema: Some(fixture().join("schema.json")),
        },
        false,
    );
    assert_eq!(out, api.stdout);
}

#[test]
fn formulas_that_could_not_be_read_are_listed_with_their_reason() {
    let (_, doc) = run(&[]);
    let unparsed = doc["unparsed"].as_array().unwrap();
    let reasons: Vec<(&str, &str)> = unparsed
        .iter()
        .map(|u| (u["name"].as_str().unwrap(), u["reason"].as_str().unwrap()))
        .collect();
    assert!(reasons.contains(&("Customer Spend", "level_of_detail_expression")));
    assert!(reasons.contains(&("Running Gross", "table_calculation: RUNNING_SUM")));
    // Never dropped: each one is also a field with its unresolved reason.
    for u in unparsed {
        let field = doc["bi_fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == u["name"] && f["id"]["asset"] == u["asset"])
            .unwrap();
        assert_eq!(field["parsed"], false);
        assert_eq!(field["definition"]["unresolved"][0]["reason"], u["reason"]);
    }
}

#[test]
fn two_workbooks_defining_one_caption_differently_are_reported_with_the_warehouse_column() {
    let (_, doc) = run(&[]);
    let assets = doc["assets"].as_array().unwrap();
    assert_eq!(assets.len(), 5);
    assert!(assets.iter().all(|a| a.get("problem").is_none()));
    let cluster = cluster_of(
        &doc,
        &[
            "active_customers.active_customers",
            "workbooks/active_a.twb#Calc_Active",
            "workbooks/active_b.twb#Calc_Active2",
        ],
    );
    let id = cluster["id"].as_str().unwrap();
    let pair = doc["differences"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| {
            d["cluster"] == id
                && key(&d["a"]).starts_with("workbooks/active_a")
                && key(&d["b"]).starts_with("workbooks/active_b")
        })
        .expect("the two workbook fields are compared");
    let kinds: Vec<&str> = pair["diff"]["differences"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["kind"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"distinct_vs_rows"), "{kinds:?}");
}

#[test]
fn without_assets_nothing_about_workbooks_is_in_the_document() {
    let project = fixture().join("project");
    let schema = fixture().join("schema.json");
    let (out, err, code) = cli(&[
        "metric-candidates",
        project.to_str().unwrap(),
        "--schema",
        schema.to_str().unwrap(),
        "--no-config",
    ]);
    assert_eq!(code, Some(0), "{err}");
    let doc = assert_valid(&out);
    for k in ["assets", "bi_fields", "unparsed", "differences"] {
        assert!(doc.get(k).is_none(), "{k}");
    }
}

#[test]
fn a_missing_or_wrong_asset_path_is_rejected() {
    let project = fixture().join("project");
    let schema = fixture().join("schema.json");
    for path in [fixture().join("missing"), fixture().join("schema.json")] {
        let (out, _, code) = cli(&[
            "metric-candidates",
            project.to_str().unwrap(),
            "--schema",
            schema.to_str().unwrap(),
            "--no-config",
            "--assets",
            path.to_str().unwrap(),
        ]);
        assert_ne!(code, Some(0), "{out}");
        let doc: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(doc["error"]["kind"], "bad_input", "{doc}");
    }
}

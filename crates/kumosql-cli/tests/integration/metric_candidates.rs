//! `kumosql metric-candidates`: the JSON document validates against its schema, equals the
//! library's output, is deterministic, reads the `metrics` section of the config file (a flag
//! beats the file, the file beats the default) and rejects bad input.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as Process;

use kumosql_cli::{Command, FloatArg, Request};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/metric_candidates")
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
    assert_eq!(
        schema["$schema"],
        "https://json-schema.org/draft/2020-12/schema"
    );
    assert_eq!(schema["properties"]["schema"]["const"], doc["schema"]);
    jsonschema::meta::validate(&schema).unwrap();
    let v = jsonschema::validator_for(&schema).unwrap();
    if let Err(err) = v.validate(&doc) {
        panic!("output failed schema validation: {err}\n{doc:#}");
    }
    doc
}

/// `model.column` of a member.
fn member(m: &Value) -> String {
    format!(
        "{}.{}",
        m["model"].as_str().unwrap().rsplit('.').next().unwrap(),
        m["column"].as_str().unwrap()
    )
}

fn cluster_members(doc: &Value) -> Vec<Vec<String>> {
    doc["clusters"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            c["members"]
                .as_array()
                .unwrap()
                .iter()
                .map(member)
                .collect()
        })
        .collect()
}

fn args<'a>(project: &'a str, schema: &'a str, extra: &[&'a str]) -> Vec<&'a str> {
    let mut a = vec!["metric-candidates", project, "--schema", schema];
    a.extend_from_slice(extra);
    a
}

#[test]
fn the_output_validates_equals_the_library_and_is_deterministic() {
    let project = fixture().join("project");
    let schema = fixture().join("schema.json");
    let (p, s) = (project.to_str().unwrap(), schema.to_str().unwrap());
    let (out, err, code) = cli(&args(p, s, &["--no-config"]));
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(&out);

    let clusters = cluster_members(&doc);
    let rates = [
        "refund_rate_by_customer.refund_rate",
        "refunded_share_by_customer.pct_refunded",
        "customer_refund_summary.refund_pct",
    ];
    assert!(
        clusters
            .iter()
            .any(|c| rates.iter().all(|r| c.contains(&r.to_string()))),
        "{clusters:?}"
    );
    // The pass-through copies are reported with their origin and never clustered.
    let excluded: Vec<(String, String)> = doc["excluded_passthroughs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (member(&e["id"]), member(&e["origin"])))
        .collect();
    assert!(excluded.contains(&(
        "stg_refund_totals.refund_count".into(),
        "refund_totals.refund_count".into()
    )));
    assert!(clusters
        .iter()
        .flatten()
        .all(|m| m != "stg_refund_totals.refund_count"));
    // Generic words alone do not cluster.
    assert!(clusters
        .iter()
        .all(|c| !(c.contains(&"order_stats.order_count".into())
            && c.contains(&"session_stats.session_count".into()))));
    // Every pair carries its signal breakdown.
    let pair = &doc["clusters"][0]["pairs"][0];
    for signal in ["name", "description", "meaning", "consumers"] {
        assert!(pair["signals"][signal]["evidence"].is_object(), "{signal}");
    }
    assert!(doc["stats"]["compared_pairs"].as_u64().unwrap() < 100);
    assert!(doc.get("config").is_none());

    let api = kumosql_cli::run(
        &Request::MetricCandidates {
            usage: Vec::new(),
            project_dir: project.clone(),
            compiled: None,
            select: Vec::new(),
            tags: Vec::new(),
            folders: Vec::new(),
            candidate_threshold: None,
            split_threshold: None,
            abbreviations: Vec::new(),
            compare_within_model: false,
            assume_grain: Vec::new(),
            assets: Vec::new(),
            malloy: Vec::new(),
            config: None,
            schema: Some(schema.clone()),
        },
        false,
    );
    assert_eq!(out, api.stdout);

    let (again, _, _) = cli(&args(p, s, &["--no-config"]));
    assert_eq!(out, again, "the output is byte-identical between runs");
}

#[test]
fn the_models_can_be_selected() {
    let project = fixture().join("project");
    let schema = fixture().join("schema.json");
    let (p, s) = (project.to_str().unwrap(), schema.to_str().unwrap());
    let (out, err, code) = cli(&args(
        p,
        s,
        &["--no-config", "--select", "refund_*_by_customer"],
    ));
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(&out);
    assert_eq!(doc["stats"]["inputs"], 1);
    assert_eq!(
        doc["settings"]["selection"]["models"][0],
        "refund_*_by_customer"
    );
    let (out, _, code) = cli(&args(p, s, &["--no-config", "--tag", "finance"]));
    assert_eq!(code, Some(0));
    assert_eq!(assert_valid(&out)["stats"]["inputs"], 2);
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-metric-candidates")
            .join(format!("{name}-{}", std::process::id()));
        if dir.exists() {
            fs::remove_dir_all(&dir).unwrap();
        }
        fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn config(&self, text: &str) -> String {
        let path = self.0.join("kumosql.yaml");
        fs::write(&path, text).unwrap();
        path.to_str().unwrap().to_string()
    }
}

fn has_cluster(doc: &Value, a: &str, b: &str) -> bool {
    cluster_members(doc)
        .iter()
        .any(|c| c.contains(&a.to_string()) && c.contains(&b.to_string()))
}

#[test]
fn the_config_file_changes_the_abbreviations_and_thresholds() {
    let project = fixture().join("project");
    let schema = fixture().join("schema.json");
    let (p, s) = (project.to_str().unwrap(), schema.to_str().unwrap());
    let scratch = Scratch::new("config");
    let (rev, net) = ("customer_revenue.net_rev", "refund_revenue.net_revenue");

    // Without the file `rev` is not read as `revenue`.
    let (out, _, _) = cli(&args(p, s, &["--no-config"]));
    assert!(!has_cluster(&assert_valid(&out), rev, net));

    // The file adds the abbreviation.
    let file = scratch.config("metrics:\n  abbreviations: { rev: revenue }\n");
    let (out, err, code) = cli(&args(p, s, &["--config", &file]));
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(&out);
    assert!(has_cluster(&doc, rev, net), "{doc:#}");
    assert_eq!(doc["settings"]["abbreviations"]["rev"], "revenue");
    assert!(doc["config"]["path"]
        .as_str()
        .unwrap()
        .ends_with("kumosql.yaml"));
    let pair = doc["clusters"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| {
            c["members"]
                .as_array()
                .unwrap()
                .iter()
                .map(member)
                .any(|m| m == rev)
        })
        .unwrap();
    assert_eq!(pair["label"], "name_only");

    // A flag replaces the file's abbreviations.
    let (out, _, _) = cli(&args(
        p,
        s,
        &["--config", &file, "--abbreviation", "rev=review"],
    ));
    assert!(!has_cluster(&assert_valid(&out), rev, net));

    // The file's threshold removes name-only pairs (their score is 0.4); a flag beats the file.
    let file =
        scratch.config("metrics:\n  abbreviations: { rev: revenue }\n  candidate_threshold: 0.6\n");
    let (out, _, code) = cli(&args(p, s, &["--config", &file]));
    assert_eq!(code, Some(0));
    let doc = assert_valid(&out);
    assert!(!has_cluster(&doc, rev, net));
    assert_eq!(doc["settings"]["candidate_threshold"], 0.6);
    assert_eq!(doc["settings"]["split_threshold"], 0.6);
    let (out, _, _) = cli(&args(
        p,
        s,
        &["--config", &file, "--candidate-threshold", "0.4"],
    ));
    let doc = assert_valid(&out);
    assert!(has_cluster(&doc, rev, net));
    assert_eq!(doc["settings"]["candidate_threshold"], 0.4);

    // An explicit flag value also reaches the library through the request.
    let api = kumosql_cli::run(
        &Request::MetricCandidates {
            usage: Vec::new(),
            project_dir: project.clone(),
            compiled: None,
            select: Vec::new(),
            tags: Vec::new(),
            folders: Vec::new(),
            candidate_threshold: Some(FloatArg::from_f64(0.4).unwrap()),
            split_threshold: None,
            abbreviations: vec!["rev=revenue".into()],
            compare_within_model: false,
            assume_grain: Vec::new(),
            assets: Vec::new(),
            malloy: Vec::new(),
            config: None,
            schema: Some(schema.clone()),
        },
        false,
    );
    assert!(has_cluster(&assert_valid(&api.stdout), rev, net));
}

#[test]
fn bad_thresholds_abbreviations_and_config_values_are_rejected() {
    let project = fixture().join("project");
    let schema = fixture().join("schema.json");
    let (p, s) = (project.to_str().unwrap(), schema.to_str().unwrap());
    let scratch = Scratch::new("bad");
    for extra in [
        vec!["--candidate-threshold", "1.5"],
        vec!["--candidate-threshold", "0.8", "--split-threshold", "0.5"],
        vec!["--abbreviation", "nope"],
        vec!["--abbreviation", "two words=x"],
    ] {
        let mut full = vec!["--no-config"];
        full.extend(extra.iter().copied());
        let (out, err, code) = cli(&args(p, s, &full));
        assert_ne!(code, Some(0), "{extra:?}: {out}");
        let doc: Value = serde_json::from_str(&err)
            .or_else(|_| serde_json::from_str(&out))
            .unwrap();
        assert_eq!(doc["schema"], "kumosql/error/v1", "{extra:?}");
    }
    let file = scratch.config("metrics:\n  candidate_threshold: 2\n");
    let (out, err, code) = cli(&args(p, s, &["--config", &file]));
    assert_eq!(code, Some(2), "{out}{err}");
    assert!(format!("{out}{err}").contains("metrics.candidate_threshold"));
    let file = scratch.config("metrics:\n  threshold: 0.5\n");
    let (out, err, code) = cli(&args(p, s, &["--config", &file]));
    assert_eq!(code, Some(2));
    assert!(format!("{out}{err}").contains("unknown key `threshold`"));
}

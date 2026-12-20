//! `kumosql metrics consistency` and `metrics acknowledge`: the JSON document validates against its
//! schema and is deterministic, acknowledged pairs never fail the gate, stale acknowledgements do
//! not suppress, the Markdown and SARIF reports are bounded, and `change-report` names the cluster
//! of a new or diverging member.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as Process;

use kumosql_cli::Command;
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

fn validate(command: Command, doc: &Value) {
    assert_eq!(doc["schema"], command.schema_id());
    let schema: Value = serde_json::from_str(command.json_schema()).unwrap();
    assert_eq!(schema["properties"]["schema"]["const"], doc["schema"]);
    jsonschema::meta::validate(&schema).unwrap();
    let v = jsonschema::validator_for(&schema).unwrap();
    if let Err(err) = v.validate(doc) {
        panic!("output failed schema validation: {err}\n{doc:#}");
    }
}

fn valid(stdout: &str) -> Value {
    let doc: Value = serde_json::from_str(stdout).unwrap();
    validate(Command::MetricConsistency, &doc);
    doc
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-metric-consistency")
            .join(format!("{name}-{}", std::process::id()));
        if dir.exists() {
            fs::remove_dir_all(&dir).unwrap();
        }
        fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn path(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_string()
    }

    fn write(&self, name: &str, text: &str) -> String {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path.to_str().unwrap().to_string()
    }

    /// A copy of the fixture project, with `extra` files added or replaced.
    fn project(&self, name: &str, extra: &[(&str, &str)]) -> String {
        let to = self.0.join(name);
        copy_dir(&fixture().join("project"), &to);
        for (file, text) in extra {
            fs::write(to.join("definitions").join(file), text).unwrap();
        }
        to.to_str().unwrap().to_string()
    }
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn schema_file() -> String {
    fixture().join("schema.json").to_str().unwrap().to_string()
}

const AS_OF: &str = "2026-06-01";

/// A fourth member of the refund-rate cluster that counts only large orders.
const LARGE_ORDERS: &str = r#"config {
  type: "table",
  schema: "core",
  columns: {
    refund_rate: "Share of a customer's orders that were refunded"
  }
}

SELECT
  customer_id,
  SAFE_DIVIDE(COUNTIF(status = 'refunded' AND amount > 100), COUNT(*)) AS refund_rate
FROM ${ref("orders")}
GROUP BY customer_id
"#;

fn consistency(project: &str, data: &str, extra: &[&str]) -> (String, String, Option<i32>) {
    let schema = schema_file();
    let mut args = vec![
        "metrics",
        "consistency",
        project,
        "--no-config",
        "--schema",
        &schema,
        "--data-dir",
        data,
        "--as-of",
        AS_OF,
    ];
    args.extend_from_slice(extra);
    cli(&args)
}

const CANONICAL: &str = "refund_rate_by_customer.refund_rate";
const SHARE: &str = "refunded_share_by_customer.pct_refunded";
const LARGE: &str = "refund_rate_large_orders.refund_rate";

fn acknowledge(project: &str, data: &str, left: &str, right: &str, extra: &[&str]) -> Value {
    let schema = schema_file();
    let mut args = vec![
        "metrics",
        "acknowledge",
        left,
        right,
        project,
        "--no-config",
        "--schema",
        &schema,
        "--data-dir",
        data,
        "--explanation",
        "reported as a percentage on purpose",
        "--evidence",
        "finance/metrics.md",
    ];
    args.extend_from_slice(extra);
    let (out, err, code) = cli(&args);
    assert_eq!(code, Some(0), "stderr: {err}");
    let doc: Value = serde_json::from_str(&out).unwrap();
    validate(Command::MetricAcknowledge, &doc);
    doc
}

#[test]
fn the_report_validates_is_deterministic_and_shows_the_ranking_inputs_of_every_cluster() {
    let scratch = Scratch::new("report");
    let data = scratch.path("data");
    let project = fixture().join("project");
    let p = project.to_str().unwrap();
    let (out, err, code) = consistency(p, &data, &[]);
    assert_eq!(code, Some(0), "stderr: {err}");
    let doc = valid(&out);
    let (again, _, _) = consistency(p, &data, &[]);
    assert_eq!(out, again, "the JSON is byte-identical between runs");
    let clusters = doc["clusters"].as_array().unwrap();
    assert!(clusters.len() >= 2);
    for cluster in clusters {
        let ranking = &cluster["ranking"];
        for key in ["reach", "severity", "confidence", "score"] {
            assert!(!ranking[key].is_null(), "cluster lacks {key}");
        }
    }
    let ranks: Vec<f64> = clusters
        .iter()
        .map(|c| c["ranking"]["score"].as_f64().unwrap())
        .collect();
    assert!(ranks.windows(2).all(|w| w[0] >= w[1]), "ranked by score");
    let first = &clusters[0];
    assert_eq!(first["status"], "divergent");
    assert_eq!(first["canonical"]["id"]["column"], "refund_rate");
    assert!(!first["pairs"].as_array().unwrap().is_empty());
}

#[test]
fn top_and_min_score_limit_the_shown_clusters_but_not_the_divergence_list() {
    let scratch = Scratch::new("top");
    let data = scratch.path("data");
    let project = fixture().join("project");
    let p = project.to_str().unwrap();
    let (full, _, _) = consistency(p, &data, &[]);
    let full = valid(&full);
    let (out, _, code) = consistency(p, &data, &["--top", "1"]);
    assert_eq!(code, Some(0));
    let top = valid(&out);
    assert_eq!(top["clusters"].as_array().unwrap().len(), 1);
    assert_eq!(top["summary"]["omitted_by_top"], 1);
    assert_eq!(top["divergences"], full["divergences"]);
}

#[test]
fn a_new_divergence_fails_the_gate_and_the_baseline_passes() {
    let scratch = Scratch::new("gate");
    let data = scratch.path("data");
    let base = fixture().join("project");
    let head = scratch.project("head", &[("refund_rate_large_orders.sqlx", LARGE_ORDERS)]);
    let (base_json, _, _) = consistency(base.to_str().unwrap(), &data, &[]);
    valid(&base_json);
    let baseline = scratch.write("baseline.json", &base_json);

    let (out, err, code) = consistency(
        &head,
        &data,
        &[
            "--baseline",
            &baseline,
            "--fail-on",
            "new-metric-divergence",
        ],
    );
    assert_eq!(code, Some(3), "a new divergence trips the gate");
    assert!(err.contains("new-metric-divergence"), "stderr: {err}");
    let doc = valid(&out);
    assert_eq!(doc["gate"]["tripped"], true);
    assert_eq!(doc["gate"]["enforced"], true);
    assert!(!doc["gate"]["new_divergences"]
        .as_array()
        .unwrap()
        .is_empty());

    // The same project against its own report: nothing is new.
    let (head_json, _, _) = consistency(&head, &data, &[]);
    let head_baseline = scratch.write("head-baseline.json", &head_json);
    let (out, err, code) = consistency(
        &head,
        &data,
        &[
            "--baseline",
            &head_baseline,
            "--fail-on",
            "new-metric-divergence",
        ],
    );
    assert_eq!(code, Some(0), "stderr: {err}");
    assert_eq!(valid(&out)["gate"]["tripped"], false);

    // Without --fail-on the gate is only reported.
    let (out, _, code) = consistency(&head, &data, &["--baseline", &baseline]);
    assert_eq!(code, Some(0));
    let doc = valid(&out);
    assert_eq!(doc["gate"]["enforced"], false);
    assert_eq!(doc["gate"]["tripped"], true);
}

#[test]
fn the_gate_needs_a_baseline_and_knows_one_gate() {
    let scratch = Scratch::new("gate-input");
    let data = scratch.path("data");
    let project = fixture().join("project");
    let p = project.to_str().unwrap();
    let (out, _, code) = consistency(p, &data, &["--fail-on", "new-metric-divergence"]);
    assert_eq!(code, Some(2));
    assert!(out.contains("--baseline"));
    let (_, _, code) = consistency(p, &data, &["--fail-on", "everything"]);
    assert_eq!(code, Some(2));
    let missing = scratch.path("nope.json");
    let (_, _, code) = consistency(p, &data, &["--baseline", &missing]);
    assert_eq!(code, Some(2));
    let wrong = scratch.write("wrong.json", "{\"schema\":\"kumosql/metric-diff/v1\"}");
    let (_, _, code) = consistency(p, &data, &["--baseline", &wrong]);
    assert_eq!(code, Some(2));
}

#[test]
fn an_acknowledged_pair_is_shown_and_never_fails_the_gate() {
    let scratch = Scratch::new("ack");
    let data = scratch.path("data");
    let base = fixture().join("project");
    let head = scratch.project("head", &[("refund_rate_large_orders.sqlx", LARGE_ORDERS)]);
    let (base_json, _, _) = consistency(base.to_str().unwrap(), &data, &[]);
    let baseline = scratch.write("baseline.json", &base_json);

    let recorded = acknowledge(&head, &data, CANONICAL, LARGE, &["--as-of", AS_OF]);
    assert_eq!(recorded["recorded"]["status"], "differs");
    assert_eq!(recorded["recorded"]["verified_at"], AS_OF);
    assert_eq!(recorded["file"], "crosswalk.json");

    let (out, err, code) = consistency(
        &head,
        &data,
        &[
            "--baseline",
            &baseline,
            "--fail-on",
            "new-metric-divergence",
        ],
    );
    assert_eq!(code, Some(0), "acknowledged pairs never fail: {err}");
    let doc = valid(&out);
    assert_eq!(doc["gate"]["tripped"], false);
    assert!(doc["gate"]["acknowledged"].as_u64().unwrap() >= 1);
    let acknowledged: Vec<&Value> = doc["clusters"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|c| c["pairs"].as_array().unwrap())
        .filter(|p| p["status"] == "acknowledged")
        .collect();
    assert_eq!(acknowledged.len(), 1);
    assert_eq!(
        acknowledged[0]["acknowledgement"]["explanation"],
        "reported as a percentage on purpose"
    );
    assert_eq!(
        acknowledged[0]["acknowledgement"]["evidence"],
        "finance/metrics.md"
    );

    // A second acknowledgement of the pair is refused until it is renewed.
    let schema = schema_file();
    let (out, _, code) = cli(&[
        "metrics",
        "acknowledge",
        CANONICAL,
        LARGE,
        &head,
        "--no-config",
        "--schema",
        &schema,
        "--data-dir",
        &data,
        "--explanation",
        "again",
    ]);
    assert_eq!(code, Some(2), "{out}");
    let renewed = acknowledge(&head, &data, CANONICAL, LARGE, &["--renew"]);
    assert_eq!(renewed["replaced"], true);
}

#[test]
fn a_stale_acknowledgement_is_reported_and_no_longer_suppresses() {
    let scratch = Scratch::new("stale");
    let data = scratch.path("data");
    let project = fixture().join("project");
    let p = project.to_str().unwrap();
    acknowledge(p, &data, CANONICAL, SHARE, &["--as-of", "2025-01-01"]);

    // No maximum age: nothing expires.
    let (out, _, _) = consistency(p, &data, &[]);
    let doc = valid(&out);
    assert_eq!(doc["summary"]["stale_acknowledgements"], 0);
    assert!(doc["summary"]["acknowledged_divergences"].as_u64().unwrap() >= 1);

    // With a maximum age the entry is stale: it is reported and the pair is open again.
    let (out, _, code) = consistency(p, &data, &["--max-age-days", "30"]);
    assert_eq!(code, Some(0));
    let doc = valid(&out);
    assert_eq!(doc["summary"]["stale_acknowledgements"], 1);
    assert_eq!(
        doc["acknowledgements"]["stale"][0]["reason"],
        "older_than_max_age"
    );
    assert!(doc["divergences"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["status"] == "stale_acknowledgement"));

    // A new pair whose acknowledgement is stale trips the gate; a fresh one does not.
    let head = scratch.project("head", &[("refund_rate_large_orders.sqlx", LARGE_ORDERS)]);
    acknowledge(&head, &data, CANONICAL, LARGE, &["--as-of", "2025-01-01"]);
    let (base_json, _, _) = consistency(p, &data, &[]);
    let baseline = scratch.write("baseline.json", &base_json);
    let gate = [
        "--baseline",
        &baseline,
        "--fail-on",
        "new-metric-divergence",
    ];
    let (_, err, code) = consistency(&head, &data, &gate);
    assert_eq!(
        code,
        Some(0),
        "without a maximum age nothing expires: {err}"
    );
    let mut stale_gate = vec!["--max-age-days", "30"];
    stale_gate.extend_from_slice(&gate);
    let (out, _, code) = consistency(&head, &data, &stale_gate);
    assert_eq!(
        code,
        Some(3),
        "a stale acknowledgement does not suppress the gate"
    );
    assert_eq!(valid(&out)["gate"]["tripped"], true);
}

#[test]
fn the_config_file_sets_the_maximum_age() {
    let scratch = Scratch::new("config");
    let data = scratch.path("data");
    let project = fixture().join("project");
    let p = project.to_str().unwrap();
    acknowledge(p, &data, CANONICAL, SHARE, &["--as-of", "2025-01-01"]);
    let file = scratch.write(
        "kumosql.yaml",
        "metrics:\n  acknowledgement_max_age_days: 30\n",
    );
    let schema = schema_file();
    let run = |extra: &[&str]| {
        let mut args = vec![
            "metrics",
            "consistency",
            p,
            "--config",
            &file,
            "--schema",
            &schema,
            "--data-dir",
            &data,
            "--as-of",
            AS_OF,
        ];
        args.extend_from_slice(extra);
        let (out, err, code) = cli(&args);
        assert_eq!(code, Some(0), "stderr: {err}");
        valid(&out)
    };
    let doc = run(&[]);
    assert_eq!(doc["settings"]["max_age_days"], 30);
    assert_eq!(doc["summary"]["stale_acknowledgements"], 1);
    let doc = run(&["--max-age-days", "100000"]);
    assert_eq!(doc["settings"]["max_age_days"], 100000);
    assert_eq!(doc["summary"]["stale_acknowledgements"], 0);
}

#[test]
fn markdown_is_bounded_and_links_the_json_and_sarif_is_valid() {
    let scratch = Scratch::new("render");
    let data = scratch.path("data");
    let project = fixture().join("project");
    let p = project.to_str().unwrap();
    let (md, _, code) = consistency(
        p,
        &data,
        &[
            "--format",
            "markdown",
            "--json-link",
            "https://example.com/artifacts/metric-consistency.json",
        ],
    );
    assert_eq!(code, Some(0));
    assert!(md.chars().count() < 60_000);
    assert!(md.contains("https://example.com/artifacts/metric-consistency.json"));
    assert!(md.contains("refund_rate"));
    let (md, _, _) = consistency(p, &data, &["--format", "markdown"]);
    assert!(
        md.contains("kumosql/metric-consistency/v1"),
        "names the JSON: {md}"
    );
    let (_, _, code) = consistency(
        p,
        &data,
        &["--format", "markdown", "--json-link", "ftp://x"],
    );
    assert_eq!(code, Some(2));

    let (sarif, _, code) = consistency(p, &data, &["--format", "sarif"]);
    assert_eq!(code, Some(0));
    let sarif: Value = serde_json::from_str(&sarif).unwrap();
    assert_eq!(sarif["version"], "2.1.0");
    assert!(!sarif["runs"][0]["results"].as_array().unwrap().is_empty());
}

#[test]
fn the_same_metric_written_two_ways_is_no_divergence() {
    let scratch = Scratch::new("negative");
    let data = scratch.path("data");
    let a = r#"config { type: "table", schema: "core", columns: { paid_orders: "Orders that were paid" } }
SELECT customer_id, COUNTIF(status = 'paid') AS paid_orders FROM ${ref("orders")} GROUP BY customer_id
"#;
    let b = r#"config { type: "table", schema: "reporting", columns: { paid_orders: "Orders that were paid" } }
SELECT customer_id, SUM(IF(status = 'paid', 1, 0)) AS paid_orders FROM ${ref("orders")} GROUP BY customer_id
"#;
    let project = scratch.project(
        "negative",
        &[
            ("paid_orders_core.sqlx", a),
            ("paid_orders_reporting.sqlx", b),
        ],
    );
    let base = fixture().join("project");
    let (base_json, _, _) = consistency(base.to_str().unwrap(), &data, &[]);
    let baseline = scratch.write("baseline.json", &base_json);
    let (out, err, code) = consistency(
        &project,
        &data,
        &[
            "--baseline",
            &baseline,
            "--fail-on",
            "new-metric-divergence",
        ],
    );
    assert_eq!(code, Some(0), "stderr: {err}");
    let doc = valid(&out);
    assert!(doc["divergences"]
        .as_array()
        .unwrap()
        .iter()
        .all(|d| !d["a"]["model"].as_str().unwrap().contains("paid_orders")));
}

#[test]
fn change_report_names_the_cluster_of_a_new_or_diverging_member() {
    let scratch = Scratch::new("change");
    let base = fixture().join("project");
    let base = base.to_str().unwrap();
    let schema = schema_file();

    // A new member that diverges from its cluster.
    let head = scratch.project("added", &[("refund_rate_large_orders.sqlx", LARGE_ORDERS)]);
    let (out, err, code) = cli(&[
        "change-report",
        base,
        &head,
        "--no-config",
        "--schema",
        &schema,
    ]);
    assert_eq!(code, Some(0), "stderr: {err}");
    let doc: Value = serde_json::from_str(&out).unwrap();
    validate(Command::ChangeReport, &doc);
    let findings = doc["metric_consistency"]["findings"].as_array().unwrap();
    let new_member = findings
        .iter()
        .find(|f| f["kind"] == "new_member")
        .expect("a new member finding");
    assert!(new_member["cluster"].as_str().unwrap().starts_with("mc-"));
    assert!(new_member["introduced"]
        .as_array()
        .unwrap()
        .iter()
        .any(|i| i["difference"] == "ratio_numerator"));
    assert!(new_member["summary"].as_str().unwrap().contains("mc-"));

    // An edited filter on an existing member.
    let edited = r#"config {
  type: "table",
  schema: "core",
  tags: ["finance"],
  columns: {
    refund_rate: "Share of a customer's orders that were refunded"
  }
}

SELECT
  customer_id,
  SAFE_DIVIDE(COUNTIF(status = 'refunded'), COUNT(*)) AS refund_rate
FROM ${ref("orders")}
WHERE amount > 100
GROUP BY customer_id
"#;
    let head = scratch.project("edited", &[("refund_rate_by_customer.sqlx", edited)]);
    let (out, _, code) = cli(&[
        "change-report",
        base,
        &head,
        "--no-config",
        "--schema",
        &schema,
    ]);
    assert_eq!(code, Some(0));
    let doc: Value = serde_json::from_str(&out).unwrap();
    validate(Command::ChangeReport, &doc);
    let findings = doc["metric_consistency"]["findings"].as_array().unwrap();
    let diverged = findings
        .iter()
        .find(|f| f["kind"] == "diverged_member")
        .expect("a diverged member finding");
    assert_eq!(diverged["cluster_existed_in_base"], true);
    assert!(!diverged["introduced"].as_array().unwrap().is_empty());

    // Nothing changed: no findings.
    let (out, _, _) = cli(&[
        "change-report",
        base,
        base,
        "--no-config",
        "--schema",
        &schema,
    ]);
    let doc: Value = serde_json::from_str(&out).unwrap();
    assert!(doc["metric_consistency"]["findings"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn max_proofs_flag_bounds_proofs_and_validates_against_schema() {
    let scratch = Scratch::new("max-proofs");
    let data = scratch.path("data");
    let head = scratch.project("head", &[("refund_rate_large_orders.sqlx", LARGE_ORDERS)]);

    // Without --prove, budget counters and max_proofs are omitted.
    let (out, err, code) = consistency(&head, &data, &[]);
    assert_eq!(code, Some(0), "stderr: {err}");
    let plain = valid(&out);
    assert!(plain["settings"].get("max_proofs").is_none());
    assert!(plain["summary"].get("proofs_attempted").is_none());
    assert!(plain["summary"].get("proofs_skipped").is_none());

    // With --prove and no --max-proofs, the default cap (25) applies.
    let (out, err, code) = consistency(&head, &data, &["--prove"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    let default_cap = valid(&out);
    assert_eq!(default_cap["settings"]["prove"], true);
    assert_eq!(default_cap["settings"]["max_proofs"], 25);
    assert!(default_cap["summary"]["proofs_attempted"].as_u64().unwrap() >= 1);
    assert_eq!(default_cap["summary"]["proofs_skipped"], 0);

    // With --prove --max-proofs 1, only one pair is sent to the prover and the rest are skipped.
    let (out, err, code) = consistency(&head, &data, &["--prove", "--max-proofs", "1"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    let capped = valid(&out);
    assert_eq!(capped["settings"]["max_proofs"], 1);
    assert_eq!(capped["summary"]["proofs_attempted"], 1);
    assert!(
        capped["summary"]["proofs_skipped"].as_u64().unwrap() >= 1,
        "{capped:#}"
    );

    // With --prove --max-proofs 0, proving is unlimited and max_proofs is omitted.
    let (out, err, code) = consistency(&head, &data, &["--prove", "--max-proofs", "0"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    let unlimited = valid(&out);
    assert!(unlimited["settings"].get("max_proofs").is_none());
    assert_eq!(unlimited["summary"]["proofs_skipped"], 0);
}

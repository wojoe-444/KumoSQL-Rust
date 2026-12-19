//! End to end: `kumosql metrics consistency` on a small Dataform project in which one metric, a
//! refund rate, is written in three models that have drifted (one counts distinct orders and the
//! others count rows, one reads orders without test accounts, one multiplies by 100), next to two
//! unrelated metrics. The document validates against its schema, holds one cluster of the three,
//! and names each difference; the Markdown report names them too. The same models rewritten in
//! forms of one meaning are one cluster without a divergence and do not trip the gate.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as Process;

use kumosql_cli::Command;
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");
const AS_OF: &str = "2026-12-19";

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/metric_end_to_end")
}

fn schema_file() -> String {
    fixture().join("schema.json").to_str().unwrap().to_string()
}

fn cli(args: &[&str]) -> (String, String, Option<i32>) {
    let out = Process::new(BIN).args(args).output().unwrap();
    (
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
        out.status.code(),
    )
}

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

fn valid(stdout: &str) -> Value {
    let doc: Value = serde_json::from_str(stdout).unwrap();
    let command = Command::MetricConsistency;
    assert_eq!(doc["schema"], command.schema_id());
    let schema: Value = serde_json::from_str(command.json_schema()).unwrap();
    jsonschema::meta::validate(&schema).unwrap();
    let v = jsonschema::validator_for(&schema).unwrap();
    if let Err(err) = v.validate(&doc) {
        panic!("output failed schema validation: {err}\n{doc:#}");
    }
    doc
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-metric-end-to-end")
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
        fs::write(&path, text).unwrap();
        path.to_str().unwrap().to_string()
    }

    /// A copy of the fixture project with `replace` definitions written over it and `remove`
    /// definitions deleted.
    fn project(&self, name: &str, replace: &[(&str, String)], remove: &[&str]) -> String {
        let to = self.0.join(name);
        copy_dir(&fixture().join("project"), &to);
        for (file, text) in replace {
            fs::write(to.join("definitions").join(file), text).unwrap();
        }
        for file in remove {
            fs::remove_file(to.join("definitions").join(file)).unwrap();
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

/// The kind of every difference of a diff, with those nested in a ratio's numerator and
/// denominator, and the differences themselves.
fn flatten<'a>(differences: &'a Value, into: &mut Vec<&'a Value>) {
    for d in differences.as_array().unwrap() {
        into.push(d);
        flatten(&d["nested"], into);
    }
}

fn pair<'a>(cluster: &'a Value, model: &str) -> &'a Value {
    cluster["pairs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["member"]["model"] == model)
        .unwrap_or_else(|| panic!("no pair for {model}: {cluster:#}"))
}

fn differences<'a>(pair: &'a Value) -> Vec<&'a Value> {
    let mut out = Vec::new();
    flatten(&pair["diff"]["differences"], &mut out);
    out
}

fn kinds(of: &[&Value]) -> Vec<String> {
    let mut kinds: Vec<String> = of
        .iter()
        .map(|d| d["kind"].as_str().unwrap().to_string())
        .collect();
    kinds.sort();
    kinds.dedup();
    kinds
}

#[test]
fn the_drifted_refund_rate_is_one_cluster_and_the_diffs_name_each_difference() {
    let scratch = Scratch::new("drift");
    let data = scratch.path("data");
    let project = fixture().join("project");
    let (out, err, code) = consistency(project.to_str().unwrap(), &data, &[]);
    assert_eq!(code, Some(0), "stderr: {err}");
    let doc = valid(&out);
    let (again, _, _) = consistency(project.to_str().unwrap(), &data, &[]);
    assert_eq!(out, again, "the JSON is byte-identical between runs");

    // One cluster, the three refund rates; the order count and the signup count join nothing.
    let clusters = doc["clusters"].as_array().unwrap();
    assert_eq!(clusters.len(), 1, "{doc:#}");
    let cluster = &clusters[0];
    assert_eq!(cluster["status"], "divergent");
    let mut members: Vec<String> = cluster["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            format!(
                "{}.{}",
                m["id"]["model"].as_str().unwrap(),
                m["id"]["column"].as_str().unwrap()
            )
        })
        .collect();
    members.sort();
    assert_eq!(
        members,
        [
            "proj.core.finance_refunds.refund_rate",
            "proj.core.marketing_refunds.refund_pct",
            "proj.core.ops_refunds.pct_refunded",
        ]
    );
    assert_eq!(
        cluster["canonical"]["id"]["model"],
        "proj.core.finance_refunds"
    );

    // The union of the differences over the cluster: distinct against rows (inside the ratio's
    // numerator and denominator, where the diff keeps it), the test-account filter and the
    // scale, and nothing else.
    let marketing = pair(cluster, "proj.core.marketing_refunds");
    let ops = pair(cluster, "proj.core.ops_refunds");
    let mut all = differences(marketing);
    all.extend(differences(ops));
    assert_eq!(
        kinds(&all),
        [
            "distinct_vs_rows",
            "ratio_denominator",
            "ratio_numerator",
            "row_scope_missing",
            "scale"
        ]
    );
    assert!(kinds(&differences(marketing)).contains(&"scale".to_string()));
    assert!(kinds(&differences(marketing)).contains(&"distinct_vs_rows".to_string()));
    assert!(!kinds(&differences(marketing)).contains(&"row_scope_missing".to_string()));
    assert!(kinds(&differences(ops)).contains(&"distinct_vs_rows".to_string()));
    assert!(!kinds(&differences(ops)).contains(&"scale".to_string()));
    let filter = differences(ops)
        .into_iter()
        .filter(|d| d["kind"] == "row_scope_missing")
        .map(|d| &d["right"])
        .find(|side| side["fragment"].as_str().unwrap().contains("is_test"))
        .unwrap_or_else(|| panic!("{ops:#}"));
    assert_eq!(filter["origin_model"], "proj.core.stg_orders");
    assert_eq!(filter["location"]["file"], "definitions/stg_orders.sqlx");
    let scale = differences(marketing)
        .into_iter()
        .find(|d| d["kind"] == "scale")
        .unwrap();
    assert!(scale["explanation"].as_str().unwrap().contains("100"));

    // The summary agrees with the flat list the gate reads.
    assert_eq!(doc["summary"]["divergent_clusters"], 1);
    assert_eq!(doc["summary"]["open_divergences"], 6);
    assert_eq!(doc["divergences"].as_array().unwrap().len(), 6);
}

#[test]
fn the_markdown_report_mentions_all_three_differences() {
    let scratch = Scratch::new("markdown");
    let data = scratch.path("data");
    let project = fixture().join("project");
    let (out, err, code) = consistency(project.to_str().unwrap(), &data, &["--format", "markdown"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    for model in ["finance_refunds", "ops_refunds", "marketing_refunds"] {
        assert!(out.contains(model), "{model} missing:\n{out}");
    }
    // Distinct orders against rows (named by its explanation: the report lists the ratio part
    // the difference sits in), the extra filter with the model that wrote it, and the scale.
    assert!(out.contains("aggregates distinct values"), "{out}");
    assert!(out.contains("COUNT(DISTINCT orders.order_id)"), "{out}");
    assert!(out.contains("row_scope_missing"), "{out}");
    assert!(out.contains("stg_orders"), "{out}");
    assert!(out.contains("**scale**"), "{out}");
    assert!(out.contains("multiplies it by 100"), "{out}");
    assert!(!out.contains("order_volume") && !out.contains("customer_signups"));
}

/// A model of the refund rate, with a conditional count written as `count`.
fn rewritten(count: &str, column: &str) -> String {
    format!(
        r#"config {{
  type: "table",
  schema: "core",
  columns: {{
    {column}: "Share of orders that were refunded, by region"
  }}
}}

SELECT
  region,
  SAFE_DIVIDE({count}, COUNT(*)) AS {column}
FROM ${{ref("orders")}}
GROUP BY region
"#
    )
}

#[test]
fn forms_of_one_meaning_are_a_cluster_without_a_divergence_and_the_gate_stays_quiet() {
    let scratch = Scratch::new("equal");
    let data = scratch.path("data");
    let p = "status = 'refunded'";
    let project = scratch.project(
        "equal",
        &[
            (
                "finance_refunds.sqlx",
                rewritten(&format!("COUNTIF({p})"), "refund_rate"),
            ),
            (
                "ops_refunds.sqlx",
                rewritten(&format!("SUM(IF({p}, 1, 0))"), "pct_refunded"),
            ),
            (
                "marketing_refunds.sqlx",
                rewritten(&format!("COUNT(CASE WHEN {p} THEN 1 END)"), "refund_pct"),
            ),
        ],
        &[],
    );
    let (out, err, code) = consistency(&project, &data, &[]);
    assert_eq!(code, Some(0), "stderr: {err}");
    let doc = valid(&out);
    let clusters = doc["clusters"].as_array().unwrap();
    assert_eq!(clusters.len(), 1, "{doc:#}");
    assert_eq!(clusters[0]["members"].as_array().unwrap().len(), 3);
    assert_eq!(clusters[0]["status"], "consistent");
    assert!(doc["divergences"].as_array().unwrap().is_empty());
    assert_eq!(doc["summary"]["open_divergences"], 0);
    for p in clusters[0]["pairs"].as_array().unwrap() {
        assert_eq!(p["status"], "identical");
        assert!(differences(p).is_empty(), "{p:#}");
    }

    // The baseline is the same project without the three models: nothing in it, so a
    // divergence would be new. There is none, and the gate does not trip.
    let without = scratch.project(
        "without",
        &[],
        &[
            "finance_refunds.sqlx",
            "ops_refunds.sqlx",
            "marketing_refunds.sqlx",
        ],
    );
    let (base, _, code) = consistency(&without, &data, &[]);
    assert_eq!(code, Some(0));
    let baseline = scratch.write("baseline.json", &base);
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
    assert_eq!(doc["gate"]["enforced"], true);
    assert_eq!(doc["gate"]["tripped"], false);

    // The drifted project against the same baseline does trip it.
    let drifted = fixture().join("project");
    let (_, err, code) = consistency(
        drifted.to_str().unwrap(),
        &data,
        &[
            "--baseline",
            &baseline,
            "--fail-on",
            "new-metric-divergence",
        ],
    );
    assert_eq!(code, Some(3), "stderr: {err}");
}

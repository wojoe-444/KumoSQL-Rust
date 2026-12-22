//! `model-costs` and `report-dependencies`, and the options that let `advisor` price and schedule,
//! `minimize` resume, `coverage` sample and the metric commands read Malloy: each through the
//! binary, with its document checked against the command's schema.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as Process;

use kumosql_cli::Command;
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");
const TB: u64 = 1 << 40;

const FILES: [(&str, &str); 7] = [
    (
        "project/workflow_settings.yaml",
        "defaultProject: shop\ndefaultDataset: mart\n",
    ),
    (
        "project/definitions/orders.sqlx",
        "config { type: \"declaration\", schema: \"raw\", name: \"orders\", bigquery: { partitionBy: \"DATE(loaded_at)\" } }\n",
    ),
    (
        "project/definitions/sales.sqlx",
        "config { type: \"table\", tags: [\"daily\"] }\nSELECT customer_id, SUM(amount) AS revenue FROM ${ref(\"raw\", \"orders\")} GROUP BY 1\n",
    ),
    (
        "project/definitions/recent.sqlx",
        "config { type: \"table\", tags: [\"daily\"] }\nSELECT order_id, amount, loaded_at FROM ${ref(\"raw\", \"orders\")}\n",
    ),
    (
        "project/definitions/report.sqlx",
        "config { type: \"table\", tags: [\"daily\"] }\nSELECT customer_id, revenue FROM ${ref(\"sales\")} WHERE revenue > 1\n",
    ),
    (
        "malloy/sales.malloy",
        "source: orders is bigquery.table('shop.raw.orders') extend {\n  measure: revenue is sum(amount)\n}\n",
    ),
    (
        "workflows.json",
        r#"{"workflowConfigs": [
            {"name": "projects/p/locations/l/repositories/shop/workflowConfigs/nightly",
             "releaseConfig": "projects/p/locations/l/repositories/shop/releaseConfigs/production",
             "cronSchedule": "0 2 * * *",
             "invocationConfig": {"includedTags": ["daily"]}}]}"#,
    ),
];

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Folder {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-costs-and-reports")
            .join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let folder = Folder(dir);
        for (file, text) in FILES {
            folder.write(file, text);
        }
        folder
    }

    fn write(&self, file: &str, text: &str) {
        let path = self.0.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn call(&self, args: &[&str]) -> (i32, Value) {
        let out = Process::new(BIN)
            .current_dir(&self.0)
            .env("KUMOSQL_HOME", self.0.join("home"))
            .args(args)
            .output()
            .unwrap();
        let document = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)));
        (out.status.code().unwrap(), document)
    }

    /// The document of a call that ends with `status`, checked against the command's schema.
    fn ends(&self, command: Command, args: &[&str], status: i32) -> Value {
        let (code, document) = self.call(args);
        assert_eq!(code, status, "{args:?} {document:#}");
        let schema: Value = serde_json::from_str(command.json_schema()).unwrap();
        let errors: Vec<String> = jsonschema::validator_for(&schema)
            .unwrap()
            .iter_errors(&document)
            .map(|e| format!("{}: {e}", e.instance_path()))
            .collect();
        assert!(errors.is_empty(), "{errors:#?}\n{document:#}");
        document
    }

    fn ok(&self, command: Command, args: &[&str]) -> Value {
        self.ends(command, args, 0)
    }

    /// The message of a call that is refused as an input error.
    fn refused(&self, args: &[&str]) -> String {
        let (status, document) = self.call(args);
        assert_eq!(status, 2, "{args:?} {document:#}");
        document["error"]["message"].as_str().unwrap().to_string()
    }

    /// Two builds of each table, and one job of each kind that builds none.
    fn write_jobs(&self) {
        let table = |name: &str| {
            let (dataset, table) = name.split_once('.').unwrap();
            json!({"project_id": "shop", "dataset_id": dataset, "table_id": table})
        };
        let mut jobs = Vec::new();
        let mut job = |id: &str, day: u32, writes: Option<&str>, reads: &[&str], tb: u64| {
            let mut row = json!({
                "job_id": id,
                "creation_time": format!("2026-11-{day:02}T02:00:00Z"),
                "start_time": format!("2026-11-{day:02}T02:00:00Z"),
                "end_time": format!("2026-11-{day:02}T02:05:00Z"),
                "state": "DONE",
                "statement_type": "SELECT",
                "query": "SELECT 1",
                "total_bytes_billed": tb * TB,
                "total_bytes_processed": tb * TB,
                "total_slot_ms": tb * 3_600_000,
                "referenced_tables": reads.iter().map(|r| table(r)).collect::<Vec<_>>(),
            });
            if let Some(name) = writes {
                row["destination_table"] = table(name);
            }
            if id == "labelled" {
                row["labels"] = json!([{"key": "team_model", "value": "shop.mart.report"}]);
            }
            jobs.push(row);
        };
        for day in 1..3 {
            job(
                &format!("sales{day}"),
                day,
                Some("mart.sales"),
                &["raw.orders"],
                4,
            );
            job(
                &format!("recent{day}"),
                day,
                Some("mart.recent"),
                &["raw.orders"],
                2,
            );
            job(
                &format!("report{day}"),
                day,
                Some("mart.report"),
                &["mart.sales"],
                1,
            );
        }
        job("dashboard", 2, None, &["mart.sales"], 1);
        job("labelled", 2, None, &["raw.unknown"], 1);
        job("scratch", 2, Some("mart.elsewhere"), &["mart.sales"], 3);
        self.write("jobs.json", &Value::from(jobs).to_string());
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn cost_of<'a>(report: &'a Value, node: &str) -> &'a Value {
    report["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["node"] == node)
        .unwrap_or_else(|| panic!("{node} {report:#}"))
}

#[test]
fn every_job_is_counted_once_in_the_cost_of_a_table_or_with_a_reason() {
    let folder = Folder::new("model-costs");
    folder.write_jobs();
    let base = ["model-costs", "project", "--jobs", "jobs.json"];
    let with = |more: &[&str]| folder.ok(Command::ModelCosts, &[&base[..], more].concat());

    let bytes = with(&[]);
    assert_eq!(bytes["unit"], "bytes_billed");
    assert_eq!(bytes["total"]["bytes_billed"], 19 * TB);
    // the most expensive first; the dashboard's read counts for the table it read
    assert_eq!(bytes["nodes"][0]["node"], "shop.mart.sales");
    assert_eq!(
        bytes["nodes"][0]["matched_by"],
        json!({"destination_table": 2, "reader": 1})
    );
    assert_eq!(bytes["nodes"][0]["bytes_billed"], 9 * TB);
    assert_eq!(bytes["unattributed"]["jobs"], 2);
    let reasons: Vec<&str> = bytes["unattributed_reasons"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["reason"].as_str().unwrap())
        .collect();
    assert_eq!(reasons, ["unmatched_destination", "no_matching_references"]);
    // and the jobs themselves, the most expensive first
    let jobs = bytes["unattributed_jobs"].as_array().unwrap();
    let ids: Vec<&str> = jobs.iter().map(|j| j["job_id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["scratch", "labelled"]);
    assert_eq!(jobs[0]["reason"], "unmatched_destination");
    assert_eq!(jobs[0]["bytes_billed"], 3 * TB);
    for (count, listed) in [("1", 1), ("0", 0)] {
        let fewer = with(&["--unattributed-jobs", count]);
        assert_eq!(fewer["unattributed_jobs"].as_array().unwrap().len(), listed);
    }
    assert!(bytes.get("invoice_exclusions").is_none());

    // a label names the table of a job that wrote none
    let priced = with(&["--usd-per-tb", "5", "--label", "team_model"]);
    assert_eq!(priced["unit"], "usd");
    assert_eq!(priced["total"]["cost"], 95.0);
    assert_eq!(priced["attributed"]["cost"], 80.0);
    assert_eq!(priced["unattributed"]["cost"], 15.0);
    let report = cost_of(&priced, "shop.mart.report");
    assert_eq!(report["cost"], 15.0);
    assert_eq!(report["matched_by"]["label"], 1);
    assert!(priced["invoice_exclusions"].is_string());

    let slots = with(&["--compute", "editions", "--usd-per-slot-hour", "0.5"]);
    assert_eq!(slots["pricing"]["compute"], "editions");
    assert_eq!(slots["total"]["cost"], 9.5);

    // the rates of kumosql.yaml are the default prices, and a flag beats them
    folder.write(
        "kumosql.yaml",
        "project_dir: project\ncost_rates: { usd_per_tb: 2 }\n",
    );
    let configured = with(&[]);
    assert_eq!(configured["total"]["cost"], 38.0);
    assert_eq!(with(&["--usd-per-tb", "1"])["total"]["cost"], 19.0);
    let advice = folder.ok(Command::Advisor, &["advisor", "--jobs", "jobs.json"]);
    assert_eq!(advice["materialization"]["unit"], "usd");
    // a rate of 0 prices nothing
    folder.write(
        "kumosql.yaml",
        "project_dir: project\ncost_rates: { usd_per_tb: 0 }\n",
    );
    assert_eq!(with(&[])["unit"], "bytes_billed");

    let args = [&base[..], &["--usd-per-slot-hour", "1"]].concat();
    let message = folder.refused(&args);
    assert!(message.contains("--compute"), "{message}");
    folder.refused(&[&base[..], &["--usd-per-tb", "0"]].concat());
    folder.refused(&[&base[..], &["--label", " "]].concat());
}

#[test]
fn the_advisor_uses_prices_schedules_and_the_changed_share() {
    let folder = Folder::new("advisor");
    folder.write_jobs();
    folder.write(
        "sizes.json",
        r#"{"shop.raw.orders": {"bytes": 1099511627776}}"#,
    );
    let base = [
        "advisor",
        "project",
        "--jobs",
        "jobs.json",
        "--sizes",
        "sizes.json",
    ];
    let with = |more: &[&str]| folder.ok(Command::Advisor, &[&base[..], more].concat());
    let text = |document: &Value| document["materialization"].to_string();

    let plain = with(&[]);
    assert_eq!(plain["materialization"]["unit"], "bytes_billed");
    assert!(!text(&plain).contains("same schedules"));

    let priced = with(&["--usd-per-tb", "5", "--usd-per-gb-month", "0.02"]);
    assert_eq!(priced["materialization"]["unit"], "usd");
    assert_eq!(priced["materialization"]["pricing"]["storage_priced"], true);

    let scheduled = with(&["--workflows", "workflows.json"]);
    assert!(
        text(&scheduled).contains("refreshed by the same schedules (nightly)"),
        "{scheduled:#}"
    );
    // a workflow of another release builds nothing in production
    let other = with(&[
        "--workflows",
        "workflows.json",
        "--production-release",
        "staging",
    ]);
    assert!(!text(&other).contains("same schedules"), "{other:#}");

    let share = |document: &Value| {
        document["incremental_fit"]["models"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|m| m["cost"]["assumptions"]["changed_fraction"].as_f64())
            .unwrap_or_else(|| panic!("{document:#}"))
    };
    assert!(share(&plain) < 0.01);
    assert_eq!(share(&with(&["--changed-fraction", "0.25"])), 0.25);
    let spread = with(&["--late-spread", "4", "--key-span", "5"]);
    let assumed = &spread["incremental_fit"]["models"][0]["cost"]["assumptions"];
    assert_eq!(
        (&assumed["late_spread"], &assumed["key_span"]),
        (&json!(4.0), &json!(5.0))
    );
    let message = folder.refused(&[&base[..], &["--key-span=-1"]].concat());
    assert!(message.contains("--key-span"), "{message}");

    let message = folder.refused(&[&base[..], &["--changed-fraction", "2"]].concat());
    assert!(message.contains("--changed-fraction"), "{message}");
    let message = folder.refused(&[&base[..], &["--releases", "workflows.json"]].concat());
    assert!(message.contains("--workflows"), "{message}");
}

#[test]
fn a_stopped_minimize_goes_on_from_its_state_file() {
    let folder = Folder::new("minimize");
    folder.write(
        "tables.json",
        &json!({
            "raw": "SELECT order_id, customer_id, status FROM ext",
            "paid": "SELECT order_id, customer_id FROM raw WHERE status = 'paid'",
            "report": "SELECT customer_id, COUNT(*) AS orders FROM (SELECT DISTINCT order_id, customer_id FROM paid) GROUP BY customer_id",
            "big": "SELECT customer_id FROM (SELECT customer_id, orders FROM report) WHERE orders > 10",
        })
        .to_string(),
    );
    let base = [
        "minimize",
        "tables.json",
        "--protect",
        "report",
        "--protect",
        "big",
    ];
    let with = |more: &[&str]| folder.ok(Command::Minimize, &[&base[..], more].concat());

    let whole = with(&[]);
    assert!(whole.get("resume").is_none());
    let first = with(&["--max-attempts", "1", "--resume", "state.json"]);
    assert_eq!(
        first["resume"],
        json!({"resumed": false, "complete": false})
    );
    assert_ne!(first["tables"], whole["tables"]);
    let second = with(&["--resume", "state.json"]);
    assert_eq!(second["resume"], json!({"resumed": true, "complete": true}));
    for field in ["tables", "moves", "tried", "score"] {
        assert_eq!(second[field], whole[field], "{field}");
    }

    folder.write("other.json", r#"{"private_name": 1}"#);
    let message = folder.refused(&[&base[..], &["--resume", "other.json"]].concat());
    assert!(message.contains("other.json"), "{message}");
    assert!(!message.contains("private_name"), "{message}");
}

#[test]
fn metrics_are_compared_with_malloy_measures() {
    let folder = Folder::new("malloy");
    let measure = json!({"kind": "external", "asset": "sales.malloy", "container": "orders", "field": "revenue"});
    for (command, base) in [
        (
            Command::MetricCandidates,
            &["metric-candidates", "project"][..],
        ),
        (
            Command::MetricConsistency,
            &["metrics", "consistency", "project"][..],
        ),
    ] {
        let plain = folder.ok(command, base);
        assert!(plain.get("malloy").is_none(), "{plain:#}");
        assert!(!plain.to_string().contains("sales.malloy"), "{plain:#}");
        let read = folder.ok(command, &[base, &["--malloy", "malloy"]].concat());
        assert_eq!(
            read["malloy"],
            json!({"files": 1, "measures": 1, "not_read": []})
        );
        let members = read["clusters"][0]["members"].as_array().unwrap();
        assert!(
            members.iter().any(|m| *m == measure || m["id"] == measure),
            "{members:#?}"
        );
        let message = folder.refused(&[base, &["--malloy", "nowhere"]].concat());
        assert!(message.contains("Malloy folder"), "{message}");
    }
}

#[test]
fn a_coverage_sample_is_reviewed_with_verdicts() {
    let folder = Folder::new("sample");
    let base = ["coverage", "project", "--sample", "2", "--sample-seed", "a"];
    let sampled = folder.ok(Command::Coverage, &base);
    assert_eq!(sampled, folder.ok(Command::Coverage, &base));
    let sample = sampled["impact_sample"].as_array().unwrap();
    assert_eq!(sample.len(), 2);
    let sources = sample.iter().find(|s| s["asset"] == "shop.raw.orders");
    assert_eq!(
        sources.unwrap()["impacted"],
        json!(["shop.mart.recent", "shop.mart.sales"])
    );

    // the ids are the keys of the reviewer's counts
    let verdicts: serde_json::Map<String, Value> = sample
        .iter()
        .map(|s| {
            let counts = json!({"correct": 1, "false_positive": 0, "missed": 1});
            (s["sample_id"].as_str().unwrap().to_string(), counts)
        })
        .collect();
    folder.write("verdicts.json", &Value::from(verdicts).to_string());
    let scored = folder.ok(
        Command::Coverage,
        &["coverage", "project", "--verdicts", "verdicts.json"],
    );
    assert!(scored.get("impact_sample").is_none());
    assert!(scored.to_string().contains("\"recall\":0.5"), "{scored:#}");

    for size in ["0", "1001"] {
        let message = folder.refused(&["coverage", "project", "--sample", size]);
        assert!(message.contains("--sample"), "{message}");
    }
}

#[test]
fn saved_openmetadata_responses_become_reads_of_the_asset_index() {
    let folder = Folder::new("reports");
    folder.write(
        "saved.json",
        &json!({
            "dashboards": [{"id": "d1", "name": "sales", "displayName": "Sales board"}],
            "lineage": [{
                "entity": {"id": "d1", "type": "dashboard"},
                "nodes": [
                    {"id": "t1", "type": "table", "fullyQualifiedName": "bq.shop.mart.sales"},
                    {"id": "t2", "type": "table", "fullyQualifiedName": "bq.shop.raw.orders"},
                ],
                "upstreamEdges": [
                    {"fromEntity": "t1", "toEntity": "d1", "lineageDetails": {"columnsLineage": [
                        {"fromColumns": ["bq.shop.mart.sales.revenue"], "toColumn": "x"}]}},
                    {"fromEntity": "t2", "toEntity": "d1"},
                ],
            }],
        })
        .to_string(),
    );
    let base = [
        "report-dependencies",
        "saved.json",
        "--captured-on",
        "2026-11-12",
        "--tables",
        "tables.json",
        "--output",
        "reports.json",
    ];
    folder.write(
        "tables.json",
        r#"{"bq.shop.mart.sales": "shop.mart.sales"}"#,
    );
    let partial = folder.ends(Command::ReportDependencies, &base, 3);
    assert_eq!(partial["unmapped"], json!(["bq.shop.raw.orders"]));
    assert_eq!(partial["tables"], 1);
    assert!(partial.get("saved").is_none());
    assert!(!folder.0.join("reports.json").exists());

    folder.write(
        "tables.json",
        r#"{"bq.shop.mart.sales": "shop.mart.sales", "bq.shop.raw.orders": "shop.raw.orders"}"#,
    );
    let whole = folder.ok(Command::ReportDependencies, &base);
    assert_eq!(whole["unmapped"], json!([]));
    assert_eq!(whole["saved"], "reports.json");
    let saved = fs::read_to_string(folder.0.join("reports.json")).unwrap();
    let saved: Value = serde_json::from_str(&saved).unwrap();
    assert_eq!(saved, whole["document"]);
    assert_eq!(
        saved["dependencies"][0]["columns"],
        json!([{"name": "revenue"}])
    );
    let message = folder.refused(&base);
    assert!(message.contains("exists"), "{message}");

    folder.ok(
        Command::AssetIndexAdd,
        &[
            "asset-index",
            "add",
            "--index",
            "index.json",
            "--reports",
            "reports.json",
        ],
    );
    let readers = folder.ok(
        Command::AssetIndexAsk,
        &[
            "asset-index",
            "ask",
            "readers",
            "shop.mart.sales",
            "--index",
            "index.json",
        ],
    );
    assert_eq!(readers["answer"]["code_readers"][0]["actor"], "d1");

    let message = folder.refused(&[
        "report-dependencies",
        "saved.json",
        "--captured-on",
        "today",
    ]);
    assert!(message.contains("--captured-on"), "{message}");
}

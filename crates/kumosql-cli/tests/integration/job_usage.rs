//! `table-usage`, `workload` and `measured-savings` through the real binary, over a small project
//! and a job history of its own.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Output};

use kumosql_cli::Command;
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const PROJECT: [(&str, &str); 4] = [
    (
        "shop/workflow_settings.yaml",
        "defaultProject: shop\ndefaultDataset: mart\n",
    ),
    (
        "shop/definitions/raw.sqlx",
        "config { type: \"declaration\", database: \"shop\", schema: \"raw\", name: \"orders\" }\n",
    ),
    (
        "shop/definitions/orders.sqlx",
        "config { type: \"table\" }\nSELECT id, customer_id, amount FROM ${ref(\"raw\", \"orders\")}\n",
    ),
    (
        "shop/definitions/customers.sqlx",
        "config { type: \"table\" }\nSELECT 1 AS customer_id, 'a' AS region\n",
    ),
];

fn table(dataset: &str, name: &str) -> Value {
    json!({"projectId": "shop", "datasetId": dataset, "tableId": name})
}

/// One build of `mart.orders` a day, and two people who read it.
fn history() -> Value {
    let mut jobs = Vec::new();
    for day in 1..=10 {
        // cheaper from the sixth on
        let bytes = if day < 6 { 1000 } else { 400 };
        jobs.push(json!({
            "job_id": format!("build{day}"), "user_email": "loader@example.com",
            "creation_time": format!("2026-11-{day:02}T06:00:00Z"),
            "statement_type": "CREATE_TABLE_AS_SELECT", "destination_table": table("mart", "orders"),
            "referenced_tables": [table("raw", "orders")],
            "total_bytes_billed": bytes, "total_bytes_processed": bytes, "total_slot_ms": 10,
            "query": "CREATE OR REPLACE TABLE mart.orders AS SELECT id, customer_id, amount FROM raw.orders",
        }));
    }
    for (index, who) in ["ana@example.com", "ben@example.com", "ana@example.com"]
        .into_iter()
        .enumerate()
    {
        jobs.push(json!({
            "job_id": format!("read{index}"), "user_email": who,
            "creation_time": "2026-11-03T12:00:00Z", "statement_type": "SELECT",
            "referenced_tables": [table("mart", "orders")],
            "total_bytes_billed": 50, "total_bytes_processed": 50, "total_slot_ms": 500,
            "query": "SELECT customer_id, SUM(amount) AS private_name FROM shop.mart.orders GROUP BY customer_id",
        }));
    }
    Value::Array(jobs)
}

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Folder {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-job-usage")
            .join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let folder = Folder(dir);
        for (file, text) in PROJECT {
            folder.write(file, text);
        }
        folder.write("jobs.json", &history().to_string());
        folder
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn spawn(&self, args: &[&str]) -> Output {
        Process::new(BIN)
            .current_dir(&self.0)
            .args(args)
            .args(["--jobs", "jobs.json", "--offline"])
            .output()
            .unwrap()
    }

    fn report(&self, command: Command, args: &[&str], code: i32) -> Value {
        let out = self.spawn(args);
        let text = String::from_utf8(out.stdout).unwrap();
        let document: Value = serde_json::from_str(&text)
            .unwrap_or_else(|_| panic!("{args:?}: {}", String::from_utf8_lossy(&out.stderr)));
        assert_eq!(out.status.code(), Some(code), "{document:#}");
        let schema: Value = serde_json::from_str(command.json_schema()).unwrap();
        jsonschema::meta::validate(&schema).unwrap();
        let errors: Vec<String> = jsonschema::validator_for(&schema)
            .unwrap()
            .iter_errors(&document)
            .map(|e| format!("{}: {e}", e.instance_path()))
            .collect();
        assert!(errors.is_empty(), "{errors:#?}\n{document:#}");
        // Readers are counted, never named, and no query text is printed.
        for private in ["example.com", "private_name", "read0"] {
            assert!(!text.contains(private), "{private}: {text}");
        }
        document
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn table_usage_counts_readers_and_their_columns() {
    let folder = Folder::new("usage");
    let all = folder.report(Command::TableUsage, &["table-usage", "shop"], 0);
    assert_eq!(all["records_total"], 13);
    assert_eq!(all["not_read"], json!(["shop.mart.customers"]));
    let orders = folder.report(
        Command::TableUsage,
        &["table-usage", "shop", "--table", "mart.orders"],
        0,
    );
    assert_eq!(orders["tables"].as_array().unwrap().len(), 1);
    let usage = &orders["tables"][0];
    assert_eq!(usage["readers_examined"], 2, "{usage:#}");
    assert_eq!(
        usage["columns_grouped"],
        json!([{"column": "customer_id", "readers": 2}])
    );
    assert_eq!(
        usage["columns_aggregated"],
        json!([{"column": "amount", "readers": 2}])
    );
    assert_eq!(
        folder
            .spawn(&["table-usage", "shop", "--table", "nowhere"])
            .status
            .code(),
        Some(2)
    );
}

#[test]
fn workload_splits_builds_from_reads() {
    let folder = Folder::new("workload");
    let report = folder.report(
        Command::Workload,
        &["workload", "shop", "--table", "mart.orders", "--days", "10"],
        0,
    );
    assert_eq!(report["window"]["days"], 10.0);
    let node = &report["nodes"][0];
    assert_eq!(node["node"], "shop.mart.orders");
    assert_eq!(node["builds"]["jobs"], 10);
    assert_eq!(node["builds_per_day"], 1.0);
    assert_eq!(node["reads"]["jobs"], 3);
    assert_eq!(node["readers"], 2);
    assert_eq!(report["templates_total"], 1);
    assert_eq!(report["templates"][0]["runs"], 3);
    let none = folder.report(Command::Workload, &["workload", "shop", "--limit", "0"], 0);
    assert_eq!(none["templates"], json!([]));
    assert_eq!(none["templates_total"], 1);
}

#[test]
fn measured_savings_compare_the_days_before_and_after() {
    let folder = Folder::new("savings");
    folder.write(
        "changes.json",
        r#"[{"id": "c1", "title": "Prune columns", "deployed_at": "2026-11-06T00:00:00Z",
             "nodes": ["mart.orders", "mart.gone"], "predicted_saving": 500},
            {"id": "c2", "deployed_at": "2026-11-06T00:00:00Z", "nodes": ["mart.gone"]}]"#,
    );
    let args = [
        "measured-savings",
        "shop",
        "--changes",
        "changes.json",
        "--window-days",
        "5",
    ];
    let report = folder.report(Command::MeasuredSavings, &args, 0);
    let saved = &report["changes"][0];
    assert_eq!(saved["unknown_nodes"], json!(["mart.gone"]));
    // Five builds at 1000 and three reads at 50, then five builds at 400.
    assert_eq!(saved["before"]["per_day"], 1030.0, "{report:#}");
    assert_eq!(saved["after"]["per_day"], 400.0);
    assert_eq!(saved["saving_per_day"], 630.0);
    assert_eq!(report["measured"], 1);
    assert_eq!(report["jobs"]["without_unit"], 0);
    // no job has a slot time: none is compared, and none counts as compared
    let jobs = history().to_string().replace("total_slot_ms", "other");
    folder.write("jobs.json", &jobs);
    let other = [&args[..], &["--unit", "slot_ms"]].concat();
    let other = folder.report(Command::MeasuredSavings, &other, 0);
    assert_eq!(other["jobs"]["counted"], 0, "{other:#}");
    assert_eq!(other["measured"], 0);
    assert_eq!(other["jobs"]["without_unit"], report["jobs"]["counted"]);
    folder.write("jobs.json", &history().to_string());
    assert_eq!(report["prediction_score"]["changes"], 1);
    assert_eq!(report["changes"][1]["saving_per_day"], Value::Null);
    assert!(report["changes"][1]["reason"].is_string());

    folder.write(
        "changes.json",
        r#"[{"id": "back", "deployed_at": "2026-11-06T00:00:00Z", "nodes": ["mart.orders"]}]"#,
    );
    let jobs = history().to_string().replace("400", "4000");
    folder.write("jobs.json", &jobs);
    let failed = folder.report(
        Command::MeasuredSavings,
        &[&args[..], &["--fail-on", "regression"]].concat(),
        3,
    );
    assert_eq!(failed["gates"][0]["passed"], false);

    folder.write("changes.json", r#"[{"id": "private-id"}]"#);
    let out = folder.spawn(&args);
    assert_eq!(out.status.code(), Some(2));
    let text = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
    assert!(
        text.contains("changes.json") && !text.contains("private-id"),
        "{text}"
    );
}

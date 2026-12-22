//! `lineage --project`: the lineage of a raw Dataform project folder, where its traces end, what
//! produces each table, and which jobs write one.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Output};

use kumosql_cli::Command;
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const FILES: [(&str, &str); 5] = [
    (
        "repo/shop/workflow_settings.yaml",
        "defaultProject: shop\ndefaultDataset: mart\n",
    ),
    (
        "repo/shop/definitions/events.sqlx",
        "config { type: \"declaration\", database: \"shop\", schema: \"raw\", name: \"events\" }\n",
    ),
    (
        "repo/shop/definitions/orders.sqlx",
        "config { type: \"table\" }\nSELECT o.id, o.amount * 2 AS doubled FROM shop.raw.orders AS o WHERE o.amount > 0\n",
    ),
    (
        "repo/shop/definitions/report.sqlx",
        "config { type: \"view\" }\nSELECT id, SUM(doubled) AS total FROM ${ref(\"orders\")} GROUP BY id\n",
    ),
    (
        "jobs.json",
        r#"[{"job_id": "load_a", "statement_type": "INSERT", "destination_table": "shop.raw.orders",
             "creation_time": "2026-11-01T06:00:00Z", "start_time": "2026-11-01T06:00:00Z", "end_time": "2026-11-01T06:05:00Z",
             "query": "INSERT INTO shop.raw.orders (id, amount) SELECT id, price FROM shop.landing.a"},
            {"job_id": "load_b", "statement_type": "INSERT", "destination_table": "shop.raw.orders",
             "creation_time": "2026-11-02T06:00:00Z", "start_time": "2026-11-02T06:00:00Z", "end_time": "2026-11-02T06:05:00Z",
             "query": "INSERT INTO shop.raw.orders (id, amount) SELECT id, cost FROM shop.landing.b"}]"#,
    ),
];

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Folder {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-project-lineage")
            .join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for (file, text) in FILES {
            let path = dir.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        Folder(dir)
    }

    fn spawn(&self, args: &[&str]) -> Output {
        Process::new(BIN)
            .current_dir(&self.0)
            .args(["lineage", "--project", "repo", "--offline"])
            .args(args)
            .output()
            .unwrap()
    }

    fn report(&self, args: &[&str]) -> Value {
        let out = self.spawn(args);
        let document: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|_| panic!("{args:?}: {}", String::from_utf8_lossy(&out.stderr)));
        assert_eq!(out.status.code(), Some(0), "{document:#}");
        let schema: Value = serde_json::from_str(Command::Lineage.json_schema()).unwrap();
        jsonschema::meta::validate(&schema).unwrap();
        let errors: Vec<String> = jsonschema::validator_for(&schema)
            .unwrap()
            .iter_errors(&document)
            .map(|e| format!("{}: {e}", e.instance_path()))
            .collect();
        assert!(errors.is_empty(), "{errors:#?}\n{document:#}");
        document
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn row<'a>(document: &'a Value, node: &str, column: &str) -> &'a Value {
    document["column_lineage"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["node"] == node && r["column"] == column)
        .unwrap_or_else(|| panic!("no {node}.{column}: {document:#}"))
}

#[test]
fn a_project_folder_is_traced_without_a_compiled_graph() {
    let folder = Folder::new("folder");
    let document = folder.report(&[]);
    assert_eq!(document["project"]["folder"], "shop");
    assert_eq!(document["resolution"]["from_compiled_graph"], 0);
    let doubled = row(&document, "shop.mart.orders", "doubled");
    assert_eq!(
        doubled["sources"],
        json!([{"node": "shop.raw.orders", "column": "amount"}])
    );
    assert_eq!(doubled["filters"][0]["effect"], "limits_rows");
    let total = row(&document, "shop.mart.report", "total");
    assert_eq!(total["aggregation_keys"], json!(["id"]));

    let near = folder.report(&["--model", "report", "--column", "total", "--depth", "1"]);
    assert_eq!(near["target"]["model"], "shop.mart.report");
    assert_eq!(near["edges"].as_array().unwrap().len(), 1, "{near:#}");
    let lines = folder.spawn(&["--format", "ndjson"]);
    assert!(String::from_utf8(lines.stdout).unwrap().lines().count() >= 4);
}

#[test]
fn roots_say_where_a_trace_may_end() {
    let folder = Folder::new("roots");
    let reached = folder.report(&["--root", "shop.raw.*", "--table-statuses"]);
    let total = row(&reached, "shop.mart.report", "total");
    assert_eq!(total["complete"], true, "{total:#}");
    assert_eq!(total["roots_reached"], json!(["shop.raw.orders"]));
    let status = |document: &Value, table: &str| {
        document["table_statuses"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["table"] == table)
            .unwrap_or_else(|| panic!("no {table}: {document:#}"))["status"]
            .clone()
    };
    assert_eq!(status(&reached, "shop.raw.orders"), "root");
    assert_eq!(status(&reached, "shop.mart.orders"), "produced");

    let missed = folder.report(&[
        "--root",
        "shop.landing.*",
        "--table-statuses",
        "--model",
        "report",
        "--column",
        "total",
    ]);
    assert_eq!(row(&missed, "shop.mart.report", "total")["complete"], false);
    assert_eq!(status(&missed, "shop.raw.orders"), "no_writer_in_window");
    assert!(!missed["table_statuses"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["table"] == "shop.raw.events"));

    let refused = folder.spawn(&["--root", "shop.raw.*", "--summary"]);
    assert_eq!(refused.status.code(), Some(2));
}

#[test]
fn every_job_that_writes_a_table_is_listed() {
    let folder = Folder::new("writers");
    let document = folder.report(&[
        "--jobs",
        "jobs.json",
        "--writers",
        "raw.orders",
        "--summary",
    ]);
    let writers = &document["writers"];
    assert_eq!(writers["table"], "shop.raw.orders", "{document:#}");
    assert_eq!(writers["writers_total"], 2);
    assert_eq!(writers["complete"], true);
    let mut amounts: Vec<(&str, &str)> = writers["columns"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["column"] == "amount")
        .map(|r| {
            (
                r["job_id"].as_str().unwrap(),
                r["sources"][0]["column"].as_str().unwrap(),
            )
        })
        .collect();
    amounts.sort_unstable();
    assert_eq!(amounts, [("load_a", "price"), ("load_b", "cost")]);
    assert_eq!(document["column_lineage"], json!([]));

    let unknown = folder.spawn(&["--jobs", "jobs.json", "--writers", "secret_table"]);
    assert_eq!(unknown.status.code(), Some(2));
    let text = String::from_utf8([unknown.stdout, unknown.stderr].concat()).unwrap();
    assert!(
        text.contains("--writers") && !text.contains("secret_table"),
        "{text}"
    );
}

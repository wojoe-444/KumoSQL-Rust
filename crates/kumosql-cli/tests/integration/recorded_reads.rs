//! What the caller knows about readers, through the binary: job history in `impact` and
//! `pipeline-graph`, report dependencies and the listed models of `impact`, and declared keys in
//! `check`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Output, Stdio};

use kumosql_cli::Command;
use serde_json::{json, Value};

struct Folder(PathBuf);

impl Folder {
    /// `stg_orders` feeds `fct_sales`, which feeds `rpt_daily`.
    fn new(name: &str) -> Folder {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-recorded-reads")
            .join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let folder = Folder(dir);
        folder.write(
            "workflow_settings.yaml",
            "defaultProject: acme\ndefaultDataset: shop\n",
        );
        for (path, sql) in [
            ("staging/stg_orders", "select 1 as id, 10 as amount"),
            (
                "marts/fct_sales",
                "select id, amount * 2 as doubled from ${ref(\"stg_orders\")}",
            ),
            (
                "reports/rpt_daily",
                "select id, doubled as total from ${ref(\"fct_sales\")}",
            ),
        ] {
            folder.write(
                &format!("definitions/{path}.sqlx"),
                &format!("config {{ type: \"table\" }}\n{sql}\n"),
            );
        }
        folder
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn spawn(&self, args: &[&str]) -> Output {
        Process::new(env!("CARGO_BIN_EXE_kumosql"))
            .current_dir(&self.0)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    /// The document of a call that ends with `code`, checked against the command's schema.
    fn report(&self, command: Command, code: i32, args: &[&str]) -> Value {
        let out = self.spawn(&[&[command.name()], args].concat());
        let document: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|_| panic!("{args:?}: {}", String::from_utf8_lossy(&out.stderr)));
        assert_eq!(out.status.code(), Some(code), "{document:#}");
        let schema: Value = serde_json::from_str(command.json_schema()).unwrap();
        let errors: Vec<String> = jsonschema::validator_for(&schema)
            .unwrap()
            .iter_errors(&document)
            .map(|e| format!("{}: {e}", e.instance_path()))
            .collect();
        assert!(errors.is_empty(), "{errors:#?}\n{document:#}");
        document
    }

    /// The error of a refused call: exit status 2, and no text of the input.
    fn refused(&self, args: &[&str]) -> String {
        let out = self.spawn(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let text = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
        assert!(!text.contains("secret"), "{text}");
        text
    }

    fn impact(&self, more: &[&str]) -> Value {
        let args = [&[".", "--table", "shop.stg_orders"], more].concat();
        self.report(Command::Impact, 0, &args)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn names<'a>(rows: &'a Value, key: &str) -> Vec<&'a str> {
    let rows = rows.as_array().map(Vec::as_slice).unwrap_or_default();
    rows.iter().map(|row| row[key].as_str().unwrap()).collect()
}

/// A history without query text: a script that copies `stg_orders` through a temporary table, and
/// two queries of `rpt_daily`.
fn history() -> String {
    let child = |id: &str, time: &str, read: &str, wrote: &str| {
        json!({"job_id": id, "parent_job_id": "script", "statement_type": "CREATE_TABLE_AS_SELECT",
            "creation_time": time, "referenced_tables": [read], "destination_table": wrote})
    };
    let query = |id: &str| {
        json!({"job_id": id, "creation_time": "2026-12-02T08:00:00Z", "statement_type": "SELECT",
            "referenced_tables": ["acme.shop.rpt_daily"], "destination_table": "acme._anon.r1"})
    };
    json!([
        child(
            "a",
            "2026-12-01T08:00:00Z",
            "acme.shop.stg_orders",
            "acme._script1.staged"
        ),
        child(
            "b",
            "2026-12-01T08:00:09Z",
            "acme._script1.staged",
            "acme.ops.orders_copy"
        ),
        query("c"),
        query("d"),
    ])
    .to_string()
}

#[test]
fn impact_lists_the_readers_a_job_history_records() {
    let folder = Folder::new("impact-jobs");
    let plain = folder.impact(&[]);
    assert_eq!(plain["observed_checked"], false);
    assert!(plain.get("queried").is_none());

    folder.write("jobs.json", &history());
    let found = folder.impact(&["--jobs", "jobs.json"]);
    assert_eq!(found["observed_checked"], true);
    // the script's temporary table is no reader: the table built from it is
    assert_eq!(
        names(&found["observed"], "model"),
        ["acme.ops.orders_copy"],
        "{found:#}"
    );
    assert_eq!(
        found["queried"],
        json!([{"table": "acme.shop.rpt_daily", "jobs": 2}])
    );
    assert_eq!(found["affected"], plain["affected"]);

    // rows with neither query text nor the tables they read say nothing
    folder.write("other.json", r#"[{"note": "secret"}]"#);
    folder.refused(&[
        "impact",
        ".",
        "--table",
        "shop.stg_orders",
        "--jobs",
        "other.json",
    ]);
}

#[test]
fn impact_lists_the_reports_that_read_a_column() {
    let folder = Folder::new("impact-reports");
    let report = |id: &str, column: &str| {
        json!({"version": 1, "dependencies": [{
            "asset": {"id": id, "kind": "dashboard", "name": id},
            "table": "acme.shop.stg_orders",
            "coverage": "complete",
            "columns": [{"name": column, "role": "filter"}],
            "provenance": {"source": "export.json", "captured_on": "2026-12-01"}
        }]})
        .to_string()
    };
    folder.write("sales.json", &report("sales", "amount"));
    folder.write("ids.json", &report("ids", "id"));
    let both = ["--reports", "sales.json", "--reports", "ids.json"];
    let found = folder.impact(&[&["--column", "amount"], &both[..]].concat());
    let reports = found["reports"].as_array().unwrap();
    assert_eq!(reports.len(), 1, "{found:#}");
    assert_eq!(reports[0]["asset"]["id"], "sales");
    let found = folder.impact(&both);
    assert_eq!(found["reports"].as_array().unwrap().len(), 2, "{found:#}");

    folder.write("bad.json", r#"{"version": 1, "secret": []}"#);
    let text = folder.refused(&["impact", ".", "--table", "t", "--reports", "bad.json"]);
    assert!(text.contains("bad.json"), "{text}");
}

#[test]
fn impact_lists_only_the_models_asked_for_and_counts_the_rest() {
    let folder = Folder::new("impact-scope");
    folder.write(
        "usage.csv",
        "consumer,consumer_type,table,columns\nDaily,dashboard,shop.rpt_daily,total\n",
    );
    let usage = ["--usage", "usage.csv"];
    let all = folder.impact(&usage);
    assert_eq!(all["out_of_scope"], 0);
    assert_eq!(all["affected"].as_array().unwrap().len(), 2);
    for filter in [
        ["--folder", "definitions/marts"],
        ["--select", "fct_*"],
        ["--select", "*.fct_sales"],
    ] {
        let found = folder.impact(&[&filter[..], &usage].concat());
        assert_eq!(
            names(&found["affected"], "model"),
            ["acme.shop.fct_sales"],
            "{filter:?}"
        );
        assert_eq!(found["out_of_scope"], 1);
        // the dashboard is still reached, through a model that is not listed
        assert_eq!(found["external_consumers"], all["external_consumers"]);
        assert_eq!(names(&found["external_consumers"], "consumer"), ["Daily"]);
    }
    let none = folder.impact(&["--tag", "finance"]);
    assert_eq!(none["affected"], json!([]));
    assert_eq!(none["out_of_scope"], 2);
}

#[test]
fn pipeline_graph_takes_edges_from_job_history() {
    let folder = Folder::new("graph");
    let plain = folder.report(Command::PipelineGraph, 0, &["."]);
    assert!(plain.get("observations").is_none());

    folder.write("jobs.json", &history());
    let graph = folder.report(Command::PipelineGraph, 0, &[".", "--jobs", "jobs.json"]);
    let edges = graph["edges"].as_array().unwrap();
    let copy = edges
        .iter()
        .find(|e| e["downstream"] == "acme.ops.orders_copy")
        .unwrap();
    assert_eq!(copy["upstream"], "acme.shop.stg_orders");
    assert_eq!(copy["observed"], true);
    assert_eq!(copy["declared"], false);
    assert_eq!(copy["observed_count"], 1);
    assert_eq!(edges.len(), plain["edges"].as_array().unwrap().len() + 1);
    let seen = &graph["observations"];
    assert_eq!(seen["reads"], 3);
    assert_eq!(seen["unattributed"], 2);
    assert_eq!(
        seen["unresolved_samples"],
        json!([{"role": "destination", "identity": "acme.ops.orders_copy"}])
    );

    folder.write("bad.json", "secret");
    let text = folder.refused(&["pipeline-graph", ".", "--jobs", "bad.json"]);
    assert!(text.contains("bad.json"), "{text}");
}

#[test]
fn check_uses_declared_keys_for_ties() {
    let folder = Folder::new("check-facts");
    let sql = "SELECT id, ROW_NUMBER() OVER (PARTITION BY customer ORDER BY id) AS n FROM d.orders";
    let gate = ["--fail-on", "ties"];
    let open = folder.report(Command::Check, 3, &[&[sql], &gate[..]].concat());
    assert_eq!(open["ties"]["findings"].as_array().unwrap().len(), 1);

    let facts = r#"{"d.orders": {"unique_keys": [["id"]], "not_null": ["id"]}}"#;
    let inline = folder.report(
        Command::Check,
        0,
        &[&[sql, "--facts-json", facts], &gate[..]].concat(),
    );
    assert_eq!(inline["ties"]["findings"], json!([]), "{inline:#}");
    folder.write("facts.json", facts);
    let file = folder.report(
        Command::Check,
        0,
        &[&[sql, "--facts", "facts.json"], &gate[..]].concat(),
    );
    assert_eq!(file["ties"], inline["ties"]);

    folder.refused(&["check", sql, "--facts-json", r#"{"t": "secret"}"#]);
    folder.refused(&["check", sql, "--facts", "facts.json", "--facts-json", "{}"]);
    folder.refused(&["check", "-", "--facts", "-"]);
}

#[test]
fn shared_models_read_when_production_refreshes_the_readers() {
    let folder = Folder::new("shared-schedules");
    for (name, last) in [
        ("paid_all", "SELECT * FROM base"),
        ("paid_big", "SELECT region FROM base"),
    ] {
        folder.write(
            &format!("definitions/{name}.sqlx"),
            &format!(
                "config {{ type: \"table\" }}\nWITH base AS (\n  SELECT id AS region, SUM(amount) AS total \
                 FROM ${{ref(\"stg_orders\")}} GROUP BY id\n)\n{last}\n"
            ),
        );
    }
    let workflow = |name: &str, table: &str, cron: &str| {
        let base = "projects/p/locations/l/repositories/shop";
        json!({"name": format!("{base}/workflowConfigs/{name}"),
            "releaseConfig": format!("{base}/releaseConfigs/production"),
            "cronSchedule": cron, "timeZone": "UTC",
            "invocationConfig": {"includedTargets": [
                {"database": "acme", "schema": "shop", "name": table}]}})
    };
    let schedules = |second: &str| {
        json!({"workflowConfigs": [
            workflow("a", "paid_all", "0 2 * * *"), workflow("b", "paid_big", second)]})
        .to_string()
    };
    folder.write("together.json", &schedules("0 2 * * *"));
    folder.write("apart.json", &schedules("0 * * * *"));

    let list = folder.report(Command::SharedModels, 0, &["."]);
    let id = list["groups"][0]["id"].as_str().unwrap().to_string();
    let advice = |more: &[&str]| {
        let args = [&[".", "--group-id", &id], more].concat();
        let report = folder.report(Command::SharedModels, 0, &args);
        report["patch"]["materialization"].clone()
    };
    let plain = advice(&[]);
    assert_eq!(plain["recommended"], "table", "{plain:#}");
    let together = advice(&["--workflows", "together.json"]);
    assert_eq!(together["recommended"], "table");
    assert_eq!(
        together["evidence"]["schedules"],
        json!(["0 2 * * * (UTC)"])
    );
    let apart = advice(&["--workflows", "apart.json"]);
    assert_eq!(apart["recommended"], "view");
    assert_eq!(
        apart["evidence"]["schedules"],
        json!(["0 * * * * (UTC)", "0 2 * * * (UTC)"])
    );
    folder.refused(&["shared-models", ".", "--releases", "apart.json"]);
}

//! The reports over one project that wrap a single analysis (`find-expression`,
//! `definition-conflicts`, `policy-tags`, `boundary`, `shared-logic`, `filter-pushdown`,
//! `report-map`), run through the real binary: each document matches its schema and answers what
//! the synthetic project was written to ask.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use kumosql_cli::Command;
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/project_reports")
}

/// Run in the fixture folder, so paths in the arguments are short and relative.
fn cli(args: &[&str], stdin: &str) -> (Value, i32) {
    let mut child = Process::new(BIN)
        .current_dir(fixture())
        .args(args)
        .args(["--offline", "--no-config"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the kumosql binary runs");
    // a command that reads no stdin may exit before this is written
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    let out = child.wait_with_output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let document = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    (document, out.status.code().unwrap())
}

/// Run a command that must succeed and check its document against its schema.
fn report(command: Command, args: &[&str]) -> Value {
    let mut all = vec![command.name(), "project", "--schema", "schema.sql"];
    all.extend(args);
    let (document, code) = cli(&all, "");
    assert_eq!(code, 0, "{document:#}");
    let schema: Value = serde_json::from_str(command.json_schema()).unwrap();
    jsonschema::meta::validate(&schema).unwrap();
    let errors: Vec<String> = jsonschema::validator_for(&schema)
        .unwrap()
        .iter_errors(&document)
        .map(|e| format!("{}: {e}", e.instance_path()))
        .collect();
    assert!(errors.is_empty(), "{errors:#?}\n{document:#}");
    assert_eq!(document["unread"], serde_json::json!([]));
    document
}

fn refused(args: &[&str]) -> String {
    let (document, code) = cli(args, "");
    assert_eq!(code, 2, "{document:#}");
    assert_eq!(document["schema"], "kumosql/error/v1");
    document["error"]["message"].as_str().unwrap().to_string()
}

#[test]
fn find_expression_finds_copies_under_other_aliases() {
    let found = report(Command::FindExpression, &["-e", "o.amount - o.discount"]);
    let mine = &found["variants"][0];
    assert_eq!(mine["same_as_yours"], true);
    let models: Vec<&str> = mine["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m.as_str().unwrap())
        .collect();
    assert!(models.contains(&"shop.reports.north_orders"), "{models:?}");
    assert!(models.contains(&"shop.reports.south_orders"), "{models:?}");

    // the same answer from stdin, and no copy is an empty answer, not an error
    let (piped, code) = cli(
        &[
            "find-expression",
            "project",
            "--schema",
            "schema.sql",
            "-e",
            "-",
        ],
        "o.amount - o.discount\n",
    );
    assert_eq!((code, &piped), (0, &found));
    let none = report(Command::FindExpression, &["-e", "amount * 3 + 1"]);
    assert_eq!(none["variants"], serde_json::json!([]));

    for (expression, says) in [("amount", "too small"), ("SELECT 1", "a statement")] {
        let message = refused(&["find-expression", "project", "-e", expression]);
        assert!(message.contains(says), "{message}");
    }
}

#[test]
fn definition_conflicts_compares_models_with_malloy_measures() {
    let found = report(Command::DefinitionConflicts, &["--malloy", "malloy"]);
    assert_eq!(found["counts"]["conflicts"], 1);
    let revenue = &found["conflicts"][0];
    assert_eq!(revenue["term"], "revenue");
    // the Malloy measure is the same definition as the daily report, not an unknown one
    assert_eq!(revenue["unknown_definitions"], serde_json::json!([]));
    let gross = revenue["definitions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["expression"] == "SUM(raw.orders.amount)")
        .unwrap();
    let tables: Vec<&str> = gross["tables"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["table"].as_str().unwrap())
        .collect();
    assert_eq!(tables, ["shop.reports.daily_sales", "orders.malloy:orders"]);

    let capped = report(Command::DefinitionConflicts, &["--limit", "0"]);
    assert_eq!(capped["conflicts"], serde_json::json!([]));
    assert_eq!(capped["conflicts_omitted"], 1);

    let region = report(Command::DefinitionConflicts, &["--term", "region"]);
    assert_eq!(region["terms"][0]["conflict"], false);
}

#[test]
fn policy_tags_keeps_computed_tags_apart() {
    let found = report(Command::PolicyTags, &[]);
    assert_eq!(found["models"][0]["model"], "shop.staging.stg_orders");
    assert_eq!(found["summary"]["columns"], 2);
    assert_eq!(found["summary"]["unresolved"], 1);
    let other = report(Command::PolicyTags, &["--table", "daily_sales"]);
    assert_eq!(other["models"], serde_json::json!([]));
    let message = refused(&["policy-tags", "project", "--table", "nope"]);
    assert!(message.contains("`nope` is not a table"), "{message}");
}

#[test]
fn boundary_lists_the_readers_of_one_column() {
    let args = ["--file", "boundary.yaml", "--table", "daily_sales"];
    let found = report(Command::Boundary, &args);
    assert_eq!(found["producers"][0]["columns_traced"], 6);
    assert_eq!(
        found["consumers"][1]["reads"],
        serde_json::json!(["shop.raw.orders"])
    );
    assert_eq!(found["table"]["readers"][0]["consumer"], "weekly_dashboard");

    let unread = report(
        Command::Boundary,
        &[&args[..], &["--column", "orders"]].concat(),
    );
    assert_eq!(unread["table"]["readers"], serde_json::json!([]));
    let message = refused(&["boundary", "project", "--file", "schema.sql"]);
    assert!(message.contains("producers"), "{message}");
}

#[test]
fn shared_logic_proves_its_proposals_unless_told_not_to() {
    let found = report(Command::SharedLogic, &[]);
    assert_eq!(found["summary"]["ready"], 1, "{found:#}");
    let proposal = &found["proposals"][0];
    assert_eq!(proposal["sites"].as_array().unwrap().len(), 2);
    assert!(proposal["shared_sql"]
        .as_str()
        .unwrap()
        .contains("amount - discount"));

    let unproven = report(
        Command::SharedLogic,
        &["--no-verify", "--jobs", "jobs.jsonl"],
    );
    assert_eq!(unproven["summary"]["ready"], 0);
    assert_eq!(unproven["proposals"][0]["observed_reads_included"], true);
    let message = refused(&["shared-logic", "project", "--threshold", "2"]);
    assert!(message.contains("--threshold"), "{message}");
}

#[test]
fn filter_pushdown_counts_readers_from_job_history() {
    let found = report(Command::FilterPushdown, &[]);
    let edit = &found["proposals"][0]["edits"][0];
    assert_eq!(edit["model"], "table:shop.staging.stg_items", "{found:#}");
    assert_eq!(edit["predicate"], "quantity > 0");

    // a job that reads the table without the filter withdraws the proposal
    let observed = report(Command::FilterPushdown, &["--jobs", "jobs.jsonl"]);
    assert_eq!(observed["proposals"], serde_json::json!([]));
    let message = refused(&["filter-pushdown", "project", "--jobs", "boundary.yaml"]);
    assert!(message.contains("job history"), "{message}");
}

#[test]
fn report_map_labels_columns_and_drafts_the_query() {
    let args = ["--report", "daily_sales", "--models", "malloy"];
    let found = report(Command::ReportMap, &args);
    assert_eq!(found["report"], "shop.reports.daily_sales");
    let label = |column: &str| {
        let columns = found["columns"].as_array().unwrap();
        let map = columns.iter().find(|c| c["column"] == column).unwrap();
        (map["label"].clone(), map["candidates"][0]["field"].clone())
    };
    assert_eq!(
        label("orders"),
        ("proven".into(), "orders.order_count".into())
    );
    assert_eq!(label("revenue"), ("likely".into(), "orders.revenue".into()));
    assert!(found["draft_malloy"].as_str().unwrap().contains("run:"));
    let message = refused(&["report-map", "project", "--report", "daily_sales"]);
    assert!(message.contains("--models"), "{message}");
}

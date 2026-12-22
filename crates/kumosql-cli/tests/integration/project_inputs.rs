//! `unused-columns`, and what a project command can be told about definitions and documentation kept
//! outside the project: `--functions`, `--docs` and `--column-attributes`.

use kumosql_cli::Command;
use serde_json::{json, Value};

use crate::job_procedures::Folder;

const CLEAN: &str = "CREATE FUNCTION acme.util.clean(s STRING, note STRING) AS (LOWER(TRIM(s)));";

/// `stg` has four columns, of which `mart` reads `id` and `area`.
fn project(name: &str) -> Folder {
    let folder = Folder::new(name);
    folder.write(
        "definitions/stg.sqlx",
        "config { type: \"table\" }\nselect id, amount, note, \
         acme.util.clean(area, note) as area from ${ref(\"raw\", \"orders\")}\n",
    );
    folder.write(
        "definitions/mart.sqlx",
        "config { type: \"table\" }\nselect id, area from ${ref(\"stg\")}\n",
    );
    folder
}

fn unused(report: &Value) -> Vec<(&str, Vec<&str>)> {
    let rows = report["tables"].as_array().unwrap().iter();
    rows.map(|row| {
        let columns = row["unused"].as_array().unwrap().iter();
        let columns = columns.map(|c| c.as_str().unwrap()).collect();
        (row["table"].as_str().unwrap(), columns)
    })
    .collect()
}

#[test]
fn unused_columns_lists_what_no_model_reads() {
    let folder = project("unused");
    let report = folder.report(Command::UnusedColumns, &["."], &[]);
    assert_eq!(
        unused(&report),
        [("acme.shop.stg", vec!["amount", "note"])],
        "{report:#}"
    );
    assert_eq!(report["columns_unused"], 2);
    assert_eq!(report["tables_checked"], 1);
    assert_eq!(report["complete"], true);
    assert_eq!(
        report["not_checked"],
        json!([
            {"table": "acme.shop.mart", "reason": "no_reader"},
            {"table": "acme.shop.rpt", "reason": "no_reader"},
        ])
    );
    let one = folder.report(Command::UnusedColumns, &["."], &["--table", "mart"]);
    assert_eq!(unused(&one), []);
    assert_eq!(one["not_checked"].as_array().unwrap().len(), 1);
}

#[test]
fn unused_columns_counts_the_queries_of_a_job_history() {
    let folder = project("unused-jobs");
    let query = |id: &str, sql: Option<&str>, tables: &[&str]| {
        json!({"job_id": id, "creation_time": "2026-12-01T08:00:00Z", "statement_type": "SELECT",
            "state": "DONE", "query": sql, "referenced_tables": tables,
            "destination_table": "acme._anon.r"})
    };
    let read = query("a", Some("select id from acme.shop.mart"), &[]);
    let sorted = query(
        "b",
        Some("select id from acme.shop.stg order by amount"),
        &["acme.shop.stg"],
    );
    folder.write("reads.json", &json!([read, sorted]).to_string());
    let report = folder.report(Command::UnusedColumns, &["."], &["--jobs", "reads.json"]);
    assert_eq!(
        unused(&report),
        [
            ("acme.shop.mart", vec!["area"]),
            ("acme.shop.stg", vec!["note"]),
        ],
        "{report:#}"
    );
    assert_eq!(report["history"], json!({"read": 2, "unread": 0}));
    assert_eq!(report["complete"], true);

    // A query that cannot be read may read any column of its tables.
    let hidden = query("c", None, &["acme.shop.stg"]);
    let broken = query("d", Some("selec secret"), &["acme.shop.mart"]);
    folder.write("hidden.json", &json!([read, hidden, broken]).to_string());
    let report = folder.report(Command::UnusedColumns, &["."], &["--jobs", "hidden.json"]);
    assert_eq!(unused(&report), [], "{report:#}");
    assert_eq!(report["history"], json!({"read": 1, "unread": 2}));
    assert_eq!(report["complete"], false);
    assert_eq!(
        report["not_checked"],
        json!([
            {"table": "acme.shop.mart", "reason": "unread_reader"},
            {"table": "acme.shop.rpt", "reason": "no_reader"},
            {"table": "acme.shop.stg", "reason": "unread_reader"},
        ])
    );
    assert!(!report.to_string().contains("secret"));
}

fn sources_of_area(folder: &Folder, more: &[&str]) -> Vec<String> {
    let args = ["--project", ".", "--model", "stg", "--column", "area"];
    let report = folder.report(Command::Lineage, &args, more);
    let rows = report["column_lineage"].as_array().unwrap();
    let row = rows.iter().find(|r| r["node"] == "acme.shop.stg").unwrap();
    let sources = row["sources"].as_array().unwrap().iter();
    sources
        .map(|s| s["column"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn functions_defined_outside_the_project_are_traced() {
    let folder = project("functions");
    assert_eq!(sources_of_area(&folder, &[]), ["area", "note"]);

    let rows = json!([{"routine_name": "clean", "ddl": CLEAN}]).to_string();
    for (path, text) in [("udfs/clean.sql", CLEAN), ("routines.json", &rows)] {
        folder.write(path, text);
        let given = path.strip_suffix("/clean.sql").unwrap_or(path);
        assert_eq!(
            sources_of_area(&folder, &["--functions", given]),
            ["area"],
            "{path}"
        );
    }

    // `note` reaches the function, and its body ignores it.
    let impact = |more: &[&str]| {
        let args = [".", "--target", "raw.orders.note"];
        let report = folder.report(Command::Impact, &args, more);
        let edges = report["column_impact"]["edges"].as_array().unwrap().iter();
        edges.filter(|e| e["to"]["column"] == "area").count()
    };
    assert!(impact(&[]) > 0);
    assert_eq!(impact(&["--functions", "udfs"]), 0);

    folder.write("kumosql.yaml", "functions: [udfs]\n");
    assert_eq!(sources_of_area(&folder, &[]), ["area"]);
    let config = folder.report(Command::Config, &["--explain"], &[]);
    assert_eq!(config["settings"]["functions"], json!(["udfs"]));
    assert_eq!(config["origins"]["functions"], "file");
}

#[test]
fn functions_that_cannot_be_used_are_refused() {
    let folder = project("no-functions");
    folder.write("query.sql", "select secret from secret_table");
    for path in ["query.sql", "missing.sql"] {
        let error = folder.refused(&["unused-columns", ".", "--functions", path]);
        assert!(error.contains("--functions"), "{error}");
    }
    // It says how a project is read, so a query alone does not take it.
    folder.refused(&["lineage", "select secret", "--functions", "query.sql"]);
}

#[test]
fn column_docs_reads_documentation_outside_the_project() {
    let folder = project("docs");
    let docs = |more: &[&str]| folder.report(Command::ColumnDocs, &[".", "--table", "stg"], more);
    assert_eq!(docs(&[])["columns_documented"], 0);
    assert!(docs(&[]).get("docs").is_none());

    folder.write(
        "pages/stg.md",
        "# stg\n\n| Column | Description |\n|---|---|\n| id | The order |\n| area | From the page |\n",
    );
    folder.write("facts.yaml", "stg.area: {description: From the file}\n");
    let paged = docs(&["--docs", "pages"]);
    assert_eq!(paged["columns_documented"], 2);
    assert_eq!(paged["docs"]["used"], 2);

    let both = docs(&["--docs", "pages", "--column-attributes", "facts.yaml"]);
    let columns = both["tables"][0]["columns"].as_array().unwrap();
    let area = columns.iter().find(|c| c["column"] == "area").unwrap();
    assert_eq!(area["attributes"]["description"], "From the file");
    assert_eq!(both["columns_documented"], 2);

    folder.write("bad.yaml", "- secret\n");
    let bad = folder.refused(&["column-docs", ".", "--column-attributes", "bad.yaml"]);
    assert!(bad.contains("--column-attributes bad.yaml"), "{bad}");
    assert!(folder
        .refused(&["column-docs", ".", "--docs", "nowhere"])
        .contains("--docs"));
}

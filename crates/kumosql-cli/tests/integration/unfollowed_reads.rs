//! Reads and writes that column lineage cannot follow, through the binary: the tables a SQL
//! function or a table function reads, a table that an operations file writes, a `CALL` without its
//! procedure, and what is wrong with a job manifest. Each is a gap of the answer, never silence.

use kumosql_cli::Command;
use serde_json::{json, Value};

use crate::job_procedures::Folder;

const LOOKUP: &str = "CREATE FUNCTION util.look(i INT64) AS (\n\
    (SELECT name FROM acme.raw.customers WHERE customer_id = i));\n";
const RECENT: &str = "CREATE TABLE FUNCTION util.recent(n INT64) AS (\n\
    SELECT customer_id, name FROM acme.raw.customers WHERE days < n);\n";

/// `named` calls a function of `functions.sql`, `latest` a table function of `tables.sql`, and
/// `final` reads the table that the operations file `snap` writes.
fn project(name: &str) -> Folder {
    let folder = Folder::new(name);
    for (file, text) in [
        (
            "customers",
            "config { type: \"declaration\", schema: \"raw\", name: \"customers\" }\n",
        ),
        (
            "named",
            "config { type: \"table\" }\nwith c as (select id, util.look(id) as name from ${ref(\"orders\")})\n\
             select id, upper(name) as name from c\n",
        ),
        (
            "latest",
            "config { type: \"table\" }\nselect t.customer_id, t.name from util.recent(3) as t\n",
        ),
        (
            "snap",
            "config { type: \"operations\", hasOutput: true }\ncreate or replace table ${self()} as\n\
             select id, amount * 2 as doubled from ${ref(\"orders\")}\n",
        ),
        (
            "final",
            "config { type: \"table\" }\nselect id, doubled from ${ref(\"snap\")}\n",
        ),
    ] {
        folder.write(&format!("definitions/{file}.sqlx"), text);
    }
    folder.write("functions.sql", LOOKUP);
    folder.write("tables.sql", RECENT);
    folder
}

fn lineage(folder: &Folder, more: &[&str]) -> Value {
    folder.report(Command::Lineage, &["--project", "."], more)
}

/// `[complete, reasons, sources]` of a column.
fn column(report: &Value, table: &str, name: &str) -> Value {
    let rows = report["column_lineage"].as_array().unwrap();
    let row = rows
        .iter()
        .find(|r| r["node"] == format!("acme.shop.{table}") && r["column"] == name)
        .unwrap_or_else(|| panic!("{table}.{name}: {report:#}"));
    let sources = row["sources"].as_array().unwrap().iter();
    let sources: Vec<String> = sources
        .map(|s| {
            let text = |v: &Value| v.as_str().unwrap().to_string();
            format!("{}.{}", text(&s["node"]), text(&s["column"]))
        })
        .collect();
    json!([row["complete"], row["reasons"], sources])
}

/// The unknown readers of a column, with the reason.
fn unknown_readers(folder: &Folder, target: &str, more: &[&str]) -> Vec<(String, String)> {
    let args = [&["--target", target], more].concat();
    let report = folder.report(Command::Impact, &["."], &args);
    assert_eq!(report["complete"], false);
    let rows = report["unknown"].as_array().unwrap().iter();
    let text = |v: &Value| v.as_str().unwrap().to_string();
    rows.map(|r| (text(&r["model"]), text(&r["reason"])))
        .collect()
}

#[test]
fn a_function_that_reads_a_table_makes_its_column_incomplete() {
    let folder = project("function-reads");
    let functions = ["--functions", "functions.sql"];
    let report = lineage(&folder, &functions);
    assert_eq!(report["complete"], false);
    assert_eq!(report["gaps"]["udf_reads_tables"], 1, "{report:#}");
    assert_eq!(
        column(&report, "named", "name"),
        json!([false, ["udf_reads_tables"], ["acme.raw.orders.id"]])
    );
    // another column of the same table does not call it
    assert_eq!(
        column(&report, "named", "id"),
        json!([true, [], ["acme.raw.orders.id"]])
    );
    let readers = |target: &str| {
        let found = unknown_readers(&folder, target, &functions);
        found.iter().any(|(m, _)| m == "acme.shop.named")
    };
    assert!(readers("raw.customers.name"));
    // a column that the body does not name
    assert!(!readers("raw.customers.phone"));
}

#[test]
fn a_table_function_is_followed_once_its_definition_is_given() {
    let folder = project("table-function");
    let report = lineage(&folder, &[]);
    assert_eq!(report["complete"], false);
    assert_eq!(report["gaps"]["table_function_unread"], 1, "{report:#}");
    let latest = ("acme.shop.latest".into(), "table_function_unread".into());
    assert!(unknown_readers(&folder, "raw.customers.name", &[]).contains(&latest));

    let tables = ["--functions", "tables.sql"];
    let report = lineage(&folder, &tables);
    assert_eq!(report["gaps"].get("table_function_unread"), None);
    assert_eq!(
        column(&report, "latest", "name"),
        json!([true, [], ["acme.raw.customers.name"]])
    );
    let args = [&["--target", "raw.customers.name"], &tables[..]].concat();
    let impact = folder.report(Command::Impact, &["."], &args);
    let affected = impact["affected"].to_string();
    assert!(affected.contains("acme.shop.latest"), "{affected}");
}

#[test]
fn a_table_that_an_operations_file_writes_is_a_gap() {
    let folder = project("operation");
    let report = lineage(&folder, &[]);
    assert_eq!(report["gaps"]["untraced_operation"], 1, "{report:#}");
    assert_eq!(column(&report, "final", "doubled")[0], false);
    let snap = ("acme.shop.snap".into(), "untraced_operation".into());
    assert!(unknown_readers(&folder, "raw.orders.amount", &[]).contains(&snap));

    let transforms = folder.report(Command::Transforms, &["."], &[]);
    let row = json!({"table": "acme.shop.snap", "reason": "not_a_query_model"});
    let unknown = transforms["unknown"].as_array().unwrap();
    assert!(unknown.contains(&row), "{unknown:?}");
}

#[test]
fn a_warehouse_table_says_what_it_could_not_follow() {
    let folder = project("warehouse");
    folder.write(
        "good.sql",
        "create or replace table acme.shop.copy as select id from acme.raw.orders;\n",
    );
    folder.write(
        "call.sql",
        "create or replace table acme.shop.copy as select id from acme.raw.orders;\n\
         call acme.ops.refresh();\n",
    );
    for file in ["good", "call"] {
        folder.write(
            &format!("{file}.yaml"),
            &format!(
                "defaults: {{project: acme, dataset: shop}}\njobs:\n  - job_id: nightly\n    script: {file}.sql\n"
            ),
        );
    }
    let summary = |jobs: &str| {
        let more = ["--jobs", jobs, "--root", "acme.raw.*"];
        let report = folder.report(Command::WarehouseLineage, &[], &more);
        json!([
            report["summary"]["incomplete_rows"],
            report["summary"]["complete"],
            report["summary"]["gaps"]
        ])
    };
    assert_eq!(summary("good.yaml"), json!([0, true, []]));
    // every row is complete, and the call may have written more
    let gap = json!({"asset": "job nightly", "code": "job_call_not_inlined"});
    assert_eq!(summary("call.yaml"), json!([0, false, [gap]]));
}

#[test]
fn a_bad_job_manifest_says_which_entry_and_key() {
    let folder = project("manifest");
    folder.write(
        "jobs.yaml",
        "defaults: {project: acme, dataset: shop}\njobs:\n  - job_id: secret_job\n    scirpt: secret.sql\n",
    );
    for command in [
        &["lineage", "--project", "."][..],
        &["warehouse-lineage"],
        &["impact", ".", "--target", "raw.orders.id"],
    ] {
        let message = folder.refused(&[command, &["--jobs", "jobs.yaml"]].concat());
        for part in ["jobs.yaml", "jobs[1]", "did you mean script?"] {
            assert!(message.contains(part), "{command:?}: {message}");
        }
    }
}

#[test]
fn sql_script_lists_the_tables_of_a_script() {
    let folder = project("script-tables");
    let script = "create temp table t as select id from d.src;\n\
        if x then insert into d.out select id from t join d.other using (id); end if;\n\
        drop table d.old;";
    let plain = folder.report(Command::SqlScript, &[script], &[]);
    assert_eq!(plain.get("tables"), None);
    let report = folder.report(Command::SqlScript, &[script], &["--tables"]);
    assert_eq!(
        report["tables"],
        json!({
            "reads": ["d.other", "d.src"],
            "writes": [
                {"table": "d.out", "kind": "insert", "conditional": true, "sources": ["d.other", "d.src"]},
                {"table": "d.old", "kind": "drop", "conditional": false, "sources": []},
            ],
            "temporary": ["t"],
        })
    );
}

/// The message names the options and never what was given for them.
#[test]
fn a_refused_call_names_the_arguments() {
    let folder = project("arguments");
    for (args, expected) in [
        (
            &["prove", "select secret from secret"][..],
            &["missing required argument", "RIGHT"][..],
        ),
        (
            &["impact", ".", "--target", "secret.a", "--table", "secret"],
            &["conflicting arguments", "--target", "--table"],
        ),
        (
            &["prove", "select 1", "select 2", "--search-rows", "secret"],
            &["--search-rows"],
        ),
    ] {
        let message = folder.refused(args);
        for part in expected {
            assert!(message.contains(part), "{args:?}: {message}");
        }
    }
}

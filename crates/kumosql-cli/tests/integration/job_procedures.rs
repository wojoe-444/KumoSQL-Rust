//! `--procedures` through the binary: a job that only calls a stored procedure is traced through
//! the procedure's body in `lineage`, `impact` and `warehouse-lineage`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Output, Stdio};

use kumosql_cli::Command;
use serde_json::{json, Value};

const REFRESH: &str = "CREATE OR REPLACE PROCEDURE acme.ops.refresh(area_name STRING)\n\
    BEGIN\n\
    CREATE OR REPLACE TABLE acme.ops.daily AS\n\
    SELECT id, amount * 2 AS total FROM acme.raw.orders WHERE area = area_name;\n\
    END;\n";

pub struct Folder(pub PathBuf);

impl Folder {
    /// `rpt` reads `ops.daily`, which only `CALL acme.ops.refresh(...)` in `jobs.json` writes.
    pub fn new(name: &str) -> Folder {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-job-procedures")
            .join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let folder = Folder(dir);
        folder.write(
            "workflow_settings.yaml",
            "defaultProject: acme\ndefaultDataset: shop\n",
        );
        for (schema, table) in [("raw", "orders"), ("ops", "daily")] {
            folder.write(
                &format!("definitions/{table}.sqlx"),
                &format!(
                    "config {{ type: \"declaration\", schema: \"{schema}\", name: \"{table}\" }}\n"
                ),
            );
        }
        folder.write(
            "definitions/rpt.sqlx",
            "config { type: \"table\" }\nselect id, total from ${ref(\"ops\", \"daily\")}\n",
        );
        let job = json!([{"job_id": "nightly", "creation_time": "2026-12-01T08:00:00Z",
            "statement_type": "SCRIPT", "state": "DONE",
            "query": "CALL acme.ops.refresh('EU');"}]);
        folder.write("jobs.json", &job.to_string());
        folder
    }

    pub fn write(&self, name: &str, text: &str) {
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

    /// The document of a call that ends well, checked against the command's schema.
    pub fn report(&self, command: Command, args: &[&str], more: &[&str]) -> Value {
        let out = self.spawn(&[&[command.name()], args, more].concat());
        let document: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|_| panic!("{more:?}: {}", String::from_utf8_lossy(&out.stderr)));
        assert_eq!(out.status.code(), Some(0), "{document:#}");
        let schema: Value = serde_json::from_str(command.json_schema()).unwrap();
        let errors: Vec<String> = jsonschema::validator_for(&schema)
            .unwrap()
            .iter_errors(&document)
            .map(|e| format!("{}: {e}", e.instance_path()))
            .collect();
        assert!(errors.is_empty(), "{errors:#?}\n{document:#}");
        document
    }

    /// What a call that ends well prints.
    pub fn text(&self, args: &[&str]) -> String {
        let out = self.spawn(args);
        assert_eq!(out.status.code(), Some(0), "{args:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    /// The document of a call that ends well.
    pub fn output(&self, args: &[&str]) -> Value {
        let out = self.spawn(args);
        assert_eq!(out.status.code(), Some(0), "{args:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn lineage(&self, more: &[&str]) -> Value {
        let args = ["--project", ".", "--jobs", "jobs.json"];
        self.report(Command::Lineage, &args, more)
    }

    /// The error of a refused call: exit status 2, and no text of the input.
    pub fn refused(&self, args: &[&str]) -> String {
        let out = self.spawn(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let text = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
        assert!(!text.contains("secret"), "{text}");
        text
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The sources of `acme.ops.daily.total` in a `lineage` report.
fn sources_of_total(report: &Value) -> Option<&Value> {
    let rows = report["column_lineage"].as_array().unwrap();
    rows.iter()
        .find(|row| row["node"] == "acme.ops.daily" && row["column"] == "total")
        .map(|row| &row["sources"])
}

#[test]
fn lineage_follows_a_call_into_a_supplied_procedure() {
    let folder = Folder::new("lineage");
    let plain = folder.lineage(&[]);
    assert_eq!(plain["complete"], false);
    assert_eq!(plain["gaps"]["job_call_not_inlined"], 1);
    assert_eq!(sources_of_total(&plain), None);

    let ddl = REFRESH.replace('"', "\"\"");
    let routine = json!({"routine_name": "refresh", "ddl": REFRESH});
    let function = json!({"routine_name": "tax", "routine_type": "FUNCTION",
        "ddl": "CREATE FUNCTION acme.ops.tax(x INT64) AS (x * 2);"});
    for (path, text) in [
        ("procs/nested/refresh.sql", REFRESH.to_string()),
        ("routines.json", json!([function, routine]).to_string()),
        ("routines.jsonl", format!("{function}\n{routine}\n")),
        (
            "routines.csv",
            format!("routine_name,DDL\nrefresh,\"{ddl}\"\n"),
        ),
    ] {
        folder.write(path, &text);
        let given = path.strip_suffix("/nested/refresh.sql").unwrap_or(path);
        let traced = folder.lineage(&["--procedures", given]);
        assert_eq!(traced["complete"], true, "{path}: {traced:#}");
        assert_eq!(traced["gaps"], json!({}), "{path}");
        assert_eq!(
            sources_of_total(&traced),
            Some(&json!([{"node": "acme.raw.orders", "column": "amount"}])),
            "{path}"
        );
    }
}

#[test]
fn the_first_file_that_defines_a_procedure_wins() {
    let folder = Folder::new("order");
    folder.write("new.sql", REFRESH);
    folder.write("old.sql", &REFRESH.replace("amount * 2", "discount"));
    let source = |first: &str, second: &str| {
        let report = folder.lineage(&["--procedures", first, "--procedures", second]);
        sources_of_total(&report).unwrap()[0]["column"].clone()
    };
    assert_eq!(source("new.sql", "old.sql"), "amount");
    assert_eq!(source("old.sql", "new.sql"), "discount");
}

#[test]
fn impact_reaches_the_table_a_procedure_writes() {
    let folder = Folder::new("impact");
    folder.write("refresh.sql", REFRESH);
    let args = [".", "--target", "raw.orders.amount", "--jobs", "jobs.json"];
    let affected = |more: &[&str]| -> Vec<String> {
        let report = folder.report(Command::Impact, &args, more);
        let rows = report["affected"].as_array().unwrap();
        rows.iter()
            .map(|row| row["model"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(affected(&[]), [""; 0]);
    assert_eq!(
        affected(&["--procedures", "refresh.sql"]),
        ["acme.ops.daily", "acme.shop.rpt"]
    );
}

#[test]
fn warehouse_lineage_has_rows_for_the_table_a_procedure_writes() {
    let folder = Folder::new("warehouse");
    folder.write("refresh.sql", REFRESH);
    let args = ["--jobs", "jobs.json", "--root", "acme.raw.*"];
    let plain = folder.report(Command::WarehouseLineage, &args, &[]);
    assert_eq!(plain["columns"], json!([]));

    let traced = folder.report(
        Command::WarehouseLineage,
        &args,
        &["--procedures", "refresh.sql"],
    );
    let rows = traced["columns"].as_array().unwrap();
    let total = rows.iter().find(|row| row["column"] == "total").unwrap();
    assert_eq!(total["table"], "acme.ops.daily");
    assert_eq!(total["writer_job_id"], "nightly");
    assert_eq!(total["complete"], true);
    assert_eq!(total["roots_reached"], json!(["acme.raw.orders"]));
    assert_eq!(total["sources"][0]["column"], "amount");
}

#[test]
fn procedures_that_cannot_be_used_are_refused() {
    let folder = Folder::new("refused");
    folder.write("refresh.sql", REFRESH);
    folder.write("query.sql", "select secret from secret_table");
    folder.write(
        "routines.json",
        r#"[{"routine_name": "secret", "ddl": null}]"#,
    );
    folder.write("notes.json", "secret");
    folder.write("empty/readme.md", "secret");

    // `lineage` takes SQL on the command line, so its argument errors name nothing.
    folder.refused(&["lineage", "--project", ".", "--procedures", "refresh.sql"]);
    let impact = ["impact", ".", "--table", "raw.orders"];
    let alone = folder.refused(&[&impact[..], &["--procedures", "refresh.sql"]].concat());
    assert!(alone.contains("--jobs"), "{alone}");
    let refused = |path: &str| {
        folder.refused(&[
            "warehouse-lineage",
            "--jobs",
            "jobs.json",
            "--procedures",
            path,
        ])
    };
    assert!(refused("query.sql").contains("--procedures query.sql defines no SQL procedure"));
    assert!(
        refused("routines.json").contains("--procedures routines.json defines no SQL procedure")
    );
    assert!(refused("notes.json").contains("--procedures notes.json is not an INFORMATION_SCHEMA"));
    for path in ["empty", "missing.sql"] {
        assert!(refused(path).contains("--procedures"), "{path}");
    }
}

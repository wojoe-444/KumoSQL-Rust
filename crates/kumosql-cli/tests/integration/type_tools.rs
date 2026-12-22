//! `types`, `check` with a schema or a gate, and `snapshot-check`, through the binary.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Output};

use kumosql_cli::Command;
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const SCHEMA: &str = "CREATE TABLE shop.orders (id INT64 NOT NULL, customer_id INT64, status STRING, ts TIMESTAMP) PARTITION BY DATE(ts) OPTIONS (require_partition_filter = TRUE);
CREATE TABLE shop.customers (id INT64 NOT NULL, name STRING, tags ARRAY<STRING>);
";

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Folder {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-type-tools")
            .join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("schema.sql"), SCHEMA).unwrap();
        Folder(dir)
    }

    fn spawn(&self, args: &[&str]) -> Output {
        Process::new(BIN)
            .current_dir(&self.0)
            .args(args)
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
        jsonschema::meta::validate(&schema).unwrap();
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
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn codes(findings: &Value, member: &str) -> Vec<String> {
    findings
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f[member].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn types_names_every_output_column_with_its_type() {
    let folder = Folder::new("types");
    fs::write(
        folder.0.join("functions.sql"),
        "CREATE TEMP FUNCTION cents(x NUMERIC) RETURNS INT64 AS (CAST(x * 100 AS INT64));\n",
    )
    .unwrap();
    let query = "SELECT o.id, tags, COUNT(*) AS n, cents(1) AS c FROM shop.orders AS o JOIN shop.customers AS u ON o.customer_id = u.id GROUP BY 1, 2";
    let document = folder.report(
        Command::Types,
        0,
        &[
            query,
            "--schema",
            "schema.sql",
            "--functions",
            "functions.sql",
        ],
    );
    let columns = document["columns"].as_array().unwrap();
    let types: Vec<(&str, &str)> = columns
        .iter()
        .map(|c| (c["name"].as_str().unwrap(), c["type"].as_str().unwrap()))
        .collect();
    assert_eq!(
        types,
        [
            ("id", "INT64"),
            ("tags", "ARRAY<STRING>"),
            ("n", "INT64"),
            ("c", "INT64")
        ]
    );
    assert_eq!(document["complete"], true);
    assert_eq!(document["findings"], json!([]));
    assert!(document["tables"]
        .as_array()
        .unwrap()
        .iter()
        .all(|t| t["known"] == true));

    // Without declarations a type is not guessed.
    let document = folder.report(Command::Types, 0, &["SELECT id FROM shop.orders"]);
    assert_eq!(document["complete"], false);
    assert_eq!(document["columns"][0]["type"], Value::Null);
    assert_eq!(
        document["tables"],
        json!([{"name": "shop.orders", "known": false}])
    );
}

#[test]
fn types_reports_errors_and_can_fail_on_them() {
    let folder = Folder::new("errors");
    let query = "SELECT no_such_column, status = id AS odd FROM shop.orders";
    let schema = ["--schema", "schema.sql"];
    let document = folder.report(Command::Types, 0, &[&[query], &schema[..]].concat());
    let found = codes(&document["findings"], "code");
    assert!(found.contains(&"unknown_column".into()), "{document:#}");
    assert!(
        found.contains(&"incompatible_operands".into()),
        "{document:#}"
    );
    let document = folder.report(
        Command::Types,
        3,
        &[query, "--schema", "schema.sql", "--fail-on", "findings"],
    );
    assert_eq!(document["gates"][0]["gate"], "findings");
    assert_eq!(document["gates"][0]["passed"], false);

    // A table the schema lacks is a gap, unless the schema is said to be complete.
    let other = "SELECT x FROM shop.missing";
    let document = folder.report(Command::Types, 0, &[&[other], &schema[..]].concat());
    assert_eq!(document["findings"], json!([]));
    assert!(!document["unknown"].as_array().unwrap().is_empty());
    let document = folder.report(
        Command::Types,
        0,
        &[other, "--schema", "schema.sql", "--complete-schema"],
    );
    assert_eq!(codes(&document["findings"], "code"), ["unknown_table"]);
}

#[test]
fn types_can_qualify_the_columns_of_a_query() {
    let folder = Folder::new("qualify");
    let document = folder.report(
        Command::Types,
        0,
        &[
            "SELECT status, name -- kept\nFROM shop.orders AS o JOIN shop.customers AS c ON customer_id = c.id",
            "--schema",
            "schema.sql",
            "--qualify",
        ],
    );
    let qualified = &document["qualified"];
    assert_eq!(qualified["qualified"], 3);
    let sql = qualified["sql"].as_str().unwrap();
    assert!(
        sql.starts_with("SELECT o.status, c.name -- kept\n") && sql.contains("ON o.customer_id"),
        "{sql}"
    );
}

#[test]
fn check_reads_the_schema_for_partitions_nulls_and_types() {
    let folder = Folder::new("check");
    let query = "SELECT id FROM shop.orders WHERE CAST(DATE(ts) AS STRING) = '2025-01-01' AND id NOT IN (SELECT customer_id FROM shop.orders WHERE DATE(ts) = '2025-01-01')";
    let plain = folder.report(Command::Check, 0, &[query]);
    assert!(plain.get("types").is_none() && plain.get("gates").is_none());
    assert!(!plain.to_string().contains("partition_filter_required"));

    let document = folder.report(Command::Check, 0, &[query, "--schema", "schema.sql"]);
    let found = codes(&document["findings"], "check");
    assert!(
        found.iter().any(|c| c.starts_with("partition_")),
        "{document:#}"
    );
    assert!(found.contains(&"not_in_null".into()), "{document:#}");
    assert_eq!(document["types"]["columns"][0]["type"], "INT64");

    let document = folder.report(
        Command::Check,
        3,
        &[query, "--schema", "schema.sql", "--fail-on", "findings"],
    );
    assert_eq!(document["gates"][0]["passed"], false);
    let document = folder.report(
        Command::Check,
        3,
        &["SELECT id FROM t LIMIT 5", "--fail-on", "ties"],
    );
    assert_eq!(document["gates"][0]["gate"], "ties");
    let clean = folder.report(
        Command::Check,
        0,
        &[
            "SELECT id FROM t",
            "--fail-on",
            "ties",
            "--fail-on",
            "findings",
        ],
    );
    assert!(clean["gates"]
        .as_array()
        .unwrap()
        .iter()
        .all(|g| g["passed"] == true));
}

#[test]
fn check_explains_a_reserved_word_that_stops_the_parser() {
    let folder = Folder::new("reserved");
    let document = folder.report(Command::Check, 0, &["SELECT id AS order FROM t"]);
    assert_eq!(codes(&document["findings"], "check"), ["reserved_alias"]);
    assert!(document["ties"]["unsupported"].is_string());
    folder.refused(&["check", "SELECT secret FROM"]);
}

#[test]
fn snapshot_check_describes_an_export_and_its_age() {
    let folder = Folder::new("snapshot");
    fs::write(
        folder.0.join("columns.csv"),
        "table_schema,table_name,column_name,data_type,is_nullable,is_partitioning_column,exported_at\n\
         shop,orders,id,INT64,NO,NO,2020-01-01T00:00:00Z\n\
         shop,orders,day,DATE,YES,YES,2020-01-01T00:00:00Z\n\
         shop,orders,odd,NOT A TYPE,YES,NO,2020-01-01T00:00:00Z\n\
         shop,,lost,INT64,YES,NO,2020-01-01T00:00:00Z\n",
    )
    .unwrap();
    let document = folder.report(Command::SnapshotCheck, 0, &["columns.csv"]);
    assert_eq!(document["file"], "columns.csv");
    assert_eq!(document["tables"], 1);
    assert_eq!(document["columns"], 3);
    assert_eq!(document["skipped_rows"], 1);
    assert_eq!(document["partitioned_tables"], 1);
    assert_eq!(document["has_clustering"], false);
    assert_eq!(
        document["unread_types"],
        json!([{"table": "shop.orders", "column": "odd", "data_type": "NOT A TYPE"}])
    );
    assert_eq!(document["age"]["source"], "exported");

    let document = folder.report(
        Command::SnapshotCheck,
        3,
        &["columns.csv", "--max-age-days", "30"],
    );
    assert_eq!(document["gates"][0]["gate"], "stale");
    let document = folder.report(
        Command::SnapshotCheck,
        0,
        &["columns.csv", "--max-age-days", "100000"],
    );
    assert_eq!(document["gates"][0]["passed"], true);
}

#[test]
fn bad_files_are_named_without_their_text() {
    let folder = Folder::new("bad");
    fs::write(folder.0.join("odd.csv"), "secret_header,other\n1,2\n").unwrap();
    fs::write(folder.0.join("odd.sql"), "SELECT secret FROM t;\n").unwrap();
    let text = folder.refused(&["snapshot-check", "odd.csv"]);
    assert!(text.contains("odd.csv"), "{text}");
    let text = folder.refused(&["types", "SELECT 1", "--functions", "odd.sql"]);
    assert!(text.contains("odd.sql"), "{text}");
    let text = folder.refused(&["types", "SELECT 1", "--complete-schema"]);
    assert!(text.contains("--schema"), "{text}");
    folder.refused(&["types", "SELECT secret FROM"]);
    folder.refused(&["check", "SELECT 1", "--schema", "nowhere.sql"]);
}

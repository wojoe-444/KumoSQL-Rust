//! `kumosql format` and `kumosql fix` on SQLX files and folders: flags, exit status, schema.

use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use kumosql_cli::Command;
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

struct Dir(PathBuf);

impl Dir {
    fn new(label: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("kumosql-format-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join("definitions")).unwrap();
        std::fs::write(
            dir.join("definitions/orders.sqlx"),
            "config { type: \"view\" }\nselect  o.id,o.amount from ${ref(\"orders\")} o join ${ref(\"customers\")} c on o.customer_id=c.id\n",
        )
        .unwrap();
        std::fs::write(dir.join(".sqlfluff"), "[sqlfluff]\ndialect = bigquery\n").unwrap();
        Dir(dir)
    }

    fn run(&self, args: &[&str]) -> (Value, String, Option<i32>) {
        let out = Process::new(BIN)
            .args(args)
            .current_dir(&self.0)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let stdout = String::from_utf8(out.stdout).unwrap();
        let doc = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"));
        (
            doc,
            String::from_utf8(out.stderr).unwrap(),
            out.status.code(),
        )
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.0.join(name)).unwrap()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn valid(command: Command, doc: &Value) {
    let schema: Value = serde_json::from_str(command.json_schema()).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    if !validator.is_valid(doc) {
        let errors: Vec<String> = validator.iter_errors(doc).map(|e| e.to_string()).collect();
        panic!("{}: {}\n{doc:#}", command.name(), errors.join("\n"));
    }
}

#[test]
fn format_on_a_folder_prints_a_diff_checks_and_writes() {
    let dir = Dir::new("format");
    let source = dir.read("definitions/orders.sqlx");

    let (doc, stderr, code) = dir.run(&["format", "definitions"]);
    valid(Command::Format, &doc);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(doc["mode"], "diff");
    assert_eq!(doc["changed"], true);
    // SQLFluff's default capitalisation is "consistent": the lowercase source stays lowercase.
    assert!(doc["diff"].as_str().unwrap().contains("+select"));
    assert_eq!(dir.read("definitions/orders.sqlx"), source);

    let (doc, stderr, code) = dir.run(&["format", "definitions", "--check"]);
    valid(Command::Format, &doc);
    assert_eq!(code, Some(1));
    assert_eq!(stderr.trim(), "kumosql: 1 file(s) would change");
    assert_eq!(dir.read("definitions/orders.sqlx"), source);

    let (doc, _, code) = dir.run(&["format", "--path", "definitions", "--write"]);
    valid(Command::Format, &doc);
    assert_eq!(code, Some(0));
    assert_eq!(doc["written"], 1);
    let written = dir.read("definitions/orders.sqlx");
    assert!(written.starts_with("config { type: \"view\" }\n"));
    assert!(written.contains("${ref(\"orders\")}") && written.contains("${ref(\"customers\")}"));

    let (doc, _, code) = dir.run(&["format", "definitions", "--check"]);
    valid(Command::Format, &doc);
    assert_eq!(code, Some(0));
    assert_eq!(doc["changed"], false);
}

#[test]
fn fix_on_a_file_and_the_flag_rules() {
    let dir = Dir::new("fix");
    let (doc, _, code) = dir.run(&[
        "fix",
        "definitions/orders.sqlx",
        "--rule",
        "AM05",
        "--write",
    ]);
    valid(Command::Fix, &doc);
    assert_eq!(code, Some(0));
    assert_eq!(doc["files"][0]["applied"][0], "AM05");
    assert!(dir
        .read("definitions/orders.sqlx")
        .to_lowercase()
        .contains("inner join"));

    // The flags need a path, and --write cannot be combined with --check.
    for args in [
        vec!["format", "select 1", "--write"],
        vec!["format", "definitions", "--write", "--check"],
    ] {
        let (_, _, code) = dir.run(&args);
        assert_eq!(code, Some(2), "{args:?}");
    }
    // Text input keeps its old document.
    let (doc, _, code) = dir.run(&["format", "select 1"]);
    valid(Command::Format, &doc);
    assert_eq!((code, doc["sql"].is_string()), (Some(0), true));
    assert!(Path::new(BIN).exists());
}

//! `kumosql report-map` through the binary, offline, on the synthetic report-map fixture: the
//! compiled draft, the comparison query and the refusals. `project_reports` covers the mapping.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use kumosql_cli::Command;
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");
const REPORTS: [&str; 4] = [
    "daily_sales",
    "web_traffic",
    "cash_movements",
    "regional_orders",
];

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../kumosql-analysis/tests/fixtures/report_map")
}

/// Run `report-map` in `cwd`: standard output, standard error and the exit code.
fn run(cwd: &Path, args: &[&str]) -> (String, String, Option<i32>) {
    let out = Process::new(BIN)
        .arg("report-map")
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
        .expect("kumosql binary runs");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

/// The document of a run that must succeed, checked against the published schema.
fn document(cwd: &Path, args: &[&str]) -> Value {
    let (out, err, code) = run(cwd, args);
    assert_eq!(code, Some(0), "{args:?}: {err}");
    let doc: Value = serde_json::from_str(&out).expect("JSON output");
    assert_eq!(doc["schema"], "kumosql/report-map/v1", "{doc}");
    assert_eq!(doc["executed"], false, "{doc}");
    let schema: Value = serde_json::from_str(Command::ReportMap.json_schema()).unwrap();
    let errors: Vec<String> = jsonschema::validator_for(&schema)
        .unwrap()
        .iter_errors(&doc)
        .map(|e| format!("{}: {e}", e.instance_path()))
        .collect();
    assert!(errors.is_empty(), "{args:?}: {errors:?}\n{doc:#}");
    doc
}

#[test]
fn every_fixture_report_gets_a_draft_that_compiles_and_a_read_only_comparison() {
    let dir = fixture();
    for report in REPORTS {
        let doc = document(
            &dir,
            &[
                ".",
                "--report",
                report,
                "--models",
                "malloy",
                "--schema",
                "schema.json",
                "--no-config",
            ],
        );
        assert_eq!(doc["draft"]["compiles"], true, "{report}: {doc:#}");
        let draft = doc["draft_malloy"].as_str().unwrap();
        assert!(draft.contains("import \""), "{report}: {draft}");
        let sql = doc["reconciliation"]["sql"]
            .as_str()
            .unwrap_or_else(|| panic!("{report}: no comparison query: {doc:#}"));
        kumosql_sql::validation::validate_generated_readonly_query(sql)
            .unwrap_or_else(|e| panic!("{report}: {e}\n{sql}"));
        // every column that is not proven says how to settle it
        for column in doc["columns"].as_array().unwrap() {
            if column["label"] != "proven" {
                assert!(column["check"].is_string(), "{report}: {column}");
            }
        }
        assert!(
            !doc["next_steps"].as_array().unwrap().is_empty(),
            "{report}"
        );
    }
}

#[test]
fn without_a_schema_the_comparison_names_the_missing_input() {
    let doc = document(
        &fixture(),
        &[
            ".",
            "--report",
            "daily_sales",
            "--models",
            "malloy",
            "--no-config",
        ],
    );
    let reconciliation = &doc["reconciliation"];
    assert!(reconciliation["sql"].is_null(), "{doc:#}");
    assert!(reconciliation["reason"].is_string(), "{doc:#}");
    assert!(
        reconciliation["missing_input"]
            .as_str()
            .unwrap()
            .contains("--schema"),
        "{doc:#}"
    );
    assert!(
        reconciliation["command"]
            .as_str()
            .unwrap()
            .starts_with("kumosql report-map "),
        "{doc:#}"
    );
}

#[test]
fn kumosql_yaml_gives_the_models_folder_and_the_schema() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-report-map")
        .join(format!("config-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    for folder in ["definitions", "malloy"] {
        fs::create_dir_all(dir.join(folder)).unwrap();
        for entry in fs::read_dir(fixture().join(folder)).unwrap() {
            let path = entry.unwrap().path();
            fs::copy(&path, dir.join(folder).join(path.file_name().unwrap())).unwrap();
        }
    }
    fs::copy(fixture().join("schema.json"), dir.join("schema.json")).unwrap();
    fs::write(
        dir.join("kumosql.yaml"),
        "semantic:\n  models: malloy\nschema: schema.json\n",
    )
    .unwrap();
    let doc = document(&dir, &[".", "--report", "web_traffic"]);
    assert_eq!(doc["draft"]["compiles"], true, "{doc:#}");
    assert!(doc["reconciliation"]["sql"].is_string(), "{doc:#}");
}

#[test]
fn wrong_arguments_are_refused_with_a_plain_message() {
    let dir = fixture();
    for (args, kind, message) in [
        (
            vec![".", "--report", "nothing", "--models", "malloy"],
            "bad_arguments",
            "not a model of the project",
        ),
        (
            vec![".", "--report", "daily_sales", "--models", "no_such_folder"],
            "not_found",
            "models folder",
        ),
        (
            vec![".", "--report", "daily_sales"],
            "bad_arguments",
            "--models",
        ),
        (
            vec![".", "--report", "daily_sales", "--models", "definitions"],
            "bad_input",
            "holds no source",
        ),
        (
            vec![
                ".",
                "--report",
                "daily_sales",
                "--models",
                "malloy",
                "--top",
                "0",
            ],
            "bad_arguments",
            "--top",
        ),
    ] {
        let mut args = args;
        args.push("--no-config");
        let (out, err, code) = run(&dir, &args);
        assert_eq!(code, Some(2), "{args:?}: {out}{err}");
        let said = format!("{out}{err}");
        assert!(said.contains(kind), "{args:?}: {said}");
        assert!(said.contains(message), "{args:?}: {said}");
    }
}

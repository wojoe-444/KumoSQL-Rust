//! `--min-coverage` of `overlap` and `rollups`, the typed skip reasons of `view-candidates`, and
//! the static advice of `advisor`: the binary, its JSON schemas and `kumosql_api` agree.

use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use kumosql_cli::{run, Command, FloatArg, Request};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/parity_analysis")
}

fn cli(args: &[&str]) -> (String, i32) {
    let out = Process::new(BIN)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("the kumosql binary runs");
    (
        String::from_utf8(out.stdout).expect("UTF-8 stdout"),
        out.status.code().expect("exited"),
    )
}

fn valid(command: Command, stdout: &str) -> Value {
    let document: Value = serde_json::from_str(stdout).unwrap();
    let schema: Value = serde_json::from_str(command.json_schema()).unwrap();
    let errors: Vec<String> = jsonschema::validator_for(&schema)
        .unwrap()
        .iter_errors(&document)
        .map(|e| e.to_string())
        .collect();
    assert!(
        errors.is_empty(),
        "{}: {errors:?}\n{stdout}",
        command.name()
    );
    document
}

#[test]
fn overlap_and_rollups_take_a_minimum_coverage() {
    let project = fixtures().join("project");
    let project = project.to_string_lossy().into_owned();
    let schema = fixtures().join("schema.json");
    let schema = schema.to_string_lossy().into_owned();
    for (name, command) in [("overlap", Command::Overlap), ("rollups", Command::Rollups)] {
        let args = [
            name,
            &project,
            "--model",
            "sales_daily",
            "--min-coverage",
            "0.5",
            "--schema",
            &schema,
        ];
        let (stdout, code) = cli(&args);
        assert_eq!(code, 0, "{stdout}");
        valid(command, &stdout);
        let (again, _) = cli(&args);
        assert_eq!(stdout, again, "{name}: output is deterministic");

        for bad in ["1.5", "-0.1"] {
            let (stdout, code) = cli(&[
                name,
                &project,
                "--model",
                "sales_daily",
                "--min-coverage",
                bad,
                "--schema",
                &schema,
            ]);
            assert_eq!(code, 2, "{name} {bad}: {stdout}");
            let document: Value = serde_json::from_str(&stdout).unwrap();
            assert_eq!(document["schema"], "kumosql/error/v1");
        }
    }
    let direct = run(
        &Request::Overlap {
            project_dir: PathBuf::from(&project),
            compiled: None,
            model: Some("sales_daily".into()),
            sql: None,
            assume_grain: Vec::new(),
            min_coverage: Some(FloatArg::from_f64(0.5).unwrap()),
            scope: Default::default(),
            schema: Some(PathBuf::from(&schema)),
        },
        false,
    );
    let (stdout, _) = cli(&[
        "overlap",
        &project,
        "--model",
        "sales_daily",
        "--min-coverage",
        "0.5",
        "--schema",
        &schema,
    ]);
    assert_eq!(direct.stdout, stdout, "the binary and kumosql_api agree");
}

#[test]
fn view_candidates_count_what_it_could_not_read() {
    let workload = fixtures().join("workload.json");
    let workload = workload.to_string_lossy().into_owned();
    let (stdout, code) = cli(&[
        "view-candidates",
        "--workload",
        &workload,
        "--min-support",
        "2",
    ]);
    assert_eq!(code, 0, "{stdout}");
    let document = valid(Command::ViewCandidates, &stdout);
    assert_eq!(document["queries"], 2);
    assert!(document["skip_reasons"].as_array().unwrap().is_empty());
    assert!(document["skipped_by_code"].as_object().unwrap().is_empty());
}

#[test]
fn the_advisor_has_static_advice_without_job_history() {
    let project = fixtures().join("project");
    let project = project.to_string_lossy().into_owned();
    let schema = fixtures().join("schema.json");
    let schema = schema.to_string_lossy().into_owned();
    let (stdout, code) = cli(&["advisor", &project, "--schema", &schema]);
    assert_eq!(code, 0, "{stdout}");
    let document = valid(Command::Advisor, &stdout);
    assert_eq!(document["jobs_loaded"], 0);
    assert_eq!(document["static_advice"]["basis"], "static");
    for item in document["static_advice"]["items"].as_array().unwrap() {
        assert_eq!(item["evidence"]["basis"], "static");
    }
}

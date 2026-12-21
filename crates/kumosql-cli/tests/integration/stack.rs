//! `kumosql verify`, `kumosql apply-plan` and `reduce --exclude-move / --pin`: documents validate
//! against their schemas, hand edits get a verdict per output, nothing is written without
//! `--write`, and a plan whose steps are each fine can still fail the final proof.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use kumosql_cli::{Command, INPUT_FORMATS, PLAN_REQUEST_SCHEMA};
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const FILES: [(&str, &str); 6] = [
    (
        "workflow_settings.yaml",
        "defaultProject: shop\ndefaultDataset: reporting\n",
    ),
    (
        "definitions/orders.sqlx",
        "config { type: \"declaration\", database: \"shop\", schema: \"raw\", name: \"orders\" }\n",
    ),
    (
        "definitions/stg_orders.sqlx",
        "config { type: \"view\" }\nSELECT id, amount, status FROM ${ref(\"orders\")} WHERE status = 'paid'\n",
    ),
    (
        "definitions/mart_totals.sqlx",
        "config { type: \"table\" }\nWITH base AS (\n  SELECT id, amount FROM ${ref(\"stg_orders\")} WHERE amount > 0\n)\nSELECT id, amount FROM base\n",
    ),
    (
        "definitions/mart_large.sqlx",
        "config { type: \"table\" }\nWITH base AS (\n  SELECT id, amount FROM ${ref(\"stg_orders\")} WHERE amount > 0\n)\nSELECT id FROM base WHERE amount > 10\n",
    ),
    (
        "definitions/unused_report.sqlx",
        "config { type: \"view\" }\nSELECT id FROM ${ref(\"orders\")}\n",
    ),
];

fn project(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-stack-tests")
        .join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    for (path, text) in FILES {
        let target = dir.join(path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, text).unwrap();
    }
    dir
}

fn cli(args: &[&str], stdin: Option<&str>) -> (Value, String, Option<i32>) {
    let mut child = Process::new(BIN)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        let mut input = child.stdin.take().unwrap();
        if let Some(text) = stdin {
            input.write_all(text.as_bytes()).unwrap();
        }
    }
    let out = child.wait_with_output().unwrap();
    (
        serde_json::from_slice(&out.stdout).unwrap_or(Value::Null),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

fn validate(command: Command, doc: &Value) {
    assert_eq!(doc["schema"], command.schema_id());
    let schema: Value = serde_json::from_str(command.json_schema()).unwrap();
    jsonschema::meta::validate(&schema).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let errors: Vec<String> = validator
        .iter_errors(doc)
        .map(|e| format!("{e} at {}", e.instance_path()))
        .collect();
    assert!(errors.is_empty(), "{}\n{doc:#}", errors.join("\n"));
}

fn verdicts(doc: &Value) -> Vec<(String, String)> {
    doc["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| {
            (
                o["model"].as_str().unwrap().to_string(),
                o["label"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

fn read(dir: &Path, path: &str) -> String {
    fs::read_to_string(dir.join(path)).unwrap()
}

const EDITED_LARGE: &str = "config { type: \"table\" }\nWITH base AS (\n  SELECT id, amount FROM ${ref(\"stg_orders\")} WHERE amount > 0\n)\nSELECT id FROM base WHERE amount > 11\n";

#[test]
fn verify_gives_a_verdict_per_output_for_a_hand_edited_copy_and_writes_nothing() {
    let base = project("verify-base");
    let head = project("verify-head");
    fs::write(head.join("definitions/mart_large.sqlx"), EDITED_LARGE).unwrap();
    let before = read(&head, "definitions/mart_large.sqlx");
    let (doc, err, code) = cli(
        &[
            "verify",
            "--base",
            base.to_str().unwrap(),
            "--head",
            head.to_str().unwrap(),
            "--keep",
            "mart_totals",
            "--keep",
            "mart_large",
        ],
        None,
    );
    assert_eq!(code, Some(0), "{err}\n{doc}");
    validate(Command::Verify, &doc);
    assert_eq!(doc["verdict"], "unknown");
    assert_eq!(doc["verified"], false);
    let by_model: std::collections::BTreeMap<_, _> = verdicts(&doc).into_iter().collect();
    assert_eq!(by_model["shop.reporting.mart_large"], "unknown");
    assert_eq!(by_model["shop.reporting.mart_totals"], "unchanged");
    assert_eq!(doc["changed_files"], json!(["definitions/mart_large.sqlx"]));
    assert_eq!(doc["base"]["kind"], "folder");
    // read only
    assert_eq!(read(&head, "definitions/mart_large.sqlx"), before);
    // the same project proves
    let (doc, _, _) = cli(
        &[
            "verify",
            "--base",
            base.to_str().unwrap(),
            "--head",
            base.to_str().unwrap(),
            "--keep",
            "mart_large",
        ],
        None,
    );
    validate(Command::Verify, &doc);
    assert_eq!(doc["verified"], true);
}

#[test]
fn verify_needs_a_keep_and_names_a_bad_input_without_echoing_sql() {
    let base = project("verify-args");
    let (_, _, code) = cli(
        &[
            "verify",
            "--base",
            base.to_str().unwrap(),
            "--head",
            base.to_str().unwrap(),
        ],
        None,
    );
    assert_eq!(code, Some(2));
    let (doc, _, code) = cli(
        &[
            "verify",
            "--base",
            base.to_str().unwrap(),
            "--head",
            base.to_str().unwrap(),
            "--keep",
            "no_such_output",
        ],
        None,
    );
    assert_eq!(code, Some(2));
    assert_eq!(doc["schema"], "kumosql/error/v1");
}

#[test]
fn verify_apply_plan_and_plan_refactor_accept_usage_and_protected_keep_roots_without_keep() {
    let dir = project("keep-roots");
    let usage = dir.join("usage.csv");
    fs::write(&usage, "table_name,query_count\nreporting.mart_totals,5\n").unwrap();
    let plan = json!({
        "schema": "kumosql/plan/v1",
        "steps": [{ "op": "reduce", "rewrite": false }]
    })
    .to_string();

    for flag in [
        vec!["--usage", usage.to_str().unwrap()],
        vec!["--protect-schema", "reporting"],
        vec!["--protect-name", "mart_*"],
    ] {
        // verify
        let mut args = vec![
            "verify",
            "--base",
            dir.to_str().unwrap(),
            "--head",
            dir.to_str().unwrap(),
        ];
        args.extend(flag.iter().copied());
        let (doc, err, code) = cli(&args, None);
        assert_eq!(code, Some(0), "verify {flag:?}: {err} {doc}");
        assert!(doc["verified"].as_bool().unwrap(), "verify {flag:?}: {doc}");
        let kept: Vec<&str> = doc["keep"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(
            kept.iter().any(|k| k.contains("mart_totals")),
            "verify {flag:?}: {kept:?}"
        );

        // apply-plan (no plan.keep and no --keep)
        let mut args = vec!["apply-plan", dir.to_str().unwrap(), "--plan", "-"];
        args.extend(flag.iter().copied());
        let (doc, err, code) = cli(&args, Some(&plan));
        assert_eq!(code, Some(0), "apply-plan {flag:?}: {err} {doc}");
        assert!(
            doc["verified"].as_bool().unwrap(),
            "apply-plan {flag:?}: {doc}"
        );
        let kept: Vec<&str> = doc["keep"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(
            kept.iter().any(|k| k.contains("mart_totals")),
            "apply-plan {flag:?}: {kept:?}"
        );

        // plan-refactor
        let mut args = vec!["plan-refactor", dir.to_str().unwrap()];
        args.extend(flag.iter().copied());
        let (doc, err, code) = cli(&args, None);
        assert_eq!(code, Some(0), "plan-refactor {flag:?}: {err} {doc}");
        assert!(
            doc["verified"].as_bool().unwrap(),
            "plan-refactor {flag:?}: {doc}"
        );
        let kept: Vec<&str> = doc["keep"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(
            kept.iter().any(|k| k.contains("mart_totals")),
            "plan-refactor {flag:?}: {kept:?}"
        );
    }

    // Config equivalents (kumosql.yaml `usage` and `protected`) also satisfy the requirement.
    let cfg_usage = dir.join("kumosql_usage.yaml");
    fs::write(&cfg_usage, "usage:\n  - usage.csv\n").unwrap();
    let cfg_protected = dir.join("kumosql_protected.yaml");
    fs::write(
        &cfg_protected,
        "protected:\n  schemas: [reporting]\n  names: ['mart_*']\n",
    )
    .unwrap();
    for cfg in [&cfg_usage, &cfg_protected] {
        let (doc, err, code) = cli(
            &[
                "--config",
                cfg.to_str().unwrap(),
                "verify",
                "--base",
                dir.to_str().unwrap(),
                "--head",
                dir.to_str().unwrap(),
            ],
            None,
        );
        assert_eq!(code, Some(0), "verify config {cfg:?}: {err} {doc}");
        assert!(doc["verified"].as_bool().unwrap(), "{doc}");

        let (doc, err, code) = cli(
            &[
                "--config",
                cfg.to_str().unwrap(),
                "apply-plan",
                dir.to_str().unwrap(),
                "--plan",
                "-",
            ],
            Some(&plan),
        );
        assert_eq!(code, Some(0), "apply-plan config {cfg:?}: {err} {doc}");
        assert!(doc["verified"].as_bool().unwrap(), "{doc}");

        let (doc, err, code) = cli(
            &[
                "--config",
                cfg.to_str().unwrap(),
                "plan-refactor",
                dir.to_str().unwrap(),
            ],
            None,
        );
        assert_eq!(code, Some(0), "plan-refactor config {cfg:?}: {err} {doc}");
        assert!(doc["verified"].as_bool().unwrap(), "{doc}");
    }
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Process::new("git")
        .args([
            "-c",
            "user.name=Test Author",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.autocrlf=false",
        ])
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[test]
fn verify_reads_git_revisions_read_only() {
    let dir = project("verify-git");
    if git(&dir, &["init", "-q"]).is_none() {
        return;
    }
    git(&dir, &["add", "-A"]).unwrap();
    git(&dir, &["commit", "-q", "-m", "base"]).unwrap();
    git(&dir, &["tag", "v1"]).unwrap();
    fs::write(dir.join("definitions/mart_large.sqlx"), EDITED_LARGE).unwrap();
    git(&dir, &["commit", "-q", "-am", "edit"]).unwrap();
    git(&dir, &["tag", "v2"]).unwrap();
    let head_commit = git(&dir, &["rev-parse", "v2"]).unwrap();
    let (doc, err, code) = cli_in(
        &dir,
        &[
            "verify",
            "--base",
            "v1",
            "--head",
            "v2",
            "--keep",
            "mart_large",
        ],
    );
    assert_eq!(code, Some(0), "{err}\n{doc}");
    validate(Command::Verify, &doc);
    assert_eq!(doc["base"]["kind"], "git");
    assert_eq!(doc["head"]["commit"], head_commit.as_str());
    assert_eq!(doc["head"]["working_tree_ignored"], true);
    assert_eq!(doc["verdict"], "unknown");
    // a revision against the (unedited) working tree of the project: the folder is the head
    let (doc, _, _) = cli_in(
        &dir,
        &[
            "verify",
            "--base",
            "v1",
            "--head",
            ".",
            "--keep",
            "mart_totals",
        ],
    );
    validate(Command::Verify, &doc);
    assert_eq!(doc["head"]["kind"], "folder");
    assert_eq!(doc["verified"], true);
}

fn cli_in(dir: &Path, args: &[&str]) -> (Value, String, Option<i32>) {
    let out = Process::new(BIN)
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (
        serde_json::from_slice(&out.stdout).unwrap_or(Value::Null),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

const PLAN: &str = r#"{
  "schema": "kumosql/plan/v1",
  "keep": ["mart_totals", "mart_large"],
  "steps": [
    {"op": "reduce", "rewrite": false},
    {"op": "extract_shared_model", "group": "all", "min_nodes": 3}
  ]
}"#;

#[test]
fn apply_plan_proves_the_final_state_and_writes_only_with_write() {
    let dir = project("plan");
    let plan = dir.join("plan.json");
    fs::write(&plan, PLAN).unwrap();
    let args = [
        "apply-plan",
        dir.to_str().unwrap(),
        "--plan",
        plan.to_str().unwrap(),
    ];
    let (doc, err, code) = cli(&args, None);
    assert_eq!(code, Some(0), "{err}\n{doc}");
    validate(Command::ApplyPlan, &doc);
    assert_eq!(doc["applied"], false);
    assert_ne!(doc["verdict"], "unknown", "{doc:#}");
    assert_eq!(doc["steps"].as_array().unwrap().len(), 2);
    assert_eq!(doc["steps"][1]["op"], "extract_shared_model");
    let kept: Vec<_> = doc["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| o["role"] == "kept")
        .collect();
    assert_eq!(kept.len(), 2);
    // nothing was written
    assert!(dir.join("definitions/unused_report.sqlx").exists());
    // the plan from stdin gives the same document
    let (again, _, _) = cli(
        &["apply-plan", dir.to_str().unwrap(), "--plan", "-"],
        Some(PLAN),
    );
    assert_eq!(again, doc);
    // with --write the proven final state is written
    let mut write_args = args.to_vec();
    write_args.push("--write");
    let (written, err, code) = cli(&write_args, None);
    assert_eq!(code, Some(0), "{err}\n{written}");
    validate(Command::ApplyPlan, &written);
    assert_eq!(written["applied"], true);
    assert!(!dir.join("definitions/unused_report.sqlx").exists());
}

#[test]
fn apply_plan_does_not_write_a_state_that_is_not_proved() {
    let dir = project("plan-negative");
    let plan = dir.join("plan.json");
    let edited = EDITED_LARGE;
    fs::write(
        &plan,
        json!({
            "keep": ["mart_totals", "mart_large"],
            "steps": [
                {"op": "reduce", "rewrite": false},
                {"op": "edit", "files": {"definitions/mart_large.sqlx": edited}},
                {"op": "extract_shared_model", "group": "all", "min_nodes": 3}
            ]
        })
        .to_string(),
    )
    .unwrap();
    let (doc, err, code) = cli(
        &[
            "apply-plan",
            dir.to_str().unwrap(),
            "--plan",
            plan.to_str().unwrap(),
            "--write",
        ],
        None,
    );
    assert_eq!(code, Some(0), "{err}\n{doc}");
    validate(Command::ApplyPlan, &doc);
    assert_eq!(doc["verdict"], "unknown");
    assert_eq!(doc["applied"], false);
    assert!(!doc["notes"].as_array().unwrap().is_empty());
    assert!(dir.join("definitions/unused_report.sqlx").exists());
    assert_eq!(read(&dir, "definitions/mart_large.sqlx"), FILES[4].1);
    // the steps each look fine on their own
    assert_ne!(doc["steps"][0]["step_verdict"], "unknown");
    assert_ne!(doc["steps"][2]["step_verdict"], "unknown");
}

#[test]
fn a_malformed_plan_is_refused_with_a_bad_input_error() {
    let dir = project("plan-bad");
    let (doc, _, code) = cli(
        &[
            "apply-plan",
            dir.to_str().unwrap(),
            "--plan",
            "-",
            "--keep",
            "mart_large",
        ],
        Some(r#"{"steps": [{"op": "reduce", "surprise": true}]}"#),
    );
    assert_eq!(code, Some(2));
    assert_eq!(doc["schema"], "kumosql/error/v1");
}

#[test]
fn reduce_excludes_a_move_by_id_and_pins_an_action() {
    let dir = project("reduce-flags");
    let (first, err, code) = cli(
        &[
            "reduce",
            dir.to_str().unwrap(),
            "--keep",
            "mart_totals",
            "--keep",
            "mart_large",
        ],
        None,
    );
    assert_eq!(code, Some(0), "{err}");
    validate(Command::Reduce, &first);
    let id = first["move_details"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(
        first["move_details"][0]["move"].as_str().unwrap(),
        first["moves"][0].as_str().unwrap()
    );
    let (second, err, code) = cli(
        &[
            "reduce",
            dir.to_str().unwrap(),
            "--keep",
            "mart_totals",
            "--keep",
            "mart_large",
            "--exclude-move",
            &id,
        ],
        None,
    );
    assert_eq!(code, Some(0), "{err}");
    validate(Command::Reduce, &second);
    assert_eq!(second["verified"], true);
    assert_eq!(second["excluded_moves"][0]["status"], "excluded");
    assert!(second["move_details"]
        .as_array()
        .unwrap()
        .iter()
        .all(|m| m["id"] != id.as_str()));
    let (pinned, err, code) = cli(
        &[
            "reduce",
            dir.to_str().unwrap(),
            "--keep",
            "mart_totals",
            "--pin",
            "stg_orders",
        ],
        None,
    );
    assert_eq!(code, Some(0), "{err}");
    validate(Command::Reduce, &pinned);
    assert_eq!(pinned["pinned"], json!(["shop.reporting.stg_orders"]));
    assert!(!pinned["removed"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["model"] == "shop.reporting.stg_orders"));
}

#[test]
fn the_plan_format_is_a_registered_input_and_its_schema_is_printed_with_apply_plan() {
    assert!(INPUT_FORMATS.iter().any(|f| f.id == "reduction-plan"));
    let (schema, _, code) = cli(&["schema", "apply-plan"], None);
    assert_eq!(code, Some(0));
    let standalone: Value = serde_json::from_str(PLAN_REQUEST_SCHEMA).unwrap();
    // `$defs.plan` is the standalone plan schema with its references pointed into it
    let mut expected = standalone.clone();
    let object = expected.as_object_mut().unwrap();
    object.remove("$schema");
    object.remove("$id");
    let text = expected
        .to_string()
        .replace("\"#/$defs/", "\"#/$defs/plan/$defs/");
    assert_eq!(
        schema["$defs"]["plan"],
        serde_json::from_str::<Value>(&text).unwrap()
    );
    // the example plan validates against the standalone schema; a bad one does not
    let validator = jsonschema::validator_for(&standalone).unwrap();
    assert!(validator.is_valid(&serde_json::from_str::<Value>(PLAN).unwrap()));
    assert!(!validator.is_valid(&json!({"steps": [{"op": "reduce", "extra": 1}]})));
    assert!(!validator.is_valid(&json!({"steps": []})));
    assert!(!validator.is_valid(&json!({"steps": [{"op": "edit", "files": {}}]})));
    // and the capabilities document lists both commands and the format
    let (caps, _, _) = cli(&["capabilities"], None);
    let names: Vec<&str> = caps["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"verify") && names.contains(&"apply-plan"));
}

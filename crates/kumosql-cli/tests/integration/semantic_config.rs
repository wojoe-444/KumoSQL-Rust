//! The `semantic:` key of kumosql.yaml feeds `malloy`, `check-malloy`, `cube-plan` and
//! `mcp call`; explicit arguments win; `cube-plan` never waits on standard input when the
//! request is left out. Names are invented.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn docs_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/examples")
        .join(name)
}

fn write(root: &Path, path: &str, text: &str) {
    let full = root.join(path);
    std::fs::create_dir_all(full.parent().unwrap()).unwrap();
    std::fs::write(full, text).unwrap();
}

/// A temporary folder with a Malloy model, an output spec and a small Dataform project.
fn workspace(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "kumosql-semantic-config-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    for entry in std::fs::read_dir(docs_path("cube-plan-model")).unwrap() {
        let entry = entry.unwrap();
        let text = std::fs::read_to_string(entry.path()).unwrap();
        write(
            &root,
            &format!("semantic/models/{}", entry.file_name().to_string_lossy()),
            &text,
        );
    }
    let spec = std::fs::read_to_string(docs_path("cube-plan-output-spec.yaml")).unwrap();
    write(&root, "semantic/specs/sales.yaml", &spec);
    write(&root, "semantic/specs/notes.yaml", "title: not a spec\n");
    write(
        &root,
        "dataform/workflow_settings.yaml",
        "defaultProject: acme\ndefaultDataset: analytics\n",
    );
    write(
        &root,
        "dataform/definitions/sales.sqlx",
        "config { type: \"declaration\", schema: \"shop\", name: \"sales\" }\n",
    );
    root
}

fn config(root: &Path) {
    write(
        root,
        "kumosql.yaml",
        "semantic:\n  models: semantic/models\n  output_specs: [semantic/specs]\n",
    );
}

/// Wait for `child`, failing the test if it is still running after `limit`.
fn finish(mut child: Child, limit: Duration) -> (String, String, Option<i32>) {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            let mut out = String::new();
            let mut err = String::new();
            child
                .stdout
                .take()
                .unwrap()
                .read_to_string(&mut out)
                .unwrap();
            child
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut err)
                .unwrap();
            return (out, err, status.code());
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            panic!("kumosql was still running after {limit:?}: it waited on standard input");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Run with standard input closed (null), as in CI, and a deadline.
fn run(dir: &Path, args: &[&str]) -> (String, String, Option<i32>) {
    let child = Process::new(BIN)
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    finish(child, Duration::from_secs(60))
}

fn json(out: &str) -> Value {
    serde_json::from_str(out).unwrap_or_else(|e| panic!("{e}: {out}"))
}

/// The document without its record of the config file read, which only some runs have.
fn plain(out: &str) -> Value {
    let mut doc = json(out);
    if let Some(map) = doc.as_object_mut() {
        map.remove("config");
    }
    doc
}

#[test]
fn cube_plan_without_a_request_exits_instead_of_waiting_on_stdin() {
    let root = workspace("stdin");
    // Standard input left open and never written: the project flags mean a file is expected,
    // so the command must refuse at once instead of reading it.
    let child = Process::new(BIN)
        .current_dir(&root)
        .args([
            "cube-plan",
            "--project",
            "dataform",
            "--existing-schema",
            "analytics",
            "--emit-sqlx",
            "--no-config",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (out, err, code) = finish(child, Duration::from_secs(60));
    assert_eq!(code, Some(2), "{err}\n{out}");
    assert!(err.contains("give REQUEST"), "{err}");
    assert_eq!(json(&out)["error"]["kind"], "bad_arguments", "{out}");

    // With standard input closed, a bare `cube-plan` exits with a usage error too.
    let (out, err, code) = run(&root, &["cube-plan", "--no-config"]);
    assert_eq!(code, Some(2), "{err}\n{out}");

    // `--model` alone says what it is missing.
    let (_, err, code) = run(
        &root,
        &["cube-plan", "--model", "semantic/models", "--no-config"],
    );
    assert_eq!(code, Some(2));
    assert!(err.contains("--outputs"), "{err}");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn cube_plan_takes_the_output_specs_and_model_from_the_config() {
    let root = workspace("cube");
    let (explicit, err, code) = run(
        &root,
        &[
            "cube-plan",
            "--outputs",
            "semantic/specs/sales.yaml",
            "--model",
            "semantic/models",
        ],
    );
    assert_eq!(code, Some(0), "{err}");
    config(&root);
    // No REQUEST, no --outputs: the configured folder (its non-spec file skipped) and model.
    let (configured, err, code) = run(&root, &["cube-plan"]);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(plain(&configured), plain(&explicit));
    assert_eq!(json(&configured)["schema"], "kumosql/cube-plan/v1");

    // --outputs alone takes the model from the config; the folder works as an argument too.
    let (given, err, code) = run(&root, &["cube-plan", "--outputs", "semantic/specs"]);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(plain(&given), plain(&explicit));

    // The config is read from elsewhere, its paths relative to its own folder.
    let elsewhere = root.join("dataform");
    let file = root.join("kumosql.yaml");
    let (from_elsewhere, err, code) = run(
        &elsewhere,
        &["--config", file.to_str().unwrap(), "cube-plan"],
    );
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(plain(&from_elsewhere), plain(&explicit));

    // An explicit request keeps request mode.
    let request = docs_path("cube-plan-request.json");
    let (out, err, code) = run(&root, &["cube-plan", request.to_str().unwrap()]);
    assert_eq!(code, Some(0), "{err}");
    assert!(json(&out).get("semantic").is_none(), "{out}");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn cube_plan_schema_needs_no_project_or_emit_sqlx() {
    let root = workspace("schema");
    write(
        &root,
        "schema.json",
        r#"{"shop.orders": {"fields": [{"name": "order_id", "type": "INT64"}]}}"#,
    );
    let request = docs_path("cube-plan-request.json");
    let (_, err, code) = run(
        &root,
        &[
            "cube-plan",
            request.to_str().unwrap(),
            "--schema",
            "schema.json",
        ],
    );
    assert_eq!(code, Some(0), "{err}");
    let (_, err, code) = run(
        &root,
        &[
            "cube-plan",
            "--outputs",
            "semantic/specs/sales.yaml",
            "--model",
            "semantic/models",
            "--schema",
            "schema.json",
        ],
    );
    assert_eq!(code, Some(0), "{err}");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn malloy_and_check_malloy_read_the_configured_models() {
    let root = workspace("malloy");
    let (_, err, code) = run(&root, &["malloy", "--no-config"]);
    assert_eq!(code, Some(2));
    assert!(err.contains("semantic.models"), "{err}");

    let (explicit, err, code) = run(&root, &["malloy", "semantic/models"]);
    assert_eq!(code, Some(0), "{err}");
    config(&root);
    let (configured, err, code) = run(&root, &["malloy"]);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(plain(&configured), plain(&explicit));

    let elsewhere = root.join("dataform");
    let file = root.join("kumosql.yaml");
    let (from_elsewhere, err, code) =
        run(&elsewhere, &["--config", file.to_str().unwrap(), "malloy"]);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(plain(&from_elsewhere), plain(&explicit));

    let (checked, err, code) = run(&root, &["check-malloy"]);
    assert!(matches!(code, Some(0) | Some(1)), "{err}");
    let (explicit, _, explicit_code) = run(&root, &["check-malloy", "semantic/models"]);
    assert_eq!(code, explicit_code);
    assert_eq!(plain(&checked), plain(&explicit));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn mcp_call_plans_cubes_from_the_configured_paths() {
    let root = workspace("mcp");
    config(&root);
    let (out, err, code) = run(&root, &["mcp", "call", "dataform", "cube_plan"]);
    // The configured paths sit beside the project folder, not inside it: they are permitted
    // because they are configured.
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = json(&out);
    assert_eq!(doc["tool"], "cube_plan");
    let result = &doc["result"];
    assert!(
        result["counts"]["measures_total"].as_u64().unwrap() > 0,
        "{result}"
    );
    assert!(!out.contains("SELECT"), "{out}");

    // Without a config the tool explains what is missing.
    let (out, _, code) = run(
        &root,
        &["mcp", "call", "dataform", "cube_plan", "--no-config"],
    );
    assert_ne!(code, Some(0));
    assert!(out.contains("no output spec to plan"), "{out}");
    std::fs::remove_dir_all(&root).unwrap();
}

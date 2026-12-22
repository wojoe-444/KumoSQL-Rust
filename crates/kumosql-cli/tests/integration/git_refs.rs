//! `change-report`, `ci-check` and `untangle --compare` take git revisions: the flags, the documents and their
//! schemas. The reading itself is covered in `kumosql-api/tests/git_refs.rs`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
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

/// A repository with the project in `analytics/`, committed twice as tags `v1` and `v2`.
fn repository(name: &str) -> Option<PathBuf> {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-git-refs-tests")
        .join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("analytics/definitions")).unwrap();
    git(&dir, &["init", "-q"])?;
    fs::write(
        dir.join("analytics/workflow_settings.yaml"),
        "defaultDataset: shop\n",
    )
    .unwrap();
    for (amount, tag) in [(10, "v1"), (20, "v2")] {
        fs::write(
            dir.join("analytics/definitions/fct_sales.sqlx"),
            format!("config {{ type: \"table\" }}\nselect 1 as id, {amount} as amount\n"),
        )
        .unwrap();
        git(&dir, &["add", "-A"])?;
        git(&dir, &["commit", "-q", "-m", tag])?;
        git(&dir, &["tag", tag])?;
    }
    Some(dir)
}

fn run(dir: &Path, args: &[&str]) -> (i32, Value) {
    let out = Command::new(BIN)
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .expect("kumosql binary runs");
    let doc = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    (out.status.code().unwrap(), doc)
}

fn validate(command: &str, doc: &Value) {
    let out = Command::new(BIN)
        .args(["schema", command])
        .output()
        .expect("kumosql binary runs");
    let schema: Value = serde_json::from_slice(&out.stdout).unwrap();
    let validator = jsonschema::validator_for(&schema).expect("schema compiles");
    let errors: Vec<String> = validator
        .iter_errors(doc)
        .map(|e| format!("{e} at {}", e.instance_path()))
        .collect();
    assert!(errors.is_empty(), "{command}: {}\n{doc}", errors.join("\n"));
}

#[test]
fn change_report_takes_base_and_head_as_flags_or_arguments() {
    let Some(repo) = repository("change-report") else {
        return;
    };
    let commit = git(&repo, &["rev-parse", "v2"]).unwrap();
    for args in [
        vec![
            "change-report",
            "--base",
            "v1",
            "--head",
            "v2",
            "--repo",
            "analytics",
        ],
        vec!["change-report", "v1", "v2", "--repo", "analytics"],
    ] {
        let (code, doc) = run(&repo, &args);
        assert_eq!(code, 0, "{doc}");
        assert_eq!(doc["changes"].as_array().unwrap().len(), 1);
        assert_eq!(doc["snapshots"]["head"]["commit"], commit.as_str());
        assert_eq!(doc["snapshots"]["head"]["working_tree_ignored"], true);
        validate("change-report", &doc);
    }
    // A revision and a folder; the repository comes from the folder.
    let (code, doc) = run(&repo, &["change-report", "v1", "analytics"]);
    assert_eq!(code, 0, "{doc}");
    assert_eq!(doc["snapshots"]["head"]["kind"], "folder");
    validate("change-report", &doc);
    // The flags and the arguments are alternatives.
    let (code, _) = run(
        &repo,
        &["change-report", "v1", "--base", "v2", "--head", "v1"],
    );
    assert_eq!(code, 2);
    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn ci_check_takes_revisions_and_folders() {
    let Some(repo) = repository("ci-check") else {
        return;
    };
    let commit = git(&repo, &["rev-parse", "v1"]).unwrap();
    for args in [
        vec!["ci-check", "v1", "v2", "--repo", "analytics"],
        vec!["ci-check", "v1", "analytics"],
    ] {
        let (code, doc) = run(&repo, &args);
        assert_eq!(code, 0, "{doc}");
        assert_eq!(doc["changes"].as_array().unwrap().len(), 1);
        assert_eq!(doc["snapshots"]["base"]["commit"], commit.as_str());
        validate("ci-check", &doc);
    }
    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn untangle_compares_revisions() {
    let Some(repo) = repository("untangle") else {
        return;
    };
    let (code, doc) = run(
        &repo,
        &["untangle", "v1", "--compare", "v2", "--repo", "analytics"],
    );
    assert_eq!(code, 0, "{doc}");
    assert_eq!(doc["snapshot"]["ref"], "v1");
    assert_eq!(doc["compare_snapshot"]["ref"], "v2");
    validate("untangle", &doc);
    let (code, doc) = run(&repo, &["untangle", "analytics"]);
    assert_eq!(code, 0, "{doc}");
    assert_eq!(doc["snapshot"]["kind"], "folder");
    assert!(doc["compare_snapshot"].is_null());
    validate("untangle", &doc);
    let (code, doc) = run(
        &repo,
        &["untangle", "v1", "--compare", "nope", "--repo", "analytics"],
    );
    assert_eq!(code, 2);
    assert_eq!(doc["error"]["kind"], "not_found");
    let _ = fs::remove_dir_all(&repo);
}

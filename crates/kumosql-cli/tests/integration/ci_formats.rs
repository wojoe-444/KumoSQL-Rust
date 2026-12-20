//! `--format markdown|sarif` through the binary: the flags are accepted by `change-report`,
//! `untangle` and `project-checks`, and the SARIF validates against a vendored subset of the
//! SARIF 2.1.0 schema (no network).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn kumosql(args: &[&str]) -> (String, i32) {
    let out = Command::new(BIN)
        .args(args)
        .env_remove("RUST_BACKTRACE")
        .output()
        .expect("kumosql binary runs");
    (
        String::from_utf8(out.stdout).unwrap(),
        out.status.code().unwrap(),
    )
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kumosql-cli-ci-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn project(root: &Path, name: &str, amount: u32) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir_all(dir.join("definitions")).unwrap();
    fs::write(dir.join("workflow_settings.yaml"), "defaultDataset: shop\n").unwrap();
    fs::write(
        dir.join("definitions/fct_sales.sqlx"),
        format!("config {{ type: \"table\" }}\nselect 1 as id, {amount} as amount\n"),
    )
    .unwrap();
    fs::write(
        dir.join("definitions/rpt_daily.sqlx"),
        "config { type: \"table\" }\nselect id, amount from ${ref(\"fct_sales\")}\n",
    )
    .unwrap();
    fs::write(
        dir.join("definitions/dim_off.sqlx"),
        "config { type: \"table\", disabled: true }\nselect 1 as id\n",
    )
    .unwrap();
    fs::write(
        dir.join("definitions/rpt_on.sqlx"),
        "config { type: \"table\" }\nselect id from ${ref(\"dim_off\")}\n",
    )
    .unwrap();
    dir
}

fn validator() -> jsonschema::Validator {
    let text = include_str!("../fixtures/sarif-2.1.0-subset.schema.json");
    let schema: Value = serde_json::from_str(text).unwrap();
    jsonschema::meta::validate(&schema).unwrap();
    jsonschema::validator_for(&schema).unwrap()
}

fn assert_valid_sarif(text: &str) -> Value {
    let doc: Value = serde_json::from_str(text).expect("SARIF is JSON");
    let errors: Vec<String> = validator()
        .iter_errors(&doc)
        .map(|e| e.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:?}\n{text}");
    assert_eq!(doc["version"], "2.1.0");
    doc
}

#[test]
fn the_three_commands_write_valid_sarif_and_bounded_markdown() {
    let root = scratch("formats");
    let base = project(&root, "base", 10);
    let head = project(&root, "head", 20);
    let (b, h) = (base.to_str().unwrap(), head.to_str().unwrap());
    let commands: [Vec<&str>; 3] = [
        vec!["change-report", b, h],
        vec!["untangle", b, "--compare", h],
        vec!["project-checks", h],
    ];
    for args in &commands {
        let mut sarif = args.clone();
        sarif.extend(["--format", "sarif"]);
        let (out, code) = kumosql(&sarif);
        assert_eq!(code, 0, "{args:?}: {out}");
        let doc = assert_valid_sarif(&out);
        assert!(
            !doc["runs"][0]["results"].as_array().unwrap().is_empty(),
            "{args:?}: {out}"
        );
        let again = kumosql(&sarif).0;
        assert_eq!(out, again, "{args:?} is deterministic");

        let mut markdown = args.clone();
        markdown.extend([
            "--format",
            "markdown",
            "--json-link",
            "https://ci.example.test/report.json",
            "--max-chars",
            "3000",
        ]);
        let (out, code) = kumosql(&markdown);
        assert_eq!(code, 0, "{args:?}: {out}");
        assert!(out.chars().count() <= 3000);
        assert!(out.contains("https://ci.example.test/report.json"), "{out}");
        assert!(!out.contains(b), "no absolute path: {out}");
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn json_is_still_the_default_and_a_bad_link_is_refused() {
    let root = scratch("default");
    let head = project(&root, "head", 20);
    let h = head.to_str().unwrap();
    let (out, code) = kumosql(&["project-checks", h]);
    assert_eq!(code, 0);
    let doc: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(doc["schema"], "kumosql/project-checks/v1");
    let (_, code) = kumosql(&[
        "project-checks",
        h,
        "--format",
        "markdown",
        "--json-link",
        "ftp://x",
    ]);
    assert_eq!(code, 2);
    let _ = fs::remove_dir_all(&root);
}

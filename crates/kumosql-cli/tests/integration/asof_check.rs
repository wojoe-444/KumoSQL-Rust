//! `asof-check` through the real binary: no conclusion without a recorded run, the query to run,
//! and the conclusion a passing run gives.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Output};

use kumosql_cli::Command;
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const JOIN: [&str; 11] = [
    "asof-check",
    "--table",
    "shop.pricing.prices",
    "--key",
    "sku=product_id",
    "--start",
    "valid_from",
    "--end",
    "valid_to",
    "--probe-time",
    "ordered_at",
];

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Folder {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-asof-check")
            .join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Folder(dir)
    }

    fn spawn(&self, args: &[&str]) -> Output {
        Process::new(BIN)
            .current_dir(&self.0)
            .args(JOIN)
            .args(args)
            .arg("--offline")
            .output()
            .unwrap()
    }

    fn report(&self, args: &[&str], code: i32) -> Value {
        let out = self.spawn(args);
        let document: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|_| panic!("{args:?}: {}", String::from_utf8_lossy(&out.stderr)));
        assert_eq!(out.status.code(), Some(code), "{document:#}");
        let schema: Value = serde_json::from_str(Command::AsofCheck.json_schema()).unwrap();
        jsonschema::meta::validate(&schema).unwrap();
        let errors: Vec<String> = jsonschema::validator_for(&schema)
            .unwrap()
            .iter_errors(&document)
            .map(|e| format!("{}: {e}", e.instance_path()))
            .collect();
        assert!(errors.is_empty(), "{errors:#?}\n{document:#}");
        document
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_recorded_pass_bounds_the_join_and_nothing_else_does() {
    let folder = Folder::new("pass");
    let none = folder.report(&["--fail-on", "unknown"], 3);
    assert_eq!(none["diagnosis"]["matches"], "unknown");
    assert_eq!(none["diagnosis"]["reasons"][0]["code"], "no_evidence");
    assert_eq!(none["left_join_preserves_rows"], false);
    let sql = none["overlap_check"]["sql"].as_str().unwrap();
    assert!(sql.contains("shop.pricing.prices"), "{sql}");

    // The rule the report prints is the rule a run record repeats.
    let run = json!([{
        "check": none["overlap_check"]["check"],
        "result": "passed",
        "snapshot": null,
        "observed_at": "2026-11-01T06:00:00Z",
    }]);
    fs::write(folder.0.join("runs.json"), run.to_string()).unwrap();
    let runs = ["--runs", "runs.json", "--now"];
    let fresh = folder.report(
        &[&runs[..], &["2026-11-01T12:00:00Z", "--fail-on", "unknown"]].concat(),
        0,
    );
    assert_eq!(fresh["diagnosis"]["matches"], "at_most_one", "{fresh:#}");
    assert_eq!(fresh["diagnosis"]["coverage"], "not_established");
    assert_eq!(fresh["left_join_preserves_rows"], true);
    assert_eq!(
        fresh["diagnosis"]["assumptions"][0]["kind"],
        "unchanged_since_run"
    );

    let stale = folder.report(&[&runs[..], &["2026-11-05T12:00:00Z"]].concat(), 0);
    assert_eq!(stale["diagnosis"]["matches"], "unknown");
    let closed = folder.report(
        &[&runs[..], &["2026-11-01T12:00:00Z", "--inclusive-end"]].concat(),
        0,
    );
    assert_eq!(closed["diagnosis"]["matches"], "unknown");
    let pinned = folder.report(
        &[&runs[..], &["2026-11-01T12:00:00Z", "--snapshot", "s1"]].concat(),
        0,
    );
    assert_eq!(pinned["context"]["snapshot"], "s1");
    assert_eq!(pinned["diagnosis"]["matches"], "unknown");
}

#[test]
fn a_bad_run_record_is_refused_without_its_values() {
    let folder = Folder::new("bad");
    fs::write(
        folder.0.join("runs.json"),
        r#"[{"check": "private-rule", "result": "passed"}]"#,
    )
    .unwrap();
    let out = folder.spawn(&["--runs", "runs.json"]);
    assert_eq!(out.status.code(), Some(2));
    let text = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
    assert!(text.contains("record 0"), "{text}");
    assert!(!text.contains("private-rule"), "{text}");
    assert_eq!(folder.spawn(&["--now", "yesterday"]).status.code(), Some(2));
}

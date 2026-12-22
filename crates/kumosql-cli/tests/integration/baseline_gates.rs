//! The CI gates of `untangle` and `change-report` and the `baseline` commands: a gate names what
//! it tripped on and exits with status 3 (an input error is status 2), findings already in the
//! baseline are never new, and the baseline file is the same bytes every time.
//!
//! The JSON documents are checked against their schemas in `baseline_gates_schema.rs`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as Process;

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn cli(args: &[&str]) -> (Value, String, i32) {
    let out = Process::new(BIN).args(args).output().unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let doc = serde_json::from_str(&stdout).unwrap_or(Value::Null);
    (
        doc,
        String::from_utf8(out.stderr).unwrap(),
        out.status.code().unwrap(),
    )
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-baseline-gates")
            .join(format!("{name}-{}", std::process::id()));
        if dir.exists() {
            fs::remove_dir_all(&dir).unwrap();
        }
        fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn path(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_string()
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.0.join(name)).unwrap()
    }

    /// The shop project: a staging wrapper and a sales mart.
    fn project(&self, name: &str) -> String {
        self.write(
            &format!("{name}/workflow_settings.yaml"),
            "defaultProject: acme\ndefaultDataset: shop\n",
        );
        self.write(
            &format!("{name}/definitions/staging/stg_orders.sqlx"),
            STG_ORDERS,
        );
        self.write(
            &format!("{name}/definitions/marts/fct_sales.sqlx"),
            FCT_SALES,
        );
        self.path(name)
    }
}

const STG_ORDERS: &str = "config { type: \"table\", schema: \"shop\" }\n\
SELECT order_id, customer_id, amount, status FROM acme.raw.orders WHERE status != 'void'\n";

const FCT_SALES: &str = "config { type: \"table\", schema: \"reporting\" }\n\
SELECT customer_id, SUM(amount) AS total FROM ${ref(\"stg_orders\")} WHERE status != 'void' GROUP BY customer_id\n";

/// A second mart that repeats the sales mart's expression and filter: a new duplication finding
/// and more complexity.
const FCT_RETURNS: &str = "config { type: \"table\", schema: \"reporting\" }\n\
SELECT customer_id, SUM(amount) AS total, COUNT(*) AS n FROM ${ref(\"stg_orders\")} WHERE status != 'void' GROUP BY customer_id HAVING SUM(amount) > 10\n";

fn write_baseline(dir: &Scratch, project: &str) -> String {
    let file = dir.path("baseline.json");
    let (doc, err, code) = cli(&["baseline", "write", project, "--out", &file]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(doc["schema"], "kumosql/baseline-write/v1");
    file
}

fn gate<'a>(doc: &'a Value, name: &str) -> &'a Value {
    doc["gates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["gate"] == name)
        .unwrap_or_else(|| panic!("no gate {name} in {}", doc["gates"]))
}

#[test]
fn the_regression_gate_names_the_axis_and_the_delta_and_exits_with_three() {
    let dir = Scratch::new("regression");
    let project = dir.project("shop");
    let baseline = write_baseline(&dir, &project);
    dir.write("shop/definitions/marts/fct_returns.sqlx", FCT_RETURNS);
    let (doc, err, code) = cli(&[
        "untangle",
        &project,
        "--baseline",
        &baseline,
        "--fail-on-regression",
    ]);
    assert_eq!(code, 3, "{err}");
    // the report is printed in full
    assert_eq!(doc["schema"], "kumosql/untangle/v1");
    assert!(doc["total_score"].as_f64().unwrap() > 5.5);
    let g = gate(&doc, "fail-on-regression");
    assert_eq!(g["passed"], false);
    assert!(g["measured"].as_f64().unwrap() > 0.0);
    let subjects: Vec<&str> = g["offenders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["subject"].as_str().unwrap())
        .collect();
    assert!(subjects.contains(&"axis:complexity"), "{subjects:?}");
    assert!(subjects.contains(&"group:folder/marts"), "{subjects:?}");
    // one stderr line, in the shape of the metric gate, with the axis and how much
    assert_eq!(err.trim().lines().count(), 1, "{err}");
    assert!(
        err.starts_with("kumosql: gate fail-on-regression failed: "),
        "{err}"
    );
    assert!(err.contains("axis complexity rose by 2.0000"), "{err}");
}

#[test]
fn a_rise_within_the_tolerance_passes() {
    let dir = Scratch::new("tolerance");
    let project = dir.project("shop");
    let baseline = write_baseline(&dir, &project);
    dir.write("shop/definitions/marts/fct_returns.sqlx", FCT_RETURNS);
    let args = |tolerance: &'static str| {
        cli(&[
            "untangle",
            &project,
            "--baseline",
            &baseline,
            "--fail-on-regression",
            "--tolerance",
            tolerance,
        ])
    };
    let (doc, err, code) = args("5");
    assert_eq!(code, 0, "{err}");
    assert_eq!(gate(&doc, "fail-on-regression")["passed"], true);
    assert_eq!(args("1").2, 3, "a tolerance below the rise still trips");
}

#[test]
fn the_total_score_gate_holds_the_rise() {
    let dir = Scratch::new("delta");
    let project = dir.project("shop");
    let baseline = write_baseline(&dir, &project);
    dir.write("shop/definitions/marts/fct_returns.sqlx", FCT_RETURNS);
    let run = |limit: &'static str| {
        cli(&[
            "untangle",
            &project,
            "--baseline",
            &baseline,
            "--max-score-delta",
            limit,
        ])
    };
    let (doc, err, code) = run("1");
    assert_eq!(code, 3);
    assert!(
        err.contains(
            "gate max-score-delta failed: the total score rose by 2.3750, over the limit of 1"
        ),
        "{err}"
    );
    assert_eq!(gate(&doc, "max-score-delta")["threshold"], 1.0);
    assert_eq!(run("3").2, 0);
}

#[test]
fn known_findings_do_not_fail_new_findings_and_a_new_one_does() {
    let dir = Scratch::new("findings");
    let project = dir.project("shop");
    dir.write("shop/definitions/marts/fct_returns.sqlx", FCT_RETURNS);
    // the baseline already holds the repeated expression
    let baseline = write_baseline(&dir, &project);
    let (doc, err, code) = cli(&[
        "untangle",
        &project,
        "--baseline",
        &baseline,
        "--fail-on",
        "new-findings",
    ]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(gate(&doc, "new-findings")["measured"], 0.0);

    // a third mart repeats it again: a new finding that names its kind and models
    dir.write(
        "shop/definitions/marts/fct_refunds.sqlx",
        &FCT_RETURNS.replace("n FROM", "refunds FROM"),
    );
    let (doc, err, code) = cli(&[
        "untangle",
        &project,
        "--baseline",
        &baseline,
        "--fail-on",
        "new-findings",
    ]);
    assert_eq!(code, 3, "{err}");
    let g = gate(&doc, "new-findings");
    assert!(g["measured"].as_f64().unwrap() >= 1.0);
    assert!(err.contains("gate new-findings failed:"), "{err}");
    assert!(err.contains("fct_refunds"), "{err}");
}

#[test]
fn the_kind_filter_limits_new_findings() {
    let dir = Scratch::new("kind");
    let project = dir.project("shop");
    let baseline = write_baseline(&dir, &project);
    dir.write("shop/definitions/marts/fct_returns.sqlx", FCT_RETURNS);
    let run = |gate: &'static str| {
        cli(&[
            "untangle",
            &project,
            "--baseline",
            &baseline,
            "--fail-on",
            gate,
        ])
    };
    // the new finding is a repeated expression, not an orphan
    assert_eq!(run("new-findings:orphan_model").2, 0);
    assert_eq!(run("new-findings:repeated_expression").2, 3);
    assert_eq!(run("new-findings").2, 3);
    let (_, err, code) = run("new-findings:nope");
    assert_eq!(code, 2, "an unknown kind is an input error");
    // argument errors name the argument but never echo the typed value
    assert!(err.contains("--fail-on"), "{err}");
    assert!(!err.contains("nope"), "{err}");
}

#[test]
fn reformatting_and_moving_code_creates_no_new_finding() {
    let dir = Scratch::new("stable");
    let project = dir.project("shop");
    dir.write("shop/definitions/marts/fct_returns.sqlx", FCT_RETURNS);
    let baseline = write_baseline(&dir, &project);
    // comments, blank lines and a re-wrapped query move every line number
    dir.write(
        "shop/definitions/marts/fct_returns.sqlx",
        &format!(
            "-- the returns mart\n\n{}",
            FCT_RETURNS
                .replace("FROM", "\n  FROM")
                .replace("WHERE", "\n  WHERE")
        ),
    );
    let (_, err, code) = cli(&[
        "untangle",
        &project,
        "--baseline",
        &baseline,
        "--fail-on",
        "new-findings",
    ]);
    assert_eq!(code, 0, "{err}");
}

#[test]
fn a_gate_without_a_baseline_or_with_a_bad_baseline_is_an_input_error() {
    let dir = Scratch::new("inputs");
    let project = dir.project("shop");
    let (doc, err, code) = cli(&["untangle", &project, "--fail-on-regression"]);
    assert_eq!(code, 2);
    assert_eq!(doc["schema"], "kumosql/error/v1");
    assert!(err.contains("needs --baseline"), "{err}");

    let (_, err, code) = cli(&["untangle", &project, "--baseline", &dir.path("nope.json")]);
    assert_eq!(code, 2);
    assert!(
        err.contains("--baseline needs a gate") || err.contains("does not exist"),
        "{err}"
    );

    let (_, err, code) = cli(&[
        "untangle",
        &project,
        "--baseline",
        &dir.path("nope.json"),
        "--fail-on-regression",
    ]);
    assert_eq!(code, 2);
    assert!(err.contains("nope.json"), "{err}");

    dir.write("other.json", "{\"secret\": \"hunter2\"}");
    let (_, err, code) = cli(&[
        "untangle",
        &project,
        "--baseline",
        &dir.path("other.json"),
        "--fail-on-regression",
    ]);
    assert_eq!(code, 2);
    assert!(err.contains("not a kumosql/baseline/v1 document"), "{err}");
    assert!(!err.contains("hunter2"));
}

#[test]
fn the_baseline_is_the_same_bytes_every_run_and_holds_no_path() {
    let dir = Scratch::new("bytes");
    let project = dir.project("shop");
    dir.write("shop/definitions/marts/fct_returns.sqlx", FCT_RETURNS);
    for name in ["one.json", "two.json"] {
        let (_, err, code) = cli(&["baseline", "write", &project, "--out", &dir.path(name)]);
        assert_eq!(code, 0, "{err}");
    }
    let one = dir.read("one.json");
    assert_eq!(one, dir.read("two.json"));
    let value: Value = serde_json::from_str(&one).unwrap();
    assert_eq!(value["schema"], "kumosql/baseline/v1");
    assert!(one.ends_with("}\n"));
    // no absolute path, no file name, no timestamp
    assert!(!one.contains(&dir.path("")), "{one}");
    assert!(!one.contains(".sqlx"));
    assert!(!one.contains("kumosql_version"));
    // sorted: findings by fingerprint, groups by name
    let prints: Vec<&str> = value["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["fingerprint"].as_str().unwrap())
        .collect();
    let mut sorted = prints.clone();
    sorted.sort();
    assert_eq!(prints, sorted);
    assert_eq!(value["group_by"], serde_json::json!(["folder"]));
    assert_eq!(value["groups"][0]["group"], "marts");
    for axis in [
        "complexity",
        "duplication",
        "depth",
        "wrappers",
        "filter_drift",
        "orphans",
    ] {
        assert!(value["axes"][axis].is_number(), "{axis}");
    }
}

#[test]
fn baseline_write_defaults_to_the_project_folder_and_never_overwrites_silently() {
    let dir = Scratch::new("write");
    let project = dir.project("shop");
    let (doc, err, code) = cli(&["baseline", "write", &project]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(doc["file"], "kumosql-baseline.json");
    assert!(dir.0.join("shop/kumosql-baseline.json").is_file());
    let (_, err, code) = cli(&["baseline", "write", &project]);
    assert_eq!(code, 2);
    assert!(err.contains("already exists"), "{err}");
    let (_, _, code) = cli(&["baseline", "write", &project, "--force"]);
    assert_eq!(code, 0);
}

#[test]
fn baseline_update_prints_what_improved_and_refuses_regressions() {
    let dir = Scratch::new("update");
    let project = dir.project("shop");
    dir.write("shop/definitions/marts/fct_returns.sqlx", FCT_RETURNS);
    let baseline = write_baseline(&dir, &project);
    let before = dir.read("baseline.json");

    // nothing changed: nothing is written
    let (doc, _, code) = cli(&["baseline", "update", &project, "--baseline", &baseline]);
    assert_eq!(code, 0);
    assert_eq!(doc["written"], false);

    // the duplicate mart is removed: a dry run says what improved and writes nothing
    fs::remove_file(dir.0.join("shop/definitions/marts/fct_returns.sqlx")).unwrap();
    let preview = ["baseline", "update", &project, "--baseline", &baseline];
    let preview = [&preview[..], &["--dry-run"]].concat();
    let (planned, err, code) = cli(&preview);
    assert_eq!(code, 0, "{err}");
    assert_eq!(planned["dry_run"], true);
    assert_eq!(planned["written"], false);
    assert_eq!(dir.read("baseline.json"), before);

    // and the update refreshes the file
    let (doc, err, code) = cli(&["baseline", "update", &project, "--baseline", &baseline]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(doc["schema"], "kumosql/baseline-update/v1");
    assert_eq!(doc["written"], true);
    assert!(doc.get("dry_run").is_none());
    for key in ["improved", "regressed", "findings_resolved"] {
        assert_eq!(planned[key], doc[key], "{key}");
    }
    let improved: Vec<&str> = doc["improved"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["subject"].as_str().unwrap())
        .collect();
    assert!(improved.contains(&"total_score"), "{improved:?}");
    assert!(improved.contains(&"axis:complexity"), "{improved:?}");
    assert_eq!(doc["regressed"].as_array().unwrap().len(), 0);
    assert_eq!(doc["findings_resolved"].as_array().unwrap().len(), 1);
    assert_ne!(dir.read("baseline.json"), before);

    // the mart comes back: the update is refused, exit status 3, the file is untouched
    let refreshed = dir.read("baseline.json");
    dir.write("shop/definitions/marts/fct_returns.sqlx", FCT_RETURNS);
    let (doc, err, code) = cli(&["baseline", "update", &project, "--baseline", &baseline]);
    assert_eq!(code, 3, "{err}");
    assert_eq!(doc["written"], false);
    assert!(doc["refused"]
        .as_str()
        .unwrap()
        .contains("--accept-regressions"));
    assert!(
        err.starts_with("kumosql: gate baseline-update failed: "),
        "{err}"
    );
    assert_eq!(dir.read("baseline.json"), refreshed);
    // a dry run has the exit status the update would have
    let (doc, _, code) = cli(&preview);
    assert_eq!((code, &doc["dry_run"]), (3, &Value::Bool(true)));
    let (doc, _, code) = cli(&[&preview[..], &["--accept-regressions"]].concat());
    assert_eq!((code, &doc["written"]), (0, &Value::Bool(false)));
    assert_eq!(dir.read("baseline.json"), refreshed);

    // and is recorded on request
    let (doc, err, code) = cli(&[
        "baseline",
        "update",
        &project,
        "--baseline",
        &baseline,
        "--accept-regressions",
    ]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(doc["written"], true);
    assert_eq!(doc["findings_new"].as_array().unwrap().len(), 1);
    assert_eq!(dir.read("baseline.json"), before);
}

// ----------------------------------------------------------------- change-report

/// Two snapshots of the shop project: both marts' filters change.
fn snapshots(dir: &Scratch) -> (String, String) {
    let base = dir.project("base");
    let head = dir.project("head");
    dir.write(
        "head/definitions/staging/stg_orders.sqlx",
        &STG_ORDERS.replace("status != 'void'", "status = 'paid'"),
    );
    dir.write(
        "head/definitions/marts/fct_sales.sqlx",
        &FCT_SALES.replace("WHERE status != 'void'", "WHERE status = 'paid'"),
    );
    (base, head)
}

fn change_report(args: &[&str], base: &str, head: &str) -> (Value, String, i32) {
    let mut all = vec!["change-report", base, head];
    all.extend_from_slice(args);
    cli(&all)
}

#[test]
fn behavior_change_on_a_protected_output_fails_and_names_the_model() {
    let dir = Scratch::new("behavior");
    let (base, head) = snapshots(&dir);
    let (doc, err, code) = change_report(
        &[
            "--fail-on",
            "behavior_change",
            "--protect-schema",
            "reporting",
        ],
        &base,
        &head,
    );
    assert_eq!(code, 3, "{err}");
    assert_eq!(doc["schema"], "kumosql/change-report/v1");
    let g = gate(&doc, "behavior_change");
    assert_eq!(g["passed"], false);
    assert_eq!(g["measured"], 1.0);
    assert_eq!(g["offenders"][0]["subject"], "model:reporting.fct_sales");
    assert!(
        err.starts_with("kumosql: gate behavior_change failed: "),
        "{err}"
    );
    assert!(err.contains("reporting.fct_sales"), "{err}");
    // the unprotected staging model changed behavior too, and is not blamed
    assert!(!err.contains("shop.stg_orders"), "{err}");
}

#[test]
fn behavior_change_on_an_unprotected_output_passes() {
    let dir = Scratch::new("unprotected");
    let (base, head) = snapshots(&dir);
    let (doc, err, code) = change_report(
        &["--fail-on", "behavior_change", "--protect-name", "dim_*"],
        &base,
        &head,
    );
    assert_eq!(code, 0, "{err}");
    let g = gate(&doc, "behavior_change");
    assert_eq!(g["passed"], true);
    assert_eq!(g["offenders"].as_array().unwrap().len(), 0);
    // the changed models are listed all the same
    let classes: Vec<&Value> = doc["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| &c["class"])
        .collect();
    assert!(
        classes.iter().any(|c| *c == "behavior_change"),
        "{classes:?}"
    );
}

#[test]
fn behavior_change_without_protected_outputs_is_an_input_error() {
    let dir = Scratch::new("no-protected");
    let (base, head) = snapshots(&dir);
    let (doc, err, code) = change_report(&["--fail-on", "behavior_change"], &base, &head);
    assert_eq!(code, 2);
    assert_eq!(doc["schema"], "kumosql/error/v1");
    assert!(err.contains("needs protected outputs"), "{err}");
}

#[test]
fn the_config_file_supplies_the_protected_outputs() {
    let dir = Scratch::new("config");
    let (base, head) = snapshots(&dir);
    dir.write("kumosql.yaml", "protected:\n  schemas: [\"reporting\"]\n");
    let config = dir.path("kumosql.yaml");
    let (_, err, code) = change_report(
        &["--config", &config, "--fail-on", "behavior_change"],
        &base,
        &head,
    );
    assert_eq!(code, 3, "{err}");
    assert!(err.contains("reporting.fct_sales"), "{err}");
}

#[test]
fn a_tripped_gate_still_renders_the_pull_request_formats() {
    let dir = Scratch::new("formats");
    let project = dir.project("shop");
    let baseline = write_baseline(&dir, &project);
    dir.write("shop/definitions/marts/fct_returns.sqlx", FCT_RETURNS);
    for format in ["markdown", "sarif"] {
        let out = Process::new(BIN)
            .args([
                "untangle",
                &project,
                "--baseline",
                &baseline,
                "--fail-on-regression",
                "--format",
                format,
            ])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(3), "{format}");
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert!(
            !stdout.contains("\"kumosql/untangle/v1\""),
            "{format}: {stdout}"
        );
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(
            stderr.starts_with("kumosql: gate fail-on-regression failed: "),
            "{stderr}"
        );
    }
}

//! `kumosql verify` on projects with dependency cycles: a cycle no kept output reads is reported
//! apart instead of failing the run, one the head touches is never claimed proven, and a changed
//! action kept as written fails only the outputs that read it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use kumosql_cli::Command;
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const REPORT: &str = "definitions/report.sqlx";
const STG_ORDERS: &str = "definitions/stg_orders.sqlx";
const STG_EVENTS: &str = "definitions/stg_events.sqlx";
const EVENT_LOG: &str = "definitions/event_log.sqlx";
const WATERMARK: &str = "definitions/event_watermark.sqlx";
const RETURNS: &str = "definitions/returns_report.sqlx";

/// `report` reads orders; `event_log` reads itself and, through `event_watermark`, again.
const BASE: [(&str, &str); 9] = [
    (
        "workflow_settings.yaml",
        "defaultProject: shop\ndefaultDataset: reporting\n",
    ),
    (
        "definitions/orders.sqlx",
        "config { type: \"declaration\", schema: \"raw\", name: \"orders\" }\n",
    ),
    (
        "definitions/events.sqlx",
        "config { type: \"declaration\", schema: \"raw\", name: \"events\" }\n",
    ),
    (
        STG_ORDERS,
        "config { type: \"view\" }\nSELECT order_id, amount FROM ${ref(\"orders\")}\n",
    ),
    (
        REPORT,
        "config { type: \"table\" }\nSELECT order_id, amount FROM ${ref(\"stg_orders\")} WHERE amount > 0\n",
    ),
    (
        STG_EVENTS,
        "config { type: \"view\" }\nSELECT event_id, ts FROM ${ref(\"events\")}\n",
    ),
    (
        EVENT_LOG,
        "config { type: \"incremental\" }\nSELECT e.event_id, e.ts FROM ${ref(\"stg_events\")} AS e\n\
         CROSS JOIN ${ref(\"event_watermark\")} AS w\n\
         WHERE e.event_id NOT IN (SELECT event_id FROM ${self()})\n",
    ),
    (
        WATERMARK,
        "config { type: \"view\" }\nSELECT MAX(ts) AS max_ts FROM ${ref(\"event_log\")}\n",
    ),
    (
        RETURNS,
        "config { type: \"table\" }\nSELECT order_id FROM ${ref(\"stg_orders\")} WHERE amount < 0\n",
    ),
];

const REPORT_REFACTORED: &str =
    "config { type: \"table\" }\nSELECT order_id, amount FROM ${ref(\"stg_orders\")} WHERE 0 < amount\n";

fn project(name: &str, edits: &[(&str, &str)]) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-verify-cycle-tests")
        .join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let mut files: std::collections::BTreeMap<&str, &str> = BASE.into_iter().collect();
    files.extend(edits.iter().copied());
    for (path, text) in files {
        let target = dir.join(path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, text).unwrap();
    }
    dir
}

fn verify(name: &str, edits: &[(&str, &str)], keep: &[&str]) -> Value {
    verify_from(&project(&format!("{name}-base"), &[]), name, edits, keep)
}

fn verify_from(base: &Path, name: &str, edits: &[(&str, &str)], keep: &[&str]) -> Value {
    let head = project(&format!("{name}-head"), edits);
    let mut args = vec![
        "verify",
        "--base",
        base.to_str().unwrap(),
        "--head",
        head.to_str().unwrap(),
    ];
    for k in keep {
        args.extend(["--keep", k]);
    }
    let out = Process::new(BIN)
        .args(&args)
        .stdin(Stdio::null())
        .output()
        .expect("spawn kumosql");
    let doc: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)));
    let schema: Value = serde_json::from_str(Command::Verify.json_schema()).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let errors: Vec<_> = validator.iter_errors(&doc).map(|e| e.to_string()).collect();
    assert!(errors.is_empty(), "{errors:#?}\n{doc:#}");
    doc
}

fn label<'a>(doc: &'a Value, model: &str) -> &'a str {
    doc["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["model"] == format!("shop.reporting.{model}").as_str())
        .unwrap_or_else(|| panic!("no verdict for {model}: {doc:#}"))["label"]
        .as_str()
        .unwrap()
}

fn cycle(doc: &Value) -> &Value {
    let cycles = doc["skipped_cycles"]
        .as_array()
        .unwrap_or_else(|| panic!("no skipped cycle: {doc:#}"));
    assert_eq!(cycles.len(), 1, "{doc:#}");
    assert_eq!(
        cycles[0]["models"],
        json!(["shop.reporting.event_log", "shop.reporting.event_watermark"])
    );
    &cycles[0]
}

#[test]
fn a_cycle_no_output_reads_does_not_stop_the_other_proofs() {
    let doc = verify("unrelated", &[(REPORT, REPORT_REFACTORED)], &["report"]);
    assert_eq!(doc["verified"], true, "{doc:#}");
    assert_eq!(label(&doc, "report"), "proven_with_assumptions");
    assert_eq!(cycle(&doc)["status"], "unchanged");
}

#[test]
fn an_edited_cycle_member_is_not_claimed_proven() {
    let edited = "config { type: \"incremental\" }\nSELECT e.event_id, e.ts FROM ${ref(\"stg_events\")} AS e\n\
                  CROSS JOIN ${ref(\"event_watermark\")} AS w\n\
                  WHERE e.event_id IN (SELECT event_id FROM ${self()})\n";
    let doc = verify(
        "member",
        &[(REPORT, REPORT_REFACTORED), (EVENT_LOG, edited)],
        &["report"],
    );
    assert_eq!(doc["verified"], false, "{doc:#}");
    assert_eq!(doc["verdict"], "unknown");
    assert_eq!(cycle(&doc)["status"], "unknown");
    assert_eq!(cycle(&doc)["changed"], json!(["shop.reporting.event_log"]));
    // the kept output itself is still proved
    assert_eq!(label(&doc, "report"), "proven_with_assumptions");
}

#[test]
fn a_changed_input_of_a_cycle_is_not_claimed_proven() {
    let narrowed =
        "config { type: \"view\" }\nSELECT event_id, ts FROM ${ref(\"events\")} WHERE ts IS NOT NULL\n";
    let doc = verify("input", &[(STG_EVENTS, narrowed)], &["report"]);
    assert_eq!(doc["verified"], false, "{doc:#}");
    assert_eq!(cycle(&doc)["status"], "unknown");
    assert_eq!(cycle(&doc)["changed"], json!(["shop.reporting.stg_events"]));
    // keeping a member asks for the proof of the input, which fails here too
    let doc = verify(
        "input-kept",
        &[(STG_EVENTS, narrowed)],
        &["report", "event_log"],
    );
    assert_eq!(label(&doc, "event_log"), "unknown", "{doc:#}");
    // and succeeds for an input that returns the same rows
    let same = "config { type: \"view\" }\nSELECT s.event_id, s.ts FROM ${ref(\"events\")} AS s\n";
    let doc = verify(
        "input-same",
        &[(STG_EVENTS, same)],
        &["report", "event_log"],
    );
    assert_eq!(doc["verified"], true, "{doc:#}");
}

#[test]
fn a_changed_incremental_setting_in_a_cycle_is_not_claimed_proven() {
    let keyed = "config { type: \"incremental\", uniqueKey: [\"event_id\"] }\n\
                 SELECT e.event_id, e.ts FROM ${ref(\"stg_events\")} AS e\n\
                 CROSS JOIN ${ref(\"event_watermark\")} AS w\n\
                 WHERE e.event_id NOT IN (SELECT event_id FROM ${self()})\n";
    let doc = verify("setting", &[(EVENT_LOG, keyed)], &["report"]);
    assert_eq!(doc["verified"], false, "{doc:#}");
    assert_eq!(cycle(&doc)["status"], "unknown");
}

#[test]
fn a_changed_action_kept_as_written_fails_only_the_outputs_that_read_it() {
    let edited = "config { type: \"incremental\" }\nSELECT e.event_id, e.ts FROM ${ref(\"stg_events\")} AS e\n\
                  CROSS JOIN ${ref(\"event_watermark\")} AS w\n";
    let doc = verify(
        "kept",
        &[(REPORT, REPORT_REFACTORED), (EVENT_LOG, edited)],
        &["report", "event_log", "event_watermark"],
    );
    assert_eq!(doc["verified"], false, "{doc:#}");
    assert_eq!(label(&doc, "report"), "proven_with_assumptions");
    assert_eq!(label(&doc, "event_log"), "unknown");
    // the watermark view reads the changed table
    assert_eq!(label(&doc, "event_watermark"), "unknown");
}

/// An incremental table keeps the same full-refresh query while later runs filter or merge
/// differently: that is not `unchanged`.
#[test]
fn changed_run_settings_of_a_kept_table_are_not_claimed_proven() {
    let table = |config: &str, comparison: &str| {
        format!(
            "config {{ type: \"incremental\"{config} }}\nSELECT event_id, ts FROM ${{ref(\"stg_events\")}}\n\
             ${{when(incremental(), `WHERE ts {comparison} (SELECT MAX(ts) FROM ${{self()}})`)}}\n"
        )
    };
    let path = "definitions/event_history.sqlx";
    let start = table("", ">");
    let base = project("settings-base", &[(path, &start)]);
    let keep = ["report", "event_history"];
    for (name, edited) in [
        ("filter", table("", ">=")),
        ("key", table(", uniqueKey: [\"event_id\"]", ">")),
        (
            "post",
            format!("{start}\npost_operations {{ DELETE FROM ${{self()}} WHERE ts IS NULL }}\n"),
        ),
    ] {
        let doc = verify_from(&base, name, &[(path, &edited)], &keep);
        assert_eq!(doc["verified"], false, "{name}: {doc:#}");
        assert_eq!(label(&doc, "event_history"), "unknown", "{name}");
        assert_eq!(label(&doc, "report"), "unchanged", "{name}");
    }
    // a comment is not a change
    let commented = format!("{start}-- later rows only\n");
    let doc = verify_from(&base, "comment", &[(path, &commented)], &keep);
    assert_eq!(doc["verified"], true, "{doc:#}");
}

/// The cycle is unchanged, but the head's output starts reading it. Nothing was established about
/// the cycle, so the output is not proven, even through a read that changes no rows.
#[test]
fn an_output_that_starts_reading_a_skipped_cycle_is_not_claimed_proven() {
    for (name, sql) in [
        (
            "new-read-unused",
            "config { type: \"table\" }\nWITH unused AS (SELECT * FROM ${ref(\"event_log\")})\n\
             SELECT order_id, amount FROM ${ref(\"stg_orders\")} WHERE amount > 0\n",
        ),
        (
            "new-read-true",
            "config { type: \"table\" }\nSELECT order_id, amount FROM ${ref(\"stg_orders\")}\n\
             WHERE amount > 0 AND (TRUE OR EXISTS(SELECT 1 FROM ${ref(\"event_watermark\")}))\n",
        ),
    ] {
        let doc = verify(name, &[(REPORT, sql)], &["report"]);
        assert_eq!(doc["verified"], false, "{name}: {doc:#}");
        assert_eq!(label(&doc, "report"), "unknown", "{name}: {doc:#}");
    }
}

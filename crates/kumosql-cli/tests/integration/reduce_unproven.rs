//! A move `reduce` can neither prove nor refute is not applied, and not a dead end either: its
//! files and a check query are under `unproven`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as Process;

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn project(name: &str, models: &[(&str, &str)]) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-reduce-unproven-tests")
        .join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("definitions")).unwrap();
    fs::write(
        dir.join("workflow_settings.yaml"),
        "defaultProject: shop\ndefaultDataset: reporting\n",
    )
    .unwrap();
    for table in ["orders", "stores"] {
        fs::write(
            dir.join(format!("definitions/{table}.sqlx")),
            format!(
                "config {{ type: \"declaration\", database: \"shop\", schema: \"raw\", \
                 name: \"{table}\" }}\n"
            ),
        )
        .unwrap();
    }
    for (model, sql) in models {
        fs::write(
            dir.join(format!("definitions/{model}.sqlx")),
            format!("config {{ type: \"table\" }}\n{sql}\n"),
        )
        .unwrap();
    }
    dir
}

fn reduce(dir: &Path, keep: &[&str], extra: &[&str]) -> Value {
    let mut command = Process::new(BIN);
    command.args(["--no-config", "reduce"]).arg(dir);
    for name in keep {
        command.args(["--keep", name]);
    }
    let out = command.args(extra).output().unwrap();
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)))
}

const BY_STORE: &str = "WITH src AS (SELECT * FROM ${ref(\"orders\")})\n\
    SELECT store_id, s.region, COUNT(*) AS orders FROM src JOIN ${ref(\"stores\")} s \
    USING (store_id) GROUP BY store_id, s.region";

const DISTINCT_IDS: &str = "WITH x AS (SELECT * FROM ${ref(\"orders\")}), y AS (SELECT * FROM x)\n\
    SELECT DISTINCT y.id FROM y RIGHT JOIN ${ref(\"stores\")} s USING (store_id)";

/// `model`'s rejected move is offered: not in the patch, with its new file and a check.
fn assert_offered(doc: &Value, model: &str, reason: &str) {
    assert_eq!(doc["verified"], true, "{doc:#}");
    assert!(
        doc["changed_files"].as_array().unwrap().is_empty(),
        "{doc:#}"
    );
    let unproven = doc["unproven"].as_array().expect("an unproven move");
    assert_eq!(unproven.len(), 1, "{doc:#}");
    let entry = &unproven[0];
    let key = format!("shop.reporting.{model}");
    assert_eq!(entry["moves"][0], format!("simplify {key}"), "{doc:#}");
    assert_eq!(entry["unproved"][0]["model"], key.as_str(), "{doc:#}");
    assert!(
        entry["unproved"][0]["reason"]
            .as_str()
            .unwrap()
            .contains(reason),
        "{doc:#}"
    );
    let file = &entry["files"][0];
    assert_eq!(file["path"], format!("definitions/{model}.sqlx"), "{doc:#}");
    assert!(!file["after"].as_str().unwrap().contains("WITH"), "{doc:#}");
    assert!(
        entry["diff"].as_str().unwrap().starts_with("diff "),
        "{doc:#}"
    );
    let check = entry["checks"][0]["sql"].as_str().unwrap();
    assert!(
        check.contains("kumosql_current") && check.contains("AS violations"),
        "{check}"
    );
}

#[test]
fn a_move_proved_but_not_admitted_comes_with_its_sql_and_check() {
    let dir = project("using", &[("by_store", BY_STORE)]);
    let doc = reduce(&dir, &["by_store"], &[]);
    assert_offered(&doc, "by_store", "does not admit");
}

#[test]
fn an_inconclusive_move_comes_with_its_sql_and_check_also_when_resumed() {
    let dir = project("distinct", &[("ids", DISTINCT_IDS)]);
    let doc = reduce(&dir, &["ids"], &[]);
    assert_offered(&doc, "ids", "structures differ");

    // a finished search resumed tries nothing again and still reports the move
    let state = dir.with_extension("state.json");
    let _ = fs::remove_file(&state);
    let resume = ["--resume", state.to_str().unwrap()];
    let first = reduce(&dir, &["ids"], &resume);
    let again = reduce(&dir, &["ids"], &resume);
    assert_offered(&again, "ids", "structures differ");
    assert_eq!(first["unproven"], again["unproven"]);
}

#[test]
fn a_move_rejected_for_another_reason_or_left_behind_is_not_offered() {
    // too large to prove within the cap: not a missing proof
    let dir = project("capped", &[("ids", DISTINCT_IDS)]);
    let doc = reduce(&dir, &["ids"], &["--max-sql-bytes", "20"]);
    assert_eq!(
        doc["rejections"]["by_reason"][0]["code"], "sql_too_large",
        "{doc:#}"
    );
    assert!(doc.get("unproven").is_none(), "{doc:#}");

    // merging two tables of different rows is inconclusive, but the search then folds both into
    // their readers: there is nothing left to merge
    let dir = project(
        "superseded",
        &[
            (
                "paid",
                "SELECT id, amount FROM ${ref(\"orders\")} WHERE status = 'paid'",
            ),
            (
                "open",
                "SELECT id, amount FROM ${ref(\"orders\")} WHERE status = 'open'",
            ),
            ("mart_paid", "SELECT id, amount FROM ${ref(\"paid\")}"),
            ("mart_open", "SELECT id, amount FROM ${ref(\"open\")}"),
        ],
    );
    let doc = reduce(&dir, &["mart_paid", "mart_open"], &[]);
    assert!(doc["rejected"].as_u64().unwrap() > 0, "{doc:#}");
    assert!(doc.get("unproven").is_none(), "{doc:#}");
}

//! `kumosql equivalence list|add|remove|suggest` through the real binary, over a crosswalk
//! folder of its own.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as Process;

use kumosql_cli::Command;
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

struct Store(PathBuf);

impl Store {
    fn new(name: &str) -> Store {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-equivalence")
            .join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        Store(dir)
    }

    fn run(&self, args: &[&str]) -> (Value, i32) {
        let out = Process::new(BIN)
            .current_dir(
                Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/project_reports"),
            )
            .arg("equivalence")
            .args(args)
            .args(["--offline", "--no-config", "--data-dir"])
            .arg(&self.0)
            // a mistake in the test must not reach the user's own crosswalk
            .env("KUMOSQL_HOME", self.0.join("unused"))
            .output()
            .unwrap();
        (
            serde_json::from_slice(&out.stdout).unwrap(),
            out.status.code().unwrap(),
        )
    }

    fn ok(&self, command: Command, args: &[&str]) -> Value {
        let (document, code) = self.run(args);
        assert_eq!(code, 0, "{document:#}");
        let schema: Value = serde_json::from_str(command.json_schema()).unwrap();
        jsonschema::meta::validate(&schema).unwrap();
        let errors: Vec<String> = jsonschema::validator_for(&schema)
            .unwrap()
            .iter_errors(&document)
            .map(|e| format!("{}: {e}", e.instance_path()))
            .collect();
        assert!(errors.is_empty(), "{errors:#?}\n{document:#}");
        document
    }

    fn refused(&self, args: &[&str]) -> String {
        let (document, code) = self.run(args);
        assert_eq!(code, 2, "{document:#}");
        document["error"]["message"].as_str().unwrap().to_string()
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn entries_are_saved_listed_and_removed() {
    let store = Store::new("lifecycle");
    let empty = store.ok(Command::EquivalenceList, &["list"]);
    assert_eq!(empty["count"], 0);
    assert!(!store.0.exists(), "listing creates nothing");

    let equal = store.ok(
        Command::EquivalenceAdd,
        &[
            "add",
            "new.orders",
            "old.orders",
            "order_id=id",
            "--verified-at",
            "2026-12-01",
        ],
    );
    assert_eq!(equal["file"], "equivalences.json");
    assert_eq!(equal["assumed_by_proofs"], true);
    assert_eq!(equal["added"]["columns"], json!([["order_id", "id"]]));
    let differs = store.ok(
        Command::EquivalenceAdd,
        &[
            "add",
            "new.orders",
            "old.totals",
            "net=total",
            "--status",
            "differs",
            "--explanation",
            "net of tax",
        ],
    );
    assert_eq!(differs["file"], "crosswalk.json");
    assert_eq!(differs["assumed_by_proofs"], false);
    store.ok(
        Command::EquivalenceAdd,
        &["add", "-", "old.gone", "--status", "missing"],
    );

    let all = store.ok(Command::EquivalenceList, &["list"]);
    assert_eq!(all["count"], 3);
    let one = store.ok(
        Command::EquivalenceList,
        &["list", "--table", "old.orders", "--column", "id"],
    );
    assert_eq!(one["count"], 1);
    assert_eq!(one["entries"][0]["counterpart"], "new.orders");
    assert_eq!(
        one["entries"][0]["column_matches"][0]["left_column"],
        "order_id"
    );
    let missing = store.ok(Command::EquivalenceList, &["list", "--status", "missing"]);
    assert_eq!(
        missing["entries"][0]["label"],
        "old.gone has no counterpart"
    );

    let removed = store.ok(Command::EquivalenceRemove, &["remove", "old.orders"]);
    assert_eq!(removed["removed"][0]["left"], "new.orders");
    assert!(store
        .refused(&["remove", "old.orders"])
        .contains("no saved entry"));
    assert_eq!(store.ok(Command::EquivalenceList, &["list"])["count"], 2);
}

#[test]
fn a_contradiction_a_bad_entry_and_a_damaged_file_change_nothing() {
    let store = Store::new("refused");
    store.ok(
        Command::EquivalenceAdd,
        &["add", "new.a", "old.a", "--whole"],
    );
    let saved = fs::read_to_string(store.0.join("equivalences.json")).unwrap();
    assert!(store
        .refused(&["add", "other.a", "old.a", "--whole"])
        .contains("already has an equivalence"));
    assert!(store
        .refused(&["add", "new.b", "old.b", "id"])
        .contains("LEFTCOL=RIGHTCOL"));
    assert!(store
        .refused(&["add", "new.b", "old.b"])
        .contains("list the columns"));
    assert_eq!(
        fs::read_to_string(store.0.join("equivalences.json")).unwrap(),
        saved
    );

    // a file edited by hand into something unreadable is reported, never overwritten
    let damaged = "[{\"left\": \"new.c\"}]";
    fs::write(store.0.join("crosswalk.json"), damaged).unwrap();
    for args in [
        &["list"][..],
        &["add", "new.d", "old.d", "x=y", "--status", "differs"][..],
        &["remove", "old.a"][..],
    ] {
        let message = store.refused(args);
        assert!(message.contains("entry 1 of crosswalk.json"), "{message}");
    }
    assert_eq!(
        fs::read_to_string(store.0.join("crosswalk.json")).unwrap(),
        damaged
    );
}

#[test]
fn a_suggestion_carries_the_command_that_saves_it() {
    let store = Store::new("suggest");
    let args = [
        "suggest",
        "project",
        "--schema",
        "schema.sql",
        "--left",
        "north_orders",
        "--right",
        "south_orders,daily_sales",
    ];
    let found = store.ok(Command::EquivalenceSuggest, &args);
    assert!(!store.0.exists(), "nothing is saved");
    let best = &found["suggestions"][0];
    assert_eq!(best["right_table"], "shop.reports.south_orders");
    assert_eq!(best["already_declared"], false);
    // the two read the same columns under different filters, so equality is not proposed
    let hint = best["command_hint"].as_str().unwrap();
    assert!(hint.contains("--status differs --data-dir "), "{hint}");

    // run the hint: its words are plain, except the folder, which `ok` adds itself
    let words: Vec<&str> = hint
        .strip_prefix("kumosql equivalence ")
        .unwrap()
        .split(" --data-dir ")
        .next()
        .unwrap()
        .split(' ')
        .collect();
    store.ok(Command::EquivalenceAdd, &words);
    let again = store.ok(Command::EquivalenceSuggest, &args);
    assert_eq!(again["suggestions"][0]["already_declared"], true);

    assert!(store
        .refused(&["suggest", "project", "--left", "nowhere", "--right", "orders"])
        .contains("matches no table"));
    assert!(store
        .refused(&[
            "suggest",
            "project",
            "--left",
            "a",
            "--right",
            "b",
            "--min-score",
            "2"
        ])
        .contains("--min-score"));
}

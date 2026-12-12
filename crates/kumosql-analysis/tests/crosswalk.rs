//! The crosswalk: saved equivalence entries with a status (`equivalences.json` /
//! `crosswalk.json`), looking them up, suggesting new ones from column meanings, and reading
//! them as a reconcile crosswalk (`--map saved`, `--map FILE`).
//!
//! Tests that persist declarations use their own data folder.

use std::path::Path;

use kumosql_analysis::crosswalk::*;
use kumosql_analysis::data_profile::{table_from_records, LocalExecutor, Record};
use kumosql_analysis::equivalences::{self, validate_candidate, Equivalence};
use kumosql_analysis::reconcile::*;
use kumosql_analysis::reconcile_rules::{parse_rule, KnownDiffRule};
use kumosql_pipeline::{load_sqlx_project, Pipeline};
use serde_json::{json, Value as Json};

fn write(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn add(dir: &Path, item: Json) -> Equivalence {
    equivalences::add(dir, &item).unwrap_or_else(|e| panic!("{item}: {e}"))
}

fn statuses(items: &[Equivalence]) -> Vec<&str> {
    items.iter().map(|i| i.status.as_str()).collect()
}

#[test]
fn candidate_validation_checks_rewrites_in_memory() {
    let whole = |left: &str, right: &str| Equivalence::equal(left, right, &[], true);
    let first = whole("demo.ds.a", "demo.ds.b");
    let mut entries = vec![validate_candidate(&[], &first).unwrap()];
    let reverse = whole("demo.ds.b", "demo.ds.a");
    let err = validate_candidate(&entries, &reverse).unwrap_err();
    assert!(err.0.contains("already defined through"));
    let repeated = whole("demo.ds.c", "demo.ds.b");
    let err = validate_candidate(&entries, &repeated).unwrap_err();
    assert!(err.0.contains("already has an equivalence"));
    let second = validate_candidate(&entries, &whole("demo.ds.b", "demo.ds.c")).unwrap();
    entries.push(second);
    assert!(validate_candidate(&entries, &whole("demo.ds.c", "demo.ds.a")).is_err());
    assert!(validate_candidate(&entries, &whole("demo.ds.c", "demo.ds.d")).is_ok());
}

#[test]
fn candidate_validation_checks_all_statuses_and_column_mappings() {
    let whole = Equivalence::equal("a", "b", &[], true);
    let differs = equivalences::parse(&json!({
        "left": "b", "right": "a", "status": "differs", "columns": [["y", "x"]]
    }))
    .unwrap();
    let missing = equivalences::parse(&json!({
        "left": "a", "right": "b", "status": "missing", "columns": [["x", null]]
    }))
    .unwrap();
    let lonely = equivalences::parse(&json!({"left": "b", "status": "missing"})).unwrap();
    for (old, new) in [
        (&whole, &differs),
        (&whole, &missing),
        (&whole, &lonely),
        (&differs, &missing),
    ] {
        assert!(validate_candidate(std::slice::from_ref(old), new).is_err());
        assert!(validate_candidate(std::slice::from_ref(new), old).is_err());
    }
    let disjoint = Equivalence::equal("a", "b", &[("id", "id")], false);
    assert!(validate_candidate(&[missing], &disjoint).is_ok());
    for pairs in [[("x", "y"), ("X", "z")], [("x", "y"), ("z", "Y")]] {
        let duplicate = Equivalence::equal("a", "b", &pairs, false);
        let err = validate_candidate(&[], &duplicate).unwrap_err();
        assert!(err.0.contains("listed twice"));
    }
}

#[test]
fn candidate_validation_enforces_limits_before_saving() {
    let entries: Vec<_> = (0..equivalences::MAX_DECLARATIONS)
        .map(|i| Equivalence::equal("a", &format!("b{i}"), &[], true))
        .collect();
    let mut next = Equivalence::equal("a", "c", &[], true);
    assert!(validate_candidate(&entries[1..], &next).is_ok());
    let err = validate_candidate(&entries, &next).unwrap_err();
    assert!(err.0.contains("too many equivalences"));
    next.evidence = Some("e".repeat(equivalences::MAX_EVIDENCE + 1));
    assert!(validate_candidate(&[], &next).is_err());
}

// --------------------------------------------------------------------- the store

#[test]
fn entries_keep_status_explanation_evidence_and_date_and_round_trip() {
    let home = tempfile::tempdir().unwrap();
    let d = home.path();
    let equal = add(
        d,
        json!({"left": "p.d.a", "right": "p.d.b", "columns": [["x", "y"]],
               "evidence": "https://example.test/check", "verified_at": "2026-11-20"}),
    );
    let differs = add(
        d,
        json!({"left": "p.d.a", "right": "p.d.b", "columns": [["ts", "ts_est"]], "status": "differs",
               "explanation": "timezone_utc_vs_est", "evidence": "SELECT COUNT(*) FROM a JOIN b USING (id)\nWHERE a.ts != b.ts_est"}),
    );
    let column = add(
        d,
        json!({"left": "p.d.a", "right": "p.d.b", "columns": [["legacy", null]], "status": "missing"}),
    );
    let other_side = add(
        d,
        json!({"left": "p.d.a", "right": "p.d.b", "columns": [["", "extra"]], "status": "MISSING"}),
    );
    let table = add(
        d,
        json!({"left": "p.d.old_report", "right": "-", "status": "missing", "verified_at": "2026-11-21"}),
    );
    assert_eq!(
        (
            equal.status.as_str(),
            equal.explanation.as_deref(),
            equal.verified_at.as_deref()
        ),
        ("equal", None, Some("2026-11-20"))
    );
    assert_eq!(differs.explanation.as_deref(), Some("timezone_utc_vs_est"));
    assert_eq!(column.columns, vec![(Some("legacy".into()), None)]);
    assert_eq!(other_side.columns, vec![(None, Some("extra".into()))]);
    assert_eq!(
        (table.left.as_deref(), table.right.as_deref()),
        (Some("p.d.old_report"), None)
    );
    assert_eq!(table.label(), "p.d.old_report has no counterpart");
    assert_eq!(column.label(), "p.d.a.legacy has no counterpart in p.d.b");
    assert_eq!(
        differs.label(),
        "p.d.a differs from p.d.b (ts vs ts_est) [timezone_utc_vs_est]"
    );
    assert_eq!(equal.label(), "p.d.a ≡ p.d.b (x = y)");

    assert_eq!(
        equivalences::load(d),
        vec![equal.clone()],
        "what a proof may assume"
    );
    assert_eq!(
        equivalences::load_all(d),
        vec![equal, differs, column, other_side, table]
    );
    let read = |name: &str| -> Json {
        serde_json::from_str(&std::fs::read_to_string(d.join(name)).unwrap()).unwrap()
    };
    let proof = read(equivalences::EQUAL_FILE);
    assert_eq!(
        proof
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["status"].clone())
            .collect::<Vec<_>>(),
        vec![json!("equal")]
    );
    let records = read(equivalences::CROSSWALK_FILE);
    assert_eq!(
        records
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["status"].clone())
            .collect::<Vec<_>>(),
        vec![
            json!("differs"),
            json!("missing"),
            json!("missing"),
            json!("missing")
        ]
    );
    for item in equivalences::load_all(d) {
        assert_eq!(equivalences::parse(&item.to_json()).unwrap(), item);
    }
    // KumoSQL writes the store with one-space indentation; the keys are the shared format.
    let text = std::fs::read_to_string(d.join(equivalences::EQUAL_FILE)).unwrap();
    assert!(text.starts_with("[\n {\n  \""), "{text}");
    let keys: Vec<String> = proof[0].as_object().unwrap().keys().cloned().collect();
    assert_eq!(
        keys,
        [
            "columns",
            "evidence",
            "explanation",
            "left",
            "right",
            "status",
            "verified_at",
            "whole"
        ]
    );
}

#[test]
fn files_written_by_kumosql_and_the_ui_read_alike() {
    let home = tempfile::tempdir().unwrap();
    let d = home.path();
    // Python's json.dump(..., indent=1), from before statuses existed
    std::fs::write(
        d.join(equivalences::EQUAL_FILE),
        "[\n {\n  \"left\": \"p.d.a\",\n  \"right\": \"p.d.b\",\n  \"columns\": [\n   [\n    \"x\",\n    \"y\"\n   ]\n  ],\n  \"whole\": false\n }\n]",
    )
    .unwrap();
    // the local UI's compact writer
    std::fs::write(
        d.join(equivalences::CROSSWALK_FILE),
        r#"[{"left":"p.d.a","right":"p.d.b","columns":[["ts","ts_est"]],"whole":false,"status":"differs","explanation":"tz","evidence":null,"verified_at":null}]"#,
    )
    .unwrap();
    let all = equivalences::load_all(d);
    assert_eq!(statuses(&all), ["equal", "differs"]);
    assert_eq!(
        all[0],
        Equivalence::equal("p.d.a", "p.d.b", &[("x", "y")], false)
    );
    let listing = equivalences::listing(d);
    assert_eq!(listing["equivalences"][0]["label"], "p.d.a ≡ p.d.b (x = y)");
    assert_eq!(
        listing["crosswalk"][0]["label"],
        "p.d.a differs from p.d.b (ts vs ts_est) [tz]"
    );
}

#[test]
fn a_difference_written_into_the_proof_file_by_hand_is_not_assumed() {
    let home = tempfile::tempdir().unwrap();
    let d = home.path();
    std::fs::write(
        d.join(equivalences::EQUAL_FILE),
        json!([
            {"left": "p.d.a", "right": "p.d.b", "columns": [["x", "y"]], "status": "differs"},
            {"left": "p.d.a", "right": "p.d.c", "columns": [["x", "y"]]},
        ])
        .to_string(),
    )
    .unwrap();
    let rights: Vec<String> = equivalences::load(d)
        .into_iter()
        .filter_map(|i| i.right)
        .collect();
    assert_eq!(rights, ["p.d.c"]);
    // a file that does not parse as a whole reads as no entries, never a guess
    std::fs::write(d.join(equivalences::EQUAL_FILE), "[{\"left\": 1}]").unwrap();
    assert!(equivalences::load(d).is_empty());
}

#[test]
fn bad_entries_are_refused_and_nothing_is_saved() {
    let home = tempfile::tempdir().unwrap();
    let d = home.path();
    let long_rule = "r".repeat(121);
    let long_evidence = "e".repeat(4001);
    for bad in [
        json!({"left": "p.d.a", "right": "p.d.b", "columns": [["x", "y"]], "status": "maybe"}),
        json!({"left": "p.d.a", "right": "p.d.b", "columns": [["x", "y"]], "status": 1}),
        json!({"left": "p.d.a", "right": "p.d.b", "columns": [["x", "y"]], "verified_at": "2026-02-30"}),
        json!({"left": "p.d.a", "right": "p.d.b", "columns": [["x", "y"]], "verified_at": "2026/01/01"}),
        json!({"left": "p.d.a", "right": "p.d.b", "columns": [["x", "y"]], "verified_at": "26-1-1"}),
        json!({"left": "p.d.a", "right": "p.d.b", "columns": [["x", "y"]], "verified_at": 20260101}),
        json!({"left": "p.d.a", "right": "p.d.b", "columns": [["x", "y"]], "explanation": "an equal pair has no known difference"}),
        json!({"left": "p.d.a", "right": "p.d.b", "columns": [["x", "y"]], "status": "differs", "explanation": "two\nlines"}),
        json!({"left": "p.d.a", "right": "p.d.b", "columns": [["x", "y"]], "status": "differs", "explanation": long_rule}),
        json!({"left": "p.d.a", "right": "p.d.b", "columns": [["x", "y"]], "evidence": long_evidence}),
        json!({"left": "p.d.a", "right": "p.d.b", "columns": [["x", "y"]], "evidence": 5}),
        json!({"left": "p.d.a", "right": "p.d.b", "status": "differs", "whole": true}),
        json!({"left": "p.d.a", "right": "p.d.b", "columns": [["x", "y"]], "status": "differs", "whole": true}),
        json!({"left": "-", "right": null, "status": "missing"}),
        json!({"left": "p.d.a", "right": "p.d.b", "status": "missing"}),
        json!({"left": "p.d.a", "right": "p.d.b", "columns": [["x", "y"]], "status": "missing"}),
        json!({"left": "p.d.a", "right": "p.d.b", "columns": [["", null]], "status": "missing"}),
        json!({"left": "p.d.a", "right": null, "columns": [["x", null]], "status": "missing"}),
        json!({"left": "p.d.a", "right": "-", "columns": [["x", "y"]]}),
        json!({"left": "p.d.a", "right": "p.d.b", "columns": [["x", ""]]}),
        json!({"left": "p.d.a", "right": "p.d.a", "columns": [["x", "y"]]}),
        json!({"left": "p.d.a", "right": "p.d.b", "columns": [["x", "y"], ["x", "z"]]}),
        json!({"left": "p.d.a", "right": "p.d.b"}),
    ] {
        assert!(equivalences::add(d, &bad).is_err(), "{bad}");
    }
    assert!(equivalences::load_all(d).is_empty());
    assert!(!d.join(equivalences::EQUAL_FILE).exists());
}

#[test]
fn contradicting_or_repeated_entries_are_refused() {
    let home = tempfile::tempdir().unwrap();
    let d = home.path();
    let first = add(
        d,
        json!({"left": "p.d.a", "right": "p.d.b", "columns": [["id", "order_id"]], "whole": true}),
    );
    for contradiction in [
        json!({"left": "p.d.a", "right": "p.d.b", "columns": [["ts", "ts"]], "status": "differs"}),
        json!({"left": "p.d.b", "right": "p.d.a", "columns": [["ts", "ts"]], "status": "differs"}),
        json!({"left": "p.d.a", "right": "p.d.b", "columns": [["extra", null]], "status": "missing"}),
        json!({"left": "p.d.b", "right": "-", "status": "missing"}),
        json!({"left": "p.d.x", "right": "p.d.b", "columns": [["q", "q"]]}), // one equal per right table
        json!({"left": "p.d.b", "right": "p.d.a", "columns": [["q", "q"]]}), // a cycle
    ] {
        let candidate = equivalences::parse(&contradiction).unwrap();
        let expected = validate_candidate(std::slice::from_ref(&first), &candidate).unwrap_err();
        assert_eq!(
            equivalences::add(d, &contradiction).unwrap_err(),
            expected,
            "{contradiction}"
        );
    }
    add(
        d,
        json!({"left": "p.d.c", "right": "p.d.d", "columns": [["x", "y"]]}),
    );
    add(
        d,
        json!({"left": "p.d.c", "right": "p.d.d", "columns": [["ts", "ts_est"]], "status": "differs"}),
    );
    add(
        d,
        json!({"left": "p.d.c", "right": "p.d.d", "status": "differs", "explanation": "test_rows_dropped"}),
    );
    for repeat in [
        json!({"left": "p.d.c", "right": "p.d.d", "columns": [["ts", "ts2"]], "status": "differs"}),
        json!({"left": "p.d.d", "right": "p.d.c", "columns": [["y", "x"]], "status": "differs"}),
        json!({"left": "p.d.c", "right": "p.d.d", "status": "differs"}),
    ] {
        assert!(equivalences::add(d, &repeat).is_err(), "{repeat}");
    }
    add(
        d,
        json!({"left": "p.d.lonely", "right": null, "status": "missing"}),
    );
    assert!(equivalences::add(
        d,
        &json!({"left": "p.d.lonely", "right": null, "status": "missing"})
    )
    .is_err());
    assert!(equivalences::add(
        d,
        &json!({"left": "p.d.lonely", "right": "p.d.e", "columns": [["x", "y"]]})
    )
    .is_err());
    add(
        d,
        json!({"left": "p.d.g", "right": "p.d.h", "columns": [["ts", "ts"]], "status": "differs"}),
    );
    assert!(
        equivalences::add(
            d,
            &json!({"left": "p.d.g", "right": "p.d.h", "whole": true})
        )
        .is_err(),
        "a whole-table declaration over a pair with a recorded difference"
    );
    assert_eq!(equivalences::load_all(d).len(), 6);
}

#[test]
fn remove_by_status_and_left_table_and_one_entry_at_a_time() {
    let home = tempfile::tempdir().unwrap();
    let d = home.path();
    add(
        d,
        json!({"left": "p.d.a", "right": "p.d.b", "columns": [["x", "y"]]}),
    );
    add(
        d,
        json!({"left": "p.d.a", "right": "p.d.b", "columns": [["ts", "ts"]], "status": "differs"}),
    );
    add(
        d,
        json!({"left": "p.d.c", "right": "p.d.b", "columns": [["z", null]], "status": "missing"}),
    );
    add(
        d,
        json!({"left": "p.d.gone", "right": null, "status": "missing"}),
    );
    assert!(equivalences::remove(d, "p.d.b", None, Some("equal")).unwrap());
    assert_eq!(
        statuses(&equivalences::load_all(d)),
        ["differs", "missing", "missing"]
    );
    assert!(!equivalences::remove(d, "p.d.b", Some("p.d.x"), None).unwrap());
    assert!(equivalences::remove(d, "p.d.b", Some("p.d.c"), Some("missing")).unwrap());
    assert!(equivalences::remove(d, "p.d.gone", None, Some("missing")).unwrap());
    let labels: Vec<String> = equivalences::load_all(d)
        .iter()
        .map(Equivalence::label)
        .collect();
    assert_eq!(labels, ["p.d.a differs from p.d.b (ts vs ts)"]);
    let entry = equivalences::load_all(d)[0].to_json();
    assert!(equivalences::remove_entry(d, &entry).unwrap());
    assert!(!equivalences::remove_entry(d, &entry).unwrap());
    assert!(equivalences::load_all(d).is_empty());
    assert!(equivalences::remove(d, "p.d.b", None, Some("sometimes")).is_err());
}

// ---------------------------------------------------------------------- lookup

#[test]
fn lookup_by_table_column_and_status() {
    let home = tempfile::tempdir().unwrap();
    let d = home.path();
    add(
        d,
        json!({"left": "proj.raw.orders", "right": "raw.orders_v2", "columns": [["id", "order_id"]], "whole": true}),
    );
    add(
        d,
        json!({"left": "proj.raw.orders", "right": "proj.raw.orders_v3", "columns": [["ts", "ts_est"]],
               "status": "differs", "explanation": "timezone_utc_vs_est"}),
    );
    add(
        d,
        json!({"left": "proj.raw.legacy", "right": null, "status": "missing"}),
    );
    let look =
        |t: Option<&str>, c: Option<&str>, s: Option<&str>| crosswalk_lookup(d, t, c, s).unwrap();

    let by_short = look(Some("orders"), None, None);
    let rows: Vec<(Json, Json, Json)> = by_short
        .iter()
        .map(|e| {
            (
                e["right"].clone(),
                e["matched_on"].clone(),
                e["counterpart"].clone(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        vec![
            (
                json!("raw.orders_v2"),
                json!("left"),
                json!("raw.orders_v2")
            ),
            (
                json!("proj.raw.orders_v3"),
                json!("left"),
                json!("proj.raw.orders_v3")
            ),
        ]
    );
    // a longer spelling finds an entry saved under a shorter one, and the other way round
    assert_eq!(
        look(Some("proj.raw.orders_v2"), None, None)[0]["counterpart"],
        "proj.raw.orders"
    );
    assert_eq!(look(Some("orders_v3"), None, None)[0]["status"], "differs");
    assert_eq!(
        look(Some("orders"), None, Some("differs"))[0]["explanation"],
        "timezone_utc_vs_est"
    );
    assert!(look(Some("raw.orders_v9"), None, None).is_empty());

    let renamed = look(Some("orders_v2"), Some("order_id"), None);
    assert_eq!(
        renamed[0]["column_matches"],
        json!([{"left_column": "id", "right_column": "order_id", "implied": false}])
    );
    let same_name = look(Some("orders_v2"), Some("amt"), None);
    assert_eq!(
        same_name[0]["column_matches"],
        json!([{"left_column": "amt", "right_column": "amt", "implied": true}]),
        "a whole-table declaration keeps other names"
    );
    let ts: Vec<Json> = look(Some("orders"), Some("ts"), None)
        .iter()
        .map(|e| e["status"].clone())
        .collect();
    assert_eq!(ts, [json!("equal"), json!("differs")]);
    assert_eq!(look(None, Some("ts_est"), None).len(), 1);
    assert!(
        look(Some("orders_v2"), Some("id"), None).is_empty(),
        "renamed away: orders_v2 has order_id, not id"
    );
    let legacy = &look(Some("legacy"), None, None)[0];
    assert_eq!(
        (
            &legacy["label"],
            &legacy["matched_on"],
            &legacy["counterpart"]
        ),
        (
            &json!("proj.raw.legacy has no counterpart"),
            &json!("left"),
            &Json::Null
        )
    );
    assert_eq!(look(None, None, None).len(), 3);
    assert_eq!(look(None, None, Some("missing")).len(), 1);
    let pairs = counterparts(d, "proj.raw.orders_v2", "order_id").unwrap();
    assert_eq!(pairs[0]["counterpart_table"], "proj.raw.orders");
    assert_eq!(pairs[0]["counterpart_column"], "id");
    assert_eq!(pairs[0]["column"], "order_id");
}

// ------------------------------------------------------------------ reconcile

fn records(columns: &[&str], rows: &[Vec<Json>]) -> Vec<Record> {
    rows.iter()
        .map(|r| {
            columns
                .iter()
                .map(|c| c.to_string())
                .zip(r.iter().cloned())
                .collect()
        })
        .collect()
}

fn orders() -> LocalExecutor {
    let mut ex = LocalExecutor::new();
    let n = Json::Null;
    let mut put = |name: &str, columns: &[&str], rows: Vec<Vec<Json>>| {
        let (nodes, table) = table_from_records(&records(columns, &rows));
        ex.add_table(name, nodes, table);
    };
    put(
        "orders_v1",
        &["order_id", "status", "amount", "note"],
        vec![
            vec![json!(1), json!("paid"), json!(10.0), json!("a")],
            vec![json!(2), json!("paid"), json!(20.0), n.clone()],
            vec![json!(3), json!("refunded"), json!(30.0), json!("c")],
            vec![json!(4), json!("paid"), n.clone(), json!("d")],
            vec![json!(5), json!("paid"), json!(50.0), json!("e")],
            vec![json!(6), json!("test"), json!(60.0), json!("f")],
            vec![json!(7), json!("paid"), json!(70.0), json!("g")],
        ],
    );
    put(
        "orders_v2",
        &["order_id", "status", "amount_usd", "note"],
        vec![
            vec![json!(1), json!("paid"), json!(10.0), json!("a")],
            vec![json!(2), json!("paid"), json!(20.0), n.clone()],
            vec![json!(3), json!("refunded"), json!(0.0), json!("c")],
            vec![json!(4), json!("paid"), n.clone(), json!("d")],
            vec![json!(5), json!("PAID"), json!(50.0), json!("e")],
            vec![json!(8), json!("paid"), json!(80.0), json!("h")],
        ],
    );
    ex
}

fn rule(name: &str, predicate: &str) -> KnownDiffRule {
    parse_rule(
        &json!({"name": name, "predicate": predicate, "verified_at": "2026-11-01", "verified_count": 1}),
        None,
    )
    .unwrap()
}

fn run(
    ex: &mut LocalExecutor,
    left: &str,
    right: &str,
    walk: Crosswalk,
    rules: Vec<KnownDiffRule>,
) -> Json {
    let options = ReconcileOptions {
        crosswalk: Some(walk),
        rules,
        ..ReconcileOptions::default()
    };
    reconcile(left, right, &["order_id"], ex, &options)
        .unwrap()
        .to_json()
}

/// `(left, right, status, explanation, missing)` of each link.
type LinkRow = (Option<String>, Option<String>, String, String, bool);

fn links(walk: &Crosswalk) -> Vec<LinkRow> {
    walk.links
        .iter()
        .map(|l| {
            (
                l.left.clone(),
                l.right.clone(),
                l.status.clone(),
                l.explanation.clone(),
                l.missing(),
            )
        })
        .collect()
}

fn s(text: &str) -> Option<String> {
    Some(text.to_string())
}

#[test]
fn saved_equivalences_are_a_crosswalk() {
    let home = tempfile::tempdir().unwrap();
    let d = home.path();
    add(
        d,
        json!({"left": "orders_v1", "right": "orders_v2", "columns": [["amount", "amount_usd"]]}),
    );
    let mut ex = orders();
    // `--map saved` read before the sides are known is finished by the plan with their names
    let pending = load_crosswalk_spec("saved", d, None, None).unwrap();
    let data = run(&mut ex, "orders_v1", "orders_v2", pending.clone(), vec![]);
    assert_eq!(
        data["column_map"],
        json!({"amount": "amount_usd"}),
        "{data}"
    );
    assert_eq!(data["crosswalk"], "saved");
    let reverse = run(&mut ex, "orders_v2", "orders_v1", pending, vec![]);
    assert_eq!(reverse["column_map"], json!({"amount_usd": "amount"}));
    let walk = saved_crosswalk(d, Some("a"), Some("b")).unwrap();
    assert!(walk.links.is_empty() && walk.notes[0].contains("no saved equivalence"));
}

#[test]
fn saved_differs_and_missing_records_join_the_saved_crosswalk() {
    let home = tempfile::tempdir().unwrap();
    let d = home.path();
    add(
        d,
        json!({"left": "orders_v1", "right": "orders_v2", "columns": [["amount", "amount_usd"]]}),
    );
    add(
        d,
        json!({"left": "orders_v2", "right": "orders_v1", "columns": [["status", "status"]],
               "status": "differs", "explanation": "shouting"}),
    );
    add(
        d,
        json!({"left": "orders_v1", "right": "orders_v2", "columns": [["note", null]], "status": "missing",
               "explanation": "notes_dropped"}),
    );
    let walk = load_crosswalk_spec("saved", d, Some("orders_v1"), Some("orders_v2")).unwrap();
    assert_eq!(
        links(&walk),
        vec![
            (
                s("amount"),
                s("amount_usd"),
                "equal".into(),
                "".into(),
                false
            ),
            (
                s("status"),
                s("status"),
                "differs".into(),
                "shouting".into(),
                false
            ),
            (
                s("note"),
                None,
                "missing".into(),
                "notes_dropped".into(),
                true
            ),
        ]
    );
    let mut ex = orders();
    let rules = vec![
        rule("refunds_zeroed", "l.status = 'refunded' AND r.amount = 0"),
        rule("test_orders", "status = 'test'"),
        rule("shouting", "l.status != r.status"),
    ];
    let data = run(&mut ex, "orders_v1", "orders_v2", walk, rules);
    assert_eq!(data["crosswalk"], "saved");
    assert_eq!(data["column_map"], json!({"amount": "amount_usd"}));
    assert_eq!(data["compared_columns"], json!(["status", "amount"]));
    assert_eq!(
        data["skipped_columns"],
        json!([{"column": "note", "side": "left", "reason": "missing", "explanation": "notes_dropped"}])
    );
    assert_eq!(
        data["right_only_columns"],
        json!(["note"]),
        "the record names the left column only"
    );
    assert_eq!(
        data["column_explanations"],
        json!({"status": "shouting", "note": "notes_dropped"})
    );
    let shouting = data["rules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "shouting")
        .unwrap();
    assert_eq!(shouting["matched_rows"], 1, "order 5: PAID vs paid");
    let notes: Vec<&str> = data["notes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n.as_str().unwrap())
        .collect();
    let notes = notes.join(" | ");
    assert!(notes.contains("saved equivalence"), "{notes}");
    assert!(notes.contains("columns mapped by the saved crosswalk record"));
    assert!(notes.contains("columns skipped by the saved crosswalk record"));
    assert_eq!(
        statuses(&equivalences::load(d)),
        ["equal"],
        "what a proof may assume is unchanged"
    );
    let reverse = saved_crosswalk(d, Some("orders_v2"), Some("orders_v1")).unwrap();
    let pairs: Vec<(Option<String>, Option<String>)> = reverse
        .links
        .iter()
        .map(|l| (l.left.clone(), l.right.clone()))
        .collect();
    assert_eq!(
        pairs,
        vec![
            (s("amount_usd"), s("amount")),
            (s("status"), s("status")),
            (None, s("note"))
        ]
    );
}

#[test]
fn saved_records_without_columns_and_ambiguous_names_are_said_not_guessed() {
    let home = tempfile::tempdir().unwrap();
    let d = home.path();
    add(
        d,
        json!({"left": "proj.old.weekly", "right": null, "status": "missing", "explanation": "retired"}),
    );
    add(
        d,
        json!({"left": "proj.old.daily", "right": "proj.mart.daily", "status": "differs", "explanation": "rebuilt"}),
    );
    let lonely = saved_crosswalk(d, Some("old.weekly"), Some("mart.weekly")).unwrap();
    assert!(lonely.links.is_empty());
    assert_eq!(
        lonely.notes,
        [
            "the saved crosswalk records proj.old.weekly as having no counterpart",
            "no saved equivalence or crosswalk record links these two tables; columns are matched by name"
        ]
    );
    let whole = saved_crosswalk(d, Some("proj.old.daily"), Some("proj.mart.daily")).unwrap();
    assert!(
        whole.links.is_empty() && whole.notes[0].contains("correspond but hold different rows")
    );
    add(
        d,
        json!({"left": "p1.ds.orders_v1", "right": "p1.ds.orders_v2", "columns": [["amount", "amount_usd"]]}),
    );
    add(
        d,
        json!({"left": "p2.ds.orders_v1", "right": "p2.ds.orders_v2", "columns": [["amount", "total"]]}),
    );
    let error = saved_crosswalk(d, Some("orders_v1"), Some("orders_v2")).unwrap_err();
    assert!(
        error.to_string().contains("more than one pair of tables"),
        "{error}"
    );
    let exact = saved_crosswalk(d, Some("p2.ds.orders_v1"), Some("p2.ds.orders_v2")).unwrap();
    assert_eq!(links(&exact)[0].0, s("amount"));
    assert_eq!(links(&exact)[0].1, s("total"));
    let query = saved_crosswalk(d, None, None).unwrap();
    assert!(query.links.is_empty() && query.notes[0].contains("none applied"));
    // a --left or --right query: the deferred `saved` finishes with no table names the same way
    let pending = load_crosswalk_spec("saved", d, None, None).unwrap();
    let resolved = resolve_crosswalk(&pending, None, None).unwrap();
    assert!(resolved.notes[0].contains("none applied"));
}

#[test]
fn a_crosswalk_file_maps_skips_missing_columns_and_names_explanations() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("crosswalk.yml");
    std::fs::write(
        &path,
        "\n- left: proj.ds.other_a\n  right: proj.ds.other_b\n  columns: [[status, other_status]]\n- left: orders_v2\n  right: orders_v1\n  columns:\n    - [amount_usd, amount]\n    - {left: note, right: note, status: missing, explanation: notes_dropped}\n",
    )
    .unwrap();
    let mut ex = orders();
    // read without the table names (as the command line does), finished by the plan
    let walk = load_crosswalk(&path, None, None).unwrap();
    assert!(walk.pending.is_some());
    let data = run(
        &mut ex,
        "orders_v1",
        "orders_v2",
        walk,
        vec![rule("notes_dropped", "l.order_id > 0")],
    );
    assert_eq!(
        data["column_map"],
        json!({"amount": "amount_usd"}),
        "the reversed entry applies the other way round: {data}"
    );
    assert_eq!(
        data["skipped_columns"],
        json!([{"column": "note", "side": "left", "reason": "missing", "explanation": "notes_dropped"},
               {"column": "note", "side": "right", "reason": "missing", "explanation": "notes_dropped"}])
    );
    assert_eq!(data["right_only_columns"], json!([]));
    assert_eq!(
        data["column_explanations"],
        json!({"note": "notes_dropped"})
    );
    assert!(data["notes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n.as_str().unwrap().contains("other tables did not apply")));
    // a plain {left column: right column} mapping
    let json_path = dir.path().join("crosswalk.json");
    std::fs::write(
        &json_path,
        json!({"amount": "amount_usd", "note": null}).to_string(),
    )
    .unwrap();
    let data = run(
        &mut ex,
        "orders_v1",
        "orders_v2",
        load_crosswalk(&json_path, None, None).unwrap(),
        vec![],
    );
    assert_eq!(data["column_map"], json!({"amount": "amount_usd"}));
    assert_eq!(data["skipped_columns"][0]["column"], "note");
    // the older Rust shape, a mapping with `links`, still reads
    let legacy = crosswalk_from_data(
        &json!({"left_table": "orders_v1", "links": [{"left": "amount", "right": "amount_usd"}]}),
        "legacy",
        Some("orders_v1"),
        Some("orders_v2"),
    )
    .unwrap();
    assert_eq!(links(&legacy)[0].1, s("amount_usd"));
    let bad = dir.path().join("crosswalk.txt");
    std::fs::write(&bad, "x").unwrap();
    assert!(load_crosswalk(&bad, None, None)
        .unwrap_err()
        .to_string()
        .contains("--map takes"));
    for wrong in [
        json!(5),
        json!({"amount": 5}),
        json!([5]),
        json!([{"columns": [[1, 2]]}]),
        json!([{"columns": [[null, null]]}]),
    ] {
        assert!(
            crosswalk_from_data(&wrong, "x", None, None).is_err(),
            "{wrong}"
        );
    }
}

#[test]
fn listed_entries_are_a_crosswalk_file_for_reconcile() {
    let home = tempfile::tempdir().unwrap();
    let d = home.path();
    add(
        d,
        json!({"left": "proj.old.orders", "right": "proj.mart.orders", "columns": [["amt", "amount"]]}),
    );
    add(
        d,
        json!({"left": "proj.old.orders", "right": "proj.mart.orders", "columns": [["ts", "ts_est"]],
               "status": "differs", "explanation": "timezone_utc_vs_est"}),
    );
    add(
        d,
        json!({"left": "proj.old.orders", "right": "proj.mart.orders", "columns": [["legacy", null]], "status": "missing"}),
    );
    add(
        d,
        json!({"left": "proj.old.weekly", "right": null, "status": "missing"}),
    );
    let listed = crosswalk_lookup(d, Some("mart.orders"), None, None).unwrap();
    let path = d.join("map.json");
    std::fs::write(&path, serde_json::to_string_pretty(&listed).unwrap()).unwrap();
    let walk = load_crosswalk(&path, Some("proj.old.orders"), Some("proj.mart.orders")).unwrap();
    assert_eq!(
        links(&walk),
        vec![
            (s("amt"), s("amount"), "equal".into(), "".into(), false),
            (
                s("ts"),
                s("ts_est"),
                "differs".into(),
                "timezone_utc_vs_est".into(),
                false
            ),
            (s("legacy"), None, "missing".into(), "".into(), true),
        ]
    );
    assert!(walk.notes.is_empty());
    let reversed = load_crosswalk(&path, Some("mart.orders"), Some("old.orders")).unwrap();
    let pairs: Vec<(Option<String>, Option<String>)> = reversed
        .links
        .iter()
        .map(|l| (l.left.clone(), l.right.clone()))
        .collect();
    assert_eq!(
        pairs,
        vec![
            (s("amount"), s("amt")),
            (s("ts_est"), s("ts")),
            (None, s("legacy"))
        ]
    );
}

// -------------------------------------------------------------------- suggest

fn two_versions(root: &Path) -> Pipeline {
    write(
        root,
        "workflow_settings.yaml",
        "defaultProject: proj\ndefaultDataset: an\n",
    );
    write(
        root,
        "definitions/src.sqlx",
        "config { type: \"declaration\", schema: \"raw\", name: \"orders\" }\n",
    );
    write(root, "definitions/old/o1.sqlx", "config { type: \"table\", schema: \"old\" }\nSELECT id AS order_key, amt, customer_id AS cust, UPPER(status) AS st, ts FROM ${ref(\"raw\",\"orders\")}\n");
    write(root, "definitions/old/o2.sqlx", "config { type: \"table\", schema: \"old\" }\nSELECT customer_id, SUM(amt) AS revenue, COUNT(*) AS n, MAX(CASE WHEN status = \"x\" THEN amt END) AS mx,\n  SUM(amt * 3) AS triple FROM ${ref(\"raw\",\"orders\")} GROUP BY customer_id\n");
    write(root, "definitions/new/n1.sqlx", "config { type: \"table\", schema: \"mart\" }\nSELECT id, amt AS amount, customer_id, upper(status) AS status_up, DATE(ts) AS d FROM ${ref(\"raw\",\"orders\")}\n");
    write(root, "definitions/new/n2.sqlx", "config { type: \"table\", schema: \"mart\" }\nSELECT customer_id AS cid, SUM(amt) AS total, COUNT(*) AS cnt, MAX(CASE WHEN status = \"x\" THEN amt END) AS biggest,\n  SUM(amt * 2) AS dbl FROM ${ref(\"raw\",\"orders\")} GROUP BY customer_id\n");
    load_sqlx_project(root, None).unwrap()
}

fn keys(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn suggested<'a>(result: &'a Json, left: &str, right: &str) -> &'a Json {
    result["suggestions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["left_table"] == left && s["right_table"] == right)
        .unwrap_or_else(|| panic!("no {left} / {right} in {result}"))
}

fn pair<'a>(suggestion: &'a Json, left: &str, right: &str) -> &'a Json {
    suggestion["matched_columns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["left_column"] == left && p["right_column"] == right)
        .unwrap_or_else(|| panic!("no {left} = {right} in {suggestion}"))
}

fn options(items: Vec<Equivalence>, min_score: f64) -> SuggestOptions {
    SuggestOptions {
        items,
        min_score,
        ..SuggestOptions::default()
    }
}

#[test]
fn suggestions_pair_columns_by_meaning_whatever_their_names() {
    let dir = tempfile::tempdir().unwrap();
    let pipeline = two_versions(dir.path());
    let result = suggest_crosswalk(
        &pipeline,
        &keys(&["proj.old.o1", "proj.old.o2"]),
        &keys(&["proj.mart.n1", "proj.mart.n2"]),
        &SuggestOptions::default(),
    )
    .unwrap();
    let rows = suggested(&result, "proj.old.o1", "proj.mart.n1");
    let key = pair(rows, "order_key", "id");
    assert_eq!(
        (&key["match_kind"], &key["exact"]),
        (&json!("same_source_column"), &json!(true))
    );
    assert_eq!(
        pair(rows, "cust", "customer_id")["match_kind"],
        "same_source_column"
    );
    let st = pair(rows, "st", "status_up");
    assert_eq!(
        st["match_kind"], "same_expression",
        "UPPER and upper: the same expression"
    );
    let date = pair(rows, "ts", "d");
    assert_eq!(
        (&date["match_kind"], &date["exact"]),
        (&json!("same_source_column"), &json!(false))
    );

    let aggregates = suggested(&result, "proj.old.o2", "proj.mart.n2");
    for (l, r, kind) in [
        ("customer_id", "cid", "same_source_column"),
        ("revenue", "total", "same_aggregate"),
        ("n", "cnt", "same_aggregate"),
        ("mx", "biggest", "same_aggregate"),
    ] {
        let p = pair(aggregates, l, r);
        assert_eq!(
            (&p["match_kind"], &p["exact"]),
            (&json!(kind), &json!(true)),
            "{l}={r}: {p}"
        );
    }
    let variant = pair(aggregates, "triple", "dbl");
    assert_eq!(
        (&variant["match_kind"], &variant["exact"]),
        (&json!("same_aggregate"), &json!(false))
    );
    assert!(variant["reasons"][0]
        .as_str()
        .unwrap()
        .contains("SUM over the same source columns"));
}

#[test]
fn suggestions_rank_the_same_meaning_over_the_same_aggregate_over_shared_sources() {
    let dir = tempfile::tempdir().unwrap();
    let pipeline = two_versions(dir.path());
    let (left, right) = (
        keys(&["proj.old.o1", "proj.old.o2"]),
        keys(&["proj.mart.n1", "proj.mart.n2"]),
    );
    let result = suggest_crosswalk(&pipeline, &left, &right, &SuggestOptions::default()).unwrap();
    let order: Vec<(Json, Json)> = result["suggestions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["left_table"].clone(), s["right_table"].clone()))
        .collect();
    assert_eq!(
        order,
        vec![
            (json!("proj.old.o2"), json!("proj.mart.n2")),
            (json!("proj.old.o1"), json!("proj.mart.n1"))
        ]
    );
    let scores: Vec<f64> = result["suggestions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["score"].as_f64().unwrap())
        .collect();
    assert!(
        scores.windows(2).all(|w| w[0] >= w[1]) && scores.iter().all(|s| *s > 0.0 && *s <= 1.0)
    );
    let aggregates = suggested(&result, "proj.old.o2", "proj.mart.n2");
    let rows = suggested(&result, "proj.old.o1", "proj.mart.n1");
    let exact = pair(aggregates, "revenue", "total")["score"]
        .as_f64()
        .unwrap();
    let variant = pair(aggregates, "triple", "dbl")["score"].as_f64().unwrap();
    let shared = pair(rows, "ts", "d")["score"].as_f64().unwrap();
    assert!(
        exact > variant && variant > shared,
        "{exact} {variant} {shared}"
    );
    for suggestion in result["suggestions"].as_array().unwrap() {
        let column_scores: Vec<f64> = suggestion["matched_columns"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["score"].as_f64().unwrap())
            .collect();
        assert!(
            column_scores.windows(2).all(|w| w[0] >= w[1]),
            "strongest column pair first"
        );
    }
    let reversed = |v: &[String]| v.iter().rev().cloned().collect::<Vec<_>>();
    let again = suggest_crosswalk(
        &pipeline,
        &reversed(&left),
        &reversed(&right),
        &SuggestOptions::default(),
    )
    .unwrap();
    assert_eq!(
        again["suggestions"], result["suggestions"],
        "the same order whichever way the tables are listed"
    );
    let top = SuggestOptions {
        top: Some(1),
        ..SuggestOptions::default()
    };
    let one = suggest_crosswalk(&pipeline, &left, &right, &top).unwrap();
    assert_eq!(one["suggestions"].as_array().unwrap().len(), 1);
    assert_eq!(one["total"], 2);
    let everything: Vec<String> = left.iter().chain(&right).cloned().collect();
    let mirrored = suggest_crosswalk(
        &pipeline,
        &everything,
        &everything,
        &SuggestOptions::default(),
    )
    .unwrap();
    assert_eq!(
        mirrored["suggestions"], result["suggestions"],
        "each pair once, never a table with itself"
    );
}

#[test]
fn a_shared_name_alone_never_makes_a_suggestion() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "workflow_settings.yaml",
        "defaultProject: proj\ndefaultDataset: an\n",
    );
    write(
        root,
        "definitions/src.sqlx",
        "config { type: \"declaration\", schema: \"raw\", name: \"orders\" }\n",
    );
    write(
        root,
        "definitions/src2.sqlx",
        "config { type: \"declaration\", schema: \"raw\", name: \"refunds\" }\n",
    );
    write(root, "definitions/a.sqlx", "config { type: \"table\", schema: \"old\" }\nSELECT id, amt FROM ${ref(\"raw\",\"orders\")}\n");
    write(root, "definitions/b.sqlx", "config { type: \"table\", schema: \"mart\" }\nSELECT id, amt FROM ${ref(\"raw\",\"refunds\")}\n");
    let pipeline = load_sqlx_project(root, None).unwrap();
    let result = suggest_crosswalk(
        &pipeline,
        &keys(&["proj.old.a"]),
        &keys(&["proj.mart.b"]),
        &options(vec![], 0.0),
    )
    .unwrap();
    assert_eq!(result["suggestions"], json!([]));
    assert_eq!(result["skipped"], json!({"nothing_in_common": 1}));
}

#[test]
fn hints_propose_equal_only_at_the_same_grain_and_row_filters() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    two_versions(dir.path());
    write(dir.path(), "definitions/new/n3.sqlx", "config { type: \"table\", schema: \"mart\" }\nSELECT customer_id AS cid, SUM(amt) AS total FROM ${ref(\"raw\",\"orders\")} WHERE amt > 0 GROUP BY customer_id\n");
    let pipeline = load_sqlx_project(dir.path(), None).unwrap();
    let result = suggest_crosswalk(
        &pipeline,
        &keys(&["proj.old.o1", "proj.old.o2"]),
        &keys(&["proj.mart.n1", "proj.mart.n2", "proj.mart.n3"]),
        &options(vec![], 0.0),
    )
    .unwrap();
    let grouped = suggested(&result, "proj.old.o2", "proj.mart.n2");
    assert_eq!(
        grouped["checks"],
        json!({"grain": "matched", "row_scope": "matched"})
    );
    assert_eq!(
        grouped["command_hint"],
        "kumosql equivalence add proj.old.o2 proj.mart.n2 customer_id=cid mx=biggest n=cnt revenue=total"
    );
    assert_eq!(
        grouped["differs_hint"],
        "kumosql equivalence add proj.old.o2 proj.mart.n2 triple=dbl --status differs"
    );
    let rows = suggested(&result, "proj.old.o1", "proj.mart.n1");
    assert_eq!(
        rows["checks"]["grain"], "unknown",
        "a source without a declared key"
    );
    let hint = rows["command_hint"].as_str().unwrap();
    assert!(
        hint.ends_with("--status differs") && !hint.contains("ts=d"),
        "{hint}"
    );
    assert_eq!(
        rows["differs_hint"],
        "kumosql equivalence add proj.old.o1 proj.mart.n1 ts=d --status differs"
    );
    assert!(rows["review"]
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n.as_str().unwrap().contains("drop --status differs")));
    let filtered = suggested(&result, "proj.old.o2", "proj.mart.n3");
    assert_eq!(filtered["checks"]["row_scope"], "differs");
    assert!(filtered["command_hint"]
        .as_str()
        .unwrap()
        .ends_with("--status differs"));
    assert_eq!(filtered["left_only_columns"], json!(["n", "mx", "triple"]));
    assert_eq!(filtered["right_only_columns"], json!([]));

    // the hint's pairs, saved, mark the pair as declared
    add(
        home.path(),
        json!({"left": "proj.old.o2", "right": "proj.mart.n2",
               "columns": [["customer_id", "cid"], ["mx", "biggest"], ["n", "cnt"], ["revenue", "total"]]}),
    );
    let saved = SuggestOptions::saved(home.path());
    let after = suggest_crosswalk(
        &pipeline,
        &keys(&["proj.old.o2"]),
        &keys(&["proj.mart.n2"]),
        &saved,
    )
    .unwrap();
    let after = suggested(&after, "proj.old.o2", "proj.mart.n2");
    assert_eq!(after["already_declared"], true);
    assert_eq!(
        after["declared"],
        json!([equivalences::load(home.path())[0].label()])
    );
    assert_eq!(rows["already_declared"], false);
}

#[test]
fn a_declared_source_key_gives_two_passthrough_tables_a_grain_and_an_equal_hint() {
    let dir = tempfile::tempdir().unwrap();
    two_versions(dir.path());
    write(dir.path(), "definitions/src.sqlx", "config { type: \"declaration\", schema: \"raw\", name: \"orders\", assertions: { uniqueKey: [\"id\"] } }\n");
    let pipeline = load_sqlx_project(dir.path(), None).unwrap();
    let result = suggest_crosswalk(
        &pipeline,
        &keys(&["proj.old.o1"]),
        &keys(&["proj.mart.n1"]),
        &SuggestOptions::default(),
    )
    .unwrap();
    let rows = suggested(&result, "proj.old.o1", "proj.mart.n1");
    assert_eq!(
        rows["checks"],
        json!({"grain": "matched", "row_scope": "matched"}),
        "{rows}"
    );
    let hint = rows["command_hint"].as_str().unwrap();
    assert!(
        !hint.contains("--status") && hint.contains("order_key=id"),
        "{hint}"
    );
    assert!(rows["differs_hint"]
        .as_str()
        .unwrap()
        .ends_with("ts=d --status differs"));
}

#[test]
fn a_declaration_between_sources_carries_into_the_suggestions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "workflow_settings.yaml",
        "defaultProject: proj\ndefaultDataset: an\n",
    );
    write(
        root,
        "definitions/src.sqlx",
        "config { type: \"declaration\", schema: \"raw\", name: \"orders\" }\n",
    );
    write(
        root,
        "definitions/src2.sqlx",
        "config { type: \"declaration\", schema: \"raw\", name: \"orders_v2\" }\n",
    );
    write(root, "definitions/o.sqlx", "config { type: \"table\", schema: \"old\" }\nSELECT customer_id, SUM(amt) AS revenue FROM ${ref(\"raw\",\"orders\")} GROUP BY customer_id\n");
    write(root, "definitions/n.sqlx", "config { type: \"table\", schema: \"mart\" }\nSELECT cust_id AS customer_id, SUM(amount) AS revenue FROM ${ref(\"raw\",\"orders_v2\")} GROUP BY cust_id\n");
    let pipeline = load_sqlx_project(root, None).unwrap();
    let (l, r) = (keys(&["proj.old.o"]), keys(&["proj.mart.n"]));
    let unrelated = suggest_crosswalk(&pipeline, &l, &r, &options(vec![], 0.0)).unwrap();
    assert!(!unrelated["suggestions"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|s| s["matched_columns"].as_array().unwrap())
        .any(|p| p["exact"] == true));
    let mapping = json!({"left": "raw.orders", "right": "raw.orders_v2", "columns": [["customer_id", "cust_id"], ["amt", "amount"]]});
    let mut differs = mapping.clone();
    differs["status"] = json!("differs");
    let as_difference = vec![equivalences::parse(&differs).unwrap()];
    let recorded = suggest_crosswalk(&pipeline, &l, &r, &options(as_difference, 0.0)).unwrap();
    assert_eq!(
        recorded["suggestions"], unrelated["suggestions"],
        "a recorded difference is no reason to call two columns the same"
    );
    let mut whole = mapping.clone();
    whole["whole"] = json!(true);
    let declared = vec![equivalences::parse(&whole).unwrap()];
    let result =
        suggest_crosswalk(&pipeline, &l, &r, &options(declared, DEFAULT_MIN_SCORE)).unwrap();
    let suggestion = &result["suggestions"][0];
    let found: Vec<(String, String)> = suggestion["matched_columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            (
                p["left_column"].as_str().unwrap().into(),
                p["right_column"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(found.len(), 2, "{suggestion}");
    for p in suggestion["matched_columns"].as_array().unwrap() {
        assert_eq!(p["exact"], true, "{p}");
        assert!(p["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("matched through a saved equal declaration")));
    }
    assert_eq!(
        pair(suggestion, "revenue", "revenue")["right_meaning"],
        "agg:SUM(col:proj.raw.orders_v2.amount)",
        "as profiled"
    );
    assert_eq!(
        suggestion["checks"],
        json!({"grain": "matched", "row_scope": "matched"})
    );
    assert!(!suggestion["command_hint"]
        .as_str()
        .unwrap()
        .contains("--status"));
}

#[test]
fn suggest_never_writes_the_store() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let pipeline = two_versions(dir.path());
    let (left, right) = (
        keys(&["proj.old.o1", "proj.old.o2"]),
        keys(&["proj.mart.n1", "proj.mart.n2"]),
    );
    assert_eq!(
        suggest_crosswalk(
            &pipeline,
            &left,
            &right,
            &SuggestOptions::saved(home.path())
        )
        .unwrap()["total"],
        2
    );
    assert!(
        std::fs::read_dir(home.path()).unwrap().next().is_none(),
        "nothing created"
    );
    add(
        home.path(),
        json!({"left": "p.d.a", "right": "p.d.b", "columns": [["x", "y"]]}),
    );
    let before = std::fs::read(home.path().join(equivalences::EQUAL_FILE)).unwrap();
    suggest_crosswalk(
        &pipeline,
        &left,
        &right,
        &SuggestOptions::saved(home.path()),
    )
    .unwrap();
    assert_eq!(
        std::fs::read(home.path().join(equivalences::EQUAL_FILE)).unwrap(),
        before
    );
}

#[test]
fn tables_are_chosen_by_name_dataset_folder_prefix_or_glob() {
    let dir = tempfile::tempdir().unwrap();
    let pipeline = two_versions(dir.path());
    let select = |specs: &[&str]| select_tables(&pipeline, &keys(specs));
    assert_eq!(
        select(&["o1"]).unwrap(),
        (
            keys(&["proj.old.o1"]),
            vec![json!({"spec": "o1", "matched_by": "table", "tables": 1})]
        )
    );
    assert_eq!(
        select(&["old.o2,proj.mart.n1"]).unwrap().0,
        keys(&["proj.old.o2", "proj.mart.n1"])
    );
    assert_eq!(
        select(&["mart"]).unwrap().0,
        keys(&["proj.mart.n1", "proj.mart.n2"])
    );
    assert_eq!(select(&["proj.old"]).unwrap().1[0]["matched_by"], "dataset");
    assert_eq!(
        select(&["definitions/new"]).unwrap(),
        (
            keys(&["proj.mart.n1", "proj.mart.n2"]),
            vec![json!({"spec": "definitions/new", "matched_by": "folder", "tables": 2})]
        )
    );
    assert_eq!(
        select(&["new"]).unwrap().0,
        keys(&["proj.mart.n1", "proj.mart.n2"]),
        "a folder anywhere in the path"
    );
    assert_eq!(select(&["n"]).unwrap().1[0]["matched_by"], "prefix");
    assert_eq!(
        select(&["proj.*.o?"]).unwrap().0,
        keys(&["proj.old.o1", "proj.old.o2"])
    );
    assert_eq!(select(&["o1", "o1"]).unwrap().0, keys(&["proj.old.o1"]));
    for nothing in [&["nowhere"][..], &[""], &[" , "]] {
        assert!(select(nothing).is_err(), "{nothing:?}");
    }
    assert!(suggest_crosswalk(
        &pipeline,
        &keys(&["proj.old.missing"]),
        &keys(&["proj.mart.n1"]),
        &SuggestOptions::default()
    )
    .is_err());
    assert_eq!(shell_quote("a b"), "'a b'");
    assert_eq!(shell_quote("x=y"), "x=y");
}

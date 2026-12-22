use std::collections::{BTreeMap, BTreeSet};

use kumosql_analysis::incremental::*;

const COAL: &str = "COALESCE((SELECT MAX(ts) FROM ${self()}), TIMESTAMP '1970-01-01')";

fn events() -> BTreeMap<String, SourceTable> {
    BTreeMap::from([(
        "events".to_string(),
        SourceTable::new(&[("id", "INT64"), ("ts", "TIMESTAMP"), ("v", "INT64")])
            .with_key(&["id"])
            .with_time("ts"),
    )])
}

fn ins(i: &str, hour: u32) -> String {
    format!(
        "INSERT INTO events (id, ts, v) VALUES ({i}, TIMESTAMP '2024-01-01 {hour:02}:00:00', 1)"
    )
}

fn model(config: &str, filter: &str) -> IncrementalModel {
    let sqlx = format!(
        "config {{ type: \"incremental\"{config} }}\nSELECT id, ts, v FROM ${{ref(\"events\")}}\n${{when(incremental(), `{filter}`)}}\n"
    );
    parse_incremental_sqlx(&sqlx, "m").unwrap()
}

fn kinds(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn quick() -> SearchOptions {
    SearchOptions {
        seeds: 30,
        ..SearchOptions::default()
    }
}

#[test]
fn parse_resolves_both_modes() {
    let m = model(", uniqueKey: [\"id\"]", &format!("WHERE ts > {COAL}"));
    assert!(!m.full_sql.contains("WHERE"));
    assert!(
        m.incremental_sql.contains("FROM m"),
        "{}",
        m.incremental_sql
    );
    assert_eq!(m.unique_key, vec!["id"]);
}

#[test]
fn parse_rejects_unknown_interpolation_and_reads_pre_operations() {
    assert!(parse_incremental_sqlx(
        "config { type: \"incremental\" }\nSELECT ${foo()} FROM x",
        "m"
    )
    .is_err());
    let m = parse_incremental_sqlx(
        "config { type: \"incremental\" }\npre_operations {\n ${when(incremental(), `DELETE FROM ${self()} WHERE v > 5`)}\n}\nSELECT 1 AS v",
        "m",
    )
    .unwrap();
    assert_eq!(m.pre_operations, vec!["DELETE FROM m WHERE v > 5"]);
    let unmodelled = parse_incremental_sqlx(
        "config { type: \"incremental\", uniqueKey: [\"id\"], incrementalStrategy: \"insert_overwrite\" }\nSELECT 1 AS id",
        "m",
    )
    .unwrap();
    assert!(!unmodelled.unmodelled.is_empty());
    let verdict = check_incremental(&unmodelled, &events(), &["insert_new"], &quick());
    assert_eq!(verdict.outcome, "unsupported");
}

#[test]
fn gte_without_key_duplicates_and_merge_fixes_it() {
    let appended = model("", &format!("WHERE ts >= {COAL}"));
    let results = replay(&appended, &events(), &[ins("1", 1)], &[vec![]]).unwrap();
    assert_eq!(first_divergence(&results).unwrap().index, 1);
    let merged = model(", uniqueKey: [\"id\"]", &format!("WHERE ts >= {COAL}"));
    let results = replay(
        &merged,
        &events(),
        &[ins("1", 1)],
        &[vec![], vec![ins("2", 1)]],
    )
    .unwrap();
    assert!(first_divergence(&results).is_none(), "{results:#?}");
}

#[test]
fn merge_with_two_source_rows_for_one_target_row_errors() {
    let merged = model(", uniqueKey: [\"id\"]", &format!("WHERE ts >= {COAL}"));
    let results = replay(&merged, &events(), &[ins("1", 1)], &[vec![ins("1", 1)]]).unwrap();
    let found = first_divergence(&results).unwrap();
    assert_eq!(found.status, "error");
    assert!(found.error.unwrap().contains("MERGE"));
}

#[test]
fn null_keys_never_match() {
    let merged = model(", uniqueKey: [\"id\"]", &format!("WHERE ts >= {COAL}"));
    let results = replay(&merged, &events(), &[ins("NULL", 1)], &[vec![]]).unwrap();
    assert_eq!(first_divergence(&results).unwrap().index, 1);
}

#[test]
fn counterexample_replays_and_is_small() {
    let m = model("", &format!("WHERE ts > {COAL}"));
    let found = search_divergence(
        &m,
        &events(),
        &kinds(&["insert_new", "insert_late"]),
        &SearchOptions::default(),
    )
    .unwrap()
    .expect("a divergence");
    assert!(found.size() <= 3, "{found:#?}");
    let results = replay(&m, &events(), &found.initial, &found.batches).unwrap();
    assert!(first_divergence(&results).is_some());
}

#[test]
fn proof_rules_answer_safe_only_inside_their_contract() {
    let m = model("", &format!("WHERE ts > {COAL}"));
    assert_eq!(
        check_incremental(&m, &events(), &["insert_new", "empty"], &quick()).outcome,
        "safe"
    );
    let v = check_incremental(&m, &events(), &["insert_new", "insert_boundary"], &quick());
    assert_eq!(v.outcome, "diverges", "{v:#?}");
    let no_default = model("", "WHERE ts > (SELECT MAX(ts) FROM ${self()})");
    assert_eq!(
        check_incremental(&no_default, &events(), &["insert_new"], &quick()).outcome,
        "diverges"
    );
}

#[test]
fn merge_on_watermark_is_safe_and_proofs_never_diverge() {
    let merged = model(", uniqueKey: [\"id\"]", &format!("WHERE ts >= {COAL}"));
    let contract = kinds(&["insert_new", "insert_boundary", "update_touch", "empty"]);
    let verdict = check_incremental(
        &merged,
        &events(),
        &["insert_new", "insert_boundary", "update_touch", "empty"],
        &quick(),
    );
    assert_eq!(verdict.outcome, "safe");
    assert!(verdict.rule.starts_with("R2"));
    let deeper = SearchOptions {
        seeds: 20,
        batches: 5,
        seed: 7,
        ..SearchOptions::default()
    };
    assert!(search_divergence(&merged, &events(), &contract, &deeper)
        .unwrap()
        .is_none());
}

#[test]
fn key_dedup_absorbs_redelivery() {
    let sqlx = format!(
        "config {{ type: \"incremental\" }}\nSELECT id, ts, v FROM ${{ref(\"events\")}}\n${{when(incremental(), `WHERE ts > {COAL}`)}}\nQUALIFY ROW_NUMBER() OVER (PARTITION BY id ORDER BY ts) = 1\n"
    );
    let m = parse_incremental_sqlx(&sqlx, "m").unwrap();
    let v = check_incremental(
        &m,
        &events(),
        &["insert_new", "duplicate", "empty"],
        &quick(),
    );
    assert_eq!(v.outcome, "safe", "{v:#?}");
    assert!(v.rule.starts_with("R3"));
}

#[test]
fn full_rerun_merge_on_a_growing_key_is_safe() {
    let m = parse_incremental_sqlx(
        "config { type: \"incremental\", uniqueKey: [\"id\"] }\nSELECT id, v FROM ${ref(\"events\")}",
        "m",
    )
    .unwrap();
    let v = check_incremental(&m, &events(), &["insert_new", "update", "empty"], &quick());
    assert_eq!(v.outcome, "safe", "{v:#?}");
    assert!(v.rule.starts_with("R7"));
    let v = check_incremental(&m, &events(), &["insert_new", "delete"], &quick());
    assert_eq!(v.outcome, "diverges", "{v:#?}");
}

#[test]
fn row_order_dependence_is_nondeterministic() {
    let m = parse_incremental_sqlx(
        "config { type: \"incremental\", uniqueKey: [\"v\"] }\nSELECT v, id FROM ${ref(\"events\")}\nQUALIFY ROW_NUMBER() OVER (PARTITION BY v) = 1",
        "m",
    )
    .unwrap();
    let reasons = tie_reasons(&m, &events());
    assert!(!reasons.is_empty());
    let v = check_incremental(&m, &events(), &["insert_new", "empty"], &quick());
    assert!(
        matches!(
            v.outcome.as_str(),
            "nondeterministic" | "diverges" | "unknown"
        ),
        "{v:#?}"
    );
    assert_ne!(v.outcome, "safe");
}

#[test]
fn scan_guesses_sources() {
    let m = model("", &format!("WHERE ts > {COAL}"));
    let sources = infer_sources(&m, &BTreeMap::new());
    let events = &sources["events"];
    assert_eq!(events.key, vec!["id"]);
    assert_eq!(events.time_column.as_deref(), Some("ts"));
    assert_eq!(guess_type("created_at"), "TIMESTAMP");
    assert_eq!(guess_type("customer_id"), "INT64");
}

#[test]
fn a_semicolon_inside_a_comment_or_string_does_not_split_a_statement() {
    for script in [
        "SET x = 1 /* a; b */",
        "SET x = '''it's; here'''",
        r"SET x = r'a\\'",
        "SET x = 1 -- a; b\n",
    ] {
        let found = split_statements(&format!("{script};\nSET y = 2;"));
        assert_eq!(found.len(), 2, "{script}: {found:?}");
        assert_eq!(found[1], "SET y = 2", "{script}: {found:?}");
    }
    // a quote inside a block comment does not hide the statement after it
    let hidden = split_statements("GRANT x ON TABLE t TO 'a' /* it's */; DELETE FROM t WHERE TRUE");
    assert_eq!(hidden.len(), 2, "{hidden:?}");
}

#[test]
fn a_conditional_block_stays_unmodelled() {
    for block in [
        "IF flag THEN DELETE FROM m WHERE TRUE; END IF;",
        "IF flag THEN SET x = 1; END IF;",
        "BEGIN SET x = 1; END;",
        "GRANT SELECT ON TABLE m TO 'a' /* it's */; DELETE FROM m WHERE TRUE;",
    ] {
        let sqlx = format!(
            "config {{ type: \"incremental\" }}\nSELECT 1 AS v\npost_operations {{\n {block}\n}}\n"
        );
        let m = parse_incremental_sqlx(&sqlx, "m").unwrap();
        assert_eq!(
            m.unmodelled,
            vec!["post_operations that change data".to_string()],
            "{block}"
        );
    }
}

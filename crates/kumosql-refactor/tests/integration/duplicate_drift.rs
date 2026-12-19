//! Duplicate definitions of one table: which file is kept, how the copies compare and what the
//! summary counts. Synthetic projects, offline.

use std::collections::BTreeMap;

use kumosql_pipeline::{load_from_files, Pipeline};
use kumosql_refactor::duplicate_drift::{
    duplicate_drift, DriftClass, DriftHow, DriftOptions, DriftReport, ProofStatus,
};

fn load(copies: &[(&str, &str)]) -> Pipeline {
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    files.insert(
        "workflow_settings.yaml".into(),
        "defaultProject: p\ndefaultDataset: d\n".into(),
    );
    files.insert(
        "definitions/orders.sqlx".into(),
        "config { type: \"declaration\", database: \"p\", schema: \"raw\", name: \"orders\" }\n"
            .into(),
    );
    for (path, text) in copies {
        files.insert((*path).into(), (*text).into());
    }
    let schema = kumosql_pipeline::SourceSchema::from_iter([(
        "p.raw.orders".to_string(),
        indexmap::IndexMap::from([
            ("id".to_string(), "INT64".to_string()),
            ("amount".to_string(), "INT64".to_string()),
            ("status".to_string(), "STRING".to_string()),
        ]),
    )]);
    load_from_files(&files, Some(schema)).unwrap()
}

fn report(copies: &[(&str, &str)]) -> DriftReport {
    duplicate_drift(&load(copies), &DriftOptions::default())
}

const BASE: &str = "config { type: \"table\" }\nSELECT id, amount FROM ${ref(\"orders\")} WHERE status = 'paid' AND amount > 10\n";

#[test]
fn byte_identical_copies_are_identical() {
    let r = report(&[
        ("definitions/a/sales.sqlx", BASE),
        ("definitions/b/sales.sqlx", BASE),
    ]);
    assert_eq!(r.summary.groups, 1);
    assert_eq!(r.summary.identical, 1);
    assert_eq!(r.summary.equivalent + r.summary.drifted, 0);
    let group = &r.groups[0];
    assert_eq!(group.class, DriftClass::Identical);
    assert_eq!(group.pairs[0].how, DriftHow::ByteIdentical);
    assert!(group.pairs[0].diff.is_none());
}

#[test]
fn layout_and_keyword_case_differences_are_normalized_equal() {
    let spaced = "config { type: \"table\" }\n-- same query\nselect id,\n   amount\nfrom ${ref(\"orders\")}\nwhere status = 'paid'   and amount > 10\n";
    let r = report(&[
        ("definitions/a/sales.sqlx", BASE),
        ("definitions/b/sales.sqlx", spaced),
    ]);
    let pair = &r.groups[0].pairs[0];
    assert_eq!(pair.class, DriftClass::Equivalent);
    assert_eq!(pair.how, DriftHow::NormalizedEqual);
    assert_eq!(pair.proof, ProofStatus::NotTried);
    assert_eq!(r.summary.equivalent, 1);
}

#[test]
fn a_string_literal_case_change_is_not_normalized_away() {
    let upper = BASE.replace("'paid'", "'PAID'");
    let r = report(&[
        ("definitions/a/sales.sqlx", BASE),
        ("definitions/b/sales.sqlx", &upper),
    ]);
    assert_ne!(r.groups[0].pairs[0].how, DriftHow::NormalizedEqual);
    assert_eq!(r.groups[0].class, DriftClass::Drifted);
}

#[test]
fn a_rewrite_the_prover_proves_is_equivalent() {
    let reordered = "config { type: \"table\" }\nSELECT id, amount FROM ${ref(\"orders\")} WHERE amount > 10 AND status = 'paid'\n";
    let r = report(&[
        ("definitions/a/sales.sqlx", BASE),
        ("definitions/b/sales.sqlx", reordered),
    ]);
    let pair = &r.groups[0].pairs[0];
    assert_eq!(pair.class, DriftClass::Equivalent, "{}", pair.reason);
    assert_eq!(pair.how, DriftHow::ProvedEquivalent);
    assert_eq!(pair.proof, ProofStatus::Proven);
    assert!(pair.diff.is_none());
}

#[test]
fn a_real_difference_is_drifted_with_a_diff() {
    let changed = "config { type: \"table\" }\nSELECT id, amount, status FROM ${ref(\"orders\")} WHERE status = 'paid' AND amount > 100\n";
    let r = report(&[
        ("definitions/a/sales.sqlx", BASE),
        ("definitions/b/sales.sqlx", changed),
    ]);
    assert_eq!(r.summary.drifted, 1);
    let group = &r.groups[0];
    assert_eq!(group.class, DriftClass::Drifted);
    let pair = &group.pairs[0];
    assert_ne!(pair.proof, ProofStatus::Proven);
    let diff = pair.diff.as_deref().unwrap();
    assert!(diff.contains("--- definitions/a/sales.sqlx"), "{diff}");
    assert!(diff.contains("+++ definitions/b/sales.sqlx"), "{diff}");
    assert!(diff.contains("-SELECT id, amount FROM"), "{diff}");
    assert!(diff.contains("+SELECT id, amount, status FROM"), "{diff}");
    let columns = pair.columns.as_ref().unwrap();
    assert!(columns.only_in_replaced.is_empty());
    assert_eq!(columns.only_in_kept, vec!["status"]);
}

#[test]
fn a_difference_in_settings_alone_is_drifted() {
    let view = BASE.replace("\"table\"", "\"view\"");
    let r = report(&[
        ("definitions/a/sales.sqlx", BASE),
        ("definitions/b/sales.sqlx", &view),
    ]);
    let pair = &r.groups[0].pairs[0];
    assert_eq!(pair.class, DriftClass::Drifted);
    assert_eq!(pair.how, DriftHow::SettingsDiffer);
    assert_eq!(pair.settings_differ, vec!["type"]);
    assert_eq!(r.summary.drifted_undecided, 0);
}

#[test]
fn an_undecided_pair_is_never_equivalent() {
    // a computed expression the prover cannot read
    let a =
        "config { type: \"table\" }\nSELECT id FROM ${ref(\"orders\")} WHERE amount > ${1 + 1}\n";
    let b = "config { type: \"table\" }\nSELECT id FROM ${ref(\"orders\")} WHERE amount > ${2}\n";
    let r = report(&[
        ("definitions/a/sales.sqlx", a),
        ("definitions/b/sales.sqlx", b),
    ]);
    let pair = &r.groups[0].pairs[0];
    assert_eq!(pair.class, DriftClass::Drifted);
    assert_eq!(pair.proof, ProofStatus::Unknown);
    assert_eq!(r.summary.drifted_undecided, 1);
}

#[test]
fn three_files_for_one_target_keep_the_last_loaded() {
    let changed = BASE.replace("amount > 10", "amount > 20");
    let r = report(&[
        ("definitions/a/sales.sqlx", BASE),
        ("definitions/b/sales.sqlx", BASE),
        ("definitions/c/sales.sqlx", &changed),
    ]);
    assert_eq!(r.summary.groups, 1);
    let group = &r.groups[0];
    assert_eq!(group.target, "p.d.sales");
    assert_eq!(group.kept, "definitions/c/sales.sqlx");
    assert_eq!(group.rule, "last_loaded_wins");
    let files: Vec<(&str, &str, usize)> = group
        .files
        .iter()
        .map(|f| (f.file.as_str(), f.role, f.order))
        .collect();
    assert_eq!(
        files,
        vec![
            ("definitions/a/sales.sqlx", "replaced", 1),
            ("definitions/b/sales.sqlx", "replaced", 2),
            ("definitions/c/sales.sqlx", "kept", 3),
        ]
    );
    // each replaced copy is compared with the kept one
    assert_eq!(group.pairs.len(), 2);
    assert!(group.pairs.iter().all(|p| p.class == DriftClass::Drifted));
    assert_eq!(group.class, DriftClass::Drifted);
}

#[test]
fn a_group_takes_the_class_of_its_worst_pair_and_the_summary_counts_groups() {
    let spaced = BASE.replace("SELECT", "select");
    let changed = BASE.replace("amount > 10", "amount > 20");
    let r = report(&[
        // group 1: identical
        ("definitions/a/one.sqlx", BASE),
        ("definitions/b/one.sqlx", BASE),
        // group 2: equivalent
        ("definitions/a/two.sqlx", BASE),
        ("definitions/b/two.sqlx", &spaced),
        // group 3: one copy identical, one drifted
        ("definitions/a/three.sqlx", BASE),
        ("definitions/b/three.sqlx", BASE),
        ("definitions/c/three.sqlx", &changed),
        // not a duplicate
        ("definitions/a/solo.sqlx", BASE),
    ]);
    assert_eq!(r.summary.groups, 3);
    assert_eq!(
        (r.summary.identical, r.summary.equivalent, r.summary.drifted),
        (1, 1, 1)
    );
    let classes: Vec<(&str, DriftClass)> = r
        .groups
        .iter()
        .map(|g| (g.target.as_str(), g.class))
        .collect();
    assert_eq!(
        classes,
        vec![
            ("p.d.one", DriftClass::Identical),
            ("p.d.three", DriftClass::Drifted),
            ("p.d.two", DriftClass::Equivalent),
        ]
    );
}

#[test]
fn the_report_serializes_with_stable_names() {
    let changed = BASE.replace("amount > 10", "amount > 20");
    let r = report(&[
        ("definitions/a/sales.sqlx", BASE),
        ("definitions/b/sales.sqlx", &changed),
    ]);
    let json = serde_json::to_value(&r).unwrap();
    assert_eq!(json["rule"], "last_loaded_wins");
    assert_eq!(json["summary"]["drifted"], 1);
    assert_eq!(json["groups"][0]["pairs"][0]["class"], "drifted");
    assert_eq!(json["groups"][0]["pairs"][0]["how"], "queries_differ");
}

#[test]
fn the_diagnostic_says_which_file_was_kept_and_why() {
    let pipeline = load(&[
        ("definitions/a/sales.sqlx", BASE),
        ("definitions/b/sales.sqlx", BASE),
    ]);
    let diagnostic = pipeline
        .diagnostics
        .iter()
        .find(|d| d.code == "duplicate_model")
        .unwrap();
    assert_eq!(diagnostic.model, "definitions/b/sales.sqlx");
    assert!(
        diagnostic
            .message
            .contains("definitions/b/sales.sqlx was kept because it was loaded later"),
        "{}",
        diagnostic.message
    );
    assert!(diagnostic
        .message
        .contains("definitions/a/sales.sqlx was replaced"));
    assert!(!diagnostic.message.contains("SELECT"));
}

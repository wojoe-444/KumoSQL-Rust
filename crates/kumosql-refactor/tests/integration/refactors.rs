//! Verified refactors: pipeline equivalence, consolidation, the refactor search, shared models,
//! table minimization and project reduction. Every result is a preview or a patch; no project
//! file is ever edited unless a test applies a patch to a copy on purpose.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use kumosql_pipeline::{load_from_files, Model, ModelKind, Pipeline, SourceSchema, Target};
use kumosql_refactor::consolidate::{consolidate_tables, ConsolidateOptions};
use kumosql_refactor::pipeline_equivalence::{
    prove_models, stored_rows_differ, Equivalence, ProveModelsOptions,
};
use kumosql_refactor::project_reduction::{reduce_project, FileChange, ReduceOptions};
use kumosql_refactor::reduction_app::{parse_request, reduction_payload, ReductionJob};
use kumosql_refactor::refactor::{
    classify, parse_classes, search, Classes, SearchOptions, Selection,
};
use kumosql_refactor::scopes::{NoQueries, ScopeLookup};
use kumosql_refactor::shared_models::{
    cte_bodies, extract_shared_model, read_project_files, repeated_ctes, ExtractOptions,
};
use kumosql_refactor::table_minimizer::{
    minimize_case, minimize_tables, pipeline_score, verify_tables, MinimizeOptions,
};
use serde_json::{json, Map, Value};
use tempfile::TempDir;

fn orders_schema() -> SourceSchema {
    let mut schema = SourceSchema::new();
    let mut columns = indexmap::IndexMap::new();
    for (c, t) in [("id", "INT64"), ("amount", "INT64"), ("status", "STRING")] {
        columns.insert(c.to_string(), t.to_string());
    }
    schema.insert("p.raw.orders".into(), columns);
    schema
}

fn pipeline(models: Vec<(&str, ModelKind, &str)>) -> Pipeline {
    Pipeline::new(
        models
            .into_iter()
            .map(|(name, kind, sql)| Model::new(Target::new("p", "d", name), kind, sql)),
        vec![Target::new("p", "raw", "orders")],
        orders_schema(),
    )
}

fn chain() -> Pipeline {
    pipeline(vec![
        (
            "a",
            ModelKind::View,
            "SELECT id, amount FROM `p.raw.orders` WHERE status = 'paid'",
        ),
        (
            "b",
            ModelKind::Table,
            "SELECT id, amount * 2 AS doubled FROM `p.d.a`",
        ),
        (
            "c",
            ModelKind::Table,
            "SELECT id, doubled FROM `p.d.b` WHERE doubled > 10",
        ),
        (
            "a2",
            ModelKind::View,
            "SELECT id, amount FROM `p.raw.orders` WHERE 'paid' = status",
        ),
        (
            "b2",
            ModelKind::Table,
            "SELECT id, amount * 2 AS doubled FROM `p.d.a2`",
        ),
        (
            "other",
            ModelKind::Table,
            "SELECT id FROM `p.d.a` WHERE amount > 1",
        ),
    ])
}

#[test]
fn models_are_proved_layer_by_layer() {
    let p = chain();
    let result = prove_models(&p, "p.d.b", "b2", &ProveModelsOptions::default()).unwrap();
    assert!(result.proven(), "{:?}", result);
    assert!(
        result.lemmas.iter().any(|l| l.contains("p.d.a2 ≡ p.d.a")),
        "{:?}",
        result.lemmas
    );
    let same = prove_models(&p, "c", "c", &ProveModelsOptions::default()).unwrap();
    assert_eq!(same.method, "same");
    let different = prove_models(&p, "p.d.b", "p.d.other", &ProveModelsOptions::default()).unwrap();
    assert!(!different.proven());
    assert!(prove_models(&p, "nope", "c", &ProveModelsOptions::default()).is_err());
    // a declared equivalence is used and listed
    let declared = ProveModelsOptions {
        declared: vec![Equivalence::new("p.d.a", "p.d.a2")],
        ..ProveModelsOptions::default()
    };
    let with = prove_models(&p, "p.d.b", "p.d.b2", &declared).unwrap();
    assert!(with.proven());
    assert!(with
        .equivalences
        .iter()
        .any(|e| e.contains("p.d.a2 ≡ p.d.a")));
}

#[test]
fn models_whose_stored_rows_differ_equal_only_themselves() {
    let mut p = pipeline(vec![
        (
            "inc",
            ModelKind::Incremental,
            "SELECT id FROM `p.raw.orders`",
        ),
        ("plain", ModelKind::Table, "SELECT id FROM `p.raw.orders`"),
        (
            "clock",
            ModelKind::Table,
            "SELECT id, CURRENT_DATE() AS d FROM `p.raw.orders`",
        ),
    ]);
    let result = prove_models(&p, "inc", "plain", &ProveModelsOptions::default()).unwrap();
    assert_eq!(result.status, "unknown");
    assert!(result.reason.contains("incremental"));
    let ops = p.models.get_mut("p.d.plain").unwrap();
    ops.post_operations.push("DELETE FROM x WHERE TRUE".into());
    assert!(!stored_rows_differ(&p.models["p.d.plain"]).is_empty());
    p.invalidate();
}

#[test]
fn a_refused_fold_names_every_blocking_reader() {
    let p = pipeline(vec![
        (
            "a",
            ModelKind::View,
            "SELECT id, amount FROM `p.raw.orders`",
        ),
        (
            "b",
            ModelKind::Table,
            "SELECT id, amount * 2 AS doubled FROM `p.d.a`",
        ),
        ("c", ModelKind::Table, "SELECT id, doubled FROM `p.d.b`"),
        ("report_x", ModelKind::Table, "SELECT id FROM `p.d.a`"),
        ("report_y", ModelKind::Table, "SELECT amount FROM `p.d.a`"),
        ("report_z", ModelKind::Table, "SELECT doubled FROM `p.d.b`"),
    ]);
    let refused = consolidate_tables(
        &p,
        &["a".into(), "b".into()],
        "c",
        &ConsolidateOptions::default(),
    )
    .unwrap_err();
    assert_eq!(refused.kind.code(), "still_read_outside");
    assert_eq!(
        refused.message,
        "p.d.a is still read by p.d.report_x, p.d.report_y; p.d.b is still read by p.d.report_z, which are not part of the fold"
    );
    assert_eq!(
        refused.readers,
        BTreeMap::from([
            (
                "p.d.a".to_string(),
                vec!["p.d.report_x".to_string(), "p.d.report_y".to_string()]
            ),
            ("p.d.b".to_string(), vec!["p.d.report_z".to_string()]),
        ])
    );
    assert_eq!(
        refused.to_json()["readers"],
        json!({"p.d.a": ["p.d.report_x", "p.d.report_y"], "p.d.b": ["p.d.report_z"]})
    );
    // a single reader reads as one
    let one =
        consolidate_tables(&p, &["b".into()], "c", &ConsolidateOptions::default()).unwrap_err();
    assert_eq!(
        one.message,
        "p.d.b is still read by p.d.report_z, which is not part of the fold"
    );
    // folding the readers in too is accepted past this check
    let all = consolidate_tables(
        &p,
        &["a".into(), "report_x".into(), "report_y".into()],
        "b",
        &ConsolidateOptions::default(),
    );
    assert!(
        all.as_ref()
            .map_or_else(|e| e.kind.code() != "still_read_outside", |_| true),
        "{all:?}"
    );
}

#[test]
fn blocking_readers_counts_past_the_cap() {
    use kumosql_refactor::consolidate::{blocking_readers, MAX_NAMED_READERS};
    let many: Vec<String> = (0..MAX_NAMED_READERS + 3)
        .map(|i| format!("p.d.r{i:02}"))
        .collect();
    let readers = BTreeMap::from([
        ("p.d.a".to_string(), many),
        ("p.d.b".to_string(), vec!["p.d.z".to_string()]),
    ]);
    let line = blocking_readers(&readers);
    assert!(
        line.starts_with("p.d.a is still read by p.d.r00, p.d.r01"),
        "{line}"
    );
    assert!(
        line.contains(&format!("p.d.r{:02}", MAX_NAMED_READERS - 1)),
        "{line}"
    );
    assert!(
        !line.contains(&format!("p.d.r{:02}", MAX_NAMED_READERS)),
        "{line}"
    );
    assert!(!line.contains("p.d.b"), "{line}");
    assert!(line.ends_with(" (and 4 more)"), "{line}");
}

#[test]
fn consolidation_previews_a_proved_fold_and_refuses_outside_readers() {
    let p = pipeline(vec![
        (
            "a",
            ModelKind::View,
            "SELECT id, amount FROM `p.raw.orders` WHERE status = 'paid'",
        ),
        (
            "b",
            ModelKind::Table,
            "SELECT id, amount * 2 AS doubled FROM `p.d.a`",
        ),
        (
            "c",
            ModelKind::Table,
            "SELECT id, doubled FROM `p.d.b` WHERE doubled > 10",
        ),
    ]);
    // `amount * 2` can overflow: the fold is proved only where both versions build, which the
    // default policy reports without admitting
    let strict = consolidate_tables(
        &p,
        &["a".into(), "b".into()],
        "c",
        &ConsolidateOptions::default(),
    )
    .unwrap();
    assert_eq!(strict.status, "unknown", "{}", strict.to_json());
    assert!(!strict.admission.permitted);
    let result = consolidate_tables(
        &p,
        &["a".into(), "b".into()],
        "c",
        &ConsolidateOptions {
            admission: kumosql_prover::admission::AdmissionPolicy {
                authorized_facts: false,
                accept_error_scope: true,
            },
            ..ConsolidateOptions::default()
        },
    )
    .unwrap();
    assert!(result.proven(), "{}", result.to_json());
    assert!(result.admission.permitted);
    assert_eq!(result.folded, vec!["p.d.a", "p.d.b"]);
    assert!(result.sql.starts_with("WITH a AS"), "{}", result.sql);
    assert_eq!(
        result.original_sql,
        "SELECT id, doubled FROM `p.d.b` WHERE doubled > 10"
    );
    // the pipeline itself is untouched
    assert_eq!(
        p.models["p.d.c"].sql,
        "SELECT id, doubled FROM `p.d.b` WHERE doubled > 10"
    );

    let outside = chain();
    let refused = consolidate_tables(
        &outside,
        &["a".into(), "b".into()],
        "c",
        &ConsolidateOptions::default(),
    )
    .unwrap_err();
    assert!(
        refused.message.contains("still read by p.d."),
        "{}",
        refused.message
    );
    assert!(refused.readers.contains_key("p.d.a"));
    assert_eq!(refused.to_json()["status"], json!("refused"));
    let unread =
        consolidate_tables(&p, &["c".into()], "a", &ConsolidateOptions::default()).unwrap_err();
    assert!(
        unread.message.contains("nothing reads") || unread.message.contains("still read"),
        "{}",
        unread.message
    );
    let incremental = pipeline(vec![
        ("a", ModelKind::Incremental, "SELECT id FROM `p.raw.orders`"),
        ("b", ModelKind::Table, "SELECT id FROM `p.d.a`"),
    ]);
    assert!(consolidate_tables(
        &incremental,
        &["a".into()],
        "b",
        &ConsolidateOptions::default()
    )
    .unwrap_err()
    .message
    .contains("only tables and views"));
}

#[test]
fn the_refactor_search_keeps_only_proved_states() {
    let p = pipeline(vec![
        (
            "stage",
            ModelKind::View,
            "SELECT id, amount FROM `p.raw.orders` WHERE status = 'paid'",
        ),
        (
            "copy",
            ModelKind::View,
            "SELECT id, amount FROM `p.raw.orders` WHERE status = 'paid'",
        ),
        ("unused", ModelKind::Table, "SELECT id FROM `p.raw.orders`"),
        (
            "report",
            ModelKind::Table,
            "SELECT s.id, c.amount FROM `p.d.stage` AS s JOIN `p.d.copy` AS c ON c.id = s.id",
        ),
    ]);
    let classes = Classes {
        protected: Selection {
            models: vec!["report".into()],
            scopes: vec![],
        },
        editable: Selection {
            models: vec!["stage".into(), "copy".into(), "unused".into()],
            scopes: vec![],
        },
    };
    let roles = classify(&p, &classes, &ScopeLookup::new(), &NoQueries);
    assert_eq!(roles["p.d.report"], "protected");
    assert_eq!(roles["p.d.unused"], "editable");
    let result = search(
        &p,
        &roles,
        &SearchOptions {
            max_seconds: 120.0,
            ..SearchOptions::default()
        },
    );
    let json = result.to_json(&p);
    assert_eq!(json["observable"], json!(["p.d.report"]));
    let best = result.front.iter().min_by_key(|s| s.models).unwrap();
    assert!(best.models < result.baseline.models, "{json}");
    assert!(best.sql.contains_key("p.d.report"));
    assert!(!best.sql.contains_key("p.d.unused"));
    assert!(json["evidence"].as_str().unwrap().contains("proved"));
    // a scope name that is not saved is refused
    assert!(parse_classes(
        &json!({"protected": {"scopes": ["ghost"]}}),
        &ScopeLookup::new()
    )
    .is_err());
    assert!(parse_classes(&json!({"protected": {"models": [""]}}), &ScopeLookup::new()).is_err());
}

fn write(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn shared_project() -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    files.insert(
        "workflow_settings.yaml".into(),
        "defaultProject: p\ndefaultDataset: d\n".into(),
    );
    files.insert(
        "definitions/orders.sqlx".into(),
        "config { type: \"declaration\", database: \"p\", schema: \"raw\", name: \"orders\" }\n"
            .into(),
    );
    files.insert(
        "definitions/a.sqlx".into(),
        "config { type: \"table\" }\n-- keep this comment\nWITH paid AS (\n    SELECT id, amount, status FROM ${ref(\"orders\")} WHERE status = 'paid' AND amount > 0\n)\nSELECT id, amount FROM paid\n".into(),
    );
    files.insert(
        "definitions/b.sqlx".into(),
        "config { type: \"view\" }\nWITH paid AS (\n  SELECT id, amount, status FROM ${ref(\"orders\")} WHERE status = 'paid' AND amount > 0\n)\nSELECT id FROM paid WHERE amount > 10\n".into(),
    );
    files.insert(
        "definitions/c.sqlx".into(),
        "config { type: \"view\" }\nSELECT id FROM ${ref(\"b\")}\n".into(),
    );
    files
}

#[test]
fn shared_models_are_a_checked_patch_not_an_edit() {
    let files = shared_project();
    let pipeline = load_from_files(&files, None).unwrap();
    let groups = repeated_ctes(&pipeline, &files, 3);
    let group = groups
        .iter()
        .find(|g| g.sites.len() == 2)
        .expect("a repeated WITH table");
    assert!(group.extractable(), "{}", group.to_json());
    assert_eq!(group.suggested_name(), "paid");
    assert_eq!(cte_bodies(&files["definitions/a.sqlx"], "paid").len(), 1);
    let options = ExtractOptions {
        pipeline: Some(&pipeline),
        min_nodes: Some(3),
        ..ExtractOptions::default()
    };
    let patch = extract_shared_model(&files, &group.id, &options).unwrap();
    assert_eq!(patch.new_file, "definitions/paid.sqlx");
    assert!(patch.files["definitions/paid.sqlx"].starts_with(
        "config {\n  type: \"view\",\n  assertions: {\n    nonNull: [\"amount\", \"status\"]\n  }\n}\n\nSELECT id, amount, status FROM ${ref(\"orders\")}"
    ));
    let a = &patch.files["definitions/a.sqlx"];
    assert!(
        a.contains("-- keep this comment"),
        "the rest of the file is kept: {a}"
    );
    assert!(a.contains("FROM ${ref(\"paid\")}"), "{a}");
    assert!(patch
        .diff
        .contains("diff --git a/definitions/a.sqlx b/definitions/a.sqlx"));
    assert!(patch.diff.contains("new file mode 100644"));
    let verdict = patch.verdict();
    assert!(
        verdict == "proven" || verdict == "proven_with_assumptions",
        "{}",
        serde_json::to_string_pretty(&patch.to_json()).unwrap()
    );
    let downstream = patch
        .checks
        .iter()
        .find(|c| c.model == "p.d.c")
        .expect("the reader of an edited model");
    assert_eq!(downstream.role, "downstream");
    assert_eq!(downstream.label, "unchanged");
    // the input files are untouched
    assert_eq!(files, shared_project());
    // bad requests
    assert!(extract_shared_model(&files, "nope", &options).is_err());
    let bad_name = ExtractOptions {
        name: Some("1bad".into()),
        ..ExtractOptions {
            pipeline: Some(&pipeline),
            min_nodes: Some(3),
            ..ExtractOptions::default()
        }
    };
    assert!(extract_shared_model(&files, &group.id, &bad_name).is_err());
    let bad_kind = ExtractOptions {
        kind: Some("incremental".into()),
        ..ExtractOptions {
            pipeline: Some(&pipeline),
            min_nodes: Some(3),
            ..ExtractOptions::default()
        }
    };
    assert!(extract_shared_model(&files, &group.id, &bad_kind).is_err());
}

fn sources() -> Map<String, Value> {
    json!({"raw.orders": {"columns": {"id": "INT64", "amount": "INT64", "status": "STRING"}, "key": ["id"]}})
        .as_object()
        .unwrap()
        .clone()
}

fn tables(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(n, s)| (n.to_string(), s.to_string()))
        .collect()
}

#[test]
fn the_minimizer_folds_merges_and_proves_every_protected_table() {
    let input = tables(&[
        ("stage", "SELECT id, amount, status FROM raw.orders WHERE status = 'paid'"),
        ("copy", "SELECT id, amount, status FROM raw.orders WHERE status = 'paid'"),
        ("unused", "SELECT id FROM raw.orders"),
        ("report", "SELECT s.id, c.amount FROM stage AS s JOIN copy AS c ON c.id = s.id WHERE s.amount > 10"),
    ]);
    let options = MinimizeOptions {
        sources: sources(),
        max_seconds: Some(120.0),
        ..MinimizeOptions::default()
    };
    let result = minimize_tables(&input, &["report".into()], &options).unwrap();
    assert!(
        result.improved(),
        "{}",
        serde_json::to_string_pretty(&result.to_json()).unwrap()
    );
    assert!(result.removed.contains(&"unused".to_string()));
    assert_eq!(result.proofs["report"].status, "proved");
    assert!(result.score < result.original_score);
    // the answer is checked again independently
    let candidate: Vec<(String, String)> = result
        .tables
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let proofs = verify_tables(&input, &candidate, &["report".into()], &options).unwrap();
    assert!(proofs["report"].holds(), "{:?}", proofs);
    // a candidate that changes the rows is never proved
    let wrong = tables(&[(
        "report",
        "SELECT id, amount FROM raw.orders WHERE amount > 10",
    )]);
    let proofs = verify_tables(&input, &wrong, &["report".into()], &options).unwrap();
    assert_eq!(proofs["report"].status, "unknown");
    let missing = verify_tables(
        &input,
        &tables(&[("stage", "SELECT 1 AS x")]),
        &["report".into()],
        &options,
    )
    .unwrap();
    assert_eq!(missing["report"].status, "missing");
    assert_eq!(pipeline_score(&BTreeMap::new()), 0.0);
}

#[test]
fn the_minimizer_refuses_bad_input_and_keeps_fixed_tables() {
    let options = MinimizeOptions {
        sources: sources(),
        ..MinimizeOptions::default()
    };
    assert!(minimize_tables(&[], &[], &options).is_err());
    assert!(
        minimize_tables(&tables(&[("a", "SELECT 1 AS x")]), &["b".into()], &options)
            .unwrap_err()
            .0
            .contains("protected table 'b'")
    );
    let cycle = tables(&[("a", "SELECT x FROM b"), ("b", "SELECT x FROM a")]);
    assert!(minimize_tables(&cycle, &["a".into()], &options)
        .unwrap_err()
        .0
        .contains("cycle"));
    let other = MinimizeOptions {
        dialect: Some("snowflake".into()),
        ..options.clone()
    };
    assert!(minimize_tables(&tables(&[("a", "SELECT 1 AS x")]), &["a".into()], &other).is_err());
    let twice = vec![
        ("a".to_string(), "SELECT 1 AS x".to_string()),
        ("a".to_string(), "SELECT 2 AS x".to_string()),
    ];
    assert!(minimize_tables(&twice, &["a".into()], &options).is_err());

    // an incremental table is never folded: the table it reads stays and is proved unchanged
    let input = tables(&[
        (
            "stage",
            "SELECT id, amount FROM raw.orders WHERE status = 'paid'",
        ),
        ("inc", "SELECT id, amount FROM stage"),
        ("report", "SELECT id FROM inc"),
    ]);
    let keep = MinimizeOptions {
        incremental: vec!["inc".into()],
        ..options.clone()
    };
    let result = minimize_tables(&input, &["report".into()], &keep).unwrap();
    assert_eq!(result.tables["inc"], "SELECT id, amount FROM stage");
    assert!(result.tables.contains_key("stage"));
    // a script is returned exactly as written
    let script = tables(&[
        ("s", "SELECT 1 AS x; SELECT 2 AS x"),
        ("r", "SELECT 1 AS y"),
    ]);
    let result = minimize_tables(&script, &["s".into(), "r".into()], &options).unwrap();
    assert_eq!(result.tables["s"], "SELECT 1 AS x; SELECT 2 AS x");
    assert_eq!(result.proofs["s"].status, "unchanged");
    // the eval harness entry point
    let case = json!({"tables": {"t": "SELECT id FROM raw.orders"}, "protected": ["t"], "sources": sources()});
    assert_eq!(
        minimize_case(&case).unwrap()["t"],
        "SELECT id FROM raw.orders"
    );
}

#[test]
fn checked_tables_may_lose_columns_but_stay_proved() {
    let input = tables(&[
        ("wide", "SELECT id, amount, status FROM raw.orders"),
        ("report", "SELECT id, amount FROM wide"),
    ]);
    let options = MinimizeOptions {
        sources: sources(),
        checked: vec!["wide".into()],
        ..MinimizeOptions::default()
    };
    let result = minimize_tables(&input, &["report".into()], &options).unwrap();
    assert_ne!(result.proofs["report"].status, "unknown");
    for proof in result.proofs.values() {
        assert!(proof.holds());
    }
}

fn reduction_project() -> TempDir {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(
        root,
        "workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: d\n",
    );
    write(
        root,
        "definitions/orders.sqlx",
        "config { type: \"declaration\", database: \"p\", schema: \"raw\", name: \"orders\" }\n",
    );
    write(root, "definitions/stage.sqlx", "config { type: \"view\" }\nSELECT id, amount, status FROM ${ref(\"orders\")} WHERE status = 'paid'\n");
    write(root, "definitions/report.sqlx", "config {\n  type: \"table\",\n  tags: [\"daily\"]\n}\n-- the report\nSELECT id, amount FROM ${ref(\"stage\")} WHERE amount > 10\n");
    write(
        root,
        "definitions/unused.sqlx",
        "config { type: \"table\" }\nSELECT id FROM ${ref(\"orders\")}\n",
    );
    dir
}

fn reduce_options() -> ReduceOptions {
    ReduceOptions {
        source_columns: json!({"p.raw.orders": {"columns": {"id": "INT64", "amount": "INT64", "status": "STRING"}}}).as_object().unwrap().clone(),
        max_seconds: 120.0,
        ..ReduceOptions::default()
    }
}

#[test]
fn project_reduction_is_a_verified_patch_that_writes_nothing() {
    let dir = reduction_project();
    let before = read_project_files(dir.path());
    let result = reduce_project(dir.path(), &["report".into()], &reduce_options()).unwrap();
    let json = result.to_json();
    assert!(
        result.verified,
        "{}",
        serde_json::to_string_pretty(&json).unwrap()
    );
    assert_eq!(result.keep, vec!["p.d.report"]);
    assert!(result
        .removed
        .iter()
        .any(|r| r["model"] == "p.d.unused" && r["why"] == "not needed by any kept output"));
    assert!(result.removed.iter().any(|r| r["model"] == "p.d.stage"));
    let actions: BTreeMap<String, String> = result
        .files
        .iter()
        .map(|f| (f.path.clone(), f.action.clone()))
        .collect();
    assert_eq!(actions["definitions/unused.sqlx"], "delete");
    assert_eq!(actions["definitions/stage.sqlx"], "delete");
    assert_eq!(actions["definitions/report.sqlx"], "modify");
    let report = result
        .files
        .iter()
        .find(|f| f.path == "definitions/report.sqlx")
        .unwrap();
    assert!(
        report
            .after
            .starts_with("config {\n  type: \"table\",\n  tags: [\"daily\"]\n}\n-- the report\n"),
        "{}",
        report.after
    );
    assert!(
        report.after.contains("${ref(\"orders\")}"),
        "{}",
        report.after
    );
    assert!(json["diff"]
        .as_str()
        .unwrap()
        .contains("deleted file mode 100644"));
    let verdict = result.verdict();
    assert!(
        verdict == "proven" || verdict == "proven_with_assumptions",
        "{verdict}"
    );
    assert!(result.actions_after < result.actions_before);
    // nothing on disk changed
    assert_eq!(read_project_files(dir.path()), before);
    // applying is explicit, and only into the folder the caller names
    let copy = TempDir::new().unwrap();
    for (path, text) in &before {
        write(copy.path(), path, text);
    }
    result.apply(copy.path()).unwrap();
    let applied = read_project_files(copy.path());
    assert!(!applied.contains_key("definitions/unused.sqlx"));
    assert!(applied["definitions/report.sqlx"].contains("${ref(\"orders\")}"));
}

#[test]
fn project_reduction_apply_refuses_stale_or_conflicting_files_without_partial_writes() {
    let dir = reduction_project();
    let before = read_project_files(dir.path());
    let result = reduce_project(dir.path(), &["report".into()], &reduce_options()).unwrap();
    assert!(result.verified, "{}", result.to_json());

    let copy_project = || {
        let copy = TempDir::new().unwrap();
        for (path, text) in &before {
            write(copy.path(), path, text);
        }
        copy
    };

    // 1. User edited a file slated for modification -> conflict, nothing written or deleted.
    let copy_mod = copy_project();
    write(
        copy_mod.path(),
        "definitions/report.sqlx",
        "config { type: \"table\" }\n-- user edit\nSELECT id FROM ${ref(\"stage\")}\n",
    );
    let expected_mod = read_project_files(copy_mod.path());
    let err = result.apply(copy_mod.path()).unwrap_err();
    assert!(err.0.contains("definitions/report.sqlx"), "{}", err.0);
    assert_eq!(read_project_files(copy_mod.path()), expected_mod);

    // 2. User edited a file slated for deletion -> conflict, nothing written or deleted.
    let copy_del = copy_project();
    write(
        copy_del.path(),
        "definitions/unused.sqlx",
        "config { type: \"table\" }\n-- user edit\nSELECT id, 1 AS extra FROM ${ref(\"orders\")}\n",
    );
    let expected_del = read_project_files(copy_del.path());
    let err = result.apply(copy_del.path()).unwrap_err();
    assert!(err.0.contains("definitions/unused.sqlx"), "{}", err.0);
    assert_eq!(read_project_files(copy_del.path()), expected_del);

    // 3. A file slated for deletion was already removed -> conflict, other files untouched.
    let copy_missing = copy_project();
    fs::remove_file(copy_missing.path().join("definitions/unused.sqlx")).unwrap();
    let expected_missing = read_project_files(copy_missing.path());
    let err = result.apply(copy_missing.path()).unwrap_err();
    assert!(err.0.contains("definitions/unused.sqlx"), "{}", err.0);
    assert_eq!(read_project_files(copy_missing.path()), expected_missing);

    // 4. A file already exists at a planned addition path -> conflict, nothing written or deleted.
    let copy_add = copy_project();
    write(
        copy_add.path(),
        "definitions/shared_orders.sqlx",
        "config { type: \"view\" }\n-- pre-existing user file\nSELECT 1 AS keep_me\n",
    );
    let expected_add = read_project_files(copy_add.path());
    let mut with_add = result.clone();
    with_add.files.push(FileChange {
        path: "definitions/shared_orders.sqlx".into(),
        action: "add".into(),
        before: String::new(),
        after: "config { type: \"view\" }\nSELECT id FROM ${ref(\"orders\")}\n".into(),
    });
    let err = with_add.apply(copy_add.path()).unwrap_err();
    assert!(
        err.0.contains("definitions/shared_orders.sqlx"),
        "{}",
        err.0
    );
    assert_eq!(read_project_files(copy_add.path()), expected_add);
}

#[test]
fn drop_only_reduction_removes_only_unneeded_actions() {
    let dir = reduction_project();
    let options = ReduceOptions {
        rewrite: false,
        ..reduce_options()
    };
    let result = reduce_project(dir.path(), &["definitions/report.sqlx".into()], &options).unwrap();
    assert!(result.verified, "{}", result.to_json());
    let paths: Vec<&str> = result.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["definitions/unused.sqlx"]);
    assert_eq!(result.proofs["p.d.report"]["status"], json!("unchanged"));
    // bad keeps
    assert!(reduce_project(dir.path(), &["ghost".into()], &options)
        .unwrap_err()
        .0
        .contains("not an action"));
    assert!(reduce_project(dir.path(), &["orders".into()], &options)
        .unwrap_err()
        .0
        .contains("declaration"));
    assert!(reduce_project(dir.path(), &[], &options).is_err());
    // an unverified reduction is never applied
    let mut unverified = result.clone();
    unverified.verified = false;
    assert!(unverified.apply(dir.path()).is_err());
}

#[test]
fn the_reduce_page_validates_and_runs_in_the_background() {
    let dir = reduction_project();
    let files = read_project_files(dir.path());
    let pipeline = load_from_files(&files, None).unwrap();
    let payload = reduction_payload(Some(&pipeline), "acme", true);
    assert_eq!(payload["loaded"], json!(true));
    assert!(payload["actions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["key"] == "p.d.report"));
    assert_eq!(reduction_payload(None, "", false)["loaded"], json!(false));
    let known = pipeline.models.keys().cloned().collect();
    assert!(parse_request(&json!({"keep": []}), &known).is_err());
    assert!(parse_request(&json!({"keep": ["ghost"]}), &known).is_err());
    assert!(parse_request(
        &json!({"keep": ["p.d.report"], "table_type": "incremental"}),
        &known
    )
    .is_err());
    assert!(parse_request(&json!({"keep": ["p.d.report"], "max_seconds": 0}), &known).is_err());
    assert!(parse_request(&json!({"keep": ["p.d.report"], "strict": "yes"}), &known).is_err());
    let request = parse_request(
        &json!({"keep": ["p.d.report", "p.d.report"], "drop_only": true, "max_seconds": 30}),
        &known,
    )
    .unwrap();
    assert_eq!(request.keep, vec!["p.d.report"]);
    let job = ReductionJob::new();
    assert_eq!(job.status()["state"], json!("idle"));
    job.start(files.clone(), request.clone()).unwrap();
    let done = job.wait();
    assert_eq!(done["state"], json!("done"), "{done}");
    assert_eq!(done["result"]["verified"], json!(true));
    assert_eq!(
        read_project_files(dir.path()),
        files,
        "the job never writes into the project"
    );
}

// ---------------------------------------------------------------------------------- time limits

/// An expired deadline: every prover call is cut short before it starts, whatever the machine.
const EXPIRED: Option<std::time::Duration> = Some(std::time::Duration::ZERO);

#[test]
fn prove_models_reports_a_timeout_instead_of_a_verdict() {
    let p = chain();
    let free = prove_models(&p, "p.d.b", "b2", &ProveModelsOptions::default()).unwrap();
    assert!(free.proven() && !free.timed_out, "{free:?}");
    assert!(free.to_json().get("timed_out").is_none());
    let roomy = ProveModelsOptions {
        timeout: Some(std::time::Duration::from_secs(3600)),
        ..ProveModelsOptions::default()
    };
    assert!(prove_models(&p, "p.d.b", "b2", &roomy).unwrap().proven());

    let cut = ProveModelsOptions {
        timeout: EXPIRED,
        ..ProveModelsOptions::default()
    };
    let result = prove_models(&p, "p.d.b", "b2", &cut).unwrap();
    assert_eq!(result.status, "unknown", "{result:?}");
    assert!(result.timed_out && !result.proven());
    assert!(
        kumosql_prover::deadline::is_timeout_reason(&result.reason),
        "{}",
        result.reason
    );
    assert_eq!(result.to_json()["timed_out"], json!(true));
    // a pair that is not the same table never becomes equivalent because time ran out
    let conditional = ProveModelsOptions {
        conditional: true,
        ..cut.clone()
    };
    let result = prove_models(&p, "p.d.b", "p.d.other", &conditional).unwrap();
    assert_ne!(result.status, "equivalent");
    // the same table needs no proof, so no limit applies
    assert!(prove_models(&p, "c", "c", &cut).unwrap().proven());
}

#[test]
fn consolidation_is_unknown_when_its_proof_times_out() {
    // arithmetic can fail, so the cheap congruence route does not apply and the prover decides
    let p = pipeline(vec![
        (
            "a",
            ModelKind::View,
            "SELECT id, amount * 2 AS amount FROM `p.raw.orders` WHERE status = 'paid'",
        ),
        (
            "c",
            ModelKind::Table,
            "SELECT id, amount FROM `p.d.a` WHERE amount > 10",
        ),
    ]);
    let tables = ["a".to_string()];
    let accepting = ConsolidateOptions {
        admission: kumosql_prover::admission::AdmissionPolicy {
            authorized_facts: false,
            accept_error_scope: true,
        },
        ..ConsolidateOptions::default()
    };
    let free = consolidate_tables(&p, &tables, "c", &accepting).unwrap();
    assert!(free.proven() && !free.timed_out, "{}", free.to_json());
    assert!(free.to_json().get("timed_out").is_none());

    let options = ConsolidateOptions {
        timeout: EXPIRED,
        ..accepting
    };
    let cut = consolidate_tables(&p, &tables, "c", &options).unwrap();
    assert_eq!(cut.status, "unknown", "{}", cut.to_json());
    assert!(cut.timed_out && !cut.proven());
    assert!(cut.reason.contains("timed out"), "{}", cut.reason);
    assert_eq!(cut.to_json()["timed_out"], json!(true));
    // the fold is still previewed, and the pipeline is untouched
    assert!(cut.sql.starts_with("WITH a AS"), "{}", cut.sql);
    assert_eq!(
        p.models["p.d.c"].sql,
        "SELECT id, amount FROM `p.d.a` WHERE amount > 10"
    );
}

#[test]
fn a_timed_out_proof_never_verifies_a_changed_table() {
    let input = tables(&[
        (
            "stage",
            "SELECT id, amount, status FROM raw.orders WHERE status = 'paid'",
        ),
        ("report", "SELECT id, amount FROM stage WHERE amount > 10"),
    ]);
    let rewritten = tables(&[(
        "report",
        "SELECT id, amount FROM raw.orders WHERE status = 'paid' AND amount > 10",
    )]);
    let options = MinimizeOptions {
        sources: sources(),
        ..MinimizeOptions::default()
    };
    // the candidate is provable ...
    let proofs = verify_tables(&input, &rewritten, &["report".into()], &options).unwrap();
    assert_eq!(proofs["report"].status, "proved", "{:?}", proofs);
    // ... but not within an expired limit, and then it is unknown, with the reason saying why
    let expired = MinimizeOptions {
        timeout: EXPIRED,
        ..options.clone()
    };
    let proofs = verify_tables(&input, &rewritten, &["report".into()], &expired).unwrap();
    assert_eq!(proofs["report"].status, "unknown", "{:?}", proofs);
    assert!(!proofs["report"].holds());
    assert!(
        kumosql_prover::deadline::is_timeout_reason(&proofs["report"].reason),
        "{}",
        proofs["report"].reason
    );
    // a table that is unchanged needs no proof
    let same = verify_tables(&input, &input, &["report".into()], &expired).unwrap();
    assert!(same["report"].holds(), "{:?}", same);

    // the search finds nothing it cannot prove in time
    let found = minimize_tables(&input, &["report".into()], &options).unwrap();
    assert!(found.improved() && found.timed_out_proofs == 0);
    let cut = minimize_tables(&input, &["report".into()], &expired).unwrap();
    assert!(!cut.improved() && cut.moves.is_empty(), "{:?}", cut.moves);
    assert!(cut.timed_out_proofs > 0);
    assert_eq!(
        cut.tables,
        input.iter().cloned().collect::<BTreeMap<_, _>>()
    );
    assert_eq!(cut.proofs["report"].status, "unchanged");
}

#[test]
fn reduction_with_an_expired_limit_deletes_only_what_needs_no_proof() {
    let dir = reduction_project();
    let before = read_project_files(dir.path());
    let free = reduce_project(dir.path(), &["report".into()], &reduce_options()).unwrap();
    assert!(free.verified && !free.timed_out);
    assert!(free.to_json().get("timed_out").is_none());
    assert!(!free.moves.is_empty());

    let options = ReduceOptions {
        timeout: EXPIRED,
        ..reduce_options()
    };
    let cut = reduce_project(dir.path(), &["report".into()], &options).unwrap();
    assert!(cut.verified, "{}", cut.to_json());
    assert!(cut.timed_out);
    assert_eq!(cut.to_json()["timed_out"], json!(true));
    assert!(cut.moves.is_empty(), "{:?}", cut.moves);
    assert!(
        cut.rejected_moves
            .iter()
            .all(|m| m["why"].as_str().unwrap().contains("timed out")),
        "{:?}",
        cut.rejected_moves
    );
    assert!(
        cut.notes.iter().any(|n| n.contains("time limit")),
        "{:?}",
        cut.notes
    );
    // only the unneeded action goes; the queries that would have needed a proof stay as written
    let paths: Vec<(&str, &str)> = cut
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.action.as_str()))
        .collect();
    assert_eq!(paths, vec![("definitions/unused.sqlx", "delete")]);
    assert_eq!(read_project_files(dir.path()), before);
}

/// A compiled graph completes what the files name, but a patch still edits the original `.sqlx`
/// text: `${...}` expressions and `js` blocks come back byte for byte.
#[test]
fn project_reduction_with_a_compiled_graph_edits_the_original_sqlx_bytes() {
    const REPORT: &str = "config {\n  type: \"table\",\n  tags: [\"daily\"]\n}\njs {\n  const floor = 10;\n}\n-- the report\nSELECT id, amount FROM ${ref(\"stage\")} WHERE amount > ${floor}\n";
    let dir = reduction_project();
    write(dir.path(), "definitions/report.sqlx", REPORT);
    let options = reduce_options();
    let raw = reduce_project(dir.path(), &["report".into()], &options).unwrap();
    assert!(raw.verified, "{}", raw.to_json());

    let graph = json!({
        "tables": [
            {"type": "view", "target": {"database": "p", "schema": "d", "name": "stage"},
             "fileName": "definitions/stage.sqlx",
             "query": "SELECT id, amount, status FROM `p.raw.orders` WHERE status = 'paid'",
             "dependencyTargets": [{"database": "p", "schema": "raw", "name": "orders"}]},
            {"type": "table", "target": {"database": "p", "schema": "d", "name": "report"},
             "fileName": "definitions/report.sqlx",
             "query": "SELECT id, amount FROM `p.d.stage` WHERE amount > 10",
             "dependencyTargets": [{"database": "p", "schema": "d", "name": "stage"}]},
            {"type": "table", "target": {"database": "p", "schema": "d", "name": "unused"},
             "fileName": "definitions/unused.sqlx",
             "query": "SELECT id FROM `p.raw.orders`",
             "dependencyTargets": [{"database": "p", "schema": "raw", "name": "orders"}]}
        ],
        "declarations": [
            {"target": {"database": "p", "schema": "raw", "name": "orders"},
             "fileName": "definitions/orders.sqlx"}
        ]
    });
    let compiled = reduce_project(
        dir.path(),
        &["report".into()],
        &ReduceOptions {
            compiled_graph: Some(graph),
            ..options
        },
    )
    .unwrap();
    assert!(compiled.verified, "{}", compiled.to_json());
    assert_eq!(compiled.resolution.from_compiled_graph, 4);
    assert_eq!(compiled.resolution.from_sqlx, 0);
    assert_eq!(raw.resolution.from_compiled_graph, 0);
    // the same patch, byte for byte, as without the graph
    let texts = |r: &kumosql_refactor::project_reduction::ProjectReduction| -> Vec<(String, String, String)> {
        r.files
            .iter()
            .map(|f| (f.path.clone(), f.action.clone(), f.after.clone()))
            .collect()
    };
    assert_eq!(texts(&compiled), texts(&raw));
    // the report uses expressions that depend on its file: it is kept, never rewritten from
    // the compiled text, so its original bytes stay on disk
    assert!(
        compiled
            .files
            .iter()
            .all(|f| f.path != "definitions/report.sqlx"),
        "{}",
        compiled.to_json()
    );
    assert!(compiled
        .to_json()
        .to_string()
        .contains("depend on the file"));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("definitions/report.sqlx")).unwrap(),
        REPORT
    );
}

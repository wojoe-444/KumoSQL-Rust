//! Raw model pairs only. No workspace, project files, settings, or schema.

use kumosql_refactor::project_reduction::{
    project_score_sql, project_score_sqlx, reduce_queries, reduce_sqlx, ReduceOptions,
};
use kumosql_refactor::shared_models::{
    extract_shared_cte_sql, extract_shared_model_sqlx, repeated_ctes_sql, repeated_ctes_sqlx,
    ExtractOptions, PROVEN, PROVEN_WITH_ASSUMPTIONS, UNCHANGED,
};

#[test]
fn plain_sql_needs_no_schema_or_pipeline() {
    let models = [
        (
            "a",
            "WITH c AS (SELECT id, amount FROM orders WHERE amount > 0) SELECT id FROM c",
        ),
        (
            "b",
            "WITH c AS (SELECT id, amount FROM orders WHERE amount > 0) SELECT amount FROM c",
        ),
    ];
    let groups = repeated_ctes_sql(models, 3);
    let patch = extract_shared_cte_sql(
        models,
        &groups[0].id,
        &ExtractOptions {
            min_nodes: Some(3),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        matches!(patch.verdict(), PROVEN | PROVEN_WITH_ASSUMPTIONS),
        "{:?}",
        patch.checks
    );
    assert_eq!(patch.models.len(), 2);
    let reduction = reduce_queries(models, &["a".into()], None, &ReduceOptions::default()).unwrap();
    assert!(reduction.verified, "{:?}", reduction.notes);
    assert_eq!(reduction.actions_after, 1);
    assert!(reduction
        .files
        .iter()
        .any(|f| f.path == "b.sql" && f.action == "delete"));
}

#[test]
fn sqlx_extraction_preserves_source_and_checks_downstream() {
    let models = [
        ("orders", "SELECT 1 AS id, 2 AS amount"),
        (
            "a",
            r#"config { type: "table" }
-- keep this comment
WITH paid AS (SELECT id, amount FROM ${ref("orders")} WHERE amount > 0)
SELECT id FROM paid"#,
        ),
        (
            "b",
            r#"WITH paid AS (SELECT id, amount FROM ${ref("orders")} WHERE amount > 0)
SELECT amount FROM paid"#,
        ),
        ("reader", r#"SELECT id FROM ${ref("a")}"#),
    ];
    let groups = repeated_ctes_sqlx(models, 3).unwrap();
    assert_eq!(groups.len(), 1);
    assert!(groups[0].extractable(), "{}", groups[0].problem);
    let options = ExtractOptions {
        min_nodes: Some(3),
        ..Default::default()
    };
    let patch = extract_shared_model_sqlx(models, &groups[0].id, &options).unwrap();
    assert_eq!(patch.new_file, "definitions/paid_shared.sqlx");
    assert!(patch.files[&patch.new_file].contains(r#"${ref("orders")}"#));
    let edited = &patch.files["definitions/a.sqlx"];
    assert!(edited.starts_with("config { type: \"table\" }\n-- keep this comment\n"));
    assert!(edited.contains(r#"${ref("paid_shared")}"#));
    assert!(
        matches!(patch.verdict(), PROVEN | PROVEN_WITH_ASSUMPTIONS),
        "{}",
        patch.to_json()
    );
    assert!(patch
        .checks
        .iter()
        .any(|c| c.model == "reader" && c.label == UNCHANGED));
    assert!(extract_shared_model_sqlx(models, "missing", &options).is_err());
}

#[test]
fn sqlx_extraction_refuses_a_cte_bound_to_another_local_cte() {
    let models = [
        ("a", "WITH local_data AS (SELECT 1 AS id), copy AS (SELECT id FROM local_data WHERE id > 0) SELECT id FROM copy"),
        ("b", "WITH local_data AS (SELECT 1 AS id), copy AS (SELECT id FROM local_data WHERE id > 0) SELECT id + 1 AS next_id FROM copy"),
    ];
    let groups = repeated_ctes_sqlx(models, 3).unwrap();
    let group = groups.iter().find(|g| g.sites[0].cte == "copy").unwrap();
    assert!(!group.extractable());
    assert!(
        group.problem.contains("defined elsewhere"),
        "{}",
        group.problem
    );
    let options = ExtractOptions {
        min_nodes: Some(3),
        ..Default::default()
    };
    assert!(extract_shared_model_sqlx(models, &group.id, &options).is_err());
}

#[test]
fn sqlx_reduction_resolves_refs_and_rechecks_the_written_patch() {
    let models = [
        ("base", "SELECT 1 AS id, 2 AS amount"),
        (
            "output",
            r#"config { type: "view", name: "report" }
SELECT id FROM ${ref("base")} WHERE amount > 0"#,
        ),
        ("unused", "SELECT 3 AS id"),
    ];
    let score = project_score_sqlx(models).unwrap();
    let drop_only = reduce_sqlx(
        models,
        &["report"],
        &ReduceOptions {
            rewrite: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(drop_only.verified, "{:?}", drop_only.notes);
    assert_eq!(drop_only.score_before, score);
    assert_eq!(drop_only.files.len(), 1);
    assert_eq!(drop_only.files[0].path, "definitions/unused.sqlx");
    assert_eq!(drop_only.files[0].action, "delete");
    let result = reduce_sqlx(models, &["report"], &ReduceOptions::default()).unwrap();
    assert!(result.verified, "{:?}", result.notes);
    // Folding the constant query is optional. The output must survive with evidence,
    // and the unrelated definition must disappear in either search mode.
    assert_eq!(result.keep, ["report"]);
    assert!(result.proofs.contains_key("report"));
    assert!(result.actions_after < result.actions_before);
    let deletion = result
        .files
        .iter()
        .find(|f| f.path == "definitions/unused.sqlx")
        .unwrap();
    assert_eq!(deletion.action, "delete");
    assert_eq!(deletion.before, models[2].1);
    assert!(reduce_sqlx(models, &["unknown"], &ReduceOptions::default()).is_err());
}

#[test]
fn sqlx_score_uses_queries_only() {
    let sql = "SELECT 1 AS id";
    let models = [
        ("src", r#"config { type: "declaration", schema: "raw" }"#),
        ("one", "config { type: \"view\" }\nSELECT 1 AS id"),
    ];
    assert_eq!(
        project_score_sqlx(models).unwrap(),
        project_score_sql([sql])
    );
}

#[test]
fn inline_definitions_cannot_overwrite_each_other_or_supply_paths() {
    for models in [
        [("a", "SELECT 1"), ("A", "SELECT 2")],
        [("a", "SELECT 1"), ("b", "config { name: \"a\" }\nSELECT 2")],
        [("a", "SELECT 1"), ("../b", "SELECT 2")],
        [("a", "SELECT 1"), (" ", "SELECT 2")],
        [("a", "SELECT 1"), ("b", "config {")],
    ] {
        assert!(repeated_ctes_sqlx(models, 3).is_err());
        assert!(reduce_sqlx(models, &["a"], &ReduceOptions::default()).is_err());
    }
}

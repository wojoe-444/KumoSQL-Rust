//! Change impact, schema changes and snapshot diffs over a compiled graph.

use std::collections::BTreeSet;

use kumosql_pipeline::*;
use serde_json::json;

fn graph() -> serde_json::Value {
    json!({
        "projectConfig": {"defaultDatabase": "p", "defaultSchema": "d", "assertionSchema": "a"},
        "declarations": [
            {"target": {"database": "p", "schema": "raw", "name": "orders"},
             "actionDescriptor": {"columns": [{"path": ["amount"], "description": "In cents"}]}}
        ],
        "tables": [
            {"target": {"database": "p", "schema": "d", "name": "stg"}, "type": "view", "fileName": "definitions/stg.sqlx",
             "query": "SELECT id, amount, status, region FROM `p.raw.orders`",
             "dependencyTargets": [{"database": "p", "schema": "raw", "name": "orders"}]},
            {"target": {"database": "p", "schema": "d", "name": "paid"}, "type": "table",
             "query": "SELECT id, amount * 2 AS doubled, region FROM `p.d.stg` WHERE status = 'paid'",
             "dependencyTargets": [{"database": "p", "schema": "d", "name": "stg"}],
             "tags": ["daily"]},
            {"target": {"database": "p", "schema": "d", "name": "by_region"}, "type": "table",
             "query": "SELECT region, SUM(doubled) AS total FROM `p.d.paid` GROUP BY region",
             "dependencyTargets": [{"database": "p", "schema": "d", "name": "paid"}]},
            {"target": {"database": "p", "schema": "d", "name": "everything"}, "type": "view",
             "query": "SELECT * FROM `p.d.stg`",
             "dependencyTargets": [{"database": "p", "schema": "d", "name": "stg"}]},
            {"target": {"database": "p", "schema": "d", "name": "inc"}, "type": "incremental",
             "query": "SELECT id, amount FROM `p.d.stg`",
             "incrementalQuery": "SELECT id, amount FROM `p.d.stg` WHERE id > (SELECT MAX(id) FROM `p.d.inc`)",
             "assertions": {"uniqueKey": ["id"], "nonNull": ["id"]},
             "bigquery": {"partitionBy": "DATE(_PARTITIONTIME)", "clusterBy": ["id"]}}
        ],
        "assertions": [
            {"target": {"database": "p", "schema": "a", "name": "no_negative"},
             "query": "SELECT * FROM `p.d.paid` WHERE doubled < 0",
             "dependencyTargets": [{"database": "p", "schema": "d", "name": "paid"}]}
        ],
        "operations": [
            {"target": {"database": "p", "schema": "d", "name": "cleanup"}, "queries": ["DELETE FROM `p.d.paid` WHERE FALSE"]}
        ]
    })
}

fn pipeline() -> Pipeline {
    let mut schema = SourceSchema::new();
    schema.insert(
        "p.raw.orders".into(),
        ["id", "amount", "status", "region", "note"]
            .iter()
            .map(|c| (c.to_string(), "STRING".to_string()))
            .collect(),
    );
    load_compiled_graph_value(&graph(), Some(schema)).unwrap()
}

#[test]
fn compiled_graph_loads() {
    let p = pipeline();
    assert_eq!(p.default_project, "p");
    assert_eq!(p.default_assertion_dataset, "a");
    assert_eq!(p.models.len(), 7);
    assert_eq!(p.models["p.a.no_negative"].kind, ModelKind::Assertion);
    assert_eq!(p.models["p.d.cleanup"].kind, ModelKind::Operations);
    assert_eq!(
        p.models["p.d.inc"].unique_keys,
        vec![vec!["id".to_string()]]
    );
    assert_eq!(p.models["p.d.inc"].incremental_sql.len(), 1);
    assert!(p.models["p.d.inc"].config_reads.contains(&"id".to_string()));
    assert_eq!(p.models["p.d.paid"].tags, ["daily"]);
    assert_eq!(
        p.column_docs["p.raw.orders"]["amount"]["description"],
        "In cents"
    );
    assert!(load_compiled_graph_value(&json!([1]), None).is_err());
    let bad = load_compiled_graph_value(&json!({"tables": "nope", "graphErrors": {"compilationErrors": [{"actionName": "x", "message": "boom"}]}}), None).unwrap();
    let codes: BTreeSet<String> = bad.diagnostics.iter().map(|d| d.code.clone()).collect();
    assert!(codes.contains("invalid_entry") && codes.contains("compilation_error"));
}

#[test]
fn drop_column_breaks_readers_and_their_readers() {
    let p = pipeline();
    let impact = assess_change(
        &p,
        ChangeKind::DropColumn,
        "p.raw.orders",
        Some("amount"),
        &[],
    )
    .unwrap();
    let get = |m: &str| {
        impact
            .affected
            .iter()
            .find(|a| a.model == m)
            .unwrap_or_else(|| panic!("{m} not affected: {impact:?}"))
    };
    let stg = get("p.d.stg");
    assert_eq!(stg.severity, Severity::Breaks);
    assert_eq!(stg.via, Via::OutputColumn);
    assert_eq!(stg.distance, 1);
    assert_eq!(stg.path, ["p.raw.orders", "p.d.stg"]);
    let paid = get("p.d.paid");
    assert_eq!(paid.severity, Severity::BreaksIndirectly);
    assert_eq!(paid.distance, 2);
    assert_eq!(get("p.d.by_region").distance, 3);
    assert_eq!(impact.safe_to_delete, "unknown");
    assert!(impact.target_known);
    // a column only filtered on still breaks its reader
    let status = assess_change(&p, ChangeKind::DropColumn, "p.d.stg", Some("status"), &[]).unwrap();
    let paid = status
        .affected
        .iter()
        .find(|a| a.model == "p.d.paid")
        .unwrap();
    assert_eq!(paid.via, Via::ConditionOnly);
    assert_eq!(paid.severity, Severity::Breaks);
    assert!(!paid.reasons.is_empty());
}

#[test]
fn change_expression_tracks_values_and_behaviour() {
    let p = pipeline();
    let impact = assess_change(
        &p,
        ChangeKind::ChangeExpression,
        "p.d.stg",
        Some("status"),
        &[],
    )
    .unwrap();
    let paid = impact
        .affected
        .iter()
        .find(|a| a.model == "p.d.paid")
        .unwrap();
    assert_eq!(paid.severity, Severity::MayChangeBehavior);
    let downstream = impact
        .affected
        .iter()
        .find(|a| a.model == "p.d.by_region")
        .unwrap();
    assert_eq!(downstream.severity, Severity::MayChangeBehavior);
    assert_eq!(downstream.via, Via::ModelDependency);
    let amount = assess_change(
        &p,
        ChangeKind::ChangeExpression,
        "p.d.stg",
        Some("amount"),
        &[],
    )
    .unwrap();
    let paid = amount
        .affected
        .iter()
        .find(|a| a.model == "p.d.paid")
        .unwrap();
    assert_eq!(paid.severity, Severity::ChangesValues);
    let total = amount
        .affected
        .iter()
        .find(|a| a.model == "p.d.by_region")
        .unwrap();
    assert_eq!(total.severity, Severity::ChangesValues);
    assert_eq!(total.distance, 2);
}

#[test]
fn rename_and_drop_table() {
    let p = pipeline();
    let rename = assess_change(
        &p,
        ChangeKind::RenameColumn,
        "p.d.paid",
        Some("region"),
        &[],
    )
    .unwrap();
    assert!(rename
        .affected
        .iter()
        .any(|a| a.model == "p.d.by_region" && a.severity == Severity::Breaks));
    let drop = assess_change(&p, ChangeKind::DropTable, "p.d.stg", None, &[]).unwrap();
    let models: BTreeSet<&str> = drop.affected.iter().map(|a| a.model.as_str()).collect();
    for m in [
        "p.d.paid",
        "p.d.everything",
        "p.d.inc",
        "p.d.by_region",
        "p.a.no_negative",
    ] {
        assert!(models.contains(m), "{m} missing from {models:?}");
    }
    assert!(assess_change(&p, ChangeKind::DropColumn, "p.d.stg", None, &[]).is_err());
    let missing = assess_change(&p, ChangeKind::DropColumn, "p.d.stg", Some("zzz"), &[]).unwrap();
    assert!(!missing.target_known);
    assert!(missing
        .incomplete_reasons
        .contains(&"target_not_found".to_string()));
    let terminal = assess_change(&p, ChangeKind::DropTable, "p.d.by_region", None, &[]).unwrap();
    assert!(terminal.terminal);
    assert!(!terminal.complete);
}

#[test]
fn observed_readers_from_job_history() {
    let p = pipeline();
    let jobs = vec![
        ObservedRead::from_json(&json!({
            "job_id": "j1", "creation_time": "2026-05-01T00:00:00Z",
            "destination_table": {"project_id": "bi", "dataset_id": "dash", "table_id": "weekly"},
            "referenced_tables": [{"project_id": "p", "dataset_id": "d", "table_id": "by_region"}]
        }))
        .unwrap(),
        ObservedRead::from_json(&json!({
            "job_id": "j2", "creation_time": "2026-05-02T00:00:00Z",
            "destination": "p.d.paid",
            "referenced_tables": ["p.d.stg"]
        }))
        .unwrap(),
        ObservedRead::from_json(&json!({"job_id": "j3", "referenced_tables": ["p.d.stg"]}))
            .unwrap(),
    ];
    let graph = build_query_graph(&p, &jobs, &GraphOptions::default());
    let both = graph
        .edges
        .iter()
        .find(|e| e.upstream == "p.d.stg" && e.downstream == "p.d.paid")
        .unwrap();
    assert!(both.declared && both.observed);
    assert_eq!(both.confidence, Confidence::High);
    assert_eq!(both.source(), "both");
    assert_eq!(graph.unattributed_observation_count, 1);
    assert!(graph.unresolved_observation_count >= 1);
    let impact = assess_change(
        &p,
        ChangeKind::DropColumn,
        "p.raw.orders",
        Some("region"),
        &jobs,
    )
    .unwrap();
    assert!(impact.observed_checked);
    let weekly = impact
        .observed
        .iter()
        .find(|o| o.model == "bi.dash.weekly")
        .expect("observed reader");
    assert_eq!(weekly.effect, "may_break");
    assert_eq!(weekly.last_seen.as_deref(), Some("2026-05-01T00:00:00Z"));
    let report = p.report(&ReportOptions {
        observed_reads: jobs,
        ..ReportOptions::default()
    });
    assert!(report["completeness"]["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|g| g["origin"] == "observed"));
}

#[test]
fn graph_depth_datasets_and_focus() {
    let p = pipeline();
    let g = build_query_graph(&p, &[], &GraphOptions::default());
    assert_eq!(g.depth("p.raw.orders"), Some(0));
    assert_eq!(g.depth("p.d.stg"), Some(1));
    assert_eq!(g.depth("p.d.by_region"), Some(3));
    assert!(g.datasets["d"].contains(&"p.d.paid".to_string()));
    let order = &g.order;
    let pos = |k: &str| order.iter().position(|o| o == k).unwrap();
    assert!(pos("p.d.stg") < pos("p.d.paid"));
    let focus = g.focus("p.d.paid", 1, 1);
    let ids: BTreeSet<&str> = focus.nodes.iter().map(|n| n.id.as_str()).collect();
    for id in ["p.d.stg", "p.d.paid", "p.d.by_region", "p.a.no_negative"] {
        assert!(ids.contains(id), "{id} missing from {ids:?}");
    }
    assert!(
        !ids.contains("p.raw.orders"),
        "two hops up is outside the focus: {ids:?}"
    );
    assert!(focus
        .edges
        .iter()
        .all(|e| ids.contains(e.upstream.as_str()) && ids.contains(e.downstream.as_str())));
}

#[test]
fn schema_changes_run_through_the_pipeline() {
    let p = pipeline();
    let added = assess_schema_change(
        &p,
        "p.raw.orders",
        &SchemaChange::AddColumn {
            column: "currency".into(),
        },
    )
    .unwrap();
    assert!(added.breaks.is_empty());
    let models: Vec<&str> = added
        .output_changes
        .iter()
        .map(|e| e.model.as_str())
        .collect();
    assert!(
        models.contains(&"p.d.everything") || models.is_empty(),
        "{models:?}"
    );
    let dropped = assess_schema_change(
        &p,
        "p.raw.orders",
        &SchemaChange::DropColumn {
            column: "region".into(),
        },
    )
    .unwrap();
    assert!(
        dropped.breaks.iter().any(|e| e.model == "p.d.stg"),
        "{dropped:?}"
    );
    let star = assess_schema_change(
        &p,
        "p.d.stg",
        &SchemaChange::RenameColumn {
            column: "status".into(),
            to: "state".into(),
        },
    )
    .unwrap();
    assert!(star.breaks.iter().any(|e| e.model == "p.d.paid"));
    let everything = star
        .output_changes
        .iter()
        .find(|e| e.model == "p.d.everything")
        .expect("the star passes the rename on");
    assert_eq!(everything.added, ["state"]);
    assert_eq!(everything.removed, ["status"]);
    let retyped = assess_schema_change(
        &p,
        "p.d.stg",
        &SchemaChange::RetypeColumn {
            column: "region".into(),
            to: "INT64".into(),
        },
    )
    .unwrap();
    assert!(retyped
        .output_changes
        .iter()
        .any(|e| e.model == "p.d.paid" && e.retyped == ["region"]));
    assert!(retyped
        .output_changes
        .iter()
        .any(|e| e.model == "p.d.by_region" && e.retyped == ["region"]));
    assert!(assess_schema_change(
        &p,
        "p.raw.orders",
        &SchemaChange::DropColumn {
            column: "nope".into()
        }
    )
    .is_err());
}

#[test]
fn diffs_two_snapshots() {
    let before = pipeline();
    let mut changed = graph();
    changed["tables"][1]["query"] = json!(
        "SELECT id, amount * 3 AS doubled, region, status FROM `p.d.stg` WHERE status = 'paid'"
    );
    changed["tables"].as_array_mut().unwrap().push(json!({"target": {"database": "p", "schema": "d", "name": "fresh"}, "query": "SELECT 1 AS x"}));
    let mut schema = SourceSchema::new();
    schema.insert(
        "p.raw.orders".into(),
        ["id", "amount", "status", "region", "note"]
            .iter()
            .map(|c| (c.to_string(), String::new()))
            .collect(),
    );
    let after = load_compiled_graph_value(&changed, Some(schema)).unwrap();
    let diff = diff_pipelines(&before, &after);
    assert_eq!(diff.added_tables, ["p.d.fresh"]);
    let paid = diff.changed.iter().find(|t| t.table == "p.d.paid").unwrap();
    assert_eq!(paid.added_columns, ["status"]);
    assert!(paid.sql_changed);
    assert!(diff_pipelines(&before, &pipeline()).is_empty());
}

#[test]
fn ambiguous_bare_table_name_reports_ambiguous_target_and_candidates() {
    let mut files = std::collections::BTreeMap::new();
    files.insert(
        "workflow_settings.yaml".to_string(),
        "defaultProject: proj\ndefaultDataset: analytics\n".to_string(),
    );
    files.insert(
        "definitions/raw_orders.sqlx".to_string(),
        "config { type: \"declaration\", schema: \"raw\", name: \"orders\" }\n".to_string(),
    );
    files.insert(
        "definitions/stg_orders.sqlx".to_string(),
        "config { type: \"declaration\", schema: \"staging\", name: \"orders\" }\n".to_string(),
    );
    let p = kumosql_pipeline::load_from_files(&files, None).unwrap();
    let result = assess_change(&p, ChangeKind::DropTable, "orders", None, &[]).unwrap();
    assert!(!result.target_known);
    assert!(
        result
            .incomplete_reasons
            .iter()
            .any(|r| r == "ambiguous_target"),
        "{:?}",
        result.incomplete_reasons
    );
    assert!(
        result
            .incomplete_reasons
            .iter()
            .any(|r| r.contains("proj.raw.orders") && r.contains("proj.staging.orders")),
        "{:?}",
        result.incomplete_reasons
    );
    assert!(
        !result
            .incomplete_reasons
            .iter()
            .any(|r| r == "target_not_found"),
        "{:?}",
        result.incomplete_reasons
    );
}

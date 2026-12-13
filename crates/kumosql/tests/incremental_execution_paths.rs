//! Incremental tables run two ways: the full refresh and the incremental run. These tests go
//! through the public `kumosql` API (loaders, the incremental scan, the change report and the
//! project checks) and check that each consumer sees the incremental run as Dataform executes it:
//! its own query, operations, merge key and update partition filter.

use std::collections::{BTreeMap, BTreeSet};

use kumosql::analysis::incremental::{
    check_incremental, incremental_model_from_pipeline, infer_sources, scan_pipeline,
    IncrementalModel, SearchOptions, CONTRACTS,
};
use kumosql::pipeline::{load_compiled_graph_value, load_from_files, ExecutionPathKind, Pipeline};
use serde_json::{json, Value};

const MODEL: &str = "p.d.ids";
const QUERY: &str = "SELECT id FROM `p.raw.events`";

fn quick() -> SearchOptions {
    SearchOptions {
        seeds: 30,
        ..SearchOptions::default()
    }
}

fn events_declaration() -> Value {
    json!({"target": {"database": "p", "schema": "raw", "name": "events"}})
}

/// A compiled graph with one incremental table; `table` overrides its fields.
fn graph(table: Value) -> Pipeline {
    let mut entry = json!({
        "target": {"database": "p", "schema": "d", "name": "ids"},
        "type": "incremental",
        "fileName": "definitions/ids.sqlx",
        "query": QUERY,
        "incrementalQuery": QUERY,
        "uniqueKey": ["id"],
        "dependencyTargets": [{"database": "p", "schema": "raw", "name": "events"}],
    });
    for (k, v) in table.as_object().unwrap() {
        if v.is_null() {
            entry.as_object_mut().unwrap().remove(k);
        } else {
            entry[k] = v.clone();
        }
    }
    load_compiled_graph_value(
        &json!({"tables": [entry], "declarations": [events_declaration()]}),
        None,
    )
    .unwrap()
}

fn sqlx_project(config: &str, body: &str) -> Pipeline {
    let files: BTreeMap<String, String> = [
        (
            "workflow_settings.yaml",
            "defaultProject: p\ndefaultDataset: d\n".to_string(),
        ),
        (
            "definitions/events.sqlx",
            "config { type: \"declaration\", schema: \"raw\", name: \"events\" }".to_string(),
        ),
        (
            "definitions/ids.sqlx",
            format!("config {{ type: \"incremental\"{config} }}\n{body}"),
        ),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    load_from_files(&files, None).unwrap()
}

fn outcomes(pipeline: &Pipeline) -> BTreeMap<String, String> {
    let rows = scan_pipeline(pipeline, &quick());
    let row = rows.iter().find(|r| r.model == MODEL).expect("scanned");
    row.verdicts
        .iter()
        .map(|(c, v)| (c.clone(), v.outcome.clone()))
        .collect()
}

/// The verdicts of [`check_incremental`] called directly on a model.
fn direct(model: &IncrementalModel) -> BTreeMap<String, String> {
    let sources = infer_sources(model, &BTreeMap::new());
    CONTRACTS
        .iter()
        .map(|(name, kinds)| {
            (
                name.to_string(),
                check_incremental(model, &sources, kinds, &quick()).outcome,
            )
        })
        .collect()
}

fn keyed(incremental_sql: &str) -> IncrementalModel {
    IncrementalModel {
        target: MODEL.into(),
        full_sql: QUERY.into(),
        incremental_sql: incremental_sql.into(),
        unique_key: vec!["id".into()],
        ..IncrementalModel::default()
    }
}

// ------------------------------------------------------------------ #413: the scan

#[test]
fn the_loaders_keep_the_incremental_run_apart_from_the_full_refresh() {
    let p = graph(json!({
        "incrementalQuery": "SELECT id FROM `p.raw.events` WHERE FALSE",
        "preOps": ["DECLARE x INT64 DEFAULT 1"],
        "incrementalPreOps": ["DECLARE y INT64 DEFAULT 2"],
        "incrementalPostOps": ["GRANT SELECT ON TABLE x TO 'y'"],
        "bigquery": {"updatePartitionFilter": "day >= '2024-01-01'"},
        "assertions": {"uniqueKey": ["other"]},
    }));
    let model = &p.models[MODEL];
    let run = model
        .incremental_execution
        .as_ref()
        .expect("incremental run");
    assert_eq!(run.query, "SELECT id FROM `p.raw.events` WHERE FALSE");
    assert_eq!(run.merge_key, vec!["id"], "never the assertion key");
    assert_eq!(run.pre_operations, vec!["DECLARE y INT64 DEFAULT 2"]);
    assert_eq!(run.post_operations.len(), 1);
    assert_eq!(
        run.update_partition_filter.as_deref(),
        Some("day >= '2024-01-01'")
    );
    assert!(run.is_fully_read(), "{:?}", run.unread);
    let paths = model.execution_paths();
    assert_eq!(
        paths.iter().map(|p| p.kind).collect::<Vec<_>>(),
        [
            ExecutionPathKind::FullRefresh,
            ExecutionPathKind::Incremental
        ]
    );
    assert_eq!(paths[0].query, QUERY);
    assert_eq!(paths[0].pre_operations, ["DECLARE x INT64 DEFAULT 1"]);

    // the same definition written as SQLX gives the same run
    let s = sqlx_project(
        ", uniqueKey: [\"id\"], bigquery: { updatePartitionFilter: \"day >= '2024-01-01'\" }, assertions: { uniqueKey: [\"other\"] }",
        "pre_operations {\n${when(incremental(), `DECLARE y INT64 DEFAULT 2`, `DECLARE x INT64 DEFAULT 1`)}\n}\nSELECT id FROM ${ref(\"events\")} ${when(incremental(), `WHERE FALSE`)}",
    );
    let sqlx = s.models[MODEL].incremental_execution.as_ref().unwrap();
    assert_eq!(sqlx.query.trim(), run.query);
    assert_eq!(sqlx.merge_key, run.merge_key);
    assert_eq!(sqlx.update_partition_filter, run.update_partition_filter);
    assert_eq!(
        sqlx.pre_operations
            .iter()
            .map(|s| s.trim())
            .collect::<Vec<_>>(),
        ["DECLARE y INT64 DEFAULT 2"]
    );
}

#[test]
fn the_scan_reads_the_compiled_merge_and_matches_the_direct_check() {
    let matching = graph(json!({}));
    let skipping = graph(json!({"incrementalQuery": "SELECT id FROM `p.raw.events` WHERE FALSE"}));

    let model = incremental_model_from_pipeline(&matching.models[MODEL]).unwrap();
    assert_eq!(model.unique_key, vec!["id"]);
    assert_eq!(model.incremental_sql, QUERY);
    let scanned = outcomes(&matching);
    assert_eq!(scanned["append_only"], "safe", "{scanned:?}");
    assert_eq!(
        scanned,
        direct(&keyed(QUERY)),
        "scan and direct check agree"
    );

    let model = incremental_model_from_pipeline(&skipping.models[MODEL]).unwrap();
    assert!(model.incremental_sql.ends_with("WHERE FALSE"));
    let scanned = outcomes(&skipping);
    assert_eq!(scanned["append_only"], "diverges", "{scanned:?}");
    assert_eq!(
        scanned,
        direct(&keyed("SELECT id FROM `p.raw.events` WHERE FALSE")),
        "scan and direct check agree"
    );
    for (contract, _) in CONTRACTS {
        assert!(scanned.contains_key(contract));
    }
}

#[test]
fn sqlx_and_compiled_definitions_scan_alike() {
    for (filter, compiled) in [
        ("", QUERY.to_string()),
        (
            "${when(incremental(), `WHERE FALSE`)}",
            format!("{QUERY} WHERE FALSE"),
        ),
    ] {
        let s = sqlx_project(
            ", uniqueKey: [\"id\"]",
            &format!("SELECT id FROM ${{ref(\"events\")}} {filter}"),
        );
        let c = graph(json!({"incrementalQuery": compiled}));
        assert_eq!(outcomes(&s), outcomes(&c), "{filter}");
    }
}

#[test]
fn the_merge_key_is_never_an_assertion_key() {
    // no top-level uniqueKey: an append, even with an asserted key
    let p = graph(json!({"uniqueKey": null, "assertions": {"uniqueKey": ["id"]}}));
    let model = incremental_model_from_pipeline(&p.models[MODEL]).unwrap();
    assert!(model.unique_key.is_empty());
    assert_eq!(
        outcomes(&p),
        direct(&IncrementalModel {
            unique_key: Vec::new(),
            ..keyed(QUERY)
        })
    );
    let s = sqlx_project(
        ", assertions: { uniqueKey: [\"id\"] }",
        "SELECT id FROM ${ref(\"events\")}",
    );
    assert!(incremental_model_from_pipeline(&s.models[MODEL])
        .unwrap()
        .unique_key
        .is_empty());
}

#[test]
fn operation_only_changes_reach_the_scan() {
    let plain = outcomes(&graph(json!({})));
    // an incremental pre-operation that adds a row no full refresh has: modelled, and it diverges
    let deleting = graph(json!({"incrementalPreOps": ["INSERT INTO `p.d.ids` (id) VALUES (-1)"]}));
    let model = incremental_model_from_pipeline(&deleting.models[MODEL]).unwrap();
    assert_eq!(
        model.pre_operations,
        ["INSERT INTO `p.d.ids` (id) VALUES (-1)"]
    );
    let with_delete = outcomes(&deleting);
    assert_ne!(plain, with_delete, "the pre-operation changes the verdicts");
    assert_eq!(with_delete["append_only"], "diverges", "{with_delete:?}");
    // a post-operation that changes data is not modelled: unsupported, not the plain verdict
    let posting = outcomes(&graph(
        json!({"incrementalPostOps": ["DELETE FROM `p.d.ids` WHERE TRUE"]}),
    ));
    assert!(posting.values().all(|o| o == "unsupported"), "{posting:?}");
    // a full-refresh data change too
    let full = outcomes(&graph(
        json!({"preOps": ["DELETE FROM `p.raw.events` WHERE TRUE"]}),
    ));
    assert!(full.values().all(|o| o == "unsupported"), "{full:?}");
    // a neutral operation changes nothing
    let neutral = outcomes(&graph(
        json!({"incrementalPostOps": ["GRANT SELECT ON TABLE `p.d.ids` TO 'user:a@b.c'"]}),
    ));
    assert_eq!(plain, neutral);
}

#[test]
fn unreadable_execution_is_unsupported_not_a_default() {
    let cases = [
        graph(json!({"uniqueKey": "id"})),
        graph(json!({"incrementalQuery": null})),
        graph(json!({"bigquery": {"updatePartitionFilter": 3}})),
        graph(json!({"incrementalPreOps": "DELETE"})),
    ];
    for p in &cases {
        let scanned = scan_pipeline(p, &quick());
        let row = &scanned[0];
        for (contract, verdict) in &row.verdicts {
            assert_eq!(verdict.outcome, "unsupported", "{contract}: {verdict:?}");
        }
    }
    // a computed merge key in SQLX
    let s = sqlx_project(
        ", uniqueKey: vars.keys",
        "SELECT id FROM ${ref(\"events\")}",
    );
    let run = s.models[MODEL].incremental_execution.as_ref().unwrap();
    assert!(!run.is_fully_read());
    assert!(outcomes(&s).values().all(|o| o == "unsupported"));
    // an interpolation the loader leaves masked
    let s = sqlx_project(
        ", uniqueKey: [\"id\"]",
        "SELECT id FROM ${ref(\"events\")} WHERE id > ${dataform.projectConfig.vars.floor}",
    );
    let rows = scan_pipeline(&s, &quick());
    let row = rows.iter().find(|r| r.model == MODEL).unwrap();
    assert!(
        row.verdicts
            .values()
            .all(|v| v.outcome == "unsupported" && v.rule == "execution"),
        "{row:?}"
    );
    // a model built by hand without an execution or a SQLX config is not guessed at
    let mut hand = graph(json!({}));
    let m = hand.models.get_mut(MODEL).unwrap();
    m.incremental_execution = None;
    m.raw_text = QUERY.into();
    assert!(incremental_model_from_pipeline(m).is_err());
    let keys: BTreeSet<String> = outcomes(&hand).into_values().collect();
    assert_eq!(keys, BTreeSet::from(["unsupported".to_string()]));
}

#[test]
fn the_update_partition_filter_reaches_the_scan() {
    let p = graph(json!({"bigquery": {"updatePartitionFilter": "id > 0"}}));
    let model = incremental_model_from_pipeline(&p.models[MODEL]).unwrap();
    assert_eq!(model.update_partition_filter, "id > 0");
    // an append ignores the filter, as Dataform does
    let p = graph(json!({"uniqueKey": null, "bigquery": {"updatePartitionFilter": "id > 0"}}));
    let model = incremental_model_from_pipeline(&p.models[MODEL]).unwrap();
    assert!(model.update_partition_filter.is_empty());
}

// ------------------------------------------------------------------ #414: the change report

use kumosql::refactor::change_report::{build_change_report, ReportOptions};

fn options<'a>() -> ReportOptions<'a> {
    ReportOptions {
        generated_at: Some(String::new()),
        skip_overlaps: true,
        ..ReportOptions::default()
    }
}

/// The one change of a report about `p.d.ids` (or `None` when the report lists nothing).
fn ids_change(report: &Value) -> Option<Value> {
    let changes = report["changes"].as_array().unwrap();
    assert!(changes.len() <= 1, "{report}");
    changes.first().cloned()
}

/// A changed execution setting is reported by name, never verified by a proof about the query,
/// and never quoted.
fn assert_reported(base: &Pipeline, head: &Pipeline, part: &str, secret: &str) {
    for (from, to) in [(base, head), (head, base)] {
        let report = build_change_report(from, to, &options());
        let change = ids_change(&report).unwrap_or_else(|| panic!("{part}: nothing reported"));
        assert_eq!(change["kind"], "modified");
        assert_eq!(change["definition_changed"], json!([part]), "{change}");
        let label = change["verification"]["label"].as_str().unwrap();
        assert_eq!(label, "unproven", "{part}: {change}");
        let reason = change["verification"]["reason"].as_str().unwrap();
        assert!(reason.contains(part), "{reason}");
        assert!(
            !secret.is_empty() && !report.to_string().contains(secret),
            "{part} leaks: {report}"
        );
    }
}

fn sqlx_ids(config: &str, body: &str) -> Pipeline {
    sqlx_project(config, body)
}

const BODY: &str = "SELECT id FROM ${ref(\"events\")} ${when(incremental(), `WHERE id > 7`)}";

#[test]
fn the_report_surfaces_each_in_memory_sqlx_execution_setting() {
    let base = sqlx_ids(", uniqueKey: [\"id\"]", BODY);
    // unchanged control
    assert_eq!(
        build_change_report(&base, &base, &options())["changes"],
        json!([])
    );
    let same = sqlx_ids(", uniqueKey: [\"id\"]", BODY);
    assert_eq!(
        build_change_report(&base, &same, &options())["changes"],
        json!([])
    );

    let predicate = sqlx_ids(
        ", uniqueKey: [\"id\"]",
        "SELECT id FROM ${ref(\"events\")} ${when(incremental(), `WHERE id > 987654`)}",
    );
    assert_reported(&base, &predicate, "incremental_query", "987654");
    let disabled = sqlx_ids(", uniqueKey: [\"id\"], disabled: true", BODY);
    assert_reported(&base, &disabled, "disabled", "WHERE");
    let report = build_change_report(&base, &disabled, &options());
    assert!(report.to_string().contains("no longer runs"), "{report}");
    let pre = sqlx_ids(
        ", uniqueKey: [\"id\"]",
        &format!("pre_operations {{\n${{when(incremental(), `DECLARE secret_pre INT64 DEFAULT 1`)}}\n}}\n{BODY}"),
    );
    assert_reported(&base, &pre, "incremental_pre_operations", "secret_pre");
    let post = sqlx_ids(
        ", uniqueKey: [\"id\"]",
        &format!("{BODY}\npost_operations {{\n${{when(incremental(), `DECLARE secret_post INT64 DEFAULT 1`)}}\n}}"),
    );
    assert_reported(&base, &post, "incremental_post_operations", "secret_post");
    let key = sqlx_ids(", uniqueKey: [\"id\", \"secret_col\"]", BODY);
    assert_reported(&base, &key, "merge_key", "secret_col");
    let filter = sqlx_ids(
        ", uniqueKey: [\"id\"], bigquery: { updatePartitionFilter: \"secret_filter > 0\" }",
        BODY,
    );
    assert_reported(&base, &filter, "update_partition_filter", "secret_filter");

    // a full-refresh change stays visible
    let full = sqlx_ids(
        ", uniqueKey: [\"id\"]",
        "SELECT id FROM ${ref(\"events\")} WHERE id <> 3 ${when(incremental(), `AND id > 7`)}",
    );
    let change = ids_change(&build_change_report(&base, &full, &options())).expect("reported");
    assert_eq!(change["kind"], "modified");
}

#[test]
fn the_report_surfaces_each_compiled_execution_setting() {
    let base = graph(json!({}));
    assert_eq!(
        build_change_report(&base, &graph(json!({})), &options())["changes"],
        json!([])
    );
    for (fields, part, secret) in [
        (
            json!({"incrementalQuery": "SELECT id FROM `p.raw.events` WHERE id > 987654"}),
            "incremental_query",
            "987654",
        ),
        (json!({"disabled": true}), "disabled", "p.raw.events`"),
        (
            json!({"incrementalPreOps": ["DECLARE secret_pre INT64 DEFAULT 1"]}),
            "incremental_pre_operations",
            "secret_pre",
        ),
        (
            json!({"incrementalPostOps": ["DECLARE secret_post INT64 DEFAULT 1"]}),
            "incremental_post_operations",
            "secret_post",
        ),
        (
            json!({"uniqueKey": ["id", "secret_col"]}),
            "merge_key",
            "secret_col",
        ),
        (
            json!({"bigquery": {"updatePartitionFilter": "secret_filter > 0"}}),
            "update_partition_filter",
            "secret_filter",
        ),
    ] {
        assert_reported(&base, &graph(fields), part, secret);
    }
    // the full query stays visible
    let full = graph(json!({"query": "SELECT id FROM `p.raw.events` WHERE id <> 3"}));
    let change = ids_change(&build_change_report(&base, &full, &options())).expect("reported");
    assert_eq!(change["kind"], "modified");
    assert!(change.get("definition_changed").is_none(), "{change}");
}

#[test]
fn the_report_never_verifies_an_execution_change_with_a_query_proof_from_source() {
    let root = std::env::temp_dir().join(format!(
        "kumosql-incremental-report-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let write = |side: &str, ids: &str| -> std::path::PathBuf {
        let dir = root.join(side);
        std::fs::create_dir_all(dir.join("definitions")).unwrap();
        std::fs::write(
            dir.join("workflow_settings.yaml"),
            "defaultProject: p\ndefaultDataset: d\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("definitions/events.sqlx"),
            "config { type: \"declaration\", schema: \"raw\", name: \"events\" }",
        )
        .unwrap();
        std::fs::write(dir.join("definitions/ids.sqlx"), ids).unwrap();
        dir
    };
    let base_dir = write(
        "base",
        &format!("config {{ type: \"incremental\", uniqueKey: [\"id\"] }}\n{BODY}"),
    );
    let head_dir = write(
        "head",
        "config { type: \"incremental\", uniqueKey: [\"id\"] }\nSELECT id FROM ${ref(\"events\")} ${when(incremental(), `WHERE id > 987654`)}",
    );
    let base = kumosql::pipeline::load_sqlx_project(&base_dir, None).unwrap();
    let head = kumosql::pipeline::load_sqlx_project(&head_dir, None).unwrap();
    let report = build_change_report(
        &base,
        &head,
        &ReportOptions {
            base_root: Some(&base_dir),
            head_root: Some(&head_dir),
            ..options()
        },
    );
    let change = ids_change(&report).expect("reported");
    assert_eq!(change["definition_changed"], json!(["incremental_query"]));
    let label = change["verification"]["label"].as_str().unwrap();
    assert!(
        !matches!(label, "proven" | "planner_checked" | "unchanged"),
        "{change}"
    );
    let same = build_change_report(
        &base,
        &base,
        &ReportOptions {
            base_root: Some(&base_dir),
            head_root: Some(&base_dir),
            ..options()
        },
    );
    assert_eq!(same["changes"], json!([]));
    let _ = std::fs::remove_dir_all(&root);
}

// ------------------------------------------------------------------ #415: partition findings

use kumosql::pipeline::project_checks::{findings, summarize_checks};

/// `events` requires a partition filter on `day`; `logs` is partitioned on `day` without one.
fn partitioned_project(ids: &str) -> Pipeline {
    let files: BTreeMap<String, String> = [
        ("workflow_settings.yaml", "defaultProject: p\ndefaultDataset: d\n".to_string()),
        (
            "definitions/events.sqlx",
            "config { type: \"table\", bigquery: { partitionBy: \"day\", requirePartitionFilter: true } }\nSELECT DATE '2024-01-01' AS day, 1 AS id".to_string(),
        ),
        (
            "definitions/logs.sqlx",
            "config { type: \"table\", bigquery: { partitionBy: \"day\" } }\nSELECT DATE '2024-01-01' AS day, 1 AS id".to_string(),
        ),
        ("definitions/ids.sqlx", ids.to_string()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    load_from_files(&files, None).unwrap()
}

fn partition_lines(p: &Pipeline, check: &str) -> Vec<String> {
    findings(p)
        .into_iter()
        .filter(|f| f.check == check && f.table == MODEL)
        .map(|f| f.line)
        .collect()
}

const FILTERED: &str = "day >= DATE '2024-01-01'";

fn incremental_ids(full_where: &str, incremental_where: &str) -> String {
    format!(
        "config {{ type: \"incremental\", uniqueKey: [\"id\"] }}\nSELECT id FROM ${{ref(\"events\")}} WHERE ${{when(incremental(), `{incremental_where}`, `{full_where}`)}}"
    )
}

#[test]
fn required_filters_are_checked_on_both_sqlx_runs() {
    // neither run misses the filter
    let p = partitioned_project(&incremental_ids(FILTERED, "day >= DATE '2024-06-01'"));
    assert!(partition_lines(&p, "partition_filter_required").is_empty());
    // the full refresh misses it
    let p = partitioned_project(&incremental_ids("id > 0", FILTERED));
    let lines = partition_lines(&p, "partition_filter_required");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].ends_with("on full-refresh runs"), "{lines:?}");
    // the incremental run misses it (the case only the full query used to decide)
    let p = partitioned_project(&incremental_ids(FILTERED, "id > 0"));
    let lines = partition_lines(&p, "partition_filter_required");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].ends_with("on incremental runs"), "{lines:?}");
    assert!(summarize_checks(&p, None)
        .iter()
        .any(|s| s.check == "partition_filter_required" && s.count == 1));
    // both miss it with different filters: one finding per run, each naming its run
    let p = partitioned_project(&incremental_ids("id > 0", "id > 5"));
    let lines = partition_lines(&p, "partition_filter_required");
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines
            .iter()
            .any(|l| l.ends_with("id > 0 (other_column) on full-refresh runs")),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.ends_with("id > 5 (other_column) on incremental runs")),
        "{lines:?}"
    );
    assert!(summarize_checks(&p, None)
        .iter()
        .any(|s| s.check == "partition_filter_required" && s.count == 2));
    // both miss it the same way in different queries: one finding naming both runs
    let p = partitioned_project(
        "config { type: \"incremental\", uniqueKey: [\"id\"] }\nSELECT id ${when(incremental(), `, 1 AS fresh`)} FROM ${ref(\"events\")} WHERE id > 0",
    );
    let run = p.models[MODEL].incremental_execution.as_ref().unwrap();
    assert_ne!(
        run.query.trim(),
        p.models[MODEL].sql.trim(),
        "two different queries"
    );
    let lines = partition_lines(&p, "partition_filter_required");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].ends_with("on full-refresh and incremental runs"),
        "{lines:?}"
    );
    // identical runs: one finding
    let p = partitioned_project(
        "config { type: \"incremental\", uniqueKey: [\"id\"] }\nSELECT id FROM ${ref(\"events\")}",
    );
    let lines = partition_lines(&p, "partition_filter_required");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].ends_with("on full-refresh and incremental runs"),
        "{lines:?}"
    );
    assert!(summarize_checks(&p, None)
        .iter()
        .any(|s| s.check == "partition_filter_required" && s.count == 1));
    // a table that is not incremental keeps its line as it was
    let p = partitioned_project("config { type: \"table\" }\nSELECT id FROM ${ref(\"events\")}");
    let lines = partition_lines(&p, "partition_filter_required");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(!lines[0].contains(" runs"), "{lines:?}");
}

#[test]
fn optional_filters_warn_per_run_and_disabled_models_are_skipped() {
    let p = partitioned_project(&format!(
        "config {{ type: \"incremental\", uniqueKey: [\"id\"] }}\nSELECT id FROM ${{ref(\"logs\")}} WHERE ${{when(incremental(), `CAST(day AS STRING) = '2024-06-01'`, `{FILTERED}`)}}"
    ));
    let lines = partition_lines(&p, "partition_not_pruned");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].ends_with("on incremental runs"), "{lines:?}");
    assert!(partition_lines(&p, "partition_filter_required").is_empty());

    let p = partitioned_project(
        "config { type: \"incremental\", uniqueKey: [\"id\"], disabled: true }\nSELECT id FROM ${ref(\"events\")} WHERE ${when(incremental(), `id > 5`, `id > 0`)}",
    );
    assert!(
        findings(&p).iter().all(|f| f.table != MODEL),
        "{:?}",
        findings(&p)
    );
}

#[test]
fn script_variables_count_only_on_their_own_run() {
    // `since` is declared by the incremental pre-operation only
    let p = partitioned_project(
        "config { type: \"incremental\", uniqueKey: [\"id\"] }\npre_operations {\n${when(incremental(), `DECLARE since DATE DEFAULT DATE '2024-06-01'`)}\n}\nSELECT id FROM ${ref(\"events\")} WHERE day >= since",
    );
    let lines = partition_lines(&p, "partition_filter_required");
    assert!(
        lines.iter().all(|l| !l.ends_with("incremental runs")),
        "the incremental run declares since: {lines:?}"
    );
    assert_eq!(lines.len(), 1, "the full refresh does not: {lines:?}");
    assert!(lines[0].ends_with("on full-refresh runs"), "{lines:?}");
}

fn partitioned_graph(ids: Value) -> Pipeline {
    let mut entry = json!({
        "target": {"database": "p", "schema": "d", "name": "ids"},
        "type": "incremental",
        "query": "SELECT id FROM `p.d.events` WHERE day >= DATE '2024-01-01'",
        "incrementalQuery": "SELECT id FROM `p.d.events` WHERE day >= DATE '2024-01-01'",
        "uniqueKey": ["id"],
        "dependencyTargets": [{"database": "p", "schema": "d", "name": "events"}],
    });
    for (k, v) in ids.as_object().unwrap() {
        if v.is_null() {
            entry.as_object_mut().unwrap().remove(k);
        } else {
            entry[k] = v.clone();
        }
    }
    load_compiled_graph_value(
        &json!({"tables": [
            {"target": {"database": "p", "schema": "d", "name": "events"}, "type": "table",
             "query": "SELECT DATE '2024-01-01' AS day, 1 AS id",
             "bigquery": {"partitionBy": "day", "requirePartitionFilter": true}},
            entry
        ]}),
        None,
    )
    .unwrap()
}

#[test]
fn required_filters_are_checked_on_both_compiled_runs() {
    let p = partitioned_graph(json!({}));
    assert!(partition_lines(&p, "partition_filter_required").is_empty());
    let p =
        partitioned_graph(json!({"incrementalQuery": "SELECT id FROM `p.d.events` WHERE id > 0"}));
    let lines = partition_lines(&p, "partition_filter_required");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].ends_with("on incremental runs"), "{lines:?}");
    let p = partitioned_graph(json!({"query": "SELECT id FROM `p.d.events`"}));
    let lines = partition_lines(&p, "partition_filter_required");
    assert!(
        lines.len() == 1 && lines[0].ends_with("on full-refresh runs"),
        "{lines:?}"
    );
    let p = partitioned_graph(json!({
        "query": "SELECT id FROM `p.d.events`",
        "incrementalQuery": "SELECT id FROM `p.d.events`",
    }));
    let lines = partition_lines(&p, "partition_filter_required");
    assert!(
        lines.len() == 1 && lines[0].ends_with("on full-refresh and incremental runs"),
        "{lines:?}"
    );
    // compiled incremental variables come from incrementalPreOps only
    let p = partitioned_graph(json!({
        "incrementalPreOps": ["DECLARE since DATE DEFAULT DATE '2024-06-01'"],
        "incrementalQuery": "SELECT id FROM `p.d.events` WHERE day >= since",
    }));
    assert!(partition_lines(&p, "partition_filter_required").is_empty());
    let p = partitioned_graph(json!({
        "preOps": ["DECLARE since DATE DEFAULT DATE '2024-06-01'"],
        "incrementalQuery": "SELECT id FROM `p.d.events` WHERE day >= since",
    }));
    let lines = partition_lines(&p, "partition_filter_required");
    assert!(
        lines.len() == 1 && lines[0].ends_with("on incremental runs"),
        "{lines:?}"
    );
    // a disabled model is not checked
    let p = partitioned_graph(
        json!({"disabled": true, "incrementalQuery": "SELECT id FROM `p.d.events`"}),
    );
    assert!(findings(&p).iter().all(|f| f.table != MODEL));
}

#[test]
fn an_unreadable_run_is_reported_as_unchecked() {
    let p = partitioned_graph(json!({"incrementalQuery": null}));
    let lines = partition_lines(&p, "partition_check_incomplete");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("on incremental runs"), "{lines:?}");
    assert!(lines[0].contains("no incrementalQuery"), "{lines:?}");
    let summary = summarize_checks(&p, None);
    assert!(
        summary
            .iter()
            .any(|s| s.check == "partition_check_incomplete" && s.count == 1),
        "{summary:?}"
    );
    assert!(!summary
        .iter()
        .any(|s| s.check == "partition_filter_required"));
    let p = partitioned_graph(json!({"incrementalQuery": "SELECT FROM WHERE ((("}));
    let lines = partition_lines(&p, "partition_check_incomplete");
    assert!(
        lines.len() == 1 && lines[0].contains("could not be read"),
        "{lines:?}"
    );
}
#[test]
fn missing_incremental_query_is_reported_even_without_known_reads() {
    let p = partitioned_graph(json!({
        "query": "SELECT 1 AS id",
        "dependencyTargets": [],
        "incrementalQuery": null
    }));
    let lines = partition_lines(&p, "partition_check_incomplete");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("no incrementalQuery"), "{lines:?}");
}

#[test]
fn long_partition_findings_keep_the_affected_run() {
    let p = partitioned_graph(json!({
        "incrementalQuery": format!("SELECT id FROM `p.d.events` WHERE id IN ({})", (1..60).map(|n| n.to_string()).collect::<Vec<_>>().join(","))
    }));
    let lines = partition_lines(&p, "partition_filter_required");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].ends_with("on incremental runs"), "{lines:?}");
    assert!(lines[0].chars().count() <= 150);
}

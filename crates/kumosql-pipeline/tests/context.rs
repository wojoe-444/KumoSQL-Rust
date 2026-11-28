//! Repository checks, coverage gates, boundary files, Markdown/Malloy keys, column docs and the lint.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use kumosql_pipeline::column_docs::{
    apply_attributes, apply_markdown_docs, check_attributes, markdown_files,
};
use kumosql_pipeline::coverage::Thresholds;
use kumosql_pipeline::project_checks::{findings, summarize_checks, table_notes};
use kumosql_pipeline::workflow_configs::{parse_workflow_configs, scheduled_models};
use kumosql_pipeline::*;
use serde_json::json;
use tempfile::TempDir;

fn files(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn write(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn checked_project() -> Pipeline {
    let f = files(&[
        (
            "workflow_settings.yaml",
            "defaultProject: p\ndefaultDataset: d\n",
        ),
        (
            "definitions/decl_orders.sqlx",
            r#"config { type: "declaration", schema: "d", name: "orders" }"#,
        ),
        (
            "definitions/orders.sqlx",
            "config { type: \"table\" }\nSELECT 1 AS id",
        ),
        (
            "definitions/decl_a.sqlx",
            r#"config { type: "declaration", schema: "a", name: "users" }"#,
        ),
        (
            "definitions/decl_b.sqlx",
            r#"config { type: "declaration", schema: "b", name: "users" }"#,
        ),
        (
            "definitions/old.sqlx",
            "config { type: \"table\", disabled: true }\nSELECT 1 AS x",
        ),
        (
            "definitions/reader.sqlx",
            "config { type: \"view\" }\nSELECT x FROM ${ref(\"old\")}",
        ),
        (
            "definitions/one/dup.sqlx",
            "config { type: \"table\" }\nSELECT 1 AS a",
        ),
        (
            "definitions/two/dup.sqlx",
            "config { type: \"table\" }\nSELECT 2 AS a",
        ),
    ]);
    load_from_files(&f, None).unwrap()
}

#[test]
fn all_four_project_checks() {
    let p = checked_project();
    let found = findings(&p);
    let checks: Vec<&str> = found.iter().map(|f| f.check.as_str()).collect();
    for check in [
        "declared_and_built",
        "disabled_read_by_enabled",
        "declared_in_several_datasets",
        "defined_twice",
    ] {
        assert!(checks.contains(&check), "{check} not found in {checks:?}");
    }
    let disabled = found
        .iter()
        .find(|f| f.check == "disabled_read_by_enabled")
        .unwrap();
    assert_eq!(disabled.related, ["p.d.reader"]);
    let summary = summarize_checks(&p, None);
    assert_eq!(summary.len(), 4);
    assert!(summary.iter().all(|s| !s.fix.is_empty()));
    assert_eq!(summarize_checks(&p, Some("defined_twice")).len(), 1);
    let notes = table_notes(&p, "p.d.reader");
    assert!(
        notes.iter().any(|n| n.contains("disabled model")),
        "{notes:?}"
    );
    assert!(table_notes(&p, "p.d.orders")
        .iter()
        .any(|n| n.contains("declared as a source")));
}

#[test]
fn coverage_gate_on_a_real_report() {
    let p = checked_project();
    let thresholds = Thresholds {
        min_assets_analyzed: Some(0.5),
        min_columns_traced: Some(0.5),
        min_sample_size: Some(1),
        require_complete: true,
        ..Thresholds::default()
    };
    let report = p.report(&ReportOptions {
        thresholds: Some(thresholds.clone()),
        ..ReportOptions::default()
    });
    let gate = &report["coverage"]["gate"];
    assert_eq!(gate["passed"], false);
    let failed: Vec<&str> = gate["failed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(failed.contains(&"min_sample_size"));
    assert!(
        failed.contains(&"require_complete"),
        "duplicate_model is a blocking gap: {failed:?}"
    );
    let sample = sample_impact_reports(&report, 2, "seed");
    assert!(sample.len() <= 2);
    assert_eq!(sample, sample_impact_reports(&report, 2, "seed"));
    let mut verdicts = BTreeMap::new();
    verdicts.insert(
        "x".to_string(),
        Verdict {
            correct: 3,
            false_positive: 1,
            missed: 1,
        },
    );
    let report = p.report(&ReportOptions {
        thresholds: Some(Thresholds {
            min_precision: Some(0.7),
            ..Thresholds::default()
        }),
        verdicts,
        ..ReportOptions::default()
    });
    assert_eq!(report["coverage"]["gate"]["passed"], true);
    assert_eq!(report["coverage"]["accuracy"]["precision"], 0.75);
}

#[test]
fn boundary_file_producers_and_consumers() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(
        root,
        "external/region.sql",
        "SELECT code AS region_code, name FROM ops.regions",
    );
    write(
        root,
        "external/dashboard.sql",
        "SELECT region_code, total FROM p.d.totals",
    );
    write(root, "semantic/sales.malloy", "source: sales is bigquery.table('d.totals') extend { primary_key: region_code\n measure: t is total.sum() }\n");
    write(
        root,
        "bi/report.lkml",
        "sql_table_name: d.totals ;; dimension: total {}",
    );
    write(
        root,
        "boundary.yaml",
        "producers:\n  - table: d.region\n    by: {kind: scheduled_query, id: '12'}\n    sql: external/region.sql\n  - table: d.segment\n    by: {kind: notebook}\n    sql_unavailable: not exported\nconsumers:\n  - {name: dash, kind: dashboard, sql: external/dashboard.sql}\n  - {name: semantic, kind: semantic, path: semantic/*.malloy}\n  - {name: lookml, kind: bi, path: 'bi/*.lkml'}\n  - {name: nothing, kind: bi, path: 'missing/*.txt'}\n",
    );
    let f = files(&[
        ("workflow_settings.yaml", "defaultProject: p\ndefaultDataset: d\n"),
        ("definitions/region.sqlx", r#"config { type: "declaration", name: "region" }"#),
        ("definitions/segment.sqlx", r#"config { type: "declaration", name: "segment" }"#),
        ("definitions/totals.sqlx", "config { type: \"table\" }\nSELECT region_code, SUM(1) AS total FROM ${ref(\"region\")} GROUP BY 1"),
    ]);
    let mut schema = SourceSchema::new();
    schema.insert(
        "p.d.region".into(),
        [
            ("region_code".to_string(), String::new()),
            ("name".to_string(), String::new()),
        ]
        .into_iter()
        .collect(),
    );
    let p = load_from_files(&f, Some(schema)).unwrap();
    let spec = read_boundary_file(&root.join("boundary.yaml")).unwrap();
    assert_eq!(spec.producers.len(), 2);
    let boundary = build_boundary(spec, &p).unwrap();
    assert_eq!(
        boundary.producer_of("p.d.segment").unwrap().no_sql_reason(),
        "its SQL is not available (not exported)"
    );
    let traced = boundary.trace_producer(&p, "p.d.region");
    assert!(
        traced
            .iter()
            .any(|(c, sources, _)| c.column == "region_code"
                && sources.iter().any(|s| s.column == "code")),
        "{traced:?}"
    );
    let readers = boundary.readers(&p, "p.d.totals", Some("total"));
    let hows: BTreeMap<&str, &str> = readers
        .items
        .iter()
        .map(|r| (r.consumer.as_str(), r.how.as_str()))
        .collect();
    assert_eq!(hows.get("dash"), Some(&"reads (SQL)"));
    assert_eq!(hows.get("semantic"), Some(&"reads (Malloy)"));
    assert_eq!(hows.get("lookml"), Some(&"reads (by text)"));
    assert!(readers.unknown.iter().any(|(c, _)| c == "nothing"));
    let section = boundary.assess_section(&p, ChangeKind::DropColumn, "p.d.totals", Some("total"));
    assert_eq!(section["readers"].as_array().unwrap().len(), 3);
    let report = boundary.report_section(&p);
    assert_eq!(report["producers"].as_array().unwrap().len(), 2);
    // a producer table the project builds is refused
    let bad = parse_boundary(
        "producers:\n  - {table: d.totals, by: {kind: job}}\n",
        false,
        root,
        "b",
    )
    .unwrap();
    let error = build_boundary(bad, &p).unwrap_err().to_string();
    assert!(error.contains("built by the project"), "{error}");
    let unknown = parse_boundary(
        "producers:\n  - {table: d.regoin, by: {kind: job}}\n",
        false,
        root,
        "b",
    )
    .unwrap();
    let error = build_boundary(unknown, &p).unwrap_err().to_string();
    assert!(error.contains("close: p.d.region"), "{error}");
}

#[test]
fn markdown_and_malloy_keys_from_folders() {
    let dir = TempDir::new().unwrap();
    write(
        dir.path(),
        "docs/orders.md",
        "Primary key: order_id\n\n## customers\n\n| Column | PK |\n|---|---|\n| id | yes |\n",
    );
    write(
        dir.path(),
        "semantic/m.malloy",
        "source: o is duckdb.table('ds.orders') extend { primary_key: order_id }\n",
    );
    write(
        dir.path(),
        "docs/node_modules/x.md",
        "Primary key: ignored\n",
    );
    let doc_keys = docs_keys::read_folder(&dir.path().join("docs"));
    assert_eq!(doc_keys.len(), 2);
    assert_eq!(doc_keys[0].table_text, "orders");
    let malloy_keys = malloy::read_folder(&dir.path().join("semantic"));
    assert_eq!(malloy_keys.len(), 1);
    assert_eq!(malloy_keys[0].table, "ds.orders");
}

#[test]
fn column_docs_sidecar_markdown_and_lint() {
    let f = files(&[
        ("workflow_settings.yaml", "defaultProject: p\ndefaultDataset: d\n"),
        (
            "definitions/events.sqlx",
            r#"config { type: "declaration", name: "events", columns: { created_at: { timezone: "UTC" }, local_ts: { timezone: "America/New_York" }, pct: { scale: "0-100" } } }"#,
        ),
        ("definitions/clean.sqlx", "config { type: \"view\" }\nSELECT created_at, local_ts, pct, ratio FROM ${ref(\"events\")}"),
    ]);
    let mut schema = SourceSchema::new();
    schema.insert(
        "p.d.events".into(),
        ["created_at", "local_ts", "pct", "ratio"]
            .iter()
            .map(|c| (c.to_string(), String::new()))
            .collect(),
    );
    let mut p = load_from_files(&f, Some(schema)).unwrap();
    let declared = check_attributes(
        &json!({"clean.ratio": {"scale": "0-1", "unit": "fraction"}, "nope.x": {"unit": "s"}}),
    )
    .unwrap();
    let notes = apply_attributes(&mut p, &declared);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(p.column_docs["p.d.clean"]["ratio"]["unit"], "fraction");
    assert!(p
        .diagnostics
        .iter()
        .any(|d| d.code == "column_attributes_unmatched"));
    let dir = TempDir::new().unwrap();
    write(dir.path(), "clean.md", "## clean\n\n| Column | Description |\n| --- | --- |\n| ratio | Share of sales in local time |\n| pct | Percentage |\n");
    let pages = markdown_files(dir.path(), ".md");
    let docs = apply_markdown_docs(&mut p, &pages);
    assert_eq!(docs.used, 2);
    assert_eq!(
        docs.zone_hints.get("p.d.clean.ratio").map(String::as_str),
        Some("local time")
    );
    let report = lint_query(
        &p,
        "SELECT c.created_at < c.local_ts AS earlier, c.pct * 100 AS pct100, c.ratio * 100 AS r, CURRENT_DATE() AS today FROM p.d.clean AS c",
    );
    let rules: Vec<&str> = report.findings.iter().map(|f| f.rule.as_str()).collect();
    assert!(rules.contains(&"zones"), "{report:?}");
    assert!(rules.contains(&"scale"), "{report:?}");
    assert!(rules.contains(&"time_zone_default"), "{report:?}");
    assert_eq!(
        rules.iter().filter(|r| **r == "scale").count(),
        1,
        "0-1 is not a percent scale"
    );
}

#[test]
fn schedules_select_models_by_tag() {
    let f = files(&[
        (
            "workflow_settings.yaml",
            "defaultProject: p\ndefaultDataset: d\n",
        ),
        (
            "definitions/a.sqlx",
            "config { type: \"table\", tags: [\"nightly\"] }\nSELECT 1 AS x",
        ),
        (
            "definitions/b.sqlx",
            "config { type: \"table\" }\nSELECT x FROM ${ref(\"a\")}",
        ),
        (
            "definitions/c.sqlx",
            "config { type: \"table\" }\nSELECT 2 AS y",
        ),
    ]);
    let p = load_from_files(&f, None).unwrap();
    let rows = parse_workflow_configs(
        &json!({"workflowConfigs": [{"name": "w/nightly", "cronSchedule": "0 1 * * *", "releaseConfig": "r/production",
            "invocationConfig": {"includedTags": ["nightly"], "transitiveDependentsIncluded": true}}]}),
        "repo",
        "production",
    );
    let scheduled = scheduled_models(&p, &rows);
    assert!(scheduled.contains_key("p.d.a"));
    assert!(scheduled.contains_key("p.d.b"));
    assert!(!scheduled.contains_key("p.d.c"));
}

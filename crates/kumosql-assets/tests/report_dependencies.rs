use std::collections::BTreeMap;
use std::path::PathBuf;

use chrono::NaiveDate;
use kumosql_assets::asset_index::openmetadata::{import_openmetadata, OpenMetadataRecords};
use kumosql_assets::asset_index::reports::{
    ColumnCoverage, ColumnRole, ReportDependencies, ReportEffect, ReportImpact,
};
use kumosql_assets::asset_index::{Asker, AssetIndex};
use kumosql_pipeline::{
    assess_change_with_reports, build_boundary, load_compiled_graph_value, BoundarySpec,
    ChangeKind, ImpactOptions, Pipeline, PipelineError,
};
use serde_json::{json, Value};

const ORDERS: &str = "analytics.sales.orders";
const EXPORT: &str = r#"{
  "version": 1,
  "dependencies": [{
    "asset": {"id": "sales-dashboard", "kind": "dashboard", "name": "Sales dashboard"},
    "table": "analytics.sales.orders",
    "provenance": {"source": "dashboard-export.json", "captured_on": "2026-11-12"}
  }]
}"#;
const DETAIL: &str = r#"{
  "version": 1,
  "dependencies": [{
    "asset": {"id": "sales-dashboard", "kind": "dashboard", "name": "Sales dashboard"},
    "table": "analytics.sales.orders",
    "coverage": "complete",
    "columns": [
      {"name": "order_date", "role": "filter"},
      {"name": "net_amount", "role": "calculation"}
    ],
    "provenance": {"source": "sales-team-review.json", "captured_on": "2026-11-14"}
  }]
}"#;

fn from_json(value: &Value) -> ReportDependencies {
    ReportDependencies::from_json(&value.to_string()).unwrap()
}

fn assess(
    pipeline: &Pipeline,
    reports: &ReportDependencies,
    table: &str,
    column: &str,
) -> Vec<ReportImpact> {
    assess_change_with_reports(
        pipeline,
        ChangeKind::DropColumn,
        table,
        Some(column),
        &[],
        &ImpactOptions::default(),
        reports,
    )
    .unwrap()
    .reports
}

#[test]
fn dashboard_detail_refines_a_table_only_read_and_survives_reopening_the_index() {
    let pipeline = load_compiled_graph_value(&json!({}), None).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("index.json");
    let declaration_file = dir.path().join("dashboard.json");
    std::fs::write(&declaration_file, EXPORT).unwrap();
    let exports = ReportDependencies::read_json(&declaration_file).unwrap();
    let detail = ReportDependencies::from_json(DETAIL).unwrap();
    let mut index = AssetIndex::open(&path, None).unwrap();
    index
        .import_report_dependencies("export", &exports)
        .unwrap();

    let before = assess(
        &pipeline,
        &index.report_dependencies().unwrap(),
        ORDERS,
        "order_date",
    );
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].effect, ReportEffect::PossiblyAffected);
    assert_eq!(
        before[0].declarations[0].provenance.source,
        "dashboard-export.json"
    );
    assert!(before[0].matched_columns.is_empty());

    index
        .import_report_dependencies("team-review", &detail)
        .unwrap();
    index
        .import_report_dependencies("team-review", &detail)
        .unwrap();
    let mut saved = AssetIndex::open_read_only(&path).unwrap();
    assert!(saved
        .import_report_dependencies("team-review", &exports)
        .is_err());
    let evidence = saved.report_dependencies().unwrap();
    assert_eq!(evidence.declarations().len(), 2);
    assert_eq!(
        evidence,
        ReportDependencies::from_json(&serde_json::to_string(&evidence).unwrap()).unwrap()
    );
    let readers = Asker::new(&saved, "", None)
        .readers(ORDERS, None, false, true, 0)
        .unwrap();
    assert_eq!(
        readers.lists["code_readers"].items[0]["actor"],
        "sales-dashboard"
    );

    let boundary = build_boundary(
        BoundarySpec {
            base: PathBuf::new(),
            producers: Vec::new(),
            consumers: Vec::new(),
        },
        &pipeline,
    )
    .unwrap()
    .with_report_dependencies(evidence);
    let after = boundary
        .assess_change(
            &pipeline,
            ChangeKind::DropColumn,
            ORDERS,
            Some("ORDER_DATE"),
            &[],
            &ImpactOptions::default(),
        )
        .unwrap();
    assert!(after.target_known);
    assert_eq!(after.reports.len(), 1);
    let dashboard = &after.reports[0];
    assert_eq!(dashboard.effect, ReportEffect::Affected);
    assert_eq!(dashboard.matched_columns[0].role, Some(ColumnRole::Filter));
    assert_eq!(dashboard.declarations.len(), 2);
    let citation = dashboard
        .declarations
        .iter()
        .find(|read| {
            read.columns
                .iter()
                .any(|column| column.name == "order_date")
        })
        .unwrap();
    assert_eq!(citation.provenance.source, "sales-team-review.json");
    assert_eq!(
        citation.provenance.captured_on,
        NaiveDate::from_ymd_opt(2026, 11, 14).unwrap()
    );
    assert!(boundary
        .assess_change(
            &pipeline,
            ChangeKind::DropColumn,
            ORDERS,
            Some("currency"),
            &[],
            &ImpactOptions::default(),
        )
        .unwrap()
        .reports
        .is_empty());

    index
        .import_report_dependencies("team-review", &ReportDependencies::default())
        .unwrap();
    assert_eq!(index.report_dependencies().unwrap(), exports);
}

#[test]
fn keeps_projects_distinct_and_requires_qualification_when_a_short_name_is_ambiguous() {
    let reports = from_json(&json!({
        "version": 1,
        "dependencies": [
            {
                "asset": {"id": "margin", "kind": "workbook", "name": "Margin"},
                "table": ORDERS, "coverage": "partial", "columns": [{"name": "net_amount"}],
                "provenance": {"source": "workbooks.json", "captured_on": "2026-11-12"}
            },
            {
                "asset": {"id": "invoice", "kind": "scheduled_report", "name": "Invoices"},
                "table": ORDERS, "coverage": "complete", "columns": [{"name": "net_amount"}],
                "provenance": {"source": "reports.json", "captured_on": "2026-11-12"}
            },
            {
                "asset": {"id": "archive", "kind": "dashboard", "name": "Archive"},
                "table": "archive.sales.orders", "coverage": "complete",
                "columns": [{"name": "order_date"}],
                "provenance": {"source": "dashboards.json", "captured_on": "2026-11-12"}
            }
        ]
    }));
    let pipeline = load_compiled_graph_value(&json!({}), None).unwrap();
    let local = assess(&pipeline, &reports, ORDERS, "order_date");
    assert_eq!(local.len(), 1);
    assert_eq!(local[0].asset.id, "margin");
    assert_eq!(local[0].effect, ReportEffect::PossiblyAffected);
    let archive = assess(&pipeline, &reports, "archive.sales.orders", "order_date");
    assert_eq!(archive.len(), 1);
    assert_eq!(archive[0].asset.id, "archive");
    assert_eq!(archive[0].effect, ReportEffect::Affected);
    let dropped = assess_change_with_reports(
        &pipeline,
        ChangeKind::DropTable,
        ORDERS,
        None,
        &[],
        &ImpactOptions::default(),
        &reports,
    )
    .unwrap();
    assert_eq!(dropped.reports.len(), 2);
    assert!(dropped
        .reports
        .iter()
        .all(|read| read.effect == ReportEffect::Affected));
    for short in ["orders", "sales.orders"] {
        let err = assess_change_with_reports(
            &pipeline,
            ChangeKind::DropColumn,
            short,
            Some("order_date"),
            &[],
            &ImpactOptions::default(),
            &reports,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            PipelineError::AmbiguousReportTable { reference, candidates }
                if reference == short && candidates == ["analytics.sales.orders", "archive.sales.orders"]
        ));
    }
    assert!(ReportDependencies::from_json(&EXPORT.replace(ORDERS, "sales.orders")).is_err());
    assert!(
        ReportDependencies::from_json(&EXPORT.replace("\"version\": 1", "\"version\": 2")).is_err()
    );

    let other_project = load_compiled_graph_value(
        &json!({"tables": [{
            "target": {"database": "archive", "schema": "sales", "name": "daily_sales"},
            "type": "table",
            "query": "SELECT order_date FROM `archive.sales.orders`"
        }]}),
        None,
    )
    .unwrap();
    let single_report = ReportDependencies::from_json(EXPORT).unwrap();
    assert!(matches!(
        assess_change_with_reports(
            &other_project, ChangeKind::DropColumn, "sales.orders", Some("order_date"),
            &[], &ImpactOptions::default(), &single_report,
        ),
        Err(PipelineError::AmbiguousReportTable { candidates, .. })
            if candidates == ["analytics.sales.orders", "archive.sales.orders"]
    ));
}

#[test]
fn sees_reports_reading_a_broken_downstream_model() {
    let pipeline = load_compiled_graph_value(
        &json!({"tables": [{
            "target": {"database": "analytics", "schema": "sales", "name": "daily_sales"},
            "type": "table",
            "query": "SELECT order_date FROM `analytics.sales.orders`"
        }]}),
        None,
    )
    .unwrap();
    let reports =
        ReportDependencies::from_json(&EXPORT.replace(ORDERS, "analytics.sales.daily_sales"))
            .unwrap();
    let impacted = assess(&pipeline, &reports, ORDERS, "order_date");
    assert_eq!(impacted.len(), 1);
    assert_eq!(impacted[0].effect, ReportEffect::Affected);
    assert_eq!(impacted[0].via_table, "analytics.sales.daily_sales");
}

#[test]
fn saved_openmetadata_records_keep_entity_ids_and_accept_column_enrichment() {
    let records: OpenMetadataRecords = serde_json::from_value(json!({
        "dashboards": [
            {"id": "sales-dashboard", "name": "sales", "displayName": "Sales dashboard"},
            {"id": "overview-dashboard", "name": "overview", "dataModels": [{"id": "sales-model", "type": "dashboardDataModel"}]}
        ],
        "data_models": [{"id": "sales-model", "name": "model", "columns": [{"name": "order_date"}]}],
        "pipelines": [{"id": "refresh", "name": "refresh"}],
        "lineage": [{
            "entity": {"id": "orders-table", "type": "table", "fullyQualifiedName": "warehouse.prod.sales.purchase"},
            "nodes": [
                {"id": "sales-dashboard", "type": "dashboard"},
                {"id": "sales-model", "type": "dashboardDataModel"},
                {"id": "derived-table", "type": "table", "fullyQualifiedName": "warehouse.prod.sales.daily"}
            ],
            "upstreamEdges": null,
            "downstreamEdges": [
                {"fromEntity": "orders-table", "toEntity": "sales-dashboard"},
                {"fromEntity": "orders-table", "toEntity": "sales-model"},
                {"fromEntity": "orders-table", "toEntity": "derived-table", "lineageDetails": {
                    "pipeline": {"id": "refresh", "type": "pipeline"},
                    "columnsLineage": [{"fromColumns": [
                        "warehouse.prod.sales.purchase.order_date",
                        "archive.prod.sales.purchase.archived_at"
                    ]}]
                }}
            ]
        }]
    })).unwrap();
    let captured_on = NaiveDate::from_ymd_opt(2026, 11, 12).unwrap();
    assert!(
        import_openmetadata(&records, &BTreeMap::new(), "catalog.json", captured_on)
            .unwrap_err()
            .to_string()
            .contains("no warehouse table mapping")
    );
    let mut reports = import_openmetadata(
        &records,
        &BTreeMap::from([("warehouse.prod.sales.purchase".into(), ORDERS.into())]),
        "catalog.json",
        captured_on,
    )
    .unwrap();
    let pipeline = load_compiled_graph_value(&json!({}), None).unwrap();
    let reads = assess(&pipeline, &reports, ORDERS, "order_date");
    assert_eq!(reads.len(), 4);
    for read in &reads {
        let evidence = &read.declarations[0];
        assert_eq!(evidence.provenance.source, "catalog.json");
        assert_eq!(evidence.provenance.captured_on, captured_on);
        assert!(evidence
            .provenance
            .catalog_entities
            .iter()
            .any(|entity| entity.id == "orders-table"));
        if read.asset.id == "refresh" {
            assert_eq!(read.effect, ReportEffect::Affected);
            assert_eq!(evidence.coverage, ColumnCoverage::Partial);
            assert_eq!(evidence.columns.len(), 1);
            assert!(evidence
                .provenance
                .catalog_entities
                .iter()
                .any(|entity| entity.id == "derived-table"));
        } else {
            assert_eq!(read.effect, ReportEffect::PossiblyAffected);
            assert_eq!(evidence.coverage, ColumnCoverage::Unknown);
            assert!(evidence.columns.is_empty());
        }
        if read.asset.id == "overview-dashboard" {
            assert!(evidence
                .provenance
                .catalog_entities
                .iter()
                .any(|entity| entity.id == "sales-model"));
        }
    }
    reports.extend(ReportDependencies::from_json(DETAIL).unwrap());
    let reads = assess(&pipeline, &reports, ORDERS, "order_date");
    let dashboard = reads
        .iter()
        .find(|read| read.asset.id == "sales-dashboard")
        .unwrap();
    assert_eq!(dashboard.effect, ReportEffect::Affected);
    assert_eq!(dashboard.matched_columns[0].role, Some(ColumnRole::Filter));
    assert_eq!(dashboard.declarations.len(), 2);
}

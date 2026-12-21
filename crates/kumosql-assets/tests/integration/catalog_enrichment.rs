//! Optional `kumosql/catalog/v1` fields: column and measure descriptions, metric groups,
//! pipelines, data products, certification, metric expressions, and `extensions`.

use std::collections::BTreeSet;
use std::fs;

use kumosql_assets::{
    export_openmetadata, load_catalog_dir, parse_catalog_json, parse_catalog_yaml, CatalogError,
    CatalogFindingKind, SemanticCatalog,
};
use serde_json::{json, Value};

pub(crate) const ENRICHED_YAML: &str = r#"
schema: kumosql/catalog/v1
domains:
  - name: commerce
    certification: Certification.Gold
tables:
  - name: shop.orders
    owner: analytics-team
    domain: commerce
    certification: Certification.Silver
    extensions:
      primary_key: [order_id]
      grain: one row per order
metrics:
  - name: revenue
    source_ref: orders.revenue
    domain: commerce
  - name: margin
    description: Revenue minus cost.
    expression:
      code: SUM(revenue) - SUM(cost)
      language: SQL
    extensions:
      unit: usd
      components: [revenue, cost]
column_descriptions:
  - table: shop.orders
    column: order_id
    description: Order identifier.
  - table: shop.orders
    column: address.city
    description: City of the shipping address.
  - column: region
    description: Sales region code, wherever it appears.
measure_descriptions:
  - source_ref: orders.revenue
    description: Net order revenue in USD.
metric_groups:
  - name: finance
    description: Finance KPIs.
    owner: finance-team
    domain: commerce
    metrics: [revenue, margin]
pipelines:
  - name: nightly_orders
    description: Rebuilds order marts.
    owner: data-eng
    schedule: daily at 02:00 UTC
    produces: [shop.orders]
data_products:
  - name: commerce_kpis
    description: Governed commerce KPIs.
    owners: [analytics-team, finance-team]
    domain: commerce
    certification: Certification.Gold
    tables: [shop.orders]
    metrics: [revenue]
    output_specs: [commerce_summary]
    tags: [kpi]
extensions:
  source_layout:
    models: models
    nested: {depth: 2, flags: [true, false], ratio: 0.5, nothing: null}
  note: "SELECT 1 -- kept as text, never run"
"#;

#[test]
fn enriched_catalog_parses_validates_and_round_trips_through_json() {
    let catalog = parse_catalog_yaml(ENRICHED_YAML).unwrap();
    assert!(catalog.validate().is_empty(), "{:?}", catalog.validate());
    assert_eq!(catalog.column_descriptions.len(), 3);
    assert_eq!(catalog.column_descriptions[2].table, None);
    assert_eq!(catalog.measure_descriptions.len(), 1);
    assert_eq!(catalog.metric_groups[0].metrics, vec!["revenue", "margin"]);
    assert_eq!(catalog.pipelines[0].produces, vec!["shop.orders"]);
    assert_eq!(
        catalog.data_products[0].owners,
        vec!["analytics-team", "finance-team"]
    );
    let margin = &catalog.metrics[1];
    assert!(margin.source_ref.is_empty());
    assert_eq!(
        margin.expression.as_ref().unwrap().language.as_deref(),
        Some("SQL")
    );

    // extensions are kept verbatim, including nulls and text that looks like SQL
    assert_eq!(
        catalog.extensions["source_layout"]["nested"],
        json!({"depth": 2, "flags": [true, false], "ratio": 0.5, "nothing": null})
    );
    assert_eq!(
        catalog.extensions["note"],
        json!("SELECT 1 -- kept as text, never run")
    );
    assert_eq!(
        catalog.tables[0].extensions["primary_key"],
        json!(["order_id"])
    );

    let text = serde_json::to_string(&catalog).unwrap();
    let again = parse_catalog_json(&text).unwrap();
    assert_eq!(again, catalog);
    let yaml = serde_yaml::to_string(&catalog).unwrap();
    assert_eq!(parse_catalog_yaml(&yaml).unwrap(), catalog);
}

#[test]
fn catalogs_without_new_fields_serialize_without_them() {
    let catalog = parse_catalog_yaml(
        "schema: kumosql/catalog/v1\nmetrics:\n  - name: revenue\n    source_ref: orders.revenue\n",
    )
    .unwrap();
    let value = serde_json::to_value(&catalog).unwrap();
    assert_eq!(
        value,
        json!({
            "schema": "kumosql/catalog/v1",
            "metrics": [{"name": "revenue", "source_ref": "orders.revenue"}]
        })
    );
    let export = serde_json::to_value(export_openmetadata(&catalog).unwrap()).unwrap();
    let keys: BTreeSet<&str> = export
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        BTreeSet::from([
            "domains",
            "glossary_terms",
            "metrics",
            "tables",
            "dashboards",
            "data_models",
            "lineage"
        ])
    );
    let metric = &export["metrics"][0];
    assert_eq!(metric["extension"], json!({"sourceRef": "orders.revenue"}));
    assert!(metric.get("metricExpression").is_none());
    assert!(metric.get("certification").is_none());
}

#[test]
fn unknown_fields_are_still_rejected_inside_new_entries() {
    for text in [
        "schema: kumosql/catalog/v1\ncolumn_description: []\n",
        "schema: kumosql/catalog/v1\ncolumn_descriptions:\n  - column: a\n    description: x\n    owner: y\n",
        "schema: kumosql/catalog/v1\npipelines:\n  - name: p\n    cron: daily\n",
        "schema: kumosql/catalog/v1\nmetrics:\n  - name: m\n    expression: {code: x, dialect: sql}\n",
    ] {
        assert!(
            matches!(parse_catalog_yaml(text), Err(CatalogError::Parse { .. })),
            "{text}"
        );
    }
}

fn kinds(catalog: &SemanticCatalog) -> Vec<(CatalogFindingKind, String)> {
    catalog
        .validate()
        .into_iter()
        .map(|f| (f.kind, f.entity_kind))
        .collect()
}

#[test]
fn validates_new_entries() {
    let catalog = parse_catalog_yaml(
        r#"
schema: kumosql/catalog/v1
metrics:
  - name: revenue
    source_ref: orders.revenue
  - name: no_ref
    source_ref: ""
column_descriptions:
  - {table: shop.orders, column: id, description: a}
  - {table: shop.orders, column: id, description: b}
  - {column: id, description: any table}
  - {column: " ", description: blank}
  - {table: "", column: x, description: blank table}
measure_descriptions:
  - {source_ref: orders.revenue, description: a}
  - {source_ref: orders.revenue, description: b}
  - {source_ref: not_dotted, description: c}
metric_groups:
  - {name: finance, metrics: [revenue, ghost]}
  - {name: finance}
  - {name: ops, domain: nowhere}
pipelines:
  - {name: p}
  - {name: p}
  - {name: ""}
data_products:
  - {name: d, domain: nowhere}
  - {name: d}
"#,
    )
    .unwrap();
    let found = kinds(&catalog);
    let expect = [
        (CatalogFindingKind::InvalidSourceRef, "metric"),
        (
            CatalogFindingKind::DuplicateColumnDescription,
            "column_description",
        ),
        (CatalogFindingKind::EmptyName, "column_description"),
        (
            CatalogFindingKind::DuplicateMeasureDescription,
            "measure_description",
        ),
        (CatalogFindingKind::InvalidSourceRef, "measure_description"),
        (CatalogFindingKind::DanglingMetric, "metric_group"),
        (CatalogFindingKind::DuplicateMetricGroup, "metric_group"),
        (CatalogFindingKind::DanglingDomain, "metric_group"),
        (CatalogFindingKind::DuplicatePipeline, "pipeline"),
        (CatalogFindingKind::EmptyName, "pipeline"),
        (CatalogFindingKind::DanglingDomain, "data_product"),
        (CatalogFindingKind::DuplicateDataProduct, "data_product"),
    ];
    for (kind, entity) in expect {
        assert!(
            found.iter().any(|(k, e)| *k == kind && e == entity),
            "missing {kind:?} on {entity}: {found:?}"
        );
    }
    // two blank column descriptions, one duplicate (the table-less `id` is a different entry)
    assert_eq!(
        found
            .iter()
            .filter(|(k, e)| *k == CatalogFindingKind::EmptyName && e == "column_description")
            .count(),
        2
    );
    assert_eq!(
        found
            .iter()
            .filter(|(k, _)| *k == CatalogFindingKind::DuplicateColumnDescription)
            .count(),
        1
    );
}

#[test]
fn expression_only_metrics_need_no_source_ref_but_others_still_do() {
    let ok = parse_catalog_yaml(
        "schema: kumosql/catalog/v1\nmetrics:\n  - name: m\n    expression: {code: COUNT(*)}\n",
    )
    .unwrap();
    assert!(ok.validate().is_empty());
    let text = serde_json::to_string(&ok).unwrap();
    assert!(!text.contains("source_ref"), "{text}");
    assert_eq!(parse_catalog_json(&text).unwrap(), ok);

    // without an expression, source_ref stays required when parsing
    assert!(matches!(
        parse_catalog_yaml("schema: kumosql/catalog/v1\nmetrics:\n  - name: m\n"),
        Err(CatalogError::Parse { .. })
    ));
    // an explicitly empty one parses and is reported by validation, as before
    let empty = parse_catalog_yaml(
        "schema: kumosql/catalog/v1\nmetrics:\n  - name: m\n    source_ref: \"\"\n",
    )
    .unwrap();
    assert_eq!(
        kinds(&empty),
        vec![(CatalogFindingKind::InvalidSourceRef, "metric".into())]
    );
    let text = serde_json::to_string(&empty).unwrap();
    assert!(text.contains("\"source_ref\":\"\""), "{text}");
    assert_eq!(parse_catalog_json(&text).unwrap(), empty);
    // an expression does not excuse a malformed source_ref
    let malformed = parse_catalog_yaml(
        "schema: kumosql/catalog/v1\nmetrics:\n  - name: m\n    source_ref: nodot\n    expression: {code: x}\n",
    )
    .unwrap();
    assert_eq!(
        kinds(&malformed),
        vec![(CatalogFindingKind::InvalidSourceRef, "metric".into())]
    );
}

#[test]
fn check_against_sources_covers_measure_descriptions() {
    let catalog = parse_catalog_yaml(
        "schema: kumosql/catalog/v1\nmeasure_descriptions:\n  - {source_ref: orders.revenue, description: a}\n  - {source_ref: orders.ghost, description: b}\n",
    )
    .unwrap();
    let known = BTreeSet::from(["orders.revenue".to_string()]);
    let findings = catalog.check_against_sources(&known, &BTreeSet::new());
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].kind, CatalogFindingKind::MissingSourceRef);
    assert_eq!(findings[0].entity_kind, "measure_description");
    assert_eq!(findings[0].reference.as_deref(), Some("orders.ghost"));
}

#[test]
fn directory_merge_keeps_equal_extensions_and_rejects_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("a.yaml"),
        "schema: kumosql/catalog/v1\nextensions: {team: core, a: 1}\ncolumn_descriptions:\n  - {column: id, description: x}\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("b.yaml"),
        "schema: kumosql/catalog/v1\nextensions: {team: core, b: 2}\npipelines:\n  - {name: p}\n",
    )
    .unwrap();
    let merged = load_catalog_dir(dir.path()).unwrap();
    assert_eq!(
        serde_json::to_value(&merged.extensions).unwrap(),
        json!({"a": 1, "b": 2, "team": "core"})
    );
    assert_eq!(merged.column_descriptions.len(), 1);
    assert_eq!(merged.pipelines.len(), 1);

    fs::write(
        dir.path().join("c.yaml"),
        "schema: kumosql/catalog/v1\nextensions: {team: other}\n",
    )
    .unwrap();
    match load_catalog_dir(dir.path()) {
        Err(CatalogError::Validation(findings)) => {
            assert_eq!(findings[0].kind, CatalogFindingKind::ConflictingExtension);
            assert_eq!(findings[0].reference.as_deref(), Some("team"));
        }
        other => panic!("expected a conflict, got {other:?}"),
    }
}

fn by_name<'a>(items: &'a [Value], name: &str) -> &'a Value {
    items
        .iter()
        .find(|v| v["fullyQualifiedName"] == name)
        .unwrap_or_else(|| panic!("{name} not exported"))
}

#[test]
fn export_carries_descriptions_certification_expressions_and_products() {
    let catalog = parse_catalog_yaml(ENRICHED_YAML).unwrap();
    let export = export_openmetadata(&catalog).unwrap();

    let table = by_name(&export.tables, "shop.orders");
    assert_eq!(
        table["columns"],
        json!([
            {"name": "address.city", "dataType": "UNKNOWN", "description": "City of the shipping address."},
            {"name": "order_id", "dataType": "UNKNOWN", "description": "Order identifier."}
        ])
    );
    assert_eq!(
        table["certification"]["tagLabel"]["tagFQN"],
        "Certification.Silver"
    );
    assert_eq!(
        table["extension"]["kumosqlExtensions"]["primary_key"],
        json!(["order_id"])
    );

    // a metric without a description takes its measure's description
    let revenue = by_name(&export.metrics, "revenue");
    assert_eq!(revenue["description"], "Net order revenue in USD.");
    let margin = by_name(&export.metrics, "margin");
    assert_eq!(
        margin["metricExpression"],
        json!({"language": "SQL", "code": "SUM(revenue) - SUM(cost)"})
    );
    assert!(margin["extension"].get("sourceRef").is_none());
    assert_eq!(margin["extension"]["kumosqlExtensions"]["unit"], "usd");

    let domain = by_name(&export.domains, "commerce");
    assert_eq!(
        domain["certification"]["tagLabel"]["tagFQN"],
        "Certification.Gold"
    );

    assert_eq!(export.data_products.len(), 1);
    let product = &export.data_products[0];
    assert_eq!(product["type"], "dataProduct");
    assert_eq!(product["domain"]["fullyQualifiedName"], "commerce");
    let owners: Vec<&str> = product["owners"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["name"].as_str().unwrap())
        .collect();
    assert_eq!(owners, vec!["analytics-team", "finance-team"]);
    let assets: Vec<(&str, &str)> = product["assets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| {
            (
                a["type"].as_str().unwrap(),
                a["fullyQualifiedName"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        assets,
        vec![("table", "shop.orders"), ("metric", "revenue")]
    );
    assert_eq!(
        product["extension"]["outputSpecs"],
        json!(["commerce_summary"])
    );

    assert_eq!(export.pipelines.len(), 1);
    let pipeline = &export.pipelines[0];
    assert_eq!(pipeline["type"], "pipeline");
    assert_eq!(pipeline["extension"]["schedule"], "daily at 02:00 UTC");
    assert_eq!(pipeline["extension"]["produces"], json!(["shop.orders"]));

    // deterministic
    assert_eq!(
        export.to_json().unwrap(),
        export_openmetadata(&catalog).unwrap().to_json().unwrap()
    );
}

use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use chrono::NaiveDate;
use kumosql_assets::asset_index::openmetadata::import_openmetadata;
use kumosql_assets::{
    deterministic_entity_id, export_openmetadata, load_catalog_dir, load_catalog_file,
    parse_catalog_json, parse_catalog_yaml, CatalogError, CatalogFindingKind, CatalogTier,
    SemanticCatalog, SEMANTIC_CATALOG_SCHEMA,
};
use serde_json::{json, Value};

const FULL_CATALOG_YAML: &str = r#"
schema: kumosql/catalog/v1
domains:
  - name: commerce
    display_name: Commerce
    description: Core storefront orders, customers, and revenue reporting.
    owner: analytics-team
glossary:
  - name: net_revenue
    description: Order revenue net of refunds and discounts.
    domain: commerce
    owner: analytics-team
    synonyms: [revenue, net_sales]
    related_terms: [refund_rate]
  - name: refund_rate
    description: Share of gross orders refunded within the reporting window.
    domain: commerce
    owner: analytics-team
tables:
  - name: shop.orders
    display_name: Orders
    description: One row per storefront order.
    domain: commerce
    owner: analytics-team
    tier: certified
    tags: [core, finance]
    glossary_terms: [net_revenue, refund_rate]
  - name: shop.customers
    display_name: Customers
    domain: commerce
    owner: analytics-team
    tier: verified
    tags: [dimension]
  - name: shop.items
    display_name: Order Items
    domain: commerce
    tier: draft
metrics:
  - name: revenue
    display_name: Net Revenue
    description: Sum of net order revenue.
    domain: commerce
    owner: analytics-team
    tier: certified
    group: finance
    source_ref: orders.revenue
    tags: [kpi, revenue]
    synonyms: [net_revenue, total_revenue]
  - name: refund_rate
    display_name: Refund Rate
    description: Fraction of orders that were refunded.
    domain: commerce
    owner: analytics-team
    tier: verified
    group: quality
    source_ref: orders.refund_rate
    tags: [kpi]
dashboards:
  - name: commerce_overview
    display_name: Commerce Overview
    description: Executive storefront performance dashboard.
    domain: commerce
    owner: analytics-team
    tables: [shop.orders, shop.customers]
    metrics: [revenue, refund_rate]
    tags: [executive]
"#;

#[test]
fn parses_and_validates_yaml_and_json_catalogs() {
    let from_yaml = parse_catalog_yaml(FULL_CATALOG_YAML).unwrap();
    assert_eq!(from_yaml.schema, SEMANTIC_CATALOG_SCHEMA);
    assert!(from_yaml.validate().is_empty());
    assert_eq!(from_yaml.metrics[0].tier, Some(CatalogTier::Certified));

    let as_json = serde_json::to_string_pretty(&from_yaml).unwrap();
    let from_json = parse_catalog_json(&as_json).unwrap();
    assert_eq!(from_yaml, from_json);
    assert!(from_json.validate().is_empty());
}

#[test]
fn rejects_unknown_fields_and_wrong_schema() {
    let with_unknown = r#"
schema: kumosql/catalog/v1
domains:
  - name: commerce
metrics:
  - name: revenue
    source_ref: orders.revenue
    sql: "SELECT SUM(amount) FROM shop.orders"
"#;
    assert!(matches!(
        parse_catalog_yaml(with_unknown),
        Err(CatalogError::Parse { format: "YAML", .. })
    ));

    let with_unknown_top = json!({
        "schema": "kumosql/catalog/v1",
        "extra": true
    })
    .to_string();
    assert!(matches!(
        parse_catalog_json(&with_unknown_top),
        Err(CatalogError::Parse { format: "JSON", .. })
    ));

    let wrong_schema = "schema: kumosql/catalog/v2\n";
    assert!(matches!(
        parse_catalog_yaml(wrong_schema),
        Err(CatalogError::InvalidSchema)
    ));

    let missing_schema = "domains:\n  - name: commerce\n";
    assert!(matches!(
        parse_catalog_yaml(missing_schema),
        Err(CatalogError::Parse { format: "YAML", .. })
    ));

    let missing_source_ref = r#"
schema: kumosql/catalog/v1
metrics:
  - name: revenue
"#;
    assert!(matches!(
        parse_catalog_yaml(missing_source_ref),
        Err(CatalogError::Parse { format: "YAML", .. })
    ));
}

#[test]
fn loads_single_file_and_merges_directory_deterministically() {
    let dir = tempfile::tempdir().unwrap();
    let single = dir.path().join("catalog.yaml");
    fs::write(&single, FULL_CATALOG_YAML).unwrap();
    let loaded_single = load_catalog_file(&single).unwrap();
    assert_eq!(loaded_single.metrics.len(), 2);

    let bad_ext = dir.path().join("catalog.toml");
    fs::write(&bad_ext, "").unwrap();
    assert!(matches!(
        load_catalog_file(&bad_ext),
        Err(CatalogError::UnsupportedExtension { .. })
    ));

    let split_dir = dir.path().join("split");
    fs::create_dir_all(split_dir.join("sub")).unwrap();
    fs::write(
        split_dir.join("01_domains.yaml"),
        r#"
schema: kumosql/catalog/v1
domains:
  - name: commerce
    owner: analytics-team
"#,
    )
    .unwrap();
    fs::write(
        split_dir.join("02_glossary.yml"),
        r#"
schema: kumosql/catalog/v1
glossary:
  - name: net_revenue
    description: Revenue net of refunds.
    domain: commerce
"#,
    )
    .unwrap();
    fs::write(
        split_dir.join("sub/03_assets.json"),
        serde_json::to_string_pretty(&json!({
            "schema": "kumosql/catalog/v1",
            "tables": [
                {"name": "shop.orders", "domain": "commerce", "glossary_terms": ["net_revenue"]}
            ],
            "metrics": [
                {"name": "revenue", "domain": "commerce", "source_ref": "orders.revenue"}
            ],
            "dashboards": [
                {"name": "commerce_overview", "domain": "commerce", "tables": ["shop.orders"], "metrics": ["revenue"]}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    // Ignored non-catalog file.
    fs::write(split_dir.join("README.md"), "# notes\n").unwrap();

    let merged = load_catalog_dir(&split_dir).unwrap();
    assert_eq!(merged.domains.len(), 1);
    assert_eq!(merged.glossary.len(), 1);
    assert_eq!(merged.tables.len(), 1);
    assert_eq!(merged.metrics.len(), 1);
    assert_eq!(merged.dashboards.len(), 1);
}

#[test]
fn validates_duplicates_dangling_refs_and_invalid_source_refs() {
    let bad = parse_catalog_yaml(
        r#"
schema: kumosql/catalog/v1
domains:
  - name: commerce
  - name: commerce
glossary:
  - name: net_revenue
    description: Net revenue.
    domain: missing_domain
    related_terms: [unknown_term]
  - name: net_revenue
    description: Duplicate.
tables:
  - name: shop.orders
    domain: missing_domain
    glossary_terms: [unknown_glossary]
  - name: shop.orders
metrics:
  - name: revenue
    domain: missing_domain
    source_ref: not_dotted
  - name: revenue
    source_ref: orders.revenue
dashboards:
  - name: commerce_overview
    domain: missing_domain
  - name: commerce_overview
"#,
    )
    .unwrap();

    let kinds: BTreeSet<CatalogFindingKind> = bad.validate().into_iter().map(|f| f.kind).collect();
    for expected in [
        CatalogFindingKind::DuplicateDomain,
        CatalogFindingKind::DuplicateGlossaryTerm,
        CatalogFindingKind::DuplicateTable,
        CatalogFindingKind::DuplicateMetric,
        CatalogFindingKind::DuplicateDashboard,
        CatalogFindingKind::DanglingDomain,
        CatalogFindingKind::DanglingGlossaryTerm,
        CatalogFindingKind::DanglingRelatedTerm,
        CatalogFindingKind::InvalidSourceRef,
    ] {
        assert!(kinds.contains(&expected), "missing finding {expected:?}");
    }

    let mut invalid_schema = SemanticCatalog::new();
    invalid_schema.schema = "bad/schema".into();
    assert!(invalid_schema
        .validate()
        .iter()
        .any(|f| f.kind == CatalogFindingKind::InvalidSchema));
}

#[test]
fn check_against_sources_reports_missing_refs_tables_and_catalog_errors() {
    let catalog = parse_catalog_yaml(
        r#"
schema: kumosql/catalog/v1
domains:
  - name: commerce
metrics:
  - name: revenue
    domain: commerce
    source_ref: orders.revenue
  - name: refund_rate
    domain: missing_domain
    source_ref: orders.missing_measure
tables:
  - name: shop.orders
    domain: commerce
  - name: shop.missing_table
    domain: commerce
"#,
    )
    .unwrap();

    let known_refs = BTreeSet::from(["orders.revenue".to_string()]);
    let known_tables = BTreeSet::from(["shop.orders".to_string()]);
    let findings = catalog.check_against_sources(&known_refs, &known_tables);

    let kinds: BTreeSet<CatalogFindingKind> = findings.iter().map(|f| f.kind).collect();
    assert!(kinds.contains(&CatalogFindingKind::DanglingDomain));
    assert!(kinds.contains(&CatalogFindingKind::MissingSourceRef));
    assert!(kinds.contains(&CatalogFindingKind::MissingTable));
    assert_eq!(findings.len(), 3);
}

#[test]
fn openmetadata_export_is_deterministic_and_round_trips_through_import() {
    let catalog_a = parse_catalog_yaml(FULL_CATALOG_YAML).unwrap();
    let mut catalog_b = catalog_a.clone();
    catalog_b.tables.reverse();
    catalog_b.metrics.reverse();
    catalog_b.glossary.reverse();

    let export_a = export_openmetadata(&catalog_a).unwrap();
    let export_b = export_openmetadata(&catalog_b).unwrap();
    assert_eq!(export_a.to_json().unwrap(), export_b.to_json().unwrap());

    assert_eq!(export_a.domains.len(), 1);
    assert_eq!(export_a.glossary_terms.len(), 2);
    assert_eq!(export_a.metrics.len(), 2);
    assert_eq!(export_a.tables.len(), 3);
    assert_eq!(export_a.dashboards.len(), 1);
    assert_eq!(export_a.data_models.len(), 1);
    // 1 dashboard lineage entry + 2 table lineage entries (shop.customers, shop.orders).
    assert_eq!(export_a.lineage.len(), 3);

    // Deterministic UUID shape (8-4-4-4-12, version 5, RFC 4122 variant).
    let dash_id = export_a.dashboards[0]["id"].as_str().unwrap();
    assert_eq!(
        dash_id,
        deterministic_entity_id("dashboard", "commerce_overview")
    );
    assert_eq!(dash_id.len(), 36);
    assert_eq!(&dash_id[14..15], "5");
    assert!(matches!(&dash_id[19..20], "8" | "9" | "a" | "b"));

    // Verify metadata fields on exported entities.
    let revenue_metric = export_a
        .metrics
        .iter()
        .find(|m| m["name"] == "revenue")
        .unwrap();
    assert_eq!(revenue_metric["type"], "metric");
    assert_eq!(revenue_metric["domain"]["name"], "commerce");
    assert_eq!(revenue_metric["owners"][0]["name"], "analytics-team");
    assert_eq!(revenue_metric["extension"]["sourceRef"], "orders.revenue");
    assert_eq!(revenue_metric["extension"]["tier"], "certified");
    assert_eq!(revenue_metric["extension"]["group"], "finance");

    let orders_table = export_a
        .tables
        .iter()
        .find(|t| t["fullyQualifiedName"] == "shop.orders")
        .unwrap();
    assert_eq!(orders_table["name"], "orders");
    assert!(orders_table["tags"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["source"] == "Glossary" && t["tagFQN"] == "net_revenue"));

    // Verify both upstreamEdges (on dashboard) and downstreamEdges (on tables) are emitted.
    let dash_lineage = export_a
        .lineage
        .iter()
        .find(|l| l["entity"]["type"] == "dashboard")
        .unwrap();
    assert_eq!(dash_lineage["upstreamEdges"].as_array().unwrap().len(), 2);
    assert_eq!(dash_lineage["downstreamEdges"].as_array().unwrap().len(), 0);

    let table_lineage = export_a
        .lineage
        .iter()
        .find(|l| {
            l["entity"]["type"] == "table" && l["entity"]["fullyQualifiedName"] == "shop.orders"
        })
        .unwrap();
    assert_eq!(table_lineage["upstreamEdges"].as_array().unwrap().len(), 0);
    assert_eq!(
        table_lineage["downstreamEdges"].as_array().unwrap().len(),
        1
    );

    // Round-trip dashboards/data_models/lineage through asset_index::openmetadata::import_openmetadata.
    let records = export_a.to_records();
    let table_map = BTreeMap::from([
        (
            "shop.orders".to_string(),
            "analytics.shop.orders".to_string(),
        ),
        (
            "shop.customers".to_string(),
            "analytics.shop.customers".to_string(),
        ),
    ]);
    let captured_on = NaiveDate::from_ymd_opt(2026, 12, 20).unwrap();
    let reports =
        import_openmetadata(&records, &table_map, "catalog-export.json", captured_on).unwrap();
    assert_eq!(reports.declarations().len(), 2);
    let declared_tables: BTreeSet<&str> = reports
        .declarations()
        .iter()
        .map(|d| d.table.as_str())
        .collect();
    assert_eq!(
        declared_tables,
        BTreeSet::from(["analytics.shop.customers", "analytics.shop.orders"])
    );
    for decl in reports.declarations() {
        assert_eq!(decl.asset.id, dash_id);
        assert_eq!(decl.asset.kind, "dashboard");
        assert_eq!(decl.asset.name, "Commerce Overview");
    }
}

#[test]
fn openmetadata_export_rejects_invalid_catalog() {
    let invalid = parse_catalog_yaml(
        r#"
schema: kumosql/catalog/v1
metrics:
  - name: revenue
    domain: missing
    source_ref: orders.revenue
"#,
    )
    .unwrap();
    assert!(matches!(
        export_openmetadata(&invalid),
        Err(CatalogError::Validation(_))
    ));
}

#[test]
fn catalog_schema_json_is_valid_draft_2020_12() {
    let schema_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../kumosql-api/schemas/v1/requests/catalog.schema.json"
    );
    let text = fs::read_to_string(schema_path).unwrap();
    let schema: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        schema["$schema"],
        "https://json-schema.org/draft/2020-12/schema"
    );
    assert_eq!(
        schema["properties"]["schema"]["const"],
        SEMANTIC_CATALOG_SCHEMA
    );
    assert_eq!(schema["additionalProperties"], false);
}

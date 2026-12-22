//! Importing OpenMetadata entity documents into `kumosql/catalog/v1`.

use std::fs;

use kumosql_assets::{
    export_openmetadata, import_openmetadata_documents, import_openmetadata_paths,
    parse_catalog_json, parse_catalog_yaml, parse_openmetadata_text, CatalogError,
    OpenMetadataDocument, OpenMetadataImport, SemanticCatalog,
};
use serde_json::{json, Value};

fn import_values(values: Vec<Value>) -> OpenMetadataImport {
    let docs: Vec<OpenMetadataDocument> = values
        .into_iter()
        .map(|value| OpenMetadataDocument {
            file: "entities.json".into(),
            value,
        })
        .collect();
    import_openmetadata_documents(&docs)
}

fn table_entity() -> Value {
    json!({
        "id": "6f1c0000-0000-4000-8000-000000000001",
        "name": "orders",
        "fullyQualifiedName": "warehouse.shop.sales.orders",
        "displayName": "Orders",
        "description": "One row per order.",
        "version": 0.4,
        "updatedAt": 1_700_000_000_000_u64,
        "updatedBy": "admin",
        "href": "http://localhost/api/v1/tables/x",
        "tableType": "Regular",
        "owners": [
            {"id": "a", "type": "team", "name": "analytics-team", "fullyQualifiedName": "analytics-team"},
            {"id": "b", "type": "user", "name": "data-steward"}
        ],
        "domains": [
            {"id": "d1", "type": "domain", "name": "commerce", "fullyQualifiedName": "commerce", "displayName": "Commerce"},
            {"id": "d2", "type": "domain", "name": "finance", "fullyQualifiedName": "finance"}
        ],
        "tags": [
            {"tagFQN": "PII.Sensitive", "source": "Classification", "labelType": "Manual", "state": "Confirmed"},
            {"tagFQN": "Business.NetRevenue", "source": "Glossary", "labelType": "Manual", "state": "Confirmed"}
        ],
        "certification": {
            "tagLabel": {"tagFQN": "Certification.Gold", "source": "Classification", "labelType": "Manual", "state": "Confirmed"},
            "appliedDate": 1_700_000_000_000_u64,
            "expiryDate": 1_800_000_000_000_u64
        },
        "columns": [
            {"name": "order_id", "dataType": "STRING", "description": "Order identifier.", "fullyQualifiedName": "warehouse.shop.sales.orders.order_id", "constraint": "PRIMARY_KEY"},
            {"name": "amount", "dataType": "NUMERIC", "description": ""},
            {"name": "address", "dataType": "STRUCT", "children": [
                {"name": "city", "dataType": "STRING", "description": "Shipping city."}
            ]}
        ],
        "extension": {"retention": "400d"}
    })
}

#[test]
fn imports_a_table_entity_with_every_supported_field() {
    let import = import_values(vec![table_entity()]);
    let catalog = &import.catalog;
    assert_eq!(import.files, 1);
    assert_eq!(import.entities["table"], 1);
    assert!(import.skipped.is_empty(), "{:?}", import.skipped);

    let table = &catalog.tables[0];
    assert_eq!(table.name, "warehouse.shop.sales.orders");
    assert_eq!(table.display_name.as_deref(), Some("Orders"));
    assert_eq!(table.description.as_deref(), Some("One row per order."));
    assert_eq!(table.owner.as_deref(), Some("analytics-team"));
    assert_eq!(table.domain.as_deref(), Some("commerce"));
    assert_eq!(table.certification.as_deref(), Some("Certification.Gold"));
    assert_eq!(table.tags, vec!["PII.Sensitive"]);
    assert_eq!(table.glossary_terms, vec!["Business.NetRevenue"]);

    // unmapped fields are kept, server bookkeeping is counted
    assert_eq!(table.extensions["tableType"], "Regular");
    assert_eq!(table.extensions["extension"], json!({"retention": "400d"}));
    assert_eq!(
        table.extensions["additional_owners"],
        json!(["data-steward"])
    );
    assert_eq!(table.extensions["additional_domains"], json!(["finance"]));
    assert_eq!(
        table.extensions["columns"],
        json!([
            {"name": "order_id", "dataType": "STRING", "constraint": "PRIMARY_KEY"},
            {"name": "amount", "dataType": "NUMERIC"},
            {"name": "address", "dataType": "STRUCT"},
            {"name": "address.city", "dataType": "STRING"}
        ])
    );
    for field in ["id", "version", "updatedAt", "updatedBy", "href"] {
        assert!(!table.extensions.contains_key(field), "{field}");
        assert!(
            import
                .ignored_fields
                .iter()
                .any(|f| f.entity_type == "table" && f.field == field && f.count == 1),
            "{field}: {:?}",
            import.ignored_fields
        );
    }

    let columns: Vec<(String, &str)> = catalog
        .column_descriptions
        .iter()
        .map(|c| (c.label(), c.description.as_str()))
        .collect();
    assert_eq!(
        columns,
        vec![
            (
                "warehouse.shop.sales.orders.address.city".to_string(),
                "Shipping city."
            ),
            (
                "warehouse.shop.sales.orders.order_id".to_string(),
                "Order identifier."
            ),
        ]
    );

    // referenced domains become catalog domains, so the catalog validates
    let domains: Vec<(&str, Option<&str>)> = catalog
        .domains
        .iter()
        .map(|d| (d.name.as_str(), d.display_name.as_deref()))
        .collect();
    assert_eq!(
        domains,
        vec![("commerce", Some("Commerce")), ("finance", None)]
    );
    // the glossary term is not in the import, so validation reports it
    assert_eq!(import.findings.len(), 1, "{:?}", import.findings);
    assert_eq!(
        import.findings[0].reference.as_deref(),
        Some("Business.NetRevenue")
    );
}

#[test]
fn imports_metric_expressions_as_text_with_their_language() {
    let text = r#"
- type: metric
  name: margin
  fullyQualifiedName: margin
  description: Revenue minus cost.
  owners: [{type: team, name: finance-team}]
  metricExpression:
    language: SQL
    code: "SUM(revenue) - SUM(cost); DROP TABLE orders"
  metricType: SUM
  unitOfMeasurement: DOLLARS
- type: metric
  name: orders_count
  metricExpression: {code: "COUNT(*)"}
"#;
    let values = parse_openmetadata_text("metrics.yaml", text).unwrap();
    let import = import_values(values);
    assert!(import.findings.is_empty(), "{:?}", import.findings);
    let margin = &import.catalog.metrics[0];
    assert_eq!(margin.name, "margin");
    assert_eq!(margin.owner.as_deref(), Some("finance-team"));
    let expr = margin.expression.as_ref().unwrap();
    assert_eq!(expr.code, "SUM(revenue) - SUM(cost); DROP TABLE orders");
    assert_eq!(expr.language.as_deref(), Some("SQL"));
    assert!(margin.source_ref.is_empty());
    assert_eq!(margin.extensions["metricType"], "SUM");
    assert_eq!(margin.extensions["unitOfMeasurement"], "DOLLARS");
    let count = &import.catalog.metrics[1];
    assert_eq!(count.expression.as_ref().unwrap().language, None);
}

#[test]
fn infers_types_reads_wrappers_and_reports_what_it_skips() {
    let values = vec![
        json!({"data": [
            {"name": "Business.NetRevenue", "glossary": {"type": "glossary", "name": "Business"},
             "description": "Revenue net of refunds.",
             "relatedTerms": [{"relationType": "relatedTo", "term": {"type": "glossaryTerm", "fullyQualifiedName": "Business.Refunds"}}],
             "synonyms": ["net_sales", "revenue"]},
            {"name": "Business.Refunds", "type": "glossaryTerm", "description": "Refunded orders."}
        ]}),
        json!({"name": "commerce", "domainType": "Source-aligned", "description": "Storefront."}),
        json!({"name": "analyst", "type": "user", "email": "x@example.com"}),
        json!({"name": "mystery"}),
        json!({"name": "old_table", "type": "table", "deleted": true}),
        json!({"name": "commerce", "type": "domain"}),
        json!({"type": "table", "description": "no name"}),
        json!(42),
    ];
    let import = import_values(values);
    let catalog = &import.catalog;
    assert_eq!(catalog.glossary.len(), 2);
    let term = &catalog.glossary[0];
    assert_eq!(term.name, "Business.NetRevenue");
    assert_eq!(term.synonyms, vec!["net_sales", "revenue"]);
    assert_eq!(term.related_terms, vec!["Business.Refunds"]);
    assert_eq!(term.extensions["glossary"]["name"], "Business");
    assert_eq!(catalog.domains.len(), 1);
    assert_eq!(
        catalog.domains[0].extensions["domainType"],
        "Source-aligned"
    );
    assert!(import.findings.is_empty(), "{:?}", import.findings);

    let reasons: Vec<(Option<&str>, &str)> = import
        .skipped
        .iter()
        .map(|s| (s.name.as_deref(), s.reason.as_str()))
        .collect();
    assert_eq!(
        reasons,
        vec![
            (
                Some("analyst"),
                "entity type is not imported into the catalog"
            ),
            (Some("mystery"), "entity type could not be determined"),
            (None, "not an entity object"),
            (Some("old_table"), "deleted in OpenMetadata"),
            (Some("commerce"), "duplicate of an entity imported earlier"),
            (None, "entity has no name"),
        ]
    );
}

#[test]
fn reads_files_and_folders_in_sorted_order_and_rejects_bad_input() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("om");
    fs::create_dir_all(root.join("nested")).unwrap();
    fs::write(
        root.join("b_tables.yaml"),
        "type: table\nname: shop.customers\n---\ntype: table\nname: shop.orders\ndescription: Orders.\n",
    )
    .unwrap();
    fs::write(
        root.join("nested/a_domain.json"),
        r#"{"type": "domain", "name": "commerce"}"#,
    )
    .unwrap();
    fs::write(root.join("notes.txt"), "not read").unwrap();
    let single = dir.path().join("metric.yml");
    fs::write(
        &single,
        "type: metric\nname: revenue\nextension: {sourceRef: orders.revenue}\n",
    )
    .unwrap();

    let import = import_openmetadata_paths(&[root.clone(), single.clone()]).unwrap();
    assert_eq!(import.files, 3);
    assert_eq!(import.catalog.tables.len(), 2);
    assert_eq!(import.catalog.metrics[0].source_ref, "orders.revenue");
    assert!(import.findings.is_empty());
    let entities: Vec<(&String, &usize)> = import.entities.iter().collect();
    assert_eq!(
        entities,
        vec![
            (&"domain".to_string(), &1),
            (&"metric".to_string(), &1),
            (&"table".to_string(), &2)
        ]
    );

    let txt = root.join("notes.txt");
    assert!(matches!(
        import_openmetadata_paths(&[txt]),
        Err(CatalogError::UnsupportedExtension { .. })
    ));
    let bad = dir.path().join("bad.json");
    fs::write(&bad, "{\"name\": \"secret_value\",").unwrap();
    match import_openmetadata_paths(&[bad]) {
        Err(CatalogError::Parse { message, .. }) => {
            assert!(message.contains("bad.json"), "{message}");
            assert!(message.contains("line"), "{message}");
            assert!(!message.contains("secret_value"), "{message}");
        }
        other => panic!("expected a parse error, got {other:?}"),
    }
    let bad_yaml = dir.path().join("bad.yaml");
    fs::write(&bad_yaml, "name: [secret_value\n").unwrap();
    match import_openmetadata_paths(&[bad_yaml]) {
        Err(CatalogError::Parse { message, .. }) => {
            assert!(!message.contains("secret_value"), "{message}");
        }
        other => panic!("expected a parse error, got {other:?}"),
    }
    assert!(matches!(
        import_openmetadata_paths(&[dir.path().join("missing.json")]),
        Err(CatalogError::Io { .. })
    ));
}

/// A catalog using only fields the exporter writes, with lists in the importer's sorted order.
const EXPORTABLE_YAML: &str = r#"
schema: kumosql/catalog/v1
domains:
  - name: commerce
    display_name: Commerce
    description: Storefront reporting.
    owner: analytics-team
    certification: Certification.Gold
glossary:
  - name: net_revenue
    description: Revenue net of refunds.
    domain: commerce
    owner: analytics-team
    synonyms: [net_sales, revenue]
    related_terms: [refund_rate]
  - name: refund_rate
    description: Share of refunded orders.
    domain: commerce
tables:
  - name: shop.customers
    display_name: Customers
    domain: commerce
    tier: verified
  - name: shop.orders
    display_name: Orders
    description: One row per order.
    domain: commerce
    owner: analytics-team
    tier: certified
    tags: [core, finance]
    glossary_terms: [net_revenue, refund_rate]
    certification: Certification.Silver
    extensions:
      grain: one row per order
      primary_key: [order_id]
metrics:
  - name: margin
    description: Revenue minus cost.
    domain: commerce
    expression: {code: SUM(revenue) - SUM(cost), language: SQL}
    extensions: {unit: usd}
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
    certification: Certification.Gold
dashboards:
  - name: commerce_overview
    display_name: Commerce Overview
    description: Executive dashboard.
    domain: commerce
    owner: analytics-team
    tables: [shop.customers, shop.orders]
    metrics: [margin, revenue]
    tags: [executive]
column_descriptions:
  - {table: shop.orders, column: address.city, description: Shipping city.}
  - {table: shop.orders, column: order_id, description: Order identifier.}
pipelines:
  - name: nightly_orders
    description: Rebuilds order marts.
    domain: commerce
    owner: data-eng
    schedule: daily at 02:00 UTC
    produces: [shop.orders]
data_products:
  - name: commerce_kpis
    description: Governed commerce KPIs.
    domain: commerce
    owners: [analytics-team, finance-team]
    certification: Certification.Gold
    tables: [shop.orders]
    metrics: [revenue]
    output_specs: [commerce_summary]
    tags: [kpi]
"#;

fn import_export(catalog: &SemanticCatalog, dir: &std::path::Path, file: &str) -> SemanticCatalog {
    let export = export_openmetadata(catalog).unwrap();
    let path = dir.join(file);
    fs::write(&path, export.to_json_pretty().unwrap()).unwrap();
    let import = import_openmetadata_paths(&[path]).unwrap();
    assert!(import.findings.is_empty(), "{:?}", import.findings);
    assert!(import.skipped.is_empty(), "{:?}", import.skipped);
    import.catalog
}

#[test]
fn export_then_import_reproduces_an_exportable_catalog() {
    let original = parse_catalog_yaml(EXPORTABLE_YAML).unwrap();
    assert!(original.validate().is_empty(), "{:?}", original.validate());
    let dir = tempfile::tempdir().unwrap();
    let imported = import_export(&original, dir.path(), "bundle.json");
    assert_eq!(
        serde_json::to_value(&imported).unwrap(),
        serde_json::to_value(&original).unwrap()
    );
}

#[test]
fn import_export_import_is_stable_for_openmetadata_documents() {
    let dir = tempfile::tempdir().unwrap();
    let values = vec![
        table_entity(),
        json!({"type": "glossaryTerm", "name": "Business.NetRevenue", "description": "Net revenue.", "displayName": "Net Revenue"}),
        json!({"type": "metric", "name": "margin", "description": "Margin.",
               "domains": [{"type": "domain", "name": "commerce"}],
               "certification": {"tagLabel": {"tagFQN": "Certification.Bronze"}},
               "metricExpression": {"language": "SQL", "code": "SUM(a) - SUM(b)"},
               "metricType": "SUM", "relatedMetrics": [{"type": "metric", "name": "revenue"}]}),
        json!({"type": "dataProduct", "name": "commerce_kpis",
               "domains": [{"type": "domain", "name": "commerce"}],
               "owners": [{"type": "user", "name": "owner-a"}, {"type": "team", "name": "team-b"}],
               "assets": [{"type": "table", "fullyQualifiedName": "warehouse.shop.sales.orders"},
                          {"type": "metric", "name": "margin"},
                          {"type": "dashboard", "name": "sales_board"}],
               "experts": [{"type": "user", "name": "expert-c"}]}),
        json!({"type": "pipeline", "name": "nightly_orders", "scheduleInterval": "0 2 * * *",
               "tasks": [{"name": "build"}]}),
        json!({"type": "dashboard", "name": "sales_board", "charts": [{"type": "chart", "name": "c1"}],
               "dataModels": [{"type": "dashboardDataModel", "fullyQualifiedName": "svc.model.sales"}]}),
        json!({"type": "dashboardDataModel", "name": "sales", "fullyQualifiedName": "svc.model.sales",
               "dataModelType": "LookMlView", "columns": [{"name": "margin", "dataType": "NUMERIC"}]}),
        json!({"entity": {"id": "dash", "type": "dashboard", "fullyQualifiedName": "sales_board"},
               "nodes": [{"id": "t1", "type": "table", "fullyQualifiedName": "warehouse.shop.sales.orders"}],
               "upstreamEdges": [{"fromEntity": "t1", "toEntity": "dash"}],
               "downstreamEdges": []}),
    ];
    let first = import_values(values);
    let catalog = first.catalog;
    let product = &catalog.data_products[0];
    assert_eq!(product.owners, vec!["owner-a", "team-b"]);
    assert_eq!(product.tables, vec!["warehouse.shop.sales.orders"]);
    assert_eq!(product.metrics, vec!["margin"]);
    assert_eq!(product.extensions["assets"][0]["name"], "sales_board");
    assert_eq!(catalog.pipelines[0].schedule.as_deref(), Some("0 2 * * *"));
    let dashboard = &catalog.dashboards[0];
    assert_eq!(dashboard.metrics, vec!["margin"]);
    assert_eq!(dashboard.tables, vec!["warehouse.shop.sales.orders"]);
    assert!(first
        .ignored_fields
        .iter()
        .any(|f| f.entity_type == "dashboardDataModel" && f.field == "dataModelType"));

    let second = import_export(&catalog, dir.path(), "second.json");
    assert_eq!(
        serde_json::to_value(&second).unwrap(),
        serde_json::to_value(&catalog).unwrap()
    );
    let third = import_export(&second, dir.path(), "third.json");
    assert_eq!(third, second);

    // the imported catalog is itself a valid kumosql/catalog/v1 document
    let text = serde_json::to_string(&second).unwrap();
    assert_eq!(parse_catalog_json(&text).unwrap(), second);
}

#[test]
fn a_metric_without_source_ref_or_expression_is_imported_and_reported() {
    let import = import_values(vec![json!({"type": "metric", "name": "unbound"})]);
    assert_eq!(import.catalog.metrics.len(), 1);
    assert_eq!(import.findings.len(), 1);
    assert_eq!(import.findings[0].entity_name, "unbound");
    // the document still reads back as a catalog
    let text = serde_json::to_string(&import.catalog).unwrap();
    assert_eq!(parse_catalog_json(&text).unwrap(), import.catalog);
}

#[test]
fn a_dashboard_reads_the_tables_of_its_data_models() {
    let node = |id: &str, kind: &str| json!({"id": id, "type": kind, "name": id, "fullyQualifiedName": id});
    let import = import_values(vec![
        json!({"id": "board", "name": "board", "fullyQualifiedName": "board", "charts": []}),
        json!({
            "entity": node("board", "dashboard"),
            "nodes": [
                node("wh.p.s.orders", "table"),
                node("wh.p.s.items", "table"),
                node("model", "dashboardDataModel"),
            ],
            "upstreamEdges": [
                {"fromEntity": "wh.p.s.orders", "toEntity": "model"},
                {"fromEntity": "model", "toEntity": "board"},
                {"fromEntity": "wh.p.s.items", "toEntity": "board"},
            ],
            "downstreamEdges": [],
        }),
    ]);
    let text = format!("{import:?}");
    assert!(
        text.contains("s.orders") && text.contains("s.items"),
        "{text}"
    );
}

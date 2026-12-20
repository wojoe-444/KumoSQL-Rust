//! Lossless, deterministic OpenMetadata JSON exporter for [`SemanticCatalog`].
//!
//! Emits wire-compatible OpenMetadata entity JSON objects (`domains`, `glossary_terms`, `metrics`,
//! `tables`, `dashboards`, `data_models`, and `lineage`). Entity IDs are deterministic RFC 4122
//! version-5-formatted UUIDs derived via SHA-256 from `(entity_type, fully_qualified_name)`, with
//! no randomness and no wall-clock timestamps.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::asset_index::openmetadata::OpenMetadataRecords;
use crate::semantic_catalog::{
    CatalogDashboard, CatalogDomain, CatalogError, CatalogMetric, CatalogTable, GlossaryTerm,
    SemanticCatalog,
};

/// Wire-valid OpenMetadata JSON bundle exported from a validated [`SemanticCatalog`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenMetadataExport {
    pub domains: Vec<Value>,
    pub glossary_terms: Vec<Value>,
    pub metrics: Vec<Value>,
    pub tables: Vec<Value>,
    pub dashboards: Vec<Value>,
    pub data_models: Vec<Value>,
    pub lineage: Vec<Value>,
}

impl OpenMetadataExport {
    /// Extract the subset consumed by
    /// [`crate::asset_index::openmetadata::import_openmetadata`].
    pub fn to_records(&self) -> OpenMetadataRecords {
        OpenMetadataRecords {
            dashboards: self.dashboards.clone(),
            data_models: self.data_models.clone(),
            pipelines: Vec::new(),
            lineage: self.lineage.clone(),
        }
    }

    /// Serialize this export as compact, deterministic JSON.
    pub fn to_json(&self) -> Result<String, CatalogError> {
        serde_json::to_string(self).map_err(|err| CatalogError::Parse {
            format: "JSON",
            message: err.to_string(),
        })
    }

    /// Serialize this export as pretty-printed, deterministic JSON.
    pub fn to_json_pretty(&self) -> Result<String, CatalogError> {
        serde_json::to_string_pretty(self).map_err(|err| CatalogError::Parse {
            format: "JSON",
            message: err.to_string(),
        })
    }
}

/// Generate a deterministic UUID derived from `entity_type` and canonical `fqn`.
///
/// The output uses the standard `8-4-4-4-12` lowercase hex layout with RFC 4122 version 5 and
/// variant 1 bits set.
pub fn deterministic_entity_id(entity_type: &str, fqn: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(entity_type.as_bytes());
    hasher.update(b"\0");
    hasher.update(fqn.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{}-{}-{}-{}-{}",
        hex::encode(&bytes[0..4]),
        hex::encode(&bytes[4..6]),
        hex::encode(&bytes[6..8]),
        hex::encode(&bytes[8..10]),
        hex::encode(&bytes[10..16]),
    )
}

/// Validate `catalog` and export it as a deterministic [`OpenMetadataExport`] bundle.
pub fn export_openmetadata(catalog: &SemanticCatalog) -> Result<OpenMetadataExport, CatalogError> {
    let findings = catalog.validate();
    if !findings.is_empty() {
        return Err(CatalogError::Validation(findings));
    }

    let metrics_by_name: BTreeMap<&str, &CatalogMetric> = catalog
        .metrics
        .iter()
        .map(|metric| (metric.name.as_str(), metric))
        .collect();
    let tables_by_name: BTreeMap<&str, &CatalogTable> = catalog
        .tables
        .iter()
        .map(|table| (table.name.as_str(), table))
        .collect();

    let mut domains: Vec<&CatalogDomain> = catalog.domains.iter().collect();
    domains.sort_by(|a, b| a.name.cmp(&b.name));

    let mut glossary_terms: Vec<&GlossaryTerm> = catalog.glossary.iter().collect();
    glossary_terms.sort_by(|a, b| a.name.cmp(&b.name));

    let mut metrics: Vec<&CatalogMetric> = catalog.metrics.iter().collect();
    metrics.sort_by(|a, b| a.name.cmp(&b.name));

    let mut tables: Vec<&CatalogTable> = catalog.tables.iter().collect();
    tables.sort_by(|a, b| a.name.cmp(&b.name));

    let mut dashboards: Vec<&CatalogDashboard> = catalog.dashboards.iter().collect();
    dashboards.sort_by(|a, b| a.name.cmp(&b.name));

    let exported_domains = domains.into_iter().map(export_domain).collect();
    let exported_glossary = glossary_terms
        .into_iter()
        .map(export_glossary_term)
        .collect();
    let exported_metrics = metrics.into_iter().map(export_metric).collect();
    let exported_tables = tables.into_iter().map(export_table).collect();

    let mut exported_dashboards = Vec::with_capacity(dashboards.len());
    let mut exported_data_models = Vec::new();
    let mut lineage_entries: Vec<((&str, String), Value)> = Vec::new();
    let mut table_downstream: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for dashboard in dashboards {
        let model_ref = if dashboard.metrics.is_empty() {
            None
        } else {
            let model_fqn = format!("{}.data_model", dashboard.name);
            let model_value = export_data_model(dashboard, &model_fqn, &metrics_by_name);
            let model_id = deterministic_entity_id("dashboardDataModel", &model_fqn);
            let model_ref = entity_ref(
                &model_id,
                "dashboardDataModel",
                &leaf_name(&model_fqn),
                dashboard
                    .display_name
                    .as_deref()
                    .map(|dn| format!("{dn} model"))
                    .as_deref(),
                &model_fqn,
            );
            exported_data_models.push(model_value);
            Some(model_ref)
        };

        exported_dashboards.push(export_dashboard(dashboard, model_ref.as_ref()));

        let dash_tables: BTreeSet<&str> = dashboard.tables.iter().map(String::as_str).collect();
        if !dash_tables.is_empty() {
            let dash_id = deterministic_entity_id("dashboard", &dashboard.name);
            let mut nodes = Vec::with_capacity(dash_tables.len());
            let mut upstream_edges = Vec::with_capacity(dash_tables.len());
            for table_name in &dash_tables {
                let table_id = deterministic_entity_id("table", table_name);
                let display_name = tables_by_name
                    .get(table_name)
                    .and_then(|table| table.display_name.as_deref());
                nodes.push(entity_ref(
                    &table_id,
                    "table",
                    &leaf_name(table_name),
                    display_name,
                    table_name,
                ));
                upstream_edges.push(json!({
                    "fromEntity": table_id,
                    "toEntity": dash_id,
                }));
                table_downstream
                    .entry((*table_name).to_string())
                    .or_default()
                    .insert(dashboard.name.clone());
            }
            lineage_entries.push((
                ("dashboard", dashboard.name.clone()),
                json!({
                    "entity": entity_ref(
                        &dash_id,
                        "dashboard",
                        &leaf_name(&dashboard.name),
                        dashboard.display_name.as_deref(),
                        &dashboard.name,
                    ),
                    "nodes": nodes,
                    "upstreamEdges": upstream_edges,
                    "downstreamEdges": [],
                }),
            ));
        }
    }

    let dashboards_by_name: BTreeMap<&str, &CatalogDashboard> = catalog
        .dashboards
        .iter()
        .map(|dashboard| (dashboard.name.as_str(), dashboard))
        .collect();

    for (table_name, dashboard_names) in table_downstream {
        let table_id = deterministic_entity_id("table", &table_name);
        let display_name = tables_by_name
            .get(table_name.as_str())
            .and_then(|table| table.display_name.as_deref());
        let mut nodes = Vec::with_capacity(dashboard_names.len());
        let mut downstream_edges = Vec::with_capacity(dashboard_names.len());
        for dash_name in dashboard_names {
            let dash_id = deterministic_entity_id("dashboard", &dash_name);
            let dash_display = dashboards_by_name
                .get(dash_name.as_str())
                .and_then(|dashboard| dashboard.display_name.as_deref());
            nodes.push(entity_ref(
                &dash_id,
                "dashboard",
                &leaf_name(&dash_name),
                dash_display,
                &dash_name,
            ));
            downstream_edges.push(json!({
                "fromEntity": table_id,
                "toEntity": dash_id,
            }));
        }
        lineage_entries.push((
            ("table", table_name.clone()),
            json!({
                "entity": entity_ref(
                    &table_id,
                    "table",
                    &leaf_name(&table_name),
                    display_name,
                    &table_name,
                ),
                "nodes": nodes,
                "upstreamEdges": [],
                "downstreamEdges": downstream_edges,
            }),
        ));
    }

    lineage_entries.sort_by(|(a, _), (b, _)| a.cmp(b));
    let lineage = lineage_entries
        .into_iter()
        .map(|(_, value)| value)
        .collect();

    exported_data_models.sort_by(|a, b| {
        let a_fqn = a
            .get("fullyQualifiedName")
            .and_then(Value::as_str)
            .unwrap_or("");
        let b_fqn = b
            .get("fullyQualifiedName")
            .and_then(Value::as_str)
            .unwrap_or("");
        a_fqn.cmp(b_fqn)
    });

    Ok(OpenMetadataExport {
        domains: exported_domains,
        glossary_terms: exported_glossary,
        metrics: exported_metrics,
        tables: exported_tables,
        dashboards: exported_dashboards,
        data_models: exported_data_models,
        lineage,
    })
}

fn export_domain(domain: &CatalogDomain) -> Value {
    let mut obj = base_entity(
        "domain",
        &domain.name,
        domain.display_name.as_deref(),
        domain.description.as_deref(),
        domain.owner.as_deref(),
        None,
    );
    obj.insert("deleted".into(), Value::Bool(false));
    Value::Object(obj)
}

fn export_glossary_term(term: &GlossaryTerm) -> Value {
    let mut obj = base_entity(
        "glossaryTerm",
        &term.name,
        None,
        Some(&term.description),
        term.owner.as_deref(),
        term.domain.as_deref(),
    );
    if !term.synonyms.is_empty() {
        obj.insert("synonyms".into(), json!(sorted_unique(&term.synonyms)));
    }
    if !term.related_terms.is_empty() {
        let related: Vec<Value> = sorted_unique(&term.related_terms)
            .into_iter()
            .map(|name| {
                entity_ref(
                    &deterministic_entity_id("glossaryTerm", name),
                    "glossaryTerm",
                    &leaf_name(name),
                    None,
                    name,
                )
            })
            .collect();
        obj.insert("relatedTerms".into(), Value::Array(related));
    }
    obj.insert("deleted".into(), Value::Bool(false));
    Value::Object(obj)
}

fn export_metric(metric: &CatalogMetric) -> Value {
    let mut obj = base_entity(
        "metric",
        &metric.name,
        metric.display_name.as_deref(),
        metric.description.as_deref(),
        metric.owner.as_deref(),
        metric.domain.as_deref(),
    );
    let tags = build_tags(&metric.tags, &[]);
    if !tags.is_empty() {
        obj.insert("tags".into(), Value::Array(tags));
    }
    let mut ext = Map::new();
    ext.insert("sourceRef".into(), Value::String(metric.source_ref.clone()));
    if let Some(tier) = metric.tier {
        ext.insert("tier".into(), Value::String(tier.as_str().into()));
    }
    if let Some(group) = &metric.group {
        ext.insert("group".into(), Value::String(group.clone()));
    }
    if !metric.synonyms.is_empty() {
        ext.insert("synonyms".into(), json!(sorted_unique(&metric.synonyms)));
    }
    obj.insert("extension".into(), Value::Object(ext));
    obj.insert("deleted".into(), Value::Bool(false));
    Value::Object(obj)
}

fn export_table(table: &CatalogTable) -> Value {
    let mut obj = base_entity(
        "table",
        &table.name,
        table.display_name.as_deref(),
        table.description.as_deref(),
        table.owner.as_deref(),
        table.domain.as_deref(),
    );
    let tags = build_tags(&table.tags, &table.glossary_terms);
    if !tags.is_empty() {
        obj.insert("tags".into(), Value::Array(tags));
    }
    if let Some(tier) = table.tier {
        obj.insert("extension".into(), json!({ "tier": tier.as_str() }));
    }
    obj.insert("deleted".into(), Value::Bool(false));
    Value::Object(obj)
}

fn export_dashboard(dashboard: &CatalogDashboard, model_ref: Option<&Value>) -> Value {
    let mut obj = base_entity(
        "dashboard",
        &dashboard.name,
        dashboard.display_name.as_deref(),
        dashboard.description.as_deref(),
        dashboard.owner.as_deref(),
        dashboard.domain.as_deref(),
    );
    let tags = build_tags(&dashboard.tags, &[]);
    if !tags.is_empty() {
        obj.insert("tags".into(), Value::Array(tags));
    }
    if let Some(model_ref) = model_ref {
        obj.insert("dataModels".into(), Value::Array(vec![model_ref.clone()]));
    }
    obj.insert("deleted".into(), Value::Bool(false));
    Value::Object(obj)
}

fn export_data_model(
    dashboard: &CatalogDashboard,
    model_fqn: &str,
    metrics_by_name: &BTreeMap<&str, &CatalogMetric>,
) -> Value {
    let display_name = dashboard
        .display_name
        .as_deref()
        .map(|dn| format!("{dn} model"));
    let mut obj = base_entity(
        "dashboardDataModel",
        model_fqn,
        display_name.as_deref(),
        dashboard.description.as_deref(),
        dashboard.owner.as_deref(),
        dashboard.domain.as_deref(),
    );
    let tags = build_tags(&dashboard.tags, &[]);
    if !tags.is_empty() {
        obj.insert("tags".into(), Value::Array(tags));
    }
    let columns: Vec<Value> = sorted_unique(&dashboard.metrics)
        .into_iter()
        .map(|metric_name| {
            let mut col = Map::new();
            col.insert("name".into(), Value::String(metric_name.into()));
            if let Some(metric) = metrics_by_name.get(metric_name) {
                if let Some(dn) = &metric.display_name {
                    col.insert("displayName".into(), Value::String(dn.clone()));
                }
                if let Some(desc) = &metric.description {
                    col.insert("description".into(), Value::String(desc.clone()));
                }
                let col_tags = build_tags(&metric.tags, &[]);
                if !col_tags.is_empty() {
                    col.insert("tags".into(), Value::Array(col_tags));
                }
            }
            Value::Object(col)
        })
        .collect();
    obj.insert("columns".into(), Value::Array(columns));
    obj.insert("deleted".into(), Value::Bool(false));
    Value::Object(obj)
}

fn base_entity(
    entity_type: &str,
    fqn: &str,
    display_name: Option<&str>,
    description: Option<&str>,
    owner: Option<&str>,
    domain: Option<&str>,
) -> Map<String, Value> {
    let mut obj = Map::new();
    obj.insert(
        "id".into(),
        Value::String(deterministic_entity_id(entity_type, fqn)),
    );
    obj.insert("type".into(), Value::String(entity_type.into()));
    obj.insert("name".into(), Value::String(leaf_name(fqn)));
    if let Some(display_name) = display_name {
        obj.insert("displayName".into(), Value::String(display_name.into()));
    }
    obj.insert("fullyQualifiedName".into(), Value::String(fqn.into()));
    if let Some(description) = description {
        obj.insert("description".into(), Value::String(description.into()));
    }
    if let Some(owner) = owner {
        obj.insert(
            "owners".into(),
            Value::Array(vec![entity_ref(
                &deterministic_entity_id("team", owner),
                "team",
                owner,
                None,
                owner,
            )]),
        );
    }
    if let Some(domain) = domain {
        obj.insert(
            "domain".into(),
            entity_ref(
                &deterministic_entity_id("domain", domain),
                "domain",
                domain,
                None,
                domain,
            ),
        );
    }
    obj
}

fn entity_ref(
    id: &str,
    entity_type: &str,
    name: &str,
    display_name: Option<&str>,
    fqn: &str,
) -> Value {
    let mut obj = Map::new();
    obj.insert("id".into(), Value::String(id.into()));
    obj.insert("type".into(), Value::String(entity_type.into()));
    obj.insert("name".into(), Value::String(name.into()));
    if let Some(display_name) = display_name {
        obj.insert("displayName".into(), Value::String(display_name.into()));
    }
    obj.insert("fullyQualifiedName".into(), Value::String(fqn.into()));
    Value::Object(obj)
}

fn build_tags(classification_tags: &[String], glossary_terms: &[String]) -> Vec<Value> {
    let mut out = Vec::new();
    for tag in sorted_unique(classification_tags) {
        out.push(json!({
            "tagFQN": tag,
            "source": "Classification",
            "labelType": "Manual",
            "state": "Confirmed",
        }));
    }
    for term in sorted_unique(glossary_terms) {
        out.push(json!({
            "tagFQN": term,
            "source": "Glossary",
            "labelType": "Manual",
            "state": "Confirmed",
        }));
    }
    out
}

fn sorted_unique(items: &[String]) -> Vec<&str> {
    let set: BTreeSet<&str> = items.iter().map(String::as_str).collect();
    set.into_iter().collect()
}

fn leaf_name(fqn: &str) -> String {
    fqn.rsplit('.').next().unwrap_or(fqn).to_string()
}

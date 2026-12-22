//! Thin, reference-only semantic catalog (`kumosql/catalog/v1`).
//!
//! Governance metadata lives here as YAML or JSON: domains, ownership, certification tiers,
//! glossary concepts, table tags, and lightweight dashboard references, plus optional column and
//! measure descriptions, metric groups, pipelines, data products, and `extensions` (arbitrary
//! values kept verbatim). Query logic stays in `.malloy` and `.sqlx` files. The only code text the
//! schema carries is a metric's optional [`MetricExpression`], recorded from an external catalog as
//! opaque reference text: KumoSQL never parses or runs it.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

/// Arbitrary values carried verbatim through load, merge, and serialization. Never interpreted
/// as SQL, Malloy, or any other code.
pub type Extensions = BTreeMap<String, Value>;

/// The `schema` discriminator value for every v1 semantic catalog document.
pub const SEMANTIC_CATALOG_SCHEMA: &str = "kumosql/catalog/v1";

/// Certification or lifecycle tier for a metric or table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogTier {
    Certified,
    Verified,
    Draft,
    Deprecated,
}

impl CatalogTier {
    /// Lowercase wire name for this tier.
    pub const fn as_str(self) -> &'static str {
        match self {
            CatalogTier::Certified => "certified",
            CatalogTier::Verified => "verified",
            CatalogTier::Draft => "draft",
            CatalogTier::Deprecated => "deprecated",
        }
    }
}

impl fmt::Display for CatalogTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Top-level `kumosql/catalog/v1` governance document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SemanticCatalog {
    pub schema: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub domains: Vec<CatalogDomain>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metrics: Vec<CatalogMetric>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tables: Vec<CatalogTable>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub glossary: Vec<GlossaryTerm>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dashboards: Vec<CatalogDashboard>,
    /// Column descriptions, one entry per `(table, column)`; an entry without `table` describes
    /// the column wherever it appears.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub column_descriptions: Vec<ColumnDescription>,
    /// Descriptions of Malloy measures (or model columns) by `<source>.<measure>` reference.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub measure_descriptions: Vec<MeasureDescription>,
    /// Named groups of governed metrics.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metric_groups: Vec<CatalogMetricGroup>,
    /// Named pipelines and the models or tables they produce.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pipelines: Vec<CatalogPipeline>,
    /// Data products: owned bundles of tables, metrics, and output specs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub data_products: Vec<CatalogDataProduct>,
    /// Catalog-wide passthrough values, kept verbatim and never interpreted.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extensions: Extensions,
}

impl Default for SemanticCatalog {
    fn default() -> Self {
        Self::new()
    }
}

impl SemanticCatalog {
    /// Construct an empty `kumosql/catalog/v1` catalog.
    pub fn new() -> Self {
        Self {
            schema: SEMANTIC_CATALOG_SCHEMA.to_string(),
            domains: Vec::new(),
            metrics: Vec::new(),
            tables: Vec::new(),
            glossary: Vec::new(),
            dashboards: Vec::new(),
            column_descriptions: Vec::new(),
            measure_descriptions: Vec::new(),
            metric_groups: Vec::new(),
            pipelines: Vec::new(),
            data_products: Vec::new(),
            extensions: Extensions::new(),
        }
    }

    /// Append entries from another `kumosql/catalog/v1` document.
    ///
    /// Cross-file duplicates and dangling references are checked by [`Self::validate`] after all
    /// fragments have been merged. A catalog-wide `extensions` key present in both documents with
    /// different values is a [`CatalogFindingKind::ConflictingExtension`] error; the same value
    /// twice is kept once.
    pub fn merge(&mut self, other: SemanticCatalog) -> Result<(), CatalogError> {
        check_schema(&other.schema)?;
        let conflicts: Vec<CatalogFinding> = other
            .extensions
            .iter()
            .filter(|(key, value)| self.extensions.get(*key).is_some_and(|v| v != *value))
            .map(|(key, _)| CatalogFinding {
                kind: CatalogFindingKind::ConflictingExtension,
                entity_kind: "catalog".into(),
                entity_name: String::new(),
                reference: Some(key.clone()),
                message: format!("catalog extension '{key}' has different values in two files"),
            })
            .collect();
        if !conflicts.is_empty() {
            return Err(CatalogError::Validation(conflicts));
        }
        self.domains.extend(other.domains);
        self.metrics.extend(other.metrics);
        self.tables.extend(other.tables);
        self.glossary.extend(other.glossary);
        self.dashboards.extend(other.dashboards);
        self.column_descriptions.extend(other.column_descriptions);
        self.measure_descriptions.extend(other.measure_descriptions);
        self.metric_groups.extend(other.metric_groups);
        self.pipelines.extend(other.pipelines);
        self.data_products.extend(other.data_products);
        self.extensions.extend(other.extensions);
        Ok(())
    }

    /// The description of the measure `source_ref` from `measure_descriptions`, if any.
    pub fn measure_description(&self, source_ref: &str) -> Option<&str> {
        self.measure_descriptions
            .iter()
            .find(|m| m.source_ref == source_ref)
            .map(|m| m.description.as_str())
    }

    /// A metric's own description, else the description of its `source_ref` measure.
    pub fn metric_description<'a>(&'a self, metric: &'a CatalogMetric) -> Option<&'a str> {
        metric
            .description
            .as_deref()
            .or_else(|| self.measure_description(&metric.source_ref))
    }

    /// Column descriptions that name `table` exactly, in catalog order.
    pub fn table_column_descriptions<'a>(
        &'a self,
        table: &'a str,
    ) -> impl Iterator<Item = &'a ColumnDescription> + 'a {
        self.column_descriptions
            .iter()
            .filter(move |c| c.table.as_deref() == Some(table))
    }

    /// Validate schema identity, required names, uniqueness, `source_ref` format, and internal
    /// domain and glossary references.
    ///
    /// Returns an empty vector when the catalog is valid.
    pub fn validate(&self) -> Vec<CatalogFinding> {
        let mut findings = Vec::new();

        if self.schema != SEMANTIC_CATALOG_SCHEMA {
            findings.push(CatalogFinding {
                kind: CatalogFindingKind::InvalidSchema,
                entity_kind: "catalog".into(),
                entity_name: String::new(),
                reference: None,
                message: format!("expected schema {SEMANTIC_CATALOG_SCHEMA}"),
            });
        }

        let mut domain_names = BTreeSet::new();
        for domain in &self.domains {
            if is_blank(&domain.name) {
                findings.push(empty_name("domain"));
            } else if !domain_names.insert(domain.name.as_str()) {
                findings.push(duplicate(
                    CatalogFindingKind::DuplicateDomain,
                    "domain",
                    &domain.name,
                ));
            }
        }

        let mut glossary_names = BTreeSet::new();
        for term in &self.glossary {
            if is_blank(&term.name) {
                findings.push(empty_name("glossary_term"));
            } else if !glossary_names.insert(term.name.as_str()) {
                findings.push(duplicate(
                    CatalogFindingKind::DuplicateGlossaryTerm,
                    "glossary_term",
                    &term.name,
                ));
            }
        }

        let mut metric_names = BTreeSet::new();
        for metric in &self.metrics {
            if is_blank(&metric.name) {
                findings.push(empty_name("metric"));
            } else if !metric_names.insert(metric.name.as_str()) {
                findings.push(duplicate(
                    CatalogFindingKind::DuplicateMetric,
                    "metric",
                    &metric.name,
                ));
            }
            // A metric recorded with an expression from an external catalog may have no source_ref.
            let expression_only = metric.source_ref.is_empty() && metric.expression.is_some();
            if !expression_only && !is_valid_source_ref(&metric.source_ref) {
                findings.push(CatalogFinding {
                    kind: CatalogFindingKind::InvalidSourceRef,
                    entity_kind: "metric".into(),
                    entity_name: metric.name.clone(),
                    reference: Some(metric.source_ref.clone()),
                    message: format!(
                        "metric '{}' source_ref must be a dotted reference like '<source>.<measure>'",
                        metric.name
                    ),
                });
            }
            check_domain(
                &mut findings,
                &domain_names,
                "metric",
                &metric.name,
                metric.domain.as_deref(),
            );
        }

        let mut table_names = BTreeSet::new();
        for table in &self.tables {
            if is_blank(&table.name) {
                findings.push(empty_name("table"));
            } else if !table_names.insert(table.name.as_str()) {
                findings.push(duplicate(
                    CatalogFindingKind::DuplicateTable,
                    "table",
                    &table.name,
                ));
            }
            check_domain(
                &mut findings,
                &domain_names,
                "table",
                &table.name,
                table.domain.as_deref(),
            );
            for term in &table.glossary_terms {
                if !glossary_names.contains(term.as_str()) {
                    findings.push(CatalogFinding {
                        kind: CatalogFindingKind::DanglingGlossaryTerm,
                        entity_kind: "table".into(),
                        entity_name: table.name.clone(),
                        reference: Some(term.clone()),
                        message: format!(
                            "table '{}' references unknown glossary term '{term}'",
                            table.name
                        ),
                    });
                }
            }
        }

        for term in &self.glossary {
            check_domain(
                &mut findings,
                &domain_names,
                "glossary_term",
                &term.name,
                term.domain.as_deref(),
            );
            for related in &term.related_terms {
                if !glossary_names.contains(related.as_str()) {
                    findings.push(CatalogFinding {
                        kind: CatalogFindingKind::DanglingRelatedTerm,
                        entity_kind: "glossary_term".into(),
                        entity_name: term.name.clone(),
                        reference: Some(related.clone()),
                        message: format!(
                            "glossary term '{}' references unknown related term '{related}'",
                            term.name
                        ),
                    });
                }
            }
        }

        let mut dashboard_names = BTreeSet::new();
        for dashboard in &self.dashboards {
            if is_blank(&dashboard.name) {
                findings.push(empty_name("dashboard"));
            } else if !dashboard_names.insert(dashboard.name.as_str()) {
                findings.push(duplicate(
                    CatalogFindingKind::DuplicateDashboard,
                    "dashboard",
                    &dashboard.name,
                ));
            }
            check_domain(
                &mut findings,
                &domain_names,
                "dashboard",
                &dashboard.name,
                dashboard.domain.as_deref(),
            );
        }

        self.validate_enrichment(&mut findings, &domain_names, &metric_names);

        findings
    }

    /// Checks of the optional descriptions, metric groups, pipelines, and data products.
    fn validate_enrichment(
        &self,
        findings: &mut Vec<CatalogFinding>,
        domain_names: &BTreeSet<&str>,
        metric_names: &BTreeSet<&str>,
    ) {
        let mut columns = BTreeSet::new();
        for entry in &self.column_descriptions {
            if is_blank(&entry.column) || entry.table.as_deref().is_some_and(is_blank) {
                findings.push(empty_name("column_description"));
            } else if !columns.insert((entry.table.as_deref(), entry.column.as_str())) {
                findings.push(duplicate(
                    CatalogFindingKind::DuplicateColumnDescription,
                    "column_description",
                    &entry.label(),
                ));
            }
        }

        let mut measures = BTreeSet::new();
        for entry in &self.measure_descriptions {
            if !is_valid_source_ref(&entry.source_ref) {
                findings.push(CatalogFinding {
                    kind: CatalogFindingKind::InvalidSourceRef,
                    entity_kind: "measure_description".into(),
                    entity_name: entry.source_ref.clone(),
                    reference: Some(entry.source_ref.clone()),
                    message: format!(
                        "measure description '{}' must use a dotted reference like '<source>.<measure>'",
                        entry.source_ref
                    ),
                });
            } else if !measures.insert(entry.source_ref.as_str()) {
                findings.push(duplicate(
                    CatalogFindingKind::DuplicateMeasureDescription,
                    "measure_description",
                    &entry.source_ref,
                ));
            }
        }

        let mut group_names = BTreeSet::new();
        for group in &self.metric_groups {
            if is_blank(&group.name) {
                findings.push(empty_name("metric_group"));
            } else if !group_names.insert(group.name.as_str()) {
                findings.push(duplicate(
                    CatalogFindingKind::DuplicateMetricGroup,
                    "metric_group",
                    &group.name,
                ));
            }
            check_domain(
                findings,
                domain_names,
                "metric_group",
                &group.name,
                group.domain.as_deref(),
            );
            for metric in &group.metrics {
                if !metric_names.contains(metric.as_str()) {
                    findings.push(CatalogFinding {
                        kind: CatalogFindingKind::DanglingMetric,
                        entity_kind: "metric_group".into(),
                        entity_name: group.name.clone(),
                        reference: Some(metric.clone()),
                        message: format!(
                            "metric group '{}' references unknown metric '{metric}'",
                            group.name
                        ),
                    });
                }
            }
        }

        let mut pipeline_names = BTreeSet::new();
        for pipeline in &self.pipelines {
            if is_blank(&pipeline.name) {
                findings.push(empty_name("pipeline"));
            } else if !pipeline_names.insert(pipeline.name.as_str()) {
                findings.push(duplicate(
                    CatalogFindingKind::DuplicatePipeline,
                    "pipeline",
                    &pipeline.name,
                ));
            }
            check_domain(
                findings,
                domain_names,
                "pipeline",
                &pipeline.name,
                pipeline.domain.as_deref(),
            );
        }

        let mut product_names = BTreeSet::new();
        for product in &self.data_products {
            if is_blank(&product.name) {
                findings.push(empty_name("data_product"));
            } else if !product_names.insert(product.name.as_str()) {
                findings.push(duplicate(
                    CatalogFindingKind::DuplicateDataProduct,
                    "data_product",
                    &product.name,
                ));
            }
            check_domain(
                findings,
                domain_names,
                "data_product",
                &product.name,
                product.domain.as_deref(),
            );
        }
    }

    /// Run [`Self::validate`] and cross-check `metrics[].source_ref` and `tables[].name` against
    /// caller-supplied sets of known Malloy `source.measure` references and project table names.
    pub fn check_against_sources(
        &self,
        known_source_refs: &BTreeSet<String>,
        known_tables: &BTreeSet<String>,
    ) -> Vec<CatalogFinding> {
        let mut findings = self.validate();

        for metric in &self.metrics {
            if is_valid_source_ref(&metric.source_ref)
                && !known_source_refs.contains(metric.source_ref.as_str())
            {
                findings.push(CatalogFinding {
                    kind: CatalogFindingKind::MissingSourceRef,
                    entity_kind: "metric".into(),
                    entity_name: metric.name.clone(),
                    reference: Some(metric.source_ref.clone()),
                    message: format!(
                        "metric '{}' references unknown source_ref '{}'",
                        metric.name, metric.source_ref
                    ),
                });
            }
        }

        for entry in &self.measure_descriptions {
            if is_valid_source_ref(&entry.source_ref)
                && !known_source_refs.contains(entry.source_ref.as_str())
            {
                findings.push(CatalogFinding {
                    kind: CatalogFindingKind::MissingSourceRef,
                    entity_kind: "measure_description".into(),
                    entity_name: entry.source_ref.clone(),
                    reference: Some(entry.source_ref.clone()),
                    message: format!(
                        "measure description references unknown source_ref '{}'",
                        entry.source_ref
                    ),
                });
            }
        }

        for table in &self.tables {
            if !is_blank(&table.name) && !known_tables.contains(table.name.as_str()) {
                findings.push(CatalogFinding {
                    kind: CatalogFindingKind::MissingTable,
                    entity_kind: "table".into(),
                    entity_name: table.name.clone(),
                    reference: Some(table.name.clone()),
                    message: format!(
                        "table '{}' was not found in known project tables",
                        table.name
                    ),
                });
            }
        }

        findings
    }
}

/// Governance domain grouping tables, metrics, glossary terms, and dashboards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogDomain {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Certification tag (for example `Certification.Gold`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certification: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extensions: Extensions,
}

/// Reference-only governance entry for a metric defined in `.malloy` or `.sqlx`.
///
/// `source_ref` is required in a document unless the metric carries an `expression`; a metric
/// with an expression and no `source_ref` has an empty [`CatalogMetric::source_ref`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "CatalogMetricDocument", into = "CatalogMetricDocument")]
pub struct CatalogMetric {
    pub name: String,
    pub display_name: Option<String>,
    pub description: Option<String>,
    pub domain: Option<String>,
    pub owner: Option<String>,
    pub tier: Option<CatalogTier>,
    pub group: Option<String>,
    /// Logical reference to `<source>.<measure>` or `<model>.<column>`; empty only for a metric
    /// that carries an [`expression`](Self::expression) instead.
    pub source_ref: String,
    pub tags: Vec<String>,
    pub synonyms: Vec<String>,
    /// Certification tag (for example `Certification.Gold`).
    pub certification: Option<String>,
    /// Expression text recorded from an external catalog; never parsed or run.
    pub expression: Option<MetricExpression>,
    pub extensions: Extensions,
}

/// The document form of [`CatalogMetric`]: `source_ref` may be absent only beside an
/// `expression`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogMetricDocument {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tier: Option<CatalogTier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    synonyms: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    certification: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expression: Option<MetricExpression>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    extensions: Extensions,
}

impl TryFrom<CatalogMetricDocument> for CatalogMetric {
    type Error = String;

    fn try_from(doc: CatalogMetricDocument) -> Result<Self, Self::Error> {
        if doc.source_ref.is_none() && doc.expression.is_none() {
            return Err("missing field `source_ref`".into());
        }
        Ok(CatalogMetric {
            name: doc.name,
            display_name: doc.display_name,
            description: doc.description,
            domain: doc.domain,
            owner: doc.owner,
            tier: doc.tier,
            group: doc.group,
            source_ref: doc.source_ref.unwrap_or_default(),
            tags: doc.tags,
            synonyms: doc.synonyms,
            certification: doc.certification,
            expression: doc.expression,
            extensions: doc.extensions,
        })
    }
}

impl From<CatalogMetric> for CatalogMetricDocument {
    fn from(metric: CatalogMetric) -> Self {
        // An expression-only metric is written without `source_ref`; any other keeps it, even
        // when empty, so the document reads back the same.
        let source_ref = if metric.source_ref.is_empty() && metric.expression.is_some() {
            None
        } else {
            Some(metric.source_ref)
        };
        CatalogMetricDocument {
            name: metric.name,
            display_name: metric.display_name,
            description: metric.description,
            domain: metric.domain,
            owner: metric.owner,
            tier: metric.tier,
            group: metric.group,
            source_ref,
            tags: metric.tags,
            synonyms: metric.synonyms,
            certification: metric.certification,
            expression: metric.expression,
            extensions: metric.extensions,
        }
    }
}

/// A metric's expression as opaque reference text, with its language when known (for example
/// `SQL`). KumoSQL records it and exports it; it never parses or runs it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricExpression {
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
}

/// Governance metadata for a canonical table or model key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogTable {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<CatalogTier>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub glossary_terms: Vec<String>,
    /// Certification tag (for example `Certification.Gold`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certification: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extensions: Extensions,
}

/// Conformed cross-table business concept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlossaryTerm {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub synonyms: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related_terms: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extensions: Extensions,
}

/// Lightweight BI dashboard reference linking tables and governed metrics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogDashboard {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tables: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metrics: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extensions: Extensions,
}

/// Description of one column. `table` names the table or model key; without it the description
/// applies to a column of that name in any table. `column` may be a dotted path to a nested field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ColumnDescription {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
    pub column: String,
    pub description: String,
}

impl ColumnDescription {
    /// `table.column`, or `column` alone for a description without a table.
    pub fn label(&self) -> String {
        match &self.table {
            Some(table) => format!("{table}.{}", self.column),
            None => self.column.clone(),
        }
    }
}

/// Description of a Malloy measure (or model column) by its `<source>.<measure>` reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasureDescription {
    pub source_ref: String,
    pub description: String,
}

/// A named group of governed metrics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogMetricGroup {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Names of `metrics[]` entries in this group.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metrics: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extensions: Extensions,
}

/// A named pipeline and the models or tables it produces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogPipeline {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// When the pipeline runs, in words or as a cron expression (descriptive only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,
    /// Models or tables the pipeline produces.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub produces: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extensions: Extensions,
}

/// A data product: an owned bundle of tables, metrics, and output specs within a domain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogDataProduct {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owners: Vec<String>,
    /// Certification tag (for example `Certification.Gold`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certification: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tables: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metrics: Vec<String>,
    /// Output spec names (`kumosql/output-spec/v1`) the product serves.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output_specs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extensions: Extensions,
}

/// Classification for a validation or cross-check finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogFindingKind {
    InvalidSchema,
    EmptyName,
    DuplicateDomain,
    DuplicateMetric,
    DuplicateTable,
    DuplicateGlossaryTerm,
    DuplicateDashboard,
    DanglingDomain,
    DanglingGlossaryTerm,
    DanglingRelatedTerm,
    InvalidSourceRef,
    MissingSourceRef,
    MissingTable,
    DuplicateColumnDescription,
    DuplicateMeasureDescription,
    DuplicateMetricGroup,
    DuplicatePipeline,
    DuplicateDataProduct,
    DanglingMetric,
    ConflictingExtension,
}

/// One typed finding emitted by [`SemanticCatalog::validate`] or
/// [`SemanticCatalog::check_against_sources`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogFinding {
    pub kind: CatalogFindingKind,
    pub entity_kind: String,
    pub entity_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    pub message: String,
}

impl fmt::Display for CatalogFinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// Errors produced when reading, parsing, merging, or validating a semantic catalog.
#[derive(Debug, Error)]
pub enum CatalogError {
    #[error("failed to read catalog file {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse {format} catalog: {message}")]
    Parse {
        format: &'static str,
        message: String,
    },
    #[error("unsupported catalog file extension: {path} (expected .yaml, .yml, or .json)")]
    UnsupportedExtension { path: String },
    #[error("unsupported catalog schema version (expected {SEMANTIC_CATALOG_SCHEMA})")]
    InvalidSchema,
    #[error("catalog path is not a directory: {path}")]
    NotADirectory { path: String },
    #[error("{}", format_findings(.0))]
    Validation(Vec<CatalogFinding>),
}

fn format_findings(findings: &[CatalogFinding]) -> String {
    let summary = findings
        .iter()
        .map(CatalogFinding::to_string)
        .collect::<Vec<_>>()
        .join("; ");
    format!(
        "catalog validation failed with {} finding(s): {summary}",
        findings.len()
    )
}

fn check_schema(schema: &str) -> Result<(), CatalogError> {
    if schema == SEMANTIC_CATALOG_SCHEMA {
        Ok(())
    } else {
        Err(CatalogError::InvalidSchema)
    }
}

fn is_blank(value: &str) -> bool {
    value.trim().is_empty()
}

fn is_valid_source_ref(value: &str) -> bool {
    let mut parts = value.split('.');
    let Some(first) = parts.next() else {
        return false;
    };
    let Some(second) = parts.next() else {
        return false;
    };
    let valid_segment = |s: &str| !s.is_empty() && !s.chars().any(char::is_whitespace);
    valid_segment(first) && valid_segment(second) && parts.all(valid_segment)
}

fn empty_name(entity_kind: &str) -> CatalogFinding {
    CatalogFinding {
        kind: CatalogFindingKind::EmptyName,
        entity_kind: entity_kind.into(),
        entity_name: String::new(),
        reference: None,
        message: format!("{entity_kind} name must not be empty"),
    }
}

fn duplicate(kind: CatalogFindingKind, entity_kind: &str, name: &str) -> CatalogFinding {
    CatalogFinding {
        kind,
        entity_kind: entity_kind.into(),
        entity_name: name.into(),
        reference: None,
        message: format!("duplicate {entity_kind} '{name}'"),
    }
}

fn check_domain(
    findings: &mut Vec<CatalogFinding>,
    domains: &BTreeSet<&str>,
    entity_kind: &str,
    entity_name: &str,
    domain: Option<&str>,
) {
    if let Some(domain) = domain {
        if !domains.contains(domain) {
            findings.push(CatalogFinding {
                kind: CatalogFindingKind::DanglingDomain,
                entity_kind: entity_kind.into(),
                entity_name: entity_name.into(),
                reference: Some(domain.into()),
                message: format!(
                    "{entity_kind} '{entity_name}' references unknown domain '{domain}'"
                ),
            });
        }
    }
}

/// Parse a `kumosql/catalog/v1` YAML document without running cross-reference validation.
pub fn parse_catalog_yaml(text: &str) -> Result<SemanticCatalog, CatalogError> {
    let catalog: SemanticCatalog =
        serde_yaml::from_str(text).map_err(|err| CatalogError::Parse {
            format: "YAML",
            message: err.to_string(),
        })?;
    check_schema(&catalog.schema)?;
    Ok(catalog)
}

/// Parse a `kumosql/catalog/v1` JSON document without running cross-reference validation.
pub fn parse_catalog_json(text: &str) -> Result<SemanticCatalog, CatalogError> {
    let catalog: SemanticCatalog =
        serde_json::from_str(text).map_err(|err| CatalogError::Parse {
            format: "JSON",
            message: err.to_string(),
        })?;
    check_schema(&catalog.schema)?;
    Ok(catalog)
}

fn parse_catalog_for_path(path: &Path, text: &str) -> Result<SemanticCatalog, CatalogError> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("yaml" | "yml") => parse_catalog_yaml(text),
        Some("json") => parse_catalog_json(text),
        _ => Err(CatalogError::UnsupportedExtension {
            path: crate::fsutil::posix(path),
        }),
    }
}

fn read_catalog_file_unchecked(path: &Path) -> Result<SemanticCatalog, CatalogError> {
    let text = fs::read_to_string(path).map_err(|source| CatalogError::Io {
        path: crate::fsutil::posix(path),
        source,
    })?;
    parse_catalog_for_path(path, &text)
}

/// Load and validate a single `kumosql/catalog/v1` YAML or JSON file from disk.
pub fn load_catalog_file(path: &Path) -> Result<SemanticCatalog, CatalogError> {
    let catalog = read_catalog_file_unchecked(path)?;
    let findings = catalog.validate();
    if !findings.is_empty() {
        return Err(CatalogError::Validation(findings));
    }
    Ok(catalog)
}

/// Read catalog files, and folders of them, into one catalog without validating the result.
///
/// Files are merged in the order given, those of a folder by their POSIX relative path. Use
/// [`SemanticCatalog::validate`] for the findings of the whole.
pub fn read_catalog_paths(paths: &[PathBuf]) -> Result<SemanticCatalog, CatalogError> {
    let mut merged = SemanticCatalog::new();
    for path in paths {
        if path.is_dir() {
            merge_catalog_dir(path, &mut merged)?;
        } else {
            merged.merge(read_catalog_file_unchecked(path)?)?;
        }
    }
    Ok(merged)
}

fn merge_catalog_dir(dir: &Path, merged: &mut SemanticCatalog) -> Result<(), CatalogError> {
    let mut files = Vec::new();
    collect_catalog_files(dir, dir, &mut files)?;
    files.sort_by(|(a, _), (b, _)| a.cmp(b));
    for (_, path) in files {
        merged.merge(read_catalog_file_unchecked(&path)?)?;
    }
    Ok(())
}

/// Load, deterministically merge (sorted by POSIX relative path), and validate all `.yaml`,
/// `.yml`, and `.json` `kumosql/catalog/v1` files under `dir`.
pub fn load_catalog_dir(dir: &Path) -> Result<SemanticCatalog, CatalogError> {
    if !dir.is_dir() {
        return Err(CatalogError::NotADirectory {
            path: crate::fsutil::posix(dir),
        });
    }
    let mut merged = SemanticCatalog::new();
    merge_catalog_dir(dir, &mut merged)?;

    let findings = merged.validate();
    if !findings.is_empty() {
        return Err(CatalogError::Validation(findings));
    }
    Ok(merged)
}

fn collect_catalog_files(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), CatalogError> {
    let entries = fs::read_dir(dir).map_err(|source| CatalogError::Io {
        path: crate::fsutil::posix(dir),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| CatalogError::Io {
            path: crate::fsutil::posix(dir),
            source,
        })?;
        let path = entry.path();
        if path.is_dir() {
            collect_catalog_files(root, &path, out)?;
        } else if path.is_file() {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase());
            if matches!(ext.as_deref(), Some("yaml" | "yml" | "json")) {
                let rel = path
                    .strip_prefix(root)
                    .map(crate::fsutil::posix)
                    .unwrap_or_else(|_| crate::fsutil::posix(&path));
                out.push((rel, path));
            }
        }
    }
    Ok(())
}

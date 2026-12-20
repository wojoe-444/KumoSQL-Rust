//! Thin, reference-only semantic catalog (`kumosql/catalog/v1`).
//!
//! Governance metadata lives here as YAML or JSON: domains, ownership, certification tiers,
//! glossary concepts, table tags, and lightweight dashboard references. Query logic stays in
//! `.malloy` and `.sqlx` files; this schema carries no SQL or Malloy code bodies.

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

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
        }
    }

    /// Append entries from another `kumosql/catalog/v1` document.
    ///
    /// Cross-file duplicates and dangling references are checked by [`Self::validate`] after all
    /// fragments have been merged.
    pub fn merge(&mut self, other: SemanticCatalog) -> Result<(), CatalogError> {
        check_schema(&other.schema)?;
        self.domains.extend(other.domains);
        self.metrics.extend(other.metrics);
        self.tables.extend(other.tables);
        self.glossary.extend(other.glossary);
        self.dashboards.extend(other.dashboards);
        Ok(())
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
            if !is_valid_source_ref(&metric.source_ref) {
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

        findings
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
}

/// Reference-only governance entry for a metric defined in `.malloy` or `.sqlx`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogMetric {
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Logical reference to `<source>.<measure>` or `<model>.<column>`.
    pub source_ref: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub synonyms: Vec<String>,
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

/// Load, deterministically merge (sorted by POSIX relative path), and validate all `.yaml`,
/// `.yml`, and `.json` `kumosql/catalog/v1` files under `dir`.
pub fn load_catalog_dir(dir: &Path) -> Result<SemanticCatalog, CatalogError> {
    if !dir.is_dir() {
        return Err(CatalogError::NotADirectory {
            path: crate::fsutil::posix(dir),
        });
    }
    let mut files = Vec::new();
    collect_catalog_files(dir, dir, &mut files)?;
    files.sort_by(|(a, _), (b, _)| a.cmp(b));

    let mut merged = SemanticCatalog::new();
    for (_, path) in files {
        let part = read_catalog_file_unchecked(&path)?;
        merged.merge(part)?;
    }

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

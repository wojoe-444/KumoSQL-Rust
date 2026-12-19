//! Caller-supplied reporting dependencies for use without the report's SQL.

use std::collections::BTreeMap;
use std::path::Path;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use crate::error::{PipelineError, Result};
use crate::pipeline::{split_reference, Pipeline};

/// Identity of a report. IDs are stable within a kind and shared by declarations for that asset.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportAsset {
    pub id: String,
    pub kind: String,
    pub name: String,
}

/// Whether the declaration accounts for all column usages of this table by this asset.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnCoverage {
    #[default]
    Unknown,
    Partial,
    Complete,
}

/// How a report uses a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnRole {
    Calculation,
    Filter,
    Join,
    Grouping,
    Projection,
    Ordering,
}

/// A known column read. Repeat a name with a different role to record multiple uses.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportColumn {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<ColumnRole>,
}

/// Identity from a source catalog, when the declaration came from saved catalog records.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogEntity {
    pub id: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qualified_name: Option<String>,
}

/// Where a claim came from and when it was captured, independent of when it was imported.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportProvenance {
    pub source: String,
    pub captured_on: NaiveDate,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub catalog_entities: Vec<CatalogEntity>,
}

/// One declaration about an asset reading one warehouse table.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportDependency {
    pub asset: ReportAsset,
    /// Fully qualified warehouse table name, as `project.dataset.table`.
    pub table: String,
    #[serde(default)]
    pub coverage: ColumnCoverage,
    #[serde(default)]
    pub columns: Vec<ReportColumn>,
    pub provenance: ReportProvenance,
}

/// Validated local declarations in the version 1 interchange format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReportDependencies {
    version: u32,
    dependencies: Vec<ReportDependency>,
}

impl Default for ReportDependencies {
    fn default() -> Self {
        Self {
            version: 1,
            dependencies: Vec::new(),
        }
    }
}

impl ReportDependencies {
    /// Validate declarations constructed by a caller or an adapter.
    pub fn new(mut dependencies: Vec<ReportDependency>) -> Result<Self> {
        for (index, read) in dependencies.iter_mut().enumerate() {
            let invalid = |message: &str| {
                PipelineError::Boundary(format!("report dependency {}: {message}", index + 1))
            };
            if [
                &read.asset.id,
                &read.asset.kind,
                &read.asset.name,
                &read.provenance.source,
            ]
            .iter()
            .any(|s| s.trim().is_empty() || s.chars().any(char::is_control))
            {
                return Err(invalid(
                    "asset id, kind, name and provenance source are required",
                ));
            }
            kumosql_sql::quote_table_path(&read.table)
                .map_err(|_| invalid("table must be an unquoted project.dataset.table"))?;
            if read.columns.iter().any(|column| {
                column.name.contains('*')
                    || column.name.chars().any(char::is_control)
                    || column
                        .name
                        .split('.')
                        .any(|p| p.is_empty() || p.trim() != p)
            }) {
                return Err(invalid(
                    "column names must be nonempty names or field paths",
                ));
            }
            if read
                .provenance
                .catalog_entities
                .iter()
                .any(|entity| entity.id.trim().is_empty() || entity.kind.trim().is_empty())
            {
                return Err(invalid("catalog entities require an id and kind"));
            }
            read.columns.sort();
            read.columns.dedup();
            read.provenance.catalog_entities.sort();
            read.provenance.catalog_entities.dedup();
        }
        dependencies.sort();
        dependencies.dedup();
        Ok(Self {
            version: 1,
            dependencies,
        })
    }

    /// Parse a version 1 JSON document.
    pub fn from_json(json: &str) -> Result<Self> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Document {
            version: u32,
            dependencies: Vec<ReportDependency>,
        }
        let document: Document = serde_json::from_str(json).map_err(|e| {
            PipelineError::Boundary(format!(
                "invalid report dependency JSON at line {}, column {}",
                e.line(),
                e.column()
            ))
        })?;
        if document.version != 1 {
            return Err(PipelineError::Boundary(
                "report dependency JSON must use version 1".into(),
            ));
        }
        Self::new(document.dependencies)
    }

    /// Read a JSON document from a local file.
    pub fn read_json(path: &Path) -> Result<Self> {
        Self::from_json(&kumosql_core::fs_paths::read_to_string(path)?)
    }

    pub fn declarations(&self) -> &[ReportDependency] {
        &self.dependencies
    }

    /// Add another source of evidence, preserving distinct declarations and their provenance.
    pub fn extend(&mut self, other: Self) {
        self.dependencies.extend(other.dependencies);
        self.dependencies.sort();
        self.dependencies.dedup();
    }

    pub(crate) fn resolve_table(&self, pipeline: &Pipeline, name: &str) -> Result<String> {
        let parts = split_reference(name);
        if self.dependencies.is_empty() || parts.is_empty() || parts.len() > 3 {
            return Ok(name.to_string());
        }
        let suffix = parts.join(".");
        if parts.len() == 3 {
            return Ok(suffix);
        }
        let suffix_folded = format!(".{}", suffix.to_ascii_lowercase());
        let mut candidates = BTreeMap::new();
        for qualified in pipeline
            .models
            .keys()
            .chain(pipeline.sources.keys())
            .chain(pipeline.source_schema.keys())
            .chain(pipeline.analysis().parsed_tables.values().flatten())
            .map(String::as_str)
            .chain(self.dependencies.iter().map(|read| read.table.as_str()))
        {
            let key = qualified.to_ascii_lowercase();
            if key.split('.').count() == 3 && key.ends_with(&suffix_folded) {
                candidates.entry(key).or_insert(qualified);
            }
        }
        if candidates.len() > 1 {
            return Err(PipelineError::AmbiguousReportTable {
                reference: name.to_string(),
                candidates: candidates.into_values().map(str::to_string).collect(),
            });
        }
        Ok(candidates.into_values().next().unwrap_or(name).to_string())
    }

    pub(crate) fn reads_table(&self, table: &str) -> bool {
        self.dependencies
            .iter()
            .any(|read| read.table.eq_ignore_ascii_case(table))
    }

    pub(crate) fn impacts(
        &self,
        table: &str,
        column: Option<&str>,
        downstream: &BTreeMap<String, ReportEffect>,
    ) -> Vec<ReportImpact> {
        let mut groups = BTreeMap::<_, Vec<&ReportDependency>>::new();
        let target = table.to_ascii_lowercase();
        for read in &self.dependencies {
            let key = read.table.to_ascii_lowercase();
            if key == target || downstream.contains_key(&key) {
                groups
                    .entry((key, &read.asset.kind, &read.asset.id))
                    .or_default()
                    .push(read);
            }
        }
        let wanted = column.map(|c| c.split('.').map(str::to_string).collect::<Vec<_>>());
        groups
            .into_iter()
            .filter_map(|((table, _, _), reads)| {
                let mut matched = Vec::new();
                let effect = match wanted.as_ref().filter(|_| table == target) {
                    Some(wanted) => {
                        matched.extend(
                            reads
                                .iter()
                                .flat_map(|read| &read.columns)
                                .filter(|column| {
                                    let found: Vec<_> =
                                        column.name.split('.').map(str::to_string).collect();
                                    crate::types::path_overlap(&found, wanted)
                                })
                                .cloned(),
                        );
                        if !matched.is_empty() {
                            ReportEffect::Affected
                        } else if reads
                            .iter()
                            .any(|read| read.coverage == ColumnCoverage::Complete)
                        {
                            return None;
                        } else {
                            ReportEffect::PossiblyAffected
                        }
                    }
                    None if table == target => ReportEffect::Affected,
                    None => downstream[&table],
                };
                matched.sort();
                matched.dedup();
                Some(ReportImpact {
                    asset: reads[0].asset.clone(),
                    via_table: reads[0].table.clone(),
                    effect,
                    matched_columns: matched,
                    declarations: reads.into_iter().cloned().collect(),
                })
            })
            .collect()
    }
}

/// How strongly the imported evidence connects an asset to the proposed change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportEffect {
    Affected,
    PossiblyAffected,
}

/// One reporting asset and the declarations behind its impact through a warehouse table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportImpact {
    pub asset: ReportAsset,
    pub via_table: String,
    pub effect: ReportEffect,
    /// Direct column matches with their supplied roles.
    pub matched_columns: Vec<ReportColumn>,
    pub declarations: Vec<ReportDependency>,
}

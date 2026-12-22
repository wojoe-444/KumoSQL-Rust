//! Offline semantic coverage across warehouse SQLX models, Malloy semantic sources/measures,
//! output specs, semantic catalogs, and BI/Tableau dashboards.
//!
//! Computes per-layer counts, coverage ratios, uncovered base tables, uncovered Malloy measures,
//! and catalog cross-check findings (`missing_source_ref` / `missing_table`) without touching the
//! warehouse or modifying YAML specs. Measured baselines can be attached from a separate JSON
//! file via [`load_coverage_profile_json`].
//!
//! A Malloy or catalog table name also covers the model it names through the project's Dataform
//! naming settings (`datasetSuffix`, `namePrefix`, ...; see [`crate::contract_tables`], strict
//! form), so a semantic layer written against the deployed table names covers a project compiled
//! with a development suffix.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::malloy::MalloySources;
use kumosql_pipeline::Pipeline;
use serde::{Deserialize, Serialize};

/// Lightweight snapshot of a `kumosql/catalog/v1` semantic catalog for coverage cross-checks.
///
/// Kept free of a crate dependency on `kumosql-assets` so callers can construct it from a parsed
/// catalog or from JSON/tests without introducing a workspace cycle.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticCatalogSnapshot {
    /// Governed metric `source_ref` strings (e.g. `orders.revenue`). Empty strings (metrics that
    /// carry only an expression) are ignored.
    #[serde(default)]
    pub metric_source_refs: BTreeSet<String>,
    /// Governed metric names.
    #[serde(default)]
    pub metric_names: BTreeSet<String>,
    /// Governed table names.
    #[serde(default)]
    pub tables: BTreeSet<String>,
    /// Governed dashboard entries linking tables and metrics.
    #[serde(default)]
    pub dashboards: Vec<CatalogDashboardRef>,
}

/// One dashboard reference and the tables/metrics it cites.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogDashboardRef {
    pub name: String,
    #[serde(default)]
    pub tables: Vec<String>,
    #[serde(default)]
    pub metrics: Vec<String>,
}

/// One output-spec reference and the sources/metrics it covers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputSpecRef {
    pub name: String,
    #[serde(default)]
    pub sources: Vec<String>,
    #[serde(default)]
    pub metrics: Vec<String>,
}

/// Optional measurements loaded from a separate saved profile/baseline JSON file.
///
/// Keeps measured counts separate from hand-authored semantic YAML specs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CoverageProfileAttachment {
    /// Label describing where the measurements came from (never an absolute host path).
    #[serde(default)]
    pub source: String,
    /// Optional row/usage counts keyed by table or model name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub table_counts: BTreeMap<String, u64>,
    /// Optional numeric measurements keyed by metric or coverage indicator name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metrics: BTreeMap<String, f64>,
}

/// Parse a standalone coverage profile/baseline JSON document.
pub fn load_coverage_profile_json(
    source: &str,
    text: &str,
) -> Result<CoverageProfileAttachment, String> {
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut profile: CoverageProfileAttachment = serde_json::from_str(trimmed)
        .map_err(|_| "coverage profile must be a valid JSON object".to_string())?;
    if profile.source.trim().is_empty() {
        profile.source = source.to_string();
    }
    if profile.metrics.values().any(|v| !v.is_finite()) {
        return Err("coverage profile metrics must contain only finite numbers".to_string());
    }
    Ok(profile)
}

/// Inputs supplied to [`compute_semantic_coverage`].
#[derive(Debug, Clone, Default)]
pub struct SemanticCoverageInput<'a> {
    pub malloy: Option<&'a MalloySources>,
    pub output_specs: &'a [OutputSpecRef],
    pub catalog: Option<&'a SemanticCatalogSnapshot>,
    pub bi_dashboards: &'a [CatalogDashboardRef],
    pub profile: Option<CoverageProfileAttachment>,
}

/// Per-layer coverage ratio.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayerCoverage {
    pub layer: String,
    pub total: usize,
    pub covered: usize,
    /// `covered / total` in `[0.0, 1.0]`, rounded to 4 decimal places (`None` when `total == 0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ratio: Option<f64>,
}

/// Entity counts observed at each layer of the semantic stack.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageCounts {
    pub sqlx_models: usize,
    pub malloy_sources: usize,
    pub malloy_measures: usize,
    pub output_specs: usize,
    pub catalog_tables: usize,
    pub catalog_metrics: usize,
    pub dashboards: usize,
}

/// Cross-check finding produced when a catalog entry references a missing source or table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogCrossCheckFinding {
    /// `missing_source_ref` or `missing_table`.
    pub kind: String,
    pub entity_kind: String,
    pub entity_name: String,
    pub reference: String,
    pub message: String,
}

/// Offline semantic coverage report across SQLX, Malloy, output specs, catalog, and BI dashboards.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SemanticCoverageReport {
    pub counts: CoverageCounts,
    pub layers: Vec<LayerCoverage>,
    pub uncovered_tables: Vec<String>,
    pub uncovered_measures: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub catalog_findings: Vec<CatalogCrossCheckFinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<CoverageProfileAttachment>,
}

/// Compute offline semantic coverage across a [`Pipeline`] and optional Malloy, output-spec,
/// catalog, dashboard, and profile inputs.
pub fn compute_semantic_coverage(
    pipeline: &Pipeline,
    input: &SemanticCoverageInput<'_>,
) -> SemanticCoverageReport {
    let sqlx_models: Vec<String> = pipeline
        .models
        .iter()
        .filter(|(_, m)| m.is_query())
        .map(|(k, _)| k.to_ascii_lowercase())
        .collect();
    let sqlx_set: BTreeSet<String> = sqlx_models.iter().cloned().collect();

    let mut malloy_tables: BTreeSet<String> = BTreeSet::new();
    let mut malloy_source_names: BTreeSet<String> = BTreeSet::new();
    let mut malloy_measure_refs: BTreeSet<String> = BTreeSet::new();
    let mut malloy_source_count = 0usize;

    if let Some(malloy) = input.malloy {
        malloy_source_count = malloy.sources.len();
        for source in &malloy.sources {
            let src_name = source.name.to_ascii_lowercase();
            malloy_source_names.insert(src_name.clone());
            if let Some(table) = &source.table {
                malloy_tables.insert(normalize_table(table));
            }
            for field in &source.fields {
                if field.kind == "measure" {
                    malloy_measure_refs
                        .insert(format!("{src_name}.{}", field.name.to_ascii_lowercase()));
                }
            }
        }
    }

    // Output spec references.
    let mut spec_metrics: BTreeSet<String> = BTreeSet::new();
    let mut spec_sources: BTreeSet<String> = BTreeSet::new();
    for spec in input.output_specs {
        for m in &spec.metrics {
            spec_metrics.insert(m.to_ascii_lowercase());
        }
        for s in &spec.sources {
            spec_sources.insert(normalize_table(s));
        }
    }

    // Catalog references.
    let catalog_source_refs: BTreeSet<String> = input
        .catalog
        .map(|c| {
            c.metric_source_refs
                .iter()
                .filter(|r| !r.trim().is_empty())
                .map(|r| r.to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default();
    let catalog_metric_names: BTreeSet<String> = input
        .catalog
        .map(|c| {
            c.metric_names
                .iter()
                .map(|n| n.to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default();
    let catalog_tables: BTreeSet<String> = input
        .catalog
        .map(|c| c.tables.iter().map(|t| normalize_table(t)).collect())
        .unwrap_or_default();

    // Dashboards: merge catalog dashboards and external BI dashboards deduplicated by name.
    let mut dashboard_names: BTreeSet<String> = BTreeSet::new();
    let mut dashboard_metrics: BTreeSet<String> = BTreeSet::new();
    if let Some(catalog) = input.catalog {
        for d in &catalog.dashboards {
            dashboard_names.insert(d.name.to_ascii_lowercase());
            for m in &d.metrics {
                dashboard_metrics.insert(m.to_ascii_lowercase());
            }
        }
    }
    for d in input.bi_dashboards {
        dashboard_names.insert(d.name.to_ascii_lowercase());
        for m in &d.metrics {
            dashboard_metrics.insert(m.to_ascii_lowercase());
        }
    }

    // Model keys the Malloy and catalog table names resolve to through the project's Dataform
    // naming settings (a qualified name never resolves to a table in another dataset).
    let resolver = crate::contract_tables::ContractTableResolver::new(pipeline).strict();
    let resolved_keys = |names: &BTreeSet<String>| -> BTreeSet<String> {
        names
            .iter()
            .filter_map(|n| resolver.resolve(n).key)
            .map(|k| k.to_ascii_lowercase())
            .collect()
    };
    let malloy_keys = resolved_keys(&malloy_tables);
    let catalog_keys = resolved_keys(&catalog_tables);

    // Layer 1: SQLX models -> Malloy sources.
    let mut uncovered_tables = Vec::new();
    let mut sqlx_covered_by_malloy = 0usize;
    let mut sqlx_covered_by_catalog = 0usize;
    for model in &sqlx_models {
        let covered_malloy = malloy_keys.contains(model)
            || malloy_tables.iter().any(|t| table_names_match(model, t))
            || malloy_source_names
                .iter()
                .any(|s| table_names_match(model, s));
        if covered_malloy {
            sqlx_covered_by_malloy += 1;
        } else {
            uncovered_tables.push(model.clone());
        }

        if catalog_keys.contains(model)
            || catalog_tables.iter().any(|t| table_names_match(model, t))
        {
            sqlx_covered_by_catalog += 1;
        }
    }
    uncovered_tables.sort();

    // Layer 2: Malloy measures -> output specs & catalog.
    let mut measures_in_specs = 0usize;
    let mut measures_in_catalog = 0usize;
    let mut uncovered_measures = Vec::new();
    for mref in &malloy_measure_refs {
        let short_name = mref.rsplit('.').next().unwrap_or(mref);
        let in_spec = spec_metrics.contains(mref) || spec_metrics.contains(short_name);
        let in_cat =
            catalog_source_refs.contains(mref) || catalog_metric_names.contains(short_name);
        if in_spec {
            measures_in_specs += 1;
        }
        if in_cat {
            measures_in_catalog += 1;
        }
        if !in_spec && !in_cat {
            uncovered_measures.push(mref.clone());
        }
    }
    uncovered_measures.sort();

    // Layer 3: Catalog metrics (or Malloy measures when catalog absent) -> BI dashboards.
    let governed_metrics: BTreeSet<&str> = if !catalog_metric_names.is_empty() {
        catalog_metric_names.iter().map(String::as_str).collect()
    } else {
        malloy_measure_refs
            .iter()
            .map(|r| r.rsplit('.').next().unwrap_or(r))
            .collect()
    };
    let governed_covered_by_dashboards = governed_metrics
        .iter()
        .filter(|m| {
            dashboard_metrics.contains(**m)
                || dashboard_metrics
                    .iter()
                    .any(|dm| dm.rsplit('.').next() == Some(**m))
        })
        .count();

    // Catalog cross-checks against known Malloy source_refs and project tables.
    let mut catalog_findings = Vec::new();
    if let Some(catalog) = input.catalog {
        // A metric recorded with only an expression has no source_ref to cross-check.
        for sref in catalog
            .metric_source_refs
            .iter()
            .filter(|r| !r.trim().is_empty())
        {
            let lower = sref.to_ascii_lowercase();
            if !malloy_measure_refs.contains(&lower) {
                catalog_findings.push(CatalogCrossCheckFinding {
                    kind: "missing_source_ref".to_string(),
                    entity_kind: "metric".to_string(),
                    entity_name: sref.clone(),
                    reference: sref.clone(),
                    message: format!(
                        "catalog metric source_ref '{sref}' was not found in Malloy measures"
                    ),
                });
            }
        }
        for table in &catalog.tables {
            let norm = normalize_table(table);
            let known = resolver.resolve(&norm).key.is_some()
                || sqlx_set.iter().any(|m| table_names_match(m, &norm))
                || malloy_tables.iter().any(|m| table_names_match(m, &norm));
            if !known {
                catalog_findings.push(CatalogCrossCheckFinding {
                    kind: "missing_table".to_string(),
                    entity_kind: "table".to_string(),
                    entity_name: table.clone(),
                    reference: table.clone(),
                    message: format!(
                        "catalog table '{table}' was not found in SQLX models or Malloy sources"
                    ),
                });
            }
        }
    }

    let layers = vec![
        layer("sqlx_to_malloy", sqlx_models.len(), sqlx_covered_by_malloy),
        layer(
            "malloy_measures_to_output_specs",
            malloy_measure_refs.len(),
            measures_in_specs,
        ),
        layer(
            "malloy_measures_to_catalog",
            malloy_measure_refs.len(),
            measures_in_catalog,
        ),
        layer(
            "sqlx_to_catalog",
            sqlx_models.len(),
            sqlx_covered_by_catalog,
        ),
        layer(
            "catalog_to_dashboards",
            governed_metrics.len(),
            governed_covered_by_dashboards,
        ),
    ];

    // Touch spec_sources to ensure deterministic reference counting in counts/layers.
    let _ = spec_sources.len();

    SemanticCoverageReport {
        counts: CoverageCounts {
            sqlx_models: sqlx_models.len(),
            malloy_sources: malloy_source_count,
            malloy_measures: malloy_measure_refs.len(),
            output_specs: input.output_specs.len(),
            catalog_tables: catalog_tables.len(),
            catalog_metrics: catalog_metric_names.len().max(catalog_source_refs.len()),
            dashboards: dashboard_names.len(),
        },
        layers,
        uncovered_tables,
        uncovered_measures,
        catalog_findings,
        profile: input.profile.clone(),
    }
}

fn layer(name: &str, total: usize, covered: usize) -> LayerCoverage {
    let ratio = if total == 0 {
        None
    } else {
        Some(((covered as f64 / total as f64) * 10_000.0).round() / 10_000.0)
    };
    LayerCoverage {
        layer: name.to_string(),
        total,
        covered,
        ratio,
    }
}

fn normalize_table(name: &str) -> String {
    name.replace('`', "").trim().to_ascii_lowercase()
}

pub(crate) fn table_names_match(a: &str, b: &str) -> bool {
    let na = normalize_table(a);
    let nb = normalize_table(b);
    if na == nb {
        return true;
    }
    let (long, short) = if na.len() >= nb.len() {
        (&na, &nb)
    } else {
        (&nb, &na)
    };
    long.ends_with(&format!(".{short}"))
}

//! The flat, inheritance-driven shape of a `kumosql/output-spec/v1` document.
//!
//! A flat spec lists the **measures** an output product needs and the conformed **dimensions**
//! it is grouped by, and lets every measure inherit the rest from its source: the row family it
//! lands in, the source's row filter, how each conformed dimension maps onto the source, and the
//! role-playing bindings (a `date` role such as `invoice` or `due`, a `department` role, ...).
//! Those defaults live in `spec_defaults` of the spec or in the catalog of a semantic repository
//! (`semantic.yaml` with `sources/`, `metrics/` and `dimensions/` folders) next to the spec.
//!
//! [`flat_output_spec`] lowers a flat document into an [`OutputSpec`] whose `outputs` are the
//! **branches** of each product: one per `(source, row_family, dimension mapping, roles,
//! row_where)`, so measures that can share one aggregation do. Each branch is planned like any
//! other output; the product's layout (`stacked`: one row family per branch, a `row_family`
//! column naming it, and typed `NULL`s where a branch has no value; `joined`: one row per key
//! with every branch's measures side by side), its KPIs (post-aggregation SQL over component
//! measures, expanded recursively with cycle detection), the disjointness checks and the
//! structural `NULL`-placement assertions are carried in [`ProductReport`]s, reported in the
//! `semantic.products` section of the plan and assembled into SQL by [`attach_product_sql`].
//!
//! A document is flat when its top level has one of the keys only the flat shape has
//! (`measures`, `version`, `dimensions`, `spec_defaults`, `metrics`, `reads`, `planned`,
//! `layout`); the classic shape rejects those keys, so every classic document keeps its meaning.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use kumosql_sql::quote_string_literal as sql_string;
use serde::{Deserialize, Serialize};

use super::{
    bad, dotted, is_name, lex, read_bounded_spec_file, uncovered, validate_readonly_expr,
    Accumulator, Additivity, DefinedMeasure, Engine, ExclusionSpec, InvariantSpec, OutputSpec,
    Reason, ReasonCode, SemanticError, SpecMeasure, SpecOutput, SpecTable, Tok, MAX_DEPTH,
    MAX_SPEC_OUTPUTS, OUTPUT_SPEC,
};
use crate::cube_plan::{cube_col, Agg, CubePlan, PlannedOutput};

/// Top-level keys only the flat shape has.
const FLAT_ONLY_KEYS: [&str; 8] = [
    "version",
    "measures",
    "dimensions",
    "spec_defaults",
    "metrics",
    "reads",
    "planned",
    "layout",
];
/// How far above a spec's folder a `semantic.yaml` is looked for.
const CATALOG_SEARCH_DEPTH: usize = 3;
/// The most files read from one catalog folder.
const MAX_CATALOG_FILES: usize = 2048;
/// The default name of the row-family column of a stacked product.
pub const DEFAULT_ROW_FAMILY_COLUMN: &str = "row_family";

// ================================================================================ document

/// How the branches of a product combine.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Layout {
    /// One row family per branch, one after the other; a column names the family and every
    /// column a branch has no value for is a typed `NULL`.
    #[default]
    Stacked,
    /// One row per key of any branch, every branch's measures side by side.
    Joined,
}

/// How a measure may be rolled up, as the spec declares it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Aggregation {
    /// Sums across any rows (the default).
    #[default]
    Additive,
    /// Sums across some dimensions only (a snapshot: not across dates).
    SemiAdditive,
    /// A distinct count, valid within its row only.
    DistinctWithinRow,
    /// A quotient, recomputed from its components at every grain.
    Ratio,
    /// Never summed.
    NonAdditive,
}

/// What a measure entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeasureKind {
    /// One measure of one source.
    Atomic,
    /// SQL over other measures (`components`), computed after aggregation.
    Kpi,
}

/// A flat output spec, as written.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FlatOutputSpec {
    /// [`OUTPUT_SPEC`]; a flat spec may carry `version: 1` instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    /// The product's name; the default output table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The default layout of every output (default `stacked`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<Layout>,
    /// The default row-family column of stacked outputs (default `row_family`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_family_column: Option<String>,
    /// The tables the product is written to; default one table named after `product`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<FlatTarget>,
    /// Per-source defaults, by Malloy source name; they win over the catalog's.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub spec_defaults: BTreeMap<String, SourceDefaults>,
    /// Metrics by name; they win over the catalog's.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metrics: BTreeMap<String, MetricDef>,
    /// The conformed dimensions of the product, in column order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dimensions: Vec<FlatDimension>,
    pub measures: Vec<FlatMeasure>,
    /// Per-product overrides applied wherever a metric or measure name is read, KPI components
    /// included.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reads: BTreeMap<String, ReadOverride>,
    /// Known gaps: reported, never emitted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub planned: Vec<ExclusionSpec>,
    /// Columns or outputs outside the semantic layer: reported and passed through.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub non_semantic: Vec<ExclusionSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invariants: Vec<FlatInvariant>,
    /// Statistics and keys per Malloy source, as in the classic shape.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tables: Vec<SpecTable>,
}

/// One table the product is written to.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FlatTarget {
    /// `dataset.table` or `table`.
    pub table: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<Layout>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_family_column: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cluster_by: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Read-only SQL predicates on the product's columns, applied to its rows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Defaults a source gives every measure read from it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceDefaults {
    /// The row family its measures land in (default: the source name in upper case).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_family: Option<String>,
    /// A row filter (Malloy filter syntax) applied to every branch of the source.
    #[serde(default, rename = "where", skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    /// Conformed dimension name to its path on the source.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dimensions: BTreeMap<String, String>,
    /// Allowlisted role-playing bindings by role family (`date`, `department`, ...).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub roles: BTreeMap<String, RoleFamily>,
}

/// One role family of a source: the allowed roles and the default one.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleFamily {
    pub default: String,
    /// Role name to its bindings: conformed dimension name to path (`description` is a note).
    pub allowed: BTreeMap<String, BTreeMap<String, String>>,
}

/// A metric: one measure of a source (`atomic`) or SQL over other metrics (`kpi`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricDef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<MeasureKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// The Malloy measure of `source` (atomic) or the SQL expression (KPI).
    pub measure: String,
    /// A measure filter (Malloy filter syntax): the measure counts only matching rows.
    #[serde(default, rename = "where", skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    /// A row filter: the measure lands in a branch of only the matching rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_where: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub roles: BTreeMap<String, String>,
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub sql_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aggregation: Option<Aggregation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub components: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nullable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Overrides applied wherever a name is read.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadOverride {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub roles: BTreeMap<String, String>,
    #[serde(default, rename = "where", skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_where: Option<String>,
}

/// A conformed dimension: its name, or an entry renaming it or limiting it to some outputs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FlatDimension {
    Name(String),
    Entry(FlatDimensionEntry),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FlatDimensionEntry {
    pub dimension: String,
    #[serde(default, rename = "as", skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<String>,
    /// The column's SQL type, for typed `NULL`s.
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub sql_type: Option<String>,
}

/// A measure: `SOURCE.MEASURE`, a metric name, or an entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FlatMeasure {
    Name(String),
    Entry(Box<FlatMeasureEntry>),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FlatMeasureEntry {
    /// `SOURCE.MEASURE` or a metric name; for an inline KPI, its SQL expression.
    #[serde(default, alias = "metric", skip_serializing_if = "Option::is_none")]
    pub measure: Option<String>,
    /// The output column (`as` or `column`).
    #[serde(
        default,
        rename = "as",
        alias = "column",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<MeasureKind>,
    /// For a KPI: the source of components given as bare measure names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub components: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub roles: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_where: Option<String>,
    #[serde(default, rename = "where", skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nullable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aggregation: Option<Aggregation>,
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub sql_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// A business invariant: a read-only SQL predicate over the product's columns.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FlatInvariant {
    Condition(String),
    Entry(FlatInvariantEntry),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FlatInvariantEntry {
    pub condition: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// The source, metric and dimension catalog of a semantic repository.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SemanticCatalog {
    /// By lower-case source name.
    pub sources: BTreeMap<String, SourceDefaults>,
    /// By lower-case metric name: the name as written and the metric.
    pub metrics: BTreeMap<String, (String, MetricDef)>,
    /// Lower-case dimension name or alias to its SQL type.
    pub dimension_types: BTreeMap<String, String>,
    pub layout: Option<Layout>,
    pub row_family_column: Option<String>,
    /// The repository's Malloy models folder, when it names one.
    pub models: Option<PathBuf>,
}

// ================================================================================ report

/// What lowering a flat spec adds to an [`OutputSpec`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FlatLowered {
    pub products: Vec<ProductReport>,
    /// The Malloy models folder of the semantic repository the spec was read from.
    pub models: Option<PathBuf>,
}

/// One output product of a flat spec: its layout, columns, branches, KPIs, checks and SQL.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProductReport {
    pub product: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub layout: Layout,
    /// Present when a stacked product has more than one branch or names the column itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_family_column: Option<String>,
    /// The product's columns in order.
    pub columns: Vec<ProductColumn>,
    pub branches: Vec<ProductBranch>,
    /// For a joined product: the dimensions every branch has, which its rows are keyed by.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub join_keys: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub kpis: Vec<ProductKpi>,
    pub verification: Vec<ProductCheck>,
    /// Generated structural assertions (`rowConditions`): which columns are `NULL` on which row
    /// family.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub assertions: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub invariants: Vec<InvariantSpec>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub planned: Vec<ExclusionSpec>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub non_semantic: Vec<ExclusionSpec>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cluster_by: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<String>,
    /// The product as one query over the branches' planned outputs (never run).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sql: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// One column of a product.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProductColumn {
    pub name: String,
    /// `row_family`, `dimension`, `measure` or `kpi`.
    pub kind: &'static str,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub sql_type: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub nullable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aggregation: Option<Aggregation>,
    /// The metric or `SOURCE.MEASURE` the column reads.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reads: Option<String>,
    /// The branches (row families) that give it a value.
    pub populated_by: Vec<String>,
}

/// One branch: the measures of one `(source, row_family, dimensions, roles, row_where)`, planned
/// as one output; or a derived row family that computes KPIs across branches.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProductBranch {
    /// The row family.
    pub name: String,
    /// `measures` or `kpi`.
    pub kind: &'static str,
    /// The cube-plan output id of a `measures` branch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub roles: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub row_where: Vec<String>,
    pub dimensions: Vec<BranchDimension>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub measures: Vec<BranchMeasure>,
    /// KPIs computed on this branch's rows.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub kpis: Vec<String>,
    /// For a `kpi` branch: the branches it merges.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub merges: Vec<String>,
}

/// A product dimension on one branch.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BranchDimension {
    pub name: String,
    /// The path on the branch's source; none when the branch has no value (a typed `NULL`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The column of the branch's planned output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    /// For a merged (`kpi` or joined) row set: `key` or `attribute`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge: Option<&'static str>,
    /// For a time-truncated dimension (`service_date.month`, `DATE_TRUNC(d, MONTH)`): the path
    /// the branch is planned at; the product rolls its rows up to `truncate`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rolled_up_from: Option<String>,
    /// The date part of a time-truncated dimension (`MONTH`, ...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncate: Option<String>,
    #[serde(skip)]
    trunc_fn: Option<String>,
}

/// A measure of one branch.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BranchMeasure {
    pub column: String,
    /// A KPI component that is not itself a product column.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    /// The Malloy measure of the branch's source.
    pub measure: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub filtered: bool,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub sql_type: Option<String>,
    /// The measure over the columns of the branch's planned output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub additivity: Option<Additivity>,
    /// Why the measure has no value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<Reason>,
    #[serde(skip)]
    text: String,
    #[serde(skip)]
    nullable: bool,
    /// Each component of the measure in the branch's planned output and how it rolls up to a
    /// truncated grain (`SUM`, `MIN`, `MAX`).
    #[serde(skip)]
    parts: Vec<(String, &'static str)>,
}

/// A KPI column.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProductKpi {
    pub name: String,
    /// The expanded SQL over product (and hidden component) columns.
    pub expression: String,
    pub components: Vec<String>,
    /// The branches its components come from.
    pub branches: Vec<String>,
    /// `branch` (one branch's rows), `derived` (its own row family) or `joined`.
    pub placement: &'static str,
    /// Whether every component has a value in the product SQL.
    pub covered: bool,
}

/// A check of a product's soundness.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProductCheck {
    /// `disjoint_measures`, `join_keys` or `aggregation`.
    pub check: &'static str,
    /// `proved`, `overlap`, `unproven` or `mismatch`.
    pub status: &'static str,
    pub branches: Vec<String>,
    pub detail: String,
}

// ================================================================================ reading

/// Whether `text` is a flat output spec: its top level has a key only the flat shape has.
pub fn is_flat_output_spec(text: &str) -> bool {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let value: Option<serde_json::Value> = if text.trim_start().starts_with('{') {
        serde_json::from_str(text).ok()
    } else {
        serde_yaml::from_str::<serde_yaml::Value>(text)
            .ok()
            .and_then(|v| serde_json::to_value(v).ok())
    };
    value
        .as_ref()
        .and_then(serde_json::Value::as_object)
        .is_some_and(|m| FLAT_ONLY_KEYS.iter().any(|k| m.contains_key(*k)))
}

/// Read a flat output spec as written, without lowering it.
pub fn parse_flat_document(text: &str) -> Result<FlatOutputSpec, SemanticError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.trim_start().starts_with('{') {
        serde_json::from_str(text).map_err(|e| {
            bad(format!(
                "not a flat {OUTPUT_SPEC} document (line {}, column {})",
                e.line(),
                e.column()
            ))
        })
    } else {
        serde_yaml::from_str(text).map_err(|e| {
            let at = e
                .location()
                .map(|l| format!(" (line {}, column {})", l.line(), l.column()))
                .unwrap_or_default();
            bad(format!("not a flat {OUTPUT_SPEC} document{at}"))
        })
    }
}

/// Parse a flat spec read without its folder: only `spec_defaults` and `metrics` of the spec
/// itself are known.
pub(super) fn parse_flat(text: &str, origin: Option<&Path>) -> Result<OutputSpec, SemanticError> {
    let doc = parse_flat_document(text)?;
    let catalog = match origin {
        Some(path) => find_semantic_catalog(path)?,
        None => None,
    };
    flat_output_spec(&doc, catalog.as_ref())
}

/// The catalog of the semantic repository a spec file belongs to: the first `semantic.yaml`
/// (or `.yml`) in the spec's folder or up to three folders above it. Its `paths` name the
/// `sources`, `metrics`, `dimensions` and `models` folders (relative to it, kept inside its
/// folder) and its `defaults` the `output_layout` and `row_family_column`. Local files only.
pub fn find_semantic_catalog(spec: &Path) -> Result<Option<SemanticCatalog>, SemanticError> {
    let mut dir = spec
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    for _ in 0..=CATALOG_SEARCH_DEPTH {
        for name in ["semantic.yaml", "semantic.yml"] {
            let candidate = dir.join(name);
            if kumosql_pipeline::fs_paths::is_file(&candidate) {
                return load_semantic_catalog(&candidate).map(Some);
            }
        }
        match dir.parent() {
            Some(p) if !p.as_os_str().is_empty() => dir = p.to_path_buf(),
            _ => {
                let canon = std::fs::canonicalize(kumosql_pipeline::fs_paths::long_path(&dir))
                    .ok()
                    .and_then(|c| c.parent().map(Path::to_path_buf));
                match canon {
                    Some(p) => dir = p,
                    None => break,
                }
            }
        }
    }
    Ok(None)
}

fn yaml_value(text: &str, label: &str) -> Result<serde_json::Value, SemanticError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.trim_start().starts_with('{') {
        serde_json::from_str(text).map_err(|e| {
            bad(format!(
                "{label}: not valid JSON (line {}, column {})",
                e.line(),
                e.column()
            ))
        })
    } else {
        let v: serde_yaml::Value = serde_yaml::from_str(text).map_err(|e| {
            let at = e
                .location()
                .map(|l| format!(" (line {}, column {})", l.line(), l.column()))
                .unwrap_or_default();
            bad(format!("{label}: not valid YAML{at}"))
        })?;
        serde_json::to_value(v).map_err(|_| bad(format!("{label}: keys must be strings")))
    }
}

/// Read a semantic repository's catalog from its `semantic.yaml`.
pub fn load_semantic_catalog(semantic_yaml: &Path) -> Result<SemanticCatalog, SemanticError> {
    let text = read_bounded_spec_file(semantic_yaml, "semantic.yaml")?;
    let doc = yaml_value(&text, "semantic.yaml")?;
    let base = semantic_yaml
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let canon_base = std::fs::canonicalize(kumosql_pipeline::fs_paths::long_path(base))
        .map_err(|_| bad("the semantic.yaml folder cannot be resolved"))?;
    let str_at = |v: &serde_json::Value, a: &str, b: &str| -> Option<String> {
        v.get(a)
            .and_then(|x| x.get(b))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    let folder = |key: &str| -> Result<Option<PathBuf>, SemanticError> {
        let Some(rel) = str_at(&doc, "paths", key) else {
            return Ok(None);
        };
        let joined = base.join(rel.replace('\\', "/"));
        let canon = std::fs::canonicalize(kumosql_pipeline::fs_paths::long_path(&joined)).map_err(
            |_| {
                bad(format!(
                    "semantic.yaml paths.{key}: the folder cannot be read"
                ))
            },
        )?;
        if !canon.starts_with(&canon_base) {
            return Err(bad(format!(
                "semantic.yaml paths.{key}: the folder must stay inside the semantic.yaml folder"
            )));
        }
        if !canon.is_dir() {
            return Err(bad(format!("semantic.yaml paths.{key}: not a folder")));
        }
        Ok(Some(joined))
    };
    let mut catalog = SemanticCatalog {
        layout: match str_at(&doc, "defaults", "output_layout").as_deref() {
            None => None,
            Some("stacked") => Some(Layout::Stacked),
            Some("joined") => Some(Layout::Joined),
            Some(_) => {
                return Err(bad(
                    "semantic.yaml defaults.output_layout: expected stacked or joined",
                ))
            }
        },
        row_family_column: str_at(&doc, "defaults", "row_family_column"),
        ..SemanticCatalog::default()
    };
    if let Some(c) = &catalog.row_family_column {
        if !is_name(c) {
            return Err(bad(
                "semantic.yaml defaults.row_family_column: expected an SQL identifier",
            ));
        }
    }
    if let Some(models) = folder("models")? {
        catalog.models = Some(models);
    }
    if let Some(dir) = folder("sources")? {
        for (name, value) in catalog_files(&dir, "sources")? {
            let at = format!("sources/{name}");
            let Some(source) = value.get("source").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let defaults = SourceDefaults {
                row_family: value
                    .get("row_family")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
                filter: value
                    .get("where")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
                dimensions: match value.get("dimensions") {
                    None | Some(serde_json::Value::Null) => BTreeMap::new(),
                    Some(d) => serde_json::from_value(d.clone())
                        .map_err(|_| bad(format!("{at}: dimensions must map names to paths")))?,
                },
                roles: match value.get("roles") {
                    None | Some(serde_json::Value::Null) => BTreeMap::new(),
                    Some(r) => serde_json::from_value(r.clone()).map_err(|_| {
                        bad(format!(
                            "{at}: roles must map role families to a default and allowed roles"
                        ))
                    })?,
                },
            };
            check_source_defaults(source, &defaults, &at)?;
            if catalog
                .sources
                .insert(source.to_lowercase(), defaults)
                .is_some()
            {
                return Err(bad(format!("{at}: the source is defined twice")));
            }
        }
    }
    if let Some(dir) = folder("metrics")? {
        for (name, value) in catalog_files(&dir, "metrics")? {
            let at = format!("metrics/{name}");
            let Some(metric) = value.get("metric").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let mut def: MetricDef = MetricDef::default();
            let get_str = |k: &str| {
                value
                    .get(k)
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            };
            def.measure =
                get_str("measure").ok_or_else(|| bad(format!("{at}: measure is required")))?;
            def.source = get_str("source");
            def.filter = get_str("where");
            def.row_where = get_str("row_where");
            def.sql_type = get_str("type");
            def.description = get_str("description");
            def.kind = match value.get("kind") {
                None | Some(serde_json::Value::Null) => None,
                Some(k) => Some(
                    serde_json::from_value(k.clone())
                        .map_err(|_| bad(format!("{at}: kind must be atomic or kpi")))?,
                ),
            };
            def.aggregation = match value.get("aggregation") {
                None | Some(serde_json::Value::Null) => None,
                Some(k) => Some(serde_json::from_value(k.clone()).map_err(|_| {
                    bad(format!(
                        "{at}: aggregation must be additive, semi_additive, distinct_within_row, ratio or non_additive"
                    ))
                })?),
            };
            if let Some(c) = value.get("components") {
                def.components = serde_json::from_value(c.clone())
                    .map_err(|_| bad(format!("{at}: components must be a list of names")))?;
            }
            if let Some(r) = value.get("roles") {
                def.roles = serde_json::from_value(r.clone())
                    .map_err(|_| bad(format!("{at}: roles must map role families to roles")))?;
            }
            if let Some(t) = &def.sql_type {
                if !is_sql_type(t) {
                    return Err(bad(format!("{at}: type must be an SQL type name")));
                }
            }
            if catalog
                .metrics
                .insert(metric.to_lowercase(), (metric.to_string(), def))
                .is_some()
            {
                return Err(bad(format!("{at}: the metric is defined twice")));
            }
        }
    }
    if let Some(dir) = folder("dimensions")? {
        for (_, value) in catalog_files(&dir, "dimensions")? {
            let Some(attrs) = value
                .get("attributes")
                .and_then(serde_json::Value::as_array)
            else {
                continue;
            };
            for attr in attrs {
                let (Some(name), Some(ty)) = (
                    attr.get("name").and_then(serde_json::Value::as_str),
                    attr.get("type").and_then(serde_json::Value::as_str),
                ) else {
                    continue;
                };
                if !is_sql_type(ty) {
                    continue;
                }
                catalog
                    .dimension_types
                    .entry(name.to_lowercase())
                    .or_insert_with(|| ty.to_string());
                for alias in attr
                    .get("aliases")
                    .and_then(serde_json::Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(serde_json::Value::as_str)
                {
                    catalog
                        .dimension_types
                        .entry(alias.to_lowercase())
                        .or_insert_with(|| ty.to_string());
                }
            }
        }
    }
    Ok(catalog)
}

/// The YAML and JSON files directly inside `dir`, by name, parsed.
fn catalog_files(
    dir: &Path,
    label: &str,
) -> Result<Vec<(String, serde_json::Value)>, SemanticError> {
    let entries = kumosql_pipeline::fs_paths::read_dir(dir)
        .map_err(|_| bad(format!("the {label} folder cannot be read")))?;
    let mut names: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
        else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if !(lower.ends_with(".yaml") || lower.ends_with(".yml") || lower.ends_with(".json")) {
            continue;
        }
        if !path.is_file() {
            continue;
        }
        names.push((name, path));
    }
    if names.len() > MAX_CATALOG_FILES {
        return Err(bad(format!(
            "the {label} folder holds more than {MAX_CATALOG_FILES} files"
        )));
    }
    names.sort();
    let mut out = Vec::with_capacity(names.len());
    for (name, path) in names {
        let at = format!("{label}/{name}");
        let text = read_bounded_spec_file(&path, &at)?;
        out.push((name, yaml_value(&text, &at)?));
    }
    Ok(out)
}

fn is_sql_type(t: &str) -> bool {
    let mut chars = t.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_path(text: &str) -> bool {
    lex(text).ok().and_then(|t| dotted(&t)).is_some()
}

const TIME_UNITS: &[&str] = &[
    "second", "minute", "hour", "day", "week", "month", "quarter", "year",
];

/// A time-truncated dimension: `date.month`, a source dimension defined as one
/// (`report_month is service_date.month`), or `DATE_TRUNC(date, MONTH)`. Returns the path to
/// plan the branch at, the truncation function and the date part.
fn truncation_of(
    eng: &Engine,
    src: Option<usize>,
    path: &str,
    sql_type: Option<&str>,
) -> Option<(String, String, String)> {
    let toks = lex(path).ok()?;
    // DATE_TRUNC(path, UNIT) and its TIMESTAMP/DATETIME forms
    if let [Tok::Id(f), Tok::P('('), rest @ .., Tok::P(')')] = toks.as_slice() {
        let func = f.to_ascii_uppercase();
        if !matches!(
            func.as_str(),
            "DATE_TRUNC" | "TIMESTAMP_TRUNC" | "DATETIME_TRUNC"
        ) {
            return None;
        }
        let [inner @ .., Tok::P(','), Tok::Id(unit)] = rest else {
            return None;
        };
        let unit = unit.to_ascii_lowercase();
        if !TIME_UNITS.contains(&unit.as_str()) {
            return None;
        }
        let parts = dotted(inner)?;
        return Some((parts.join("."), func, unit.to_ascii_uppercase()));
    }
    let parts = dotted(&toks)?;
    let joins = |name: &str| src.is_some_and(|s| eng.join_of(s, name).is_some());
    match parts.as_slice() {
        [one] => {
            // a source dimension defined as a truncation
            let s = src?;
            let def = eng
                .src(s)
                .dimensions
                .iter()
                .find(|d| d.name.eq_ignore_ascii_case(one))?;
            if def.expression.trim().eq_ignore_ascii_case(one) {
                return None;
            }
            truncation_of(eng, None, &def.expression, sql_type)
                .filter(|(fine, _, _)| !joins(fine.split('.').next().unwrap_or_default()))
        }
        [fine @ .., unit] if !fine.is_empty() => {
            let unit = unit.to_ascii_lowercase();
            if !TIME_UNITS.contains(&unit.as_str()) || (fine.len() == 1 && joins(&fine[0])) {
                return None;
            }
            let ty = sql_type.unwrap_or_default().to_ascii_uppercase();
            let func = if ty.starts_with("TIMESTAMP")
                || (ty.is_empty() && matches!(unit.as_str(), "hour" | "minute" | "second"))
            {
                "TIMESTAMP_TRUNC"
            } else if ty.starts_with("DATETIME") {
                "DATETIME_TRUNC"
            } else {
                "DATE_TRUNC"
            };
            Some((fine.join("."), func.to_string(), unit.to_ascii_uppercase()))
        }
        _ => None,
    }
}

fn is_table_name(t: &str) -> bool {
    !t.is_empty()
        && t.split('.')
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
}

fn check_source_defaults(source: &str, d: &SourceDefaults, at: &str) -> Result<(), SemanticError> {
    if !is_name(source) {
        return Err(bad(format!("{at}: the source name must be an identifier")));
    }
    if let Some(rf) = &d.row_family {
        if !is_name(rf) {
            return Err(bad(format!("{at}.row_family: expected an identifier")));
        }
    }
    if d.filter.as_deref().is_some_and(|f| f.trim().is_empty()) {
        return Err(bad(format!("{at}.where: empty filter")));
    }
    for (fam, rf) in &d.roles {
        if !is_name(fam) {
            return Err(bad(format!(
                "{at}.roles: role family names must be identifiers"
            )));
        }
        if rf.allowed.is_empty() {
            return Err(bad(format!("{at}.roles.{fam}.allowed: at least one role")));
        }
        if !rf.allowed.contains_key(&rf.default) {
            return Err(bad(format!(
                "{at}.roles.{fam}.default: {} is not one of its allowed roles",
                rf.default
            )));
        }
    }
    Ok(())
}

// ================================================================================ lowering

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Read {
    source: String,
    measure: String,
    filter: Option<String>,
    roles: BTreeMap<String, String>,
    row_where: Vec<String>,
}

#[derive(Debug, Clone)]
struct Leaf {
    read: Read,
    /// The source as written.
    source_name: String,
    reference: String,
    sql_type: Option<String>,
    aggregation: Aggregation,
    nullable: bool,
}

#[derive(Debug, Clone)]
enum Part {
    Text(String),
    Leaf(usize),
}

#[derive(Debug, Clone)]
struct Expanded {
    parts: Vec<Part>,
    leaves: Vec<Leaf>,
}

#[derive(Debug, Clone)]
enum ColumnDef {
    Atomic(Leaf),
    Kpi(Expanded),
}

#[derive(Debug, Clone)]
struct Column {
    name: String,
    def: ColumnDef,
    outputs: Vec<String>,
    nullable: bool,
    sql_type: Option<String>,
    aggregation: Option<Aggregation>,
    reference: Option<String>,
}

#[derive(Debug, Clone)]
struct Dim {
    conformed: String,
    name: String,
    outputs: Vec<String>,
    sql_type: Option<String>,
}

/// Overrides at one level of precedence.
#[derive(Debug, Clone, Default)]
struct Layer {
    roles: BTreeMap<String, String>,
    filter: Option<String>,
    row_where: Option<String>,
}

struct Lowering<'a> {
    doc: &'a FlatOutputSpec,
    sources: BTreeMap<String, SourceDefaults>,
    metrics: BTreeMap<String, (String, MetricDef)>,
    dim_types: BTreeMap<String, String>,
    layout: Layout,
    row_family_column: Option<String>,
    /// Listed entries by lower-case column name, for KPI components that name them.
    listed: BTreeMap<String, usize>,
}

/// Lower a flat spec (with the catalog of its semantic repository, when it has one) into the
/// [`OutputSpec`] that plans it. Every error names fields by position and the sources, metrics,
/// roles and columns involved, never a value.
pub fn flat_output_spec(
    doc: &FlatOutputSpec,
    catalog: Option<&SemanticCatalog>,
) -> Result<OutputSpec, SemanticError> {
    match (&doc.spec, doc.version) {
        (None, None) => {
            return Err(bad(format!("spec: expected {OUTPUT_SPEC} (or version: 1)")));
        }
        (Some(s), _) if s != OUTPUT_SPEC => {
            return Err(bad(format!("spec: expected {OUTPUT_SPEC}")));
        }
        (_, Some(v)) if v != 1 => return Err(bad("version: expected 1")),
        _ => {}
    }
    if doc.measures.is_empty() {
        return Err(bad("measures: at least one measure is required"));
    }
    let mut sources = catalog.map(|c| c.sources.clone()).unwrap_or_default();
    for (name, d) in &doc.spec_defaults {
        check_source_defaults(name, d, &format!("spec_defaults.{name}"))?;
        sources.insert(name.to_lowercase(), d.clone());
    }
    let mut metrics = catalog.map(|c| c.metrics.clone()).unwrap_or_default();
    for (name, m) in &doc.metrics {
        if !is_name(name) {
            return Err(bad("metrics: metric names must be identifiers"));
        }
        if let Some(t) = &m.sql_type {
            if !is_sql_type(t) {
                return Err(bad(format!(
                    "metrics.{name}.type: expected an SQL type name"
                )));
            }
        }
        metrics.insert(name.to_lowercase(), (name.clone(), m.clone()));
    }
    let row_family_column = doc
        .row_family_column
        .clone()
        .or_else(|| catalog.and_then(|c| c.row_family_column.clone()));
    let mut low = Lowering {
        doc,
        sources,
        metrics,
        dim_types: catalog
            .map(|c| c.dimension_types.clone())
            .unwrap_or_default(),
        layout: doc
            .layout
            .or_else(|| catalog.and_then(|c| c.layout))
            .unwrap_or_default(),
        row_family_column,
        listed: BTreeMap::new(),
    };
    let products = low.run()?;
    let mut outputs: Vec<SpecOutput> = Vec::new();
    let mut lowered = Vec::new();
    for (product, branch_outputs) in products {
        outputs.extend(branch_outputs);
        lowered.push(product);
    }
    if outputs.len() > MAX_SPEC_OUTPUTS {
        return Err(bad(format!(
            "measures: the spec needs {} branches; at most {MAX_SPEC_OUTPUTS} are accepted",
            outputs.len()
        )));
    }
    Ok(OutputSpec {
        spec: OUTPUT_SPEC.to_string(),
        product: None,
        tables: doc.tables.clone(),
        outputs,
        include_outputs: Vec::new(),
        invariants: Vec::new(),
        non_semantic: doc.non_semantic.clone(),
        gaps: doc.planned.clone(),
        flat: Some(Box::new(FlatLowered {
            products: lowered,
            models: catalog.and_then(|c| c.models.clone()),
        })),
    })
}

fn entry_of(m: &FlatMeasure) -> FlatMeasureEntry {
    match m {
        FlatMeasure::Name(s) => FlatMeasureEntry {
            measure: Some(s.clone()),
            ..FlatMeasureEntry::default()
        },
        FlatMeasure::Entry(e) => (**e).clone(),
    }
}

fn and_filters(a: Option<String>, b: Option<&String>) -> Option<String> {
    match (a, b) {
        (None, None) => None,
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b.clone()),
        (Some(a), Some(b)) if a.trim() == b.trim() => Some(a),
        (Some(a), Some(b)) => Some(format!("({a}) and ({b})")),
    }
}

/// The identifiers of `expr` that name components, outside strings and qualified names, and not
/// followed by `(`: `(start, end, component index)`.
fn component_spans(expr: &str, components: &[String]) -> Vec<(usize, usize, usize)> {
    let bytes = expr.as_bytes();
    let lower: Vec<String> = components.iter().map(|c| c.to_lowercase()).collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'\'' || c == b'"' || c == b'`' {
            let quote = c;
            i += 1;
            while i < bytes.len() && bytes[i] != quote {
                if bytes[i] == b'\\' {
                    i += 1;
                }
                i += 1;
            }
            i += 1;
            continue;
        }
        if c.is_ascii_alphabetic() || c == b'_' {
            let start = i;
            // a dotted name: ident(.ident)*
            let mut end = i;
            loop {
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
                {
                    end += 1;
                }
                if end + 1 < bytes.len()
                    && bytes[end] == b'.'
                    && (bytes[end + 1].is_ascii_alphabetic() || bytes[end + 1] == b'_')
                {
                    end += 1;
                    continue;
                }
                break;
            }
            let qualified = start > 0 && bytes[start - 1] == b'.';
            let mut k = end;
            while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                k += 1;
            }
            let call = k < bytes.len() && bytes[k] == b'(';
            if !qualified && !call {
                let word = expr[start..end].to_lowercase();
                if let Some(idx) = lower.iter().position(|c| *c == word) {
                    out.push((start, end, idx));
                }
            }
            i = end;
            continue;
        }
        if c.is_ascii_digit() {
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.') {
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    out
}

impl Lowering<'_> {
    fn metric(&self, name: &str) -> Option<&(String, MetricDef)> {
        self.metrics.get(&name.trim().to_lowercase())
    }

    fn read_override(&self, name: &str) -> Option<&ReadOverride> {
        self.doc
            .reads
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name.trim()))
            .map(|(_, v)| v)
    }

    fn defaults(&self, source: &str) -> Option<&SourceDefaults> {
        self.sources.get(&source.to_lowercase())
    }

    /// An atomic read of `measure` on `source`, with the layers applied lowest first; `inherited`
    /// roles apply only to role families the source declares.
    #[allow(clippy::too_many_arguments)]
    fn atomic(
        &self,
        reference: &str,
        source: &str,
        measure: &str,
        layers: &[Layer],
        inherited: &BTreeMap<String, String>,
        sql_type: Option<String>,
        aggregation: Option<Aggregation>,
        nullable: bool,
        at: &str,
    ) -> Result<Leaf, SemanticError> {
        if !is_name(source) {
            return Err(bad(format!(
                "{at}: the source of {reference} must be a Malloy source name"
            )));
        }
        if !is_path(measure) {
            return Err(bad(format!(
                "{at}: {reference} must name a measure of {source} (name or join.name)"
            )));
        }
        let defaults = self.defaults(source);
        let declared = defaults.map(|d| &d.roles);
        let mut roles: BTreeMap<String, String> = BTreeMap::new();
        let mut filter: Option<String> = None;
        let mut row_where: Vec<String> = Vec::new();
        if let Some(f) = defaults.and_then(|d| d.filter.clone()) {
            row_where.push(f);
        }
        // inherited roles sit just above the metric's own layer
        let apply_roles = |roles: &mut BTreeMap<String, String>,
                           layer: &BTreeMap<String, String>,
                           strict: bool|
         -> Result<(), SemanticError> {
            for (fam, role) in layer {
                let fam_l = fam.to_lowercase();
                let Some(family) = declared.and_then(|r| {
                    r.iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(&fam_l))
                        .map(|(_, v)| v)
                }) else {
                    if !strict {
                        continue;
                    }
                    let known: Vec<&str> = declared
                        .map(|r| r.keys().map(String::as_str).collect())
                        .unwrap_or_default();
                    return Err(bad(format!(
                        "{at}.roles.{fam}: source {source} declares no {fam} role family (declared: {})",
                        if known.is_empty() {
                            "none".to_string()
                        } else {
                            known.join(", ")
                        }
                    )));
                };
                let Some(chosen) = family
                    .allowed
                    .keys()
                    .find(|k| k.eq_ignore_ascii_case(role.trim()))
                else {
                    if !strict {
                        continue;
                    }
                    let allowed: Vec<&str> = family.allowed.keys().map(String::as_str).collect();
                    return Err(bad(format!(
                        "{at}.roles.{fam}: {role} is not an allowed {fam} role of {source} (allowed: {})",
                        allowed.join(", ")
                    )));
                };
                roles.insert(fam_l, chosen.clone());
            }
            Ok(())
        };
        for (i, layer) in layers.iter().enumerate() {
            if i == 1 {
                apply_roles(&mut roles, inherited, false)?;
            }
            apply_roles(&mut roles, &layer.roles, true)?;
            filter = and_filters(filter, layer.filter.as_ref());
            if let Some(rw) = &layer.row_where {
                if rw.trim().is_empty() {
                    return Err(bad(format!("{at}.row_where: empty filter")));
                }
                if !row_where.iter().any(|x| x.trim() == rw.trim()) {
                    row_where.push(rw.clone());
                }
            }
        }
        if layers.len() < 2 {
            apply_roles(&mut roles, inherited, false)?;
        }
        if filter.as_deref().is_some_and(|f| f.trim().is_empty()) {
            return Err(bad(format!("{at}.where: empty filter")));
        }
        // every declared role family takes its default unless chosen
        if let Some(declared) = declared {
            for (fam, family) in declared {
                roles
                    .entry(fam.to_lowercase())
                    .or_insert_with(|| family.default.clone());
            }
        }
        Ok(Leaf {
            read: Read {
                source: source.to_lowercase(),
                measure: measure.to_string(),
                filter,
                roles,
                row_where,
            },
            source_name: source.to_string(),
            reference: reference.to_string(),
            sql_type,
            aggregation: aggregation.unwrap_or_default(),
            nullable,
        })
    }

    /// Resolve a reference (metric, `SOURCE.MEASURE`, a measure of `kpi_source`, or a listed
    /// column) to a leaf or a KPI expansion.
    fn resolve(
        &self,
        reference: &str,
        kpi_source: Option<&str>,
        inherited: &BTreeMap<String, String>,
        entry: Option<&FlatMeasureEntry>,
        at: &str,
        stack: &mut Vec<String>,
    ) -> Result<ColumnDef, SemanticError> {
        let reference = reference.trim();
        if reference.is_empty() {
            return Err(bad(format!("{at}: empty measure reference")));
        }
        let reads = self.read_override(reference);
        let entry_layer = entry.map(|e| Layer {
            roles: e.roles.clone(),
            filter: e.filter.clone(),
            row_where: e.row_where.clone(),
        });
        let reads_layer = reads.map(|r| Layer {
            roles: r.roles.clone(),
            filter: r.filter.clone(),
            row_where: r.row_where.clone(),
        });
        if let Some((name, metric)) = self.metric(reference) {
            if metric.kind == Some(MeasureKind::Kpi) || !metric.components.is_empty() {
                let mut roles = inherited.clone();
                for layer in [&reads_layer, &entry_layer].into_iter().flatten() {
                    roles.extend(layer.roles.clone());
                }
                return self
                    .kpi(
                        name,
                        &metric.measure,
                        &metric.components,
                        metric.source.as_deref().or(kpi_source),
                        &roles,
                        at,
                        stack,
                    )
                    .map(ColumnDef::Kpi);
            }
            let Some(source) = metric.source.as_deref() else {
                return Err(bad(format!("{at}: metric {name} names no source")));
            };
            let mut layers = vec![Layer {
                roles: metric.roles.clone(),
                filter: metric.filter.clone(),
                row_where: metric.row_where.clone(),
            }];
            layers.extend(reads_layer);
            layers.extend(entry_layer);
            return self
                .atomic(
                    name,
                    source,
                    &metric.measure,
                    &layers,
                    inherited,
                    entry
                        .and_then(|e| e.sql_type.clone())
                        .or_else(|| metric.sql_type.clone()),
                    entry.and_then(|e| e.aggregation).or(metric.aggregation),
                    entry.is_some_and(|e| e.nullable) || metric.nullable,
                    at,
                )
                .map(ColumnDef::Atomic);
        }
        let mut layers = vec![Layer::default()];
        layers.extend(reads_layer);
        layers.extend(entry_layer);
        if let Some((source, measure)) = reference.split_once('.') {
            return self
                .atomic(
                    reference,
                    source.trim(),
                    measure.trim(),
                    &layers,
                    inherited,
                    entry.and_then(|e| e.sql_type.clone()),
                    entry.and_then(|e| e.aggregation),
                    entry.is_some_and(|e| e.nullable),
                    at,
                )
                .map(ColumnDef::Atomic);
        }
        if entry.is_none() {
            if let Some(&idx) = self.listed.get(&reference.to_lowercase()) {
                let listed = entry_of(&self.doc.measures[idx]);
                return self.entry_def(&listed, &format!("measures[{idx}]"), stack);
            }
        }
        if let Some(source) = kpi_source {
            return self
                .atomic(
                    reference,
                    source,
                    reference,
                    &layers,
                    inherited,
                    entry.and_then(|e| e.sql_type.clone()),
                    entry.and_then(|e| e.aggregation),
                    entry.is_some_and(|e| e.nullable),
                    at,
                )
                .map(ColumnDef::Atomic);
        }
        Err(bad(format!(
            "{at}: {reference} is neither SOURCE.MEASURE nor a metric of the spec or its catalog"
        )))
    }

    /// Expand a KPI: every component resolved (recursively), substituted into the expression.
    #[allow(clippy::too_many_arguments)]
    fn kpi(
        &self,
        name: &str,
        expr: &str,
        components: &[String],
        source: Option<&str>,
        roles: &BTreeMap<String, String>,
        at: &str,
        stack: &mut Vec<String>,
    ) -> Result<Expanded, SemanticError> {
        if stack.iter().any(|s| s.eq_ignore_ascii_case(name)) {
            let mut cycle: Vec<String> = stack.clone();
            cycle.push(name.to_string());
            let start = cycle
                .iter()
                .position(|s| s.eq_ignore_ascii_case(name))
                .unwrap_or(0);
            return Err(bad(format!(
                "{at}: KPI cycle {}",
                cycle[start..].join(" -> ")
            )));
        }
        if stack.len() >= MAX_DEPTH {
            return Err(bad(format!(
                "{at}: KPI {name} nests deeper than {MAX_DEPTH} levels"
            )));
        }
        if components.is_empty() {
            return Err(bad(format!("{at}: KPI {name} lists no components")));
        }
        if !validate_readonly_expr(expr) {
            return Err(bad(format!(
                "{at}: the expression of KPI {name} must be a read-only SQL expression"
            )));
        }
        if let Some(s) = source {
            if !is_name(s) {
                return Err(bad(format!(
                    "{at}: the source of KPI {name} must be a name"
                )));
            }
        }
        stack.push(name.to_string());
        let mut resolved: Vec<ColumnDef> = Vec::with_capacity(components.len());
        for c in components {
            resolved.push(self.resolve(c, source, roles, None, at, stack)?);
        }
        stack.pop();
        let spans = component_spans(expr, components);
        let used: BTreeSet<usize> = spans.iter().map(|(_, _, i)| *i).collect();
        if let Some(missing) = (0..components.len()).find(|i| !used.contains(i)) {
            return Err(bad(format!(
                "{at}: component {} of KPI {name} does not appear in its expression",
                components[missing]
            )));
        }
        let mut parts = Vec::new();
        let mut leaves: Vec<Leaf> = Vec::new();
        let mut leaf_of: BTreeMap<usize, Vec<Part>> = BTreeMap::new();
        for (i, def) in resolved.into_iter().enumerate() {
            match def {
                ColumnDef::Atomic(leaf) => {
                    leaves.push(leaf);
                    leaf_of.insert(i, vec![Part::Leaf(leaves.len() - 1)]);
                }
                ColumnDef::Kpi(sub) => {
                    let offset = leaves.len();
                    leaves.extend(sub.leaves);
                    let mut p = vec![Part::Text("(".into())];
                    p.extend(sub.parts.into_iter().map(|x| match x {
                        Part::Leaf(n) => Part::Leaf(n + offset),
                        t => t,
                    }));
                    p.push(Part::Text(")".into()));
                    leaf_of.insert(i, p);
                }
            }
        }
        let mut last = 0;
        for (start, end, idx) in spans {
            if start > last {
                parts.push(Part::Text(expr[last..start].to_string()));
            }
            parts.extend(leaf_of[&idx].iter().cloned());
            last = end;
        }
        if last < expr.len() {
            parts.push(Part::Text(expr[last..].to_string()));
        }
        Ok(Expanded { parts, leaves })
    }

    /// The definition of one listed entry.
    fn entry_def(
        &self,
        e: &FlatMeasureEntry,
        at: &str,
        stack: &mut Vec<String>,
    ) -> Result<ColumnDef, SemanticError> {
        let Some(reference) = e.measure.as_deref() else {
            return Err(bad(format!("{at}.measure: required")));
        };
        if !e.components.is_empty()
            || (e.kind == Some(MeasureKind::Kpi) && self.metric(reference).is_none())
        {
            let Some(name) = e.name.as_deref() else {
                return Err(bad(format!("{at}.as: an inline KPI needs a column name")));
            };
            if e.components.is_empty() {
                return Err(bad(format!(
                    "{at}.components: an inline KPI needs components"
                )));
            }
            let mut roles = BTreeMap::new();
            if let Some(r) = self.read_override(name) {
                roles.extend(r.roles.clone());
            }
            roles.extend(e.roles.clone());
            if e.filter.is_some() || e.row_where.is_some() {
                return Err(bad(format!(
                    "{at}: a KPI takes no where or row_where; filter its components"
                )));
            }
            return self
                .kpi(
                    name,
                    reference,
                    &e.components,
                    e.source.as_deref(),
                    &roles,
                    at,
                    stack,
                )
                .map(ColumnDef::Kpi);
        }
        if e.kind == Some(MeasureKind::Atomic) && !e.components.is_empty() {
            return Err(bad(format!("{at}.components: only a KPI has components")));
        }
        let def = self.resolve(
            reference,
            e.source.as_deref(),
            &BTreeMap::new(),
            Some(e),
            at,
            stack,
        )?;
        if e.kind == Some(MeasureKind::Kpi) && matches!(def, ColumnDef::Atomic(_)) {
            return Err(bad(format!("{at}.kind: {reference} is not a KPI")));
        }
        if let ColumnDef::Kpi(_) = &def {
            if e.filter.is_some() || e.row_where.is_some() {
                return Err(bad(format!(
                    "{at}: a KPI takes no where or row_where; filter its components"
                )));
            }
            if e.kind == Some(MeasureKind::Atomic) {
                return Err(bad(format!("{at}.kind: {reference} is a KPI")));
            }
        }
        Ok(def)
    }

    fn run(&mut self) -> Result<Vec<(ProductReport, Vec<SpecOutput>)>, SemanticError> {
        let doc = self.doc;
        // targets
        let default_table = doc.product.clone().unwrap_or_else(|| "product".to_string());
        let targets: Vec<FlatTarget> = if doc.outputs.is_empty() {
            vec![FlatTarget {
                table: default_table,
                ..FlatTarget::default()
            }]
        } else {
            doc.outputs.clone()
        };
        let mut seen = BTreeSet::new();
        for (i, t) in targets.iter().enumerate() {
            let at = format!("outputs[{i}]");
            if !is_table_name(&t.table) {
                return Err(bad(format!(
                    "{at}.table: expected table or dataset.table of letters, digits and _"
                )));
            }
            if !seen.insert(t.table.to_lowercase()) {
                return Err(bad(format!("{at}.table: repeated")));
            }
            if let Some(c) = &t.row_family_column {
                if !is_name(c) {
                    return Err(bad(format!(
                        "{at}.row_family_column: expected an identifier"
                    )));
                }
            }
            for (j, c) in t.cluster_by.iter().enumerate() {
                if !is_name(c) {
                    return Err(bad(format!("{at}.cluster_by[{j}]: expected a column name")));
                }
            }
            for (j, f) in t.filters.iter().enumerate() {
                if !validate_readonly_expr(f) {
                    return Err(bad(format!(
                        "{at}.filters[{j}]: must be a read-only SQL predicate without subqueries"
                    )));
                }
            }
        }
        if let Some(c) = &self.row_family_column {
            if !is_name(c) {
                return Err(bad("row_family_column: expected an identifier"));
            }
        }
        let check_outputs = |outputs: &[String], at: &str| -> Result<(), SemanticError> {
            for (j, o) in outputs.iter().enumerate() {
                if !targets.iter().any(|t| t.table.eq_ignore_ascii_case(o)) {
                    return Err(bad(format!("{at}.outputs[{j}]: not a table of outputs")));
                }
            }
            Ok(())
        };
        // dimensions
        let mut dims: Vec<Dim> = Vec::new();
        for (i, d) in doc.dimensions.iter().enumerate() {
            let at = format!("dimensions[{i}]");
            let (conformed, name, outputs, sql_type) = match d {
                FlatDimension::Name(n) => (n.clone(), None, Vec::new(), None),
                FlatDimension::Entry(e) => (
                    e.dimension.clone(),
                    e.name.clone(),
                    e.outputs.clone(),
                    e.sql_type.clone(),
                ),
            };
            if !is_path(&conformed) {
                return Err(bad(format!("{at}: expected a dimension name or path")));
            }
            let name = name.unwrap_or_else(|| {
                conformed
                    .rsplit('.')
                    .next()
                    .unwrap_or(&conformed)
                    .to_string()
            });
            if !is_name(&name) {
                return Err(bad(format!("{at}.as: expected a column name")));
            }
            if let Some(t) = &sql_type {
                if !is_sql_type(t) {
                    return Err(bad(format!("{at}.type: expected an SQL type name")));
                }
            }
            check_outputs(&outputs, &at)?;
            let sql_type = sql_type
                .or_else(|| self.dim_types.get(&conformed.to_lowercase()).cloned())
                .or_else(|| self.dim_types.get(&name.to_lowercase()).cloned());
            dims.push(Dim {
                conformed,
                name,
                outputs,
                sql_type,
            });
        }
        // measures
        for (i, m) in doc.measures.iter().enumerate() {
            let e = entry_of(m);
            let col = e.name.clone().or_else(|| {
                e.measure
                    .as_deref()
                    .map(|r| r.rsplit('.').next().unwrap_or(r).trim().to_string())
            });
            if let Some(col) = col {
                self.listed.entry(col.to_lowercase()).or_insert(i);
            }
        }
        let mut columns: Vec<Column> = Vec::new();
        for (i, m) in doc.measures.iter().enumerate() {
            let at = format!("measures[{i}]");
            let e = entry_of(m);
            if let Some(t) = &e.sql_type {
                if !is_sql_type(t) {
                    return Err(bad(format!("{at}.type: expected an SQL type name")));
                }
            }
            check_outputs(&e.outputs, &at)?;
            let mut stack = Vec::new();
            let def = self.entry_def(&e, &at, &mut stack)?;
            let reference = e.measure.clone().unwrap_or_default();
            let name = match (&e.name, &def) {
                (Some(n), _) => n.clone(),
                (None, ColumnDef::Atomic(_)) | (None, ColumnDef::Kpi(_)) => reference
                    .rsplit('.')
                    .next()
                    .unwrap_or(&reference)
                    .trim()
                    .to_string(),
            };
            if !is_name(&name) {
                return Err(bad(format!("{at}.as: expected a column name")));
            }
            let (sql_type, aggregation, nullable) = match &def {
                ColumnDef::Atomic(l) => (
                    l.sql_type.clone(),
                    e.aggregation.or(Some(l.aggregation)),
                    l.nullable,
                ),
                ColumnDef::Kpi(_) => {
                    let metric = self.metric(&reference).map(|(_, m)| m);
                    (
                        e.sql_type
                            .clone()
                            .or_else(|| metric.and_then(|m| m.sql_type.clone())),
                        e.aggregation.or_else(|| metric.and_then(|m| m.aggregation)),
                        e.nullable || metric.is_some_and(|m| m.nullable),
                    )
                }
            };
            columns.push(Column {
                name,
                def,
                outputs: e.outputs.clone(),
                nullable,
                sql_type,
                aggregation,
                reference: if e.components.is_empty() {
                    Some(reference)
                } else {
                    None
                },
            });
        }
        // invariants
        let mut invariants: Vec<(InvariantSpec, Vec<String>)> = Vec::new();
        for (i, inv) in doc.invariants.iter().enumerate() {
            let at = format!("invariants[{i}]");
            let (condition, name, outputs, description) = match inv {
                FlatInvariant::Condition(c) => (c.clone(), None, Vec::new(), None),
                FlatInvariant::Entry(e) => (
                    e.condition.clone(),
                    e.name.clone(),
                    e.outputs.clone(),
                    e.description.clone(),
                ),
            };
            if !validate_readonly_expr(&condition) {
                return Err(bad(format!(
                    "{at}.condition: must be a valid read-only SQL predicate without subqueries"
                )));
            }
            check_outputs(&outputs, &at)?;
            invariants.push((
                InvariantSpec {
                    name: name.unwrap_or_else(|| format!("invariant_{}", i + 1)),
                    condition,
                    row_kind: None,
                    description,
                },
                outputs,
            ));
        }
        super::validate_exclusions(&doc.planned, "planned")?;
        super::validate_exclusions(&doc.non_semantic, "non_semantic")?;
        let applies = |outputs: &[String], t: &FlatTarget| {
            outputs.is_empty() || outputs.iter().any(|o| o.eq_ignore_ascii_case(&t.table))
        };
        let mut out = Vec::new();
        for target in &targets {
            let t_dims: Vec<&Dim> = dims
                .iter()
                .filter(|d| applies(&d.outputs, target))
                .collect();
            let t_cols: Vec<&Column> = columns
                .iter()
                .filter(|c| applies(&c.outputs, target))
                .collect();
            if t_cols.is_empty() {
                return Err(bad(format!(
                    "outputs: the table {} gets no measure",
                    target.table
                )));
            }
            let t_invariants: Vec<InvariantSpec> = invariants
                .iter()
                .filter(|(_, o)| applies(o, target))
                .map(|(i, _)| i.clone())
                .collect();
            out.push(self.product(target, &t_dims, &t_cols, t_invariants)?);
        }
        Ok(out)
    }

    /// The conformed dimensions of `t_dims` on the source of `leaf`: a path, or none.
    fn mapping(&self, leaf: &Leaf, t_dims: &[&Dim]) -> Vec<Option<String>> {
        let defaults = self.defaults(&leaf.read.source);
        t_dims
            .iter()
            .map(|d| {
                let key = d.conformed.to_lowercase();
                if let Some(defaults) = defaults {
                    for (fam, role) in &leaf.read.roles {
                        let binding = defaults
                            .roles
                            .iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case(fam))
                            .and_then(|(_, f)| f.allowed.get(role))
                            .and_then(|b| {
                                b.iter()
                                    .find(|(k, _)| {
                                        k.to_lowercase() == key && k.as_str() != "description"
                                    })
                                    .map(|(_, v)| v.clone())
                            });
                        if binding.is_some() {
                            return binding;
                        }
                    }
                    if let Some(p) = defaults
                        .dimensions
                        .iter()
                        .find(|(k, _)| k.to_lowercase() == key)
                        .map(|(_, v)| v.clone())
                    {
                        return Some(p);
                    }
                    if !defaults.dimensions.is_empty() {
                        return None;
                    }
                }
                Some(d.conformed.clone())
            })
            .collect()
    }

    fn row_family_of(&self, source: &str) -> String {
        self.defaults(source)
            .and_then(|d| d.row_family.clone())
            .unwrap_or_else(|| source.to_uppercase())
    }

    fn product(
        &self,
        target: &FlatTarget,
        t_dims: &[&Dim],
        t_cols: &[&Column],
        invariants: Vec<InvariantSpec>,
    ) -> Result<(ProductReport, Vec<SpecOutput>), SemanticError> {
        let doc = self.doc;
        let layout = target.layout.unwrap_or(self.layout);
        // the leaves: listed atomic columns, then the KPI components they do not already read
        let mut by_read: BTreeMap<Read, String> = BTreeMap::new();
        let mut leaves: Vec<(String, bool, Leaf)> = Vec::new();
        for c in t_cols {
            if let ColumnDef::Atomic(l) = &c.def {
                by_read
                    .entry(l.read.clone())
                    .or_insert_with(|| c.name.clone());
                let mut l = l.clone();
                l.nullable = c.nullable;
                if c.sql_type.is_some() {
                    l.sql_type = c.sql_type.clone();
                }
                leaves.push((c.name.clone(), false, l));
            }
        }
        let mut names: BTreeSet<String> = BTreeSet::new();
        let rf_candidate = target
            .row_family_column
            .clone()
            .or_else(|| self.row_family_column.clone())
            .unwrap_or_else(|| DEFAULT_ROW_FAMILY_COLUMN.to_string());
        for d in t_dims {
            if !names.insert(d.name.to_lowercase()) {
                return Err(bad(format!(
                    "dimensions: the column {} of {} repeats",
                    d.name, target.table
                )));
            }
        }
        for c in t_cols {
            if !names.insert(c.name.to_lowercase()) {
                return Err(bad(format!(
                    "measures: the column {} of {} repeats",
                    c.name, target.table
                )));
            }
        }
        let mut kpis: Vec<(String, String, Vec<String>)> = Vec::new(); // name, expression, components
        for c in t_cols {
            if let ColumnDef::Kpi(exp) = &c.def {
                let mut cols: Vec<String> = Vec::new();
                for leaf in &exp.leaves {
                    let col = match by_read.get(&leaf.read) {
                        Some(n) => n.clone(),
                        None => {
                            let base: String = format!(
                                "_kpi_{}",
                                leaf.reference
                                    .chars()
                                    .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
                                    .collect::<String>()
                                    .to_lowercase()
                            );
                            let mut n = base.clone();
                            let mut k = 1;
                            while names.contains(&n.to_lowercase()) {
                                k += 1;
                                n = format!("{base}_{k}");
                            }
                            names.insert(n.to_lowercase());
                            by_read.insert(leaf.read.clone(), n.clone());
                            leaves.push((n.clone(), true, leaf.clone()));
                            n
                        }
                    };
                    cols.push(col);
                }
                let mut expr = String::new();
                for p in &exp.parts {
                    match p {
                        Part::Text(t) => expr.push_str(t),
                        Part::Leaf(n) => expr.push_str(&cols[*n]),
                    }
                }
                let expr = expr.trim().to_string();
                if !validate_readonly_expr(&expr) {
                    return Err(bad(format!(
                        "measures: the expanded expression of KPI {} is not read-only SQL",
                        c.name
                    )));
                }
                let mut uniq: Vec<String> = Vec::new();
                for col in cols {
                    if !uniq.contains(&col) {
                        uniq.push(col);
                    }
                }
                kpis.push((c.name.clone(), expr, uniq));
            }
        }
        // batches
        struct Batch {
            key: (
                String,
                String,
                Vec<Option<String>>,
                BTreeMap<String, String>,
                Vec<String>,
            ),
            source_name: String,
            row_family: String,
            mapping: Vec<Option<String>>,
            roles: BTreeMap<String, String>,
            row_where: Vec<String>,
            measures: Vec<BranchMeasure>,
        }
        let mut batches: Vec<Batch> = Vec::new();
        for (col, hidden, leaf) in &leaves {
            let mapping = self.mapping(leaf, t_dims);
            let rf = self.row_family_of(&leaf.source_name);
            let mut rw = leaf.read.row_where.clone();
            rw.sort();
            let key = (
                leaf.read.source.clone(),
                rf.clone(),
                mapping.clone(),
                leaf.read.roles.clone(),
                rw,
            );
            let text = match &leaf.read.filter {
                Some(f) => format!("{} {{ where: {f} }}", leaf.read.measure),
                None => leaf.read.measure.clone(),
            };
            let measure = BranchMeasure {
                column: col.clone(),
                hidden: *hidden,
                measure: leaf.read.measure.clone(),
                filtered: leaf.read.filter.is_some(),
                sql_type: leaf.sql_type.clone(),
                expr: None,
                additivity: None,
                reason: None,
                text,
                nullable: leaf.nullable,
                parts: Vec::new(),
            };
            match batches.iter_mut().find(|b| b.key == key) {
                Some(b) => b.measures.push(measure),
                None => batches.push(Batch {
                    key,
                    source_name: leaf.source_name.clone(),
                    row_family: rf,
                    mapping,
                    roles: leaf.read.roles.clone(),
                    row_where: leaf.read.row_where.clone(),
                    measures: vec![measure],
                }),
            }
        }
        // branch names: the row family, then its non-default roles, then a number
        let mut taken: BTreeSet<String> = BTreeSet::new();
        let mut branch_names: Vec<String> = Vec::new();
        for b in &batches {
            let mut name = b.row_family.clone();
            if taken.contains(&name.to_lowercase()) {
                let defaults = self.defaults(&b.source_name);
                let suffix: Vec<String> = b
                    .roles
                    .iter()
                    .filter(|(fam, role)| {
                        defaults
                            .and_then(|d| d.roles.iter().find(|(k, _)| k.eq_ignore_ascii_case(fam)))
                            .is_some_and(|(_, f)| !f.default.eq_ignore_ascii_case(role))
                    })
                    .map(|(_, role)| role.to_uppercase())
                    .collect();
                if !suffix.is_empty() {
                    name = format!("{}_{}", b.row_family, suffix.join("_"));
                }
                let base = name.clone();
                let mut k = 1;
                while taken.contains(&name.to_lowercase()) {
                    k += 1;
                    name = format!("{base}_{k}");
                }
            }
            taken.insert(name.to_lowercase());
            branch_names.push(name);
        }
        let product_name = doc.product.clone().unwrap_or_else(|| target.table.clone());
        let mut branches: Vec<ProductBranch> = Vec::new();
        let mut outputs: Vec<SpecOutput> = Vec::new();
        for (b, name) in batches.iter().zip(&branch_names) {
            let id = format!("{}.{}", target.table, name.to_lowercase());
            let mut group_by: Vec<String> = Vec::new();
            for p in b.mapping.iter().flatten() {
                if !group_by.iter().any(|g| g.eq_ignore_ascii_case(p)) {
                    group_by.push(p.clone());
                }
            }
            outputs.push(SpecOutput {
                id: id.clone(),
                source: Some(b.source_name.clone()),
                group_by,
                filters: Vec::new(),
                measures: b
                    .measures
                    .iter()
                    .map(|m| {
                        SpecMeasure::Defined(DefinedMeasure {
                            name: m.column.clone(),
                            expression: Some(m.text.clone()),
                            nullable: m.nullable,
                        })
                    })
                    .collect(),
                families: Vec::new(),
                merge: None,
                keys: Vec::new(),
                row_kind: None,
                scope: None,
                derived_columns: Vec::new(),
                non_semantic: Vec::new(),
                gaps: Vec::new(),
            });
            branches.push(ProductBranch {
                name: name.clone(),
                kind: "measures",
                output: Some(id),
                source: Some(b.source_name.clone()),
                roles: b.roles.clone(),
                row_where: b.row_where.clone(),
                dimensions: t_dims
                    .iter()
                    .zip(&b.mapping)
                    .map(|(d, p)| BranchDimension {
                        name: d.name.clone(),
                        path: p.clone(),
                        column: None,
                        merge: None,
                        rolled_up_from: None,
                        truncate: None,
                        trunc_fn: None,
                    })
                    .collect(),
                measures: b.measures.clone(),
                kpis: Vec::new(),
                merges: Vec::new(),
            });
        }
        let present = |b: &ProductBranch| -> Vec<bool> {
            b.dimensions.iter().map(|d| d.path.is_some()).collect()
        };
        // KPI placement
        let mut product_kpis: Vec<ProductKpi> = Vec::new();
        let mut derived: Vec<ProductBranch> = Vec::new();
        let mut checks: Vec<ProductCheck> = Vec::new();
        let mut notes: Vec<String> = Vec::new();
        for (name, expr, comps) in &kpis {
            let mut kb: Vec<String> = Vec::new();
            for c in comps {
                if let Some(b) = branch_of(&branches, c) {
                    if !kb.contains(&b) {
                        kb.push(b);
                    }
                }
            }
            let placement = match (layout, kb.len()) {
                (Layout::Joined, _) => "joined",
                (Layout::Stacked, 1) => {
                    if let Some(b) = branches.iter_mut().find(|b| b.name == kb[0]) {
                        b.kpis.push(name.clone());
                    }
                    "branch"
                }
                (Layout::Stacked, _) => {
                    let members: Vec<&ProductBranch> =
                        branches.iter().filter(|b| kb.contains(&b.name)).collect();
                    let dims = merged_dims(t_dims, &members);
                    let rf = format!("KPI_{}", name.to_uppercase());
                    let attrs: Vec<String> = dims
                        .iter()
                        .filter(|d| d.merge == Some("attribute"))
                        .map(|d| d.name.clone())
                        .collect();
                    if !attrs.is_empty() {
                        checks.push(ProductCheck {
                            check: "join_keys",
                            status: "unproven",
                            branches: kb.clone(),
                            detail: format!(
                                "the KPI row family {rf} merges its branches on the dimensions they all have; {} are not proved to be determined by them, so each takes the one value of its branch (MAX)",
                                attrs.join(", ")
                            ),
                        });
                    }
                    derived.push(ProductBranch {
                        name: rf,
                        kind: "kpi",
                        output: None,
                        source: None,
                        roles: BTreeMap::new(),
                        row_where: Vec::new(),
                        dimensions: dims,
                        measures: Vec::new(),
                        kpis: vec![name.clone()],
                        merges: kb.clone(),
                    });
                    "derived"
                }
            };
            product_kpis.push(ProductKpi {
                name: name.clone(),
                expression: expr.clone(),
                components: comps.clone(),
                branches: kb,
                placement,
                covered: false,
            });
        }
        branches.extend(derived);
        // joined layout: the keys every branch has
        let mut join_keys: Vec<String> = Vec::new();
        if layout == Layout::Joined {
            let members: Vec<&ProductBranch> = branches.iter().collect();
            let dims = merged_dims(t_dims, &members);
            join_keys = dims
                .iter()
                .filter(|d| d.merge == Some("key"))
                .map(|d| d.name.clone())
                .collect();
            for b in &branches {
                let extra: Vec<String> = b
                    .dimensions
                    .iter()
                    .filter(|d| d.path.is_some() && !join_keys.contains(&d.name))
                    .map(|d| d.name.clone())
                    .collect();
                if !extra.is_empty() {
                    checks.push(ProductCheck {
                        check: "join_keys",
                        status: "unproven",
                        branches: vec![b.name.clone()],
                        detail: format!(
                            "{} is grouped by {} besides the join keys ({}); its rows merge with MAX, which is sound only when the keys determine them",
                            b.name,
                            extra.join(", "),
                            if join_keys.is_empty() { "none".to_string() } else { join_keys.join(", ") }
                        ),
                    });
                }
            }
            if !branches.is_empty()
                && join_keys.is_empty()
                && dims.iter().any(|d| d.merge.is_some())
            {
                notes.push("no dimension is shared by every branch, so the joined rows cannot be keyed; the product SQL is not assembled".to_string());
            }
        }
        // columns
        let multi = branches.len() > 1;
        let rf_col = (layout == Layout::Stacked
            && (multi || target.row_family_column.is_some() || doc.row_family_column.is_some()))
        .then(|| rf_candidate.clone());
        if let Some(rf) = &rf_col {
            if names.contains(&rf.to_lowercase()) {
                return Err(bad(format!(
                    "row_family_column: {rf} is also a column of {}",
                    target.table
                )));
            }
        }
        let mut columns: Vec<ProductColumn> = Vec::new();
        if let Some(rf) = &rf_col {
            columns.push(ProductColumn {
                name: rf.clone(),
                kind: "row_family",
                sql_type: Some("STRING".to_string()),
                nullable: false,
                aggregation: None,
                reads: None,
                populated_by: branches.iter().map(|b| b.name.clone()).collect(),
            });
        }
        for (i, d) in t_dims.iter().enumerate() {
            columns.push(ProductColumn {
                name: d.name.clone(),
                kind: "dimension",
                sql_type: d.sql_type.clone(),
                nullable: false,
                aggregation: None,
                reads: Some(d.conformed.clone()),
                populated_by: branches
                    .iter()
                    .filter(|b| {
                        b.dimensions
                            .get(i)
                            .is_some_and(|x| x.path.is_some() || x.merge.is_some())
                    })
                    .map(|b| b.name.clone())
                    .collect(),
            });
        }
        for c in t_cols {
            let (kind, populated_by) = match &c.def {
                ColumnDef::Atomic(_) => (
                    "measure",
                    branch_of(&branches, &c.name).into_iter().collect(),
                ),
                ColumnDef::Kpi(_) => (
                    "kpi",
                    match layout {
                        Layout::Joined => branches.iter().map(|b| b.name.clone()).collect(),
                        Layout::Stacked => branches
                            .iter()
                            .filter(|b| b.kpis.contains(&c.name))
                            .map(|b| b.name.clone())
                            .collect(),
                    },
                ),
            };
            columns.push(ProductColumn {
                name: c.name.clone(),
                kind,
                sql_type: c.sql_type.clone(),
                nullable: c.nullable,
                aggregation: c.aggregation,
                reads: c.reference.clone(),
                populated_by,
            });
        }
        // disjointness of same-grain row families, and the structural NULL placement
        let mut assertions: Vec<String> = Vec::new();
        if layout == Layout::Stacked {
            let mut groups: Vec<(Vec<bool>, Vec<usize>)> = Vec::new();
            for (i, b) in branches.iter().enumerate() {
                let grain = if b.kind == "kpi" {
                    b.dimensions.iter().map(|d| d.merge.is_some()).collect()
                } else {
                    present(b)
                };
                match groups.iter_mut().find(|(g, _)| *g == grain) {
                    Some((_, members)) => members.push(i),
                    None => groups.push((grain, vec![i])),
                }
            }
            for (grain, members) in &groups {
                if members.len() < 2 {
                    continue;
                }
                let filled = |b: &ProductBranch| -> BTreeSet<String> {
                    b.measures
                        .iter()
                        .filter(|m| !m.hidden)
                        .map(|m| m.column.clone())
                        .chain(b.kpis.iter().cloned())
                        .collect()
                };
                let mut overlap: BTreeSet<String> = BTreeSet::new();
                for (x, &i) in members.iter().enumerate() {
                    for &j in &members[x + 1..] {
                        overlap.extend(
                            filled(&branches[i])
                                .intersection(&filled(&branches[j]))
                                .cloned(),
                        );
                    }
                }
                let grain_names: Vec<String> = t_dims
                    .iter()
                    .zip(grain)
                    .filter(|(_, p)| **p)
                    .map(|(d, _)| d.name.clone())
                    .collect();
                let names: Vec<String> =
                    members.iter().map(|&i| branches[i].name.clone()).collect();
                checks.push(if overlap.is_empty() {
                    ProductCheck {
                        check: "disjoint_measures",
                        status: "proved",
                        branches: names.clone(),
                        detail: format!(
                            "{} share the grain ({}) and give values to disjoint measure columns, so no measure is counted twice across them",
                            names.join(", "),
                            if grain_names.is_empty() { "no dimension".to_string() } else { grain_names.join(", ") }
                        ),
                    }
                } else {
                    ProductCheck {
                        check: "disjoint_measures",
                        status: "overlap",
                        branches: names.clone(),
                        detail: format!(
                            "{} share the grain and each give values to {}",
                            names.join(", "),
                            overlap.into_iter().collect::<Vec<_>>().join(", ")
                        ),
                    }
                });
            }
            let mut families: Vec<String> = Vec::new();
            for b in &branches {
                let mut nulls: Vec<String> = Vec::new();
                for (i, d) in t_dims.iter().enumerate() {
                    let has = b
                        .dimensions
                        .get(i)
                        .is_some_and(|x| x.path.is_some() || x.merge.is_some());
                    if !has {
                        nulls.push(d.name.clone());
                    }
                }
                for c in t_cols {
                    let has = b.measures.iter().any(|m| m.column == c.name && !m.hidden)
                        || b.kpis.contains(&c.name);
                    if !has {
                        nulls.push(c.name.clone());
                    }
                }
                families.push(sql_string(&b.name));
                if nulls.is_empty() {
                    continue;
                }
                let all_null = nulls
                    .iter()
                    .map(|n| format!("{n} IS NULL"))
                    .collect::<Vec<_>>()
                    .join(" AND ");
                assertions.push(match &rf_col {
                    Some(rf) => format!("{rf} <> {} OR ({all_null})", sql_string(&b.name)),
                    None => all_null,
                });
            }
            if let Some(rf) = &rf_col {
                assertions.insert(0, format!("{rf} IN ({})", families.join(", ")));
            }
        }
        // declared aggregations against the measure kinds
        for c in t_cols {
            if c.aggregation == Some(Aggregation::Ratio) {
                if let ColumnDef::Atomic(_) = c.def {
                    notes.push(format!(
                        "{} is declared a ratio but reads one measure; it is planned as the measure's own formula",
                        c.name
                    ));
                }
            }
        }
        let planned = doc.planned.clone();
        Ok((
            ProductReport {
                product: product_name,
                table: Some(target.table.clone()),
                description: target
                    .description
                    .clone()
                    .or_else(|| doc.description.clone()),
                layout,
                row_family_column: rf_col,
                columns,
                branches,
                join_keys,
                kpis: product_kpis,
                verification: checks,
                assertions,
                invariants,
                planned,
                non_semantic: doc.non_semantic.clone(),
                cluster_by: target.cluster_by.clone(),
                tags: target.tags.clone(),
                filters: target.filters.clone(),
                sql: None,
                notes,
            },
            outputs,
        ))
    }
}

/// The branch that gives `col` its value.
fn branch_of(branches: &[ProductBranch], col: &str) -> Option<String> {
    branches
        .iter()
        .find(|b| b.measures.iter().any(|m| m.column == col))
        .map(|b| b.name.clone())
}

/// The product dimensions of a row set merged from `members`: `key` when every member has it,
/// `attribute` when some do, none when none do.
fn merged_dims(t_dims: &[&Dim], members: &[&ProductBranch]) -> Vec<BranchDimension> {
    t_dims
        .iter()
        .enumerate()
        .map(|(i, d)| {
            let count = members
                .iter()
                .filter(|b| {
                    b.dimensions
                        .get(i)
                        .is_some_and(|x| x.path.is_some() || x.merge.is_some())
                })
                .count();
            BranchDimension {
                name: d.name.clone(),
                path: None,
                column: None,
                merge: if count == 0 {
                    None
                } else if count == members.len() {
                    Some("key")
                } else {
                    Some("attribute")
                },
                rolled_up_from: None,
                truncate: None,
                trunc_fn: None,
            }
        })
        .collect()
}

// ================================================================================ translation

/// Plan every branch of the flat products of `spec` and fill in, per branch, the columns of its
/// planned output and each measure's formula over them.
pub(super) fn translate_flat(
    eng: &Engine<'_>,
    acc: &mut Accumulator,
    spec: &OutputSpec,
    flat: &FlatLowered,
) -> Vec<ProductReport> {
    let mut products = flat.products.clone();
    for product in &mut products {
        for branch in &mut product.branches {
            let Some(id) = branch.output.clone() else {
                continue;
            };
            let Some(out) = spec.outputs.iter().find(|o| o.id == id) else {
                continue;
            };
            let source = out.source.clone().unwrap_or_default();
            // time-truncated dimensions are planned at their date and rolled up in the product
            let src = eng.find_source(&source).ok();
            for d in &mut branch.dimensions {
                let Some(p) = d.path.clone() else { continue };
                let ty = product
                    .columns
                    .iter()
                    .find(|c| c.name == d.name)
                    .and_then(|c| c.sql_type.clone());
                if let Some((fine, func, unit)) = truncation_of(eng, src, &p, ty.as_deref()) {
                    d.rolled_up_from = Some(fine);
                    d.truncate = Some(unit);
                    d.trunc_fn = Some(func);
                }
            }
            let fine_of = |d: &BranchDimension| d.rolled_up_from.clone().or_else(|| d.path.clone());
            let mut group_by: Vec<String> = Vec::new();
            for p in branch.dimensions.iter().filter_map(fine_of) {
                if !group_by.iter().any(|g| g.eq_ignore_ascii_case(&p)) {
                    group_by.push(p);
                }
            }
            if let Some(d) = branch
                .dimensions
                .iter()
                .find(|d| fine_of(d).is_some_and(|p| !is_path(&p)))
            {
                let reason = ReasonCode::ComputedDimension.at(format!(
                    "{} maps to an SQL expression on {source}, not a path",
                    d.name
                ));
                for m in &mut branch.measures {
                    acc.measures.push(uncovered(
                        &id,
                        None,
                        &m.column,
                        m.nullable,
                        reason.clone(),
                        Vec::new(),
                    ));
                    m.reason = Some(reason.clone());
                }
                continue;
            }
            let mut taken = BTreeSet::new();
            let result = eng.block(
                acc,
                &id,
                None,
                &id,
                &source,
                &group_by,
                &out.filters,
                &out.measures,
                &mut taken,
                &branch.row_where,
            );
            // the fine columns a truncation collapses
            let mut collapsed: BTreeSet<String> = BTreeSet::new();
            for d in &mut branch.dimensions {
                if let Some(p) = fine_of(d) {
                    if let Some(pos) = group_by.iter().position(|g| g.eq_ignore_ascii_case(&p)) {
                        d.column = result.path_cols.get(pos).map(|c| cube_col(c));
                        if d.trunc_fn.is_some() {
                            if let Some(c) = result.path_cols.get(pos) {
                                collapsed.insert(c.to_lowercase());
                            }
                        }
                    }
                }
            }
            let truncated = !collapsed.is_empty();
            for m in &mut branch.measures {
                let Some(cov) = acc
                    .measures
                    .iter()
                    .rev()
                    .find(|c| c.output == id && c.name == m.column)
                else {
                    continue;
                };
                if !cov.covered {
                    m.reason = cov.reason.clone();
                    continue;
                }
                if cov.base_table.is_some() {
                    m.reason = Some(ReasonCode::UnsupportedExpression.at(format!(
                        "{} is read from the base tables (semantic.measures[].base_table); the product SQL reads cubes only",
                        m.column
                    )));
                    continue;
                }
                m.additivity = cov.additivity;
                let formula = cov.formula.clone().unwrap_or_default();
                m.parts = Vec::new();
                let mut refused: Option<Reason> = None;
                for c in &cov.components {
                    let roll = match c.agg {
                        Agg::Sum | Agg::Count => Some("SUM"),
                        Agg::Min => Some("MIN"),
                        Agg::Max => Some("MAX"),
                        // a distinct count of the one column a truncation collapses: each finer
                        // row holds one value, and different rows different values
                        Agg::CountDistinct
                            if collapsed.len() == 1
                                && c.column
                                    .as_ref()
                                    .is_some_and(|x| collapsed.contains(&x.to_lowercase())) =>
                        {
                            Some("SUM")
                        }
                        Agg::CountDistinct | Agg::Avg => None,
                    };
                    match roll {
                        Some(r) => m.parts.push((c.name.clone(), r)),
                        None if truncated => {
                            refused = Some(ReasonCode::UnsupportedExpression.at(format!(
                                "{} is {} of a column that the truncated dimension does not collapse alone, so it cannot be rolled up from the date grain",
                                m.column,
                                if c.agg == Agg::Avg { "an average" } else { "a distinct count" }
                            )));
                        }
                        None => {}
                    }
                }
                if let Some(reason) = refused {
                    if let Some(entry) = acc
                        .measures
                        .iter_mut()
                        .rev()
                        .find(|c| c.output == id && c.name == m.column)
                    {
                        entry.covered = false;
                        entry.next_step = Some(
                            "group by the untruncated date, or aggregate the column with sum, count, min or max"
                                .to_string(),
                        );
                        entry.reason = Some(reason.clone());
                    }
                    m.reason = Some(reason);
                    continue;
                }
                if cov.components.iter().any(|c| c.cube != id) {
                    m.reason = Some(ReasonCode::UnsupportedExpression.at(format!(
                        "{} reads a joined source's cube; the product reads the branch's own cube only",
                        m.column
                    )));
                } else if formula.contains('?') || formula.is_empty() {
                    m.reason = Some(ReasonCode::UnsupportedExpression.at(format!(
                        "{} is a pick over the grain; the product SQL does not rebuild it",
                        m.column
                    )));
                } else {
                    m.expr = Some(formula);
                }
            }
        }
        // the declared aggregation of each measure against how it rolls up
        let mut checks = Vec::new();
        for col in &product.columns {
            if col.kind != "measure" {
                continue;
            }
            let Some(declared) = col.aggregation else {
                continue;
            };
            let Some((branch, m)) = product.branches.iter().find_map(|b| {
                b.measures
                    .iter()
                    .find(|m| m.column == col.name && !m.hidden)
                    .map(|m| (b, m))
            }) else {
                continue;
            };
            let Some(actual) = m.additivity else {
                continue;
            };
            let mismatch = match declared {
                Aggregation::Additive => matches!(
                    actual,
                    Additivity::Distinct
                        | Additivity::Ratio
                        | Additivity::MinMax
                        | Additivity::Decomposable
                ),
                Aggregation::DistinctWithinRow => actual != Additivity::Distinct,
                Aggregation::Ratio => actual != Additivity::Ratio,
                Aggregation::SemiAdditive | Aggregation::NonAdditive => false,
            };
            if mismatch {
                checks.push(ProductCheck {
                    check: "aggregation",
                    status: "mismatch",
                    branches: vec![branch.name.clone()],
                    detail: format!(
                        "{} is declared {} but its measure rolls up as {}",
                        col.name,
                        aggregation_name(declared),
                        additivity_name(actual)
                    ),
                });
            }
        }
        product.verification.extend(checks);
        // a KPI is covered when every component has a value
        let planned: BTreeSet<&str> = product
            .branches
            .iter()
            .flat_map(|b| b.measures.iter())
            .filter(|m| m.expr.is_some())
            .map(|m| m.column.as_str())
            .collect();
        for k in &mut product.kpis {
            k.covered = k.components.iter().all(|c| planned.contains(c.as_str()));
        }
    }
    products
}

fn aggregation_name(a: Aggregation) -> &'static str {
    match a {
        Aggregation::Additive => "additive",
        Aggregation::SemiAdditive => "semi_additive",
        Aggregation::DistinctWithinRow => "distinct_within_row",
        Aggregation::Ratio => "ratio",
        Aggregation::NonAdditive => "non_additive",
    }
}

fn additivity_name(a: Additivity) -> &'static str {
    match a {
        Additivity::Additive => "additive",
        Additivity::MinMax => "min_max",
        Additivity::Decomposable => "decomposable",
        Additivity::Distinct => "distinct",
        Additivity::Ratio => "ratio",
        Additivity::Conditional => "conditional",
        Additivity::Derived => "derived",
    }
}

// ================================================================================ SQL

/// Assemble the SQL of every flat product of `plan.semantic` from the planned outputs of its
/// branches: `stacked` products as one `UNION ALL` of row families (typed `NULL`s where a family
/// has no value, KPIs that span branches in their own row family), `joined` products as one row
/// per key. Nothing is run.
pub fn attach_product_sql(plan: &mut CubePlan) {
    let outputs = &plan.outputs;
    let Some(semantic) = plan.semantic.as_mut() else {
        return;
    };
    for product in &mut semantic.products {
        let mut notes = Vec::new();
        product.sql = product_sql(product, outputs, &mut notes);
        for n in notes {
            if !product.notes.contains(&n) {
                product.notes.push(n);
            }
        }
    }
}

fn indent(sql: &str, by: &str) -> String {
    sql.trim()
        .lines()
        .map(|l| format!("{by}{l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn product_sql(
    p: &ProductReport,
    outputs: &[PlannedOutput],
    notes: &mut Vec<String>,
) -> Option<String> {
    let typed_null = |name: &str, ty: Option<&str>| match ty {
        Some(t) => format!("CAST(NULL AS {t}) AS {name}"),
        None => format!("NULL AS {name}"),
    };
    let col_type = |name: &str| -> Option<String> {
        p.columns
            .iter()
            .find(|c| c.name == name)
            .and_then(|c| c.sql_type.clone())
    };
    let null_of = |name: &str| typed_null(name, col_type(name).as_deref());
    let dims: Vec<&ProductColumn> = p.columns.iter().filter(|c| c.kind == "dimension").collect();
    let mut ctes: Vec<String> = Vec::new();
    // the measure row set of each usable branch
    let mut rows: BTreeMap<String, String> = BTreeMap::new();
    for (i, b) in p.branches.iter().enumerate() {
        if b.kind != "measures" {
            continue;
        }
        let Some(id) = &b.output else { continue };
        let Some(out) = outputs.iter().find(|o| o.id == *id) else {
            notes.push(format!(
                "{}: no measure of the branch could be planned, so its rows are left out of the product SQL",
                b.name
            ));
            continue;
        };
        if b.dimensions
            .iter()
            .any(|d| d.path.is_some() && d.column.is_none())
        {
            notes.push(format!(
                "{}: the branch's grain could not be planned, so its rows are left out of the product SQL",
                b.name
            ));
            continue;
        }
        let branch_cte = format!("kumo_branch_{i}");
        let rows_cte = format!("kumo_rows_{i}");
        ctes.push(format!("{branch_cte} AS (\n{}\n)", indent(&out.sql, "  ")));
        // a time-truncated grain: roll the branch's rows up from the date first
        let mut from = branch_cte.clone();
        if b.dimensions.iter().any(|d| d.trunc_fn.is_some()) {
            let mut inner: Vec<String> = Vec::new();
            let mut keys: Vec<&str> = Vec::new();
            for d in &b.dimensions {
                let Some(c) = &d.column else { continue };
                inner.push(match (&d.trunc_fn, &d.truncate) {
                    (Some(f), Some(u)) => format!("{f}({c}, {u}) AS {}", d.name),
                    _ => format!("{c} AS {}", d.name),
                });
                keys.push(&d.name);
            }
            let mut seen = BTreeSet::new();
            for m in b.measures.iter().filter(|m| m.expr.is_some()) {
                for (comp, roll) in &m.parts {
                    if seen.insert(comp.clone()) {
                        inner.push(format!("{roll}({comp}) AS {comp}"));
                    }
                }
            }
            if inner.is_empty() {
                inner.push("COUNT(*) AS kumo_rows".to_string());
            }
            let group = if keys.is_empty() {
                String::new()
            } else {
                format!("\n  GROUP BY {}", keys.join(", "))
            };
            let grain_cte = format!("kumo_grain_{i}");
            ctes.push(format!(
                "{grain_cte} AS (\n  SELECT\n{}\n  FROM {branch_cte}{group}\n)",
                indent(&inner.join(",\n"), "    ")
            ));
            from = grain_cte;
        }
        let rolled = from != branch_cte;
        let mut sel: Vec<String> = Vec::new();
        for d in &b.dimensions {
            match &d.column {
                Some(_) if rolled => sel.push(d.name.clone()),
                Some(c) => sel.push(format!("{c} AS {}", d.name)),
                None => sel.push(null_of(&d.name)),
            }
        }
        for m in &b.measures {
            match &m.expr {
                Some(e) => sel.push(format!("{e} AS {}", m.column)),
                None => {
                    notes.push(format!(
                        "{}: {} is not planned, so it is NULL",
                        b.name, m.column
                    ));
                    sel.push(typed_null(
                        &m.column,
                        m.sql_type
                            .clone()
                            .or_else(|| col_type(&m.column))
                            .as_deref(),
                    ));
                }
            }
        }
        ctes.push(format!(
            "{rows_cte} AS (\n  SELECT\n{}\n  FROM {from}\n)",
            indent(&sel.join(",\n"), "    ")
        ));
        rows.insert(b.name.clone(), rows_cte);
    }
    if rows.is_empty() {
        notes.push("no branch of the product could be planned; no SQL is assembled".to_string());
        return None;
    }
    let branch = |name: &str| p.branches.iter().find(|b| b.name == name);
    let kpi_expr = |name: &str| {
        p.kpis
            .iter()
            .find(|k| k.name == name)
            .map(|k| k.expression.clone())
    };
    // a row set merged from branches: one row per key, every other column's one value
    let merged =
        |members: &[String], dims_m: &[BranchDimension], wanted: &[String]| -> Option<String> {
            let keys: Vec<&str> = dims_m
                .iter()
                .filter(|d| d.merge == Some("key"))
                .map(|d| d.name.as_str())
                .collect();
            let attrs: Vec<&str> = dims_m
                .iter()
                .filter(|d| d.merge == Some("attribute"))
                .map(|d| d.name.as_str())
                .collect();
            if keys.is_empty() && !attrs.is_empty() {
                return None;
            }
            let mut unions: Vec<String> = Vec::new();
            for m in members {
                let b = branch(m)?;
                let rows_cte = rows.get(m)?;
                let mut sel: Vec<String> = Vec::new();
                for k in &keys {
                    sel.push((*k).to_string());
                }
                for a in &attrs {
                    let has = b
                        .dimensions
                        .iter()
                        .any(|d| d.name == *a && d.path.is_some());
                    sel.push(if has { (*a).to_string() } else { null_of(a) });
                }
                for w in wanted {
                    let has = b.measures.iter().any(|x| x.column == *w);
                    sel.push(if has {
                        w.clone()
                    } else {
                        let ty = p
                            .branches
                            .iter()
                            .flat_map(|x| x.measures.iter())
                            .find(|x| x.column == *w)
                            .and_then(|x| x.sql_type.clone())
                            .or_else(|| col_type(w));
                        typed_null(w, ty.as_deref())
                    });
                }
                unions.push(format!(
                    "SELECT {} FROM {rows_cte}",
                    if sel.is_empty() {
                        "1 AS kumo_one".to_string()
                    } else {
                        sel.join(", ")
                    }
                ));
            }
            let mut outer: Vec<String> = keys.iter().map(|k| (*k).to_string()).collect();
            outer.extend(attrs.iter().map(|a| format!("MAX({a}) AS {a}")));
            outer.extend(wanted.iter().map(|w| format!("MAX({w}) AS {w}")));
            if outer.is_empty() {
                outer.push("COUNT(*) AS kumo_rows".to_string());
            }
            let group = if keys.is_empty() {
                String::new()
            } else {
                format!("\nGROUP BY {}", keys.join(", "))
            };
            Some(format!(
                "SELECT {}\nFROM (\n{}\n){group}",
                outer.join(", "),
                indent(&unions.join("\nUNION ALL\n"), "  ")
            ))
        };
    let measure_cols: Vec<&ProductColumn> = p
        .columns
        .iter()
        .filter(|c| c.kind == "measure" || c.kind == "kpi")
        .collect();
    let body = match p.layout {
        Layout::Stacked => {
            let mut selects: Vec<String> = Vec::new();
            for b in &p.branches {
                let mut sel: Vec<String> = Vec::new();
                if let Some(rf) = &p.row_family_column {
                    sel.push(format!("{} AS {rf}", sql_string(&b.name)));
                }
                let from = if b.kind == "measures" {
                    let Some(rows_cte) = rows.get(&b.name) else {
                        continue;
                    };
                    for d in &dims {
                        sel.push(d.name.clone());
                    }
                    rows_cte.clone()
                } else {
                    let wanted: Vec<String> = b
                        .kpis
                        .iter()
                        .flat_map(|k| {
                            p.kpis
                                .iter()
                                .find(|x| x.name == *k)
                                .map(|x| x.components.clone())
                                .unwrap_or_default()
                        })
                        .fold(Vec::new(), |mut acc, c| {
                            if !acc.contains(&c) {
                                acc.push(c);
                            }
                            acc
                        });
                    if b.merges.iter().any(|m| !rows.contains_key(m)) {
                        notes.push(format!(
                            "{}: a branch it merges could not be planned, so its rows are left out",
                            b.name
                        ));
                        continue;
                    }
                    let Some(m) = merged(&b.merges, &b.dimensions, &wanted) else {
                        notes.push(format!(
                            "{}: its branches share no dimension to merge on, so its rows are left out",
                            b.name
                        ));
                        continue;
                    };
                    for (d, bd) in dims.iter().zip(&b.dimensions) {
                        sel.push(if bd.merge.is_some() {
                            d.name.clone()
                        } else {
                            null_of(&d.name)
                        });
                    }
                    format!("(\n{}\n) AS kumo_merged", indent(&m, "  "))
                };
                for c in &measure_cols {
                    let own = b.measures.iter().any(|m| m.column == c.name && !m.hidden);
                    if own {
                        sel.push(c.name.clone());
                    } else if b.kpis.contains(&c.name) {
                        sel.push(format!(
                            "{} AS {}",
                            kpi_expr(&c.name).unwrap_or_else(|| "NULL".into()),
                            c.name
                        ));
                    } else {
                        sel.push(null_of(&c.name));
                    }
                }
                selects.push(format!(
                    "SELECT\n{}\nFROM {from}",
                    indent(&sel.join(",\n"), "  ")
                ));
            }
            if selects.is_empty() {
                notes.push("no row family could be assembled".to_string());
                return None;
            }
            selects.join("\nUNION ALL\n")
        }
        Layout::Joined => {
            let members: Vec<String> = p
                .branches
                .iter()
                .filter(|b| rows.contains_key(&b.name))
                .map(|b| b.name.clone())
                .collect();
            let usable: Vec<&ProductBranch> = p
                .branches
                .iter()
                .filter(|b| members.contains(&b.name))
                .collect();
            let dims_all: Vec<BranchDimension> = dims
                .iter()
                .enumerate()
                .map(|(i, d)| {
                    let count = usable
                        .iter()
                        .filter(|b| b.dimensions.get(i).is_some_and(|x| x.path.is_some()))
                        .count();
                    BranchDimension {
                        name: d.name.clone(),
                        path: None,
                        column: None,
                        merge: if count == 0 {
                            None
                        } else if count == usable.len() {
                            Some("key")
                        } else {
                            Some("attribute")
                        },
                        rolled_up_from: None,
                        truncate: None,
                        trunc_fn: None,
                    }
                })
                .collect();
            let wanted: Vec<String> = usable
                .iter()
                .flat_map(|b| b.measures.iter().map(|m| m.column.clone()))
                .collect();
            let Some(m) = merged(&members, &dims_all, &wanted) else {
                notes.push(
                    "no dimension is shared by every branch, so the joined rows cannot be keyed; no SQL is assembled"
                        .to_string(),
                );
                return None;
            };
            let mut sel: Vec<String> = Vec::new();
            for (d, bd) in dims.iter().zip(&dims_all) {
                sel.push(if bd.merge.is_some() {
                    d.name.clone()
                } else {
                    null_of(&d.name)
                });
            }
            for c in &measure_cols {
                if c.kind == "kpi" {
                    sel.push(format!(
                        "{} AS {}",
                        kpi_expr(&c.name).unwrap_or_else(|| "NULL".into()),
                        c.name
                    ));
                } else if wanted.contains(&c.name) {
                    sel.push(c.name.clone());
                } else {
                    sel.push(null_of(&c.name));
                }
            }
            format!(
                "SELECT\n{}\nFROM (\n{}\n) AS kumo_joined",
                indent(&sel.join(",\n"), "  "),
                indent(&m, "  ")
            )
        }
    };
    let body = if p.filters.is_empty() {
        body
    } else {
        format!(
            "SELECT *\nFROM (\n{}\n) AS kumo_product\nWHERE {}",
            indent(&body, "  "),
            p.filters
                .iter()
                .map(|f| format!("({})", f.trim()))
                .collect::<Vec<_>>()
                .join(" AND ")
        )
    };
    let sql = format!("WITH\n{}\n{body}", indent(&ctes.join(",\n"), "  "));
    if kumosql_sql::parser::parse_statements_strict(&sql).is_err() {
        notes.push("the assembled product SQL does not parse; it is left out".to_string());
        return None;
    }
    Some(sql)
}

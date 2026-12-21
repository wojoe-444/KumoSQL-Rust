//! Read a Malloy semantic model and an output spec as cube-plan input.
//!
//! [`parse_output_spec`] reads a `kumosql/output-spec/v1` YAML or JSON document: the outputs a
//! report needs, each naming a Malloy source (the base), its group-by paths, row filters and
//! measures. [`translate_output_spec`] reads the sources, joins, dimensions and measures of a
//! [`MalloyModel`] (from `kumosql_pipeline::malloy_model`) and turns each output into
//! [`CubeSpec`]s for [`crate::cube_plan`], plus a [`SemanticReport`]: the share of measures that
//! could be planned, and for every one that could not, a typed [`ReasonCode`].
//!
//! # What a measure maps to
//!
//! Every measure is parsed into aggregate *atoms* (`amount.sum()`, `count()`,
//! `items.qty.sum()`, `count(customer_id)`, with an optional `{ where: ... }` filter) combined by
//! `+ - * /`, numbers, other measures of the source and `pick` expressions. Each atom becomes one
//! cube measure on its **base fact**; the arithmetic is done after aggregation, at the output's
//! grain, from the rolled-up components. That makes every formula sound at every grain:
//!
//! * a **ratio** (`revenue / orders`) is planned as a numerator and a denominator, each rolled up
//!   on its own (`SUM / SUM`), never as an average of ratios; averaging a ratio measure
//!   (`rate.avg()`) is refused (`average_of_ratio`);
//! * a **`pick`** whose conditions read only group-by columns is a function of the group, so it
//!   is applied after aggregation; a condition on anything else is refused;
//! * measures **across joined sources** (`items.qty.sum()` through a `join_many`) become a family
//!   with the joined source as fact, joined back to the base on the base's key; the base's own
//!   rows (the *spine*, when the base is a dimension such as one row per entity and day) form the
//!   row set and the families are merged onto it with a left join (`left_from_base`).
//!
//! # Join plans and fan-out checks
//!
//! A group-by or filter path (`customers.regions.name`) walks joins of the base source. Every hop
//! must be `join_one` (many-to-one), read from a condition of equalities (`on a = b and ...`, or
//! `with column`, which pairs the column with the joined source's `primary_key`). A `join_many`
//! or `join_cross` hop would repeat fact rows, so it is refused (`join_fans_out`, `cross_join`);
//! an unreadable condition or a joined source that is filtered, built from SQL or not found is
//! refused with its own code. The evidence of each hop is reported: `declared_key` (the join
//! columns are the joined source's `primary_key` or a `key` of the spec), `with_primary_key` or
//! `join_one_declaration` (the model says the join matches at most one row; Malloy trusts the
//! declaration too). A chain of hops is planned as one *virtual dimension* named `a>b`, keyed by
//! the first hop's key, with its steps listed in the join plan.
//!
//! Nothing here reads a warehouse. Reasons and details name sources, aliases, columns and
//! measures, never filter values.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::Read;
use std::path::{Component as PathComponent, Path};
use std::rc::Rc;

use kumosql_pipeline::malloy_model::{MalloyJoinRecord, MalloyModel, MalloySourceRecord};
use kumosql_pipeline::schema_file::SchemaFile;
use kumosql_sql::ast::{Query, SelectItem, SetExpr, Statement, Visitor};
use kumosql_sql::parser::parse_statements_strict;
use kumosql_sql::validation::validate_readonly_query;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cube_plan::{cube_col, filter_sql};
use crate::cube_plan::{
    Agg, CubeSpec, Filter, FilterOp, JoinKey, JoinKind, JoinSpec, Measure, TableDecl,
};
use crate::malloy_serving::{CubeFilter, CubeQuery, CubeTranslator};

mod flat;

pub use flat::{
    attach_product_sql, find_semantic_catalog, flat_output_spec, is_flat_output_spec,
    load_semantic_catalog, parse_flat_document, Aggregation, BranchDimension, BranchMeasure,
    FlatDimension, FlatDimensionEntry, FlatInvariant, FlatInvariantEntry, FlatLowered, FlatMeasure,
    FlatMeasureEntry, FlatOutputSpec, FlatTarget, Layout, MeasureKind, MetricDef, ProductBranch,
    ProductCheck, ProductColumn, ProductKpi, ProductReport, ReadOverride, RoleFamily,
    SemanticCatalog, SourceDefaults, DEFAULT_ROW_FAMILY_COLUMN,
};

/// The `spec` value of every v1 output spec.
pub const OUTPUT_SPEC: &str = "kumosql/output-spec/v1";
/// The largest output spec, in UTF-8 bytes.
pub const MAX_OUTPUT_SPEC_BYTES: usize = 1024 * 1024;
/// The most outputs in one spec.
pub const MAX_SPEC_OUTPUTS: usize = 128;
/// The most split output files referenced by `include_outputs`.
pub const MAX_INCLUDE_OUTPUT_FILES: usize = 64;
/// The longest SQL expression allowed in `derived_columns`, `invariants`, or `scope`.
pub const MAX_EXPR_CHARS: usize = 4_000;
/// The deepest nesting of measures defined by other measures.
const MAX_DEPTH: usize = 8;

// ================================================================================ spec

/// A `kumosql/output-spec/v1` document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputSpec {
    /// Always [`OUTPUT_SPEC`].
    pub spec: String,
    /// Optional product-level metadata (shared grain, declared row kinds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<ProductSpec>,
    /// Optional statistics and keys per Malloy source; a `key` overrides the source's
    /// `primary_key`.
    #[serde(default)]
    pub tables: Vec<SpecTable>,
    #[serde(default)]
    pub outputs: Vec<SpecOutput>,
    /// Relative paths (YAML or JSON) to split per-family output files, resolved relative to the
    /// spec directory via [`load_output_spec`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include_outputs: Vec<String>,
    /// Declarative product-level business invariants validated as read-only SQL predicates.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invariants: Vec<InvariantSpec>,
    /// Explicit legacy or non-semantic column declarations at the product level.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub non_semantic: Vec<ExclusionSpec>,
    /// Explicit known planning gaps at the product level.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gaps: Vec<ExclusionSpec>,
    /// Set when the document was written in the flat shape (see [`flat_output_spec`]): the
    /// products its `outputs` (one per branch) are assembled into. Never read from a document.
    #[serde(skip)]
    pub flat: Option<Box<FlatLowered>>,
}

/// Shared product-level metadata for a multi-output spec.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProductSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Shared grain column names across outputs of this product. Outputs that omit a grain
    /// column default it to `NULL` in emitted SQL/SQLX.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grain: Vec<String>,
    /// Declared row kinds that outputs and invariants may reference.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub row_kinds: Vec<RowKindSpec>,
}

/// One declared row kind within a product-level output spec.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RowKindSpec {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// A declarative post-aggregation column computed from an output's measures and dimensions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DerivedColumnSpec {
    pub name: String,
    pub expr: String,
    /// Marks this derived column as allowed/expected to be `NULL`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nullable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// A declarative product-level business invariant validated as a read-only SQL boolean predicate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InvariantSpec {
    pub name: String,
    pub condition: String,
    /// When set, scopes the invariant to rows matching this `row_kind`
    /// (`NOT (row_kind = '<row_kind>') OR (<condition>)`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Explicit declaration of a non-semantic column or known gap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExclusionSpec {
    pub name: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

/// Statistics and keys of one Malloy source's table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpecTable {
    /// The Malloy source's name.
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<f64>,
    /// Columns that are unique together; replaces the source's `primary_key`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub key: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub distinct: BTreeMap<String, f64>,
}

/// One output: a single family (`source`, `group_by`, `where`, `measures`) or several `families`
/// merged with `merge`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpecOutput {
    pub id: String,
    /// The Malloy source every path and measure starts from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Paths from the source: a dimension or column, or `join.join.column`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub group_by: Vec<String>,
    /// Row filters on paths from the source (`column` is a path).
    #[serde(default, rename = "where", skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<Filter>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub measures: Vec<SpecMeasure>,
    /// Row families that share one grain, merged by `merge`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub families: Vec<SpecFamily>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge: Option<MergeKind>,
    /// Names of the shared grain columns; each family's `group_by` lists their paths in the same
    /// order. Required for `full_outer`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<String>,
    /// Optional row kind tag; must match an entry in `product.row_kinds` when declared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_kind: Option<String>,
    /// Optional scoping predicate (validated read-only SQL expression) or Malloy filter name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// Declarative post-aggregation columns computed from this output's measures and dimensions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub derived_columns: Vec<DerivedColumnSpec>,
    /// Explicit legacy or non-semantic column declarations for this output.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub non_semantic: Vec<ExclusionSpec>,
    /// Explicit known planning gaps for this output.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gaps: Vec<ExclusionSpec>,
}

/// One family of a merged output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpecFamily {
    pub name: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub group_by: Vec<String>,
    #[serde(default, rename = "where", skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<Filter>,
    pub measures: Vec<SpecMeasure>,
}

/// How the families of an output combine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeKind {
    /// One row per key of any family; each family's measures side by side (`NULL` where a family
    /// has no row).
    FullOuter,
    /// The rows of every family one after the other, a column naming the family.
    Stack,
}

/// A measure: the name of one of the source's measures (or `join.measure` of a joined source), or
/// a new one defined by an expression in Malloy's measure syntax.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SpecMeasure {
    Name(String),
    Defined(DefinedMeasure),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DefinedMeasure {
    pub name: String,
    /// Malloy measure expression; omit to reference a named measure of the source (e.g. to set
    /// `nullable: true`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expression: Option<String>,
    /// Marks this measure as allowed/expected to be `NULL` (excluded from emitted `nonNull`
    /// assertions).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nullable: bool,
}

/// An included split output file: either a bare list of outputs or `{ "outputs": [...] }`.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum IncludedOutputsFile {
    List(Vec<SpecOutput>),
    Wrapped(WrappedOutputs),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct WrappedOutputs {
    outputs: Vec<SpecOutput>,
}

/// An unusable spec or model input. The message names fields by position, never by value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticError(pub String);

impl fmt::Display for SemanticError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SemanticError {}

fn bad(message: impl Into<String>) -> SemanticError {
    SemanticError(message.into())
}

fn is_row_kind_name(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Validate a standalone SQL expression or boolean predicate as safe, read-only, single-expression
/// SQL with no subqueries, DML/DDL, or clause escaping.
pub fn validate_readonly_expr(expr: &str) -> bool {
    let trimmed = expr.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_EXPR_CHARS {
        return false;
    }
    let wrapped = format!("SELECT (\n{trimmed}\n) AS _check");
    if validate_readonly_query(&wrapped).is_err() {
        return false;
    }
    let Ok(statements) = parse_statements_strict(&wrapped) else {
        return false;
    };
    let [Statement::Query(query)] = statements.as_slice() else {
        return false;
    };
    if query.with.is_some()
        || !query.order_by.is_empty()
        || query.limit.is_some()
        || !query.pipes.is_empty()
    {
        return false;
    }
    let SetExpr::Select(sel) = &query.body else {
        return false;
    };
    if !sel.from.is_empty()
        || sel.where_clause.is_some()
        || sel.group_by.is_some()
        || sel.having.is_some()
        || sel.qualify.is_some()
        || !sel.window.is_empty()
        || sel.distinct
        || sel.select_as.is_some()
        || sel.projection.len() != 1
    {
        return false;
    }
    let SelectItem::Expr {
        alias: Some(alias), ..
    } = &sel.projection[0]
    else {
        return false;
    };
    if alias.value != "_check" {
        return false;
    }
    struct QueryCounter(usize);
    impl Visitor for QueryCounter {
        fn visit_query(&mut self, _: &Query) {
            self.0 += 1;
        }
    }
    let mut counter = QueryCounter(0);
    kumosql_sql::ast::walk_statement(&statements[0], &mut counter);
    counter.0 == 1
}

/// Check that a relative `include_outputs` entry cannot escape the spec directory lexically.
fn check_include_path(raw: &str, at: &str) -> Result<(), SemanticError> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(bad(format!("{at}: empty or invalid path")));
    }
    let normalized = raw.replace('\\', "/");
    let path = Path::new(&normalized);
    if path.is_absolute() {
        return Err(bad(format!("{at}: include path must be relative")));
    }
    for comp in path.components() {
        match comp {
            PathComponent::Normal(_) | PathComponent::CurDir => {}
            PathComponent::ParentDir | PathComponent::RootDir | PathComponent::Prefix(_) => {
                return Err(bad(format!(
                    "{at}: include path must stay within the spec directory"
                )));
            }
        }
    }
    let lower = normalized.to_ascii_lowercase();
    if !(lower.ends_with(".yaml") || lower.ends_with(".yml") || lower.ends_with(".json")) {
        return Err(bad(format!(
            "{at}: include path must end in .yaml, .yml, or .json"
        )));
    }
    Ok(())
}

/// Read and parse a `kumosql/output-spec/v1` file, resolving any `include_outputs` entries
/// relative to the file's directory with path-traversal and symlink containment checks.
///
/// Local files only; nothing is executed or written.
pub fn load_output_spec(path: &Path) -> Result<OutputSpec, SemanticError> {
    let text = read_bounded_spec_file(path, "output spec")?;
    if is_flat_output_spec(&text) {
        let spec = flat::parse_flat(&text, Some(path))?;
        validate_spec_inner(&spec, true)?;
        return Ok(spec);
    }
    let mut spec = parse_output_spec(&text)?;
    if !spec.include_outputs.is_empty() {
        let base_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let canon_base = std::fs::canonicalize(kumosql_pipeline::fs_paths::long_path(base_dir))
            .map_err(|_| bad("the output spec directory cannot be resolved"))?;
        let includes = std::mem::take(&mut spec.include_outputs);
        let mut seen = BTreeSet::new();
        for (i, raw) in includes.iter().enumerate() {
            let at = format!("include_outputs[{i}]");
            check_include_path(raw, &at)?;
            let normalized = raw.replace('\\', "/");
            if !seen.insert(normalized.clone()) {
                return Err(bad(format!("{at}: duplicate include path")));
            }
            let joined = base_dir.join(&normalized);
            let canon_target =
                std::fs::canonicalize(kumosql_pipeline::fs_paths::long_path(&joined))
                    .map_err(|_| bad(format!("{at}: included output file cannot be read")))?;
            if !canon_target.starts_with(&canon_base) {
                return Err(bad(format!(
                    "{at}: include path escapes the spec directory"
                )));
            }
            if !canon_target.is_file() {
                return Err(bad(format!("{at}: include path is not a regular file")));
            }
            let body = read_bounded_spec_file(&canon_target, &at)?;
            let extra = parse_included_outputs(&body, &at)?;
            if extra.is_empty() {
                return Err(bad(format!("{at}: included file has no outputs")));
            }
            if spec.outputs.len().saturating_add(extra.len()) > MAX_SPEC_OUTPUTS {
                return Err(bad(format!(
                    "outputs: at most {MAX_SPEC_OUTPUTS} outputs are accepted"
                )));
            }
            spec.outputs.extend(extra);
        }
    }
    validate_spec_inner(&spec, true)?;
    Ok(spec)
}

fn read_bounded_spec_file(path: &Path, label: &str) -> Result<String, SemanticError> {
    let file = kumosql_pipeline::fs_paths::open_file(path)
        .map_err(|_| bad(format!("the {label} cannot be read")))?;
    let mut text = String::new();
    file.take(MAX_OUTPUT_SPEC_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|_| bad(format!("expected a UTF-8 {label}")))?;
    if text.len() > MAX_OUTPUT_SPEC_BYTES {
        return Err(bad(format!(
            "the {label} exceeds the {MAX_OUTPUT_SPEC_BYTES}-byte limit"
        )));
    }
    Ok(text)
}

fn parse_included_outputs(text: &str, at: &str) -> Result<Vec<SpecOutput>, SemanticError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let trimmed = text.trim_start();
    let parsed: IncludedOutputsFile = if trimmed.starts_with('{') || trimmed.starts_with('[') {
        serde_json::from_str(text).map_err(|e| {
            bad(format!(
                "{at}: not a valid outputs file (line {}, column {})",
                e.line(),
                e.column()
            ))
        })?
    } else {
        serde_yaml::from_str(text).map_err(|e| {
            let loc = e
                .location()
                .map(|l| format!(" (line {}, column {})", l.line(), l.column()))
                .unwrap_or_default();
            bad(format!("{at}: not a valid outputs file{loc}"))
        })?
    };
    Ok(match parsed {
        IncludedOutputsFile::List(list) => list,
        IncludedOutputsFile::Wrapped(w) => w.outputs,
    })
}

/// Parse a JSON or YAML output spec. A syntax or shape error reports its line and column only.
///
/// A flat document ([`is_flat_output_spec`]) is lowered with [`flat_output_spec`] using only its
/// own `spec_defaults` and `metrics`; [`load_output_spec`] also reads the catalog of the semantic
/// repository the file belongs to.
pub fn parse_output_spec(text: &str) -> Result<OutputSpec, SemanticError> {
    if text.len() > MAX_OUTPUT_SPEC_BYTES {
        return Err(bad(format!(
            "the output spec exceeds the {MAX_OUTPUT_SPEC_BYTES}-byte limit"
        )));
    }
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if is_flat_output_spec(text) {
        let spec = flat::parse_flat(text, None)?;
        validate_spec_inner(&spec, false)?;
        return Ok(spec);
    }
    let spec: OutputSpec = if text.trim_start().starts_with('{') {
        serde_json::from_str(text).map_err(|e| {
            bad(format!(
                "not a {OUTPUT_SPEC} document (line {}, column {})",
                e.line(),
                e.column()
            ))
        })?
    } else {
        serde_yaml::from_str(text).map_err(|e| {
            let at = e
                .location()
                .map(|l| format!(" (line {}, column {})", l.line(), l.column()))
                .unwrap_or_default();
            bad(format!("not a {OUTPUT_SPEC} document{at}"))
        })?
    };
    validate_spec_inner(&spec, false)?;
    Ok(spec)
}

fn validate_exclusions(items: &[ExclusionSpec], prefix: &str) -> Result<(), SemanticError> {
    let mut names = BTreeSet::new();
    for (i, item) in items.iter().enumerate() {
        let at = format!("{prefix}[{i}]");
        if item.name.trim().is_empty() || !names.insert(item.name.to_lowercase()) {
            return Err(bad(format!("{at}.name: empty or repeated")));
        }
        if item.reason.trim().is_empty() {
            return Err(bad(format!("{at}.reason: empty")));
        }
    }
    Ok(())
}

fn validate_spec_inner(spec: &OutputSpec, require_resolved: bool) -> Result<(), SemanticError> {
    if spec.spec != OUTPUT_SPEC {
        return Err(bad(format!("spec: expected {OUTPUT_SPEC}")));
    }
    if spec.include_outputs.len() > MAX_INCLUDE_OUTPUT_FILES {
        return Err(bad(format!(
            "include_outputs: at most {MAX_INCLUDE_OUTPUT_FILES} files are accepted"
        )));
    }
    for (i, raw) in spec.include_outputs.iter().enumerate() {
        check_include_path(raw, &format!("include_outputs[{i}]"))?;
    }
    if require_resolved && !spec.include_outputs.is_empty() {
        return Err(bad(
            "include_outputs: call load_output_spec to resolve included output files",
        ));
    }
    if spec.outputs.is_empty() && (require_resolved || spec.include_outputs.is_empty()) {
        return Err(bad("outputs: at least one output is required"));
    }
    if spec.outputs.len() > MAX_SPEC_OUTPUTS {
        return Err(bad(format!(
            "outputs: at most {MAX_SPEC_OUTPUTS} outputs are accepted"
        )));
    }
    let mut declared_row_kinds = BTreeSet::new();
    if let Some(product) = &spec.product {
        let mut grain_seen = BTreeSet::new();
        for (i, col) in product.grain.iter().enumerate() {
            if !is_name(col) || !grain_seen.insert(col.to_lowercase()) {
                return Err(bad(format!(
                    "product.grain[{i}]: expected a unique SQL identifier"
                )));
            }
        }
        for (i, rk) in product.row_kinds.iter().enumerate() {
            if !is_row_kind_name(&rk.name) || !declared_row_kinds.insert(rk.name.to_lowercase()) {
                return Err(bad(format!(
                    "product.row_kinds[{i}].name: expected a unique identifier"
                )));
            }
        }
    }
    let mut inv_names = BTreeSet::new();
    for (i, inv) in spec.invariants.iter().enumerate() {
        let at = format!("invariants[{i}]");
        if inv.name.trim().is_empty() || !inv_names.insert(inv.name.to_lowercase()) {
            return Err(bad(format!("{at}.name: empty or repeated")));
        }
        if !validate_readonly_expr(&inv.condition) {
            return Err(bad(format!(
                "{at}.condition: must be a valid read-only SQL predicate without subqueries"
            )));
        }
        if let Some(rk) = &inv.row_kind {
            if !is_row_kind_name(rk) {
                return Err(bad(format!("{at}.row_kind: expected a valid identifier")));
            }
            if !declared_row_kinds.is_empty() && !declared_row_kinds.contains(&rk.to_lowercase()) {
                return Err(bad(format!(
                    "{at}.row_kind: not declared in product.row_kinds"
                )));
            }
        }
    }
    validate_exclusions(&spec.non_semantic, "non_semantic")?;
    validate_exclusions(&spec.gaps, "gaps")?;
    let mut ids = BTreeSet::new();
    for (i, o) in spec.outputs.iter().enumerate() {
        let at = format!("outputs[{i}]");
        if o.id.is_empty() || !ids.insert(o.id.as_str()) {
            return Err(bad(format!("{at}.id: empty or repeated")));
        }
        if let Some(rk) = &o.row_kind {
            if !is_row_kind_name(rk) {
                return Err(bad(format!("{at}.row_kind: expected a valid identifier")));
            }
            if !declared_row_kinds.is_empty() && !declared_row_kinds.contains(&rk.to_lowercase()) {
                return Err(bad(format!(
                    "{at}.row_kind: not declared in product.row_kinds"
                )));
            }
        }
        if let Some(scope) = &o.scope {
            if !validate_readonly_expr(scope) {
                return Err(bad(format!(
                    "{at}.scope: must be a valid read-only SQL predicate or filter name"
                )));
            }
        }
        let mut derived_names = BTreeSet::new();
        for (d, col) in o.derived_columns.iter().enumerate() {
            let here = format!("{at}.derived_columns[{d}]");
            if !is_name(&col.name) || !derived_names.insert(col.name.to_lowercase()) {
                return Err(bad(format!(
                    "{here}.name: expected a unique SQL identifier"
                )));
            }
            if !validate_readonly_expr(&col.expr) {
                return Err(bad(format!(
                    "{here}.expr: must be a valid read-only SQL expression without subqueries"
                )));
            }
        }
        validate_exclusions(&o.non_semantic, &format!("{at}.non_semantic"))?;
        validate_exclusions(&o.gaps, &format!("{at}.gaps"))?;
        if o.families.is_empty() {
            if o.source.as_deref().unwrap_or("").is_empty() {
                return Err(bad(format!("{at}.source: required without families")));
            }
            if o.measures.is_empty() {
                return Err(bad(format!(
                    "{at}.measures: at least one measure is required"
                )));
            }
            if o.merge.is_some() || !o.keys.is_empty() {
                return Err(bad(format!("{at}.merge: needs families")));
            }
            for (m, meas) in o.measures.iter().enumerate() {
                validate_measure(meas, &format!("{at}.measures[{m}]"))?;
            }
        } else {
            if o.source.is_some()
                || !o.group_by.is_empty()
                || !o.filters.is_empty()
                || !o.measures.is_empty()
            {
                return Err(bad(format!(
                    "{at}: families replace source, group_by, where and measures"
                )));
            }
            if o.merge.is_none() {
                return Err(bad(format!("{at}.merge: required with families")));
            }
            if o.merge == Some(MergeKind::Stack) && !o.keys.is_empty() {
                return Err(bad(format!("{at}.keys: only a full_outer merge has keys")));
            }
            let mut names = BTreeSet::new();
            for (f, fam) in o.families.iter().enumerate() {
                let here = format!("{at}.families[{f}]");
                if fam.name.is_empty() || !names.insert(fam.name.as_str()) {
                    return Err(bad(format!("{here}.name: empty or repeated")));
                }
                if fam.source.is_empty() {
                    return Err(bad(format!("{here}.source: empty")));
                }
                if fam.measures.is_empty() {
                    return Err(bad(format!(
                        "{here}.measures: at least one measure is required"
                    )));
                }
                for (m, meas) in fam.measures.iter().enumerate() {
                    validate_measure(meas, &format!("{here}.measures[{m}]"))?;
                }
            }
        }
    }
    for (i, t) in spec.tables.iter().enumerate() {
        if t.source.is_empty() {
            return Err(bad(format!("tables[{i}].source: empty")));
        }
        if t.rows.is_some_and(|r| !r.is_finite() || r < 0.0) {
            return Err(bad(format!(
                "tables[{i}].rows: expected a finite number >= 0"
            )));
        }
        if t.distinct.values().any(|d| !d.is_finite() || *d < 1.0) {
            return Err(bad(format!(
                "tables[{i}].distinct: expected finite numbers >= 1"
            )));
        }
    }
    Ok(())
}

fn validate_measure(m: &SpecMeasure, at: &str) -> Result<(), SemanticError> {
    match m {
        SpecMeasure::Name(s) if s.is_empty() => Err(bad(format!("{at}: empty measure name"))),
        SpecMeasure::Defined(d) if d.name.is_empty() => {
            Err(bad(format!("{at}.name: empty measure name")))
        }
        SpecMeasure::Defined(d) if d.expression.as_deref().is_some_and(|e| e.trim().is_empty()) => {
            Err(bad(format!("{at}.expression: empty expression")))
        }
        _ => Ok(()),
    }
}

// ================================================================================ report

/// Why a measure could not be planned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasonCode {
    /// The source is not in the model.
    UnknownSource,
    /// Several sources of the model have the name.
    AmbiguousSource,
    /// The source (or a joined one) reads no single table: it is built from SQL.
    SourceNotATable,
    /// The measure is not a measure of the source.
    UnknownMeasure,
    /// The measure's expression (or a filter) could not be read.
    ExpressionUnreadable,
    /// A function other than `sum`, `avg`, `min`, `max` and `count`.
    UnsupportedFunction,
    /// A construct the planner does not read (strings, filters on a measure reference, ...).
    UnsupportedExpression,
    /// A column outside an aggregate.
    BareColumnInMeasure,
    /// An aggregate of an expression, or of a column a dimension computes.
    ComputedArgument,
    /// A group-by or filter path reaches a dimension that is an expression.
    ComputedDimension,
    /// A group-by or filter path ends in a join, a measure or a view.
    NotADimension,
    /// A path names a join the source does not have.
    UnknownJoin,
    /// A `join_many` between the fact and a grouped or filtered attribute would repeat fact rows.
    JoinFansOut,
    /// A `join_cross` repeats fact rows.
    CrossJoin,
    /// The kind of a join could not be read.
    JoinKindUnknown,
    /// The `on` or `with` condition is not a conjunction of column equalities.
    JoinConditionUnreadable,
    /// A join column is computed by a dimension.
    JoinKeyComputed,
    /// `with column` on a joined source that states no `primary_key`.
    JoinKeyUnknown,
    /// The joined source or table could not be found.
    JoinTargetUnknown,
    /// A many-to-one joined source carries `where:` filters, which a join to a dimension cannot
    /// express.
    JoinedSourceFiltered,
    /// An aggregate of a field of a `join_one` source (Malloy's symmetric-aggregate rules apply).
    AggregateAcrossOneJoin,
    /// An aggregate path with more than one join.
    NestedAggregatePath,
    /// The join columns of a `join_many` are not a declared key of the base source, so the
    /// joined facts cannot be joined back to it.
    ReverseKeyUnknown,
    /// A filter other than comparisons of paths with literals joined by `and`.
    FilterNotRepresentable,
    /// An aggregate (such as `avg`) of a ratio measure.
    AverageOfRatio,
    /// An aggregate of another measure.
    AggregateOfMeasure,
    /// A measure defined through itself.
    CyclicMeasure,
    /// A `pick` condition reading something other than group-by columns.
    PickConditionNotOnGrain,
    /// Two tables would take the same name in one cube.
    LabelCollision,
    /// The families of a merge do not have as many group-by paths as `keys`.
    MergeKeysMismatch,
    /// A measure name repeats within the output.
    DuplicateMeasureName,
}

impl ReasonCode {
    /// Every code, in declaration order.
    pub const ALL: [ReasonCode; 31] = [
        ReasonCode::UnknownSource,
        ReasonCode::AmbiguousSource,
        ReasonCode::SourceNotATable,
        ReasonCode::UnknownMeasure,
        ReasonCode::ExpressionUnreadable,
        ReasonCode::UnsupportedFunction,
        ReasonCode::UnsupportedExpression,
        ReasonCode::BareColumnInMeasure,
        ReasonCode::ComputedArgument,
        ReasonCode::ComputedDimension,
        ReasonCode::NotADimension,
        ReasonCode::UnknownJoin,
        ReasonCode::JoinFansOut,
        ReasonCode::CrossJoin,
        ReasonCode::JoinKindUnknown,
        ReasonCode::JoinConditionUnreadable,
        ReasonCode::JoinKeyComputed,
        ReasonCode::JoinKeyUnknown,
        ReasonCode::JoinTargetUnknown,
        ReasonCode::JoinedSourceFiltered,
        ReasonCode::AggregateAcrossOneJoin,
        ReasonCode::NestedAggregatePath,
        ReasonCode::ReverseKeyUnknown,
        ReasonCode::FilterNotRepresentable,
        ReasonCode::AverageOfRatio,
        ReasonCode::AggregateOfMeasure,
        ReasonCode::CyclicMeasure,
        ReasonCode::PickConditionNotOnGrain,
        ReasonCode::LabelCollision,
        ReasonCode::MergeKeysMismatch,
        ReasonCode::DuplicateMeasureName,
    ];

    fn at(self, detail: impl Into<String>) -> Reason {
        Reason {
            code: self,
            detail: detail.into(),
        }
    }
}

/// A typed reason and what it names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reason {
    pub code: ReasonCode,
    /// Sources, aliases, columns and measures, never a value.
    pub detail: String,
}

/// How a measure rolls up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Additivity {
    /// `SUM`, `COUNT`, and sums, differences and constant multiples of them.
    Additive,
    /// `MIN`, `MAX`.
    MinMax,
    /// `AVG`, kept as a sum and a count.
    Decomposable,
    /// `COUNT DISTINCT`: rolls up only to the grain it counts at.
    Distinct,
    /// A quotient of two rolled-up components.
    Ratio,
    /// A `pick` over rolled-up components.
    Conditional,
    /// Any other arithmetic of rolled-up components.
    Derived,
}

/// Additive product-level metadata reported for one output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OutputMetaReport {
    pub output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// Shared grain columns declared in `product.grain` that this output omits (defaulted to
    /// `NULL` in emitted SQL/SQLX).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omitted_grain: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub derived_columns: Vec<DerivedColumnSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub non_semantic: Vec<ExclusionSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gaps: Vec<ExclusionSpec>,
}

/// The coverage of a spec: how much could be planned, and why the rest could not.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SemanticReport {
    /// Always [`OUTPUT_SPEC`].
    pub spec: String,
    pub measures_total: usize,
    pub measures_covered: usize,
    /// Covered measures that a planned cube holds.
    pub measures_rolled_up: usize,
    /// Covered measures whose query reads the base tables instead (`measures[].base_table`);
    /// with `measures_rolled_up` they add up to `measures_covered`.
    pub measures_from_base_table: usize,
    /// `measures_covered / measures_total`, rounded to four decimals.
    pub share_covered: f64,
    /// Every measure of the spec, in spec order.
    pub measures: Vec<MeasureCoverage>,
    /// The joins of every cube planned from the spec.
    pub join_plans: Vec<JoinPlan>,
    /// How the cubes of one output combine.
    pub merges: Vec<MergePlan>,
    /// Optional product-level metadata (shared grain, declared row kinds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<ProductSpec>,
    /// Per-output product metadata (row kind, scope, omitted grain columns, derived columns,
    /// exclusions) when declared or implied by `product.grain`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output_specs: Vec<OutputMetaReport>,
    /// Validated product-level business invariants.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invariants: Vec<InvariantSpec>,
    /// Product-level explicit non-semantic exclusions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub non_semantic: Vec<ExclusionSpec>,
    /// Product-level explicit known gaps.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gaps: Vec<ExclusionSpec>,
    /// The output products of a flat spec: layout, columns, branches, KPIs, checks and SQL.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub products: Vec<ProductReport>,
}

/// One measure of the spec.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MeasureCoverage {
    /// The spec output's id.
    pub output: String,
    /// The family name, for an output with `families`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    pub name: String,
    pub covered: bool,
    /// True when the measure entry declares `nullable: true` (excluded from `nonNull` assertions).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nullable: bool,
    /// Present exactly when the measure is not covered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<Reason>,
    /// The tables the measure is aggregated on, in order of first use.
    pub base_fact: Vec<String>,
    /// The group-by columns as `TABLE.COLUMN` of the cube.
    pub grain: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub additivity: Option<Additivity>,
    /// The arithmetic over the components, applied after aggregation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub formula: Option<String>,
    pub components: Vec<Component>,
    /// For a ratio: the components of the numerator.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub numerator: Vec<String>,
    /// For a ratio: the components of the denominator.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub denominator: Vec<String>,
    /// Set for a covered measure that no cube holds: it has no components.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_table: Option<BaseTableMeasure>,
    /// For an uncovered measure, why the `kumosql serve` translator cannot read it
    /// either; absent when it was not asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serve_refusal: Option<String>,
    /// For an uncovered measure, what to change or check.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_step: Option<String>,
}

/// A measure read from the base tables at its output's grain.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BaseTableMeasure {
    /// The output's group-by columns and the measure.
    pub sql: String,
    /// Why the measure is not rolled up from a cube.
    pub reason: Reason,
    /// What the query takes as given, as `kumosql serve` states it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub assumptions: Vec<String>,
}

/// One aggregate computed by a cube.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Component {
    /// The measure's name in the cube.
    pub name: String,
    /// The id of the cube-plan output holding it.
    pub cube: String,
    pub agg: Agg,
    /// `TABLE.COLUMN`; absent for `COUNT(*)` and for an aggregate of `expr`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    /// The SQL aggregated, over the fact table as `f`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expr: Option<String>,
}

/// The joins of one planned cube.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JoinPlan {
    /// The cube-plan output id.
    pub cube: String,
    pub fact: String,
    pub joins: Vec<DimPlan>,
}

/// One dimension joined to a cube's fact.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DimPlan {
    /// The dimension's name in the cube (`a>b` for a chain).
    pub dim: String,
    /// The aliases from the base source, as written in the spec.
    pub path: String,
    /// The columns of the dimension that identify one row, when declared.
    pub key: Vec<String>,
    /// The joins in order, each checked.
    pub steps: Vec<JoinStep>,
    /// The dimension as SQL tables and join conditions.
    pub definition: String,
}

/// One checked join.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JoinStep {
    pub from: String,
    pub alias: String,
    pub to: String,
    /// Always `many_to_one`: a join that could fan out is refused, not planned.
    pub cardinality: &'static str,
    pub on: Vec<StepColumns>,
    /// Always false for a planned join.
    pub fan_out: bool,
    /// `declared_key`, `with_primary_key`, `join_one_declaration` or `base_key_declared`.
    pub evidence: &'static str,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StepColumns {
    pub from_column: String,
    pub to_column: String,
}

/// How the cubes of one output (or family) combine into its result.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MergePlan {
    pub output: String,
    /// `left_from_base`, `full_outer` or `stack`.
    pub kind: &'static str,
    /// The shared grain: columns, or the spec's `keys`.
    pub keys: Vec<String>,
    pub cubes: Vec<MergeCube>,
    pub note: &'static str,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MergeCube {
    pub name: String,
    pub cube: String,
}

/// The cube-plan input a spec translates to, and its coverage.
#[derive(Debug, Clone, PartialEq)]
pub struct Translation {
    pub outputs: Vec<CubeSpec>,
    pub tables: Vec<TableDecl>,
    pub report: SemanticReport,
}

// ================================================================================ lexer

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Id(String),
    Num(String),
    Str(String),
    P(char),
}

impl Tok {
    fn is_id(&self, word: &str) -> bool {
        matches!(self, Tok::Id(w) if w.eq_ignore_ascii_case(word))
    }
}

fn lex(text: &str) -> Result<Vec<Tok>, ()> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            out.push(Tok::Id(chars[start..i].iter().collect()));
        } else if c == '`' {
            let start = i + 1;
            i += 1;
            while i < chars.len() && chars[i] != '`' {
                i += 1;
            }
            if i >= chars.len() {
                return Err(());
            }
            out.push(Tok::Id(chars[start..i].iter().collect()));
            i += 1;
        } else if c.is_ascii_digit() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            if i + 1 < chars.len() && chars[i] == '.' && chars[i + 1].is_ascii_digit() {
                i += 1;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
            }
            out.push(Tok::Num(chars[start..i].iter().collect()));
        } else if c == '\'' || c == '"' {
            let quote = c;
            i += 1;
            let mut s = String::new();
            loop {
                match chars.get(i) {
                    None => return Err(()),
                    Some('\\') if i + 1 < chars.len() => {
                        s.push(chars[i + 1]);
                        i += 2;
                    }
                    Some(&q) if q == quote => {
                        i += 1;
                        break;
                    }
                    Some(&ch) => {
                        s.push(ch);
                        i += 1;
                    }
                }
            }
            out.push(Tok::Str(s));
        } else {
            out.push(Tok::P(c));
            i += 1;
        }
    }
    Ok(out)
}

/// `a.b.c` as parts, when the tokens are exactly a dotted path of names.
fn dotted(toks: &[Tok]) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    let mut expect_name = true;
    for t in toks {
        match (t, expect_name) {
            (Tok::Id(n), true) => {
                parts.push(n.clone());
                expect_name = false;
            }
            (Tok::P('.'), false) => expect_name = true,
            _ => return None,
        }
    }
    (!expect_name && !parts.is_empty()).then_some(parts)
}

fn is_name(s: &str) -> bool {
    s.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

// ================================================================================ expression

#[derive(Debug, Clone)]
enum Node {
    Atom(usize),
    Num(String),
    Neg(Box<Node>),
    NullIfZero(Box<Node>),
    Bin(char, Box<Node>, Box<Node>),
    Pick {
        arms: Vec<(Node, Vec<Tok>)>,
        other: Option<Box<Node>>,
    },
}

/// One aggregate of an expression.
#[derive(Debug, Clone)]
struct AtomDef {
    /// `Some(alias)`: aggregated on the target of the base's `join_many` `alias`.
    route: Option<String>,
    /// The source the aggregate's fact is.
    fact: usize,
    agg: Agg,
    /// A column of `fact`; absent for `COUNT(*)`.
    column: Option<String>,
    /// The `{ where: ... }` filter blocks applied to this atom, each paired with the origin
    /// where its paths resolve (`Origin::Fact` for the atom's own fact, `Origin::Base` for an
    /// outer filter applied from the base source across a `join_many`).
    filters: Vec<(Origin, Vec<Tok>)>,
}

struct Parser<'a> {
    eng: &'a Engine<'a>,
    toks: Vec<Tok>,
    pos: usize,
    atoms: Vec<AtomDef>,
    stack: Vec<(usize, String)>,
}

type R<T> = Result<T, Reason>;

fn unreadable(what: &str) -> Reason {
    ReasonCode::ExpressionUnreadable.at(what)
}

impl Parser<'_> {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(&Tok::P(c)) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn keyword_ahead(&self) -> bool {
        self.peek()
            .is_some_and(|t| t.is_id("when") || t.is_id("else") || t.is_id("pick"))
    }

    /// Parse the whole of `text` as one expression of source `ctx`.
    fn text(&mut self, text: &str, ctx: usize, route: &Option<String>, depth: usize) -> R<Node> {
        self.text_with_denom(text, ctx, route, depth, false)
    }

    fn text_with_denom(
        &mut self,
        text: &str,
        ctx: usize,
        route: &Option<String>,
        depth: usize,
        in_denom: bool,
    ) -> R<Node> {
        if depth > MAX_DEPTH {
            return Err(ReasonCode::CyclicMeasure.at("measures nest too deeply"));
        }
        let toks = lex(text).map_err(|()| unreadable("an unterminated string or name"))?;
        let node = self.parse_toks(toks, ctx, route, depth, in_denom)?;
        Ok(node)
    }

    fn parse_toks(
        &mut self,
        toks: Vec<Tok>,
        ctx: usize,
        route: &Option<String>,
        depth: usize,
        in_denom: bool,
    ) -> R<Node> {
        let saved = (std::mem::take(&mut self.toks), self.pos);
        self.toks = toks;
        self.pos = 0;
        let node = self.expr(ctx, route, depth, in_denom);
        let done = self.pos >= self.toks.len();
        self.toks = saved.0;
        self.pos = saved.1;
        let node = node?;
        if !done {
            return Err(unreadable("text after the expression"));
        }
        Ok(node)
    }

    fn expr(
        &mut self,
        ctx: usize,
        route: &Option<String>,
        depth: usize,
        in_denom: bool,
    ) -> R<Node> {
        if self.peek().is_some_and(|t| t.is_id("pick")) {
            return self.pick(ctx, route, depth, in_denom);
        }
        self.add(ctx, route, depth, in_denom)
    }

    fn pick(
        &mut self,
        ctx: usize,
        route: &Option<String>,
        depth: usize,
        in_denom: bool,
    ) -> R<Node> {
        let mut arms = Vec::new();
        while self.peek().is_some_and(|t| t.is_id("pick")) {
            self.pos += 1;
            let value = self.add(ctx, route, depth, in_denom)?;
            if !self.peek().is_some_and(|t| t.is_id("when")) {
                return Err(unreadable("pick without when"));
            }
            self.pos += 1;
            let start = self.pos;
            let mut level = 0usize;
            while let Some(t) = self.peek() {
                match t {
                    Tok::P('(') => level += 1,
                    Tok::P(')') => level = level.saturating_sub(1),
                    t if level == 0 && (t.is_id("pick") || t.is_id("else")) => break,
                    _ => {}
                }
                self.pos += 1;
            }
            let cond = self.toks[start..self.pos].to_vec();
            if cond.is_empty() {
                return Err(unreadable("pick with an empty condition"));
            }
            arms.push((value, cond));
        }
        let other = if self.peek().is_some_and(|t| t.is_id("else")) {
            self.pos += 1;
            Some(Box::new(self.add(ctx, route, depth, in_denom)?))
        } else {
            None
        };
        Ok(Node::Pick { arms, other })
    }

    fn add(&mut self, ctx: usize, route: &Option<String>, depth: usize, in_denom: bool) -> R<Node> {
        let mut left = self.mul(ctx, route, depth, in_denom)?;
        loop {
            let op = match self.peek() {
                Some(Tok::P('+')) => '+',
                Some(Tok::P('-')) => '-',
                _ => return Ok(left),
            };
            self.pos += 1;
            let right = self.mul(ctx, route, depth, in_denom)?;
            left = Node::Bin(op, Box::new(left), Box::new(right));
        }
    }

    fn mul(&mut self, ctx: usize, route: &Option<String>, depth: usize, in_denom: bool) -> R<Node> {
        let mut left = self.unary(ctx, route, depth, in_denom)?;
        loop {
            let op = match self.peek() {
                Some(Tok::P('*')) => '*',
                Some(Tok::P('/')) => '/',
                _ => return Ok(left),
            };
            self.pos += 1;
            let right = self.unary(ctx, route, depth, op == '/' || in_denom)?;
            left = Node::Bin(op, Box::new(left), Box::new(right));
        }
    }

    fn unary(
        &mut self,
        ctx: usize,
        route: &Option<String>,
        depth: usize,
        in_denom: bool,
    ) -> R<Node> {
        if self.eat('-') {
            return Ok(Node::Neg(Box::new(
                self.unary(ctx, route, depth, in_denom)?,
            )));
        }
        self.primary(ctx, route, depth, in_denom)
    }

    fn primary(
        &mut self,
        ctx: usize,
        route: &Option<String>,
        depth: usize,
        in_denom: bool,
    ) -> R<Node> {
        match self.peek().cloned() {
            None => Err(unreadable("the expression ends early")),
            Some(Tok::Num(n)) => {
                self.pos += 1;
                Ok(Node::Num(n))
            }
            Some(Tok::Str(_)) => Err(ReasonCode::UnsupportedExpression.at("a string in a measure")),
            Some(Tok::P('(')) => {
                self.pos += 1;
                let inner = self.expr(ctx, route, depth, in_denom)?;
                if !self.eat(')') {
                    return Err(unreadable("an unclosed parenthesis"));
                }
                Ok(inner)
            }
            Some(Tok::Id(_)) if self.keyword_ahead() => Err(unreadable("a misplaced keyword")),
            Some(Tok::Id(first)) => {
                self.pos += 1;
                let mut path = vec![first];
                while self.peek() == Some(&Tok::P('.')) {
                    match self.toks.get(self.pos + 1) {
                        Some(Tok::Id(n)) => {
                            path.push(n.clone());
                            self.pos += 2;
                        }
                        _ => return Err(unreadable("a path ends in a dot")),
                    }
                }
                if self.peek() == Some(&Tok::P('(')) {
                    self.call(ctx, route, path, depth, in_denom)
                } else {
                    self.reference(ctx, route, &path, depth)
                }
            }
            Some(Tok::P(c)) => Err(ReasonCode::UnsupportedExpression.at(format!(
                "the character {c} is not part of a supported measure"
            ))),
        }
    }

    /// The arguments of a call, split at top-level commas; the cursor is on `(`.
    fn args(&mut self) -> R<Vec<Vec<Tok>>> {
        self.pos += 1;
        let mut args: Vec<Vec<Tok>> = vec![Vec::new()];
        let mut level = 0usize;
        loop {
            let Some(t) = self.peek().cloned() else {
                return Err(unreadable("an unclosed call"));
            };
            self.pos += 1;
            match t {
                Tok::P('(') => {
                    level += 1;
                    args.last_mut().expect("one").push(t);
                }
                Tok::P(')') if level == 0 => break,
                Tok::P(')') => {
                    level -= 1;
                    args.last_mut().expect("one").push(t);
                }
                Tok::P(',') if level == 0 => args.push(Vec::new()),
                t => args.last_mut().expect("one").push(t),
            }
        }
        if args.len() == 1 && args[0].is_empty() {
            args.clear();
        }
        Ok(args)
    }

    fn call(
        &mut self,
        ctx: usize,
        route: &Option<String>,
        mut path: Vec<String>,
        depth: usize,
        in_denom: bool,
    ) -> R<Node> {
        let name = path.pop().expect("a name").to_lowercase();
        let recv = path;
        let args = self.args()?;
        if name == "nullif" {
            if !recv.is_empty() {
                return Err(unreadable("a call on a path with arguments"));
            }
            if !in_denom {
                return Err(ReasonCode::UnsupportedExpression
                    .at("nullif is only supported in the denominator of a ratio"));
            }
            if args.len() != 2 {
                return Err(
                    ReasonCode::UnsupportedExpression.at("nullif expects exactly two arguments")
                );
            }
            if !is_zero_literal(&args[1]) {
                return Err(ReasonCode::UnsupportedExpression
                    .at("nullif is only supported with a zero literal second argument"));
            }
            if args[0].is_empty() {
                return Err(unreadable("nullif with an empty first argument"));
            }
            let inner = self.parse_toks(args[0].clone(), ctx, route, depth, false)?;
            return Ok(Node::NullIfZero(Box::new(inner)));
        }
        let agg = match name.as_str() {
            "sum" => Agg::Sum,
            "avg" => Agg::Avg,
            "min" => Agg::Min,
            "max" => Agg::Max,
            "count" => Agg::Count,
            _ => return Err(ReasonCode::UnsupportedFunction.at(format!("function {name}"))),
        };
        // the aggregated path: a receiver (`x.sum()`) or the argument (`sum(x)`)
        let mut arg: Option<Vec<String>> = None;
        if !recv.is_empty() {
            if !args.is_empty() {
                return Err(unreadable("a call on a path with arguments"));
            }
            arg = Some(recv);
        } else if let Some(first) = args.first() {
            if args.len() > 1 {
                return Err(ReasonCode::UnsupportedExpression.at("an aggregate of several values"));
            }
            let toks: &[Tok] = if first.first().is_some_and(|t| t.is_id("distinct")) {
                &first[1..]
            } else {
                first
            };
            match dotted(toks) {
                Some(p) => arg = Some(p),
                None => {
                    return Err(ReasonCode::ComputedArgument
                        .at(format!("the argument of {name} is an expression")))
                }
            }
        }
        let mut out = AtomDef {
            route: route.clone(),
            fact: ctx,
            agg,
            column: None,
            filters: Vec::new(),
        };
        match arg {
            None => {
                if agg != Agg::Count {
                    return Err(unreadable("an aggregate without a column"));
                }
            }
            Some(parts) => {
                let (head, rest) = parts.split_first().expect("a part");
                // `alias.count()`: the rows of a joined source
                if rest.is_empty() && agg == Agg::Count {
                    if let Some(join) = self.eng.join_of(ctx, head) {
                        let _ = join;
                        self.cross(ctx, route, head, &mut out)?;
                        return self.finish_atom(ctx, out);
                    }
                }
                if let Some(measure) = self.eng.measure_of(ctx, head) {
                    if rest.is_empty() {
                        return Err(self.eng.of_measure(ctx, &measure, &name));
                    }
                }
                let column = if rest.is_empty() {
                    self.eng.dim_column(ctx, head, true)?
                } else if self.eng.join_of(ctx, head).is_none() {
                    if let Some(struct_col) = self.eng.schema_struct_path(ctx, &parts) {
                        struct_col
                    } else {
                        return Err(ReasonCode::UnknownJoin.at(format!(
                            "{head} is not a join or schema-known STRUCT column of {}",
                            self.eng.src(ctx).name
                        )));
                    }
                } else {
                    self.cross(ctx, route, head, &mut out)?;
                    if rest.len() > 1 {
                        if let Some(struct_col) = self.eng.schema_struct_path(out.fact, rest) {
                            struct_col
                        } else {
                            return Err(ReasonCode::NestedAggregatePath
                                .at(format!("{} reaches through several joins", parts.join("."))));
                        }
                    } else {
                        if let Some(measure) = self.eng.measure_of(out.fact, &rest[0]) {
                            return Err(self.eng.of_measure(out.fact, &measure, &name));
                        }
                        self.eng.dim_column(out.fact, &rest[0], true)?
                    }
                };
                // `count(x)` counts distinct values of x
                if agg == Agg::Count {
                    out.agg = Agg::CountDistinct;
                }
                out.column = Some(column);
            }
        }
        self.finish_atom(ctx, out)
    }

    /// Move the atom onto the target of the base's `join_many` `alias`.
    fn cross(&self, ctx: usize, route: &Option<String>, alias: &str, out: &mut AtomDef) -> R<()> {
        if route.is_some() {
            return Err(ReasonCode::NestedAggregatePath
                .at(format!("{alias} is reached through another join_many")));
        }
        let hop = self.eng.hop(ctx, alias)?;
        match hop.kind.as_str() {
            "many" => {}
            "one" => {
                return Err(ReasonCode::AggregateAcrossOneJoin.at(format!(
                    "{alias} is a join_one: an aggregate of its fields follows Malloy symmetric-aggregate rules, which are not planned"
                )))
            }
            "cross" => return Err(ReasonCode::CrossJoin.at(format!("{alias} is a join_cross"))),
            _ => {
                return Err(
                    ReasonCode::JoinKindUnknown.at(format!("the kind of join {alias} is unknown"))
                )
            }
        }
        let Some(target) = hop.target else {
            return Err(ReasonCode::JoinTargetUnknown
                .at(format!("{alias} joins a table, not a source of the model")));
        };
        out.route = Some(alias.to_string());
        out.fact = target;
        Ok(())
    }

    /// Parse an optional `{ where: condition }` or `{ ? condition }` block.
    fn parse_filter_block(&mut self) -> R<Option<Vec<Tok>>> {
        if self.peek() != Some(&Tok::P('{')) {
            return Ok(None);
        }
        self.pos += 1;
        let start = self.pos;
        while self.peek().is_some() && self.peek() != Some(&Tok::P('}')) {
            self.pos += 1;
        }
        if !self.eat('}') {
            return Err(unreadable("an unclosed filter block"));
        }
        let mut inner = self.toks[start..self.pos - 1].to_vec();
        if inner.first().is_some_and(|t| t.is_id("where")) && inner.get(1) == Some(&Tok::P(':')) {
            inner.drain(..2);
        } else if inner.first() == Some(&Tok::P('?')) {
            inner.remove(0);
        } else {
            return Err(ReasonCode::UnsupportedExpression
                .at("a block other than a where: filter after an aggregate or measure"));
        }
        Ok(Some(inner))
    }

    fn finish_atom(&mut self, _ctx: usize, mut atom: AtomDef) -> R<Node> {
        if let Some(inner) = self.parse_filter_block()? {
            atom.filters.push((Origin::Fact, inner));
        }
        self.atoms.push(atom);
        Ok(Node::Atom(self.atoms.len() - 1))
    }

    /// A name that is not a call: another measure of the source, or `alias.measure` of a joined
    /// source, optionally followed by `{ where: ... }`.
    fn reference(
        &mut self,
        ctx: usize,
        route: &Option<String>,
        path: &[String],
        depth: usize,
    ) -> R<Node> {
        let outer_filter = self.parse_filter_block()?;
        let (head, rest) = path.split_first().expect("a part");
        let atom_start = self.atoms.len();
        let node = if rest.is_empty() {
            let Some(measure) = self.eng.measure_of(ctx, head) else {
                return Err(if self.eng.join_of(ctx, head).is_some() {
                    ReasonCode::UnsupportedExpression.at(format!("{head} is a join, not a measure"))
                } else if self.eng.is_dimension(ctx, head) {
                    ReasonCode::BareColumnInMeasure
                        .at(format!("{head} is read outside an aggregate"))
                } else {
                    ReasonCode::UnknownMeasure.at(format!(
                        "{head} is not a measure of {}",
                        self.eng.src(ctx).name
                    ))
                });
            };
            self.expand(ctx, route, &measure, depth)?
        } else if self.eng.join_of(ctx, head).is_none() {
            if self.eng.schema_struct_path(ctx, path).is_some() {
                return Err(ReasonCode::BareColumnInMeasure
                    .at(format!("{} is read outside an aggregate", path.join("."))));
            }
            return Err(ReasonCode::UnknownJoin.at(format!(
                "{head} is not a join or schema-known STRUCT column of {}",
                self.eng.src(ctx).name
            )));
        } else {
            // `alias.measure`: a measure of a joined many-side source
            let mut shell = AtomDef {
                route: route.clone(),
                fact: ctx,
                agg: Agg::Count,
                column: None,
                filters: Vec::new(),
            };
            if rest.len() > 1 {
                return Err(ReasonCode::NestedAggregatePath
                    .at(format!("{} reaches through several joins", path.join("."))));
            }
            self.cross(ctx, route, head, &mut shell)?;
            let Some(measure) = self.eng.measure_of(shell.fact, &rest[0]) else {
                return Err(ReasonCode::UnknownMeasure.at(format!(
                    "{} is not a measure of {}",
                    rest[0],
                    self.eng.src(shell.fact).name
                )));
            };
            self.expand(shell.fact, &shell.route, &measure, depth)?
        };
        if let Some(toks) = outer_filter {
            for atom in &mut self.atoms[atom_start..] {
                let origin = if atom.route.is_some() && atom.fact != ctx {
                    Origin::Base
                } else {
                    Origin::Fact
                };
                atom.filters.push((origin, toks.clone()));
            }
        }
        Ok(node)
    }

    fn expand(
        &mut self,
        ctx: usize,
        route: &Option<String>,
        measure: &(String, String),
        depth: usize,
    ) -> R<Node> {
        let key = (ctx, measure.0.to_lowercase());
        if self.stack.contains(&key) {
            return Err(ReasonCode::CyclicMeasure.at(format!("{} uses itself", measure.0)));
        }
        self.stack.push(key);
        let node = self.text(&measure.1, ctx, route, depth + 1);
        self.stack.pop();
        node
    }
}

fn is_zero_literal(toks: &[Tok]) -> bool {
    let num = match toks {
        [Tok::Num(n)] => n.as_str(),
        [Tok::P('+' | '-'), Tok::Num(n)] => n.as_str(),
        _ => return false,
    };
    num.parse::<f64>().is_ok_and(|v| v == 0.0)
}

fn is_ratio(node: &Node) -> bool {
    matches!(node, Node::Bin('/', _, _))
}

fn atoms_of(node: &Node, out: &mut Vec<usize>) {
    match node {
        Node::Atom(i) => out.push(*i),
        Node::Num(_) => {}
        Node::Neg(n) | Node::NullIfZero(n) => atoms_of(n, out),
        Node::Bin(_, a, b) => {
            atoms_of(a, out);
            atoms_of(b, out);
        }
        Node::Pick { arms, other } => {
            for (n, _) in arms {
                atoms_of(n, out);
            }
            if let Some(n) = other {
                atoms_of(n, out);
            }
        }
    }
}

fn linear(node: &Node, atoms: &[AtomDef]) -> bool {
    match node {
        Node::Atom(i) => matches!(atoms[*i].agg, Agg::Sum | Agg::Count),
        Node::Num(_) => true,
        Node::Neg(n) => linear(n, atoms),
        Node::NullIfZero(_) => false,
        Node::Bin('+' | '-', a, b) => linear(a, atoms) && linear(b, atoms),
        Node::Bin('*', a, b) => {
            (matches!(**a, Node::Num(_)) && linear(b, atoms))
                || (matches!(**b, Node::Num(_)) && linear(a, atoms))
        }
        _ => false,
    }
}

fn atom_additivity(agg: Agg) -> Additivity {
    match agg {
        Agg::Sum | Agg::Count => Additivity::Additive,
        Agg::Min | Agg::Max => Additivity::MinMax,
        Agg::Avg => Additivity::Decomposable,
        Agg::CountDistinct => Additivity::Distinct,
    }
}

fn additivity(node: &Node, atoms: &[AtomDef]) -> Additivity {
    match node {
        Node::Atom(i) => atom_additivity(atoms[*i].agg),
        Node::Pick { .. } => Additivity::Conditional,
        n if is_ratio(n) => Additivity::Ratio,
        n if linear(n, atoms) => Additivity::Additive,
        _ => Additivity::Derived,
    }
}

// ================================================================================ engine

/// The base of a join plan: a table and how the next dimension joins to it.
#[derive(Debug, Clone)]
struct Hop {
    alias: String,
    owner: String,
    kind: String,
    /// `(column of the owner, column of the target)`.
    pairs: Vec<(String, String)>,
    /// The target's table, as named in the cube.
    label: String,
    target: Option<usize>,
    key: Vec<String>,
    evidence: &'static str,
    filtered: bool,
}

struct Walked {
    hops: Vec<Hop>,
    column: String,
}

struct Engine<'a> {
    model: &'a MalloyModel,
    tables: &'a [SpecTable],
    schema: Option<&'a SchemaFile>,
    /// The `serve` translator of each model file asked about.
    translators: RefCell<BTreeMap<String, Rc<CubeTranslator>>>,
}

impl<'a> Engine<'a> {
    fn src(&self, i: usize) -> &'a MalloySourceRecord {
        &self.model.sources[i]
    }

    fn find_source(&self, name: &str) -> R<usize> {
        let wanted = name.trim().trim_matches('`');
        let found: Vec<usize> = (0..self.model.sources.len())
            .filter(|&i| self.src(i).name.eq_ignore_ascii_case(wanted))
            .collect();
        match found.as_slice() {
            [one] => Ok(*one),
            [] => Err(ReasonCode::UnknownSource.at(format!("no source named {wanted}"))),
            _ => Err(ReasonCode::AmbiguousSource.at(format!("several sources are named {wanted}"))),
        }
    }

    fn table_of(&self, i: usize) -> R<String> {
        let s = self.src(i);
        match (&s.table, s.sql) {
            (Some(t), false) => Ok(t.clone()),
            _ => {
                Err(ReasonCode::SourceNotATable
                    .at(format!("{} does not read a single table", s.name)))
            }
        }
    }

    fn spec_table(&self, i: usize) -> Option<&'a SpecTable> {
        let name = &self.src(i).name;
        self.tables
            .iter()
            .find(|t| t.source.eq_ignore_ascii_case(name))
    }

    fn schema_struct_path_for_table(&self, table: &str, parts: &[String]) -> Option<String> {
        if parts.len() < 2 {
            return None;
        }
        let schema = self.schema?;
        let fields = schema.fields(table)?;
        let mut level = fields;
        let mut resolved = Vec::with_capacity(parts.len());
        for (idx, part) in parts.iter().enumerate() {
            let is_last = idx + 1 == parts.len();
            let field = level
                .iter()
                .find(|f| f.name.eq_ignore_ascii_case(part.trim_matches('`')))?;
            if !is_last {
                if field.is_repeated() || !field.is_record() || field.fields.is_empty() {
                    return None;
                }
                level = &field.fields;
            }
            resolved.push(field.name.clone());
        }
        Some(resolved.join("."))
    }

    fn schema_struct_path(&self, owner: usize, parts: &[String]) -> Option<String> {
        let table = self.src(owner).table.as_deref()?;
        self.schema_struct_path_for_table(table, parts)
    }

    fn key_of(&self, i: usize) -> Vec<String> {
        if let Some(t) = self.spec_table(i) {
            if !t.key.is_empty() {
                return t.key.clone();
            }
        }
        let Some(pk) = self.src(i).primary_key.as_deref() else {
            return Vec::new();
        };
        let mut visited = BTreeSet::new();
        self.resolve_pk_columns(i, pk, &mut visited)
            .unwrap_or_default()
    }

    /// Resolve a source's declared `primary_key` name into one or more physical columns.
    /// Plain column names stay as-is; simple alias dimensions follow through; synthetic
    /// `concat(...)` dimensions unpack into their physical component columns when separated
    /// by non-empty literal separators. Opaque or ambiguous expressions return `None`.
    fn resolve_pk_columns(
        &self,
        owner: usize,
        name: &str,
        visited: &mut BTreeSet<String>,
    ) -> Option<Vec<String>> {
        let norm = name.trim().trim_matches('`').to_lowercase();
        if !visited.insert(norm) {
            return None;
        }
        let Some(dim) = self
            .src(owner)
            .dimensions
            .iter()
            .find(|d| d.name.eq_ignore_ascii_case(name.trim().trim_matches('`')))
        else {
            return Some(vec![name.trim().trim_matches('`').to_string()]);
        };
        let expr = dim.expression.trim();
        let plain = expr.trim_matches('`');
        if is_name(plain) && (plain.len() + 2 == expr.len() || plain.len() == expr.len()) {
            return self.resolve_pk_columns(owner, plain, visited);
        }
        let toks = lex(expr).ok()?;
        if let Some(parts) = dotted(&toks) {
            if let Some(sc) = self.schema_struct_path(owner, &parts) {
                return Some(vec![sc]);
            }
            return None;
        }
        self.extract_concat_key(owner, &toks, visited)
    }

    fn extract_concat_key(
        &self,
        owner: usize,
        toks: &[Tok],
        visited: &mut BTreeSet<String>,
    ) -> Option<Vec<String>> {
        let inner = unwrap_parens(toks);
        let (fn_name, args) = split_top_call(inner)?;
        if !fn_name.eq_ignore_ascii_case("concat") || args.is_empty() {
            return None;
        }
        let mut cols: Vec<String> = Vec::new();
        let mut saw_col = false;
        let mut sep_since_last_col = false;
        for arg in args {
            let trimmed = unwrap_parens(&arg);
            if trimmed.is_empty() {
                return None;
            }
            if let [Tok::Str(s)] = trimmed {
                if !s.is_empty() {
                    sep_since_last_col = true;
                }
                continue;
            }
            let arg_cols = self.extract_pk_component(owner, trimmed, visited)?;
            if saw_col && !sep_since_last_col {
                // Adjacent column components without a non-empty literal separator are ambiguous.
                return None;
            }
            for c in arg_cols {
                if !cols
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(&c))
                {
                    cols.push(c);
                }
            }
            saw_col = true;
            sep_since_last_col = false;
        }
        (!cols.is_empty()).then_some(cols)
    }

    fn extract_pk_component(
        &self,
        owner: usize,
        toks: &[Tok],
        visited: &mut BTreeSet<String>,
    ) -> Option<Vec<String>> {
        let inner = unwrap_parens(toks);
        if let Some(parts) = dotted(inner) {
            if parts.len() == 1 {
                let col = &parts[0];
                if let Some(dim) = self
                    .src(owner)
                    .dimensions
                    .iter()
                    .find(|d| d.name.eq_ignore_ascii_case(col))
                {
                    let mut branch = visited.clone();
                    if !branch.insert(dim.name.to_lowercase()) {
                        return None;
                    }
                    let expr = dim.expression.trim();
                    let plain = expr.trim_matches('`');
                    if is_name(plain)
                        && (plain.len() + 2 == expr.len() || plain.len() == expr.len())
                    {
                        return self.resolve_pk_columns(owner, plain, &mut branch);
                    }
                    let sub_toks = lex(expr).ok()?;
                    return self.extract_pk_component(owner, &sub_toks, &mut branch);
                }
                return Some(vec![col.clone()]);
            }
            return self.schema_struct_path(owner, &parts).map(|sc| vec![sc]);
        }
        let (fn_name, args) = split_top_call(inner)?;
        match fn_name.to_lowercase().as_str() {
            "cast" | "safe_cast" => {
                if args.len() != 1 {
                    return None;
                }
                let a = unwrap_parens(&args[0]);
                // Expect `<expr> AS STRING`
                let as_pos = a.iter().position(|t| t.is_id("as"))?;
                let ty = a.get(as_pos + 1..)?;
                if !matches!(ty, [Tok::Id(t)] if t.eq_ignore_ascii_case("string")) {
                    return None;
                }
                self.extract_pk_component(owner, &a[..as_pos], visited)
            }
            "coalesce" | "ifnull" => {
                if args.is_empty() || args.len() > 2 {
                    return None;
                }
                if args.len() == 2 && !is_scalar_literal(unwrap_parens(&args[1])) {
                    return None;
                }
                self.extract_pk_component(owner, &args[0], visited)
            }
            _ => None,
        }
    }

    fn decl_of(&self, i: usize, label: &str) -> TableDecl {
        let spec = self.spec_table(i);
        TableDecl {
            name: label.to_string(),
            rows: spec.and_then(|t| t.rows),
            key: self.key_of(i),
            distinct: spec.map(|t| t.distinct.clone()).unwrap_or_default(),
        }
    }

    fn join_of(&self, owner: usize, alias: &str) -> Option<&'a MalloyJoinRecord> {
        self.src(owner)
            .joins
            .iter()
            .find(|j| j.alias.eq_ignore_ascii_case(alias))
    }

    /// `(name, expression)` of a measure of the source.
    fn measure_of(&self, owner: usize, name: &str) -> Option<(String, String)> {
        self.src(owner)
            .measures
            .iter()
            .find(|m| m.name.eq_ignore_ascii_case(name))
            .map(|m| (m.name.clone(), m.expression.clone()))
    }

    fn is_dimension(&self, owner: usize, name: &str) -> bool {
        self.src(owner)
            .dimensions
            .iter()
            .any(|d| d.name.eq_ignore_ascii_case(name))
    }

    /// The error of an aggregate applied to a measure.
    fn of_measure(&self, owner: usize, measure: &(String, String), func: &str) -> Reason {
        let mut parser = Parser {
            eng: self,
            toks: Vec::new(),
            pos: 0,
            atoms: Vec::new(),
            stack: vec![(owner, measure.0.to_lowercase())],
        };
        let ratio = parser
            .text(&measure.1, owner, &None, 1)
            .map(|n| is_ratio(&n))
            .unwrap_or(false);
        if ratio {
            ReasonCode::AverageOfRatio.at(format!(
                "{func} of {}, a ratio: aggregate its numerator and denominator instead",
                measure.0
            ))
        } else {
            ReasonCode::AggregateOfMeasure.at(format!("{func} of {}, itself a measure", measure.0))
        }
    }

    /// The column a dimension or column name stands for.
    fn dim_column(&self, owner: usize, name: &str, measure_arg: bool) -> R<String> {
        match self
            .src(owner)
            .dimensions
            .iter()
            .find(|d| d.name.eq_ignore_ascii_case(name))
        {
            None => Ok(name.to_string()),
            Some(d) => {
                let e = d.expression.trim();
                let plain = e.trim_matches('`');
                if is_name(plain) && (plain.len() + 2 == e.len() || plain.len() == e.len()) {
                    Ok(plain.to_string())
                } else if measure_arg {
                    Err(ReasonCode::ComputedArgument.at(format!(
                        "{name} of {} is an expression",
                        self.src(owner).name
                    )))
                } else {
                    Err(ReasonCode::ComputedDimension.at(format!(
                        "{name} of {} is an expression",
                        self.src(owner).name
                    )))
                }
            }
        }
    }

    /// The join `alias` of `owner`, with its condition read.
    fn hop(&self, owner: usize, alias: &str) -> R<Hop> {
        let Some(join) = self.join_of(owner, alias) else {
            return Err(
                ReasonCode::UnknownJoin.at(format!("{} has no join {alias}", self.src(owner).name))
            );
        };
        let owner_name = self.src(owner).name.clone();
        let (target, label, filtered) = match join.target_type.as_str() {
            "source" => {
                let found = join.target_file.as_ref().and_then(|f| {
                    self.model
                        .sources
                        .iter()
                        .position(|s| s.file == *f && s.name.eq_ignore_ascii_case(&join.target))
                });
                let Some(t) = found else {
                    return Err(ReasonCode::JoinTargetUnknown.at(format!(
                        "the source {} joined as {alias} was not found",
                        join.target
                    )));
                };
                let label = self.table_of(t)?;
                (Some(t), label, !self.src(t).filters.is_empty())
            }
            "table" => (None, join.target.clone(), false),
            _ => {
                return Err(ReasonCode::JoinTargetUnknown
                    .at(format!("what {alias} joins could not be read")))
            }
        };
        let (pairs, evidence) = if join.kind == "cross" {
            (Vec::new(), "none")
        } else {
            self.pairs(owner, join, target)?
        };
        let key = target.map(|t| self.key_of(t)).unwrap_or_default();
        let evidence = if evidence == "with_primary_key" {
            evidence
        } else {
            let to: BTreeSet<String> = pairs.iter().map(|(_, t)| t.to_lowercase()).collect();
            let k: BTreeSet<String> = key.iter().map(|c| c.to_lowercase()).collect();
            if !k.is_empty() && k == to {
                "declared_key"
            } else {
                "join_one_declaration"
            }
        };
        // several joins of the owner to one table need distinct names
        let same = self
            .src(owner)
            .joins
            .iter()
            .filter(|j| {
                j.target_type == join.target_type
                    && (j.target.eq_ignore_ascii_case(&join.target)
                        || self.join_table(j).is_some_and(|t| t == label))
            })
            .count();
        let label = if same > 1 {
            format!("{label}@{}", join.alias)
        } else {
            label
        };
        Ok(Hop {
            alias: join.alias.clone(),
            owner: owner_name,
            kind: join.kind.clone(),
            pairs,
            label,
            target,
            key,
            evidence,
            filtered,
        })
    }

    fn join_table(&self, j: &MalloyJoinRecord) -> Option<String> {
        match j.target_type.as_str() {
            "table" => Some(j.target.clone()),
            "source" => j
                .target_file
                .as_ref()
                .and_then(|f| {
                    self.model
                        .sources
                        .iter()
                        .position(|s| s.file == *f && s.name.eq_ignore_ascii_case(&j.target))
                })
                .and_then(|t| self.table_of(t).ok()),
            _ => None,
        }
    }

    /// `(owner column, target column)` pairs of a join condition.
    fn pairs(
        &self,
        owner: usize,
        join: &MalloyJoinRecord,
        target: Option<usize>,
    ) -> R<(Vec<(String, String)>, &'static str)> {
        let unreadable = || {
            ReasonCode::JoinConditionUnreadable.at(format!(
                "the condition of join {} is not a conjunction of column equalities",
                join.alias
            ))
        };
        let toks: Vec<Tok> = join.condition.tokens.iter().map(|t| to_tok(t)).collect();
        if toks.is_empty() {
            return Err(unreadable());
        }
        if join.condition.with_key {
            let Some(parts) = dotted(&toks) else {
                return Err(unreadable());
            };
            let col = self.owner_join_col(owner, &parts).ok_or_else(unreadable)?;
            let Some(t) = target else {
                return Err(ReasonCode::JoinKeyUnknown.at(format!(
                    "join {} is to a table with no primary_key",
                    join.alias
                )));
            };
            let Some(pk) = self.src(t).primary_key.clone() else {
                return Err(ReasonCode::JoinKeyUnknown.at(format!(
                    "{} states no primary_key for join {}",
                    self.src(t).name,
                    join.alias
                )));
            };
            let resolved_pk = self.key_of(t);
            let pk_is_computed_dim = self
                .src(t)
                .dimensions
                .iter()
                .find(|d| d.name.eq_ignore_ascii_case(&pk))
                .is_some_and(|d| {
                    let e = d.expression.trim();
                    let plain = e.trim_matches('`');
                    !(is_name(plain) && (plain.len() + 2 == e.len() || plain.len() == e.len()))
                });
            if pk_is_computed_dim {
                if resolved_pk.len() == 1 {
                    let from = self
                        .dim_column(owner, &col, false)
                        .map_err(|r| ReasonCode::JoinKeyComputed.at(r.detail))?;
                    return Ok((vec![(from, resolved_pk[0].clone())], "with_primary_key"));
                }
                return Err(ReasonCode::JoinKeyComputed.at(format!(
                    "the primary_key {pk} of {} is computed and cannot be joined with a single column",
                    self.src(t).name
                )));
            }
            let from = self
                .owner_dim_or_struct(owner, &col)
                .map_err(|r| ReasonCode::JoinKeyComputed.at(r.detail))?;
            return Ok((vec![(from, pk)], "with_primary_key"));
        }
        let mut pairs = Vec::new();
        for group in toks.split(|t| t.is_id("and")) {
            let eq: Vec<usize> = group
                .iter()
                .enumerate()
                .filter(|(_, t)| **t == Tok::P('='))
                .map(|(i, _)| i)
                .collect();
            let [at] = eq.as_slice() else {
                return Err(unreadable());
            };
            let (Some(l), Some(r)) = (dotted(&group[..*at]), dotted(&group[*at + 1..])) else {
                return Err(unreadable());
            };
            let is_target = |p: &[String]| p.len() >= 2 && p[0].eq_ignore_ascii_case(&join.alias);
            let (own, theirs) = match (is_target(&l), is_target(&r)) {
                (false, true) => (l, r),
                (true, false) => (r, l),
                _ => return Err(unreadable()),
            };
            let own_col = self.owner_join_col(owner, &own).ok_or_else(unreadable)?;
            let from = self
                .owner_dim_or_struct(owner, &own_col)
                .map_err(|r| ReasonCode::JoinKeyComputed.at(r.detail))?;
            let their_parts = &theirs[1..];
            let to = match (target, their_parts) {
                (Some(t), [single]) => self
                    .dim_column(t, single, false)
                    .map_err(|r| ReasonCode::JoinKeyComputed.at(r.detail))?,
                (None, [single]) => single.clone(),
                (Some(t), multi) => self.schema_struct_path(t, multi).ok_or_else(unreadable)?,
                (None, multi) => self
                    .schema_struct_path_for_table(&join.target, multi)
                    .ok_or_else(unreadable)?,
            };
            pairs.push((from, to));
        }
        if pairs.is_empty() {
            return Err(unreadable());
        }
        Ok((pairs, "join_one_declaration"))
    }

    fn owner_join_col(&self, owner: usize, parts: &[String]) -> Option<String> {
        match parts {
            [c] => Some(c.clone()),
            [s, c] if s.eq_ignore_ascii_case(&self.src(owner).name) => Some(c.clone()),
            [s, rest @ ..] if rest.len() >= 2 && s.eq_ignore_ascii_case(&self.src(owner).name) => {
                self.schema_struct_path(owner, rest)
            }
            multi if multi.len() >= 2 => self.schema_struct_path(owner, multi),
            _ => None,
        }
    }

    fn owner_dim_or_struct(&self, owner: usize, name: &str) -> R<String> {
        if name.contains('.') {
            Ok(name.to_string())
        } else {
            self.dim_column(owner, name, false)
        }
    }

    /// Walk a path from `start` through `join_one` hops to a column (or schema-known `STRUCT`
    /// field path).
    fn walk(&self, start: usize, parts: &[String]) -> R<Walked> {
        if parts.is_empty() || parts.iter().any(String::is_empty) {
            return Err(unreadable("an empty path"));
        }
        let mut cur = Some(start);
        let mut last_table: Option<String> = None;
        let mut hops: Vec<Hop> = Vec::new();
        for (i, part) in parts.iter().enumerate() {
            let last = i + 1 == parts.len();
            let Some(here) = cur else {
                // past a join to a table: its column or a schema-known STRUCT path remains
                if last {
                    return Ok(Walked {
                        hops,
                        column: part.clone(),
                    });
                }
                if let Some(table) = &last_table {
                    if let Some(struct_col) = self.schema_struct_path_for_table(table, &parts[i..])
                    {
                        return Ok(Walked {
                            hops,
                            column: struct_col,
                        });
                    }
                }
                return Err(ReasonCode::JoinTargetUnknown
                    .at("a path continues past a joined table".to_string()));
            };
            if last {
                if self.join_of(here, part).is_some() {
                    return Err(ReasonCode::NotADimension
                        .at(format!("{part} of {} is a join", self.src(here).name)));
                }
                if self.measure_of(here, part).is_some() {
                    return Err(ReasonCode::NotADimension
                        .at(format!("{part} of {} is a measure", self.src(here).name)));
                }
                if self
                    .src(here)
                    .views
                    .iter()
                    .any(|v| v.eq_ignore_ascii_case(part))
                {
                    return Err(ReasonCode::NotADimension
                        .at(format!("{part} of {} is a view", self.src(here).name)));
                }
                let column = self.dim_column(here, part, false)?;
                return Ok(Walked { hops, column });
            }
            if self.join_of(here, part).is_none() {
                if let Some(struct_col) = self.schema_struct_path(here, &parts[i..]) {
                    return Ok(Walked {
                        hops,
                        column: struct_col,
                    });
                }
            }
            let hop = self.hop(here, part)?;
            match hop.kind.as_str() {
                "one" => {}
                "many" => {
                    return Err(ReasonCode::JoinFansOut.at(format!(
                        "{} is a join_many from {}: it would repeat rows of the fact",
                        hop.alias, hop.owner
                    )))
                }
                "cross" => {
                    return Err(ReasonCode::CrossJoin
                        .at(format!("{} is a join_cross from {}", hop.alias, hop.owner)))
                }
                _ => {
                    return Err(ReasonCode::JoinKindUnknown
                        .at(format!("the kind of join {} is unknown", hop.alias)))
                }
            }
            if hop.filtered {
                return Err(ReasonCode::JoinedSourceFiltered.at(format!(
                    "{} has where: filters a join to a dimension cannot express",
                    hop.alias
                )));
            }
            last_table = Some(hop.label.clone());
            cur = hop.target;
            hops.push(hop);
        }
        Err(unreadable("an empty path"))
    }
}

fn unwrap_parens(mut toks: &[Tok]) -> &[Tok] {
    while toks.len() >= 2 && toks.first() == Some(&Tok::P('(')) && toks.last() == Some(&Tok::P(')'))
    {
        let mut level = 0usize;
        let mut wraps_all = true;
        for (i, t) in toks.iter().enumerate() {
            match t {
                Tok::P('(') => level += 1,
                Tok::P(')') => {
                    level -= 1;
                    if level == 0 && i + 1 < toks.len() {
                        wraps_all = false;
                        break;
                    }
                }
                _ => {}
            }
        }
        if wraps_all {
            toks = &toks[1..toks.len() - 1];
        } else {
            break;
        }
    }
    toks
}

fn split_top_call(toks: &[Tok]) -> Option<(String, Vec<Vec<Tok>>)> {
    let Tok::Id(name) = toks.first()? else {
        return None;
    };
    if toks.get(1) != Some(&Tok::P('(')) || toks.last() != Some(&Tok::P(')')) {
        return None;
    }
    let mut args = vec![Vec::new()];
    let mut level = 0usize;
    for (i, t) in toks[2..].iter().enumerate() {
        match t {
            Tok::P('(') => {
                level += 1;
                args.last_mut().expect("one").push(t.clone());
            }
            Tok::P(')') if level == 0 => {
                if 2 + i + 1 != toks.len() {
                    return None;
                }
                break;
            }
            Tok::P(')') => {
                level -= 1;
                args.last_mut().expect("one").push(t.clone());
            }
            Tok::P(',') if level == 0 => args.push(Vec::new()),
            other => args.last_mut().expect("one").push(other.clone()),
        }
    }
    if args.len() == 1 && args[0].is_empty() {
        args.clear();
    }
    Some((name.clone(), args))
}

fn is_scalar_literal(toks: &[Tok]) -> bool {
    match toks {
        [Tok::Str(_)] | [Tok::Num(_)] | [Tok::P('-'), Tok::Num(_)] => true,
        [Tok::Id(w)] => w.eq_ignore_ascii_case("true") || w.eq_ignore_ascii_case("false"),
        _ => false,
    }
}

fn to_tok(text: &str) -> Tok {
    // a literal word compares with a value, so it is no column to join on
    if ["true", "false", "null"]
        .iter()
        .any(|w| text.eq_ignore_ascii_case(w))
    {
        return Tok::Str(text.to_string());
    }
    let mut chars = text.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if !c.is_ascii_alphanumeric() && c != '_' => Tok::P(c),
        (Some('\'' | '"'), _) => Tok::Str(text.to_string()),
        _ => Tok::Id(text.trim_matches('`').to_string()),
    }
}

// ================================================================================ families

#[derive(Debug, Clone)]
struct DimBuild {
    label: String,
    path: String,
    on: Vec<(String, String)>,
    key: Vec<String>,
    steps: Vec<JoinStep>,
    definition: String,
}

/// The way a `join_many` target is joined back to the base.
#[derive(Debug, Clone)]
struct Via {
    base: usize,
    root_label: String,
    /// `(fact column, base column)`.
    root_on: Vec<(String, String)>,
    root_key: Vec<String>,
    step: JoinStep,
}

#[derive(Debug, Clone)]
struct Family {
    fact: usize,
    fact_label: String,
    via: Option<Via>,
    dims: Vec<DimBuild>,
    group_by: Vec<String>,
    filters: Vec<Filter>,
    measures: Vec<Measure>,
    atoms: Vec<(String, String)>,
    tables: Vec<TableDecl>,
    /// The column of each group-by path of the block, in order.
    path_cols: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    Fact,
    Base,
}

/// What every family of one block shares.
struct Block<'a> {
    base: usize,
    group: Vec<Vec<String>>,
    filters: &'a [Filter],
    /// Row filters in Malloy filter syntax, on the base.
    wheres: &'a [String],
}

fn step_of(h: &Hop) -> JoinStep {
    JoinStep {
        from: h.owner.clone(),
        alias: h.alias.clone(),
        to: h.label.clone(),
        cardinality: "many_to_one",
        on: h
            .pairs
            .iter()
            .map(|(f, t)| StepColumns {
                from_column: f.clone(),
                to_column: t.clone(),
            })
            .collect(),
        fan_out: false,
        evidence: h.evidence,
    }
}

impl Engine<'_> {
    fn new_family(&self, fact: usize, via: Option<Via>) -> R<Family> {
        let fact_label = self.table_of(fact)?;
        let tables = vec![self.decl_of(fact, &fact_label)];
        Ok(Family {
            fact,
            fact_label,
            via,
            dims: Vec::new(),
            group_by: Vec::new(),
            filters: Vec::new(),
            measures: Vec::new(),
            atoms: Vec::new(),
            tables,
            path_cols: Vec::new(),
        })
    }

    /// `TABLE.COLUMN` of a path, joining the dimensions it passes through.
    fn col_in(&self, fam: &mut Family, origin: Origin, parts: &[String]) -> R<String> {
        let start = match origin {
            Origin::Fact => fam.fact,
            Origin::Base => fam.via.as_ref().expect("a via family").base,
        };
        let walked = self.walk(start, parts)?;
        let root = match origin {
            Origin::Fact => None,
            Origin::Base => fam.via.clone(),
        };
        if walked.hops.is_empty() && root.is_none() {
            return Ok(format!("{}.{}", fam.fact_label, walked.column));
        }
        let mut labels: Vec<String> = Vec::new();
        if let Some(v) = &root {
            labels.push(v.root_label.clone());
        }
        for h in &walked.hops {
            let mut l = h.label.clone();
            if l == fam.fact_label || labels.contains(&l) {
                l = format!("{l}@{}", h.alias);
            }
            labels.push(l);
        }
        let label = labels.join(">");
        if !fam.dims.iter().any(|d| d.label == label) {
            let aliases: Vec<String> = walked.hops.iter().map(|h| h.alias.clone()).collect();
            let (on, key, mut steps, path) = match &root {
                Some(v) => (
                    v.root_on.clone(),
                    v.root_key.clone(),
                    vec![v.step.clone()],
                    std::iter::once(v.root_label.clone())
                        .chain(aliases)
                        .collect::<Vec<_>>()
                        .join("."),
                ),
                None => {
                    let first = &walked.hops[0];
                    let to: BTreeSet<String> =
                        first.pairs.iter().map(|(_, t)| t.to_lowercase()).collect();
                    let k: BTreeSet<String> = first.key.iter().map(|c| c.to_lowercase()).collect();
                    let key = if !k.is_empty() && k == to {
                        first.key.clone()
                    } else {
                        Vec::new()
                    };
                    (first.pairs.clone(), key, Vec::new(), aliases.join("."))
                }
            };
            steps.extend(walked.hops.iter().map(step_of));
            let definition = definition(&fam.fact_label, &root, &walked.hops, &labels);
            // the table the cube joins: a real table, or the virtual dimension of a chain
            if labels.len() == 1 {
                match (&root, walked.hops.first()) {
                    (Some(v), _) => fam.tables.push(self.decl_of(v.base, &v.root_label)),
                    (None, Some(h)) => match h.target {
                        Some(t) => fam.tables.push(self.decl_of(t, &label)),
                        None => fam.tables.push(TableDecl {
                            name: label.clone(),
                            rows: None,
                            key: Vec::new(),
                            distinct: BTreeMap::new(),
                        }),
                    },
                    (None, None) => {}
                }
            } else {
                fam.tables.push(TableDecl {
                    name: label.clone(),
                    rows: None,
                    key: key.clone(),
                    distinct: BTreeMap::new(),
                });
            }
            fam.dims.push(DimBuild {
                label: label.clone(),
                path,
                on,
                key,
                steps,
                definition,
            });
        }
        Ok(format!("{label}.{}", walked.column))
    }

    /// Row filters read from the text of a Malloy `where:`.
    fn filters_of(&self, fam: &mut Family, origin: Origin, toks: &[Tok]) -> R<Vec<Filter>> {
        if toks.is_empty() {
            return Err(ReasonCode::FilterNotRepresentable.at("an empty filter"));
        }
        let owner = match origin {
            Origin::Fact => fam.fact,
            Origin::Base => fam.via.as_ref().expect("a via family").base,
        };
        let mut dim_stack = BTreeSet::new();
        let mut bp = BoolParser {
            eng: self,
            owner,
            toks,
            pos: 0,
            dim_stack: &mut dim_stack,
        };
        let expr = bp.parse_all()?;
        let nnf = push_not(expr, false);
        let mut conjuncts = Vec::new();
        flatten_and(nnf, &mut conjuncts);
        let mut out = Vec::new();
        let mut ne_groups: BTreeMap<String, (Vec<String>, Vec<Value>)> = BTreeMap::new();
        let mut ne_order: Vec<String> = Vec::new();
        for c in conjuncts {
            match c {
                BoolExpr::Pred { path, op, value } => {
                    if op == FilterOp::Ne
                        && matches!(value, Value::String(_) | Value::Number(_) | Value::Bool(_))
                    {
                        let key = path.join(".").to_lowercase();
                        let entry = ne_groups.entry(key.clone()).or_insert_with(|| {
                            ne_order.push(key);
                            (path, Vec::new())
                        });
                        if !entry.1.contains(&value) {
                            entry.1.push(value);
                        }
                    } else {
                        let column = self.col_in(fam, origin, &path)?;
                        let f = Filter {
                            column,
                            op,
                            value,
                            selectivity: None,
                        };
                        if !out.contains(&f) {
                            out.push(f);
                        }
                    }
                }
                BoolExpr::Or(a, b) => {
                    let mut disjuncts = Vec::new();
                    flatten_or(BoolExpr::Or(a, b), &mut disjuncts);
                    // Collapse same-column `=` disjunctions into a lossless `IN (...)` filter.
                    let mut target_path: Option<(String, Vec<String>)> = None;
                    let mut values = Vec::new();
                    let mut ok = true;
                    for d in disjuncts {
                        match d {
                            BoolExpr::Pred {
                                path,
                                op: FilterOp::Eq,
                                value,
                            } if matches!(
                                value,
                                Value::String(_) | Value::Number(_) | Value::Bool(_)
                            ) =>
                            {
                                let key = path.join(".").to_lowercase();
                                match &target_path {
                                    None => target_path = Some((key, path)),
                                    Some((k, _)) if *k == key => {}
                                    Some(_) => {
                                        ok = false;
                                        break;
                                    }
                                }
                                if !values.contains(&value) {
                                    values.push(value);
                                }
                            }
                            _ => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if !ok {
                        return Err(ReasonCode::FilterNotRepresentable.at(
                            "an or condition that cannot be collapsed to an IN filter on one column",
                        ));
                    }
                    let (_, path) = target_path.expect("at least two disjuncts");
                    let column = self.col_in(fam, origin, &path)?;
                    let f = if values.len() == 1 {
                        Filter {
                            column,
                            op: FilterOp::Eq,
                            value: values.remove(0),
                            selectivity: None,
                        }
                    } else {
                        Filter {
                            column,
                            op: FilterOp::In,
                            value: Value::Array(values),
                            selectivity: None,
                        }
                    };
                    if !out.contains(&f) {
                        out.push(f);
                    }
                }
                BoolExpr::And(_, _) | BoolExpr::Not(_) => unreachable!("flattened NNF"),
            }
        }
        for key in ne_order {
            let (path, mut vals) = ne_groups.remove(&key).expect("present");
            let column = self.col_in(fam, origin, &path)?;
            let f = if vals.len() == 1 {
                Filter {
                    column,
                    op: FilterOp::Ne,
                    value: vals.remove(0),
                    selectivity: None,
                }
            } else {
                Filter {
                    column,
                    op: FilterOp::NotIn,
                    value: Value::Array(vals),
                    selectivity: None,
                }
            };
            if !out.contains(&f) {
                out.push(f);
            }
        }
        Ok(out)
    }

    /// A family on the base (`alias` is `None`) or on the target of the base's `join_many`
    /// `alias`, with the block's group-by columns and filters resolved on it.
    fn family(&self, blk: &Block<'_>, alias: Option<&str>) -> R<Family> {
        let mut fam = match alias {
            None => self.new_family(blk.base, None)?,
            Some(alias) => {
                let hop = self.hop(blk.base, alias)?;
                let Some(target) = hop.target else {
                    return Err(ReasonCode::JoinTargetUnknown
                        .at(format!("{alias} joins a table, not a source of the model")));
                };
                let root_label = self.table_of(blk.base)?;
                let fact_label = self.table_of(target)?;
                if root_label == fact_label {
                    return Err(ReasonCode::LabelCollision.at(format!(
                        "{} and {} read the same table",
                        self.src(blk.base).name,
                        self.src(target).name
                    )));
                }
                // the joined facts find their base row only when the base side is a key
                let base_cols: BTreeSet<String> =
                    hop.pairs.iter().map(|(b, _)| b.to_lowercase()).collect();
                let key = self.key_of(blk.base);
                let key_set: BTreeSet<String> = key.iter().map(|c| c.to_lowercase()).collect();
                if key_set.is_empty() || key_set != base_cols {
                    return Err(ReasonCode::ReverseKeyUnknown.at(format!(
                        "the join columns of {alias} are not a declared key of {}",
                        self.src(blk.base).name
                    )));
                }
                let step = JoinStep {
                    from: fact_label.clone(),
                    alias: format!("(back to {})", self.src(blk.base).name),
                    to: root_label.clone(),
                    cardinality: "many_to_one",
                    on: hop
                        .pairs
                        .iter()
                        .map(|(b, f)| StepColumns {
                            from_column: f.clone(),
                            to_column: b.clone(),
                        })
                        .collect(),
                    fan_out: false,
                    evidence: "base_key_declared",
                };
                let via = Via {
                    base: blk.base,
                    root_label,
                    root_on: hop
                        .pairs
                        .iter()
                        .map(|(b, f)| (f.clone(), b.clone()))
                        .collect(),
                    root_key: key,
                    step,
                };
                self.new_family(target, Some(via))?
            }
        };
        // filters of the fact's own source
        let own_filters = self.src(fam.fact).filters.clone();
        for text in &own_filters {
            let toks = lex(text).map_err(|()| unreadable("a source filter"))?;
            let mut fs = self.filters_of(&mut fam, Origin::Fact, &toks)?;
            fam.filters.append(&mut fs);
        }
        // the base's filters and the output's, on the base
        let origin = if fam.via.is_some() {
            Origin::Base
        } else {
            Origin::Fact
        };
        if fam.via.is_some() {
            let base_filters = self.src(blk.base).filters.clone();
            for text in &base_filters {
                let toks = lex(text).map_err(|()| unreadable("a source filter"))?;
                let mut fs = self.filters_of(&mut fam, origin, &toks)?;
                fam.filters.append(&mut fs);
            }
        }
        for f in blk.filters {
            let Some(parts) = dotted(&lex(&f.column).map_err(|()| unreadable("a filter path"))?)
            else {
                return Err(unreadable("a filter column that is not a path"));
            };
            let column = self.col_in(&mut fam, origin, &parts)?;
            fam.filters.push(Filter {
                column,
                ..f.clone()
            });
        }
        for text in blk.wheres {
            let toks = lex(text).map_err(|()| unreadable("a row filter"))?;
            for f in self.filters_of(&mut fam, origin, &toks)? {
                if !fam.filters.contains(&f) {
                    fam.filters.push(f);
                }
            }
        }
        for parts in &blk.group {
            let col = self.col_in(&mut fam, origin, parts)?;
            fam.path_cols.push(col.clone());
            if !fam.group_by.contains(&col) {
                fam.group_by.push(col);
            }
        }
        Ok(fam)
    }
}

#[derive(Debug, Clone)]
enum BoolExpr {
    Pred {
        path: Vec<String>,
        op: FilterOp,
        value: Value,
    },
    Not(Box<BoolExpr>),
    And(Box<BoolExpr>, Box<BoolExpr>),
    Or(Box<BoolExpr>, Box<BoolExpr>),
}

struct BoolParser<'a> {
    eng: &'a Engine<'a>,
    owner: usize,
    toks: &'a [Tok],
    pos: usize,
    dim_stack: &'a mut BTreeSet<(usize, String)>,
}

impl BoolParser<'_> {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn parse_all(&mut self) -> R<BoolExpr> {
        let expr = self.parse_or()?;
        if self.pos < self.toks.len() {
            return Err(
                ReasonCode::FilterNotRepresentable.at("unexpected tokens in a filter expression")
            );
        }
        Ok(expr)
    }

    fn parse_or(&mut self) -> R<BoolExpr> {
        let mut left = self.parse_and()?;
        while self.peek().is_some_and(|t| t.is_id("or")) {
            self.pos += 1;
            let right = self.parse_and()?;
            left = BoolExpr::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> R<BoolExpr> {
        let mut left = self.parse_not()?;
        while self.peek().is_some_and(|t| t.is_id("and")) {
            self.pos += 1;
            let right = self.parse_not()?;
            left = BoolExpr::And(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_not(&mut self) -> R<BoolExpr> {
        if self.peek().is_some_and(|t| t.is_id("not")) {
            self.pos += 1;
            let inner = self.parse_not()?;
            return Ok(BoolExpr::Not(Box::new(inner)));
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> R<BoolExpr> {
        if self.peek() == Some(&Tok::P('(')) {
            self.pos += 1;
            let inner = self.parse_or()?;
            if self.peek() != Some(&Tok::P(')')) {
                return Err(ReasonCode::FilterNotRepresentable
                    .at("an unclosed parenthesis in a filter expression"));
            }
            self.pos += 1;
            return Ok(inner);
        }
        let path = self.parse_path()?;
        if self.peek().is_some_and(|t| t.is_id("is")) {
            self.pos += 1;
            let negated = if self.peek().is_some_and(|t| t.is_id("not")) {
                self.pos += 1;
                true
            } else {
                false
            };
            if !self.peek().is_some_and(|t| t.is_id("null")) {
                return Err(ReasonCode::FilterNotRepresentable
                    .at("an IS check other than IS NULL or IS NOT NULL"));
            }
            self.pos += 1;
            let op = if negated {
                FilterOp::IsNotNull
            } else {
                FilterOp::IsNull
            };
            return self.resolve_pred(path, op, Value::Null);
        }
        if matches!(self.peek(), Some(Tok::P('=' | '!' | '<' | '>'))) {
            let op = self.parse_cmp_op()?;
            let (op, value) = self.parse_literal(op)?;
            return self.resolve_pred(path, op, value);
        }
        // Bare boolean column or inlined boolean dimension.
        self.resolve_bare(path)
    }

    fn parse_path(&mut self) -> R<Vec<String>> {
        let Some(Tok::Id(first)) = self.peek().cloned() else {
            return Err(ReasonCode::FilterNotRepresentable
                .at("a condition that is not a comparison with a literal"));
        };
        let reserved = [
            "and", "or", "not", "is", "null", "true", "false", "when", "else",
        ]
        .iter()
        .any(|k| first.eq_ignore_ascii_case(k));
        if reserved {
            return Err(ReasonCode::FilterNotRepresentable
                .at("a condition that is not a comparison with a literal"));
        }
        self.pos += 1;
        let mut parts = vec![first];
        while self.peek() == Some(&Tok::P('.')) {
            match self.toks.get(self.pos + 1).cloned() {
                Some(Tok::Id(next)) => {
                    parts.push(next);
                    self.pos += 2;
                }
                _ => {
                    return Err(ReasonCode::FilterNotRepresentable.at("a filter path ends in a dot"))
                }
            }
        }
        if self.peek() == Some(&Tok::P('(')) {
            return Err(
                ReasonCode::FilterNotRepresentable.at("a function call inside a filter expression")
            );
        }
        Ok(parts)
    }

    fn parse_cmp_op(&mut self) -> R<FilterOp> {
        let first = self.peek().cloned();
        self.pos += 1;
        let second = self.peek().cloned();
        match (first, second) {
            (Some(Tok::P('!')), Some(Tok::P('='))) => {
                self.pos += 1;
                Ok(FilterOp::Ne)
            }
            (Some(Tok::P('<')), Some(Tok::P('>'))) => {
                self.pos += 1;
                Ok(FilterOp::Ne)
            }
            (Some(Tok::P('<')), Some(Tok::P('='))) => {
                self.pos += 1;
                Ok(FilterOp::Le)
            }
            (Some(Tok::P('>')), Some(Tok::P('='))) => {
                self.pos += 1;
                Ok(FilterOp::Ge)
            }
            (Some(Tok::P('=')), _) => Ok(FilterOp::Eq),
            (Some(Tok::P('<')), _) => Ok(FilterOp::Lt),
            (Some(Tok::P('>')), _) => Ok(FilterOp::Gt),
            _ => Err(ReasonCode::FilterNotRepresentable.at("an unreadable comparison")),
        }
    }

    fn parse_literal(&mut self, op: FilterOp) -> R<(FilterOp, Value)> {
        match (self.peek().cloned(), self.toks.get(self.pos + 1).cloned()) {
            (Some(Tok::Str(s)), _) => {
                self.pos += 1;
                Ok((op, Value::String(s)))
            }
            (Some(Tok::Num(n)), _) => {
                self.pos += 1;
                Ok((op, number(&n)))
            }
            (Some(Tok::P('-')), Some(Tok::Num(n))) => {
                self.pos += 2;
                Ok((op, number(&format!("-{n}"))))
            }
            (Some(Tok::Id(w)), _) if w.eq_ignore_ascii_case("true") => {
                self.pos += 1;
                Ok((op, Value::Bool(true)))
            }
            (Some(Tok::Id(w)), _) if w.eq_ignore_ascii_case("false") => {
                self.pos += 1;
                Ok((op, Value::Bool(false)))
            }
            (Some(Tok::Id(w)), _) if w.eq_ignore_ascii_case("null") => {
                self.pos += 1;
                match op {
                    FilterOp::Eq => Ok((FilterOp::IsNull, Value::Null)),
                    FilterOp::Ne => Ok((FilterOp::IsNotNull, Value::Null)),
                    _ => Err(ReasonCode::FilterNotRepresentable.at("an ordering against null")),
                }
            }
            _ => {
                Err(ReasonCode::FilterNotRepresentable
                    .at("a comparison with something but a literal"))
            }
        }
    }

    fn is_dim_name(&self, name: &str) -> bool {
        self.eng.join_of(self.owner, name).is_none()
            && self
                .eng
                .src(self.owner)
                .dimensions
                .iter()
                .any(|d| d.name.eq_ignore_ascii_case(name))
    }

    fn resolve_bare(&mut self, path: Vec<String>) -> R<BoolExpr> {
        if path.len() == 1 && self.eng.join_of(self.owner, &path[0]).is_none() {
            if let Some(dim) = self
                .eng
                .src(self.owner)
                .dimensions
                .iter()
                .find(|d| d.name.eq_ignore_ascii_case(&path[0]))
            {
                let expr = dim.expression.trim();
                let plain = expr.trim_matches('`');
                if is_name(plain) && (plain.len() + 2 == expr.len() || plain.len() == expr.len()) {
                    if self.is_dim_name(plain) {
                        return self.inline_bool_dim(&dim.name, expr);
                    }
                    return Ok(BoolExpr::Pred {
                        path: vec![plain.to_string()],
                        op: FilterOp::Eq,
                        value: Value::Bool(true),
                    });
                }
                return self.inline_bool_dim(&dim.name, expr);
            }
        }
        Ok(BoolExpr::Pred {
            path,
            op: FilterOp::Eq,
            value: Value::Bool(true),
        })
    }

    fn resolve_pred(&mut self, path: Vec<String>, op: FilterOp, value: Value) -> R<BoolExpr> {
        if path.len() == 1 && self.eng.join_of(self.owner, &path[0]).is_none() {
            if let Some(dim) = self
                .eng
                .src(self.owner)
                .dimensions
                .iter()
                .find(|d| d.name.eq_ignore_ascii_case(&path[0]))
            {
                let expr = dim.expression.trim();
                let plain = expr.trim_matches('`');
                if is_name(plain) && (plain.len() + 2 == expr.len() || plain.len() == expr.len()) {
                    if self.is_dim_name(plain) {
                        let key = (self.owner, dim.name.to_lowercase());
                        if self.dim_stack.contains(&key) {
                            return Err(ReasonCode::FilterNotRepresentable.at(format!(
                                "cyclic boolean dimension reference {} in filter",
                                dim.name
                            )));
                        }
                        if self.dim_stack.len() >= MAX_DEPTH {
                            return Err(ReasonCode::FilterNotRepresentable
                                .at("boolean dimension references nest too deeply in filter"));
                        }
                        self.dim_stack.insert(key.clone());
                        let res = self.resolve_pred(vec![plain.to_string()], op, value);
                        self.dim_stack.remove(&key);
                        return res;
                    }
                    return Ok(BoolExpr::Pred {
                        path: vec![plain.to_string()],
                        op,
                        value,
                    });
                }
                match (op, &value) {
                    (FilterOp::Eq, Value::Bool(true)) | (FilterOp::Ne, Value::Bool(false)) => {
                        return self.inline_bool_dim(&dim.name, expr);
                    }
                    (FilterOp::Eq, Value::Bool(false)) | (FilterOp::Ne, Value::Bool(true)) => {
                        let inner = self.inline_bool_dim(&dim.name, expr)?;
                        return Ok(BoolExpr::Not(Box::new(inner)));
                    }
                    _ => {
                        return Err(ReasonCode::FilterNotRepresentable.at(format!(
                            "{} of {} is an expression",
                            dim.name,
                            self.eng.src(self.owner).name
                        )));
                    }
                }
            }
        }
        Ok(BoolExpr::Pred { path, op, value })
    }

    fn inline_bool_dim(&mut self, name: &str, expr: &str) -> R<BoolExpr> {
        let key = (self.owner, name.to_lowercase());
        if self.dim_stack.contains(&key) {
            return Err(ReasonCode::FilterNotRepresentable.at(format!(
                "cyclic boolean dimension reference {name} in filter"
            )));
        }
        if self.dim_stack.len() >= MAX_DEPTH {
            return Err(ReasonCode::FilterNotRepresentable
                .at("boolean dimension references nest too deeply in filter"));
        }
        let toks = lex(expr).map_err(|()| {
            ReasonCode::FilterNotRepresentable
                .at(format!("dimension {name} could not be read as a filter"))
        })?;
        self.dim_stack.insert(key.clone());
        let mut sub = BoolParser {
            eng: self.eng,
            owner: self.owner,
            toks: &toks,
            pos: 0,
            dim_stack: self.dim_stack,
        };
        let res = sub.parse_all();
        self.dim_stack.remove(&key);
        res
    }
}

fn push_not(expr: BoolExpr, negated: bool) -> BoolExpr {
    match (expr, negated) {
        (BoolExpr::Not(inner), n) => push_not(*inner, !n),
        (BoolExpr::And(a, b), false) => {
            BoolExpr::And(Box::new(push_not(*a, false)), Box::new(push_not(*b, false)))
        }
        (BoolExpr::And(a, b), true) => {
            BoolExpr::Or(Box::new(push_not(*a, true)), Box::new(push_not(*b, true)))
        }
        (BoolExpr::Or(a, b), false) => {
            BoolExpr::Or(Box::new(push_not(*a, false)), Box::new(push_not(*b, false)))
        }
        (BoolExpr::Or(a, b), true) => {
            BoolExpr::And(Box::new(push_not(*a, true)), Box::new(push_not(*b, true)))
        }
        (BoolExpr::Pred { path, op, value }, false) => BoolExpr::Pred { path, op, value },
        (BoolExpr::Pred { path, op, value }, true) => {
            let flipped = match op {
                FilterOp::Eq => FilterOp::Ne,
                FilterOp::Ne => FilterOp::Eq,
                FilterOp::Lt => FilterOp::Ge,
                FilterOp::Le => FilterOp::Gt,
                FilterOp::Gt => FilterOp::Le,
                FilterOp::Ge => FilterOp::Lt,
                FilterOp::In => FilterOp::NotIn,
                FilterOp::NotIn => FilterOp::In,
                FilterOp::IsNull => FilterOp::IsNotNull,
                FilterOp::IsNotNull => FilterOp::IsNull,
            };
            BoolExpr::Pred {
                path,
                op: flipped,
                value,
            }
        }
    }
}

fn flatten_and(expr: BoolExpr, out: &mut Vec<BoolExpr>) {
    match expr {
        BoolExpr::And(a, b) => {
            flatten_and(*a, out);
            flatten_and(*b, out);
        }
        other => out.push(other),
    }
}

fn flatten_or(expr: BoolExpr, out: &mut Vec<BoolExpr>) {
    match expr {
        BoolExpr::Or(a, b) => {
            flatten_or(*a, out);
            flatten_or(*b, out);
        }
        other => out.push(other),
    }
}

fn number(text: &str) -> Value {
    if let Ok(i) = text.parse::<i64>() {
        return Value::from(i);
    }
    text.parse::<f64>()
        .ok()
        .and_then(serde_json::Number::from_f64)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

fn definition(fact: &str, root: &Option<Via>, hops: &[Hop], labels: &[String]) -> String {
    let mut text = fact.to_string();
    let mut prev = fact.to_string();
    let mut idx = 0;
    if let Some(v) = root {
        let on: Vec<String> = v
            .root_on
            .iter()
            .map(|(f, b)| format!("{fact}.{f} = {}.{b}", v.root_label))
            .collect();
        text.push_str(&format!(
            " LEFT JOIN {} ON {}",
            v.root_label,
            on.join(" AND ")
        ));
        prev = v.root_label.clone();
        idx = 1;
    }
    for h in hops {
        let label = &labels[idx];
        idx += 1;
        let on: Vec<String> = h
            .pairs
            .iter()
            .map(|(f, t)| format!("{prev}.{f} = {label}.{t}"))
            .collect();
        text.push_str(&format!(" LEFT JOIN {label} ON {}", on.join(" AND ")));
        prev = label.clone();
    }
    text
}

// ================================================================================ translation

/// One planned measure, before it is joined into the report.
struct Compiled {
    additivity: Additivity,
    formula: String,
    components: Vec<(Option<String>, String)>,
    numerator: Vec<String>,
    denominator: Vec<String>,
    facts: Vec<String>,
}

fn render(node: &Node, names: &[String], out: &mut String) {
    match node {
        Node::Atom(i) => out.push_str(&names[*i]),
        Node::Num(n) => out.push_str(n),
        Node::Neg(n) => {
            out.push('-');
            render(n, names, out);
        }
        Node::NullIfZero(n) => {
            out.push_str("NULLIF(");
            render(n, names, out);
            out.push_str(", 0)");
        }
        Node::Bin(op, a, b) => {
            out.push('(');
            render(a, names, out);
            out.push_str(&format!(" {op} "));
            render(b, names, out);
            out.push(')');
        }
        Node::Pick { arms, other } => {
            out.push_str("CASE");
            for (v, cond) in arms {
                out.push_str(" WHEN ");
                for t in cond {
                    match t {
                        Tok::Id(w) => out.push_str(&format!("{w} ")),
                        Tok::Num(_) | Tok::Str(_) => out.push_str("? "),
                        Tok::P(c) => out.push_str(&format!("{c} ")),
                    }
                }
                out.push_str("THEN ");
                render(v, names, out);
            }
            if let Some(o) = other {
                out.push_str(" ELSE ");
                render(o, names, out);
            }
            out.push_str(" END");
        }
    }
}

fn collect_roles(node: &Node, role: &str, out: &mut Vec<(usize, String)>) {
    match node {
        Node::Atom(i) => out.push((*i, role.to_string())),
        Node::Num(_) => {}
        Node::Neg(n) | Node::NullIfZero(n) => collect_roles(n, role, out),
        Node::Bin('/', a, b) if role == "part" => {
            collect_roles(a, "numerator", out);
            collect_roles(b, "denominator", out);
        }
        Node::Bin(_, a, b) => {
            collect_roles(a, role, out);
            collect_roles(b, role, out);
        }
        Node::Pick { arms, other } => {
            for (n, _) in arms {
                collect_roles(n, role, out);
            }
            if let Some(n) = other {
                collect_roles(n, role, out);
            }
        }
    }
}

impl Engine<'_> {
    /// Parse `text` as a measure of `base` and add its aggregates to `fams`.
    fn compile(
        &self,
        blk: &Block<'_>,
        grain: &[String],
        fams: &mut BTreeMap<Option<String>, Family>,
        name: &str,
        text: &str,
    ) -> R<Compiled> {
        let mut parser = Parser {
            eng: self,
            toks: Vec::new(),
            pos: 0,
            atoms: Vec::new(),
            stack: Vec::new(),
        };
        let node = parser.text(text, blk.base, &None, 0)?;
        let atoms = parser.atoms;
        // `pick` conditions must read the grain only
        check_picks(&node, grain)?;
        let mut order = Vec::new();
        atoms_of(&node, &mut order);
        let mut roles = Vec::new();
        collect_roles(&node, "part", &mut roles);
        if roles.is_empty() {
            return Err(ReasonCode::UnsupportedExpression.at("the expression has no aggregate"));
        }
        let single = matches!(node, Node::Atom(_));
        let mut names = vec![String::new(); atoms.len()];
        // the names as the formula reads them
        let mut read = vec![String::new(); atoms.len()];
        // whether an atom gives 0, not NULL, where it has no value
        let mut zeroed = vec![false; atoms.len()];
        let wanted = wanted_names(
            name,
            single,
            &roles.iter().map(|(_, r)| r.as_str()).collect::<Vec<_>>(),
        );
        let mut components = Vec::new();
        let (mut numerator, mut denominator) = (Vec::new(), Vec::new());
        let mut facts: Vec<String> = Vec::new();
        for ((i, role), want) in roles.iter().zip(wanted) {
            let atom = &atoms[*i];
            let key = atom.route.clone();
            if !fams.contains_key(&key) {
                fams.insert(key.clone(), self.family(blk, atom.route.as_deref())?);
            }
            let fam = fams.get_mut(&key).expect("inserted");
            let column = atom
                .column
                .as_ref()
                .map(|c| format!("{}.{c}", fam.fact_label));
            let mut filters = Vec::new();
            for (origin, toks) in &atom.filters {
                for f in self.filters_of(fam, *origin, toks)? {
                    if !filters.contains(&f) {
                        filters.push(f);
                    }
                }
            }
            let cube_name = column_of(
                fam,
                &want,
                Measure {
                    name: String::new(),
                    agg: atom.agg,
                    column,
                    expr: None,
                    filters,
                    empty_as_zero: matches!(atom.agg, Agg::Sum | Agg::Count),
                },
            );
            if !facts.contains(&fam.fact_label) {
                facts.push(fam.fact_label.clone());
            }
            names[*i] = cube_name.clone();
            let counts = matches!(atom.agg, Agg::Count | Agg::CountDistinct);
            // a joined family has no row for a group without matches
            read[*i] = if key.is_some() && (counts || atom.agg == Agg::Sum) {
                format!("COALESCE({cube_name}, 0)")
            } else {
                cube_name.clone()
            };
            zeroed[*i] = atom.agg == Agg::Sum || (key.is_some() && counts);
            match role.as_str() {
                "numerator" => numerator.push(cube_name.clone()),
                "denominator" => denominator.push(cube_name.clone()),
                _ => {}
            }
            components.push((key, cube_name));
        }
        let guarded = guard_divisors(&node, &zeroed);
        let mut formula = String::new();
        render(&guarded, &read, &mut formula);
        if let Node::Bin(_, a, b) = &guarded {
            if is_ratio(&guarded) {
                formula = format!("{} / {}", unparen(a, &read), unparen(b, &read));
            }
        }
        Ok(Compiled {
            additivity: additivity(&node, &atoms),
            formula,
            components,
            numerator: if is_ratio(&node) {
                numerator
            } else {
                Vec::new()
            },
            denominator: if is_ratio(&node) {
                denominator
            } else {
                Vec::new()
            },
            facts,
        })
    }
}

fn unparen(node: &Node, names: &[String]) -> String {
    let mut s = String::new();
    render(node, names, &mut s);
    s
}

fn check_picks(node: &Node, grain: &[String]) -> R<()> {
    match node {
        Node::Atom(_) | Node::Num(_) => Ok(()),
        Node::Neg(n) | Node::NullIfZero(n) => check_picks(n, grain),
        Node::Bin(_, a, b) => {
            check_picks(a, grain)?;
            check_picks(b, grain)
        }
        Node::Pick { arms, other } => {
            for (value, cond) in arms {
                check_picks(value, grain)?;
                check_condition(cond, grain)?;
            }
            if let Some(o) = other {
                check_picks(o, grain)?;
            }
            Ok(())
        }
    }
}

/// Every name of a `pick` condition must be a group-by path of the output.
fn check_condition(cond: &[Tok], grain: &[String]) -> R<()> {
    let mut i = 0;
    while i < cond.len() {
        if let Tok::Id(first) = &cond[i] {
            let keyword = ["and", "or", "not", "null", "true", "false", "is"]
                .iter()
                .any(|k| first.eq_ignore_ascii_case(k));
            let mut parts = vec![first.clone()];
            let mut j = i + 1;
            while j + 1 < cond.len() && cond[j] == Tok::P('.') {
                if let Tok::Id(n) = &cond[j + 1] {
                    parts.push(n.clone());
                    j += 2;
                } else {
                    break;
                }
            }
            if cond.get(j) == Some(&Tok::P('(')) {
                return Err(ReasonCode::PickConditionNotOnGrain
                    .at("a pick condition calls a function".to_string()));
            }
            if !keyword {
                let path = parts.join(".").to_lowercase();
                if !grain.contains(&path) {
                    return Err(ReasonCode::PickConditionNotOnGrain.at(format!(
                        "{} is not a group-by path of the output",
                        parts.join(".")
                    )));
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }
    Ok(())
}

/// The measure's name, expression, and nullability flag.
fn measure_text(m: &SpecMeasure) -> Result<(String, String, bool), Reason> {
    match m {
        SpecMeasure::Defined(d) => match &d.expression {
            Some(expr) => Ok((d.name.clone(), expr.clone(), d.nullable)),
            None => {
                let toks = lex(&d.name).map_err(|()| unreadable("a measure name"))?;
                match dotted(&toks) {
                    Some(parts) => Ok((
                        parts.last().expect("a part").clone(),
                        d.name.clone(),
                        d.nullable,
                    )),
                    None => Err(unreadable(
                        "a measure given by name must be a name or join.name; define an expression with a name",
                    )),
                }
            }
        },
        SpecMeasure::Name(s) => {
            let toks = lex(s).map_err(|()| unreadable("a measure name"))?;
            match dotted(&toks) {
                Some(parts) => Ok((parts.last().expect("a part").clone(), s.clone(), false)),
                None => Err(unreadable(
                    "a measure given by name must be a name or join.name; define an expression with a name",
                )),
            }
        }
    }
}

/// Whether `grain_col` is present in `group_by` (matching either full path or leaf column name).
fn grain_col_present(grain_col: &str, group_by: &[String]) -> bool {
    let target = grain_col.to_lowercase();
    group_by.iter().any(|p| {
        let lower = p.to_lowercase();
        let leaf = lower.rsplit('.').next().unwrap_or(&lower);
        lower == target || leaf == target
    })
}

/// Compute `OutputMetaReport` for an output, returning `None` when no product-level metadata or
/// omitted grain columns apply (preserving compact output for legacy v1 specs).
fn build_output_meta(o: &SpecOutput, shared_grain: &[String]) -> Option<OutputMetaReport> {
    let mut omitted_grain = Vec::new();
    if !shared_grain.is_empty() {
        let effective_group_by: Vec<String> = if o.families.is_empty() {
            o.group_by.clone()
        } else if !o.keys.is_empty() {
            o.keys.clone()
        } else {
            o.families
                .iter()
                .flat_map(|f| f.group_by.iter().cloned())
                .collect()
        };
        for col in shared_grain {
            if !grain_col_present(col, &effective_group_by) {
                omitted_grain.push(col.clone());
            }
        }
    }
    let has_meta = o.row_kind.is_some()
        || o.scope.is_some()
        || !omitted_grain.is_empty()
        || !o.derived_columns.is_empty()
        || !o.non_semantic.is_empty()
        || !o.gaps.is_empty();
    has_meta.then(|| OutputMetaReport {
        output: o.id.clone(),
        row_kind: o.row_kind.clone(),
        scope: o.scope.clone(),
        omitted_grain,
        derived_columns: o.derived_columns.clone(),
        non_semantic: o.non_semantic.clone(),
        gaps: o.gaps.clone(),
    })
}

struct Accumulator {
    outputs: Vec<CubeSpec>,
    tables: Vec<TableDecl>,
    measures: Vec<MeasureCoverage>,
    join_plans: Vec<JoinPlan>,
    merges: Vec<MergePlan>,
}

/// One family (or a plain output) of the spec, planned.
struct BlockResult {
    cubes: Vec<(String, String)>,
    /// The cube column of each group-by path, in order (empty when the block failed).
    path_cols: Vec<String>,
}

impl Engine<'_> {
    #[allow(clippy::too_many_arguments)]
    /// The `serve` translator over the file that defines `source` and what it imports.
    fn translator(&self, source: usize) -> Result<Rc<CubeTranslator>, String> {
        let file = &self.src(source).file;
        if let Some(known) = self.translators.borrow().get(file) {
            return Ok(known.clone());
        }
        let text = self
            .model
            .import("", file)
            .ok_or_else(|| format!("the text of {file} is not at hand"))?;
        let load = |from: &str, spec: &str| self.model.import(from, spec);
        let read = Rc::new(CubeTranslator::read(text, &load));
        self.translators
            .borrow_mut()
            .insert(file.clone(), read.clone());
        Ok(read)
    }

    /// A measure the native reading refuses, as aggregates the base cube can hold.
    fn compile_translated(
        &self,
        blk: &Block<'_>,
        fams: &mut BTreeMap<Option<String>, Family>,
        name: &str,
        text: &str,
    ) -> Result<Compiled, String> {
        let rolled =
            self.translator(blk.base)?
                .rolled(self.schema, &self.src(blk.base).name, text)?;
        let fam = fams.get_mut(&None).expect("base family");
        let roles: Vec<&str> = rolled.atoms.iter().map(|a| a.role).collect();
        let wanted = wanted_names(name, rolled.single(), &roles);
        let mut names = Vec::new();
        for (atom, want) in rolled.atoms.iter().zip(wanted) {
            names.push(column_of(
                fam,
                &want,
                Measure {
                    name: String::new(),
                    agg: atom.agg,
                    column: atom
                        .column
                        .as_ref()
                        .map(|c| format!("{}.{c}", fam.fact_label)),
                    expr: atom.expr.clone(),
                    filters: Vec::new(),
                    empty_as_zero: matches!(atom.agg, Agg::Sum | Agg::Count),
                },
            ));
        }
        let of_role = |role: &str| -> Vec<String> {
            rolled
                .atoms
                .iter()
                .zip(&names)
                .filter(|(a, _)| a.role == role)
                .map(|(_, n)| n.clone())
                .collect()
        };
        let additivity = if rolled.single() {
            atom_additivity(rolled.atoms[0].agg)
        } else if rolled.is_ratio() {
            Additivity::Ratio
        } else if rolled.is_case() {
            Additivity::Conditional
        } else if rolled.is_additive() {
            Additivity::Additive
        } else {
            Additivity::Derived
        };
        Ok(Compiled {
            additivity,
            formula: rolled.formula(&names),
            numerator: of_role("numerator"),
            denominator: of_role("denominator"),
            components: names.into_iter().map(|n| (None, n)).collect(),
            facts: vec![fam.fact_label.clone()],
        })
    }

    /// The `serve` translator's query for a measure at its output's grain, over the base tables.
    fn base_query(
        &self,
        blk: &Block<'_>,
        group_by: &[String],
        path_cols: &[String],
        name: &str,
        text: &str,
    ) -> Result<(String, Vec<String>), String> {
        let mut columns: Vec<(String, String)> = Vec::new();
        for (i, path) in group_by.iter().enumerate() {
            // the cube's name for the column, so the results join
            let column = path_cols
                .get(i)
                .map(|c| cube_col(c))
                .filter(|c| columns.iter().all(|(_, taken)| taken != c))
                .unwrap_or_else(|| blk.group[i].join("__"));
            columns.push((path.clone(), column));
        }
        let mut filters = Vec::new();
        for f in blk.filters {
            let path = lex(&f.column)
                .ok()
                .and_then(|t| dotted(&t))
                .ok_or_else(|| "a filter column that is not a path".to_string())?;
            filters.push(CubeFilter {
                path,
                condition: Box::new(move |sql: &str| filter_sql(sql, f)),
            });
        }
        self.translator(blk.base)?.base_query(
            self.schema,
            &CubeQuery {
                source: &self.src(blk.base).name,
                group_by: &columns,
                measure: (name, text),
                wheres: blk.wheres,
                filters: &filters,
            },
        )
    }

    /// The coverage of a measure the cubes cannot hold: read from the base tables when `serve`
    /// can, else uncovered with both reasons.
    #[allow(clippy::too_many_arguments)]
    fn outside_cubes(
        &self,
        blk: &Block<'_>,
        group_by: &[String],
        path_cols: &[String],
        output: &str,
        family: Option<&str>,
        name: &str,
        text: &str,
        nullable: bool,
        reason: Reason,
        grain: Vec<String>,
    ) -> MeasureCoverage {
        // grouping by a join or a measure is a mistake in the spec, though `serve`, without a
        // schema, would take the name for a column
        if reason.code == ReasonCode::NotADimension {
            return uncovered(output, family, name, nullable, reason, grain);
        }
        match self.base_query(blk, group_by, path_cols, name, text) {
            Ok((sql, assumptions)) => MeasureCoverage {
                covered: true,
                reason: None,
                next_step: None,
                base_fact: self.table_of(blk.base).into_iter().collect(),
                base_table: Some(BaseTableMeasure {
                    sql,
                    reason,
                    assumptions,
                }),
                ..uncovered(
                    output,
                    family,
                    name,
                    nullable,
                    ReasonCode::UnsupportedExpression.at(""),
                    grain,
                )
            },
            Err(serve) => MeasureCoverage {
                next_step: Some(next_step(reason.code, Some(&serve))),
                serve_refusal: Some(serve),
                ..uncovered(output, family, name, nullable, reason, grain)
            },
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn block(
        &self,
        acc: &mut Accumulator,
        output: &str,
        family: Option<&str>,
        cube_id: &str,
        source: &str,
        group_by: &[String],
        filters: &[Filter],
        measures: &[SpecMeasure],
        taken: &mut BTreeSet<String>,
        wheres: &[String],
    ) -> BlockResult {
        let fail_all = |acc: &mut Accumulator, reason: Reason| {
            for m in measures {
                let (name, nullable) = measure_text(m)
                    .map(|(n, _, null)| (n, null))
                    .unwrap_or_else(|_| ("(unreadable)".to_string(), false));
                acc.measures.push(uncovered(
                    output,
                    family,
                    &name,
                    nullable,
                    reason.clone(),
                    Vec::new(),
                ));
            }
        };
        let base = match self.find_source(source) {
            Ok(b) => b,
            Err(r) => {
                fail_all(acc, r);
                return BlockResult {
                    cubes: Vec::new(),
                    path_cols: Vec::new(),
                };
            }
        };
        let mut group = Vec::new();
        for (i, p) in group_by.iter().enumerate() {
            match lex(p).ok().and_then(|t| dotted(&t)) {
                Some(parts) => group.push(parts),
                None => {
                    let r = unreadable(&format!("group_by[{i}] is not a path"));
                    fail_all(acc, r);
                    return BlockResult {
                        cubes: Vec::new(),
                        path_cols: Vec::new(),
                    };
                }
            }
        }
        let grain_paths: Vec<String> = group.iter().map(|p| p.join(".").to_lowercase()).collect();
        let blk = Block {
            base,
            group,
            filters,
            wheres,
        };
        let mut fams: BTreeMap<Option<String>, Family> = BTreeMap::new();
        let base_family = match self.family(&blk, None) {
            Ok(f) => f,
            Err(r) => {
                for m in measures {
                    let Ok((name, text, nullable)) = measure_text(m) else {
                        acc.measures.push(uncovered(
                            output,
                            family,
                            "(unreadable)",
                            false,
                            r.clone(),
                            Vec::new(),
                        ));
                        continue;
                    };
                    let coverage = if taken.insert(name.clone()) {
                        self.outside_cubes(
                            &blk,
                            group_by,
                            &[],
                            output,
                            family,
                            &name,
                            &text,
                            nullable,
                            r.clone(),
                            Vec::new(),
                        )
                    } else {
                        duplicate(output, family, &name, nullable, Vec::new())
                    };
                    acc.measures.push(coverage);
                }
                return BlockResult {
                    cubes: Vec::new(),
                    path_cols: Vec::new(),
                };
            }
        };
        let grain = base_family.group_by.clone();
        let path_cols = base_family.path_cols.clone();
        fams.insert(None, base_family);
        for m in measures {
            let (name, text, nullable) = match measure_text(m) {
                Ok(x) => x,
                Err(r) => {
                    acc.measures.push(uncovered(
                        output,
                        family,
                        "(unreadable)",
                        false,
                        r,
                        grain.clone(),
                    ));
                    continue;
                }
            };
            if !taken.insert(name.clone()) {
                acc.measures
                    .push(duplicate(output, family, &name, nullable, grain.clone()));
                continue;
            }
            let mut scratch = fams.clone();
            let compiled = self
                .compile(&blk, &grain_paths, &mut scratch, &name, &text)
                .or_else(|refusal| {
                    scratch = fams.clone();
                    self.compile_translated(&blk, &mut scratch, &name, &text)
                        .map_err(|_| refusal)
                });
            match compiled {
                Ok(c) => {
                    fams = scratch;
                    let id_of = |key: &Option<String>| match key {
                        None => cube_id.to_string(),
                        Some(a) => format!("{cube_id}.{a}"),
                    };
                    let components = c
                        .components
                        .iter()
                        .map(|(key, n)| {
                            let fam = &fams[key];
                            let measure = fam.measures.iter().find(|m| m.name == *n).expect("kept");
                            Component {
                                name: n.clone(),
                                cube: id_of(key),
                                agg: measure.agg,
                                column: measure.column.clone(),
                                expr: measure.expr.clone(),
                            }
                        })
                        .collect();
                    acc.measures.push(MeasureCoverage {
                        output: output.to_string(),
                        family: family.map(str::to_string),
                        name,
                        covered: true,
                        nullable,
                        reason: None,
                        base_fact: c.facts,
                        grain: grain.clone(),
                        additivity: Some(c.additivity),
                        formula: Some(c.formula),
                        components,
                        numerator: c.numerator,
                        denominator: c.denominator,
                        base_table: None,
                        serve_refusal: None,
                        next_step: None,
                    });
                }
                Err(r) => {
                    acc.measures.push(self.outside_cubes(
                        &blk,
                        group_by,
                        &path_cols,
                        output,
                        family,
                        &name,
                        &text,
                        nullable,
                        r,
                        grain.clone(),
                    ));
                }
            }
        }
        // a spine (or any base whose own rows define the groups): the base is planned too
        let has_via = fams.keys().any(Option::is_some);
        if has_via {
            let base = fams.get_mut(&None).expect("base family");
            if base.measures.is_empty() {
                base.measures.push(Measure {
                    name: "row_count".to_string(),
                    agg: Agg::Count,
                    column: None,
                    expr: None,
                    filters: Vec::new(),
                    empty_as_zero: false,
                });
            }
        }
        let mut cubes = Vec::new();
        for (key, fam) in &fams {
            if fam.measures.is_empty() {
                continue;
            }
            let id = match key {
                None => cube_id.to_string(),
                Some(a) => format!("{cube_id}.{a}"),
            };
            cubes.push((
                key.clone().unwrap_or_else(|| "base".to_string()),
                id.clone(),
            ));
            acc.join_plans.push(JoinPlan {
                cube: id.clone(),
                fact: fam.fact_label.clone(),
                joins: fam
                    .dims
                    .iter()
                    .map(|d| DimPlan {
                        dim: d.label.clone(),
                        path: d.path.clone(),
                        key: d.key.clone(),
                        steps: d.steps.clone(),
                        definition: d.definition.clone(),
                    })
                    .collect(),
            });
            acc.outputs.push(CubeSpec {
                id,
                table: None,
                fact: fam.fact_label.clone(),
                joins: fam
                    .dims
                    .iter()
                    .map(|d| JoinSpec {
                        dim: d.label.clone(),
                        on: d
                            .on
                            .iter()
                            .map(|(f, t)| JoinKey {
                                fact: f.clone(),
                                dim: t.clone(),
                            })
                            .collect(),
                        kind: JoinKind::Left,
                        every_row_matches: false,
                    })
                    .collect(),
                group_by: fam.group_by.clone(),
                filters: fam.filters.clone(),
                measures: fam.measures.clone(),
                rows: None,
                columns: std::collections::BTreeMap::new(),
            });
            acc.tables.extend(fam.tables.iter().cloned());
        }
        if cubes.len() > 1 {
            acc.merges.push(MergePlan {
                output: output.to_string(),
                kind: "left_from_base",
                keys: grain.clone(),
                cubes: cubes
                    .iter()
                    .map(|(n, c)| MergeCube {
                        name: n.clone(),
                        cube: c.clone(),
                    })
                    .collect(),
                note: "the base source's groups are the rows; each joined family is left-joined on the keys; where it has no row a sum or count is 0 (the formula says so) and a minimum, maximum or average NULL",
            });
        }
        BlockResult { cubes, path_cols }
    }
}

fn uncovered(
    output: &str,
    family: Option<&str>,
    name: &str,
    nullable: bool,
    reason: Reason,
    grain: Vec<String>,
) -> MeasureCoverage {
    MeasureCoverage {
        output: output.to_string(),
        family: family.map(str::to_string),
        name: name.to_string(),
        covered: false,
        nullable,
        next_step: Some(next_step(reason.code, None)),
        reason: Some(reason),
        base_fact: Vec::new(),
        grain,
        additivity: None,
        formula: None,
        components: Vec::new(),
        numerator: Vec::new(),
        denominator: Vec::new(),
        base_table: None,
        serve_refusal: None,
    }
}

fn duplicate(
    output: &str,
    family: Option<&str>,
    name: &str,
    nullable: bool,
    grain: Vec<String>,
) -> MeasureCoverage {
    let reason =
        ReasonCode::DuplicateMeasureName.at(format!("{name} is already a measure of the output"));
    uncovered(output, family, name, nullable, reason, grain)
}

/// What to change or check for a measure that stays uncovered.
pub(crate) fn next_step(code: ReasonCode, serve: Option<&str>) -> String {
    let step = match code {
        ReasonCode::UnknownSource => "name a source that the model files given define",
        ReasonCode::NotADimension => "group by a column or a dimension",
        ReasonCode::AmbiguousSource => {
            "rename one of the sources, or give only the files of the one meant"
        }
        ReasonCode::SourceNotATable => "plan a source declared over table(...)",
        ReasonCode::DuplicateMeasureName => "give each measure of the output its own name",
        ReasonCode::MergeKeysMismatch => "make `keys` match the output's group_by",
        _ if serve.is_some_and(|s| s.contains("primary_key")) => {
            "declare `primary_key:` on the source the refusal names, after checking the column is unique (GROUP BY it HAVING COUNT(*) > 1 returns no row)"
        }
        _ => "check the names in the measure, and write it with what `kumosql serve` compiles; a `run:` of it there shows each refusal",
    };
    step.to_string()
}

/// The cube column of `fam` holding `measure`, added under `want` when no column holds it yet.
fn column_of(fam: &mut Family, want: &str, measure: Measure) -> String {
    let sig = format!(
        "{:?}|{:?}|{:?}|{:?}|{}",
        measure.agg, measure.column, measure.filters, measure.expr, measure.empty_as_zero
    );
    if let Some((_, name)) = fam.atoms.iter().find(|(s, _)| *s == sig) {
        return name.clone();
    }
    let mut name = want.to_string();
    let mut k = 1;
    while fam.measures.iter().any(|m| m.name == name) {
        k += 1;
        name = format!("{want}_{k}");
    }
    fam.measures.push(Measure {
        name: name.clone(),
        ..measure
    });
    fam.atoms.push((sig, name.clone()));
    name
}

/// The column name each aggregate of the measure `name` asks for, by its role.
fn wanted_names(name: &str, single: bool, roles: &[&str]) -> Vec<String> {
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    roles
        .iter()
        .map(|role| {
            if single {
                return name.to_string();
            }
            let n = seen.entry(role).or_default();
            *n += 1;
            if roles.iter().filter(|r| *r == role).count() == 1 {
                format!("{name}__{role}")
            } else {
                format!("{name}__{role}_{n}")
            }
        })
        .collect()
}

/// `node` with NULL for a divisor whose aggregates give 0 where they have no value.
fn guard_divisors(node: &Node, zeroed: &[bool]) -> Node {
    let go = |n: &Node| Box::new(guard_divisors(n, zeroed));
    match node {
        Node::Atom(_) | Node::Num(_) => node.clone(),
        Node::Neg(n) => Node::Neg(go(n)),
        Node::NullIfZero(n) => Node::NullIfZero(go(n)),
        Node::Bin(op, a, b) => {
            let mut right = go(b);
            let mut atoms = Vec::new();
            atoms_of(b, &mut atoms);
            if *op == '/' && !matches!(**b, Node::NullIfZero(_)) && atoms.iter().any(|i| zeroed[*i])
            {
                right = Box::new(Node::NullIfZero(right));
            }
            Node::Bin(*op, go(a), right)
        }
        Node::Pick { arms, other } => Node::Pick {
            arms: arms
                .iter()
                .map(|(n, c)| (guard_divisors(n, zeroed), c.clone()))
                .collect(),
            other: other.as_deref().map(go),
        },
    }
}

/// Translate the outputs of `spec` over the sources of `model`.
///
/// A source, join or measure that cannot be planned never fails the call: its measures are
/// reported uncovered with a typed reason. An error is a spec the planner cannot even read.
pub fn translate_output_spec(
    model: &MalloyModel,
    spec: &OutputSpec,
) -> Result<Translation, SemanticError> {
    translate_output_spec_with_schema(model, spec, None)
}

/// Like [`translate_output_spec`], additionally consulting `schema` to disambiguate nested
/// BigQuery `STRUCT.field` column paths from Malloy join aliases.
pub fn translate_output_spec_with_schema(
    model: &MalloyModel,
    spec: &OutputSpec,
    schema: Option<&SchemaFile>,
) -> Result<Translation, SemanticError> {
    validate_spec_inner(spec, true)?;
    let eng = Engine {
        model,
        tables: &spec.tables,
        schema,
        translators: RefCell::default(),
    };
    let mut acc = Accumulator {
        outputs: Vec::new(),
        tables: Vec::new(),
        measures: Vec::new(),
        join_plans: Vec::new(),
        merges: Vec::new(),
    };
    let shared_grain: &[String] = spec
        .product
        .as_ref()
        .map(|p| p.grain.as_slice())
        .unwrap_or(&[]);
    let mut output_specs = Vec::new();
    let products = match &spec.flat {
        Some(flat) => flat::translate_flat(&eng, &mut acc, spec, flat),
        None => Vec::new(),
    };
    let classic: &[SpecOutput] = if spec.flat.is_some() {
        &[]
    } else {
        &spec.outputs
    };
    for o in classic {
        if let Some(meta) = build_output_meta(o, shared_grain) {
            output_specs.push(meta);
        }
        if o.families.is_empty() {
            let mut taken = BTreeSet::new();
            eng.block(
                &mut acc,
                &o.id,
                None,
                &o.id,
                o.source.as_deref().unwrap_or(""),
                &o.group_by,
                &o.filters,
                &o.measures,
                &mut taken,
                &[],
            );
            continue;
        }
        let kind = o.merge.expect("validated");
        let first_len = o.families[0].group_by.len();
        let aligned = o.families.iter().all(|f| f.group_by.len() == first_len)
            && (kind == MergeKind::Stack || o.keys.len() == first_len);
        if !aligned {
            for fam in &o.families {
                for m in &fam.measures {
                    let (name, nullable) = measure_text(m)
                        .map(|(n, _, null)| (n, null))
                        .unwrap_or_else(|_| ("(unreadable)".to_string(), false));
                    acc.measures.push(uncovered(
                        &o.id,
                        Some(&fam.name),
                        &name,
                        nullable,
                        ReasonCode::MergeKeysMismatch
                            .at("every family needs as many group_by paths as the output has keys"),
                        Vec::new(),
                    ));
                }
            }
            continue;
        }
        let mut taken = BTreeSet::new();
        let mut members = Vec::new();
        for fam in &o.families {
            let cube_id = format!("{}.{}", o.id, fam.name);
            let mut fresh = BTreeSet::new();
            let result = eng.block(
                &mut acc,
                &o.id,
                Some(&fam.name),
                &cube_id,
                &fam.source,
                &fam.group_by,
                &fam.filters,
                &fam.measures,
                if kind == MergeKind::Stack {
                    &mut fresh
                } else {
                    &mut taken
                },
                &[],
            );
            for (name, cube) in result.cubes {
                members.push(MergeCube {
                    name: if name == "base" {
                        fam.name.clone()
                    } else {
                        format!("{}.{name}", fam.name)
                    },
                    cube,
                });
            }
        }
        if !members.is_empty() {
            acc.merges.push(MergePlan {
                output: o.id.clone(),
                kind: match kind {
                    MergeKind::FullOuter => "full_outer",
                    MergeKind::Stack => "stack",
                },
                keys: if kind == MergeKind::FullOuter {
                    o.keys.clone()
                } else {
                    Vec::new()
                },
                cubes: members,
                note: match kind {
                    MergeKind::FullOuter => {
                        "one row per key of any family, the families' measures side by side, NULL where a family has no row; each family has one row per key, so no row repeats"
                    }
                    MergeKind::Stack => {
                        "the families' rows one after the other with a column naming the family; the group-by columns align by position"
                    }
                },
            });
        }
    }
    let total = acc.measures.len();
    let covered = acc.measures.iter().filter(|m| m.covered).count();
    let from_base = acc
        .measures
        .iter()
        .filter(|m| m.covered && m.base_table.is_some())
        .count();
    let share = if total == 0 {
        1.0
    } else {
        ((covered as f64 / total as f64) * 10_000.0).round() / 10_000.0
    };
    let mut tables: Vec<TableDecl> = Vec::new();
    for t in acc.tables {
        if !tables.iter().any(|x| x.name == t.name) {
            tables.push(t);
        }
    }
    Ok(Translation {
        outputs: acc.outputs,
        tables,
        report: SemanticReport {
            spec: OUTPUT_SPEC.to_string(),
            measures_total: total,
            measures_covered: covered,
            measures_rolled_up: covered - from_base,
            measures_from_base_table: from_base,
            share_covered: share,
            measures: acc.measures,
            join_plans: acc.join_plans,
            merges: acc.merges,
            product: spec.product.clone(),
            output_specs,
            invariants: spec.invariants.clone(),
            non_semantic: spec.non_semantic.clone(),
            gaps: spec.gaps.clone(),
            products,
        },
    })
}

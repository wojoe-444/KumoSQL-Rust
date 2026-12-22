//! Stand-in discovery: root tables that look like copies of each other.
//!
//! Two external tables (Dataform declarations, sources, or tables read but never written) can
//! hold the same rows while sharing no upstream lineage in the project: a legacy copy and its
//! curated replacement, a raw export and the table it was exported from. Lineage-based analyses
//! cannot link them. [`discover_stand_ins`] proposes such pairs from three kinds of evidence:
//!
//! * **names**: the same table name in another dataset, or the same core name tokens once noise
//!   words (`legacy`, `raw`, `stg`, `v2`, ...) are removed;
//! * **columns**: shared column names weighted by rarity (a column most roots have, such as
//!   `id`, says little), with type families compared when a schema gives types;
//! * **modulo-swap twins**: readers of the two tables that become the same query, the same `WITH`
//!   table or a near-duplicate query once one table is substituted for the other.
//!
//! Every candidate is an **unverified hypothesis**. A draft `kumosql/stand-in/v1` contract
//! ([`draft_stand_in_contract`]) is only a document to review: its description says it is
//! unverified, and nothing here admits it into a proof or a plan. Nothing reads a file, runs a
//! query or opens a connection; equal inputs give equal output.

use kumosql_core::num::round_half_away;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Instant;

use kumosql_contracts::stand_in::{
    ColumnMapping, KeyColumn, KeyCoverage, StandInContract, StandInMode, STAND_IN_SCHEMA,
};
use kumosql_core::parallel::{par_map_balanced, par_map_ordered};
use kumosql_pipeline::sqlutil::{has_aggregate, split_and};
use kumosql_pipeline::{ModelKind, Pipeline, SchemaFile};
use kumosql_sql::ast::{
    BinaryOperator, Expr, GroupBy, GroupByItem, Ident, Join, JoinConstraint, JoinKind, ObjectName,
    Query, Select, SelectItem, SetExpr, TableFactor, TableWithJoins,
};
use kumosql_sql::expr_to_sql;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::duplicates::{
    build_raw_near_variant, collect_query_sites, filtered_unwrapped, jaccard as shingle_jaccard,
    Fingerprinted, ShingleInterner,
};

/// Bounded batch size for parallel per-root preprocessing chunks so deadlines are honored promptly.
const ROOT_CHUNK: usize = 64;
/// Bounded batch size for parallel candidate-pair evaluation chunks so deadlines are honored promptly.
const PAIR_CHUNK: usize = 64;
/// Minimum items per parallel chunk passed to `kumosql_core::parallel`.
const MIN_PAR_CHUNK: usize = 4;

/// The sentence every draft contract's description starts with.
pub const UNVERIFIED_NOTE: &str =
    "Unverified suggestion from kumosql suggest-tests: run check_sql before saving.";

/// The table name readers are rewritten to while their fingerprints are compared.
const SWAP: &str = "__kumo_swap__";

/// Options of [`discover_stand_ins`].
#[derive(Debug, Clone)]
pub struct DiscoveryOptions<'a> {
    /// The least confidence a candidate needs (default 0.5).
    pub min_confidence: f64,
    /// Most candidate pairs compared after blocking (default 2000).
    pub max_pairs: usize,
    /// Most partners one root is compared with (default 20).
    pub max_partners_per_root: usize,
    /// Most readers of one root fingerprinted for twins (default 50).
    pub max_readers_per_root: usize,
    /// The least similarity of a near twin (default 0.6: a twin only adds evidence, weighted
    /// by its similarity; names or columns must still link the tables).
    pub near_threshold: f64,
    /// The smallest query (in AST nodes) compared for twins (default 8).
    pub min_nodes: usize,
    /// Stop comparing pairs once this passes; the report is then `timed_out`.
    pub deadline: Option<Instant>,
    /// Typed columns beyond the pipeline's declared schema.
    pub schema: Option<&'a SchemaFile>,
    /// Pairs already covered by a supplied contract, as `(min, max)` of the two keys: reported
    /// with `already_declared` and never scored again.
    pub known_pairs: BTreeSet<(String, String)>,
}

impl Default for DiscoveryOptions<'_> {
    fn default() -> Self {
        DiscoveryOptions {
            min_confidence: 0.5,
            max_pairs: 2_000,
            max_partners_per_root: 20,
            max_readers_per_root: 50,
            near_threshold: 0.6,
            min_nodes: 8,
            deadline: None,
            schema: None,
            known_pairs: BTreeSet::new(),
        }
    }
}

/// A column of a root table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RootColumn {
    /// Lower case.
    pub name: String,
    /// The declared or snapshot type, upper case; `None` when only readers show the column.
    pub data_type: Option<String>,
    /// Known only from what readers read.
    pub inferred: bool,
}

/// A table the project reads and never writes: a declaration, a source, or an external table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RootTable {
    /// The resolved pipeline key.
    pub key: String,
    pub columns: Vec<RootColumn>,
    /// Models that read it directly, sorted.
    pub readers: Vec<String>,
    /// Declared unique keys.
    pub unique_keys: Vec<Vec<String>>,
}

impl RootTable {
    fn column(&self, name: &str) -> Option<&RootColumn> {
        self.columns.iter().find(|c| c.name == name)
    }

    fn all_inferred(&self) -> bool {
        !self.columns.is_empty() && self.columns.iter().all(|c| c.inferred)
    }
}

/// The key columns a draft contract joins on, and where they came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KeyChoice {
    pub columns: Vec<String>,
    /// `declared_key` or `id_convention`.
    pub source: &'static str,
}

/// One column matched across the two tables.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ColumnPair {
    pub stand_in: String,
    pub canonical: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub type_stand_in: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub type_canonical: Option<String>,
    pub compatible: bool,
}

/// Two readers that match once one table is substituted for the other.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TwinPair {
    pub stand_in_model: String,
    pub canonical_model: String,
    /// Where the match is: `query`, `cte:<name>`, `subquery:<alias>`.
    pub location: String,
    /// `congruent` (the whole query), `exact_cte` (a part of it) or `near`.
    pub kind: &'static str,
    pub similarity: f64,
}

/// Metadata for an in-repo SQLX model that is a thin/filtered wrapper over a single root table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WrapperInfo {
    /// The wrapper model key.
    pub model: String,
    /// Direct upstream source key (a root declaration or another thin wrapper).
    pub direct_source: String,
    /// Transitively resolved external root declaration or external table key.
    pub root: String,
    /// Intermediate wrapper models traversed from `model` to `root` (empty for direct wrappers).
    pub via: Vec<String>,
    /// True when the wrapper applies `WHERE`, `QUALIFY`, or `DISTINCT`.
    pub has_filter: bool,
    /// True when the wrapper uses `QUALIFY ROW_NUMBER()` deduplication or `DISTINCT`.
    pub has_dedup: bool,
    /// True when the wrapper renames, casts, or transforms projected columns.
    pub has_projection_changes: bool,
}

/// Wrapper evidence attached to wrapper-vs-root or sibling-wrapper stand-in candidates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WrapperEvidence {
    pub wrapper_model: String,
    pub root: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub via: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sibling_model: Option<String>,
    pub has_filter: bool,
    pub has_dedup: bool,
    pub has_projection_changes: bool,
}

/// How strongly the evidence links the two tables, each in `[0, 1]`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StandInEvidence {
    pub name: f64,
    pub columns: f64,
    pub twins: f64,
    pub matched_columns: usize,
    /// Columns both tables have under incompatible types.
    pub type_conflicts: Vec<String>,
    /// A side's columns are known only from what its readers read.
    pub columns_inferred: bool,
    /// Relationship for wrapper candidates: `wrapper_vs_root` or `wrapper_siblings`.
    /// Omitted for root-vs-root pairs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relationship: Option<&'static str>,
    /// Thin-wrapper lineage evidence when at least one side is an in-repo thin wrapper.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wrapper: Option<WrapperEvidence>,
}

/// A pair of tables (roots or thin wrappers) that may hold the same rows. Always a hypothesis.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StandInCandidate {
    /// `si-` and 16 hex digits of the pair.
    pub id: String,
    /// The table proposed for retirement.
    pub stand_in: String,
    pub canonical: String,
    /// What decided which table is the stand-in: `wrapper`, `name_tokens`, `readers`, `columns`
    /// or `lexical`.
    pub direction_basis: &'static str,
    pub confidence: f64,
    pub evidence: StandInEvidence,
    pub keys: Option<KeyChoice>,
    pub column_map: Vec<ColumnPair>,
    pub twins: Vec<TwinPair>,
    /// The readers of the stand-in, sorted.
    pub stand_in_readers: Vec<String>,
    /// A supplied contract already covers the pair.
    pub already_declared: bool,
}

/// The result of [`discover_stand_ins`].
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct DiscoveryReport {
    /// Most confident first, then by id.
    pub candidates: Vec<StandInCandidate>,
    /// Root tables with at least one reader.
    pub roots: usize,
    /// Thin wrapper models included alongside roots.
    #[serde(default)]
    pub wrappers: usize,
    pub pairs_compared: usize,
    /// Why pairs or roots were left out, by reason.
    pub skipped: BTreeMap<String, usize>,
    /// The deadline passed before every pair was compared.
    pub timed_out: bool,
}

// ---------------------------------------------------------------------------------- roots

/// Every table the project reads and never writes, with at least one reader: declarations,
/// sources and external tables, sorted by key.
pub fn root_tables(pipeline: &Pipeline, schema: Option<&SchemaFile>) -> Vec<RootTable> {
    let reads = pipeline.table_reads();
    let written: BTreeSet<String> = pipeline
        .table_writes()
        .values()
        .flatten()
        .map(|t| t.to_lowercase())
        .collect();
    let mut readers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (model, tables) in &reads {
        if !pipeline.models.contains_key(model) {
            continue;
        }
        for table in tables {
            let key = pipeline
                .resolve(table)
                .unwrap_or_else(|| table.to_lowercase());
            if &key != model {
                readers.entry(key).or_default().insert(model.clone());
            }
        }
    }
    let is_root = |key: &str| match pipeline.models.get(key) {
        Some(model) => model.kind == ModelKind::Declaration,
        None => true,
    };
    let consumed = pipeline.consumed_columns();
    let mut out = Vec::new();
    for (key, models) in readers {
        if !is_root(&key) || written.contains(&key.to_lowercase()) || models.is_empty() {
            continue;
        }
        let mut columns: Vec<RootColumn> = Vec::new();
        let mut push = |name: &str, data_type: Option<String>, inferred: bool| {
            let name = name.to_lowercase();
            if !name.is_empty() && name != "*" && !columns.iter().any(|c| c.name == name) {
                columns.push(RootColumn {
                    name,
                    data_type: data_type
                        .map(|t| t.trim().to_uppercase())
                        .filter(|t| !t.is_empty()),
                    inferred,
                });
            }
        };
        if let Some(declared) = pipeline.source_schema.get(&key) {
            for (name, data_type) in declared {
                push(name, Some(data_type.clone()), false);
            }
        }
        if let Some(fields) = schema.and_then(|s| s.fields(&key)) {
            for field in fields {
                push(&field.name, field.field_type.clone(), false);
            }
        }
        for model in &models {
            for column in consumed.get(model).into_iter().flatten() {
                let table = pipeline
                    .resolve(&column.table)
                    .unwrap_or_else(|| column.table.to_lowercase());
                if table == key {
                    push(&column.column, None, true);
                }
            }
        }
        columns.sort_by(|a, b| a.name.cmp(&b.name));
        out.push(RootTable {
            unique_keys: pipeline
                .source_unique_keys
                .get(&key)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|k| k.into_iter().map(|c| c.to_lowercase()).collect())
                .collect(),
            key,
            columns,
            readers: models.into_iter().collect(),
        });
    }
    out
}

// ---------------------------------------------------------------------------------- wrappers

/// What the whole of one model's query says about wrapping.
#[derive(Debug)]
struct WrapperAnalysis<'a> {
    /// The model's own key: reads of it are its previous rows, not a second source.
    own: &'a str,
    source_key: Option<String>,
    invalid: bool,
    /// It joins relations of its source, or reads itself.
    wide: bool,
}

/// What one query, CTE or subquery of a wrapper candidate reads and keeps.
#[derive(Debug, Clone, Default)]
struct Reading {
    /// Only the model's own previous rows.
    only_self: bool,
    has_filter: bool,
    has_dedup: bool,
    has_projection_changes: bool,
    /// The grouping columns of a `GROUP BY` or `HAVING` query (`?`: one is no column).
    grouped: Option<BTreeSet<String>>,
    /// One row of aggregates, without `GROUP BY`.
    aggregated: bool,
    /// The driving table's columns pass through every join.
    passes: bool,
    /// Output names that are not the source's column of that name.
    renamed: BTreeSet<String>,
}

/// CTEs in scope, by lower-case name.
type Ctes = BTreeMap<String, Reading>;

fn is_plain_col_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Identifier(_) => true,
        Expr::CompoundIdentifier(parts) => !parts.is_empty(),
        _ => false,
    }
}

fn inspect_projection_changes(items: &[SelectItem]) -> bool {
    for item in items {
        match item {
            SelectItem::Wildcard(opts) | SelectItem::QualifiedWildcard { options: opts, .. } => {
                if !opts.except.is_empty() || !opts.replace.is_empty() {
                    return true;
                }
            }
            SelectItem::Expr { expr, alias } => {
                if !is_plain_col_expr(expr) {
                    return true;
                }
                if let Some(alias) = alias {
                    let src_name = match expr {
                        Expr::Identifier(id) => Some(id.value.as_str()),
                        Expr::CompoundIdentifier(parts) => parts.last().map(|p| p.value.as_str()),
                        _ => None,
                    };
                    if let Some(src) = src_name {
                        if !src.eq_ignore_ascii_case(&alias.value) {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

fn analyze_wrapper_table_factor(
    factor: &TableFactor,
    pipeline: &Pipeline,
    ctes: &Ctes,
    out: &mut WrapperAnalysis<'_>,
) -> Reading {
    match factor {
        TableFactor::Table {
            name, sample: None, ..
        } => {
            let parts = name.parts();
            if let [only] = parts.as_slice() {
                if let Some(reading) = ctes.get(&only.to_lowercase()) {
                    return reading.clone();
                }
            }
            let written = parts.join(".");
            let key = pipeline
                .resolve(&written)
                .unwrap_or_else(|| written.to_lowercase());
            if key.eq_ignore_ascii_case(out.own) {
                out.wide = true;
                return Reading {
                    only_self: true,
                    ..Reading::default()
                };
            }
            match &out.source_key {
                None => out.source_key = Some(key),
                Some(existing) if existing == &key => {}
                Some(_) => out.invalid = true,
            }
            Reading {
                passes: true,
                ..Reading::default()
            }
        }
        TableFactor::Derived {
            subquery,
            sample: None,
            ..
        } => analyze_wrapper_query(subquery, pipeline, ctes, out),
        _ => {
            out.invalid = true;
            Reading::default()
        }
    }
}

/// A subquery inside an expression: it may read only the source or the model itself.
fn analyze_wrapper_subquery(
    query: &Query,
    pipeline: &Pipeline,
    ctes: &Ctes,
    out: &mut WrapperAnalysis<'_>,
) {
    let reading = analyze_wrapper_query(query, pipeline, ctes, out);
    if reading.grouped.is_some() {
        out.invalid = true;
    }
}

fn analyze_wrapper_expr(
    expr: &Expr,
    pipeline: &Pipeline,
    ctes: &Ctes,
    out: &mut WrapperAnalysis<'_>,
) {
    if out.invalid {
        return;
    }
    // Reject subqueries inside expressions if they reference any table other than the single source
    // or use set ops / joins / aggregations.
    match expr {
        Expr::Subquery(q) | Expr::ArraySubquery(q) | Expr::Exists(q) => {
            analyze_wrapper_subquery(q, pipeline, ctes, out);
        }
        Expr::InSubquery { expr, subquery, .. } => {
            analyze_wrapper_expr(expr, pipeline, ctes, out);
            analyze_wrapper_subquery(subquery, pipeline, ctes, out);
        }
        Expr::BinaryOp { left, right, .. } => {
            analyze_wrapper_expr(left, pipeline, ctes, out);
            analyze_wrapper_expr(right, pipeline, ctes, out);
        }
        Expr::UnaryOp { expr, .. }
        | Expr::Nested(expr)
        | Expr::IsNull { expr, .. }
        | Expr::IsBool { expr, .. }
        | Expr::Cast { expr, .. } => analyze_wrapper_expr(expr, pipeline, ctes, out),
        Expr::Between {
            expr, low, high, ..
        } => {
            analyze_wrapper_expr(expr, pipeline, ctes, out);
            analyze_wrapper_expr(low, pipeline, ctes, out);
            analyze_wrapper_expr(high, pipeline, ctes, out);
        }
        Expr::InList { expr, list, .. } => {
            analyze_wrapper_expr(expr, pipeline, ctes, out);
            for item in list {
                analyze_wrapper_expr(item, pipeline, ctes, out);
            }
        }
        Expr::Case {
            operand,
            branches,
            else_result,
        } => {
            if let Some(op) = operand {
                analyze_wrapper_expr(op, pipeline, ctes, out);
            }
            for branch in branches {
                analyze_wrapper_expr(&branch.condition, pipeline, ctes, out);
                analyze_wrapper_expr(&branch.result, pipeline, ctes, out);
            }
            if let Some(el) = else_result {
                analyze_wrapper_expr(el, pipeline, ctes, out);
            }
        }
        Expr::Function(f) => {
            for arg in &f.args {
                if let kumosql_sql::ast::FunctionArg::Expr(e) = arg {
                    analyze_wrapper_expr(e, pipeline, ctes, out);
                }
            }
        }
        _ => {}
    }
}

/// The name a factor's columns are qualified by.
fn factor_alias(factor: &TableFactor) -> String {
    if let Some(alias) = factor.alias() {
        return alias.value.to_lowercase();
    }
    match factor {
        TableFactor::Table { name, .. } => name
            .parts()
            .last()
            .map(|p| last_part(p).to_lowercase())
            .unwrap_or_default(),
        _ => String::new(),
    }
}

/// `(qualifier, column)` of a qualified column reference.
fn qualified_column(e: &Expr) -> Option<(String, String)> {
    match e.unnested() {
        Expr::CompoundIdentifier(parts) => match parts.as_slice() {
            [.., qualifier, column] => {
                Some((qualifier.value.to_lowercase(), column.value.to_lowercase()))
            }
            _ => None,
        },
        _ => None,
    }
}

/// Whether joining `right` on `columns` cannot repeat a row: they cover its grouping, or a
/// declared key of the source, or (none declared) name the source's own id.
fn joins_on_key(
    columns: &BTreeSet<String>,
    right: &Reading,
    pipeline: &Pipeline,
    out: &WrapperAnalysis<'_>,
) -> bool {
    if let Some(keys) = &right.grouped {
        return keys.is_subset(columns);
    }
    if right.aggregated {
        return true;
    }
    let source = out.source_key.as_deref().unwrap_or(out.own);
    let mut declared = [source, out.own]
        .into_iter()
        .filter_map(|table| pipeline.source_unique_keys.get(table))
        .flatten()
        .filter(|key| !key.is_empty())
        .peekable();
    if declared.peek().is_some() {
        return declared.any(|key| key.iter().all(|c| columns.contains(&c.to_lowercase())));
    }
    let generic = [
        "id",
        "key",
        "uuid",
        "row_id",
        "row_key",
        "record_id",
        "unique_id",
        "unique_key",
        "surrogate_key",
    ];
    columns
        .iter()
        .any(|c| generic.contains(&c.as_str()) || crate::shared_core::is_own_id(source, c))
}

/// Join a relation of the source (or the model's previous rows) onto the driving one, on its key.
fn analyze_wrapper_join(
    driving: &mut Reading,
    join: &Join,
    earlier: &[String],
    pipeline: &Pipeline,
    ctes: &Ctes,
    out: &mut WrapperAnalysis<'_>,
) {
    let right = analyze_wrapper_table_factor(&join.relation, pipeline, ctes, out);
    // an inner join to the previous rows filters the source
    let inner = join.kind == JoinKind::Inner;
    if join.natural || !(join.kind == JoinKind::Left || (inner && !right.only_self)) {
        out.invalid = true;
        return;
    }
    let alias = factor_alias(&join.relation);
    let mut columns = BTreeSet::new();
    let mut extra = false;
    match &join.constraint {
        JoinConstraint::On(on) => {
            for condition in split_and(on) {
                let same = match condition.unnested() {
                    Expr::BinaryOp {
                        left,
                        op: BinaryOperator::Eq,
                        right,
                    } => qualified_column(left)
                        .zip(qualified_column(right))
                        .filter(|((qa, a), (qb, b))| {
                            a == b
                                && ((*qa == alias && earlier.contains(qb))
                                    || (*qb == alias && earlier.contains(qa)))
                        })
                        .map(|((_, column), _)| column),
                    _ => None,
                };
                match same {
                    Some(column) => {
                        columns.insert(column);
                    }
                    None => {
                        extra = true;
                        analyze_wrapper_expr(condition, pipeline, ctes, out);
                    }
                }
            }
        }
        JoinConstraint::Using(names) => {
            columns.extend(names.iter().map(|n| n.value.to_lowercase()));
        }
        JoinConstraint::None => {}
    }
    // a renamed column is another column; the previous rows name theirs as the output does
    let renamed = !right.only_self
        && columns
            .iter()
            .any(|c| driving.renamed.contains(c) || right.renamed.contains(c));
    if columns.is_empty() || renamed || !joins_on_key(&columns, &right, pipeline, out) {
        out.invalid = true;
        return;
    }
    out.wide = true;
    if inner {
        driving.has_filter |= right.has_filter || extra;
    }
    driving.has_projection_changes |= right.has_projection_changes;
    driving.renamed.extend(right.renamed);
}

/// The columns a `GROUP BY` groups on.
fn grouping_columns(group_by: &GroupBy, items: &[SelectItem]) -> BTreeSet<String> {
    let name = |item: &SelectItem| {
        item.output_name()
            .map_or_else(|| "?".to_string(), |n| n.to_lowercase())
    };
    match group_by {
        GroupBy::All => items
            .iter()
            .filter(|i| !matches!(i, SelectItem::Expr { expr, .. } if has_aggregate(expr)))
            .map(name)
            .collect(),
        GroupBy::Items(keys) => keys
            .iter()
            .map(|key| match key {
                GroupByItem::Expr(e) => match e.unnested() {
                    Expr::Identifier(i) => i.value.to_lowercase(),
                    Expr::CompoundIdentifier(parts) => parts
                        .last()
                        .map_or_else(|| "?".into(), |p| p.value.to_lowercase()),
                    literal @ Expr::Literal(_) => expr_to_sql(literal)
                        .parse::<usize>()
                        .ok()
                        .and_then(|n| items.get(n.wrapping_sub(1)))
                        .map_or_else(|| "?".into(), name),
                    _ => "?".into(),
                },
                _ => "?".into(),
            })
            .collect(),
    }
}

/// Which output names of a `SELECT` over `reading` are not the source's columns.
fn renamed_outputs(items: &[SelectItem], reading: &Reading) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for item in items {
        match item {
            SelectItem::Expr { expr, .. } => {
                let Some(name) = item.output_name().map(|n| n.to_lowercase()) else {
                    continue;
                };
                let source = match expr.unnested() {
                    Expr::Identifier(i) => Some(i.value.to_lowercase()),
                    Expr::CompoundIdentifier(parts) => parts.last().map(|p| p.value.to_lowercase()),
                    _ => None,
                };
                if source.as_ref() != Some(&name) || reading.renamed.contains(&name) {
                    out.insert(name);
                }
            }
            SelectItem::Wildcard(options) | SelectItem::QualifiedWildcard { options, .. } => {
                let except = |c: &String| {
                    options
                        .except
                        .iter()
                        .any(|e| e.value.eq_ignore_ascii_case(c))
                };
                out.extend(reading.renamed.iter().filter(|c| !except(c)).cloned());
                out.extend(
                    options
                        .replace
                        .iter()
                        .filter_map(|r| r.alias.as_ref())
                        .map(|a| a.value.to_lowercase()),
                );
            }
        }
    }
    out
}

/// Whether a `SELECT` with joins keeps the driving relation's columns: a star over it, or one of
/// its columns as it is.
fn keeps_driving(items: &[SelectItem], driving: &str) -> bool {
    items.iter().any(|item| match item {
        SelectItem::Wildcard(_) => true,
        SelectItem::QualifiedWildcard { qualifier, .. } => matches!(
            qualifier.unnested(),
            Expr::Identifier(i) if i.value.eq_ignore_ascii_case(driving)
        ),
        SelectItem::Expr { expr, .. } => {
            matches!(expr.unnested(), Expr::Identifier(_))
                || qualified_column(expr).is_some_and(|(q, _)| q == driving)
        }
    })
}

fn analyze_wrapper_select(
    select: &Select,
    pipeline: &Pipeline,
    ctes: &Ctes,
    out: &mut WrapperAnalysis<'_>,
) -> Reading {
    // a comma join, or no table at all
    let [TableWithJoins { relation, joins }] = select.from.as_slice() else {
        out.invalid = true;
        return Reading::default();
    };
    let mut reading = analyze_wrapper_table_factor(relation, pipeline, ctes, out);
    let driving = factor_alias(relation);
    let mut aliases = vec![driving.clone()];
    for join in joins {
        if out.invalid {
            return reading;
        }
        analyze_wrapper_join(&mut reading, join, &aliases, pipeline, ctes, out);
        aliases.push(factor_alias(&join.relation));
    }
    if select.distinct {
        reading.has_filter = true;
        reading.has_dedup = true;
    }
    if let Some(where_clause) = &select.where_clause {
        reading.has_filter = true;
        analyze_wrapper_expr(where_clause, pipeline, ctes, out);
    }
    if let Some(qualify) = &select.qualify {
        reading.has_filter = true;
        let q_sql = kumosql_sql::printer::expr_to_sql(qualify).to_uppercase();
        if q_sql.contains("ROW_NUMBER") {
            reading.has_dedup = true;
        }
        analyze_wrapper_expr(qualify, pipeline, ctes, out);
    }
    if inspect_projection_changes(&select.projection) {
        reading.has_projection_changes = true;
    }
    let mut aggregates = false;
    for item in &select.projection {
        if let SelectItem::Expr { expr, .. } = item {
            aggregates |= has_aggregate(expr);
            analyze_wrapper_expr(expr, pipeline, ctes, out);
        }
    }
    if !joins.is_empty() {
        reading.passes &= keeps_driving(&select.projection, &driving);
    }
    reading.renamed = renamed_outputs(&select.projection, &reading);
    if let Some(group_by) = &select.group_by {
        reading.grouped = Some(grouping_columns(group_by, &select.projection));
    } else if select.having.is_some() {
        reading.grouped = Some(BTreeSet::from(["?".to_string()]));
    } else {
        reading.aggregated |= aggregates;
    }
    reading.has_filter |= select.having.is_some();
    reading
}

fn analyze_wrapper_query(
    query: &Query,
    pipeline: &Pipeline,
    outer_ctes: &Ctes,
    out: &mut WrapperAnalysis<'_>,
) -> Reading {
    if out.invalid {
        return Reading::default();
    }
    let mut scope = outer_ctes.clone();
    if let Some(with) = &query.with {
        if with.recursive {
            out.invalid = true;
            return Reading::default();
        }
        for cte in &with.ctes {
            let reading = analyze_wrapper_query(&cte.query, pipeline, &scope, out);
            if out.invalid {
                return reading;
            }
            scope.insert(cte.name.value.to_lowercase(), reading);
        }
    }
    let mut reading = match &query.body {
        SetExpr::Select(select) => analyze_wrapper_select(select, pipeline, &scope, out),
        SetExpr::Query(inner) => analyze_wrapper_query(inner, pipeline, &scope, out),
        SetExpr::SetOperation { .. } | SetExpr::From(_) => {
            out.invalid = true;
            Reading::default()
        }
    };
    reading.has_filter |= query.limit.is_some();
    reading
}

/// Detect all in-repo thin/filtered wrapper models (`Table`, `View`, `Incremental`) that resolve
/// transitively to a single external root declaration or external table.
///
/// A thin wrapper has a single underlying source, no grain-changing `GROUP BY` / `HAVING` / set
/// operations (`UNION`, `INTERSECT`, `EXCEPT`) on the rows it keeps, and allows simple
/// projections, renames, casts, added columns, filters (`WHERE`), single-source CTEs, and
/// deduplication (`QUALIFY ROW_NUMBER() ...` / `DISTINCT`).
///
/// It may join relations of that source to each other, and `LEFT JOIN` its own previous rows
/// (`${self()}`), when every such join equates the same column on both sides and that column is
/// the source's key: a declared unique key, the source's own id, or the grouping of the joined
/// relation. The source's columns must then pass through.
pub fn detect_thin_wrappers(pipeline: &Pipeline) -> BTreeMap<String, WrapperInfo> {
    detect_wrappers(pipeline).0
}

/// [`detect_thin_wrappers`], and the wrappers among them that join or read themselves (or wrap
/// one that does).
fn detect_wrappers(pipeline: &Pipeline) -> (BTreeMap<String, WrapperInfo>, BTreeSet<String>) {
    let written: BTreeSet<String> = pipeline
        .table_writes()
        .values()
        .flatten()
        .map(|t| t.to_lowercase())
        .collect();
    let is_root = |key: &str| match pipeline.models.get(key) {
        Some(model) => model.kind == ModelKind::Declaration,
        None => !written.contains(&key.to_lowercase()),
    };

    // First pass: direct single-source wrapper candidates.
    struct DirectWrapper {
        source: String,
        has_filter: bool,
        has_dedup: bool,
        has_projection_changes: bool,
        wide: bool,
    }
    let mut direct: BTreeMap<String, DirectWrapper> = BTreeMap::new();
    for (key, model) in &pipeline.models {
        if !matches!(
            model.kind,
            ModelKind::Table | ModelKind::View | ModelKind::Incremental
        ) {
            continue;
        }
        let Some(query) = pipeline.model_query(key) else {
            continue;
        };
        let mut analysis = WrapperAnalysis {
            own: key,
            source_key: None,
            invalid: false,
            wide: false,
        };
        let reading = analyze_wrapper_query(query, pipeline, &Ctes::new(), &mut analysis);
        // grouped or aggregated rows are another grain; a joined wrapper must keep the columns
        if analysis.invalid
            || reading.only_self
            || reading.grouped.is_some()
            || reading.aggregated
            || (analysis.wide && !reading.passes)
        {
            continue;
        }
        let Some(source) = analysis.source_key else {
            continue;
        };
        // a read the walk did not reach, inside some expression
        let elsewhere = query.referenced_tables().iter().any(|t| {
            let written = t.dotted();
            let read = pipeline
                .resolve(&written)
                .unwrap_or_else(|| written.to_lowercase());
            read != source && !read.eq_ignore_ascii_case(key)
        });
        if elsewhere {
            continue;
        }
        direct.insert(
            key.clone(),
            DirectWrapper {
                source,
                has_filter: reading.has_filter,
                has_dedup: reading.has_dedup,
                has_projection_changes: reading.has_projection_changes,
                wide: analysis.wide,
            },
        );
    }

    // Second pass: resolve chains transitively to a single external root (cycle-safe).
    let mut out = BTreeMap::new();
    let mut wide_wrappers = BTreeSet::new();
    for (model, info) in &direct {
        let mut seen = BTreeSet::new();
        seen.insert(model.clone());
        let mut cur = info.source.clone();
        let mut via = Vec::new();
        let mut has_filter = info.has_filter;
        let mut has_dedup = info.has_dedup;
        let mut has_projection_changes = info.has_projection_changes;
        let mut wide = info.wide;
        let root = loop {
            if is_root(&cur) {
                break Some(cur);
            }
            if !seen.insert(cur.clone()) {
                break None; // cycle
            }
            let Some(next) = direct.get(&cur) else {
                break None; // non-wrapper intermediate model
            };
            via.push(cur);
            has_filter |= next.has_filter;
            has_dedup |= next.has_dedup;
            has_projection_changes |= next.has_projection_changes;
            wide |= next.wide;
            cur = next.source.clone();
        };
        if let Some(root) = root {
            if wide {
                wide_wrappers.insert(model.clone());
            }
            out.insert(
                model.clone(),
                WrapperInfo {
                    model: model.clone(),
                    direct_source: info.source.clone(),
                    root,
                    via,
                    has_filter,
                    has_dedup,
                    has_projection_changes,
                },
            );
        }
    }
    (out, wide_wrappers)
}

const WRAPPER_TOKENS: &[&str] = &[
    "stg",
    "staging",
    "src",
    "source",
    "raw",
    "clean",
    "cleaned",
    "landing",
    "ingest",
    "bronze",
    "mirror",
    "copy",
    "wrap",
    "wrapper",
    "vw",
    "view",
    "views",
    "pass",
    "passthrough",
    "ext",
    "external",
];

/// Return true when a verified AST thin wrapper is shaped like a staging/alias wrapper rather
/// than a downstream business-filtered table (e.g. `stg_src.routes` wrapping `raw_ops.routes`,
/// not `mart.long_routes` filtering `distance_km > 500`).
///
/// `wide`: it joins or reads itself, as business models also do, so only its table name can make
/// it a copy; a `stg` dataset or a `_wrapper` suffix is not enough.
fn is_promotable_wrapper(info: &WrapperInfo, wide: bool) -> bool {
    if last_part(&info.model).eq_ignore_ascii_case(last_part(&info.root)) {
        return true;
    }
    let mc = core_tokens(&info.model);
    let rc = core_tokens(&info.root);
    if !mc.is_empty() && mc == rc {
        return true;
    }
    if wide {
        return false;
    }
    let parts: Vec<&str> = info.model.split('.').collect();
    let dataset_has_wrapper = if parts.len() >= 2 {
        let ds = parts[parts.len() - 2];
        tokens(ds)
            .iter()
            .any(|t| WRAPPER_TOKENS.contains(&t.as_str()))
    } else {
        false
    };
    if dataset_has_wrapper {
        return true;
    }
    let name_has_wrapper = tokens(last_part(&info.model))
        .iter()
        .any(|t| WRAPPER_TOKENS.contains(&t.as_str()));
    name_has_wrapper && !mc.is_empty() && !rc.is_empty() && mc.intersection(&rc).next().is_some()
}

/// Build discovery entries containing all active root tables and wrapper-shaped thin wrappers.
fn discoverable_entries(
    pipeline: &Pipeline,
    schema: Option<&SchemaFile>,
    wrappers: &BTreeMap<String, WrapperInfo>,
    wide: &BTreeSet<String>,
) -> (Vec<RootTable>, usize) {
    let mut entries = root_tables(pipeline, schema);
    let root_count = entries.len();
    if wrappers.is_empty() {
        return (entries, root_count);
    }
    let reads = pipeline.table_reads();
    let mut readers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (model, tables) in &reads {
        if !pipeline.models.contains_key(model) {
            continue;
        }
        for table in tables {
            let key = pipeline
                .resolve(table)
                .unwrap_or_else(|| table.to_lowercase());
            if &key != model {
                readers.entry(key).or_default().insert(model.clone());
            }
        }
    }
    let consumed = pipeline.consumed_columns();
    let existing: BTreeSet<String> = entries.iter().map(|r| r.key.clone()).collect();
    for (key, info) in wrappers {
        if existing.contains(key) || !is_promotable_wrapper(info, wide.contains(key)) {
            continue;
        }
        let mut columns: Vec<RootColumn> = Vec::new();
        let mut push = |name: &str, data_type: Option<String>, inferred: bool| {
            let name = name.to_lowercase();
            if !name.is_empty() && name != "*" && !columns.iter().any(|c| c.name == name) {
                columns.push(RootColumn {
                    name,
                    data_type: data_type
                        .map(|t| t.trim().to_uppercase())
                        .filter(|t| !t.is_empty()),
                    inferred,
                });
            }
        };
        if let Some(declared) = pipeline.source_schema.get(key) {
            for (name, data_type) in declared {
                push(name, Some(data_type.clone()), false);
            }
        }
        if let Some(fields) = schema.and_then(|s| s.fields(key)) {
            for field in fields {
                push(&field.name, field.field_type.clone(), false);
            }
        }
        for col in pipeline.output_columns(key) {
            push(&col, None, true);
        }
        let model_readers = readers.get(key).cloned().unwrap_or_default();
        for model in &model_readers {
            for column in consumed.get(model).into_iter().flatten() {
                let table = pipeline
                    .resolve(&column.table)
                    .unwrap_or_else(|| column.table.to_lowercase());
                if &table == key {
                    push(&column.column, None, true);
                }
            }
        }
        columns.sort_by(|a, b| a.name.cmp(&b.name));
        entries.push(RootTable {
            unique_keys: pipeline
                .source_unique_keys
                .get(key)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|k| k.into_iter().map(|c| c.to_lowercase()).collect())
                .collect(),
            key: key.clone(),
            columns,
            readers: model_readers.into_iter().collect(),
        });
    }
    (entries, root_count)
}

// ---------------------------------------------------------------------------------- similarity

const NOISE: &[&str] = &[
    "raw",
    "stg",
    "staging",
    "src",
    "source",
    "ext",
    "external",
    "legacy",
    "old",
    "new",
    "tmp",
    "temp",
    "bak",
    "backup",
    "copy",
    "curated",
    "clean",
    "cleaned",
    "prod",
    "dev",
    "final",
    "latest",
    "deprecated",
    "archive",
    "canonical",
];
const RETIRE: &[&str] = &[
    "legacy",
    "old",
    "tmp",
    "temp",
    "bak",
    "backup",
    "copy",
    "deprecated",
    "archive",
    "v1",
];
const KEEP: &[&str] = &["curated", "clean", "cleaned", "prod", "canonical", "latest"];

/// Lower-case tokens of `name`: split on `_`, `-`, digit runs and case changes; version tokens
/// (`v2`) stay whole.
pub(crate) fn tokens(name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in name.split(['_', '-', ' ', '.']) {
        let mut current = String::new();
        let mut prev: Option<char> = None;
        for c in part.chars() {
            let boundary = match prev {
                Some(p) => {
                    (p.is_ascii_lowercase() && c.is_ascii_uppercase())
                        || (p.is_ascii_digit() != c.is_ascii_digit()
                            && !(current.eq_ignore_ascii_case("v") && c.is_ascii_digit()))
                }
                None => false,
            };
            if boundary && !current.is_empty() {
                out.push(current.to_lowercase());
                current.clear();
            }
            current.push(c);
            prev = Some(c);
        }
        if !current.is_empty() {
            out.push(current.to_lowercase());
        }
    }
    out
}

fn is_version(token: &str) -> bool {
    token.len() > 1 && token.starts_with('v') && token[1..].chars().all(|c| c.is_ascii_digit())
}

pub(crate) fn last_part(key: &str) -> &str {
    key.rsplit('.').next().unwrap_or(key)
}

/// The tokens of a table's own name, noise and versions removed.
pub(crate) fn core_tokens(key: &str) -> BTreeSet<String> {
    tokens(last_part(key))
        .into_iter()
        .filter(|t| {
            !NOISE.contains(&t.as_str()) && !is_version(t) && !t.chars().all(|c| c.is_ascii_digit())
        })
        .collect()
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn jaccard(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f64 {
    let union = a.union(b).count();
    if union == 0 {
        return 0.0;
    }
    a.intersection(b).count() as f64 / union as f64
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut prev = row[0];
        row[0] = i;
        for j in 1..=b.len() {
            let current = row[j];
            row[j] = (row[j] + 1)
                .min(row[j - 1] + 1)
                .min(prev + usize::from(a[i - 1] != b[j - 1]));
            prev = current;
        }
    }
    row[b.len()]
}

/// How alike two table names are, in `[0, 1]`.
pub fn name_similarity(a: &str, b: &str) -> f64 {
    if a.eq_ignore_ascii_case(b) {
        return 0.0;
    }
    if last_part(a).eq_ignore_ascii_case(last_part(b)) {
        return 1.0;
    }
    let (ta, tb) = (core_tokens(a), core_tokens(b));
    if !ta.is_empty() && ta == tb {
        return 0.9;
    }
    let j = jaccard(&ta, &tb);
    if j > 0.0 {
        return round_half_away(0.8 * j, 3);
    }
    let ca: String = ta.iter().cloned().collect::<Vec<_>>().join("_");
    let cb: String = tb.iter().cloned().collect::<Vec<_>>().join("_");
    let longest = ca.chars().count().max(cb.chars().count());
    if longest == 0 {
        return 0.0;
    }
    let score = 0.7 * (1.0 - levenshtein(&ca, &cb) as f64 / longest as f64);
    if score >= 0.5 {
        round_half_away(score, 3)
    } else {
        0.0
    }
}

/// The family of a BigQuery type: matched columns of one family are compatible.
fn type_family(data_type: &str) -> String {
    let base = data_type
        .split(['(', '<'])
        .next()
        .unwrap_or(data_type)
        .trim()
        .to_uppercase();
    match base.as_str() {
        "INT64" | "INT" | "INTEGER" | "BIGINT" | "SMALLINT" | "TINYINT" | "BYTEINT" | "NUMERIC"
        | "BIGNUMERIC" | "DECIMAL" | "BIGDECIMAL" | "FLOAT64" | "FLOAT" => "numeric".into(),
        "STRING" => "string".into(),
        "BYTES" => "bytes".into(),
        "DATE" | "DATETIME" | "TIMESTAMP" | "TIME" => "temporal".into(),
        "BOOL" | "BOOLEAN" => "bool".into(),
        "JSON" => "json".into(),
        _ => data_type.trim().to_uppercase(),
    }
}

fn compatible(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => type_family(a) == type_family(b),
        _ => true,
    }
}

/// Column weights: a smoothed inverse document frequency over the roots, so a column every root
/// has (`id`, `updated_at`) weighs less than one few roots have.
struct ColumnWeights {
    roots: usize,
    frequency: BTreeMap<String, usize>,
}

impl ColumnWeights {
    fn new(roots: &[RootTable]) -> Self {
        let mut frequency: BTreeMap<String, usize> = BTreeMap::new();
        for root in roots {
            for column in &root.columns {
                *frequency.entry(column.name.clone()).or_default() += 1;
            }
        }
        ColumnWeights {
            roots: roots.len().max(1),
            frequency,
        }
    }

    fn weight(&self, column: &str) -> f64 {
        let df = self.frequency.get(column).copied().unwrap_or(1).max(1);
        (1.0 + self.roots as f64 / df as f64).ln()
    }

    /// Too common to link two roots: more than half of them have it (only with four or more
    /// roots, where that says something).
    fn common(&self, column: &str) -> bool {
        self.roots >= 4 && self.frequency.get(column).copied().unwrap_or(0) * 2 > self.roots
    }
}

/// `(score, matched, type conflicts, inferred)` of the columns of `a` and `b`.
///
/// Both `a.columns` and `b.columns` must be sorted by `name` (guaranteed by [`root_tables`]).
fn column_similarity(
    a: &RootTable,
    b: &RootTable,
    weights: &ColumnWeights,
) -> (f64, usize, Vec<String>, bool) {
    let mut matched = 0usize;
    let mut conflicts = Vec::new();
    let mut gained = 0.0;
    let mut total_union = 0.0;
    let mut total_a = 0.0;
    let mut total_b = 0.0;
    let (mut ia, mut ib) = (0usize, 0usize);
    while ia < a.columns.len() && ib < b.columns.len() {
        let ca = &a.columns[ia];
        let cb = &b.columns[ib];
        match ca.name.cmp(&cb.name) {
            std::cmp::Ordering::Less => {
                let w = weights.weight(&ca.name);
                total_a += w;
                total_union += w;
                ia += 1;
            }
            std::cmp::Ordering::Greater => {
                let w = weights.weight(&cb.name);
                total_b += w;
                total_union += w;
                ib += 1;
            }
            std::cmp::Ordering::Equal => {
                let w = weights.weight(&ca.name);
                total_a += w;
                total_b += w;
                total_union += w;
                matched += 1;
                if compatible(ca.data_type.as_deref(), cb.data_type.as_deref()) {
                    gained += w;
                } else {
                    gained += 0.5 * w;
                    conflicts.push(ca.name.clone());
                }
                ia += 1;
                ib += 1;
            }
        }
    }
    while ia < a.columns.len() {
        let w = weights.weight(&a.columns[ia].name);
        total_a += w;
        total_union += w;
        ia += 1;
    }
    while ib < b.columns.len() {
        let w = weights.weight(&b.columns[ib].name);
        total_b += w;
        total_union += w;
        ib += 1;
    }
    let inferred = a.all_inferred() || b.all_inferred();
    let total: f64 = if inferred {
        // containment over the side known only from its readers (the smaller when both are)
        match (a.all_inferred(), b.all_inferred()) {
            (true, false) => total_a,
            (false, true) => total_b,
            _ if a.columns.len() <= b.columns.len() => total_a,
            _ => total_b,
        }
    } else {
        total_union
    };
    let score = if total > 0.0 { gained / total } else { 0.0 };
    (
        round_half_away(score.min(1.0), 3),
        matched,
        conflicts,
        inferred,
    )
}

// ---------------------------------------------------------------------------------- twins

/// `query` with every read of `root` renamed to the swap placeholder, keeping the alias the
/// columns are qualified with. `None` when it does not read `root` or reads it under a name the
/// pipeline does not resolve.
fn swapped(pipeline: &Pipeline, query: &Query, root: &str) -> Option<Query> {
    let mut out = query.clone();
    let mut hit = false;
    out.visit_tables_mut(&mut |factor, bound| {
        if bound {
            return;
        }
        if let TableFactor::Table { name, alias, .. } = factor {
            let written = name.parts().join(".");
            let key = pipeline
                .resolve(&written)
                .unwrap_or_else(|| written.to_lowercase());
            if key == root {
                let kept = alias.clone().unwrap_or_else(|| {
                    Ident::new(name.parts().last().cloned().unwrap_or_default())
                });
                *name = ObjectName::new([SWAP]);
                *alias = Some(kept);
                hit = true;
            }
        }
    });
    hit.then_some(out)
}

/// The readers of `root` eligible for modulo-swap twin comparison, rewritten to read the
/// placeholder, by model.
///
/// Stable-per-query clock calls (`CURRENT_DATE`, `CURRENT_TIMESTAMP`, `CURRENT_DATETIME`,
/// `CURRENT_TIME`, etc.) are allowed so reporting models that filter on today's date stay
/// eligible for structural twin comparison. Only per-row volatile and sampling calls (`RAND`,
/// `GENERATE_UUID`, `TABLESAMPLE`, etc.) are skipped here; prover soundness checks are unchanged.
fn swapped_readers(pipeline: &Pipeline, root: &RootTable, limit: usize) -> BTreeMap<String, Query> {
    let mut out = BTreeMap::new();
    for reader in root.readers.iter().take(limit) {
        let Some(query) = pipeline.model_query(reader) else {
            continue;
        };
        let nondet = kumosql_prover::volatile::scan_query(query);
        if !nondet.per_row.is_empty() || nondet.sampling {
            continue;
        }
        if let Some(q) = swapped(pipeline, query, &root.key) {
            out.insert(reader.clone(), q);
        }
    }
    out
}

/// A precomputed exact SELECT site for one reader of a root table.
struct ExactSite {
    model: String,
    location: String,
    fp_id: u32,
    /// Sorted, deduplicated fingerprint IDs of enclosing SELECT sites in the same reader.
    ancestor_fp_ids: Vec<u32>,
}

/// A precomputed near-duplicate SELECT site referencing a deduplicated [`InternedVariant`].
struct NearSite {
    model: String,
    location: String,
    fp_id: u32,
    variant_idx: usize,
}

/// A unique SELECT fingerprint's canonicalized, interned near-duplicate signature.
struct InternedVariant {
    layer_id: u32,
    shingles: Vec<u32>,
}

/// Precomputed exact and near-duplicate reader signatures for one root table.
#[derive(Default)]
struct RootSignature {
    models: BTreeSet<String>,
    exact_sites: Vec<ExactSite>,
    /// Indices into `exact_sites`, grouped and sorted by `fp_id`.
    exact_by_fp: Vec<(u32, Vec<usize>)>,
    /// Near-duplicate sites grouped and sorted by `source_id`.
    near_by_source: Vec<(u32, Vec<NearSite>)>,
    /// Distinct `fp_id`s seen on this root (for fast blocking).
    blocking_fps: Vec<u32>,
}

/// Compare two precomputed root signatures directly without AST cloning or re-fingerprinting,
/// keeping each stand-in reader once at its best 1-to-1 match (`congruent`, `exact_cte`, `near`).
fn twins_precomputed(
    stand_in: &RootSignature,
    canonical: &RootSignature,
    stand_in_key: &str,
    canonical_key: &str,
    variants: &[InternedVariant],
    threshold: f64,
) -> Vec<TwinPair> {
    if stand_in.models.is_empty() || canonical.models.is_empty() {
        return Vec::new();
    }
    // a reader of both tables is not a twin of anything; neither is either table itself
    let shared_models: BTreeSet<&str> = stand_in
        .models
        .iter()
        .filter(|m| canonical.models.contains(*m))
        .map(String::as_str)
        .collect();
    let is_excluded = |m: &str| {
        m == stand_in_key
            || m == canonical_key
            || (!shared_models.is_empty() && shared_models.contains(m))
    };

    let mut found: Vec<TwinPair> = Vec::new();
    let push = |out: &mut Vec<TwinPair>,
                a_model: &str,
                a_loc: &str,
                b_model: &str,
                b_loc: &str,
                kind: &'static str,
                sim: f64| {
        let location = if a_loc == b_loc {
            a_loc.to_string()
        } else {
            format!("{a_loc} / {b_loc}")
        };
        out.push(TwinPair {
            stand_in_model: a_model.to_string(),
            canonical_model: b_model.to_string(),
            location,
            kind,
            similarity: round_half_away(sim, 3),
        });
    };

    // 1. Exact matches via sorted two-pointer merge on `fp_id`.
    let (mut ia, mut ib) = (0usize, 0usize);
    let mut fp_counts_cache: Option<HashMap<u32, usize>> = None;
    while ia < stand_in.exact_by_fp.len() && ib < canonical.exact_by_fp.len() {
        let (fpa, ref idxs_a) = stand_in.exact_by_fp[ia];
        let (fpb, ref idxs_b) = canonical.exact_by_fp[ib];
        match fpa.cmp(&fpb) {
            std::cmp::Ordering::Less => ia += 1,
            std::cmp::Ordering::Greater => ib += 1,
            std::cmp::Ordering::Equal => {
                let left: Vec<&ExactSite> = idxs_a
                    .iter()
                    .map(|&idx| &stand_in.exact_sites[idx])
                    .filter(|s| !is_excluded(&s.model))
                    .collect();
                let right: Vec<&ExactSite> = idxs_b
                    .iter()
                    .map(|&idx| &canonical.exact_sites[idx])
                    .filter(|s| !is_excluded(&s.model))
                    .collect();
                if !left.is_empty() && !right.is_empty() {
                    let mut maximal = true;
                    let first_anc = &left[0].ancestor_fp_ids;
                    if !first_anc.is_empty() {
                        let counts = fp_counts_cache.get_or_insert_with(|| {
                            let mut counts: HashMap<u32, usize> = HashMap::new();
                            for s in &stand_in.exact_sites {
                                if !is_excluded(&s.model) {
                                    *counts.entry(s.fp_id).or_default() += 1;
                                }
                            }
                            for s in &canonical.exact_sites {
                                if !is_excluded(&s.model) {
                                    *counts.entry(s.fp_id).or_default() += 1;
                                }
                            }
                            counts
                        });
                        if first_anc.iter().any(|anc| {
                            counts.get(anc).copied().unwrap_or(0) > 1
                                && left
                                    .iter()
                                    .chain(right.iter())
                                    .all(|m| m.ancestor_fp_ids.binary_search(anc).is_ok())
                        }) {
                            maximal = false;
                        }
                    }
                    if maximal {
                        for a in &left {
                            for b in &right {
                                let kind = if a.location == "query" && b.location == "query" {
                                    "congruent"
                                } else {
                                    "exact_cte"
                                };
                                push(
                                    &mut found,
                                    &a.model,
                                    &a.location,
                                    &b.model,
                                    &b.location,
                                    kind,
                                    1.0,
                                );
                            }
                        }
                    }
                }
                ia += 1;
                ib += 1;
            }
        }
    }

    // 2. Near matches via sorted two-pointer merge on `source_id` and direct shingle Jaccard.
    // Because models in `shared_models` are excluded, every cross-side pair comes from distinct
    // models, so neither site can be nested inside the other.
    let (mut sa, mut sb) = (0usize, 0usize);
    while sa < stand_in.near_by_source.len() && sb < canonical.near_by_source.len() {
        let (src_a, ref list_a) = stand_in.near_by_source[sa];
        let (src_b, ref list_b) = canonical.near_by_source[sb];
        match src_a.cmp(&src_b) {
            std::cmp::Ordering::Less => sa += 1,
            std::cmp::Ordering::Greater => sb += 1,
            std::cmp::Ordering::Equal => {
                for a in list_a {
                    if is_excluded(&a.model) {
                        continue;
                    }
                    let va = &variants[a.variant_idx];
                    for b in list_b {
                        if is_excluded(&b.model) || a.fp_id == b.fp_id {
                            continue;
                        }
                        let vb = &variants[b.variant_idx];
                        if va.layer_id == vb.layer_id {
                            continue;
                        }
                        let (small, large) = if va.shingles.len() <= vb.shingles.len() {
                            (va.shingles.len(), vb.shingles.len())
                        } else {
                            (vb.shingles.len(), va.shingles.len())
                        };
                        if (small as f64) < threshold * large as f64 {
                            continue;
                        }
                        let sim = shingle_jaccard(&va.shingles, &vb.shingles);
                        if sim >= threshold {
                            push(
                                &mut found,
                                &a.model,
                                &a.location,
                                &b.model,
                                &b.location,
                                "near",
                                sim,
                            );
                        }
                    }
                }
                sa += 1;
                sb += 1;
            }
        }
    }

    select_best_twins(found)
}

fn select_best_twins(mut found: Vec<TwinPair>) -> Vec<TwinPair> {
    // each stand-in reader once, at its best match (congruent, then exact, then near)
    let rank = |t: &TwinPair| match t.kind {
        "congruent" => 0,
        "exact_cte" => 1,
        _ => 2,
    };
    found.sort_by(|x, y| {
        x.stand_in_model
            .cmp(&y.stand_in_model)
            .then(rank(x).cmp(&rank(y)))
            .then(y.similarity.total_cmp(&x.similarity))
            .then(x.canonical_model.cmp(&y.canonical_model))
            .then(x.location.cmp(&y.location))
    });
    let mut seen_a: BTreeSet<String> = BTreeSet::new();
    let mut seen_b: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::new();
    for twin in found {
        if seen_a.contains(&twin.stand_in_model) || seen_b.contains(&twin.canonical_model) {
            continue;
        }
        seen_a.insert(twin.stand_in_model.clone());
        seen_b.insert(twin.canonical_model.clone());
        out.push(twin);
    }
    out
}

fn twin_weight(t: &TwinPair) -> f64 {
    match t.kind {
        "congruent" => 1.0,
        "exact_cte" => 0.9,
        _ => t.similarity,
    }
}

// ---------------------------------------------------------------------------------- pairs

fn pair_id(stand_in: &str, canonical: &str) -> String {
    let digest = Sha256::digest(format!("{stand_in}\0{canonical}").as_bytes());
    format!("si-{}", &hex::encode(digest)[..16])
}

pub(crate) fn ordered(a: &str, b: &str) -> (String, String) {
    if a <= b {
        (a.to_string(), b.to_string())
    } else {
        (b.to_string(), a.to_string())
    }
}

/// Retire-class minus keep-class tokens of the whole key (dataset and name).
fn retire_score(key: &str) -> i32 {
    tokens(key)
        .iter()
        .map(|t| {
            if RETIRE.contains(&t.as_str()) {
                1
            } else if KEEP.contains(&t.as_str())
                || (is_version(t) && t[1..].parse::<u32>().is_ok_and(|v| v >= 2))
            {
                -1
            } else {
                0
            }
        })
        .sum()
}

/// `(stand_in, canonical, basis)`.
fn direction<'r>(
    a: &'r RootTable,
    b: &'r RootTable,
) -> (&'r RootTable, &'r RootTable, &'static str) {
    let (sa, sb) = (retire_score(&a.key), retire_score(&b.key));
    if sa != sb {
        return if sa > sb {
            (a, b, "name_tokens")
        } else {
            (b, a, "name_tokens")
        };
    }
    if a.readers.len() != b.readers.len() {
        return if a.readers.len() < b.readers.len() {
            (a, b, "readers")
        } else {
            (b, a, "readers")
        };
    }
    if a.columns.len() != b.columns.len() {
        return if a.columns.len() < b.columns.len() {
            (a, b, "columns")
        } else {
            (b, a, "columns")
        };
    }
    if a.key > b.key {
        (a, b, "lexical")
    } else {
        (b, a, "lexical")
    }
}

pub(crate) fn singular(word: &str) -> String {
    if let Some(stem) = word.strip_suffix("ies") {
        format!("{stem}y")
    } else if let Some(stem) = word.strip_suffix('s').filter(|s| !s.ends_with('s')) {
        stem.to_string()
    } else {
        word.to_string()
    }
}

fn key_choice(stand_in: &RootTable, canonical: &RootTable) -> Option<KeyChoice> {
    let on_both = |cols: &[String]| {
        !cols.is_empty()
            && cols
                .iter()
                .all(|c| stand_in.column(c).is_some() && canonical.column(c).is_some())
    };
    for keys in canonical.unique_keys.iter().chain(&stand_in.unique_keys) {
        if on_both(keys) {
            return Some(KeyChoice {
                columns: keys.clone(),
                source: "declared_key",
            });
        }
    }
    let name = last_part(&canonical.key).to_lowercase();
    let core: Vec<String> = core_tokens(&canonical.key).into_iter().collect();
    let mut names = vec!["id".to_string(), format!("{}_id", singular(&name))];
    if !core.is_empty() {
        names.push(format!("{}_id", singular(&core.join("_"))));
    }
    names
        .into_iter()
        .find(|c| on_both(std::slice::from_ref(c)))
        .map(|c| KeyChoice {
            columns: vec![c],
            source: "id_convention",
        })
}

fn deadline_passed(options: &DiscoveryOptions<'_>) -> bool {
    options.deadline.is_some_and(|d| Instant::now() >= d)
}

struct ScoredPair {
    i: usize,
    j: usize,
    shared_count: usize,
    priority: f64,
    s_name: f64,
    s_cols: f64,
    matched: usize,
    conflicts: Vec<String>,
    inferred: bool,
    relationship: Option<&'static str>,
}

enum PairOutcome {
    Candidate(Box<StandInCandidate>),
    Skipped(&'static str),
}

struct RootSites<'a> {
    readers: Vec<(&'a String, Vec<Fingerprinted<'a>>)>,
    text_cache: HashMap<String, (String, Option<String>)>,
}

/// Propose stand-in pairs among the root tables and verified thin wrappers of `pipeline`.
/// See the module documentation.
pub fn discover_stand_ins(pipeline: &Pipeline, options: &DiscoveryOptions<'_>) -> DiscoveryReport {
    let (wrappers, wide) = detect_wrappers(pipeline);
    let (roots, root_count) = discoverable_entries(pipeline, options.schema, &wrappers, &wide);
    let wrapper_count = roots.len().saturating_sub(root_count);
    let mut report = DiscoveryReport {
        roots: root_count,
        wrappers: wrapper_count,
        ..DiscoveryReport::default()
    };
    let weights = ColumnWeights::new(&roots);
    let skip = |reason: &str, n: usize, report: &mut DiscoveryReport| {
        if n > 0 {
            *report.skipped.entry(reason.to_string()).or_default() += n;
        }
    };

    if roots.is_empty() {
        return report;
    }

    // Phase 1: swapped readers, once per root, in bounded parallel chunks.
    let mut swapped_by_root: Vec<BTreeMap<String, Query>> = Vec::with_capacity(roots.len());
    for chunk in roots.chunks(ROOT_CHUNK) {
        if deadline_passed(options) {
            report.timed_out = true;
            skip("deadline", roots.len() - swapped_by_root.len(), &mut report);
            return report;
        }
        let part = par_map_balanced(chunk, MIN_PAR_CHUNK, |root| {
            swapped_readers(pipeline, root, options.max_readers_per_root)
        });
        swapped_by_root.extend(part);
    }

    // Phase 2: extract fingerprinted SELECT sites once per root in bounded parallel chunks.
    let mut sites_by_root: Vec<RootSites<'_>> = Vec::with_capacity(roots.len());
    for chunk in swapped_by_root.chunks(ROOT_CHUNK) {
        if deadline_passed(options) {
            report.timed_out = true;
            skip("deadline", roots.len() - sites_by_root.len(), &mut report);
            return report;
        }
        let chunk_refs: Vec<&BTreeMap<String, Query>> = chunk.iter().collect();
        let part = par_map_balanced(&chunk_refs, MIN_PAR_CHUNK, |reader_map| {
            let mut cte_plain_cache: HashMap<usize, String> = HashMap::new();
            let mut text_cache: HashMap<String, (String, Option<String>)> = HashMap::new();
            let readers: Vec<(&String, Vec<Fingerprinted<'_>>)> = reader_map
                .iter()
                .map(|(model, query)| {
                    let found = collect_query_sites(
                        query,
                        options.min_nodes,
                        &mut cte_plain_cache,
                        &mut text_cache,
                    );
                    (model, found)
                })
                .collect();
            RootSites {
                readers,
                text_cache,
            }
        });
        sites_by_root.extend(part);
    }

    // Phase 3: collect unique fingerprints in deterministic order and assign `fp_id`.
    let mut fp_meta: BTreeMap<&str, (usize, usize, usize)> = BTreeMap::new();
    for (ri, root_sites) in sites_by_root.iter().enumerate() {
        for (mi, (_, raw_sites)) in root_sites.readers.iter().enumerate() {
            for (si, f) in raw_sites.iter().enumerate() {
                if f.size >= options.min_nodes {
                    fp_meta
                        .entry(f.fingerprint.as_str())
                        .or_insert((ri, mi, si));
                }
            }
        }
    }
    let mut fp_to_id: HashMap<&str, u32> = HashMap::with_capacity(fp_meta.len());
    let mut unique_sites: Vec<(
        &Fingerprinted<'_>,
        &HashMap<String, (String, Option<String>)>,
    )> = Vec::with_capacity(fp_meta.len());
    for (id, (fp, (ri, mi, si))) in fp_meta.into_iter().enumerate() {
        fp_to_id.insert(fp, id as u32);
        let rs = &sites_by_root[ri];
        unique_sites.push((&rs.readers[mi].1[si], &rs.text_cache));
    }

    // Compute raw near-duplicate variants once per unique fingerprint in bounded parallel chunks.
    let mut raw_variants = Vec::with_capacity(unique_sites.len());
    for chunk in unique_sites.chunks(ROOT_CHUNK) {
        if deadline_passed(options) {
            report.timed_out = true;
            skip("deadline", roots.len(), &mut report);
            return report;
        }
        let part = par_map_balanced(chunk, MIN_PAR_CHUNK, |(f, text_cache)| {
            let mut local_fp_cache: HashMap<String, String> = HashMap::new();
            build_raw_near_variant(f, text_cache, &mut local_fp_cache, options.min_nodes)
        });
        raw_variants.extend(part);
    }

    // Phase 4: intern shingles, sources, and layer keys sequentially in deterministic `fp_id` order.
    let mut interner = ShingleInterner::new();
    let mut source_ids: HashMap<(BTreeSet<String>, String), u32> = HashMap::new();
    let mut layer_ids: HashMap<String, u32> = HashMap::new();
    let mut variants: Vec<InternedVariant> = Vec::new();
    let mut fp_to_near: Vec<Option<(u32, usize)>> = Vec::with_capacity(raw_variants.len());
    for raw_opt in raw_variants {
        let Some(raw) = raw_opt else {
            fp_to_near.push(None);
            continue;
        };
        let next_src = source_ids.len() as u32;
        let source_id = *source_ids.entry(raw.sources).or_insert(next_src);
        let next_layer = layer_ids.len() as u32;
        let layer_id = *layer_ids.entry(raw.layer_key).or_insert(next_layer);
        let shingles = interner.intern_sorted(raw.raw_shingles);
        let variant_idx = variants.len();
        variants.push(InternedVariant { layer_id, shingles });
        fp_to_near.push(Some((source_id, variant_idx)));
    }

    // Build per-root precomputed signatures.
    let mut root_sigs: Vec<RootSignature> = Vec::with_capacity(roots.len());
    for (ri, root_sites) in sites_by_root.iter().enumerate() {
        let mut sig = RootSignature::default();
        let mut exact_map: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
        let mut near_map: BTreeMap<u32, Vec<NearSite>> = BTreeMap::new();
        let mut block_set: BTreeSet<u32> = BTreeSet::new();
        for model in swapped_by_root[ri].keys() {
            sig.models.insert(model.clone());
        }
        for (model, raw_sites) in &root_sites.readers {
            let active = filtered_unwrapped(raw_sites, options.min_nodes);
            let fp_of_addr: HashMap<usize, u32> = active
                .iter()
                .map(|f| {
                    (
                        f.site.select as *const _ as usize,
                        fp_to_id[f.fingerprint.as_str()],
                    )
                })
                .collect();
            for f in active {
                let fp_id = fp_to_id[f.fingerprint.as_str()];
                block_set.insert(fp_id);
                let mut ancestor_fp_ids: Vec<u32> = f
                    .site
                    .ancestors
                    .iter()
                    .filter_map(|anc| fp_of_addr.get(anc).copied())
                    .collect();
                ancestor_fp_ids.sort_unstable();
                ancestor_fp_ids.dedup();
                let site_idx = sig.exact_sites.len();
                sig.exact_sites.push(ExactSite {
                    model: (*model).clone(),
                    location: f.site.location.clone(),
                    fp_id,
                    ancestor_fp_ids,
                });
                exact_map.entry(fp_id).or_default().push(site_idx);
                if let Some((source_id, variant_idx)) = fp_to_near[fp_id as usize] {
                    near_map.entry(source_id).or_default().push(NearSite {
                        model: (*model).clone(),
                        location: f.site.location.clone(),
                        fp_id,
                        variant_idx,
                    });
                }
            }
        }
        sig.exact_by_fp = exact_map.into_iter().collect();
        sig.near_by_source = near_map.into_iter().collect();
        sig.blocking_fps = block_set.into_iter().collect();
        root_sigs.push(sig);
    }

    // Phase 5: blocking by shared name tokens, rarer shared columns, canonical reader fingerprints,
    // and wrapper lineage root keys (`w:<root>`).
    let mut index: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let push_block = |index: &mut BTreeMap<String, Vec<usize>>, key: String, root_idx: usize| {
        let list = index.entry(key).or_default();
        if list.last() != Some(&root_idx) {
            list.push(root_idx);
        }
    };
    let wrapped_roots: BTreeSet<&str> = wrappers.values().map(|w| w.root.as_str()).collect();
    for (i, root) in roots.iter().enumerate() {
        if wrapped_roots.contains(root.key.as_str()) {
            push_block(&mut index, format!("w:{}", root.key), i);
        }
        if let Some(info) = wrappers.get(&root.key) {
            push_block(&mut index, format!("w:{}", info.root), i);
        }
        let core = core_tokens(&root.key);
        for token in &core {
            push_block(&mut index, format!("n:{token}"), i);
        }
        if !core.is_empty() {
            let joined = core.iter().cloned().collect::<Vec<_>>().join("_");
            push_block(&mut index, format!("j:{joined}"), i);
        }
        for column in &root.columns {
            if !weights.common(&column.name) {
                push_block(&mut index, format!("c:{}", column.name), i);
            }
        }
        for &fp_id in &root_sigs[i].blocking_fps {
            push_block(&mut index, format!("f:{fp_id}"), i);
        }
    }
    let mut shared: BTreeMap<(usize, usize), (usize, bool)> = BTreeMap::new();
    for (block_key, members) in &index {
        let is_fp = block_key.starts_with("f:");
        for x in 0..members.len() {
            for y in x + 1..members.len() {
                let entry = shared.entry((members[x], members[y])).or_default();
                entry.0 += 1;
                entry.1 |= is_fp;
            }
        }
    }

    // Score all blocked pairs BEFORE capping so wrapper-vs-root and high table-name / rare-column
    // matches are never dropped behind weak generic-column pairs.
    let blocked: Vec<((usize, usize), (usize, bool))> = shared.into_iter().collect();
    let scored_pairs: Vec<ScoredPair> =
        par_map_ordered(&blocked, 64, |&((i, j), (shared_count, has_shared_fp))| {
            let (a, b) = (&roots[i], &roots[j]);
            let wa = wrappers.get(&a.key);
            let wb = wrappers.get(&b.key);
            let relationship = match (wa, wb) {
                (Some(w), None) if w.root == b.key => Some("wrapper_vs_root"),
                (None, Some(w)) if w.root == a.key => Some("wrapper_vs_root"),
                (Some(wa), Some(wb)) if wa.root == wb.root => Some("wrapper_siblings"),
                _ => None,
            };
            let s_name = name_similarity(&a.key, &b.key);
            let (s_cols, matched, conflicts, inferred) = column_similarity(a, b, &weights);
            let rel_boost = match relationship {
                Some("wrapper_vs_root") => 1.0,
                Some("wrapper_siblings") => 0.5,
                _ => 0.0,
            };
            let priority = round_half_away(
                s_name + s_cols + rel_boost + if has_shared_fp { 0.5 } else { 0.0 },
                3,
            );
            ScoredPair {
                i,
                j,
                shared_count,
                priority,
                s_name,
                s_cols,
                matched,
                conflicts,
                inferred,
                relationship,
            }
        });

    // Apply `max_partners_per_root` after priority ordering.
    let mut partners: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (idx, sp) in scored_pairs.iter().enumerate() {
        partners.entry(sp.i).or_default().push(idx);
        partners.entry(sp.j).or_default().push(idx);
    }
    let mut kept_indices: BTreeSet<usize> = BTreeSet::new();
    let mut capped = 0usize;
    for (root, mut list) in partners {
        list.sort_by(|&ix, &iy| {
            let sx = &scored_pairs[ix];
            let sy = &scored_pairs[iy];
            let other_x = if sx.i == root { sx.j } else { sx.i };
            let other_y = if sy.i == root { sy.j } else { sy.i };
            sy.priority
                .total_cmp(&sx.priority)
                .then(sy.shared_count.cmp(&sx.shared_count))
                .then(sy.s_name.total_cmp(&sx.s_name))
                .then(sy.s_cols.total_cmp(&sx.s_cols))
                .then(roots[other_x].key.cmp(&roots[other_y].key))
        });
        capped += list.len().saturating_sub(options.max_partners_per_root);
        for idx in list.into_iter().take(options.max_partners_per_root) {
            kept_indices.insert(idx);
        }
    }
    skip("partner_cap", capped, &mut report);

    // Globally sort surviving pairs by priority descending BEFORE applying `max_pairs`.
    let mut candidate_order: Vec<usize> = kept_indices.into_iter().collect();
    candidate_order.sort_by(|&ix, &iy| {
        let sx = &scored_pairs[ix];
        let sy = &scored_pairs[iy];
        sy.priority
            .total_cmp(&sx.priority)
            .then(sy.s_name.total_cmp(&sx.s_name))
            .then(sy.s_cols.total_cmp(&sx.s_cols))
            .then(roots[sx.i].key.cmp(&roots[sy.i].key))
            .then(roots[sx.j].key.cmp(&roots[sy.j].key))
    });
    if candidate_order.len() > options.max_pairs {
        skip(
            "pair_cap",
            candidate_order.len() - options.max_pairs,
            &mut report,
        );
        candidate_order.truncate(options.max_pairs);
    }

    // Phase 6: evaluate candidate pairs in bounded parallel chunks, folding results in input order.
    let total = candidate_order.len();
    let mut done = 0usize;
    for chunk in candidate_order.chunks(PAIR_CHUNK) {
        if deadline_passed(options) {
            report.timed_out = true;
            skip("deadline", total - done, &mut report);
            break;
        }
        let outcomes = par_map_ordered(chunk, MIN_PAR_CHUNK, |&idx| {
            let sp = &scored_pairs[idx];
            let (a, b) = (&roots[sp.i], &roots[sp.j]);
            if a.columns.is_empty() || b.columns.is_empty() {
                return PairOutcome::Skipped("no_columns");
            }
            let (stand_in, canonical, basis) = if sp.relationship == Some("wrapper_vs_root") {
                if wrappers.contains_key(&a.key) {
                    (a, b, "wrapper")
                } else {
                    (b, a, "wrapper")
                }
            } else {
                direction(a, b)
            };
            let (rs, rc) = if stand_in.key == a.key {
                (&root_sigs[sp.i], &root_sigs[sp.j])
            } else {
                (&root_sigs[sp.j], &root_sigs[sp.i])
            };
            let twin_pairs = twins_precomputed(
                rs,
                rc,
                &stand_in.key,
                &canonical.key,
                &variants,
                options.near_threshold,
            );
            let denominator = stand_in.readers.len().min(canonical.readers.len()).max(1);
            let s_twin = round_half_away(
                (twin_pairs.iter().map(twin_weight).sum::<f64>() / denominator as f64).min(1.0),
                3,
            );
            let wrapper_evidence = match sp.relationship {
                Some("wrapper_vs_root") => wrappers.get(&stand_in.key).map(|w| WrapperEvidence {
                    wrapper_model: w.model.clone(),
                    root: w.root.clone(),
                    via: w.via.clone(),
                    sibling_model: None,
                    has_filter: w.has_filter,
                    has_dedup: w.has_dedup,
                    has_projection_changes: w.has_projection_changes,
                }),
                Some("wrapper_siblings") => wrappers.get(&stand_in.key).map(|w| WrapperEvidence {
                    wrapper_model: w.model.clone(),
                    root: w.root.clone(),
                    via: w.via.clone(),
                    sibling_model: Some(canonical.key.clone()),
                    has_filter: w.has_filter,
                    has_dedup: w.has_dedup,
                    has_projection_changes: w.has_projection_changes,
                }),
                _ => None,
            };
            let confidence = match sp.relationship {
                Some("wrapper_vs_root") => {
                    if sp.matched < 1 {
                        return PairOutcome::Skipped("weak_evidence");
                    }
                    let s_wrap = wrapper_evidence
                        .as_ref()
                        .map(|w| {
                            if w.has_filter || w.has_dedup {
                                0.55
                            } else {
                                0.75
                            }
                        })
                        .unwrap_or(0.55);
                    round_half_away(
                        1.0 - (1.0 - 0.35 * sp.s_name)
                            * (1.0 - 0.5 * sp.s_cols)
                            * (1.0 - 0.7 * s_twin)
                            * (1.0 - s_wrap),
                        3,
                    )
                }
                Some("wrapper_siblings") => {
                    if sp.s_cols < 0.4 && s_twin <= 0.0 {
                        return PairOutcome::Skipped("weak_evidence");
                    }
                    if sp.inferred && sp.matched < 2 && sp.s_name <= 0.0 && s_twin <= 0.0 {
                        return PairOutcome::Skipped("weak_evidence");
                    }
                    round_half_away(
                        1.0 - (1.0 - 0.35 * sp.s_name)
                            * (1.0 - 0.5 * sp.s_cols)
                            * (1.0 - 0.7 * s_twin)
                            * (1.0 - 0.35),
                        3,
                    )
                }
                _ => {
                    // a name alone never makes a candidate
                    if sp.s_cols < 0.5 && s_twin <= 0.0 {
                        return PairOutcome::Skipped("weak_evidence");
                    }
                    // a single inferred column alone (without corroborating name or twin evidence) is
                    // too weak to pass on column overlap alone
                    if sp.inferred && sp.matched < 2 && sp.s_name <= 0.0 && s_twin <= 0.0 {
                        return PairOutcome::Skipped("weak_evidence");
                    }
                    round_half_away(
                        1.0 - (1.0 - 0.35 * sp.s_name)
                            * (1.0 - 0.5 * sp.s_cols)
                            * (1.0 - 0.7 * s_twin),
                        3,
                    )
                }
            };
            if confidence < options.min_confidence {
                return PairOutcome::Skipped("below_min_confidence");
            }
            let keys = key_choice(stand_in, canonical);
            let key_columns: BTreeSet<&String> = keys.iter().flat_map(|k| &k.columns).collect();
            let column_map: Vec<ColumnPair> = stand_in
                .columns
                .iter()
                .filter(|c| !key_columns.contains(&c.name))
                .filter_map(|c| {
                    let other = canonical.column(&c.name)?;
                    Some(ColumnPair {
                        stand_in: c.name.clone(),
                        canonical: other.name.clone(),
                        type_stand_in: c.data_type.clone(),
                        type_canonical: other.data_type.clone(),
                        compatible: compatible(c.data_type.as_deref(), other.data_type.as_deref()),
                    })
                })
                .collect();
            PairOutcome::Candidate(Box::new(StandInCandidate {
                id: pair_id(&stand_in.key, &canonical.key),
                stand_in: stand_in.key.clone(),
                canonical: canonical.key.clone(),
                direction_basis: basis,
                confidence,
                evidence: StandInEvidence {
                    name: sp.s_name,
                    columns: sp.s_cols,
                    twins: s_twin,
                    matched_columns: sp.matched,
                    type_conflicts: sp.conflicts.clone(),
                    columns_inferred: sp.inferred,
                    relationship: sp.relationship,
                    wrapper: wrapper_evidence,
                },
                keys,
                column_map,
                twins: twin_pairs,
                stand_in_readers: stand_in.readers.clone(),
                already_declared: options
                    .known_pairs
                    .contains(&ordered(&stand_in.key, &canonical.key)),
            }))
        });
        for outcome in outcomes {
            report.pairs_compared += 1;
            match outcome {
                PairOutcome::Candidate(candidate) => report.candidates.push(*candidate),
                PairOutcome::Skipped(reason) => skip(reason, 1, &mut report),
            }
        }
        done += chunk.len();
    }
    report
        .candidates
        .sort_by(|x, y| y.confidence.total_cmp(&x.confidence).then(x.id.cmp(&y.id)));
    report
}

// ---------------------------------------------------------------------------------- drafts

fn sanitize(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_matches('_').to_string()
}

/// The id of a draft contract: `suggested-<stand_in>-to-<canonical>`, at most 128 characters.
pub fn draft_id(stand_in: &str, canonical: &str) -> String {
    let id = format!(
        "suggested-{}-to-{}",
        sanitize(stand_in),
        sanitize(canonical)
    );
    if id.len() <= 128 {
        return id;
    }
    let digest = hex::encode(Sha256::digest(id.as_bytes()));
    format!("{}-{}", &id[..111], &digest[..16])
}

/// A `kumosql/stand-in/v1` draft for `candidate` (`equivalent`, `exact`, the type-compatible
/// shared columns), or `None` without keys or a mapped column, or when it does not validate. The
/// description says it is unverified. Never admitted anywhere: a document to review.
pub fn draft_stand_in_contract(candidate: &StandInCandidate) -> Option<StandInContract> {
    let keys = candidate.keys.as_ref()?;
    let column_map: Vec<ColumnMapping> = candidate
        .column_map
        .iter()
        .filter(|c| c.compatible)
        .map(|c| ColumnMapping {
            stand_in: c.stand_in.clone(),
            canonical: c.canonical.clone(),
            ..ColumnMapping::default()
        })
        .collect();
    if column_map.is_empty() {
        return None;
    }
    let contract = StandInContract {
        schema: STAND_IN_SCHEMA.to_string(),
        id: draft_id(&candidate.stand_in, &candidate.canonical),
        stand_in: candidate.stand_in.clone(),
        canonical: candidate.canonical.clone(),
        mode: StandInMode::Equivalent,
        key_coverage: KeyCoverage::Exact,
        keys: keys
            .columns
            .iter()
            .map(|k| KeyColumn::Same(k.clone()))
            .collect(),
        column_map,
        description: Some(format!(
            "{UNVERIFIED_NOTE} {} may hold the same rows as {}.",
            candidate.stand_in, candidate.canonical
        )),
        ..StandInContract::default()
    };
    contract.validate().ok()?;
    Some(contract)
}

pub(crate) fn quote_path(key: &str) -> Option<String> {
    let ok = key.split('.').count() <= 3
        && key.split('.').all(|p| {
            !p.is_empty()
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        });
    ok.then(|| format!("`{key}`"))
}

pub(crate) fn quote_column(name: &str) -> Option<String> {
    let mut chars = name.chars();
    let first = chars.next()?;
    ((first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_'))
    .then(|| format!("`{name}`"))
}

/// A read-only query counting the rows either table has that the other lacks, over the columns
/// both share (zero when they hold the same distinct rows), for a candidate with no keys. `None`
/// when a name is not a plain identifier or no column is shared.
pub fn symmetric_difference_sql(candidate: &StandInCandidate) -> Option<String> {
    let a = quote_path(&candidate.stand_in)?;
    let b = quote_path(&candidate.canonical)?;
    let mut columns: Vec<String> = candidate
        .keys
        .iter()
        .flat_map(|k| k.columns.iter().cloned())
        .collect();
    columns.extend(
        candidate
            .column_map
            .iter()
            .filter(|c| c.compatible)
            .map(|c| c.stand_in.clone()),
    );
    if columns.is_empty() {
        return None;
    }
    let cols: Option<Vec<String>> = columns.iter().map(|c| quote_column(c)).collect();
    let cols = cols?.join(", ");
    let sql = format!(
        "SELECT COUNT(*) AS violations FROM ((SELECT {cols} FROM {a} EXCEPT DISTINCT SELECT {cols} FROM {b}) UNION ALL (SELECT {cols} FROM {b} EXCEPT DISTINCT SELECT {cols} FROM {a})) AS differences"
    );
    kumosql_sql::validate_generated_readonly_query(&sql).ok()?;
    Some(sql)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(key: &str, cols: &[(&str, &str)], readers: usize) -> RootTable {
        let mut columns: Vec<RootColumn> = cols
            .iter()
            .map(|(n, t)| RootColumn {
                name: n.to_string(),
                data_type: (!t.is_empty()).then(|| t.to_string()),
                inferred: t.is_empty(),
            })
            .collect();
        columns.sort_by(|a, b| a.name.cmp(&b.name));
        RootTable {
            key: key.into(),
            columns,
            readers: (0..readers).map(|i| format!("m{i}")).collect(),
            unique_keys: Vec::new(),
        }
    }

    #[test]
    fn the_same_name_in_another_dataset_is_a_full_name_match() {
        assert_eq!(
            name_similarity("p.legacy_raw.routes", "p.curated_raw.routes"),
            1.0
        );
        assert_eq!(name_similarity("p.a.orders_v1", "p.b.orders_v2"), 0.9);
        assert_eq!(name_similarity("p.a.legacy_orders", "p.a.orders"), 0.9);
        assert_eq!(name_similarity("p.a.orders", "p.a.customers"), 0.0);
        assert!(name_similarity("p.a.order_lines", "p.a.order_items") > 0.0);
    }

    #[test]
    fn noise_tokens_are_removed() {
        let core = core_tokens("p.d.stg_legacy_customer_events_v2");
        assert_eq!(
            core.into_iter().collect::<Vec<_>>(),
            vec!["customer".to_string(), "events".to_string()]
        );
        assert_eq!(tokens("routeStats2024"), vec!["route", "stats", "2024"]);
    }

    #[test]
    fn common_columns_alone_do_not_link_two_tables() {
        let roots = vec![
            root(
                "p.a.orders",
                &[
                    ("id", "INT64"),
                    ("updated_at", "TIMESTAMP"),
                    ("amount", "NUMERIC"),
                ],
                1,
            ),
            root(
                "p.a.customers",
                &[
                    ("id", "INT64"),
                    ("updated_at", "TIMESTAMP"),
                    ("name", "STRING"),
                ],
                1,
            ),
            root(
                "p.a.events",
                &[
                    ("id", "INT64"),
                    ("updated_at", "TIMESTAMP"),
                    ("kind", "STRING"),
                ],
                1,
            ),
            root(
                "p.a.stores",
                &[
                    ("id", "INT64"),
                    ("updated_at", "TIMESTAMP"),
                    ("city", "STRING"),
                ],
                1,
            ),
        ];
        let weights = ColumnWeights::new(&roots);
        assert!(weights.common("id"));
        let (score, matched, _, _) = column_similarity(&roots[0], &roots[1], &weights);
        assert_eq!(matched, 2);
        assert!(score < 0.5, "{score}");
    }

    #[test]
    fn type_families_decide_compatibility() {
        assert!(compatible(Some("INT64"), Some("NUMERIC")));
        assert!(compatible(Some("DATE"), Some("TIMESTAMP")));
        assert!(!compatible(Some("STRING"), Some("INT64")));
        assert!(compatible(None, Some("INT64")));
        let roots = vec![
            root("p.a.x", &[("k", "INT64"), ("v", "STRING")], 1),
            root("p.b.x", &[("k", "INT64"), ("v", "INT64")], 1),
        ];
        let weights = ColumnWeights::new(&roots);
        let (score, _, conflicts, _) = column_similarity(&roots[0], &roots[1], &weights);
        assert_eq!(conflicts, vec!["v".to_string()]);
        assert!(score < 1.0 && score > 0.5);
    }

    #[test]
    fn direction_prefers_retiring_legacy_names() {
        let a = root("p.legacy_raw.routes", &[("k", "")], 3);
        let b = root("p.curated_raw.routes", &[("k", "")], 1);
        let (s, c, basis) = direction(&a, &b);
        assert_eq!(
            (s.key.as_str(), c.key.as_str(), basis),
            ("p.legacy_raw.routes", "p.curated_raw.routes", "name_tokens")
        );
        let a = root("p.x.routes", &[("k", "")], 3);
        let b = root("p.y.routes", &[("k", "")], 1);
        assert_eq!(direction(&a, &b).2, "readers");
        assert_eq!(direction(&a, &b).0.key, "p.y.routes");
    }

    #[test]
    fn draft_ids_are_bounded() {
        assert_eq!(draft_id("p.a.x", "p.b.x"), "suggested-p_a_x-to-p_b_x");
        let long = "p.d.".to_string() + &"x".repeat(200);
        assert!(draft_id(&long, "p.d.y").len() <= 128);
    }

    #[test]
    fn a_name_only_pair_has_no_draft_without_keys() {
        let candidate = StandInCandidate {
            id: pair_id("p.a.x", "p.b.x"),
            stand_in: "p.a.x".into(),
            canonical: "p.b.x".into(),
            direction_basis: "lexical",
            confidence: 0.6,
            evidence: StandInEvidence {
                name: 1.0,
                columns: 0.6,
                twins: 0.0,
                matched_columns: 1,
                type_conflicts: Vec::new(),
                columns_inferred: false,
                relationship: None,
                wrapper: None,
            },
            keys: None,
            column_map: vec![ColumnPair {
                stand_in: "v".into(),
                canonical: "v".into(),
                type_stand_in: None,
                type_canonical: None,
                compatible: true,
            }],
            twins: Vec::new(),
            stand_in_readers: Vec::new(),
            already_declared: false,
        };
        assert!(draft_stand_in_contract(&candidate).is_none());
        let sql = symmetric_difference_sql(&candidate).unwrap();
        assert!(sql.contains("EXCEPT DISTINCT"));
        assert!(kumosql_sql::validate_generated_readonly_query(&sql).is_ok());
    }

    fn reference_twins(
        stand_in: &BTreeMap<String, Query>,
        canonical: &BTreeMap<String, Query>,
        options: &DiscoveryOptions<'_>,
    ) -> Vec<TwinPair> {
        use crate::duplicates::{find_duplicates, find_near_duplicates, NearOptions};

        let both: BTreeSet<&String> = stand_in
            .keys()
            .filter(|k| canonical.contains_key(*k))
            .collect();
        let mut parsed: BTreeMap<String, Query> = BTreeMap::new();
        for (model, query) in stand_in {
            if !both.contains(model) {
                parsed.insert(format!("A::{model}"), query.clone());
            }
        }
        for (model, query) in canonical {
            if !both.contains(model) {
                parsed.insert(format!("B::{model}"), query.clone());
            }
        }
        let side = |key: &str| -> Option<(bool, String)> {
            key.strip_prefix("A::")
                .map(|m| (true, m.to_string()))
                .or_else(|| key.strip_prefix("B::").map(|m| (false, m.to_string())))
        };
        let mut found: Vec<TwinPair> = Vec::new();
        let mut push = |a: (String, String), b: (String, String), kind: &'static str, sim: f64| {
            let location = if a.1 == b.1 {
                a.1.clone()
            } else {
                format!("{} / {}", a.1, b.1)
            };
            found.push(TwinPair {
                stand_in_model: a.0,
                canonical_model: b.0,
                location,
                kind,
                similarity: round_half_away(sim, 3),
            });
        };
        for group in find_duplicates(&parsed, options.min_nodes, &BTreeMap::new()) {
            let mut left = Vec::new();
            let mut right = Vec::new();
            for occurrence in &group.occurrences {
                if let Some((is_a, model)) = side(&occurrence.model) {
                    let site = (model, occurrence.location.clone());
                    if is_a {
                        left.push(site);
                    } else {
                        right.push(site);
                    }
                }
            }
            for a in &left {
                for b in &right {
                    let kind = if a.1 == "query" && b.1 == "query" {
                        "congruent"
                    } else {
                        "exact_cte"
                    };
                    push(a.clone(), b.clone(), kind, 1.0);
                }
            }
        }
        let near = find_near_duplicates(
            &parsed,
            &NearOptions {
                min_nodes: options.min_nodes,
                threshold: options.near_threshold,
                exhaustive_limit: 200,
                seed: 1,
                ..NearOptions::default()
            },
        );
        for cluster in near {
            let mut left = Vec::new();
            let mut right = Vec::new();
            for variant in &cluster.variants {
                for (model, location) in &variant.occurrences {
                    if let Some((is_a, model)) = side(model) {
                        let site = (model, location.clone(), variant.similarity);
                        if is_a {
                            left.push(site);
                        } else {
                            right.push(site);
                        }
                    }
                }
            }
            for a in &left {
                for b in &right {
                    let sim = a.2.min(b.2);
                    push(
                        (a.0.clone(), a.1.clone()),
                        (b.0.clone(), b.1.clone()),
                        "near",
                        sim,
                    );
                }
            }
        }
        select_best_twins(found)
    }

    #[test]
    fn precomputed_twins_match_reference_classification() {
        let models = vec![
            (
                "m_a_exact",
                "SELECT a.item_id, a.region, a.amount FROM p.legacy.items AS a WHERE a.active = TRUE",
            ),
            (
                "m_b_exact",
                "SELECT b.item_id, b.region, b.amount FROM p.curated.items AS b WHERE b.active = TRUE",
            ),
            (
                "m_a_cte",
                "WITH shared_part AS (SELECT x.item_id, x.region, x.amount FROM p.legacy.items AS x WHERE x.status = 'open') SELECT item_id, region FROM shared_part",
            ),
            (
                "m_b_cte",
                "WITH shared_part AS (SELECT y.item_id, y.region, y.amount FROM p.curated.items AS y WHERE y.status = 'open') SELECT item_id, amount FROM shared_part",
            ),
            (
                "m_a_near",
                "SELECT a.item_id, a.region, a.amount, a.created_at FROM p.legacy.items AS a WHERE a.amount > 10 AND a.active = TRUE",
            ),
            (
                "m_b_near",
                "SELECT b.item_id, b.region, b.amount, b.created_at FROM p.curated.items AS b WHERE b.amount > 10 AND b.active = TRUE AND b.region = 'west'",
            ),
            (
                "m_shared",
                "SELECT l.item_id FROM p.legacy.items AS l JOIN p.curated.items AS c ON l.item_id = c.item_id",
            ),
        ];
        let pipeline = Pipeline::from_queries(models, None);
        let options = DiscoveryOptions {
            min_nodes: 4,
            min_confidence: 0.0,
            ..DiscoveryOptions::default()
        };
        let roots = root_tables(&pipeline, None);
        assert_eq!(roots.len(), 2);
        let (stand_in, canonical, _) = direction(&roots[0], &roots[1]);
        let rs = swapped_readers(&pipeline, stand_in, options.max_readers_per_root);
        let rc = swapped_readers(&pipeline, canonical, options.max_readers_per_root);
        let expected = reference_twins(&rs, &rc, &options);

        let report = discover_stand_ins(&pipeline, &options);
        assert_eq!(report.candidates.len(), 1);
        let got = &report.candidates[0].twins;
        assert_eq!(got, &expected);
        let kinds: Vec<&str> = got.iter().map(|t| t.kind).collect();
        assert!(kinds.contains(&"congruent"), "{got:?}");
        assert!(kinds.contains(&"exact_cte"), "{got:?}");
        assert!(kinds.contains(&"near"), "{got:?}");
        assert!(
            got.iter()
                .all(|t| t.stand_in_model != "m_shared" && t.canonical_model != "m_shared"),
            "shared reader must be excluded: {got:?}"
        );
    }

    #[test]
    fn priority_sorting_preserves_exact_name_match_under_max_pairs() {
        // Put many weak generic-column pairs alphabetically before a zzz exact name match.
        let mut models: Vec<(String, String)> = Vec::new();
        for i in 0..10 {
            models.push((
                format!("read_aa_{i}"),
                format!(
                    "SELECT t.shared_col, t.uniq_a_{i} FROM p.alpha.table_{i} AS t WHERE t.shared_col IS NOT NULL"
                ),
            ));
        }
        models.push((
            "read_zz_1".into(),
            "SELECT t.record_id, t.metric_val FROM p.zz_legacy.accounts AS t WHERE t.metric_val > 0"
                .into(),
        ));
        models.push((
            "read_zz_2".into(),
            "SELECT t.record_id, t.metric_val FROM p.zz_curated.accounts AS t WHERE t.metric_val > 0"
                .into(),
        ));
        let pipeline = Pipeline::from_queries(models, None);
        let options = DiscoveryOptions {
            min_nodes: 4,
            max_pairs: 1,
            max_partners_per_root: 1,
            ..DiscoveryOptions::default()
        };
        let report = discover_stand_ins(&pipeline, &options);
        assert_eq!(report.pairs_compared, 1);
        assert!(report.skipped.get("pair_cap").copied().unwrap_or(0) > 0);
        assert_eq!(report.candidates.len(), 1);
        assert_eq!(report.candidates[0].stand_in, "p.zz_legacy.accounts");
        assert_eq!(report.candidates[0].canonical, "p.zz_curated.accounts");
    }

    #[test]
    fn parallel_discovery_is_deterministic_and_respects_deadline() {
        let mut models: Vec<(String, String)> = Vec::new();
        for i in 0..24 {
            let group = i / 2;
            let ds = if i % 2 == 0 { "legacy" } else { "curated" };
            models.push((
                format!("reader_{i:02}"),
                format!(
                    "SELECT t.entity_id, t.event_date, t.status, t.amount_{group} FROM p.{ds}.entity_{group:02} AS t WHERE t.status = 'ok'"
                ),
            ));
        }
        let pipeline = Pipeline::from_queries(models, None);
        let options = DiscoveryOptions {
            min_nodes: 4,
            ..DiscoveryOptions::default()
        };
        let run_a = serde_json::to_string(&discover_stand_ins(&pipeline, &options)).unwrap();
        let run_b = serde_json::to_string(&discover_stand_ins(&pipeline, &options)).unwrap();
        let run_c = serde_json::to_string(&discover_stand_ins(&pipeline, &options)).unwrap();
        assert_eq!(run_a, run_b);
        assert_eq!(run_b, run_c);

        let report: DiscoveryReport = discover_stand_ins(&pipeline, &options);
        assert!(
            report.pairs_compared > PAIR_CHUNK,
            "exercise multiple parallel chunks"
        );
        assert!(report.candidates.len() >= 12);
        // The 12 exact legacy/curated pairs must rank at the top.
        let top_12_exact = report.candidates.iter().take(12).all(|c| {
            c.evidence.name == 1.0
                && c.stand_in.contains("legacy")
                && c.canonical.contains("curated")
        });
        assert!(
            top_12_exact,
            "top 12 should be exact legacy/curated pairs: {:?}",
            &report.candidates[..12]
        );

        let expired = DiscoveryOptions {
            deadline: Some(Instant::now() - std::time::Duration::from_secs(1)),
            ..options
        };
        let timed_out = discover_stand_ins(&pipeline, &expired);
        assert!(timed_out.timed_out);
        assert_eq!(timed_out.pairs_compared, 0);
        assert_eq!(timed_out.skipped.get("deadline"), Some(&report.roots));
    }

    #[test]
    fn single_inferred_column_requires_name_or_twin_corroboration() {
        // 1. Single inferred column, unrelated names, different reader queries -> suppressed.
        let unrelated = Pipeline::from_queries(
            vec![
                (
                    "m_left",
                    "SELECT a.account_id FROM p.ds1.invoices AS a WHERE a.account_id IS NOT NULL",
                ),
                (
                    "m_right",
                    "SELECT b.account_id, COUNT(*) AS n FROM p.ds2.shipments AS b GROUP BY b.account_id",
                ),
            ],
            None,
        );
        let report = discover_stand_ins(
            &unrelated,
            &DiscoveryOptions {
                min_nodes: 4,
                ..DiscoveryOptions::default()
            },
        );
        assert!(
            report.candidates.is_empty(),
            "single inferred column alone should not pass: {:?}",
            report.candidates
        );
        assert_eq!(report.skipped.get("weak_evidence"), Some(&1));

        // 2. Same single inferred column WITH matching table name -> preserved.
        let same_name = Pipeline::from_queries(
            vec![
                (
                    "m_left",
                    "SELECT a.account_id FROM p.legacy.invoices AS a WHERE a.account_id IS NOT NULL",
                ),
                (
                    "m_right",
                    "SELECT b.account_id, COUNT(*) AS n FROM p.curated.invoices AS b GROUP BY b.account_id",
                ),
            ],
            None,
        );
        let report = discover_stand_ins(
            &same_name,
            &DiscoveryOptions {
                min_nodes: 4,
                ..DiscoveryOptions::default()
            },
        );
        assert_eq!(report.candidates.len(), 1);
        assert_eq!(report.candidates[0].evidence.matched_columns, 1);
        assert!(report.candidates[0].evidence.columns_inferred);

        // 3. Single inferred column WITH congruent twin reader -> preserved.
        let twin_corroborated = Pipeline::from_queries(
            vec![
                (
                    "m_left",
                    "SELECT a.account_id FROM p.ds1.alpha_feed AS a WHERE a.account_id IS NOT NULL",
                ),
                (
                    "m_right",
                    "SELECT b.account_id FROM p.ds2.beta_mirror AS b WHERE b.account_id IS NOT NULL",
                ),
            ],
            None,
        );
        let report = discover_stand_ins(
            &twin_corroborated,
            &DiscoveryOptions {
                min_nodes: 4,
                ..DiscoveryOptions::default()
            },
        );
        assert_eq!(report.candidates.len(), 1);
        assert!(report.candidates[0].evidence.twins > 0.0);

        // 4. Two inferred columns with unrelated names -> preserved.
        let two_inferred = Pipeline::from_queries(
            vec![
                (
                    "m_left",
                    "SELECT a.account_id, a.invoice_code FROM p.ds1.alpha_feed AS a WHERE a.account_id IS NOT NULL",
                ),
                (
                    "m_right",
                    "SELECT b.account_id, b.invoice_code, COUNT(*) AS n FROM p.ds2.beta_mirror AS b GROUP BY b.account_id, b.invoice_code",
                ),
            ],
            None,
        );
        let report = discover_stand_ins(
            &two_inferred,
            &DiscoveryOptions {
                min_nodes: 4,
                ..DiscoveryOptions::default()
            },
        );
        assert_eq!(report.candidates.len(), 1);
        assert_eq!(report.candidates[0].evidence.matched_columns, 2);

        // 5. Declared schema with 1 matched column -> preserved.
        let mut declared = Pipeline::from_queries(
            vec![
                (
                    "m_left",
                    "SELECT a.account_id FROM p.ds1.alpha_feed AS a WHERE a.account_id IS NOT NULL",
                ),
                (
                    "m_right",
                    "SELECT b.account_id, COUNT(*) AS n FROM p.ds2.beta_mirror AS b GROUP BY b.account_id",
                ),
            ],
            None,
        );
        declared.source_schema.insert(
            "p.ds1.alpha_feed".into(),
            indexmap::IndexMap::from([("account_id".into(), "INT64".into())]),
        );
        declared.source_schema.insert(
            "p.ds2.beta_mirror".into(),
            indexmap::IndexMap::from([("account_id".into(), "INT64".into())]),
        );
        let report = discover_stand_ins(
            &declared,
            &DiscoveryOptions {
                min_nodes: 4,
                ..DiscoveryOptions::default()
            },
        );
        assert_eq!(report.candidates.len(), 1);
        assert!(!report.candidates[0].evidence.columns_inferred);
        assert_eq!(report.candidates[0].evidence.matched_columns, 1);
    }

    #[test]
    fn swapped_readers_allow_stable_clock_calls_and_skip_volatile_or_sampling() {
        let pipeline = Pipeline::from_queries(
            vec![
                (
                    "r_current_date",
                    "SELECT a.id, a.dt FROM p.src.events AS a WHERE a.dt >= CURRENT_DATE()",
                ),
                (
                    "r_current_timestamp",
                    "SELECT a.id, a.ts FROM p.src.events AS a WHERE a.ts >= CURRENT_TIMESTAMP()",
                ),
                (
                    "r_current_datetime",
                    "SELECT a.id, a.dtm FROM p.src.events AS a WHERE a.dtm >= CURRENT_DATETIME()",
                ),
                (
                    "r_current_time",
                    "SELECT a.id, a.tm FROM p.src.events AS a WHERE a.tm >= CURRENT_TIME()",
                ),
                (
                    "r_rand",
                    "SELECT a.id, RAND() AS r FROM p.src.events AS a WHERE a.id > 0",
                ),
                (
                    "r_uuid",
                    "SELECT a.id, GENERATE_UUID() AS u FROM p.src.events AS a WHERE a.id > 0",
                ),
                (
                    "r_sample",
                    "SELECT a.id FROM p.src.events AS a TABLESAMPLE SYSTEM (10 PERCENT)",
                ),
            ],
            None,
        );
        let roots = root_tables(&pipeline, None);
        assert_eq!(roots.len(), 1);
        let eligible = swapped_readers(&pipeline, &roots[0], 50);
        let names: Vec<&str> = eligible.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            vec![
                "r_current_date",
                "r_current_datetime",
                "r_current_time",
                "r_current_timestamp",
            ]
        );
        // Prover volatility classification remains strict and unchanged.
        let rand_q = pipeline.model_query("r_rand").unwrap();
        assert!(!kumosql_prover::volatile::scan_query(rand_q)
            .blocking()
            .is_empty());
        let date_q = pipeline.model_query("r_current_date").unwrap();
        assert!(!kumosql_prover::volatile::scan_query(date_q)
            .stable
            .is_empty());
    }

    #[test]
    fn detects_thin_wrappers_and_discovers_wrapper_vs_root_and_siblings() {
        let mut files = BTreeMap::new();
        files.insert(
            "workflow_settings.yaml".into(),
            "defaultProject: p\ndefaultDataset: d\n".into(),
        );
        files.insert(
            "definitions/sources/raw_routes.sqlx".into(),
            "config { type: \"declaration\", schema: \"raw_ops\", name: \"routes\", columns: { route_id: \"INT64\", origin: \"STRING\", dest: \"STRING\", active: \"BOOL\" } }\n".into(),
        );
        files.insert(
            "definitions/sources/raw_stops.sqlx".into(),
            "config { type: \"declaration\", schema: \"raw_ops\", name: \"stops\", columns: { stop_id: \"INT64\", route_id: \"INT64\" } }\n".into(),
        );
        files.insert(
            "definitions/stg_a_routes.sqlx".into(),
            "config { type: \"table\", schema: \"stg_src\", name: \"routes\" }\nWITH c AS (SELECT route_id, origin, dest, active FROM ${ref(\"raw_ops\", \"routes\")})\nSELECT route_id, origin, dest FROM c WHERE active = TRUE\n".into(),
        );
        files.insert(
            "definitions/stg_b_routes.sqlx".into(),
            "config { type: \"view\", schema: \"stg_alt\", name: \"routes\" }\nSELECT route_id, origin, dest FROM ${ref(\"stg_src\", \"routes\")} QUALIFY ROW_NUMBER() OVER (PARTITION BY route_id ORDER BY origin) = 1\n".into(),
        );
        // Non-wrappers: join, GROUP BY, UNION
        files.insert(
            "definitions/not_wrapper_join.sqlx".into(),
            "config { type: \"table\", schema: \"ops\", name: \"route_stops\" }\nSELECT r.route_id, s.stop_id FROM ${ref(\"raw_ops\", \"routes\")} AS r JOIN ${ref(\"raw_ops\", \"stops\")} AS s ON r.route_id = s.route_id\n".into(),
        );
        files.insert(
            "definitions/not_wrapper_group.sqlx".into(),
            "config { type: \"table\", schema: \"ops\", name: \"route_counts\" }\nSELECT origin, COUNT(*) AS n FROM ${ref(\"raw_ops\", \"routes\")} GROUP BY origin\n".into(),
        );
        files.insert(
            "definitions/not_wrapper_union.sqlx".into(),
            "config { type: \"table\", schema: \"ops\", name: \"routes_union\" }\nSELECT route_id FROM ${ref(\"raw_ops\", \"routes\")} UNION ALL SELECT route_id FROM ${ref(\"raw_ops\", \"stops\")}\n".into(),
        );
        // Reader of the wrapper
        files.insert(
            "definitions/mart_routes.sqlx".into(),
            "config { type: \"table\", schema: \"mart\", name: \"routes_feed\" }\nSELECT route_id, origin, dest FROM ${ref(\"stg_src\", \"routes\")}\n".into(),
        );
        let pipeline = kumosql_pipeline::loader::load_from_files(&files, None).unwrap();
        let wrappers = detect_thin_wrappers(&pipeline);
        assert!(wrappers.contains_key("p.stg_src.routes"), "{wrappers:?}");
        assert!(wrappers.contains_key("p.stg_alt.routes"), "{wrappers:?}");
        assert!(!wrappers.contains_key("p.ops.route_stops"));
        assert!(!wrappers.contains_key("p.ops.route_counts"));
        assert!(!wrappers.contains_key("p.ops.routes_union"));

        let w_a = &wrappers["p.stg_src.routes"];
        assert_eq!(w_a.root, "p.raw_ops.routes");
        assert!(w_a.has_filter);
        assert!(!w_a.has_dedup);

        let w_b = &wrappers["p.stg_alt.routes"];
        assert_eq!(w_b.root, "p.raw_ops.routes");
        assert_eq!(w_b.via, vec!["p.stg_src.routes".to_string()]);
        assert!(w_b.has_dedup);

        let report = discover_stand_ins(
            &pipeline,
            &DiscoveryOptions {
                min_nodes: 4,
                ..DiscoveryOptions::default()
            },
        );
        assert_eq!(report.wrappers, 2);
        let w_vs_root = report
            .candidates
            .iter()
            .find(|c| c.stand_in == "p.stg_src.routes" && c.canonical == "p.raw_ops.routes")
            .unwrap_or_else(|| panic!("missing wrapper_vs_root in {:?}", report.candidates));
        assert_eq!(w_vs_root.direction_basis, "wrapper");
        assert_eq!(w_vs_root.evidence.relationship, Some("wrapper_vs_root"));
        assert!(w_vs_root
            .stand_in_readers
            .contains(&"p.mart.routes_feed".to_string()));
        let draft = draft_stand_in_contract(w_vs_root).expect("draft contract");
        assert!(draft
            .description
            .as_deref()
            .unwrap_or("")
            .starts_with(UNVERIFIED_NOTE));
        let sql = draft.violation_sql().expect("violation sql");
        assert!(kumosql_sql::validate_generated_readonly_query(&sql).is_ok());

        let siblings = report
            .candidates
            .iter()
            .find(|c| c.evidence.relationship == Some("wrapper_siblings"))
            .unwrap_or_else(|| panic!("missing wrapper_siblings in {:?}", report.candidates));
        assert!(siblings.evidence.wrapper.is_some());
    }

    /// `p.stg.routes` with `body` over the declared `p.raw.routes`, and whether it is one of the
    /// wrappers that join or read themselves.
    fn mirror_of_routes(raw_config: &str, body: &str) -> Option<(WrapperInfo, bool)> {
        let declare = |name: &str, more: &str| {
            format!("config {{ type: \"declaration\", schema: \"raw\", name: \"{name}\"{more} }}\n")
        };
        let files = BTreeMap::from([
            (
                "workflow_settings.yaml".to_string(),
                "defaultProject: p\ndefaultDataset: d\n".to_string(),
            ),
            (
                "definitions/sources/raw_routes.sqlx".to_string(),
                declare("routes", raw_config),
            ),
            (
                "definitions/sources/raw_stops.sqlx".to_string(),
                declare("stops", ""),
            ),
            (
                "definitions/stg/routes.sqlx".to_string(),
                format!(
                    "config {{ type: \"incremental\", schema: \"stg\", name: \"routes\" }}\n{body}\n"
                ),
            ),
        ]);
        let pipeline = kumosql_pipeline::loader::load_from_files(&files, None).unwrap();
        let (mut wrappers, wide) = detect_wrappers(&pipeline);
        wrappers
            .remove("p.stg.routes")
            .map(|w| (w, wide.contains("p.stg.routes")))
    }

    const RAW: &str = "${ref(\"raw\", \"routes\")}";

    fn routes(body: &str) -> Option<(WrapperInfo, bool)> {
        mirror_of_routes("", &body.replace("{raw}", RAW))
    }

    #[test]
    fn a_staging_mirror_with_self_joins_is_a_wrapper() {
        let (info, wide) = routes(
            "WITH base AS (SELECT * EXCEPT (loaded_at) FROM {raw}),\n\
                  ts AS (SELECT id, loaded_at FROM {raw}),\n\
                  re_base AS (SELECT base.*, ts.loaded_at, FARM_FINGERPRINT(TO_JSON_STRING(base)) AS content_hash FROM base INNER JOIN ts ON base.id = ts.id)\n\
             SELECT re_base.*, UPPER(re_base.region) AS region_code,\n\
                    CASE WHEN prev.id IS NOT NULL AND prev.content_hash = re_base.content_hash THEN prev.last_modified_ts ELSE CURRENT_DATETIME('UTC') END AS last_modified_ts\n\
             FROM re_base LEFT JOIN ${self()} AS prev ON re_base.id = prev.id",
        )
        .expect("a mirror");
        assert_eq!(info.root, "p.raw.routes");
        assert!(wide);
        assert!(!info.has_filter && !info.has_dedup && info.has_projection_changes);
    }

    #[test]
    fn mirror_shapes_that_keep_every_source_row() {
        let accepted = [
            // its own key written out
            "SELECT r.*, p.seen FROM {raw} AS r LEFT JOIN p.stg.routes AS p ON r.id = p.id",
            "SELECT r.*, p.seen FROM {raw} AS r LEFT JOIN ${self()} AS p USING (id)",
            // a joined rollup on the join key, whatever it is called
            "WITH latest AS (SELECT region, MAX(loaded_at) AS newest FROM {raw} GROUP BY region) SELECT r.*, l.newest FROM {raw} AS r LEFT JOIN latest AS l ON r.region = l.region",
            "SELECT * REPLACE (UPPER(name) AS name) FROM {raw}",
            // the table's own id, and more conditions on an outer join
            "SELECT r.id, r.name, o.name AS again FROM {raw} AS r LEFT JOIN {raw} AS o ON r.route_id = o.route_id AND o.name IS NOT NULL",
        ];
        for body in accepted {
            let (info, _) = routes(body).unwrap_or_else(|| panic!("rejected: {body}"));
            assert!(!info.has_filter && !info.has_dedup, "{body}");
        }
        let (dedup, _) = routes(
            "WITH one AS (SELECT * FROM {raw} QUALIFY ROW_NUMBER() OVER (PARTITION BY id ORDER BY loaded_at DESC) = 1) SELECT o.* FROM one AS o LEFT JOIN ${self()} AS p ON o.id = p.id",
        )
        .unwrap();
        assert!(dedup.has_filter && dedup.has_dedup);
        // a narrower inner side, and a filter on the previous rows' newest value
        for body in [
            "WITH named AS (SELECT id FROM {raw} WHERE name IS NOT NULL) SELECT r.* FROM {raw} AS r JOIN named AS s ON r.id = s.id",
            "SELECT * FROM {raw} WHERE loaded_at > (SELECT MAX(loaded_at) FROM ${self()})",
        ] {
            let (info, _) = routes(body).unwrap_or_else(|| panic!("rejected: {body}"));
            assert!(info.has_filter, "{body}");
        }
    }

    #[test]
    fn shapes_that_are_no_mirror() {
        let rejected = [
            // a second source
            "SELECT r.* FROM {raw} AS r LEFT JOIN ${ref(\"raw\", \"stops\")} AS s ON r.id = s.id",
            "SELECT * FROM {raw} WHERE id IN (SELECT id FROM ${ref(\"raw\", \"stops\")})",
            // joins that can repeat or pair unrelated rows
            "SELECT r.* FROM {raw} AS r CROSS JOIN {raw} AS o",
            "SELECT r.* FROM {raw} AS r, {raw} AS o WHERE r.id = o.id",
            "SELECT r.* FROM {raw} AS r LEFT JOIN {raw} AS o ON r.id > o.id",
            "SELECT r.* FROM {raw} AS r LEFT JOIN {raw} AS o ON r.id = o.parent_id",
            "SELECT r.* FROM {raw} AS r LEFT JOIN {raw} AS o ON r.region = o.region",
            "SELECT r.* FROM {raw} AS r LEFT JOIN {raw} AS o ON r.carrier_id = o.carrier_id",
            "SELECT r.* FROM {raw} AS r RIGHT JOIN {raw} AS o ON r.id = o.id",
            "WITH o AS (SELECT region AS id FROM {raw}) SELECT r.* FROM {raw} AS r LEFT JOIN o ON r.id = o.id",
            "WITH g AS (SELECT id, region, COUNT(*) AS n FROM {raw} GROUP BY id, region) SELECT r.*, g.n FROM {raw} AS r LEFT JOIN g ON r.id = g.id",
            // an inner join to itself filters
            "SELECT r.* FROM {raw} AS r JOIN ${self()} AS p ON r.id = p.id",
            // another grain
            "SELECT region, COUNT(*) AS n FROM {raw} GROUP BY region",
            "SELECT MAX(id) AS id FROM {raw}",
            "WITH g AS (SELECT id FROM {raw} GROUP BY id) SELECT * FROM g",
            "SELECT id FROM {raw} UNION ALL SELECT id FROM {raw}",
            "SELECT r.*, x FROM {raw} AS r, UNNEST(r.tags) AS x",
            "SELECT r.*, x FROM {raw} AS r LEFT JOIN UNNEST(r.tags) AS x",
            // only its own rows, or none of the source's columns after a join
            "SELECT * FROM ${self()}",
            "SELECT UPPER(p.name) AS name FROM {raw} AS r LEFT JOIN ${self()} AS p ON r.id = p.id",
        ];
        for body in rejected {
            assert!(routes(body).is_none(), "accepted: {body}");
        }
    }

    #[test]
    fn a_declared_key_decides_which_self_join_keeps_the_rows() {
        let keyed = ", uniqueKey: [\"route_no\"]";
        let join = |column: &str| {
            mirror_of_routes(
                keyed,
                &format!(
                    "SELECT r.* FROM {RAW} AS r LEFT JOIN {RAW} AS o ON r.{column} = o.{column}"
                ),
            )
        };
        assert!(join("route_no").is_some());
        assert!(join("id").is_none());
    }

    #[test]
    fn a_self_joining_model_is_a_stand_in_only_by_its_name() {
        let info = |model: &str| WrapperInfo {
            model: model.into(),
            direct_source: "p.raw.routes".into(),
            root: "p.raw.routes".into(),
            via: Vec::new(),
            has_filter: false,
            has_dedup: false,
            has_projection_changes: true,
        };
        assert!(is_promotable_wrapper(&info("p.stg.routes"), true));
        assert!(is_promotable_wrapper(&info("p.stg.route_history"), false));
        assert!(!is_promotable_wrapper(&info("p.stg.route_history"), true));
    }
}

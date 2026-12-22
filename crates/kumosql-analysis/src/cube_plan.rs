//! Plan shared intermediate cubes for a set of aggregate outputs over fact and dimension tables.
//!
//! Each output (a "cube") reads one fact table, optionally joins dimension tables on their keys,
//! applies row filters, groups by columns and computes measures (`SUM`, `COUNT`, `MIN`, `MAX`,
//! `AVG` and `COUNT DISTINCT`, each with optional measure filters). Computed one by one, every
//! output scans the fact table and repeats the same joins. This module proposes shared
//! intermediates at a finer common grain, proves which outputs (and which other intermediates)
//! can be rolled up from which cube, and picks the set of intermediates with the lowest total
//! cost under a simple, caller-overridable cost model.
//!
//! **Cube-on-cube roll-up** ([`check_rollup`]): a target can be computed from a source cube when
//!
//! * both read the same fact table;
//! * every row filter of the source is also a row filter of the target, and the target's other
//!   row filters only read columns available on the source;
//! * every join of the source either appears unchanged in the target or keeps each fact row
//!   exactly once (a `left` join, or an `inner` join declared `every_row_matches`, on the
//!   dimension's declared key);
//! * every join of the target appears unchanged in the source, or can be joined back to the
//!   source because the source keeps the fact-side join columns in its grain (a late join);
//! * every group-by column of the target is in the source's grain or comes from a late join;
//! * every measure decomposes ([`crate::rollups`] uses the same rule for finer-grain tables):
//!   `SUM`, `COUNT`, `MIN` and `MAX` from the same aggregate of the same column, `AVG` from a
//!   `SUM` and a `COUNT` of its column, and `COUNT DISTINCT` only when the counted column (and
//!   any measure filter column) is available on the source's grain. A source measure whose
//!   filters are a subset of the target measure's filters is narrowed with `CASE WHEN`, which
//!   needs the remaining filter columns on the source's grain. A measure with the same
//!   definition at exactly the same grain and row filters is copied.
//!
//! **Distinct counts** ([`DistinctCountOption`]): every `count_distinct` measure of an output gets an
//! exact distinct-key bridge (a cube keeping the key and condition columns in its grain, proven
//! by the roll-up rules above) and an approximate `HLL_COUNT` sketch that is labeled approximate
//! and never equivalent, admitted or a roll-up source.
//!
//! A refusal says which rule failed and names tables, columns, measures and cube ids only, never
//! a filter value or other data.
//!
//! **Cost model** ([`CostModel`]): building a cube or output from a table of `R` estimated rows
//! costs `scan_row * R`; every join it performs adds `join_row * (R + D)`, `D` being the
//! dimension's rows; a materialized intermediate adds `write_row * rows + materialize_fixed`.
//! Outputs are written in every plan, so their write cost is left out. Row counts come from the
//! caller (`rows` on tables and specs), else from the fact rows times filter selectivities,
//! capped by the product of the grain columns' distinct counts (columns a joined dimension's key
//! determines count once). Existing cubes cost nothing; pinned cubes are always built.
//!
//! **Search**: with at most [`EXHAUSTIVE_LIMIT`] useful candidates every subset is evaluated;
//! beyond that a deterministic greedy add/drop/swap search runs over the best-ranked
//! [`GREEDY_LIMIT`] candidates. The report says which ran. Given the chosen set, the cheapest
//! source of every built cube is exact. Everything is offline and deterministic.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use kumosql_prover::util::quote_ident as ident;
use kumosql_sql::ast::{walk_statement, Expr, Visitor};
use kumosql_sql::parser::parse_statements_strict;
use kumosql_sql::quote_backtick_ident_escaped as table_ref;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::cost::{
    day_range, sum_bytes, CostContext, CostEstimate, DayRange, Field, QueryRead, Source,
};
use crate::cube_existing::{ExistingCube, UnreadCube};

mod delta;
mod emit;

pub use delta::{
    Additions, Considered, CubeDelta, Extend, ExtendImpact, ExtendProof, NewOutput, ReaderImpact,
    Reuse,
};
pub use emit::{
    choose_storage, clock, late_join_checks, order_builds, parse_schedule, prove_consumer,
    BuildNode, BuildOrder, BuildReader, BuildStep, ClusterChoice, ConsumerCheck, ConsumerKind,
    ConsumerProof, ConsumerVerdict, CubeSqlx, CubeStorage, EmittedCube, EmittedProduct, LateJoin,
    LateJoinCheck, PartitionChoice, PatchFile, Reason, SourceColumn, SqlxPatch, StorageConfig,
    HIGH_CARDINALITY, MAX_CLUSTER_COLUMNS,
};

/// The `request` value of every v1 request.
pub const CUBE_PLAN_REQUEST: &str = "kumosql/cube-plan-request/v1";
/// The most outputs, pinned and existing cubes in one request, together.
pub const MAX_CUBE_SPECS: usize = 256;
/// Up to this many useful candidates, every subset is evaluated.
pub const EXHAUSTIVE_LIMIT: usize = 14;
/// The greedy search considers at most this many candidates.
pub const GREEDY_LIMIT: usize = 64;
/// The precision of `HLL_COUNT.INIT` when none is given (the BigQuery default).
pub const DEFAULT_SKETCH_PRECISION: u8 = 15;
/// The lowest and highest precision `HLL_COUNT.INIT` accepts.
pub const SKETCH_PRECISION_RANGE: (u8, u8) = (10, 24);
/// Agglomerative candidate generation runs for at most this many cubes per fact table.
const AGGLOMERATE_LIMIT: usize = 64;
/// Every pair of cubes becomes a candidate up to this many cubes per fact table.
const PAIR_LIMIT: usize = 24;

// ================================================================================ input

/// A cube-plan request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CubePlanRequest {
    /// Always [`CUBE_PLAN_REQUEST`].
    pub request: String,
    /// Statistics and keys of fact and dimension tables. Undeclared tables get the defaults.
    #[serde(default)]
    pub tables: Vec<TableDecl>,
    /// The outputs to produce.
    pub outputs: Vec<CubeSpec>,
    /// Cubes that are materialized whatever they cost; the rest is planned around them.
    #[serde(default)]
    pub pinned: Vec<CubeSpec>,
    /// Cubes that already exist: free to read, never rebuilt.
    #[serde(default)]
    pub existing: Vec<CubeSpec>,
    #[serde(default)]
    pub cost: CostModel,
    /// Optional admitted column-agreement join shortcuts (normally populated from `--contracts`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shortcuts: Vec<JoinShortcut>,
    /// Precision (10 to 24) of the `HLL_COUNT` sketches offered for distinct counts; default
    /// [`DEFAULT_SKETCH_PRECISION`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sketch_precision: Option<u8>,
}

/// How join key tuples containing `NULL` compare in a [`JoinShortcut`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShortcutKeyMatching {
    /// SQL `=` semantics: a key tuple containing `NULL` matches no row.
    #[default]
    Sql,
    /// `IS NOT DISTINCT FROM` semantics: `NULL` matches `NULL`.
    NullSafe,
}

fn default_true() -> bool {
    true
}

/// An admitted cross-table column-agreement join shortcut supplied by a caller or contract bridge.
///
/// The planner eliminates a `fact JOIN dim ON ...` only when every soundness premise holds:
/// exact key and matching-mode compatibility (`NullSafe` implies `Sql` for `=` joins), full
/// coverage of referenced `dim` columns, uniqueness on `dim`, and row-matching coverage via
/// inclusion plus `NOT NULL` (or `every_row_matches: true`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JoinShortcut {
    /// Human-readable contract/evidence label (e.g., manifest contract `id`).
    #[serde(default)]
    pub contract_id: Option<String>,
    /// Stable fact identifier (e.g., `fact1:...`).
    pub fact_id: String,
    /// Fact (source) table name.
    pub source_table: String,
    /// Dimension (reference) table name.
    pub dim_table: String,
    /// Join key column pairs matching `source_table` to `dim_table`.
    pub on: Vec<JoinKey>,
    /// Mapping from `dim_col -> fact_col` for agreed value columns.
    pub column_map: BTreeMap<String, String>,
    /// Null-matching semantics of the join keys in the agreement fact.
    #[serde(default)]
    pub key_matching: ShortcutKeyMatching,
    /// True when the agreement fact is scoped to a subset of rows (`WHERE` filter).
    /// Cube-plan refuses scoped agreements because `CubeSpec` cannot express dimension scopes.
    #[serde(default)]
    pub scoped: bool,
    /// Admitted uniqueness fact ID on `dim_table` covering `on.dim`.
    /// When absent, the planner falls back to a declared `TableDecl::key` covering `on.dim`.
    #[serde(default)]
    pub unique_fact_id: Option<String>,
    /// Whether the unique premise uses `NullSafe` matching (`false` means `Sql`).
    #[serde(default)]
    pub unique_null_safe: Option<bool>,
    /// Admitted inclusion fact ID (`source_table(on.fact) ⊆ dim_table(on.dim)`).
    #[serde(default)]
    pub inclusion_fact_id: Option<String>,
    /// Whether the inclusion premise uses `NullSafe` matching (`false` means `Sql`).
    #[serde(default)]
    pub inclusion_null_safe: Option<bool>,
    /// Admitted `NOT NULL` fact IDs keyed by normalized lowercase `source_table` join-key column.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub not_null_fact_ids: BTreeMap<String, String>,
    /// Whether policy authorizes applying this shortcut (`false` under `exploratory`).
    #[serde(default = "default_true")]
    pub authorized: bool,
    /// Structural assumption notes carried from the contract bridge (never literal values).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assumptions: Vec<String>,
}

/// A fact or dimension table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TableDecl {
    pub name: String,
    /// Estimated rows; default [`CostModel::default_rows`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<f64>,
    /// Columns that are unique together (a dimension's key).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub key: Vec<String>,
    /// Estimated distinct values per column; default [`CostModel::default_distinct`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub distinct: BTreeMap<String, f64>,
}

/// One output, pinned or existing cube.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CubeSpec {
    pub id: String,
    /// The table name the cube is (or will be) materialized as; default the id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
    /// The fact table read.
    pub fact: String,
    #[serde(default)]
    pub joins: Vec<JoinSpec>,
    /// Columns as `TABLE.COLUMN`, the table being the fact or a joined dimension.
    #[serde(default)]
    pub group_by: Vec<String>,
    /// Row filters, all of which must hold.
    #[serde(default)]
    pub filters: Vec<Filter>,
    pub measures: Vec<Measure>,
    /// Estimated rows of the cube; estimated when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<f64>,
    /// For an `existing` cube only: the physical column name of each column the planner reads,
    /// by the name the planner gives it (`TABLE__COLUMN` for a grain column, the measure's name
    /// for a measure). A column left out is read under the planner's name. Proof SQL reads the
    /// cube through a subquery that renames them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub columns: BTreeMap<String, String>,
}

/// A join from the fact table to a dimension table.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JoinSpec {
    pub dim: String,
    pub on: Vec<JoinKey>,
    #[serde(default)]
    pub kind: JoinKind,
    /// Every fact row finds a dimension row (no orphans, no NULL keys).
    #[serde(default)]
    pub every_row_matches: bool,
}

/// `fact.<fact> = dim.<dim>`, column names without table.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JoinKey {
    pub fact: String,
    pub dim: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JoinKind {
    #[default]
    Inner,
    Left,
}

/// A comparison of one column with literal values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Filter {
    /// `TABLE.COLUMN`.
    pub column: String,
    pub op: FilterOp,
    /// A scalar for comparisons, a non-empty array for `in`/`not_in`, absent for null tests.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub value: Value,
    /// Fraction of rows kept, for row estimates; default [`CostModel::default_selectivity`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selectivity: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum FilterOp {
    #[serde(rename = "=")]
    Eq,
    #[serde(rename = "!=")]
    Ne,
    #[serde(rename = "<")]
    Lt,
    #[serde(rename = "<=")]
    Le,
    #[serde(rename = ">")]
    Gt,
    #[serde(rename = ">=")]
    Ge,
    #[serde(rename = "in")]
    In,
    #[serde(rename = "not_in")]
    NotIn,
    #[serde(rename = "is_null")]
    IsNull,
    #[serde(rename = "is_not_null")]
    IsNotNull,
}

impl FilterOp {
    fn sql(self) -> &'static str {
        match self {
            FilterOp::Eq => "=",
            FilterOp::Ne => "!=",
            FilterOp::Lt => "<",
            FilterOp::Le => "<=",
            FilterOp::Gt => ">",
            FilterOp::Ge => ">=",
            FilterOp::In => "IN",
            FilterOp::NotIn => "NOT IN",
            FilterOp::IsNull => "IS NULL",
            FilterOp::IsNotNull => "IS NOT NULL",
        }
    }
}

/// One measure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Measure {
    /// The output column name.
    pub name: String,
    pub agg: Agg,
    /// `TABLE.COLUMN`; absent for `COUNT(*)` and for a measure over `expr`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    /// Scalar SQL aggregated instead of `column`, over the fact table's own columns written
    /// `f.column` (the build query reads the fact table as `f`). Two measures share a cube
    /// column only when `agg`, `expr` and filters are identical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expr: Option<String>,
    /// Measure filters (`AGG(...) FILTER (WHERE ...)`), all of which must hold.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<Filter>,
    /// A `SUM` or `COUNT` of no rows is 0 instead of NULL, as in Malloy.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub empty_as_zero: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Agg {
    #[serde(alias = "SUM")]
    Sum,
    #[serde(alias = "COUNT")]
    Count,
    #[serde(alias = "MIN")]
    Min,
    #[serde(alias = "MAX")]
    Max,
    #[serde(alias = "AVG")]
    Avg,
    #[serde(alias = "COUNT_DISTINCT")]
    CountDistinct,
}

impl Agg {
    fn sql(self) -> &'static str {
        match self {
            Agg::Sum => "SUM",
            Agg::Count => "COUNT",
            Agg::Min => "MIN",
            Agg::Max => "MAX",
            Agg::Avg => "AVG",
            Agg::CountDistinct => "COUNT DISTINCT",
        }
    }

    /// Re-aggregates from partial results of the same aggregate (as in [`crate::rollups`]).
    fn decomposable(self) -> bool {
        crate::rollups::DECOMPOSABLE.contains(&self.sql())
    }
}

/// The cost model. Every field may be overridden; missing fields keep their default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CostModel {
    /// Cost of reading one row.
    pub scan_row: f64,
    /// Cost per input row and per dimension row of one join.
    pub join_row: f64,
    /// Cost of writing one row of a materialized intermediate.
    pub write_row: f64,
    /// Fixed cost of materializing one intermediate.
    pub materialize_fixed: f64,
    /// Rows of a table without a declared row count.
    pub default_rows: f64,
    /// Distinct values of a column without a declared count.
    pub default_distinct: f64,
    /// Fraction of rows a filter keeps when it declares none.
    pub default_selectivity: f64,
}

impl Default for CostModel {
    fn default() -> Self {
        CostModel {
            scan_row: 1.0,
            join_row: 1.0,
            write_row: 1.0,
            materialize_fixed: 0.0,
            default_rows: 1_000_000.0,
            default_distinct: 100.0,
            default_selectivity: 1.0,
        }
    }
}

// ================================================================================ output

/// The plan.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CubePlan {
    /// Always false: the SQL sketches are never run.
    pub executed: bool,
    /// `exhaustive` or `greedy`.
    pub search: &'static str,
    pub cost_model: CostModel,
    /// Every output straight from its fact and dimension tables (without join shortcuts).
    pub naive_cost: f64,
    /// The chosen plan, pinned cubes included.
    pub planned_cost: f64,
    /// The part of `planned_cost` spent building pinned cubes.
    pub pinned_cost: f64,
    /// `naive_cost - planned_cost`.
    pub savings: f64,
    /// Base join cost removed across outputs by admitted join shortcuts (before cube sharing).
    /// Present when join shortcuts or `--contracts` were supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shortcut_savings: Option<f64>,
    /// Distinct shared candidates proposed, before pruning.
    pub candidates_considered: usize,
    /// Pinned cubes and chosen shared cubes, in build order.
    pub intermediates: Vec<PlannedCube>,
    /// Outputs, in request order.
    pub outputs: Vec<PlannedOutput>,
    /// Existing cubes and what reads them.
    pub existing: Vec<ExistingUse>,
    /// Why an output or pinned cube could not be computed from a cube of the plan.
    pub refusals: Vec<RollupRefusal>,
    /// Join shortcuts applied to outputs and pinned cubes (omitted when empty).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shortcuts_applied: Vec<AppliedJoinShortcut>,
    /// Candidate join shortcuts that were refused or excluded (omitted when empty).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shortcuts_skipped: Vec<SkippedJoinShortcut>,
    /// Row and distinct counts that came from statistics (omitted when none did).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stats_applied: Vec<StatsApplied>,
    /// Bytes, slot time and money of the plan against reading every output from its base tables;
    /// present when cost inputs were given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_estimate: Option<PlanCost>,
    /// How much of a semantic model and output spec could be planned, and why the rest could
    /// not; present when the plan came from an output spec (see [`crate::cube_semantic`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic: Option<crate::cube_semantic::SemanticReport>,
    /// For every `count_distinct` measure of an output: the exact distinct-key bridge and the
    /// approximate sketch, each sized (omitted when no output counts distinct values).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub distinct_options: Vec<DistinctCountOption>,
    /// The plan as a delta over the existing cubes: which outputs move to an existing cube
    /// (`reuse`), which existing cubes should gain a measure or grain column (`extend`) and
    /// which outputs need new cubes (`new`). Present when the request or the project names
    /// existing cubes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta: Option<CubeDelta>,
    /// The plan as SQLX: a patch that adds the cubes and moves the consumers that are proved
    /// onto them, with a verdict per consumer, the late joins and the build order. Present
    /// with `--emit-sqlx`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sqlx: Option<CubeSqlx>,
    /// The request that was planned, when it was read from the models of a project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub derived: Option<DerivedRequest>,
}

/// A request read from a project: every model that is one aggregate query is an output.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DerivedRequest {
    /// The request, which `cube-plan` takes as it is.
    pub request: CubePlanRequest,
    /// The other models that build a table, and why each is no output.
    pub not_outputs: Vec<crate::cube_existing::UnreadCube>,
}

impl CubePlan {
    /// The plan of a request with nothing to plan: no outputs, no cost.
    pub fn empty(cost_model: CostModel) -> CubePlan {
        CubePlan {
            executed: false,
            search: "exhaustive",
            cost_model,
            naive_cost: 0.0,
            planned_cost: 0.0,
            pinned_cost: 0.0,
            savings: 0.0,
            shortcut_savings: None,
            candidates_considered: 0,
            intermediates: Vec::new(),
            outputs: Vec::new(),
            existing: Vec::new(),
            refusals: Vec::new(),
            shortcuts_applied: Vec::new(),
            shortcuts_skipped: Vec::new(),
            stats_applied: Vec::new(),
            cost_estimate: None,
            semantic: None,
            distinct_options: Vec::new(),
            delta: None,
            sqlx: None,
            derived: None,
        }
    }
}

/// One join shortcut applied to a cube specification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AppliedJoinShortcut {
    /// Cube id whose dimension join was eliminated.
    pub cube: String,
    /// Eliminated dimension table name.
    pub dim: String,
    /// Contract/evidence label when present.
    pub contract_id: Option<String>,
    /// Stable fact identifier of the `ColumnAgreement` fact.
    pub fact_id: String,
    /// Mapping of rewritten `dim_col -> fact_col` pairs.
    pub columns: BTreeMap<String, String>,
    /// Assumptions and premise IDs relied on (structure only, never literal values).
    pub assumptions: Vec<String>,
}

/// One candidate join shortcut that could not be applied, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkippedJoinShortcut {
    /// Cube id when evaluated against a specific cube join; `None` when rejected before planning.
    pub cube: Option<String>,
    /// Dimension table name.
    pub dim: String,
    /// Contract/evidence label when present.
    pub contract_id: Option<String>,
    /// Stable fact identifier when present.
    pub fact_id: Option<String>,
    /// Why the join shortcut was not applied.
    pub reason: String,
}

/// A cube to materialize.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlannedCube {
    /// `shared` or `pinned`.
    pub kind: &'static str,
    #[serde(flatten)]
    pub spec: CubeSpec,
    pub estimated_rows: f64,
    /// `base` or the id of the cube it is rolled up from.
    pub source: String,
    pub late_joins: Vec<String>,
    /// Build cost, writing included.
    pub cost: f64,
    pub sql: String,
    /// Outputs and cubes computed from it.
    pub serves: Vec<String>,
}

/// How one output is computed.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlannedOutput {
    pub id: String,
    /// `base` or the id of the cube (shared, pinned, existing or another output) it rolls up.
    pub source: String,
    pub late_joins: Vec<String>,
    pub estimated_rows: f64,
    pub cost: f64,
    pub naive_cost: f64,
    pub sql: String,
    /// Outputs and cubes computed from this output.
    pub serves: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExistingUse {
    pub id: String,
    pub serves: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RollupRefusal {
    pub target: String,
    pub source: String,
    pub reason: String,
    /// A typed reason for distinct counts: `distinct_key_not_in_grain` or
    /// `distinct_condition_not_in_grain`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<&'static str>,
}

/// A proven roll-up of a target from a source cube.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RollupProof {
    /// Dimensions joined back onto the source.
    pub late_joins: Vec<String>,
    /// The derivation, the source read as `source_table AS a`.
    pub sql: String,
}

/// An unusable request. The message names fields by position, never by value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CubePlanError(pub String);

impl fmt::Display for CubePlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CubePlanError {}

// ================================================================================ public API

/// Plan the request (applying any shortcuts present in `request.shortcuts`).
pub fn plan_cubes(request: &CubePlanRequest) -> Result<CubePlan, CubePlanError> {
    plan_cubes_with_shortcuts(request, &[])
}

/// Plan the request with additional admitted [`JoinShortcut`] entries (combined with
/// `request.shortcuts`).
pub fn plan_cubes_with_shortcuts(
    request: &CubePlanRequest,
    shortcuts: &[JoinShortcut],
) -> Result<CubePlan, CubePlanError> {
    plan_impl(request, shortcuts, None)
}

/// Plan the request against existing cubes read from a project (see [`crate::cube_existing`])
/// as well as the request's own `existing` cubes, and report the plan as a delta
/// ([`CubePlan::delta`]): the outputs an existing cube answers (an output with a proven roll-up
/// from an existing cube reads it, whatever the cost model says), the cubes that should gain
/// a measure or grain column, and the outputs that need new cubes. A project cube whose id or
/// table the request already uses is left out and listed as unread. `unread` are the selected
/// models that could not be read as cubes. The delta is present when there are existing cubes
/// or unread models, or when `always_delta` says the caller asked for existing cubes (then an
/// empty baseline makes every output new).
pub fn plan_cubes_against(
    request: &CubePlanRequest,
    cubes: &[ExistingCube],
    unread: &[UnreadCube],
    shortcuts: &[JoinShortcut],
    always_delta: bool,
) -> Result<CubePlan, CubePlanError> {
    let mut merged = request.clone();
    let mut all: Vec<ExistingCube> = request
        .existing
        .iter()
        .map(ExistingCube::declared)
        .collect();
    let mut unread = unread.to_vec();
    let mut used_ids: BTreeSet<&str> = BTreeSet::new();
    let mut used_tables: BTreeSet<&str> = BTreeSet::new();
    for spec in request
        .outputs
        .iter()
        .chain(&request.pinned)
        .chain(&request.existing)
    {
        used_ids.insert(spec.id.as_str());
        used_tables.insert(spec.table.as_deref().unwrap_or(&spec.id));
    }
    for cube in cubes {
        let table = cube.spec.table.as_deref().unwrap_or(&cube.spec.id);
        if used_ids.contains(cube.spec.id.as_str()) || used_tables.contains(table) {
            unread.push(UnreadCube {
                model: cube.spec.id.clone(),
                code: "name_collision",
                detail: "the request already has a cube with this id or table".into(),
            });
            continue;
        }
        used_ids.insert(cube.spec.id.as_str());
        used_tables.insert(table);
        merged.existing.push(cube.spec.clone());
        all.push(cube.clone());
    }
    unread.sort_by(|a, b| a.model.cmp(&b.model).then(a.code.cmp(b.code)));
    plan_impl(&merged, shortcuts, Some((all, unread, always_delta)))
}

fn plan_impl(
    request: &CubePlanRequest,
    shortcuts: &[JoinShortcut],
    against: Option<(Vec<ExistingCube>, Vec<UnreadCube>, bool)>,
) -> Result<CubePlan, CubePlanError> {
    validate(request)?;
    for (i, sc) in shortcuts.iter().enumerate() {
        validate_shortcut(sc, &format!("shortcuts[{i}]"))?;
    }
    let mut combined: Vec<JoinShortcut> =
        Vec::with_capacity(request.shortcuts.len() + shortcuts.len());
    combined.extend(request.shortcuts.iter().cloned());
    combined.extend(shortcuts.iter().cloned());
    let has_shortcuts = !combined.is_empty();
    let options = distinct_options(request);
    let mut planner = Planner::new(&request.tables, &request.cost, combined, has_shortcuts);
    let mut forced = Vec::new();
    let mut outputs = Vec::new();
    for spec in &request.outputs {
        let ni = planner.add_spec(spec, Kind::Output);
        outputs.push(ni);
        forced.push(ni);
    }
    for spec in &request.pinned {
        forced.push(planner.add_spec(spec, Kind::Pinned));
    }
    let mut existing = Vec::new();
    for spec in &request.existing {
        existing.push(planner.add_spec(spec, Kind::Existing));
    }
    if let Some((cubes, unread, always)) = against {
        if always || !cubes.is_empty() || !unread.is_empty() {
            planner.prefer_existing = true;
            planner.plan_delta(&outputs, &existing, cubes, unread);
        }
    }
    let considered = planner.propose(&forced);
    let mut plan = planner.solve(considered);
    plan.distinct_options = options;
    Ok(plan)
}

/// Can `target` be computed from the materialized cube `source`? The proof carries the SQL
/// sketch; the error is the reason.
pub fn check_rollup(
    target: &CubeSpec,
    source: &CubeSpec,
    tables: &[TableDecl],
) -> Result<RollupProof, String> {
    let cost = CostModel::default();
    for (i, spec) in [target, source].into_iter().enumerate() {
        validate_spec(spec, &format!("specs[{i}]"))?;
    }
    let mut planner = Planner::new(tables, &cost, Vec::new(), false);
    let t = planner.add_spec(target, Kind::Output);
    let s = planner.add_spec(source, Kind::Existing);
    let d = planner.derive(t, s)?;
    Ok(RollupProof {
        sql: planner.derived_sql(t, s, &d),
        late_joins: d.late.into_iter().collect(),
    })
}

// ================================================================================ cost estimates

/// What statistics filled in for one table of a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StatsApplied {
    pub table: String,
    /// The row count came from statistics.
    pub rows: bool,
    /// Columns whose distinct count came from a key profile.
    pub distinct: Vec<String>,
}

/// Bytes, slot time and money of a plan: all outputs from the base tables (`naive`) against the
/// chosen plan, which also builds and reads the shared cubes.
///
/// Bytes count reads of base tables from statistics (upper bounds; partition filters of a cube
/// prune when partition-level statistics were given). A cube read is its rows times the average
/// row bytes of its fact table, an `estimate`: the cube is narrower than the fact table, so this
/// overstates. The bytes written to materialize cubes are not counted, as they are not scanned.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlanCost {
    pub naive: CostEstimate,
    pub planned: CostEstimate,
    /// `naive` bytes minus `planned` bytes (0 when the plan reads more).
    pub bytes_saved: Field<u64>,
}

/// Fill undeclared row counts and distinct counts from `ctx`'s statistics: a declared figure is
/// never overwritten. Returns the request to plan and what was filled in.
pub fn apply_stats(
    request: &CubePlanRequest,
    ctx: &CostContext,
) -> (CubePlanRequest, Vec<StatsApplied>) {
    let mut out = request.clone();
    let mut names = BTreeSet::new();
    for spec in request
        .outputs
        .iter()
        .chain(&request.pinned)
        .chain(&request.existing)
    {
        names.insert(spec.fact.clone());
        names.extend(spec.joins.iter().map(|j| j.dim.clone()));
    }
    let mut applied = Vec::new();
    for name in names {
        let Some(stats) = ctx.stats.get(&name) else {
            continue;
        };
        let position = out.tables.iter().position(|t| t.name == name);
        let mut decl = position.map_or_else(
            || TableDecl {
                name: name.clone(),
                rows: None,
                key: Vec::new(),
                distinct: BTreeMap::new(),
            },
            |i| out.tables[i].clone(),
        );
        let mut note = StatsApplied {
            table: name.clone(),
            rows: false,
            distinct: Vec::new(),
        };
        if let (None, Some(rows)) = (decl.rows, stats.rows) {
            decl.rows = Some(rows as f64);
            note.rows = true;
        }
        for (column, count) in &stats.distinct {
            let declared = decl.distinct.keys().any(|k| k.eq_ignore_ascii_case(column));
            if !declared && *count >= 1 {
                decl.distinct.insert(column.clone(), *count as f64);
                note.distinct.push(column.clone());
            }
        }
        if !note.rows && note.distinct.is_empty() {
            continue;
        }
        match position {
            Some(i) => out.tables[i] = decl,
            None => out.tables.push(decl),
        }
        applied.push(note);
    }
    (out, applied)
}

/// The reads of `spec` from its base tables: the fact table (pruned by literal date filters on
/// its columns) and each joined dimension.
fn spec_reads(spec: &CubeSpec) -> Vec<QueryRead> {
    let mut bounds: BTreeMap<String, DayRange> = BTreeMap::new();
    for filter in &spec.filters {
        let Some((table, column)) = split_col_in(
            &filter.column,
            &spec.fact,
            spec.joins.iter().map(|j| j.dim.as_str()),
        ) else {
            continue;
        };
        if table != spec.fact {
            continue;
        }
        let values: Vec<String> = match &filter.value {
            Value::Array(items) => items
                .iter()
                .map(|v| v.as_str().unwrap_or_default().to_string())
                .collect(),
            Value::String(s) => vec![s.clone()],
            _ => continue,
        };
        if let Some(range) = day_range(filter.op.sql(), &values) {
            let entry = bounds.entry(column.to_lowercase()).or_default();
            *entry = entry.intersect(range);
        }
    }
    let mut reads = vec![QueryRead {
        table: spec.fact.clone(),
        bounds,
    }];
    reads.extend(spec.joins.iter().map(|j| QueryRead {
        table: j.dim.clone(),
        bounds: BTreeMap::new(),
    }));
    reads
}

/// The cost of a plan; see [`PlanCost`].
pub fn estimate_plan_cost(
    request: &CubePlanRequest,
    plan: &CubePlan,
    ctx: &CostContext,
) -> PlanCost {
    let base_bytes = |reads: &[QueryRead]| ctx.estimate_reads(reads).bytes;
    let mut specs: BTreeMap<&str, &CubeSpec> = BTreeMap::new();
    for spec in request
        .outputs
        .iter()
        .chain(&request.pinned)
        .chain(&request.existing)
    {
        specs.insert(spec.id.as_str(), spec);
    }
    for cube in &plan.intermediates {
        specs.insert(cube.spec.id.as_str(), &cube.spec);
    }
    let mut rows: BTreeMap<&str, f64> = BTreeMap::new();
    for cube in &plan.intermediates {
        rows.insert(cube.spec.id.as_str(), cube.estimated_rows);
    }
    for output in &plan.outputs {
        rows.insert(output.id.as_str(), output.estimated_rows);
    }
    for spec in &request.existing {
        if let Some(r) = spec.rows {
            rows.insert(spec.id.as_str(), r);
        }
    }
    // The bytes of reading the cube `id`: its statistics when it has them (an existing table),
    // else its rows times the average row bytes of its fact table.
    let cube_bytes = |id: &str| -> Field<u64> {
        let Some(spec) = specs.get(id) else {
            return Field::missing(format!("the cube {id}"));
        };
        let table = spec.table.as_deref().unwrap_or(&spec.id);
        if let Some(bytes) = ctx.stats.get(table).and_then(|s| s.bytes) {
            return Field::Value {
                value: bytes,
                source: Source::Stats,
                basis: format!("bytes of {table} from statistics"),
            };
        }
        let (Some(rows), Some(avg)) = (rows.get(id), ctx.avg_row_bytes(&spec.fact)) else {
            return Field::missing(format!(
                "rows and bytes of {} (statistics) to size the cube {id}",
                spec.fact
            ));
        };
        Field::Value {
            value: (rows * avg).round() as u64,
            source: Source::Estimate,
            basis: format!(
                "rows of {id} x average row bytes of {}: an upper bound, the cube is narrower",
                spec.fact
            ),
        }
    };
    let naive: Vec<Field<u64>> = request
        .outputs
        .iter()
        .map(|spec| base_bytes(&spec_reads(spec)))
        .collect();
    let mut planned: Vec<Field<u64>> = Vec::new();
    let mut item = |id: &str, source: &str, late_joins: &[String]| {
        let Some(spec) = specs.get(id) else {
            return;
        };
        if source == "base" {
            planned.push(base_bytes(&spec_reads(spec)));
        } else {
            planned.push(cube_bytes(source));
            for dim in late_joins {
                let read = QueryRead {
                    table: dim.clone(),
                    bounds: BTreeMap::new(),
                };
                planned.push(base_bytes(&[read]));
            }
        }
    };
    for cube in &plan.intermediates {
        item(&cube.spec.id, &cube.source, &cube.late_joins);
    }
    for output in &plan.outputs {
        item(&output.id, &output.source, &output.late_joins);
    }
    let naive = sum_bytes(&naive, "every output read from its base tables");
    let planned = sum_bytes(
        &planned,
        "reads of base tables and of the shared cubes the plan builds",
    );
    let bytes_saved = match (&naive, &planned) {
        (
            Field::Value {
                value: n,
                source: a,
                ..
            },
            Field::Value {
                value: p,
                source: b,
                ..
            },
        ) => Field::Value {
            value: n.saturating_sub(*p),
            source: if a == b { *a } else { Source::Estimate },
            basis: "naive bytes minus planned bytes".into(),
        },
        _ => Field::missing(
            [naive.missing_input(), planned.missing_input()]
                .into_iter()
                .flatten()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
                .join("; "),
        ),
    };
    PlanCost {
        naive: ctx.priced(naive, Vec::new()),
        planned: ctx.priced(planned, Vec::new()),
        bytes_saved,
    }
}

// ================================================================================ validation

fn err(message: impl Into<String>) -> CubePlanError {
    CubePlanError(message.into())
}

fn validate(request: &CubePlanRequest) -> Result<(), CubePlanError> {
    if request.request != CUBE_PLAN_REQUEST {
        return Err(err(format!("request: expected {CUBE_PLAN_REQUEST}")));
    }
    if request.outputs.is_empty() {
        return Err(err("outputs: at least one output is required"));
    }
    let total = request.outputs.len() + request.pinned.len() + request.existing.len();
    if total > MAX_CUBE_SPECS {
        return Err(err(format!(
            "at most {MAX_CUBE_SPECS} outputs, pinned and existing cubes are accepted"
        )));
    }
    if let Some(p) = request.sketch_precision {
        let (lo, hi) = SKETCH_PRECISION_RANGE;
        if !(lo..=hi).contains(&p) {
            return Err(err(format!(
                "sketch_precision: expected an integer from {lo} to {hi}"
            )));
        }
    }
    let c = &request.cost;
    let fields = [
        ("scan_row", c.scan_row),
        ("join_row", c.join_row),
        ("write_row", c.write_row),
        ("materialize_fixed", c.materialize_fixed),
        ("default_rows", c.default_rows),
    ];
    for (name, v) in fields {
        if !v.is_finite() || v < 0.0 {
            return Err(err(format!("cost.{name}: expected a finite number >= 0")));
        }
    }
    if !c.default_distinct.is_finite() || c.default_distinct < 1.0 {
        return Err(err("cost.default_distinct: expected a finite number >= 1"));
    }
    if !(c.default_selectivity > 0.0 && c.default_selectivity <= 1.0) {
        return Err(err("cost.default_selectivity: expected a number in (0, 1]"));
    }
    let mut names = BTreeSet::new();
    for (i, t) in request.tables.iter().enumerate() {
        if t.name.is_empty() || !names.insert(t.name.as_str()) {
            return Err(err(format!("tables[{i}].name: empty or repeated")));
        }
        if t.rows.is_some_and(|r| !r.is_finite() || r < 0.0) {
            return Err(err(format!(
                "tables[{i}].rows: expected a finite number >= 0"
            )));
        }
        if t.distinct.values().any(|d| !d.is_finite() || *d < 1.0) {
            return Err(err(format!(
                "tables[{i}].distinct: expected finite numbers >= 1"
            )));
        }
    }
    let mut ids = BTreeSet::new();
    let mut tables = BTreeSet::new();
    for (section, specs) in [
        ("outputs", &request.outputs),
        ("pinned", &request.pinned),
        ("existing", &request.existing),
    ] {
        for (i, spec) in specs.iter().enumerate() {
            let at = format!("{section}[{i}]");
            validate_spec(spec, &at).map_err(CubePlanError)?;
            if section != "existing" && !spec.columns.is_empty() {
                return Err(err(format!(
                    "{at}.columns: only an existing cube names physical columns"
                )));
            }
            if spec
                .columns
                .iter()
                .any(|(planner, physical)| planner.is_empty() || physical.is_empty())
            {
                return Err(err(format!("{at}.columns: expected non-empty names")));
            }
            if !ids.insert(spec.id.as_str()) {
                return Err(err(format!("{at}.id: repeated")));
            }
            let table = spec.table.as_deref().unwrap_or(&spec.id);
            if !tables.insert(table) {
                return Err(err(format!("{at}.table: repeated")));
            }
        }
    }
    for (i, sc) in request.shortcuts.iter().enumerate() {
        validate_shortcut(sc, &format!("shortcuts[{i}]"))?;
    }
    Ok(())
}

fn validate_shortcut(sc: &JoinShortcut, at: &str) -> Result<(), CubePlanError> {
    if sc.fact_id.is_empty() {
        return Err(err(format!("{at}.fact_id: empty")));
    }
    let src = norm_ident(&sc.source_table);
    let dim = norm_ident(&sc.dim_table);
    if src.is_empty() {
        return Err(err(format!("{at}.source_table: empty")));
    }
    if dim.is_empty() || dim == src {
        return Err(err(format!(
            "{at}.dim_table: empty or equal to source_table"
        )));
    }
    if sc.on.is_empty()
        || sc
            .on
            .iter()
            .any(|k| norm_ident(&k.fact).is_empty() || norm_ident(&k.dim).is_empty())
    {
        return Err(err(format!("{at}.on: expected non-empty column pairs")));
    }
    if sc
        .column_map
        .iter()
        .any(|(d, f)| norm_ident(d).is_empty() || strip_backticks(f).is_empty())
    {
        return Err(err(format!(
            "{at}.column_map: expected non-empty column names"
        )));
    }
    Ok(())
}

fn split_col(col: &str) -> Option<(&str, &str)> {
    let (t, c) = col.rsplit_once('.')?;
    (!t.is_empty() && !c.is_empty()).then_some((t, c))
}

/// Split `TABLE.COLUMN` (including nested BigQuery `TABLE.struct.field` paths) against a known
/// `fact` table and set of dimension names. Falls back to `split_col` when no prefix matches.
fn split_col_in<'a>(
    col: &'a str,
    fact: &'a str,
    dims: impl IntoIterator<Item = &'a str>,
) -> Option<(&'a str, &'a str)> {
    let mut best: Option<(&'a str, &'a str)> = None;
    let try_prefix = |table: &'a str, best: &mut Option<(&'a str, &'a str)>| {
        if let Some(rest) = col.strip_prefix(table).and_then(|s| s.strip_prefix('.')) {
            if !rest.is_empty() && best.is_none_or(|(b, _)| table.len() > b.len()) {
                *best = Some((table, rest));
            }
        }
    };
    try_prefix(fact, &mut best);
    for dim in dims {
        try_prefix(dim, &mut best);
    }
    best.or_else(|| split_col(col))
}

/// Format a column name or nested `struct.field` path for SQL, quoting each segment only when
/// needed so `billing.address.city` emits `billing.address.city` instead of `` `billing.address.city` ``.
fn col_expr(s: &str) -> String {
    if s.contains('.') && !s.starts_with('`') {
        s.split('.').map(ident).collect::<Vec<_>>().join(".")
    } else {
        ident(s)
    }
}

fn validate_spec(spec: &CubeSpec, at: &str) -> Result<(), String> {
    if spec.id.is_empty() {
        return Err(format!("{at}.id: empty"));
    }
    if spec.fact.is_empty() {
        return Err(format!("{at}.fact: empty"));
    }
    if spec.rows.is_some_and(|r| !r.is_finite() || r < 0.0) {
        return Err(format!("{at}.rows: expected a finite number >= 0"));
    }
    let mut dims = BTreeSet::new();
    for (j, join) in spec.joins.iter().enumerate() {
        if join.dim.is_empty() || join.dim == spec.fact || !dims.insert(join.dim.as_str()) {
            return Err(format!(
                "{at}.joins[{j}].dim: empty, the fact table, or joined twice"
            ));
        }
        if join.on.is_empty()
            || join
                .on
                .iter()
                .any(|k| k.fact.is_empty() || k.dim.is_empty())
        {
            return Err(format!(
                "{at}.joins[{j}].on: expected non-empty column pairs"
            ));
        }
    }
    let known = |col: &str| match split_col_in(col, &spec.fact, dims.iter().copied()) {
        Some((t, _)) => t == spec.fact || dims.contains(t),
        None => false,
    };
    let bad_col = |field: String| {
        format!("{field}: expected TABLE.COLUMN of the fact table or a joined dimension")
    };
    let mut seen = BTreeSet::new();
    for (g, col) in spec.group_by.iter().enumerate() {
        if !known(col) {
            return Err(bad_col(format!("{at}.group_by[{g}]")));
        }
        if !seen.insert(col) {
            return Err(format!("{at}.group_by[{g}]: repeated"));
        }
    }
    let check_filters = |filters: &[Filter], field: String| -> Result<(), String> {
        for (f, filter) in filters.iter().enumerate() {
            let here = format!("{field}[{f}]");
            if !known(&filter.column) {
                return Err(bad_col(format!("{here}.column")));
            }
            validate_filter(filter).map_err(|m| format!("{here}: {m}"))?;
        }
        Ok(())
    };
    check_filters(&spec.filters, format!("{at}.filters"))?;
    if spec.measures.is_empty() {
        return Err(format!("{at}.measures: at least one measure is required"));
    }
    let mut measure_names = BTreeSet::new();
    for (m, measure) in spec.measures.iter().enumerate() {
        let here = format!("{at}.measures[{m}]");
        if measure.name.is_empty() || !measure_names.insert(measure.name.as_str()) {
            return Err(format!("{here}.name: empty or repeated"));
        }
        match (&measure.column, &measure.expr) {
            (Some(_), Some(_)) => {
                return Err(format!("{here}.expr: give `column` or `expr`, not both"))
            }
            (Some(col), None) if !known(col) => return Err(bad_col(format!("{here}.column"))),
            (None, Some(expr)) if !scalar_over_fact(expr) => {
                return Err(format!(
                    "{here}.expr: expected read-only scalar SQL over the fact table's columns, written f.column"
                ))
            }
            (None, None) if measure.agg != Agg::Count => {
                return Err(format!("{here}.column: required except for COUNT(*)"))
            }
            _ => {}
        }
        check_filters(&measure.filters, format!("{here}.filters"))?;
    }
    Ok(())
}

/// Whether `expr` is one read-only scalar expression whose every column is written `f.column`.
/// Anything else could read a joined dimension, which the roll-up proof does not see.
pub(crate) fn scalar_over_fact(expr: &str) -> bool {
    // words that stand alone in date functions
    const PARTS: [&str; 16] = [
        "microsecond",
        "millisecond",
        "second",
        "minute",
        "hour",
        "day",
        "dayofweek",
        "dayofyear",
        "week",
        "isoweek",
        "month",
        "quarter",
        "year",
        "isoyear",
        "date",
        "time",
    ];
    struct Columns(bool);
    impl Visitor for Columns {
        fn visit_expr(&mut self, e: &Expr) {
            match e {
                Expr::Identifier(i) => {
                    self.0 &= PARTS.iter().any(|p| i.value.eq_ignore_ascii_case(p))
                }
                Expr::CompoundIdentifier(parts) => {
                    self.0 &= parts.first().is_some_and(|p| p.value == "f")
                }
                _ => {}
            }
        }
    }
    if !crate::cube_semantic::validate_readonly_expr(expr) {
        return false;
    }
    let Ok(statements) = parse_statements_strict(&format!("SELECT (\n{expr}\n)")) else {
        return false;
    };
    let mut columns = Columns(true);
    for statement in &statements {
        walk_statement(statement, &mut columns);
    }
    columns.0
}

fn scalar(v: &Value) -> bool {
    matches!(v, Value::String(_) | Value::Number(_) | Value::Bool(_))
}

fn validate_filter(filter: &Filter) -> Result<(), &'static str> {
    if filter.selectivity.is_some_and(|s| !(s > 0.0 && s <= 1.0)) {
        return Err("selectivity: expected a number in (0, 1]");
    }
    let ok = match filter.op {
        FilterOp::IsNull | FilterOp::IsNotNull => filter.value.is_null(),
        FilterOp::In | FilterOp::NotIn => {
            matches!(&filter.value, Value::Array(a) if !a.is_empty() && a.iter().all(scalar))
        }
        _ => scalar(&filter.value),
    };
    if ok {
        Ok(())
    } else {
        Err("value: expected a scalar, a non-empty array of scalars for in/not_in, or nothing for null tests")
    }
}

// ================================================================================ model

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Pinned,
    Candidate,
    Output,
    Existing,
}

/// A measure definition, filters by key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Def {
    agg: Agg,
    column: Option<String>,
    expr: Option<String>,
    filters: BTreeSet<String>,
    empty_as_zero: bool,
}

impl Def {
    /// What a cube stores for this measure: no zero for a group without a value, so the column
    /// serves both kinds of reader.
    fn stored(&self, agg: Agg, filters: BTreeSet<String>) -> Def {
        Def {
            agg,
            column: self.column.clone(),
            expr: self.expr.clone(),
            filters,
            empty_as_zero: false,
        }
    }

    /// The planner's name for a cube column holding this measure, before its filter suffix.
    fn base_name(&self) -> String {
        let agg = self.agg.sql().to_lowercase();
        match (&self.column, &self.expr) {
            (Some(c), _) => format!("{agg}_{}", cube_col(c)),
            (None, Some(e)) => format!("{agg}_expr_{}", short_hash([e.as_str()])),
            (None, None) => format!("{agg}_rows"),
        }
    }

    /// What the measure aggregates, for messages.
    fn what(&self) -> &str {
        self.column
            .as_deref()
            .or(self.expr.as_deref())
            .unwrap_or("*")
    }
}

fn short_hash<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    let digest = hasher.finalize();
    digest.iter().take(4).map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug, Clone)]
struct Node {
    id: String,
    table: String,
    kind: Kind,
    fact: String,
    joins: BTreeMap<String, JoinSpec>,
    grain: BTreeSet<String>,
    filters: BTreeSet<String>,
    measures: Vec<(String, Def)>,
    rows: f64,
    unshortcutted_base: f64,
    /// Physical column names of an existing cube, by planner name.
    columns: BTreeMap<String, String>,
    /// Columns an extension would add (planner names), read under that name.
    added: BTreeSet<String>,
    /// An existing cube as it would be after an extension: nothing of it is materialized yet.
    hypothetical: bool,
}

impl Node {
    fn shape_key(&self) -> String {
        let defs: BTreeSet<Def> = self
            .measures
            .iter()
            .map(|(_, d)| d.stored(d.agg, d.filters.clone()))
            .collect();
        format!(
            "{}|{:?}|{:?}|{:?}|{:?}",
            self.fact, self.joins, self.grain, self.filters, defs
        )
    }
}

/// A proven derivation of one node from another.
#[derive(Debug, Clone)]
struct Derivation {
    late: BTreeSet<String>,
    group: Vec<(String, String)>,
    measures: Vec<(String, String)>,
    filters: Vec<String>,
}

fn filter_key(f: &Filter) -> String {
    let value = match &f.value {
        Value::Array(items) => {
            let mut v: Vec<String> = items.iter().map(Value::to_string).collect();
            v.sort();
            v.dedup();
            v.join(",")
        }
        v => v.to_string(),
    };
    format!("{}\u{1}{:?}\u{1}{}", f.column, f.op, value)
}

fn literal(v: &Value) -> String {
    match v {
        Value::String(s) => kumosql_sql::quote_string_literal(s),
        Value::Bool(true) => "TRUE".into(),
        Value::Bool(false) => "FALSE".into(),
        Value::Null => "NULL".into(),
        other => other.to_string(),
    }
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

/// The column name of `TABLE.COLUMN` inside a cube.
pub(crate) fn cube_col(col: &str) -> String {
    match split_col(col) {
        Some((t, c)) => format!("{}__{}", sanitize(t), sanitize(c)),
        None => sanitize(col),
    }
}

fn dim_alias(dim: &str) -> String {
    format!("d_{}", sanitize(dim))
}

/// The join is on the dimension's declared key, so each fact row finds at most one row.
fn unique_join(join: &JoinSpec, tables: &BTreeMap<String, TableDecl>) -> bool {
    let Some(decl) = tables.get(&join.dim) else {
        return false;
    };
    let on: BTreeSet<&str> = join.on.iter().map(|k| k.dim.as_str()).collect();
    let key: BTreeSet<&str> = decl.key.iter().map(String::as_str).collect();
    !key.is_empty() && on == key
}

/// The join keeps every fact row exactly once.
fn preserving(join: &JoinSpec, tables: &BTreeMap<String, TableDecl>) -> bool {
    unique_join(join, tables) && (join.kind == JoinKind::Left || join.every_row_matches)
}

/// A name without its backticks.
pub fn strip_backticks(s: &str) -> String {
    s.replace('`', "")
}

/// A name as cube plans compare names: no backticks, lower-case.
pub fn norm_ident(s: &str) -> String {
    strip_backticks(s).to_lowercase()
}

/// Normalize `(fact, dim)` join-key pairs (backticks stripped, lowercased, sorted, deduped).
/// Returns `None` if either side reuses a key column across distinct pairs.
fn normalized_key_pairs(keys: &[JoinKey]) -> Option<Vec<(String, String)>> {
    let pairs = key_pairs(keys);
    let fact_cols: BTreeSet<&str> = pairs.iter().map(|(f, _)| f.as_str()).collect();
    let dim_cols: BTreeSet<&str> = pairs.iter().map(|(_, d)| d.as_str()).collect();
    let distinct = fact_cols.len() == pairs.len() && dim_cols.len() == pairs.len();
    distinct.then_some(pairs)
}

/// The `(fact, dim)` pairs of join keys as [`norm_ident`] writes them, sorted, each once.
pub fn key_pairs(keys: &[JoinKey]) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = keys
        .iter()
        .map(|k| (norm_ident(&k.fact), norm_ident(&k.dim)))
        .collect();
    pairs.sort();
    pairs.dedup();
    pairs
}

/// True when `join.dim` declares a non-empty `key` covered by `join.on`'s dimension columns
/// (case-insensitive, backticks stripped).
fn declared_key_covers(join: &JoinSpec, tables: &BTreeMap<String, TableDecl>) -> bool {
    let target = norm_ident(&join.dim);
    let Some(decl) = tables.values().find(|t| norm_ident(&t.name) == target) else {
        return false;
    };
    if decl.key.is_empty() {
        return false;
    }
    let on_dim: BTreeSet<String> = join.on.iter().map(|k| norm_ident(&k.dim)).collect();
    decl.key.iter().all(|k| on_dim.contains(&norm_ident(k)))
}

fn cube_filters_not_null(filters: &[Filter], fact: &str, key_col: &str) -> bool {
    let fact_norm = norm_ident(fact);
    let key_norm = norm_ident(key_col);
    filters.iter().any(|f| {
        f.op == FilterOp::IsNotNull
            && split_col(&f.column)
                .is_some_and(|(t, c)| norm_ident(t) == fact_norm && norm_ident(c) == key_norm)
    })
}

fn push_unique_str(out: &mut Vec<String>, line: String) {
    if !out.contains(&line) {
        out.push(line);
    }
}

struct MatchedShortcut {
    contract_id: Option<String>,
    fact_id: String,
    /// `norm_dim_col -> fact_col` (backticks stripped) for all rewritten references.
    col_map: BTreeMap<String, String>,
    /// Subset of `col_map` actually referenced by the cube (for reporting).
    used_columns: BTreeMap<String, String>,
    assumptions: Vec<String>,
}

struct Planner {
    tables: BTreeMap<String, TableDecl>,
    cost: CostModel,
    filters: BTreeMap<String, Filter>,
    nodes: Vec<Node>,
    shortcuts: Vec<JoinShortcut>,
    has_shortcuts: bool,
    distinct_hints: BTreeMap<(String, String), f64>,
    shortcuts_applied: Vec<AppliedJoinShortcut>,
    shortcuts_skipped: Vec<SkippedJoinShortcut>,
    /// Delta mode: an output with a proven roll-up from an existing cube reads it, whatever the
    /// cost model says.
    prefer_existing: bool,
    delta: Option<delta::DeltaDraft>,
}

#[derive(Debug, Clone, Copy)]
struct Choice {
    source: Option<usize>,
    cost: f64,
}

impl Planner {
    fn new(
        tables: &[TableDecl],
        cost: &CostModel,
        mut shortcuts: Vec<JoinShortcut>,
        has_shortcuts: bool,
    ) -> Self {
        shortcuts.sort_by(|a, b| {
            a.fact_id
                .cmp(&b.fact_id)
                .then(a.contract_id.cmp(&b.contract_id))
        });
        Planner {
            tables: tables.iter().map(|t| (t.name.clone(), t.clone())).collect(),
            cost: cost.clone(),
            filters: BTreeMap::new(),
            nodes: Vec::new(),
            shortcuts,
            has_shortcuts,
            distinct_hints: BTreeMap::new(),
            shortcuts_applied: Vec::new(),
            shortcuts_skipped: Vec::new(),
            prefer_existing: false,
            delta: None,
        }
    }

    fn intern(&mut self, f: &Filter) -> String {
        let key = filter_key(f);
        self.filters.entry(key.clone()).or_insert_with(|| f.clone());
        key
    }

    fn spec_base_cost(&self, spec: &CubeSpec) -> f64 {
        let rows = self.table_rows(&spec.fact);
        let mut cost = rows * self.cost.scan_row;
        let mut dims = BTreeSet::new();
        for join in &spec.joins {
            if dims.insert(join.dim.as_str()) {
                cost += self.cost.join_row * (rows + self.table_rows(&join.dim));
            }
        }
        cost
    }

    fn match_shortcut(
        &self,
        spec: &CubeSpec,
        join: &JoinSpec,
        sc: &JoinShortcut,
        used_dim_cols: &BTreeSet<String>,
    ) -> Result<MatchedShortcut, String> {
        if !sc.authorized {
            return Err("exploratory policy does not authorize join shortcuts".to_owned());
        }
        if sc.scoped {
            return Err(
                "scoped column_agreement contracts are not supported in cube-plan".to_owned(),
            );
        }
        let Some(join_keys) = normalized_key_pairs(&join.on) else {
            return Err("join ON clause reuses a key column on one side".to_owned());
        };
        let Some(sc_keys) = normalized_key_pairs(&sc.on) else {
            return Err("column_agreement contract reuses a key column on one side".to_owned());
        };
        if join_keys != sc_keys {
            return Err("join keys do not match column_agreement contract".to_owned());
        }
        // `CubeSpec` joins always use SQL `=` matching, and `NullSafe` agreements imply `Sql`.
        let join_key_map: BTreeMap<String, String> = join
            .on
            .iter()
            .map(|k| (norm_ident(&k.dim), strip_backticks(&k.fact)))
            .collect();
        let value_map: BTreeMap<String, String> = sc
            .column_map
            .iter()
            .map(|(d, f)| (norm_ident(d), strip_backticks(f)))
            .collect();

        let mut col_map = join_key_map.clone();
        let mut used_columns = BTreeMap::new();
        let mut used_any_value_col = false;
        for col in used_dim_cols {
            if let Some(fact_col) = value_map.get(col) {
                col_map.insert(col.clone(), fact_col.clone());
                used_columns.insert(col.clone(), fact_col.clone());
                used_any_value_col = true;
            } else if let Some(fact_col) = join_key_map.get(col) {
                used_columns.insert(col.clone(), fact_col.clone());
            } else {
                return Err(format!(
                    "referenced column `{}.{col}` is not covered by the column_agreement contract",
                    join.dim
                ));
            }
        }
        if !used_any_value_col {
            return Err(
                "join does not reference any value column covered by the column_agreement contract"
                    .to_owned(),
            );
        }

        let mut assumptions = sc.assumptions.clone();
        if let Some(uid) = &sc.unique_fact_id {
            let mode = match sc.unique_null_safe {
                Some(true) => "null_safe",
                _ => "sql",
            };
            push_unique_str(
                &mut assumptions,
                format!(
                    "uniqueness of {} relied on unique fact {uid} ({mode})",
                    join.dim
                ),
            );
        } else if declared_key_covers(join, &self.tables) {
            push_unique_str(
                &mut assumptions,
                format!("uniqueness of {} assumed from declared table key", join.dim),
            );
        } else {
            return Err(format!(
                "dimension `{}` lacks an admitted unique key or declared table key covering the join keys (risk of fanout)",
                join.dim
            ));
        }

        if join.every_row_matches {
            push_unique_str(
                &mut assumptions,
                format!(
                    "row coverage of {} -> {} assumed from join.every_row_matches",
                    spec.fact, join.dim
                ),
            );
        } else if let Some(inc_id) = &sc.inclusion_fact_id {
            let norm_not_null: BTreeMap<String, &str> = sc
                .not_null_fact_ids
                .iter()
                .map(|(k, v)| (norm_ident(k), v.as_str()))
                .collect();
            let inc_mode = match sc.inclusion_null_safe {
                Some(true) => "null_safe",
                _ => "sql",
            };
            push_unique_str(
                &mut assumptions,
                format!(
                    "row coverage of {} -> {} relied on inclusion fact {inc_id} ({inc_mode})",
                    spec.fact, join.dim
                ),
            );
            for k in &join.on {
                let fk_norm = norm_ident(&k.fact);
                if let Some(nn_id) = norm_not_null.get(&fk_norm) {
                    push_unique_str(
                        &mut assumptions,
                        format!("{}.{} NOT NULL relied on fact {nn_id}", spec.fact, k.fact),
                    );
                } else if cube_filters_not_null(&spec.filters, &spec.fact, &k.fact) {
                    push_unique_str(
                        &mut assumptions,
                        format!(
                            "{}.{} IS NOT NULL guarded by cube row filter",
                            spec.fact, k.fact
                        ),
                    );
                } else {
                    return Err(format!(
                        "source key column `{}.{}` is not proven NOT NULL under SQL `=` matching",
                        spec.fact, k.fact
                    ));
                }
            }
        } else {
            return Err(match join.kind {
                JoinKind::Left => format!(
                    "LEFT JOIN cannot be eliminated without an admitted inclusion proving every fact row matches `{}` (unmatched rows yield NULL) or every_row_matches: true",
                    join.dim
                ),
                JoinKind::Inner => format!(
                    "INNER JOIN cannot be eliminated without an admitted inclusion proving every fact row matches `{}` or every_row_matches: true",
                    join.dim
                ),
            });
        }

        let matching_label = match sc.key_matching {
            ShortcutKeyMatching::Sql => "sql",
            ShortcutKeyMatching::NullSafe => "null_safe",
        };
        push_unique_str(
            &mut assumptions,
            format!(
                "column agreement fact {} matched {} -> {} ({matching_label})",
                sc.fact_id, spec.fact, join.dim
            ),
        );

        Ok(MatchedShortcut {
            contract_id: sc.contract_id.clone(),
            fact_id: sc.fact_id.clone(),
            col_map,
            used_columns,
            assumptions,
        })
    }

    fn apply_shortcuts(&mut self, spec: &CubeSpec) -> CubeSpec {
        if self.shortcuts.is_empty() || spec.joins.is_empty() {
            return spec.clone();
        }
        let fact_norm = norm_ident(&spec.fact);
        let mut out = spec.clone();
        let mut kept_joins = Vec::with_capacity(spec.joins.len());
        let mut rewrites: BTreeMap<(String, String), String> = BTreeMap::new();

        for join in &spec.joins {
            let dim_norm = norm_ident(&join.dim);
            let candidates: Vec<JoinShortcut> = self
                .shortcuts
                .iter()
                .filter(|sc| {
                    norm_ident(&sc.source_table) == fact_norm
                        && norm_ident(&sc.dim_table) == dim_norm
                })
                .cloned()
                .collect();
            if candidates.is_empty() {
                kept_joins.push(join.clone());
                continue;
            }
            let used_dim_cols = collect_dim_columns(&out, &dim_norm);
            if used_dim_cols.is_empty() {
                kept_joins.push(join.clone());
                continue;
            }
            let mut matched: Option<MatchedShortcut> = None;
            let mut failed: Vec<(JoinShortcut, String)> = Vec::new();
            for sc in candidates {
                match self.match_shortcut(&out, join, &sc, &used_dim_cols) {
                    Ok(m) => {
                        matched = Some(m);
                        break;
                    }
                    Err(reason) => failed.push((sc, reason)),
                }
            }
            if let Some(m) = matched {
                for (dim_col, fact_col) in &m.used_columns {
                    rewrites.insert((dim_norm.clone(), dim_col.clone()), fact_col.clone());
                    self.record_distinct_hint(&spec.fact, fact_col, &join.dim, dim_col);
                }
                for (dim_col, fact_col) in &m.col_map {
                    rewrites
                        .entry((dim_norm.clone(), dim_col.clone()))
                        .or_insert_with(|| fact_col.clone());
                }
                self.shortcuts_applied.push(AppliedJoinShortcut {
                    cube: spec.id.clone(),
                    dim: join.dim.clone(),
                    contract_id: m.contract_id,
                    fact_id: m.fact_id,
                    columns: m.used_columns,
                    assumptions: m.assumptions,
                });
            } else {
                for (sc, reason) in failed {
                    self.shortcuts_skipped.push(SkippedJoinShortcut {
                        cube: Some(spec.id.clone()),
                        dim: join.dim.clone(),
                        contract_id: sc.contract_id,
                        fact_id: Some(sc.fact_id),
                        reason,
                    });
                }
                kept_joins.push(join.clone());
            }
        }
        if rewrites.is_empty() {
            return out;
        }
        out.joins = kept_joins;
        let rewrite_col = |col: &str| -> String {
            let Some((t, c)) =
                split_col_in(col, &spec.fact, spec.joins.iter().map(|j| j.dim.as_str()))
            else {
                return col.to_string();
            };
            if let Some(fact_col) = rewrites.get(&(norm_ident(t), norm_ident(c))) {
                format!("{}.{}", out.fact, fact_col)
            } else {
                col.to_string()
            }
        };
        let mut seen_group = BTreeSet::new();
        out.group_by = out
            .group_by
            .into_iter()
            .map(|c| rewrite_col(&c))
            .filter(|c| seen_group.insert(c.clone()))
            .collect();
        for f in &mut out.filters {
            f.column = rewrite_col(&f.column);
        }
        for m in &mut out.measures {
            if let Some(col) = &mut m.column {
                *col = rewrite_col(col);
            }
            for f in &mut m.filters {
                f.column = rewrite_col(&f.column);
            }
        }
        out
    }

    fn record_distinct_hint(&mut self, fact: &str, fact_col: &str, dim: &str, dim_col: &str) {
        let fact_norm = norm_ident(fact);
        let fact_col_norm = norm_ident(fact_col);
        if self
            .tables
            .values()
            .find(|t| norm_ident(&t.name) == fact_norm)
            .is_some_and(|t| t.distinct.keys().any(|k| norm_ident(k) == fact_col_norm))
        {
            return;
        }
        let dim_norm = norm_ident(dim);
        if let Some((_, &d)) = self
            .tables
            .values()
            .find(|t| norm_ident(&t.name) == dim_norm)
            .and_then(|t| t.distinct.iter().find(|(k, _)| norm_ident(k) == dim_col))
        {
            self.distinct_hints
                .entry((fact.to_string(), fact_col.to_string()))
                .or_insert(d);
        }
    }

    fn add_spec(&mut self, spec: &CubeSpec, kind: Kind) -> usize {
        let unshortcutted_base = self.spec_base_cost(spec);
        // Existing cubes are already materialized with their physical column names.
        let effective = match kind {
            Kind::Output | Kind::Pinned => self.apply_shortcuts(spec),
            Kind::Existing | Kind::Candidate => spec.clone(),
        };
        let filters = effective.filters.iter().map(|f| self.intern(f)).collect();
        let measures = effective
            .measures
            .iter()
            .map(|m| {
                let filters = m.filters.iter().map(|f| self.intern(f)).collect();
                let def = Def {
                    agg: m.agg,
                    column: m.column.clone(),
                    expr: m.expr.clone(),
                    filters,
                    empty_as_zero: m.empty_as_zero,
                };
                (m.name.clone(), def)
            })
            .collect();
        let joins = effective
            .joins
            .iter()
            .map(|j| {
                let mut j = j.clone();
                j.on.sort();
                j.on.dedup();
                (j.dim.clone(), j)
            })
            .collect();
        let mut node = Node {
            id: effective.id.clone(),
            table: effective
                .table
                .clone()
                .unwrap_or_else(|| effective.id.clone()),
            kind,
            fact: effective.fact.clone(),
            joins,
            grain: effective.group_by.iter().cloned().collect(),
            filters,
            measures,
            rows: 0.0,
            unshortcutted_base,
            columns: if kind == Kind::Existing {
                effective.columns.clone()
            } else {
                BTreeMap::new()
            },
            added: BTreeSet::new(),
            hypothetical: false,
        };
        node.rows = effective.rows.unwrap_or_else(|| self.estimate_rows(&node));
        self.nodes.push(node);
        self.nodes.len() - 1
    }

    fn table_rows(&self, table: &str) -> f64 {
        self.tables
            .get(table)
            .and_then(|t| t.rows)
            .unwrap_or(self.cost.default_rows)
    }

    fn estimate_rows(&self, node: &Node) -> f64 {
        self.estimate_rows_detail(node).0
    }

    /// The estimated rows of `node` and the grain columns whose distinct count is the default.
    fn estimate_rows_detail(&self, node: &Node) -> (f64, Vec<String>) {
        let mut input = self.table_rows(&node.fact);
        for key in &node.filters {
            let f = &self.filters[key];
            input *= f.selectivity.unwrap_or(self.cost.default_selectivity);
        }
        // Columns a joined dimension's key (or the fact columns joined to it) determines.
        let mut determined: BTreeSet<String> = BTreeSet::new();
        for join in node.joins.values() {
            let Some(decl) = self.tables.get(&join.dim) else {
                continue;
            };
            let on: BTreeSet<&str> = join.on.iter().map(|k| k.dim.as_str()).collect();
            let key: BTreeSet<&str> = decl.key.iter().map(String::as_str).collect();
            let keyed = !key.is_empty() && on == key;
            let fact_keys = join
                .on
                .iter()
                .all(|k| node.grain.contains(&format!("{}.{}", node.fact, k.fact)));
            let dim_keys = key
                .iter()
                .all(|k| node.grain.contains(&format!("{}.{}", join.dim, k)));
            if keyed && fact_keys {
                for col in &node.grain {
                    if split_col_in(col, &node.fact, node.joins.keys().map(String::as_str))
                        .is_some_and(|(t, _)| t == join.dim)
                    {
                        determined.insert(col.clone());
                    }
                }
            } else if !key.is_empty() && dim_keys {
                for col in &node.grain {
                    if split_col_in(col, &node.fact, node.joins.keys().map(String::as_str))
                        .is_some_and(|(t, c)| t == join.dim && !key.contains(c))
                    {
                        determined.insert(col.clone());
                    }
                }
            }
        }
        let mut product = 1.0f64;
        let mut defaulted = Vec::new();
        for col in node.grain.difference(&determined) {
            let declared = split_col_in(col, &node.fact, node.joins.keys().map(String::as_str))
                .and_then(|(t, c)| {
                    self.tables
                        .get(t)
                        .and_then(|d| d.distinct.get(c))
                        .or_else(|| self.distinct_hints.get(&(t.to_string(), c.to_string())))
                })
                .copied();
            if declared.is_none() {
                defaulted.push(col.clone());
            }
            product *= declared.unwrap_or(self.cost.default_distinct);
        }
        if node.grain.is_empty() {
            return (input.min(1.0), defaulted);
        }
        (input.min(product), defaulted)
    }

    // ---------------------------------------------------------------- derivation

    fn resolve(&self, col: &str, s: &Node, late: &BTreeSet<String>) -> Option<String> {
        let (table, column) = split_col_in(
            col,
            &s.fact,
            s.joins.keys().chain(late.iter()).map(String::as_str),
        )?;
        if late.contains(table) {
            return Some(format!("{}.{}", dim_alias(table), col_expr(column)));
        }
        if (table == s.fact || s.joins.contains_key(table)) && s.grain.contains(col) {
            return Some(format!("a.{}", ident(&cube_col(col))));
        }
        None
    }

    fn condition(&self, keys: &[&String], s: &Node, late: &BTreeSet<String>) -> Option<String> {
        let mut parts = Vec::new();
        for key in keys {
            let f = &self.filters[*key];
            let expr = self.resolve(&f.column, s, late)?;
            parts.push(filter_sql(&expr, f));
        }
        Some(parts.join(" AND "))
    }

    fn derive(&self, ti: usize, si: usize) -> Result<Derivation, String> {
        let t = &self.nodes[ti];
        let s = &self.nodes[si];
        if t.fact != s.fact {
            return Err(format!(
                "reads fact table {} while the source reads {}",
                t.fact, s.fact
            ));
        }
        for key in &s.filters {
            if !t.filters.contains(key) {
                return Err(format!(
                    "the source keeps only rows passing a filter on {} that the target does not apply",
                    self.filters[key].column
                ));
            }
        }
        for (dim, join) in &s.joins {
            if t.joins.get(dim) != Some(join) && !preserving(join, &self.tables) {
                return Err(format!(
                    "the source joins {dim} in a way that can drop or repeat fact rows, and the target does not join it the same way"
                ));
            }
        }
        // Columns the target reads from the source's rows.
        let mut referenced: BTreeSet<&str> = t.grain.iter().map(String::as_str).collect();
        for key in t.filters.difference(&s.filters) {
            referenced.insert(&self.filters[key].column);
        }
        for (_, def) in &t.measures {
            for key in &def.filters {
                referenced.insert(&self.filters[key].column);
            }
            if matches!(def.agg, Agg::CountDistinct | Agg::Min | Agg::Max) {
                if let Some(c) = &def.column {
                    referenced.insert(c);
                }
            }
        }
        let mut late = BTreeSet::new();
        for (dim, join) in &t.joins {
            let same = s.joins.get(dim) == Some(join);
            let missing = referenced.iter().any(|c| {
                split_col_in(c, &t.fact, t.joins.keys().map(String::as_str))
                    .is_some_and(|(table, _)| table == dim)
                    && !s.grain.contains(*c)
            });
            if same && (!missing || !unique_join(join, &self.tables)) {
                // Joining a non-unique dimension again would repeat the source's rows.
                continue;
            }
            let mut keys = true;
            for k in &join.on {
                let col = format!("{}.{}", t.fact, k.fact);
                if !s.grain.contains(&col) {
                    if same {
                        keys = false;
                        break;
                    }
                    return Err(format!(
                        "the target joins {dim} on {col}, which the source neither joins the same way nor keeps in its grain"
                    ));
                }
            }
            if keys {
                late.insert(dim.clone());
            }
        }
        let mut group = Vec::new();
        for col in &t.grain {
            let expr = self.resolve(col, s, &late).ok_or_else(|| {
                format!("groups by {col}, which the source neither keeps in its grain nor can join back")
            })?;
            group.push((expr, cube_col(col)));
        }
        let mut filters = Vec::new();
        for key in t.filters.difference(&s.filters) {
            let f = &self.filters[key];
            let expr = self.resolve(&f.column, s, &late).ok_or_else(|| {
                format!(
                    "filters on {}, which the source neither keeps in its grain nor can join back",
                    f.column
                )
            })?;
            filters.push(filter_sql(&expr, f));
        }
        let copy = late.is_empty() && t.grain == s.grain && t.filters == s.filters;
        let mut measures = Vec::new();
        for (name, def) in &t.measures {
            let expr = match self.measure_expr(def, s, &late) {
                Ok(expr) => expr,
                Err(reason) => match s.measures.iter().find(|(_, d)| d == def) {
                    Some((source_name, _)) if copy => {
                        format!("ANY_VALUE(a.{})", ident(source_name))
                    }
                    _ => return Err(format!("measure {name}: {reason}")),
                },
            };
            measures.push((expr, name.clone()));
        }
        Ok(Derivation {
            late,
            group,
            measures,
            filters,
        })
    }

    /// The source measure of `agg` over what `def` aggregates whose filters are a subset of
    /// `def`'s, the remaining filters resolved on the source: `(source column, remaining
    /// condition)`.
    fn find_measure(
        &self,
        s: &Node,
        agg: Agg,
        def: &Def,
        late: &BTreeSet<String>,
    ) -> Option<(String, Option<String>)> {
        let wanted = &def.filters;
        // a source that already turned an empty sum into 0 cannot give a reader its NULL back
        let zero_ok = def.empty_as_zero || def.agg == Agg::Avg;
        let mut best: Option<(usize, &String, Option<String>)> = None;
        for (name, d) in &s.measures {
            if d.agg != agg
                || d.column != def.column
                || d.expr != def.expr
                || (d.empty_as_zero && !zero_ok)
                || !d.filters.is_subset(wanted)
            {
                continue;
            }
            let rem: Vec<&String> = wanted.difference(&d.filters).collect();
            let cond = if rem.is_empty() {
                None
            } else {
                match self.condition(&rem, s, late) {
                    Some(c) => Some(c),
                    None => continue,
                }
            };
            if best
                .as_ref()
                .is_none_or(|(n, b, _)| (rem.len(), name) < (*n, *b))
            {
                best = Some((rem.len(), name, cond));
            }
        }
        best.map(|(_, name, cond)| (format!("a.{}", ident(name)), cond))
    }

    fn measure_expr(&self, def: &Def, s: &Node, late: &BTreeSet<String>) -> Result<String, String> {
        let col = def.what();
        let zeroed = |sql: String| match def.empty_as_zero {
            true => format!("COALESCE({sql}, 0)"),
            false => sql,
        };
        let wrap = |expr: &str, cond: &Option<String>| match cond {
            Some(c) => format!("CASE WHEN {c} THEN {expr} END"),
            None => expr.to_string(),
        };
        match def.agg {
            Agg::Sum | Agg::Min | Agg::Max => {
                debug_assert!(def.agg.decomposable());
                if let Some((m, cond)) = self.find_measure(s, def.agg, def, late) {
                    let sql = format!("{}({})", def.agg.sql(), wrap(&m, &cond));
                    return Ok(if def.agg == Agg::Sum {
                        zeroed(sql)
                    } else {
                        sql
                    });
                }
                if def.agg != Agg::Sum {
                    if let Some(expr) = def.column.as_deref().and_then(|c| self.resolve(c, s, late)) {
                        let keys: Vec<&String> = def.filters.iter().collect();
                        if let Some(cond) = self.condition(&keys, s, late) {
                            let cond = (!cond.is_empty()).then_some(cond);
                            return Ok(format!("{}({})", def.agg.sql(), wrap(&expr, &cond)));
                        }
                    }
                }
                Err(format!(
                    "the source has no {} of {col} whose filters are a subset of the target's, with the rest on its grain",
                    def.agg.sql()
                ))
            }
            Agg::Count => match self.find_measure(s, Agg::Count, def, late) {
                Some((m, None)) => Ok(zeroed(format!("SUM({m})"))),
                Some((m, cond)) => Ok(format!("COALESCE(SUM({}), 0)", wrap(&m, &cond))),
                None => Err(format!(
                    "the source has no COUNT of {col} whose filters are a subset of the target's, with the rest on its grain"
                )),
            },
            Agg::Avg => {
                let sum = self.find_measure(s, Agg::Sum, def, late);
                let count = self.find_measure(s, Agg::Count, def, late);
                match (sum, count) {
                    (Some((sm, sc)), Some((cm, cc))) => Ok(format!(
                        "SUM({}) / NULLIF(SUM({}), 0)",
                        wrap(&sm, &sc),
                        wrap(&cm, &cc)
                    )),
                    _ => Err(format!(
                        "AVG needs a SUM and a COUNT of {col} in the source with compatible filters"
                    )),
                }
            }
            Agg::CountDistinct => {
                let expr = def
                    .column
                    .as_deref()
                    .and_then(|c| self.resolve(c, s, late))
                    .ok_or_else(|| {
                        format!("COUNT DISTINCT needs {col} in the source grain (or joined back)")
                    })?;
                let keys: Vec<&String> = def.filters.iter().collect();
                let cond = self.condition(&keys, s, late).ok_or_else(|| {
                    "COUNT DISTINCT needs every measure filter column in the source grain".to_string()
                })?;
                let cond = (!cond.is_empty()).then_some(cond);
                Ok(format!("COUNT(DISTINCT {})", wrap(&expr, &cond)))
            }
        }
    }

    // ---------------------------------------------------------------- SQL

    fn base_col(&self, node: &Node, col: &str) -> String {
        match split_col_in(col, &node.fact, node.joins.keys().map(String::as_str)) {
            Some((t, c)) if t == node.fact => format!("f.{}", col_expr(c)),
            Some((t, c)) => format!("{}.{}", dim_alias(t), col_expr(c)),
            None => col_expr(col),
        }
    }

    fn base_sql(&self, ni: usize) -> String {
        self.base_sql_with(ni, &[])
    }

    /// The build SQL of the node with extra select expressions after its measures.
    fn base_sql_with(&self, ni: usize, extra: &[String]) -> String {
        let node = &self.nodes[ni];
        let mut select = Vec::new();
        for col in &node.grain {
            select.push(format!(
                "{} AS {}",
                self.base_col(node, col),
                ident(&cube_col(col))
            ));
        }
        for (name, def) in &node.measures {
            let arg = def
                .column
                .as_deref()
                .map(|c| self.base_col(node, c))
                .or_else(|| def.expr.clone());
            let cond: Vec<String> = def
                .filters
                .iter()
                .map(|k| {
                    let f = &self.filters[k];
                    filter_sql(&self.base_col(node, &f.column), f)
                })
                .collect();
            let cond = (!cond.is_empty()).then(|| cond.join(" AND "));
            let expr = match (def.agg, arg, cond) {
                (Agg::Count, None, None) => "COUNT(*)".to_string(),
                (Agg::Count, None, Some(c)) => format!("COUNTIF({c})"),
                (agg, Some(a), cond) => {
                    let a = match cond {
                        Some(c) => format!("CASE WHEN {c} THEN {a} END"),
                        None => a,
                    };
                    match agg {
                        Agg::CountDistinct => format!("COUNT(DISTINCT {a})"),
                        other => format!("{}({a})", other.sql()),
                    }
                }
                (_, None, _) => "COUNT(*)".to_string(),
            };
            let expr = match def.agg {
                Agg::Sum if def.empty_as_zero => format!("COALESCE({expr}, 0)"),
                _ => expr,
            };
            select.push(format!("{expr} AS {}", ident(name)));
        }
        select.extend(extra.iter().cloned());
        let mut sql = format!(
            "SELECT {}\nFROM {} AS f",
            select.join(", "),
            table_ref(&node.fact)
        );
        for join in node.joins.values() {
            sql.push_str(&join_sql(join, &dim_alias(&join.dim), |k| {
                format!("f.{}", col_expr(k))
            }));
        }
        let filters: Vec<String> = node
            .filters
            .iter()
            .map(|k| {
                let f = &self.filters[k];
                filter_sql(&self.base_col(node, &f.column), f)
            })
            .collect();
        if !filters.is_empty() {
            sql.push_str(&format!("\nWHERE {}", filters.join(" AND ")));
        }
        if !node.grain.is_empty() {
            let cols: Vec<String> = node.grain.iter().map(|c| self.base_col(node, c)).collect();
            sql.push_str(&format!("\nGROUP BY {}", cols.join(", ")));
        }
        sql
    }

    /// How SQL reads the cube `s`: its table, or a subquery giving the columns the planner's names
    /// when the cube's physical columns are named differently.
    fn source_ref(&self, s: &Node) -> String {
        if s.columns.is_empty() && s.added.is_empty() {
            return table_ref(&s.table);
        }
        // every column the cube has, so a column left out of `columns` keeps its planner name
        let planner_names = s
            .grain
            .iter()
            .map(|c| cube_col(c))
            .chain(s.measures.iter().map(|(name, _)| name.clone()))
            .chain(s.added.iter().cloned());
        let mut names: Vec<(String, String)> = planner_names
            .map(|planner| {
                let physical = s.columns.get(&planner).unwrap_or(&planner).clone();
                (planner, physical)
            })
            .collect();
        names.sort();
        names.dedup();
        let list: Vec<String> = names
            .iter()
            .map(|(planner, physical)| {
                if planner == physical {
                    ident(physical)
                } else {
                    format!("{} AS {}", ident(physical), ident(planner))
                }
            })
            .collect();
        format!("(SELECT {} FROM {})", list.join(", "), table_ref(&s.table))
    }

    fn derived_sql(&self, ti: usize, si: usize, d: &Derivation) -> String {
        let t = &self.nodes[ti];
        let s = &self.nodes[si];
        let mut select: Vec<String> = d
            .group
            .iter()
            .map(|(e, a)| format!("{e} AS {}", ident(a)))
            .collect();
        select.extend(
            d.measures
                .iter()
                .map(|(e, a)| format!("{e} AS {}", ident(a))),
        );
        let mut sql = format!(
            "SELECT {}\nFROM {} AS a",
            select.join(", "),
            self.source_ref(s)
        );
        for dim in &d.late {
            let join = &t.joins[dim];
            sql.push_str(&join_sql(join, &dim_alias(dim), |k| {
                format!("a.{}", ident(&cube_col(&format!("{}.{k}", t.fact))))
            }));
        }
        if !d.filters.is_empty() {
            sql.push_str(&format!("\nWHERE {}", d.filters.join(" AND ")));
        }
        if !d.group.is_empty() {
            let cols: Vec<&str> = d.group.iter().map(|(e, _)| e.as_str()).collect();
            sql.push_str(&format!("\nGROUP BY {}", cols.join(", ")));
        }
        sql
    }

    // ---------------------------------------------------------------- costs

    fn base_cost(&self, ni: usize) -> f64 {
        let node = &self.nodes[ni];
        let rows = self.table_rows(&node.fact);
        let mut cost = rows * self.cost.scan_row;
        for dim in node.joins.keys() {
            cost += self.cost.join_row * (rows + self.table_rows(dim));
        }
        cost
    }

    fn derive_cost(&self, si: usize, late: &BTreeSet<String>) -> f64 {
        let rows = self.nodes[si].rows;
        let mut cost = rows * self.cost.scan_row;
        for dim in late {
            cost += self.cost.join_row * (rows + self.table_rows(dim));
        }
        cost
    }

    fn write_cost(&self, ni: usize) -> f64 {
        match self.nodes[ni].kind {
            Kind::Candidate | Kind::Pinned => {
                self.nodes[ni].rows * self.cost.write_row + self.cost.materialize_fixed
            }
            Kind::Output | Kind::Existing => 0.0,
        }
    }

    // ---------------------------------------------------------------- candidates

    /// Merge built cubes of one fact table into one candidate; `narrow` joins every dimension
    /// late that no measure needs inside.
    fn merge(&self, members: &[usize], narrow: bool) -> Option<Node> {
        let first = &self.nodes[*members.first()?];
        let fact = first.fact.clone();
        let mut common = first.filters.clone();
        for &m in &members[1..] {
            common = common
                .intersection(&self.nodes[m].filters)
                .cloned()
                .collect();
        }
        let mut variants: BTreeMap<&str, BTreeSet<&JoinSpec>> = BTreeMap::new();
        let mut users: BTreeMap<&str, usize> = BTreeMap::new();
        let mut need_inside: BTreeSet<&str> = BTreeSet::new();
        for &m in members {
            let node = &self.nodes[m];
            for (dim, join) in &node.joins {
                variants.entry(dim).or_default().insert(join);
                *users.entry(dim).or_default() += 1;
            }
            for (_, def) in &node.measures {
                if def.agg == Agg::CountDistinct {
                    continue;
                }
                if let Some((t, _)) = def.column.as_deref().and_then(|c| {
                    split_col_in(c, &node.fact, node.joins.keys().map(String::as_str))
                }) {
                    if t != fact {
                        need_inside.insert(t);
                    }
                }
            }
        }
        let mut joins = BTreeMap::new();
        let mut late_keys: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
        for (dim, vs) in &variants {
            let only = (vs.len() == 1).then(|| *vs.iter().next().unwrap());
            let inside = only.is_some_and(|j| {
                (!narrow || need_inside.contains(dim))
                    && (users[dim] == members.len() || preserving(j, &self.tables))
            });
            if inside {
                let j = only.unwrap();
                joins.insert(dim.to_string(), j.clone());
            } else if need_inside.contains(dim) {
                return None;
            } else {
                let keys = vs
                    .iter()
                    .flat_map(|j| j.on.iter().map(|k| format!("{fact}.{}", k.fact)))
                    .collect();
                late_keys.insert(dim, keys);
            }
        }
        let mut grain = BTreeSet::new();
        let add = |col: &str, grain: &mut BTreeSet<String>| match split_col_in(
            col,
            &fact,
            variants.keys().copied(),
        ) {
            Some((t, _)) if late_keys.contains_key(t) => {
                grain.extend(late_keys[t].iter().cloned());
            }
            _ => {
                grain.insert(col.to_string());
            }
        };
        let evaluable = |col: &str| {
            split_col_in(col, &fact, variants.keys().copied())
                .is_some_and(|(t, _)| t == fact || joins.contains_key(t))
        };
        common.retain(|k| {
            let col = &self.filters[k].column;
            evaluable(col)
        });
        let mut defs: BTreeSet<Def> = BTreeSet::new();
        for &m in members {
            let node = &self.nodes[m];
            for col in &node.grain {
                add(col, &mut grain);
            }
            for key in node.filters.difference(&common) {
                add(&self.filters[key].column, &mut grain);
            }
            for (_, def) in &node.measures {
                let kept: BTreeSet<String> = def
                    .filters
                    .iter()
                    .filter(|k| evaluable(&self.filters[*k].column))
                    .cloned()
                    .collect();
                for key in def.filters.difference(&kept) {
                    add(&self.filters[key].column, &mut grain);
                }
                let mut push = |agg: Agg| {
                    defs.insert(def.stored(agg, kept.clone()));
                };
                match def.agg {
                    Agg::Sum | Agg::Count | Agg::Min | Agg::Max => push(def.agg),
                    Agg::Avg => {
                        push(Agg::Sum);
                        push(Agg::Count);
                    }
                    Agg::CountDistinct => {
                        if let Some(c) = &def.column {
                            add(c, &mut grain);
                        }
                        for key in &def.filters {
                            add(&self.filters[key].column, &mut grain);
                        }
                    }
                }
            }
        }
        if defs.is_empty() {
            defs.insert(Def {
                agg: Agg::Count,
                column: None,
                expr: None,
                filters: BTreeSet::new(),
                empty_as_zero: false,
            });
        }
        let mut filter_sets: Vec<&BTreeSet<String>> = Vec::new();
        let mut names = BTreeSet::new();
        let mut measures = Vec::new();
        for def in &defs {
            let mut name = def.base_name();
            if !def.filters.is_empty() {
                let i = match filter_sets.iter().position(|f| *f == &def.filters) {
                    Some(i) => i,
                    None => {
                        filter_sets.push(&def.filters);
                        filter_sets.len() - 1
                    }
                };
                name = format!("{name}_f{}", i + 1);
            }
            while !names.insert(name.clone()) {
                name.push('_');
            }
            measures.push((name, def.clone()));
        }
        let mut node = Node {
            id: String::new(),
            table: String::new(),
            kind: Kind::Candidate,
            fact,
            joins,
            grain,
            filters: common,
            measures,
            columns: BTreeMap::new(),
            added: BTreeSet::new(),
            hypothetical: false,
            unshortcutted_base: 0.0,
            rows: 0.0,
        };
        node.rows = self.estimate_rows(&node);
        Some(node)
    }

    /// Propose candidates; returns the number of distinct candidates proposed.
    fn propose(&mut self, forced: &[usize]) -> usize {
        let mut by_fact: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for &i in forced {
            by_fact
                .entry(self.nodes[i].fact.clone())
                .or_default()
                .push(i);
        }
        let mut seen: BTreeSet<String> = self.nodes.iter().map(Node::shape_key).collect();
        let mut proposed = Vec::new();
        let mut offer = |node: Option<Node>, proposed: &mut Vec<Node>| {
            if let Some(node) = node {
                if seen.insert(node.shape_key()) {
                    proposed.push(node);
                }
            }
        };
        for members in by_fact.values() {
            if members.len() < 2 {
                continue;
            }
            for narrow in [false, true] {
                offer(self.merge(members, narrow), &mut proposed);
            }
            // Cubes sharing their row filters.
            let mut by_filters: BTreeMap<&BTreeSet<String>, Vec<usize>> = BTreeMap::new();
            for &m in members {
                by_filters
                    .entry(&self.nodes[m].filters)
                    .or_default()
                    .push(m);
            }
            for group in by_filters
                .values()
                .filter(|g| g.len() >= 2 && g.len() < members.len())
            {
                for narrow in [false, true] {
                    offer(self.merge(group, narrow), &mut proposed);
                }
            }
            if members.len() <= PAIR_LIMIT {
                for (a, &x) in members.iter().enumerate() {
                    for &y in &members[a + 1..] {
                        offer(self.merge(&[x, y], false), &mut proposed);
                    }
                }
            }
            if members.len() <= AGGLOMERATE_LIMIT {
                for node in self.agglomerate(members) {
                    offer(Some(node), &mut proposed);
                }
            }
        }
        let count = proposed.len();
        for (i, mut node) in proposed.into_iter().enumerate() {
            node.id = format!("candidate_{}", i + 1);
            node.table = node.id.clone();
            self.nodes.push(node);
        }
        count
    }

    /// Merge the two clusters whose merged cube is smallest, until one is left; every merge is
    /// a candidate.
    fn agglomerate(&self, members: &[usize]) -> Vec<Node> {
        let mut clusters: Vec<Vec<usize>> = members.iter().map(|&m| vec![m]).collect();
        let merged = |c: &[usize]| self.merge(c, false).or_else(|| self.merge(c, true));
        let mut pairs: BTreeMap<(usize, usize), Option<Node>> = BTreeMap::new();
        let mut out = Vec::new();
        let mut alive: Vec<usize> = (0..clusters.len()).collect();
        while alive.len() > 1 {
            let mut best: Option<((usize, usize), f64)> = None;
            for (ai, &a) in alive.iter().enumerate() {
                for &b in &alive[ai + 1..] {
                    let node = pairs.entry((a, b)).or_insert_with(|| {
                        let joined: Vec<usize> =
                            clusters[a].iter().chain(&clusters[b]).copied().collect();
                        merged(&joined)
                    });
                    if let Some(node) = node {
                        if best.is_none_or(|(_, r)| node.rows < r) {
                            best = Some(((a, b), node.rows));
                        }
                    }
                }
            }
            let Some(((a, b), _)) = best else {
                break;
            };
            let node = pairs.remove(&(a, b)).flatten().expect("merged pair");
            out.push(node);
            let joined: Vec<usize> = clusters[a].iter().chain(&clusters[b]).copied().collect();
            clusters.push(joined);
            let new = clusters.len() - 1;
            alive.retain(|&c| c != a && c != b);
            alive.push(new);
        }
        out
    }

    // ---------------------------------------------------------------- search

    fn solve(mut self, considered: usize) -> CubePlan {
        let n = self.nodes.len();
        // derive[t][s]: cost of building t from s.
        let mut derive: Vec<Vec<Option<f64>>> = vec![vec![None; n]; n];
        for (t, row) in derive.iter_mut().enumerate() {
            if self.nodes[t].kind == Kind::Existing {
                continue;
            }
            for (s, cell) in row.iter_mut().enumerate() {
                if s != t {
                    if let Ok(d) = self.derive(t, s) {
                        *cell = Some(self.derive_cost(s, &d.late));
                    }
                }
            }
        }
        let base: Vec<f64> = (0..n).map(|i| self.base_cost(i)).collect();
        let write: Vec<f64> = (0..n).map(|i| self.write_cost(i)).collect();
        // Prune candidates no other cube can be computed from, then rank by potential savings.
        let mut candidates: Vec<(f64, usize)> = Vec::new();
        for c in 0..n {
            if self.nodes[c].kind != Kind::Candidate {
                continue;
            }
            let mut saving = 0.0;
            let mut served = 0;
            for t in 0..n {
                if self.nodes[t].kind == Kind::Candidate || self.nodes[t].kind == Kind::Existing {
                    continue;
                }
                if let Some(cost) = derive[t][c] {
                    served += 1;
                    saving += (base[t] - cost).max(0.0);
                }
            }
            if served >= 2 {
                let c_cost = base[c] + write[c];
                candidates.push((saving - c_cost, c));
            }
        }
        candidates.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        let exhaustive = candidates.len() <= EXHAUSTIVE_LIMIT;
        candidates.truncate(GREEDY_LIMIT);
        let pool: Vec<usize> = candidates.iter().map(|(_, c)| *c).collect();
        // Build order: larger cubes first, so every cube can only read an earlier one.
        let mut order: Vec<usize> = (0..n)
            .filter(|&i| self.nodes[i].kind != Kind::Existing)
            .collect();
        order.sort_by(|&a, &b| {
            let (x, y) = (&self.nodes[a], &self.nodes[b]);
            y.rows
                .total_cmp(&x.rows)
                .then(x.kind.cmp(&y.kind))
                .then(x.id.cmp(&y.id))
        });
        let existing: Vec<usize> = (0..n)
            .filter(|&i| self.nodes[i].kind == Kind::Existing)
            .collect();
        let evaluate = |chosen: &BTreeSet<usize>| -> (f64, BTreeMap<usize, Choice>) {
            let mut built: Vec<usize> = Vec::new();
            let mut choices = BTreeMap::new();
            let mut total = 0.0;
            for &i in &order {
                if self.nodes[i].kind == Kind::Candidate && !chosen.contains(&i) {
                    continue;
                }
                let mut best = Choice {
                    source: None,
                    cost: base[i],
                };
                let mut preferred = false;
                if self.prefer_existing && self.nodes[i].kind == Kind::Output {
                    for &s in &existing {
                        if let Some(c) = derive[i][s] {
                            if !preferred || c < best.cost {
                                best = Choice {
                                    source: Some(s),
                                    cost: c,
                                };
                                preferred = true;
                            }
                        }
                    }
                }
                if !preferred {
                    for &s in existing.iter().chain(&built) {
                        if let Some(c) = derive[i][s] {
                            if c < best.cost {
                                best = Choice {
                                    source: Some(s),
                                    cost: c,
                                };
                            }
                        }
                    }
                }
                total += best.cost + write[i];
                choices.insert(i, best);
                built.push(i);
            }
            (total, choices)
        };
        let better = |a: (f64, usize), b: (f64, usize)| {
            a.0 < b.0 - 1e-9 * b.0.abs().max(1.0)
                || ((a.0 - b.0).abs() <= 1e-9 * b.0.abs().max(1.0) && a.1 < b.1)
        };
        let mut chosen: BTreeSet<usize> = BTreeSet::new();
        let mut best_cost = evaluate(&chosen).0;
        if exhaustive {
            for mask in 1u32..(1u32 << pool.len()) {
                let set: BTreeSet<usize> = pool
                    .iter()
                    .enumerate()
                    .filter(|(b, _)| mask & (1 << b) != 0)
                    .map(|(_, &c)| c)
                    .collect();
                let cost = evaluate(&set).0;
                if better((cost, set.len()), (best_cost, chosen.len())) {
                    best_cost = cost;
                    chosen = set;
                }
            }
        } else {
            let mut improved = true;
            let mut rounds = 0;
            while improved && rounds < 4 * GREEDY_LIMIT {
                improved = false;
                rounds += 1;
                let mut step: Option<(f64, BTreeSet<usize>)> = None;
                let consider = |set: BTreeSet<usize>, step: &mut Option<(f64, BTreeSet<usize>)>| {
                    let cost = evaluate(&set).0;
                    let reference = step
                        .as_ref()
                        .map_or((best_cost, chosen.len()), |(c, s)| (*c, s.len()));
                    if better((cost, set.len()), reference) {
                        *step = Some((cost, set));
                    }
                };
                for &c in &pool {
                    let mut set = chosen.clone();
                    if !set.remove(&c) {
                        set.insert(c);
                    }
                    consider(set, &mut step);
                }
                if step.is_none() {
                    for &out in &chosen {
                        for &c in pool.iter().filter(|c| !chosen.contains(c)) {
                            let mut set = chosen.clone();
                            set.remove(&out);
                            set.insert(c);
                            consider(set, &mut step);
                        }
                    }
                }
                if let Some((cost, set)) = step {
                    best_cost = cost;
                    chosen = set;
                    improved = true;
                }
            }
        }
        // Drop chosen candidates nothing reads.
        let choices = loop {
            let (_, choices) = evaluate(&chosen);
            let unused: Vec<usize> = chosen
                .iter()
                .copied()
                .filter(|c| !choices.values().any(|ch| ch.source == Some(*c)))
                .collect();
            if unused.is_empty() {
                break choices;
            }
            for c in unused {
                chosen.remove(&c);
            }
        };
        self.report(
            considered, exhaustive, &order, &existing, &base, &write, &choices,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn report(
        &mut self,
        considered: usize,
        exhaustive: bool,
        order: &[usize],
        existing: &[usize],
        base: &[f64],
        write: &[f64],
        choices: &BTreeMap<usize, Choice>,
    ) -> CubePlan {
        // Name the chosen shared cubes in build order.
        let mut k = 0;
        for &i in order {
            if self.nodes[i].kind == Kind::Candidate && choices.contains_key(&i) {
                k += 1;
                let id = format!("shared_{k}");
                self.nodes[i].table = id.clone();
                self.nodes[i].id = id;
            }
        }
        let mut serves: BTreeMap<usize, Vec<String>> = BTreeMap::new();
        for &i in order {
            if let Some(Choice {
                source: Some(s), ..
            }) = choices.get(&i)
            {
                serves.entry(*s).or_default().push(self.nodes[i].id.clone());
            }
        }
        let built = |i: usize, choice: &Choice| -> (String, Vec<String>, String) {
            match choice.source {
                None => ("base".into(), Vec::new(), self.base_sql(i)),
                Some(s) => {
                    let d = self.derive(i, s).expect("a chosen derivation is proven");
                    let sql = self.derived_sql(i, s, &d);
                    (self.nodes[s].id.clone(), d.late.into_iter().collect(), sql)
                }
            }
        };
        let mut intermediates = Vec::new();
        let mut pinned_cost = 0.0;
        let mut planned_cost = 0.0;
        for &i in order {
            let Some(choice) = choices.get(&i) else {
                continue;
            };
            planned_cost += choice.cost + write[i];
            let kind = match self.nodes[i].kind {
                Kind::Candidate => "shared",
                Kind::Pinned => {
                    pinned_cost += choice.cost + write[i];
                    "pinned"
                }
                _ => continue,
            };
            let (source, late_joins, sql) = built(i, choice);
            intermediates.push(PlannedCube {
                kind,
                spec: self.spec_of(i),
                estimated_rows: self.nodes[i].rows,
                source,
                late_joins,
                cost: choice.cost + write[i],
                sql,
                serves: serves.get(&i).cloned().unwrap_or_default(),
            });
        }
        let mut outputs = Vec::new();
        let mut naive_cost = 0.0;
        let mut shortcut_savings = 0.0;
        let mut refusals = Vec::new();
        let in_plan: Vec<usize> = existing
            .iter()
            .copied()
            .filter(|&e| !self.nodes[e].hypothetical)
            .chain(order.iter().copied().filter(|i| choices.contains_key(i)))
            .collect();
        for i in 0..self.nodes.len() {
            let kind = self.nodes[i].kind;
            if kind != Kind::Output && kind != Kind::Pinned {
                continue;
            }
            for &s in &in_plan {
                if s == i
                    || self.nodes[s].kind == Kind::Output
                    || self.nodes[s].fact != self.nodes[i].fact
                {
                    continue;
                }
                if let Err(reason) = self.derive(i, s) {
                    refusals.push(RollupRefusal {
                        target: self.nodes[i].id.clone(),
                        source: self.nodes[s].id.clone(),
                        code: refusal_code(&reason),
                        reason,
                    });
                }
            }
            if kind != Kind::Output {
                continue;
            }
            let choice = &choices[&i];
            let output_naive = self.nodes[i].unshortcutted_base;
            naive_cost += output_naive;
            shortcut_savings += (output_naive - base[i]).max(0.0);
            let (source, late_joins, sql) = built(i, choice);
            outputs.push(PlannedOutput {
                id: self.nodes[i].id.clone(),
                source,
                late_joins,
                estimated_rows: self.nodes[i].rows,
                cost: choice.cost,
                naive_cost: output_naive,
                sql,
                serves: serves.get(&i).cloned().unwrap_or_default(),
            });
        }
        let delta = self.delta.take().map(|draft| {
            let sources: BTreeMap<String, String> = outputs
                .iter()
                .map(|o: &PlannedOutput| (o.id.clone(), o.source.clone()))
                .collect();
            draft.finish(&sources)
        });
        let existing = existing
            .iter()
            .filter(|&&e| !self.nodes[e].hypothetical)
            .map(|&e| ExistingUse {
                id: self.nodes[e].id.clone(),
                serves: serves.get(&e).cloned().unwrap_or_default(),
            })
            .collect();
        CubePlan {
            executed: false,
            search: if exhaustive { "exhaustive" } else { "greedy" },
            cost_model: self.cost.clone(),
            naive_cost,
            planned_cost,
            pinned_cost,
            savings: naive_cost - planned_cost,
            shortcut_savings: self.has_shortcuts.then_some(shortcut_savings),
            candidates_considered: considered,
            intermediates,
            outputs,
            existing,
            refusals,
            shortcuts_applied: self.shortcuts_applied.clone(),
            shortcuts_skipped: self.shortcuts_skipped.clone(),
            stats_applied: Vec::new(),
            cost_estimate: None,
            semantic: None,
            distinct_options: Vec::new(),
            delta,
            sqlx: None,
            derived: None,
        }
    }

    fn spec_of(&self, i: usize) -> CubeSpec {
        let node = &self.nodes[i];
        let filters =
            |keys: &BTreeSet<String>| keys.iter().map(|k| self.filters[k].clone()).collect();
        CubeSpec {
            id: node.id.clone(),
            table: (node.table != node.id).then(|| node.table.clone()),
            fact: node.fact.clone(),
            joins: node.joins.values().cloned().collect(),
            group_by: node.grain.iter().cloned().collect(),
            filters: filters(&node.filters),
            measures: node
                .measures
                .iter()
                .map(|(name, def)| Measure {
                    name: name.clone(),
                    agg: def.agg,
                    column: def.column.clone(),
                    expr: def.expr.clone(),
                    filters: filters(&def.filters),
                    empty_as_zero: def.empty_as_zero,
                })
                .collect(),
            rows: Some(node.rows),
            columns: BTreeMap::new(),
        }
    }
}

// ================================================================================ distinct counts

/// The two ways to share one `count_distinct` measure of an output.
///
/// * The **bridge** keeps the distinct key (and the columns of the measure's filters) in the grain
///   of a cube, which therefore has at most grain x key rows. The output counts distinct keys over
///   the rolled-up cube. It is exact: the roll-up is proven by [`check_rollup`], the same proof as
///   every other roll-up of this module. `COUNT(DISTINCT key)` ignores `NULL` keys, and so does
///   the roll-up: a `NULL` key stays one group row and is never counted.
/// * The **sketch** stores `HLL_COUNT.INIT(key, precision)` in a cube at the output's grain and
///   merges with `HLL_COUNT.MERGE`. It is approximate, labeled so, and never equivalent: no proof
///   is attempted and the planner never reads it as a source of any roll-up.
///
/// Sizes and costs are the abstract cost model's (see [`CostModel`]) for each option built at the
/// output's own grain; a plan that shares a finer cube between outputs may need fewer rows.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DistinctCountOption {
    /// The output that counts.
    pub output: String,
    /// The measure of that output.
    pub measure: String,
    /// The counted `TABLE.COLUMN`.
    pub column: String,
    /// The columns of the measure's filters (`COUNT(DISTINCT IF(c, k, NULL))`), sorted.
    pub condition_columns: Vec<String>,
    pub bridge: DistinctBridge,
    pub sketch: DistinctSketch,
}

/// `available` when the roll-up from the bridge cube is proven, else `refused`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeStatus {
    Available,
    Refused,
}

/// The exact option: a cube at grain + key (+ condition columns).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DistinctBridge {
    /// Always true: the answer is exactly `COUNT(DISTINCT key)`.
    pub exact: bool,
    pub status: BridgeStatus,
    /// Why the bridge is refused (absent when available).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<BridgeRefusal>,
    /// The columns the bridge cube groups by.
    pub grain: Vec<String>,
    /// Estimated rows of the bridge cube.
    pub estimated_rows: f64,
    /// Estimated rows of the same cube without the key (the output's grain and condition columns).
    pub rows_without_key: f64,
    /// `estimated_rows - rows_without_key`: what the bridge adds.
    pub extra_rows: f64,
    /// Cost of building the bridge from the base tables, writing included.
    pub build_cost: f64,
    /// Cost of computing the output from the bridge.
    pub consumer_cost: f64,
    /// Cost of computing the output from the base tables.
    pub direct_cost: f64,
    /// Inputs whose absence made the estimate use a default.
    pub missing_inputs: Vec<String>,
    /// The proof (present when available).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof: Option<DistinctProof>,
    /// Build SQL of the bridge cube (present when available).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cube_sql: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BridgeRefusal {
    /// `distinct_key_not_in_grain`, `distinct_condition_not_in_grain` or `rollup_not_proven`.
    pub code: &'static str,
    pub reason: String,
}

/// The roll-up of the output from its bridge, proven by the cube roll-up rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DistinctProof {
    /// Always true.
    pub equivalent: bool,
    pub late_joins: Vec<String>,
    /// The output computed from the bridge, which is read as `bridge_table AS a`.
    pub sql: String,
}

/// The approximate option. It is never equivalent and never admitted.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DistinctSketch {
    /// Always true.
    pub approximate: bool,
    /// Always false: a sketch is never proven equal to `COUNT(DISTINCT)`.
    pub equivalent: bool,
    /// Always false: a sketch is never admitted as a rewrite of the exact count.
    pub admitted: bool,
    /// `HLL_COUNT.INIT` then `HLL_COUNT.MERGE`.
    pub function: &'static str,
    pub precision: u8,
    /// Number of registers of the sketch, `2^precision`.
    pub registers: u64,
    /// The relative standard error of one estimate, `1.04 / sqrt(2^precision)`.
    pub relative_standard_error: f64,
    /// `1.96 x relative_standard_error`: about 95% of estimates lie within it.
    pub relative_error_95: f64,
    /// How to read the two figures above.
    pub error_note: String,
    /// The columns the sketch cube groups by (the output's grain).
    pub grain: Vec<String>,
    pub estimated_rows: f64,
    pub build_cost: f64,
    pub consumer_cost: f64,
    pub missing_inputs: Vec<String>,
    /// Build SQL of the sketch cube.
    pub cube_sql: String,
    /// The output's measure merged from the sketch cube (any coarser grain merges the same way).
    pub consumer_sql: String,
}

/// Classify a roll-up refusal of a distinct count.
fn refusal_code(reason: &str) -> Option<&'static str> {
    if reason.contains("COUNT DISTINCT needs every measure filter column") {
        Some("distinct_condition_not_in_grain")
    } else if reason.contains("COUNT DISTINCT needs ") {
        Some("distinct_key_not_in_grain")
    } else {
        None
    }
}

/// The relative standard error of an HLL sketch of `precision`: `1.04 / sqrt(2^precision)`.
pub fn sketch_relative_standard_error(precision: u8) -> f64 {
    1.04 / f64::from(2u32.pow(u32::from(precision))).sqrt()
}

fn push_unique(cols: &mut Vec<String>, col: &str) {
    if !cols.iter().any(|c| c == col) {
        cols.push(col.to_string());
    }
}

/// The measures a bridge cube holds for `spec`: its decomposable measures (`AVG` as `SUM` and
/// `COUNT`); distinct counts come from the grain. A `COUNT(*)` keeps the cube non-empty.
fn bridge_measures(spec: &CubeSpec) -> Vec<Measure> {
    let mut out: Vec<Measure> = Vec::new();
    for m in &spec.measures {
        match m.agg {
            Agg::CountDistinct => {}
            Agg::Avg => {
                for (suffix, agg) in [("sum", Agg::Sum), ("count", Agg::Count)] {
                    out.push(Measure {
                        name: format!("{}__{suffix}", m.name),
                        agg,
                        column: m.column.clone(),
                        expr: m.expr.clone(),
                        filters: m.filters.clone(),
                        empty_as_zero: m.empty_as_zero,
                    });
                }
            }
            _ => out.push(m.clone()),
        }
    }
    if out.is_empty() {
        out.push(Measure {
            name: "bridge_rows".into(),
            agg: Agg::Count,
            column: None,
            expr: None,
            filters: Vec::new(),
            empty_as_zero: false,
        });
    }
    out
}

fn distinct_options(request: &CubePlanRequest) -> Vec<DistinctCountOption> {
    let precision = request.sketch_precision.unwrap_or(DEFAULT_SKETCH_PRECISION);
    let mut planner = Planner::new(&request.tables, &request.cost, Vec::new(), false);
    let mut out = Vec::new();
    for spec in &request.outputs {
        for m in &spec.measures {
            let (Agg::CountDistinct, Some(key)) = (m.agg, m.column.as_ref()) else {
                continue;
            };
            out.push(distinct_option(
                &mut planner,
                request,
                spec,
                m,
                key,
                precision,
            ));
        }
    }
    out
}

fn distinct_option(
    planner: &mut Planner,
    request: &CubePlanRequest,
    spec: &CubeSpec,
    m: &Measure,
    key: &str,
    precision: u8,
) -> DistinctCountOption {
    let conditions: BTreeSet<String> = m.filters.iter().map(|f| f.column.clone()).collect();
    // The consumer: the output with this one distinct measure.
    let target = CubeSpec {
        measures: spec
            .measures
            .iter()
            .filter(|x| x.agg != Agg::CountDistinct || x.name == m.name)
            .cloned()
            .collect(),
        ..spec.clone()
    };
    let id = format!("{}__{}", sanitize(&spec.id), sanitize(&m.name));
    let mut without_key = spec.group_by.clone();
    for c in &conditions {
        push_unique(&mut without_key, c);
    }
    let mut grain = without_key.clone();
    push_unique(&mut grain, key);
    let bridge_spec = CubeSpec {
        id: format!("{id}__bridge"),
        table: None,
        group_by: grain.clone(),
        measures: bridge_measures(spec),
        rows: None,
        ..spec.clone()
    };
    let size = |planner: &mut Planner, cube: &CubeSpec, late: &BTreeSet<String>| {
        let ni = planner.add_spec(cube, Kind::Candidate);
        let (rows, defaulted) = planner.estimate_rows_detail(&planner.nodes[ni].clone());
        let mut missing: Vec<String> = Vec::new();
        if planner
            .tables
            .get(&cube.fact)
            .is_none_or(|t| t.rows.is_none())
        {
            missing.push(format!("rows of {}", cube.fact));
        }
        missing.extend(
            defaulted
                .into_iter()
                .map(|c| format!("distinct count of {c}")),
        );
        let build = planner.base_cost(ni) + planner.write_cost(ni);
        let consumer = planner.derive_cost(ni, late);
        (ni, rows, build, consumer, missing)
    };
    let (proof, refusal) = match check_rollup(&target, &bridge_spec, &request.tables) {
        Ok(p) => (Some(p), None),
        Err(reason) => (
            None,
            Some(BridgeRefusal {
                code: refusal_code(&reason).unwrap_or("rollup_not_proven"),
                reason,
            }),
        ),
    };
    let late: BTreeSet<String> = proof
        .as_ref()
        .map(|p| p.late_joins.iter().cloned().collect())
        .unwrap_or_default();
    let (bridge_node, bridge_rows, build_cost, consumer_cost, missing_inputs) =
        size(planner, &bridge_spec, &late);
    let plain = CubeSpec {
        id: format!("{id}__grain"),
        group_by: without_key.clone(),
        measures: bridge_measures(spec),
        rows: None,
        table: None,
        ..spec.clone()
    };
    let (_, rows_without_key, ..) = size(planner, &plain, &BTreeSet::new());
    let cube_sql = proof.as_ref().map(|_| planner.base_sql(bridge_node));
    let bridge = DistinctBridge {
        exact: true,
        status: if proof.is_some() {
            BridgeStatus::Available
        } else {
            BridgeStatus::Refused
        },
        refusal,
        grain: grain.clone(),
        estimated_rows: bridge_rows,
        rows_without_key,
        extra_rows: (bridge_rows - rows_without_key).max(0.0),
        build_cost,
        consumer_cost,
        direct_cost: planner.spec_base_cost(spec),
        missing_inputs,
        proof: proof.map(|p| DistinctProof {
            equivalent: true,
            late_joins: p.late_joins,
            sql: p.sql,
        }),
        cube_sql,
    };

    // The sketch cube: the output's grain, one sketch per group, the measure's filters inside it.
    let sketch_id = format!("{id}__sketch");
    let sketch_spec = CubeSpec {
        id: sketch_id.clone(),
        table: None,
        measures: bridge_measures(spec),
        rows: None,
        ..spec.clone()
    };
    let (sketch_node, sketch_rows, sketch_build, sketch_consumer, sketch_missing) =
        size(planner, &sketch_spec, &BTreeSet::new());
    planner.nodes[sketch_node].measures.clear();
    let column = format!("{}_hll", sanitize(&m.name));
    let node = planner.nodes[sketch_node].clone();
    let arg = planner.base_col(&node, key);
    let cond: Vec<String> = m
        .filters
        .iter()
        .map(|f| filter_sql(&planner.base_col(&node, &f.column), f))
        .collect();
    let arg = if cond.is_empty() {
        arg
    } else {
        format!("CASE WHEN {} THEN {arg} END", cond.join(" AND "))
    };
    let cube_sql = planner.base_sql_with(
        sketch_node,
        &[format!(
            "HLL_COUNT.INIT({arg}, {precision}) AS {}",
            ident(&column)
        )],
    );
    let groups: Vec<String> = spec
        .group_by
        .iter()
        .map(|c| format!("a.{}", ident(&cube_col(c))))
        .collect();
    let mut select: Vec<String> = spec
        .group_by
        .iter()
        .zip(&groups)
        .map(|(c, g)| format!("{g} AS {}", ident(&cube_col(c))))
        .collect();
    select.push(format!(
        "HLL_COUNT.MERGE(a.{}) AS {}",
        ident(&column),
        ident(&m.name)
    ));
    let mut consumer_sql = format!(
        "SELECT {}\nFROM {} AS a",
        select.join(", "),
        table_ref(&sketch_id)
    );
    if !groups.is_empty() {
        consumer_sql.push_str(&format!("\nGROUP BY {}", groups.join(", ")));
    }
    let rse = sketch_relative_standard_error(precision);
    let sketch = DistinctSketch {
        approximate: true,
        equivalent: false,
        admitted: false,
        function: "HLL_COUNT.INIT, HLL_COUNT.MERGE",
        precision,
        registers: 1u64 << precision,
        relative_standard_error: rse,
        relative_error_95: 1.96 * rse,
        error_note: format!(
            "approximate, never equal to COUNT(DISTINCT): HyperLogLog++ at precision {precision} has a relative standard error of about 1.04 / sqrt(2^{precision}), an asymptotic statistical estimate and not a guaranteed bound; small counts are usually closer, and the error does not shrink when sketches are merged"
        ),
        grain: spec.group_by.clone(),
        estimated_rows: sketch_rows,
        build_cost: sketch_build,
        consumer_cost: sketch_consumer,
        missing_inputs: sketch_missing,
        cube_sql,
        consumer_sql,
    };
    DistinctCountOption {
        output: spec.id.clone(),
        measure: m.name.clone(),
        column: key.to_string(),
        condition_columns: conditions.into_iter().collect(),
        bridge,
        sketch,
    }
}

pub(crate) fn filter_sql(expr: &str, f: &Filter) -> String {
    match f.op {
        FilterOp::IsNull | FilterOp::IsNotNull => format!("{expr} {}", f.op.sql()),
        FilterOp::In | FilterOp::NotIn => {
            let items: Vec<String> = match &f.value {
                Value::Array(a) => a.iter().map(literal).collect(),
                v => vec![literal(v)],
            };
            format!("{expr} {} ({})", f.op.sql(), items.join(", "))
        }
        op => format!("{expr} {} {}", op.sql(), literal(&f.value)),
    }
}

fn join_sql(join: &JoinSpec, alias: &str, fact_col: impl Fn(&str) -> String) -> String {
    let kind = match join.kind {
        JoinKind::Inner => "JOIN",
        JoinKind::Left => "LEFT JOIN",
    };
    let on: Vec<String> = join
        .on
        .iter()
        .map(|k| format!("{} = {alias}.{}", fact_col(&k.fact), col_expr(&k.dim)))
        .collect();
    format!(
        "\n{kind} {} AS {alias} ON {}",
        table_ref(&join.dim),
        on.join(" AND ")
    )
}

fn collect_dim_columns(spec: &CubeSpec, dim_norm: &str) -> BTreeSet<String> {
    let mut cols = BTreeSet::new();
    let mut record = |col: &str| {
        if let Some((t, c)) =
            split_col_in(col, &spec.fact, spec.joins.iter().map(|j| j.dim.as_str()))
        {
            if norm_ident(t) == dim_norm {
                cols.insert(norm_ident(c));
            }
        }
    };
    for c in &spec.group_by {
        record(c);
    }
    for f in &spec.filters {
        record(&f.column);
    }
    for m in &spec.measures {
        if let Some(c) = &m.column {
            record(c);
        }
        for f in &m.filters {
            record(&f.column);
        }
    }
    cols
}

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

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The `request` value of every v1 request.
pub const CUBE_PLAN_REQUEST: &str = "kumosql/cube-plan-request/v1";
/// The most outputs, pinned and existing cubes in one request, together.
pub const MAX_CUBE_SPECS: usize = 256;
/// Up to this many useful candidates, every subset is evaluated.
pub const EXHAUSTIVE_LIMIT: usize = 14;
/// The greedy search considers at most this many candidates.
pub const GREEDY_LIMIT: usize = 64;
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
    /// `TABLE.COLUMN`; absent only for `COUNT(*)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    /// Measure filters (`AGG(...) FILTER (WHERE ...)`), all of which must hold.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<Filter>,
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
    /// Every output straight from its fact and dimension tables.
    pub naive_cost: f64,
    /// The chosen plan, pinned cubes included.
    pub planned_cost: f64,
    /// The part of `planned_cost` spent building pinned cubes.
    pub pinned_cost: f64,
    /// `naive_cost - planned_cost`.
    pub savings: f64,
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

/// Plan the request.
pub fn plan_cubes(request: &CubePlanRequest) -> Result<CubePlan, CubePlanError> {
    validate(request)?;
    let mut planner = Planner::new(&request.tables, &request.cost);
    let mut forced = Vec::new();
    for spec in &request.outputs {
        forced.push(planner.add_spec(spec, Kind::Output));
    }
    for spec in &request.pinned {
        forced.push(planner.add_spec(spec, Kind::Pinned));
    }
    for spec in &request.existing {
        planner.add_spec(spec, Kind::Existing);
    }
    let considered = planner.propose(&forced);
    Ok(planner.solve(considered))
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
    let mut planner = Planner::new(tables, &cost);
    let t = planner.add_spec(target, Kind::Output);
    let s = planner.add_spec(source, Kind::Existing);
    let d = planner.derive(t, s)?;
    Ok(RollupProof {
        sql: planner.derived_sql(t, s, &d),
        late_joins: d.late.into_iter().collect(),
    })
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
            if !ids.insert(spec.id.as_str()) {
                return Err(err(format!("{at}.id: repeated")));
            }
            let table = spec.table.as_deref().unwrap_or(&spec.id);
            if !tables.insert(table) {
                return Err(err(format!("{at}.table: repeated")));
            }
        }
    }
    Ok(())
}

fn split_col(col: &str) -> Option<(&str, &str)> {
    let (t, c) = col.rsplit_once('.')?;
    (!t.is_empty() && !c.is_empty()).then_some((t, c))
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
    let known = |col: &str| match split_col(col) {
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
        match &measure.column {
            Some(col) if !known(col) => return Err(bad_col(format!("{here}.column"))),
            None if measure.agg != Agg::Count => {
                return Err(format!("{here}.column: required except for COUNT(*)"))
            }
            _ => {}
        }
        check_filters(&measure.filters, format!("{here}.filters"))?;
    }
    Ok(())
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
    filters: BTreeSet<String>,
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
}

impl Node {
    fn shape_key(&self) -> String {
        let defs: BTreeSet<&Def> = self.measures.iter().map(|(_, d)| d).collect();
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
        Value::String(s) => format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'")),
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
fn cube_col(col: &str) -> String {
    match split_col(col) {
        Some((t, c)) => format!("{}__{}", sanitize(t), sanitize(c)),
        None => sanitize(col),
    }
}

fn ident(s: &str) -> String {
    let simple = s
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if simple {
        s.to_string()
    } else {
        format!("`{}`", s.replace('`', "\\`"))
    }
}

fn table_ref(s: &str) -> String {
    format!("`{}`", s.replace('`', "\\`"))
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

struct Planner {
    tables: BTreeMap<String, TableDecl>,
    cost: CostModel,
    filters: BTreeMap<String, Filter>,
    nodes: Vec<Node>,
}

#[derive(Debug, Clone, Copy)]
struct Choice {
    source: Option<usize>,
    cost: f64,
}

impl Planner {
    fn new(tables: &[TableDecl], cost: &CostModel) -> Self {
        Planner {
            tables: tables.iter().map(|t| (t.name.clone(), t.clone())).collect(),
            cost: cost.clone(),
            filters: BTreeMap::new(),
            nodes: Vec::new(),
        }
    }

    fn intern(&mut self, f: &Filter) -> String {
        let key = filter_key(f);
        self.filters.entry(key.clone()).or_insert_with(|| f.clone());
        key
    }

    fn add_spec(&mut self, spec: &CubeSpec, kind: Kind) -> usize {
        let filters = spec.filters.iter().map(|f| self.intern(f)).collect();
        let measures = spec
            .measures
            .iter()
            .map(|m| {
                let filters = m.filters.iter().map(|f| self.intern(f)).collect();
                let def = Def {
                    agg: m.agg,
                    column: m.column.clone(),
                    filters,
                };
                (m.name.clone(), def)
            })
            .collect();
        let joins = spec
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
            id: spec.id.clone(),
            table: spec.table.clone().unwrap_or_else(|| spec.id.clone()),
            kind,
            fact: spec.fact.clone(),
            joins,
            grain: spec.group_by.iter().cloned().collect(),
            filters,
            measures,
            rows: 0.0,
        };
        node.rows = spec.rows.unwrap_or_else(|| self.estimate_rows(&node));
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
                    if split_col(col).is_some_and(|(t, _)| t == join.dim) {
                        determined.insert(col.clone());
                    }
                }
            } else if !key.is_empty() && dim_keys {
                for col in &node.grain {
                    if split_col(col).is_some_and(|(t, c)| t == join.dim && !key.contains(c)) {
                        determined.insert(col.clone());
                    }
                }
            }
        }
        let mut product = 1.0f64;
        for col in node.grain.difference(&determined) {
            let d = split_col(col)
                .and_then(|(t, c)| self.tables.get(t).and_then(|d| d.distinct.get(c)))
                .copied()
                .unwrap_or(self.cost.default_distinct);
            product *= d;
        }
        if node.grain.is_empty() {
            return input.min(1.0);
        }
        input.min(product)
    }

    // ---------------------------------------------------------------- derivation

    fn resolve(&self, col: &str, s: &Node, late: &BTreeSet<String>) -> Option<String> {
        let (table, column) = split_col(col)?;
        if late.contains(table) {
            return Some(format!("{}.{}", dim_alias(table), ident(column)));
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
                split_col(c).is_some_and(|(table, _)| table == dim) && !s.grain.contains(*c)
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

    /// The source measure of `agg` over `column` whose filters are a subset of `wanted`, the
    /// remaining filters resolved on the source: `(source column, remaining condition)`.
    fn find_measure(
        &self,
        s: &Node,
        agg: Agg,
        column: &Option<String>,
        wanted: &BTreeSet<String>,
        late: &BTreeSet<String>,
    ) -> Option<(String, Option<String>)> {
        let mut best: Option<(usize, &String, Option<String>)> = None;
        for (name, d) in &s.measures {
            if d.agg != agg || &d.column != column || !d.filters.is_subset(wanted) {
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
        let col = def.column.as_deref().unwrap_or("*");
        let wrap = |expr: &str, cond: &Option<String>| match cond {
            Some(c) => format!("CASE WHEN {c} THEN {expr} END"),
            None => expr.to_string(),
        };
        match def.agg {
            Agg::Sum | Agg::Min | Agg::Max => {
                debug_assert!(def.agg.decomposable());
                if let Some((m, cond)) = self.find_measure(s, def.agg, &def.column, &def.filters, late)
                {
                    return Ok(format!("{}({})", def.agg.sql(), wrap(&m, &cond)));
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
            Agg::Count => match self.find_measure(s, Agg::Count, &def.column, &def.filters, late) {
                Some((m, None)) => Ok(format!("SUM({m})")),
                Some((m, cond)) => Ok(format!("COALESCE(SUM({}), 0)", wrap(&m, &cond))),
                None => Err(format!(
                    "the source has no COUNT of {col} whose filters are a subset of the target's, with the rest on its grain"
                )),
            },
            Agg::Avg => {
                let sum = self.find_measure(s, Agg::Sum, &def.column, &def.filters, late);
                let count = self.find_measure(s, Agg::Count, &def.column, &def.filters, late);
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
        match split_col(col) {
            Some((t, c)) if t == node.fact => format!("f.{}", ident(c)),
            Some((t, c)) => format!("{}.{}", dim_alias(t), ident(c)),
            None => ident(col),
        }
    }

    fn base_sql(&self, ni: usize) -> String {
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
            let arg = def.column.as_deref().map(|c| self.base_col(node, c));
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
            select.push(format!("{expr} AS {}", ident(name)));
        }
        let mut sql = format!(
            "SELECT {}\nFROM {} AS f",
            select.join(", "),
            table_ref(&node.fact)
        );
        for join in node.joins.values() {
            sql.push_str(&join_sql(join, &dim_alias(&join.dim), |k| {
                format!("f.{}", ident(k))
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
            table_ref(&s.table)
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
                if let Some((t, _)) = def.column.as_deref().and_then(split_col) {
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
        let add = |col: &str, grain: &mut BTreeSet<String>| match split_col(col) {
            Some((t, _)) if late_keys.contains_key(t) => {
                grain.extend(late_keys[t].iter().cloned());
            }
            _ => {
                grain.insert(col.to_string());
            }
        };
        let evaluable =
            |col: &str| split_col(col).is_some_and(|(t, _)| t == fact || joins.contains_key(t));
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
                    defs.insert(Def {
                        agg,
                        column: def.column.clone(),
                        filters: kept.clone(),
                    });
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
                filters: BTreeSet::new(),
            });
        }
        let mut filter_sets: Vec<&BTreeSet<String>> = Vec::new();
        let mut names = BTreeSet::new();
        let mut measures = Vec::new();
        for def in &defs {
            let mut name = match &def.column {
                Some(c) => format!("{}_{}", def.agg.sql().to_lowercase(), cube_col(c)),
                None => format!("{}_rows", def.agg.sql().to_lowercase()),
            };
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
        let mut refusals = Vec::new();
        let in_plan: Vec<usize> = existing
            .iter()
            .copied()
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
                        reason,
                    });
                }
            }
            if kind != Kind::Output {
                continue;
            }
            let choice = &choices[&i];
            naive_cost += base[i];
            let (source, late_joins, sql) = built(i, choice);
            outputs.push(PlannedOutput {
                id: self.nodes[i].id.clone(),
                source,
                late_joins,
                estimated_rows: self.nodes[i].rows,
                cost: choice.cost,
                naive_cost: base[i],
                sql,
                serves: serves.get(&i).cloned().unwrap_or_default(),
            });
        }
        let existing = existing
            .iter()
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
            candidates_considered: considered,
            intermediates,
            outputs,
            existing,
            refusals,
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
                    filters: filters(&def.filters),
                })
                .collect(),
            rows: Some(node.rows),
        }
    }
}

fn filter_sql(expr: &str, f: &Filter) -> String {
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
        .map(|k| format!("{} = {alias}.{}", fact_col(&k.fact), ident(&k.dim)))
        .collect();
    format!(
        "\n{kind} {} AS {alias} ON {}",
        table_ref(&join.dim),
        on.join(" AND ")
    )
}

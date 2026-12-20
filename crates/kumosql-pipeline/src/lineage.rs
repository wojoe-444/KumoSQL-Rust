//! Column-level lineage of one query, read off the kumosql-sql syntax tree.
//!
//! [`trace_query`] resolves every column reference of a query against the tables it reads
//! (their columns come from a [`Catalog`]: declared sources, and models traced earlier in
//! dependency order), through CTEs, derived tables, joins (`ON` and `USING`), `SELECT *` with
//! `EXCEPT`/`REPLACE`, set operations (by position and `BY NAME`), `UNNEST`, struct field paths,
//! `PIVOT`/`UNPIVOT` and pipe syntax. Each output column gets its sources, the strongest transform
//! on the way and, when it could not be traced, a reason. Nothing is guessed: a `*` over a table
//! whose columns are unknown leaves the output *opaque*, and a column it cannot place is unknown.
//!
//! While walking, the tracer also records every condition of every `SELECT` with the inputs it
//! combines ([`FilterNode`]); [`crate::lineage_filters`] turns that into per-column row filters.
//!
//! [`LineageLimits`] bounds the time a model may take. Past it, [`trace_query`] returns
//! [`TraceError::Timeout`] and the pipeline keeps the model at table level (`lineage_skipped`).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

use kumosql_sql::ast::*;
use kumosql_sql::printer::expr_to_sql;
use serde::{Deserialize, Serialize};

use crate::sqlutil::{date_part_position, is_date_part};
use crate::types::{ColumnRef, FilterKind, Transform};

// ------------------------------------------------------------------------ limits

/// Time limits for column-level tracing. `0` means no limit.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LineageLimits {
    /// Seconds one model may take (`KUMOSQL_LINEAGE_MODEL_SECONDS`).
    pub per_model_secs: f64,
    /// Seconds the whole pipeline may take (`KUMOSQL_LINEAGE_SECONDS`).
    pub total_secs: f64,
}

impl Default for LineageLimits {
    fn default() -> Self {
        LineageLimits {
            per_model_secs: Self::DEFAULT_MODEL_SECONDS,
            total_secs: Self::DEFAULT_TOTAL_SECONDS,
        }
    }
}

impl LineageLimits {
    pub const DEFAULT_MODEL_SECONDS: f64 = 60.0;
    pub const DEFAULT_TOTAL_SECONDS: f64 = 600.0;
    pub const MAX_SECONDS: f64 = 86_400.0;
    pub const MODEL_ENV: &'static str = "KUMOSQL_LINEAGE_MODEL_SECONDS";
    pub const TOTAL_ENV: &'static str = "KUMOSQL_LINEAGE_SECONDS";

    /// No limit at all.
    pub fn unlimited() -> Self {
        LineageLimits {
            per_model_secs: 0.0,
            total_secs: 0.0,
        }
    }

    /// The defaults, overridden by the environment variables when they hold a number.
    pub fn from_env() -> Self {
        Self::default().with_env(|name| std::env::var(name).ok())
    }

    /// These limits with the variables `lookup` returns applied (for tests and other sources).
    pub fn with_env(mut self, lookup: impl Fn(&str) -> Option<String>) -> Self {
        let read = |name: &str| -> Option<f64> {
            lookup(name)
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|v| v.is_finite())
                .map(|v| v.clamp(0.0, Self::MAX_SECONDS))
        };
        if let Some(v) = read(Self::MODEL_ENV) {
            self.per_model_secs = v;
        }
        if let Some(v) = read(Self::TOTAL_ENV) {
            self.total_secs = v;
        }
        self
    }

    /// Check a value is a valid limit (0 to [`Self::MAX_SECONDS`]).
    pub fn validate(&self) -> Result<(), String> {
        for (name, value) in [
            ("per_model_secs", self.per_model_secs),
            ("total_secs", self.total_secs),
        ] {
            if !(0.0..=Self::MAX_SECONDS).contains(&value) || !value.is_finite() {
                return Err(format!(
                    "{name} must be a number of seconds from 0 (no limit) to {}",
                    Self::MAX_SECONDS as u64
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn duration(secs: f64) -> Option<Duration> {
        (secs > 0.0).then(|| Duration::from_secs_f64(secs))
    }
}

// ------------------------------------------------------------------------ catalog

/// What the tracer may ask about tables.
pub trait Catalog {
    /// The known key of a table reference (a model or declared source), if it is one.
    fn resolve(&self, table: &TableName) -> Option<String>;
    /// The columns of a table key, in order, when they are known.
    fn columns(&self, key: &str) -> Option<Vec<String>>;
    /// The declared type of a column of a table key, as written (`INT64`, `NUMERIC(10, 2)`), when
    /// a schema declares it. The default knows no types.
    fn column_type(&self, key: &str, column: &str) -> Option<String> {
        let _ = (key, column);
        None
    }
    /// Whether a table key whose columns are unknown is known not to exist (a warehouse schema
    /// snapshot covers its dataset and does not list it). Its columns are then
    /// `source_table_missing` rather than unresolved. The default knows of no missing table.
    fn missing(&self, key: &str) -> bool {
        let _ = key;
        false
    }
}

/// A table a query reads.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TableRead {
    pub name: TableName,
    /// The known key, or the spelled name for a table outside the pipeline.
    pub key: String,
    pub resolved: bool,
}

// ------------------------------------------------------------------------ results

/// One output column of a traced query.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OutColumn {
    pub name: String,
    pub sources: BTreeSet<ColumnRef>,
    pub transform: Transform,
    pub unknown: Option<String>,
}

/// Index of a [`FilterNode`] in [`TracedQuery::nodes`].
pub type NodeId = usize;

/// The conditions and inputs of one `SELECT` (or set operation) of a traced query.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FilterNode {
    Select(SelectNode),
    /// Branches with whether each is the excluding side of an `EXCEPT`.
    SetOp(Vec<(NodeId, bool)>),
    Empty,
}

/// One `SELECT`: its conditions, its inputs and, per output column, where its value comes from.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SelectNode {
    pub conditions: Vec<RawFilter>,
    pub sources: Vec<SourceLink>,
    pub values: Vec<ValueLink>,
}

/// A condition as written, with the source columns it reads.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RawFilter {
    pub kind: FilterKind,
    pub condition: String,
    pub columns: BTreeSet<ColumnRef>,
    pub complete: bool,
    /// The input (index into [`SelectNode::sources`]) whose join this `ON`/`USING` belongs to.
    pub join: Option<usize>,
}

/// One input of a `SELECT`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SourceLink {
    pub alias: String,
    /// `None` for the first input and comma joins.
    pub join: Option<JoinKind>,
    pub node: Option<NodeId>,
    pub label: String,
}

/// Where one output column's value is computed from: scalar subqueries in its expression, and
/// columns of derived inputs it reads.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ValueLink {
    pub name: String,
    pub subqueries: Vec<NodeId>,
    pub derived: Vec<(NodeId, String)>,
}

/// Everything [`trace_query`] learned about a query.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct TracedQuery {
    pub columns: Vec<OutColumn>,
    /// The output also has columns nobody knows (a `*` over a table with unknown columns).
    pub opaque: Option<String>,
    /// Every source column the query reads anywhere.
    pub consumed: BTreeSet<ColumnRef>,
    /// The read columns that decide which rows come out (filters, join keys, grouping, ...).
    pub conditions: BTreeSet<ColumnRef>,
    pub tables: Vec<TableRead>,
    /// Tables a `*` could not be expanded over.
    pub star_tables: BTreeSet<String>,
    /// Tables whose output positions are uncertain because of a `*` in a set operation.
    pub star_branch_tables: BTreeSet<String>,
    /// Table-valued function calls whose output columns are unknown.
    pub function_calls: usize,
    pub nodes: Vec<FilterNode>,
    pub root: Option<NodeId>,
    /// Column references that matched no column (`unknown_column`, `unresolved_column`), dotted.
    pub unresolved: BTreeSet<String>,
    /// Tables a `*` was expanded over with their full, known column list.
    pub expanded_stars: BTreeSet<String>,
    /// Tables the query reads that the catalog knows do not exist ([`Catalog::missing`]).
    pub missing_tables: BTreeSet<String>,
}

impl TracedQuery {
    /// Output names, with `*` last when the output is opaque.
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.columns.iter().map(|c| c.name.clone()).collect();
        if self.opaque.is_some() {
            names.push("*".to_string());
        }
        names
    }
}

/// Why tracing stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraceError {
    /// The deadline passed.
    Timeout,
}

/// Trace one query. `deadline` bounds the time; past it the result is [`TraceError::Timeout`].
pub fn trace_query(
    query: &Query,
    catalog: &dyn Catalog,
    deadline: Option<Instant>,
) -> Result<TracedQuery, TraceError> {
    let mut tracer = Tracer::new(catalog, deadline);
    let relation = tracer.eval_query(query, None, "main")?;
    tracer.consumed_outputs(&relation);
    Ok(tracer.finish(relation))
}

/// Trace a SQL query, script or Dataform SQLX body against `catalog`. Incremental SQLX
/// uses the incremental branch, including reads of the configured target via `self()`. Calls of
/// the scalar SQL functions the script defines are traced through their bodies
/// ([`kumosql_sql::udf`]).
pub fn trace_query_sql(
    sql: &str,
    catalog: &dyn Catalog,
    deadline: Option<Instant>,
) -> crate::error::Result<TracedQuery> {
    let input = crate::lineage_input::query_sql(sql, None)?;
    let sql = input.as_ref();
    let analysis = kumosql_sql::scripts::analyse_script(sql);
    let mut query = match analysis.final_query_with_temps() {
        Some(q) => q,
        None => kumosql_sql::parse_query(sql).map_err(|e| {
            crate::error::PipelineError::Invalid(format!("the query does not parse: {e}"))
        })?,
    };
    let mut udfs = kumosql_sql::udf::UdfRegistry::new();
    udfs.add_sql(sql, true);
    kumosql_sql::udf::inline_query(&mut query, &udfs);
    trace_query(&query, catalog, deadline).map_err(|_| {
        crate::error::PipelineError::Invalid(
            "tracing the query took longer than the time limit".into(),
        )
    })
}

// ------------------------------------------------------------------------ internals

const MAX_DEPTH: usize = 120;

pub(crate) const AGGREGATES: &[&str] = &[
    "ANY_VALUE",
    "APPROX_COUNT_DISTINCT",
    "APPROX_QUANTILES",
    "APPROX_TOP_COUNT",
    "APPROX_TOP_SUM",
    "ARRAY_AGG",
    "ARRAY_CONCAT_AGG",
    "AVG",
    "BIT_AND",
    "BIT_OR",
    "BIT_XOR",
    "CORR",
    "COUNT",
    "COUNTIF",
    "COVAR_POP",
    "COVAR_SAMP",
    "GROUPING",
    "HLL_COUNT.INIT",
    "HLL_COUNT.MERGE",
    "HLL_COUNT.MERGE_PARTIAL",
    "LOGICAL_AND",
    "LOGICAL_OR",
    "MAX",
    "MAX_BY",
    "MIN",
    "MIN_BY",
    "ST_CENTROID_AGG",
    "ST_UNION_AGG",
    "STDDEV",
    "STDDEV_POP",
    "STDDEV_SAMP",
    "STRING_AGG",
    "SUM",
    "VAR_POP",
    "VAR_SAMP",
    "VARIANCE",
];

const PSEUDO_COLUMNS: &[&str] = &[
    "_TABLE_SUFFIX",
    "_PARTITIONTIME",
    "_PARTITIONDATE",
    "_FILE_NAME",
    "_CHANGE_TYPE",
    "_CHANGE_TIMESTAMP",
];

fn is_aggregate(function: &Function) -> bool {
    let name = function.upper_name();
    let name = name.strip_prefix("SAFE.").unwrap_or(&name);
    AGGREGATES.contains(&name)
}

pub(crate) fn is_template_token(name: &str) -> bool {
    name.starts_with("__sqlx_token_") && name.ends_with("__")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RelCol {
    name: String,
    sources: BTreeSet<ColumnRef>,
    transform: Transform,
    unknown: Option<String>,
}

impl RelCol {
    fn base(table: &str, name: &str) -> Self {
        RelCol {
            name: name.to_string(),
            sources: [ColumnRef::new(table, name)].into_iter().collect(),
            transform: Transform::Passthrough,
            unknown: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Opaque {
    reason: String,
    /// Base tables the unknown columns may come from (empty: from something untraceable).
    tables: Vec<String>,
    /// A catalog explicitly supplies an incomplete column list.
    partial_schema: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum RelationKind {
    #[default]
    Table,
    Value,
    /// Named fields of a struct element, if known. The element itself remains one column.
    Unnest(Option<Vec<String>>),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Relation {
    columns: Vec<RelCol>,
    opaque: Option<Opaque>,
    kind: RelationKind,
    node: Option<NodeId>,
}

impl Relation {
    fn opaque(reason: &str, tables: Vec<String>) -> Self {
        Relation {
            opaque: Some(Opaque {
                reason: reason.to_string(),
                tables,
                partial_schema: false,
            }),
            ..Relation::default()
        }
    }

    fn column(&self, name: &str) -> Option<&RelCol> {
        self.columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(name))
    }
}

#[derive(Debug, Clone)]
struct Item {
    alias: Option<String>,
    relation: Relation,
    /// The base table key when the input is a table.
    base: Option<String>,
}

#[derive(Debug, Clone)]
struct UsingCol {
    name: String,
    left: Vec<usize>,
    right: usize,
    kind: JoinKind,
}

struct Scope<'p> {
    items: Vec<Item>,
    using: Vec<UsingCol>,
    aliases: Vec<RelCol>,
    parent: Option<&'p Scope<'p>>,
}

impl<'p> Scope<'p> {
    fn new(parent: Option<&'p Scope<'p>>) -> Self {
        Scope {
            items: Vec::new(),
            using: Vec::new(),
            aliases: Vec::new(),
            parent,
        }
    }

    fn item_by_alias(&self, alias: &str) -> Option<&Item> {
        self.items.iter().rev().find(|i| {
            i.alias
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(alias))
        })
    }
}

#[derive(Debug, Clone, Default)]
struct Resolved {
    sources: BTreeSet<ColumnRef>,
    transform: Transform,
    unknown: Option<String>,
    link: Option<(NodeId, String)>,
}

impl Resolved {
    fn unknown(reason: &str) -> Self {
        Resolved {
            unknown: Some(reason.to_string()),
            ..Resolved::default()
        }
    }
}

#[derive(Debug, Clone, Default)]
struct ExprInfo {
    sources: BTreeSet<ColumnRef>,
    unknown: Option<String>,
    agg: bool,
    window: bool,
    inherited: Transform,
    columns: usize,
    /// Set when the expression is exactly one column reference.
    single: bool,
}

impl ExprInfo {
    fn merge(&mut self, other: ExprInfo) {
        self.sources.extend(other.sources);
        if self.unknown.is_none() {
            self.unknown = other.unknown;
        }
        self.agg |= other.agg;
        self.window |= other.window;
        self.inherited = self.inherited.max(other.inherited);
        self.columns += other.columns;
        self.single = false;
    }

    fn from_resolved(r: Resolved) -> Self {
        ExprInfo {
            sources: r.sources,
            unknown: r.unknown,
            agg: false,
            window: false,
            inherited: r.transform,
            columns: 1,
            single: true,
        }
    }
}

type R<T> = Result<T, TraceError>;

/// The operator, column matching and mode joining one branch of a set operation to the ones before.
type SetStep<'q> = (SetOperator, Option<&'q Corresponding>, Option<SetOpMode>);

struct Tracer<'c> {
    catalog: &'c dyn Catalog,
    deadline: Option<Instant>,
    ctes: Vec<(String, Relation)>,
    consumed: BTreeSet<ColumnRef>,
    conditions: BTreeSet<ColumnRef>,
    frames: Vec<BTreeSet<ColumnRef>>,
    tables: Vec<TableRead>,
    seen_tables: HashSet<String>,
    star_tables: BTreeSet<String>,
    star_branch_tables: BTreeSet<String>,
    function_calls: usize,
    nodes: Vec<FilterNode>,
    links: Option<ValueLink>,
    locals: Vec<(String, Option<RelCol>)>,
    depth: usize,
    ticks: usize,
    probes: Option<HashMap<usize, Probe>>,
    unresolved: BTreeSet<String>,
    expanded_stars: BTreeSet<String>,
    missing_tables: BTreeSet<String>,
}

/// How one column reference of a traced query resolved (see [`trace_query_with_probes`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    pub sources: BTreeSet<ColumnRef>,
    pub transform: Transform,
    pub unknown: Option<String>,
}

/// Address of an expression node, the key of [`trace_query_with_probes`] results.
pub fn expr_address(expr: &Expr) -> usize {
    expr as *const Expr as usize
}

/// [`trace_query`], also returning how each column reference (`Identifier`, `CompoundIdentifier`,
/// `FieldAccess` over a column path) resolved, keyed by [`expr_address`] of the node in `query`.
pub fn trace_query_with_probes(
    query: &Query,
    catalog: &dyn Catalog,
    deadline: Option<Instant>,
) -> Result<(TracedQuery, HashMap<usize, Probe>), TraceError> {
    let mut tracer = Tracer::new(catalog, deadline);
    tracer.probes = Some(HashMap::new());
    let relation = tracer.eval_query(query, None, "main")?;
    tracer.consumed_outputs(&relation);
    let probes = tracer.probes.take().unwrap_or_default();
    Ok((tracer.finish(relation), probes))
}

impl<'c> Tracer<'c> {
    fn new(catalog: &'c dyn Catalog, deadline: Option<Instant>) -> Self {
        Tracer {
            catalog,
            deadline,
            ctes: Vec::new(),
            consumed: BTreeSet::new(),
            conditions: BTreeSet::new(),
            frames: Vec::new(),
            tables: Vec::new(),
            seen_tables: HashSet::new(),
            star_tables: BTreeSet::new(),
            star_branch_tables: BTreeSet::new(),
            function_calls: 0,
            nodes: Vec::new(),
            links: None,
            locals: Vec::new(),
            depth: 0,
            ticks: 0,
            probes: None,
            unresolved: BTreeSet::new(),
            expanded_stars: BTreeSet::new(),
            missing_tables: BTreeSet::new(),
        }
    }

    fn finish(self, relation: Relation) -> TracedQuery {
        TracedQuery {
            columns: relation
                .columns
                .into_iter()
                .map(|c| OutColumn {
                    name: c.name,
                    sources: c.sources,
                    transform: c.transform,
                    unknown: c.unknown,
                })
                .collect(),
            opaque: relation.opaque.map(|o| o.reason),
            consumed: self.consumed,
            conditions: self.conditions,
            tables: self.tables,
            star_tables: self.star_tables,
            star_branch_tables: self.star_branch_tables,
            function_calls: self.function_calls,
            nodes: self.nodes,
            root: relation.node,
            unresolved: self.unresolved,
            expanded_stars: self.expanded_stars,
            missing_tables: self.missing_tables,
        }
    }

    fn tick(&mut self) -> R<()> {
        self.ticks += 1;
        if let Some(deadline) = self.deadline {
            if Instant::now() > deadline {
                return Err(TraceError::Timeout);
            }
        }
        Ok(())
    }

    fn consumed_outputs(&mut self, relation: &Relation) {
        for column in &relation.columns {
            self.consumed.extend(column.sources.iter().cloned());
        }
    }

    // -------------------------------------------------------------- reads

    fn note_reads<'a>(&mut self, refs: impl IntoIterator<Item = &'a ColumnRef>) {
        for r in refs {
            self.consumed.insert(r.clone());
            if let Some(top) = self.frames.last_mut() {
                top.insert(r.clone());
            }
        }
    }

    fn push_frame(&mut self) {
        self.frames.push(BTreeSet::new());
    }

    fn pop_frame(&mut self) -> BTreeSet<ColumnRef> {
        let top = self.frames.pop().unwrap_or_default();
        if let Some(next) = self.frames.last_mut() {
            next.extend(top.iter().cloned());
        }
        top
    }

    fn new_node(&mut self) -> NodeId {
        self.nodes.push(FilterNode::Empty);
        self.nodes.len() - 1
    }

    fn note_table(&mut self, name: &TableName, key: Option<&str>) {
        let owner = key.map(str::to_string).unwrap_or_else(|| name.dotted());
        if self.seen_tables.insert(owner.to_lowercase()) {
            self.tables.push(TableRead {
                name: name.clone(),
                key: owner,
                resolved: key.is_some(),
            });
        }
    }

    fn lookup_cte(&self, name: &str) -> Option<Relation> {
        self.ctes
            .iter()
            .rev()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, r)| r.clone())
    }

    // -------------------------------------------------------------- queries

    fn eval_query(&mut self, query: &Query, parent: Option<&Scope>, label: &str) -> R<Relation> {
        self.tick()?;
        if self.depth >= MAX_DEPTH {
            return Ok(Relation::opaque("too_deep", Vec::new()));
        }
        self.depth += 1;
        let saved_links = self.links.take();
        let mark = self.ctes.len();
        let result = self.eval_query_inner(query, parent, label);
        self.ctes.truncate(mark);
        self.links = saved_links;
        self.depth -= 1;
        result
    }

    fn eval_query_inner(
        &mut self,
        query: &Query,
        parent: Option<&Scope>,
        label: &str,
    ) -> R<Relation> {
        if let Some(with) = &query.with {
            for cte in &with.ctes {
                let name = cte.name.value.clone();
                let relation = if with.recursive && references_name(&cte.query, &name) {
                    self.eval_recursive_cte(cte, parent)?
                } else {
                    self.eval_query(&cte.query, parent, &name)?
                };
                self.ctes.push((name, relation));
            }
        }
        let mut relation = self.eval_set_expr(&query.body, parent, label)?;
        if !query.order_by.is_empty() {
            let mut scope = Scope::new(parent);
            scope.items.push(Item {
                alias: None,
                relation: relation.clone(),
                base: None,
            });
            scope.aliases = relation.columns.clone();
            for order in &query.order_by {
                self.condition_reads(&scope, &order.expr)?;
            }
        }
        if !query.pipes.is_empty() {
            relation = self.eval_pipes(relation, &query.pipes, parent, label)?;
        }
        Ok(relation)
    }

    fn eval_recursive_cte(&mut self, cte: &Cte, parent: Option<&Scope>) -> R<Relation> {
        let name = cte.name.value.clone();
        let base = match &cte.query.body {
            SetExpr::SetOperation { left, .. } => self.eval_set_expr(left, parent, &name)?,
            _ => Relation::opaque("recursive_cte", Vec::new()),
        };
        let mut current = base;
        for _ in 0..6 {
            self.ctes.push((name.clone(), current.clone()));
            let next = self.eval_query(&cte.query, parent, &name);
            self.ctes.pop();
            let next = next?;
            let merged = merge_positional(&current, &next);
            if merged.columns == current.columns {
                current = Relation {
                    node: next.node,
                    ..merged
                };
                break;
            }
            current = Relation {
                node: next.node,
                ..merged
            };
        }
        Ok(current)
    }

    fn eval_set_expr(
        &mut self,
        body: &SetExpr,
        parent: Option<&Scope>,
        label: &str,
    ) -> R<Relation> {
        match body {
            SetExpr::Select(select) => self.eval_select(select, parent, label),
            SetExpr::Query(query) => self.eval_query(query, parent, label),
            SetExpr::From(items) => {
                let node = self.new_node();
                let mut scope = Scope::new(parent);
                let mut select_node = SelectNode::default();
                for twj in items {
                    self.add_from(&mut scope, &mut select_node, twj)?;
                }
                let (columns, opaque, values) =
                    self.expand_star(&scope, None, &WildcardOptions::default())?;
                select_node.values = values;
                self.nodes[node] = FilterNode::Select(select_node);
                Ok(Relation {
                    columns,
                    opaque,
                    kind: RelationKind::Table,
                    node: Some(node),
                })
            }
            SetExpr::SetOperation { .. } => self.eval_set_operation(body, parent, label),
        }
    }

    fn eval_set_operation(
        &mut self,
        body: &SetExpr,
        parent: Option<&Scope>,
        label: &str,
    ) -> R<Relation> {
        // flatten the left-deep chain: (((a op b) op c) ...)
        let mut chain: Vec<(&SetExpr, Option<SetStep>)> = Vec::new();
        let mut current = body;
        while let SetExpr::SetOperation {
            op,
            corresponding,
            mode,
            left,
            right,
            ..
        } = current
        {
            chain.push((right, Some((*op, corresponding.as_ref(), *mode))));
            current = left;
        }
        chain.push((current, None));
        chain.reverse();

        let mut branches: Vec<Relation> = Vec::new();
        let mut node_branches = Vec::new();
        for (index, (expr, op)) in chain.iter().enumerate() {
            let branch_label = format!("{label} branch {}", index + 1);
            let relation = self.eval_set_expr(expr, parent, &branch_label)?;
            if let Some(node) = relation.node {
                let excluding = matches!(op, Some((SetOperator::Except, _, _)));
                node_branches.push((node, excluding));
            }
            branches.push(relation);
        }
        let node = self.new_node();
        self.nodes[node] = FilterNode::SetOp(node_branches);

        let mut result = branches[0].clone();
        for column in &mut result.columns {
            column.transform = Transform::Union;
        }
        for (index, (_, op)) in chain.iter().enumerate().skip(1) {
            let (op, corresponding, mode) = op.expect("branch after the first has an operator");
            let branch = &branches[index];
            result = match corresponding {
                Some(Corresponding::ByName(on)) => {
                    self.combine_by_name(result, branch, op, on, mode)
                }
                Some(Corresponding::Corresponding { strict, by }) => {
                    // a plain CORRESPONDING keeps the columns every branch has (INNER)
                    let mode = match (strict, mode) {
                        (false, None) => Some(SetOpMode::Inner),
                        (_, mode) => mode,
                    };
                    self.combine_by_name(result, branch, op, by, mode)
                }
                None => self.combine_positional(result, branch, op),
            };
        }
        if branches.iter().any(|b| b.opaque.is_some()) {
            for branch in &branches {
                if let Some(opaque) = &branch.opaque {
                    self.star_branch_tables
                        .extend(opaque.tables.iter().cloned());
                }
            }
            for column in &mut result.columns {
                column
                    .unknown
                    .get_or_insert_with(|| "unexpanded_star".to_string());
            }
        }
        result.node = Some(node);
        result.kind = RelationKind::Table;
        Ok(result)
    }

    fn combine_positional(
        &mut self,
        mut left: Relation,
        right: &Relation,
        op: SetOperator,
    ) -> Relation {
        // An incomplete source list says nothing about the positions of the known columns.
        if left.opaque.as_ref().is_some_and(|o| o.partial_schema)
            || right.opaque.as_ref().is_some_and(|o| o.partial_schema)
        {
            // EXCEPT always uses the right values to decide which rows survive. For
            // other operators keep the impact uncertain without inventing a mapping
            // from every right-hand value to every named output.
            let reads = right.columns.iter().flat_map(|c| &c.sources);
            if op == SetOperator::Except {
                self.conditions.extend(reads.cloned());
            } else {
                self.star_branch_tables
                    .extend(reads.map(|r| r.table.clone()));
            }
            if left.opaque.is_some() {
                left.opaque = merge_opaque(left.opaque, right.opaque.clone());
            }
            return left;
        }
        let width = left.columns.len();
        for (index, column) in left.columns.iter_mut().enumerate() {
            column.transform = Transform::Union;
            match right.columns.get(index) {
                Some(other) => {
                    if op == SetOperator::Except {
                        self.conditions.extend(other.sources.iter().cloned());
                    } else {
                        column.sources.extend(other.sources.iter().cloned());
                    }
                    if column.unknown.is_none() {
                        column.unknown = other.unknown.clone();
                    }
                }
                None if right.opaque.is_none() => {
                    column
                        .unknown
                        .get_or_insert_with(|| "set_operation_width".to_string());
                }
                None => {}
            }
        }
        if right.opaque.is_none() && right.columns.len() > width && left.opaque.is_none() {
            for column in &mut left.columns {
                column
                    .unknown
                    .get_or_insert_with(|| "set_operation_width".to_string());
            }
        }
        if left.opaque.is_none() {
            left.opaque = right.opaque.clone().filter(|_| left.columns.is_empty());
        }
        left
    }

    fn combine_by_name(
        &mut self,
        left: Relation,
        right: &Relation,
        op: SetOperator,
        on: &[Ident],
        mode: Option<SetOpMode>,
    ) -> Relation {
        let mut names: Vec<String> = if !on.is_empty() {
            on.iter().map(|i| i.value.clone()).collect()
        } else {
            match mode {
                Some(SetOpMode::Full) => {
                    let mut all: Vec<String> =
                        left.columns.iter().map(|c| c.name.clone()).collect();
                    for c in &right.columns {
                        if !all.iter().any(|n| n.eq_ignore_ascii_case(&c.name)) {
                            all.push(c.name.clone());
                        }
                    }
                    all
                }
                Some(SetOpMode::Inner) => left
                    .columns
                    .iter()
                    .filter(|c| right.column(&c.name).is_some())
                    .map(|c| c.name.clone())
                    .collect(),
                _ => left.columns.iter().map(|c| c.name.clone()).collect(),
            }
        };
        names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        let mut columns = Vec::new();
        for name in names {
            let mut column = RelCol {
                name: name.clone(),
                sources: BTreeSet::new(),
                transform: Transform::Union,
                unknown: None,
            };
            let mut found = false;
            for (side, relation) in [(0, &left), (1, right)] {
                match relation.column(&name) {
                    Some(c) => {
                        found = true;
                        if side == 1 && op == SetOperator::Except {
                            self.conditions.extend(c.sources.iter().cloned());
                        } else {
                            column.sources.extend(c.sources.iter().cloned());
                        }
                        if column.unknown.is_none() {
                            column.unknown = c.unknown.clone();
                        }
                    }
                    None if relation.opaque.is_some() => {
                        column
                            .unknown
                            .get_or_insert_with(|| "unexpanded_star".to_string());
                    }
                    None => {}
                }
            }
            if !found {
                column
                    .unknown
                    .get_or_insert_with(|| "by_name_set_operation".to_string());
            }
            columns.push(column);
        }
        Relation {
            columns,
            opaque: merge_opaque(left.opaque, right.opaque.clone()),
            kind: RelationKind::Table,
            node: None,
        }
    }

    // -------------------------------------------------------------- selects

    fn eval_select(&mut self, select: &Select, parent: Option<&Scope>, label: &str) -> R<Relation> {
        self.tick()?;
        let _ = label;
        let node = self.new_node();
        let mut scope = Scope::new(parent);
        let mut select_node = SelectNode::default();
        for twj in &select.from {
            self.add_from(&mut scope, &mut select_node, twj)?;
        }
        if let Some(condition) = &select.where_clause {
            self.add_condition(
                &scope,
                &mut select_node,
                FilterKind::Where,
                condition,
                None,
                true,
            )?;
        }
        let (columns, opaque, values) = self.project(&scope, &select.projection)?;
        scope.aliases = columns.clone();
        match &select.group_by {
            Some(GroupBy::Items(items)) => {
                for item in items {
                    self.group_item(&scope, item)?;
                }
            }
            Some(GroupBy::All) | None => {}
        }
        if let Some(having) = &select.having {
            self.add_condition(
                &scope,
                &mut select_node,
                FilterKind::Having,
                having,
                None,
                true,
            )?;
        }
        if let Some(qualify) = &select.qualify {
            self.add_condition(
                &scope,
                &mut select_node,
                FilterKind::Qualify,
                qualify,
                None,
                true,
            )?;
        }
        for window in &select.window {
            self.window_reads(&scope, &window.spec)?;
        }
        if select.distinct {
            for column in &columns {
                self.conditions.extend(column.sources.iter().cloned());
            }
        }
        select_node.values = values;
        self.nodes[node] = FilterNode::Select(select_node);
        let value_table = select.select_as == Some(SelectAs::Value) && columns.len() == 1;
        Ok(Relation {
            columns,
            opaque,
            kind: if value_table {
                RelationKind::Value
            } else {
                RelationKind::Table
            },
            node: Some(node),
        })
    }

    fn group_item(&mut self, scope: &Scope, item: &GroupByItem) -> R<()> {
        match item {
            GroupByItem::Expr(expr) => {
                if matches!(expr.unnested(), Expr::Literal(Literal::Int(_))) {
                    return Ok(()); // GROUP BY 1: a select-list column, already read
                }
                self.condition_reads(scope, expr)?;
            }
            GroupByItem::Rollup(exprs) | GroupByItem::Cube(exprs) => {
                for expr in exprs {
                    self.condition_reads(scope, expr)?;
                }
            }
            GroupByItem::GroupingSets(items) => {
                for inner in items {
                    self.group_item(scope, inner)?;
                }
            }
            GroupByItem::Empty => {}
        }
        Ok(())
    }

    fn window_reads(&mut self, scope: &Scope, spec: &WindowSpec) -> R<()> {
        for expr in &spec.partition_by {
            self.condition_reads(scope, expr)?;
        }
        for order in &spec.order_by {
            self.condition_reads(scope, &order.expr)?;
        }
        Ok(())
    }

    /// Evaluate an expression whose columns decide rows (grouping, ordering): reads only.
    fn condition_reads(&mut self, scope: &Scope, expr: &Expr) -> R<ExprInfo> {
        self.push_frame();
        let info = self.eval_expr(scope, expr);
        let reads = self.pop_frame();
        self.conditions.extend(reads);
        info
    }

    fn add_condition(
        &mut self,
        scope: &Scope,
        node: &mut SelectNode,
        kind: FilterKind,
        expr: &Expr,
        join: Option<usize>,
        split: bool,
    ) -> R<()> {
        let parts: Vec<&Expr> = if split { conjuncts(expr) } else { vec![expr] };
        for part in parts {
            let part_kind = match (kind, part.unnested()) {
                (FilterKind::Join, _) => FilterKind::Join,
                (_, Expr::Exists(_)) => FilterKind::Exists,
                (
                    _,
                    Expr::UnaryOp {
                        op: UnaryOperator::Not,
                        expr: inner,
                    },
                ) if matches!(inner.unnested(), Expr::Exists(_)) => FilterKind::Exists,
                (_, Expr::InSubquery { .. }) => FilterKind::InSubquery,
                (k, _) => k,
            };
            self.push_frame();
            let info = self.eval_expr(scope, part)?;
            let reads = self.pop_frame();
            self.conditions.extend(reads.iter().cloned());
            node.conditions.push(RawFilter {
                kind: part_kind,
                condition: expr_to_sql(part),
                columns: reads,
                complete: info.unknown.is_none(),
                join,
            });
        }
        Ok(())
    }

    fn add_from(
        &mut self,
        scope: &mut Scope,
        node: &mut SelectNode,
        twj: &TableWithJoins,
    ) -> R<()> {
        self.add_factor(scope, node, &twj.relation, None)?;
        for join in &twj.joins {
            let left: Vec<usize> = (0..scope.items.len()).collect();
            self.add_factor(scope, node, &join.relation, Some(join.kind))?;
            let source_index = node.sources.len().saturating_sub(1);
            let right = scope.items.len().saturating_sub(1);
            match &join.constraint {
                JoinConstraint::On(condition) => {
                    self.add_condition(
                        scope,
                        node,
                        FilterKind::Join,
                        condition,
                        Some(source_index),
                        false,
                    )?;
                }
                JoinConstraint::Using(names) => {
                    self.add_using(
                        scope,
                        node,
                        names.iter().map(|n| n.value.clone()).collect(),
                        &left,
                        right,
                        join.kind,
                        source_index,
                    );
                }
                JoinConstraint::None if join.natural => {
                    let right_names: Vec<String> = scope.items[right]
                        .relation
                        .columns
                        .iter()
                        .map(|c| c.name.clone())
                        .collect();
                    let common: Vec<String> = right_names
                        .into_iter()
                        .filter(|name| {
                            left.iter()
                                .any(|&i| scope.items[i].relation.column(name).is_some())
                        })
                        .collect();
                    self.add_using(scope, node, common, &left, right, join.kind, source_index);
                }
                JoinConstraint::None => {}
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn add_using(
        &mut self,
        scope: &mut Scope,
        node: &mut SelectNode,
        names: Vec<String>,
        left: &[usize],
        right: usize,
        kind: JoinKind,
        source_index: usize,
    ) {
        let mut reads = BTreeSet::new();
        let mut complete = true;
        for name in &names {
            let mut found = false;
            for &index in left.iter().chain(std::iter::once(&right)) {
                if let Some(c) = column_of(&scope.items[index].relation, name) {
                    found = true;
                    reads.extend(c.sources.iter().cloned());
                    complete &= c.unknown.is_none();
                }
            }
            complete &= found;
            scope.using.push(UsingCol {
                name: name.clone(),
                left: left.to_vec(),
                right,
                kind,
            });
        }
        self.note_reads(&reads);
        self.conditions.extend(reads.iter().cloned());
        node.conditions.push(RawFilter {
            kind: FilterKind::Join,
            condition: format!("USING ({})", names.join(", ")),
            columns: reads,
            complete,
            join: Some(source_index),
        });
    }

    fn add_factor(
        &mut self,
        scope: &mut Scope,
        node: &mut SelectNode,
        factor: &TableFactor,
        join: Option<JoinKind>,
    ) -> R<()> {
        match factor {
            TableFactor::Table {
                name,
                alias,
                system_time,
                ..
            } => {
                let table = name.table_name();
                let alias_name = alias
                    .as_ref()
                    .map(|a| a.value.clone())
                    .unwrap_or_else(|| table.name.clone());
                if table.project.is_none() && table.dataset.is_none() {
                    if let Some(relation) = self.lookup_cte(&table.name) {
                        node.sources.push(SourceLink {
                            alias: alias_name.clone(),
                            join,
                            node: relation.node,
                            label: table.name.clone(),
                        });
                        scope.items.push(Item {
                            alias: Some(alias_name),
                            relation,
                            base: None,
                        });
                        return Ok(());
                    }
                }
                let key = self.catalog.resolve(&table);
                self.note_table(&table, key.as_deref());
                let owner = key.unwrap_or_else(|| table.dotted());
                let relation = match self.catalog.columns(&owner) {
                    Some(columns) if !columns.iter().any(|c| c == "*") => Relation {
                        columns: columns.iter().map(|c| RelCol::base(&owner, c)).collect(),
                        ..Relation::default()
                    },
                    Some(columns) => Relation {
                        columns: columns
                            .iter()
                            .filter(|c| c.as_str() != "*")
                            .map(|c| RelCol::base(&owner, c))
                            .collect(),
                        opaque: Some(Opaque {
                            reason: "unexpanded_star".to_string(),
                            tables: vec![owner.clone()],
                            partial_schema: true,
                        }),
                        ..Relation::default()
                    },
                    None if self.catalog.missing(&owner) => {
                        self.missing_tables.insert(owner.clone());
                        Relation::opaque(MISSING_TABLE, vec![owner.clone()])
                    }
                    None => Relation::opaque("unexpanded_star", vec![owner.clone()]),
                };
                if let Some(time) = system_time {
                    self.condition_reads(scope, time)?;
                }
                node.sources.push(SourceLink {
                    alias: alias_name.clone(),
                    join,
                    node: None,
                    label: alias_name.clone(),
                });
                scope.items.push(Item {
                    alias: Some(alias_name),
                    relation,
                    base: Some(owner),
                });
            }
            TableFactor::Derived {
                subquery, alias, ..
            } => {
                let alias_name = alias.as_ref().map(|a| a.value.clone());
                let label = match &alias_name {
                    Some(a) => format!("subquery {a}"),
                    None => "subquery".to_string(),
                };
                let relation = self.eval_query(subquery, scope.parent, &label)?;
                node.sources.push(SourceLink {
                    alias: alias_name.clone().unwrap_or_default(),
                    join,
                    node: relation.node,
                    label,
                });
                scope.items.push(Item {
                    alias: alias_name,
                    relation,
                    base: None,
                });
            }
            TableFactor::Unnest {
                array,
                alias,
                with_offset,
            } => {
                let info = self.condition_reads(scope, array)?;
                let name = alias
                    .as_ref()
                    .map(|a| a.value.clone())
                    .or_else(|| array.implicit_name())
                    .unwrap_or_else(|| "unnest".to_string());
                let transform = if info.sources.is_empty() {
                    Transform::Literal
                } else if info.single {
                    Transform::Passthrough
                } else {
                    Transform::Computed
                };
                node.sources.push(SourceLink {
                    alias: name.clone(),
                    join,
                    node: None,
                    label: name.clone(),
                });
                scope.items.push(Item {
                    alias: Some(name.clone()),
                    relation: Relation {
                        columns: vec![RelCol {
                            name,
                            sources: info.sources,
                            transform,
                            unknown: info.unknown,
                        }],
                        opaque: None,
                        kind: RelationKind::Unnest(unnest_fields(array)),
                        node: None,
                    },
                    base: None,
                });
                if let Some(offset) = with_offset {
                    let offset_name = offset
                        .as_ref()
                        .map(|a| a.value.clone())
                        .unwrap_or_else(|| "offset".to_string());
                    scope.items.push(Item {
                        alias: Some(offset_name.clone()),
                        relation: Relation {
                            columns: vec![RelCol {
                                name: offset_name,
                                sources: BTreeSet::new(),
                                transform: Transform::Literal,
                                unknown: None,
                            }],
                            opaque: None,
                            kind: RelationKind::Value,
                            node: None,
                        },
                        base: None,
                    });
                }
            }
            TableFactor::TableFunction { function, alias } => {
                self.function_calls += 1;
                for arg in &function.args {
                    match arg {
                        FunctionArg::Table(name) => {
                            let table = name.table_name();
                            let key = self.catalog.resolve(&table);
                            self.note_table(&table, key.as_deref());
                        }
                        FunctionArg::Expr(expr) => {
                            self.condition_reads(scope, expr)?;
                        }
                        FunctionArg::Wildcard | FunctionArg::Model(_) => {}
                    }
                }
                let alias_name = alias
                    .as_ref()
                    .map(|a| a.value.clone())
                    .unwrap_or_else(|| function.name.base_name());
                node.sources.push(SourceLink {
                    alias: alias_name.clone(),
                    join,
                    node: None,
                    label: alias_name.clone(),
                });
                scope.items.push(Item {
                    alias: Some(alias_name),
                    relation: Relation::opaque("table_function", Vec::new()),
                    base: None,
                });
            }
            TableFactor::NestedJoin { table, alias } => {
                let mut inner = Scope::new(scope.parent);
                let mut inner_node = SelectNode::default();
                self.add_from(&mut inner, &mut inner_node, table)?;
                let inner_id = self.new_node();
                match alias {
                    Some(a) => {
                        let (columns, opaque, values) =
                            self.expand_star(&inner, None, &WildcardOptions::default())?;
                        inner_node.values = values;
                        self.nodes[inner_id] = FilterNode::Select(inner_node);
                        node.sources.push(SourceLink {
                            alias: a.value.clone(),
                            join,
                            node: Some(inner_id),
                            label: format!("subquery {}", a.value),
                        });
                        scope.items.push(Item {
                            alias: Some(a.value.clone()),
                            relation: Relation {
                                columns,
                                opaque,
                                kind: RelationKind::Table,
                                node: Some(inner_id),
                            },
                            base: None,
                        });
                    }
                    None => {
                        self.nodes[inner_id] = FilterNode::Select(inner_node);
                        node.sources.push(SourceLink {
                            alias: String::new(),
                            join,
                            node: Some(inner_id),
                            label: "join".to_string(),
                        });
                        let offset = scope.items.len();
                        scope.items.extend(inner.items);
                        for mut using in inner.using {
                            using.left = using.left.iter().map(|i| i + offset).collect();
                            using.right += offset;
                            scope.using.push(using);
                        }
                    }
                }
            }
            TableFactor::Pivot {
                table,
                aggregates,
                value_column,
                values,
                alias,
            } => {
                let mut inner = Scope::new(scope.parent);
                let mut inner_node = SelectNode::default();
                self.add_factor(&mut inner, &mut inner_node, table, None)?;
                let mut used: HashSet<String> = HashSet::new();
                collect_column_names(value_column, &mut used);
                for aggregate in aggregates {
                    collect_column_names(&aggregate.expr, &mut used);
                }
                let value_info = self.condition_reads(&inner, value_column)?;
                let mut agg_infos = Vec::new();
                for aggregate in aggregates {
                    let info = self.eval_expr(&inner, &aggregate.expr)?;
                    agg_infos.push((aggregate.alias.as_ref().map(|a| a.value.clone()), info));
                }
                let input = inner
                    .items
                    .first()
                    .map(|i| i.relation.clone())
                    .unwrap_or_default();
                let mut columns: Vec<RelCol> = input
                    .columns
                    .iter()
                    .filter(|c| !used.contains(&c.name.to_lowercase()))
                    .cloned()
                    .collect();
                for value in values {
                    let value_name = value
                        .alias
                        .as_ref()
                        .map(|a| a.value.clone())
                        .unwrap_or_else(|| literal_name(&value.expr));
                    for (agg_alias, info) in &agg_infos {
                        let name = match agg_alias {
                            Some(a) if !(agg_infos.len() == 1 && a.is_empty()) => {
                                format!("{a}_{value_name}")
                            }
                            _ => value_name.clone(),
                        };
                        let mut sources = info.sources.clone();
                        sources.extend(value_info.sources.iter().cloned());
                        columns.push(RelCol {
                            name,
                            sources,
                            transform: Transform::Aggregated.max(info.inherited),
                            unknown: info.unknown.clone().or_else(|| value_info.unknown.clone()),
                        });
                    }
                }
                let inner_id = self.new_node();
                self.nodes[inner_id] = FilterNode::Select(inner_node);
                let alias_name = alias.as_ref().map(|a| a.value.clone());
                node.sources.push(SourceLink {
                    alias: alias_name.clone().unwrap_or_default(),
                    join,
                    node: Some(inner_id),
                    label: "pivot".to_string(),
                });
                scope.items.push(Item {
                    alias: alias_name,
                    relation: Relation {
                        columns,
                        opaque: input.opaque.clone(),
                        kind: RelationKind::Table,
                        node: Some(inner_id),
                    },
                    base: None,
                });
            }
            TableFactor::Unpivot {
                table,
                value_columns,
                name_column,
                columns: groups,
                alias,
                ..
            } => {
                let mut inner = Scope::new(scope.parent);
                let mut inner_node = SelectNode::default();
                self.add_factor(&mut inner, &mut inner_node, table, None)?;
                let input = inner
                    .items
                    .first()
                    .map(|i| i.relation.clone())
                    .unwrap_or_default();
                let unpivoted: Vec<&Ident> = groups.iter().flat_map(|g| g.columns.iter()).collect();
                let mut columns: Vec<RelCol> = input
                    .columns
                    .iter()
                    .filter(|c| !unpivoted.iter().any(|u| u.matches(&c.name)))
                    .cloned()
                    .collect();
                for (position, value_column) in value_columns.iter().enumerate() {
                    let mut sources = BTreeSet::new();
                    let mut unknown = None;
                    for group in groups {
                        if let Some(name) = group.columns.get(position) {
                            match column_of(&input, &name.value) {
                                Some(c) => {
                                    sources.extend(c.sources.iter().cloned());
                                    unknown = unknown.or(c.unknown.clone());
                                }
                                None => unknown = unknown.or(Some("unknown_column".to_string())),
                            }
                        }
                    }
                    self.note_reads(&sources);
                    columns.push(RelCol {
                        name: value_column.value.clone(),
                        sources,
                        transform: Transform::Computed,
                        unknown,
                    });
                }
                columns.push(RelCol {
                    name: name_column.value.clone(),
                    sources: BTreeSet::new(),
                    transform: Transform::Literal,
                    unknown: None,
                });
                let inner_id = self.new_node();
                self.nodes[inner_id] = FilterNode::Select(inner_node);
                let alias_name = alias.as_ref().map(|a| a.value.clone());
                node.sources.push(SourceLink {
                    alias: alias_name.clone().unwrap_or_default(),
                    join,
                    node: Some(inner_id),
                    label: "unpivot".to_string(),
                });
                scope.items.push(Item {
                    alias: alias_name,
                    relation: Relation {
                        columns,
                        opaque: input.opaque.clone(),
                        kind: RelationKind::Table,
                        node: Some(inner_id),
                    },
                    base: None,
                });
            }
            TableFactor::MatchRecognize { table, spec, alias } => {
                let mut inner = Scope::new(scope.parent);
                let mut inner_node = SelectNode::default();
                self.add_factor(&mut inner, &mut inner_node, table, None)?;
                let input = inner
                    .items
                    .first()
                    .map(|i| i.relation.clone())
                    .unwrap_or_default();
                // pattern variables range over the input's rows: `up.a` reads column a. A variable named like a
                // column or the input's alias could be read either way, so its measures are not traced.
                let variables: Vec<String> = spec
                    .variables()
                    .iter()
                    .map(|v| v.value.to_lowercase())
                    .collect();
                let shadowed = variables.iter().any(|v| {
                    column_of(&input, v).is_some()
                        || inner.items.iter().any(|i| {
                            i.alias
                                .as_deref()
                                .is_some_and(|a| a.eq_ignore_ascii_case(v))
                        })
                });
                let strip = |e: &Expr| -> Expr {
                    let mut e = e.clone();
                    kumosql_sql::walk_expr_mut(&mut e, false, &mut |x: &mut Expr| {
                        if let Expr::CompoundIdentifier(parts) = x {
                            if parts.len() >= 2
                                && variables.contains(&parts[0].value.to_lowercase())
                            {
                                let rest: Vec<Ident> = parts[1..].to_vec();
                                *x = if rest.len() == 1 {
                                    Expr::Identifier(rest[0].clone())
                                } else {
                                    Expr::CompoundIdentifier(rest)
                                };
                            }
                        }
                    });
                    e
                };
                let mut columns = Vec::new();
                for p in &spec.partition_by {
                    let info = self.eval_expr(&inner, p)?;
                    let name = p.implicit_name().unwrap_or_default();
                    columns.push(RelCol {
                        name,
                        sources: info.sources.clone(),
                        transform: info.inherited,
                        unknown: info.unknown.clone().or_else(|| {
                            (!info.single).then(|| "match_recognize_partition".to_string())
                        }),
                    });
                }
                if !shadowed {
                    for o in &spec.order_by {
                        self.condition_reads(&inner, &strip(&o.expr))?;
                    }
                    for (_, condition) in &spec.define {
                        self.condition_reads(&inner, &strip(condition))?;
                    }
                }
                for (measure, name) in &spec.measures {
                    if shadowed {
                        columns.push(RelCol {
                            name: name.value.clone(),
                            sources: BTreeSet::new(),
                            transform: Transform::Aggregated,
                            unknown: Some("pattern_variable_shadows_column".to_string()),
                        });
                        continue;
                    }
                    let info = self.eval_expr(&inner, &strip(measure))?;
                    columns.push(RelCol {
                        name: name.value.clone(),
                        sources: info.sources,
                        transform: Transform::Aggregated.max(info.inherited),
                        unknown: info.unknown,
                    });
                }
                let inner_id = self.new_node();
                self.nodes[inner_id] = FilterNode::Select(inner_node);
                let alias_name = alias.as_ref().map(|a| a.value.clone());
                node.sources.push(SourceLink {
                    alias: alias_name.clone().unwrap_or_default(),
                    join,
                    node: Some(inner_id),
                    label: "match_recognize".to_string(),
                });
                scope.items.push(Item {
                    alias: alias_name,
                    relation: Relation {
                        columns,
                        opaque: input.opaque.clone(),
                        kind: RelationKind::Table,
                        node: Some(inner_id),
                    },
                    base: None,
                });
            }
            TableFactor::Align { table, spec, alias } => {
                let mut inner = Scope::new(scope.parent);
                let mut inner_node = SelectNode::default();
                self.add_factor(&mut inner, &mut inner_node, table, None)?;
                let input = inner
                    .items
                    .first()
                    .map(|i| i.relation.clone())
                    .unwrap_or_default();
                let mut columns = Vec::new();
                for p in &spec.partition_by {
                    let info = self.eval_expr(&inner, &p.expr)?;
                    let name = p
                        .alias
                        .as_ref()
                        .map(|a| a.value.clone())
                        .or_else(|| p.expr.implicit_name())
                        .unwrap_or_default();
                    columns.push(RelCol {
                        name,
                        sources: info.sources,
                        transform: info.inherited,
                        unknown: info.unknown,
                    });
                }
                for m in &spec.metrics {
                    // a metric may name a PARTITION BY alias or the aligned timestamp, which the input does not have
                    let info = self.eval_expr(&inner, &m.expr)?;
                    let name = m
                        .alias
                        .as_ref()
                        .map(|a| a.value.clone())
                        .or_else(|| m.expr.implicit_name())
                        .unwrap_or_default();
                    columns.push(RelCol {
                        name,
                        sources: info.sources,
                        transform: Transform::Aggregated.max(info.inherited),
                        unknown: info.unknown,
                    });
                }
                let stamp = spec
                    .timestamp
                    .as_ref()
                    .map(|t| t.value.clone())
                    .unwrap_or_else(|| "timestamp".to_string());
                let (sources, unknown) = match column_of(&input, &stamp) {
                    Some(c) => (c.sources.clone(), c.unknown.clone()),
                    None => (BTreeSet::new(), Some("unknown_column".to_string())),
                };
                self.note_reads(&sources);
                columns.push(RelCol {
                    name: spec.output_timestamp_name(),
                    sources,
                    transform: Transform::Computed,
                    unknown,
                });
                let inner_id = self.new_node();
                self.nodes[inner_id] = FilterNode::Select(inner_node);
                let alias_name = alias.as_ref().map(|a| a.value.clone());
                node.sources.push(SourceLink {
                    alias: alias_name.clone().unwrap_or_default(),
                    join,
                    node: Some(inner_id),
                    label: "align".to_string(),
                });
                scope.items.push(Item {
                    alias: alias_name,
                    relation: Relation {
                        columns,
                        opaque: input.opaque.clone(),
                        kind: RelationKind::Table,
                        node: Some(inner_id),
                    },
                    base: None,
                });
            }
        }
        Ok(())
    }

    // -------------------------------------------------------------- projection

    #[allow(clippy::type_complexity)]
    fn project(
        &mut self,
        scope: &Scope,
        items: &[SelectItem],
    ) -> R<(Vec<RelCol>, Option<Opaque>, Vec<ValueLink>)> {
        let mut columns = Vec::new();
        let mut values = Vec::new();
        let mut opaque: Option<Opaque> = None;
        let mut unnamed = 0usize;
        for item in items {
            match item {
                SelectItem::Expr { expr, alias } => {
                    self.links = Some(ValueLink::default());
                    let info = self.eval_expr(scope, expr)?;
                    let mut link = self.links.take().unwrap_or_default();
                    let name = match alias {
                        Some(a) => a.value.clone(),
                        None => match expr.implicit_name() {
                            Some(n) => n,
                            None => {
                                let n = format!("f{unnamed}_");
                                unnamed += 1;
                                n
                            }
                        },
                    };
                    let implicit = expr.implicit_name();
                    link.name = name.clone();
                    values.push(link);
                    columns.push(column_from(name, implicit.as_deref(), info));
                }
                SelectItem::Wildcard(options) => {
                    let (cols, star, links) = self.expand_star(scope, None, options)?;
                    columns.extend(cols);
                    values.extend(links);
                    opaque = merge_opaque(opaque, star);
                }
                SelectItem::QualifiedWildcard { qualifier, options } => {
                    let alias = match qualifier.unnested() {
                        Expr::Identifier(i) => Some(i.value.clone()),
                        _ => None,
                    };
                    let item = alias.as_deref().and_then(|a| find_item(scope, a));
                    match item {
                        Some(found) => {
                            let found = found.clone();
                            let (cols, star, links) =
                                self.expand_star(scope, Some(&found), options)?;
                            columns.extend(cols);
                            values.extend(links);
                            opaque = merge_opaque(opaque, star);
                        }
                        None => {
                            // `struct_column.*`, `(expr).*`: the struct's fields are not known here
                            let info = self.eval_expr(scope, qualifier)?;
                            let tables: Vec<String> = info
                                .sources
                                .iter()
                                .map(|s| s.table.clone())
                                .collect::<BTreeSet<_>>()
                                .into_iter()
                                .collect();
                            self.star_tables.extend(tables.iter().cloned());
                            opaque = merge_opaque(
                                opaque,
                                Some(Opaque {
                                    reason: "unexpanded_star".to_string(),
                                    tables,
                                    partial_schema: false,
                                }),
                            );
                        }
                    }
                }
            }
        }
        Ok((columns, opaque, values))
    }

    /// `*` (or `alias.*` with `only`) over the scope's inputs.
    #[allow(clippy::type_complexity)]
    fn expand_star(
        &mut self,
        scope: &Scope,
        only: Option<&Item>,
        options: &WildcardOptions,
    ) -> R<(Vec<RelCol>, Option<Opaque>, Vec<ValueLink>)> {
        let excepted: Vec<String> = options.except.iter().map(|i| i.value.clone()).collect();
        let mut columns: Vec<RelCol> = Vec::new();
        let mut links: Vec<ValueLink> = Vec::new();
        let mut opaque: Option<Opaque> = None;
        let items: Vec<&Item> = match only {
            Some(item) => vec![item],
            None => scope.items.iter().collect(),
        };
        let mut using_names: Vec<String> = Vec::new();
        if only.is_none() {
            for using in &scope.using {
                if using_names
                    .iter()
                    .any(|n| n.eq_ignore_ascii_case(&using.name))
                {
                    continue;
                }
                using_names.push(using.name.clone());
                let resolved = self.resolve_using(scope, using);
                columns.push(RelCol {
                    name: using.name.clone(),
                    sources: resolved.sources,
                    transform: resolved.transform,
                    unknown: resolved.unknown,
                });
                links.push(ValueLink {
                    name: using.name.clone(),
                    ..ValueLink::default()
                });
            }
        }
        for item in items {
            for column in &item.relation.columns {
                if using_names
                    .iter()
                    .any(|n| n.eq_ignore_ascii_case(&column.name))
                {
                    continue;
                }
                columns.push(column.clone());
                links.push(ValueLink {
                    name: column.name.clone(),
                    subqueries: Vec::new(),
                    derived: item
                        .relation
                        .node
                        .map(|n| vec![(n, column.name.clone())])
                        .unwrap_or_default(),
                });
            }
            if let Some(star) = &item.relation.opaque {
                self.star_tables.extend(star.tables.iter().cloned());
                opaque = merge_opaque(opaque, Some(star.clone()));
            } else if let (Some(base), RelationKind::Table) = (&item.base, &item.relation.kind) {
                self.expanded_stars.insert(base.clone());
            }
        }
        // EXCEPT names are still read; the star drops them
        for name in &excepted {
            let mut found = false;
            columns.retain(|c| {
                let keep = !c.name.eq_ignore_ascii_case(name);
                found |= !keep;
                keep
            });
            links.retain(|l| !l.name.eq_ignore_ascii_case(name));
            let resolved = match only {
                Some(item) => column_of(&item.relation, name).map(|c| c.sources.clone()),
                None => {
                    let r = self.resolve_parts(scope, std::slice::from_ref(name));
                    (r.unknown.is_none() || found).then_some(r.sources)
                }
            };
            if let Some(sources) = resolved {
                self.note_reads(&sources);
            }
        }
        for replace in &options.replace {
            let Some(alias) = &replace.alias else {
                continue;
            };
            self.links = Some(ValueLink::default());
            let info = self.eval_expr(scope, &replace.expr)?;
            let mut link = self.links.take().unwrap_or_default();
            link.name = alias.value.clone();
            let column = column_from(
                alias.value.clone(),
                replace.expr.implicit_name().as_deref(),
                info,
            );
            if let Some(position) = columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(&alias.value))
            {
                columns[position] = column;
                if let Some(l) = links
                    .iter_mut()
                    .find(|l| l.name.eq_ignore_ascii_case(&alias.value))
                {
                    *l = link;
                }
            }
        }
        Ok((columns, opaque, links))
    }

    // -------------------------------------------------------------- pipes

    fn eval_pipes(
        &mut self,
        mut relation: Relation,
        pipes: &[PipeOperator],
        parent: Option<&Scope>,
        label: &str,
    ) -> R<Relation> {
        let mut alias: Option<String> = None;
        for pipe in pipes {
            self.tick()?;
            let node = self.new_node();
            let mut select_node = SelectNode::default();
            let mut scope = Scope::new(parent);
            select_node.sources.push(SourceLink {
                alias: alias.clone().unwrap_or_default(),
                join: None,
                node: relation.node,
                label: label.to_string(),
            });
            scope.items.push(Item {
                alias: alias.clone(),
                relation: relation.clone(),
                base: None,
            });
            let mut next = relation.clone();
            next.node = Some(node);
            match pipe {
                PipeOperator::Where(condition) => {
                    self.add_condition(
                        &scope,
                        &mut select_node,
                        FilterKind::Where,
                        condition,
                        None,
                        true,
                    )?;
                }
                PipeOperator::Select {
                    items, distinct, ..
                } => {
                    let (columns, opaque, values) = self.project(&scope, items)?;
                    if *distinct {
                        for c in &columns {
                            self.conditions.extend(c.sources.iter().cloned());
                        }
                    }
                    next.columns = columns;
                    next.opaque = opaque;
                    select_node.values = values;
                }
                PipeOperator::Extend(items) | PipeOperator::Window(items) => {
                    let (columns, opaque, values) = self.project(&scope, items)?;
                    for column in columns {
                        match next
                            .columns
                            .iter_mut()
                            .find(|c| c.name.eq_ignore_ascii_case(&column.name))
                        {
                            Some(existing) => *existing = column,
                            None => next.columns.push(column),
                        }
                    }
                    next.opaque = merge_opaque(next.opaque, opaque);
                    select_node.values = values;
                }
                PipeOperator::Set(assignments) => {
                    for assignment in assignments {
                        let Some(target) = assignment.target.first() else {
                            continue;
                        };
                        let info = self.eval_expr(&scope, &assignment.value)?;
                        let column = column_from(
                            target.value.clone(),
                            assignment.value.implicit_name().as_deref(),
                            info,
                        );
                        if let Some(existing) =
                            next.columns.iter_mut().find(|c| target.matches(&c.name))
                        {
                            *existing = column;
                        }
                    }
                }
                PipeOperator::Drop(names) => {
                    next.columns
                        .retain(|c| !names.iter().any(|n| n.matches(&c.name)));
                }
                PipeOperator::Rename(pairs) => {
                    for (from, to) in pairs {
                        if let Some(c) = next.columns.iter_mut().find(|c| from.matches(&c.name)) {
                            c.name = to.value.clone();
                            c.transform = c.transform.max(Transform::Rename);
                        }
                    }
                }
                PipeOperator::As(name) => {
                    alias = Some(name.value.clone());
                }
                PipeOperator::Aggregate {
                    items, group_by, ..
                } => {
                    let mut columns = Vec::new();
                    for group in group_by {
                        let info = self.condition_reads(&scope, &group.expr)?;
                        let name = group
                            .alias
                            .as_ref()
                            .map(|a| a.value.clone())
                            .or_else(|| group.expr.implicit_name())
                            .unwrap_or_else(|| format!("f{}_", columns.len()));
                        columns.push(column_from(
                            name,
                            group.expr.implicit_name().as_deref(),
                            info,
                        ));
                    }
                    for (index, item) in items.iter().enumerate() {
                        let info = self.eval_expr(&scope, &item.expr)?;
                        let name = item
                            .alias
                            .as_ref()
                            .map(|a| a.value.clone())
                            .or_else(|| item.expr.implicit_name())
                            .unwrap_or_else(|| format!("f{index}_"));
                        columns.push(column_from(
                            name,
                            item.expr.implicit_name().as_deref(),
                            info,
                        ));
                    }
                    next.columns = columns;
                    next.opaque = None;
                }
                PipeOperator::Join(join) => {
                    self.add_factor(
                        &mut scope,
                        &mut select_node,
                        &join.relation,
                        Some(join.kind),
                    )?;
                    let source_index = select_node.sources.len() - 1;
                    match &join.constraint {
                        JoinConstraint::On(condition) => {
                            self.add_condition(
                                &scope,
                                &mut select_node,
                                FilterKind::Join,
                                condition,
                                Some(source_index),
                                false,
                            )?;
                        }
                        JoinConstraint::Using(names) => {
                            let right = scope.items.len() - 1;
                            self.add_using(
                                &mut scope,
                                &mut select_node,
                                names.iter().map(|n| n.value.clone()).collect(),
                                &[0],
                                right,
                                join.kind,
                                source_index,
                            );
                        }
                        JoinConstraint::None => {}
                    }
                    let (columns, opaque, values) =
                        self.expand_star(&scope, None, &WildcardOptions::default())?;
                    next.columns = columns;
                    next.opaque = opaque;
                    select_node.values = values;
                }
                PipeOperator::OrderBy(orders) => {
                    for order in orders {
                        self.condition_reads(&scope, &order.expr)?;
                    }
                }
                PipeOperator::Limit(_) | PipeOperator::TableSample(_) => {}
                PipeOperator::Distinct => {
                    for c in &next.columns {
                        self.conditions.extend(c.sources.iter().cloned());
                    }
                }
                PipeOperator::SetOperation { op, queries, .. } => {
                    let mut combined = next.clone();
                    for c in &mut combined.columns {
                        c.transform = Transform::Union;
                    }
                    for query in queries {
                        let other = self.eval_query(query, parent, label)?;
                        combined = self.combine_positional(combined, &other, *op);
                    }
                    next.columns = combined.columns;
                    next.opaque = combined.opaque;
                }
                PipeOperator::Assert { condition, payload } => {
                    self.condition_reads(&scope, condition)?;
                    for p in payload {
                        self.condition_reads(&scope, p)?;
                    }
                }
                PipeOperator::Call { .. }
                | PipeOperator::Pivot { .. }
                | PipeOperator::Unpivot { .. }
                | PipeOperator::MatchRecognize { .. }
                | PipeOperator::Align { .. } => {
                    self.function_calls += usize::from(matches!(pipe, PipeOperator::Call { .. }));
                    next = Relation::opaque("pipe_operator", Vec::new());
                    next.node = Some(node);
                }
            }
            self.nodes[node] = FilterNode::Select(select_node);
            relation = next;
        }
        Ok(relation)
    }

    // -------------------------------------------------------------- resolution

    fn resolve_using(&self, scope: &Scope, using: &UsingCol) -> Resolved {
        let left: Vec<RelCol> = using
            .left
            .iter()
            .filter_map(|&i| scope.items.get(i))
            .filter_map(|item| {
                let relation = &item.relation;
                if relation.opaque.as_ref().is_some_and(|o| o.partial_schema) {
                    column_of(relation, &using.name)
                } else {
                    relation.column(&using.name).cloned()
                }
            })
            .collect();
        let right = scope
            .items
            .get(using.right)
            .and_then(|item| column_of(&item.relation, &using.name));
        let mut out = Resolved::default();
        let take = |c: &RelCol, out: &mut Resolved| {
            out.sources.extend(c.sources.iter().cloned());
            out.transform = out.transform.max(c.transform);
            if out.unknown.is_none() {
                out.unknown = c.unknown.clone();
            }
        };
        match using.kind {
            JoinKind::Full => {
                for c in &left {
                    take(c, &mut out);
                }
                if let Some(c) = &right {
                    take(c, &mut out);
                }
                out.transform = out.transform.max(Transform::Computed);
            }
            JoinKind::Right => {
                if let Some(c) = &right {
                    take(c, &mut out);
                }
            }
            _ => {
                if let Some(c) = left.first() {
                    take(c, &mut out);
                } else if let Some(c) = &right {
                    take(c, &mut out);
                }
            }
        }
        out
    }

    fn resolve_parts(&mut self, scope: &Scope, parts: &[String]) -> Resolved {
        let Some(first) = parts.first() else {
            return Resolved::unknown("unresolved_column");
        };
        if let Some((_, local)) = self
            .locals
            .iter()
            .rev()
            .find(|(n, _)| n.eq_ignore_ascii_case(first))
        {
            return match local {
                Some(column) => narrow(column, &parts[1..], None),
                None => Resolved::default(),
            };
        }
        if first.contains("${") {
            return Resolved::unknown("unresolved_template");
        }
        if is_template_token(first) {
            return Resolved::default();
        }
        let mut current = Some(scope);
        let mut crossed_unnest = false;
        while let Some(s) = current {
            if let Some(found) = self.resolve_in(s, parts, crossed_unnest) {
                return found;
            }
            crossed_unnest |= s
                .items
                .iter()
                .any(|i| matches!(i.relation.kind, RelationKind::Unnest(_)));
            current = s.parent;
        }
        if PSEUDO_COLUMNS.iter().any(|p| p.eq_ignore_ascii_case(first)) {
            return Resolved::default();
        }
        Resolved::unknown("unresolved_column")
    }

    fn resolve_in(
        &self,
        scope: &Scope,
        parts: &[String],
        crossed_unnest: bool,
    ) -> Option<Resolved> {
        let first = &parts[0];
        if parts.len() >= 2 {
            if let Some(item) = scope.item_by_alias(first) {
                if item.relation.kind != RelationKind::Table {
                    let column = item.relation.columns.first()?;
                    if let RelationKind::Unnest(Some(fields)) = &item.relation.kind {
                        if !fields.iter().any(|f| f.eq_ignore_ascii_case(&parts[1])) {
                            return Some(Resolved::unknown("unknown_column"));
                        }
                    }
                    return Some(narrow(column, &parts[1..], item.relation.node));
                }
                return Some(match column_of(&item.relation, &parts[1]) {
                    Some(column) => narrow(&column, &parts[2..], item.relation.node),
                    None => missing(item, &parts[1]),
                });
            }
            // qualified by the table's own path: `ds.t.col`, `p.ds.t.col`
            for split in (2..parts.len()).rev() {
                let prefix = parts[..split].join(".").to_lowercase();
                let hit = scope.items.iter().find(|item| {
                    item.base.as_deref().is_some_and(|base| {
                        let base = base.to_lowercase();
                        base == prefix || base.ends_with(&format!(".{prefix}"))
                    })
                });
                if let Some(item) = hit {
                    return Some(match column_of(&item.relation, &parts[split]) {
                        Some(column) => narrow(&column, &parts[split + 1..], item.relation.node),
                        None => missing(item, &parts[split]),
                    });
                }
            }
        }
        if let Some(using) = scope
            .using
            .iter()
            .find(|u| u.name.eq_ignore_ascii_case(first))
        {
            let merged = self.resolve_using(scope, using);
            let column = RelCol {
                name: using.name.clone(),
                sources: merged.sources,
                transform: merged.transform,
                unknown: merged.unknown,
            };
            return Some(narrow(&column, &parts[1..], None));
        }
        let mut hits: Vec<(&RelCol, Option<NodeId>)> = Vec::new();
        let mut open = Vec::new();
        let mut partial_schema = false;
        for item in &scope.items {
            if item.relation.kind != RelationKind::Table {
                let field = matches!(&item.relation.kind, RelationKind::Unnest(Some(fields))
                    if fields.iter().any(|f| f.eq_ignore_ascii_case(first)));
                if field
                    || item
                        .alias
                        .as_deref()
                        .is_some_and(|a| a.eq_ignore_ascii_case(first))
                {
                    if let Some(column) = item.relation.columns.first() {
                        hits.push((column, item.relation.node));
                    }
                }
                continue;
            }
            let star = item.relation.opaque.as_ref();
            partial_schema |= star.is_some_and(|star| star.partial_schema);
            if let Some(column) = item.relation.column(first) {
                hits.push((column, item.relation.node));
            } else if let Some(star) = star {
                open.push(star);
            }
        }
        if hits.len() == 1 && (open.is_empty() || !partial_schema) {
            let (column, node) = hits[0];
            return Some(narrow(column, &parts[1..], node));
        }
        if !hits.is_empty() {
            let mut out = Resolved::default();
            for (column, _) in hits {
                let r = narrow(column, &parts[1..], None);
                out.sources.extend(r.sources);
                out.transform = out.transform.max(r.transform);
            }
            if partial_schema {
                out.sources.extend(open.iter().flat_map(|star| {
                    star.tables.iter().map(|table| {
                        ColumnRef::with_path(table.clone(), first.clone(), parts[1..].to_vec())
                    })
                }));
            }
            out.unknown = Some("ambiguous_column".to_string());
            return Some(out);
        }
        if !open.is_empty() {
            // An unknown outer schema cannot confirm a correlated column. Guessing
            // here would turn a missing or unknown element field into an outer read.
            if crossed_unnest {
                return Some(Resolved::unknown("unresolved_column"));
            }
            let mut out = Resolved::default();
            let mut tables = 0;
            let mut untraceable = false;
            let gone = open.iter().all(|star| star.reason == MISSING_TABLE);
            for star in open {
                if star.tables.is_empty() {
                    untraceable = true;
                }
                for table in &star.tables {
                    tables += 1;
                    out.sources.insert(ColumnRef::with_path(
                        table.clone(),
                        first.clone(),
                        parts[1..].to_vec(),
                    ));
                }
            }
            if untraceable {
                out.unknown = Some("untraceable_source".to_string());
            } else if gone {
                out.unknown = Some(MISSING_TABLE.to_string());
            } else if tables != 1 {
                out.unknown = Some("unresolved_column".to_string());
            } else if partial_schema {
                out.unknown = Some("unexpanded_star".to_string());
            }
            return Some(out);
        }
        if let Some(item) = scope.item_by_alias(first) {
            // the whole row of an input, as a struct
            let mut out = Resolved {
                transform: Transform::Computed,
                ..Resolved::default()
            };
            for column in &item.relation.columns {
                out.sources.extend(column.sources.iter().cloned());
                if out.unknown.is_none() {
                    out.unknown = column.unknown.clone();
                }
            }
            return Some(out);
        }
        if let Some(column) = scope
            .aliases
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(first))
        {
            return Some(narrow(column, &parts[1..], None));
        }
        None
    }

    // -------------------------------------------------------------- expressions

    fn reference(&mut self, scope: &Scope, parts: &[String]) -> ExprInfo {
        let mut resolved = self.resolve_parts(scope, parts);
        if matches!(
            resolved.unknown.as_deref(),
            Some("unknown_column" | "unresolved_column" | "ambiguous_column")
        ) {
            self.unresolved.insert(parts.join(".").to_lowercase());
        }
        self.note_reads(&resolved.sources);
        if matches!(
            resolved.unknown.as_deref(),
            Some("unresolved_column" | "ambiguous_column")
        ) {
            // the name could be a column of several inputs: each one may be read (the reads above stay, so impact
            // and dead-column analysis remain conservative), but none is claimed as the column the value comes from
            resolved.sources.clear();
        }
        if let (Some(link), Some(builder)) = (&resolved.link, self.links.as_mut()) {
            builder.derived.push(link.clone());
        }
        ExprInfo::from_resolved(resolved)
    }

    fn eval_exprs<'e>(
        &mut self,
        scope: &Scope,
        exprs: impl IntoIterator<Item = &'e Expr>,
    ) -> R<ExprInfo> {
        let mut info = ExprInfo::default();
        for expr in exprs {
            let inner = self.eval_expr(scope, expr)?;
            info.merge(inner);
        }
        info.single = false;
        Ok(info)
    }

    fn eval_subquery(
        &mut self,
        scope: &Scope,
        query: &Query,
    ) -> R<(Relation, BTreeSet<ColumnRef>)> {
        self.push_frame();
        let relation = self.eval_query(query, Some(scope), "subquery");
        let reads = self.pop_frame();
        let relation = relation?;
        if let (Some(node), Some(builder)) = (relation.node, self.links.as_mut()) {
            builder.subqueries.push(node);
        }
        Ok((relation, reads))
    }

    fn eval_expr(&mut self, scope: &Scope, expr: &Expr) -> R<ExprInfo> {
        let info = self.eval_expr_inner(scope, expr)?;
        if let Some(probes) = self.probes.as_mut() {
            if matches!(
                expr,
                Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::FieldAccess { .. }
            ) && info.single
            {
                probes.insert(
                    expr_address(expr),
                    Probe {
                        sources: info.sources.clone(),
                        transform: info.inherited,
                        unknown: info.unknown.clone(),
                    },
                );
            }
        }
        Ok(info)
    }

    fn eval_expr_inner(&mut self, scope: &Scope, expr: &Expr) -> R<ExprInfo> {
        Ok(match expr {
            Expr::Identifier(ident) => self.reference(scope, std::slice::from_ref(&ident.value)),
            Expr::CompoundIdentifier(parts) => {
                let parts: Vec<String> = parts.iter().map(|p| p.value.clone()).collect();
                self.reference(scope, &parts)
            }
            Expr::Literal(_) | Expr::Parameter(_) | Expr::Default => ExprInfo::default(),
            Expr::Nested(inner) => self.eval_expr(scope, inner)?,
            Expr::UnaryOp { expr, .. } => self.eval_exprs(scope, [expr.as_ref()])?,
            Expr::BinaryOp { left, right, .. } => {
                self.eval_exprs(scope, [left.as_ref(), right.as_ref()])?
            }
            Expr::IsNull { expr, .. } | Expr::IsBool { expr, .. } => {
                self.eval_exprs(scope, [expr.as_ref()])?
            }
            Expr::IsDistinctFrom { left, right, .. } => {
                self.eval_exprs(scope, [left.as_ref(), right.as_ref()])?
            }
            Expr::InList { expr, list, .. } => {
                self.eval_exprs(scope, std::iter::once(expr.as_ref()).chain(list.iter()))?
            }
            Expr::InSubquery { expr, subquery, .. } => {
                let mut info = self.eval_exprs(scope, [expr.as_ref()])?;
                let (relation, reads) = self.eval_subquery(scope, subquery)?;
                self.conditions.extend(reads);
                if let Some(column) = relation.columns.first() {
                    info.sources.extend(column.sources.iter().cloned());
                    info.inherited = info.inherited.max(column.transform);
                }
                info.columns += 1;
                info.single = false;
                info
            }
            Expr::InUnnest { expr, array, .. } => {
                self.eval_exprs(scope, [expr.as_ref(), array.as_ref()])?
            }
            Expr::Between {
                expr, low, high, ..
            } => self.eval_exprs(scope, [expr.as_ref(), low.as_ref(), high.as_ref()])?,
            Expr::Like { expr, pattern, .. } => {
                self.eval_exprs(scope, [expr.as_ref(), pattern.as_ref()])?
            }
            Expr::LikeQuantified { expr, patterns, .. } => {
                let mut info = self.eval_exprs(scope, [expr.as_ref()])?;
                match patterns {
                    LikePatterns::List(items) => info.merge(self.eval_exprs(scope, items.iter())?),
                    LikePatterns::Unnest(array) => {
                        info.merge(self.eval_exprs(scope, [array.as_ref()])?)
                    }
                    LikePatterns::Subquery(query) => {
                        let (relation, reads) = self.eval_subquery(scope, query)?;
                        self.conditions.extend(reads);
                        if let Some(column) = relation.columns.first() {
                            info.sources.extend(column.sources.iter().cloned());
                        }
                    }
                }
                info.single = false;
                info
            }
            Expr::Case {
                operand,
                branches,
                else_result,
            } => {
                let mut exprs: Vec<&Expr> = Vec::new();
                if let Some(o) = operand {
                    exprs.push(o);
                }
                for branch in branches {
                    exprs.push(&branch.condition);
                    exprs.push(&branch.result);
                }
                if let Some(e) = else_result {
                    exprs.push(e);
                }
                self.eval_exprs(scope, exprs)?
            }
            Expr::Cast {
                expr,
                format,
                time_zone,
                ..
            } => {
                let mut exprs: Vec<&Expr> = vec![expr];
                exprs.extend(format.as_deref());
                exprs.extend(time_zone.as_deref());
                self.eval_exprs(scope, exprs)?
            }
            Expr::Extract {
                part,
                expr,
                time_zone,
            } => {
                let mut exprs: Vec<&Expr> = vec![expr];
                if !matches!(part.unnested(), Expr::Identifier(_)) {
                    exprs.push(part);
                }
                exprs.extend(time_zone.as_deref());
                self.eval_exprs(scope, exprs)?
            }
            Expr::Struct { fields, .. } => {
                self.eval_exprs(scope, fields.iter().map(|f| &f.expr))?
            }
            Expr::Tuple(items) => self.eval_exprs(scope, items.iter())?,
            Expr::Array { elements, .. } => self.eval_exprs(scope, elements.iter())?,
            Expr::ArraySubquery(query) => {
                let (relation, _reads) = self.eval_subquery(scope, query)?;
                let mut info = ExprInfo::default();
                for column in &relation.columns {
                    info.sources.extend(column.sources.iter().cloned());
                    info.inherited = info.inherited.max(column.transform);
                    if info.unknown.is_none() {
                        info.unknown = column.unknown.clone();
                    }
                }
                if relation.opaque.is_some() && info.unknown.is_none() {
                    info.unknown = Some("unexpanded_star".to_string());
                }
                info.columns += relation.columns.len().max(1);
                info
            }
            Expr::Subscript { expr, index, .. } => {
                let mut info = self.eval_exprs(scope, [expr.as_ref(), index.as_ref()])?;
                info.inherited = info.inherited.max(Transform::Computed);
                info
            }
            Expr::FieldAccess { expr: inner, field } => {
                // `(a.b).c` over a plain column path narrows like `a.b.c`
                if let Some(mut parts) = column_path(inner) {
                    parts.push(field.value.clone());
                    self.reference(scope, &parts)
                } else {
                    let mut info = self.eval_expr(scope, inner)?;
                    info.single = false;
                    info
                }
            }
            Expr::Function(function) => self.eval_function(scope, function)?,
            Expr::Subquery(query) => {
                let (relation, reads) = self.eval_subquery(scope, query)?;
                let mut info = ExprInfo::default();
                match relation.columns.first() {
                    Some(column) => {
                        info.sources.extend(column.sources.iter().cloned());
                        info.inherited = info.inherited.max(column.transform);
                        info.unknown = column.unknown.clone();
                    }
                    None => {
                        info.unknown = Some("unexpanded_star".to_string());
                        info.sources = reads;
                    }
                }
                info.columns += 1;
                info
            }
            Expr::Exists(query) => {
                let (_relation, reads) = self.eval_subquery(scope, query)?;
                ExprInfo {
                    columns: reads.len(),
                    sources: reads,
                    inherited: Transform::Computed,
                    ..ExprInfo::default()
                }
            }
            Expr::ScalarWith { bindings, body } => {
                let mark = self.locals.len();
                for (name, value) in bindings {
                    let info = self.eval_expr(scope, value)?;
                    self.locals.push((
                        name.value.clone(),
                        Some(RelCol {
                            name: name.value.clone(),
                            sources: info.sources,
                            transform: info.inherited.max(Transform::Computed),
                            unknown: info.unknown,
                        }),
                    ));
                }
                let info = self.eval_expr(scope, body);
                self.locals.truncate(mark);
                let mut info = info?;
                info.single = false;
                info
            }
            Expr::Lambda { params, body } => {
                let mark = self.locals.len();
                for p in params {
                    self.locals.push((p.value.clone(), None));
                }
                let info = self.eval_expr(scope, body);
                self.locals.truncate(mark);
                let mut info = info?;
                info.single = false;
                info
            }
            Expr::NamedArg { value, .. } => {
                let mut info = self.eval_expr(scope, value)?;
                info.single = false;
                info
            }
        })
    }

    fn eval_function(&mut self, scope: &Scope, function: &Function) -> R<ExprInfo> {
        let mut info = ExprInfo::default();
        let date_part = date_part_position(&function.upper_name());
        for (index, arg) in function.args.iter().enumerate() {
            match arg {
                FunctionArg::Expr(expr) if date_part == Some(index) && is_date_part(expr) => {}
                FunctionArg::Expr(expr) => {
                    let inner = self.eval_expr(scope, expr)?;
                    info.merge(inner);
                }
                FunctionArg::Table(name) => {
                    let table = name.table_name();
                    let key = self.catalog.resolve(&table);
                    self.note_table(&table, key.as_deref());
                }
                FunctionArg::Wildcard | FunctionArg::Model(_) => {}
            }
        }
        for order in &function.order_by {
            info.merge(self.eval_expr(scope, &order.expr)?);
        }
        if let Some(having) = &function.having {
            info.merge(self.eval_expr(scope, &having.expr)?);
        }
        if let Some(limit) = &function.limit {
            info.merge(self.eval_expr(scope, limit)?);
        }
        match &function.over {
            Some(WindowType::Spec(spec)) => {
                for expr in &spec.partition_by {
                    info.merge(self.eval_expr(scope, expr)?);
                }
                for order in &spec.order_by {
                    info.merge(self.eval_expr(scope, &order.expr)?);
                }
                if let Some(frame) = &spec.frame {
                    for bound in [Some(&frame.start), frame.end.as_ref()]
                        .into_iter()
                        .flatten()
                    {
                        if let FrameBound::Preceding(e) | FrameBound::Following(e) = bound {
                            info.merge(self.eval_expr(scope, e)?);
                        }
                    }
                }
                info.window = true;
            }
            Some(WindowType::Named(_)) => info.window = true,
            None => {
                if is_aggregate(function) {
                    info.agg = true;
                }
            }
        }
        info.single = false;
        Ok(info)
    }
}

// ------------------------------------------------------------------------ helpers

/// Array literals take their field names from the declared element type or
/// the first struct constructor. Later elements contribute values by position.
fn unnest_fields(array: &Expr) -> Option<Vec<String>> {
    let Expr::Array {
        elements,
        element_type,
        ..
    } = array.unnested()
    else {
        return None;
    };
    let names = |fields: &[StructField]| {
        fields
            .iter()
            .filter_map(|f| f.name.as_ref().map(|n| n.value.clone()))
            .collect()
    };
    if let Some(DataType::Struct(fields)) = element_type.as_deref() {
        return Some(names(fields));
    }
    let Expr::Struct { fields, typed } = elements.first()?.unnested() else {
        return None;
    };
    if let Some(fields) = typed {
        return Some(names(fields));
    }
    Some(
        fields
            .iter()
            .filter_map(|f| {
                f.alias
                    .as_ref()
                    .map(|a| a.value.clone())
                    .or_else(|| f.expr.implicit_name())
            })
            .collect(),
    )
}

fn column_from(name: String, implicit: Option<&str>, info: ExprInfo) -> RelCol {
    let transform = if info.window {
        Transform::Windowed
    } else if info.agg {
        Transform::Aggregated
    } else if info.single {
        if implicit.is_some_and(|i| i.eq_ignore_ascii_case(&name)) {
            Transform::Passthrough
        } else {
            Transform::Rename
        }
    } else if info.columns == 0 {
        Transform::Literal
    } else {
        Transform::Computed
    };
    let transform = if transform == Transform::Literal {
        transform
    } else {
        transform.max(info.inherited)
    };
    RelCol {
        name,
        sources: info.sources,
        transform,
        unknown: info.unknown,
    }
}

fn narrow(column: &RelCol, path: &[String], node: Option<NodeId>) -> Resolved {
    let link = node.map(|n| (n, column.name.clone()));
    if path.is_empty() {
        return Resolved {
            sources: column.sources.clone(),
            transform: column.transform,
            unknown: column.unknown.clone(),
            link,
        };
    }
    let copies = matches!(column.transform, Transform::Passthrough | Transform::Rename)
        && column.sources.len() == 1
        && column.unknown.is_none();
    let sources = if copies {
        let source = column.sources.iter().next().expect("one source");
        let mut full = source.path.clone();
        full.extend(path.iter().cloned());
        [ColumnRef::with_path(
            source.table.clone(),
            source.column.clone(),
            full,
        )]
        .into_iter()
        .collect()
    } else {
        column.sources.clone()
    };
    Resolved {
        sources,
        transform: column.transform,
        unknown: column.unknown.clone(),
        link,
    }
}

/// A column a relation does not list: the opaque part may hold it.
fn column_of(relation: &Relation, name: &str) -> Option<RelCol> {
    if let Some(column) = relation.column(name) {
        return Some(column.clone());
    }
    let star = relation.opaque.as_ref()?;
    let sources: BTreeSet<ColumnRef> = star
        .tables
        .iter()
        .map(|t| ColumnRef::new(t.clone(), name))
        .collect();
    let unknown = if star.tables.is_empty() {
        Some("untraceable_source".to_string())
    } else if star.reason == MISSING_TABLE {
        Some(MISSING_TABLE.to_string())
    } else if star.tables.len() > 1 {
        Some("unresolved_column".to_string())
    } else if star.partial_schema {
        Some("unexpanded_star".to_string())
    } else {
        None
    };
    Some(RelCol {
        name: name.to_string(),
        sources,
        transform: Transform::Passthrough,
        unknown,
    })
}

/// The reason of a column read from a table that does not exist (see [`Catalog::missing`]).
pub const MISSING_TABLE: &str = "source_table_missing";

/// A qualified column the input does not have: a known table missing it is `unknown_column`.
fn missing(item: &Item, name: &str) -> Resolved {
    let mut out = Resolved::unknown("unknown_column");
    if let Some(base) = &item.base {
        out.sources.insert(ColumnRef::new(base.clone(), name));
    }
    out
}

fn find_item<'s>(scope: &'s Scope, alias: &str) -> Option<&'s Item> {
    let mut current = Some(scope);
    while let Some(s) = current {
        if let Some(item) = s.item_by_alias(alias) {
            return Some(item);
        }
        current = s.parent;
    }
    None
}

fn merge_opaque(a: Option<Opaque>, b: Option<Opaque>) -> Option<Opaque> {
    match (a, b) {
        (None, b) => b,
        (a, None) => a,
        (Some(mut a), Some(b)) => {
            a.partial_schema |= b.partial_schema;
            for t in b.tables {
                if !a.tables.contains(&t) {
                    a.tables.push(t);
                }
            }
            Some(a)
        }
    }
}

fn merge_positional(a: &Relation, b: &Relation) -> Relation {
    let mut out = a.clone();
    for (index, column) in out.columns.iter_mut().enumerate() {
        if let Some(other) = b.columns.get(index) {
            column.sources.extend(other.sources.iter().cloned());
            column.transform = Transform::Union;
            if column.unknown.is_none() {
                column.unknown = other.unknown.clone();
            }
        }
    }
    out
}

fn column_path(expr: &Expr) -> Option<Vec<String>> {
    match expr.unnested() {
        Expr::Identifier(i) => Some(vec![i.value.clone()]),
        Expr::CompoundIdentifier(parts) => Some(parts.iter().map(|p| p.value.clone()).collect()),
        Expr::FieldAccess { expr, field } => {
            let mut parts = column_path(expr)?;
            parts.push(field.value.clone());
            Some(parts)
        }
        _ => None,
    }
}

fn literal_name(expr: &Expr) -> String {
    match expr.unnested() {
        Expr::Literal(Literal::String(s)) => s.value.clone(),
        Expr::Literal(Literal::Int(i)) => i.clone(),
        other => expr_to_sql(other)
            .trim_matches(['\'', '"', '`'])
            .to_string(),
    }
}

fn collect_column_names(expr: &Expr, out: &mut HashSet<String>) {
    let mut push = |e: &Expr| match e {
        Expr::Identifier(i) => {
            out.insert(i.value.to_lowercase());
        }
        Expr::CompoundIdentifier(parts) => {
            if let Some(last) = parts.last() {
                out.insert(last.value.to_lowercase());
            }
        }
        _ => {}
    };
    walk_exprs_shallow(expr, &mut push);
}

fn walk_exprs_shallow(expr: &Expr, f: &mut dyn FnMut(&Expr)) {
    let statement = Statement::Query(Box::new(Query::from_select(Select::new(vec![
        SelectItem::Expr {
            expr: expr.clone(),
            alias: None,
        },
    ]))));
    statement.walk_exprs(|e| f(e));
}

/// Whether `query` reads the name `name` (a recursive CTE reading itself).
fn references_name(query: &Query, name: &str) -> bool {
    let mut found = false;
    let statement = Statement::Query(Box::new(query.clone()));
    let mut visitor = NameFinder {
        name,
        found: &mut found,
    };
    walk_statement(&statement, &mut visitor);
    found
}

struct NameFinder<'a> {
    name: &'a str,
    found: &'a mut bool,
}

impl Visitor for NameFinder<'_> {
    fn visit_table_factor(&mut self, factor: &TableFactor) {
        if let TableFactor::Table { name, .. } = factor {
            let t = name.table_name();
            if t.project.is_none() && t.dataset.is_none() && t.name.eq_ignore_ascii_case(self.name)
            {
                *self.found = true;
            }
        }
    }
}

/// The top-level `AND` parts of a condition.
pub(crate) fn conjuncts(expr: &Expr) -> Vec<&Expr> {
    match expr {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            let mut out = conjuncts(left);
            out.extend(conjuncts(right));
            out
        }
        Expr::Nested(inner)
            if matches!(
                inner.as_ref(),
                Expr::BinaryOp {
                    op: BinaryOperator::And,
                    ..
                }
            ) =>
        {
            conjuncts(inner)
        }
        other => vec![other],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct Map(HashMap<String, Vec<String>>);

    impl Catalog for Map {
        fn resolve(&self, table: &TableName) -> Option<String> {
            let key = table.key();
            self.0.keys().find(|k| k.to_lowercase() == key).cloned()
        }
        fn columns(&self, key: &str) -> Option<Vec<String>> {
            self.0.get(key).cloned()
        }
    }

    fn catalog(tables: &[(&str, &[&str])]) -> Map {
        Map(tables
            .iter()
            .map(|(k, cols)| (k.to_string(), cols.iter().map(|c| c.to_string()).collect()))
            .collect())
    }

    fn trace(sql: &str, cat: &Map) -> TracedQuery {
        let query = kumosql_sql::parse_query(sql).expect("parses");
        trace_query(&query, cat, None).expect("no timeout")
    }

    fn col<'a>(t: &'a TracedQuery, name: &str) -> &'a OutColumn {
        t.columns
            .iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("no column {name}"))
    }

    fn refs(column: &OutColumn) -> Vec<String> {
        column.sources.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn traces_ctes_renames_and_aggregates() {
        let cat = catalog(&[("raw.orders", &["id", "user_id", "amount"])]);
        let t = trace(
            "WITH s AS (SELECT * FROM raw.orders), r AS (SELECT id AS order_id, user_id, amount / 100 AS amount FROM s) \
             SELECT order_id, user_id, SUM(amount) AS total FROM r GROUP BY order_id, user_id",
            &cat,
        );
        assert_eq!(refs(col(&t, "order_id")), ["raw.orders.id"]);
        assert_eq!(col(&t, "order_id").transform, Transform::Rename);
        assert_eq!(col(&t, "user_id").transform, Transform::Passthrough);
        assert_eq!(col(&t, "total").transform, Transform::Aggregated);
        assert_eq!(refs(col(&t, "total")), ["raw.orders.amount"]);
        assert!(t.conditions.contains(&ColumnRef::new("raw.orders", "id")));
    }

    #[test]
    fn using_join_and_star_except_replace() {
        let cat = catalog(&[("a", &["id", "x"]), ("b", &["id", "y"])]);
        let t = trace(
            "SELECT * EXCEPT (x) REPLACE (y + 1 AS y) FROM a JOIN b USING (id)",
            &cat,
        );
        let names: Vec<&str> = t.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["id", "y"]);
        assert_eq!(refs(col(&t, "id")), ["a.id"]);
        assert_eq!(col(&t, "y").transform, Transform::Computed);
        assert!(t.consumed.contains(&ColumnRef::new("a", "x")));
    }

    #[test]
    fn unknown_star_is_opaque() {
        let cat = catalog(&[]);
        let t = trace("SELECT * FROM ext.t", &cat);
        assert!(t.opaque.is_some());
        assert!(t.star_tables.contains("ext.t"));
        let t = trace("SELECT a FROM ext.t", &cat);
        assert_eq!(refs(col(&t, "a")), ["ext.t.a"]);
        assert!(col(&t, "a").unknown.is_none());
    }

    #[test]
    fn struct_paths_and_unnest() {
        let cat = catalog(&[("e", &["payload", "items"])]);
        let t = trace(
            "SELECT payload.user.id AS uid, i.sku FROM e, UNNEST(e.items) AS i",
            &cat,
        );
        assert_eq!(refs(col(&t, "uid")), ["e.payload.user.id"]);
        assert_eq!(refs(col(&t, "sku")), ["e.items.sku"]);
    }

    #[test]
    fn unnest_fields_resolve_locally_or_require_a_known_outer_column() {
        let cat = catalog(&[]);
        for array in [
            "[STRUCT(e.flag)]",
            "[STRUCT<flag BOOL>(e.flag)]",
            "ARRAY<STRUCT<flag BOOL>>[STRUCT(e.flag)]",
        ] {
            let sql = format!("SELECT ARRAY(SELECT FLAG FROM UNNEST({array})) AS a FROM events e");
            let t = trace(&sql, &cat);
            assert_eq!(refs(col(&t, "a")), ["events.flag"]);
            assert!(t.unresolved.is_empty());
        }
        let sql = "SELECT ARRAY(SELECT other FROM UNNEST([STRUCT(e.flag AS enabled)]) x) AS a FROM events e";
        let t = trace(sql, &cat);
        assert!(refs(col(&t, "a")).is_empty());
        assert_eq!(col(&t, "a").unknown.as_deref(), Some("unresolved_column"));
        let t = trace(sql, &catalog(&[("events", &["flag", "other"])]));
        assert_eq!(refs(col(&t, "a")), ["events.other"]);
        assert!(t.unresolved.is_empty());

        let t = trace(
            "SELECT line FROM UNNEST([STRUCT(1 AS line)]) a, UNNEST([STRUCT(2 AS line)]) b",
            &cat,
        );
        assert_eq!(col(&t, "line").unknown.as_deref(), Some("ambiguous_column"));
    }

    #[test]
    fn set_operations_by_position_and_name() {
        let cat = catalog(&[("a", &["x", "y"]), ("b", &["y", "x"])]);
        let t = trace("SELECT x, y FROM a UNION ALL SELECT x, y FROM b", &cat);
        assert_eq!(refs(col(&t, "x")), ["a.x", "b.x"]);
        assert_eq!(col(&t, "x").transform, Transform::Union);
        let t = trace(
            "SELECT x, y FROM a UNION ALL BY NAME SELECT y, x FROM b",
            &cat,
        );
        assert_eq!(refs(col(&t, "x")), ["a.x", "b.x"]);
        let t = trace("SELECT x FROM a EXCEPT DISTINCT SELECT x FROM b", &cat);
        assert_eq!(refs(col(&t, "x")), ["a.x"]);
        assert!(t.conditions.contains(&ColumnRef::new("b", "x")));
    }

    #[test]
    fn set_operations_by_name_trace_each_column_by_its_name() {
        let cat = catalog(&[
            ("a", &["x", "y"]),
            ("b", &["y", "x", "z"]),
            ("c", &["z", "w"]),
        ]);
        let names =
            |t: &TracedQuery| -> Vec<String> { t.columns.iter().map(|c| c.name.clone()).collect() };
        // swapped positions: a position-based trace would pair a.x with b.y
        let t = trace(
            "SELECT x, y FROM a UNION ALL BY NAME SELECT y, x FROM b",
            &cat,
        );
        assert_eq!(names(&t), ["x", "y"]);
        assert_eq!(refs(col(&t, "x")), ["a.x", "b.x"]);
        assert_eq!(refs(col(&t, "y")), ["a.y", "b.y"]);
        // FULL adds the columns the right operand has, from that operand alone
        let t = trace(
            "SELECT x FROM a FULL OUTER UNION ALL BY NAME SELECT z, x FROM b",
            &cat,
        );
        assert_eq!(names(&t), ["x", "z"]);
        assert_eq!(refs(col(&t, "x")), ["a.x", "b.x"]);
        assert_eq!(refs(col(&t, "z")), ["b.z"]);
        // a chain: the columns of every branch, each from the branches that have it
        let t = trace(
            "SELECT x, y FROM a FULL OUTER UNION ALL BY NAME SELECT z, x FROM b \
             FULL OUTER UNION ALL BY NAME SELECT w, z FROM c",
            &cat,
        );
        assert_eq!(names(&t), ["x", "y", "z", "w"]);
        assert_eq!(refs(col(&t, "x")), ["a.x", "b.x"]);
        assert_eq!(refs(col(&t, "y")), ["a.y"]);
        assert_eq!(refs(col(&t, "z")), ["b.z", "c.z"]);
        assert_eq!(refs(col(&t, "w")), ["c.w"]);
        // INNER and a plain CORRESPONDING keep the columns every branch has; LEFT the left's
        for sql in [
            "SELECT x, y FROM a INNER UNION ALL BY NAME SELECT y, z FROM b",
            "SELECT x, y FROM a UNION ALL CORRESPONDING SELECT y, z FROM b",
        ] {
            let t = trace(sql, &cat);
            assert_eq!(names(&t), ["y"], "{sql}");
            assert_eq!(refs(col(&t, "y")), ["a.y", "b.y"], "{sql}");
        }
        let t = trace(
            "SELECT x, y FROM a LEFT UNION ALL BY NAME SELECT y, z FROM b",
            &cat,
        );
        assert_eq!(names(&t), ["x", "y"]);
        assert_eq!(refs(col(&t, "x")), ["a.x"]);
        assert_eq!(refs(col(&t, "y")), ["a.y", "b.y"]);
        // an EXCEPT reads the right operand's matching column as a condition, not a source
        let t = trace(
            "SELECT x, y FROM a EXCEPT DISTINCT BY NAME SELECT y, x FROM b",
            &cat,
        );
        assert_eq!(refs(col(&t, "x")), ["a.x"]);
        assert!(t.conditions.contains(&ColumnRef::new("b", "x")));
    }

    #[test]
    fn constants_windows_and_subqueries() {
        let cat = catalog(&[("t", &["a", "b"]), ("u", &["c"])]);
        let t = trace(
            "SELECT 1 AS one, COUNT(*) AS n, ROW_NUMBER() OVER (PARTITION BY a ORDER BY b) AS rn, \
             (SELECT MAX(c) FROM u) AS top FROM t GROUP BY a, b",
            &cat,
        );
        assert!(col(&t, "one").sources.is_empty());
        assert_eq!(col(&t, "one").transform, Transform::Literal);
        assert!(col(&t, "n").sources.is_empty());
        assert_eq!(col(&t, "rn").transform, Transform::Windowed);
        assert_eq!(refs(col(&t, "rn")), ["t.a", "t.b"]);
        assert_eq!(refs(col(&t, "top")), ["u.c"]);
    }

    #[test]
    fn unknown_qualified_column_of_known_table() {
        let cat = catalog(&[("t", &["a"])]);
        let t = trace("SELECT t.zzz FROM t", &cat);
        assert_eq!(col(&t, "zzz").unknown.as_deref(), Some("unknown_column"));
    }

    #[test]
    fn timeout_is_reported() {
        let cat = catalog(&[("t", &["a"])]);
        let query = kumosql_sql::parse_query("SELECT a FROM t").unwrap();
        let past = Instant::now() - Duration::from_millis(5);
        assert_eq!(
            trace_query(&query, &cat, Some(past)).unwrap_err(),
            TraceError::Timeout
        );
    }

    #[test]
    fn limits_from_env() {
        let limits = LineageLimits::default().with_env(|name| match name {
            LineageLimits::MODEL_ENV => Some("2.5".into()),
            LineageLimits::TOTAL_ENV => Some("nope".into()),
            _ => None,
        });
        assert_eq!(limits.per_model_secs, 2.5);
        assert_eq!(limits.total_secs, LineageLimits::DEFAULT_TOTAL_SECONDS);
        assert!(LineageLimits {
            per_model_secs: -1.0,
            total_secs: 0.0
        }
        .validate()
        .is_err());
    }

    #[test]
    fn pipe_syntax() {
        let cat = catalog(&[("t", &["a", "b"])]);
        let t = trace(
            "FROM t |> WHERE a > 1 |> EXTEND a + b AS c |> SELECT a, c",
            &cat,
        );
        assert_eq!(refs(col(&t, "c")), ["t.a", "t.b"]);
        assert!(t.conditions.contains(&ColumnRef::new("t", "a")));
    }

    #[test]
    fn recursive_cte_terminates() {
        let cat = catalog(&[("t", &["id", "parent"])]);
        let t = trace(
            "WITH RECURSIVE r AS (SELECT id, parent FROM t UNION ALL SELECT t.id, r.parent FROM t JOIN r ON t.parent = r.id) SELECT id FROM r",
            &cat,
        );
        assert_eq!(refs(col(&t, "id")), ["t.id"]);
    }
}

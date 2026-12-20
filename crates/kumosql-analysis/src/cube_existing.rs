//! Existing aggregate models read as cubes.
//!
//! A project that already maintains shared aggregate models (`SELECT region, SUM(amount) ...
//! GROUP BY region`) has cubes the planner should start from. [`existing_cube_from_sql`] reads
//! one model's query into an [`ExistingCube`]: the planner's [`CubeSpec`] (fact table, joined
//! dimensions, grain, row filters and measures) plus where it came from, the physical names of
//! its columns and the models that read it. [`read_existing_cubes`] picks the models of a project
//! by schema glob, name glob or tag.
//!
//! The reader is strict, because everything the planner proves about a cube rests on its
//! definition being exactly what the spec says:
//!
//! * a query that is not one `SELECT ... FROM fact [JOIN dim ON fact.k = dim.k] [WHERE ...]
//!   GROUP BY ...` is not read (`CTEs`, set operations, `DISTINCT`, `HAVING`, `QUALIFY`,
//!   `LIMIT`, named windows, grouping sets, pivots, derived tables, snowflake joins);
//! * a `WHERE` conjunct that is not a comparison of a column with literals is not read, and
//!   neither is a grain expression: dropping either would make the cube look looser or coarser
//!   than it is;
//! * a measure that is not `SUM`, `COUNT`, `MIN`, `MAX`, `AVG` or `COUNT(DISTINCT ...)` of a
//!   column (or `COUNT(*)`) is left out and listed in `skipped_measures`: the cube then offers
//!   fewer measures, which only makes the planner more careful.
//!
//! Every refusal is typed ([`UnreadCube::code`]) and names tables, columns and models, never a
//! filter value.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::{Model, ModelKind, Pipeline};
use kumosql_sql::ast::{
    BinaryOperator, Expr, Function, FunctionArg, GroupBy, GroupByItem, Join, JoinConstraint,
    JoinKind as SqlJoinKind, Literal, Query, Select, SelectItem, SetExpr, TableFactor, TableName,
    UnaryOperator,
};
use serde::Serialize;
use serde_json::Value;

use crate::cube_plan::{
    Agg, CubePlanRequest, CubeSpec, Filter, FilterOp, JoinKey, JoinKind, JoinSpec, Measure,
};

/// An existing aggregate model read as a cube.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExistingCube {
    /// The cube: its `id` and `table` are the model's table, `columns` the physical names of its
    /// grain columns.
    #[serde(flatten)]
    pub spec: CubeSpec,
    /// The model's key in the project; absent for a cube a request declares.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The model's project-relative file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The models that read the cube, sorted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub readers: Vec<String>,
    /// Output columns of the model that are not a measure the planner understands.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_measures: Vec<SkippedMeasure>,
}

impl ExistingCube {
    /// A cube a request declares: no model, no readers.
    pub fn declared(spec: &CubeSpec) -> ExistingCube {
        ExistingCube {
            spec: spec.clone(),
            model: None,
            path: None,
            readers: Vec::new(),
            skipped_measures: Vec::new(),
        }
    }
}

/// An output column of a model that was not read as a measure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkippedMeasure {
    /// The output column, or `#N` for the Nth select item when it has no name.
    pub column: String,
    /// Why: `not_an_aggregate_of_a_column`, `distinct_not_supported`, `unnamed`,
    /// `unknown_column`, `repeated_name`.
    pub reason: &'static str,
}

/// A selected model that could not be read as a cube.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnreadCube {
    pub model: String,
    /// A stable code, see [`existing_cube_from_sql`].
    pub code: &'static str,
    /// Names only, never a value.
    pub detail: String,
}

fn unread(code: &'static str, detail: impl Into<String>) -> (&'static str, String) {
    (code, detail.into())
}

/// Which models of a project are existing cubes. A model is selected when any criterion matches.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExistingSelector {
    /// Schema (dataset) globs: `*` any run of characters, `?` one character; case-insensitive.
    pub schemas: Vec<String>,
    /// Model or table name globs.
    pub names: Vec<String>,
    /// Exact tags, case-insensitive.
    pub tags: Vec<String>,
}

impl ExistingSelector {
    /// Whether nothing is selected.
    pub fn is_empty(&self) -> bool {
        self.schemas.is_empty() && self.names.is_empty() && self.tags.is_empty()
    }

    /// Whether `model` is selected. Disabled models, assertions, operations and declarations
    /// never are.
    pub fn matches(&self, model: &Model) -> bool {
        if model.disabled
            || !model.builds_a_table()
            || !matches!(
                model.kind,
                ModelKind::Table
                    | ModelKind::View
                    | ModelKind::Incremental
                    | ModelKind::MaterializedView
                    | ModelKind::Sql
                    | ModelKind::Unknown
            )
        {
            return false;
        }
        let schema = model.target.schema.to_lowercase();
        let name = model.target.name.to_lowercase();
        let model_name = model.name.to_lowercase();
        self.schemas
            .iter()
            .any(|g| crate::untangle_noise::glob_matches(&g.to_lowercase(), &schema))
            || self.names.iter().any(|g| {
                let g = g.to_lowercase();
                crate::untangle_noise::glob_matches(&g, &name)
                    || crate::untangle_noise::glob_matches(&g, &model_name)
            })
            || self
                .tags
                .iter()
                .any(|t| model.tags.iter().any(|m| m.eq_ignore_ascii_case(t)))
    }
}

/// What a project's selected models came to.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ExistingCubes {
    pub cubes: Vec<ExistingCube>,
    pub unread: Vec<UnreadCube>,
}

/// The table names a request uses, so a model's `` `proj.shop.sales` `` is read as `sales`, and
/// what the request says about its joins. A table is matched by name only: qualify the request's
/// names (`shop.sales`) to tell same-named tables of different datasets apart.
#[derive(Debug, Clone, Default)]
pub struct NameContext {
    known: Vec<String>,
    /// Lower-case table names that more than one table of the project has: a bare name does not
    /// pick one of them.
    ambiguous: BTreeSet<String>,
    every_row_matches: BTreeSet<(String, String, Vec<JoinKey>, JoinKind)>,
}

impl NameContext {
    /// The tables, facts, dimensions and joins of a request.
    pub fn from_request(request: &CubePlanRequest) -> NameContext {
        let mut known = BTreeSet::new();
        let mut every = BTreeSet::new();
        for t in &request.tables {
            known.insert(t.name.clone());
        }
        for spec in request
            .outputs
            .iter()
            .chain(&request.pinned)
            .chain(&request.existing)
        {
            known.insert(spec.fact.clone());
            for join in &spec.joins {
                known.insert(join.dim.clone());
                if join.every_row_matches {
                    let mut on = join.on.clone();
                    on.sort();
                    on.dedup();
                    every.insert((spec.fact.clone(), join.dim.clone(), on, join.kind));
                }
            }
        }
        NameContext {
            known: known.into_iter().collect(),
            ambiguous: BTreeSet::new(),
            every_row_matches: every,
        }
    }

    /// Without the bare names several tables of the project share.
    pub fn without_ambiguous_names(mut self, pipeline: &Pipeline) -> NameContext {
        let mut seen: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for key in pipeline.models.keys().chain(pipeline.sources.keys()) {
            let name = key.rsplit('.').next().unwrap_or(key).to_lowercase();
            seen.entry(name).or_default().insert(key.to_lowercase());
        }
        self.ambiguous = seen
            .into_iter()
            .filter(|(_, keys)| keys.len() > 1)
            .map(|(name, _)| name)
            .collect();
        self
    }

    /// The request's name for the table `name` refers to: an exact match of the full name, of
    /// `dataset.table` or of the table alone (case-insensitive), when exactly one request name
    /// matches. Otherwise the name as written, which no request output reads.
    pub fn resolve(&self, name: &TableName) -> String {
        let dotted = name.dotted();
        let mut candidates = vec![dotted.clone()];
        if let Some(dataset) = &name.dataset {
            candidates.push(format!("{dataset}.{}", name.name));
        }
        if !self.ambiguous.contains(&name.name.to_lowercase()) {
            candidates.push(name.name.clone());
        }
        for candidate in candidates {
            let hits: Vec<&String> = self
                .known
                .iter()
                .filter(|k| k.eq_ignore_ascii_case(&candidate))
                .collect();
            if hits.len() == 1 {
                return hits[0].clone();
            }
        }
        dotted
    }

    fn every_row(&self, fact: &str, dim: &str, on: &[JoinKey], kind: JoinKind) -> bool {
        let mut key = on.to_vec();
        key.sort();
        key.dedup();
        self.every_row_matches
            .contains(&(fact.to_string(), dim.to_string(), key, kind))
    }
}

/// Read the selected models of `pipeline` as cubes, in key order. A model that cannot be read is
/// listed in `unread` with the reason. Incremental tables, models of unknown kind, models with
/// operations and models with masked expressions are never read: their table need not equal their
/// query.
pub fn read_existing_cubes(
    pipeline: &Pipeline,
    selector: &ExistingSelector,
    names: &NameContext,
) -> ExistingCubes {
    let downstream = pipeline.downstream();
    let names = &names.clone().without_ambiguous_names(pipeline);
    let mut out = ExistingCubes::default();
    if selector.is_empty() {
        return out;
    }
    for (key, model) in &pipeline.models {
        if !selector.matches(model) {
            continue;
        }
        let table = model.target.key();
        let read = match not_the_query(model) {
            Some(refusal) => Err(refusal),
            None => existing_cube_from_sql(key, &table, &model.sql, names),
        };
        match read {
            Ok(mut cube) => {
                cube.model = Some(key.clone());
                cube.path = model.path.clone();
                cube.readers = downstream
                    .get(key)
                    .map(|set| {
                        set.iter()
                            .filter(|r| *r != key)
                            .filter(|r| pipeline.models.get(*r).is_some_and(|m| m.builds_a_table()))
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                out.cubes.push(cube);
            }
            Err((code, detail)) => out.unread.push(UnreadCube {
                model: key.clone(),
                code,
                detail,
            }),
        }
    }
    out
}

/// Why the stored table of `model` may differ from its query, if it may. A reuse proof reads the
/// query as the table's content, so such models are never cubes.
pub fn not_the_query(model: &Model) -> Option<(&'static str, String)> {
    let some = |ops: &Option<Vec<String>>| ops.as_ref().is_some_and(|o| !o.is_empty());
    if model.kind == ModelKind::Incremental {
        Some(unread(
            "incremental_table",
            "an incremental table holds rows from past runs, not the result of its query",
        ))
    } else if model.kind == ModelKind::Unknown {
        Some(unread(
            "unknown_kind",
            "the model's type is computed, so it may be an incremental table",
        ))
    } else if !model.pre_operations.is_empty()
        || !model.post_operations.is_empty()
        || some(&model.incremental_pre_operations)
        || some(&model.incremental_post_operations)
    {
        Some(unread(
            "has_operations",
            "pre or post operations can change the table after its query ran",
        ))
    } else if !model.masked_expressions.is_empty() || !model.masked_tokens.is_empty() {
        Some(unread(
            "masked_expression",
            "the query holds Dataform expressions that are not resolved, so its text is not the real SQL",
        ))
    } else {
        None
    }
}

/// Read the query of one model as a cube with the given `id`, stored in `table`.
///
/// The error is a stable code and a detail: `sql_unparseable`, `shape_not_representable`,
/// `fact_not_a_table`, `join_not_representable`, `filter_not_representable`,
/// `ambiguous_column`, `not_an_aggregate`, `grouping_not_representable`,
/// `grain_not_representable`, `group_by_not_selected` or `no_measure_read`.
pub fn existing_cube_from_sql(
    id: &str,
    table: &str,
    sql: &str,
    names: &NameContext,
) -> Result<ExistingCube, (&'static str, String)> {
    let query = kumosql_sql::parse_query(sql.trim())
        .map_err(|_| unread("sql_unparseable", "the model's query does not parse"))?;
    let select = single_select(&query)?;
    let shape = Shape::read(select, names)?;
    let filters = match &select.where_clause {
        Some(expr) => read_filters(expr, &shape)?,
        None => Vec::new(),
    };
    let (group_by, columns, measures, skipped_measures) = read_projection(select, &shape)?;
    if measures.is_empty() {
        return Err(unread(
            "no_measure_read",
            "no output column is a SUM, COUNT, MIN, MAX, AVG or COUNT DISTINCT of a column",
        ));
    }
    Ok(ExistingCube {
        spec: CubeSpec {
            id: id.to_string(),
            table: Some(table.to_string()),
            fact: shape.fact.clone(),
            joins: shape.joins.clone(),
            group_by,
            filters,
            measures,
            rows: None,
            columns,
        },
        model: None,
        path: None,
        readers: Vec::new(),
        skipped_measures,
    })
}

fn single_select(query: &Query) -> Result<&Select, (&'static str, String)> {
    if query.with.is_some() {
        return Err(unread(
            "shape_not_representable",
            "the query has a WITH clause",
        ));
    }
    if query.limit.is_some() {
        return Err(unread("shape_not_representable", "the query has a LIMIT"));
    }
    if !query.pipes.is_empty() {
        return Err(unread(
            "shape_not_representable",
            "the query uses pipe syntax",
        ));
    }
    match &query.body {
        SetExpr::Select(select) => {
            if select.distinct
                || select.select_as.is_some()
                || select.having.is_some()
                || select.qualify.is_some()
                || !select.window.is_empty()
            {
                return Err(unread(
                    "shape_not_representable",
                    "the query uses DISTINCT, SELECT AS, HAVING, QUALIFY or a window",
                ));
            }
            Ok(select)
        }
        SetExpr::Query(inner) => single_select(inner),
        _ => Err(unread(
            "shape_not_representable",
            "the query is not a single SELECT",
        )),
    }
}

/// The tables of the FROM clause: the fact, its dimensions and the aliases that name them.
struct Shape {
    fact: String,
    joins: Vec<JoinSpec>,
    /// Lower-case alias or table name -> the request's table name.
    aliases: BTreeMap<String, String>,
    /// Whether a bare column can only mean the fact's.
    single_table: bool,
}

impl Shape {
    fn read(select: &Select, names: &NameContext) -> Result<Shape, (&'static str, String)> {
        let [from] = select.from.as_slice() else {
            return Err(unread(
                "shape_not_representable",
                "the query does not read exactly one FROM item",
            ));
        };
        let (fact, fact_alias) = table_of(&from.relation, names)
            .ok_or_else(|| unread("fact_not_a_table", "the FROM item is not a plain table"))?;
        let mut aliases = BTreeMap::new();
        for key in fact_alias.1.iter().chain([&fact_alias.0]) {
            aliases.insert(key.to_lowercase(), fact.clone());
        }
        let mut joins: Vec<JoinSpec> = Vec::new();
        for join in &from.joins {
            let (dim, dim_alias) = table_of(&join.relation, names).ok_or_else(|| {
                unread(
                    "join_not_representable",
                    "a joined item is not a plain table",
                )
            })?;
            if dim == fact || joins.iter().any(|j| j.dim == dim) {
                return Err(unread(
                    "join_not_representable",
                    format!("{dim} is joined more than once"),
                ));
            }
            for key in dim_alias.1.iter().chain([&dim_alias.0]) {
                if aliases.insert(key.to_lowercase(), dim.clone()).is_some() {
                    return Err(unread(
                        "join_not_representable",
                        format!("the name of {dim} repeats another table's"),
                    ));
                }
            }
            joins.push(read_join(join, &fact, &dim, &aliases, names)?);
        }
        Ok(Shape {
            single_table: joins.is_empty(),
            fact,
            joins,
            aliases,
        })
    }

    /// `TABLE.COLUMN` of a column reference.
    fn column(&self, expr: &Expr) -> Result<String, (&'static str, String)> {
        match expr.unnested() {
            Expr::CompoundIdentifier(parts) if parts.len() == 2 => {
                let table = self
                    .aliases
                    .get(&parts[0].value.to_lowercase())
                    .ok_or_else(|| {
                        unread(
                            "ambiguous_column",
                            format!("{} is not a table of the FROM clause", parts[0].value),
                        )
                    })?;
                Ok(format!("{table}.{}", parts[1].value))
            }
            Expr::Identifier(column) if self.single_table => {
                Ok(format!("{}.{}", self.fact, column.value))
            }
            Expr::Identifier(column) => Err(unread(
                "ambiguous_column",
                format!("{} is not qualified with its table", column.value),
            )),
            _ => Err(unread(
                "not_a_column",
                "an expression is not a column reference",
            )),
        }
    }
}

type TableAlias = (String, Vec<String>);

/// The request's name of a plain table, and the names (alias, or the table's own) it goes by.
fn table_of(factor: &TableFactor, names: &NameContext) -> Option<(String, TableAlias)> {
    let TableFactor::Table {
        name,
        alias,
        system_time: None,
        sample: None,
    } = factor
    else {
        return None;
    };
    let table = names.resolve(&name.table_name());
    let own = name.base_name();
    Some(match alias {
        Some(alias) => (table, (alias.value.clone(), Vec::new())),
        None => (table, (own, vec![name.dotted()])),
    })
}

fn read_join(
    join: &Join,
    fact: &str,
    dim: &str,
    aliases: &BTreeMap<String, String>,
    names: &NameContext,
) -> Result<JoinSpec, (&'static str, String)> {
    let kind = match join.kind {
        SqlJoinKind::Inner => JoinKind::Inner,
        SqlJoinKind::Left => JoinKind::Left,
        _ => {
            return Err(unread(
                "join_not_representable",
                format!("the join of {dim} is not an INNER or LEFT join"),
            ))
        }
    };
    let JoinConstraint::On(on) = &join.constraint else {
        return Err(unread(
            "join_not_representable",
            format!("the join of {dim} has no ON condition"),
        ));
    };
    if join.natural {
        return Err(unread(
            "join_not_representable",
            format!("the join of {dim} is NATURAL"),
        ));
    }
    let mut keys = Vec::new();
    for conjunct in conjuncts(on) {
        let bad = || {
            unread(
                "join_not_representable",
                format!("the ON of {dim} is not fact.column = {dim}.column joined by AND"),
            )
        };
        let Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } = conjunct.unnested()
        else {
            return Err(bad());
        };
        let side = |e: &Expr| -> Option<(String, String)> {
            let Expr::CompoundIdentifier(parts) = e.unnested() else {
                return None;
            };
            let [alias, column] = parts.as_slice() else {
                return None;
            };
            let table = aliases.get(&alias.value.to_lowercase())?;
            Some((table.clone(), column.value.clone()))
        };
        let (Some(l), Some(r)) = (side(left), side(right)) else {
            return Err(bad());
        };
        let key = if l.0 == fact && r.0 == dim {
            JoinKey {
                fact: l.1,
                dim: r.1,
            }
        } else if r.0 == fact && l.0 == dim {
            JoinKey {
                fact: r.1,
                dim: l.1,
            }
        } else {
            return Err(bad());
        };
        keys.push(key);
    }
    keys.sort();
    keys.dedup();
    if keys.is_empty() {
        return Err(unread(
            "join_not_representable",
            format!("the join of {dim} has no key"),
        ));
    }
    Ok(JoinSpec {
        dim: dim.to_string(),
        every_row_matches: names.every_row(fact, dim, &keys, kind),
        on: keys,
        kind,
    })
}

/// The operands of a chain of `AND`.
fn conjuncts(expr: &Expr) -> Vec<&Expr> {
    match expr.unnested() {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            let mut all = conjuncts(left);
            all.extend(conjuncts(right));
            all
        }
        other => vec![other],
    }
}

// ---------------------------------------------------------------------------- filters

fn read_filters(expr: &Expr, shape: &Shape) -> Result<Vec<Filter>, (&'static str, String)> {
    let mut filters = Vec::new();
    for conjunct in conjuncts(expr) {
        read_filter(conjunct, shape, &mut filters)?;
    }
    Ok(filters)
}

fn not_a_filter(detail: &str) -> (&'static str, String) {
    unread("filter_not_representable", detail)
}

fn filter(column: String, op: FilterOp, value: Value) -> Filter {
    Filter {
        column,
        op,
        value,
        selectivity: None,
    }
}

fn read_filter(
    expr: &Expr,
    shape: &Shape,
    out: &mut Vec<Filter>,
) -> Result<(), (&'static str, String)> {
    let bad = || not_a_filter("a WHERE condition is not a comparison of a column with literals");
    match expr.unnested() {
        Expr::BinaryOp { left, op, right } => {
            let op = match op {
                BinaryOperator::Eq => FilterOp::Eq,
                BinaryOperator::NotEq => FilterOp::Ne,
                BinaryOperator::Lt => FilterOp::Lt,
                BinaryOperator::LtEq => FilterOp::Le,
                BinaryOperator::Gt => FilterOp::Gt,
                BinaryOperator::GtEq => FilterOp::Ge,
                _ => return Err(bad()),
            };
            if let (Ok(column), Some(value)) = (shape.column(left), literal(right)) {
                out.push(filter(column, op, value));
            } else if let (Some(value), Ok(column)) = (literal(left), shape.column(right)) {
                let flipped = match op {
                    FilterOp::Lt => FilterOp::Gt,
                    FilterOp::Le => FilterOp::Ge,
                    FilterOp::Gt => FilterOp::Lt,
                    FilterOp::Ge => FilterOp::Le,
                    other => other,
                };
                out.push(filter(column, flipped, value));
            } else {
                return Err(bad());
            }
        }
        Expr::IsNull { expr, negated } => {
            let column = shape.column(expr).map_err(|_| bad())?;
            let op = if *negated {
                FilterOp::IsNotNull
            } else {
                FilterOp::IsNull
            };
            out.push(filter(column, op, Value::Null));
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let column = shape.column(expr).map_err(|_| bad())?;
            let values: Option<Vec<Value>> = list.iter().map(literal).collect();
            let values = values.filter(|v| !v.is_empty()).ok_or_else(bad)?;
            let op = if *negated {
                FilterOp::NotIn
            } else {
                FilterOp::In
            };
            out.push(filter(column, op, Value::Array(values)));
        }
        Expr::Between {
            expr,
            negated: false,
            low,
            high,
        } => {
            let column = shape.column(expr).map_err(|_| bad())?;
            let (Some(low), Some(high)) = (literal(low), literal(high)) else {
                return Err(bad());
            };
            out.push(filter(column.clone(), FilterOp::Ge, low));
            out.push(filter(column, FilterOp::Le, high));
        }
        _ => return Err(bad()),
    }
    Ok(())
}

/// A non-null literal as the JSON value requests use.
fn literal(expr: &Expr) -> Option<Value> {
    match expr.unnested() {
        Expr::Literal(lit) => match lit {
            Literal::Int(s) => s
                .parse::<i64>()
                .ok()
                .map(Value::from)
                .or_else(|| s.parse::<u64>().ok().map(Value::from)),
            Literal::Float(s) => s
                .parse::<f64>()
                .ok()
                .and_then(serde_json::Number::from_f64)
                .map(Value::Number),
            Literal::String(s) if !s.raw => Some(Value::String(s.value.clone())),
            Literal::Bool(b) => Some(Value::Bool(*b)),
            Literal::Date(s) | Literal::Datetime(s) | Literal::Timestamp(s) => {
                Some(Value::String(s.clone()))
            }
            _ => None,
        },
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match literal(expr)? {
            Value::Number(n) => n
                .as_i64()
                .and_then(|i| i.checked_neg())
                .map(Value::from)
                .or_else(|| {
                    n.as_f64()
                        .and_then(|f| serde_json::Number::from_f64(-f))
                        .map(Value::Number)
                }),
            _ => None,
        },
        _ => None,
    }
}

// ---------------------------------------------------------------------------- projection

type Projection = (
    Vec<String>,
    BTreeMap<String, String>,
    Vec<Measure>,
    Vec<SkippedMeasure>,
);

fn read_projection(select: &Select, shape: &Shape) -> Result<Projection, (&'static str, String)> {
    // The select items: a plain column, an aggregate, or something else.
    enum Item {
        Column(String, String),
        Aggregate(Measure),
        Other(&'static str),
    }
    let mut items: Vec<(String, Item)> = Vec::new();
    for (n, item) in select.projection.iter().enumerate() {
        let SelectItem::Expr { expr, alias } = item else {
            return Err(unread(
                "shape_not_representable",
                "the query selects * or table.*",
            ));
        };
        let label = |fallback: &str| {
            alias
                .as_ref()
                .map(|a| a.value.clone())
                .or_else(|| expr.implicit_name())
                .unwrap_or_else(|| fallback.to_string())
        };
        let name = label(&format!("#{}", n + 1));
        let unnamed = alias.is_none() && expr.implicit_name().is_none();
        let kind = match expr.unnested() {
            Expr::Function(f) if is_aggregate_name(f) => {
                if unnamed {
                    Item::Other("unnamed")
                } else {
                    match read_measure(f, &name, shape) {
                        Ok(m) => Item::Aggregate(m),
                        Err(reason) => Item::Other(reason),
                    }
                }
            }
            other => match shape.column(other) {
                Ok(column) => Item::Column(column, name.clone()),
                Err(_) => Item::Other("not_an_aggregate_of_a_column"),
            },
        };
        items.push((name, kind));
    }
    // The grain.
    let group_items: Vec<&Expr> = match &select.group_by {
        None => Vec::new(),
        Some(GroupBy::All) => select
            .projection
            .iter()
            .zip(&items)
            .filter(|(_, (_, kind))| matches!(kind, Item::Column(..) | Item::Other(_)))
            .filter_map(|(p, _)| match p {
                SelectItem::Expr { expr, .. } if !contains_aggregate(expr) => Some(expr),
                _ => None,
            })
            .collect(),
        Some(GroupBy::Items(list)) => {
            let mut exprs = Vec::new();
            for item in list {
                match item {
                    GroupByItem::Expr(e) => exprs.push(e),
                    _ => {
                        return Err(unread(
                            "grouping_not_representable",
                            "the query groups by ROLLUP, CUBE, GROUPING SETS or ()",
                        ))
                    }
                }
            }
            exprs
        }
    };
    let mut group_by: Vec<String> = Vec::new();
    let mut columns: BTreeMap<String, String> = BTreeMap::new();
    for expr in group_items {
        // an ordinal or a select alias names a select item
        let resolved: &Expr = match expr.unnested() {
            Expr::Literal(Literal::Int(n)) => {
                let index = n.parse::<usize>().ok().filter(|i| *i >= 1);
                match index.and_then(|i| select.projection.get(i - 1)) {
                    Some(SelectItem::Expr { expr, .. }) => expr,
                    _ => {
                        return Err(unread(
                            "grouping_not_representable",
                            "a GROUP BY ordinal is out of range",
                        ))
                    }
                }
            }
            // A name that is also a select alias could mean the alias or a column of that name,
            // which only the warehouse's schema settles: only an alias that is its own column
            // (`f.channel AS channel`) is read.
            Expr::Identifier(id) => {
                let aliased = select.projection.iter().find_map(|p| match p {
                    SelectItem::Expr {
                        expr,
                        alias: Some(alias),
                    } if alias.value.eq_ignore_ascii_case(&id.value) => Some(expr),
                    _ => None,
                });
                match aliased {
                    Some(aliased)
                        if aliased
                            .implicit_name()
                            .is_some_and(|n| n.eq_ignore_ascii_case(&id.value)) =>
                    {
                        aliased
                    }
                    Some(_) => {
                        return Err(unread(
                            "grain_not_representable",
                            format!(
                                "GROUP BY names the select alias {}: group by the column or its position",
                                id.value
                            ),
                        ))
                    }
                    None => expr,
                }
            }
            other => other,
        };
        let column = shape.column(resolved).map_err(|e| {
            if e.0 == "ambiguous_column" {
                e
            } else {
                unread(
                    "grain_not_representable",
                    "a GROUP BY item is not a plain column of the FROM tables",
                )
            }
        })?;
        if group_by.contains(&column) {
            continue;
        }
        let physical = items.iter().find_map(|(_, kind)| match kind {
            Item::Column(c, name) if *c == column => Some(name.clone()),
            _ => None,
        });
        let Some(physical) = physical else {
            return Err(unread(
                "group_by_not_selected",
                format!("{column} is a grouping column the query does not select"),
            ));
        };
        let planner = crate::cube_plan::cube_col(&column);
        if planner != physical {
            columns.insert(planner, physical);
        }
        group_by.push(column);
    }
    // A selected column outside the grain makes the query invalid, unless it is an aggregate;
    // the planner would not know its rows.
    for (name, kind) in &items {
        if let Item::Column(column, _) = kind {
            if !group_by.contains(column) {
                return Err(unread(
                    "not_an_aggregate",
                    format!("{name} is selected but not grouped by"),
                ));
            }
        }
    }
    if group_by.is_empty() && !items.iter().any(|(_, k)| matches!(k, Item::Aggregate(_))) {
        return Err(unread(
            "not_an_aggregate",
            "the query neither groups nor aggregates",
        ));
    }
    let mut measures: Vec<Measure> = Vec::new();
    let mut skipped = Vec::new();
    let taken: BTreeSet<String> = items
        .iter()
        .filter(|(_, k)| matches!(k, Item::Column(..)))
        .map(|(n, _)| n.to_lowercase())
        .collect();
    for (name, kind) in items {
        match kind {
            Item::Aggregate(m) => {
                if measures.iter().any(|x| x.name.eq_ignore_ascii_case(&name))
                    || taken.contains(&name.to_lowercase())
                {
                    skipped.push(SkippedMeasure {
                        column: name,
                        reason: "repeated_name",
                    });
                } else {
                    measures.push(m);
                }
            }
            Item::Other(reason) => skipped.push(SkippedMeasure {
                column: name,
                reason,
            }),
            Item::Column(..) => {}
        }
    }
    Ok((group_by, columns, measures, skipped))
}

fn is_aggregate_name(f: &Function) -> bool {
    matches!(
        f.upper_name().as_str(),
        "SUM" | "COUNT" | "MIN" | "MAX" | "AVG"
    )
}

/// Whether the expression holds an aggregate call anywhere.
fn contains_aggregate(expr: &Expr) -> bool {
    let mut found = false;
    expr.walk_shallow(&mut |e| {
        if let Expr::Function(f) = e {
            if is_aggregate_name(f) {
                found = true;
            }
        }
        !found
    });
    found
}

fn read_measure(f: &Function, name: &str, shape: &Shape) -> Result<Measure, &'static str> {
    if f.over.is_some()
        || f.having.is_some()
        || !f.order_by.is_empty()
        || f.limit.is_some()
        || f.null_treatment.is_some()
        || f.args.len() != 1
    {
        return Err("not_an_aggregate_of_a_column");
    }
    let agg = match f.upper_name().as_str() {
        "SUM" => Agg::Sum,
        "COUNT" => Agg::Count,
        "MIN" => Agg::Min,
        "MAX" => Agg::Max,
        "AVG" => Agg::Avg,
        _ => return Err("not_an_aggregate_of_a_column"),
    };
    let column = match &f.args[0] {
        FunctionArg::Wildcard if agg == Agg::Count && !f.distinct => None,
        FunctionArg::Expr(e) => Some(
            shape
                .column(e)
                .map_err(|_| "not_an_aggregate_of_a_column")?,
        ),
        _ => return Err("not_an_aggregate_of_a_column"),
    };
    let agg = match (f.distinct, agg) {
        (false, a) => a,
        (true, Agg::Count) => Agg::CountDistinct,
        (true, _) => return Err("distinct_not_supported"),
    };
    Ok(Measure {
        name: name.to_string(),
        agg,
        column,
        filters: Vec::new(),
    })
}

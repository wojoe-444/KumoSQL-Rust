//! Whether a table only reshapes its inputs: a table-level summary built on column lineage.
//!
//! [`transform_summary`] reads every query model that builds a table (a table, view,
//! incremental table, materialized view or plain `.sql` file) and sorts each output column into a
//! [`ColumnClass`]:
//!
//! * copies: `passthrough` (same name), `rename`, `cast` (`CAST`/`SAFE_CAST` of one input
//!   column, no `FORMAT` or time zone). No other function counts as a cast: `DATE(ts)` drops the
//!   time of day and depends on a time zone, so it is a `derived_expression`.
//! * reshapes: `unpivot` (the value and name columns of an `UNPIVOT`, or of `UNNEST` over an array
//!   literal built from several input columns: wide to long), `unnest` (the elements of one input
//!   array, and their position), `pivot` (the columns a `PIVOT` makes with `MAX`, `MIN` or
//!   `ANY_VALUE`, and conditional aggregation `MAX(IF(k = 'v', value, NULL))` or its `CASE WHEN`
//!   form when every `GROUP BY` key is an input column), and `lookup_label` (a copy of a column of a
//!   table joined only to add descriptive attributes, see below).
//! * new values: `aggregate`, `window`, `derived_expression` and `literal`; and `unknown`, with
//!   the reason.
//!
//! A set operation matches columns by position. A column that is a constant in one branch and a
//! copy or reshape of an input in another is a `derived_expression`; it is a `literal` only when
//! every branch is one.
//!
//! A `SUM` (or any aggregate but `MAX`, `MIN` and `ANY_VALUE`) of a conditional value is a pivot
//! only when the `GROUP BY` keys and the pivot key cover a declared unique key of the one table
//! they come from; otherwise it adds up rows and is an `aggregate`.
//!
//! **Lookups.** A joined table is a label lookup when the join cannot change the grain or drop main
//! rows: a `LEFT JOIN` whose equality conditions cover a unique key of the joined side (a declared
//! `uniqueKey` of the model or declaration, a `GROUP BY` or `SELECT DISTINCT` of the joined
//! subquery, or such a key carried through a plain select), whose columns are not used in `WHERE`,
//! `GROUP BY`, `HAVING`, `QUALIFY` or a later join, which the projection only copies or casts
//! (never computes with), and whose own columns are copies.
//! An `INNER JOIN` is never a lookup (it may drop rows); with a unique joined side its columns keep
//! their class and say why, and the table is a data input. A join whose joined side is not shown
//! unique may repeat rows, and so may a `CROSS JOIN` or comma join of a table; a `RIGHT` or `FULL`
//! join keeps rows of both sides. Then every column of that select breaks `reshape_only`, whatever
//! its class, with the reason. `UNNEST` (and an array path in `FROM`) flattens and is not a join,
//! unless its array reads no column of the row (a constant or generated array): that pairs each
//! row with every element, like a cross join, and may repeat rows.
//!
//! **The verdict.** `reshape_only` is true when there is at least one column, every column is a
//! copy or a reshape (`passthrough`, `rename`, `cast`, `unpivot`, `unnest`, `pivot`,
//! `lookup_label`), no join may repeat rows and nothing in the analysis is unknown. A `literal`
//! breaks it: a constant is a new value, except the name column of an unpivot, which is classed
//! `unpivot`. A row filter (`WHERE`, an inner join's `ON`, `HAVING`, `QUALIFY`, `DISTINCT`, a
//! deduplicating `GROUP BY`, `LIMIT`, a set operation that removes rows, the null rows `UNPIVOT`
//! drops) does not change a value and does not by itself break it; [`RowFilters`] lists them.
//!
//! Sources, expressions and filters come from the pipeline's column lineage
//! ([`crate::Pipeline::explain_lineage`], [`crate::Pipeline::model_filters`]); the classes come
//! from the model's parsed query ([`crate::Pipeline::model_query`]), read through its CTEs and
//! derived tables. A column the two disagree on (the lineage aggregates a value the query reading
//! calls a copy) takes the lineage's class. Nothing is guessed: a column that cannot be placed, a
//! `*` that cannot be expanded, pipe syntax, a table function or a recursive CTE is `unknown`, and
//! the table's `unknown` says why.
//!
//! ```
//! use std::collections::BTreeMap;
//! use kumosql_pipeline::{load_from_files, transform_summary, ColumnClass};
//!
//! let files: BTreeMap<String, String> = [
//!     ("workflow_settings.yaml", "defaultProject: p\ndefaultDataset: d\n"),
//!     ("definitions/orders.sqlx", r#"config { type: "declaration", schema: "raw", name: "orders" }"#),
//!     (
//!         "definitions/clean.sqlx",
//!         "config { type: \"view\" }\nSELECT id AS order_id, CAST(amount AS NUMERIC) AS amount FROM ${ref(\"orders\")}",
//!     ),
//! ]
//! .into_iter()
//! .map(|(k, v)| (k.to_string(), v.to_string()))
//! .collect();
//! let pipeline = load_from_files(&files, None).unwrap();
//! let report = transform_summary(&pipeline, Some("clean"));
//! let clean = &report.tables[0];
//! assert!(clean.reshape_only);
//! assert_eq!(clean.columns[0].class, ColumnClass::Rename);
//! assert_eq!(clean.columns[1].class, ColumnClass::Cast);
//! assert_eq!(clean.inputs.data_inputs, vec!["p.raw.orders".to_string()]);
//! ```
//!
//! Everything is offline and read-only.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use kumosql_sql::ast::{
    BinaryOperator, Expr, Function, FunctionArg, GroupBy, GroupByItem, Ident, JoinConstraint,
    JoinKind, Literal, Query, Select, SelectItem, SetExpr, SetOperator, SetQuantifier, TableFactor,
    TableWithJoins, WildcardOptions,
};
use kumosql_sql::expr_to_sql;
use serde::{Deserialize, Serialize};

use crate::analysis::known_schema;
use crate::lineage::{is_template_token, AGGREGATES};
use crate::pipeline::Pipeline;
use crate::schema_file::SchemaFile;
use crate::types::{ColumnLineage, FilterKind, LineageStatus, Model, ModelKind, Target, Transform};

const MAX_DEPTH: usize = 40;
/// Aggregates that pick one of the values of a group rather than combine them.
const PICKERS: &[&str] = &["MAX", "MIN", "ANY_VALUE"];

// ------------------------------------------------------------------------ report types

/// How one output column relates to the model's inputs (see the module text).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnClass {
    Passthrough,
    Rename,
    Cast,
    Unpivot,
    Unnest,
    Pivot,
    LookupLabel,
    Aggregate,
    Window,
    DerivedExpression,
    Literal,
    Unknown,
}

impl ColumnClass {
    pub fn as_str(self) -> &'static str {
        match self {
            ColumnClass::Passthrough => "passthrough",
            ColumnClass::Rename => "rename",
            ColumnClass::Cast => "cast",
            ColumnClass::Unpivot => "unpivot",
            ColumnClass::Unnest => "unnest",
            ColumnClass::Pivot => "pivot",
            ColumnClass::LookupLabel => "lookup_label",
            ColumnClass::Aggregate => "aggregate",
            ColumnClass::Window => "window",
            ColumnClass::DerivedExpression => "derived_expression",
            ColumnClass::Literal => "literal",
            ColumnClass::Unknown => "unknown",
        }
    }

    /// Whether the class only copies or reshapes input values.
    pub fn is_reshape(self) -> bool {
        matches!(
            self,
            ColumnClass::Passthrough
                | ColumnClass::Rename
                | ColumnClass::Cast
                | ColumnClass::Unpivot
                | ColumnClass::Unnest
                | ColumnClass::Pivot
                | ColumnClass::LookupLabel
        )
    }

    fn is_copy(self) -> bool {
        matches!(
            self,
            ColumnClass::Passthrough | ColumnClass::Rename | ColumnClass::Cast
        )
    }

    fn is_plain(self) -> bool {
        matches!(self, ColumnClass::Passthrough | ColumnClass::Rename)
    }

    /// Rank among the classes that make a new value (a derived value of an aggregate is an
    /// aggregate).
    fn severity(self) -> u8 {
        match self {
            ColumnClass::Unknown => 5,
            ColumnClass::Window => 4,
            ColumnClass::Aggregate => 3,
            ColumnClass::DerivedExpression => 2,
            ColumnClass::Literal => 1,
            _ => 0,
        }
    }

    fn default_reason(self) -> &'static str {
        match self {
            ColumnClass::Aggregate => "computed by an aggregate over several rows",
            ColumnClass::Window => "computed by a window function",
            ColumnClass::DerivedExpression => "a new value computed from its inputs",
            ColumnClass::Literal => "a constant, not read from an input",
            ColumnClass::Unknown => "how the column is computed is unknown",
            _ => "",
        }
    }
}

impl std::fmt::Display for ColumnClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The transform summary of a project, or of one table of it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TransformsReport {
    /// One entry per query model that builds a table, sorted by key.
    pub tables: Vec<TableTransforms>,
    /// Tables asked for that could not be summarised.
    pub unknown: Vec<UnknownTable>,
}

/// A table asked for that is not in the report: `not_found`, `ambiguous` (the name matches several
/// tables) or `not_a_query_model` (a declaration, assertion, operation or test).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnknownTable {
    pub table: String,
    pub reason: String,
}

/// How one table is built from its inputs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableTransforms {
    /// The table key (`database.schema.name` without empty parts).
    pub table: String,
    pub name: String,
    pub schema: String,
    /// The project-relative file it is defined in.
    pub file: Option<String>,
    /// Each output column in output order (`*` last when some columns are unknown).
    pub columns: Vec<ColumnTransform>,
    pub reshape_only: bool,
    /// The columns that make `reshape_only` false (empty when it is true; it may also be empty
    /// when only `unknown` makes it false).
    pub breaking_columns: Vec<BreakingColumn>,
    pub row_filters: RowFilters,
    pub inputs: TransformInputs,
    /// Why the analysis of this table is incomplete (`code: detail`).
    pub unknown: Vec<String>,
}

/// One output column: its class, the input columns it is built from and its expression.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnTransform {
    pub column: String,
    pub class: ColumnClass,
    /// Input columns one hop back (struct fields dotted), sorted.
    pub sources: Vec<SourceColumn>,
    /// The SQL that computes it, CTEs inlined (from the column lineage).
    pub expression: Option<String>,
    pub reason: Option<String>,
}

/// An input column.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SourceColumn {
    pub table: String,
    pub column: String,
}

/// A column that is not a copy or a reshape of its inputs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BreakingColumn {
    pub column: String,
    pub class: ColumnClass,
    pub reason: String,
}

/// Whether the model drops rows, and the conditions that do.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowFilters {
    pub filters_rows: bool,
    /// Sorted by scope, kind and condition.
    pub conditions: Vec<RowCondition>,
    /// False when the lineage filters of the model could not be worked out.
    pub complete: bool,
}

/// One condition that can drop rows.
///
/// `kind` is `where`, `join` (an inner join's `ON`/`USING`), `having`, `qualify`, `exists`,
/// `in_subquery`, `distinct`, `group_by` (a `GROUP BY` with no aggregate: deduplication), `limit`,
/// `set_operation` (`UNION DISTINCT`, `INTERSECT`, `EXCEPT`), `unpivot` (`UNPIVOT` without
/// `INCLUDE NULLS` drops null values) or `sample` (`TABLESAMPLE`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RowCondition {
    pub kind: String,
    pub condition: String,
    /// Where it is written: `main`, a CTE name, `subquery <alias>`.
    pub scope: String,
    /// Written inside `${when(incremental(), ...)}`: only an incremental run applies it.
    pub incremental_only: bool,
}

/// The tables a model reads, split by role (sorted keys).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransformInputs {
    /// Tables that provide rows or values.
    pub data_inputs: Vec<String>,
    /// Tables joined only to add descriptive attributes.
    pub label_lookups: Vec<String>,
}

// ------------------------------------------------------------------------ entry point

/// Summarise how each table of the pipeline is built from its inputs (see the module text).
///
/// `table` limits the report to one table, named as [`Pipeline::resolve`] accepts it (the key, the
/// name with the project defaults, or a unique trailing match). A name that matches no table, or a
/// table that is not built by a query, gives an empty `tables` and an entry in `unknown`.
pub fn transform_summary(pipeline: &Pipeline, table: Option<&str>) -> TransformsReport {
    let mut report = TransformsReport::default();
    let keys: Vec<String> = match table {
        Some(name) => match pipeline.resolve(name) {
            Some(key) => match pipeline.models.get(&key) {
                Some(model) if summarised(model) => vec![key],
                _ => {
                    report.unknown.push(UnknownTable {
                        table: name.to_string(),
                        reason: "not_a_query_model".to_string(),
                    });
                    Vec::new()
                }
            },
            None => {
                let reason = if pipeline.is_ambiguous(name) {
                    "ambiguous"
                } else {
                    "not_found"
                };
                report.unknown.push(UnknownTable {
                    table: name.to_string(),
                    reason: reason.to_string(),
                });
                Vec::new()
            }
        },
        None => pipeline
            .models
            .iter()
            .filter(|(_, m)| summarised(m))
            .map(|(k, _)| k.clone())
            .collect(),
    };
    if keys.is_empty() {
        return report;
    }
    let mut records: BTreeMap<&str, Vec<&ColumnLineage>> = BTreeMap::new();
    for (column, record) in pipeline.explain_lineage() {
        records
            .entry(column.table.as_str())
            .or_default()
            .push(record);
    }
    let schema = known_schema(pipeline);
    let diagnostics = pipeline.all_diagnostics();
    let mut codes_by_model: HashMap<&str, BTreeSet<&str>> = HashMap::new();
    for d in &diagnostics {
        codes_by_model
            .entry(d.model.as_str())
            .or_default()
            .insert(d.code.as_str());
    }
    let empty_codes = BTreeSet::new();
    report.tables = kumosql_core::parallel::par_map_ordered(&keys, 16, |key| {
        let reader = Reader {
            pipeline,
            schema: &schema,
            memo: RefCell::new(HashMap::new()),
            stored_memo: RefCell::new(HashMap::new()),
        };
        let model = &pipeline.models[key];
        let codes = codes_by_model.get(key.as_str()).unwrap_or(&empty_codes);
        let own = records.get(key.as_str()).map(Vec::as_slice).unwrap_or(&[]);
        summarise(&reader, key, model, own, codes)
    });
    report.tables.sort_by(|a, b| a.table.cmp(&b.table));
    report
}

/// Summarise a SQL query or script directly without needing a Dataform project on disk.
///
/// Builds a [`Pipeline`] via [`Pipeline::from_sql_with_schema`]. When `sql` registers a single
/// unnamed query (`"query"`) and `name` is provided, that query is renamed to `name`; otherwise
/// `name` selects one table from the pipeline.
pub fn transform_summary_sql(
    sql: &str,
    name: Option<&str>,
    schema: Option<&SchemaFile>,
) -> TransformsReport {
    let mut pipeline = Pipeline::from_sql_with_schema(sql, schema);
    let table_filter = match name {
        Some(custom) if pipeline.models.len() == 1 && pipeline.models.contains_key("query") => {
            if let Some(mut model) = pipeline.models.remove("query") {
                let target = Target::from_key(custom);
                model.name = target.name.clone();
                model.target = target;
                pipeline.models.insert(model.key(), model);
                pipeline.invalidate();
            }
            None
        }
        other => other,
    };
    transform_summary(&pipeline, table_filter)
}

/// Whether a model is a query that builds a table.
fn summarised(model: &Model) -> bool {
    matches!(
        model.kind,
        ModelKind::Table
            | ModelKind::View
            | ModelKind::Incremental
            | ModelKind::MaterializedView
            | ModelKind::Sql
    )
}

fn summarise(
    reader: &Reader,
    key: &str,
    model: &Model,
    records: &[&ColumnLineage],
    codes: &BTreeSet<&str>,
) -> TableTransforms {
    let pipeline = reader.pipeline;
    let outputs = pipeline.output_columns_ref(key);
    let walked = pipeline
        .model_query(key)
        .map(|q| reader.query(q, &Vec::new(), "main", 0));
    let mut unknown: BTreeSet<String> = BTreeSet::new();
    if walked.is_none() || codes.contains("parse_error") {
        unknown.insert("parse_error: the model's query could not be read".to_string());
    }
    if codes.contains("lineage_skipped") {
        unknown.insert("lineage_skipped: column tracing hit the time limit".to_string());
    }
    if let Some(rel) = &walked {
        unknown.extend(rel.notes.iter().cloned());
    }

    let mut rec_exact: HashMap<&str, &ColumnLineage> = HashMap::with_capacity(records.len());
    let mut rec_lower: HashMap<String, &ColumnLineage> = HashMap::with_capacity(records.len());
    for &r in records {
        if r.column.path.is_empty() {
            rec_exact.entry(r.column.column.as_str()).or_insert(r);
        }
        rec_lower.entry(r.column.column.to_lowercase()).or_insert(r);
    }
    let shape_by_lower: HashMap<String, &Shape> = walked
        .as_ref()
        .map(|rel| {
            let mut m = HashMap::with_capacity(rel.columns.len());
            for (n, s) in &rel.columns {
                m.entry(n.to_lowercase()).or_insert(s);
            }
            m
        })
        .unwrap_or_default();

    let mut columns = Vec::with_capacity(outputs.len());
    let mut breaking = Vec::new();
    for name in outputs {
        if name == "*" {
            unknown.insert("unexpanded_star: some output columns are unknown".to_string());
            let reason = "unexpanded_star: columns of a `*` that could not be expanded".to_string();
            columns.push(ColumnTransform {
                column: name.clone(),
                class: ColumnClass::Unknown,
                sources: Vec::new(),
                expression: None,
                reason: Some(reason.clone()),
            });
            breaking.push(BreakingColumn {
                column: name.clone(),
                class: ColumnClass::Unknown,
                reason,
            });
            continue;
        }
        let lower_name = name.to_lowercase();
        let record = rec_exact
            .get(name.as_str())
            .copied()
            .or_else(|| rec_lower.get(&lower_name).copied());
        let shape = shape_by_lower.get(&lower_name).copied().cloned();
        let shape = settle(shape, record, walked.is_some());
        if shape.class == ColumnClass::Unknown {
            let code = shape
                .reason
                .as_deref()
                .unwrap_or("unknown")
                .split(':')
                .next()
                .unwrap_or("unknown")
                .to_string();
            unknown.insert(format!("column_unknown: {code}"));
        }
        let sources: BTreeSet<SourceColumn> = record
            .map(|r| {
                r.sources
                    .iter()
                    .map(|s| SourceColumn {
                        table: s.table.clone(),
                        column: s.dotted(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let reason = shape.breaks.clone().or_else(|| shape.reason.clone());
        if !shape.class.is_reshape() || shape.breaks.is_some() {
            breaking.push(BreakingColumn {
                column: name.clone(),
                class: shape.class,
                reason: reason
                    .clone()
                    .unwrap_or_else(|| shape.class.default_reason().to_string()),
            });
        }
        columns.push(ColumnTransform {
            column: name.clone(),
            class: shape.class,
            sources: sources.into_iter().collect(),
            expression: record.and_then(|r| r.expression.clone()),
            reason,
        });
    }

    let mut conditions: BTreeSet<RowCondition> = BTreeSet::new();
    let filters = pipeline.model_filters(key);
    if let Some(filters) = filters {
        for f in filters.row_dropping() {
            conditions.insert(RowCondition {
                kind: filter_kind(f.kind).to_string(),
                condition: f.condition.clone(),
                scope: f.scope.clone(),
                incremental_only: f.incremental_only,
            });
        }
    }
    if let Some(rel) = &walked {
        conditions.extend(rel.conditions.iter().cloned());
    }

    let inputs = match &walked {
        Some(rel) => TransformInputs {
            data_inputs: rel.data.iter().cloned().collect(),
            label_lookups: rel.lookups.difference(&rel.data).cloned().collect(),
        },
        None => TransformInputs {
            data_inputs: pipeline
                .table_reads()
                .get(key)
                .map(|t| t.iter().filter(|k| *k != key).cloned().collect())
                .unwrap_or_default(),
            label_lookups: Vec::new(),
        },
    };
    let reshape_only = !columns.is_empty() && breaking.is_empty() && unknown.is_empty();
    TableTransforms {
        table: key.to_string(),
        name: model.name.clone(),
        schema: model.target.schema.clone(),
        file: model.path.clone(),
        columns,
        reshape_only,
        breaking_columns: breaking,
        row_filters: RowFilters {
            filters_rows: !conditions.is_empty(),
            conditions: conditions.into_iter().collect(),
            complete: filters.is_some(),
        },
        inputs,
        unknown: unknown.into_iter().collect(),
    }
}

/// The class of a column from the query reading and its lineage record.
fn settle(shape: Option<Shape>, record: Option<&ColumnLineage>, walked: bool) -> Shape {
    if let Some(record) = record {
        if record.status == LineageStatus::Unknown {
            let code = record
                .reason
                .clone()
                .unwrap_or_else(|| "unknown".to_string());
            return Shape::unknown(format!("{code}: the column lineage could not trace it"));
        }
    }
    let Some(mut shape) = shape else {
        return Shape::unknown(if walked {
            "not_worked_out: the column could not be matched to the query"
        } else {
            "parse_error: the model's query could not be read"
        });
    };
    if let Some(record) = record {
        let lineage = match record.transform {
            Transform::Aggregated => Some(ColumnClass::Aggregate),
            Transform::Windowed => Some(ColumnClass::Window),
            _ => None,
        };
        match lineage {
            Some(class)
                if shape.class.is_reshape()
                    && shape.class != ColumnClass::Pivot
                    && shape.class != ColumnClass::LookupLabel =>
            {
                shape.class = class;
                shape.reason = Some("the column lineage computes it with this step".to_string());
            }
            _ => {}
        }
        if shape.class.is_plain()
            && !matches!(
                record.transform,
                Transform::Passthrough | Transform::Rename | Transform::Union
            )
        {
            shape.class = match record.transform {
                Transform::Literal => ColumnClass::Literal,
                Transform::Unknown => ColumnClass::Unknown,
                Transform::Aggregated => ColumnClass::Aggregate,
                Transform::Windowed => ColumnClass::Window,
                _ => ColumnClass::DerivedExpression,
            };
            shape.reason = Some("the column lineage computes it".to_string());
        }
    }
    shape
}

fn filter_kind(kind: FilterKind) -> &'static str {
    match kind {
        FilterKind::Where => "where",
        FilterKind::Join => "join",
        FilterKind::Having => "having",
        FilterKind::Qualify => "qualify",
        FilterKind::Exists => "exists",
        FilterKind::InSubquery => "in_subquery",
    }
}

// ------------------------------------------------------------------------ query reading

/// How one column of a relation relates to the stored inputs.
#[derive(Debug, Clone)]
struct Shape {
    class: ColumnClass,
    reason: Option<String>,
    /// Why the column cannot count as a reshape whatever its class (rows a join may repeat).
    breaks: Option<String>,
    /// The stored column this is a plain copy of: (table key, lower-cased column).
    origin: Option<(String, String)>,
}

impl Shape {
    fn new(class: ColumnClass) -> Self {
        Shape {
            class,
            reason: None,
            breaks: None,
            origin: None,
        }
    }

    fn unknown(reason: impl Into<String>) -> Self {
        Shape::new(ColumnClass::Unknown).with_reason(reason)
    }

    fn with_reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }

    fn stored(table: &str, column: &str) -> Self {
        Shape {
            origin: Some((table.to_string(), column.to_lowercase())),
            ..Shape::new(ColumnClass::Passthrough)
        }
    }
}

/// A new value computed from `operands` (`floor` is the step itself: derived, aggregate or
/// window); a stronger step among the operands wins.
fn derived(floor: ColumnClass, operands: &[Shape]) -> Shape {
    if floor == ColumnClass::DerivedExpression
        && operands.iter().all(|s| s.class == ColumnClass::Literal)
    {
        return Shape::new(ColumnClass::Literal).with_reason("reads no input column");
    }
    let mut out = Shape::new(floor);
    for op in operands {
        if op.class.severity() > out.class.severity() && op.class.severity() >= 3 {
            out.class = op.class;
            out.reason = op.reason.clone();
        }
    }
    out.breaks = operands.iter().find_map(|s| s.breaks.clone());
    out
}

/// One relation: a stored table, a CTE, a derived table, a select or a set operation.
#[derive(Debug, Clone, Default)]
struct Rel {
    columns: Vec<(String, Shape)>,
    /// An `UNNEST` value table: `columns` holds the element, `fields` its struct fields.
    value_table: bool,
    fields: Option<Vec<(String, Shape)>>,
    /// Some output columns are unknown (the reason).
    opaque: Option<String>,
    /// A stored table whose columns are unknown: any name is a column of it.
    open: Option<String>,
    /// The key of a stored table read directly.
    table: Option<String>,
    /// Column sets (lower-cased) that are unique in this relation.
    keys: Vec<Vec<String>>,
    data: BTreeSet<String>,
    lookups: BTreeSet<String>,
    conditions: Vec<RowCondition>,
    notes: BTreeSet<String>,
}

impl Rel {
    fn opaque(note: impl Into<String>) -> Self {
        let note = note.into();
        let mut rel = Rel {
            opaque: Some(note.clone()),
            ..Rel::default()
        };
        rel.notes.insert(note);
        rel
    }

    fn column(&self, name: &str) -> Option<&Shape> {
        self.columns
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, s)| s)
    }
}

#[derive(Debug, Clone)]
enum Role {
    Data,
    /// Joined only for descriptive attributes: the tables, and why.
    Lookup(BTreeSet<String>, String),
}

/// One input of a select.
#[derive(Debug, Clone)]
struct Item {
    alias: Option<String>,
    rel: Rel,
    /// `None` for the first input; comma joins are `Cross`.
    join: Option<JoinKind>,
    natural: bool,
    constraint: JoinConstraint,
    /// An `UNNEST` (or array path): flattening, not a join.
    unnest: bool,
    /// An `UNNEST` whose array reads no column of an earlier input: it pairs each row with every
    /// element, like a cross join.
    uncorrelated: bool,
    role: Role,
    /// Said of every column read from this input.
    note: Option<String>,
}

impl Item {
    fn new(alias: Option<String>, rel: Rel) -> Self {
        Item {
            alias,
            rel,
            join: None,
            natural: false,
            constraint: JoinConstraint::None,
            unnest: false,
            uncorrelated: false,
            role: Role::Data,
            note: None,
        }
    }

    fn named(&self, name: &str) -> bool {
        self.alias
            .as_deref()
            .is_some_and(|a| a.eq_ignore_ascii_case(name))
    }

    fn label(&self) -> String {
        match (&self.rel.table, &self.alias) {
            (Some(t), _) => t.clone(),
            (None, Some(a)) => a.clone(),
            (None, None) => "a subquery".to_string(),
        }
    }
}

/// A column reference placed in a scope.
struct Located {
    index: usize,
    /// The input column matched (lower-cased); `None` for a struct field or an array element.
    column: Option<String>,
    shape: Shape,
}

/// The CTEs visible in a scope, in definition order: (lower-cased name, query, recursive).
type Env<'q> = Vec<(String, &'q Query, bool)>;

/// A projected column: its name, its shape and the input column it copies (input, column).
type Out = (String, Shape, Option<(usize, String)>);

/// The fields of one `STRUCT(...)` of an array literal: (name, value).
type StructRow<'e> = Vec<(Option<String>, &'e Expr)>;

/// `GROUP BY` facts of a select.
struct Group {
    /// Every key is a plain copy of an input column.
    plain: bool,
    origins: Vec<Option<(String, String)>>,
}

/// The scope an expression of a select is read in.
struct Cx<'a, 'q> {
    items: &'a [Item],
    breaks: Option<&'a str>,
    group: Option<Group>,
    env: &'a Env<'q>,
    label: &'a str,
    depth: usize,
    /// Tables and notes of subqueries met in expressions.
    extra: RefCell<Rel>,
}

enum PivotCheck {
    Pivot(Shape),
    Not(String),
}

struct Reader<'p> {
    pipeline: &'p Pipeline,
    schema: &'p HashMap<String, Vec<String>>,
    memo: RefCell<HashMap<usize, Rel>>,
    stored_memo: RefCell<HashMap<String, Rel>>,
}

impl Reader<'_> {
    fn query<'q>(&self, query: &'q Query, env: &Env<'q>, label: &str, depth: usize) -> Rel {
        if depth > MAX_DEPTH {
            return Rel::opaque("too_deep: the query nests too deeply to read");
        }
        if query.is_pipe() {
            return Rel::opaque("pipe_syntax: pipe syntax is not read");
        }
        let owned_env;
        let active_env = if let Some(with) = &query.with {
            let mut next = env.clone();
            for cte in &with.ctes {
                next.push((cte.name.value.to_lowercase(), &cte.query, with.recursive));
            }
            owned_env = next;
            &owned_env
        } else {
            env
        };
        let mut rel = self.set_expr(&query.body, active_env, label, depth + 1);
        if let Some(limit) = &query.limit {
            rel.conditions.push(condition(
                "limit",
                format!("LIMIT {}", expr_to_sql(&limit.count)),
                label,
            ));
        }
        rel
    }

    fn set_expr<'q>(&self, body: &'q SetExpr, env: &Env<'q>, label: &str, depth: usize) -> Rel {
        match body {
            SetExpr::Select(select) => self.select(select, env, label, depth),
            SetExpr::Query(query) => self.query(query, env, label, depth),
            SetExpr::From(_) => Rel::opaque("pipe_syntax: pipe syntax is not read"),
            SetExpr::SetOperation {
                op,
                quantifier,
                corresponding,
                left,
                right,
                ..
            } => {
                let left = self.set_expr(left, env, label, depth + 1);
                let right = self.set_expr(right, env, label, depth + 1);
                let mut rel = Rel {
                    data: &left.data | &right.data,
                    lookups: &left.lookups | &right.lookups,
                    notes: &left.notes | &right.notes,
                    conditions: left
                        .conditions
                        .iter()
                        .chain(right.conditions.iter())
                        .cloned()
                        .collect(),
                    ..Rel::default()
                };
                if *op != SetOperator::Union || *quantifier == SetQuantifier::Distinct {
                    let mut text = op.keyword().to_string();
                    if *quantifier == SetQuantifier::Distinct {
                        text.push_str(" DISTINCT");
                    } else if *quantifier == SetQuantifier::All {
                        text.push_str(" ALL");
                    }
                    rel.conditions.push(condition("set_operation", text, label));
                }
                if corresponding.is_some() {
                    let note = "set_operation_by_name: columns matched by name are not read";
                    rel.opaque = Some(note.to_string());
                    rel.notes.insert(note.to_string());
                    return rel;
                }
                if let Some(o) = left.opaque.clone().or_else(|| right.opaque.clone()) {
                    rel.opaque = Some(o);
                }
                for (i, (name, a)) in left.columns.iter().enumerate() {
                    let shape = match right.columns.get(i) {
                        Some((_, b)) => union_shape(a, b),
                        None => Shape::unknown("set_operation: the branches differ in width"),
                    };
                    rel.columns.push((name.clone(), shape));
                }
                rel
            }
        }
    }

    // ---------------------------------------------------------------- FROM

    fn add_from<'q>(
        &self,
        items: &mut Vec<Item>,
        from: &'q [TableWithJoins],
        env: &Env<'q>,
        label: &str,
        depth: usize,
    ) {
        for (i, twj) in from.iter().enumerate() {
            let join = (i > 0).then_some(JoinKind::Cross);
            self.add_factor(
                items,
                &twj.relation,
                join,
                false,
                JoinConstraint::None,
                env,
                label,
                depth,
            );
            for j in &twj.joins {
                self.add_factor(
                    items,
                    &j.relation,
                    Some(j.kind),
                    j.natural,
                    j.constraint.clone(),
                    env,
                    label,
                    depth,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn add_factor<'q>(
        &self,
        items: &mut Vec<Item>,
        factor: &'q TableFactor,
        join: Option<JoinKind>,
        natural: bool,
        constraint: JoinConstraint,
        env: &Env<'q>,
        label: &str,
        depth: usize,
    ) {
        let push = |items: &mut Vec<Item>, mut item: Item| {
            item.join = join;
            item.natural = natural;
            item.constraint = constraint.clone();
            items.push(item);
        };
        match factor {
            TableFactor::Table {
                name,
                alias,
                sample,
                ..
            } => {
                let parts = name.parts();
                let alias_name = alias
                    .as_ref()
                    .map(|a| a.value.clone())
                    .or_else(|| parts.last().cloned());
                if parts.len() == 1 {
                    if let Some(pos) = env
                        .iter()
                        .rposition(|(n, _, _)| n.eq_ignore_ascii_case(&parts[0]))
                    {
                        let rel = self.cte(env, pos, depth);
                        push(items, Item::new(alias_name, rel));
                        return;
                    }
                }
                if parts.len() >= 2 && items.iter().any(|it| it.named(&parts[0])) {
                    // `FROM t, t.arr AS x`: an array path flattens like UNNEST
                    let array = Expr::CompoundIdentifier(
                        parts.iter().map(|p| Ident::new(p.as_str())).collect(),
                    );
                    let mut made =
                        self.unnest(items, &array, alias.as_ref(), None, env, label, depth);
                    for item in made.drain(..) {
                        push(items, item);
                    }
                    return;
                }
                let mut rel = self.stored(&name.dotted(), &name.base_name());
                if let Some(sample) = sample {
                    rel.conditions.push(condition(
                        "sample",
                        format!("TABLESAMPLE {}", sample.method.value),
                        label,
                    ));
                }
                push(items, Item::new(alias_name, rel));
            }
            TableFactor::Derived {
                subquery, alias, ..
            } => {
                let alias_name = alias.as_ref().map(|a| a.value.clone());
                let scope = match &alias_name {
                    Some(a) => format!("subquery {a}"),
                    None => "subquery".to_string(),
                };
                let rel = self.query(subquery, env, &scope, depth + 1);
                push(items, Item::new(alias_name, rel));
            }
            TableFactor::Unnest {
                array,
                alias,
                with_offset,
            } => {
                let offset = with_offset.as_ref().map(|o| {
                    o.as_ref()
                        .map(|i| i.value.clone())
                        .unwrap_or_else(|| "offset".to_string())
                });
                let mut made = self.unnest(items, array, alias.as_ref(), offset, env, label, depth);
                for item in made.drain(..) {
                    push(items, item);
                }
            }
            TableFactor::TableFunction { function, alias } => {
                let mut rel = Rel::opaque(format!(
                    "table_function: the output of {} is unknown",
                    function.name.dotted()
                ));
                for arg in &function.args {
                    if let FunctionArg::Table(name) = arg {
                        rel.data.insert(self.table_key(&name.dotted()));
                    }
                }
                let alias_name = alias
                    .as_ref()
                    .map(|a| a.value.clone())
                    .or_else(|| Some(function.name.base_name()));
                push(items, Item::new(alias_name, rel));
            }
            TableFactor::NestedJoin { table, alias } => {
                let mut inner = Vec::new();
                self.add_from(
                    &mut inner,
                    std::slice::from_ref(table.as_ref()),
                    env,
                    label,
                    depth + 1,
                );
                let breaks = self.decide_joins(&mut inner, None);
                match alias {
                    None => {
                        let mut first = true;
                        for mut item in inner {
                            if let Some(b) = &breaks {
                                item.note.get_or_insert_with(|| b.clone());
                                for (_, s) in &mut item.rel.columns {
                                    s.breaks.get_or_insert_with(|| b.clone());
                                }
                            }
                            if first {
                                push(items, item);
                                first = false;
                            } else {
                                items.push(item);
                            }
                        }
                    }
                    Some(a) => {
                        let mut rel = Rel::default();
                        for item in &inner {
                            rel.data.extend(item.rel.data.iter().cloned());
                            rel.lookups.extend(item.rel.lookups.iter().cloned());
                            rel.notes.extend(item.rel.notes.iter().cloned());
                            rel.conditions.extend(item.rel.conditions.iter().cloned());
                            if let Some(o) = &item.rel.opaque {
                                rel.opaque.get_or_insert_with(|| o.clone());
                            }
                            for (name, s) in &item.rel.columns {
                                let mut s = s.clone();
                                if s.breaks.is_none() {
                                    s.breaks = breaks.clone();
                                }
                                rel.columns.push((name.clone(), s));
                            }
                        }
                        push(items, Item::new(Some(a.value.clone()), rel));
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
                let inner = self.single(table, env, label, depth);
                let rel = self.pivot(inner, aggregates, value_column, values, env, label, depth);
                push(
                    items,
                    Item::new(alias.as_ref().map(|a| a.value.clone()), rel),
                );
            }
            TableFactor::Unpivot {
                table,
                include_nulls,
                value_columns,
                name_column,
                columns,
                alias,
            } => {
                let inner = self.single(table, env, label, depth);
                let mut rel = Rel {
                    data: inner.rel.data.clone(),
                    lookups: inner.rel.lookups.clone(),
                    notes: inner.rel.notes.clone(),
                    conditions: inner.rel.conditions.clone(),
                    opaque: inner.rel.opaque.clone(),
                    ..Rel::default()
                };
                let unpivoted: Vec<&Ident> =
                    columns.iter().flat_map(|g| g.columns.iter()).collect();
                for (name, s) in &inner.rel.columns {
                    if !unpivoted.iter().any(|u| u.matches(name)) {
                        rel.columns
                            .push((name.clone(), finish(&inner, s.clone(), None)));
                    }
                }
                let names: Vec<String> = unpivoted.iter().map(|u| u.value.clone()).collect();
                for (position, value_column) in value_columns.iter().enumerate() {
                    let shapes: Vec<Shape> = columns
                        .iter()
                        .filter_map(|g| g.columns.get(position))
                        .map(|c| match inner.rel.column(&c.value) {
                            Some(s) => finish(&inner, s.clone(), None),
                            None => match &inner.rel.open {
                                Some(t) => Shape::stored(t, &c.value),
                                None => {
                                    Shape::unknown("unknown_column: an unpivoted column is unknown")
                                }
                            },
                        })
                        .collect();
                    let shape = if !shapes.is_empty() && shapes.iter().all(|s| s.class.is_copy()) {
                        Shape {
                            breaks: shapes.iter().find_map(|s| s.breaks.clone()),
                            ..Shape::new(ColumnClass::Unpivot).with_reason(format!(
                                "wide to long: one row per input column ({})",
                                names.join(", ")
                            ))
                        }
                    } else {
                        derived(ColumnClass::DerivedExpression, &shapes)
                    };
                    rel.columns.push((value_column.value.clone(), shape));
                }
                rel.columns.push((
                    name_column.value.clone(),
                    Shape::new(ColumnClass::Unpivot)
                        .with_reason("wide to long: names the input column each value came from"),
                ));
                if *include_nulls != Some(true) {
                    rel.conditions.push(condition(
                        "unpivot",
                        "UNPIVOT drops rows whose value is NULL",
                        label,
                    ));
                }
                push(
                    items,
                    Item::new(alias.as_ref().map(|a| a.value.clone()), rel),
                );
            }
            TableFactor::MatchRecognize { alias, table, .. }
            | TableFactor::Align { alias, table, .. } => {
                let inner = self.single(table, env, label, depth);
                let mut rel = Rel::opaque("row_pattern: MATCH_RECOGNIZE and ALIGN are not read");
                rel.data = inner.rel.data;
                push(
                    items,
                    Item::new(alias.as_ref().map(|a| a.value.clone()), rel),
                );
            }
        }
    }

    /// The one input a `PIVOT`, `UNPIVOT` or row pattern reads.
    fn single<'q>(
        &self,
        factor: &'q TableFactor,
        env: &Env<'q>,
        label: &str,
        depth: usize,
    ) -> Item {
        let mut inner = Vec::new();
        self.add_factor(
            &mut inner,
            factor,
            None,
            false,
            JoinConstraint::None,
            env,
            label,
            depth + 1,
        );
        inner
            .into_iter()
            .next()
            .unwrap_or_else(|| Item::new(None, Rel::opaque("unknown_input: an input is unknown")))
    }

    fn cte<'q>(&self, env: &Env<'q>, pos: usize, depth: usize) -> Rel {
        let (name, query, recursive) = &env[pos];
        let address = *query as *const Query as usize;
        if let Some(rel) = self.memo.borrow().get(&address) {
            return rel.clone();
        }
        let rel = if *recursive {
            Rel::opaque("recursive_cte: a recursive CTE is not read")
        } else {
            let outer: Env<'q> = env[..pos].to_vec();
            self.query(query, &outer, name, depth + 1)
        };
        self.memo.borrow_mut().insert(address, rel.clone());
        rel
    }

    fn table_key(&self, dotted: &str) -> String {
        self.pipeline
            .resolve(dotted)
            .unwrap_or_else(|| dotted.to_string())
    }

    /// A stored table: its known columns and declared unique keys.
    fn stored(&self, dotted: &str, base: &str) -> Rel {
        if is_template_token(base) {
            return Rel::opaque("masked_reference: a table is named by a Dataform expression");
        }
        let key = self.table_key(dotted);
        if let Some(cached) = self.stored_memo.borrow().get(&key) {
            return cached.clone();
        }
        let mut rel = Rel {
            table: Some(key.clone()),
            ..Rel::default()
        };
        rel.data.insert(key.clone());
        match self.schema.get(&key.to_lowercase()) {
            Some(columns) => {
                rel.columns = columns
                    .iter()
                    .map(|c| (c.clone(), Shape::stored(&key, c)))
                    .collect();
            }
            None => {
                rel.opaque = Some(format!("unexpanded_star: the columns of {key} are unknown"));
                rel.open = Some(key.clone());
            }
        }
        rel.keys = self.declared_keys(&key);
        self.stored_memo.borrow_mut().insert(key, rel.clone());
        rel
    }

    fn declared_keys(&self, key: &str) -> Vec<Vec<String>> {
        let declared: &[Vec<String>] = match self.pipeline.models.get(key) {
            Some(model) => model.unique_keys.as_slice(),
            None => self
                .pipeline
                .source_unique_keys
                .get(key)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
        };
        if declared.is_empty() {
            return Vec::new();
        }
        declared
            .iter()
            .filter(|k| !k.is_empty())
            .map(|k| k.iter().map(|c| c.to_lowercase()).collect())
            .collect()
    }

    /// Whether plain copies of stored columns cover a declared unique key of their one table.
    fn covers_key(&self, origins: &[Option<(String, String)>]) -> bool {
        let Some(found) = origins
            .iter()
            .map(|o| o.as_ref())
            .collect::<Option<Vec<_>>>()
        else {
            return false;
        };
        let Some((table, _)) = found.first() else {
            return false;
        };
        if found.iter().any(|(t, _)| t != table) {
            return false;
        }
        let columns: HashSet<&str> = found.iter().map(|(_, c)| c.as_str()).collect();
        self.declared_keys(table)
            .iter()
            .any(|k| k.iter().all(|c| columns.contains(c.as_str())))
    }

    #[allow(clippy::too_many_arguments)]
    fn unnest<'q>(
        &self,
        items: &[Item],
        array: &Expr,
        alias: Option<&Ident>,
        offset: Option<String>,
        env: &Env<'q>,
        label: &str,
        depth: usize,
    ) -> Vec<Item> {
        let name = alias
            .map(|a| a.value.clone())
            .or_else(|| array.implicit_name())
            .unwrap_or_else(|| "unnest".to_string());
        let cx = Cx {
            items,
            breaks: None,
            group: None,
            env,
            label,
            depth,
            extra: RefCell::new(Rel::default()),
        };
        let mut wide = false;
        let (element, fields) = match array.unnested() {
            Expr::Array { elements, .. } if !elements.is_empty() => {
                let (element, fields, is_wide) = self.array_literal(elements, &cx);
                wide = is_wide;
                (element, fields)
            }
            other => {
                let s = self.value_shape(other, &cx);
                let shown = other
                    .column_parts()
                    .map(|p| p.join("."))
                    .unwrap_or_else(|| "an array".to_string());
                let element = if s.class.is_copy() || s.class == ColumnClass::Unnest {
                    Shape {
                        breaks: s.breaks,
                        ..Shape::new(ColumnClass::Unnest)
                            .with_reason(format!("flattens the array {shown}"))
                    }
                } else if s.class == ColumnClass::DerivedExpression {
                    s.with_reason("the elements of a computed array")
                } else {
                    s
                };
                (element, None)
            }
        };
        let extra = cx.extra.into_inner();
        let mut rel = Rel {
            value_table: true,
            columns: vec![(name.clone(), element.clone())],
            fields,
            data: extra.data,
            notes: extra.notes,
            ..Rel::default()
        };
        rel.lookups = extra.lookups;
        let mut item = Item::new(Some(name), rel);
        item.unnest = true;
        item.uncorrelated = !items.is_empty() && self.item_refs(array, items).is_empty();
        let mut out = vec![item];
        if let Some(offset) = offset {
            let shape = match element.class {
                ColumnClass::Literal => Shape::new(ColumnClass::Literal),
                _ if wide => Shape::new(ColumnClass::Unpivot)
                    .with_reason("wide to long: the position of the input column"),
                ColumnClass::Unnest => Shape::new(ColumnClass::Unnest)
                    .with_reason("the position of the element in the array"),
                _ => Shape::new(ColumnClass::DerivedExpression)
                    .with_reason("the position of an element of a computed array"),
            };
            let rel = Rel {
                value_table: true,
                columns: vec![(offset.clone(), shape)],
                ..Rel::default()
            };
            let mut item = Item::new(Some(offset), rel);
            item.unnest = true;
            out.push(item);
        }
        out
    }

    /// `UNNEST([a, b])` or `UNNEST([STRUCT('a' AS name, a AS value), ...])`: wide to long when
    /// the values are copies of several input columns. Returns the element, the struct fields and
    /// whether it is wide to long.
    fn array_literal(
        &self,
        elements: &[Expr],
        cx: &Cx,
    ) -> (Shape, Option<Vec<(String, Shape)>>, bool) {
        let structs: Option<Vec<StructRow>> = elements
            .iter()
            .map(|e| match e.unnested() {
                Expr::Struct { fields, typed } => Some(
                    fields
                        .iter()
                        .enumerate()
                        .map(|(i, f)| {
                            let name = f.alias.as_ref().map(|a| a.value.clone()).or_else(|| {
                                typed
                                    .as_ref()
                                    .and_then(|t| t.get(i))
                                    .and_then(|t| t.name.as_ref().map(|n| n.value.clone()))
                            });
                            (name, &f.expr)
                        })
                        .collect(),
                ),
                Expr::Tuple(items) => Some(items.iter().map(|e| (None, e)).collect()),
                _ => None,
            })
            .collect();
        match structs {
            None => {
                let shapes: Vec<Shape> = elements.iter().map(|e| self.value_shape(e, cx)).collect();
                let copies = shapes.iter().filter(|s| s.class.is_copy()).count();
                if copies >= 2 && copies == shapes.len() {
                    let names: Vec<String> = elements
                        .iter()
                        .filter_map(|e| e.column_parts().map(|p| p.join(".")))
                        .collect();
                    let shape = Shape {
                        breaks: shapes.iter().find_map(|s| s.breaks.clone()),
                        ..Shape::new(ColumnClass::Unpivot).with_reason(format!(
                            "wide to long: one row per input column ({})",
                            names.join(", ")
                        ))
                    };
                    (shape, None, true)
                } else {
                    (
                        derived(ColumnClass::DerivedExpression, &shapes),
                        None,
                        false,
                    )
                }
            }
            Some(rows) => {
                let width = rows[0].len();
                if width == 0 || rows.len() < 2 || rows.iter().any(|r| r.len() != width) {
                    let shapes: Vec<Shape> =
                        elements.iter().map(|e| self.value_shape(e, cx)).collect();
                    return (
                        derived(ColumnClass::DerivedExpression, &shapes),
                        None,
                        false,
                    );
                }
                let mut fields = Vec::new();
                let mut values = 0usize;
                let mut breaks = None;
                for position in 0..width {
                    let name = rows.iter().find_map(|r| r[position].0.clone());
                    let shapes: Vec<Shape> = rows
                        .iter()
                        .map(|r| self.value_shape(r[position].1, cx))
                        .collect();
                    breaks = breaks.or_else(|| shapes.iter().find_map(|s| s.breaks.clone()));
                    let shape = if shapes.iter().all(|s| s.class == ColumnClass::Literal) {
                        Shape::new(ColumnClass::Literal)
                    } else if shapes.iter().all(|s| s.class.is_copy()) {
                        values += 1;
                        Shape::new(ColumnClass::Unpivot)
                            .with_reason("wide to long: one row per input column")
                    } else {
                        derived(ColumnClass::DerivedExpression, &shapes)
                    };
                    if let Some(name) = name {
                        fields.push((name, shape));
                    }
                }
                if values == 0 {
                    let fields = fields
                        .into_iter()
                        .map(|(n, _)| (n, Shape::new(ColumnClass::Literal)))
                        .collect();
                    return (Shape::new(ColumnClass::Literal), Some(fields), false);
                }
                for (_, shape) in &mut fields {
                    if shape.class == ColumnClass::Literal {
                        *shape = Shape::new(ColumnClass::Unpivot).with_reason(
                            "wide to long: names the input column each value came from",
                        );
                    }
                    if shape.breaks.is_none() {
                        shape.breaks = breaks.clone();
                    }
                }
                let element = Shape {
                    breaks,
                    ..Shape::new(ColumnClass::Unpivot)
                        .with_reason("wide to long: one row per input column")
                };
                (element, Some(fields), true)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn pivot<'q>(
        &self,
        inner: Item,
        aggregates: &[kumosql_sql::ast::ExprWithAlias],
        value_column: &Expr,
        values: &[kumosql_sql::ast::ExprWithAlias],
        env: &Env<'q>,
        label: &str,
        depth: usize,
    ) -> Rel {
        let mut used: HashSet<String> = HashSet::new();
        collect_names(value_column, &mut used);
        for a in aggregates {
            collect_names(&a.expr, &mut used);
        }
        let mut rel = Rel {
            data: inner.rel.data.clone(),
            lookups: inner.rel.lookups.clone(),
            notes: inner.rel.notes.clone(),
            conditions: inner.rel.conditions.clone(),
            opaque: inner.rel.opaque.clone(),
            ..Rel::default()
        };
        let group: Vec<(String, Shape)> = inner
            .rel
            .columns
            .iter()
            .filter(|(n, _)| !used.contains(&n.to_lowercase()))
            .map(|(n, s)| (n.clone(), finish(&inner, s.clone(), None)))
            .collect();
        let plain = inner.rel.opaque.is_none() && group.iter().all(|(_, s)| s.class.is_plain());
        let mut origins: Vec<Option<(String, String)>> =
            group.iter().map(|(_, s)| s.origin.clone()).collect();
        let items = [inner];
        let cx = Cx {
            items: &items,
            breaks: None,
            group: None,
            env,
            label,
            depth,
            extra: RefCell::new(Rel::default()),
        };
        let key = self.value_shape(value_column, &cx);
        origins.push(key.origin.clone());
        let mut made = Vec::new();
        for (alias, aggregate) in aggregates
            .iter()
            .map(|a| (a.alias.as_ref().map(|i| i.value.clone()), &a.expr))
        {
            let shape = match aggregate.unnested() {
                Expr::Function(f)
                    if f.over.is_none() && !f.distinct && f.args.len() == 1 && is_aggregate(f) =>
                {
                    let value = match &f.args[0] {
                        FunctionArg::Expr(e) => self.value_shape(e, &cx),
                        _ => Shape::new(ColumnClass::Literal),
                    };
                    let name = function_name(f);
                    let breaks = value.breaks.clone().or_else(|| key.breaks.clone());
                    if !plain || !key.class.is_plain() || !value.class.is_copy() {
                        derived(ColumnClass::Aggregate, &[value, key.clone()]).with_reason(
                            "PIVOT of a value that is not a copy of one input column, or by keys that are not",
                        )
                    } else if PICKERS.contains(&name.as_str()) {
                        Shape {
                            breaks,
                            ..Shape::new(ColumnClass::Pivot)
                                .with_reason(format!("PIVOT: {name} of one value per key"))
                        }
                    } else if self.covers_key(&origins) {
                        Shape {
                            breaks,
                            ..Shape::new(ColumnClass::Pivot).with_reason(format!(
                                "PIVOT: {name} over one row per key (a declared unique key)"
                            ))
                        }
                    } else {
                        derived(ColumnClass::Aggregate, &[value]).with_reason(format!(
                            "PIVOT with {name} combines every row of a key; nothing shows one row per key"
                        ))
                    }
                }
                _ => {
                    let s = self.value_shape(aggregate, &cx);
                    derived(ColumnClass::Aggregate, &[s])
                }
            };
            made.push((alias, shape));
        }
        let extra = cx.extra.into_inner();
        rel.data.extend(extra.data);
        rel.notes.extend(extra.notes);
        let group_names: Vec<String> = group.iter().map(|(n, _)| n.to_lowercase()).collect();
        rel.columns = group;
        for value in values {
            let value_name = value
                .alias
                .as_ref()
                .map(|a| a.value.clone())
                .unwrap_or_else(|| literal_name(&value.expr));
            for (alias, shape) in &made {
                let name = match alias {
                    Some(a) if !(made.len() == 1 && a.is_empty()) => format!("{a}_{value_name}"),
                    _ => value_name.clone(),
                };
                rel.columns.push((name, shape.clone()));
            }
        }
        if rel.opaque.is_none() && !group_names.is_empty() {
            rel.keys.push(group_names);
        }
        rel
    }

    // ---------------------------------------------------------------- joins

    /// Decide each join's role; returns why rows may repeat, when some join may repeat them.
    /// `select` is `None` inside a parenthesised join, where no join counts as a lookup.
    fn decide_joins(&self, items: &mut [Item], select: Option<&Select>) -> Option<String> {
        let mut repeats: Option<String> = None;
        for j in 1..items.len() {
            if items[j].unnest {
                if items[j].uncorrelated {
                    repeats.get_or_insert(format!(
                        "rows may repeat: an UNNEST of an array that reads no column of the row pairs each row with every element of {}",
                        items[j].label()
                    ));
                }
                continue;
            }
            let name = items[j].label();
            let kind = items[j].join.unwrap_or(JoinKind::Cross);
            match kind {
                JoinKind::Cross => {
                    let text = if matches!(items[j].constraint, JoinConstraint::None) {
                        format!("rows may repeat: a cross or comma join pairs each row with every row of {name}")
                    } else {
                        format!("rows may repeat: a cross join with {name}")
                    };
                    repeats.get_or_insert(text);
                }
                JoinKind::Right | JoinKind::Full => {
                    let word = if kind == JoinKind::Right {
                        "RIGHT"
                    } else {
                        "FULL"
                    };
                    repeats.get_or_insert(format!(
                        "a {word} JOIN with {name} keeps rows the main input does not have"
                    ));
                }
                JoinKind::Inner | JoinKind::Left => {
                    let word = if kind == JoinKind::Inner {
                        "INNER"
                    } else {
                        "LEFT"
                    };
                    let columns = self.join_columns(items, j);
                    let unique = items[j]
                        .rel
                        .keys
                        .iter()
                        .any(|k| !k.is_empty() && k.iter().all(|c| columns.contains(c)));
                    if !unique {
                        let shown: Vec<&str> = columns.iter().map(String::as_str).collect();
                        let text = format!(
                            "rows may repeat: a {word} JOIN with {name} on ({}) matches no unique key of it",
                            shown.join(", ")
                        );
                        items[j].note = Some(text.clone());
                        repeats.get_or_insert(text);
                        continue;
                    }
                    if kind == JoinKind::Inner {
                        items[j].note = Some(format!(
                            "from {name} through an INNER JOIN, which drops rows without a match"
                        ));
                        continue;
                    }
                    let why_not = match select {
                        None => Some("it is inside a parenthesised join".to_string()),
                        Some(_) if items[j].natural => Some("it is a NATURAL join".to_string()),
                        Some(s) if self.used_beyond_labels(items, j, s) => Some(
                            "its columns filter or group the rows, or feed a computed value"
                                .to_string(),
                        ),
                        Some(_)
                            if items[j].rel.table.is_none()
                                && (items[j].rel.opaque.is_some()
                                    || !items[j]
                                        .rel
                                        .columns
                                        .iter()
                                        .all(|(_, s)| s.class.is_copy())) =>
                        {
                            Some("the joined input computes values of its own".to_string())
                        }
                        Some(_) => None,
                    };
                    match why_not {
                        Some(why) => {
                            items[j].note = Some(format!(
                                "from {name} through a LEFT JOIN that is not only a lookup: {why}"
                            ));
                        }
                        None => {
                            let tables: BTreeSet<String> = match &items[j].rel.table {
                                Some(t) => [t.clone()].into_iter().collect(),
                                None => &items[j].rel.data | &items[j].rel.lookups,
                            };
                            let shown: Vec<&str> = columns.iter().map(String::as_str).collect();
                            let reason = format!(
                                "label from {name}, left-joined on a unique key ({})",
                                shown.join(", ")
                            );
                            items[j].role = Role::Lookup(tables, reason);
                        }
                    }
                }
            }
        }
        repeats
    }

    /// The columns of input `j` its join condition pins by equality (lower-cased).
    fn join_columns(&self, items: &[Item], j: usize) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        match &items[j].constraint {
            JoinConstraint::Using(columns) => {
                out.extend(columns.iter().map(|c| c.value.to_lowercase()));
            }
            JoinConstraint::On(expr) => {
                let scope = &items[..=j];
                let mut conjuncts = Vec::new();
                split_and(expr, &mut conjuncts);
                for c in conjuncts {
                    let Expr::BinaryOp {
                        left,
                        op: BinaryOperator::Eq,
                        right,
                    } = c.unnested()
                    else {
                        continue;
                    };
                    for (a, b) in [(left, right), (right, left)] {
                        let Some(parts) = a.unnested().column_parts() else {
                            continue;
                        };
                        let Ok(found) = self.locate(&parts, scope) else {
                            continue;
                        };
                        if found.index != j {
                            continue;
                        }
                        let Some(column) = found.column else {
                            continue;
                        };
                        let other = self.item_refs(b, scope);
                        if other.iter().all(|i| *i < j) {
                            out.insert(column);
                        }
                    }
                }
            }
            JoinConstraint::None => {}
        }
        out
    }

    /// Whether columns of input `j` are read where they decide rows or feed an aggregate.
    fn used_beyond_labels(&self, items: &[Item], j: usize, select: &Select) -> bool {
        let mut exprs: Vec<&Expr> = Vec::new();
        exprs.extend(select.where_clause.iter());
        exprs.extend(select.having.iter());
        exprs.extend(select.qualify.iter());
        match &select.group_by {
            Some(GroupBy::Items(group)) => {
                let mut keys = Vec::new();
                for g in group {
                    group_exprs(g, &mut keys);
                }
                // an ordinal or alias groups by the projection expression it names
                exprs.extend(
                    keys.into_iter()
                        .map(|e| projection_expr(e, select).unwrap_or(e)),
                );
            }
            // `GROUP BY ALL` groups by every projection expression that does not aggregate
            Some(GroupBy::All) => {
                exprs.extend(select.projection.iter().filter_map(|item| match item {
                    SelectItem::Expr { expr, .. } => Some(expr),
                    _ => None,
                }));
            }
            None => {}
        }
        for later in &items[j + 1..] {
            if let JoinConstraint::On(e) = &later.constraint {
                exprs.push(e);
            }
        }
        if exprs.iter().any(|e| self.item_refs(e, items).contains(&j)) {
            return true;
        }
        // a label is only copied (or cast): any other use makes the input a data input
        let computed =
            |expr: &Expr| !is_copy_expr(expr) && self.item_refs(expr, items).contains(&j);
        select.projection.iter().any(|item| match item {
            SelectItem::Expr { expr, .. } => computed(expr),
            SelectItem::Wildcard(options) | SelectItem::QualifiedWildcard { options, .. } => {
                options.replace.iter().any(|r| computed(&r.expr))
            }
        })
    }

    /// The inputs an expression's column references fall in (subqueries not entered).
    fn item_refs(&self, expr: &Expr, items: &[Item]) -> BTreeSet<usize> {
        let mut out = BTreeSet::new();
        expr.walk_shallow(&mut |e| {
            if let Some(parts) = e.column_parts() {
                if let Ok(found) = self.locate(&parts, items) {
                    out.insert(found.index);
                }
                return false;
            }
            true
        });
        out
    }

    // ---------------------------------------------------------------- names

    /// Place a column reference among the inputs, before roles apply.
    fn locate(&self, parts: &[&str], items: &[Item]) -> Result<Located, String> {
        let Some(first) = parts.first() else {
            return Err("unknown_column: an empty reference".to_string());
        };
        if is_template_token(first) {
            return Err("masked_expression: a Dataform expression stands for the column".into());
        }
        if parts.len() >= 2 {
            if let Some(index) = items.iter().rposition(|it| it.named(first)) {
                return self.member(items, index, &parts[1..]);
            }
        }
        let mut candidates: Vec<usize> = Vec::new();
        for (index, item) in items.iter().enumerate() {
            let rel = &item.rel;
            let hit = if rel.value_table {
                item.named(first)
                    || rel
                        .fields
                        .as_ref()
                        .is_some_and(|f| f.iter().any(|(n, _)| n.eq_ignore_ascii_case(first)))
            } else {
                rel.column(first).is_some()
            };
            if hit {
                candidates.push(index);
            }
        }
        match candidates.as_slice() {
            [index] => self.unqualified(items, *index, parts),
            [] => {
                let open: Vec<usize> = items
                    .iter()
                    .enumerate()
                    .filter(|(_, it)| it.rel.opaque.is_some() && !it.rel.value_table)
                    .map(|(i, _)| i)
                    .collect();
                match open.as_slice() {
                    [index] => match &items[*index].rel.open {
                        Some(table) => Ok(Located {
                            index: *index,
                            column: (parts.len() == 1).then(|| first.to_lowercase()),
                            shape: path_shape(Shape::stored(table, first), parts.len() > 1),
                        }),
                        None => Err(
                            "unexpanded_star: the column comes from a `*` that could not be expanded"
                                .to_string(),
                        ),
                    },
                    [] => Err("unknown_column: the column matches no input".to_string()),
                    _ => Err("ambiguous_column: several inputs may hold the column".to_string()),
                }
            }
            [index, rest @ ..] => {
                let using = rest.iter().all(|r| match &items[*r].constraint {
                    JoinConstraint::Using(cols) => cols.iter().any(|c| c.matches(first)),
                    _ => false,
                });
                if using {
                    self.unqualified(items, *index, parts)
                } else {
                    Err("ambiguous_column: several inputs hold the column".to_string())
                }
            }
        }
    }

    fn unqualified(&self, items: &[Item], index: usize, parts: &[&str]) -> Result<Located, String> {
        let item = &items[index];
        if item.rel.value_table && !item.named(parts[0]) {
            // a field of a struct element, named without the alias
            return self.member(items, index, parts);
        }
        if item.rel.value_table {
            return self.member(items, index, &parts[1..]);
        }
        self.member(items, index, parts)
    }

    /// `rest` read inside input `index` (a column and its struct path, or an element's field).
    fn member(&self, items: &[Item], index: usize, rest: &[&str]) -> Result<Located, String> {
        let rel = &items[index].rel;
        if rel.value_table {
            let element = rel.columns.first().map(|(_, s)| s.clone());
            let Some(element) = element else {
                return Err("unknown_column: an empty UNNEST".to_string());
            };
            let Some(field) = rest.first() else {
                return Ok(Located {
                    index,
                    column: None,
                    shape: element,
                });
            };
            let shape = match &rel.fields {
                Some(fields) => match fields.iter().find(|(n, _)| n.eq_ignore_ascii_case(field)) {
                    Some((_, s)) => path_shape(s.clone(), rest.len() > 1),
                    None => return Err("unknown_field: no such field of the array elements".into()),
                },
                None => path_shape(element, true),
            };
            return Ok(Located {
                index,
                column: None,
                shape,
            });
        }
        let Some(column) = rest.first() else {
            return Err("unknown_column: a whole row is read".to_string());
        };
        match rel.column(column) {
            Some(shape) => Ok(Located {
                index,
                column: (rest.len() == 1).then(|| column.to_lowercase()),
                shape: path_shape(shape.clone(), rest.len() > 1),
            }),
            None => match &rel.open {
                Some(table) => Ok(Located {
                    index,
                    column: (rest.len() == 1).then(|| column.to_lowercase()),
                    shape: path_shape(Shape::stored(table, column), rest.len() > 1),
                }),
                None if rel.opaque.is_some() => Err(
                    "unexpanded_star: the column comes from a `*` that could not be expanded"
                        .to_string(),
                ),
                None => Err("unknown_column: the input has no such column".to_string()),
            },
        }
    }

    /// Place a column reference and apply the role of its input and the select's grain.
    fn resolve(&self, parts: &[&str], cx: &Cx) -> Result<Located, String> {
        let mut found = self.locate(parts, cx.items)?;
        found.shape = finish(&cx.items[found.index], found.shape, cx.breaks);
        Ok(found)
    }

    // ---------------------------------------------------------------- SELECT

    fn select<'q>(&self, select: &'q Select, env: &Env<'q>, label: &str, depth: usize) -> Rel {
        if select.select_as.is_some() {
            return Rel::opaque("select_as: SELECT AS STRUCT or VALUE is not read");
        }
        let mut items: Vec<Item> = Vec::new();
        self.add_from(&mut items, &select.from, env, label, depth);
        let breaks = self.decide_joins(&mut items, Some(select));
        let mut cx = Cx {
            items: &items,
            breaks: breaks.as_deref(),
            group: None,
            env,
            label,
            depth,
            extra: RefCell::new(Rel::default()),
        };
        cx.group = self.group(select, &cx);
        for e in select
            .where_clause
            .iter()
            .chain(select.having.iter())
            .chain(select.qualify.iter())
        {
            self.subqueries(e, &cx);
        }
        for item in items.iter().skip(1) {
            if let JoinConstraint::On(e) = &item.constraint {
                self.subqueries(e, &cx);
            }
        }

        // projection
        let mut outs: Vec<Out> = Vec::new();
        let mut opaque: Option<String> = None;
        let mut unnamed = 0usize;
        for item in &select.projection {
            match item {
                SelectItem::Expr { expr, alias } => {
                    let name = match alias {
                        Some(a) => a.value.clone(),
                        None => expr.implicit_name().unwrap_or_else(|| {
                            let n = format!("f{unnamed}_");
                            unnamed += 1;
                            n
                        }),
                    };
                    let (shape, from) = self.top_shape(expr, &name, &cx);
                    outs.push((name, shape, from));
                }
                SelectItem::Wildcard(options) => {
                    for index in 0..items.len() {
                        self.expand(index, options, &cx, &mut outs, &mut opaque);
                    }
                }
                SelectItem::QualifiedWildcard { qualifier, options } => {
                    let found = match qualifier.unnested() {
                        Expr::Identifier(i) => items.iter().rposition(|it| it.named(&i.value)),
                        _ => None,
                    };
                    match found {
                        Some(index) => self.expand(index, options, &cx, &mut outs, &mut opaque),
                        None => {
                            opaque.get_or_insert_with(|| {
                                "unexpanded_star: the fields of a struct `.*` are unknown"
                                    .to_string()
                            });
                        }
                    }
                }
            }
        }

        // grain of the output
        let aggregated = outs.iter().any(|(_, s, _)| {
            matches!(
                s.class,
                ColumnClass::Aggregate | ColumnClass::Pivot | ColumnClass::Window
            )
        });
        let mut rel = Rel {
            opaque: opaque.clone(),
            ..Rel::default()
        };
        if let Some(o) = opaque {
            rel.notes.insert(o);
        }
        let names: Vec<String> = outs.iter().map(|(n, _, _)| n.to_lowercase()).collect();
        if select.distinct {
            rel.conditions
                .push(condition("distinct", "SELECT DISTINCT", label));
            rel.keys.push(names.clone());
        }
        match &select.group_by {
            Some(GroupBy::All) => {
                let keys: Vec<String> = outs
                    .iter()
                    .filter(|(_, s, _)| {
                        !matches!(
                            s.class,
                            ColumnClass::Aggregate | ColumnClass::Pivot | ColumnClass::Window
                        )
                    })
                    .map(|(n, _, _)| n.to_lowercase())
                    .collect();
                if !aggregated {
                    rel.conditions
                        .push(condition("group_by", "GROUP BY ALL", label));
                }
                if !keys.is_empty() {
                    rel.keys.push(keys);
                }
            }
            Some(GroupBy::Items(group)) => {
                if !aggregated {
                    let mut text = Vec::new();
                    for g in group {
                        let mut exprs = Vec::new();
                        group_exprs(g, &mut exprs);
                        text.extend(exprs.iter().map(|e| expr_to_sql(e)));
                    }
                    rel.conditions.push(condition(
                        "group_by",
                        format!("GROUP BY {}", text.join(", ")),
                        label,
                    ));
                }
                if let Some(keys) = group_key_names(group, select, &outs) {
                    rel.keys.push(keys);
                }
            }
            None => {
                let bases: Vec<usize> = items
                    .iter()
                    .enumerate()
                    .filter(|(_, it)| !matches!(it.role, Role::Lookup(..)))
                    .map(|(i, _)| i)
                    .collect();
                if let ([base], None, false) = (bases.as_slice(), &breaks, aggregated) {
                    if !items.iter().any(|it| it.unnest) {
                        for key in &items[*base].rel.keys {
                            let mapped: Option<Vec<String>> = key
                                .iter()
                                .map(|c| {
                                    outs.iter().find_map(|(n, _, from)| match from {
                                        Some((i, col)) if i == base && col == c => {
                                            Some(n.to_lowercase())
                                        }
                                        _ => None,
                                    })
                                })
                                .collect();
                            if let Some(mapped) = mapped {
                                rel.keys.push(mapped);
                            }
                        }
                    }
                }
            }
        }

        // inputs
        for item in &items {
            match &item.role {
                Role::Lookup(tables, _) => {
                    rel.lookups.extend(tables.iter().cloned());
                    rel.lookups.extend(item.rel.data.iter().cloned());
                    rel.lookups.extend(item.rel.lookups.iter().cloned());
                }
                Role::Data => {
                    rel.data.extend(item.rel.data.iter().cloned());
                    rel.lookups.extend(item.rel.lookups.iter().cloned());
                    rel.conditions.extend(item.rel.conditions.iter().cloned());
                }
            }
            rel.notes.extend(item.rel.notes.iter().cloned());
        }
        let extra = cx.extra.into_inner();
        rel.data.extend(extra.data);
        rel.data.extend(extra.lookups);
        rel.notes.extend(extra.notes);
        rel.columns = outs.into_iter().map(|(n, s, _)| (n, s)).collect();
        rel
    }

    /// Every column of input `index`, as `*` or `alias.*` expands it.
    fn expand(
        &self,
        index: usize,
        options: &WildcardOptions,
        cx: &Cx,
        outs: &mut Vec<Out>,
        opaque: &mut Option<String>,
    ) {
        let item = &cx.items[index];
        if let Some(o) = &item.rel.opaque {
            opaque.get_or_insert_with(|| o.clone());
        }
        for (name, shape) in &item.rel.columns {
            if options.except.iter().any(|e| e.matches(name)) {
                continue;
            }
            let coalesced = outs.iter().any(|(n, _, _)| n.eq_ignore_ascii_case(name))
                && match &item.constraint {
                    JoinConstraint::Using(cols) => cols.iter().any(|c| c.matches(name)),
                    _ => false,
                };
            if coalesced {
                continue;
            }
            if let Some(replace) = options
                .replace
                .iter()
                .find(|r| r.alias.as_ref().is_some_and(|a| a.matches(name)))
            {
                let (shape, _) = self.top_shape(&replace.expr, name, cx);
                outs.push((name.clone(), shape, None));
                continue;
            }
            let shape = finish(item, shape.clone(), cx.breaks);
            let from = (!item.rel.value_table && shape.class.is_plain())
                .then(|| (index, name.to_lowercase()));
            outs.push((name.clone(), shape, from));
        }
    }

    fn group(&self, select: &Select, cx: &Cx) -> Option<Group> {
        let shapes: Vec<Shape> = match select.group_by.as_ref()? {
            GroupBy::All => select
                .projection
                .iter()
                .filter_map(|item| match item {
                    SelectItem::Expr { expr, .. } => Some(self.value_shape(expr, cx)),
                    _ => None,
                })
                .filter(|s| {
                    !matches!(
                        s.class,
                        ColumnClass::Aggregate | ColumnClass::Window | ColumnClass::Unknown
                    )
                })
                .collect(),
            GroupBy::Items(group) => {
                let mut shapes = Vec::new();
                for g in group {
                    match g {
                        GroupByItem::Expr(e) => {
                            let e = projection_expr(e, select).unwrap_or(e);
                            shapes.push(self.value_shape(e, cx));
                        }
                        _ => {
                            return Some(Group {
                                plain: false,
                                origins: Vec::new(),
                            })
                        }
                    }
                }
                shapes
            }
        };
        Some(Group {
            plain: !shapes.is_empty() && shapes.iter().all(|s| s.class.is_plain()),
            origins: shapes.iter().map(|s| s.origin.clone()).collect(),
        })
    }

    /// The class of a projection item named `name`, and the input column it copies.
    fn top_shape(&self, expr: &Expr, name: &str, cx: &Cx) -> (Shape, Option<(usize, String)>) {
        let mut shape = self.value_shape(expr, cx);
        let mut from = None;
        if let Some(parts) = expr.unnested().column_parts() {
            if shape.class == ColumnClass::Passthrough
                && !parts
                    .last()
                    .is_some_and(|last| last.eq_ignore_ascii_case(name))
            {
                shape.class = ColumnClass::Rename;
            }
            if shape.class.is_plain() {
                if let Ok(found) = self.locate(&parts, cx.items) {
                    if let Some(column) = found.column {
                        from = Some((found.index, column));
                    }
                }
            }
        } else if shape.class == ColumnClass::Passthrough {
            if let Expr::FieldAccess { field, .. } = expr.unnested() {
                if !field.matches(name) {
                    shape.class = ColumnClass::Rename;
                }
            }
        }
        (shape, from)
    }

    /// The class of an expression read in a select.
    fn value_shape(&self, expr: &Expr, cx: &Cx) -> Shape {
        match expr.unnested() {
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                let parts = expr.unnested().column_parts().unwrap_or_default();
                match self.resolve(&parts, cx) {
                    Ok(found) => found.shape,
                    Err(reason) => Shape::unknown(reason),
                }
            }
            Expr::Literal(_) => Shape::new(ColumnClass::Literal),
            Expr::Parameter(_) => Shape::new(ColumnClass::Literal).with_reason("a query parameter"),
            Expr::Cast {
                expr: inner,
                format: None,
                time_zone: None,
                ..
            } => {
                let inner = self.value_shape(inner, cx);
                if inner.class.is_copy() {
                    let mut shape = Shape::new(ColumnClass::Cast);
                    shape.breaks = inner.breaks;
                    shape
                } else {
                    inner
                }
            }
            Expr::FieldAccess { expr: inner, .. } => {
                let inner = self.value_shape(inner, cx);
                path_shape(inner, true)
            }
            Expr::Function(f) => self.function_shape(f, cx),
            Expr::Subquery(q) | Expr::ArraySubquery(q) | Expr::Exists(q) => {
                self.note_subquery(q, cx);
                Shape::new(ColumnClass::DerivedExpression).with_reason("computed with a subquery")
            }
            other => {
                if let Expr::InSubquery { subquery, .. } = other {
                    self.note_subquery(subquery, cx);
                }
                let operands: Vec<Shape> = other
                    .children()
                    .into_iter()
                    .map(|c| self.value_shape(c, cx))
                    .collect();
                derived(ColumnClass::DerivedExpression, &operands)
            }
        }
    }

    fn function_shape(&self, f: &Function, cx: &Cx) -> Shape {
        let mut operands: Vec<Shape> = Vec::new();
        let _ = f.visit_exprs_cf::<()>(&mut |c| {
            operands.push(self.value_shape(c, cx));
            std::ops::ControlFlow::Continue(())
        });
        if f.over.is_some() {
            return derived(ColumnClass::Window, &operands);
        }
        if is_aggregate(f) {
            return match self.conditional_pivot(f, cx) {
                Some(PivotCheck::Pivot(shape)) => shape,
                Some(PivotCheck::Not(reason)) => {
                    let shape = derived(ColumnClass::Aggregate, &operands);
                    if shape.class == ColumnClass::Aggregate {
                        shape.with_reason(reason)
                    } else {
                        shape
                    }
                }
                None => derived(ColumnClass::Aggregate, &operands),
            };
        }
        derived(ColumnClass::DerivedExpression, &operands)
    }

    /// `MAX(IF(k = 'v', value, NULL))` and its `CASE` forms in a grouped select.
    fn conditional_pivot(&self, f: &Function, cx: &Cx) -> Option<PivotCheck> {
        let group = cx.group.as_ref()?;
        if f.over.is_some() || f.distinct || f.args.len() != 1 {
            return None;
        }
        let FunctionArg::Expr(arg) = &f.args[0] else {
            return None;
        };
        let (key, value) = conditional(arg)?;
        let name = function_name(f);
        if !group.plain {
            return Some(PivotCheck::Not(format!(
                "{name} of a conditional value, grouped by keys that are not all input columns"
            )));
        }
        let key_shape = self.value_shape(key, cx);
        let value_shape = self.value_shape(value, cx);
        if !key_shape.class.is_plain() || !value_shape.class.is_copy() {
            return Some(PivotCheck::Not(format!(
                "{name} of a conditional value whose key or value is not an input column"
            )));
        }
        let breaks = key_shape.breaks.clone().or(value_shape.breaks.clone());
        if PICKERS.contains(&name.as_str()) {
            return Some(PivotCheck::Pivot(Shape {
                breaks,
                ..Shape::new(ColumnClass::Pivot).with_reason(format!(
                    "pivot: {name} of one value per key and pivot value"
                ))
            }));
        }
        let mut origins = group.origins.clone();
        origins.push(key_shape.origin.clone());
        if name == "SUM" && self.covers_key(&origins) {
            return Some(PivotCheck::Pivot(Shape {
                breaks,
                ..Shape::new(ColumnClass::Pivot).with_reason(
                    "pivot: SUM over one row per key and pivot value (a declared unique key)",
                )
            }));
        }
        Some(PivotCheck::Not(format!(
            "{name} of a conditional value combines every matching row; nothing shows one row per key"
        )))
    }

    /// Record the tables and notes of subqueries an expression holds.
    fn subqueries(&self, expr: &Expr, cx: &Cx) {
        expr.walk_shallow(&mut |e| {
            match e {
                Expr::Subquery(q) | Expr::ArraySubquery(q) | Expr::Exists(q) => {
                    self.note_subquery(q, cx)
                }
                Expr::InSubquery { subquery, .. } => self.note_subquery(subquery, cx),
                _ => {}
            }
            true
        });
    }

    fn note_subquery(&self, query: &Query, cx: &Cx) {
        let rel = self.query(query, cx.env, cx.label, cx.depth + 1);
        let mut extra = cx.extra.borrow_mut();
        extra.data.extend(rel.data);
        extra.lookups.extend(rel.lookups);
        // columns a correlated subquery reads outside itself are not placed: not a gap here
        extra.notes.extend(
            rel.notes
                .into_iter()
                .filter(|n| !n.starts_with("unknown_column")),
        );
    }
}

// ------------------------------------------------------------------------ helpers

fn condition(kind: &str, text: impl Into<String>, scope: &str) -> RowCondition {
    RowCondition {
        kind: kind.to_string(),
        condition: text.into(),
        scope: scope.to_string(),
        incremental_only: false,
    }
}

/// A shape read through a struct path: no longer a plain copy of a whole stored column.
fn path_shape(mut shape: Shape, path: bool) -> Shape {
    if path {
        shape.origin = None;
    }
    shape
}

/// Apply an input's role, note and the select's grain to a column read from it.
fn finish(item: &Item, mut shape: Shape, breaks: Option<&str>) -> Shape {
    if let Role::Lookup(_, reason) = &item.role {
        if shape.class.is_copy() {
            shape.class = ColumnClass::LookupLabel;
            shape.reason = Some(reason.clone());
        }
    }
    if let Some(note) = &item.note {
        if shape.reason.is_none() || shape.class.is_copy() {
            shape.reason = Some(note.clone());
        }
    }
    if shape.breaks.is_none() {
        shape.breaks = breaks.map(str::to_string);
    }
    shape
}

/// A column of a set operation from its two branches.
fn union_shape(a: &Shape, b: &Shape) -> Shape {
    let breaks = a.breaks.clone().or_else(|| b.breaks.clone());
    // a constant in one branch and an input value in the other is neither a literal nor a copy
    let literal = |s: &Shape| s.class == ColumnClass::Literal;
    if (literal(a) && b.class.is_reshape()) || (literal(b) && a.class.is_reshape()) {
        return Shape {
            breaks,
            ..Shape::new(ColumnClass::DerivedExpression)
                .with_reason("a set operation mixes a constant with an input column")
        };
    }
    if a.class == b.class {
        return Shape {
            breaks,
            origin: None,
            ..a.clone()
        };
    }
    let pick = if a.class.is_reshape() && b.class.is_reshape() {
        let rank = |c: ColumnClass| match c {
            ColumnClass::Passthrough => 0,
            ColumnClass::Rename => 1,
            ColumnClass::Cast => 2,
            _ => 3,
        };
        if rank(b.class) > rank(a.class) {
            b
        } else {
            a
        }
    } else if a.class.is_reshape() {
        b
    } else if b.class.is_reshape() || a.class.severity() >= b.class.severity() {
        a
    } else {
        b
    };
    Shape {
        breaks,
        origin: None,
        ..pick.clone()
    }
}

/// A column reference, a struct field of one, or a `CAST` of one.
fn is_copy_expr(expr: &Expr) -> bool {
    match expr.unnested() {
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => true,
        Expr::FieldAccess { expr, .. } => is_copy_expr(expr),
        Expr::Cast {
            expr,
            format: None,
            time_zone: None,
            ..
        } => is_copy_expr(expr),
        _ => false,
    }
}

fn is_aggregate(f: &Function) -> bool {
    AGGREGATES.contains(&function_name(f).as_str())
}

fn function_name(f: &Function) -> String {
    let name = f.upper_name();
    name.strip_prefix("SAFE.").unwrap_or(&name).to_string()
}

/// The top-level `AND` conjuncts of a condition.
fn split_and<'e>(expr: &'e Expr, out: &mut Vec<&'e Expr>) {
    match expr.unnested() {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            split_and(left, out);
            split_and(right, out);
        }
        other => out.push(other),
    }
}

fn group_exprs<'e>(item: &'e GroupByItem, out: &mut Vec<&'e Expr>) {
    match item {
        GroupByItem::Expr(e) => out.push(e),
        GroupByItem::Rollup(list) | GroupByItem::Cube(list) => out.extend(list.iter()),
        GroupByItem::GroupingSets(items) => {
            for i in items {
                group_exprs(i, out);
            }
        }
        GroupByItem::Empty => {}
    }
}

/// A `GROUP BY` ordinal or alias as the projection expression it names.
fn projection_expr<'s>(e: &Expr, select: &'s Select) -> Option<&'s Expr> {
    let exprs: Vec<(&Expr, Option<&Ident>)> = select
        .projection
        .iter()
        .filter_map(|item| match item {
            SelectItem::Expr { expr, alias } => Some((expr, alias.as_ref())),
            _ => None,
        })
        .collect();
    match e.unnested() {
        Expr::Literal(Literal::Int(n)) => {
            let n: usize = n.parse().ok()?;
            if select.projection.iter().any(SelectItem::is_star) {
                return None;
            }
            exprs.get(n.checked_sub(1)?).map(|(e, _)| *e)
        }
        Expr::Identifier(i) => exprs
            .iter()
            .find(|(_, a)| a.is_some_and(|a| a.matches(&i.value)))
            .map(|(e, _)| *e),
        _ => None,
    }
}

/// The output names of `GROUP BY` keys, when every key is selected.
fn group_key_names(group: &[GroupByItem], select: &Select, outs: &[Out]) -> Option<Vec<String>> {
    let mut names = Vec::new();
    for g in group {
        let GroupByItem::Expr(e) = g else {
            return None;
        };
        let target = projection_expr(e, select).unwrap_or(e);
        let found = select.projection.iter().find_map(|item| match item {
            SelectItem::Expr { expr, alias } if expr == target => alias
                .as_ref()
                .map(|a| a.value.clone())
                .or_else(|| expr.implicit_name()),
            _ => None,
        });
        // a name the output does not carry (two items share it) is no key
        let found = found.filter(|n| {
            outs.iter()
                .filter(|(o, _, _)| o.eq_ignore_ascii_case(n))
                .count()
                == 1
        });
        names.push(found?.to_lowercase());
    }
    (!names.is_empty()).then_some(names)
}

fn is_null(e: &Expr) -> bool {
    matches!(e.unnested(), Expr::Literal(Literal::Null))
}

fn is_literal(e: &Expr) -> bool {
    matches!(e.unnested(), Expr::Literal(l) if !matches!(l, Literal::Null))
}

/// The column of `k = 'v'` (either way round).
fn equality_key(cond: &Expr) -> Option<&Expr> {
    let Expr::BinaryOp {
        left,
        op: BinaryOperator::Eq,
        right,
    } = cond.unnested()
    else {
        return None;
    };
    if left.unnested().column_parts().is_some() && is_literal(right) {
        Some(left)
    } else if right.unnested().column_parts().is_some() && is_literal(left) {
        Some(right)
    } else {
        None
    }
}

/// `IF(k = 'v', value, NULL)`, `CASE WHEN k = 'v' THEN value [ELSE NULL] END` or
/// `CASE k WHEN 'v' THEN value [ELSE NULL] END`: the key and the value.
fn conditional(arg: &Expr) -> Option<(&Expr, &Expr)> {
    let key_of = equality_key;
    match arg.unnested() {
        Expr::Function(f) if function_name(f) == "IF" && f.args.len() == 3 => {
            let args: Vec<&Expr> = f
                .args
                .iter()
                .filter_map(|a| match a {
                    FunctionArg::Expr(e) => Some(e),
                    _ => None,
                })
                .collect();
            if args.len() != 3 || !is_null(args[2]) {
                return None;
            }
            Some((key_of(args[0])?, args[1]))
        }
        Expr::Case {
            operand,
            branches,
            else_result,
        } => {
            if branches.len() != 1 || else_result.as_deref().is_some_and(|e| !is_null(e)) {
                return None;
            }
            let branch = &branches[0];
            match operand {
                Some(k) => (k.unnested().column_parts().is_some() && is_literal(&branch.condition))
                    .then_some((k.as_ref(), &branch.result)),
                None => Some((key_of(&branch.condition)?, &branch.result)),
            }
        }
        _ => None,
    }
}

/// Column names (lower-cased, last part) an expression reads.
fn collect_names(expr: &Expr, out: &mut HashSet<String>) {
    expr.walk_shallow(&mut |e| {
        if let Some(parts) = e.column_parts() {
            if let Some(last) = parts.last() {
                out.insert(last.to_lowercase());
            }
            return false;
        }
        true
    });
}

/// The column name a `PIVOT ... IN (value)` makes.
fn literal_name(expr: &Expr) -> String {
    match expr.unnested() {
        Expr::Literal(Literal::String(s)) => s.value.clone(),
        Expr::Literal(Literal::Int(i)) => i.clone(),
        other => expr_to_sql(other)
            .trim_matches(['\'', '"', '`'])
            .to_string(),
    }
}

//! Map the columns of a SQL report model onto an existing Malloy semantic model.
//!
//! [`map_report`] reads every output column of a report (once per branch of a `UNION`) as a
//! [`crate::metrics::MetricDefinition`] (the aggregate, the base columns, the filters, the
//! grain) and ranks the Malloy fields that mean the same: measures lowered by
//! [`crate::metrics::lower_malloy_model_measures`], declared dimensions, the physical columns every
//! Malloy source exposes, and fields reached through `join_one`. Each candidate carries structured
//! [`Evidence`] and one sentence per difference, and the report gets a draft `.malloy` file that
//! `serve` can compile.
//!
//! The labels are conservative:
//!
//! * [`CandidateLabel::Proven`]: the normalized definitions are equal (table, column, aggregate,
//!   distinctness, conditional filter, ratio parts, scale), nothing is unresolved on either side,
//!   no join of the report can repeat rows that the source's `join_one` does not account for, and
//!   every row filter of the report is carried in the draft's `where:` and every filter of the
//!   source is implied by the report's. A name never contributes to it.
//! * [`CandidateLabel::Likely`]: the structure is shared but something differs or could not be
//!   read; the differences say what and `check` says how to settle it.
//! * [`CandidateLabel::NameOnly`]: only the name supports it. A field that computes the same
//!   aggregate over another column of the same table is not offered at all; `check` names it.
//!
//! "Proven" is a statement about definitions, not a run over data. It rests on what Malloy itself
//! assumes (a `primary_key` is unique, `::date` and `DATE()` in UTC) and lists those in `notes`.
//! Malloy's `sum` gives 0 where SQL `SUM` gives `NULL` for a group with no values: such a
//! candidate stays proven and says so in `notes`.
//!
//! Everything is read from the caller's project and files; nothing is written or sent.

mod canon;
mod catalogue;
mod draft;
mod matching;
mod shape;

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::malloy_model::MalloyModel;
use kumosql_pipeline::{Pipeline, SchemaFile};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::metrics::{
    union_branch_metric_definitions, MetricDefinition, MetricDefinitionOptions, Unresolved,
};

/// Candidates kept per column when [`ReportMapOptions::top`] is left at its default.
pub const DEFAULT_TOP: usize = 3;

/// How to map.
#[derive(Debug, Clone, Copy)]
pub struct ReportMapOptions<'a> {
    /// Ranked candidates kept per column (at least 1).
    pub top: usize,
    /// Column types and columns of the warehouse tables, beyond what the project states.
    pub schema: Option<&'a SchemaFile>,
}

impl Default for ReportMapOptions<'_> {
    fn default() -> Self {
        ReportMapOptions {
            top: DEFAULT_TOP,
            schema: None,
        }
    }
}

/// Why a report cannot be mapped at all.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ReportMapError {
    #[error("`{0}` is not a model of the project")]
    UnknownModel(String),
    #[error("`{0}` is not a query model, so it has no columns to map")]
    NotAQuery(String),
    #[error("the output columns of `{0}` are not known: give a schema so `SELECT *` can be read")]
    NoColumns(String),
    #[error("`top` must be at least 1")]
    ZeroTop,
}

/// What a report column is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnRole {
    /// An aggregate or a ratio of aggregates.
    Measure,
    /// A value of the rows (a group key or a row-level expression).
    Dimension,
    /// A literal.
    Constant,
}

/// What the column is, readably.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnFormula {
    /// One line: the value, the rows it reads and the grain.
    pub text: String,
    /// The aggregate (`SUM`, `COUNT DISTINCT`), `None` for a row value.
    pub aggregate: Option<String>,
    /// Base table columns read (`orders.net_amount`), sorted.
    pub columns: Vec<String>,
    /// Row filters of the report, readably.
    pub filters: Vec<String>,
    /// Group keys, readably (empty: one row for the whole input).
    pub grain: Vec<String>,
    /// The relations from the report down to its base table, such as
    /// `reports.daily_sales -> base -> staging.stg_orders -> raw.orders`.
    pub trace: Vec<String>,
    /// The parts that could not be read.
    pub unresolved: Vec<Unresolved>,
}

/// What a candidate is in the Malloy model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldKind {
    Measure,
    Dimension,
    /// A physical column of a source's table, which Malloy exposes as a dimension.
    Column,
}

/// How far a candidate is supported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateLabel {
    NameOnly,
    Likely,
    Proven,
}

/// How far a column is mapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnLabel {
    NoMeasureYet,
    Likely,
    Proven,
}

/// What the candidate shares with the report column.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Evidence {
    /// The field reads rows of the table the report column reads from (through the report's own
    /// joins for a joined field).
    pub same_table: bool,
    /// The same aggregate and distinctness (for a dimension: neither is aggregated).
    pub same_aggregate: bool,
    /// The same base columns and arithmetic.
    pub same_column: bool,
    /// The same conditions inside and around the aggregate.
    pub same_filter: bool,
    /// The names share words.
    pub similar_name: bool,
    /// Weighted word overlap of the names, 0 to 1.
    pub name_score: f64,
}

/// One Malloy field that may be the column.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FieldCandidate {
    /// `source.field`, or `source.join.field` for a field reached through a join.
    pub field: String,
    pub source: String,
    pub kind: FieldKind,
    /// The `.malloy` file that declares it.
    pub file: String,
    pub line: Option<u32>,
    pub score: f64,
    pub evidence: Evidence,
    /// What differs from the report's definition, one sentence each. Empty when proven.
    pub differences: Vec<String>,
    /// What the match rests on that the definitions cannot show.
    pub notes: Vec<String>,
    pub label: CandidateLabel,
}

/// Malloy text to add.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuggestedMalloy {
    /// The source to add it to.
    pub source: String,
    /// The file of that source (a new file when the source does not exist yet).
    pub file: String,
    /// Valid Malloy: a `measure:` or `dimension:` definition.
    pub text: String,
}

/// One column of the report, in one branch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColumnMap {
    pub column: String,
    /// The `UNION` branch, from 1; `None` when the report is not a union.
    pub branch: Option<usize>,
    pub role: ColumnRole,
    pub formula: ColumnFormula,
    pub label: ColumnLabel,
    /// Best first, at most [`ReportMapOptions::top`].
    pub candidates: Vec<FieldCandidate>,
    /// Text that would make the column a field, for columns that are not proven.
    pub suggested_malloy: Option<SuggestedMalloy>,
    /// The concrete check that settles a column that is not proven.
    pub check: Option<String>,
}

/// A column with no proven or likely mapping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unmapped {
    pub column: String,
    pub branch: Option<usize>,
    pub reason: String,
    pub check: String,
}

/// Columns per label (a column of a union counts once per branch).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportMapSummary {
    pub proven: usize,
    pub likely: usize,
    pub no_measure_yet: usize,
}

/// The whole answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReportMap {
    /// The report's model key.
    pub report: String,
    /// The Malloy sources the draft runs.
    pub primary_sources: Vec<String>,
    pub columns: Vec<ColumnMap>,
    /// A thin `.malloy` file that imports the model and queries it as the report does.
    pub draft_malloy: String,
    pub unmapped: Vec<Unmapped>,
    /// Parts of the report the draft does not express.
    pub not_carried_over: Vec<String>,
    pub summary: ReportMapSummary,
    /// Parts of the Malloy files that could not be read.
    pub warnings: Vec<String>,
}

/// Maps the output columns of `report` (a model key or name of `pipeline`) onto `malloy`.
pub fn map_report(
    pipeline: &Pipeline,
    report: &str,
    malloy: &MalloyModel,
    options: &ReportMapOptions<'_>,
) -> Result<ReportMap, ReportMapError> {
    if options.top == 0 {
        return Err(ReportMapError::ZeroTop);
    }
    let key = pipeline
        .resolve(report)
        .filter(|k| pipeline.models.contains_key(k))
        .ok_or_else(|| ReportMapError::UnknownModel(report.to_string()))?;
    let model = &pipeline.models[&key];
    if !model.is_query() || pipeline.model_query(&key).is_none() {
        return Err(ReportMapError::NotAQuery(key));
    }
    let columns = pipeline.output_columns(&key);
    if columns.is_empty() || columns.iter().any(|c| c == "*") {
        return Err(ReportMapError::NoColumns(key));
    }

    let definition_options = MetricDefinitionOptions::default();
    let per_column: Vec<(String, Vec<MetricDefinition>)> = columns
        .iter()
        .map(|c| {
            (
                c.clone(),
                union_branch_metric_definitions(pipeline, &key, c, &definition_options),
            )
        })
        .collect();
    let union_branches = shape::branch_count(pipeline, &key);
    let branches = per_column
        .iter()
        .map(|(_, d)| d.len())
        .max()
        .unwrap_or(1)
        .max(union_branches);
    // Branches are matched by position, which nested or unrelated unions break.
    let uneven = (union_branches > 1 && branches != union_branches)
        || per_column
            .iter()
            .any(|(_, d)| d.len() > 1 && d.len() != branches);
    let shapes: Vec<shape::BranchShape> = (0..branches)
        .map(|branch| {
            let mut shape = shape::read(pipeline, &key, branch);
            if uneven {
                shape
                    .problems
                    .push("the UNION branches cannot be told apart".into());
            }
            shape
        })
        .collect();

    let types = canon::Types::new(pipeline, options.schema);
    let referenced = referenced_columns(&per_column, &shapes, &types);
    let catalogue = catalogue::Catalogue::read(pipeline, malloy, &types, &referenced);

    let mut mapped: Vec<matching::Mapped> = Vec::new();
    for (branch, shape) in shapes.iter().enumerate() {
        for (column, definitions) in &per_column {
            let definition = definitions
                .get(branch)
                .or_else(|| definitions.first())
                .cloned()
                .unwrap_or_else(|| MetricDefinition::new(&key, column));
            mapped.push(matching::map_column(
                &catalogue,
                &types,
                shape,
                column,
                (branches > 1).then_some(branch + 1),
                definition,
                options.top,
            ));
        }
    }

    let drafted = draft::write(&key, &catalogue, &types, &shapes, &mut mapped);

    let mut summary = ReportMapSummary::default();
    let mut unmapped = Vec::new();
    for m in &mapped {
        match m.map.label {
            ColumnLabel::Proven => summary.proven += 1,
            ColumnLabel::Likely => summary.likely += 1,
            ColumnLabel::NoMeasureYet => {
                summary.no_measure_yet += 1;
                unmapped.push(Unmapped {
                    column: m.map.column.clone(),
                    branch: m.map.branch,
                    reason: m.unmapped_reason(),
                    check: m.map.check.clone().unwrap_or_else(|| {
                        "compare the column with a definition of the model".into()
                    }),
                });
            }
        }
    }
    let warnings = malloy
        .unknown
        .iter()
        .map(|u| {
            format!("{} {}: {}", u.file, u.what, u.reason)
                .trim()
                .to_string()
        })
        .collect();
    Ok(ReportMap {
        report: key,
        primary_sources: drafted.sources,
        columns: mapped.into_iter().map(|m| m.map).collect(),
        draft_malloy: drafted.text,
        unmapped,
        not_carried_over: drafted.not_carried_over,
        summary,
        warnings,
    })
}

/// The base columns each table is known to have because the report reads them.
fn referenced_columns(
    per_column: &[(String, Vec<MetricDefinition>)],
    shapes: &[shape::BranchShape],
    types: &canon::Types,
) -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut add = |text: &str| {
        for (table, column) in canon::columns_of(text) {
            out.entry(table).or_default().insert(column);
        }
    };
    for (_, definitions) in per_column {
        for definition in definitions {
            visit(definition, &mut add);
        }
    }
    for shape in shapes {
        for join in &shape.joins {
            for (a, b) in join.pairs.iter().flatten() {
                add(a);
                add(b);
            }
        }
    }
    for (table, columns) in out.iter_mut() {
        columns.extend(types.columns(table));
    }
    out
}

fn visit(definition: &MetricDefinition, add: &mut dyn FnMut(&str)) {
    if let Some(m) = &definition.measure {
        add(&m.expression);
    }
    if let Some(c) = &definition.conditional {
        add(&c.predicate);
    }
    for p in definition
        .row_scope
        .iter()
        .chain(definition.time_window.iter())
    {
        add(&p.predicate);
    }
    if let crate::metrics::MetricGrain::Keys(keys) = &definition.grain {
        for k in keys {
            add(k);
        }
    }
    if let Some(r) = &definition.ratio {
        visit(&r.numerator, add);
        visit(&r.denominator, add);
    }
}

//! The data model of a metric diff: plain, serializable data.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::metrics::definition::{ColumnRef, PredicateOrigin, SourceLocation};

/// The kind of a difference, in the order differences are listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DifferenceKind {
    /// `COUNT(DISTINCT x)` against a count (or another aggregate) over all rows.
    DistinctVsRows,
    /// Different aggregate functions, or an aggregate against a ratio or a row-level value.
    AggregateFunction,
    /// A different measured column or arithmetic.
    MeasureExpression,
    /// A condition (a filter, or the condition inside the aggregate) on side A only.
    RowScopeExtra,
    /// A condition on side B only.
    RowScopeMissing,
    /// Two different conditions on the same source columns.
    RowScopeConflict,
    /// The numerators of two ratios differ; `nested` holds the difference inside.
    RatioNumerator,
    /// The denominators of two ratios differ; `nested` holds the difference inside.
    RatioDenominator,
    /// What a zero denominator yields: an error, `NULL`, `0` or an IEEE value.
    ZeroDenominator,
    /// The constant multiplier, the constant offset or the rounding.
    Scale,
    /// `COALESCE` inside or around the aggregate, and what an aggregate yields with no match.
    NullHandling,
    /// Different `GROUP BY` keys.
    Grain,
    /// Different date or timestamp windows (or anchors).
    TimeWindow,
    /// A join that can repeat rows on one side only.
    Fanout,
    /// A part that could not be read, so it could not be compared.
    Unresolved,
}

impl DifferenceKind {
    /// The name used in JSON.
    pub fn name(self) -> &'static str {
        match self {
            DifferenceKind::DistinctVsRows => "distinct_vs_rows",
            DifferenceKind::AggregateFunction => "aggregate_function",
            DifferenceKind::MeasureExpression => "measure_expression",
            DifferenceKind::RowScopeExtra => "row_scope_extra",
            DifferenceKind::RowScopeMissing => "row_scope_missing",
            DifferenceKind::RowScopeConflict => "row_scope_conflict",
            DifferenceKind::RatioNumerator => "ratio_numerator",
            DifferenceKind::RatioDenominator => "ratio_denominator",
            DifferenceKind::ZeroDenominator => "zero_denominator",
            DifferenceKind::Scale => "scale",
            DifferenceKind::NullHandling => "null_handling",
            DifferenceKind::Grain => "grain",
            DifferenceKind::TimeWindow => "time_window",
            DifferenceKind::Fanout => "fanout",
            DifferenceKind::Unresolved => "unresolved",
        }
    }
}

/// How much a difference is expected to change the value. A rule per kind, written in
/// `docs/metric-consistency.md`; the severity is a convention, not a measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Low,
    Medium,
    High,
}

impl Severity {
    pub fn name(self) -> &'static str {
        match self {
            Severity::Low => "low",
            Severity::Medium => "medium",
            Severity::High => "high",
        }
    }
}

/// How the rows one side keeps relate to the rows the other keeps for the compared condition,
/// read from the prover's implication. Side A is "left".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PredicateRelation {
    /// Proven: every row the condition on A keeps, the one on B keeps too. The converse is not
    /// proven, so A is stricter or equal; two conditions the prover proves equivalent are not
    /// reported at all.
    Subset,
    /// The mirror of `Subset`: B implies A (proven), the converse is not.
    Superset,
    /// Neither implies the other and they are not proven disjoint. Only a candidate: the
    /// prover found no proof of either implication and no proof that no row satisfies both.
    Overlapping,
    /// Proven: no row satisfies both.
    Disjoint,
    /// Not decided (a condition outside the prover's fragment, or its budget ran out). Never
    /// read as equal.
    Unknown,
}

impl PredicateRelation {
    /// The relation seen from the other side.
    pub fn swapped(self) -> Self {
        match self {
            PredicateRelation::Subset => PredicateRelation::Superset,
            PredicateRelation::Superset => PredicateRelation::Subset,
            other => other,
        }
    }
}

/// Whether one grain rolls up to the other: the keys of the coarser one are a subset of the
/// finer one's, compared as sets of source columns (functional dependencies are not used).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrainRollup {
    /// A has all of B's keys and more: A rolls up to B.
    LeftFiner,
    /// B has all of A's keys and more: B rolls up to A.
    RightFiner,
    /// Neither key set contains the other.
    Incomparable,
}

/// One side of a difference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DifferenceSide {
    /// The part, as the normalized meaning text of the definition (`col:proj.raw.orders.status
    /// = 'x'`, `COUNT(DISTINCT col:proj.raw.orders.id)`), not the text as written: two
    /// spellings of one meaning have one fragment.
    pub fragment: String,
    /// Where the part is written, when it can be located unambiguously.
    pub location: Option<SourceLocation>,
    /// The model whose SQL wrote the part.
    pub origin_model: Option<String>,
    /// The clause a condition was written in. Context only: the same condition in `WHERE` and
    /// in an inner join's `ON` is not a difference.
    pub clause: Option<PredicateOrigin>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricDifference {
    pub kind: DifferenceKind,
    pub severity: Severity,
    /// The part on side A; `None` when only B has it.
    pub left: Option<DifferenceSide>,
    /// The part on side B; `None` when only A has it.
    pub right: Option<DifferenceSide>,
    /// One plain-English sentence.
    pub explanation: String,
    /// For `row_scope_conflict` and `time_window`: how the two conditions relate. Also set to
    /// `unknown` on `row_scope_extra` / `row_scope_missing` when it could not be decided that
    /// the other side's conditions do not already imply the condition.
    pub relation: Option<PredicateRelation>,
    /// For `ratio_numerator` and `ratio_denominator`: the differences inside that part.
    pub nested: Vec<MetricDifference>,
    /// For `grain`: whether one key set rolls up to the other.
    pub grain_rollup: Option<GrainRollup>,
}

/// The result of [`diff_metrics`](super::diff_metrics).
///
/// `equal_definitions` is **definitional** equality: nothing in the two definitions differs and
/// nothing is unresolved. It is not a proof that the two columns hold equal values: the data,
/// the contents of the upstream tables, and anything outside the definition are not compared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricDiff {
    pub left: ColumnRef,
    pub right: ColumnRef,
    pub differences: Vec<MetricDifference>,
    pub equal_definitions: bool,
}

/// What the prover may assume about source columns, written as source meanings
/// (`col:proj.raw.orders.id` or `proj.raw.orders.id`). The default assumes nothing.
#[derive(Debug, Clone, Default)]
pub struct MetricDiffOptions {
    /// Columns that are never `NULL`.
    pub not_null: BTreeSet<String>,
    /// Columns holding whole numbers (`INT64`).
    pub integer: BTreeSet<String>,
    /// Columns of an exact numeric type (`INT64`, `NUMERIC`, `BIGNUMERIC`).
    pub exact: BTreeSet<String>,
}

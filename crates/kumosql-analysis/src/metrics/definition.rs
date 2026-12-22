//! The data model of a metric definition. Plain data: serializable, comparable and independent
//! of the project it was read from.

use serde::{Deserialize, Serialize};

/// Where something is written: a project-relative file (forward slashes) and a 1-based line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceLocation {
    pub file: String,
    pub line: u32,
}

/// A column of a model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnRef {
    pub model: String,
    pub column: String,
}

/// The aggregate function. `COUNT(DISTINCT x)` is `Count` with [`Aggregate::distinct`]; there is
/// no separate count-distinct function. Any function not listed is `Other` with its upper-case
/// name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AggregateFunction {
    Sum,
    /// `COUNT`, `COUNTIF` and `COUNT(DISTINCT ...)`.
    Count,
    Avg,
    Min,
    Max,
    AnyValue,
    ApproxCountDistinct,
    ApproxQuantiles,
    Other(String),
}

impl AggregateFunction {
    /// The GoogleSQL name of the function.
    pub(crate) fn sql_name(&self) -> String {
        match self {
            AggregateFunction::Sum => "SUM".into(),
            AggregateFunction::Count => "COUNT".into(),
            AggregateFunction::Avg => "AVG".into(),
            AggregateFunction::Min => "MIN".into(),
            AggregateFunction::Max => "MAX".into(),
            AggregateFunction::AnyValue => "ANY_VALUE".into(),
            AggregateFunction::ApproxCountDistinct => "APPROX_COUNT_DISTINCT".into(),
            AggregateFunction::ApproxQuantiles => "APPROX_QUANTILES".into(),
            AggregateFunction::Other(name) => name.clone(),
        }
    }
}

/// What the aggregate is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Aggregate {
    pub function: AggregateFunction,
    pub distinct: bool,
}
/// What is aggregated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Measure {
    /// The normalized meaning text of the aggregated expression: `col:proj.raw.orders.amount`,
    /// or `*` for rows (`COUNT(*)`, `COUNTIF(p)`). `opaque:<SQL>` when it could not be resolved
    /// (and then `unresolved` says why).
    pub expression: String,
    /// The source columns the expression reads (`col:...` meanings), sorted.
    pub sources: Vec<String>,
    pub location: Option<SourceLocation>,
}

/// The clause a predicate came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PredicateOrigin {
    Where,
    /// A condition of a join's `ON` that holds on one side only.
    JoinOn,
    /// The existence condition of an inner join: rows without a match are dropped. Written
    /// `EXISTS_MATCH(<cross-side conditions>)`.
    InnerJoin,
    Qualify,
    Having,
    /// The predicate inside an aggregate (`COUNTIF(p)`, `SUM(IF(p, x, 0))`).
    Aggregate,
    /// A filter of a BI data source (a Tableau data-source filter): it limits the rows every
    /// field of the data source reads, like a `WHERE` the warehouse model does not have.
    DataSourceFilter,
}

/// A condition over source columns, with where it was written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedPredicate {
    /// Meaning text over source columns, parseable with
    /// `kumosql_pipeline::table_profile::meaning_tree`. Conjuncts of the same filter joined by
    /// `AND` only inside `conditional`, where one predicate stands for the whole condition.
    pub predicate: String,
    pub origin: PredicateOrigin,
    /// The model whose SQL wrote the predicate (the model itself, or one it reads from).
    pub origin_model: String,
    pub location: Option<SourceLocation>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ZeroDenominator {
    /// `a / b`: dividing by zero is an error.
    Error,
    /// `SAFE_DIVIDE(a, b)`, `a / NULLIF(b, 0)`, `IF(b = 0, NULL, a / b)`.
    Null,
    /// `COALESCE(SAFE_DIVIDE(a, b), 0)`, `IF(b = 0, 0, a / b)`.
    Zero,
    /// `IEEE_DIVIDE(a, b)`: infinity or NaN.
    IeeeSpecial,
    Unknown,
}

/// A division. Each side is a complete definition: its own aggregate, measure and conditional,
/// and the row scope, grain and fan-out of the `SELECT` in which that side is computed. A side
/// written inline in the ratio's own `SELECT` therefore repeats the ratio's row scope; a side
/// that reads a column of a CTE, subquery or model carries that source's scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricRatio {
    pub numerator: MetricDefinition,
    pub denominator: MetricDefinition,
    pub zero_denominator: ZeroDenominator,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoundingFunction {
    Round,
    Trunc,
    Ceil,
    Floor,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rounding {
    pub function: RoundingFunction,
    /// Digits after the decimal point (negative: before it).
    pub digits: i64,
}

/// `value = rounding(multiplier * core + offset)`, where `core` is the aggregate or ratio.
///
/// Numbers are exact rationals written as text (`"1"`, `"100"`, `"1/1000"`), never floats. The
/// pulled-out constants are mathematical: two spellings that differ only in floating-point
/// evaluation order (`100 * a / b` and `a / b * 100`) are the same scale.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scale {
    pub multiplier: String,
    pub offset: String,
    pub rounding: Option<Rounding>,
}

impl Default for Scale {
    fn default() -> Self {
        Scale {
            multiplier: "1".into(),
            offset: "0".into(),
            rounding: None,
        }
    }
}

/// The grain of the value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricGrain {
    /// A scalar aggregate: no `GROUP BY`.
    Table,
    /// The `GROUP BY` keys (or, for a column that is not aggregated, the model's grain) as
    /// source meanings, sorted.
    Keys(Vec<String>),
    Unknown(String),
}

/// A join that may repeat rows of the side it joins to: the joined side has no proven unique key
/// on the join columns. The definition states the risk; it does not judge it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanoutRisk {
    /// The joined table, model or CTE.
    pub join: String,
    /// The joined side's columns the join condition pins, by equating them with the other side
    /// or with a constant in `ON` (lower case), sorted. Empty when the condition pins none.
    pub keys: Vec<String>,
    pub origin_model: String,
    /// `no_proven_unique_key`, `join_columns_do_not_cover_key`, `join_can_multiply_rows` or
    /// `not_a_plain_join`.
    pub reason: String,
    pub location: Option<SourceLocation>,
}

/// The value of an aggregate when nothing contributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoMatchResult {
    Zero,
    Null,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NullHandling {
    /// `COALESCE(x, 0)` on what is aggregated: the default literal.
    pub measure_default: Option<String>,
    /// `COALESCE(SUM(x), 0)` on the aggregate: the default literal (applied before `scale`).
    pub result_default: Option<String>,
    /// The aggregate's value for a group that has rows but none that satisfy `conditional`
    /// (or, with no `conditional`, none with a non-NULL measure). `SUM(IF(p, x, 0))` is `Zero`,
    /// `SUM(IF(p, x, NULL))` is `Null`. Meaningful only when `aggregate` is set.
    pub no_match_result: NoMatchResult,
    /// The aggregate's value over no rows at all. Set only at `Table` grain (a scalar aggregate
    /// can run over an empty input: `COUNT` is `Zero`, `SUM` is `Null`); a group of a `GROUP BY`
    /// always has a row, so it is `None` there and `COUNTIF(p)` equals `SUM(IF(p, 1, 0))`.
    pub empty_input_result: Option<NoMatchResult>,
}

impl Default for NullHandling {
    fn default() -> Self {
        NullHandling {
            measure_default: None,
            result_default: None,
            no_match_result: NoMatchResult::Null,
            empty_input_result: None,
        }
    }
}

/// A part that could not be resolved.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Unresolved {
    /// `measure`, `conditional`, `row_scope`, `grain`, `aggregate`, `scale`, `column`, ...
    pub part: String,
    pub reason: String,
}

/// Everything that determines the value of one output column, in a form two columns can be
/// compared by: not only the expression, but the rows it reads, the grain it is computed at and
/// the joins that can repeat rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricDefinition {
    pub model: String,
    pub column: String,
    /// The column's `SELECT` item.
    pub location: Option<SourceLocation>,
    /// `None`: not aggregated here (a pass-through or a row-level expression).
    pub aggregate: Option<Aggregate>,
    pub measure: Option<Measure>,
    /// The predicate inside the aggregate.
    pub conditional: Option<ScopedPredicate>,
    /// Set when the column is a division; then `aggregate`, `measure` and `conditional` are
    /// `None`.
    pub ratio: Option<Box<MetricRatio>>,
    pub scale: Scale,
    /// Conjunctive normal form: every conjunct may itself be an `OR`. Sorted, without duplicates.
    pub row_scope: Vec<ScopedPredicate>,
    /// The conjuncts of the row scope that constrain a `DATE`, `TIMESTAMP` or `DATETIME` column.
    pub time_window: Vec<ScopedPredicate>,
    pub grain: MetricGrain,
    pub fanout_risk: Vec<FanoutRisk>,
    pub null_handling: NullHandling,
    /// Set when the column is an identity copy (`SELECT x`) of a column of an upstream model.
    pub passthrough_of: Option<ColumnRef>,
    pub unresolved: Vec<Unresolved>,
}

impl MetricDefinition {
    /// A definition with nothing known yet.
    pub fn new(model: impl Into<String>, column: impl Into<String>) -> Self {
        MetricDefinition {
            model: model.into(),
            column: column.into(),
            location: None,
            aggregate: None,
            measure: None,
            conditional: None,
            ratio: None,
            scale: Scale::default(),
            row_scope: Vec::new(),
            time_window: Vec::new(),
            grain: MetricGrain::Unknown("not_determined".into()),
            fanout_risk: Vec::new(),
            null_handling: NullHandling::default(),
            passthrough_of: None,
            unresolved: Vec::new(),
        }
    }

    /// The definition with every source location cleared, in the sides of a ratio too. Two
    /// definitions of columns with the same names then compare with `==` by what they mean.
    pub fn without_locations(&self) -> MetricDefinition {
        let mut d = self.clone();
        d.visit_mut(&mut |d| {
            d.location = None;
            if let Some(m) = &mut d.measure {
                m.location = None;
            }
            if let Some(c) = &mut d.conditional {
                c.location = None;
            }
            for p in d.row_scope.iter_mut().chain(d.time_window.iter_mut()) {
                p.location = None;
            }
            for f in &mut d.fanout_risk {
                f.location = None;
            }
        });
        d
    }

    /// The definition reduced to its meaning: no locations, no model or column names, no
    /// provenance (the model or clause that wrote each predicate or join, `passthrough_of`), and
    /// the row scope read as a set of conditions. A condition written in `WHERE` on one side and
    /// in an inner join's `ON` on the other keeps the same rows, so the clause is not compared:
    /// every row-scope and time-window predicate reads as [`PredicateOrigin::Where`] here.
    ///
    /// Equal views mean the same metric. Unequal views do not mean different values: the
    /// normalization is syntactic, so definitions equal only by arithmetic or by project facts
    /// have different views. Deciding that is the prover's job, not this comparison's.
    pub fn semantic_view(&self) -> MetricDefinition {
        let mut d = self.without_locations();
        d.visit_mut(&mut |d| {
            d.model.clear();
            d.column.clear();
            d.passthrough_of = None;
            if let Some(c) = &mut d.conditional {
                c.origin_model.clear();
            }
            for list in [&mut d.row_scope, &mut d.time_window] {
                for p in list.iter_mut() {
                    p.origin_model.clear();
                    p.origin = PredicateOrigin::Where;
                }
                list.sort_by(|a, b| a.predicate.cmp(&b.predicate));
                list.dedup();
            }
            for f in &mut d.fanout_risk {
                f.origin_model.clear();
            }
            d.fanout_risk
                .sort_by(|a, b| (&a.join, &a.reason, &a.keys).cmp(&(&b.join, &b.reason, &b.keys)));
            d.fanout_risk.dedup();
        });
        d
    }

    /// Whether two definitions describe the same metric: equal after [`Self::semantic_view`].
    /// A definition with unresolved parts is never semantically equal to anything, itself
    /// included: what could not be read cannot be shown equal.
    pub fn semantic_eq(&self, other: &MetricDefinition) -> bool {
        self.fully_resolved()
            && other.fully_resolved()
            && self.semantic_view() == other.semantic_view()
    }

    /// Whether nothing, in this definition or in the sides of a ratio, is unresolved, and the grain
    /// is known.
    pub fn fully_resolved(&self) -> bool {
        self.unresolved.is_empty()
            && !matches!(self.grain, MetricGrain::Unknown(_))
            && self
                .ratio
                .as_ref()
                .is_none_or(|r| r.numerator.fully_resolved() && r.denominator.fully_resolved())
    }

    fn visit_mut(&mut self, f: &mut dyn FnMut(&mut MetricDefinition)) {
        f(self);
        if let Some(ratio) = &mut self.ratio {
            ratio.numerator.visit_mut(f);
            ratio.denominator.visit_mut(f);
        }
    }
}

/// The JSON document of `kumosql metric-definition`: one definition per output column.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricDefinitions {
    pub definitions: Vec<MetricDefinition>,
}

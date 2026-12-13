//! Descriptions of the relational steps facts travel through.
//!
//! A [`Step`] says **what a query does to rows**, in terms of relation and column names only.
//! It is plain data: this crate never reads SQL, projects or lineage. A loader (see
//! `kumosql-pipeline`'s `fact_propagation` module) turns a parsed query and its column lineage
//! into steps, and the [`Propagator`](crate::propagation::Propagator) carries facts across them.
//!
//! A query that does several things is described by several steps joined by **synthetic
//! relations** the loader names (`model#where`, `model#branch0`). The relations are real in the
//! derivation graph, which is what lets an explanation show every hop.
//!
//! # Honesty rule
//!
//! A step must never claim more than the query does. A column the loader cannot trace is an
//! opaque binding, a condition it cannot express is left out of a filter (and the filter is
//! marked incomplete), and anything it cannot describe at all is a [`Step::Opaque`]. Facts are
//! dropped there: *unknown over wrong*.

use serde::{Deserialize, Serialize};

use crate::ident::{Column, Relation};
use crate::predicate::Predicate;

/// The status of one guarantee of a [`ValueTransform`], as the loader established it.
///
/// Only [`Established`](TransferGuarantee::Established) lets a fact cross. Reasons are static,
/// structure-only explanations, never data.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TransferGuarantee {
    /// Proved for every value of the input domain.
    Established {
        /// Why.
        reason: String,
    },
    /// Refuted: a counterexample exists in the input domain.
    Violated {
        /// The counterexample, in words.
        reason: String,
    },
    /// Not known (an unresolved type, an unsupported function).
    Unknown {
        /// Why.
        reason: String,
    },
}

impl TransferGuarantee {
    /// An established guarantee.
    pub fn established(reason: impl Into<String>) -> Self {
        Self::Established {
            reason: reason.into(),
        }
    }

    /// A refuted guarantee.
    pub fn violated(reason: impl Into<String>) -> Self {
        Self::Violated {
            reason: reason.into(),
        }
    }

    /// A guarantee that is not known.
    pub fn unknown(reason: impl Into<String>) -> Self {
        Self::Unknown {
            reason: reason.into(),
        }
    }

    /// True only for [`Established`](TransferGuarantee::Established).
    pub fn is_established(&self) -> bool {
        matches!(self, Self::Established { .. })
    }

    /// The explanation.
    pub fn reason(&self) -> &str {
        match self {
            Self::Established { reason } | Self::Violated { reason } | Self::Unknown { reason } => {
                reason
            }
        }
    }
}

/// A deterministic scalar function `f` of **one** input column, evaluated per row, with what the
/// loader proved about it on the column's full domain. Only successful evaluations count: a row
/// whose evaluation fails makes the query fail.
///
/// The propagation rules read only the three guarantees, never `function`:
///
/// | Fact about the input column | Crosses to the output when |
/// | --- | --- |
/// | non-null | `null_faithful` |
/// | part of a null-safe key or determinant | `reflects` |
/// | part of a SQL-matching key or determinant | `reflects` and `null_faithful` |
/// | a dependent of a functional dependency | `preserves` |
/// | anything else (row predicates, scopes, inclusions) | never: values change |
///
/// `kumosql-pipeline` fills the guarantees from `kumosql_prover::comparison::Transform`. This
/// crate does not check them. A loader must mark a guarantee established only when it proved it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValueTransform {
    /// What the function is, for diagnostics (structure only: `CAST(INT64 AS NUMERIC)`).
    pub function: String,
    /// Equal inputs give equal outputs, comparing null-safely (`NULL` with `NULL`).
    pub preserves: TransferGuarantee,
    /// Equal outputs imply equal inputs, comparing null-safely (injectivity).
    pub reflects: TransferGuarantee,
    /// The output is `NULL` exactly when the input is.
    pub null_faithful: TransferGuarantee,
}

/// Where one output column of a step gets its value.
///
/// `#[non_exhaustive]`: later releases may add sources. A rule that does not know one must treat
/// it as opaque.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ColumnSource {
    /// The input column's value, unchanged: a direct projection or a rename. Nothing else
    /// qualifies. A cast, arithmetic, `COALESCE` or a struct field read is [`Transformed`] when
    /// the loader proved what the function guarantees, and [`Opaque`] otherwise.
    ///
    /// [`Opaque`]: ColumnSource::Opaque
    /// [`Transformed`]: ColumnSource::Transformed
    Column {
        /// The input column.
        name: Column,
    },
    /// A deterministic function of one input column whose guarantees the loader proved. Only the
    /// facts that [`ValueTransform`] lists cross it, renamed.
    Transformed {
        /// The input column.
        name: Column,
        /// The function and its guarantees.
        transform: ValueTransform,
    },
    /// A value computed by an expression the rules do not model. No fact about it flows.
    Opaque {
        /// Why (for diagnostics; structure only, never data).
        reason: String,
        /// The input columns the expression reads. Used only to explain why a fact about one of
        /// them stopped (it survives nowhere as itself).
        #[serde(default)]
        reads: Vec<Column>,
    },
}

/// One output column of a step and where it comes from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnBinding {
    /// The output column name.
    pub output: Column,
    /// Its source.
    pub source: ColumnSource,
}

impl ColumnBinding {
    /// An output column that is the input column `source` unchanged.
    pub fn direct(output: impl Into<Column>, source: impl Into<Column>) -> Self {
        Self {
            output: output.into(),
            source: ColumnSource::Column {
                name: source.into(),
            },
        }
    }

    /// An output column that is `transform` applied to the input column `source`.
    pub fn transformed(
        output: impl Into<Column>,
        source: impl Into<Column>,
        transform: ValueTransform,
    ) -> Self {
        Self {
            output: output.into(),
            source: ColumnSource::Transformed {
                name: source.into(),
                transform,
            },
        }
    }

    /// An output column computed by an unmodeled expression reading `reads`.
    pub fn opaque<C: Into<Column>>(
        output: impl Into<Column>,
        reason: impl Into<String>,
        reads: impl IntoIterator<Item = C>,
    ) -> Self {
        Self {
            output: output.into(),
            source: ColumnSource::Opaque {
                reason: reason.into(),
                reads: reads.into_iter().map(Into::into).collect(),
            },
        }
    }
}

/// `SELECT` list over one relation, one output row per input row, no other effect.
///
/// Facts whose columns are all available unchanged flow through (renamed). Keys, non-null
/// columns and dependencies can also cross a [`ColumnSource::Transformed`] column, as far as its
/// proved guarantees allow. Dropping a column can only lose facts, never invent them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectStep {
    /// The relation read.
    pub input: Relation,
    /// The relation produced.
    pub output: Relation,
    /// The output columns, in order.
    pub columns: Vec<ColumnBinding>,
}

impl ProjectStep {
    /// A projection with no columns yet.
    pub fn new(input: impl Into<Relation>, output: impl Into<Relation>) -> Self {
        Self {
            input: input.into(),
            output: output.into(),
            columns: Vec::new(),
        }
    }

    /// Adds an output column that is the input column `source` unchanged.
    #[must_use]
    pub fn column(mut self, output: impl Into<Column>, source: impl Into<Column>) -> Self {
        self.columns.push(ColumnBinding::direct(output, source));
        self
    }

    /// Adds an output column that is `transform` applied to the input column `source`.
    #[must_use]
    pub fn transformed_column(
        mut self,
        output: impl Into<Column>,
        source: impl Into<Column>,
        transform: ValueTransform,
    ) -> Self {
        self.columns
            .push(ColumnBinding::transformed(output, source, transform));
        self
    }

    /// Adds an output column computed by an unmodeled expression.
    #[must_use]
    pub fn opaque_column<C: Into<Column>>(
        mut self,
        output: impl Into<Column>,
        reason: impl Into<String>,
        reads: impl IntoIterator<Item = C>,
    ) -> Self {
        self.columns
            .push(ColumnBinding::opaque(output, reason, reads));
        self
    }
}

/// A step that keeps a **sub-bag** of the input rows and leaves the columns alone: `WHERE`,
/// `HAVING`, `QUALIFY`, `LIMIT`, `DISTINCT` and sampling.
///
/// `predicate` holds for every kept row (`TRUE`, not merely not-`FALSE`). It may be only part of
/// the real condition: dropping a conjunct of a `WHERE` leaves a weaker, still true statement.
/// What it cannot be is stronger than the query, which is why [`complete`](Self::complete)
/// exists.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterStep {
    /// The relation read.
    pub input: Relation,
    /// The relation produced (same columns).
    pub output: Relation,
    /// A condition every kept row makes `TRUE`.
    pub predicate: Predicate,
    /// True when `predicate` is **exactly** the condition: a row is kept if and only if it makes
    /// it `TRUE`. Only then can an inclusion into this relation survive (when the child
    /// guarantees the condition). `LIMIT`, `QUALIFY` and any partly modeled `WHERE` are
    /// incomplete.
    pub complete: bool,
    /// For `SELECT DISTINCT`: every column of the input. Rows are then also deduplicated under
    /// null-safe equality of these columns.
    #[serde(default)]
    pub deduplicate: Option<Vec<Column>>,
}

impl FilterStep {
    /// A `WHERE` that is exactly `predicate`.
    pub fn where_clause(
        input: impl Into<Relation>,
        output: impl Into<Relation>,
        predicate: Predicate,
    ) -> Self {
        Self {
            input: input.into(),
            output: output.into(),
            predicate,
            complete: true,
            deduplicate: None,
        }
    }

    /// An unknown subset of the rows (`LIMIT`, an unmodeled `QUALIFY`, ...). Says nothing about
    /// which rows are kept.
    pub fn subset(input: impl Into<Relation>, output: impl Into<Relation>) -> Self {
        Self {
            input: input.into(),
            output: output.into(),
            predicate: Predicate::True,
            complete: false,
            deduplicate: None,
        }
    }

    /// Marks the predicate as only part of the real condition.
    #[must_use]
    pub fn incomplete(mut self) -> Self {
        self.complete = false;
        self
    }

    /// Deduplicates on `columns`, which must be every column of the input (`SELECT DISTINCT`).
    #[must_use]
    pub fn distinct_over<C: Into<Column>>(mut self, columns: impl IntoIterator<Item = C>) -> Self {
        self.deduplicate = Some(columns.into_iter().map(Into::into).collect());
        self.complete = false;
        self
    }
}

/// One grouping expression of a [`GroupStep`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupKey {
    /// The input column, when the key is a plain column reference; `None` for an expression.
    pub source: Option<Column>,
    /// The output column that carries the key's value (the same expression as the key), or
    /// `None` when the key is not selected.
    pub output: Option<Column>,
}

impl GroupKey {
    /// A key that is the input column `source`, selected as `output`.
    pub fn column(source: impl Into<Column>, output: impl Into<Column>) -> Self {
        Self {
            source: Some(source.into()),
            output: Some(output.into()),
        }
    }

    /// A key that is an expression, selected as `output`.
    pub fn expression(output: impl Into<Column>) -> Self {
        Self {
            source: None,
            output: Some(output.into()),
        }
    }

    /// A key that groups but is not selected.
    pub fn hidden(source: Option<Column>) -> Self {
        Self {
            source,
            output: None,
        }
    }
}

/// `GROUP BY keys` with a select list of keys and aggregates (plain `GROUP BY` only: `ROLLUP`,
/// `CUBE` and `GROUPING SETS` add subtotal rows and are an [`OpaqueStep`]).
///
/// Output rows are the distinct null-safe key tuples of the input: one row per group, and one
/// row in total when there are no keys.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupStep {
    /// The relation read.
    pub input: Relation,
    /// The relation produced.
    pub output: Relation,
    /// The grouping expressions.
    pub keys: Vec<GroupKey>,
    /// Every other output column: aggregates and expressions of keys and aggregates.
    pub aggregates: Vec<Column>,
}

impl GroupStep {
    /// A grouping with no keys yet.
    pub fn new(input: impl Into<Relation>, output: impl Into<Relation>) -> Self {
        Self {
            input: input.into(),
            output: output.into(),
            keys: Vec::new(),
            aggregates: Vec::new(),
        }
    }

    /// Adds a key.
    #[must_use]
    pub fn key(mut self, key: GroupKey) -> Self {
        self.keys.push(key);
        self
    }

    /// Adds an aggregate (or other non-key) output column.
    #[must_use]
    pub fn aggregate(mut self, output: impl Into<Column>) -> Self {
        self.aggregates.push(output.into());
        self
    }
}

/// One input of a [`UnionStep`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnionBranch {
    /// The relation the branch produces. Distinct per branch.
    pub relation: Relation,
    /// For every output column (same order as [`UnionStep::columns`]) the branch column that
    /// feeds it. Set operations line up columns by position, so the loader has already
    /// resolved `BY NAME` and `CORRESPONDING`.
    pub columns: Vec<Column>,
}

/// `UNION ALL` (or `UNION DISTINCT`) of two or more branches.
///
/// `INTERSECT` and `EXCEPT` are an [`OpaqueStep`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnionStep {
    /// The relation produced.
    pub output: Relation,
    /// The output columns, in order.
    pub columns: Vec<Column>,
    /// The branches.
    pub branches: Vec<UnionBranch>,
    /// `UNION DISTINCT`: the output is also a set (unique on all columns, null-safe).
    #[serde(default)]
    pub distinct: bool,
}

impl UnionStep {
    /// A union with no branches yet.
    pub fn new<C: Into<Column>>(
        output: impl Into<Relation>,
        columns: impl IntoIterator<Item = C>,
    ) -> Self {
        Self {
            output: output.into(),
            columns: columns.into_iter().map(Into::into).collect(),
            branches: Vec::new(),
            distinct: false,
        }
    }

    /// Adds a branch whose columns feed the output columns in order.
    #[must_use]
    pub fn branch<C: Into<Column>>(
        mut self,
        relation: impl Into<Relation>,
        columns: impl IntoIterator<Item = C>,
    ) -> Self {
        self.branches.push(UnionBranch {
            relation: relation.into(),
            columns: columns.into_iter().map(Into::into).collect(),
        });
        self
    }

    /// Marks the union as `UNION DISTINCT`.
    #[must_use]
    pub fn distinct(mut self) -> Self {
        self.distinct = true;
        self
    }
}

/// The kind of join. `#[non_exhaustive]`: later releases may add kinds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum JoinKind {
    /// `INNER JOIN`.
    Inner,
    /// `LEFT [OUTER] JOIN`.
    Left,
    /// `RIGHT [OUTER] JOIN`.
    Right,
    /// `FULL [OUTER] JOIN`.
    Full,
    /// `CROSS JOIN` and comma joins.
    Cross,
    /// A semi join: the left rows that have **at least one** match, each exactly once
    /// (`WHERE EXISTS (...)`, a top-level `IN (subquery)`). The output has only left columns;
    /// [`JoinStep::right`] supplies none.
    Semi,
    /// An anti join: the left rows that have **no** match (`WHERE NOT EXISTS (...)`). Only left
    /// columns. `NOT IN (subquery)` is **not** an anti join: it is `UNKNOWN` when the subquery
    /// returns a `NULL`, so a loader must leave it out of the step.
    Anti,
}

impl JoinKind {
    /// A stable snake_case name.
    pub fn name(self) -> &'static str {
        match self {
            JoinKind::Inner => "inner",
            JoinKind::Left => "left",
            JoinKind::Right => "right",
            JoinKind::Full => "full",
            JoinKind::Cross => "cross",
            JoinKind::Semi => "semi",
            JoinKind::Anti => "anti",
        }
    }
}

/// One side of a [`JoinStep`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoinSide {
    /// The relation read.
    pub relation: Relation,
    /// The output columns this side supplies, each the side's column unchanged or opaque.
    pub columns: Vec<ColumnBinding>,
}

fn always() -> Predicate {
    Predicate::True
}

fn is_always(p: &Predicate) -> bool {
    p.is_always()
}

/// A join of two relations. Facts cross it through
/// [`JoinRule`](crate::propagation::JoinRule), and
/// [`JoinAnalysis`](crate::propagation::JoinAnalysis) answers coverage, multiplicity and grain
/// questions about it.
///
/// # The join condition
///
/// The real `ON` condition is the **conjunction** of
///
/// * `equi_keys`: pairs the condition equates with `=` (a `NULL` on either side matches
///   nothing),
/// * [`left_condition`](Self::left_condition): conjuncts that read only left columns,
/// * [`right_condition`](Self::right_condition): conjuncts that read only right columns,
/// * [`residual`](Self::residual): everything the loader could not express as the above, which
///   may read both sides.
///
/// A `None` residual means the condition is **exactly** the first three. Every name in
/// `equi_keys` and in the two conditions is a column of the **input relation** of its side, not
/// of the output. `USING` is the equi keys.
///
/// What a rule may conclude is bounded by the unmodeled part: a residual can only make matches
/// rarer, so it never breaks an *at most one match* guarantee but always defeats an *at least one
/// match* guarantee. Semi and anti joins supply no right columns. The struct is
/// `#[non_exhaustive]`: new fields are additive.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct JoinStep {
    /// The relation produced.
    pub output: Relation,
    /// The join kind.
    pub kind: JoinKind,
    /// The left input and the output columns it supplies.
    pub left: JoinSide,
    /// The right input and the output columns it supplies.
    pub right: JoinSide,
    /// Pairs of (left column, right column) the `ON`/`USING` condition equates with `=`.
    pub equi_keys: Vec<(Column, Column)>,
    /// `ON` conjuncts over left columns only (`ON ... AND o.status = 'open'`). A left row that
    /// does not make this `TRUE` matches nothing; in a left join it is still kept.
    #[serde(default = "always", skip_serializing_if = "is_always")]
    pub left_condition: Predicate,
    /// `ON` conjuncts over right columns only (`ON ... AND c.active`). Only right rows that make
    /// it `TRUE` can match.
    #[serde(default = "always", skip_serializing_if = "is_always")]
    pub right_condition: Predicate,
    /// Anything else in the join condition, as text for diagnostics. `None` means the condition
    /// is exactly the equi keys and the two side conditions. A `Some` residual changes which rows
    /// match and must be respected by any rule that reasons about coverage.
    pub residual: Option<String>,
}

impl JoinStep {
    /// A join of `left` and `right` with no columns or keys yet.
    pub fn new(
        output: impl Into<Relation>,
        kind: JoinKind,
        left: impl Into<Relation>,
        right: impl Into<Relation>,
    ) -> Self {
        Self {
            output: output.into(),
            kind,
            left: JoinSide {
                relation: left.into(),
                columns: Vec::new(),
            },
            right: JoinSide {
                relation: right.into(),
                columns: Vec::new(),
            },
            equi_keys: Vec::new(),
            left_condition: Predicate::True,
            right_condition: Predicate::True,
            residual: None,
        }
    }

    /// Adds an equality `left = right` to the join condition.
    #[must_use]
    pub fn on(mut self, left: impl Into<Column>, right: impl Into<Column>) -> Self {
        self.equi_keys.push((left.into(), right.into()));
        self
    }

    /// Adds an output column supplied unchanged by the left side.
    #[must_use]
    pub fn left_column(mut self, output: impl Into<Column>, source: impl Into<Column>) -> Self {
        self.left
            .columns
            .push(ColumnBinding::direct(output, source));
        self
    }

    /// Adds an output column supplied unchanged by the right side.
    #[must_use]
    pub fn right_column(mut self, output: impl Into<Column>, source: impl Into<Column>) -> Self {
        self.right
            .columns
            .push(ColumnBinding::direct(output, source));
        self
    }

    /// Adds `ON` conjuncts over left columns only. Repeated calls add conjuncts.
    #[must_use]
    pub fn with_left_condition(mut self, condition: Predicate) -> Self {
        self.left_condition = Predicate::all([self.left_condition, condition]).normalized();
        self
    }

    /// Adds `ON` conjuncts over right columns only. Repeated calls add conjuncts.
    #[must_use]
    pub fn with_right_condition(mut self, condition: Predicate) -> Self {
        self.right_condition = Predicate::all([self.right_condition, condition]).normalized();
        self
    }

    /// Records a condition beyond the equi keys and the side conditions.
    #[must_use]
    pub fn with_residual(mut self, residual: impl Into<String>) -> Self {
        self.residual = Some(residual.into());
        self
    }
}

/// Why a step is opaque.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum OpaqueKind {
    /// An incremental model: its rows depend on earlier runs. Facts stop here until an explicit
    /// watermark contract (issue #77) says what carries across.
    Incremental,
    /// A query shape the rules do not model (`INTERSECT`, `EXCEPT`, `UNNEST`, window or
    /// `PIVOT` outputs, `ROLLUP`, table functions, ...).
    Unmodeled,
    /// Lineage could not be established (a `*` over unknown columns, a trace timeout, a
    /// script).
    UnknownLineage,
}

impl OpaqueKind {
    /// A stable snake_case name.
    pub fn name(self) -> &'static str {
        match self {
            OpaqueKind::Incremental => "incremental",
            OpaqueKind::Unmodeled => "unmodeled",
            OpaqueKind::UnknownLineage => "unknown_lineage",
        }
    }
}

/// A transformation the rules do not model. Every fact about an input is dropped, with the
/// reason.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpaqueStep {
    /// The relations read.
    pub inputs: Vec<Relation>,
    /// The relation produced.
    pub output: Relation,
    /// The class of reason.
    pub kind: OpaqueKind,
    /// Details for diagnostics: structure only, never data.
    pub detail: String,
}

impl OpaqueStep {
    /// An opaque step.
    pub fn new<R: Into<Relation>>(
        inputs: impl IntoIterator<Item = R>,
        output: impl Into<Relation>,
        kind: OpaqueKind,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            inputs: inputs.into_iter().map(Into::into).collect(),
            output: output.into(),
            kind,
            detail: detail.into(),
        }
    }
}

/// One relational step. `#[non_exhaustive]`: later releases add steps; a rule that does not
/// know a step must not claim it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Step {
    /// See [`ProjectStep`].
    Project(ProjectStep),
    /// See [`FilterStep`].
    Filter(FilterStep),
    /// See [`GroupStep`].
    Group(GroupStep),
    /// See [`UnionStep`].
    Union(UnionStep),
    /// See [`JoinStep`].
    Join(JoinStep),
    /// See [`OpaqueStep`].
    Opaque(OpaqueStep),
}

impl Step {
    /// The relation the step produces.
    pub fn output(&self) -> &Relation {
        match self {
            Step::Project(s) => &s.output,
            Step::Filter(s) => &s.output,
            Step::Group(s) => &s.output,
            Step::Union(s) => &s.output,
            Step::Join(s) => &s.output,
            Step::Opaque(s) => &s.output,
        }
    }

    /// The relations the step reads, in a deterministic order, without repeats.
    pub fn inputs(&self) -> Vec<&Relation> {
        let mut v: Vec<&Relation> = match self {
            Step::Project(s) => vec![&s.input],
            Step::Filter(s) => vec![&s.input],
            Step::Group(s) => vec![&s.input],
            Step::Union(s) => s.branches.iter().map(|b| &b.relation).collect(),
            Step::Join(s) => vec![&s.left.relation, &s.right.relation],
            Step::Opaque(s) => s.inputs.iter().collect(),
        };
        let mut seen = std::collections::BTreeSet::new();
        v.retain(|r| seen.insert(*r));
        v
    }

    /// A stable snake_case name for the kind of step.
    pub fn kind_name(&self) -> &'static str {
        match self {
            Step::Project(_) => "project",
            Step::Filter(_) => "filter",
            Step::Group(_) => "group",
            Step::Union(_) => "union",
            Step::Join(_) => "join",
            Step::Opaque(_) => "opaque",
        }
    }
}

impl From<ProjectStep> for Step {
    fn from(s: ProjectStep) -> Self {
        Step::Project(s)
    }
}
impl From<FilterStep> for Step {
    fn from(s: FilterStep) -> Self {
        Step::Filter(s)
    }
}
impl From<GroupStep> for Step {
    fn from(s: GroupStep) -> Self {
        Step::Group(s)
    }
}
impl From<UnionStep> for Step {
    fn from(s: UnionStep) -> Self {
        Step::Union(s)
    }
}
impl From<JoinStep> for Step {
    fn from(s: JoinStep) -> Self {
        Step::Join(s)
    }
}
impl From<OpaqueStep> for Step {
    fn from(s: OpaqueStep) -> Self {
        Step::Opaque(s)
    }
}

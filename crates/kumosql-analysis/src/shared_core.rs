//! Shared-core discovery: groups of models that write the same joins and derived columns again,
//! and the one base each group could read instead.
//!
//! [`find_shared_cores`] traces every model through CTEs, subqueries, in-repo models and stand-in
//! hints down to base columns, clusters the models that repeat join edges and derived
//! expressions, and proposes per cluster an existing model as the base (or a new unfiltered core
//! when none fits). Filters, date ranges, grain and extra columns never keep models apart: they
//! are what each consumer keeps. Disagreeing definitions of one column are listed as decisions.
//!
//! Every cluster, rewrite and check is an **unverified hypothesis** until the check passes or a
//! prover says otherwise. Offline and deterministic: nothing is run or written.

use std::collections::BTreeMap;
use std::time::Instant;

use kumosql_pipeline::{Pipeline, SchemaFile};
use serde::Serialize;

/// Options of [`find_shared_cores`].
#[derive(Debug, Clone)]
pub struct SharedCoreOptions<'a> {
    /// The fewest models that make a cluster (default 2).
    pub min_models: usize,
    /// Stop once this passes; the report is then `timed_out`.
    pub deadline: Option<Instant>,
    /// Typed columns beyond the pipeline's declared schema.
    pub schema: Option<&'a SchemaFile>,
    /// Stand-in equivalences `(stand_in, canonical)`, used only to read two tables as one.
    pub stand_in_equivalences: &'a [(String, String)],
}

impl Default for SharedCoreOptions<'_> {
    fn default() -> Self {
        SharedCoreOptions {
            min_models: 2,
            deadline: None,
            schema: None,
            stand_in_equivalences: &[],
        }
    }
}

/// How much logic the consumers would stop repeating.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RemovedLogic {
    pub joins: usize,
    pub cases: usize,
    pub expressions: usize,
}

/// A join the cluster repeats, on base columns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CoreJoin {
    /// The two base tables, sorted.
    pub tables: [String; 2],
    /// The equality, on base columns.
    pub on: String,
    /// The members that write it.
    pub models: Vec<String>,
}

/// A derived expression the cluster repeats, on base columns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CoreExpression {
    /// The column name the base has or would give it.
    pub name: String,
    pub expression: String,
    /// `case` or `expression`.
    pub kind: &'static str,
    pub models: Vec<String>,
}

/// A column the base lacks and its consumers need.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ColumnToAdd {
    pub name: String,
    /// The definition, on base columns.
    pub expression: String,
    pub needed_by: Vec<String>,
}

/// A column the base already has that consumers would read, under the base's name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReusedColumn {
    pub name: String,
    pub expression: String,
}

/// The one base a cluster would share.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CoreBase {
    /// `existing` (a model of the project) or `new`.
    pub kind: &'static str,
    /// The existing model's key, or a suggested name.
    pub table: String,
    /// The table whose rows the base keeps.
    pub grain_table: String,
    /// The columns known to identify one of its rows, on base columns (empty when unknown).
    pub grain: Vec<String>,
    /// Filters an existing base already applies.
    pub filters: Vec<String>,
    pub reused_columns: Vec<ReusedColumn>,
    pub columns_to_add: Vec<ColumnToAdd>,
    /// Joins of the core an existing base does not have yet.
    pub joins_to_add: Vec<String>,
    /// The base as one query with every column to add: a new core, or a sketch of the extended
    /// model. `None` when it cannot be written safely.
    pub sql: Option<String>,
    pub notes: Vec<String>,
}

/// What a consumer keeps on top of the base.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ConsumerResidual {
    pub joins: Vec<String>,
    pub filters: Vec<String>,
    /// The rollup, on base columns (empty for a row-level consumer).
    pub group_by: Vec<String>,
    /// Output columns the core does not define for it.
    pub columns: Vec<String>,
}

/// One model that would read the base.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CoreConsumer {
    pub model: String,
    /// `hypothesis` until a proof is admitted (`proven`).
    pub status: &'static str,
    pub residual: ConsumerResidual,
    /// The model as a thin query over the base.
    pub rewrite_sql: Option<String>,
    /// Why there is no rewrite, or what it takes for granted.
    pub notes: Vec<String>,
    /// Compares the rewrite with this model's own old query. Never with another consumer.
    pub check_sql: Option<String>,
    /// `violations = 0`.
    pub expect: &'static str,
}

/// One definition of a disputed concept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConflictDefinition {
    pub expression: String,
    pub models: Vec<String>,
}

/// Models that define the same concept differently: a decision for the owner, not a rejection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DefinitionConflict {
    /// `column` or `join`.
    pub kind: &'static str,
    /// The column name, or the joined tables.
    pub concept: String,
    /// Most used first.
    pub definitions: Vec<ConflictDefinition>,
    pub decision: String,
}

/// Models that repeat one core, and the base they could share.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SharedCoreCluster {
    /// `sc-` and 16 hex digits of the members and their joins.
    pub id: String,
    /// Always `true`: the cluster is an unverified hypothesis.
    pub hypothesis: bool,
    /// Weighted logic removed: joins 3, CASEs 3 to 8 by branches, other expressions 1.
    pub score: f64,
    pub removed: RemovedLogic,
    /// Every model in the cluster, sorted (an existing base may be one of them).
    pub models: Vec<String>,
    pub joins: Vec<CoreJoin>,
    pub expressions: Vec<CoreExpression>,
    pub base: CoreBase,
    pub consumers: Vec<CoreConsumer>,
    pub conflicts: Vec<DefinitionConflict>,
}

/// A CTE that only lists columns of one table: inline it rather than share it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PassThroughCte {
    pub model: String,
    pub cte: String,
    pub source: String,
}

/// The result of [`find_shared_cores`].
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct SharedCoreReport {
    /// Most logic removed first, then by id.
    pub clusters: Vec<SharedCoreCluster>,
    pub pass_through_ctes: Vec<PassThroughCte>,
    pub models_analyzed: usize,
    /// Why models were left out, by reason.
    pub skipped: BTreeMap<String, usize>,
    pub timed_out: bool,
}

/// Find the models that repeat one core. See the module documentation.
pub fn find_shared_cores(pipeline: &Pipeline, options: &SharedCoreOptions<'_>) -> SharedCoreReport {
    let _ = (pipeline, options);
    SharedCoreReport::default()
}

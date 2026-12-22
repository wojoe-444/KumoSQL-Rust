//! Value types shared by the pipeline modules, and the completeness rules that keep failures local.
//!
//! Mirrors `kumosql.pipeline_types` and `kumosql.resilience`: one unreadable asset becomes a
//! [`PipelineDiagnostic`], never a lost report, and [`build_completeness`] says which views
//! (graph, lineage, impact, dead columns) such a gap makes unreliable.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

/// Declared columns of tables the project reads but does not build: table key -> column -> type.
///
/// Column order is kept (a `SELECT *` over the table expands in this order).
/// Include the key `"*"` with an empty type when the list is incomplete.
/// Lineage uses the listed columns and leaves the other columns of a wildcard unresolved.
pub type SourceSchema = BTreeMap<String, IndexMap<String, String>>;

/// Declared column facts: column -> attribute (`description`, `timezone`, `unit`, `scale`) -> text.
pub type ColumnDocs = IndexMap<String, IndexMap<String, String>>;

// ------------------------------------------------------------------------ targets

/// A BigQuery table identity; empty parts are unknown.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Target {
    /// The project (`database` in Dataform).
    pub database: String,
    /// The dataset (`schema` in Dataform).
    pub schema: String,
    pub name: String,
}

impl Target {
    pub fn new(
        database: impl Into<String>,
        schema: impl Into<String>,
        name: impl Into<String>,
    ) -> Self {
        Target {
            database: database.into(),
            schema: schema.into(),
            name: name.into(),
        }
    }

    /// `database.schema.name` without the empty parts, spelled as written.
    pub fn key(&self) -> String {
        let cap = self.database.len() + self.schema.len() + self.name.len() + 2;
        let mut out = String::with_capacity(cap);
        for part in [&self.database, &self.schema, &self.name] {
            if !part.is_empty() {
                if !out.is_empty() {
                    out.push('.');
                }
                out.push_str(part);
            }
        }
        out
    }

    /// The lower-cased key, which tables are compared by.
    pub fn canonical_key(&self) -> String {
        self.key().to_lowercase()
    }

    /// The table as SQL: `` `database.schema.name` ``.
    pub fn sql(&self) -> String {
        format!("`{}`", self.key())
    }

    /// The project.
    pub fn project(&self) -> &str {
        &self.database
    }

    /// The dataset.
    pub fn dataset(&self) -> &str {
        &self.schema
    }

    /// From a dotted key (`p.d.t`, `d.t` or `t`).
    pub fn from_key(key: &str) -> Self {
        let parts: Vec<&str> = key.split('.').collect();
        match parts.as_slice() {
            [name] => Target::new("", "", *name),
            [schema, name] => Target::new("", *schema, *name),
            [rest @ .., schema, name] => Target::new(rest.join("."), *schema, *name),
            [] => Target::default(),
        }
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.key())
    }
}

// ------------------------------------------------------------------------ models

/// What kind of action a model is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelKind {
    Table,
    View,
    Incremental,
    Assertion,
    Operations,
    Declaration,
    MaterializedView,
    /// A Dataform unit test (`type: "test"`).
    Test,
    /// A plain `.sql` file of a folder of BigQuery SQL.
    Sql,
    /// The config's `type` is computed: the node could be an incremental table.
    Unknown,
}

impl ModelKind {
    /// From a Dataform config `type` (or a compiled graph's table `type`).
    pub fn parse(text: &str) -> Option<ModelKind> {
        Some(match text.trim().to_ascii_lowercase().as_str() {
            "table" => ModelKind::Table,
            "view" => ModelKind::View,
            "incremental" => ModelKind::Incremental,
            "assertion" => ModelKind::Assertion,
            "operations" | "operation" => ModelKind::Operations,
            "declaration" => ModelKind::Declaration,
            "materialized_view" | "materialized" => ModelKind::MaterializedView,
            "test" => ModelKind::Test,
            "sql" => ModelKind::Sql,
            "unknown" => ModelKind::Unknown,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ModelKind::Table => "table",
            ModelKind::View => "view",
            ModelKind::Incremental => "incremental",
            ModelKind::Assertion => "assertion",
            ModelKind::Operations => "operations",
            ModelKind::Declaration => "declaration",
            ModelKind::MaterializedView => "materialized_view",
            ModelKind::Test => "test",
            ModelKind::Sql => "sql",
            ModelKind::Unknown => "unknown",
        }
    }

    /// Whether the model is a query that builds a table or view: unlike [`ModelKind::is_query`],
    /// not an assertion, a test or an unknown kind.
    pub fn builds_table(self) -> bool {
        matches!(
            self,
            ModelKind::Table
                | ModelKind::View
                | ModelKind::Incremental
                | ModelKind::MaterializedView
                | ModelKind::Sql
        )
    }

    /// Whether the model's SQL is one query whose result is the table.
    pub fn is_query(self) -> bool {
        !matches!(self, ModelKind::Operations | ModelKind::Declaration)
    }
}

impl fmt::Display for ModelKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How long a table a scheduled job script builds outlives the script ([`crate::job_sql`]).
///
/// A model read from a job carries it ([`Model::lifecycle`]), and so does each trace hop
/// through it ([`TraceHop::lifecycle`]), so a lineage that runs through a table that is gone
/// can say so. Every other model is [`TableLifecycle::Persistent`].
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum TableLifecycle {
    /// The table stays after the script ends (the default).
    #[default]
    Persistent,
    /// A temporary table of the script (`CREATE TEMP TABLE`): it is gone when the script ends.
    /// Its model has a script-local key (see [`crate::job_sql::script_table_key`]).
    Temporary,
    /// A table in a real dataset that the script builds and later drops (`DROP TABLE`): its
    /// lineage is the script's definition, but the table is no longer there.
    Dropped,
}

impl TableLifecycle {
    /// `persistent`, `temporary` or `dropped`.
    pub fn as_str(self) -> &'static str {
        match self {
            TableLifecycle::Persistent => "persistent",
            TableLifecycle::Temporary => "temporary",
            TableLifecycle::Dropped => "dropped",
        }
    }

    /// Whether the table stays after the script ends.
    pub fn is_persistent(&self) -> bool {
        *self == TableLifecycle::Persistent
    }

    /// Whether the table is gone once the script ends (temporary or dropped).
    pub fn is_gone(&self) -> bool {
        !self.is_persistent()
    }
}

impl fmt::Display for TableLifecycle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One pipeline node: a table, view, incremental table, assertion or operation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Model {
    /// The action's name (the file stem or the config's `name`).
    pub name: String,
    pub target: Target,
    pub kind: ModelKind,
    /// The query (refs resolved, other interpolations masked). For an incremental table this is the
    /// full-refresh query. See [`Model::incremental_query`] for SQLX and
    /// [`Model::incremental_sql`] for compiled graphs.
    pub sql: String,
    /// The file text as read (the whole `.sqlx`, or the compiled query).
    pub raw_text: String,
    /// The project-relative file, forward slashes on every platform.
    pub path: Option<String>,
    pub description: Option<String>,
    pub tags: Vec<String>,
    /// `disabled: true`: Dataform compiles the action but does not run it.
    pub disabled: bool,
    /// An operations action that `hasOutput`.
    pub has_output: bool,
    /// Dependencies the config or compilation declares (`dependencies`, `dependencyTargets`, refs).
    pub dependencies: Vec<Target>,
    /// Full-refresh `pre_operations` statements, refs resolved.
    pub pre_operations: Vec<String>,
    /// Full-refresh `post_operations` statements, refs resolved.
    pub post_operations: Vec<String>,
    /// SQLX pre-operations on incremental runs, when different from the full refresh.
    /// An empty list means the incremental run skips all pre-operations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incremental_pre_operations: Option<Vec<String>>,
    /// SQLX post-operations on incremental runs, when different from the full refresh.
    /// An empty list means the incremental run skips all post-operations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incremental_post_operations: Option<Vec<String>>,
    /// The compiled graph's incremental query and its pre/post operations.
    pub incremental_sql: Vec<String>,
    /// The SQL of `${when(incremental(), ...)}` branches, as resolved.
    pub incremental_conditions: Vec<String>,
    /// The query as an incremental run renders it (only when it differs from `sql`).
    pub incremental_query: Option<String>,
    /// How an incremental table runs after its first build: query, operations, merge key and
    /// update partition filter, read the same way from SQLX and compiled graphs
    /// ([`crate::incremental_execution`]). `None` for other kinds and for models built by hand.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incremental_execution: Option<crate::incremental_execution::IncrementalExecution>,
    /// Dataform expressions left masked in `sql`, as written (`${...}`).
    pub masked_expressions: Vec<String>,
    /// The sentinel standing for each masked expression (`__sqlx_token_000__`), same order.
    pub masked_tokens: Vec<String>,
    /// What of this action was not evaluated (a `${...}` expression, a computed config value),
    /// named without its source text. When not empty, neither the action's SQL nor the tables it
    /// reads are known. A compiled graph that lists the action supplies both.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unread: Vec<String>,
    pub partition_by: Option<String>,
    pub cluster_by: Vec<String>,
    /// `assertions: {nonNull}`.
    pub non_null: Vec<String>,
    /// `uniqueKey`, `assertions: {uniqueKey, uniqueKeys}`.
    pub unique_keys: Vec<Vec<String>>,
    /// `assertions: {uniqueKey, uniqueKeys}` alone: [`Model::unique_keys`] without the merge
    /// `uniqueKey` of an incremental table.
    #[serde(default)]
    pub assertion_unique_keys: Vec<Vec<String>>,
    /// `assertions: {rowConditions}`, each condition as written.
    #[serde(default)]
    pub row_conditions: Vec<String>,
    /// Declared column docs from the config's `columns` block.
    pub columns_doc: ColumnDocs,
    /// Lower-case words of config values that read the table's own columns (assertions,
    /// partitioning, clustering, `uniqueKey`, `updatePartitionFilter`).
    pub config_reads: Vec<String>,
    /// Config keys that read columns but are computed.
    pub config_reads_unread: Vec<String>,
    /// `requirePartitionFilter: true|false` (top level or under `bigquery`); `None` when absent
    /// or computed.
    #[serde(default)]
    pub require_partition_filter: Option<bool>,
    /// A statement of a scheduled job loaded beside the project ([`crate::job_sql`]): the job and
    /// the step that writes this table. `None` for the project's own actions.
    #[serde(default)]
    pub job_id: Option<String>,
    #[serde(default)]
    pub job_step: Option<u32>,
    /// For a model read from a job: the statements of the job script (1-based) that build the
    /// table, in order: the `CREATE` that defines it, then each `INSERT` / `MERGE` that fills
    /// it. The last one is where the table is complete. Empty for the project's own actions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub job_statements: Vec<usize>,
    /// For a model read from a job: whether the table outlives the script (a temporary table
    /// and a table the script drops do not). [`TableLifecycle::Persistent`] for every other model.
    #[serde(default, skip_serializing_if = "TableLifecycle::is_persistent")]
    pub lifecycle: TableLifecycle,
    /// A definition read from BigQuery rather than the project ([`crate::view_definitions`]):
    /// where it came from (`tables.get` or `INFORMATION_SCHEMA.VIEWS`) and when (ISO 8601). Also
    /// set for a view with a saved definition and a table with only [stated
    /// lineage](crate::known_lineage).
    #[serde(default)]
    pub fetched_from: String,
    #[serde(default)]
    pub fetched_at: String,
    /// What the model's own `assertions` config claims, as written, with where and with every
    /// unknown kept (see [`AssertionScope`]). The flat lists above hold only what was literal.
    #[serde(default, skip_serializing_if = "AssertionScope::is_empty")]
    pub assertion_scope: AssertionScope,
    /// For an assertion action: what its SQL reads and whether it is generated or written by
    /// hand. `None` for every other kind of model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standalone_assertion: Option<StandaloneAssertion>,
    /// The `bigqueryPolicyTags` the model's own config declares for its columns and nested
    /// fields, in the order written (see [`ColumnPolicyTags`]). A column with no declaration has
    /// no entry. These are declarations only: no lineage carries them to derived columns.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub policy_tags: Vec<ColumnPolicyTags>,
    /// How a project action's target was named (`None` for compiled graphs and inline SQL), so
    /// the same action can be named again under a release configuration's compilation overrides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_origin: Option<TargetOrigin>,
}

// ------------------------------------------------------------------------ policy tags

/// The `bigqueryPolicyTags` one column or nested field declares, as the config writes them.
///
/// This is what the project *declares*. Nothing here says BigQuery enforces the tags, and nothing
/// copies them to columns derived from this one: lineage stays separate.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnPolicyTags {
    /// The column, then each nested field (`["payload", "x"]`), as written. A path ending in
    /// `"*"` stands for every field below the path before it (`["*"]`: every column); it is only
    /// used when that block is computed, so whether it declares tags is not known.
    pub path: Vec<String>,
    /// The literal tag names, in order, without duplicates. Empty and complete: the config
    /// declares an empty list.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Why some or all of the tags could not be read (for example, a computed value). The
    /// expression itself is not kept. `None`: `tags` is the whole declaration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unresolved: Option<String>,
}

impl ColumnPolicyTags {
    /// Whether `tags` is everything the declaration says.
    pub fn is_complete(&self) -> bool {
        self.unresolved.is_none()
    }

    /// The path joined with dots (`payload.x`).
    pub fn dotted_path(&self) -> String {
        self.path.join(".")
    }

    /// Whether this entry is for `path`, compared without case as BigQuery compares names.
    pub fn is_for(&self, path: &[&str]) -> bool {
        self.path.len() == path.len()
            && self
                .path
                .iter()
                .zip(path)
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
    }
}

// ------------------------------------------------------------------------ target origin

/// Where the parts of a project action's target came from.
///
/// The loader names an action from its config's `database`/`schema`/`name` (or the project
/// defaults), then applies the project's naming settings. A release configuration may override
/// the defaults and the naming settings; this record lets the same action be named again under
/// those overrides ([`crate::workflow_configs::resolve_schedules`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetOrigin {
    /// The target before the naming settings (suffixes and prefix).
    pub logical: Target,
    /// The config names the project (`database`/`project`); otherwise the default stands.
    pub database_written: bool,
    /// The config names the dataset (`schema`/`dataset`); otherwise the default stands.
    pub schema_written: bool,
    /// Identity keys (`database`, `schema`, `name`) whose value is computed: read from the
    /// project's `vars` or standing in as a placeholder. Other `vars` could name another table.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub computed: Vec<String>,
    /// The project's `projectSuffix` applied to [`TargetOrigin::logical`].
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub project_suffix: String,
    /// The project's `datasetSuffix` applied to [`TargetOrigin::logical`].
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub dataset_suffix: String,
    /// The project's `namePrefix` applied to [`TargetOrigin::logical`].
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name_prefix: String,
}

// ------------------------------------------------------------------------ assertion scope

/// A place in a project file. Lines and columns count from 1; columns count characters; the end
/// is exclusive. Positions are in the text as read (a leading byte-order mark is already dropped).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SourceSpan {
    /// The project-relative file, forward slashes.
    pub path: String,
    pub line: u32,
    pub column: u32,
    pub end_line: u32,
    pub end_column: u32,
}

impl SourceSpan {
    /// The span of the bytes `start..end` of `text`, a file of the project at `path`.
    pub fn of_bytes(path: &str, text: &str, start: usize, end: usize) -> Option<SourceSpan> {
        let (line, column) = line_column(text, start)?;
        let (end_line, end_column) = line_column(text, end)?;
        Some(SourceSpan {
            path: path.replace('\\', "/"),
            line,
            column,
            end_line,
            end_column,
        })
    }
}

/// 1-based `(line, column)` of byte `offset` in `text`; `None` when it is out of range or inside
/// a character.
fn line_column(text: &str, offset: usize) -> Option<(u32, u32)> {
    let before = text.get(..offset)?;
    let line = before.matches('\n').count() + 1;
    let start = before.rfind('\n').map_or(0, |i| i + 1);
    let column = before[start..].chars().count() + 1;
    Some((u32::try_from(line).ok()?, u32::try_from(column).ok()?))
}

/// Which config key a claim was written under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssertionClaimKind {
    /// The whole `assertions` value, when it is not an object literal: which claims it states is
    /// not known.
    Block,
    /// `assertions: {nonNull}`: one column per claim.
    NonNull,
    /// `assertions: {uniqueKey}`: one key, which may be composite.
    UniqueKey,
    /// An entry of `assertions: {uniqueKeys}`: one key, which may be composite.
    UniqueKeys,
    /// An entry of `assertions: {rowConditions}`: one SQL condition.
    RowCondition,
}

/// Where a claim was read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimOrigin {
    /// The `assertions` block of a `.sqlx` config (or a `.js` action's config), read from source.
    InlineConfig,
    /// The `assertions` block of a compiled graph's table: no expression or location survives.
    CompiledConfig,
    /// Recognized from the SQL of a generated assertion action of a compiled graph, whose
    /// `parentAction` is the table: no expression or location survives, and the claim is only
    /// what the pattern recognizes.
    GeneratedAssertionSql,
}

/// One claim of a model's inline `assertions` config.
///
/// A claim with `unresolved` set is computed (a variable, a call, a spread) or not the shape its
/// key takes: what it states is **not known**, and `columns` and `condition` are empty. Never read
/// an unresolved claim as an empty key or a missing column.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssertionClaim {
    pub kind: AssertionClaimKind,
    pub origin: ClaimOrigin,
    /// The config key, spelled as Dataform does (`assertions.uniqueKeys`).
    pub config_key: String,
    /// The column of a `nonNull` claim, or the columns of one key (in the order written).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<String>,
    /// The SQL condition of a row-condition claim, as written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    /// The config text this claim was read from, as written (`"id"`, `["a", "b"]`, `vars.keys`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expression: Option<String>,
    /// Where `expression` is written, when the source text was read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<SourceSpan>,
    /// Why the claim is not known; `None` for a claim read in full.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unresolved: Option<String>,
    /// For a claim recognized from a generated assertion action, that action's table key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub derived_from: Option<String>,
}

impl AssertionClaim {
    /// Whether the claim is read in full.
    pub fn is_resolved(&self) -> bool {
        self.unresolved.is_none()
    }
}

fn is_false(flag: &bool) -> bool {
    !*flag
}

/// A config's `disabled` flag, with a computed value kept as unknown rather than read as `false`
/// ([`Model::disabled`] is `true` only for a literal `disabled: true`).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum DisabledState {
    /// No `disabled`, or a literal `false`.
    #[default]
    Enabled,
    /// A literal `disabled: true`.
    Disabled,
    /// `disabled` is computed, so the action may or may not be disabled.
    Unknown,
}

impl DisabledState {
    pub fn is_enabled(&self) -> bool {
        *self == DisabledState::Enabled
    }
}

/// What one model's own `assertions` config claims, kept as written.
///
/// Dataform turns each claim into an assertion action that fails when rows break it. The claims
/// here are what the config *says*; nothing checks them against data, and nothing here says the
/// generated assertions run (see [`Model::disabled`] and [`AssertionScope::model_disabled`]).
/// Claims are listed in the order of the config. A claim whose value is computed is kept, marked
/// unresolved, so no consumer mistakes a short list for a complete one: use
/// [`AssertionScope::is_complete`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssertionScope {
    /// Every `nonNull`, `uniqueKey`, `uniqueKeys` and `rowConditions` claim, resolved or not.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub claims: Vec<AssertionClaim>,
    /// The top-level `uniqueKey` of an incremental table: the key its merge matches rows on.
    /// Dataform does not check it, so it is **not** an assertion and is not in `claims`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_key: Option<AssertionClaim>,
    /// The config could not be read as an object, so claims may exist that are not listed. Such a
    /// scope holds one unresolved [`AssertionClaimKind::Block`] claim saying so.
    #[serde(default, skip_serializing_if = "is_false")]
    pub config_unreadable: bool,
    /// The model's `disabled` config. Recorded as configured; this crate does not claim whether
    /// Dataform then still runs the model's generated assertions.
    #[serde(default, skip_serializing_if = "DisabledState::is_enabled")]
    pub model_disabled: DisabledState,
}

impl AssertionScope {
    /// No claims and nothing unknown was recorded.
    pub fn is_empty(&self) -> bool {
        self.claims.is_empty()
            && self.merge_key.is_none()
            && !self.config_unreadable
            && self.model_disabled.is_enabled()
    }

    /// Whether every claim was read in full. `false` means the claims listed may not be all of
    /// them, and the unresolved ones state something this crate does not know.
    pub fn is_complete(&self) -> bool {
        !self.config_unreadable && self.claims.iter().all(AssertionClaim::is_resolved)
    }

    /// The claims of one kind.
    pub fn of_kind(&self, kind: AssertionClaimKind) -> impl Iterator<Item = &AssertionClaim> {
        self.claims.iter().filter(move |c| c.kind == kind)
    }

    /// The claims that are not known.
    pub fn unresolved(&self) -> impl Iterator<Item = &AssertionClaim> {
        self.claims.iter().filter(|c| !c.is_resolved())
    }
}

/// What an assertion action (`type: "assertion"`) reads, kept beside its SQL ([`Model::sql`]),
/// its status ([`Model::disabled`]) and its place ([`Model::path`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandaloneAssertion {
    /// The tables its query reads. From a project's source, the `ref()` calls of the query; from a
    /// compiled graph, the action's `dependencyTargets` (see `references_exact`).
    pub references: Vec<Target>,
    /// `false` when `references` is a compiled graph's dependency list, which also holds the
    /// config's `dependencies` and cannot be split.
    pub references_exact: bool,
    /// The config's `dependencies`, when read from a project's source.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub declared_dependencies: Vec<Target>,
    /// The table whose inline `assertions` generated this action (a compiled graph's
    /// `parentAction`); `None` for an assertion written by hand.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<Target>,
    /// Dataform expressions left in the SQL that are not table references, as written. The query
    /// holds a sentinel ([`Model::masked_tokens`]) where each stands, so what it reads or checks
    /// there is not known.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_expressions: Vec<String>,
    /// Config keys of the action that are computed (so not read), for example `name`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_config: Vec<String>,
    /// The action's `disabled` flag; [`Model::disabled`] reads a computed one as `false`, this
    /// keeps it unknown.
    #[serde(default, skip_serializing_if = "DisabledState::is_enabled")]
    pub disabled: DisabledState,
}

impl StandaloneAssertion {
    /// Whether the query and its config were read in full.
    pub fn is_complete(&self) -> bool {
        self.unresolved_expressions.is_empty()
            && self.unresolved_config.is_empty()
            && self.disabled != DisabledState::Unknown
    }

    /// Whether Dataform generated the action from a table's inline `assertions`.
    pub fn is_generated(&self) -> bool {
        self.parent.is_some()
    }
}

impl Model {
    /// A model with everything but its target, kind and SQL empty.
    pub fn new(target: Target, kind: ModelKind, sql: impl Into<String>) -> Self {
        let sql = sql.into();
        Model {
            name: target.name.clone(),
            target,
            kind,
            raw_text: sql.clone(),
            sql,
            path: None,
            description: None,
            tags: Vec::new(),
            disabled: false,
            has_output: false,
            dependencies: Vec::new(),
            pre_operations: Vec::new(),
            post_operations: Vec::new(),
            incremental_pre_operations: None,
            incremental_post_operations: None,
            incremental_sql: Vec::new(),
            incremental_conditions: Vec::new(),
            incremental_query: None,
            incremental_execution: None,
            masked_expressions: Vec::new(),
            unread: Vec::new(),
            masked_tokens: Vec::new(),
            partition_by: None,
            cluster_by: Vec::new(),
            non_null: Vec::new(),
            unique_keys: Vec::new(),
            assertion_unique_keys: Vec::new(),
            row_conditions: Vec::new(),
            columns_doc: ColumnDocs::new(),
            config_reads: Vec::new(),
            config_reads_unread: Vec::new(),
            require_partition_filter: None,
            job_id: None,
            job_step: None,
            job_statements: Vec::new(),
            lifecycle: TableLifecycle::Persistent,
            fetched_from: String::new(),
            fetched_at: String::new(),
            assertion_scope: AssertionScope::default(),
            standalone_assertion: None,
            policy_tags: Vec::new(),
            target_origin: None,
        }
    }

    /// The policy tags declared for one column or nested field (`&["payload", "x"]`), compared
    /// without case. `None`: that path declares none, which is not the same as an empty list.
    pub fn policy_tags_at(&self, path: &[&str]) -> Option<&ColumnPolicyTags> {
        self.policy_tags.iter().find(|p| p.is_for(path))
    }

    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into().replace('\\', "/"));
        self
    }

    pub fn key(&self) -> String {
        self.target.key()
    }

    pub fn is_query(&self) -> bool {
        self.kind.is_query()
    }

    /// Every statement besides `sql` that reads tables: pre/post operations and the incremental branch.
    pub fn scripts(&self) -> impl Iterator<Item = &String> {
        self.pre_operations
            .iter()
            .chain(self.post_operations.iter())
            .chain(self.incremental_sql.iter())
            .chain(
                self.incremental_pre_operations
                    .iter()
                    .flatten()
                    .filter(|sql| !self.pre_operations.contains(sql)),
            )
            .chain(
                self.incremental_post_operations
                    .iter()
                    .flatten()
                    .filter(|sql| !self.post_operations.contains(sql)),
            )
    }

    /// `(sentinel, original)` for every masked expression.
    pub fn masked_tokens_pairs(&self) -> Vec<(String, String)> {
        self.masked_tokens
            .iter()
            .cloned()
            .zip(self.masked_expressions.iter().cloned())
            .collect()
    }

    /// Whether the model builds a table other actions can read.
    pub fn builds_a_table(&self) -> bool {
        self.kind != ModelKind::Assertion
            && !(self.kind == ModelKind::Operations && !self.has_output)
    }
}

// ------------------------------------------------------------------------ columns

/// A column of a table or model, optionally narrowed to a field inside a STRUCT column.
///
/// `column` is the root column the table stores; `path` names the struct fields read below it,
/// outermost first: `widget.asset.id` is `ColumnRef(t, "widget", ["asset", "id"])`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ColumnRef {
    pub table: String,
    pub column: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path: Vec<String>,
}

impl ColumnRef {
    pub fn new(table: impl Into<String>, column: impl Into<String>) -> Self {
        ColumnRef {
            table: table.into(),
            column: column.into(),
            path: Vec::new(),
        }
    }

    pub fn with_path(
        table: impl Into<String>,
        column: impl Into<String>,
        path: Vec<String>,
    ) -> Self {
        ColumnRef {
            table: table.into(),
            column: column.into(),
            path,
        }
    }

    /// The whole root column, with no field path.
    pub fn root(&self) -> ColumnRef {
        ColumnRef::new(self.table.clone(), self.column.clone())
    }

    /// The column with its field path, `widget.asset.id`.
    pub fn dotted(&self) -> String {
        if self.path.is_empty() {
            return self.column.clone();
        }
        let cap = self.column.len() + self.path.iter().map(|p| p.len() + 1).sum::<usize>();
        let mut out = String::with_capacity(cap);
        out.push_str(&self.column);
        for part in &self.path {
            out.push('.');
            out.push_str(part);
        }
        out
    }

    /// Whether the two read the same stored value: same column, and one path is a prefix of the other.
    pub fn overlaps(&self, other: &ColumnRef) -> bool {
        self.table == other.table
            && self.column.eq_ignore_ascii_case(&other.column)
            && path_overlap(&self.path, &other.path)
    }

    /// JSON row `{node, column[, field]}`.
    pub fn to_row(&self) -> serde_json::Value {
        let mut map = serde_json::Map::with_capacity(if self.path.is_empty() { 2 } else { 3 });
        map.insert("node".into(), serde_json::Value::String(self.table.clone()));
        map.insert(
            "column".into(),
            serde_json::Value::String(self.column.clone()),
        );
        if !self.path.is_empty() {
            map.insert(
                "field".into(),
                serde_json::Value::String(self.path.join(".")),
            );
        }
        serde_json::Value::Object(map)
    }
}

impl fmt::Display for ColumnRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.table, self.dotted())
    }
}

/// Whether one struct field path is a prefix of the other (an empty path is the whole column).
pub fn path_overlap(left: &[String], right: &[String]) -> bool {
    left.iter()
        .zip(right.iter())
        .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

/// How a column was resolved one hop back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineageStatus {
    /// Built from its sources.
    Traced,
    /// Reads no column at all (a literal, `COUNT(*)`).
    Constant,
    /// Could not be traced; the reason says why.
    Unknown,
}

/// The strongest step a column's value goes through inside one model.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Transform {
    /// The same column under the same name.
    #[default]
    Passthrough,
    /// The same column under another name.
    Rename,
    /// An expression of its sources.
    Computed,
    /// An aggregate (`SUM`, `COUNT(x)`, ...).
    Aggregated,
    /// A window function.
    Windowed,
    /// A literal or something that reads no column.
    Literal,
    /// The column of a set operation (`UNION`, `INTERSECT`, `EXCEPT`).
    Union,
    Unknown,
}

impl Transform {
    /// Order of strength for the per-model maximum (literal, union and unknown are not ranked).
    pub fn rank(self) -> u8 {
        match self {
            Transform::Passthrough => 0,
            Transform::Rename => 1,
            Transform::Computed => 2,
            Transform::Aggregated => 3,
            Transform::Windowed => 4,
            Transform::Literal | Transform::Union | Transform::Unknown => 0,
        }
    }

    /// The stronger of two ranked transforms.
    pub fn max(self, other: Transform) -> Transform {
        if other.rank() > self.rank() {
            other
        } else {
            self
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Transform::Passthrough => "passthrough",
            Transform::Rename => "rename",
            Transform::Computed => "computed",
            Transform::Aggregated => "aggregated",
            Transform::Windowed => "windowed",
            Transform::Literal => "literal",
            Transform::Union => "union",
            Transform::Unknown => "unknown",
        }
    }
}

/// How one model output column is built, one hop back.
///
/// The logic of the column ([`crate::lineage_logic`]): `expression` is the SQL that computes it,
/// with the CTEs and derived tables of the model inlined where that keeps the meaning (`None`: not
/// worked out, or a set operation whose branches differ, see `steps`). `aggregation_keys` is the
/// grain the value is computed at: `None` when no `GROUP BY` or aggregate computes it, `[]` for one
/// aggregate over all rows, otherwise the grouping keys, named by the output column that carries
/// each one when there is one. `partition_keys` is the `PARTITION BY` of the window functions in
/// the expression when they share one (`[]`: `OVER ()`). `steps` are the values inside the model the
/// expression names but does not inline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnLineage {
    pub column: ColumnRef,
    pub sources: BTreeSet<ColumnRef>,
    pub status: LineageStatus,
    pub transform: Transform,
    /// Why the column is unknown (`unexpanded_star`, `unknown_column`, `lineage_skipped`, ...).
    pub reason: Option<String>,
    /// The conditions that limit which rows reach this column (`None`: could not be worked out).
    pub filters: Option<Vec<ColumnFilter>>,
    #[serde(default)]
    pub expression: Option<String>,
    #[serde(default)]
    pub aggregation_keys: Option<Vec<String>>,
    #[serde(default)]
    pub partition_keys: Option<Vec<String>>,
    #[serde(default)]
    pub steps: Vec<LogicStep>,
}

impl ColumnLineage {
    /// A record with no logic worked out.
    pub fn new(
        column: ColumnRef,
        sources: BTreeSet<ColumnRef>,
        status: LineageStatus,
        transform: Transform,
        reason: Option<String>,
        filters: Option<Vec<ColumnFilter>>,
    ) -> Self {
        ColumnLineage {
            column,
            sources,
            status,
            transform,
            reason,
            filters,
            expression: None,
            aggregation_keys: None,
            partition_keys: None,
            steps: Vec::new(),
        }
    }

    /// Whether this hop is fully known.
    pub fn complete(&self) -> bool {
        self.status != LineageStatus::Unknown
    }

    /// Whether the value is computed at a grain of its own (a `GROUP BY` or an aggregate).
    pub fn aggregated(&self) -> bool {
        self.aggregation_keys.is_some()
    }

    /// Whether two records compute their column the same way (expression, keys, steps).
    pub fn same_logic(&self, other: &ColumnLineage) -> bool {
        self.expression == other.expression
            && self.aggregation_keys == other.aggregation_keys
            && self.partition_keys == other.partition_keys
            && self.steps == other.steps
    }
}

/// A value inside one model that a column's expression names instead of inlining (see
/// [`ColumnLineage::steps`]).
///
/// `reference` is how the expression names it (`d.daily_max`), or the column name for a branch of
/// the model's own set operation; `scope` is where it is computed, labelled as filters label theirs
/// (a CTE name, `subquery d`, `main branch 2`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LogicStep {
    pub reference: String,
    pub scope: String,
    pub expression: Option<String>,
    pub aggregation_keys: Option<Vec<String>>,
}

impl LogicStep {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "reference": self.reference,
            "scope": self.scope,
            "expression": self.expression,
            "aggregation_keys": self.aggregation_keys,
        })
    }
}

/// One model column on a [`ColumnTrace`] path: how it is computed, at what grain, and which rows
/// reach it.
///
/// `column` is the column this hop computes (`model` is its table). `sources` are the columns it is
/// built from one hop back. `expression`, `aggregation_keys`, `partition_keys` and `steps` are as on
/// [`ColumnLineage`]; `filters` are the `WHERE`, `JOIN ... ON` / `USING`, `HAVING` and `QUALIFY`
/// conditions of this model that limit its rows (`filters_unknown`: they could not be worked out).
/// `reason` says why a hop is unknown (`opaque_view`: a view whose definition is not loaded).
/// `job_id` and `step` name the scheduled job and its statement when the hop was read from one;
/// `statements` are the script statements that build the hop's table and `lifecycle` says
/// whether that table outlives the script (a temporary table built in the script is a hop of
/// its own, with a script-local key: see [`crate::job_sql::script_table_key`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceHop {
    pub column: ColumnRef,
    pub model: String,
    pub transform: Transform,
    pub status: LineageStatus,
    pub sources: Vec<ColumnRef>,
    pub expression: Option<String>,
    pub filters: Vec<ColumnFilter>,
    pub filters_unknown: bool,
    pub aggregation_keys: Option<Vec<String>>,
    pub partition_keys: Option<Vec<String>>,
    pub steps: Vec<LogicStep>,
    pub reason: Option<String>,
    pub job_id: Option<String>,
    pub step: Option<u32>,
    /// The job script statements (1-based) that build this hop's table, in order (empty when
    /// the hop is not read from a job).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub statements: Vec<usize>,
    /// Whether this hop's table outlives the job script that builds it.
    #[serde(default, skip_serializing_if = "TableLifecycle::is_persistent")]
    pub lifecycle: TableLifecycle,
}

impl TraceHop {
    /// An unknown hop: a column with no lineage record, with the reason.
    pub fn unknown(column: ColumnRef, reason: impl Into<String>) -> Self {
        TraceHop {
            model: column.table.clone(),
            column,
            transform: Transform::Unknown,
            status: LineageStatus::Unknown,
            sources: Vec::new(),
            expression: None,
            filters: Vec::new(),
            filters_unknown: true,
            aggregation_keys: None,
            partition_keys: None,
            steps: Vec::new(),
            reason: Some(reason.into()),
            job_id: None,
            step: None,
            statements: Vec::new(),
            lifecycle: TableLifecycle::Persistent,
        }
    }

    /// Whether the value is computed at a grain of its own.
    pub fn aggregated(&self) -> bool {
        self.aggregation_keys.is_some()
    }

    /// JSON row: filters under `where`, `join_on`, `having`, `qualify` (and `exists`,
    /// `in_subquery`), the rest only when set.
    pub fn to_json(&self) -> serde_json::Value {
        let mut row = serde_json::json!({
            "column": self.column.to_string(),
            "model": self.model,
            "transform": self.transform,
            "status": self.status,
            "expression": self.expression,
            "aggregation_keys": self.aggregation_keys,
            "sources": self.sources.iter().map(ColumnRef::to_row).collect::<Vec<_>>(),
        });
        if let Some(keys) = &self.partition_keys {
            row["partition_keys"] = serde_json::json!(keys);
        }
        if !self.steps.is_empty() {
            row["steps"] =
                serde_json::Value::Array(self.steps.iter().map(LogicStep::to_json).collect());
        }
        if self.filters_unknown {
            row["filters_unknown"] = serde_json::Value::Bool(true);
        }
        for item in &self.filters {
            let mut found = item.to_json();
            let key = match item.kind {
                FilterKind::Where => "where",
                FilterKind::Join => "join_on",
                FilterKind::Having => "having",
                FilterKind::Qualify => "qualify",
                FilterKind::Exists => "exists",
                FilterKind::InSubquery => "in_subquery",
            };
            if let Some(map) = found.as_object_mut() {
                map.remove("kind");
            }
            match row.get_mut(key).and_then(|v| v.as_array_mut()) {
                Some(list) => list.push(found),
                None => row[key] = serde_json::Value::Array(vec![found]),
            }
        }
        if let Some(reason) = &self.reason {
            row["reason"] = serde_json::json!(reason);
        }
        if let Some(job) = &self.job_id {
            row["job_id"] = serde_json::json!(job);
        }
        if let Some(step) = self.step {
            row["step"] = serde_json::json!(step);
        }
        if !self.statements.is_empty() {
            row["statements"] = serde_json::json!(self.statements);
        }
        if self.lifecycle.is_gone() {
            row["lifecycle"] = serde_json::json!(self.lifecycle);
        }
        row
    }
}

/// Which clause a filter was written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterKind {
    Where,
    /// An `ON` or `USING` of a join.
    Join,
    Having,
    Qualify,
    /// An `EXISTS (subquery)` condition.
    Exists,
    /// An `x IN (subquery)` condition.
    InSubquery,
}

/// How a filter acts on the output rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterEffect {
    /// Rows that fail it do not reach the output.
    LimitsRows,
    /// It decides which rows pair up in an outer join; rows without a match stay.
    MatchesOnly,
    /// Inside the right side of `EXCEPT`: it decides which rows are removed.
    ExcludesRows,
    /// Inside a scalar subquery one column is computed with.
    FeedsValue,
}

impl FilterEffect {
    fn order(self) -> u8 {
        match self {
            FilterEffect::LimitsRows => 0,
            FilterEffect::ExcludesRows => 1,
            FilterEffect::MatchesOnly => 2,
            FilterEffect::FeedsValue => 3,
        }
    }

    /// Whether the filter can drop rows of the output.
    pub fn drops_rows(self) -> bool {
        matches!(self, FilterEffect::LimitsRows | FilterEffect::ExcludesRows)
    }

    /// The more row-limiting of two effects.
    pub fn strongest(self, other: FilterEffect) -> FilterEffect {
        if other.order() < self.order() {
            other
        } else {
            self
        }
    }
}

/// What a filter reads, relative to the column it is attached to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterTouch {
    /// It reads one of the column's own sources.
    TracedColumn,
    /// It reads a column of a table the column's value does not come from (a joined input).
    JoinedColumn,
    /// It reads other columns of the tables the column comes from.
    OtherColumn,
    /// It reads no column (`WHERE TRUE`, `WHERE 1 = 0`).
    Constant,
    /// Not yet attached to a column.
    Unattributed,
}

/// One condition that limits which rows reach an output column.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ColumnFilter {
    pub kind: FilterKind,
    /// The condition as SQL (masked Dataform expressions put back).
    pub condition: String,
    /// The query it was written in: `main`, a CTE name, `subquery <alias>`, with `branch N`.
    pub scope: String,
    /// The source columns it reads.
    pub columns: Vec<ColumnRef>,
    pub effect: FilterEffect,
    /// False when some column of the condition could not be attributed.
    pub columns_complete: bool,
    /// Written inside `${when(incremental(), ...)}`: only the incremental run applies it.
    pub incremental_only: bool,
    /// What it reads relative to the column it is attached to.
    pub touches: FilterTouch,
}

impl ColumnFilter {
    pub fn to_json(&self) -> serde_json::Value {
        let mut row = serde_json::json!({
            "kind": self.kind,
            "condition": self.condition,
            "scope": self.scope,
            "effect": self.effect,
            "columns": self.columns.iter().map(ColumnRef::to_row).collect::<Vec<_>>(),
            "touches": self.touches,
        });
        if !self.columns_complete {
            row["columns_complete"] = serde_json::Value::Bool(false);
        }
        if self.incremental_only {
            row["incremental_only"] = serde_json::Value::Bool(true);
        }
        row
    }
}

/// Everything upstream of one column, with untraceable parts kept apart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnTrace {
    pub column: ColumnRef,
    pub upstream: BTreeSet<ColumnRef>,
    /// Columns the trace ended on that no pipeline model produces.
    pub sources: BTreeSet<ColumnRef>,
    /// Columns on the way whose own inputs could not be traced, with the reason.
    pub unknown: Vec<(ColumnRef, String)>,
    /// The filters on the way, each with the model it was written in.
    pub filters: Vec<(String, ColumnFilter)>,
    /// Models whose conditions could not be worked out.
    pub filters_unknown: Vec<String>,
    /// One entry per model column on the way, the asked column first, then upstream in the order
    /// the trace reached them.
    #[serde(default)]
    pub hops: Vec<TraceHop>,
    /// How each column of `sources` ends, in column order (a caller root, a declaration, a table nothing loaded
    /// writes, ...). Filled by [`crate::Pipeline::trace_column_with`]; empty from
    /// [`crate::Pipeline::trace_column`], which does not classify ends.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ends: Vec<(ColumnRef, crate::lineage_status::SourceEnd)>,
}

impl ColumnTrace {
    /// Whether every column on the way was traced and every classified end is complete (a root
    /// or a declared source). Unknown row filters do not count; see
    /// [`ColumnTrace::incompleteness`] for every gap, filters included.
    pub fn complete(&self) -> bool {
        self.unknown.is_empty() && self.ends.iter().all(|(_, end)| end.is_complete())
    }

    /// JSON: the column, whether the trace is complete, the kinds and reasons of its gaps
    /// (see [`ColumnTrace::incompleteness`]), sources, unknowns and hops; with `ends` and
    /// `roots_reached` when ends were classified.
    pub fn to_json(&self) -> serde_json::Value {
        let unknown: Vec<serde_json::Value> = self
            .unknown
            .iter()
            .map(|(r, reason)| {
                let mut row = r.to_row();
                row["reason"] = serde_json::json!(reason);
                row
            })
            .collect();
        let gaps = self.incompleteness();
        let (kinds, reasons) = crate::lineage_status::kinds_and_reasons(&gaps);
        let mut out = serde_json::json!({
            "column": self.column.to_string(),
            "complete": self.complete(),
            "kinds": kinds,
            "reasons": reasons,
            "gaps": gaps.iter().map(|g| g.to_json()).collect::<Vec<_>>(),
            "sources": self.sources.iter().map(ColumnRef::to_row).collect::<Vec<_>>(),
            "unknown": unknown,
            "hops": self.hops.iter().map(TraceHop::to_json).collect::<Vec<_>>(),
        });
        if !self.ends.is_empty() {
            out["ends"] = serde_json::Value::Array(
                self.ends
                    .iter()
                    .map(|(r, end)| {
                        let mut row = r.to_row();
                        row["end"] = serde_json::json!(end.code());
                        row
                    })
                    .collect(),
            );
            out["roots_reached"] = serde_json::json!(self.roots_reached());
        }
        out
    }
}

/// One thing the analysis could not see or wants to say about an asset.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PipelineDiagnostic {
    /// The model key or asset path it is about (empty: the whole project).
    pub model: String,
    pub code: String,
    pub message: String,
}

impl PipelineDiagnostic {
    pub fn new(
        model: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        PipelineDiagnostic {
            model: model.into(),
            code: code.into(),
            message: message.into(),
        }
    }
}

// ------------------------------------------------------------------------ completeness

/// Diagnostic codes meaning "this asset was not (fully) analyzed".
pub const ASSET_FAILURE_CODES: &[&str] = &[
    "read_error",
    "unreadable_directory",
    "settings_unreadable",
    "invalid_entry",
    "duplicate_model",
    "sqlx_parse_error",
    "unsupported_ref",
    "dynamic_config",
    "parse_error",
    "no_query",
    "qualify_error",
    "lineage_error",
    "lineage_skipped",
    "unexpanded_star",
    "section_failed",
    "cycle",
    "unknown_reads",
    "unresolved_template",
    "skipped_statements",
    "unparsed_operation",
    "ambiguous_reference",
    "insert_target_columns",
    "insert_column_count_mismatch",
    "template_columns",
    "linked_path",
    "path_rejected",
    // Reads and writes of a statement that was read but not traced to columns.
    "untraced_operation",
    "table_function_unread",
    "udf_reads_tables",
    // Scheduled-job SQL loaded beside the project (crate::job_sql).
    "job_sql_unread",
    "job_writer_ambiguous",
    "job_writer_missing",
    "job_destination_ambiguous",
    "job_call_not_inlined",
    "job_writer_untraced",
    // A table read that a supplied warehouse schema snapshot shows does not exist
    // (crate::warehouse_schema).
    "source_table_missing",
    // A view the project reads whose definition BigQuery would not give (crate::view_definitions).
    "view_definition_unreadable",
];

/// Views a gap can make unreliable.
pub const VIEWS: &[&str] = &["graph", "lineage", "impact", "dead_columns"];

fn effects_of(code: &str) -> Vec<String> {
    let views: &[&str] = match code {
        "cycle" => &["graph", "impact"],
        "external_tables" => &["lineage"],
        "lineage_skipped" | "insert_target_columns" | "insert_column_count_mismatch" => {
            &["lineage", "impact", "dead_columns"]
        }
        "template_columns" => &["impact", "dead_columns"],
        "dynamic_config" => &[],
        // the tables the body reads are known; which of their columns give the value is not
        "udf_reads_tables" => &["lineage"],
        "untraced_operation" => &["lineage", "impact"],
        // a declared table whose writer is not settled: the trace stops there
        "job_writer_ambiguous"
        | "job_writer_missing"
        | "job_destination_ambiguous"
        | "job_call_not_inlined"
        | "job_writer_untraced"
        | "view_definition_unreadable"
        | "source_table_missing" => &["lineage", "impact"],
        _ => VIEWS,
    };
    views.iter().map(|v| v.to_string()).collect()
}

fn gap_kind(code: &str) -> &str {
    match code {
        "read_error"
        | "unreadable_directory"
        | "settings_unreadable"
        | "invalid_entry"
        | "linked_path"
        | "path_rejected" => "inaccessible",
        "parse_error" | "no_query" | "sqlx_parse_error" | "unsupported_ref" | "qualify_error"
        | "lineage_error" => "parse_error",
        "dynamic_config" | "ambiguous_reference" | "external_tables" | "unresolved_template" => {
            "unmatched_reference"
        }
        "lineage_skipped" => "lineage_skipped",
        "unknown_reads" | "table_function_unread" | "udf_reads_tables" => "unattributed_reads",
        "job_sql_unread" => "parse_error",
        "job_destination_ambiguous" => "unmatched_reference",
        other => other,
    }
}

/// Whether a diagnostic code means the asset was not fully analyzed.
pub fn is_asset_failure(code: &str) -> bool {
    ASSET_FAILURE_CODES.contains(&code)
}

/// The JSON shape of a diagnostic for reports and the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticEntry {
    pub asset: String,
    pub model: String,
    pub code: String,
    pub message: String,
    pub analysis_incomplete: bool,
    /// `error` for an asset failure, `info` otherwise.
    pub severity: String,
    /// The views the diagnostic makes unreliable.
    pub effect: Vec<String>,
}

/// [`DiagnosticEntry`] of a diagnostic.
pub fn diagnostic_entry(diagnostic: &PipelineDiagnostic) -> DiagnosticEntry {
    let failure = is_asset_failure(&diagnostic.code);
    DiagnosticEntry {
        asset: diagnostic.model.clone(),
        model: diagnostic.model.clone(),
        code: diagnostic.code.clone(),
        message: diagnostic.message.clone(),
        analysis_incomplete: failure,
        severity: if failure { "error" } else { "info" }.to_string(),
        effect: effects_of(&diagnostic.code),
    }
}

/// Counts of a list of diagnostics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticSummary {
    pub count: usize,
    pub assets_not_analyzed: usize,
    pub analysis_incomplete: bool,
}

/// [`DiagnosticSummary`] of entries.
pub fn summarize(entries: &[DiagnosticEntry]) -> DiagnosticSummary {
    let incomplete: BTreeSet<&str> = entries
        .iter()
        .filter(|e| e.analysis_incomplete)
        .map(|e| e.asset.as_str())
        .collect();
    DiagnosticSummary {
        count: entries.len(),
        assets_not_analyzed: incomplete.len(),
        analysis_incomplete: entries.iter().any(|e| e.analysis_incomplete),
    }
}

/// One thing the analysis could not see.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gap {
    pub asset: String,
    /// The gap kind shared with the graph page (`inaccessible`, `parse_error`, ...).
    pub kind: String,
    pub code: String,
    pub message: String,
    /// A blocking gap makes the views it lists incomplete.
    pub blocking: bool,
    pub effect: Vec<String>,
    /// `static` (the project) or `observed` (job history).
    pub origin: String,
}

/// An extra gap from another source (job history).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtraGap {
    pub asset: String,
    pub kind: String,
    pub message: String,
}

/// What the analysis could not see and which views that affects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletenessReport {
    /// False whenever any blocking gap exists.
    pub complete: bool,
    pub assets_not_analyzed: usize,
    /// Per view (`graph`, `lineage`, `impact`, `dead_columns`): whether its results are complete.
    pub views: BTreeMap<String, bool>,
    pub by_code: BTreeMap<String, usize>,
    pub gaps: Vec<Gap>,
    /// How many gaps block.
    pub blocking_gaps: usize,
    pub summary: DiagnosticSummary,
}

impl CompletenessReport {
    /// Whether a view's results can be treated as complete.
    pub fn view(&self, name: &str) -> bool {
        self.views.get(name).copied().unwrap_or(true)
    }

    /// The blocking gaps.
    pub fn blocking(&self) -> impl Iterator<Item = &Gap> {
        self.gaps.iter().filter(|g| g.blocking)
    }
}

/// Summarize what the analysis could not see. Informational gaps (tables outside the pipeline)
/// are listed but do not block.
pub fn build_completeness(entries: &[DiagnosticEntry], extra: &[ExtraGap]) -> CompletenessReport {
    let mut gaps = Vec::new();
    for entry in entries {
        let blocking = entry.analysis_incomplete;
        if !blocking && entry.code != "external_tables" {
            continue;
        }
        gaps.push(Gap {
            asset: entry.asset.clone(),
            kind: gap_kind(&entry.code).to_string(),
            code: entry.code.clone(),
            message: entry.message.clone(),
            blocking,
            effect: entry.effect.clone(),
            origin: "static".to_string(),
        });
    }
    for gap in extra {
        gaps.push(Gap {
            asset: gap.asset.clone(),
            kind: gap.kind.clone(),
            code: gap.kind.clone(),
            message: gap.message.clone(),
            blocking: true,
            effect: VIEWS.iter().map(|v| v.to_string()).collect(),
            origin: "observed".to_string(),
        });
    }
    let blocking: Vec<&Gap> = gaps.iter().filter(|g| g.blocking).collect();
    let mut by_code = BTreeMap::new();
    for gap in &gaps {
        *by_code.entry(gap.code.clone()).or_insert(0) += 1;
    }
    let assets: BTreeSet<&str> = blocking
        .iter()
        .filter(|g| g.origin == "static")
        .map(|g| g.asset.as_str())
        .collect();
    let views = VIEWS
        .iter()
        .map(|view| {
            (
                view.to_string(),
                !blocking.iter().any(|g| g.effect.iter().any(|e| e == view)),
            )
        })
        .collect();
    CompletenessReport {
        complete: blocking.is_empty(),
        assets_not_analyzed: assets.len(),
        views,
        by_code,
        blocking_gaps: blocking.len(),
        summary: summarize(entries),
        gaps,
    }
}

/// File text from bytes: UTF-8 with a byte-order mark dropped, else Windows-1252.
///
/// Both the git reader and the folder reader use this, so a file loads the same either way.
pub fn decode_text(bytes: &[u8]) -> String {
    kumosql_sql::decode_sqlx_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_keys_skip_empty_parts() {
        assert_eq!(Target::new("", "ds", "t").key(), "ds.t");
        assert_eq!(Target::new("P", "Ds", "T").canonical_key(), "p.ds.t");
        assert_eq!(Target::new("p", "d", "t").sql(), "`p.d.t`");
        assert_eq!(Target::from_key("a.b.c"), Target::new("a", "b", "c"));
        assert_eq!(Target::from_key("b.c"), Target::new("", "b", "c"));
    }

    #[test]
    fn column_paths_overlap_by_prefix() {
        let whole = ColumnRef::new("t", "widget");
        let field = ColumnRef::with_path("t", "Widget", vec!["asset".into(), "id".into()]);
        let sibling = ColumnRef::with_path("t", "widget", vec!["other".into()]);
        assert!(whole.overlaps(&field));
        assert!(!field.overlaps(&sibling));
        assert_eq!(field.dotted(), "Widget.asset.id");
        assert_eq!(field.to_string(), "t.Widget.asset.id");
    }

    #[test]
    fn transforms_rank_and_serialize() {
        assert_eq!(
            Transform::Rename.max(Transform::Aggregated),
            Transform::Aggregated
        );
        assert_eq!(
            Transform::Windowed.max(Transform::Computed),
            Transform::Windowed
        );
        assert_eq!(serde_json::to_value(Transform::Rename).unwrap(), "rename");
        assert_eq!(
            serde_json::to_value(FilterEffect::MatchesOnly).unwrap(),
            "matches_only"
        );
    }

    #[test]
    fn completeness_blocks_only_on_failures() {
        let entries = vec![
            diagnostic_entry(&PipelineDiagnostic::new("a", "parse_error", "x")),
            diagnostic_entry(&PipelineDiagnostic::new("b", "external_tables", "y")),
            diagnostic_entry(&PipelineDiagnostic::new("c", "script_summary", "z")),
        ];
        let report = build_completeness(&entries, &[]);
        assert!(!report.complete);
        assert_eq!(report.gaps.len(), 2);
        assert_eq!(report.blocking_gaps, 1);
        assert_eq!(report.assets_not_analyzed, 1);
        assert!(!report.view("lineage"));
        let clean = build_completeness(&entries[1..], &[]);
        assert!(clean.complete);
        assert!(!clean.view("lineage") || clean.view("lineage"));
        assert!(clean.view("graph"));
    }

    #[test]
    fn cycle_only_affects_graph_and_impact() {
        let entries = vec![diagnostic_entry(&PipelineDiagnostic::new(
            "a", "cycle", "x",
        ))];
        let report = build_completeness(&entries, &[]);
        assert!(!report.view("graph"));
        assert!(!report.view("impact"));
        assert!(report.view("lineage"));
        assert!(report.view("dead_columns"));
    }

    #[test]
    fn decodes_bom_and_windows_1252() {
        assert_eq!(decode_text(b"\xEF\xBB\xBFconfig {}"), "config {}");
        assert_eq!(decode_text(b"caf\xE9"), "café");
    }
}

// ------------------------------------------------------------------------ input resolution

/// How many actions of a loaded project were resolved from a compiled Dataform graph and how
/// many from raw SQLX, SQL or JavaScript files (see [`crate::Pipeline::input_resolution`]).
///
/// An action counts once: a model, assertion or declaration the compiled graph lists counts under
/// `from_compiled_graph`, every other one under `from_sqlx`. The assertions among them are also
/// counted apart in [`InputResolution::assertions`], so the models and declarations are the
/// difference.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputResolution {
    /// Actions whose SQL, target, dependencies or declaration the compiled graph supplied.
    pub from_compiled_graph: usize,
    /// Actions read from the raw project files.
    pub from_sqlx: usize,
    /// The assertions among those actions: the part of both counts above that is assertions.
    #[serde(default)]
    pub assertions: AssertionResolution,
}

/// The assertions of an [`InputResolution`], counted apart from models and declarations.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssertionResolution {
    /// Assertions the compiled graph supplied (part of `from_compiled_graph`).
    pub from_compiled_graph: usize,
    /// Assertions read from the raw project files (part of `from_sqlx`).
    pub from_sqlx: usize,
}

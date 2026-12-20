//! Offline operations for application hosts. Each operation returns a typed JSON
//! document shared by the CLI, Python bindings and other callers.
//!
//! Each command function takes inline text or local paths and returns an [`Envelope`]: an object whose first
//! keys are `schema` (`kumosql/<command>/v1`) and `kumosql_version`, followed by the report's
//! fields. [`render`] turns any envelope into the bytes the binary prints. An input that cannot be
//! used (a missing folder, an unreadable schema file) is a [`CliError`], whose
//! [`CliError::document`] is the `kumosql/error/v1` document.
//!
//! ```no_run
//! use std::path::Path;
//! let doc = kumosql_api::actions(Path::new("my_dataform_project"), None).unwrap();
//! println!("{}", kumosql_api::render(&doc, false));
//! ```
//!
//! Nothing here opens a network connection or writes a file unless the request asks for it:
//! `format` and `fix` replace the files they were given only with `write` ([`FileOptions`]), and
//! the options documented as writers create the file the caller names. The pipeline reads its lineage
//! time limits from the environment. The analyses live in the underlying libraries. This crate only
//! checks arguments, loads inputs and wraps the reports.
//!
//! The JSON Schema of every document is embedded ([`Command::json_schema`]) and versioned with
//! the `schema` value: additive changes keep `v1`, a breaking change moves to `v2`.

mod proofs;
pub use kumosql_pipeline::analysis_cache::{self, AnalysisCache, AnalysisCacheStats};
pub use kumosql_pipeline::fs_paths;
pub use kumosql_prover::AssumptionPolicy;
pub use proofs::{
    checks, facts, prove_recording, prove_with_contracts, prove_with_policy, replay, Check,
    ChecksOutput, FactsOutput, Generated, ProofDetails, ReplayOutput, ReplayReason, ReplayVerdict,
};

/// An admission policy from the text of a flag: `admit` is a comma-separated list of assumption
/// categories (`universal`, `execution`, `data`, `user`) and `data` is `refuse`,
/// `authorize` or `require_check_sql`. `None` for both is the default policy, which admits
/// nothing.
pub fn admission_policy(
    admit: Option<&str>,
    data: Option<&str>,
) -> Result<AssumptionPolicy, CliError> {
    AssumptionPolicy::parse(admit.unwrap_or(""), data)
        .map_err(|message| CliError::new(ErrorKind::BadArguments, message))
}

use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};

pub mod malloy_input;

use kumosql_analysis::malloy_serving::{
    check_serving_path_with_sql, ServingOptions, ServingReport,
};
use kumosql_analysis::untangle::{
    diff_untangle, score_pipeline, UntangleDiff, UntangleReport, UsageTable,
};
use kumosql_analysis::value_containment::{check_containment_in, load_profiles, Containment};
use kumosql_pipeline::actions::{action_records, read_gaps, ActionUnknown, ActionsReport};
use kumosql_pipeline::malloy_model::{
    read_malloy_dir, resolve_fields, FieldResolution, MalloyModel, MalloyUnknown,
};
use kumosql_pipeline::to_sqlx::Conversion;
use kumosql_pipeline::transforms::{transform_summary, TableTransforms, UnknownTable};
use kumosql_pipeline::{InputResolution, SchemaFile};
use serde::Serialize;

mod business;
pub use business::{
    business_checks, business_checks_json, generate_business_checks, parse_business_checks_request,
    read_business_checks_json, BusinessCheck, BusinessChecksOutput, BusinessChecksRequest,
    GeneratedAssertion, GeneratedCheck, NamedCheck, BUSINESS_CHECKS_REQUEST,
    BUSINESS_CHECKS_REQUEST_SCHEMA, BUSINESS_CHECK_KINDS, MAX_BUSINESS_CHECKS,
    MAX_BUSINESS_CHECKS_BYTES, MAX_CHECK_ID_CHARS,
};
mod containment_input;
mod cost_options;
pub use cost_options::CostOptions;
mod cube_plan;
pub use cube_plan::{
    cube_plan, cube_plan_json, cube_plan_json_with_contracts, cube_plan_json_with_options,
    cube_plan_outputs_text, cube_plan_outputs_with_options, cube_plan_with_contracts,
    cube_plan_with_options, parse_cube_plan_request, plan_cube_request, plan_cube_request_against,
    plan_cube_request_with_contracts, plan_cube_request_with_cost, read_cube_plan_json,
    ContractPolicy, ExistingCubeOptions, CUBE_PLAN_REQUEST, CUBE_PLAN_REQUEST_SCHEMA,
    MAX_CUBE_PLAN_BYTES, OUTPUT_SPEC_SCHEMA,
};
mod config;
pub use config::*;
mod untangle_options;
pub use kumosql_analysis::untangle_groups::GroupBy;
pub use untangle_options::{check_score_weights, UntangleGates, UntangleOptions};
mod baseline;
mod gates;
pub use baseline::{
    baseline_update, baseline_write, BaselineScoring, BaselineSummary, BaselineUpdateOutput,
    BaselineWriteOutput,
};
pub use kumosql_analysis::baseline::{GateOptions, GateResult};
pub use kumosql_analysis::untangle::FINDING_KINDS;
mod git_input;
pub use git_input::SnapshotSource;
mod project_scan;
pub use project_scan::{
    discover_project, discovery_error, find_project, Discovery, IgnoredEntry, IgnoredFolders,
    ProjectLocation, RunOptions,
};
pub(crate) use project_scan::{load_project, load_project_with};
mod column_impact;
mod lineage;
mod records;
pub use containment_input::{
    containment_json, containment_values, read_containment_json, MAX_CONTAINMENT_BYTES,
};
mod sql;
pub use column_impact::{ColumnImpactReport, ColumnImpactSummary, ConsumerCounts, ImpactView};
pub use lineage::{
    compiled_lineage, compiled_lineage_view, CompiledLineageOutput, JobWriter, LineageSummary,
    LineageTargetInfo, LineageView, RecordFormat,
};
pub use sql::*;
mod format_files;
pub use format_files::{
    fix_files, format_files, FileOptions, FileReport, FilesOutput, SqlfluffReport, EXIT_CHANGES,
};
mod local;
pub use local::*;
mod capabilities;
pub use capabilities::{
    api_function, capabilities, invocation, library_module, Capabilities, CommandCapability,
    InputFormat, OtherCommand, INPUT_FORMATS, OPTIONAL_FEATURES,
};
mod assertions;
mod sqlx_project;
pub use assertions::{assertions, AssertionsOutput};
pub use sqlx_project::SqlxProjectInput;
mod cache_clear;
mod infer_schema;
pub use cache_clear::{cache_clear, CacheClearOutput};
mod repeated_work;
mod usage_input;
pub use infer_schema::{infer_schema, InferSchemaOutput};
pub use repeated_work::{repeated_work, RepeatedWorkOutput};
pub use usage_input::{
    load_usage, load_usage_file, load_usage_opt, usage, usage_table, UsageOutput,
};
mod parity_models;
pub use parity_models::ModelSelection;
mod semantic_parity;
pub use semantic_parity::ReconcileFlags;
pub use semantic_parity::{
    extract_workbook_columns, semantic_parity, semantic_parity_with_policy, MAX_STAR_BYTES,
};
mod parity_core;
pub use parity_core::*;
mod ci_render;
mod parity_analysis;
pub use ci_render::{OutputFormat, RenderedRequest};
mod reduce_keep;
mod stack;
pub use parity_analysis::*;
pub use reduce_keep::ReduceKeepArgs;
pub use stack::{
    apply_plan, verify, ApplyPlanOutput, PlanInput, StackArgs, VerifyOutput, MAX_PLAN_BYTES,
    PLAN_REQUEST_SCHEMA,
};

/// The version written in every document's `kumosql_version`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Exit status of a run whose document was printed (unknown entries included).
pub const EXIT_OK: i32 = 0;
/// Exit status of an internal failure (a bug): the error document has kind `internal`.
pub const EXIT_INTERNAL: i32 = 1;
/// Exit status of an input error: a missing or unreadable argument, a bad schema file, bad
/// arguments.
pub const EXIT_INPUT: i32 = 2;
/// Exit status of a run whose gate flag tripped (`--fail-on`): the document was printed in full,
/// and stderr names what tripped the gate.
pub const EXIT_GATE: i32 = 3;

// ================================================================================ commands

/// A document kind: one per subcommand, plus the error document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
pub enum Command {
    Actions,
    Malloy,
    MalloyResolve,
    Transforms,
    Untangle,
    Serve,
    Containment,
    ToSqlx,
    Fix,
    Format,
    Rewrite,
    Prove,
    Check,
    Lineage,
    QueryContainment,
    Assets,
    ChangeReport,
    McpTools,
    McpCall,
    Facts,
    Checks,
    BusinessChecks,
    CubePlan,
    SemanticParity,
    SqlComplexity,
    SqlValidate,
    SqlScript,
    TranslateDuckdb,
    Eval,
    FactsPropagate,
    ContractsAdmit,
    SimplifyFd,
    Ties,
    PipelineGraph,
    Impact,
    SchemaChange,
    ProjectChecks,
    ColumnDocs,
    Coverage,
    WarehouseLineage,
    TableProfile,
    Duplicates,
    Overlap,
    Rollups,
    ModelReuse,
    ViewCandidates,
    ReconcileSql,
    FingerprintSql,
    KeyCheckSql,
    InferSchema,
    JoinOrder,
    Incremental,
    CiCheck,
    Consolidate,
    SharedModels,
    Minimize,
    Reduce,
    Advisor,
    MetricDefinition,
    MetricDiff,
    MetricCandidates,
    MetricProof,
    MetricConsistency,
    MetricAcknowledge,
    DuplicateDrift,
    JobLineageCompare,
    BaselineWrite,
    BaselineUpdate,
    Verify,
    ApplyPlan,
    Config,
    Assertions,
    Usage,
    RepeatedWork,
    Replay,
    CacheClear,
    Capabilities,
    Error,
}

impl Command {
    /// Every document kind, in the order the help lists them.
    pub const ALL: [Command; 78] = [
        Command::Actions,
        Command::Malloy,
        Command::MalloyResolve,
        Command::Transforms,
        Command::Untangle,
        Command::Serve,
        Command::Containment,
        Command::ToSqlx,
        Command::Fix,
        Command::Format,
        Command::Rewrite,
        Command::Prove,
        Command::Check,
        Command::Lineage,
        Command::QueryContainment,
        Command::Assets,
        Command::ChangeReport,
        Command::McpTools,
        Command::McpCall,
        Command::Facts,
        Command::Checks,
        Command::BusinessChecks,
        Command::CubePlan,
        Command::SemanticParity,
        Command::SqlComplexity,
        Command::SqlValidate,
        Command::SqlScript,
        Command::TranslateDuckdb,
        Command::Eval,
        Command::FactsPropagate,
        Command::ContractsAdmit,
        Command::SimplifyFd,
        Command::Ties,
        Command::PipelineGraph,
        Command::Impact,
        Command::SchemaChange,
        Command::ProjectChecks,
        Command::ColumnDocs,
        Command::Coverage,
        Command::WarehouseLineage,
        Command::TableProfile,
        Command::Duplicates,
        Command::Overlap,
        Command::Rollups,
        Command::ModelReuse,
        Command::ViewCandidates,
        Command::ReconcileSql,
        Command::FingerprintSql,
        Command::KeyCheckSql,
        Command::InferSchema,
        Command::JoinOrder,
        Command::Incremental,
        Command::CiCheck,
        Command::Consolidate,
        Command::SharedModels,
        Command::Minimize,
        Command::Reduce,
        Command::Advisor,
        Command::MetricDefinition,
        Command::MetricDiff,
        Command::MetricCandidates,
        Command::MetricProof,
        Command::MetricConsistency,
        Command::MetricAcknowledge,
        Command::DuplicateDrift,
        Command::JobLineageCompare,
        Command::BaselineWrite,
        Command::BaselineUpdate,
        Command::Verify,
        Command::ApplyPlan,
        Command::Config,
        Command::Assertions,
        Command::Usage,
        Command::RepeatedWork,
        Command::Replay,
        Command::CacheClear,
        Command::Capabilities,
        Command::Error,
    ];

    /// The name accepted by `kumosql schema`.
    pub fn name(self) -> &'static str {
        match self {
            Command::Actions => "actions",
            Command::Malloy => "malloy",
            Command::MalloyResolve => "malloy-resolve",
            Command::Transforms => "transforms",
            Command::Untangle => "untangle",
            Command::Serve => "serve",
            Command::Containment => "containment",
            Command::ToSqlx => "to-sqlx",
            Command::Fix => "fix",
            Command::Format => "format",
            Command::Rewrite => "rewrite",
            Command::Prove => "prove",
            Command::Check => "check",
            Command::Lineage => "lineage",
            Command::QueryContainment => "query-containment",
            Command::Assets => "assets",
            Command::ChangeReport => "change-report",
            Command::McpTools => "mcp-tools",
            Command::McpCall => "mcp-call",
            Command::Facts => "facts",
            Command::Checks => "checks",
            Command::BusinessChecks => "business-checks",
            Command::CubePlan => "cube-plan",
            Command::SemanticParity => "semantic-parity",
            Command::SqlComplexity => "sql-complexity",
            Command::SqlValidate => "sql-validate",
            Command::SqlScript => "sql-script",
            Command::TranslateDuckdb => "translate-duckdb",
            Command::Eval => "eval",
            Command::FactsPropagate => "facts-propagate",
            Command::ContractsAdmit => "contracts-admit",
            Command::SimplifyFd => "simplify-fd",
            Command::Ties => "ties",
            Command::PipelineGraph => "pipeline-graph",
            Command::Impact => "impact",
            Command::SchemaChange => "schema-change",
            Command::ProjectChecks => "project-checks",
            Command::ColumnDocs => "column-docs",
            Command::Coverage => "coverage",
            Command::WarehouseLineage => "warehouse-lineage",
            Command::TableProfile => "table-profile",
            Command::Duplicates => "duplicates",
            Command::Overlap => "overlap",
            Command::Rollups => "rollups",
            Command::ModelReuse => "model-reuse",
            Command::ViewCandidates => "view-candidates",
            Command::ReconcileSql => "reconcile-sql",
            Command::FingerprintSql => "fingerprint-sql",
            Command::KeyCheckSql => "key-check-sql",
            Command::InferSchema => "infer-schema",
            Command::JoinOrder => "join-order",
            Command::Incremental => "incremental",
            Command::CiCheck => "ci-check",
            Command::Consolidate => "consolidate",
            Command::SharedModels => "shared-models",
            Command::Minimize => "minimize",
            Command::Reduce => "reduce",
            Command::Advisor => "advisor",
            Command::MetricDefinition => "metric-definition",
            Command::MetricDiff => "metric-diff",
            Command::MetricCandidates => "metric-candidates",
            Command::MetricProof => "metric-proof",
            Command::MetricConsistency => "metric-consistency",
            Command::MetricAcknowledge => "metric-acknowledge",
            Command::DuplicateDrift => "duplicate-drift",
            Command::JobLineageCompare => "job-lineage-compare",
            Command::BaselineWrite => "baseline-write",
            Command::BaselineUpdate => "baseline-update",
            Command::Verify => "verify",
            Command::ApplyPlan => "apply-plan",
            Command::Config => "config",
            Command::Assertions => "assertions",
            Command::Usage => "usage",
            Command::RepeatedWork => "repeated-work",
            Command::Replay => "replay",
            Command::CacheClear => "cache-clear",
            Command::Capabilities => "capabilities",
            Command::Error => "error",
        }
    }

    /// The command named `name` (as [`Command::name`] spells it).
    pub fn from_name(name: &str) -> Option<Command> {
        Command::ALL.into_iter().find(|c| c.name() == name)
    }

    /// Whether the CLI accepts potentially sensitive inline text (SQL, SQLX, Malloy, or
    /// inline JSON payloads) for this command.
    pub const fn takes_sensitive_inline_input(self) -> bool {
        matches!(
            self,
            Command::Malloy
                | Command::MalloyResolve
                | Command::Serve
                | Command::Fix
                | Command::Format
                | Command::Rewrite
                | Command::Prove
                | Command::Check
                | Command::Lineage
                | Command::QueryContainment
                | Command::SemanticParity
                | Command::SqlComplexity
                | Command::SqlValidate
                | Command::SqlScript
                | Command::TranslateDuckdb
                | Command::Eval
                | Command::SimplifyFd
                | Command::Ties
                | Command::Coverage
                | Command::TableProfile
                | Command::Overlap
                | Command::Rollups
                | Command::ModelReuse
                | Command::ReconcileSql
                | Command::FingerprintSql
                | Command::KeyCheckSql
                | Command::JoinOrder
                | Command::Incremental
                | Command::MetricDefinition
                | Command::MetricDiff
                | Command::MetricProof
                | Command::MetricConsistency
                | Command::MetricAcknowledge
        )
    }

    /// The document's `schema` value: `kumosql/<name>/v1`.
    pub fn schema_id(self) -> &'static str {
        match self {
            Command::Actions => "kumosql/actions/v1",
            Command::Malloy => "kumosql/malloy/v1",
            Command::MalloyResolve => "kumosql/malloy-resolve/v1",
            Command::Transforms => "kumosql/transforms/v1",
            Command::Untangle => "kumosql/untangle/v1",
            Command::Serve => "kumosql/serve/v1",
            Command::Containment => "kumosql/containment/v1",
            Command::ToSqlx => "kumosql/to-sqlx/v1",
            Command::Fix => "kumosql/fix/v1",
            Command::Format => "kumosql/format/v1",
            Command::Rewrite => "kumosql/rewrite/v1",
            Command::Prove => "kumosql/prove/v1",
            Command::Check => "kumosql/check/v1",
            Command::Lineage => "kumosql/lineage/v1",
            Command::QueryContainment => "kumosql/query-containment/v1",
            Command::Assets => "kumosql/assets/v1",
            Command::ChangeReport => "kumosql/change-report/v1",
            Command::McpTools => "kumosql/mcp-tools/v1",
            Command::McpCall => "kumosql/mcp-call/v1",
            Command::Facts => "kumosql/facts/v1",
            Command::Checks => "kumosql/checks/v1",
            Command::BusinessChecks => "kumosql/business-checks/v1",
            Command::CubePlan => "kumosql/cube-plan/v1",
            Command::SemanticParity => "kumosql/semantic-parity/v1",
            Command::SqlComplexity => "kumosql/sql-complexity/v1",
            Command::SqlValidate => "kumosql/sql-validate/v1",
            Command::SqlScript => "kumosql/sql-script/v1",
            Command::TranslateDuckdb => "kumosql/translate-duckdb/v1",
            Command::Eval => "kumosql/eval/v1",
            Command::FactsPropagate => "kumosql/facts-propagate/v1",
            Command::ContractsAdmit => "kumosql/contracts-admit/v1",
            Command::SimplifyFd => "kumosql/simplify-fd/v1",
            Command::Ties => "kumosql/ties/v1",
            Command::PipelineGraph => "kumosql/pipeline-graph/v1",
            Command::Impact => "kumosql/impact/v1",
            Command::SchemaChange => "kumosql/schema-change/v1",
            Command::ProjectChecks => "kumosql/project-checks/v1",
            Command::ColumnDocs => "kumosql/column-docs/v1",
            Command::Coverage => "kumosql/coverage/v1",
            Command::WarehouseLineage => "kumosql/warehouse-lineage/v1",
            Command::TableProfile => "kumosql/table-profile/v1",
            Command::Duplicates => "kumosql/duplicates/v1",
            Command::Overlap => "kumosql/overlap/v1",
            Command::Rollups => "kumosql/rollups/v1",
            Command::ModelReuse => "kumosql/model-reuse/v1",
            Command::ViewCandidates => "kumosql/view-candidates/v1",
            Command::ReconcileSql => "kumosql/reconcile-sql/v1",
            Command::FingerprintSql => "kumosql/fingerprint-sql/v1",
            Command::KeyCheckSql => "kumosql/key-check-sql/v1",
            Command::InferSchema => "kumosql/infer-schema/v1",
            Command::JoinOrder => "kumosql/join-order/v1",
            Command::Incremental => "kumosql/incremental/v1",
            Command::CiCheck => "kumosql/ci-check/v1",
            Command::Consolidate => "kumosql/consolidate/v1",
            Command::SharedModels => "kumosql/shared-models/v1",
            Command::Minimize => "kumosql/minimize/v1",
            Command::Reduce => "kumosql/reduce/v1",
            Command::Advisor => "kumosql/advisor/v1",
            Command::MetricDefinition => "kumosql/metric-definition/v1",
            Command::MetricDiff => "kumosql/metric-diff/v1",
            Command::MetricCandidates => "kumosql/metric-candidates/v1",
            Command::MetricProof => "kumosql/metric-proof/v1",
            Command::MetricConsistency => "kumosql/metric-consistency/v1",
            Command::MetricAcknowledge => "kumosql/metric-acknowledge/v1",
            Command::DuplicateDrift => "kumosql/duplicate-drift/v1",
            Command::JobLineageCompare => "kumosql/job-lineage-compare/v1",
            Command::BaselineWrite => "kumosql/baseline-write/v1",
            Command::BaselineUpdate => "kumosql/baseline-update/v1",
            Command::Verify => "kumosql/verify/v1",
            Command::ApplyPlan => "kumosql/apply-plan/v1",
            Command::Config => "kumosql/config/v1",
            Command::Assertions => "kumosql/assertions/v1",
            Command::Usage => "kumosql/usage/v1",
            Command::RepeatedWork => "kumosql/repeated-work/v1",
            Command::Replay => "kumosql/replay/v1",
            Command::CacheClear => "kumosql/cache-clear/v1",
            Command::Capabilities => "kumosql/capabilities/v1",
            Command::Error => "kumosql/error/v1",
        }
    }

    /// The JSON Schema (draft 2020-12) of the document, as shipped in `schemas/v1/`.
    pub fn json_schema(self) -> &'static str {
        match self {
            Command::Actions => include_str!("../schemas/v1/actions.schema.json"),
            Command::Malloy => include_str!("../schemas/v1/malloy.schema.json"),
            Command::MalloyResolve => include_str!("../schemas/v1/malloy-resolve.schema.json"),
            Command::Transforms => include_str!("../schemas/v1/transforms.schema.json"),
            Command::Untangle => include_str!("../schemas/v1/untangle.schema.json"),
            Command::Serve => include_str!("../schemas/v1/serve.schema.json"),
            Command::Containment => include_str!("../schemas/v1/containment.schema.json"),
            Command::ToSqlx => include_str!("../schemas/v1/to-sqlx.schema.json"),
            Command::Fix => include_str!("../schemas/v1/fix.schema.json"),
            Command::Format => include_str!("../schemas/v1/format.schema.json"),
            Command::Rewrite => include_str!("../schemas/v1/rewrite.schema.json"),
            Command::Prove => include_str!("../schemas/v1/prove.schema.json"),
            Command::Check => include_str!("../schemas/v1/check.schema.json"),
            Command::Lineage => include_str!("../schemas/v1/lineage.schema.json"),
            Command::QueryContainment => {
                include_str!("../schemas/v1/query-containment.schema.json")
            }
            Command::Assets => include_str!("../schemas/v1/assets.schema.json"),
            Command::ChangeReport => include_str!("../schemas/v1/change-report.schema.json"),
            Command::McpTools => include_str!("../schemas/v1/mcp-tools.schema.json"),
            Command::McpCall => include_str!("../schemas/v1/mcp-call.schema.json"),
            Command::Facts => include_str!("../schemas/v1/facts.schema.json"),
            Command::Checks => include_str!("../schemas/v1/checks.schema.json"),
            Command::BusinessChecks => include_str!("../schemas/v1/business-checks.schema.json"),
            Command::CubePlan => include_str!("../schemas/v1/cube-plan.schema.json"),
            Command::SemanticParity => include_str!("../schemas/v1/semantic-parity.schema.json"),
            Command::SqlComplexity => include_str!("../schemas/v1/sql-complexity.schema.json"),
            Command::SqlValidate => include_str!("../schemas/v1/sql-validate.schema.json"),
            Command::SqlScript => include_str!("../schemas/v1/sql-script.schema.json"),
            Command::TranslateDuckdb => include_str!("../schemas/v1/translate-duckdb.schema.json"),
            Command::Eval => include_str!("../schemas/v1/eval.schema.json"),
            Command::FactsPropagate => include_str!("../schemas/v1/facts-propagate.schema.json"),
            Command::ContractsAdmit => include_str!("../schemas/v1/contracts-admit.schema.json"),
            Command::SimplifyFd => include_str!("../schemas/v1/simplify-fd.schema.json"),
            Command::Ties => include_str!("../schemas/v1/ties.schema.json"),
            Command::PipelineGraph => include_str!("../schemas/v1/pipeline-graph.schema.json"),
            Command::Impact => include_str!("../schemas/v1/impact.schema.json"),
            Command::SchemaChange => include_str!("../schemas/v1/schema-change.schema.json"),
            Command::ProjectChecks => include_str!("../schemas/v1/project-checks.schema.json"),
            Command::ColumnDocs => include_str!("../schemas/v1/column-docs.schema.json"),
            Command::Coverage => include_str!("../schemas/v1/coverage.schema.json"),
            Command::WarehouseLineage => {
                include_str!("../schemas/v1/warehouse-lineage.schema.json")
            }
            Command::TableProfile => include_str!("../schemas/v1/table-profile.schema.json"),
            Command::Duplicates => include_str!("../schemas/v1/duplicates.schema.json"),
            Command::Overlap => include_str!("../schemas/v1/overlap.schema.json"),
            Command::Rollups => include_str!("../schemas/v1/rollups.schema.json"),
            Command::ModelReuse => include_str!("../schemas/v1/model-reuse.schema.json"),
            Command::ViewCandidates => include_str!("../schemas/v1/view-candidates.schema.json"),
            Command::ReconcileSql => include_str!("../schemas/v1/reconcile-sql.schema.json"),
            Command::FingerprintSql => include_str!("../schemas/v1/fingerprint-sql.schema.json"),
            Command::KeyCheckSql => include_str!("../schemas/v1/key-check-sql.schema.json"),
            Command::InferSchema => include_str!("../schemas/v1/infer-schema.schema.json"),
            Command::JoinOrder => include_str!("../schemas/v1/join-order.schema.json"),
            Command::Incremental => include_str!("../schemas/v1/incremental.schema.json"),
            Command::CiCheck => include_str!("../schemas/v1/ci-check.schema.json"),
            Command::Consolidate => include_str!("../schemas/v1/consolidate.schema.json"),
            Command::SharedModels => include_str!("../schemas/v1/shared-models.schema.json"),
            Command::Minimize => include_str!("../schemas/v1/minimize.schema.json"),
            Command::Reduce => include_str!("../schemas/v1/reduce.schema.json"),
            Command::Advisor => include_str!("../schemas/v1/advisor.schema.json"),
            Command::MetricDefinition => {
                include_str!("../schemas/v1/metric-definition.schema.json")
            }
            Command::MetricDiff => include_str!("../schemas/v1/metric-diff.schema.json"),
            Command::MetricCandidates => {
                include_str!("../schemas/v1/metric-candidates.schema.json")
            }
            Command::MetricProof => include_str!("../schemas/v1/metric-proof.schema.json"),
            Command::MetricConsistency => {
                include_str!("../schemas/v1/metric-consistency.schema.json")
            }
            Command::MetricAcknowledge => {
                include_str!("../schemas/v1/metric-acknowledge.schema.json")
            }
            Command::DuplicateDrift => {
                include_str!("../schemas/v1/duplicate-drift.schema.json")
            }
            Command::JobLineageCompare => {
                include_str!("../schemas/v1/job-lineage-compare.schema.json")
            }
            Command::BaselineWrite => include_str!("../schemas/v1/baseline-write.schema.json"),
            Command::BaselineUpdate => include_str!("../schemas/v1/baseline-update.schema.json"),
            Command::Verify => include_str!("../schemas/v1/verify.schema.json"),
            Command::ApplyPlan => include_str!("../schemas/v1/apply-plan.schema.json"),
            Command::Config => include_str!("../schemas/v1/config.schema.json"),
            Command::Assertions => include_str!("../schemas/v1/assertions.schema.json"),
            Command::Usage => include_str!("../schemas/v1/usage.schema.json"),
            Command::RepeatedWork => include_str!("../schemas/v1/repeated-work.schema.json"),
            Command::Replay => include_str!("../schemas/v1/replay.schema.json"),
            Command::CacheClear => include_str!("../schemas/v1/cache-clear.schema.json"),
            Command::Capabilities => include_str!("../schemas/v1/capabilities.schema.json"),
            Command::Error => include_str!("../schemas/v1/error.schema.json"),
        }
    }
}

// ================================================================================ documents

/// A document: `schema` and `kumosql_version` first, then the report's fields.
///
/// Serialize it with [`render`] (or `serde_json::to_string`) to keep that key order; converting
/// it to a `serde_json::Value` first sorts the keys unless serde_json's `preserve_order` feature
/// is on.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Envelope<T: Serialize> {
    pub schema: &'static str,
    pub kumosql_version: &'static str,
    #[serde(flatten)]
    pub report: T,
}

impl<T: Serialize> Envelope<T> {
    pub fn new(command: Command, report: T) -> Self {
        Envelope {
            schema: command.schema_id(),
            kumosql_version: VERSION,
            report,
        }
    }

    /// The document as a JSON value (keys sorted unless serde_json's `preserve_order` is on).
    pub fn to_value(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }
}

/// The bytes the binary prints for `document`: one compact line, or indented with `pretty`;
/// always `\n`-terminated, the same on every OS.
pub fn render<T: Serialize>(document: &T, pretty: bool) -> String {
    let text = if pretty {
        serde_json::to_string_pretty(document)
    } else {
        serde_json::to_string(document)
    };
    let mut text = text.unwrap_or_else(|_| {
        // Only a non-string map key or a failing Serialize impl can get here; none exists in
        // these reports. Still answer with a valid document.
        let error = CliError::internal("the report could not be written as JSON");
        serde_json::to_string(&error.document()).unwrap_or_default()
    });
    text.push('\n');
    text
}

/// `kumosql malloy resolve`: the paths resolved, and what of the model could not be read.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MalloyResolveReport {
    /// The source the paths start from, as given.
    pub source: String,
    /// One entry per path, in the order given.
    pub results: Vec<FieldResolution>,
    /// Files and statements of the models folder that could not be read (as in
    /// `kumosql malloy`); a path through them may show as `missing` or `unverified`.
    pub unknown: Vec<MalloyUnknown>,
}

/// `kumosql transforms`: the transform summary, and what the project loader could not read.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TransformsOutput {
    /// One entry per query model that builds a table, sorted by key.
    pub tables: Vec<TableTransforms>,
    /// Tables asked for with `--table` that could not be summarised.
    pub unknown: Vec<UnknownTable>,
    /// Files, folders and configs of the project that could not be read (as `kumosql actions`
    /// lists them in `unknown`).
    pub unread: Vec<ActionUnknown>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// SQLX, SQL or JavaScript files.
    pub resolution: InputResolution,
    /// Where each source table's column list came from (declared, a warehouse snapshot, or
    /// inferred from usage, which is never complete and never expands a `*`).
    pub column_lists: Vec<kumosql_pipeline::schema_infer::ColumnList>,
}

/// The cycle report of an untangle run: true cycles apart from benign patterns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UntangleCycles {
    pub true_cycles: Vec<kumosql_pipeline::cycles::Cycle>,
    pub benign: Vec<kumosql_pipeline::cycles::Cycle>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub capped: Vec<kumosql_pipeline::cycles::CappedComponent>,
    pub limits: kumosql_pipeline::cycles::CycleLimits,
}

/// `kumosql untangle`: the untangling score report, optional comparison snapshot and diff, and
/// any unreadable files in each project folder.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UntangleOutput {
    #[serde(flatten)]
    pub report: UntangleReport,
    pub compare_report: Option<UntangleReport>,
    pub diff: Option<UntangleDiff>,
    /// Files, folders and configs of `project_dir` that could not be read.
    pub unread: Vec<ActionUnknown>,
    /// Files, folders and configs of `--compare` that could not be read; empty without `--compare`.
    pub compare_unread: Vec<ActionUnknown>,
    /// How many actions of `project_dir` were resolved from a compiled graph and how many from
    /// raw files.
    /// Dependency cycles of `project_dir` with edges, origins and classes; absent when there are
    /// none. It adds to the report and changes no score or finding.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycles: Option<UntangleCycles>,
    pub resolution: InputResolution,
    /// The same for `--compare`; absent without it.
    pub compare_resolution: Option<InputResolution>,
    /// Where `project_dir` was read from: a folder, or a git revision and its commit.
    pub snapshot: SnapshotSource,
    /// The same for `--compare`; absent without it.
    pub compare_snapshot: Option<SnapshotSource>,
    /// The CI gates asked for (`--baseline` with `--fail-on-regression`, `--max-score-delta`
    /// or `--fail-on new-findings`): each with its verdict. Absent without gates. A tripped
    /// gate sets the exit status 3 and the document is printed in full.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<GateResult>,
    /// With cost inputs: the estimated bytes, slot time and money of each model of
    /// `project_dir`, by model key (the key of `models[].model`). Scores are unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_costs: Option<Vec<kumosql_analysis::cost::ModelCost>>,
    /// The same for `--compare`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compare_model_costs: Option<Vec<kumosql_analysis::cost::ModelCost>>,
}

/// `kumosql serve`: the serving report, and what the `--project` loader could not read.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ServeOutput {
    #[serde(flatten)]
    pub report: ServingReport,
    /// Files, folders and configs of the `--project` folder that could not be read; empty
    /// without `--project`.
    pub unread: Vec<ActionUnknown>,
}

/// `kumosql containment`: the two selectors as given and the answer.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ContainmentOutput {
    /// Column A (`TABLE.COLUMN`), or `a` for raw values.
    pub a: String,
    /// Column B (`TABLE.COLUMN`), or `b` for raw values.
    pub b: String,
    #[serde(flatten)]
    pub result: Containment,
}

// ================================================================================ errors

/// Why an input could not be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// A file or folder argument does not exist.
    NotFound,
    /// A file or folder argument exists but is the wrong kind or cannot be read.
    NotReadable,
    /// The `--schema` file cannot be read as a schema.
    BadSchemaFile,
    /// A file argument was read but its contents are not what the command takes.
    BadInput,
    /// The arguments are wrong: an unknown flag, a missing argument, a selector that matches
    /// nothing.
    BadArguments,
    /// A bug: the command failed in a way it should not.
    Internal,
}

/// An input error. The message names the argument and the file by its name only, never its
/// contents or SQL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliError {
    pub kind: ErrorKind,
    pub message: String,
}

/// The `error` member of the error document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ErrorBody {
    pub kind: ErrorKind,
    pub message: String,
}

/// The body of the `kumosql/error/v1` document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ErrorReport {
    pub error: ErrorBody,
}

impl CliError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        CliError {
            kind,
            message: one_line(&message.into()),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        CliError::new(ErrorKind::Internal, message)
    }

    /// [`EXIT_INTERNAL`] for an internal error, else [`EXIT_INPUT`].
    pub fn exit_code(&self) -> i32 {
        match self.kind {
            ErrorKind::Internal => EXIT_INTERNAL,
            _ => EXIT_INPUT,
        }
    }

    /// The `kumosql/error/v1` document.
    pub fn document(&self) -> Envelope<ErrorReport> {
        Envelope::new(
            Command::Error,
            ErrorReport {
                error: ErrorBody {
                    kind: self.kind,
                    message: self.message.clone(),
                },
            },
        )
    }
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A path's last part, for messages (never the full path: documents stay the same on every
/// machine).
fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn require_dir(path: &Path, role: &str) -> Result<(), CliError> {
    if path.is_dir() {
        return Ok(());
    }
    let name = display_name(path);
    if path.exists() {
        Err(CliError::new(
            ErrorKind::NotReadable,
            format!("the {role} {name} is not a folder"),
        ))
    } else {
        Err(CliError::new(
            ErrorKind::NotFound,
            format!("the {role} {name} does not exist"),
        ))
    }
}

fn require_file(path: &Path, role: &str) -> Result<(), CliError> {
    if path.is_file() {
        return Ok(());
    }
    let name = display_name(path);
    if path.exists() {
        Err(CliError::new(
            ErrorKind::NotReadable,
            format!("the {role} {name} is not a file"),
        ))
    } else {
        Err(CliError::new(
            ErrorKind::NotFound,
            format!("the {role} {name} does not exist"),
        ))
    }
}

/// Read the `--schema` file, when given. A missing file is `not_found`; one that does not read as
/// a schema is `bad_schema_file`.
pub fn load_schema(path: Option<&Path>) -> Result<Option<SchemaFile>, CliError> {
    let Some(path) = path else {
        return Ok(None);
    };
    require_file(path, "schema file")?;
    match SchemaFile::load(path) {
        Ok(schema) if schema.is_empty() => Err(CliError::new(
            ErrorKind::BadSchemaFile,
            format!("the schema file {} lists no tables", display_name(path)),
        )),
        Ok(schema) => Ok(Some(schema)),
        Err(_) => Err(CliError::new(
            ErrorKind::BadSchemaFile,
            format!(
                "the schema file {} cannot be read as a schema",
                display_name(path)
            ),
        )),
    }
}

/// Same limit as a schema read from disk, in UTF-8 bytes.
pub use kumosql_pipeline::schema_file::MAX_BYTES as MAX_SCHEMA_BYTES;

fn check_schema_size(bytes: u64) -> Result<(), CliError> {
    if bytes > MAX_SCHEMA_BYTES {
        return Err(CliError::new(
            ErrorKind::BadSchemaFile,
            format!("schema exceeds the {MAX_SCHEMA_BYTES}-byte limit"),
        ));
    }
    Ok(())
}

/// Read schema text from a bounded stream without echoing input on failure.
pub fn read_schema_text(reader: impl std::io::Read) -> Result<String, CliError> {
    use std::io::Read;
    let mut text = String::new();
    reader
        .take(MAX_SCHEMA_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|_| CliError::new(ErrorKind::BadSchemaFile, "expected UTF-8 schema text"))?;
    check_schema_size(text.len() as u64)?;
    Ok(text)
}

/// Load one optional schema from a path or inline DDL, JSON, YAML or column snapshot text.
pub fn load_schema_input(
    path: Option<&Path>,
    text: Option<&str>,
) -> Result<Option<SchemaFile>, CliError> {
    let Some(text) = text else {
        return load_schema(path);
    };
    if path.is_some() {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "give either a schema path or schema text",
        ));
    }
    check_schema_size(text.len() as u64)?;
    match SchemaFile::parse(text, "schema") {
        Ok(schema) if !schema.is_empty() => Ok(Some(schema)),
        _ => Err(CliError::new(
            ErrorKind::BadSchemaFile,
            "expected a nonempty schema as CREATE TABLE DDL, JSON/YAML table metadata, or a column snapshot",
        )),
    }
}

/// The JSON of a `--compiled` file: a Dataform graph with an action list.
pub(crate) fn read_compiled_input(path: &Path) -> Result<serde_json::Value, CliError> {
    require_file(path, "--compiled file")?;
    let invalid = || {
        CliError::new(
            ErrorKind::BadInput,
            format!(
                "--compiled {} must be a Dataform JSON graph with an action list",
                display_name(path)
            ),
        )
    };
    let graph = kumosql_pipeline::compiled_input::read_graph_file(path).map_err(|_| invalid())?;
    if !["tables", "assertions", "operations", "declarations"]
        .iter()
        .any(|key| graph[*key].is_array())
    {
        return Err(invalid());
    }
    Ok(graph)
}

// ================================================================================ the commands

/// `kumosql actions <project-dir>`: one record per Dataform action, and what could not be read.
///
/// `schema` is validated (a bad file is an error) and passed to the loader; the records do not
/// depend on it.
pub fn actions(
    project_dir: &Path,
    schema: Option<&Path>,
) -> Result<Envelope<ActionsReport>, CliError> {
    actions_with_schema(project_dir, None, load_schema(schema)?.as_ref())
}

fn actions_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<ActionsReport>, CliError> {
    let pipeline = load_project_with(project_dir, schema, compiled)?;
    Ok(Envelope::new(Command::Actions, action_records(&pipeline)))
}

/// `kumosql malloy <models-dir>`: one record per Malloy source, imports followed across files.
///
/// `schema` is validated; the records do not depend on it.
pub fn malloy(models_dir: &Path, schema: Option<&Path>) -> Result<Envelope<MalloyModel>, CliError> {
    load_schema(schema)?;
    require_dir(models_dir, "models folder")?;
    Ok(Envelope::new(Command::Malloy, read_malloy_dir(models_dir)))
}

/// `kumosql malloy resolve <models-dir> <source> <path>...`: resolve field paths from `source`
/// through its joins and, with `schema`, into the records of its table.
pub fn malloy_resolve(
    models_dir: &Path,
    source: &str,
    paths: &[String],
    schema: Option<&Path>,
) -> Result<Envelope<MalloyResolveReport>, CliError> {
    malloy_resolve_with_schema(models_dir, source, paths, load_schema(schema)?.as_ref())
}

fn malloy_resolve_with_schema(
    models_dir: &Path,
    source: &str,
    paths: &[String],
    schema: Option<&SchemaFile>,
) -> Result<Envelope<MalloyResolveReport>, CliError> {
    require_dir(models_dir, "models folder")?;
    resolve_model(read_malloy_dir(models_dir), source, paths, schema)
}

fn resolve_model(
    model: MalloyModel,
    source: &str,
    paths: &[String],
    schema: Option<&SchemaFile>,
) -> Result<Envelope<MalloyResolveReport>, CliError> {
    if paths.is_empty() {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "give at least one field path to resolve",
        ));
    }
    let report = resolve_fields(&model, source, paths, schema);
    Ok(Envelope::new(
        Command::MalloyResolve,
        MalloyResolveReport {
            source: report.source,
            results: report.results,
            unknown: model.unknown,
        },
    ))
}

/// `kumosql transforms <project-dir> [--table NAME]`: how each table is built from its inputs.
///
/// With `schema`, declared tables' columns come from it, so `SELECT *` over them expands.
pub fn transforms(
    project_dir: &Path,
    table: Option<&str>,
    schema: Option<&Path>,
) -> Result<Envelope<TransformsOutput>, CliError> {
    transforms_with_schema(project_dir, table, None, load_schema(schema)?.as_ref())
}

fn transforms_with_schema(
    project_dir: &Path,
    table: Option<&str>,
    compiled: Option<&Path>,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<TransformsOutput>, CliError> {
    let pipeline = load_project_with(project_dir, schema, compiled)?;
    let report = transform_summary(&pipeline, table);
    Ok(Envelope::new(
        Command::Transforms,
        TransformsOutput {
            tables: report.tables,
            unknown: report.unknown,
            unread: read_gaps(&pipeline),
            resolution: pipeline.input_resolution(),
            column_lists: kumosql_pipeline::schema_infer::column_lists(&pipeline, schema),
        },
    ))
}

/// `kumosql untangle <project-dir> [--compare <head-dir>] [--usage <file>]`: score pipeline
/// complexity, duplication, pure reshape wrappers and DAG tangle, optionally comparing against a
/// head snapshot and rolling up flat usage CSV/JSON.
pub fn untangle(
    project_dir: &Path,
    compare_dir: Option<&Path>,
    usage: Option<&Path>,
    generated_tags: &[String],
    generated_paths: &[String],
    schema: Option<&Path>,
    options: &UntangleOptions,
) -> Result<Envelope<UntangleOutput>, CliError> {
    let usage: Vec<&Path> = usage.into_iter().collect();
    untangle_with_schema(
        project_dir,
        None,
        compare_dir,
        None,
        None,
        &usage,
        generated_tags,
        generated_paths,
        options,
        load_schema(schema)?.as_ref(),
    )
}

#[allow(clippy::too_many_arguments)]
fn untangle_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    compare_dir: Option<&Path>,
    compare_compiled: Option<&Path>,
    repo: Option<&Path>,
    usage: &[&Path],
    generated_tags: &[String],
    generated_paths: &[String],
    options: &UntangleOptions,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<UntangleOutput>, CliError> {
    let mut prepared = options.prepare(generated_tags, generated_paths)?;
    // The baseline is read first: a bad gate flag or file is an input error before any scoring.
    let gate_baseline = options.gates.load()?;
    if let Some(stored) = &gate_baseline {
        // The groups the baseline holds are compared with the same groupings.
        for name in &stored.group_by {
            let by: GroupBy = name
                .parse()
                .map_err(|m: String| CliError::new(ErrorKind::BadInput, m))?;
            if !prepared.config.group_by.contains(&by) {
                prepared.config.group_by.push(by);
            }
        }
    }
    let cost_context = options.cost.context()?;
    // Several usage exports are one table: their rows are added together. A consumer export
    // (`kumosql/usage/v1`) counts as the readers' views and queries.
    let loaded_usage: Option<UsageTable> = baseline::merged_usage(usage)?;
    let config = &prepared.config;

    let anchors = git_input::Anchors::new(
        repo,
        &std::iter::once(project_dir)
            .chain(compare_dir)
            .collect::<Vec<_>>(),
    );
    let base_side = git_input::load_side(project_dir, &anchors, schema, compiled)?;
    let pipeline = base_side.pipeline;
    let mut report = score_pipeline(&pipeline, config, loaded_usage.as_ref());
    let gates = match &gate_baseline {
        Some(stored) => kumosql_analysis::baseline::evaluate(
            stored,
            &kumosql_analysis::baseline::Baseline::from_report(&prepared.gate_view(&report)),
            &options.gates.gates,
        ),
        None => Vec::new(),
    };
    let model_costs = cost_context.as_ref().map(|c| c.model_costs(&pipeline));
    let mut compare_model_costs = None;
    let unread = read_gaps(&pipeline);
    let resolution = pipeline.input_resolution();
    let cycles = {
        let found = pipeline.cycle_report();
        (!found.is_empty()).then_some(UntangleCycles {
            true_cycles: found.cycles,
            benign: found.benign,
            capped: found.capped,
            limits: found.limits,
        })
    };

    let (compare_report, diff, compare_unread, compare_resolution, compare_snapshot) =
        match compare_dir {
            Some(head_dir) => {
                let head_side = git_input::load_side(head_dir, &anchors, schema, compare_compiled)?;
                let head_source = head_side.source;
                let head_pipeline = head_side.pipeline;
                compare_model_costs = cost_context.as_ref().map(|c| c.model_costs(&head_pipeline));
                let mut head_report = score_pipeline(&head_pipeline, config, loaded_usage.as_ref());
                // The diff reads the full reports; only the listed findings are cut.
                let delta = diff_untangle(&report, &head_report);
                prepared.apply(&mut head_report);
                let head_unread = read_gaps(&head_pipeline);
                let head_resolution = head_pipeline.input_resolution();
                (
                    Some(head_report),
                    Some(delta),
                    head_unread,
                    Some(head_resolution),
                    Some(head_source),
                )
            }
            None => (None, None, Vec::new(), None, None),
        };
    prepared.apply(&mut report);

    Ok(Envelope::new(
        Command::Untangle,
        UntangleOutput {
            report,
            compare_report,
            diff,
            unread,
            compare_unread,
            cycles,
            resolution,
            compare_resolution,
            snapshot: base_side.source,
            compare_snapshot,
            gates,
            model_costs,
            compare_model_costs,
        },
    ))
}

/// `kumosql serve <run-file> --target <TABLE>`: can the file's `run:` statements serve the
/// target table.
///
/// Imports are read relative to the run file's folder (and never above it). With `project`, the
/// target is a model of that Dataform project; with `schema`, column types come from it.
/// `equivalence` tries a static proof, `synthetic` a comparison over seeded synthetic data; both
/// run locally.
pub fn serve(
    run_file: &Path,
    target: &str,
    project: Option<&Path>,
    equivalence: bool,
    synthetic: bool,
    schema: Option<&Path>,
) -> Result<Envelope<ServeOutput>, CliError> {
    serve_with_schema(
        run_file,
        target,
        project,
        equivalence,
        synthetic,
        load_schema(schema)?.as_ref(),
        None,
    )
}

fn serve_with_schema(
    run_file: &Path,
    target: &str,
    project: Option<&Path>,
    equivalence: bool,
    synthetic: bool,
    schema: Option<&SchemaFile>,
    target_sql: Option<&str>,
) -> Result<Envelope<ServeOutput>, CliError> {
    require_file(run_file, "run file")?;
    if !run_file
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("malloy"))
    {
        return Err(CliError::new(
            ErrorKind::NotReadable,
            format!(
                "the run file {} is not a .malloy file",
                display_name(run_file)
            ),
        ));
    }
    malloy_input::validate_target(target, target_sql)?;
    let pipeline = match project {
        Some(dir) => Some(load_project(dir, schema)?),
        None => None,
    };
    let options = ServingOptions {
        equivalence,
        synthetic,
        ..ServingOptions::default()
    };
    let report = check_serving_path_with_sql(
        run_file,
        target,
        pipeline.as_ref(),
        schema,
        options,
        target_sql,
    )
    .map_err(|_| {
        CliError::new(
            ErrorKind::BadInput,
            format!(
                "the run file {} could not be read as Malloy text",
                display_name(run_file)
            ),
        )
    })?;
    Ok(Envelope::new(
        Command::Serve,
        ServeOutput {
            report,
            unread: pipeline.as_ref().map(read_gaps).unwrap_or_default(),
        },
    ))
}

/// `kumosql containment <profiles> <TABLE.COLUMN_A> <TABLE.COLUMN_B>`: does every value of A
/// appear in B, from saved profiles (a JSON file, or a folder of them).
///
/// `schema` is validated; the answer does not depend on it.
pub fn containment(
    profiles: &Path,
    a: &str,
    b: &str,
    schema: Option<&Path>,
) -> Result<Envelope<ContainmentOutput>, CliError> {
    load_schema(schema)?;
    if !profiles.exists() {
        return Err(CliError::new(
            ErrorKind::NotFound,
            format!(
                "the profiles file {} does not exist",
                display_name(profiles)
            ),
        ));
    }
    // The library's message can quote a value of the file (a type error names the value it
    // found), so it is not passed on.
    let loaded = load_profiles(profiles).map_err(|_| {
        CliError::new(
            ErrorKind::BadInput,
            format!(
                "the profiles at {} cannot be read: expected KumoSQL data profiles (version 1) as one profile, a list, or {{\"profiles\": [...]}}, in a .json file or a folder of them",
                display_name(profiles)
            ),
        )
    })?;
    let result = check_containment_in(&loaded, a, b)
        .map_err(|e| CliError::new(ErrorKind::BadArguments, e.to_string()))?;
    Ok(containment_report(a, b, result))
}

fn containment_report(a: &str, b: &str, result: Containment) -> Envelope<ContainmentOutput> {
    Envelope::new(
        Command::Containment,
        ContainmentOutput {
            a: a.to_string(),
            b: b.to_string(),
            result,
        },
    )
}

/// Where `kumosql to-sqlx` reads its SQL from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqlInput {
    /// A file of SQL (a workbook, a job's script, DDL and DML), read as UTF-8.
    File(PathBuf),
    /// SQL text already in hand (standard input, or a string from a binding).
    Text(String),
}

/// `kumosql to-sqlx <file>` (or standard input): the SQL converted to Dataform SQLX files.
///
/// The files come back in the document (`files[].path` under `definitions/`, `files[].contents`)
/// with `warnings`; nothing is written to disk. A file that cannot be read is an input error; SQL
/// the converter rejects is `bad_input`. The converter's message is not passed on, since it could
/// quote the SQL.
pub fn to_sqlx(input: &SqlInput) -> Result<Envelope<Conversion>, CliError> {
    to_sqlx_in(input, None)
}

/// [`to_sqlx`] for a project: the tables it declares become `${ref(...)}` calls in its style,
/// each model gets the config the project's conventions and documentation (and proved facts)
/// support, with the source of every field, and an existing model that provably returns the
/// query is reported (`project` in the document). Reads the project folder, the convention file
/// and the documentation pages; writes nothing.
pub fn to_sqlx_in(
    input: &SqlInput,
    project: Option<&SqlxProjectInput>,
) -> Result<Envelope<Conversion>, CliError> {
    let read;
    let (text, what) = match input {
        SqlInput::File(path) => {
            require_file(path, "SQL file")?;
            let bytes = kumosql_pipeline::fs_paths::read(path).map_err(|_| {
                CliError::new(
                    ErrorKind::NotReadable,
                    format!("the SQL file {} could not be read", display_name(path)),
                )
            })?;
            read = String::from_utf8(bytes).map_err(|_| {
                CliError::new(
                    ErrorKind::BadInput,
                    format!("the SQL file {} is not UTF-8 text", display_name(path)),
                )
            })?;
            (
                read.as_str(),
                format!("the SQL file {}", display_name(path)),
            )
        }
        SqlInput::Text(text) => (text.as_str(), "the SQL text".to_string()),
    };
    let conversion = match project {
        Some(project) => sqlx_project::convert_in_project(text, &what, project)?,
        None => kumosql_pipeline::to_sqlx::convert(text).map_err(|_| {
            CliError::new(
                ErrorKind::BadInput,
                format!("{what} could not be converted to SQLX"),
            )
        })?,
    };
    Ok(Envelope::new(Command::ToSqlx, conversion))
}

/// `kumosql schema <command>`: the JSON Schema of a command's document.
pub fn json_schema(command: Command) -> &'static str {
    command.json_schema()
}

// ================================================================================ one run

/// One invocation, independent of how its arguments were parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// Analyze explicitly supplied Malloy buffers, without a filesystem import loader.
    MalloyText {
        input: malloy_input::MalloyText,
        operation: malloy_input::Operation,
        schema: Option<PathBuf>,
    },
    /// Serve a file against an explicit query without a Dataform project.
    ServeSql {
        run_file: PathBuf,
        target: String,
        target_sql: String,
        equivalence: bool,
        synthetic: bool,
        schema: Option<PathBuf>,
    },
    Actions {
        project_dir: PathBuf,
        /// A `dataform compile --json` file: the source of truth for SQL, targets, dependencies
        /// and declarations (`.sqlx` paths still come from `project_dir`).
        compiled: Option<PathBuf>,
        schema: Option<PathBuf>,
    },
    Malloy {
        models_dir: PathBuf,
        schema: Option<PathBuf>,
    },
    MalloyResolve {
        models_dir: PathBuf,
        source: String,
        paths: Vec<String>,
        schema: Option<PathBuf>,
    },
    Transforms {
        project_dir: PathBuf,
        table: Option<String>,
        /// A compiled Dataform graph for `project_dir` (see [`Request::Actions`]).
        compiled: Option<PathBuf>,
        schema: Option<PathBuf>,
    },
    Untangle {
        project_dir: PathBuf,
        /// A compiled Dataform graph for `project_dir` (see [`Request::Actions`]).
        compiled: Option<PathBuf>,
        /// The head: a folder or a git revision (see the `git_input` rules in the docs).
        compare_dir: Option<PathBuf>,
        /// A compiled Dataform graph for `compare_dir`.
        compare_compiled: Option<PathBuf>,
        /// The folder inside the repository that revisions are read from (default: the folder
        /// side, else the current folder).
        repo: Option<PathBuf>,
        usage: Vec<PathBuf>,
        generated_tags: Vec<String>,
        generated_paths: Vec<String>,
        /// Grouping, axis weights and noise control.
        options: UntangleOptions,
        schema: Option<PathBuf>,
    },
    Serve {
        run_file: PathBuf,
        target: String,
        project: Option<PathBuf>,
        equivalence: bool,
        synthetic: bool,
        schema: Option<PathBuf>,
    },
    Containment {
        profiles: PathBuf,
        a: String,
        b: String,
        schema: Option<PathBuf>,
    },
    ToSqlx {
        input: SqlInput,
        /// Follow this project (see [`SqlxProjectInput`]); without it the SQL is converted alone.
        project: Option<SqlxProjectInput>,
    },
    ContainmentJson {
        profiles: String,
        a: String,
        b: String,
        schema: Option<PathBuf>,
    },
    ContainmentValues {
        json: String,
        schema: Option<PathBuf>,
    },
    Fix {
        sql: String,
        rules: Vec<String>,
        schema: Option<PathBuf>,
        unique_keys: kumosql_rewrite::UniqueKeys,
    },
    Format {
        sql: String,
    },
    /// `format` on files and folders: a unified diff, or `write` to edit them in place.
    FormatFiles {
        files: FileOptions,
    },
    /// `fix` on files and folders.
    FixFiles {
        files: FileOptions,
        rules: Vec<String>,
        schema: Option<PathBuf>,
        unique_keys: kumosql_rewrite::UniqueKeys,
    },
    /// `rewrite`: verified rules applied one at a time, each against the last proven text.
    Rewrite {
        sql: String,
        rules: Vec<String>,
        /// A table schema file (column names and types for the prover).
        schema: Option<PathBuf>,
        /// Declared table facts: `{table: {unique_keys, not_null, functional_dependencies}}`.
        facts: Option<JsonInput>,
        /// A contract manifest or saved facts report, applied as `prove --contracts` does.
        contracts: Option<PathBuf>,
    },
    Prove {
        left: String,
        right: String,
        same_tie_breaking: bool,
    },
    Check {
        sql: String,
    },
    Lineage {
        sql: String,
    },
    CompiledLineage {
        compiled_graph: PathBuf,
        jobs: Option<PathBuf>,
        schema: Option<PathBuf>,
        /// All of the graph, or the neighborhood of one model, as counts or edge records.
        view: LineageView,
    },
    QueryContainment {
        narrow: String,
        broad: String,
        set: bool,
        same_tie_breaking: bool,
    },
    Assets {
        kind: AssetKind,
        path: PathBuf,
    },
    ChangeReport {
        /// A folder or a git revision.
        base: PathBuf,
        /// A folder or a git revision.
        head: PathBuf,
        /// A compiled Dataform graph for `base` (see [`Request::Actions`]).
        base_compiled: Option<PathBuf>,
        /// A compiled Dataform graph for `head`.
        head_compiled: Option<PathBuf>,
        /// The folder inside the repository that revisions are read from (default: the folder
        /// side, else the current folder).
        repo: Option<PathBuf>,
        schema: Option<PathBuf>,
        /// Usage exports of readers outside the project: each change lists the ones it reaches.
        usage: Vec<PathBuf>,
        /// Statistics, dry-run bytes and rates: each change gets a `cost_estimate`.
        cost: CostOptions,
        /// `--fail-on behavior_change` and the protected outputs it checks.
        gates: ChangeGates,
    },
    McpTools,
    /// Empty the analysis cache folder (`--cache-dir`, or the per-user default).
    CacheClear {
        dir: Option<PathBuf>,
    },
    /// List the commands, schemas, input formats and optional features of this build.
    Capabilities {
        /// Optional Cargo features the host was built with (for example `lsp`).
        features: Vec<String>,
    },
    Assertions {
        project_dir: PathBuf,
        documented_keys: Vec<PathBuf>,
        contracts: Option<PathBuf>,
        schema: Option<PathBuf>,
    },
    /// Derive the columns of undeclared source tables from how the project reads them.
    InferSchema {
        project_dir: PathBuf,
        /// Tables already known: they are not inferred.
        schema: Option<PathBuf>,
    },
    /// Read usage exports (consumers, tables, columns) and print them as one document.
    Usage {
        files: Vec<PathBuf>,
    },
    RepeatedWork {
        project_dir: PathBuf,
        /// A compiled Dataform graph for `project_dir` (see [`Request::Actions`]).
        compiled: Option<PathBuf>,
        min_nodes: usize,
        similarity: FloatArg,
        min_readers: usize,
        schema: Option<PathBuf>,
    },
    McpCall {
        project_dir: PathBuf,
        tool: String,
        arguments: ToolArguments,
        schema: Option<PathBuf>,
    },
    Facts {
        project_dir: PathBuf,
        schema: Option<PathBuf>,
    },
    ProveWithContracts {
        left: String,
        right: String,
        same_tie_breaking: bool,
        contracts: Option<PathBuf>,
        schema: Option<PathBuf>,
        admission: AssumptionPolicy,
        /// Write a replayable proof record here (it holds both queries). Nothing is written when
        /// `None`.
        record: Option<PathBuf>,
        /// `--as-of`: pin every table read of the assumption checks `FOR SYSTEM_TIME AS OF` one
        /// timestamp (`auto`, `@as_of` or a timestamp), as `reconcile-sql` does.
        as_of: Option<String>,
    },
    /// Re-check a proof record offline.
    Replay {
        record: PathBuf,
        /// Current declarations to check the record against instead of the recorded ones.
        contracts: Option<PathBuf>,
        schema: Option<PathBuf>,
    },
    Checks {
        contracts: PathBuf,
        schema: Option<PathBuf>,
    },
    /// Generate the typed business checks of a v1 request file.
    BusinessChecks {
        request: PathBuf,
    },
    /// Generate the typed business checks of a v1 request given as JSON text.
    BusinessChecksJson {
        json: String,
    },
    /// Plan shared intermediate cubes for a v1 cube-plan request file.
    CubePlan {
        request: PathBuf,
        contracts: Option<PathBuf>,
        policy: Option<ContractPolicy>,
        /// Statistics, dry-run bytes and rates: table rows and key counts fill undeclared
        /// `tables`, and the plan gets a `cost_estimate`.
        cost: CostOptions,
        /// Models of a project to start from as existing cubes; the plan gets a `delta`.
        existing: ExistingCubeOptions,
    },
    /// Plan shared intermediate cubes for a v1 cube-plan request given as JSON text.
    CubePlanJson {
        json: String,
        contracts: Option<PathBuf>,
        policy: Option<ContractPolicy>,
        cost: CostOptions,
        existing: ExistingCubeOptions,
    },
    /// Plan the outputs of a `kumosql/output-spec/v1` file over a Malloy model folder, with an
    /// optional cube-plan request file whose cubes are planned together with them.
    CubePlanOutputs {
        request: Option<PathBuf>,
        outputs: PathBuf,
        model: Option<PathBuf>,
        contracts: Option<PathBuf>,
        policy: Option<ContractPolicy>,
        cost: CostOptions,
        existing: ExistingCubeOptions,
    },
    /// Check semantic information parity between legacy SQL and a replacement SQL or star spec.
    SemanticParity {
        legacy_sql: String,
        replacement_sql: Option<String>,
        columns: Option<Vec<String>>,
        star: Option<PathBuf>,
        workbook: Option<PathBuf>,
        contracts: Option<PathBuf>,
        schema: Option<PathBuf>,
        same_tie_breaking: bool,
        /// Prove an edit by congruence: the changed subtrees plus an identical context.
        congruence: bool,
        /// With `congruence`: state the shared-choice assumption for unchanged unstable clauses.
        shared_choice: bool,
        admission: AssumptionPolicy,
        /// `--as-of`, `--key` and `--float-tolerance` for `reconciliation_sql`.
        reconcile: ReconcileFlags,
        /// `--model`, `--replaces`, `--base`, `--head`: take the two sides from models of a
        /// project instead of from `legacy_sql` and `replacement_sql`.
        models: Option<ModelSelection>,
    },
    /// Offline parity batch A requests.
    ParityCore(ParityCoreRequest),
    /// `change-report`, `untangle` or `project-checks` printed as Markdown or SARIF
    /// (`--format`): the request runs as usual and its document is rendered.
    Rendered(Box<RenderedRequest>),
    TableProfile {
        project_dir: Option<PathBuf>,
        /// A compiled Dataform graph for `project_dir` (see [`Request::Actions`]); not with `sql`.
        compiled: Option<PathBuf>,
        sql: Option<String>,
        assume_grain: Vec<String>,
        role_declared: Vec<String>,
        schema: Option<PathBuf>,
    },
    Duplicates {
        project_dir: PathBuf,
        min_nodes: usize,
        threshold: FloatArg,
        schema: Option<PathBuf>,
    },
    Overlap {
        project_dir: PathBuf,
        /// A compiled Dataform graph for `project_dir` (see [`Request::Actions`]).
        compiled: Option<PathBuf>,
        model: Option<String>,
        sql: Option<String>,
        assume_grain: Vec<String>,
        schema: Option<PathBuf>,
    },
    Rollups {
        project_dir: PathBuf,
        /// A compiled Dataform graph for `project_dir` (see [`Request::Actions`]).
        compiled: Option<PathBuf>,
        model: Option<String>,
        sql: Option<String>,
        mappings: Vec<String>,
        assume_grain: Vec<String>,
        schema: Option<PathBuf>,
    },
    ModelReuse {
        query: String,
        model: String,
        model_name: String,
        identity: bool,
        unique_keys: BTreeMap<String, Vec<Vec<String>>>,
        not_null: BTreeMap<String, Vec<String>>,
        schema: Option<PathBuf>,
    },
    ViewCandidates {
        project_dir: Option<PathBuf>,
        /// A compiled Dataform graph for `project_dir` (see [`Request::Actions`]); not with a
        /// workload.
        compiled: Option<PathBuf>,
        workload: Option<PathBuf>,
        workload_json: Option<String>,
        min_support: usize,
        max_tables: usize,
        budget: Option<usize>,
        schema: Option<PathBuf>,
    },
    ReconcileSql {
        left: String,
        right: String,
        keys: Vec<String>,
        ignore: Vec<String>,
        include_samples: bool,
        sample_limit: usize,
        standalone: bool,
        float_tolerance: FloatArg,
        float_relative: FloatArg,
        tolerance: Option<String>,
        /// `--as-of`: read every base table `FOR SYSTEM_TIME AS OF` one timestamp (`auto`, `@as_of` or a
        /// timestamp).
        as_of: Option<String>,
        /// `--known-differences`: a YAML or JSON file of accepted differences. Rows its entries
        /// account for count as explained; an entry with an expected size gets a check column.
        known_differences: Option<PathBuf>,
        /// `--old-model` and `--new-model`: the names the entries' `models` are matched against
        /// (default: the table names of `left` and `right`).
        old_model: Option<String>,
        new_model: Option<String>,
        schema: Option<PathBuf>,
    },
    FingerprintSql {
        project_dir: Option<PathBuf>,
        before: Option<String>,
        after: Option<String>,
        before_dataset: Option<String>,
        after_dataset: Option<String>,
        columns: Vec<String>,
        label: Option<String>,
        where_clause: Option<String>,
        normalize: BTreeMap<String, String>,
        keys: Vec<String>,
        limit: Option<usize>,
        schema: Option<PathBuf>,
    },
    KeyCheckSql {
        table: String,
        keys: Vec<String>,
        join: Option<String>,
        on: Vec<String>,
        split: Option<String>,
        include_samples: bool,
        top: usize,
        schema: Option<PathBuf>,
    },
    JoinOrder {
        sql: String,
        stats: Option<PathBuf>,
        stats_json: Option<String>,
        model: String,
        greedy: bool,
    },
    Incremental {
        project_dir: Option<PathBuf>,
        /// A compiled Dataform graph for `project_dir` (see [`Request::Actions`]); not with
        /// `sqlx`.
        compiled: Option<PathBuf>,
        sqlx: Option<String>,
        seeds: u64,
        batches: usize,
        seed: u64,
        change_kinds: Vec<String>,
        schema: Option<PathBuf>,
    },
    CiCheck {
        base: PathBuf,
        head: PathBuf,
        fail_on_unproven: bool,
        schema: Option<PathBuf>,
    },
    Consolidate {
        project_dir: PathBuf,
        /// A compiled Dataform graph for `project_dir` (see [`Request::Actions`]).
        compiled: Option<PathBuf>,
        tables: Vec<String>,
        target: String,
        stable_selection: bool,
        /// Allow folding generated files (see [`kumosql_pipeline::generated_files`]).
        include_generated: bool,
        timeout_seconds: Option<FloatArg>,
        schema: Option<PathBuf>,
    },
    SharedModels {
        project_dir: PathBuf,
        /// A compiled Dataform graph for `project_dir` (see [`Request::Actions`]). A patch over a
        /// compiled model is proved on the graph's SQL, never on the raw template text.
        compiled: Option<PathBuf>,
        group_id: Option<String>,
        name: Option<String>,
        kind: Option<String>,
        min_nodes: usize,
        /// A YAML convention file ([`kumosql_pipeline::conventions`]) the new model must follow.
        conventions: Option<PathBuf>,
        schema: Option<PathBuf>,
    },
    Minimize {
        tables: Option<PathBuf>,
        tables_json: Option<String>,
        protect: Vec<String>,
        factor: bool,
        lower_score_only: bool,
        max_seconds: Option<FloatArg>,
        max_steps: Option<usize>,
        timeout_seconds: Option<FloatArg>,
        /// The most bytes of SQL one table may reach (`--max-sql-bytes`); `None` is the default.
        max_sql_bytes: Option<usize>,
        schema: Option<PathBuf>,
    },
    Reduce {
        project_dir: PathBuf,
        /// A compiled Dataform graph for `project_dir`: it supplies the dependencies and
        /// declarations; patches still edit the original `.sqlx` text.
        compiled: Option<PathBuf>,
        keep: Vec<String>,
        keep_assertions: bool,
        strict: bool,
        no_rewrite: bool,
        no_factor: bool,
        new_table_type: String,
        max_seconds: Option<FloatArg>,
        timeout_seconds: Option<FloatArg>,
        /// A deterministic limit on the rewrite search, in units of prover work.
        work_budget: Option<u64>,
        /// A deterministic limit on the rewrite search in prover checks, over the whole search
        /// including a run it resumes.
        max_attempts: Option<u64>,
        /// The most bytes of SQL one table may reach in the rewrite search and the final proof
        /// (`--max-sql-bytes`); `None` is the default.
        max_sql_bytes: Option<usize>,
        /// A state file to continue the search from (when it exists) and to write the state the
        /// search ends in to. The only file the command writes besides a proof cache.
        resume: Option<PathBuf>,
        /// A folder to remember proofs in across runs. Nothing is cached without one.
        proof_cache: Option<PathBuf>,
        /// Allow edits to generated files (see [`kumosql_pipeline::generated_files`]). By default
        /// they are left as written and findings name their spec.
        include_generated: bool,
        /// Usage exports, protected patterns, a saved keep-set, overrides and the preview switch.
        keep_args: ReduceKeepArgs,
        schema: Option<PathBuf>,
    },
    Advisor {
        project_dir: PathBuf,
        /// A compiled Dataform graph for `project_dir` (see [`Request::Actions`]).
        compiled: Option<PathBuf>,
        jobs: Option<PathBuf>,
        sizes: Option<PathBuf>,
        refresh_per_day: Option<FloatArg>,
        days: Option<FloatArg>,
        budget_bytes: Option<FloatArg>,
        limit: Option<usize>,
        schema: Option<PathBuf>,
    },
    MetricDefinition {
        project_dir: PathBuf,
        model: Option<String>,
        column: Option<String>,
        assume_grain: Vec<String>,
        schema: Option<PathBuf>,
    },
    /// `kumosql metric-diff`: how two output columns differ as metrics. `left` and `right` are
    /// `model.column`; `markdown` prints a table instead of the JSON document.
    MetricDiff {
        project_dir: PathBuf,
        /// A compiled Dataform graph for `project_dir` (see [`Request::Actions`]).
        compiled: Option<PathBuf>,
        left: String,
        right: String,
        assume_grain: Vec<String>,
        markdown: bool,
        schema: Option<PathBuf>,
    },
    /// `kumosql metric-candidates`: clusters of metrics that are probably the same metric.
    MetricCandidates {
        project_dir: PathBuf,
        /// A compiled Dataform graph for `project_dir` (see [`Request::Actions`]).
        compiled: Option<PathBuf>,
        /// Model globs, tags and project folders that narrow the models compared.
        select: Vec<String>,
        tags: Vec<String>,
        folders: Vec<String>,
        /// Flags beat the config file's `metrics` section, which beats the defaults.
        candidate_threshold: Option<FloatArg>,
        split_threshold: Option<FloatArg>,
        /// `word=expansion`; a non-empty list replaces the config file's whole list.
        abbreviations: Vec<String>,
        compare_within_model: bool,
        assume_grain: Vec<String>,
        /// Workbook files or folders of workbooks (`.twb`, `.twbx`) whose calculated fields are
        /// compared with the warehouse columns; read from files only.
        assets: Vec<PathBuf>,
        /// The loaded config file, for its `metrics` section.
        config: Option<LoadedConfig>,
        schema: Option<PathBuf>,
    },
    /// `kumosql metric-proof`: whether two output columns hold the same metric, proven under
    /// listed facts or refuted with source rows, with the SQL that sizes the gap (never run).
    /// `left` and `right` are `model.column`; `tolerance` is `abs:V`, `rel:V` or a number;
    /// `snapshot` pins both sides to one timestamp.
    MetricProof {
        project_dir: PathBuf,
        left: String,
        right: String,
        assume_grain: Vec<String>,
        top: Option<usize>,
        tolerance: Option<String>,
        snapshot: Option<String>,
        schema: Option<PathBuf>,
    },
    /// `kumosql metrics consistency`: the ranked consistency report of the metric clusters, with
    /// acknowledgements, the optional prover verdicts and the CI gate against a baseline.
    MetricConsistency {
        project_dir: PathBuf,
        params: parity_analysis::MetricConsistencyParams,
        format: parity_analysis::ConsistencyFormat,
        json_link: Option<String>,
        schema: Option<PathBuf>,
    },
    /// `kumosql metrics acknowledge`: record an intended difference between two output columns
    /// in the crosswalk (writes `crosswalk.json` in the crosswalk folder).
    MetricAcknowledge {
        project_dir: PathBuf,
        params: parity_analysis::MetricAcknowledgeParams,
        schema: Option<PathBuf>,
    },
    /// `kumosql duplicate-drift`: how the definitions of a table defined by more than one file
    /// compare (identical, equivalent or drifted, with a diff). `timeout_seconds` limits each
    /// prover call.
    DuplicateDrift {
        project_dir: PathBuf,
        /// A compiled Dataform graph for `project_dir` (see [`Request::Actions`]).
        compiled: Option<PathBuf>,
        timeout_seconds: Option<FloatArg>,
        schema: Option<PathBuf>,
    },
    /// `kumosql job-lineage-compare`: a staged table of what jobs read (CSV or JSON lines)
    /// against the project's lineage, in both directions. `mapping` holds `field=COLUMN` pairs;
    /// `window_start` (inclusive) and `window_end` (exclusive) bound the rows compared.
    JobLineageCompare {
        project_dir: PathBuf,
        job_lineage: Vec<PathBuf>,
        mapping: Vec<String>,
        window_start: Option<String>,
        window_end: Option<String>,
        examples: Option<usize>,
        schema: Option<PathBuf>,
    },
    /// `kumosql baseline write`: score the project and store the baseline file.
    BaselineWrite {
        scoring: BaselineScoring,
        /// The file to write (default: `kumosql-baseline.json` in the project folder).
        out: Option<PathBuf>,
        /// Replace an existing file.
        force: bool,
        schema: Option<PathBuf>,
    },
    /// `kumosql baseline update`: score the project again and refresh the baseline file.
    BaselineUpdate {
        scoring: BaselineScoring,
        baseline: PathBuf,
        /// Record regressions too (without it a regression refuses the update, exit status 3).
        accept_regressions: bool,
        schema: Option<PathBuf>,
    },
    /// `kumosql verify`: re-prove every kept output of `head` against `base` (each a project folder
    /// or a git revision). Reads only; writes nothing.
    Verify {
        base: PathBuf,
        head: PathBuf,
        args: StackArgs,
        schema: Option<PathBuf>,
    },
    /// `kumosql apply-plan`: apply the steps of a plan to the project in memory and prove the final
    /// state against the original. With `write` (a folder only) the proven final state is written
    /// into the folder; nothing is written otherwise.
    ApplyPlan {
        project: PathBuf,
        plan: PlanInput,
        args: StackArgs,
        max_seconds: Option<FloatArg>,
        write: bool,
        schema: Option<PathBuf>,
    },
    /// `kumosql config`: the resolved settings (the loaded file, if any, and flag overrides).
    Config {
        config: Option<LoadedConfig>,
        overrides: ConfigOverrides,
        explain: bool,
    },
    /// Print a command's JSON Schema.
    Schema {
        command: Command,
    },
}

/// What to print and how to exit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    /// One JSON document, `\n`-terminated (a Markdown table for `metric-diff --format markdown`).
    pub stdout: String,
    /// One line for an error (no trailing newline), else `None`.
    pub stderr: Option<String>,
    pub exit_code: i32,
}

impl Output {
    /// The output for an error: its document on stdout and one line on stderr.
    pub fn error(error: &CliError, pretty: bool) -> Self {
        Output {
            stdout: render(&error.document(), pretty),
            stderr: Some(format!("kumosql: error: {}", error.message)),
            exit_code: error.exit_code(),
        }
    }

    /// A `format` or `fix` document on paths: exit status [`EXIT_CHANGES`] when `--check` found
    /// a file that would change.
    fn files(result: Result<Envelope<FilesOutput>, CliError>, pretty: bool) -> Self {
        match result {
            Ok(doc) => {
                let exit_code = doc.report.exit_code();
                let stderr = (exit_code != EXIT_OK).then(|| {
                    let n = doc
                        .report
                        .files
                        .iter()
                        .filter(|f| f.status == "changed")
                        .count();
                    format!("kumosql: {n} file(s) would change")
                });
                Output {
                    stdout: render(&doc, pretty),
                    stderr,
                    exit_code,
                }
            }
            Err(e) => Output::error(&e, pretty),
        }
    }

    fn document<T: Serialize>(result: Result<Envelope<T>, CliError>, pretty: bool) -> Self {
        match result {
            Ok(doc) => Output {
                stdout: render(&doc, pretty),
                stderr: None,
                exit_code: EXIT_OK,
            },
            Err(e) => Output::error(&e, pretty),
        }
    }
}

/// The stack of the thread a request runs on. The SQL parsers and the lineage walk recurse once
/// per level of expression nesting, so a long `a + b + ...` chain needs far more than a main
/// thread's stack (1 MiB on Windows); a stack overflow aborts the process with no document. Only
/// the pages used are committed.
const RUN_STACK_BYTES: usize = 256 * 1024 * 1024;

/// Run one request. Never panics: a panic inside an analysis becomes an `internal` error
/// document (install a quiet panic hook to keep its message off stderr).
///
/// The request runs on its own thread with a large stack ([`RUN_STACK_BYTES`]), so deeply
/// nested input does not overflow the caller's stack.
pub fn run(request: &Request, pretty: bool) -> Output {
    run_with_schema_text(request, pretty, None)
}

/// Like [`run`], with optional schema text in place of the request's schema path.
/// Supplying both sources is an argument error. Parsing runs inside the analysis guard.
pub fn run_with_schema_text(request: &Request, pretty: bool, text: Option<&str>) -> Output {
    run_with_options(request, pretty, text, &RunOptions::default())
}

/// Like [`run_with_schema_text`], with the settings of `kumosql.yaml` that reach the project
/// scan ([`RunOptions`]).
///
/// A command that loads a project adds a `project` member to its document: the folder the project
/// was found in, relative to the folder given, and the folders skipped with a count. A command that
/// reads several project folders adds `projects`, one entry per folder, instead.
pub fn run_with_options(
    request: &Request,
    pretty: bool,
    text: Option<&str>,
    options: &RunOptions,
) -> Output {
    let guarded = || {
        catch_unwind(AssertUnwindSafe(|| {
            project_scan::begin(options);
            let output = run_inner(request, pretty, text);
            project_scan::attach(output, &project_scan::finish(), pretty)
        }))
    };
    let result = std::thread::scope(|scope| {
        match std::thread::Builder::new()
            .stack_size(RUN_STACK_BYTES)
            .spawn_scoped(scope, guarded)
        {
            Ok(handle) => handle.join().unwrap_or_else(Err),
            // No thread could be started: run on this one.
            Err(_) => guarded(),
        }
    });
    match result {
        Ok(output) => output,
        Err(_) => Output::error(
            &CliError::internal("the analysis stopped unexpectedly (a bug in kumosql)"),
            pretty,
        ),
    }
}

fn run_inner(request: &Request, pretty: bool, text: Option<&str>) -> Output {
    if let Request::Rendered(rendered) = request {
        return ci_render::run(rendered, pretty, text, run_inner);
    }
    let path = match request {
        Request::MalloyText { schema, .. }
        | Request::ServeSql { schema, .. }
        | Request::Fix { schema, .. }
        | Request::FixFiles { schema, .. }
        | Request::Actions { schema, .. }
        | Request::Malloy { schema, .. }
        | Request::MalloyResolve { schema, .. }
        | Request::Transforms { schema, .. }
        | Request::Untangle { schema, .. }
        | Request::Serve { schema, .. }
        | Request::Containment { schema, .. }
        | Request::ContainmentJson { schema, .. }
        | Request::ContainmentValues { schema, .. }
        | Request::CompiledLineage { schema, .. }
        | Request::Facts { schema, .. }
        | Request::Assertions { schema, .. }
        | Request::ProveWithContracts { schema, .. }
        | Request::Rewrite { schema, .. }
        | Request::Replay { schema, .. }
        | Request::SemanticParity { schema, .. }
        | Request::Checks { schema, .. }
        | Request::ChangeReport { schema, .. }
        | Request::McpCall { schema, .. }
        | Request::TableProfile { schema, .. }
        | Request::Duplicates { schema, .. }
        | Request::RepeatedWork { schema, .. }
        | Request::InferSchema { schema, .. }
        | Request::Overlap { schema, .. }
        | Request::Rollups { schema, .. }
        | Request::ModelReuse { schema, .. }
        | Request::ViewCandidates { schema, .. }
        | Request::ReconcileSql { schema, .. }
        | Request::FingerprintSql { schema, .. }
        | Request::KeyCheckSql { schema, .. }
        | Request::Incremental { schema, .. }
        | Request::CiCheck { schema, .. }
        | Request::Consolidate { schema, .. }
        | Request::SharedModels { schema, .. }
        | Request::Minimize { schema, .. }
        | Request::Reduce { schema, .. }
        | Request::Advisor { schema, .. }
        | Request::MetricDefinition { schema, .. }
        | Request::MetricDiff { schema, .. }
        | Request::MetricCandidates { schema, .. }
        | Request::MetricProof { schema, .. }
        | Request::MetricConsistency { schema, .. }
        | Request::MetricAcknowledge { schema, .. }
        | Request::DuplicateDrift { schema, .. }
        | Request::BaselineWrite { schema, .. }
        | Request::BaselineUpdate { schema, .. }
        | Request::Verify { schema, .. }
        | Request::ApplyPlan { schema, .. }
        | Request::JobLineageCompare { schema, .. } => schema.as_deref(),
        // handled above: the inner request runs through this function
        Request::Rendered(_) => {
            return Output::error(&CliError::internal("unrendered request"), pretty)
        }
        Request::ParityCore(inner) => {
            let (schema, accepts) = inner.schema_path();
            if !accepts && text.is_some() {
                return Output::error(
                    &CliError::new(
                        ErrorKind::BadArguments,
                        "this command takes no input schema",
                    ),
                    pretty,
                );
            }
            schema
        }
        Request::Schema { .. } if text.is_some() => {
            return Output::error(
                &CliError::new(
                    ErrorKind::BadArguments,
                    "schema output takes no input schema",
                ),
                pretty,
            );
        }
        Request::Format { .. }
        | Request::FormatFiles { .. }
        | Request::Prove { .. }
        | Request::Check { .. }
        | Request::Lineage { .. }
        | Request::QueryContainment { .. }
        | Request::Assets { .. }
        | Request::BusinessChecks { .. }
        | Request::BusinessChecksJson { .. }
        | Request::CubePlan { .. }
        | Request::CubePlanJson { .. }
        | Request::CubePlanOutputs { .. }
        | Request::JoinOrder { .. }
        | Request::Capabilities { .. }
        | Request::CacheClear { .. }
        | Request::Usage { .. }
        | Request::McpTools
        | Request::Config { .. }
        | Request::ToSqlx { .. }
            if text.is_some() =>
        {
            return Output::error(
                &CliError::new(
                    ErrorKind::BadArguments,
                    "this command takes no input schema",
                ),
                pretty,
            );
        }
        Request::Format { .. }
        | Request::FormatFiles { .. }
        | Request::Prove { .. }
        | Request::Check { .. }
        | Request::Lineage { .. }
        | Request::QueryContainment { .. }
        | Request::Assets { .. }
        | Request::BusinessChecks { .. }
        | Request::BusinessChecksJson { .. }
        | Request::CubePlan { .. }
        | Request::CubePlanJson { .. }
        | Request::CubePlanOutputs { .. }
        | Request::JoinOrder { .. }
        | Request::Capabilities { .. }
        | Request::CacheClear { .. }
        | Request::Usage { .. }
        | Request::McpTools
        | Request::Config { .. }
        | Request::ToSqlx { .. }
        | Request::Schema { .. } => None,
    };
    let loaded = match load_schema_input(path, text) {
        Ok(schema) => schema,
        Err(error) if matches!(request, Request::CompiledLineage { .. }) => {
            return Output::error(&lineage::redact_schema_error(error), pretty);
        }
        Err(error) => return Output::error(&error, pretty),
    };
    let schema = loaded.as_ref();
    match request {
        Request::MalloyText {
            input, operation, ..
        } => input.run(operation, schema, pretty),
        Request::ServeSql {
            run_file,
            target,
            target_sql,
            equivalence,
            synthetic,
            ..
        } => Output::document(
            serve_with_schema(
                run_file,
                target,
                None,
                *equivalence,
                *synthetic,
                schema,
                Some(target_sql),
            ),
            pretty,
        ),
        Request::Actions {
            project_dir,
            compiled,
            ..
        } => Output::document(
            actions_with_schema(project_dir, compiled.as_deref(), schema),
            pretty,
        ),
        Request::Malloy { models_dir, .. } => Output::document(malloy(models_dir, None), pretty),
        Request::MalloyResolve {
            models_dir,
            source,
            paths,
            ..
        } => Output::document(
            malloy_resolve_with_schema(models_dir, source, paths, schema),
            pretty,
        ),
        Request::Transforms {
            project_dir,
            table,
            compiled,
            ..
        } => Output::document(
            transforms_with_schema(project_dir, table.as_deref(), compiled.as_deref(), schema),
            pretty,
        ),
        Request::Untangle {
            project_dir,
            compiled,
            compare_dir,
            compare_compiled,
            repo,
            usage,
            generated_tags,
            generated_paths,
            options,
            ..
        } => match untangle_with_schema(
            project_dir,
            compiled.as_deref(),
            compare_dir.as_deref(),
            compare_compiled.as_deref(),
            repo.as_deref(),
            &usage.iter().map(PathBuf::as_path).collect::<Vec<_>>(),
            generated_tags,
            generated_paths,
            options,
            schema,
        ) {
            Ok(document) => {
                let failed = gates::failures(&document.report.gates);
                gates::trip(Output::document(Ok(document), pretty), &failed)
            }
            Err(e) => Output::error(&e, pretty),
        },
        Request::Serve {
            run_file,
            target,
            project,
            equivalence,
            synthetic,
            ..
        } => Output::document(
            serve_with_schema(
                run_file,
                target,
                project.as_deref(),
                *equivalence,
                *synthetic,
                schema,
                None,
            ),
            pretty,
        ),
        Request::ToSqlx { input, project } => {
            Output::document(to_sqlx_in(input, project.as_ref()), pretty)
        }
        Request::Containment { profiles, a, b, .. } => {
            Output::document(containment(profiles, a, b, None), pretty)
        }
        Request::ContainmentJson { profiles, a, b, .. } => {
            Output::document(containment_json(profiles, a, b, None), pretty)
        }
        Request::ContainmentValues { json, .. } => {
            Output::document(containment_values(json, None), pretty)
        }
        Request::Fix {
            sql,
            rules,
            unique_keys,
            ..
        } => Output::document(fix_sql(sql, rules, schema, unique_keys), pretty),
        Request::Format { sql } => Output::document(format_sql(sql), pretty),
        Request::FormatFiles { files } => Output::files(format_files(files), pretty),
        Request::FixFiles {
            files,
            rules,
            unique_keys,
            ..
        } => Output::files(fix_files(files, rules, schema, unique_keys), pretty),
        Request::Rewrite {
            sql,
            rules,
            facts,
            contracts,
            ..
        } => Output::document(
            sql::rewrite_with_inputs(sql, rules, schema, facts.as_ref(), contracts.as_deref()),
            pretty,
        ),
        Request::Prove {
            left,
            right,
            same_tie_breaking,
        } => Output::document(prove(left, right, *same_tie_breaking), pretty),
        Request::Check { sql } => Output::document(check(sql), pretty),
        Request::Lineage { sql } => Output::document(lineage(sql), pretty),
        Request::CompiledLineage {
            compiled_graph,
            jobs,
            view,
            ..
        } => {
            let result = lineage::compiled_lineage_with_schema(
                compiled_graph,
                jobs.as_deref(),
                schema,
                view,
            );
            match (result, view.format) {
                (Ok(doc), RecordFormat::Ndjson) => Output {
                    stdout: lineage::lineage_records(&doc.report),
                    stderr: None,
                    exit_code: EXIT_OK,
                },
                (result, _) => Output::document(result, pretty),
            }
        }
        Request::QueryContainment {
            narrow,
            broad,
            set,
            same_tie_breaking,
        } => Output::document(
            query_containment(narrow, broad, *set, *same_tie_breaking),
            pretty,
        ),
        Request::Assets { kind, path } => Output::document(scan_assets(*kind, path), pretty),
        Request::ChangeReport {
            base,
            head,
            base_compiled,
            head_compiled,
            repo,
            usage,
            cost,
            gates,
            ..
        } => match local::change_report_with_schema(
            base,
            head,
            base_compiled.as_deref(),
            head_compiled.as_deref(),
            repo.as_deref(),
            schema,
            usage,
            cost,
            gates,
        ) {
            Ok(document) => {
                let failed = gates::failures(&document.report.gates);
                gates::trip(Output::document(Ok(document), pretty), &failed)
            }
            Err(e) => Output::error(&e, pretty),
        },
        Request::McpTools => Output::document(Ok(mcp_tools()), pretty),
        Request::CacheClear { dir } => Output::document(cache_clear(dir.as_deref()), pretty),
        Request::Capabilities { features } => {
            let features: Vec<&str> = features.iter().map(String::as_str).collect();
            Output::document(Ok(capabilities(&features)), pretty)
        }
        Request::McpCall {
            project_dir,
            tool,
            arguments,
            ..
        } => Output::document(
            local::mcp_call_with_schema(project_dir, tool, arguments, schema),
            pretty,
        ),
        Request::Facts { project_dir, .. } => {
            Output::document(proofs::facts_with_schema(project_dir, schema), pretty)
        }
        Request::Assertions {
            project_dir,
            documented_keys,
            contracts,
            ..
        } => Output::document(
            assertions::assertions_with_schema(
                project_dir,
                documented_keys,
                contracts.as_deref(),
                schema,
            ),
            pretty,
        ),
        Request::ProveWithContracts {
            left,
            right,
            same_tie_breaking,
            contracts,
            record,
            admission,
            as_of,
            ..
        } => Output::document(
            proofs::prove_recording_with_schema(
                left,
                right,
                *same_tie_breaking,
                contracts.as_deref(),
                schema,
                record.as_deref(),
                admission,
                as_of.as_deref(),
            ),
            pretty,
        ),
        Request::Replay {
            record, contracts, ..
        } => Output::document(
            proofs::replay_with_schema(record, contracts.as_deref(), schema),
            pretty,
        ),
        // The schema was loaded and checked above; the checks do not depend on it.
        Request::Checks { contracts, .. } => Output::document(checks(contracts, None), pretty),
        Request::BusinessChecks { request } => Output::document(business_checks(request), pretty),
        Request::BusinessChecksJson { json } => {
            Output::document(business_checks_json(json), pretty)
        }
        Request::CubePlan {
            request,
            contracts,
            policy,
            cost,
            existing,
        } => Output::document(
            cube_plan_with_options(request, contracts.as_deref(), *policy, cost, existing),
            pretty,
        ),
        Request::CubePlanJson {
            json,
            contracts,
            policy,
            cost,
            existing,
        } => Output::document(
            cube_plan_json_with_options(json, contracts.as_deref(), *policy, cost, existing),
            pretty,
        ),
        Request::CubePlanOutputs {
            request,
            outputs,
            model,
            contracts,
            policy,
            cost,
            existing,
        } => Output::document(
            cube_plan_outputs_with_options(
                request.as_deref(),
                outputs,
                model.as_deref(),
                contracts.as_deref(),
                *policy,
                cost,
                existing,
            ),
            pretty,
        ),
        Request::SemanticParity {
            legacy_sql,
            replacement_sql,
            columns,
            star,
            workbook,
            contracts,
            same_tie_breaking,
            congruence,
            shared_choice,
            admission,
            reconcile,
            models,
            ..
        } => Output::document(
            semantic_parity::semantic_parity_with_schema(
                legacy_sql,
                replacement_sql.as_deref(),
                columns.as_deref(),
                star.as_deref(),
                workbook.as_deref(),
                contracts.as_deref(),
                schema,
                *same_tie_breaking,
                *congruence,
                *shared_choice,
                admission,
                reconcile,
                models.as_ref(),
            ),
            pretty,
        ),
        Request::ParityCore(inner) => inner.run(schema, pretty),
        Request::Rendered(_) => Output::error(&CliError::internal("unrendered request"), pretty),
        Request::TableProfile {
            project_dir,
            compiled,
            sql,
            assume_grain,
            role_declared,
            ..
        } => Output::document(
            parity_analysis::table_profile_with_schema(
                project_dir.as_deref(),
                compiled.as_deref(),
                sql.as_deref(),
                assume_grain,
                role_declared,
                schema,
            ),
            pretty,
        ),
        Request::Duplicates {
            project_dir,
            min_nodes,
            threshold,
            ..
        } => Output::document(
            parity_analysis::duplicates_with_schema(project_dir, *min_nodes, *threshold, schema),
            pretty,
        ),
        Request::InferSchema { project_dir, .. } => Output::document(
            infer_schema::infer_schema_with_schema(project_dir, schema),
            pretty,
        ),
        Request::Usage { files } => Output::document(usage_input::usage(files), pretty),
        Request::RepeatedWork {
            project_dir,
            compiled,
            min_nodes,
            similarity,
            min_readers,
            ..
        } => Output::document(
            repeated_work::repeated_work_with_schema(
                project_dir,
                compiled.as_deref(),
                *min_nodes,
                *similarity,
                *min_readers,
                schema,
            ),
            pretty,
        ),
        Request::Overlap {
            project_dir,
            compiled,
            model,
            sql,
            assume_grain,
            ..
        } => Output::document(
            parity_analysis::overlap_with_schema(
                project_dir,
                compiled.as_deref(),
                model.as_deref(),
                sql.as_deref(),
                assume_grain,
                schema,
            ),
            pretty,
        ),
        Request::Rollups {
            project_dir,
            compiled,
            model,
            sql,
            mappings,
            assume_grain,
            ..
        } => Output::document(
            parity_analysis::rollups_with_schema(
                project_dir,
                compiled.as_deref(),
                model.as_deref(),
                sql.as_deref(),
                mappings,
                assume_grain,
                schema,
            ),
            pretty,
        ),
        Request::ModelReuse {
            query,
            model,
            model_name,
            identity,
            unique_keys,
            not_null,
            ..
        } => Output::document(
            parity_analysis::model_reuse_with_schema(
                query,
                model,
                model_name,
                *identity,
                unique_keys,
                not_null,
                schema,
            ),
            pretty,
        ),
        Request::ViewCandidates {
            project_dir,
            compiled,
            workload,
            workload_json,
            min_support,
            max_tables,
            budget,
            ..
        } => Output::document(
            parity_analysis::view_candidates_with_schema(
                project_dir.as_deref(),
                compiled.as_deref(),
                workload.as_deref(),
                workload_json.as_deref(),
                *min_support,
                *max_tables,
                *budget,
                schema,
            ),
            pretty,
        ),
        Request::ReconcileSql {
            left,
            right,
            keys,
            ignore,
            include_samples,
            sample_limit,
            standalone,
            float_tolerance,
            float_relative,
            tolerance,
            as_of,
            known_differences,
            old_model,
            new_model,
            ..
        } => Output::document(
            known_differences
                .as_deref()
                .map(|path| {
                    semantic_parity::load_known(path, old_model.as_deref(), new_model.as_deref())
                })
                .transpose()
                .and_then(|known| {
                    parity_analysis::reconcile_sql_with_schema(
                        left,
                        right,
                        keys,
                        ignore,
                        *include_samples,
                        *sample_limit,
                        *standalone,
                        *float_tolerance,
                        *float_relative,
                        tolerance.as_deref(),
                        as_of.as_deref(),
                        known,
                        schema,
                    )
                }),
            pretty,
        ),
        Request::FingerprintSql {
            project_dir,
            before,
            after,
            before_dataset,
            after_dataset,
            columns,
            label,
            where_clause,
            normalize,
            keys,
            limit,
            ..
        } => Output::document(
            parity_analysis::fingerprint_sql_with_schema(
                project_dir.as_deref(),
                before.as_deref(),
                after.as_deref(),
                before_dataset.as_deref(),
                after_dataset.as_deref(),
                columns,
                label.as_deref(),
                where_clause.as_deref(),
                normalize,
                keys,
                *limit,
                schema,
            ),
            pretty,
        ),
        Request::KeyCheckSql {
            table,
            keys,
            join,
            on,
            split,
            include_samples,
            top,
            ..
        } => Output::document(
            parity_analysis::key_check_sql_with_schema(
                table,
                keys,
                join.as_deref(),
                on,
                split.as_deref(),
                *include_samples,
                *top,
                schema,
            ),
            pretty,
        ),
        Request::JoinOrder {
            sql,
            stats,
            stats_json,
            model,
            greedy,
        } => Output::document(
            parity_analysis::join_order(
                sql,
                stats.as_deref(),
                stats_json.as_deref(),
                model,
                *greedy,
            ),
            pretty,
        ),
        Request::Incremental {
            project_dir,
            compiled,
            sqlx,
            seeds,
            batches,
            seed,
            change_kinds,
            ..
        } => Output::document(
            parity_analysis::incremental_with_schema(
                project_dir.as_deref(),
                compiled.as_deref(),
                sqlx.as_deref(),
                *seeds,
                *batches,
                *seed,
                change_kinds,
                schema,
            ),
            pretty,
        ),
        Request::CiCheck {
            base,
            head,
            fail_on_unproven,
            ..
        } => Output::document(
            parity_analysis::ci_check_with_schema(base, head, *fail_on_unproven, schema),
            pretty,
        ),
        Request::Consolidate {
            project_dir,
            compiled,
            tables,
            target,
            stable_selection,
            timeout_seconds,
            include_generated,
            ..
        } => Output::document(
            parity_analysis::consolidate_with_schema(
                project_dir,
                compiled.as_deref(),
                tables,
                target,
                *stable_selection,
                *include_generated,
                *timeout_seconds,
                schema,
            ),
            pretty,
        ),
        Request::SharedModels {
            project_dir,
            compiled,
            group_id,
            name,
            kind,
            min_nodes,
            conventions,
            ..
        } => Output::document(
            parity_analysis::shared_models_with_schema(
                project_dir,
                compiled.as_deref(),
                group_id.as_deref(),
                name.as_deref(),
                kind.as_deref(),
                *min_nodes,
                conventions.as_deref(),
                schema,
            ),
            pretty,
        ),
        Request::Minimize {
            tables,
            tables_json,
            protect,
            factor,
            lower_score_only,
            max_seconds,
            max_steps,
            timeout_seconds,
            max_sql_bytes,
            ..
        } => Output::document(
            parity_analysis::minimize_with_schema(
                tables.as_deref(),
                tables_json.as_deref(),
                protect,
                *factor,
                *lower_score_only,
                *max_seconds,
                *max_steps,
                *timeout_seconds,
                *max_sql_bytes,
                schema,
            ),
            pretty,
        ),
        Request::Reduce {
            project_dir,
            compiled,
            keep,
            keep_assertions,
            strict,
            no_rewrite,
            no_factor,
            new_table_type,
            max_seconds,
            timeout_seconds,
            work_budget,
            max_attempts,
            max_sql_bytes,
            resume,
            proof_cache,
            include_generated,
            keep_args,
            ..
        } => Output::document(
            parity_analysis::reduce_with_schema(
                project_dir,
                compiled.as_deref(),
                keep,
                *keep_assertions,
                *strict,
                *no_rewrite,
                *no_factor,
                new_table_type,
                *max_seconds,
                *timeout_seconds,
                &parity_analysis::ReduceLimits {
                    work_budget: *work_budget,
                    max_attempts: *max_attempts,
                    max_sql_bytes: *max_sql_bytes,
                    resume: resume.clone(),
                    proof_cache: proof_cache.clone(),
                    include_generated: *include_generated,
                    keep_args: keep_args.clone(),
                },
                schema,
            ),
            pretty,
        ),
        Request::Advisor {
            project_dir,
            compiled,
            jobs,
            sizes,
            refresh_per_day,
            days,
            budget_bytes,
            limit,
            ..
        } => Output::document(
            parity_analysis::advisor_with_schema(
                project_dir,
                compiled.as_deref(),
                jobs.as_deref(),
                sizes.as_deref(),
                *refresh_per_day,
                *days,
                *budget_bytes,
                *limit,
                schema,
            ),
            pretty,
        ),
        Request::MetricDefinition {
            project_dir,
            model,
            column,
            assume_grain,
            ..
        } => Output::document(
            parity_analysis::metric_definition_with_schema(
                project_dir,
                model.as_deref(),
                column.as_deref(),
                assume_grain,
                schema,
            ),
            pretty,
        ),
        Request::MetricDiff {
            project_dir,
            compiled,
            left,
            right,
            assume_grain,
            markdown,
            ..
        } => {
            let result = parity_analysis::metric_diff_with_schema(
                project_dir,
                compiled.as_deref(),
                left,
                right,
                assume_grain,
                schema,
            );
            match result {
                Ok(doc) if *markdown => Output {
                    stdout: kumosql_analysis::metrics::render_markdown(&doc.report.diff),
                    stderr: None,
                    exit_code: EXIT_OK,
                },
                other => Output::document(other, pretty),
            }
        }
        Request::MetricCandidates {
            project_dir,
            compiled,
            select,
            tags,
            folders,
            candidate_threshold,
            split_threshold,
            abbreviations,
            compare_within_model,
            assume_grain,
            assets,
            config,
            ..
        } => Output::document(
            parity_analysis::metric_candidates_with_schema(
                project_dir,
                compiled.as_deref(),
                &parity_analysis::MetricCandidateParams {
                    select: select.clone(),
                    tags: tags.clone(),
                    folders: folders.clone(),
                    candidate_threshold: candidate_threshold.map(FloatArg::get),
                    split_threshold: split_threshold.map(FloatArg::get),
                    abbreviations: abbreviations.clone(),
                    compare_within_model: *compare_within_model,
                    assume_grain: assume_grain.clone(),
                    assets: assets.clone(),
                    config: config.as_ref().map(|c| c.settings.metrics.clone()),
                },
                schema,
            ),
            pretty,
        ),
        Request::MetricProof {
            project_dir,
            left,
            right,
            assume_grain,
            top,
            tolerance,
            snapshot,
            ..
        } => Output::document(
            parity_analysis::metric_proof_with_schema(
                project_dir,
                left,
                right,
                assume_grain,
                *top,
                tolerance.as_deref(),
                snapshot.as_deref(),
                schema,
            ),
            pretty,
        ),
        Request::MetricConsistency {
            project_dir,
            params,
            format,
            json_link,
            ..
        } => {
            if let Some(link) = json_link {
                if let Err(e) = parity_analysis::check_json_link(link) {
                    return Output::error(&e, pretty);
                }
            }
            match parity_analysis::metric_consistency_with_schema(project_dir, params, schema) {
                Ok(document) => parity_analysis::consistency_output(
                    &document,
                    *format,
                    json_link.as_deref(),
                    pretty,
                ),
                Err(e) => Output::error(&e, pretty),
            }
        }
        Request::MetricAcknowledge {
            project_dir,
            params,
            ..
        } => Output::document(
            parity_analysis::metric_acknowledge_with_schema(project_dir, params, schema),
            pretty,
        ),
        Request::DuplicateDrift {
            project_dir,
            compiled,
            timeout_seconds,
            ..
        } => Output::document(
            parity_analysis::duplicate_drift_with_schema(
                project_dir,
                compiled.as_deref(),
                *timeout_seconds,
                schema,
            ),
            pretty,
        ),
        Request::JobLineageCompare {
            project_dir,
            job_lineage,
            mapping,
            window_start,
            window_end,
            examples,
            ..
        } => Output::document(
            parity_analysis::job_lineage_compare_with_schema(
                project_dir,
                job_lineage,
                mapping,
                window_start.as_deref(),
                window_end.as_deref(),
                *examples,
                schema,
            ),
            pretty,
        ),
        Request::BaselineWrite {
            scoring,
            out,
            force,
            ..
        } => Output::document(
            baseline::baseline_write_with_schema(scoring, out.as_deref(), *force, schema),
            pretty,
        ),
        Request::BaselineUpdate {
            scoring,
            baseline,
            accept_regressions,
            ..
        } => match baseline::baseline_update_with_schema(
            scoring,
            baseline,
            *accept_regressions,
            schema,
        ) {
            Ok(document) => {
                let refused = document.report.refused.clone();
                let output = Output::document(Ok(document), pretty);
                match refused {
                    Some(why) => gates::trip(output, &[("baseline-update".to_string(), why)]),
                    None => output,
                }
            }
            Err(e) => Output::error(&e, pretty),
        },
        Request::Verify {
            base, head, args, ..
        } => Output::document(stack::verify_with_schema(base, head, args, schema), pretty),
        Request::ApplyPlan {
            project,
            plan,
            args,
            max_seconds,
            write,
            ..
        } => Output::document(
            stack::apply_plan_with_schema(project, plan, args, *max_seconds, *write, schema),
            pretty,
        ),
        Request::Config {
            config,
            overrides,
            explain,
        } => Output::document(config_report(config.as_ref(), overrides, *explain), pretty),
        Request::Schema { command } => {
            let mut text = json_schema(*command).replace("\r\n", "\n");
            if !text.ends_with('\n') {
                text.push('\n');
            }
            Output {
                stdout: text,
                stderr: None,
                exit_code: EXIT_OK,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_schema_uses_the_file_size_limit() {
        assert!(check_schema_size(kumosql_pipeline::schema_file::MAX_BYTES).is_ok());
        assert_eq!(
            check_schema_size(kumosql_pipeline::schema_file::MAX_BYTES + 1)
                .unwrap_err()
                .kind,
            ErrorKind::BadSchemaFile,
        );
    }

    #[test]
    fn envelope_keys_come_first() {
        let doc = Envelope::new(
            Command::Containment,
            ContainmentOutput {
                a: "t.a".into(),
                b: "t.b".into(),
                result: Containment {
                    status: kumosql_analysis::value_containment::ContainmentStatus::Unknown,
                    reason: "r".into(),
                    missing_examples: Vec::new(),
                    nulls_in_a: 0,
                    comparison: "none".into(),
                    a_values: None,
                    b_values: None,
                },
            },
        );
        let text = render(&doc, false);
        assert!(text.starts_with(&format!(
            "{{\"schema\":\"kumosql/containment/v1\",\"kumosql_version\":\"{VERSION}\",\"a\":"
        )));
        assert!(text.ends_with("}\n") && !text.trim_end().contains('\n'));
    }

    #[test]
    fn every_schema_parses_and_names_its_id() {
        for command in Command::ALL {
            let schema: serde_json::Value = serde_json::from_str(command.json_schema()).unwrap();
            assert_eq!(
                schema["properties"]["schema"]["const"],
                command.schema_id(),
                "{}",
                command.name()
            );
            assert_eq!(Command::from_name(command.name()), Some(command));
        }
    }

    #[test]
    fn errors_are_one_line() {
        let e = CliError::new(ErrorKind::BadArguments, "a\nb  c");
        assert_eq!(e.message, "a b c");
        assert_eq!(e.exit_code(), EXIT_INPUT);
        assert_eq!(CliError::internal("x").exit_code(), EXIT_INTERNAL);
    }
}

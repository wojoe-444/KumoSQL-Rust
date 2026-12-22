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

mod input;
mod proofs;
pub use kumosql_pipeline::analysis_cache::{self, AnalysisCache, AnalysisCacheStats};
pub use kumosql_pipeline::fs_paths;
pub use kumosql_prover::{AssumptionPolicy, CategorySet};
pub use proofs::{
    checks, checks_with, facts, prove_assuming_assertions, prove_recording, prove_with_contracts,
    prove_with_policy, replay, Check, CheckNaming, ChecksOutput, FactsOutput, Generated,
    ProofDetails, ProveTerms, ReplayOutput, ReplayReason, ReplayVerdict, SkippedJoin,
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

/// `--admit` for the commands that edit or re-prove SQL (`rewrite`, `minimize`, `reduce`, `verify`,
/// `apply-plan`, `shared-models`): the assumption categories a kept step or output may rest on. `universal`
/// accepts the successful-results scope (`AdmissionPolicy::accept_error_scope`), `data` the
/// declared facts of the schema (`AdmissionPolicy::authorized_facts`) and `execution` the
/// execution assumptions, among them `stable_query` (stable-per-query calls such as
/// `CURRENT_DATE()` evaluated once for both sides). `user` is refused: an edit never rests on a
/// text the prover does not recognize. No category is the default.
pub fn project_edit_admission(admit: Option<&str>) -> Result<CategorySet, CliError> {
    let set = admission_policy(admit, None)?.admit;
    if set.user {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "--admit for commands that edit SQL accepts universal, execution and data, not user",
        ));
    }
    Ok(set)
}

/// The [`kumosql_prover::admission::AdmissionPolicy`] and execution admission of a
/// [`project_edit_admission`] set.
pub(crate) fn edit_policy(
    admit: CategorySet,
) -> (kumosql_prover::admission::AdmissionPolicy, bool) {
    let CategorySet {
        universal,
        execution,
        data,
        user: _, // refused by `project_edit_admission`
    } = admit;
    (
        kumosql_prover::admission::AdmissionPolicy {
            authorized_facts: data,
            accept_error_scope: universal,
            authorized_column_types: data,
        },
        execution,
    )
}

use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};

pub mod malloy_input;
/// What a panic prints: see [`kumosql_core::panic_report`] (`KUMOSQL_DEBUG_PANIC`).
pub use kumosql_core::panic_report;
pub use malloy_input::ServeLimits;

use kumosql_analysis::malloy_serving::{check_serving_path_with_grain, ServingReport};
use kumosql_analysis::untangle::{
    diff_untangle, score_pipeline, UntangleDiff, UntangleReport, UsageTable,
};
use kumosql_analysis::value_containment::{check_containment_in, load_profiles, Containment};
use kumosql_pipeline::actions::{action_records, read_gaps, ActionUnknown, ActionsReport};
use kumosql_pipeline::malloy_model::{
    read_malloy_dir_ignoring, resolve_fields, FieldResolution, MalloyModel, MalloyUnknown,
};
use kumosql_pipeline::to_sqlx::Conversion;
use kumosql_pipeline::transforms::{transform_summary, TableTransforms, UnknownTable};
use kumosql_pipeline::{InputResolution, SchemaFile};
use serde::Serialize;

mod business;
pub use business::{
    business_checks, business_checks_json, generate_business_checks, parse_business_checks_request,
    read_business_checks_json, AmountTypes, BusinessCheck, BusinessChecksOutput,
    BusinessChecksRequest, GeneratedAssertion, GeneratedCheck, NamedCheck, BUSINESS_CHECKS_REQUEST,
    BUSINESS_CHECKS_REQUEST_SCHEMA, BUSINESS_CHECK_KINDS, MAX_BUSINESS_CHECKS,
    MAX_BUSINESS_CHECKS_BYTES, MAX_CHECK_ID_CHARS,
};
mod containment_input;
mod cost_options;
pub use cost_options::{CostOptions, PricingArgs};
mod proof_options;
pub use proof_options::CongruenceArgs;
mod cube_plan;
pub use cube_plan::{
    cube_plan, cube_plan_json, cube_plan_json_with_contracts, cube_plan_json_with_options,
    cube_plan_models_with_options, cube_plan_output_specs_with_options, cube_plan_outputs_text,
    cube_plan_outputs_text_with_schema, cube_plan_outputs_with_options, cube_plan_with_contracts,
    cube_plan_with_options, output_spec_files, parse_cube_plan_request, plan_cube_request,
    plan_cube_request_against, plan_cube_request_with_contracts, plan_cube_request_with_cost,
    read_cube_plan_json, ContractPolicy, ExistingCubeOptions, SqlxEmitOptions, CUBE_PLAN_REQUEST,
    CUBE_PLAN_REQUEST_SCHEMA, MAX_CUBE_PLAN_BYTES, OUTPUT_SPEC_SCHEMA,
};
mod config;
pub use config::*;
mod equivalence;
mod eval_reasons;
mod json_place;
pub use equivalence::*;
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
pub(crate) use project_scan::load_project_with;
pub use project_scan::{
    discover_project, discovery_error, find_project, Discovery, IgnoredEntry, IgnoredFolders,
    ProjectLocation, RunOptions,
};
pub use proof_project::ProofProject;
mod column_impact;
mod lineage;
mod records;
pub use containment_input::{
    containment_json, containment_values, read_containment_json, MAX_CONTAINMENT_BYTES,
};
mod sql;
pub use column_impact::{ColumnImpactReport, ColumnImpactSummary, ConsumerCounts, ImpactView};
pub use job_history::{JobHistory, QueriedTable};
pub use lineage::{
    compiled_lineage, compiled_lineage_view, project_lineage, CompiledLineageOutput, GapDetail,
    JobWriter, LineageSummary, LineageTargetInfo, LineageView, LineageWriters, RecordFormat,
};
pub use sql::*;
mod format_files;
pub use format_files::{
    fix_files, format_files, FileOptions, FileReport, FilesOutput, SqlfluffReport, EXIT_CHANGES,
};
mod local;
pub use local::*;
mod local_data;
pub use local_data::*;
mod profile_sql;
pub use profile_sql::*;
mod dataform_files;
pub use dataform_files::*;
mod query_tools;
pub use query_tools::*;
mod type_tools;
pub use type_tools::*;
mod query_cost;
pub use query_cost::*;
mod unused_columns;
pub use unused_columns::*;
mod contract_tools;
pub use contract_tools::*;
mod contract_rows;
pub use contract_rows::*;
mod semantic_tools;
pub use semantic_tools::*;
mod script_lineage;
pub use script_lineage::*;
mod asof_check;
pub use asof_check::*;
mod job_usage;
pub use job_usage::*;
mod workbooks;
pub use workbooks::*;
mod saved_assets;
pub use saved_assets::*;
mod catalog_files;
pub use catalog_files::{
    catalog_check, catalog_export, CatalogCheckOutput, CatalogCounts, CatalogExportOutput,
    CatalogSources, CatalogSourcesRead,
};
/// A change to a Tableau workbook ([`workbook_patch`]).
pub use kumosql_assets::bi_workbook::patch::Patch as WorkbookChange;
mod mcp_serve;
pub use kumosql_mcp::default_profiles_dir;
pub use mcp_serve::{
    mcp_cache_dir, mcp_serve, McpCallInputs, McpContracts, McpPrincipals, McpServeOptions,
};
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
mod job_history;
mod project_reports;
pub use project_reports::*;
mod repeated_work;
mod usage_input;
pub use infer_schema::{infer_schema, InferSchemaOutput};
pub use repeated_work::{repeated_work, MeasuredBasis, RepeatedWorkOutput};
pub use usage_input::{
    load_usage, load_usage_file, load_usage_opt, usage, usage_table, UsageOutput,
};
mod parity_models;
pub use parity_models::ModelSelection;
mod prove_models;
pub use prove_models::{prove_models, ProveModelsArgs, ProveModelsOutput};
mod semantic_parity;
pub use semantic_parity::ReconcileFlags;
pub use semantic_parity::{
    extract_workbook_columns, semantic_parity, semantic_parity_with_policy, MAX_STAR_BYTES,
};
mod parity_core;
pub use parity_core::*;
mod ci_render;
mod parity_analysis;
mod proof_project;
mod unused_contracts;
pub use ci_render::{OutputFormat, RenderedRequest};
pub use unused_contracts::UnusedContract;
mod reduce_keep;
mod refactor_admission;
pub use refactor_admission::RefactorAdmission;
mod shared_core;
mod stack;
mod stand_ins;
mod suggest_tests;
pub use kumosql_analysis::fingerprint::Location as TableLocation;
pub use parity_analysis::*;
pub use reduce_keep::{MoveAxes, ReduceKeepArgs};
pub use shared_core::{shared_core, SharedCoreArgs, SharedCoreOutput};
pub use stack::{
    apply_plan, load_stand_in_contracts, load_stand_in_contracts_with_logical_tables,
    plan_refactor, verify, ApplyPlanOutput, PlanInput, PlanRefactorArgs, PlanRefactorOutput,
    StackArgs, StackLimits, VerifyOutput, MAX_PLAN_BYTES, PLAN_REQUEST_SCHEMA,
};
pub use suggest_tests::{
    suggest_tests, SuggestTestsArgs, SuggestTestsOutput, SUGGEST_TESTS_REQUEST_SCHEMA,
    SUGGEST_TESTS_REQUEST_SCHEMA_ID,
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

macro_rules! define_commands {
    ($($variant:ident => ($name:literal, $sensitive_inline:expr),)*) => {
        /// A document kind: one per subcommand, plus the error document.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        #[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
        pub enum Command {
            $($variant,)*
        }

        impl Command {
            /// Every document kind, in the order the help lists them.
            pub const ALL: [Command; 0 $(+ { let _ = stringify!($variant); 1 })*] = [
                $(Command::$variant,)*
            ];

            /// The name accepted by `kumosql schema`.
            pub fn name(self) -> &'static str {
                match self {
                    $(Command::$variant => $name,)*
                }
            }

            /// The command named `name` (as [`Command::name`] spells it).
            pub fn from_name(name: &str) -> Option<Command> {
                match name {
                    $($name => Some(Command::$variant),)*
                    _ => None,
                }
            }

            /// Whether the CLI accepts potentially sensitive inline text (SQL, SQLX, Malloy, or
            /// inline JSON payloads) for this command.
            pub const fn takes_sensitive_inline_input(self) -> bool {
                match self {
                    $(Command::$variant => $sensitive_inline,)*
                }
            }

            /// The document's `schema` value: `kumosql/<name>/v1`.
            pub fn schema_id(self) -> &'static str {
                match self {
                    $(Command::$variant => concat!("kumosql/", $name, "/v1"),)*
                }
            }

            /// The JSON Schema (draft 2020-12) of the document, as shipped in `schemas/v1/`.
            pub fn json_schema(self) -> &'static str {
                match self {
                    $(Command::$variant => include_str!(concat!("../schemas/v1/", $name, ".schema.json")),)*
                }
            }
        }
    };
}

define_commands! {
    Actions => ("actions", false),
    Malloy => ("malloy", true),
    MalloyResolve => ("malloy-resolve", true),
    CheckMalloy => ("check-malloy", false),
    Transforms => ("transforms", false),
    Untangle => ("untangle", false),
    Serve => ("serve", true),
    Containment => ("containment", false),
    ToSqlx => ("to-sqlx", false),
    Fix => ("fix", true),
    Format => ("format", true),
    Rewrite => ("rewrite", true),
    Prove => ("prove", true),
    Check => ("check", true),
    Lineage => ("lineage", true),
    QueryContainment => ("query-containment", true),
    Assets => ("assets", false),
    ChangeReport => ("change-report", false),
    McpTools => ("mcp-tools", false),
    McpCall => ("mcp-call", false),
    Facts => ("facts", false),
    Checks => ("checks", false),
    BusinessChecks => ("business-checks", false),
    CubePlan => ("cube-plan", false),
    SemanticParity => ("semantic-parity", true),
    SqlComplexity => ("sql-complexity", true),
    SqlValidate => ("sql-validate", true),
    SqlScript => ("sql-script", true),
    TranslateDuckdb => ("translate-duckdb", true),
    Eval => ("eval", true),
    FactsPropagate => ("facts-propagate", false),
    ContractsAdmit => ("contracts-admit", false),
    SimplifyFd => ("simplify-fd", true),
    Ties => ("ties", true),
    PipelineGraph => ("pipeline-graph", false),
    Impact => ("impact", false),
    SchemaChange => ("schema-change", false),
    ProjectChecks => ("project-checks", false),
    ColumnDocs => ("column-docs", false),
    Coverage => ("coverage", true),
    WarehouseLineage => ("warehouse-lineage", false),
    TableProfile => ("table-profile", true),
    Duplicates => ("duplicates", false),
    Overlap => ("overlap", true),
    Rollups => ("rollups", true),
    ModelReuse => ("model-reuse", true),
    ViewCandidates => ("view-candidates", false),
    ReconcileSql => ("reconcile-sql", true),
    FingerprintSql => ("fingerprint-sql", true),
    KeyCheckSql => ("key-check-sql", true),
    InferSchema => ("infer-schema", false),
    JoinOrder => ("join-order", true),
    Incremental => ("incremental", true),
    CiCheck => ("ci-check", false),
    Consolidate => ("consolidate", false),
    ProveModels => ("prove-models", false),
    SharedModels => ("shared-models", false),
    Minimize => ("minimize", false),
    Reduce => ("reduce", false),
    Advisor => ("advisor", false),
    MetricDefinition => ("metric-definition", true),
    MetricDiff => ("metric-diff", true),
    MetricCandidates => ("metric-candidates", false),
    MetricProof => ("metric-proof", true),
    MetricConsistency => ("metric-consistency", true),
    MetricAcknowledge => ("metric-acknowledge", true),
    DuplicateDrift => ("duplicate-drift", false),
    JobLineageCompare => ("job-lineage-compare", false),
    BaselineWrite => ("baseline-write", false),
    BaselineUpdate => ("baseline-update", false),
    Verify => ("verify", false),
    ApplyPlan => ("apply-plan", false),
    PlanRefactor => ("plan-refactor", false),
    SuggestTests => ("suggest-tests", false),
    SharedCore => ("shared-core", false),
    Config => ("config", false),
    Assertions => ("assertions", false),
    Usage => ("usage", false),
    RepeatedWork => ("repeated-work", false),
    FindExpression => ("find-expression", true),
    DefinitionConflicts => ("definition-conflicts", false),
    PolicyTags => ("policy-tags", false),
    Boundary => ("boundary", false),
    SharedLogic => ("shared-logic", false),
    FilterPushdown => ("filter-pushdown", false),
    ReportMap => ("report-map", false),
    EquivalenceList => ("equivalence-list", false),
    EquivalenceAdd => ("equivalence-add", false),
    EquivalenceRemove => ("equivalence-remove", false),
    EquivalenceSuggest => ("equivalence-suggest", false),
    DataProfile => ("data-profile", false),
    ProfileSql => ("profile-sql", false),
    KeyCheck => ("key-check", false),
    Reconcile => ("reconcile", false),
    RulesCheck => ("rules-check", false),
    CompareOutputs => ("compare-outputs", false),
    AuditColumns => ("audit-columns", false),
    WorkbookView => ("workbook-view", false),
    WorkbookFind => ("workbook-find", false),
    WorkbookTables => ("workbook-tables", false),
    WorkbookPatch => ("workbook-patch", false),
    NotebookTimeline => ("notebook-timeline", false),
    AssetIndexAdd => ("asset-index-add", false),
    AssetIndexRefresh => ("asset-index-refresh", false),
    AssetIndexShow => ("asset-index-show", false),
    AssetIndexAsk => ("asset-index-ask", false),
    RenameAsset => ("rename-asset", false),
    Replay => ("replay", false),
    CacheClear => ("cache-clear", false),
    SqlxConfigShow => ("sqlx-config-show", false),
    SqlxConfigEdit => ("sqlx-config-edit", false),
    Schedules => ("schedules", false),
    ScriptLineage => ("script-lineage", false),
    TableUsage => ("table-usage", false),
    Workload => ("workload", false),
    ModelCosts => ("model-costs", false),
    ReportDependencies => ("report-dependencies", false),
    MeasuredSavings => ("measured-savings", false),
    AsofCheck => ("asof-check", false),
    Optimize => ("optimize", true),
    Canonicalize => ("canonicalize", true),
    Difference => ("difference", true),
    Certificate => ("certificate", true),
    SampleCheck => ("sample-check", true),
    SampleData => ("sample-data", true),
    ProveBackend => ("prove-backend", true),
    RewriteRules => ("rewrite-rules", false),
    Types => ("types", true),
    QueryCost => ("query-cost", true),
    SnapshotCheck => ("snapshot-check", false),
    ContractsWithdraw => ("contracts-withdraw", true),
    ContractsCheck => ("contracts-check", false),
    MineFacts => ("mine-facts", true),
    FdContracts => ("fd-contracts", false),
    StandIns => ("stand-ins", false),
    UnusedColumns => ("unused-columns", false),
    SemanticCoverage => ("semantic-coverage", false),
    CatalogImport => ("catalog-import", false),
    CatalogCheck => ("catalog-check", false),
    CatalogExport => ("catalog-export", false),
    Capabilities => ("capabilities", false),
    Error => ("error", false),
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
    /// Dependency cycles of `project_dir` with edges, origins and classes; absent when there are
    /// none. It adds to the report and changes no score or finding.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycles: Option<UntangleCycles>,
    /// The same for `--compare`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compare_cycles: Option<UntangleCycles>,
    /// How many actions of `project_dir` were resolved from a compiled graph and how many from
    /// raw files.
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
    /// How many actions of the project were resolved from a compiled graph (`--compiled`) and how
    /// many from raw files; absent without a project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<InputResolution>,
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
    require(path, path.is_dir(), role, "a folder")
}

/// The error for a path that is not the `kind` of thing its `role` needs.
fn require(path: &Path, fits: bool, role: &str, kind: &str) -> Result<(), CliError> {
    if fits {
        return Ok(());
    }
    let name = display_name(path);
    Err(if path.exists() {
        CliError::new(
            ErrorKind::NotReadable,
            format!("the {role} {name} is not {kind}"),
        )
    } else {
        CliError::new(
            ErrorKind::NotFound,
            format!("the {role} {name} does not exist"),
        )
    })
}

fn require_file(path: &Path, role: &str) -> Result<(), CliError> {
    require(path, path.is_file(), role, "a file")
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
        Err(err) => Err(CliError::new(
            ErrorKind::BadSchemaFile,
            format!(
                "the schema file {} cannot be read as a schema{}",
                display_name(path),
                column_map_detail(&err)
            ),
        )),
    }
}

/// How the tables of a schema file or text are partitioned, by lower-case table name. Empty
/// without one, or when it does not say. Call it after [`load_schema_input`], which reports a file
/// that cannot be read.
pub(crate) fn schema_layout(
    path: Option<&Path>,
    text: Option<&str>,
) -> std::collections::BTreeMap<String, kumosql_types::partition_pruning::Partitioning> {
    match (text, path) {
        (Some(text), _) => kumosql_pipeline::schema_types::schema_partitioning(text),
        (None, Some(path)) => fs_paths::read_to_string(path)
            .map(|text| kumosql_pipeline::schema_types::schema_partitioning(&text))
            .unwrap_or_default(),
        (None, None) => Default::default(),
    }
}

/// The fixed reason a column-map schema was refused (it names no table, column or value).
fn column_map_detail(err: &kumosql_pipeline::PipelineError) -> String {
    kumosql_pipeline::schema_file::column_map_reason(err)
        .map(|reason| format!(": column map: {reason}"))
        .unwrap_or_default()
}

/// Same limit as a schema read from disk, in UTF-8 bytes.
pub use kumosql_pipeline::schema_file::MAX_BYTES as MAX_SCHEMA_BYTES;

fn schema_too_large() -> String {
    format!("schema exceeds the {MAX_SCHEMA_BYTES}-byte limit")
}

fn check_schema_size(bytes: u64) -> Result<(), CliError> {
    input::check_byte_limit(
        bytes,
        MAX_SCHEMA_BYTES,
        ErrorKind::BadSchemaFile,
        schema_too_large,
    )
}

/// Read schema text from a bounded stream without echoing input on failure.
pub fn read_schema_text(reader: impl std::io::Read) -> Result<String, CliError> {
    input::read_bounded_utf8_with_kinds(
        reader,
        MAX_SCHEMA_BYTES,
        ErrorKind::BadSchemaFile,
        || "expected UTF-8 schema text".to_string(),
        ErrorKind::BadSchemaFile,
        schema_too_large,
    )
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
    let detail = match SchemaFile::parse(text, "schema") {
        Ok(schema) if !schema.is_empty() => return Ok(Some(schema)),
        Ok(_) => String::new(),
        Err(err) => column_map_detail(&err),
    };
    Err(CliError::new(
        ErrorKind::BadSchemaFile,
        format!("expected a nonempty schema as CREATE TABLE DDL, JSON/YAML table metadata, or a column snapshot{detail}"),
    ))
}

/// The JSON of a `--compiled` file: a Dataform graph with an action list.
pub(crate) fn read_compiled_input(path: &Path) -> Result<serde_json::Value, CliError> {
    require_file(path, "--compiled file")?;
    let graph = kumosql_pipeline::compiled_input::read_graph_file(path)
        .map_err(|_| not_a_graph("--compiled", path))?;
    with_actions(graph, "--compiled", path)
}

/// The error for a file given as `flag` that is no compiled graph.
pub(crate) fn not_a_graph(flag: &str, path: &Path) -> CliError {
    CliError::new(
        ErrorKind::BadInput,
        format!(
            "{flag} {} must be a Dataform JSON graph with an action list",
            display_name(path)
        ),
    )
}

/// `graph` when it lists actions. The loader accepts any JSON object: a schema or job export
/// given by mistake must not be reported as a complete graph with no actions.
pub(crate) fn with_actions(
    graph: serde_json::Value,
    flag: &str,
    path: &Path,
) -> Result<serde_json::Value, CliError> {
    ["tables", "assertions", "operations", "declarations"]
        .iter()
        .any(|key| graph[*key].is_array())
        .then_some(graph)
        .ok_or_else(|| not_a_graph(flag, path))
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

/// Checked counts for `kumosql check-malloy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckMalloyChecked {
    pub files: Vec<String>,
    pub sources: usize,
    pub joins: usize,
    pub measures: usize,
}

/// Evidence summary for `kumosql check-malloy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckMalloyEvidence {
    pub project: Option<String>,
    pub schema_snapshot: bool,
    pub saved_measurements: usize,
}

/// One finding of `kumosql check-malloy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckMalloyFinding {
    pub check: String,
    pub status: String,
    pub source: String,
    pub at: String,
    pub what: String,
    pub why: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

/// Something `kumosql check-malloy` could not read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckMalloyUnknown {
    pub what: String,
    pub reason: String,
}

/// The report of `kumosql check-malloy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckMalloyOutput {
    pub checked: CheckMalloyChecked,
    pub evidence: CheckMalloyEvidence,
    pub counts: BTreeMap<String, usize>,
    pub findings: Vec<CheckMalloyFinding>,
    pub unknown: Vec<CheckMalloyUnknown>,
    /// How many actions of the project were resolved from a compiled graph (`--compiled`) and how
    /// many from raw files; absent without a project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<InputResolution>,
}

/// `kumosql check-malloy <path> [--project DIR] [--schema FILE] [--models-root DIR]`:
/// check a Malloy file or folder against structural rules and optional local project/schema evidence.
pub fn check_malloy(
    path: &Path,
    project: Option<&Path>,
    schema: Option<&Path>,
    models_root: Option<&Path>,
) -> Result<Envelope<CheckMalloyOutput>, CliError> {
    check_malloy_with_schema(
        path,
        project,
        &McpCallInputs::default(),
        load_schema(schema)?.as_ref(),
        models_root,
    )
}

fn resolve_import_root(
    target_path: &Path,
    models_root: Option<&Path>,
    project: Option<&Path>,
) -> Result<Option<PathBuf>, CliError> {
    if let Some(dir) = models_root {
        require_dir(dir, "models root")?;
        return Ok(Some(dir.to_path_buf()));
    }
    if let Some(dir) = project {
        if let (Ok(canon_dir), Ok(canon_target)) = (dir.canonicalize(), target_path.canonicalize())
        {
            if canon_dir.is_dir() && canon_target.starts_with(&canon_dir) {
                return Ok(Some(canon_dir));
            }
        }
    }
    Ok(None)
}

fn check_malloy_with_schema(
    path: &Path,
    project: Option<&Path>,
    inputs: &McpCallInputs,
    schema: Option<&SchemaFile>,
    models_root: Option<&Path>,
) -> Result<Envelope<CheckMalloyOutput>, CliError> {
    if !path.exists() {
        return Err(CliError::new(
            ErrorKind::NotFound,
            format!("no such file or folder: {}", display_name(path)),
        ));
    }
    let effective_root = resolve_import_root(path, models_root, project)?;
    let read = match project {
        Some(dir) => local::call_project(dir, schema, &SemanticPaths::default(), inputs)?,
        None => local::project_less(inputs)?,
    };
    let snapshot = schema.map(|s| s.to_snapshot("schema"));
    let observations = read.key_observations();
    let ratio = kumosql_mcp::context::ratio_context(&read);
    let mut evidence = kumosql_mcp::tools::malloy::project_evidence(&read, &observations, &ratio);
    if project.is_none() {
        evidence.pipeline = None;
        evidence.ratio_context = None;
    }
    evidence.project_label = project.map(display_name);
    evidence.snapshot = snapshot.as_ref();
    evidence.surface = "cli".into();
    let malloy_ignore = crate::project_scan::configured_malloy_ignore();
    let report = kumosql_pipeline::malloy_check::check_path_with_root_ignoring(
        path,
        effective_root.as_deref(),
        &malloy_ignore,
        &evidence,
    )
    .map_err(|e| CliError::new(ErrorKind::BadInput, e.to_string()))?;
    let counts = report.counts();
    let project_label = evidence.pipeline.map(|_| {
        evidence
            .project_label
            .clone()
            .unwrap_or_else(|| "loaded".into())
    });
    Ok(Envelope::new(
        Command::CheckMalloy,
        CheckMalloyOutput {
            checked: CheckMalloyChecked {
                files: report.files,
                sources: report.sources,
                joins: report.joins,
                measures: report.measures,
            },
            evidence: CheckMalloyEvidence {
                project: project_label,
                schema_snapshot: snapshot.is_some(),
                saved_measurements: evidence.measurements,
            },
            resolution: evidence.pipeline.map(|p| p.input_resolution()),
            counts,
            findings: report
                .findings
                .into_iter()
                .map(|f| CheckMalloyFinding {
                    check: f.check,
                    status: f.status,
                    source: f.source,
                    at: f.at,
                    what: f.what,
                    why: f.why,
                    next: f.next,
                })
                .collect(),
            unknown: report
                .unknown
                .into_iter()
                .map(|(what, reason)| CheckMalloyUnknown { what, reason })
                .collect(),
        },
    ))
}

/// `kumosql malloy <models-dir>`: one record per Malloy source, imports followed across files.
///
/// `schema` is validated; the records do not depend on it.
pub fn malloy(models_dir: &Path, schema: Option<&Path>) -> Result<Envelope<MalloyModel>, CliError> {
    load_schema(schema)?;
    require_dir(models_dir, "models folder")?;
    let malloy_ignore = crate::project_scan::configured_malloy_ignore();
    Ok(Envelope::new(
        Command::Malloy,
        read_malloy_dir_ignoring(models_dir, &malloy_ignore),
    ))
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
    let malloy_ignore = crate::project_scan::configured_malloy_ignore();
    resolve_model(
        read_malloy_dir_ignoring(models_dir, &malloy_ignore),
        source,
        paths,
        schema,
    )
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
    let cycles_of = |pipeline: &kumosql_pipeline::Pipeline| {
        let found = pipeline.cycle_report();
        (!found.is_empty()).then_some(UntangleCycles {
            true_cycles: found.cycles,
            benign: found.benign,
            capped: found.capped,
            limits: found.limits,
        })
    };
    let cycles = cycles_of(&pipeline);
    let mut compare_cycles = None;

    let (compare_report, diff, compare_unread, compare_resolution, compare_snapshot) =
        match compare_dir {
            Some(head_dir) => {
                let head_side = git_input::load_side(head_dir, &anchors, schema, compare_compiled)?;
                let head_source = head_side.source;
                let head_pipeline = head_side.pipeline;
                compare_model_costs = cost_context.as_ref().map(|c| c.model_costs(&head_pipeline));
                compare_cycles = cycles_of(&head_pipeline);
                let mut head_report = score_pipeline(&head_pipeline, config, loaded_usage.as_ref());
                // The diff reads the full reports; only the listed findings are cut.
                let delta = diff_untangle(&report, &head_report);
                prepared.apply(&mut head_report);
                let head_report = head_pipeline.restore_masked(head_report);
                let delta = head_pipeline.restore_masked(pipeline.restore_masked(delta));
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
    let report = pipeline.restore_masked(report);

    Ok(Envelope::new(
        Command::Untangle,
        UntangleOutput {
            report,
            compare_report,
            diff,
            unread,
            compare_unread,
            cycles,
            compare_cycles,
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
        None,
        equivalence,
        synthetic,
        load_schema(schema)?.as_ref(),
        None,
        None,
        &[],
        &ServeLimits::default(),
    )
}

/// Like [`serve`], anchoring relative (`../`) Malloy imports at `models_root` when given
/// (or at `project` when it encloses `run_file`).
#[allow(clippy::too_many_arguments)]
pub fn serve_with_models_root(
    run_file: &Path,
    target: &str,
    project: Option<&Path>,
    models_root: Option<&Path>,
    equivalence: bool,
    synthetic: bool,
    schema: Option<&Path>,
) -> Result<Envelope<ServeOutput>, CliError> {
    serve_with_schema(
        run_file,
        target,
        project,
        None,
        equivalence,
        synthetic,
        load_schema(schema)?.as_ref(),
        None,
        models_root,
        &[],
        &ServeLimits::default(),
    )
}

#[allow(clippy::too_many_arguments)]
fn serve_with_schema(
    run_file: &Path,
    target: &str,
    project: Option<&Path>,
    compiled: Option<&Path>,
    equivalence: bool,
    synthetic: bool,
    schema: Option<&SchemaFile>,
    target_sql: Option<&str>,
    models_root: Option<&Path>,
    target_grain: &[String],
    limits: &ServeLimits,
) -> Result<Envelope<ServeOutput>, CliError> {
    let options = limits.options(equivalence, synthetic)?;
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
    let target = malloy_input::resolve_target(target, target_sql)?;
    let grain = malloy_input::grain_columns(target_grain)?;
    let effective_root = resolve_import_root(run_file, models_root, project)?;
    let pipeline = match project {
        Some(dir) => Some(load_project_with(dir, schema, compiled)?),
        None => None,
    };
    let report = check_serving_path_with_grain(
        run_file,
        &target,
        pipeline.as_ref(),
        schema,
        options,
        target_sql,
        effective_root.as_deref(),
        (!grain.is_empty()).then_some(grain.as_slice()),
    )
    .map_err(|e| CliError::new(ErrorKind::BadInput, e.to_string()))?;
    Ok(Envelope::new(
        Command::Serve,
        ServeOutput {
            report,
            unread: pipeline.as_ref().map(read_gaps).unwrap_or_default(),
            resolution: pipeline.as_ref().map(|p| p.input_resolution()),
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
/// the converter rejects is `bad_input` with the converter's reason, which never quotes the SQL.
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
        None => kumosql_pipeline::to_sqlx::convert(text).map_err(|reason| {
            CliError::new(
                ErrorKind::BadInput,
                format!("{what} could not be converted to SQLX: {reason}"),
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
        /// The key columns of the target, for when its SQL does not show them.
        target_grain: Vec<String>,
        models_root: Option<PathBuf>,
        equivalence: bool,
        synthetic: bool,
        /// How many synthetic datasets are compared, and how long a proof may take.
        limits: ServeLimits,
        schema: Option<PathBuf>,
    },
    CheckMalloy {
        path: PathBuf,
        project: Option<PathBuf>,
        models_root: Option<PathBuf>,
        schema: Option<PathBuf>,
        /// What else says how the tables are keyed: the compiled graph of the project, assumed
        /// grains, column attributes, docs and saved profiles. Only the saved profiles are read
        /// without a project. The other fields are not used.
        inputs: Box<McpCallInputs>,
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
        /// The key columns of the target, for when its SQL does not show them.
        target_grain: Vec<String>,
        project: Option<PathBuf>,
        /// Compiled Dataform graph (`dataform compile --json`) of the project.
        compiled: Option<PathBuf>,
        models_root: Option<PathBuf>,
        equivalence: bool,
        synthetic: bool,
        /// How many synthetic datasets are compared, and how long a proof may take.
        limits: ServeLimits,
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
        /// A `.sqlfluff` file whose style to follow.
        sqlfluff: Option<PathBuf>,
        /// Exit with [`EXIT_CHANGES`] when the text would change.
        check: bool,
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
        /// The assumption categories a kept step may rest on (`--admit`, see
        /// [`project_edit_admission`]).
        admit: CategorySet,
        /// `--same-tie-breaking`: a step may assume tied rows are broken alike, when it leaves
        /// every tie-dependent window and `LIMIT` as it was.
        same_tie_breaking: bool,
        /// `--congruence`: prove the changed subtrees plus an identical context when needed.
        congruence: bool,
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
        /// The columns of the tables the query reads, to expand its stars.
        schema: Option<PathBuf>,
    },
    CompiledLineage {
        compiled_graph: PathBuf,
        /// Job histories, manifests and job folders whose SQL joins the lineage.
        jobs: Vec<PathBuf>,
        schema: Option<PathBuf>,
        /// All of the graph, or the neighborhood of one model, as counts or edge records.
        view: LineageView,
    },
    /// The same report over a raw Dataform project folder.
    ProjectLineage {
        project_dir: PathBuf,
        compiled_graph: Option<PathBuf>,
        jobs: Vec<PathBuf>,
        schema: Option<PathBuf>,
        view: LineageView,
    },
    QueryContainment {
        narrow: String,
        broad: String,
        set: bool,
        same_tie_breaking: bool,
        terms: ContainmentTerms,
        /// A table schema file (column names and types for the prover).
        schema: Option<PathBuf>,
    },
    Assets {
        kind: AssetKind,
        path: PathBuf,
        /// The project of names in notebook SQL without one.
        project: Option<String>,
        /// The dataset of names in notebook SQL without one.
        dataset: Option<String>,
    },
    /// Import local OpenMetadata entity files or folders into a `kumosql/catalog/v1` catalog.
    CatalogImport {
        paths: Vec<PathBuf>,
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
        /// Figures the caller has: a JSON object of model name to `{basis, before, after}`.
        costs: Option<PathBuf>,
        /// `--fail-on behavior_change` and the protected outputs it checks.
        gates: ChangeGates,
        /// Compare each added or modified model with the tables of the head that may already
        /// compute the same thing.
        overlaps: bool,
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
        /// Compiled Dataform graph (`dataform compile --json`) of the project.
        compiled: Option<PathBuf>,
        documented_keys: Vec<PathBuf>,
        contracts: Option<PathBuf>,
        schema: Option<PathBuf>,
    },
    /// Derive the columns of undeclared source tables from how the project reads them.
    InferSchema {
        project_dir: PathBuf,
        /// Compiled Dataform graph (`dataform compile --json`) of the project.
        compiled: Option<PathBuf>,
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
        /// A job history: each finding gets the measured cost of the models that repeat the work.
        jobs: Option<ModelCostsArgs>,
        schema: Option<PathBuf>,
    },
    McpCall {
        project_dir: PathBuf,
        tool: String,
        arguments: ToolArguments,
        schema: Option<PathBuf>,
        inputs: McpCallInputs,
    },
    Facts {
        project_dir: PathBuf,
        /// Compiled Dataform graph (`dataform compile --json`) of the project.
        compiled: Option<PathBuf>,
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
        /// `--assume-assertions`: assume the enabled assertion contracts pass, admitting the facts
        /// they state as conditional premises (see [`proofs::prove_assuming_assertions`]).
        assume_assertions: bool,
        /// How hard a counterexample is looked for.
        search: SearchBounds,
        /// How the two texts are read, and what else the proof may use.
        terms: ProveTerms,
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
        /// The columns that identify a row, and the paths of the tables.
        naming: CheckNaming,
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
    /// Plan shared intermediate cubes for the aggregate models of `existing.project`.
    CubePlanModels {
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
    /// Plan the outputs of several output specs (files, or folders of them) together over a
    /// Malloy model folder ([`cube_plan_output_specs_with_options`]): `cube-plan --outputs`
    /// repeated, or the `semantic.output_specs` and `semantic.models` of `kumosql.yaml`. Model
    /// files matching the run's Malloy ignore globs ([`RunOptions::malloy_ignore`]) are left out.
    CubePlanOutputSpecs {
        request: Option<PathBuf>,
        outputs: Vec<PathBuf>,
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
        /// Judge `contracts` at this Unix time in seconds (see [`ProveTerms::now`]).
        now: Option<i64>,
    },
    /// Offline parity batch A requests.
    ParityCore(ParityCoreRequest),
    /// One analysis over one project folder (see [`ProjectReport`]).
    ProjectReport(ProjectReportRequest),
    /// List, add or remove entries of the saved crosswalk.
    Equivalence(EquivalenceRequest),
    /// Profile, key-check or reconcile local rows, or read the results of `fingerprint-sql`.
    LocalData(LocalDataRequest),
    /// Read or edit the config blocks of a Dataform project, or read its schedules.
    DataformFiles(DataformFilesRequest),
    /// The complete column lineage of BigQuery scripts.
    ScriptLineage(ScriptLineageArgs),
    /// A tool over one or two standalone queries.
    QueryTool(QueryTool),
    /// A query read against a schema file, or a check of that file.
    TypeTool(TypeTool),
    /// Prove pairs of queries with and without one contract.
    ContractsWithdraw(ContractsWithdrawArgs),
    /// Whether an as-of join can match several periods.
    AsofCheck(AsOfCheckArgs),
    /// Read or change one Tableau workbook, or read one notebook.
    Workbook(WorkbookRequest),
    /// Build or question the saved asset index, or rename tables with it.
    SavedAssets(SavedAssetsRequest),
    /// [`catalog_check`].
    CatalogCheck {
        paths: Vec<PathBuf>,
        /// The Malloy files and the project its names are compared with.
        sources: CatalogSources,
        /// Exit with status 3 when the catalog has findings.
        fail_on_findings: bool,
    },
    /// [`catalog_export`].
    CatalogExport {
        paths: Vec<PathBuf>,
    },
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
        /// `--sizes`: a table sizes file, whose row counts are a signal of a table's role.
        sizes: Option<PathBuf>,
        schema: Option<PathBuf>,
    },
    Duplicates {
        project_dir: PathBuf,
        /// Compiled Dataform graph (`dataform compile --json`) of the project.
        compiled: Option<PathBuf>,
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
        /// `--min-coverage`: the smallest share (`0..=1`) of the target's columns that must be
        /// comparable with a table; the default is 0.5.
        min_coverage: Option<FloatArg>,
        /// Which models are compared, and what the caller knows about table roles.
        scope: CandidateScope,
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
        /// `--min-coverage`: the smallest share (`0..=1`) of the target's non-key columns that
        /// must be comparable with a table; the default is 0 (any comparable column).
        min_coverage: Option<FloatArg>,
        /// Which models are compared, and what the caller knows about table roles.
        scope: CandidateScope,
        schema: Option<PathBuf>,
    },
    ModelReuse {
        query: String,
        model: String,
        model_name: String,
        identity: bool,
        unique_keys: BTreeMap<String, Vec<Vec<String>>>,
        not_null: BTreeMap<String, Vec<String>>,
        /// What the proof may rest on: by default, enabled assertions assumed to pass.
        admission: RefactorAdmission,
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
        /// `--map`, `--data-dir` and `--rules`: matching columns and explained differences.
        mapping: ReconcileMapping,
        schema: Option<PathBuf>,
    },
    FingerprintSql {
        project_dir: Option<PathBuf>,
        /// Compiled Dataform graph (`dataform compile --json`) of the project.
        compiled: Option<PathBuf>,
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
        scope: FingerprintScope,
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
        /// The data files to collect the statistics from, instead of `stats`.
        data: JoinOrderData,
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
        /// The source tables that change (empty: every one).
        changing_tables: Vec<String>,
        facts: IncrementalFacts,
        /// Seconds the search for a counterexample may take for one model under one kind of
        /// change (default 30).
        timeout_seconds: Option<FloatArg>,
        schema: Option<PathBuf>,
    },
    CiCheck {
        base: PathBuf,
        head: PathBuf,
        /// The compiled graph (`dataform compile --json`) of each side.
        base_compiled: Option<PathBuf>,
        head_compiled: Option<PathBuf>,
        /// A folder inside the git repository a revision is read from.
        repo: Option<PathBuf>,
        fail_on_unproven: bool,
        /// Costs and overlaps for the comment.
        details: CiCheckDetails,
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
        /// What the proof may rest on: by default, enabled assertions assumed to pass. Its
        /// `admit` takes `universal`, `data` and `execution`.
        admission: RefactorAdmission,
        /// Settle the inline assertions of the folded tables and rewrite the standalone
        /// assertions that read them (see
        /// [`kumosql_refactor::consolidate::ConsolidateOptions::migrate_assertions`]).
        migrate_assertions: bool,
        /// Usage exports (as `reduce --usage`): a folded table one of them names is refused
        /// unless `allow_delete` names it.
        usage: Vec<PathBuf>,
        /// Folded tables that may go although a usage export names them.
        allow_delete: Vec<String>,
        schema: Option<PathBuf>,
        /// `--same-tie-breaking`: assume tied rows are broken alike before and after.
        same_tie_breaking: bool,
    },
    /// `kumosql prove-models`: do two models of a project return the same rows?
    ProveModels {
        project_dir: PathBuf,
        args: ProveModelsArgs,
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
        /// Place every group in a tier (proved, conditional with ranked unlockers, unknown,
        /// refuted); each extractable group costs a patch check.
        tiers: bool,
        /// Also propose shared superset models for near-duplicate SELECTs (an extra column, an
        /// extra filter, a different constant), each thin caller proved
        /// ([`kumosql_refactor::shared_models::near_duplicate_supersets`]).
        near_duplicates: bool,
        /// `--admit`, `--similarity` and `--conditions`.
        proofs: SharedModelProofs,
        /// The production schedules: a shared model whose readers run at different times is
        /// advised as a view.
        schedules: Option<ScheduleFiles>,
        schema: Option<PathBuf>,
    },
    Minimize {
        tables: Option<PathBuf>,
        tables_json: Option<String>,
        /// A compiled Dataform graph: the columns it resolves for the tables the given tables
        /// read (and do not define) are used when `schema` does not list them. Names only.
        compiled: Option<PathBuf>,
        protect: Vec<String>,
        factor: bool,
        lower_score_only: bool,
        max_seconds: Option<FloatArg>,
        max_steps: Option<usize>,
        timeout_seconds: Option<FloatArg>,
        /// A deterministic limit on the search, in units of prover work.
        work_budget: Option<u64>,
        /// A folder to remember proofs in across runs. Nothing is cached without one.
        proof_cache: Option<PathBuf>,
        /// The most bytes of SQL one table may reach (`--max-sql-bytes`); `None` is the default.
        max_sql_bytes: Option<usize>,
        /// The assumption categories a kept step may rest on (`--admit`, see
        /// [`project_edit_admission`]). With `execution`, tables whose only nondeterminism is
        /// stable-per-query calls may be rewritten, resting on the `stable_query` assumption.
        admit: CategorySet,
        /// `--same-tie-breaking`: assume tied rows are broken alike before and after.
        same_tie_breaking: bool,
        /// `--congruence` and `--shared-choice`: prove a step by congruence too.
        congruence: CongruenceArgs,
        /// What the search must leave alone, and how it judges its moves.
        rules: MinimizeRules,
        /// A state file to continue the search from (when it exists) and to write the state the
        /// search ends in to.
        resume: Option<PathBuf>,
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
        /// What the proof may rest on: by default, enabled assertions assumed to pass.
        admission: RefactorAdmission,
        schema: Option<PathBuf>,
    },
    Advisor {
        project_dir: PathBuf,
        /// A compiled Dataform graph for `project_dir` (see [`Request::Actions`]).
        compiled: Option<PathBuf>,
        jobs: Option<JobHistory>,
        sizes: Option<PathBuf>,
        refresh_per_day: Option<FloatArg>,
        days: Option<FloatArg>,
        budget_bytes: Option<FloatArg>,
        limit: Option<usize>,
        /// `--min-readers` and `--max-per-kind`: the limits of `static_advice`.
        static_limits: StaticAdviceLimits,
        /// Prices, schedules and the share of a table that changes between runs.
        inputs: AdvisorInputs,
        schema: Option<PathBuf>,
    },
    MetricDefinition {
        project_dir: PathBuf,
        /// Compiled Dataform graph (`dataform compile --json`) of the project.
        compiled: Option<PathBuf>,
        model: Option<String>,
        column: Option<String>,
        /// Also describe the column in each branch of the `UNION` it comes from.
        branches: bool,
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
        /// What the comparison may assume about source columns.
        facts: MetricColumnFacts,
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
        /// Folders of `.malloy` files whose measures are compared too.
        malloy: Vec<PathBuf>,
        /// Usage exports whose readers count among the readers of the columns they name.
        usage: Vec<PathBuf>,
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
        /// Compiled Dataform graph (`dataform compile --json`) of the project.
        compiled: Option<PathBuf>,
        left: String,
        right: String,
        assume_grain: Vec<String>,
        top: Option<usize>,
        tolerance: Option<String>,
        snapshot: Option<String>,
        /// `--timeout-seconds`: stop each prover call after this long.
        timeout_seconds: Option<FloatArg>,
        /// How hard a counterexample is looked for.
        search: SearchBounds,
        schema: Option<PathBuf>,
    },
    /// `kumosql metrics consistency`: the ranked consistency report of the metric clusters, with
    /// acknowledgements, the optional prover verdicts and the CI gate against a baseline.
    MetricConsistency {
        project_dir: PathBuf,
        /// Compiled Dataform graph (`dataform compile --json`) of the project.
        compiled: Option<PathBuf>,
        params: parity_analysis::MetricConsistencyParams,
        format: parity_analysis::ConsistencyFormat,
        json_link: Option<String>,
        schema: Option<PathBuf>,
    },
    /// `kumosql metrics acknowledge`: record an intended difference between two output columns
    /// in the crosswalk (writes `crosswalk.json` in the crosswalk folder).
    MetricAcknowledge {
        project_dir: PathBuf,
        /// Compiled Dataform graph (`dataform compile --json`) of the project.
        compiled: Option<PathBuf>,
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
        /// Compiled Dataform graph (`dataform compile --json`) of the project.
        compiled: Option<PathBuf>,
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
        /// Describe the update and write nothing.
        dry_run: bool,
        schema: Option<PathBuf>,
    },
    /// `kumosql verify`: re-prove every kept output of `head` against `base` (each a project folder
    /// or a git revision). Reads only; writes nothing.
    Verify {
        base: PathBuf,
        head: PathBuf,
        args: StackArgs,
        /// One deadline for the whole run, in seconds: a proof it cuts short is not proved.
        max_seconds: Option<FloatArg>,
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
    /// `kumosql plan-refactor`: plan stand-in replacement, shared cubes, shared models and a
    /// dead-upstream sweep as a `kumosql/plan/v1` plan, and prove its final state against the
    /// project (dry run). Writes nothing.
    PlanRefactor {
        project: PathBuf,
        args: PlanRefactorArgs,
        schema: Option<PathBuf>,
    },
    /// `kumosql suggest-tests`: rank read-only checks by how many refactors they would unlock.
    /// Prints SQL and draft contracts; never runs a query and never writes a file.
    SuggestTests {
        project: PathBuf,
        args: SuggestTestsArgs,
        schema: Option<PathBuf>,
    },
    /// `kumosql shared-core`: models that repeat one core of joins and derived columns, and the
    /// base they could share. Prints SQL; never runs a query and never writes a file.
    SharedCore {
        project: PathBuf,
        args: SharedCoreArgs,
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
    let limit = options.proof_timeout_seconds;
    let limit = match parity_analysis::parse_timeout(limit, "--timeout-seconds") {
        Ok(limit) => limit,
        Err(error) => return Output::error(&error, pretty),
    };
    let guarded = || {
        catch_unwind(AssertUnwindSafe(|| {
            let _limit = kumosql_prover::deadline::each_attempt(limit);
            project_scan::begin(options);
            let output = run_inner(request, pretty, text);
            let output = project_scan::attach_unused(output, pretty);
            let output = project_scan::attach_usage_skipped(output, pretty);
            let output = project_scan::attach_known_lineage(output, pretty);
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
        | Request::CheckMalloy { schema, .. }
        | Request::Transforms { schema, .. }
        | Request::Untangle { schema, .. }
        | Request::Serve { schema, .. }
        | Request::Containment { schema, .. }
        | Request::ContainmentJson { schema, .. }
        | Request::ContainmentValues { schema, .. }
        | Request::Lineage { schema, .. }
        | Request::CompiledLineage { schema, .. }
        | Request::ProjectLineage { schema, .. }
        | Request::Facts { schema, .. }
        | Request::Assertions { schema, .. }
        | Request::ProveWithContracts { schema, .. }
        | Request::Rewrite { schema, .. }
        | Request::QueryContainment { schema, .. }
        | Request::Replay { schema, .. }
        | Request::SemanticParity { schema, .. }
        | Request::Checks { schema, .. }
        | Request::ChangeReport { schema, .. }
        | Request::McpCall { schema, .. }
        | Request::TableProfile { schema, .. }
        | Request::Duplicates { schema, .. }
        | Request::RepeatedWork { schema, .. }
        | Request::ProjectReport(ProjectReportRequest { schema, .. })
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
        | Request::ProveModels { schema, .. }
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
        | Request::PlanRefactor { schema, .. }
        | Request::SuggestTests { schema, .. }
        | Request::SharedCore { schema, .. }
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
        | Request::Assets { .. }
        | Request::CatalogImport { .. }
        | Request::BusinessChecks { .. }
        | Request::BusinessChecksJson { .. }
        | Request::CubePlan { .. }
        | Request::CubePlanJson { .. }
        | Request::CubePlanModels { .. }
        | Request::CubePlanOutputs { .. }
        | Request::CubePlanOutputSpecs { .. }
        | Request::JoinOrder { .. }
        | Request::Capabilities { .. }
        | Request::CacheClear { .. }
        | Request::Equivalence(_)
        | Request::LocalData(_)
        | Request::DataformFiles(_)
        | Request::ScriptLineage(_)
        | Request::QueryTool(_)
        | Request::TypeTool(_)
        | Request::ContractsWithdraw(_)
        | Request::AsofCheck(_)
        | Request::Workbook(_)
        | Request::SavedAssets(_)
        | Request::CatalogCheck { .. }
        | Request::CatalogExport { .. }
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
        | Request::Assets { .. }
        | Request::CatalogImport { .. }
        | Request::BusinessChecks { .. }
        | Request::BusinessChecksJson { .. }
        | Request::CubePlan { .. }
        | Request::CubePlanJson { .. }
        | Request::CubePlanModels { .. }
        | Request::CubePlanOutputs { .. }
        | Request::CubePlanOutputSpecs { .. }
        | Request::JoinOrder { .. }
        | Request::Capabilities { .. }
        | Request::CacheClear { .. }
        | Request::Equivalence(_)
        | Request::LocalData(_)
        | Request::DataformFiles(_)
        | Request::ScriptLineage(_)
        | Request::QueryTool(_)
        | Request::TypeTool(_)
        | Request::ContractsWithdraw(_)
        | Request::AsofCheck(_)
        | Request::Workbook(_)
        | Request::SavedAssets(_)
        | Request::CatalogCheck { .. }
        | Request::CatalogExport { .. }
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
            target_grain,
            models_root,
            equivalence,
            synthetic,
            limits,
            ..
        } => Output::document(
            serve_with_schema(
                run_file,
                target,
                None,
                None,
                *equivalence,
                *synthetic,
                schema,
                Some(target_sql),
                models_root.as_deref(),
                target_grain,
                limits,
            ),
            pretty,
        ),
        Request::CheckMalloy {
            path,
            project,
            models_root,
            inputs,
            ..
        } => Output::document(
            check_malloy_with_schema(
                path,
                project.as_deref(),
                inputs,
                schema,
                models_root.as_deref(),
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
            target_grain,
            project,
            compiled,
            models_root,
            equivalence,
            synthetic,
            limits,
            ..
        } => Output::document(
            serve_with_schema(
                run_file,
                target,
                project.as_deref(),
                compiled.as_deref(),
                *equivalence,
                *synthetic,
                schema,
                None,
                models_root.as_deref(),
                target_grain,
                limits,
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
        Request::Format {
            sql,
            sqlfluff,
            check,
        } => {
            let result = format_sql_with(sql, sqlfluff.as_deref());
            let trips = *check && result.as_ref().is_ok_and(|doc| doc.report.changed);
            let mut output = Output::document(result, pretty);
            if trips {
                output.exit_code = EXIT_CHANGES;
                output.stderr = Some("kumosql: the SQL would change".into());
            }
            output
        }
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
            admit,
            same_tie_breaking,
            congruence,
            ..
        } => Output::document(
            sql::rewrite_with_inputs(
                sql,
                rules,
                schema,
                facts.as_ref(),
                contracts.as_deref(),
                sql::RewriteAuthority {
                    admit: *admit,
                    same_tie_breaking: *same_tie_breaking,
                    congruence: *congruence,
                },
            ),
            pretty,
        ),
        Request::Prove {
            left,
            right,
            same_tie_breaking,
        } => Output::document(prove(left, right, *same_tie_breaking), pretty),
        Request::Check { sql } => Output::document(check(sql), pretty),
        Request::Lineage { sql, .. } => {
            Output::document(sql::lineage_with_schema(sql, schema), pretty)
        }
        Request::CompiledLineage { jobs, view, .. }
        | Request::ProjectLineage { jobs, view, .. } => {
            let result = match request {
                Request::ProjectLineage {
                    project_dir,
                    compiled_graph,
                    ..
                } => lineage::project_lineage_with_schema(
                    project_dir,
                    compiled_graph.as_deref(),
                    jobs,
                    schema,
                    view,
                ),
                Request::CompiledLineage { compiled_graph, .. } => {
                    lineage::compiled_lineage_with_schema(compiled_graph, jobs, schema, view)
                }
                _ => unreachable!("the arm takes these two requests"),
            };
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
            terms,
            ..
        } => Output::document(
            sql::query_containment_with_schema(
                narrow,
                broad,
                *set,
                *same_tie_breaking,
                schema,
                terms,
            ),
            pretty,
        ),
        Request::Assets {
            kind,
            path,
            project,
            dataset,
        } => Output::document(
            scan_assets_with(*kind, path, project.as_deref(), dataset.as_deref()),
            pretty,
        ),
        Request::CatalogImport { paths } => Output::document(catalog_import(paths), pretty),
        Request::ChangeReport {
            base,
            head,
            base_compiled,
            head_compiled,
            repo,
            usage,
            cost,
            costs,
            gates,
            overlaps,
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
            costs.as_deref(),
            gates,
            *overlaps,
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
            inputs,
            ..
        } => Output::document(
            local::mcp_call_with_schema(project_dir, tool, arguments, schema, inputs),
            pretty,
        ),
        Request::Facts {
            project_dir,
            compiled,
            ..
        } => Output::document(
            proofs::facts_with_schema(project_dir, compiled.as_deref(), schema),
            pretty,
        ),
        Request::Assertions {
            project_dir,
            compiled,
            documented_keys,
            contracts,
            ..
        } => Output::document(
            assertions::assertions_with_schema(
                project_dir,
                compiled.as_deref(),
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
            assume_assertions,
            search,
            terms,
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
                *assume_assertions,
                *search,
                terms,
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
        Request::Checks {
            contracts, naming, ..
        } => Output::document(checks_with(contracts, naming, None), pretty),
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
        Request::CubePlanModels {
            contracts,
            policy,
            cost,
            existing,
        } => Output::document(
            cube_plan_models_with_options(contracts.as_deref(), *policy, cost, existing),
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
        Request::CubePlanOutputSpecs {
            request,
            outputs,
            model,
            contracts,
            policy,
            cost,
            existing,
        } => Output::document(
            cube_plan_output_specs_with_options(
                request.as_deref(),
                outputs,
                model.as_deref(),
                &project_scan::configured_malloy_ignore(),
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
            now,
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
                *now,
            ),
            pretty,
        ),
        Request::ParityCore(inner) => inner.run(schema, text, pretty),
        Request::ProjectReport(inner) => inner.run(schema, pretty),
        Request::Equivalence(inner) => inner.run(pretty),
        Request::LocalData(inner) => inner.run(pretty),
        Request::DataformFiles(inner) => inner.run(pretty),
        Request::ScriptLineage(args) => args.run(pretty),
        Request::QueryTool(tool) => tool.run(pretty),
        Request::TypeTool(tool) => tool.run(pretty),
        Request::ContractsWithdraw(args) => {
            gates::gated(contracts_withdraw(args), |r| &r.gates, pretty)
        }
        Request::AsofCheck(args) => args.run(pretty),
        Request::Workbook(inner) => inner.run(pretty),
        Request::SavedAssets(inner) => inner.run(pretty),
        Request::CatalogCheck {
            paths,
            sources,
            fail_on_findings,
        } => catalog_files::run_check(paths, sources, *fail_on_findings, pretty),
        Request::CatalogExport { paths } => Output::document(catalog_export(paths), pretty),
        Request::Rendered(_) => Output::error(&CliError::internal("unrendered request"), pretty),
        Request::TableProfile {
            project_dir,
            compiled,
            sql,
            assume_grain,
            role_declared,
            sizes,
            ..
        } => Output::document(
            parity_analysis::table_profile_with_schema(
                project_dir.as_deref(),
                compiled.as_deref(),
                sql.as_deref(),
                assume_grain,
                role_declared,
                sizes.as_deref(),
                schema,
            ),
            pretty,
        ),
        Request::Duplicates {
            project_dir,
            compiled,
            min_nodes,
            threshold,
            ..
        } => Output::document(
            parity_analysis::duplicates_with_schema(
                project_dir,
                compiled.as_deref(),
                *min_nodes,
                *threshold,
                schema,
            ),
            pretty,
        ),
        Request::InferSchema {
            project_dir,
            compiled,
            ..
        } => Output::document(
            infer_schema::infer_schema_with_schema(project_dir, compiled.as_deref(), schema),
            pretty,
        ),
        Request::Usage { files } => Output::document(usage_input::usage(files), pretty),
        Request::RepeatedWork {
            project_dir,
            compiled,
            min_nodes,
            similarity,
            min_readers,
            jobs,
            ..
        } => Output::document(
            repeated_work::repeated_work_with_schema(
                project_dir,
                compiled.as_deref(),
                *min_nodes,
                *similarity,
                *min_readers,
                jobs.as_ref(),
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
            min_coverage,
            scope,
            ..
        } => Output::document(
            parity_analysis::overlap_with_schema(
                project_dir,
                compiled.as_deref(),
                model.as_deref(),
                sql.as_deref(),
                assume_grain,
                *min_coverage,
                scope,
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
            min_coverage,
            scope,
            ..
        } => Output::document(
            parity_analysis::rollups_with_schema(
                project_dir,
                compiled.as_deref(),
                model.as_deref(),
                sql.as_deref(),
                mappings,
                assume_grain,
                *min_coverage,
                scope,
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
            admission,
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
                admission,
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
            mapping,
            ..
        } => Output::document(
            semantic_parity::load_known_opt(
                known_differences.as_deref(),
                old_model.as_deref(),
                new_model.as_deref(),
            )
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
                    mapping,
                    schema,
                )
            }),
            pretty,
        ),
        Request::FingerprintSql {
            project_dir,
            compiled,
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
            scope,
            ..
        } => Output::document(
            parity_analysis::fingerprint_sql_with_schema(
                project_dir.as_deref(),
                compiled.as_deref(),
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
                scope,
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
            data,
        } => Output::document(
            parity_analysis::join_order_with(
                sql,
                stats.as_deref(),
                stats_json.as_deref(),
                data,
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
            changing_tables,
            facts,
            timeout_seconds,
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
                changing_tables,
                facts,
                *timeout_seconds,
                schema,
            ),
            pretty,
        ),
        Request::CiCheck {
            base,
            head,
            base_compiled,
            head_compiled,
            repo,
            fail_on_unproven,
            details,
            ..
        } => Output::document(
            parity_analysis::ci_check_with_schema(
                base,
                head,
                base_compiled.as_deref(),
                head_compiled.as_deref(),
                repo.as_deref(),
                *fail_on_unproven,
                details,
                schema,
            ),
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
            admission,
            same_tie_breaking,
            migrate_assertions,
            usage,
            allow_delete,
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
                admission,
                *same_tie_breaking,
                &parity_analysis::ConsolidateFollowUpArgs {
                    migrate_assertions: *migrate_assertions,
                    usage: usage.clone(),
                    allow_delete: allow_delete.clone(),
                },
            ),
            pretty,
        ),
        Request::ProveModels {
            project_dir, args, ..
        } => Output::document(
            prove_models::prove_models_with_schema(project_dir, args, schema),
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
            tiers,
            near_duplicates,
            proofs,
            schedules,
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
                *tiers,
                *near_duplicates,
                proofs,
                schedules.as_ref(),
                schema,
            ),
            pretty,
        ),
        Request::Minimize {
            tables,
            tables_json,
            compiled,
            protect,
            factor,
            lower_score_only,
            max_seconds,
            max_steps,
            timeout_seconds,
            work_budget,
            proof_cache,
            max_sql_bytes,
            admit,
            same_tie_breaking,
            congruence,
            rules,
            resume,
            ..
        } => Output::document(
            parity_analysis::minimize_with_schema(
                tables.as_deref(),
                tables_json.as_deref(),
                compiled.as_deref(),
                protect,
                *factor,
                *lower_score_only,
                *max_seconds,
                *max_steps,
                *timeout_seconds,
                &parity_analysis::MinimizeLimits {
                    work_budget: *work_budget,
                    proof_cache: proof_cache.clone(),
                    admit: *admit,
                    same_tie_breaking: *same_tie_breaking,
                    congruence: *congruence,
                    resume: resume.clone(),
                },
                *max_sql_bytes,
                rules,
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
            admission,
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
                    admission: admission.clone(),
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
            static_limits,
            inputs,
            ..
        } => Output::document(
            parity_analysis::advisor_with_schema(
                project_dir,
                compiled.as_deref(),
                jobs.as_ref(),
                sizes.as_deref(),
                *refresh_per_day,
                *days,
                *budget_bytes,
                *limit,
                static_limits,
                inputs,
                schema,
            ),
            pretty,
        ),
        Request::MetricDefinition {
            project_dir,
            compiled,
            model,
            column,
            branches,
            assume_grain,
            ..
        } => Output::document(
            parity_analysis::metric_definition_with_schema(
                project_dir,
                compiled.as_deref(),
                model.as_deref(),
                column.as_deref(),
                *branches,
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
            facts,
            ..
        } => {
            let result = parity_analysis::metric_diff_with_schema(
                project_dir,
                compiled.as_deref(),
                left,
                right,
                assume_grain,
                facts,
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
            malloy,
            usage,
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
                    malloy: malloy.clone(),
                    usage: usage.clone(),
                    config: config.as_ref().map(|c| c.settings.metrics.clone()),
                },
                schema,
            ),
            pretty,
        ),
        Request::MetricProof {
            project_dir,
            compiled,
            left,
            right,
            assume_grain,
            top,
            tolerance,
            snapshot,
            timeout_seconds,
            search,
            ..
        } => Output::document(
            parity_analysis::metric_proof_with_schema(
                project_dir,
                compiled.as_deref(),
                left,
                right,
                assume_grain,
                *top,
                tolerance.as_deref(),
                snapshot.as_deref(),
                *timeout_seconds,
                *search,
                schema,
            ),
            pretty,
        ),
        Request::MetricConsistency {
            project_dir,
            compiled,
            params,
            format,
            json_link,
            ..
        } => {
            if let Some(link) = json_link {
                let checked = if *format == ConsistencyFormat::Markdown {
                    parity_analysis::check_json_link(link)
                } else {
                    Err(CliError::new(
                        ErrorKind::BadArguments,
                        "--json-link is for --format markdown",
                    ))
                };
                if let Err(e) = checked {
                    return Output::error(&e, pretty);
                }
            }
            match parity_analysis::metric_consistency_with_schema(
                project_dir,
                compiled.as_deref(),
                params,
                schema,
            ) {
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
            compiled,
            params,
            ..
        } => Output::document(
            parity_analysis::metric_acknowledge_with_schema(
                project_dir,
                compiled.as_deref(),
                params,
                schema,
            ),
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
            compiled,
            job_lineage,
            mapping,
            window_start,
            window_end,
            examples,
            ..
        } => Output::document(
            parity_analysis::job_lineage_compare_with_schema(
                project_dir,
                compiled.as_deref(),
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
            dry_run,
            ..
        } => match baseline::baseline_update_with_schema(
            scoring,
            baseline,
            *accept_regressions,
            *dry_run,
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
            base,
            head,
            args,
            max_seconds,
            ..
        } => Output::document(
            stack::verify_with_schema(base, head, args, *max_seconds, schema),
            pretty,
        ),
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
        Request::PlanRefactor { project, args, .. } => Output::document(
            stack::plan_refactor_with_schema(project, args, schema),
            pretty,
        ),
        Request::SuggestTests { project, args, .. } => Output::document(
            suggest_tests::suggest_tests_with_schema(project, args, schema),
            pretty,
        ),
        Request::SharedCore { project, args, .. } => Output::document(
            shared_core::shared_core_with_schema(project, args, schema),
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

//! Reports over one loaded Dataform project that wrap a single library analysis: expression
//! search, definition conflicts, policy tags, the boundary file, shared-logic proposals, filter
//! pushdown proposals and the report-to-Malloy map.
//!
//! Every function takes a [`ProjectSource`] and returns the analysis with what the loader could
//! not read (`unread`) and how the actions were resolved (`resolution`). Nothing is written and
//! nothing outside the paths given is read.

use std::path::{Path, PathBuf};

use kumosql_analysis::expression_search::{self, Group, Ladder};
use kumosql_analysis::report_map::ReportMapError;
use kumosql_analysis::shared_logic::{propose_shared_logic, SharedLogicOptions};
use kumosql_pipeline::actions::{read_gaps, ActionUnknown};
use kumosql_pipeline::boundary::{build_boundary, read_boundary_file};
use kumosql_pipeline::definition_conflicts::{self, read_malloy_folders, PipelineProfiles};
use kumosql_pipeline::impact::ChangeKind;
use kumosql_pipeline::{InputResolution, ObservedRead, Pipeline, SchemaFile};
use kumosql_refactor::report_mapping::{
    report_mapping, ReportMapping, ReportMappingError, ReportMappingOptions, DEFAULT_PROOF_TIMEOUT,
};
use kumosql_rewrite::filter_pushdown::find_upstream_filter_proposals;
use serde::Serialize;
use serde_json::{json, Value};

use crate::parity_analysis::{bad_args, bad_input};
use crate::{
    display_name, load_project_with, require_dir, require_file, CliError, Command, Envelope,
    FloatArg, Output,
};

/// The project a report reads.
#[derive(Debug, Clone, Copy)]
pub struct ProjectSource<'a> {
    /// The Dataform project folder.
    pub project_dir: &'a Path,
    /// A compiled Dataform graph (`dataform compile --json`) for it.
    pub compiled: Option<&'a Path>,
    /// Table schemas for tables the project does not declare.
    pub schema: Option<&'a SchemaFile>,
}

impl ProjectSource<'_> {
    pub(crate) fn load(&self) -> Result<Pipeline, CliError> {
        load_project_with(self.project_dir, self.schema, self.compiled)
    }
}

/// A project report: the analysis, then what could not be read.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProjectReportOutput<T: Serialize> {
    #[serde(flatten)]
    pub report: T,
    /// Files, folders and configs of the project that could not be read.
    pub unread: Vec<ActionUnknown>,
    /// How many actions were resolved from a compiled graph and how many from raw files.
    pub resolution: InputResolution,
}

type ProjectResult<T> = Result<Envelope<ProjectReportOutput<T>>, CliError>;

pub(crate) fn document<T: Serialize>(
    command: Command,
    pipeline: &Pipeline,
    report: T,
) -> ProjectResult<T> {
    Ok(Envelope::new(
        command,
        ProjectReportOutput {
            report,
            unread: read_gaps(pipeline),
            resolution: pipeline.input_resolution(),
        },
    ))
}

/// The key of a model or declared source named by the caller.
pub(crate) fn known_table(pipeline: &Pipeline, name: &str) -> Result<String, CliError> {
    pipeline
        .resolve(name)
        .filter(|k| pipeline.models.contains_key(k) || pipeline.sources.contains_key(k))
        .ok_or_else(|| bad_args(format!("`{name}` is not a table of the project")))
}

/// The table reads of job history exports: they count as readers outside the project's own SQL.
pub(crate) fn job_reads(paths: &[PathBuf]) -> Result<Vec<ObservedRead>, CliError> {
    let mut reads = Vec::new();
    for path in paths {
        require_file(path, "jobs file")?;
        // The row that failed may hold SQL or a principal, so its text stays out of the message.
        let invalid = || {
            bad_input(format!(
                "the jobs file {} could not be read as job history records",
                display_name(path)
            ))
        };
        for row in kumosql_refactor::costs::read_job_records(path).map_err(|_| invalid())? {
            reads.push(ObservedRead::from_json(&row).map_err(|_| invalid())?);
        }
    }
    Ok(reads)
}

// ------------------------------------------------------------------------ find-expression

/// One place of the project that computes the expression.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExpressionCopy {
    pub model: String,
    /// `column n`, `WHERE`, `JOIN ON`, `HAVING`, `QUALIFY` or `GROUP BY`, with ` in cte x` for a
    /// nested select.
    pub place: String,
    pub text: Option<String>,
}

/// One branch of a `CASE`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExpressionBranch {
    pub when: String,
    pub then: String,
}

/// The branches of a `CASE`, in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExpressionLadder {
    pub branches: Vec<ExpressionBranch>,
    pub default: String,
}

/// Copies that are the same after normalization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExpressionVariant {
    /// `same`, or for a related `CASE`: `partial`, `extends` or `overlap`.
    pub relation: String,
    /// Whether these copies are exactly the expression searched for.
    pub same_as_yours: bool,
    pub text: Option<String>,
    pub ladder: Option<ExpressionLadder>,
    /// What differs, one sentence each.
    pub differs: Vec<String>,
    pub models: Vec<String>,
    pub copies: Vec<ExpressionCopy>,
}

/// A model whose expressions could not be searched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NotSearched {
    pub model: String,
    pub reason: String,
}

/// `kumosql find-expression`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FindExpressionReport {
    /// The expression after normalization: what copies are compared by.
    pub normalized: String,
    pub models_searched: usize,
    /// The same computation, or the same shape with other constants; most copies first.
    pub variants: Vec<ExpressionVariant>,
    /// `CASE` expressions that contain, extend or overlap the one searched for.
    pub related: Vec<ExpressionVariant>,
    /// The expression is not a `CASE` but holds one: copies with other branches are not found.
    pub nested_case: bool,
    /// Models that could not be searched, so a copy in them is not reported.
    pub not_searched: Vec<NotSearched>,
}

fn ladder(ladder: &Ladder) -> ExpressionLadder {
    ExpressionLadder {
        branches: ladder
            .branches
            .iter()
            .map(|b| ExpressionBranch {
                when: b.cond.clone(),
                then: b.result.clone(),
            })
            .collect(),
        default: ladder.default.clone(),
    }
}

fn variant(group: &Group) -> ExpressionVariant {
    ExpressionVariant {
        relation: group.relation.clone(),
        same_as_yours: group.same_as_yours,
        text: group.text.clone(),
        ladder: group.ladder.as_ref().map(ladder),
        differs: group.differs.clone(),
        models: group.models(),
        copies: group
            .copies
            .iter()
            .map(|c| ExpressionCopy {
                model: c.model.clone(),
                place: c.place.clone(),
                text: c.text.clone(),
            })
            .collect(),
    }
}

/// Every place of the project that computes `expression`, whatever its aliases and layout, and
/// the variants that differ in a constant or a `CASE` branch.
pub fn find_expression(
    project: &ProjectSource<'_>,
    expression: &str,
) -> ProjectResult<FindExpressionReport> {
    let pipeline = project.load()?;
    let index = expression_search::build_index(&pipeline, None);
    let query = expression_search::prepare(&index, expression).map_err(|e| {
        // The library's hints name MCP arguments; here the input is always `--expression`.
        bad_args(e.0.split(';').next().unwrap_or_default())
    })?;
    let found = expression_search::search(&index, &query);
    let mut not_searched: Vec<NotSearched> = index
        .unread
        .iter()
        .map(|(model, reason)| NotSearched {
            model: model.clone(),
            reason: reason.clone(),
        })
        .collect();
    not_searched.extend(index.scripts.iter().map(|model| NotSearched {
        model: model.clone(),
        reason: "a script, not a single query".into(),
    }));
    let report = FindExpressionReport {
        normalized: found.query.canonical.clone(),
        models_searched: index.models_searched,
        variants: found.variants.iter().map(variant).collect(),
        related: found.others.iter().map(variant).collect(),
        nested_case: found.query.nested_case,
        not_searched,
    };
    document(Command::FindExpression, &pipeline, report)
}

// ------------------------------------------------------------------------ definition-conflicts

/// Options of [`definition_conflicts`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct DefinitionConflictOptions {
    /// Folders of `.malloy` files whose dimensions and measures are compared too.
    pub malloy: Vec<PathBuf>,
    /// Only these terms; each is reported even when its definitions agree.
    pub terms: Vec<String>,
    /// Compare keys and housekeeping columns (`id`, `created_at`) as well.
    pub include_keys: bool,
    /// Compare names that differ in a unit or total affix (`revenue`, `total_revenue_usd`).
    pub variants: bool,
    /// At most this many conflicts are listed; the counts cover all of them.
    pub limit: Option<usize>,
    /// The folder of the saved equivalences and crosswalk. `None`: none are read.
    pub data_dir: Option<PathBuf>,
}

/// `kumosql definition-conflicts`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DefinitionConflictsReport {
    pub counts: Value,
    /// Terms with two or more definitions, computed ones first.
    pub conflicts: Vec<Value>,
    /// Conflicts beyond `limit`.
    pub conflicts_omitted: usize,
    /// With `terms`: each of those terms the project defines, conflicting or not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terms: Option<Vec<Value>>,
    /// Malloy files, sources and fields that could not be read.
    pub not_compared: Vec<Value>,
}

/// Business terms (output column names, Malloy dimensions and measures) that mean different
/// things in different tables.
pub fn definition_conflicts(
    project: &ProjectSource<'_>,
    options: &DefinitionConflictOptions,
) -> ProjectResult<DefinitionConflictsReport> {
    for folder in &options.malloy {
        require_dir(folder, "Malloy folder")?;
    }
    if let Some(dir) = &options.data_dir {
        require_dir(dir, "crosswalk folder")?;
    }
    let pipeline = project.load()?;
    let folders: Vec<&Path> = options.malloy.iter().map(PathBuf::as_path).collect();
    let (sources, mut unknown) = read_malloy_folders(&folders);
    let found = definition_conflicts::check_project(
        &pipeline,
        &PipelineProfiles::new(&pipeline, Default::default()),
        &sources,
        &definition_conflicts::Options {
            include_keys: options.include_keys,
            variants: options.variants,
            equivalences: options
                .data_dir
                .as_deref()
                .map(kumosql_analysis::equivalences::load_all)
                .unwrap_or_default()
                .iter()
                .map(|e| e.to_json())
                .collect(),
            only: (!options.terms.is_empty()).then(|| options.terms.clone()),
        },
    );
    unknown.extend(found.unknown.iter().cloned());
    let conflicts = found.conflicts();
    let shown = options
        .limit
        .unwrap_or(conflicts.len())
        .min(conflicts.len());
    let report = DefinitionConflictsReport {
        counts: found.counts(),
        conflicts: conflicts[..shown].iter().map(|t| t.to_json()).collect(),
        conflicts_omitted: conflicts.len() - shown,
        terms: (!options.terms.is_empty())
            .then(|| found.terms.values().map(|t| t.to_json()).collect()),
        not_compared: unknown
            .into_iter()
            .map(|(what, reason)| json!({"what": what, "reason": reason}))
            .collect(),
    };
    document(Command::DefinitionConflicts, &pipeline, report)
}

// ------------------------------------------------------------------------ policy-tags

/// The policy tags one column or nested field declares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ColumnTags {
    /// `payload.x`; a path ending in `*` stands for every field of a computed block.
    pub column: String,
    pub tags: Vec<String>,
    /// Why some or all of the tags could not be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unresolved: Option<String>,
}

/// The declarations of one model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelPolicyTags {
    pub model: String,
    pub file: Option<String>,
    pub columns: Vec<ColumnTags>,
}

/// Counts of [`PolicyTagsReport`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct PolicyTagsSummary {
    pub models_with_tags: usize,
    pub columns: usize,
    pub distinct_tags: usize,
    pub unresolved: usize,
}

/// `kumosql policy-tags`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PolicyTagsReport {
    pub models: Vec<ModelPolicyTags>,
    pub summary: PolicyTagsSummary,
}

/// The `bigqueryPolicyTags` the project declares, per column and nested field. These are
/// declarations: nothing says BigQuery enforces them, and derived columns do not inherit them.
/// `models` keeps only those tables (empty: all).
pub fn policy_tags(
    project: &ProjectSource<'_>,
    models: &[String],
) -> ProjectResult<PolicyTagsReport> {
    let pipeline = project.load()?;
    let wanted = models
        .iter()
        .map(|name| known_table(&pipeline, name))
        .collect::<Result<Vec<_>, _>>()?;
    let mut summary = PolicyTagsSummary::default();
    let mut distinct = std::collections::BTreeSet::new();
    let mut found = Vec::new();
    for (key, model) in &pipeline.models {
        if model.policy_tags.is_empty() || !(wanted.is_empty() || wanted.contains(key)) {
            continue;
        }
        summary.models_with_tags += 1;
        summary.columns += model.policy_tags.len();
        summary.unresolved += model
            .policy_tags
            .iter()
            .filter(|c| !c.is_complete())
            .count();
        distinct.extend(model.policy_tags.iter().flat_map(|c| &c.tags));
        found.push(ModelPolicyTags {
            model: key.clone(),
            file: model.path.clone(),
            columns: model
                .policy_tags
                .iter()
                .map(|c| ColumnTags {
                    column: c.dotted_path(),
                    tags: c.tags.clone(),
                    unresolved: c.unresolved.clone(),
                })
                .collect(),
        });
    }
    summary.distinct_tags = distinct.len();
    let report = PolicyTagsReport {
        models: found,
        summary,
    };
    document(Command::PolicyTags, &pipeline, report)
}

// ------------------------------------------------------------------------ boundary

/// `kumosql boundary`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BoundaryReport {
    /// Jobs outside the project that build a declared source, with the columns traced.
    pub producers: Vec<Value>,
    /// Readers outside the project and the tables each reads.
    pub consumers: Vec<Value>,
    pub note: String,
    /// With `table`: who outside the project reads it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub table: Option<Value>,
}

/// Who builds the project's sources and who reads its tables outside the repository, from a
/// boundary file. With `table` (and `column`), the outside readers of that table or column.
pub fn boundary(
    project: &ProjectSource<'_>,
    boundary_file: &Path,
    table: Option<&str>,
    column: Option<&str>,
) -> ProjectResult<BoundaryReport> {
    if column.is_some() && table.is_none() {
        return Err(bad_args("--column needs --table"));
    }
    require_file(boundary_file, "boundary file")?;
    let invalid = |e: kumosql_pipeline::error::PipelineError| bad_input(e.to_string());
    let spec = read_boundary_file(boundary_file).map_err(invalid)?;
    let pipeline = project.load()?;
    let boundary = build_boundary(spec, &pipeline).map_err(invalid)?;
    let table = table
        .map(|name| {
            let key = known_table(&pipeline, name)?;
            let kind = match column {
                Some(_) => ChangeKind::DropColumn,
                None => ChangeKind::DropTable,
            };
            let mut section = boundary.assess_section(&pipeline, kind, &key, column);
            section["table"] = json!(key);
            section["column"] = json!(column);
            Ok::<_, CliError>(section)
        })
        .transpose()?;
    let mut section = boundary.report_section(&pipeline);
    let mut list = |name: &str| match section[name].take() {
        Value::Array(items) => items,
        _ => Vec::new(),
    };
    let report = BoundaryReport {
        producers: list("producers"),
        consumers: list("consumers"),
        note: section["note"].as_str().unwrap_or_default().to_string(),
        table: pipeline.restore_masked(table),
    };
    let report = BoundaryReport {
        producers: pipeline.restore_masked(report.producers),
        consumers: pipeline.restore_masked(report.consumers),
        ..report
    };
    document(Command::Boundary, &pipeline, report)
}

// ------------------------------------------------------------------------ shared-logic

/// Options of [`shared_logic`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SharedLogicArgs {
    /// Job history exports whose reads count as consumers.
    pub jobs: Vec<PathBuf>,
    /// The smallest SELECT compared, in syntax nodes.
    pub min_nodes: usize,
    /// How similar two SELECTs must be for a near-duplicate cluster (0 to 1).
    pub threshold: FloatArg,
    /// Prove each edited model equal to the original.
    pub verify: bool,
    /// At most this many proposals, largest first, are verified.
    pub verify_limit: usize,
}

/// Counts of [`SharedLogicReport`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct SharedLogicSummary {
    pub proposals: usize,
    /// Proposals every edited model of which is proven or unchanged.
    pub ready: usize,
}

/// `kumosql shared-logic`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SharedLogicReport {
    pub proposals: Vec<Value>,
    pub summary: SharedLogicSummary,
}

/// SELECTs repeated, exactly or nearly, across models, each as a proposed shared model with the
/// copies to replace, everything that reads them and the proof of each edit.
pub fn shared_logic(
    project: &ProjectSource<'_>,
    args: &SharedLogicArgs,
) -> ProjectResult<SharedLogicReport> {
    if args.min_nodes < 1 {
        return Err(bad_args("--min-nodes must be at least 1"));
    }
    if !(0.0..=1.0).contains(&args.threshold.get()) {
        return Err(bad_args("--threshold must be between 0 and 1"));
    }
    let reads = job_reads(&args.jobs)?;
    let pipeline = project.load()?;
    let found = propose_shared_logic(
        &pipeline,
        &reads,
        &SharedLogicOptions {
            min_nodes: args.min_nodes,
            threshold: args.threshold.get(),
            verify: args.verify,
            verify_limit: args.verify_limit,
        },
    );
    let report = SharedLogicReport {
        summary: SharedLogicSummary {
            proposals: found.len(),
            ready: found.iter().filter(|p| p.ready()).count(),
        },
        proposals: found
            .iter()
            .map(|p| pipeline.restore_masked_finding(p.to_json()))
            .collect(),
    };
    document(Command::SharedLogic, &pipeline, report)
}

// ------------------------------------------------------------------------ filter-pushdown

/// `kumosql filter-pushdown`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FilterPushdownReport {
    /// Filters every consumer of a model applies, to move into the model. Advice, never proven.
    pub proposals: Vec<Value>,
    /// Models with consumers that got no proposal, and why.
    pub refusals: Vec<Value>,
}

/// Filters that every reader of a model applies, so the model could apply them once.
pub fn filter_pushdown(
    project: &ProjectSource<'_>,
    jobs: &[PathBuf],
) -> ProjectResult<FilterPushdownReport> {
    let reads = job_reads(jobs)?;
    let pipeline = project.load()?;
    let found = find_upstream_filter_proposals(&pipeline, &reads);
    let report = FilterPushdownReport {
        proposals: pipeline.restore_masked(found.proposals.iter().map(|p| p.to_json()).collect()),
        refusals: pipeline.restore_masked(found.refusals.iter().map(|r| r.to_json()).collect()),
    };
    document(Command::FilterPushdown, &pipeline, report)
}

// ------------------------------------------------------------------------ report-map

/// Map each output column of the SQL report `report` onto the fields of a Malloy model, and say
/// what to do with the answer: the draft query compiled as `serve` does, one read-only query that
/// compares the report with it, and next steps ([`kumosql_refactor::report_mapping`]). `models`
/// defaults to `semantic.models` of `kumosql.yaml`. Nothing is run or written.
pub fn report_map(
    project: &ProjectSource<'_>,
    report: &str,
    models: Option<&Path>,
    top: usize,
) -> ProjectResult<ReportMapping> {
    let configured;
    let models = match models {
        Some(dir) => dir,
        None => {
            configured = crate::project_scan::configured_semantic().models;
            configured.as_deref().ok_or_else(|| {
                bad_args(
                    "give the Malloy model folder with --models or semantic.models in kumosql.yaml",
                )
            })?
        }
    };
    require_dir(models, "models folder")?;
    let pipeline = project.load()?;
    let ignore = crate::project_scan::configured_malloy_ignore();
    let options = ReportMappingOptions {
        top,
        schema: project.schema,
        malloy_ignore: &ignore,
        proof_timeout: DEFAULT_PROOF_TIMEOUT,
    };
    let mapped = report_mapping(&pipeline, report, models, &options).map_err(|e| match e {
        ReportMappingError::Map(ReportMapError::ZeroTop) => bad_args("--top must be at least 1"),
        ReportMappingError::Map(ReportMapError::NoColumns(_)) | ReportMappingError::NoSources => {
            bad_input(e.to_string())
        }
        ReportMappingError::Map(ReportMapError::UnknownModel(_) | ReportMapError::NotAQuery(_)) => {
            bad_args(e.to_string())
        }
    })?;
    document(
        Command::ReportMap,
        &pipeline,
        pipeline.restore_masked(mapped),
    )
}

// ------------------------------------------------------------------------ request

/// Which report of a [`ProjectReportRequest`] to run.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ProjectReport {
    /// [`find_expression`].
    FindExpression { expression: String },
    /// [`definition_conflicts`].
    DefinitionConflicts(DefinitionConflictOptions),
    /// [`policy_tags`].
    PolicyTags { models: Vec<String> },
    /// [`boundary`].
    Boundary {
        boundary: PathBuf,
        table: Option<String>,
        column: Option<String>,
    },
    /// [`shared_logic`].
    SharedLogic(SharedLogicArgs),
    /// [`filter_pushdown`].
    FilterPushdown { jobs: Vec<PathBuf> },
    /// [`report_map`].
    ReportMap {
        report: String,
        models: Option<PathBuf>,
        top: usize,
    },
    /// [`crate::equivalence_suggest`].
    EquivalenceSuggest(crate::EquivalenceSuggestArgs),
    /// [`crate::table_usage`].
    TableUsage { jobs: PathBuf, tables: Vec<String> },
    /// [`crate::workload_report`].
    Workload(crate::WorkloadArgs),
    /// [`crate::model_costs`].
    ModelCosts(crate::ModelCostsArgs),
    /// [`crate::measured_savings`].
    MeasuredSavings(crate::MeasuredSavingsArgs),
    /// [`crate::fd_contracts`].
    FdContracts(crate::FdContractsArgs),
    /// [`crate::stand_ins`].
    StandIns(crate::StandInsArgs),
    /// [`crate::semantic_coverage`].
    SemanticCoverage(crate::SemanticCoverageArgs),
}

/// One report over one project folder.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProjectReportRequest {
    pub project_dir: PathBuf,
    /// A compiled Dataform graph for `project_dir`.
    pub compiled: Option<PathBuf>,
    pub schema: Option<PathBuf>,
    pub report: ProjectReport,
}

impl ProjectReportRequest {
    pub(crate) fn run(&self, schema: Option<&SchemaFile>, pretty: bool) -> Output {
        let project = ProjectSource {
            project_dir: &self.project_dir,
            compiled: self.compiled.as_deref(),
            schema,
        };
        match &self.report {
            ProjectReport::FindExpression { expression } => {
                Output::document(find_expression(&project, expression), pretty)
            }
            ProjectReport::DefinitionConflicts(options) => {
                Output::document(definition_conflicts(&project, options), pretty)
            }
            ProjectReport::PolicyTags { models } => {
                Output::document(policy_tags(&project, models), pretty)
            }
            ProjectReport::Boundary {
                boundary: file,
                table,
                column,
            } => Output::document(
                boundary(&project, file, table.as_deref(), column.as_deref()),
                pretty,
            ),
            ProjectReport::SharedLogic(args) => {
                Output::document(shared_logic(&project, args), pretty)
            }
            ProjectReport::FilterPushdown { jobs } => {
                Output::document(filter_pushdown(&project, jobs), pretty)
            }
            ProjectReport::ReportMap {
                report,
                models,
                top,
            } => Output::document(
                report_map(&project, report, models.as_deref(), *top),
                pretty,
            ),
            ProjectReport::EquivalenceSuggest(args) => {
                Output::document(crate::equivalence_suggest(&project, args), pretty)
            }
            ProjectReport::TableUsage { jobs, tables } => {
                Output::document(crate::table_usage(&project, jobs, tables), pretty)
            }
            ProjectReport::Workload(args) => {
                Output::document(crate::workload_report(&project, args), pretty)
            }
            ProjectReport::ModelCosts(args) => {
                Output::document(crate::model_costs(&project, args), pretty)
            }
            ProjectReport::MeasuredSavings(args) => crate::gates::gated(
                crate::measured_savings(&project, args),
                |r| &r.report.gates,
                pretty,
            ),
            ProjectReport::FdContracts(args) => crate::gates::gated(
                crate::fd_contracts(&project, args),
                |r| &r.report.gates,
                pretty,
            ),
            ProjectReport::StandIns(args) => crate::gates::gated(
                crate::stand_ins(&project, args),
                |r| &r.report.gates,
                pretty,
            ),
            ProjectReport::SemanticCoverage(args) => crate::gates::gated(
                crate::semantic_coverage(&project, args),
                |r| &r.report.gates,
                pretty,
            ),
        }
    }
}

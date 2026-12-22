//! Column lineage from a compiled graph, optionally extended with local job SQL.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use kumosql_pipeline::schema_infer::{column_lists, ColumnList};
use kumosql_pipeline::targeted::{
    all_edges, count_edges, targeted_lineage, EdgeCounts, EdgeDirection, LineageEdge, LineageFocus,
};
use kumosql_pipeline::writers::UntracedWriter;
use kumosql_pipeline::{
    decode_text, job_sql, load_compiled_graph_value, InputResolution, ObservedRead, Pipeline,
    RootSet, SchemaFile, TraceOptions,
};
use serde::Serialize;
use serde_json::Value;

use crate::{display_name, load_schema, require_file, CliError, Command, Envelope, ErrorKind};

/// The scheduled job step that writes a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JobWriter {
    pub job_id: String,
    pub step: u32,
}

/// The pipeline's column report and the coverage of its lineage analysis.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CompiledLineageOutput {
    /// One row per output column in node and column order, from `Pipeline::lineage_report`.
    pub column_lineage: Vec<Value>,
    /// Scheduled job writers keyed by the node they produce.
    pub node_identities: BTreeMap<String, JobWriter>,
    /// True when no compilation errors or pipeline gaps block lineage analysis.
    pub complete: bool,
    /// Pipeline gap counts by code, including informational gaps.
    pub gaps: BTreeMap<String, usize>,
    /// Where each gap is, with the reports it makes incomplete.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gap_details: Vec<GapDetail>,
    /// With jobs: what their inputs hold (`rows`, `scripts`) and what was left out (`dry_runs`,
    /// `failed`, `no_query_text`, `runs_folded`).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub jobs_read: BTreeMap<String, usize>,
    /// How many actions of the graph were resolved from it (every one, here).
    pub resolution: InputResolution,
    /// Where each source table's column list came from (declared, a warehouse snapshot, or
    /// inferred from usage, which is never complete and never expands a `*`).
    pub column_lists: Vec<ColumnList>,
    /// With `--model`: what was asked about and how much of the project was analyzed to answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<LineageTargetInfo>,
    /// With `--model`, or `--summary` or `--format ndjson`: one entry per hop of column lineage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edges: Option<Vec<Value>>,
    /// With `--summary`: the counts of the edges (and no edges or rows).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<LineageSummary>,
    /// With `--table-statuses`: what produces each table the project references, or why nothing
    /// loaded does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub table_statuses: Option<Vec<Value>>,
    /// With `--writers`: every job statement that writes one table.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub writers: Option<LineageWriters>,
}

/// Something the analysis could not see, and where.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GapDetail {
    /// The model, table or file.
    pub asset: String,
    /// The key of the count in `gaps`.
    pub code: String,
    /// Whether it makes the views of `effect` incomplete.
    pub blocking: bool,
    /// `graph`, `lineage`, `impact` or `dead_columns`.
    pub effect: Vec<String>,
}

impl From<&kumosql_pipeline::Gap> for GapDetail {
    fn from(gap: &kumosql_pipeline::Gap) -> Self {
        // the message may quote SQL
        let kumosql_pipeline::Gap {
            asset,
            code,
            blocking,
            effect,
            kind: _,
            message: _,
            origin: _,
        } = gap;
        Self {
            asset: asset.clone(),
            code: code.clone(),
            blocking: *blocking,
            effect: if *blocking {
                effect.clone()
            } else {
                Vec::new()
            },
        }
    }
}

/// The job statements that write one table, each with its own column lineage.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LineageWriters {
    pub table: String,
    /// Every known writer: traced, untraced, and the project's own model when it was kept.
    pub writers_total: usize,
    pub writers_traced: usize,
    /// Whether every known writer is traced.
    pub complete: bool,
    /// The project's own model, when it builds the table.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kept_model: Option<String>,
    /// One row per traced writer and column it writes.
    pub columns: Vec<Value>,
    /// The writers that are not traced, with the reason.
    pub untraced: Vec<UntracedWriter>,
}

/// What a targeted lineage query asked about, and what it cost.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LineageTargetInfo {
    /// The resolved key of the model.
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub depth: Option<usize>,
    /// Models within the depth above the model, nearest first.
    pub upstream_models: Vec<String>,
    /// Models within the depth below the model, nearest first.
    pub downstream_models: Vec<String>,
    /// Models in the project.
    pub models_total: usize,
    /// Models whose columns were traced to answer (the neighborhood and what it needs to resolve).
    pub models_analyzed: usize,
}

/// Counts of column lineage edges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LineageSummary {
    /// Edges that feed the model (every edge of the graph without `--model`).
    pub upstream: EdgeCounts,
    /// Edges built from the model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub downstream: Option<EdgeCounts>,
}

/// How a report with records is written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
pub enum RecordFormat {
    /// One JSON document.
    #[default]
    Json,
    /// One JSON object per line, one line per edge.
    Ndjson,
}

/// What `lineage` shows of a compiled graph: all of it, or the neighborhood of one model.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineageView {
    /// A model (or declared source) to limit the report to.
    pub model: Option<String>,
    /// One output column of the model.
    pub column: Option<String>,
    /// Hops above and below the model; unlimited when `None`.
    pub depth: Option<usize>,
    /// Counts only.
    pub summary: bool,
    pub format: RecordFormat,
    /// Tables a trace is meant to end at: names, or patterns such as `proj.raw.*`. A trace that
    /// ends at any other table that nothing loaded writes and nothing declares is incomplete.
    pub roots: Vec<String>,
    /// Report what produces each table.
    pub table_statuses: bool,
    /// A table whose job writers to report.
    pub writers: Option<String>,
    /// Stored procedures the jobs call and define nowhere: `.sql` files or folders with their
    /// `CREATE PROCEDURE` statements, or `INFORMATION_SCHEMA.ROUTINES` exports.
    pub procedures: Vec<PathBuf>,
}

impl LineageView {
    fn check(&self, jobs: bool) -> Result<(), CliError> {
        if self.model.is_none() && (self.column.is_some() || self.depth.is_some()) {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "--column and --depth need --model",
            ));
        }
        if self.model.as_deref().is_some_and(|m| m.trim().is_empty())
            || self.column.as_deref().is_some_and(|c| c.trim().is_empty())
        {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "--model and --column must name something",
            ));
        }
        if self.summary && self.format == RecordFormat::Ndjson {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "--summary prints one document of counts; it cannot be combined with --format ndjson",
            ));
        }
        if self.format == RecordFormat::Ndjson && (self.table_statuses || self.writers.is_some()) {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "--format ndjson prints edges only; it cannot be combined with --table-statuses or --writers",
            ));
        }
        if !self.roots.is_empty()
            && !self.table_statuses
            && (self.summary || self.format == RecordFormat::Ndjson)
        {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "--root changes the rows and --table-statuses; --summary and --format ndjson leave both out",
            ));
        }
        if self.writers.is_some() && !jobs {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "--writers needs --jobs",
            ));
        }
        if !self.procedures.is_empty() && !jobs {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "--procedures needs --jobs",
            ));
        }
        Ok(())
    }
}

fn read_graph(path: &Path, schema: Option<&SchemaFile>) -> Result<Pipeline, CliError> {
    require_file(path, "--compiled-graph file")?;
    let bytes = kumosql_pipeline::fs_paths::read(path).map_err(|_| {
        CliError::new(
            ErrorKind::NotReadable,
            format!("--compiled-graph {} could not be read", display_name(path)),
        )
    })?;
    let invalid = || crate::not_a_graph("--compiled-graph", path);
    let graph: Value = serde_json::from_str(&decode_text(&bytes)).map_err(|_| invalid())?;
    let graph = crate::with_actions(graph, "--compiled-graph", path)?;
    let mut pipeline = load_compiled_graph_value(&graph, schema.map(SchemaFile::to_source_schema))
        .map_err(|_| invalid())?;
    crate::project_scan::add_functions(&mut pipeline)?;
    Ok(pipeline)
}

/// Read a local Dataform compilation, optionally attaching a job export, manifest or job folder.
/// A manifest also reads the scripts it names. Report rows can include SQL expressions and filters.
pub fn compiled_lineage(
    compiled_graph: &Path,
    jobs: &[PathBuf],
    schema: Option<&Path>,
) -> Result<Envelope<CompiledLineageOutput>, CliError> {
    compiled_lineage_view(compiled_graph, jobs, schema, &LineageView::default())
}

/// [`compiled_lineage`] limited to the neighborhood of one model, or as counts or edge records.
pub fn compiled_lineage_view(
    compiled_graph: &Path,
    jobs: &[PathBuf],
    schema: Option<&Path>,
    view: &LineageView,
) -> Result<Envelope<CompiledLineageOutput>, CliError> {
    let schema = load_schema(schema).map_err(redact_schema_error)?;
    compiled_lineage_with_schema(compiled_graph, jobs, schema.as_ref(), view)
}

/// Schema errors here never name the file or echo its content.
pub(crate) fn redact_schema_error(error: CliError) -> CliError {
    if error.kind == ErrorKind::BadSchemaFile {
        CliError::new(error.kind, "--schema could not be read as a table schema")
    } else {
        error
    }
}

/// What the job inputs hold, added up: `rows`, `scripts`, and what was left out (`dry_runs`,
/// `failed`, `no_query_text`, `runs_folded`). A manifest only has `scripts`.
pub(crate) fn jobs_read(jobs: &[job_sql::JobSet]) -> BTreeMap<String, usize> {
    let mut read = BTreeMap::new();
    for (what, count) in jobs.iter().flat_map(|set| &set.summary) {
        *read.entry(what.clone()).or_default() += count;
    }
    for set in jobs.iter().filter(|set| set.summary.is_empty()) {
        *read.entry("scripts".into()).or_default() += set.scripts.len();
    }
    read
}

/// Extend a pipeline with the SQL of job history exports, manifests and job folders, and say
/// what was read ([`jobs_read`]).
/// A `CALL` is read as the body of the procedure, from the scripts or from `procedures`.
pub(crate) fn attach_jobs(
    pipeline: &Pipeline,
    paths: &[PathBuf],
    procedures: &[PathBuf],
) -> Result<(Pipeline, BTreeMap<String, usize>), CliError> {
    let procedures = crate::script_lineage::load_procedures(procedures)?;
    let jobs = paths
        .iter()
        .map(|path| read_jobs(path, "--jobs"))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((
        job_sql::with_jobs_and_procedures(pipeline, &jobs, &procedures),
        jobs_read(&jobs),
    ))
}

/// What a project's history adds: the extended pipeline, the recorded reads, what was read.
pub(crate) type RecordedJobs = (Pipeline, Vec<ObservedRead>, BTreeMap<String, usize>);

/// [`attach_jobs`], and the reads that the rows of a history export record. Rows that only name the
/// tables they read are enough here, with or without query text.
pub(crate) fn attach_recorded_jobs(
    pipeline: &Pipeline,
    paths: &[PathBuf],
    procedures: &[PathBuf],
) -> Result<RecordedJobs, CliError> {
    let procedures = crate::script_lineage::load_procedures(procedures)?;
    let mut reads = Vec::new();
    let mut jobs = Vec::new();
    for path in paths {
        let recorded = crate::job_history::recorded_reads(path);
        jobs.push(load_jobs(path, "--jobs", recorded.is_empty())?);
        reads.extend(recorded);
    }
    Ok((
        job_sql::with_jobs_and_procedures(pipeline, &jobs, &procedures),
        reads,
        jobs_read(&jobs),
    ))
}

/// The scripts of a job history export, manifest or job folder given with `flag`.
pub(crate) fn read_jobs(path: &Path, flag: &str) -> Result<job_sql::JobSet, CliError> {
    load_jobs(path, flag, true)
}

/// `needs_text`: a history none of whose rows has query text is an error.
fn load_jobs(path: &Path, flag: &str, needs_text: bool) -> Result<job_sql::JobSet, CliError> {
    if !path.is_dir() {
        require_file(path, &format!("{flag} input"))?;
    }
    // The underlying error may quote manifest values, SQL or script paths.
    let invalid = || {
        CliError::new(
            ErrorKind::BadInput,
            format!(
                "{flag} {} must be a job history with query text, a manifest or a job folder",
                display_name(path)
            ),
        )
    };
    let jobs = job_sql::load_job_sql(path).map_err(|err| match err.without_values() {
        Some(why) => CliError::new(ErrorKind::BadInput, format!("{flag}: {why}")),
        None => invalid(),
    })?;
    // History rows are permissive. An unrelated JSON object also parses as a row,
    // but cannot supply a writer. Empty exports and failed or dry runs are valid.
    let without_text = jobs.summary.get("no_query_text").is_some_and(|n| *n > 0);
    if needs_text && jobs.scripts.is_empty() && without_text {
        return Err(invalid());
    }
    Ok(jobs)
}

/// The jobs' writers of the nodes in `keep` (all of them when `None`).
fn identities(pipeline: &Pipeline, keep: Option<&BTreeSet<&str>>) -> BTreeMap<String, JobWriter> {
    pipeline
        .models
        .iter()
        .filter(|(key, _)| keep.is_none_or(|k| k.contains(key.as_str())))
        .filter_map(|(key, model)| {
            let writer = JobWriter {
                job_id: model.job_id.clone()?,
                step: model.job_step?,
            };
            Some((key.clone(), writer))
        })
        .collect()
}

fn not_found() -> CliError {
    CliError::new(
        ErrorKind::BadArguments,
        "--model or --column does not name a model or output column of the graph",
    )
}

pub(crate) fn compiled_lineage_with_schema(
    compiled_graph: &Path,
    jobs: &[PathBuf],
    schema: Option<&SchemaFile>,
    view: &LineageView,
) -> Result<Envelope<CompiledLineageOutput>, CliError> {
    view.check(!jobs.is_empty())?;
    report(read_graph(compiled_graph, schema)?, jobs, schema, view)
}

/// The same report over a raw Dataform project folder, whose SQL is read from its `.sqlx` files.
/// `compiled` is the project's compiled graph, when there is one: its SQL then replaces the raw
/// text of the actions it lists.
pub fn project_lineage(
    project_dir: &Path,
    compiled: Option<&Path>,
    jobs: &[PathBuf],
    schema: Option<&Path>,
    view: &LineageView,
) -> Result<Envelope<CompiledLineageOutput>, CliError> {
    let schema = load_schema(schema)?;
    project_lineage_with_schema(project_dir, compiled, jobs, schema.as_ref(), view)
}

pub(crate) fn project_lineage_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    jobs: &[PathBuf],
    schema: Option<&SchemaFile>,
    view: &LineageView,
) -> Result<Envelope<CompiledLineageOutput>, CliError> {
    view.check(!jobs.is_empty())?;
    let pipeline = crate::project_scan::load_project_with(project_dir, schema, compiled)?;
    report(pipeline, jobs, schema, view)
}

/// The job writers of the table `name`.
fn writers(pipeline: &Pipeline, name: &str) -> Result<LineageWriters, CliError> {
    let report = pipeline.table_writers(name).ok_or_else(|| {
        CliError::new(
            ErrorKind::BadArguments,
            "--writers names no table that the jobs of --jobs write",
        )
    })?;
    Ok(LineageWriters {
        writers_total: report.writers_total,
        writers_traced: report.writers_traced,
        complete: report.complete(),
        columns: report.rows(),
        table: report.table,
        kept_model: report.kept_model,
        untraced: report.untraced,
    })
}

fn report(
    mut pipeline: Pipeline,
    jobs: &[PathBuf],
    schema: Option<&SchemaFile>,
    view: &LineageView,
) -> Result<Envelope<CompiledLineageOutput>, CliError> {
    let resolution = pipeline.input_resolution();
    let mut read = BTreeMap::new();
    if !jobs.is_empty() {
        (pipeline, read) = attach_jobs(&pipeline, jobs, &view.procedures)?;
    }
    crate::project_scan::add_views(&mut pipeline)?;
    crate::project_scan::add_known_lineage(&mut pipeline)?;
    let records = view.format == RecordFormat::Ndjson;
    let json_edges = |edges: &[LineageEdge]| edges.iter().map(LineageEdge::to_json).collect();

    // The pipeline classifies compilation errors as informational. A failed compilation
    // can omit entire actions from the input, even when every supplied column traces.
    let errors = pipeline
        .diagnostics
        .iter()
        .filter(|d| d.code == "compilation_error")
        .count();
    let column_lists = column_lists(&pipeline, schema);

    let options = TraceOptions::new().with_roots(RootSet::from_patterns(&view.roots));
    let mut statuses = view
        .table_statuses
        .then(|| pipeline.table_statuses(&options.roots));
    let mut target = None;
    let mut edges = None;
    let mut summary = None;
    let mut rows: Option<Vec<Value>> = None;
    let mut node_identities = None;
    let mut coverage = None;
    if let Some(model) = &view.model {
        let focus = LineageFocus {
            model: model.clone(),
            column: view.column.clone(),
            depth: view.depth,
        };
        let answer = targeted_lineage(&pipeline, &focus).map_err(|_| not_found())?;
        let near: BTreeSet<&str> = std::iter::once(answer.model.as_str())
            .chain(answer.upstream_models.iter().map(String::as_str))
            .chain(answer.downstream_models.iter().map(String::as_str))
            .collect();
        node_identities = Some(identities(&pipeline, Some(&near)));
        if let Some(statuses) = &mut statuses {
            // The tables the model and its ancestors read are where its traces end.
            let above: BTreeSet<&str> = std::iter::once(answer.model.as_str())
                .chain(answer.upstream_models.iter().map(String::as_str))
                .collect();
            statuses.retain(|table, status| {
                near.contains(table.as_str())
                    || status.readers.iter().any(|r| above.contains(r.as_str()))
            });
        }
        if view.summary {
            summary = Some(LineageSummary {
                upstream: count_edges(&answer.edges, EdgeDirection::Upstream),
                downstream: Some(count_edges(&answer.edges, EdgeDirection::Downstream)),
            });
        } else {
            edges = Some(json_edges(&answer.edges));
            if !records {
                rows = Some(if view.roots.is_empty() {
                    answer.rows.clone()
                } else {
                    let key = |row: &Value| (row["node"].to_string(), row["column"].to_string());
                    let asked: BTreeSet<_> = answer.rows.iter().map(key).collect();
                    let mut all = pipeline.lineage_report_with(&options);
                    all.retain(|row| asked.contains(&key(row)));
                    all
                });
            }
        }
        target = Some(LineageTargetInfo {
            model: answer.model.clone(),
            column: answer.column.clone(),
            depth: answer.depth,
            upstream_models: answer.upstream_models.clone(),
            downstream_models: answer.downstream_models.clone(),
            models_total: answer.models_total,
            models_analyzed: answer.models_analyzed,
        });
        coverage = Some(answer.completeness);
    } else if view.summary || records {
        let all = all_edges(&pipeline);
        if view.summary {
            summary = Some(LineageSummary {
                upstream: count_edges(&all, EdgeDirection::Upstream),
                downstream: None,
            });
        } else {
            edges = Some(json_edges(&all));
        }
    }
    let untargeted = view.model.is_none();
    if untargeted && !view.summary && !records {
        rows = Some(if view.roots.is_empty() {
            pipeline.lineage_report()
        } else {
            pipeline.lineage_report_with(&options)
        });
    }
    let writers = view
        .writers
        .as_deref()
        .map(|table| writers(&pipeline, table))
        .transpose()?;
    let coverage = coverage.unwrap_or_else(|| pipeline.completeness());
    let mut gaps = coverage.by_code.clone();
    if errors > 0 {
        gaps.insert("compilation_error".into(), errors);
    }
    Ok(Envelope::new(
        Command::Lineage,
        CompiledLineageOutput {
            column_lineage: rows.unwrap_or_default(),
            node_identities: node_identities.unwrap_or_else(|| identities(&pipeline, None)),
            complete: errors == 0 && coverage.view("lineage"),
            gaps,
            gap_details: coverage.gaps.iter().map(GapDetail::from).collect(),
            jobs_read: read,
            resolution,
            column_lists,
            target,
            edges,
            summary,
            table_statuses: statuses.map(|tables| {
                tables
                    .iter()
                    .map(|(table, status)| status.to_json(table))
                    .collect()
            }),
            writers,
        },
    ))
}

/// The NDJSON of a report: one self-describing record per edge, each a complete JSON object on its
/// own line (`kumosql schema lineage` describes it). A last `incomplete` record says why edges
/// may be missing.
pub(crate) fn lineage_records(report: &CompiledLineageOutput) -> String {
    let edges = report.edges.as_deref().unwrap_or_default();
    let mut reasons: BTreeSet<&str> = report
        .gap_details
        .iter()
        .filter(|gap| gap.blocking && gap.effect.iter().any(|view| view == "lineage"))
        .map(|gap| gap.code.as_str())
        .collect();
    if report.gaps.contains_key("compilation_error") {
        reasons.insert("compilation_error");
    }
    crate::records::render(
        edges
            .iter()
            .map(|edge| crate::records::record("lineage", "edge", edge.clone()))
            .chain((!report.complete).then(|| crate::records::incomplete("lineage", reasons))),
    )
}

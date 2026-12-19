//! Column lineage from a compiled graph, optionally extended with local job SQL.

use std::collections::BTreeMap;
use std::path::Path;

use kumosql_pipeline::schema_infer::{column_lists, ColumnList};
use kumosql_pipeline::{
    decode_text, job_sql, load_compiled_graph_value, InputResolution, Pipeline, SchemaFile,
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
    /// How many actions of the graph were resolved from it (every one, here).
    pub resolution: InputResolution,
    /// Where each source table's column list came from (declared, a warehouse snapshot, or
    /// inferred from usage, which is never complete and never expands a `*`).
    pub column_lists: Vec<ColumnList>,
}

fn read_graph(path: &Path, schema: Option<&SchemaFile>) -> Result<Pipeline, CliError> {
    require_file(path, "--compiled-graph file")?;
    let bytes = kumosql_pipeline::fs_paths::read(path).map_err(|_| {
        CliError::new(
            ErrorKind::NotReadable,
            format!("--compiled-graph {} could not be read", display_name(path)),
        )
    })?;
    let invalid = || {
        CliError::new(
            ErrorKind::BadInput,
            format!(
                "--compiled-graph {} must be a Dataform JSON graph with an action list",
                display_name(path)
            ),
        )
    };
    // The general loader accepts any JSON object. Avoid reporting a schema or job export
    // supplied by mistake as a complete graph with zero columns.
    let graph: Value = serde_json::from_str(&decode_text(&bytes)).map_err(|_| invalid())?;
    if !["tables", "assertions", "operations", "declarations"]
        .iter()
        .any(|key| graph[*key].is_array())
    {
        return Err(invalid());
    }
    load_compiled_graph_value(&graph, schema.map(SchemaFile::to_source_schema))
        .map_err(|_| invalid())
}

/// Read a local Dataform compilation, optionally attaching a job export, manifest or job folder.
/// A manifest also reads the scripts it names. Report rows can include SQL expressions and filters.
pub fn compiled_lineage(
    compiled_graph: &Path,
    jobs: Option<&Path>,
    schema: Option<&Path>,
) -> Result<Envelope<CompiledLineageOutput>, CliError> {
    let schema = load_schema(schema).map_err(redact_schema_error)?;
    compiled_lineage_with_schema(compiled_graph, jobs, schema.as_ref())
}

/// Schema errors here never name the file or echo its content.
pub(crate) fn redact_schema_error(error: CliError) -> CliError {
    if error.kind == ErrorKind::BadSchemaFile {
        CliError::new(error.kind, "--schema could not be read as a table schema")
    } else {
        error
    }
}

pub(crate) fn compiled_lineage_with_schema(
    compiled_graph: &Path,
    jobs: Option<&Path>,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<CompiledLineageOutput>, CliError> {
    let mut pipeline = read_graph(compiled_graph, schema)?;
    let resolution = pipeline.input_resolution();
    if let Some(path) = jobs {
        if !path.is_dir() {
            require_file(path, "--jobs input")?;
        }
        // The underlying error may quote manifest values, SQL or script paths.
        let invalid = || {
            CliError::new(
                ErrorKind::BadInput,
                format!(
                    "--jobs {} must be a job history with query text, a manifest or a job folder",
                    display_name(path)
                ),
            )
        };
        let jobs = job_sql::load_job_sql(path).map_err(|_| invalid())?;
        // History rows are permissive. An unrelated JSON object also parses as a row,
        // but cannot supply a writer. Empty exports and failed or dry runs are valid.
        if jobs.scripts.is_empty() && jobs.summary.get("no_query_text").is_some_and(|n| *n > 0) {
            return Err(invalid());
        }
        pipeline = job_sql::with_jobs(&pipeline, &[jobs]);
    }

    let node_identities = pipeline
        .models
        .iter()
        .filter_map(|(key, model)| {
            let writer = JobWriter {
                job_id: model.job_id.clone()?,
                step: model.job_step?,
            };
            Some((key.clone(), writer))
        })
        .collect();
    // Compiler messages and asset names can contain input text. Publish only gap counts.
    let mut coverage = pipeline.completeness();
    // The pipeline classifies compilation errors as informational. A failed compilation
    // can omit entire actions from the input, even when every supplied column traces.
    let errors = pipeline
        .diagnostics
        .iter()
        .filter(|d| d.code == "compilation_error")
        .count();
    if errors > 0 {
        coverage.by_code.insert("compilation_error".into(), errors);
    }
    Ok(Envelope::new(
        Command::Lineage,
        CompiledLineageOutput {
            column_lineage: pipeline.lineage_report(),
            node_identities,
            complete: errors == 0 && coverage.view("lineage"),
            gaps: coverage.by_code,
            resolution,
            column_lists: column_lists(&pipeline, schema),
        },
    ))
}

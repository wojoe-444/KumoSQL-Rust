//! `kumosql infer-schema`: [`kumosql_pipeline::schema_infer`] over a Dataform project.
//!
//! Derives the columns of every source table the project reads but nothing declares, labeled
//! `inferred_from_usage` with a confidence, and the read-only SQL that checks they exist. The
//! lists are never complete, so they are never used to expand a `SELECT *`. Nothing is run.

use std::collections::BTreeMap;
use std::path::Path;

use kumosql_pipeline::actions::{read_gaps, ActionUnknown};
use kumosql_pipeline::schema_infer::{infer_source_schemas, InferredSource};
use kumosql_pipeline::{InputResolution, SchemaFile};
use serde::Serialize;
use serde_json::{json, Value};

use crate::{load_project_with, load_schema, CliError, Command, Envelope, ErrorKind};

/// The body of a `kumosql/infer-schema/v1` document.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct InferSchemaOutput {
    /// Always `false`: an inferred list never claims to be the table's whole column list.
    pub complete: bool,
    /// One entry per undeclared source table, by table key.
    pub sources: Vec<InferredSource>,
    /// The lists in the `{table: {fields}}` form `--schema` reads back, each marked
    /// `inferred_from_usage`. A reader keeps them partial: it never expands a `*` to them.
    pub inferred_schema: BTreeMap<String, Value>,
    /// Actions the project loader could not read.
    pub unread: Vec<ActionUnknown>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// files.
    pub resolution: InputResolution,
}

/// Infer the columns of the project's undeclared source tables from how it reads them.
pub fn infer_schema(
    project_dir: &Path,
    schema: Option<&Path>,
) -> Result<Envelope<InferSchemaOutput>, CliError> {
    infer_schema_with_schema(project_dir, None, load_schema(schema)?.as_ref())
}

pub(crate) fn infer_schema_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<InferSchemaOutput>, CliError> {
    let pipeline = load_project_with(project_dir, schema, compiled)?;
    let inference = infer_source_schemas(&pipeline, schema);
    for source in &inference.sources {
        if let Some(sql) = &source.existence_check_sql {
            kumosql_sql::validate_readonly_query(sql).map_err(|_| {
                CliError::new(
                    ErrorKind::BadInput,
                    "generated column check did not pass read-only validation",
                )
            })?;
        }
    }
    let inferred_schema = inference
        .sources
        .iter()
        .filter(|s| !s.columns.is_empty())
        .map(|s| {
            (
                s.table.clone(),
                json!({
                    "column_source": s.column_source.as_str(),
                    "complete": false,
                    "confidence": s.confidence.as_str(),
                    "fields": s.columns.iter().map(|c| json!({"name": c})).collect::<Vec<_>>(),
                }),
            )
        })
        .collect();
    Ok(Envelope::new(
        Command::InferSchema,
        InferSchemaOutput {
            complete: false,
            sources: inference.sources,
            inferred_schema,
            unread: read_gaps(&pipeline),
            resolution: pipeline.input_resolution(),
        },
    ))
}

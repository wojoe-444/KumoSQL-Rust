//! `kumosql repeated-work`: [`kumosql_analysis::repeated_work`] over a Dataform project.
//!
//! Detection only. Each finding says whether the repeated logic is identical text, similar, or
//! the same source scanned more than once, and never how much it costs.

use std::path::Path;

use kumosql_analysis::repeated_work::{find_repeated_work, RepeatOptions, RepeatedWork};
use kumosql_pipeline::actions::{read_gaps, ActionUnknown};
use kumosql_pipeline::SchemaFile;
use serde::Serialize;
use serde_json::Value;

use crate::{load_project, load_schema, CliError, Command, Envelope, ErrorKind, FloatArg};

/// The body of a `kumosql/repeated-work/v1` document.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RepeatedWorkOutput {
    /// One entry per repeated piece of work, in the order the library reports them.
    pub opportunities: Vec<Value>,
    /// Actions the project loader could not read.
    pub unread: Vec<ActionUnknown>,
}

/// Find repeated logic and repeated scans across a Dataform project.
pub fn repeated_work(
    project_dir: &Path,
    min_nodes: usize,
    similarity: f64,
    min_readers: usize,
    schema: Option<&Path>,
) -> Result<Envelope<RepeatedWorkOutput>, CliError> {
    repeated_work_with_schema(
        project_dir,
        min_nodes,
        FloatArg::from_f64(similarity)?,
        min_readers,
        load_schema(schema)?.as_ref(),
    )
}

pub(crate) fn repeated_work_with_schema(
    project_dir: &Path,
    min_nodes: usize,
    similarity: FloatArg,
    min_readers: usize,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<RepeatedWorkOutput>, CliError> {
    let similarity = similarity.get();
    if min_nodes < 1 {
        return Err(bad_args("--min-nodes must be at least 1"));
    }
    if min_readers < 2 {
        return Err(bad_args("--min-readers must be at least 2"));
    }
    if !(0.0..=1.0).contains(&similarity) {
        return Err(bad_args("--similarity must be between 0 and 1"));
    }
    let pipeline = load_project(project_dir, schema)?;
    let options = RepeatOptions {
        min_nodes,
        similarity,
        min_readers,
    };
    let opportunities = find_repeated_work(&pipeline, &options)
        .iter()
        .map(RepeatedWork::to_json)
        .collect();
    Ok(Envelope::new(
        Command::RepeatedWork,
        RepeatedWorkOutput {
            opportunities,
            unread: read_gaps(&pipeline),
        },
    ))
}

fn bad_args(message: impl Into<String>) -> CliError {
    CliError::new(ErrorKind::BadArguments, message)
}

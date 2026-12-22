//! Command discovery and the repeated-work analysis.

use std::path::PathBuf;

use kumosql_api::{CliError, FloatArg, Output, Request};
use pyo3::prelude::*;

use super::run;

/// The capabilities of this extension module: it is built without optional Cargo features.
#[pyfunction]
fn capabilities(py: Python<'_>) -> (i32, String) {
    run(
        py,
        Request::Capabilities {
            features: Vec::new(),
        },
        None,
    )
}

/// Usage exports of the readers outside the project, as one `kumosql/usage/v1` document.
#[pyfunction]
fn usage(py: Python<'_>, files: Vec<PathBuf>) -> (i32, String) {
    run(py, Request::Usage { files }, None)
}

#[pyfunction]
#[allow(clippy::too_many_arguments)]
#[pyo3(signature = (project_dir, min_nodes=12, similarity=0.7, min_readers=3, schema=None, schema_text=None, compiled=None))]
fn repeated_work(
    py: Python<'_>,
    project_dir: PathBuf,
    min_nodes: usize,
    similarity: f64,
    min_readers: usize,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    compiled: Option<PathBuf>,
) -> (i32, String) {
    let similarity = match FloatArg::from_f64(similarity) {
        Ok(value) => value,
        Err(error) => return error_document(error),
    };
    run(
        py,
        Request::RepeatedWork {
            project_dir,
            compiled,
            min_nodes,
            similarity,
            min_readers,
            jobs: None,
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project_dir, schema=None, schema_text=None))]
fn infer_schema(
    py: Python<'_>,
    project_dir: PathBuf,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    run(
        py,
        Request::InferSchema {
            project_dir,
            compiled: None,
            schema,
        },
        schema_text,
    )
}

fn error_document(error: CliError) -> (i32, String) {
    let output = Output::error(&error, false);
    (output.exit_code, output.stdout)
}

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(capabilities, m)?)?;
    m.add_function(wrap_pyfunction!(usage, m)?)?;
    m.add_function(wrap_pyfunction!(repeated_work, m)?)?;
    m.add_function(wrap_pyfunction!(infer_schema, m)?)?;
    Ok(())
}

//! Build the same in-memory requests as the CLI.
use std::path::PathBuf;

use kumosql_cli::malloy_input::{MalloyText, Operation};
use kumosql_cli::Request;
use pyo3::prelude::*;

type Document = (String, String, Vec<(String, String)>);

fn run(
    py: Python<'_>,
    (name, text, buffers): Document,
    operation: Operation,
    schema: Option<PathBuf>,
) -> (i32, String) {
    super::run(
        py,
        Request::MalloyText {
            input: MalloyText {
                name,
                text,
                buffers,
            },
            operation,
            schema,
        },
    )
}

#[pyfunction]
fn malloy_text(py: Python<'_>, document: Document, schema: Option<PathBuf>) -> (i32, String) {
    run(py, document, Operation::Read, schema)
}

#[pyfunction]
fn malloy_resolve_text(
    py: Python<'_>,
    document: Document,
    source: String,
    paths: Vec<String>,
    schema: Option<PathBuf>,
) -> (i32, String) {
    run(py, document, Operation::Resolve { source, paths }, schema)
}

#[pyfunction]
#[pyo3(signature = (document, target, target_sql, equivalence, synthetic, schema))]
fn serve_text(
    py: Python<'_>,
    document: Document,
    target: String,
    target_sql: Option<String>,
    equivalence: bool,
    synthetic: bool,
    schema: Option<PathBuf>,
) -> (i32, String) {
    run(
        py,
        document,
        Operation::Serve {
            target,
            target_sql,
            equivalence,
            synthetic,
        },
        schema,
    )
}

pub(super) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(malloy_text, m)?)?;
    m.add_function(wrap_pyfunction!(malloy_resolve_text, m)?)?;
    m.add_function(wrap_pyfunction!(serve_text, m)?)?;
    Ok(())
}

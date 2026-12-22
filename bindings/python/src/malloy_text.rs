//! Build the same in-memory requests as the CLI.
use std::path::PathBuf;

use kumosql_api::malloy_input::{MalloyText, Operation};
use kumosql_api::Request;
use pyo3::prelude::*;

type Document = (String, String, Vec<(String, String)>);

fn run(
    py: Python<'_>,
    (name, text, buffers): Document,
    operation: Operation,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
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
        schema_text,
    )
}

#[pyfunction]
fn malloy_text(
    py: Python<'_>,
    document: Document,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    run(py, document, Operation::Read, schema, schema_text)
}

#[pyfunction]
fn malloy_resolve_text(
    py: Python<'_>,
    document: Document,
    source: String,
    paths: Vec<String>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    run(
        py,
        document,
        Operation::Resolve { source, paths },
        schema,
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (document, target, target_sql, equivalence, synthetic, schema, schema_text))]
#[allow(clippy::too_many_arguments)]
fn serve_text(
    py: Python<'_>,
    document: Document,
    target: String,
    target_sql: Option<String>,
    equivalence: bool,
    synthetic: bool,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    run(
        py,
        document,
        Operation::Serve {
            limits: Default::default(),
            target,
            target_sql,
            target_grain: Vec::new(),
            equivalence,
            synthetic,
        },
        schema,
        schema_text,
    )
}

pub(super) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(malloy_text, m)?)?;
    m.add_function(wrap_pyfunction!(malloy_resolve_text, m)?)?;
    m.add_function(wrap_pyfunction!(serve_text, m)?)?;
    Ok(())
}

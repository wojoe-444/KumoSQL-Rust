//! Local asset, change report and MCP requests.

use super::run;
use kumosql_api::{AssetKind, Request, ToolArguments};
use pyo3::prelude::*;
use std::path::PathBuf;

#[pyfunction]
fn scan_tableau(py: Python<'_>, path: PathBuf) -> (i32, String) {
    run(
        py,
        Request::Assets {
            kind: AssetKind::Tableau,
            path,
        },
        None,
    )
}

#[pyfunction]
fn scan_notebook(py: Python<'_>, path: PathBuf) -> (i32, String) {
    run(
        py,
        Request::Assets {
            kind: AssetKind::Notebook,
            path,
        },
        None,
    )
}

#[pyfunction]
#[pyo3(signature = (base, head, schema=None, schema_text=None, base_compiled=None, head_compiled=None, repo=None, usage=None))]
#[allow(clippy::too_many_arguments)]
fn change_report(
    py: Python<'_>,
    base: PathBuf,
    head: PathBuf,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    base_compiled: Option<PathBuf>,
    head_compiled: Option<PathBuf>,
    repo: Option<PathBuf>,
    usage: Option<Vec<PathBuf>>,
) -> (i32, String) {
    run(
        py,
        Request::ChangeReport {
            base,
            head,
            repo,
            base_compiled,
            head_compiled,
            schema,
            usage: usage.unwrap_or_default(),
        },
        schema_text,
    )
}

#[pyfunction]
fn mcp_tools(py: Python<'_>) -> (i32, String) {
    run(py, Request::McpTools, None)
}

#[pyfunction]
#[pyo3(signature = (project_dir, tool, arguments, schema=None, schema_text=None))]
fn mcp_call(
    py: Python<'_>,
    project_dir: PathBuf,
    tool: String,
    arguments: String,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    run(
        py,
        Request::McpCall {
            project_dir,
            tool,
            arguments: ToolArguments::Json(arguments),
            schema,
        },
        schema_text,
    )
}

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(scan_tableau, m)?)?;
    m.add_function(wrap_pyfunction!(scan_notebook, m)?)?;
    m.add_function(wrap_pyfunction!(change_report, m)?)?;
    m.add_function(wrap_pyfunction!(mcp_tools, m)?)?;
    m.add_function(wrap_pyfunction!(mcp_call, m)?)?;
    Ok(())
}

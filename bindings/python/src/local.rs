//! Local asset, catalog import, change report and MCP requests.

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
            project: None,
            dataset: None,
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
            project: None,
            dataset: None,
        },
        None,
    )
}

#[pyfunction]
#[pyo3(signature = (base, head, schema=None, schema_text=None, base_compiled=None, head_compiled=None, repo=None, stats=None, dry_run_bytes=None, slot_ms_per_gb=None, usd_per_tb=None, usd_per_slot_hour=None, usage=None))]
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
    stats: Option<Vec<PathBuf>>,
    dry_run_bytes: Option<PathBuf>,
    slot_ms_per_gb: Option<f64>,
    usd_per_tb: Option<f64>,
    usd_per_slot_hour: Option<f64>,
    usage: Option<Vec<PathBuf>>,
) -> (i32, String) {
    let cost = match super::cost_options(
        stats,
        dry_run_bytes,
        slot_ms_per_gb,
        usd_per_tb,
        usd_per_slot_hour,
    ) {
        Ok(cost) => cost,
        Err(output) => return (output.exit_code, output.stdout),
    };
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
            cost,
            costs: None,
            gates: Default::default(),
            overlaps: false,
        },
        schema_text,
    )
}

/// OpenMetadata entity files or folders, imported as one `kumosql/catalog/v1` catalog.
#[pyfunction]
fn catalog_import(py: Python<'_>, paths: Vec<PathBuf>) -> (i32, String) {
    run(py, Request::CatalogImport { paths }, None)
}

#[pyfunction]
fn mcp_tools(py: Python<'_>) -> (i32, String) {
    run(py, Request::McpTools, None)
}

#[pyfunction]
#[pyo3(signature = (project_dir, tool, arguments, schema=None, schema_text=None, config=None))]
fn mcp_call(
    py: Python<'_>,
    project_dir: PathBuf,
    tool: String,
    arguments: String,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    config: Option<PathBuf>,
) -> (i32, String) {
    // the semantic tools read the config's `semantic:` paths when a call names none
    let config = match crate::load_config(config) {
        Ok(config) => config,
        Err(result) => return result,
    };
    crate::run_with_config(
        py,
        Request::McpCall {
            project_dir,
            tool,
            arguments: ToolArguments::Json(arguments),
            schema,
            inputs: Default::default(),
        },
        schema_text,
        config.as_ref(),
    )
}

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(scan_tableau, m)?)?;
    m.add_function(wrap_pyfunction!(scan_notebook, m)?)?;
    m.add_function(wrap_pyfunction!(change_report, m)?)?;
    m.add_function(wrap_pyfunction!(catalog_import, m)?)?;
    m.add_function(wrap_pyfunction!(mcp_tools, m)?)?;
    m.add_function(wrap_pyfunction!(mcp_call, m)?)?;
    Ok(())
}

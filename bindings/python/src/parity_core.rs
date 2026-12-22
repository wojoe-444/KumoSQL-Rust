//! Offline parity batch A Python native entry points.

use std::path::PathBuf;

use kumosql_api::{
    AdmitPolicy, CliError, ErrorKind, ImpactKind, JsonInput, Output, ParityCoreRequest,
    RepresentativeKind, Request, WarehouseChains, WarehouseFormat, WarehouseOutputOptions,
    WarehouseRowView,
};
use pyo3::prelude::*;

use super::run;

fn err(error: CliError) -> (i32, String) {
    let output = Output::error(&error, false);
    (output.exit_code, output.stdout)
}

pub(crate) fn json_input(
    path: Option<PathBuf>,
    text: Option<String>,
    role: &str,
) -> Result<Option<JsonInput>, CliError> {
    match (path, text) {
        (Some(p), None) => Ok(Some(JsonInput::File(p))),
        (None, Some(t)) => Ok(Some(JsonInput::Text(t))),
        (None, None) => Ok(None),
        (Some(_), Some(_)) => Err(CliError::new(
            ErrorKind::BadArguments,
            format!("give either a {role} file or inline JSON"),
        )),
    }
}

#[pyfunction]
fn sql_complexity(py: Python<'_>, sql: String) -> (i32, String) {
    run(
        py,
        Request::ParityCore(ParityCoreRequest::SqlComplexity { sql }),
        None,
    )
}

#[pyfunction]
#[pyo3(signature = (sql, max_chars=None))]
fn sql_validate(py: Python<'_>, sql: String, max_chars: Option<usize>) -> (i32, String) {
    run(
        py,
        Request::ParityCore(ParityCoreRequest::SqlValidate { sql, max_chars }),
        None,
    )
}

#[pyfunction]
#[pyo3(signature = (sql, tables=false))]
fn sql_script(py: Python<'_>, sql: String, tables: bool) -> (i32, String) {
    run(
        py,
        Request::ParityCore(ParityCoreRequest::SqlScript { sql, tables }),
        None,
    )
}

#[pyfunction]
#[pyo3(signature = (sql, bindings_path=None, bindings_json=None))]
fn translate_duckdb(
    py: Python<'_>,
    sql: String,
    bindings_path: Option<PathBuf>,
    bindings_json: Option<String>,
) -> (i32, String) {
    let bindings = match json_input(bindings_path, bindings_json, "bindings JSON") {
        Ok(v) => v,
        Err(e) => return err(e),
    };
    run(
        py,
        Request::ParityCore(ParityCoreRequest::TranslateDuckdb { sql, bindings }),
        None,
    )
}

#[pyfunction]
#[pyo3(signature = (sql, tables_path=None, tables_json=None, time_zone=None, now_micros=None))]
fn eval_sql(
    py: Python<'_>,
    sql: String,
    tables_path: Option<PathBuf>,
    tables_json: Option<String>,
    time_zone: Option<String>,
    now_micros: Option<i64>,
) -> (i32, String) {
    let tables = match json_input(tables_path, tables_json, "tables JSON") {
        Ok(v) => v,
        Err(e) => return err(e),
    };
    run(
        py,
        Request::ParityCore(ParityCoreRequest::Eval {
            sql,
            tables,
            time_zone,
            now_micros,
            files: Default::default(),
        }),
        None,
    )
}

#[pyfunction]
#[pyo3(signature = (project_dir, contracts=None, policy="contractual", now=None, max_age_seconds=None, schema=None, schema_text=None))]
#[allow(clippy::too_many_arguments)]
fn facts_propagate(
    py: Python<'_>,
    project_dir: PathBuf,
    contracts: Option<PathBuf>,
    policy: &str,
    now: Option<i64>,
    max_age_seconds: Option<i64>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    let policy = match AdmitPolicy::parse(policy) {
        Ok(p) => p,
        Err(e) => return err(e),
    };
    run(
        py,
        Request::ParityCore(ParityCoreRequest::FactsPropagate {
            project_dir,
            compiled: None,
            contracts,
            policy,
            now,
            max_age_seconds,
            evidence: Default::default(),
            without: Vec::new(),
            schema,
        }),
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (contracts, policy="analysis", now=None, max_age_seconds=None, schema=None, schema_text=None, data=None, assume_assertions=false))]
#[allow(clippy::too_many_arguments)]
fn contracts_admit(
    py: Python<'_>,
    contracts: PathBuf,
    policy: &str,
    now: Option<i64>,
    max_age_seconds: Option<i64>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    data: Option<String>,
    assume_assertions: bool,
) -> (i32, String) {
    let policy = match AdmitPolicy::parse(policy) {
        Ok(p)
            if assume_assertions
                && p != AdmitPolicy::Analysis
                && p != AdmitPolicy::ActiveAssertions =>
        {
            return err(CliError::new(
                ErrorKind::BadArguments,
                "assume_assertions is the active_assertions policy: give one or the other",
            ))
        }
        Ok(_) if assume_assertions => AdmitPolicy::ActiveAssertions,
        Ok(p) => p,
        Err(e) => return err(e),
    };
    run(
        py,
        Request::ParityCore(ParityCoreRequest::ContractsAdmit {
            contracts,
            policy,
            now,
            max_age_seconds,
            evidence: Default::default(),
            data,
            nonempty: Vec::new(),
            fail_on_conflicts: false,
            schema,
        }),
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (sql, fds_path=None, fds_json=None, representative="auto", distinct=true, partition_by=true, schema=None, schema_text=None))]
#[allow(clippy::too_many_arguments)]
fn simplify_fd(
    py: Python<'_>,
    sql: String,
    fds_path: Option<PathBuf>,
    fds_json: Option<String>,
    representative: &str,
    distinct: bool,
    partition_by: bool,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    let fds = match json_input(fds_path, fds_json, "table facts JSON") {
        Ok(v) => v,
        Err(e) => return err(e),
    };
    let representative = match RepresentativeKind::parse(representative) {
        Ok(r) => r,
        Err(e) => return err(e),
    };
    run(
        py,
        Request::ParityCore(ParityCoreRequest::SimplifyFd {
            sql,
            fds,
            contracts: None,
            representative,
            distinct,
            partition_by,
            schema,
        }),
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (sql, facts_path=None, facts_json=None, schema=None, schema_text=None))]
fn ties(
    py: Python<'_>,
    sql: String,
    facts_path: Option<PathBuf>,
    facts_json: Option<String>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    let facts = match json_input(facts_path, facts_json, "table facts JSON") {
        Ok(v) => v,
        Err(e) => return err(e),
    };
    run(
        py,
        Request::ParityCore(ParityCoreRequest::Ties {
            sql,
            facts,
            contracts: None,
            schema,
        }),
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project_dir, schema=None, schema_text=None))]
fn pipeline_graph(
    py: Python<'_>,
    project_dir: PathBuf,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    run(
        py,
        Request::ParityCore(ParityCoreRequest::PipelineGraph {
            jobs_where: Vec::new(),
            project_dir,
            compiled: None,
            jobs: Vec::new(),
            schema,
        }),
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project_dir, table, column=None, kind=None, schema=None, schema_text=None))]
fn impact(
    py: Python<'_>,
    project_dir: PathBuf,
    table: String,
    column: Option<String>,
    kind: Option<&str>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    let kind = match kind.map(ImpactKind::parse).transpose() {
        Ok(k) => k,
        Err(e) => return err(e),
    };
    run(
        py,
        Request::ParityCore(ParityCoreRequest::Impact {
            project_dir,
            compiled: None,
            table,
            column,
            kind,
            schema,
            usage: Vec::new(),
            view: Default::default(),
        }),
        schema_text,
    )
}

#[pyfunction]
fn schema_change(
    py: Python<'_>,
    project_dir: PathBuf,
    before: PathBuf,
    after: PathBuf,
) -> (i32, String) {
    run(
        py,
        Request::ParityCore(ParityCoreRequest::SchemaChange {
            project_dir,
            compiled: None,
            before,
            after,
            renames: Vec::new(),
        }),
        None,
    )
}

#[pyfunction]
#[pyo3(signature = (project_dir, check=None, schema=None, schema_text=None))]
fn project_checks(
    py: Python<'_>,
    project_dir: PathBuf,
    check: Option<String>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    run(
        py,
        Request::ParityCore(ParityCoreRequest::ProjectChecks {
            project_dir,
            check,
            schema,
            options: Default::default(),
        }),
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project_dir, table=None, schema=None, schema_text=None))]
fn column_docs(
    py: Python<'_>,
    project_dir: PathBuf,
    table: Option<String>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    run(
        py,
        Request::ParityCore(ParityCoreRequest::ColumnDocs {
            project_dir,
            compiled: None,
            table,
            inputs: Default::default(),
            schema,
        }),
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project_dir, thresholds_path=None, thresholds_json=None, schema=None, schema_text=None))]
fn coverage(
    py: Python<'_>,
    project_dir: PathBuf,
    thresholds_path: Option<PathBuf>,
    thresholds_json: Option<String>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    let thresholds = match json_input(thresholds_path, thresholds_json, "thresholds JSON") {
        Ok(v) => v,
        Err(e) => return err(e),
    };
    run(
        py,
        Request::ParityCore(ParityCoreRequest::Coverage {
            project_dir,
            compiled: None,
            thresholds,
            schema,
            evidence: Default::default(),
        }),
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (jobs, project=None, columns=None, roots=vec![], targets=vec![], rows="per_writer", window_start=None, window_end=None, schema=None, schema_text=None, format="json", chains="inline", compact=false, detail_job_ids=None))]
#[allow(clippy::too_many_arguments)]
fn warehouse_lineage(
    py: Python<'_>,
    jobs: Vec<PathBuf>,
    project: Option<PathBuf>,
    columns: Option<PathBuf>,
    roots: Vec<String>,
    targets: Vec<String>,
    rows: &str,
    window_start: Option<String>,
    window_end: Option<String>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    format: &str,
    chains: &str,
    compact: bool,
    detail_job_ids: Option<usize>,
) -> (i32, String) {
    let rows = match WarehouseRowView::parse(rows) {
        Ok(r) => r,
        Err(e) => return err(e),
    };
    let format = match WarehouseFormat::parse(format) {
        Ok(f) => f,
        Err(e) => return err(e),
    };
    let chains = match WarehouseChains::parse(chains) {
        Ok(c) => c,
        Err(e) => return err(e),
    };
    run(
        py,
        Request::ParityCore(ParityCoreRequest::WarehouseLineage {
            jobs,
            project,
            compiled: None,
            columns,
            roots,
            targets,
            rows,
            window_start,
            window_end,
            schema,
            output: WarehouseOutputOptions {
                format,
                chains,
                compact,
                detail_job_ids,
            },
            procedures: Vec::new(),
            files: Default::default(),
        }),
        schema_text,
    )
}

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("MAX_PARITY_JSON_BYTES", kumosql_api::MAX_PARITY_JSON_BYTES)?;
    m.add_function(wrap_pyfunction!(sql_complexity, m)?)?;
    m.add_function(wrap_pyfunction!(sql_validate, m)?)?;
    m.add_function(wrap_pyfunction!(sql_script, m)?)?;
    m.add_function(wrap_pyfunction!(translate_duckdb, m)?)?;
    m.add_function(wrap_pyfunction!(eval_sql, m)?)?;
    m.add_function(wrap_pyfunction!(facts_propagate, m)?)?;
    m.add_function(wrap_pyfunction!(contracts_admit, m)?)?;
    m.add_function(wrap_pyfunction!(simplify_fd, m)?)?;
    m.add_function(wrap_pyfunction!(ties, m)?)?;
    m.add_function(wrap_pyfunction!(pipeline_graph, m)?)?;
    m.add_function(wrap_pyfunction!(impact, m)?)?;
    m.add_function(wrap_pyfunction!(schema_change, m)?)?;
    m.add_function(wrap_pyfunction!(project_checks, m)?)?;
    m.add_function(wrap_pyfunction!(column_docs, m)?)?;
    m.add_function(wrap_pyfunction!(coverage, m)?)?;
    m.add_function(wrap_pyfunction!(warehouse_lineage, m)?)?;
    Ok(())
}

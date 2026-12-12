//! `kumosql._native`: the Python extension module behind the `kumosql` package.
//!
//! Every function builds a [`kumosql_cli::Request`] and runs it with [`kumosql_cli::run`], the
//! function the `kumosql` binary calls. It returns the exit status and the exact stdout bytes the
//! binary would print (one compact JSON document); the Python package parses that text with
//! `json.loads`, so each dict has the same keys, in the same order, with the same values as the
//! binary's document. Error documents (`kumosql/error/v1`) become `kumosql.KumoSQLError` there.
//!
//! The analysis runs without the GIL. Nothing here opens a network connection or writes a file.

mod malloy_text;

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;

use kumosql_cli::{CliError, Command, ErrorKind, Output, Request};
use pyo3::prelude::*;

mod local;

/// Run `request` exactly as the binary does (compact output) and return `(exit_status, stdout)`.
///
/// [`kumosql_cli::run`] already turns a panic inside an analysis into an `internal` error
/// document; the extra guard covers anything else, so no panic reaches Python.
fn run(py: Python<'_>, request: Request) -> (i32, String) {
    let output = py.detach(move || {
        catch_unwind(AssertUnwindSafe(|| kumosql_cli::run(&request, false))).unwrap_or_else(|_| {
            Output::error(
                &CliError::internal("the analysis stopped unexpectedly (a bug in kumosql)"),
                false,
            )
        })
    });
    (output.exit_code, output.stdout)
}

/// `kumosql actions`: `(exit_status, json_text)`.
#[pyfunction]
#[pyo3(signature = (project_dir, schema=None))]
fn actions(py: Python<'_>, project_dir: PathBuf, schema: Option<PathBuf>) -> (i32, String) {
    run(
        py,
        Request::Actions {
            project_dir,
            schema,
        },
    )
}

/// `kumosql lineage`: `(exit_status, json_text)`.
#[pyfunction]
#[pyo3(signature = (compiled_graph, jobs=None, schema=None))]
fn compiled_lineage(
    py: Python<'_>,
    compiled_graph: PathBuf,
    jobs: Option<PathBuf>,
    schema: Option<PathBuf>,
) -> (i32, String) {
    run(
        py,
        Request::CompiledLineage {
            compiled_graph,
            jobs,
            schema,
        },
    )
}

/// `kumosql malloy`: `(exit_status, json_text)`.
#[pyfunction]
#[pyo3(signature = (models_dir, schema=None))]
fn malloy(py: Python<'_>, models_dir: PathBuf, schema: Option<PathBuf>) -> (i32, String) {
    run(py, Request::Malloy { models_dir, schema })
}

/// `kumosql malloy resolve`: `(exit_status, json_text)`.
#[pyfunction]
#[pyo3(signature = (models_dir, source, paths, schema=None))]
fn malloy_resolve(
    py: Python<'_>,
    models_dir: PathBuf,
    source: String,
    paths: Vec<String>,
    schema: Option<PathBuf>,
) -> (i32, String) {
    run(
        py,
        Request::MalloyResolve {
            models_dir,
            source,
            paths,
            schema,
        },
    )
}

/// `kumosql transforms`: `(exit_status, json_text)`.
#[pyfunction]
#[pyo3(signature = (project_dir, table=None, schema=None))]
fn transforms(
    py: Python<'_>,
    project_dir: PathBuf,
    table: Option<String>,
    schema: Option<PathBuf>,
) -> (i32, String) {
    run(
        py,
        Request::Transforms {
            project_dir,
            table,
            schema,
        },
    )
}

/// `kumosql serve`: `(exit_status, json_text)`.
#[pyfunction]
#[pyo3(signature = (run_file, target, project=None, equivalence=false, synthetic=false, schema=None, target_sql=None))]
#[allow(clippy::too_many_arguments)]
fn serve(
    py: Python<'_>,
    run_file: PathBuf,
    target: String,
    project: Option<PathBuf>,
    equivalence: bool,
    synthetic: bool,
    schema: Option<PathBuf>,
    target_sql: Option<String>,
) -> (i32, String) {
    if let Some(target_sql) = target_sql {
        if project.is_some() {
            let error = CliError::new(ErrorKind::BadArguments, "give either project or target_sql");
            let output = Output::error(&error, false);
            return (output.exit_code, output.stdout);
        }
        return run(
            py,
            Request::ServeSql {
                run_file,
                target,
                target_sql,
                equivalence,
                synthetic,
                schema,
            },
        );
    }
    run(
        py,
        Request::Serve {
            run_file,
            target,
            project,
            equivalence,
            synthetic,
            schema,
        },
    )
}

/// `kumosql containment`: `(exit_status, json_text)`.
#[pyfunction]
#[pyo3(signature = (profiles, a, b, schema=None))]
fn containment(
    py: Python<'_>,
    profiles: PathBuf,
    a: String,
    b: String,
    schema: Option<PathBuf>,
) -> (i32, String) {
    run(
        py,
        Request::Containment {
            profiles,
            a,
            b,
            schema,
        },
    )
}

#[pyfunction]
fn format_sql(py: Python<'_>, sql: String) -> (i32, String) {
    run(py, Request::Format { sql })
}

#[pyfunction]
fn rewrite(py: Python<'_>, sql: String, rules: Vec<String>) -> (i32, String) {
    run(py, Request::Rewrite { sql, rules })
}

#[pyfunction]
#[pyo3(signature = (project_dir, schema=None))]
fn facts(py: Python<'_>, project_dir: PathBuf, schema: Option<PathBuf>) -> (i32, String) {
    run(
        py,
        Request::Facts {
            project_dir,
            schema,
        },
    )
}

#[pyfunction]
#[pyo3(signature = (contracts, schema=None))]
fn checks(py: Python<'_>, contracts: PathBuf, schema: Option<PathBuf>) -> (i32, String) {
    run(py, Request::Checks { contracts, schema })
}

#[pyfunction]
#[pyo3(signature = (left, right, same_tie_breaking, contracts=None, schema=None))]
fn prove(
    py: Python<'_>,
    left: String,
    right: String,
    same_tie_breaking: bool,
    contracts: Option<PathBuf>,
    schema: Option<PathBuf>,
) -> (i32, String) {
    run(
        py,
        Request::ProveWithContracts {
            contracts,
            schema,
            left,
            right,
            same_tie_breaking,
        },
    )
}

#[pyfunction]
fn check(py: Python<'_>, sql: String) -> (i32, String) {
    run(py, Request::Check { sql })
}

#[pyfunction]
fn lineage(py: Python<'_>, sql: String) -> (i32, String) {
    run(py, Request::Lineage { sql })
}

#[pyfunction]
fn query_containment(
    py: Python<'_>,
    narrow: String,
    broad: String,
    set: bool,
    same_tie_breaking: bool,
) -> (i32, String) {
    run(
        py,
        Request::QueryContainment {
            narrow,
            broad,
            set,
            same_tie_breaking,
        },
    )
}

/// `kumosql schema <command>`: `(exit_status, json_text)`. An unknown command name is a
/// `bad_arguments` error document.
#[pyfunction]
fn json_schema(py: Python<'_>, command: &str) -> (i32, String) {
    match Command::from_name(command) {
        Some(command) => run(py, Request::Schema { command }),
        None => {
            let error = CliError::new(ErrorKind::BadArguments, unknown_command_message());
            let output = Output::error(&error, false);
            (output.exit_code, output.stdout)
        }
    }
}

/// The message for an unknown `json_schema` command. It lists the valid names and does not repeat
/// the argument.
fn unknown_command_message() -> String {
    let names: Vec<&str> = Command::ALL.iter().map(|c| c.name()).collect();
    format!("unknown command; expected one of {}", names.join(", "))
}

/// The command names `json_schema` takes.
#[pyfunction]
fn command_names() -> Vec<&'static str> {
    Command::ALL.iter().map(|c| c.name()).collect()
}

/// Native core of the `kumosql` package: runs the `kumosql` commands and returns their JSON text.
#[pymodule]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    // As in the binary: a panic message could quote what was being read, so it is not printed.
    // The panic itself becomes an `internal` error document (see `run`). The hook belongs to this
    // extension module's copy of the Rust runtime only.
    std::panic::set_hook(Box::new(|_| {}));
    m.add("VERSION", kumosql_cli::VERSION)?;
    local::register(m)?;
    malloy_text::register(m)?;
    m.add_function(wrap_pyfunction!(actions, m)?)?;
    m.add_function(wrap_pyfunction!(compiled_lineage, m)?)?;
    m.add_function(wrap_pyfunction!(malloy, m)?)?;
    m.add_function(wrap_pyfunction!(malloy_resolve, m)?)?;
    m.add_function(wrap_pyfunction!(transforms, m)?)?;
    m.add_function(wrap_pyfunction!(serve, m)?)?;
    m.add_function(wrap_pyfunction!(containment, m)?)?;
    m.add_function(wrap_pyfunction!(format_sql, m)?)?;
    m.add_function(wrap_pyfunction!(rewrite, m)?)?;
    m.add_function(wrap_pyfunction!(facts, m)?)?;
    m.add_function(wrap_pyfunction!(checks, m)?)?;
    m.add_function(wrap_pyfunction!(prove, m)?)?;
    m.add_function(wrap_pyfunction!(check, m)?)?;
    m.add_function(wrap_pyfunction!(lineage, m)?)?;
    m.add_function(wrap_pyfunction!(query_containment, m)?)?;
    m.add_function(wrap_pyfunction!(json_schema, m)?)?;
    m.add_function(wrap_pyfunction!(command_names, m)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Python package version (this crate's version, read by maturin) must be the version the
    /// documents carry, which is the root workspace version.
    #[test]
    fn package_version_matches_the_cli() {
        assert_eq!(env!("CARGO_PKG_VERSION"), kumosql_cli::VERSION);
    }

    #[test]
    fn unknown_command_message_lists_every_name() {
        let message = unknown_command_message();
        for command in Command::ALL {
            assert!(message.contains(command.name()), "{message}");
        }
    }
}

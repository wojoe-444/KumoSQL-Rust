//! `prove-sql-sqlsolver`: the constraint prover, then the optional external SQLSolver.
//!
//! Java and the SQLSolver JAR are never required: nothing is built, downloaded or started unless
//! this command is run, and only when the constraint prover found no proof and no refutation (or
//! `--backend sqlsolver` asks for SQLSolver alone). The JAR is a standalone program from the
//! user's own folder (`KUMOSQL_SQLSOLVER_HOME`), every run is bounded by `--timeout-s`, and a
//! query the translation cannot express is refused, never guessed.

use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::Args;
use kumosql_prover::sqlsolver::{
    locate_runtime, prove_equivalent_with_backend, Backend, JavaRunner, SqlSolverSchema,
    DEFAULT_TIMEOUT_S, MAX_TIMEOUT_S,
};
use kumosql_prover::SmtStatus;
use serde_json::{json, Value};

use crate::common::{emit_json, fail, read_sql, read_text, Outcome, OK};

const NOT_PROVEN: u8 = 1;

#[derive(Args, Debug)]
pub struct SqlSolverArgs {
    /// Left query: a file, - for standard input, or the SQL text.
    #[arg(required_unless_present = "check")]
    pub left: Option<String>,
    /// Right query: a file, - for standard input, or the SQL text.
    #[arg(required_unless_present = "check")]
    pub right: Option<String>,
    /// JSON mapping table names to column lists or [name, type] pairs, e.g. {"proj.ds.orders": [["id", "INT64"], ["status", "STRING"]]}. SQLSolver needs it (columns without a type are INT); the constraint prover uses the column names.
    #[arg(long, value_name = "FILE")]
    pub schema: Option<PathBuf>,
    /// Which prover: auto (constraint prover, SQLSolver only when it has no answer), algebraic or z3 (constraint prover alone; there is no Z3 here), sqlsolver (SQLSolver alone).
    #[arg(long, value_parser = ["auto", "algebraic", "sqlsolver", "z3"], default_value = "auto")]
    pub backend: String,
    /// Report whether Java and SQLSolver are available (0 ready, 1 unavailable).
    #[arg(long)]
    pub check: bool,
    /// Seconds one SQLSolver run may take before it is stopped and reported as TIMEOUT.
    #[arg(long, value_name = "SECONDS", default_value_t = DEFAULT_TIMEOUT_S, value_parser = timeout_seconds)]
    pub timeout_s: f64,
}

fn timeout_seconds(text: &str) -> Result<f64, String> {
    let seconds: f64 = text
        .trim()
        .parse()
        .map_err(|_| format!("--timeout-s must be a number of seconds, not {text:?}"))?;
    if !seconds.is_finite() || seconds <= 0.0 || seconds > MAX_TIMEOUT_S {
        return Err(format!(
            "--timeout-s must be above 0 and at most {MAX_TIMEOUT_S} seconds"
        ));
    }
    Ok(seconds)
}

fn read_schema(path: &Path) -> Result<SqlSolverSchema, crate::common::Failure> {
    let text = read_text(path)?;
    SqlSolverSchema::from_json(&text).map_err(|e| fail(format!("schema {}: {e}", path.display())))
}

pub fn prove_sql_sqlsolver(args: &SqlSolverArgs) -> Outcome {
    if args.check {
        return Ok(match locate_runtime(None) {
            Ok(runtime) => {
                println!("SQLSolver ready: {}", runtime.describe());
                OK
            }
            Err(why) => {
                println!("SQLSolver not available: {why}");
                NOT_PROVEN
            }
        });
    }
    let (Some(left), Some(right)) = (&args.left, &args.right) else {
        return Err(fail("left and right SQL are required"));
    };
    let left = read_sql(left)?;
    let right = read_sql(right)?;
    let schema = match &args.schema {
        Some(path) => Some(read_schema(path)?),
        None => None,
    };
    let backend = Backend::parse(&args.backend)
        .ok_or_else(|| fail(format!("unknown backend {:?}", args.backend)))?;
    let result = prove_equivalent_with_backend(
        &left,
        &right,
        schema.as_ref(),
        backend,
        Duration::from_secs_f64(args.timeout_s),
        &JavaRunner,
        None,
    );
    let status = match result.status {
        SmtStatus::Proven => "proven_equivalent",
        SmtStatus::ProvenConditionally => "proven_conditionally",
        SmtStatus::NotEquivalent => "not_equivalent",
        SmtStatus::Unknown => "not_proven",
    };
    let mut payload = json!({
        "status": status,
        "reason": result.reason,
        "method": result.method,
        "assumptions": result.assumptions,
    });
    if let Some(c) = &result.counterexample {
        payload["counterexample"] = serde_json::to_value(c).unwrap_or(Value::Null);
    }
    if !result.diagnostics.is_empty() {
        payload["diagnostics"] = json!(result.diagnostics);
    }
    emit_json(&payload, None)?;
    Ok(if result.proven() { OK } else { NOT_PROVEN })
}

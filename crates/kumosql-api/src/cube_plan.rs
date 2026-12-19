//! `kumosql cube-plan`: [`kumosql_analysis::cube_plan`] behind one versioned JSON request.
//!
//! The request lists output cubes (fact table, joins, group-by columns, filters, measures) and
//! optional pinned and existing cubes, table statistics and cost overrides. The answer proposes
//! shared intermediate cubes, says which output is rolled up from which cube with a SQL sketch
//! for each, compares the total cost with computing every output from its base tables, and lists
//! why roll-ups were refused. Nothing is run (`"executed": false`).
//!
//! Errors name the field by position and never repeat a value from the request.

use std::io::Read;
use std::path::Path;

use kumosql_analysis::cube_plan::{plan_cubes, CubePlan, CubePlanRequest};

use crate::{display_name, require_file, CliError, Command, Envelope, ErrorKind};

pub use kumosql_analysis::cube_plan::CUBE_PLAN_REQUEST;

/// The JSON Schema (draft 2020-12) of a v1 request, as shipped in
/// `schemas/v1/requests/cube-plan.schema.json`.
pub const CUBE_PLAN_REQUEST_SCHEMA: &str =
    include_str!("../schemas/v1/requests/cube-plan.schema.json");

/// The largest request, in UTF-8 bytes.
pub const MAX_CUBE_PLAN_BYTES: usize = 1024 * 1024;

fn bad_input(message: impl Into<String>) -> CliError {
    CliError::new(ErrorKind::BadInput, message)
}

/// Read a request from a stream, at most one byte beyond the limit.
pub fn read_cube_plan_json(reader: impl Read) -> Result<String, CliError> {
    let mut text = String::new();
    reader
        .take(MAX_CUBE_PLAN_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|_| bad_input("expected a UTF-8 cube plan request"))?;
    if text.len() > MAX_CUBE_PLAN_BYTES {
        return Err(bad_input(format!(
            "the cube plan request exceeds the {MAX_CUBE_PLAN_BYTES}-byte limit"
        )));
    }
    Ok(text)
}

/// Parse a v1 request. A syntax or shape error reports its line and column only.
pub fn parse_cube_plan_request(json: &str) -> Result<CubePlanRequest, CliError> {
    if json.len() > MAX_CUBE_PLAN_BYTES {
        return Err(bad_input(format!(
            "the cube plan request exceeds the {MAX_CUBE_PLAN_BYTES}-byte limit"
        )));
    }
    let json = json.strip_prefix('\u{feff}').unwrap_or(json);
    serde_json::from_str(json).map_err(|e| {
        bad_input(format!(
            "not a {CUBE_PLAN_REQUEST} request (line {}, column {})",
            e.line(),
            e.column()
        ))
    })
}

/// Plan a parsed request.
pub fn plan_cube_request(request: &CubePlanRequest) -> Result<Envelope<CubePlan>, CliError> {
    let plan = plan_cubes(request).map_err(|e| bad_input(e.0))?;
    Ok(Envelope::new(Command::CubePlan, plan))
}

/// `kumosql cube-plan -`: plan a v1 request given as JSON text.
pub fn cube_plan_json(json: &str) -> Result<Envelope<CubePlan>, CliError> {
    plan_cube_request(&parse_cube_plan_request(json)?)
}

/// `kumosql cube-plan <request>`: plan a v1 request file.
pub fn cube_plan(request: &Path) -> Result<Envelope<CubePlan>, CliError> {
    require_file(request, "request file")?;
    let file = std::fs::File::open(request).map_err(|_| {
        CliError::new(
            ErrorKind::NotReadable,
            format!("the request file {} cannot be read", display_name(request)),
        )
    })?;
    cube_plan_json(&read_cube_plan_json(file)?)
}

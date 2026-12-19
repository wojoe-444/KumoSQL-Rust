use std::io::Read;
use std::path::Path;

use kumosql_analysis::value_containment::{
    check_containment_in, check_values_containment, parse_profiles,
};
use serde::Deserialize;
use serde_json::Value;

use crate::{containment_report, load_schema, CliError, ContainmentOutput, Envelope, ErrorKind};

/// Maximum UTF-8 input size for either in-memory containment form.
pub const MAX_CONTAINMENT_BYTES: usize = 8 * 1024 * 1024;

fn bounded(text: &str) -> Result<(), CliError> {
    crate::input::check_byte_limit(
        text.len() as u64,
        MAX_CONTAINMENT_BYTES as u64,
        ErrorKind::BadInput,
        || "containment JSON exceeds the 8 MiB limit".to_string(),
    )
}

/// Read at most one byte beyond the limit to distinguish oversize input from EOF.
pub fn read_containment_json(reader: impl Read) -> Result<String, CliError> {
    crate::input::read_bounded_utf8(
        reader,
        MAX_CONTAINMENT_BYTES as u64,
        ErrorKind::BadInput,
        || "expected UTF-8 containment JSON".to_string(),
        || "containment JSON exceeds the 8 MiB limit".to_string(),
    )
}

/// Compare two selectors in a v1 profile, profile list or {"profiles": [...]} document.
pub fn containment_json(
    profiles: &str,
    a: &str,
    b: &str,
    schema: Option<&Path>,
) -> Result<Envelope<ContainmentOutput>, CliError> {
    load_schema(schema)?;
    bounded(profiles)?;
    // Profile decoding errors can quote input values. Keep them out of diagnostics.
    let loaded = parse_profiles(profiles, "profiles").map_err(|_| {
        CliError::new(
            ErrorKind::BadInput,
            "expected KumoSQL data profiles (version 1) as one profile, a list, or {\"profiles\": [...]}",
        )
    })?;
    let result = check_containment_in(&loaded, a, b).map_err(|_| {
        CliError::new(
            ErrorKind::BadArguments,
            "each TABLE.COLUMN selector must match exactly one profiled column",
        )
    })?;
    Ok(containment_report(a, b, result))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Values {
    a_values: Vec<Value>,
    b_values: Vec<Value>,
    #[serde(default)]
    a_nulls: u64,
    #[serde(default)]
    a_complete: bool,
    #[serde(default)]
    b_complete: bool,
}

/// Compare JSON arrays a_values and b_values. Each is observational unless its
/// corresponding completeness flag is true. a_nulls counts additional nulls.
pub fn containment_values(
    json: &str,
    schema: Option<&Path>,
) -> Result<Envelope<ContainmentOutput>, CliError> {
    load_schema(schema)?;
    bounded(json)?;
    let invalid = || {
        CliError::new(
            ErrorKind::BadInput,
            "expected a JSON object with a_values and b_values arrays, optional boolean a_complete and b_complete, and optional unsigned a_nulls",
        )
    };
    // Serde also accepts positional arrays for structs. Require named evidence.
    let json = json.trim_start_matches('\u{feff}');
    if !json.trim_start().starts_with('{') {
        return Err(invalid());
    }
    let input: Values = serde_json::from_str(json).map_err(|_| invalid())?;
    let result = check_values_containment(
        &input.a_values,
        &input.b_values,
        input.a_nulls,
        input.a_complete,
        input.b_complete,
    );
    Ok(containment_report("a", "b", result))
}

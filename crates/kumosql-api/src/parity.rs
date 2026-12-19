//! `kumosql parity`: can a candidate table show the information a legacy table shows?

use std::collections::BTreeMap;

use kumosql_analysis::semantic_parity::{check_parity, ParityOptions, ParityReport};
use kumosql_pipeline::schema_file::SchemaFile;

use crate::sql::comparison_input;
use crate::{CliError, Command, Envelope, ErrorKind};

/// Options of `kumosql parity` beyond the two queries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParityArgs {
    /// Only these legacy columns matter; empty compares every column.
    pub columns: Vec<String>,
    /// The name the reconciliation SQL reads the legacy table by (default `legacy`).
    pub legacy_table: Option<String>,
    /// The name the derivation reads the candidate table by (default `candidate`).
    pub candidate_table: Option<String>,
    /// Absolute tolerance for measure columns in the reconciliation SQL, as a decimal number.
    pub tolerance: Option<String>,
    /// Unique keys by table: a left join on one cannot fan out.
    pub unique_keys: BTreeMap<String, Vec<Vec<String>>>,
    /// Skip the bounded proof of the derivation.
    pub no_prove: bool,
}

fn table_name(name: &Option<String>, default: &str) -> Result<String, CliError> {
    match name {
        None => Ok(default.to_string()),
        Some(n)
            if !n.trim().is_empty()
                && n.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '$')) =>
        {
            Ok(n.clone())
        }
        Some(_) => Err(CliError::new(
            ErrorKind::BadArguments,
            "a table name may hold letters, digits, _, -, . and $ only",
        )),
    }
}

/// Check whether the table `candidate` builds can show what the table `legacy` builds shows.
pub fn parity(
    legacy: &str,
    candidate: &str,
    args: &ParityArgs,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<ParityReport>, CliError> {
    let legacy = comparison_input(legacy)?;
    let candidate = comparison_input(candidate)?;
    let tolerance = match &args.tolerance {
        None => None,
        Some(t) => match t.trim().parse::<f64>() {
            Ok(v) if v.is_finite() && v >= 0.0 => Some(v),
            _ => {
                return Err(CliError::new(
                    ErrorKind::BadArguments,
                    "the tolerance must be a non-negative number",
                ))
            }
        },
    };
    let options = ParityOptions {
        schema: schema
            .map(|s| {
                s.tables
                    .iter()
                    .map(|(t, fields)| {
                        (
                            t.clone(),
                            fields.iter().map(|f| f.name.to_lowercase()).collect(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default(),
        unique_keys: args.unique_keys.clone(),
        columns: (!args.columns.is_empty()).then(|| args.columns.clone()),
        candidate_table: table_name(&args.candidate_table, "candidate")?,
        legacy_table: table_name(&args.legacy_table, "legacy")?,
        tolerance,
        prove: !args.no_prove,
        ..ParityOptions::default()
    };
    Ok(Envelope::new(
        Command::Parity,
        check_parity(&legacy, &candidate, &options),
    ))
}

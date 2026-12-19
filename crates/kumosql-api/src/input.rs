//! Shared bounded input reading, duration parsing, schema conversion, and contract policy.

use std::io::Read;
use std::path::Path;

use kumosql_facts::SelectionPolicy;
use kumosql_pipeline::schema_file::SchemaField;
use kumosql_pipeline::SchemaFile;
use kumosql_prover::{ProverSchema, TableSchema};
use serde::{Deserialize, Serialize};

use crate::{display_name, require_file, CliError, ErrorKind};

/// Check that `bytes` does not exceed `limit`, returning `Err(CliError::new(kind, too_large_msg()))`.
pub(crate) fn check_byte_limit(
    bytes: u64,
    limit: u64,
    kind: ErrorKind,
    too_large_msg: impl FnOnce() -> String,
) -> Result<(), CliError> {
    if bytes > limit {
        return Err(CliError::new(kind, too_large_msg()));
    }
    Ok(())
}

/// Read at most `limit + 1` bytes from `reader` as UTF-8, reporting `read_err_kind` on I/O or
/// UTF-8 failure and `too_large_kind` when the input exceeds `limit` bytes.
pub(crate) fn read_bounded_utf8_with_kinds(
    reader: impl Read,
    limit: u64,
    read_err_kind: ErrorKind,
    read_err_msg: impl FnOnce() -> String,
    too_large_kind: ErrorKind,
    too_large_msg: impl FnOnce() -> String,
) -> Result<String, CliError> {
    let mut text = String::new();
    reader
        .take(limit + 1)
        .read_to_string(&mut text)
        .map_err(|_| CliError::new(read_err_kind, read_err_msg()))?;
    check_byte_limit(text.len() as u64, limit, too_large_kind, too_large_msg)?;
    Ok(text)
}

/// Read at most `limit + 1` bytes from `reader` as UTF-8, reporting `ErrorKind::BadInput` on
/// oversize input.
pub(crate) fn read_bounded_utf8(
    reader: impl Read,
    limit: u64,
    read_err_kind: ErrorKind,
    read_err_msg: impl FnOnce() -> String,
    too_large_msg: impl FnOnce() -> String,
) -> Result<String, CliError> {
    read_bounded_utf8_with_kinds(
        reader,
        limit,
        read_err_kind,
        read_err_msg,
        ErrorKind::BadInput,
        too_large_msg,
    )
}

/// Read a bounded UTF-8 file, checking `require_file` first and reading at most `limit + 1` bytes.
/// I/O and UTF-8 failures report `ErrorKind::NotReadable`; oversize files report
/// `ErrorKind::BadInput`.
pub(crate) fn read_bounded_file(
    path: &Path,
    role: &str,
    limit: u64,
    include_name: bool,
) -> Result<String, CliError> {
    require_file(path, role)?;
    let label = if include_name {
        format!("{role} {}", display_name(path))
    } else {
        role.to_string()
    };
    let file = std::fs::File::open(path).map_err(|_| {
        CliError::new(
            ErrorKind::NotReadable,
            format!("cannot read the {label} as UTF-8"),
        )
    })?;
    read_bounded_utf8(
        file,
        limit,
        ErrorKind::NotReadable,
        || format!("cannot read the {label} as UTF-8"),
        || format!("the {label} exceeds {limit} bytes"),
    )
}

/// Read a bounded UTF-8 file, distinguishing I/O errors (`ErrorKind::NotReadable`) from invalid
/// UTF-8 (`ErrorKind::BadInput`) and oversize input (`ErrorKind::BadInput`).
pub(crate) fn read_bounded_file_strict_utf8(
    path: &Path,
    role: &str,
    limit: u64,
) -> Result<String, CliError> {
    require_file(path, role)?;
    let name = display_name(path);
    let not_readable = || {
        CliError::new(
            ErrorKind::NotReadable,
            format!("the {role} {name} could not be read"),
        )
    };
    let too_large = || format!("the {role} {name} exceeds the {limit}-byte limit");
    let meta = std::fs::metadata(path).map_err(|_| not_readable())?;
    check_byte_limit(meta.len(), limit, ErrorKind::BadInput, too_large)?;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(limit + 1).read_to_end(&mut bytes))
        .map_err(|_| not_readable())?;
    check_byte_limit(bytes.len() as u64, limit, ErrorKind::BadInput, too_large)?;
    String::from_utf8(bytes).map_err(|_| {
        CliError::new(
            ErrorKind::BadInput,
            format!("the {role} {name} is not UTF-8 text"),
        )
    })
}

/// Convert a catalog table's columns to a [`TableSchema`], preserving unknown types and keeping
/// repeated fields as `ARRAY<T>` rather than their element type.
pub(crate) fn table_schema_from_fields(fields: &[SchemaField]) -> TableSchema {
    let types = fields.iter().filter_map(|f| {
        let t = f.field_type.as_ref()?;
        let t = if f.is_repeated() {
            format!("ARRAY<{t}>")
        } else {
            t.clone()
        };
        Some((&f.name, t))
    });
    TableSchema::new(fields.iter().map(|f| &f.name)).with_types(types)
}

/// Build a [`ProverSchema`] from an optional [`SchemaFile`].
pub(crate) fn schema_file_to_prover_schema(schema: Option<&SchemaFile>) -> ProverSchema {
    let mut tables = ProverSchema::new();
    if let Some(catalog) = schema {
        for (name, fields) in &catalog.tables {
            tables.add_table(name, table_schema_from_fields(fields));
        }
    }
    tables
}

/// Validate an optional positive duration in seconds up to `max`.
pub(crate) fn parse_bounded_seconds(
    seconds: Option<f64>,
    max: f64,
    flag: &str,
) -> Result<Option<f64>, CliError> {
    let Some(val) = seconds else {
        return Ok(None);
    };
    if !val.is_finite() || val <= 0.0 || val > max {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            format!("{flag} must be a positive number up to {max}"),
        ));
    }
    Ok(Some(val))
}

/// Contract admission policy shared by `cube-plan`, `contracts-admit`, and `facts-propagate`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
#[serde(rename_all = "snake_case")]
pub enum ContractPolicy {
    /// Only enforced or freshly verified facts (self-claimed manifests carry no authorization).
    Strict,
    /// As strict, allowing stale passing observations as conditional assumptions.
    Analysis,
    /// Default (matches `kumosql prove --contracts`): also admit live declarations as assumptions.
    #[default]
    Contractual,
    /// Inspect only: never apply join shortcuts or rewrite cubes.
    Exploratory,
}

impl ContractPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            ContractPolicy::Strict => "strict",
            ContractPolicy::Analysis => "analysis",
            ContractPolicy::Contractual => "contractual",
            ContractPolicy::Exploratory => "exploratory",
        }
    }

    pub fn parse(text: &str) -> Result<Self, CliError> {
        text.trim().parse().map_err(|()| {
            CliError::new(
                ErrorKind::BadArguments,
                "expected policy to be strict, analysis, contractual, or exploratory",
            )
        })
    }

    pub fn to_selection_policy(self) -> SelectionPolicy {
        match self {
            ContractPolicy::Strict => SelectionPolicy::strict(),
            ContractPolicy::Analysis => SelectionPolicy::analysis(),
            ContractPolicy::Contractual => SelectionPolicy::contractual(),
            ContractPolicy::Exploratory => SelectionPolicy::exploratory(),
        }
    }

    pub(crate) fn to_selection_policy_with_max_age(
        self,
        max_age_seconds: Option<i64>,
    ) -> Result<SelectionPolicy, CliError> {
        let mut policy = self.to_selection_policy();
        if let Some(seconds) = max_age_seconds {
            if seconds < 0 {
                return Err(CliError::new(
                    ErrorKind::BadArguments,
                    "max_age_seconds must be non-negative",
                ));
            }
            policy = policy.with_max_observation_age(seconds);
        }
        Ok(policy)
    }
}

impl std::str::FromStr for ContractPolicy {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "strict" => Ok(ContractPolicy::Strict),
            "analysis" => Ok(ContractPolicy::Analysis),
            "contractual" => Ok(ContractPolicy::Contractual),
            "exploratory" => Ok(ContractPolicy::Exploratory),
            _ => Err(()),
        }
    }
}

//! Shared bounded input reading, duration parsing, and contract policy.

use std::io::Read;

use kumosql_facts::SelectionPolicy;
use serde::{Deserialize, Serialize};

use crate::{CliError, ErrorKind};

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

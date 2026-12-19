//! `kumosql cache clear`: empty the analysis cache folder.
//!
//! The one command that deletes files, and only the ones the cache wrote: its entries, its
//! marker file and the folders they were in ([`kumosql_pipeline::analysis_cache::clear`]). A
//! folder that is not empty and holds no cache marker is refused, so a mistyped `--cache-dir`
//! cannot remove anything else.

use std::path::Path;

use kumosql_pipeline::analysis_cache::{clear, default_dir};
use serde::Serialize;

use crate::{CliError, Command, Envelope, ErrorKind};

/// The body of a `kumosql/cache-clear/v1` document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CacheClearOutput {
    /// Whether the cache folder existed. `false` is not an error: there was nothing to clear.
    pub existed: bool,
    /// Entries removed.
    pub entries_removed: u64,
    /// Their size in bytes.
    pub bytes_removed: u64,
}

/// Empty the analysis cache in `dir`, or in the default per-user folder when `None`.
pub fn cache_clear(dir: Option<&Path>) -> Result<Envelope<CacheClearOutput>, CliError> {
    let default = default_dir();
    let dir = dir.unwrap_or(&default);
    let cleared = clear(dir).map_err(|e| CliError::new(ErrorKind::BadInput, e.to_string()))?;
    Ok(Envelope::new(
        Command::CacheClear,
        CacheClearOutput {
            existed: cleared.existed,
            entries_removed: cleared.entries,
            bytes_removed: cleared.bytes,
        },
    ))
}

//! The state file of a resumable reduction (`--resume <state-file>`).
//!
//! The file is written only when the caller names one. It holds the tables the search had
//! reached (their SQL text, so keep it out of version control), the moves taken and the
//! counters, in a deterministic layout: sorted keys, no timestamps, no absolute paths. It is read
//! back on the next run with the same project and options; a state that belongs to something else
//! is refused, never applied. Whatever it holds, the patch of a resumed run is proved against the
//! project as it is on disk, so a stale or edited state file cannot make an unproved patch pass.

use std::path::Path;

use serde_json::{json, Value};

use super::ReductionError;
use crate::table_minimizer::SearchState;

/// The `schema` member of a state file.
pub const STATE_SCHEMA: &str = "kumosql/reduce-state/v1";

/// The saved state at `path`, `None` when there is no such file yet.
pub fn load(path: &Path) -> Result<Option<SearchState>, ReductionError> {
    if !kumosql_core::fs_paths::exists(path) {
        return Ok(None);
    }
    let shown = kumosql_core::fs_paths::display_path(path);
    let text = kumosql_core::fs_paths::read_to_string(path)
        .map_err(|_| ReductionError(format!("cannot read the state file {shown}")))?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|_| ReductionError(format!("{shown} is not a reduction state file")))?;
    if value["schema"] != STATE_SCHEMA {
        return Err(ReductionError(format!(
            "{shown} is not a reduction state file of this version"
        )));
    }
    SearchState::from_json(&value["search"])
        .map(Some)
        .map_err(|e| ReductionError(format!("{shown}: {e}")))
}

/// Write `state` to `path` (created, or replaced).
pub fn save(path: &Path, state: &SearchState) -> Result<(), ReductionError> {
    let document = json!({"schema": STATE_SCHEMA, "search": state.to_json()});
    let text = serde_json::to_string_pretty(&document)
        .map_err(|_| ReductionError("cannot encode the reduction state".into()))?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = kumosql_core::fs_paths::create_dir_all(parent);
    }
    kumosql_core::fs_paths::write(path, text + "\n").map_err(|_| {
        ReductionError(format!(
            "cannot write the state file {}",
            kumosql_core::fs_paths::display_path(path)
        ))
    })
}

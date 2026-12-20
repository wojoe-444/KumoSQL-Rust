//! Atomic JSON files in the data folder (cached rows and summaries).

use std::path::Path;

use serde_json::Value;

/// Write `value` to `path` through a temporary file in the same folder and a rename.
pub fn write_json_atomic(path: &Path, value: &Value) -> std::io::Result<()> {
    let bytes = serde_json::to_string(value)?;
    kumosql_core::write_atomic(path, bytes.as_bytes())
}

/// The JSON in `path`, or `None` when missing or unreadable.
pub fn read_json(path: &Path) -> Option<Value> {
    kumosql_core::fs_paths::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
}

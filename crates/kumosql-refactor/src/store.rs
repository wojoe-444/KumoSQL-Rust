//! Atomic JSON files in the data folder (cached rows and summaries).

use std::io::Write;
use std::path::Path;

use serde_json::Value;

/// Write `value` to `path` through a temporary file in the same folder and a rename.
pub fn write_json_atomic(path: &Path, value: &Value) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    kumosql_core::fs_paths::create_dir_all(parent)?;
    let temp = parent.join(format!(".kumosql-{}.tmp", uuid::Uuid::new_v4().simple()));
    let result = (|| {
        let mut file = kumosql_core::fs_paths::create_file(&temp)?;
        file.write_all(serde_json::to_string(value)?.as_bytes())?;
        file.sync_all()?;
        drop(file);
        kumosql_core::fs_paths::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = kumosql_core::fs_paths::remove_file(&temp);
    }
    result
}

/// The JSON in `path`, or `None` when missing or unreadable.
pub fn read_json(path: &Path) -> Option<Value> {
    kumosql_core::fs_paths::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
}

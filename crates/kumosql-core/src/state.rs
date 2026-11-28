use crate::error::Result;
use crate::paths::data_dir;
use serde_json::{Map, Value};
use std::fs;
use std::path::{Path, PathBuf};

/// Path to KumoSQL's shared persistent local state file (`state.json`).
pub fn state_file_path() -> PathBuf {
    data_dir().join("state.json")
}

/// Load the persistent JSON state object from disk, returning an empty object if absent or unreadable.
pub fn load_state_at(path: &Path) -> Map<String, Value> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default(),
        Err(_) => Map::new(),
    }
}

/// Load the default `state.json`.
pub fn load_state() -> Map<String, Value> {
    load_state_at(&state_file_path())
}

/// Atomically save the persistent JSON state object to disk.
pub fn save_state_at(path: &Path, state: &Map<String, Value>) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let json = serde_json::to_string_pretty(&Value::Object(state.clone()))?;
    fs::write(&tmp, format!("{json}\n"))?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Save to the default `state.json`.
pub fn save_state(state: &Map<String, Value>) -> Result<()> {
    save_state_at(&state_file_path(), state)
}

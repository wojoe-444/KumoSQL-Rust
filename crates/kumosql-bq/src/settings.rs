//! Sections of KumoSQL's local `state.json` that the BigQuery features read and write.
//!
//! The `bigquery` section holds the chosen projects, the billing project, the query cache
//! lifetime and the execution location; `scope_queries` holds the byte cap; `schema_fetch`
//! holds the opt-in toggle. A [`StateStore`] can also live only in memory (for tests and for
//! callers that must not persist anything).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value};

use crate::error::BqError;
use crate::util::lock;

/// Section of `state.json` with the BigQuery settings.
pub const BIGQUERY_SECTION: &str = "bigquery";
/// Section of `state.json` with the query byte cap.
pub const SCOPE_QUERIES_SECTION: &str = "scope_queries";

/// BigQuery bills at least 10 MB per query, so a smaller cap could never run anything.
pub const MIN_BYTES_BILLED: u64 = 10 * 1000 * 1000;
/// The default byte cap: 1 GiB.
pub const DEFAULT_MAX_BYTES_BILLED: u64 = 1 << 30;
/// The largest byte cap Settings accepts: 1 TiB.
pub const MAX_BYTES_BILLED: u64 = 1 << 40;

enum Backend {
    File { path: PathBuf, guard: Mutex<()> },
    Memory(Mutex<Map<String, Value>>),
}

/// Where settings are kept: a `state.json` file or memory. Cheap to clone; clones share storage.
#[derive(Clone)]
pub struct StateStore {
    backend: Arc<Backend>,
}

impl std::fmt::Debug for StateStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &*self.backend {
            Backend::File { path, .. } => f.debug_tuple("StateStore").field(path).finish(),
            Backend::Memory(_) => f.write_str("StateStore(memory)"),
        }
    }
}

impl StateStore {
    /// The shared `state.json` in the KumoSQL data folder (`KUMOSQL_HOME` or the platform default).
    pub fn default_location() -> Self {
        Self::at(kumosql_core::state::state_file_path())
    }

    /// A `state.json` at `path`.
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self {
            backend: Arc::new(Backend::File {
                path: path.into(),
                guard: Mutex::new(()),
            }),
        }
    }

    /// Settings that live only as long as this value (and its clones).
    pub fn in_memory() -> Self {
        Self {
            backend: Arc::new(Backend::Memory(Mutex::new(Map::new()))),
        }
    }

    /// The file behind this store, if any.
    pub fn path(&self) -> Option<&Path> {
        match &*self.backend {
            Backend::File { path, .. } => Some(path),
            Backend::Memory(_) => None,
        }
    }

    /// The named section, or `Value::Null` when it is missing or the file is unreadable.
    pub fn get_section(&self, name: &str) -> Value {
        match &*self.backend {
            Backend::File { path, guard } => {
                let _held = lock(guard);
                kumosql_core::state::load_state_at(path)
                    .remove(name)
                    .unwrap_or(Value::Null)
            }
            Backend::Memory(map) => lock(map).get(name).cloned().unwrap_or(Value::Null),
        }
    }

    /// Replace the named section, keeping every other section. A file that is there but cannot
    /// be read is an error (after a short retry), never an empty state to overwrite.
    pub fn set_section(&self, name: &str, value: Value) -> Result<(), BqError> {
        match &*self.backend {
            Backend::File { path, guard } => {
                let _held = lock(guard);
                // Never drops a section it could not read, and refuses the user's real data
                // folder outside KumoSQL's own programs (kumosql_core::state::writes_allowed).
                kumosql_core::state::set_section_at(path, name, value)
                    .map_err(|error| BqError::State(error.to_string()))
            }
            Backend::Memory(map) => {
                lock(map).insert(name.to_string(), value);
                Ok(())
            }
        }
    }

    /// The named section as an object (empty when missing or not an object).
    pub fn section_object(&self, name: &str) -> Map<String, Value> {
        match self.get_section(name) {
            Value::Object(map) => map,
            _ => Map::new(),
        }
    }

    /// Merge `changes` into the named section.
    pub fn update_section(&self, name: &str, changes: Map<String, Value>) -> Result<(), BqError> {
        let mut section = self.section_object(name);
        section.extend(changes);
        self.set_section(name, Value::Object(section))
    }
}

/// The BigQuery location queries run in (`bigquery.location`), or `""` when none is set.
pub fn execution_location(state: &StateStore) -> String {
    match state.section_object(BIGQUERY_SECTION).get("location") {
        Some(Value::String(value)) => value.trim().to_string(),
        _ => String::new(),
    }
}

/// The byte cap for queries KumoSQL runs (`scope_queries.max_bytes_billed`, default 1 GiB).
/// A malformed or out-of-range value falls back to the default.
pub fn max_bytes_billed(state: &StateStore) -> u64 {
    let section = state.get_section(SCOPE_QUERIES_SECTION);
    let raw = match &section {
        Value::Object(map) => map.get("max_bytes_billed"),
        Value::Null => None,
        _ => return DEFAULT_MAX_BYTES_BILLED,
    };
    match raw {
        None => DEFAULT_MAX_BYTES_BILLED,
        Some(value) => value
            .as_u64()
            .filter(|cap| (MIN_BYTES_BILLED..=MAX_BYTES_BILLED).contains(cap))
            .unwrap_or(DEFAULT_MAX_BYTES_BILLED),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn file_store_round_trips_and_keeps_other_sections() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::at(dir.path().join("state.json"));
        assert_eq!(store.get_section("bigquery"), Value::Null);
        store.set_section("other", json!({"keep": true})).unwrap();
        store
            .set_section("bigquery", json!({"location": " EU "}))
            .unwrap();
        assert_eq!(store.get_section("other"), json!({"keep": true}));
        assert_eq!(execution_location(&store), "EU");
        let reopened = StateStore::at(dir.path().join("state.json"));
        assert_eq!(execution_location(&reopened), "EU");
    }

    #[test]
    fn unreadable_file_is_kept_aside_not_lost() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        std::fs::write(&path, "garbage").unwrap();
        let store = StateStore::at(&path);
        store
            .set_section("bigquery", json!({"location": "EU"}))
            .unwrap();
        assert_eq!(execution_location(&store), "EU");
        let kept = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("state.json.unreadable-")
            });
        assert!(kept);
    }

    #[test]
    fn memory_store_is_shared_between_clones() {
        let store = StateStore::in_memory();
        let clone = store.clone();
        let mut changes = Map::new();
        changes.insert("billingProject".into(), json!("p"));
        clone.update_section("bigquery", changes).unwrap();
        assert_eq!(
            store.section_object("bigquery")["billingProject"],
            json!("p")
        );
        assert!(store.path().is_none());
    }

    #[test]
    fn byte_cap_validates_range_and_type() {
        let store = StateStore::in_memory();
        assert_eq!(max_bytes_billed(&store), DEFAULT_MAX_BYTES_BILLED);
        store
            .set_section(
                SCOPE_QUERIES_SECTION,
                json!({"max_bytes_billed": 50_000_000}),
            )
            .unwrap();
        assert_eq!(max_bytes_billed(&store), 50_000_000);
        for bad in [
            json!(5),
            json!(true),
            json!("100000000"),
            json!(1.5e7),
            json!(u64::MAX),
        ] {
            store
                .set_section(SCOPE_QUERIES_SECTION, json!({"max_bytes_billed": bad}))
                .unwrap();
            assert_eq!(max_bytes_billed(&store), DEFAULT_MAX_BYTES_BILLED);
        }
    }
}

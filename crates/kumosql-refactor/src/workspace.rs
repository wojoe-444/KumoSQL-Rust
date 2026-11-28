//! Where the saved settings of this crate live: one `state.json` (shared with the rest of KumoSQL
//! through [`kumosql_bq::StateStore`]), an optional data folder for cached rows, a clock and the
//! execution context that cached warehouse answers are bound to.
//!
//! Every stateful function takes a `&Workspace`, so tests run against a temporary folder or memory
//! and never touch the user's own settings.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use kumosql_bq::util::{system_clock, Clock};
use kumosql_bq::StateStore;
use serde_json::Value;

/// The default execution context: answers obtained without a warehouse connection.
pub const OFFLINE_CONTEXT: &str = "offline";

/// Saved settings, cached rows, a clock and an execution context.
#[derive(Clone)]
pub struct Workspace {
    state: StateStore,
    data_dir: Option<PathBuf>,
    clock: Clock,
    context: String,
}

impl std::fmt::Debug for Workspace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Workspace")
            .field("state", &self.state)
            .field("data_dir", &self.data_dir)
            .field("context", &self.context)
            .finish()
    }
}

impl Workspace {
    /// `state.json` and cached rows in `dir` (created on first write).
    pub fn at(dir: impl AsRef<Path>) -> Self {
        let dir = dir.as_ref().to_path_buf();
        Workspace {
            state: StateStore::at(dir.join("state.json")),
            data_dir: Some(dir),
            clock: system_clock(),
            context: OFFLINE_CONTEXT.to_string(),
        }
    }

    /// KumoSQL's own data folder (`KUMOSQL_HOME` or the platform default).
    pub fn default_location() -> Self {
        Workspace::at(kumosql_core::paths::data_dir())
    }

    /// Settings that live only in memory; nothing is written to disk.
    pub fn in_memory() -> Self {
        Workspace {
            state: StateStore::in_memory(),
            data_dir: None,
            clock: system_clock(),
            context: OFFLINE_CONTEXT.to_string(),
        }
    }

    /// An existing store (shared with other KumoSQL crates) and an optional data folder.
    pub fn with_store(state: StateStore, data_dir: Option<PathBuf>) -> Self {
        Workspace {
            state,
            data_dir,
            clock: system_clock(),
            context: OFFLINE_CONTEXT.to_string(),
        }
    }

    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// Bind cached warehouse answers to this context (billing project, location, credentials).
    pub fn with_context(mut self, context: impl Into<String>) -> Self {
        self.context = context.into();
        self
    }

    pub fn state(&self) -> &StateStore {
        &self.state
    }

    pub fn data_dir(&self) -> Option<&Path> {
        self.data_dir.as_deref()
    }

    pub fn context(&self) -> &str {
        &self.context
    }

    /// Seconds since the epoch.
    pub fn now(&self) -> f64 {
        (self.clock)()
    }

    pub fn clock(&self) -> Clock {
        Arc::clone(&self.clock)
    }

    /// A saved section, or `default` when missing.
    pub fn section(&self, name: &str, default: Value) -> Value {
        match self.state.get_section(name) {
            Value::Null => default,
            value => value,
        }
    }

    /// Replace a saved section.
    pub fn set_section(&self, name: &str, value: Value) -> Result<(), String> {
        self.state
            .set_section(name, value)
            .map_err(|error| error.to_string())
    }

    /// The billing project chosen in the BigQuery settings (`""` when none).
    pub fn billing_project(&self) -> String {
        kumosql_bq::catalog::billing_project(&self.state)
    }

    /// The query cache lifetime of the BigQuery settings, in seconds (default 48 hours).
    pub fn query_cache_seconds(&self) -> f64 {
        kumosql_bq::catalog::query_cache_seconds(&self.state)
    }
}

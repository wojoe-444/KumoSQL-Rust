//! How an incremental table runs after its first build, kept apart from the full refresh.
//!
//! Dataform runs an incremental table's full query ([`Model::sql`] with [`Model::pre_operations`]
//! and [`Model::post_operations`]) when the table does not exist or on a full refresh, and its
//! incremental form on every later run: the incremental query, its own pre/post operations, and
//! a `MERGE` on the top-level `uniqueKey` restricted by `bigquery.updatePartitionFilter` (or an
//! append when there is no key). Both loaders record the incremental form in
//! [`Model::incremental_execution`] with the same meaning:
//!
//! * from SQLX, the query and operations rendered with `incremental()` true, the literal
//!   `uniqueKey` and `updatePartitionFilter` of the config;
//! * from a compiled graph, `incrementalQuery`, `incrementalPreOps`, `incrementalPostOps`,
//!   `uniqueKey` and `bigquery.updatePartitionFilter` (absent lists are empty, as in the proto
//!   JSON Dataform writes).
//!
//! The merge key is never taken from `assertions`: an assertion key is checked by a separate
//! action and says nothing about which rows a merge matches. A setting that is present but cannot
//! be read (computed, or not the shape Dataform takes) is listed in
//! [`IncrementalExecution::unread`] rather than read as absent, so consumers can refuse to model
//! the run instead of guessing.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use kumosql_sql::js::JsValue;
use kumosql_sql::sqlx::SqlxConfig;

use crate::types::{Model, ModelKind};

/// The incremental form of an incremental table (see the module documentation).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncrementalExecution {
    /// The query of incremental runs, refs resolved. Equal to [`Model::sql`] when the model has
    /// no incremental branch; empty when a compiled graph gives none (then `unread` says so).
    pub query: String,
    /// Pre-operations of incremental runs (each block or compiled statement as written).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pre_operations: Vec<String>,
    /// Post-operations of incremental runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub post_operations: Vec<String>,
    /// The top-level `uniqueKey` the merge matches rows on; empty for an append.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub merge_key: Vec<String>,
    /// `bigquery.updatePartitionFilter` (or its top-level spelling), as written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_partition_filter: Option<String>,
    /// Settings of the incremental run that are present but were not read, one phrase each
    /// (never SQL). When this is not empty, what an incremental run executes is not known.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unread: Vec<String>,
}

impl IncrementalExecution {
    /// Whether every setting of the incremental run was read.
    pub fn is_fully_read(&self) -> bool {
        self.unread.is_empty()
    }
}

/// Which run of a model an [`ExecutionPath`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionPathKind {
    /// The first build or a full refresh (every run of a model that is not incremental).
    FullRefresh,
    /// A later run of an incremental table.
    Incremental,
}

impl ExecutionPathKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ExecutionPathKind::FullRefresh => "full_refresh",
            ExecutionPathKind::Incremental => "incremental",
        }
    }

    /// The run in words (`full-refresh runs`, `incremental runs`).
    pub fn describe(self) -> &'static str {
        match self {
            ExecutionPathKind::FullRefresh => "full-refresh runs",
            ExecutionPathKind::Incremental => "incremental runs",
        }
    }
}

/// One way a model runs: its query with the operations around it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionPath<'a> {
    pub kind: ExecutionPathKind,
    pub query: &'a str,
    pub pre_operations: &'a [String],
    pub post_operations: &'a [String],
    /// Settings of this run that were not read ([`IncrementalExecution::unread`]); always empty
    /// for the full refresh.
    pub unread: &'a [String],
}

impl Model {
    /// The ways the model runs: the full refresh, then for an incremental table its incremental
    /// run. A model loaded without an [`IncrementalExecution`] (built by hand) falls back to
    /// [`Model::incremental_query`] and the incremental operations, which mean the same for SQLX.
    pub fn execution_paths(&self) -> Vec<ExecutionPath<'_>> {
        let mut paths = vec![ExecutionPath {
            kind: ExecutionPathKind::FullRefresh,
            query: &self.sql,
            pre_operations: &self.pre_operations,
            post_operations: &self.post_operations,
            unread: &[],
        }];
        if self.kind != ModelKind::Incremental {
            return paths;
        }
        paths.push(match &self.incremental_execution {
            Some(run) => ExecutionPath {
                kind: ExecutionPathKind::Incremental,
                query: &run.query,
                pre_operations: &run.pre_operations,
                post_operations: &run.post_operations,
                unread: &run.unread,
            },
            None => ExecutionPath {
                kind: ExecutionPathKind::Incremental,
                query: self.incremental_query.as_deref().unwrap_or(&self.sql),
                pre_operations: self
                    .incremental_pre_operations
                    .as_deref()
                    .unwrap_or(&self.pre_operations),
                post_operations: self
                    .incremental_post_operations
                    .as_deref()
                    .unwrap_or(&self.post_operations),
                unread: &[],
            },
        });
        paths
    }
}

/// Strategy settings this crate does not model, read from a config map (`strategy`,
/// `incrementalStrategy`, `incrementalPredicates`). A strategy that only restates what the key
/// implies (`merge` with a key, `append` without) is not listed.
fn strategy_unread<'a>(
    get: impl Fn(&str) -> Option<Option<&'a str>>,
    keyed: bool,
    unread: &mut Vec<String>,
) {
    for key in ["incrementalStrategy", "strategy"] {
        if let Some(value) = get(key) {
            let value = value.map(|v| v.trim().to_lowercase()).unwrap_or_default();
            let restates = (value == "merge" && keyed) || (value == "append" && !keyed);
            if !restates {
                unread.push(format!("{key} is not a merge on uniqueKey or an append"));
            }
        }
    }
    for key in ["incrementalPredicates", "incrementalPredicate"] {
        if get(key).is_some() {
            unread.push(format!("{key} is not modelled"));
        }
    }
}

/// The incremental run of a SQLX model: `query` and the operations as rendered with
/// `incremental()` true, the rest from the config.
pub(crate) fn from_sqlx(
    config: &SqlxConfig,
    query: String,
    pre_operations: Vec<String>,
    post_operations: Vec<String>,
) -> IncrementalExecution {
    let mut unread = Vec::new();
    let merge_key_unread = config
        .merge_key
        .as_ref()
        .is_some_and(|item| item.unresolved.is_some())
        || config.computed.iter().any(|c| c == "uniqueKey");
    if merge_key_unread {
        unread.push("uniqueKey is computed or not a list of column names".to_string());
    }
    if config
        .computed
        .iter()
        .any(|c| c == "updatePartitionFilter" || c == "bigquery")
    {
        unread.push("updatePartitionFilter is computed or not a string".to_string());
    }
    let raw_str = |key: &str| {
        config.raw.get(key).map(|v| match v {
            JsValue::String(s) => Some(s.as_str()),
            _ => None,
        })
    };
    strategy_unread(raw_str, !config.unique_key.is_empty(), &mut unread);
    IncrementalExecution {
        query,
        pre_operations,
        post_operations,
        merge_key: if merge_key_unread {
            Vec::new()
        } else {
            config.unique_key.clone()
        },
        update_partition_filter: config.bigquery.update_partition_filter.clone(),
        unread,
    }
}

/// The incremental run of a compiled graph table (one entry of `tables`).
pub(crate) fn from_compiled(map: &Map<String, Value>) -> IncrementalExecution {
    let mut unread = Vec::new();
    let query = match map.get("incrementalQuery") {
        Some(Value::String(q)) if !q.trim().is_empty() => q.clone(),
        Some(Value::String(_)) | None | Some(Value::Null) => {
            unread.push("the compiled graph gives no incrementalQuery".to_string());
            String::new()
        }
        Some(_) => {
            unread.push("incrementalQuery is not a string".to_string());
            String::new()
        }
    };
    let mut operations = |key: &str| -> Vec<String> {
        match map.get(key) {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) if items.iter().all(Value::is_string) => items
                .iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
                .collect(),
            Some(_) => {
                unread.push(format!("{key} is not a list of statements"));
                Vec::new()
            }
        }
    };
    let pre_operations = operations("incrementalPreOps");
    let post_operations = operations("incrementalPostOps");
    let merge_key = match map.get("uniqueKey") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) if items.iter().all(Value::is_string) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        Some(_) => {
            unread.push("uniqueKey is not a list of column names".to_string());
            Vec::new()
        }
    };
    let bigquery = map.get("bigquery").and_then(Value::as_object);
    let filter_value = bigquery
        .and_then(|b| b.get("updatePartitionFilter"))
        .or_else(|| map.get("updatePartitionFilter"));
    let update_partition_filter = match filter_value {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.trim().is_empty() => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            unread.push("updatePartitionFilter is not a string".to_string());
            None
        }
    };
    let get = |key: &str| {
        map.get(key)
            .or_else(|| bigquery.and_then(|b| b.get(key)))
            .map(Value::as_str)
    };
    strategy_unread(get, !merge_key.is_empty(), &mut unread);
    IncrementalExecution {
        query,
        pre_operations,
        post_operations,
        merge_key,
        update_partition_filter,
        unread,
    }
}

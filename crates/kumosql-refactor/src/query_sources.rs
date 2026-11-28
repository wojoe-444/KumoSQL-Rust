//! Registry of query sources that feed the graph.
//!
//! A source reports the assets it knows about: table references or repository file paths. It is
//! enabled only when every reported asset reconciles with a graph identity; otherwise it stays
//! `not_enabled` and the unmatched count is kept, so the gap is visible instead of ignored. Nothing
//! here performs network access.

use std::collections::BTreeSet;

use kumosql_pipeline::graph::reference_label;
use kumosql_pipeline::Pipeline;
use serde_json::{json, Value};

pub const STATE_ENABLED: &str = "connected";
pub const STATE_NOT_ENABLED: &str = "not_enabled";
pub const STATE_ERROR: &str = "error";
const SAMPLE_LIMIT: usize = 10;

/// One reported asset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Asset {
    /// A table reference (`p.d.t`).
    Table(String),
    /// A repository file path that must be a model's path.
    File(String),
}

/// What a source must provide to be registered.
pub trait QuerySource {
    fn name(&self) -> &str;
    fn kind(&self) -> &str;
    fn assets(&self) -> Result<Vec<Asset>, String>;
}

/// The evaluation of one source.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceStatus {
    pub name: String,
    pub kind: String,
    pub state: String,
    pub assets_total: usize,
    pub assets_matched: usize,
    pub unmatched: Vec<String>,
    pub reason: String,
}

impl SourceStatus {
    pub fn assets_unmatched(&self) -> usize {
        self.assets_total - self.assets_matched
    }

    /// Fraction of reported assets that map to a graph identity.
    pub fn matched(&self) -> Option<f64> {
        (self.assets_total > 0).then(|| self.assets_matched as f64 / self.assets_total as f64)
    }

    pub fn enabled(&self) -> bool {
        self.state == STATE_ENABLED
    }

    pub fn to_json(&self) -> Value {
        let mut out = json!({
            "name": self.name, "kind": self.kind, "state": self.state, "matched": self.matched(),
            "assets_total": self.assets_total, "assets_matched": self.assets_matched,
            "assets_unmatched": self.assets_unmatched(),
        });
        if !self.unmatched.is_empty() {
            out["unmatched_samples"] = json!(self.unmatched);
        }
        if !self.reason.is_empty() {
            out["reason"] = json!(self.reason);
        }
        out
    }
}

/// Observed-read records: destinations and referenced tables are the assets.
#[derive(Debug, Clone)]
pub struct ObservedReadsSource {
    pub name: String,
    records: Vec<Value>,
}

impl ObservedReadsSource {
    pub fn new(records: Vec<Value>, name: &str) -> Self {
        ObservedReadsSource {
            name: name.into(),
            records,
        }
    }
}

impl QuerySource for ObservedReadsSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn kind(&self) -> &str {
        "observed reads"
    }

    fn assets(&self) -> Result<Vec<Asset>, String> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for record in &self.records {
            let read =
                kumosql_pipeline::ObservedRead::from_json(record).map_err(|e| e.to_string())?;
            for label in read.destination.iter().chain(read.referenced_tables.iter()) {
                if !label.is_empty() && seen.insert(label.clone()) {
                    out.push(Asset::Table(label.clone()));
                }
            }
        }
        Ok(out)
    }
}

/// A repository file listing: each path must be a loaded model's path.
#[derive(Debug, Clone)]
pub struct RepoFilesSource {
    pub name: String,
    files: Vec<String>,
}

impl RepoFilesSource {
    pub fn new(files: Vec<String>, name: &str) -> Self {
        RepoFilesSource {
            name: name.into(),
            files,
        }
    }

    /// From a connection result `{"files": [...], "repository": name}`.
    pub fn from_connection(connection: &Value) -> Result<Self, String> {
        let files = connection
            .get("files")
            .and_then(Value::as_array)
            .ok_or("connection result has no file list")?;
        Ok(RepoFilesSource::new(
            files.iter().map(crate::util::py_str).collect(),
            connection
                .get("repository")
                .and_then(Value::as_str)
                .unwrap_or("GitHub repository"),
        ))
    }
}

impl QuerySource for RepoFilesSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn kind(&self) -> &str {
        "repository files"
    }

    fn assets(&self) -> Result<Vec<Asset>, String> {
        Ok(crate::util::dedup_keep_order(self.files.iter().cloned())
            .into_iter()
            .map(Asset::File)
            .collect())
    }
}

/// Named sources, evaluated against a pipeline's identities.
#[derive(Default)]
pub struct SourceRegistry {
    sources: Vec<Box<dyn QuerySource>>,
}

impl SourceRegistry {
    pub fn new() -> Self {
        SourceRegistry::default()
    }

    pub fn register(&mut self, source: Box<dyn QuerySource>) -> Result<(), String> {
        if source.name().is_empty() || source.kind().is_empty() {
            return Err("a source needs a name and a kind".into());
        }
        if self.sources.iter().any(|s| s.name() == source.name()) {
            return Err(format!("source already registered: {}", source.name()));
        }
        self.sources.push(source);
        Ok(())
    }

    pub fn names(&self) -> Vec<String> {
        self.sources.iter().map(|s| s.name().to_string()).collect()
    }

    pub fn evaluate(&self, pipeline: &Pipeline) -> Vec<SourceStatus> {
        self.sources
            .iter()
            .map(|s| evaluate_one(s.as_ref(), pipeline))
            .collect()
    }

    pub fn to_json(&self, pipeline: &Pipeline) -> Vec<Value> {
        self.evaluate(pipeline)
            .iter()
            .map(SourceStatus::to_json)
            .collect()
    }
}

fn evaluate_one(source: &dyn QuerySource, pipeline: &Pipeline) -> SourceStatus {
    let assets = match source.assets() {
        Ok(a) => a,
        Err(e) => {
            return SourceStatus {
                name: source.name().into(),
                kind: source.kind().into(),
                state: STATE_ERROR.into(),
                assets_total: 0,
                assets_matched: 0,
                unmatched: Vec::new(),
                reason: format!("source failed: {e}"),
            }
        }
    };
    let mut matched = 0;
    let mut unmatched = Vec::new();
    for asset in &assets {
        let (ok, label) = match asset {
            Asset::Table(reference) => (pipeline.resolve(reference).is_some(), reference.clone()),
            Asset::File(path) => (
                pipeline
                    .models
                    .values()
                    .any(|m| m.path.as_deref() == Some(path.replace('\\', "/").as_str())),
                path.clone(),
            ),
        };
        if ok {
            matched += 1;
        } else {
            unmatched.push(label);
        }
    }
    let total = assets.len();
    let (state, reason) = if total == 0 {
        (STATE_NOT_ENABLED, "source reported no assets".to_string())
    } else if !unmatched.is_empty() {
        (
            STATE_NOT_ENABLED,
            format!(
                "{} of {total} assets do not map to a graph identity",
                unmatched.len()
            ),
        )
    } else {
        (STATE_ENABLED, String::new())
    };
    unmatched.truncate(SAMPLE_LIMIT);
    SourceStatus {
        name: source.name().into(),
        kind: source.kind().into(),
        state: state.into(),
        assets_total: total,
        assets_matched: matched,
        unmatched,
        reason,
    }
}

/// The label of a reference value (string or `{projectId, datasetId, tableId}`).
pub fn label_of(reference: &Value) -> Option<String> {
    reference_label(reference)
}

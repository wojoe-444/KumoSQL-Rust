//! The Reduce page: validate a request, run [`crate::project_reduction::reduce_files`] in the
//! background, and report its status. The project's files are held in memory; nothing is ever
//! written into the user's project.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use kumosql_pipeline::Pipeline;
use serde_json::{json, Value};

use crate::project_reduction::{reduce_files, ReduceOptions, ReductionError};

pub const TABLE_TYPES: &[&str] = &["view", "table"];
pub const DEFAULT_SECONDS: f64 = 120.0;
pub const MAX_SECONDS: f64 = 600.0;

/// `GET /api/reduce`: the actions of a loaded project and the choices the page offers.
pub fn reduction_payload(pipeline: Option<&Pipeline>, label: &str, files_available: bool) -> Value {
    let base = json!({"table_types": TABLE_TYPES, "max_seconds": DEFAULT_SECONDS});
    let Some(pipeline) = pipeline else {
        let mut out = base;
        out["loaded"] = json!(false);
        out["actions"] = json!([]);
        return out;
    };
    let mut actions: Vec<Value> = pipeline
        .models
        .iter()
        .map(|(key, m)| {
            json!({"key": key, "name": m.target.name, "schema": m.target.schema, "kind": m.kind.as_str(),
                   "path": m.path.clone().unwrap_or_default(), "tags": m.tags, "disabled": m.disabled})
        })
        .collect();
    actions.sort_by(|a, b| {
        (a["schema"].as_str(), a["name"].as_str(), a["key"].as_str()).cmp(&(
            b["schema"].as_str(),
            b["name"].as_str(),
            b["key"].as_str(),
        ))
    });
    let mut out = base;
    out["loaded"] = json!(true);
    out["label"] = json!(label);
    out["files_available"] = json!(files_available);
    out["actions"] = json!(actions);
    out
}

/// A validated run request.
#[derive(Debug, Clone, PartialEq)]
pub struct RunRequest {
    pub keep: Vec<String>,
    pub drop_only: bool,
    pub keep_assertions: bool,
    pub strict: bool,
    pub table_type: String,
    pub max_seconds: f64,
}

fn flag(body: &serde_json::Map<String, Value>, name: &str) -> Result<bool, ReductionError> {
    match body.get(name) {
        None => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(ReductionError(format!("{name} must be true or false"))),
    }
}

/// Validate `{keep, drop_only?, keep_assertions?, strict?, table_type?, max_seconds?}`.
pub fn parse_request(body: &Value, known: &BTreeSet<String>) -> Result<RunRequest, ReductionError> {
    let Some(map) = body.as_object() else {
        return Err(ReductionError("request must be a JSON object".into()));
    };
    let keep: Vec<String> = match map.get("keep") {
        Some(Value::Array(items)) if !items.is_empty() && items.iter().all(Value::is_string) => {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        }
        _ => return Err(ReductionError("choose at least one output to keep".into())),
    };
    if let Some(unknown) = keep.iter().find(|k| !known.contains(*k)) {
        return Err(ReductionError(format!(
            "not an action of the loaded project: {unknown}"
        )));
    }
    let table_type = match map.get("table_type") {
        None => "view".to_string(),
        Some(Value::String(t)) if TABLE_TYPES.contains(&t.as_str()) => t.clone(),
        Some(_) => return Err(ReductionError("table_type must be view or table".into())),
    };
    let max_seconds = match map.get("max_seconds") {
        None => DEFAULT_SECONDS,
        Some(Value::Number(n)) => match n.as_f64() {
            Some(s) if (1.0..=MAX_SECONDS).contains(&s) => s,
            _ => {
                return Err(ReductionError(format!(
                    "max_seconds must be a number from 1 to {}",
                    MAX_SECONDS as u64
                )))
            }
        },
        Some(_) => {
            return Err(ReductionError(format!(
                "max_seconds must be a number from 1 to {}",
                MAX_SECONDS as u64
            )))
        }
    };
    Ok(RunRequest {
        keep: crate::util::dedup_keep_order(keep),
        drop_only: flag(map, "drop_only")?,
        keep_assertions: flag(map, "keep_assertions")?,
        strict: flag(map, "strict")?,
        table_type,
        max_seconds,
    })
}

#[derive(Debug, Clone)]
struct JobState {
    state: String,
    started: Option<Instant>,
    line: String,
    keep: Vec<String>,
    result: Option<Value>,
    error: Option<String>,
}

/// One background reduction at a time.
pub struct ReductionJob {
    state: Arc<Mutex<JobState>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Default for ReductionJob {
    fn default() -> Self {
        ReductionJob {
            state: Arc::new(Mutex::new(JobState {
                state: "idle".into(),
                started: None,
                line: String::new(),
                keep: Vec::new(),
                result: None,
                error: None,
            })),
            thread: Mutex::new(None),
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl ReductionJob {
    pub fn new() -> Self {
        ReductionJob::default()
    }

    /// `GET /api/reduce/status`: idle, running (with the latest progress line), done or error.
    pub fn status(&self) -> Value {
        let s = lock(&self.state).clone();
        let mut out = json!({"state": s.state, "line": s.line, "keep": s.keep});
        if s.state == "running" {
            out["elapsed"] = json!(s
                .started
                .map(|t| crate::util::round_to(t.elapsed().as_secs_f64(), 1)));
        }
        if let Some(result) = s.result {
            out["result"] = result;
        }
        if let Some(error) = s.error {
            out["error"] = json!(error);
        }
        out
    }

    /// Start reducing `files` in the background; refused while another run is going.
    pub fn start(
        &self,
        files: BTreeMap<String, String>,
        request: RunRequest,
    ) -> Result<Value, ReductionError> {
        {
            let mut s = lock(&self.state);
            if s.state == "running" {
                return Err(ReductionError("a reduction is already running".into()));
            }
            *s = JobState {
                state: "running".into(),
                started: Some(Instant::now()),
                line: String::new(),
                keep: request.keep.clone(),
                result: None,
                error: None,
            };
        }
        let state = Arc::clone(&self.state);
        let progress_state = Arc::clone(&self.state);
        let handle = std::thread::spawn(move || {
            let options = ReduceOptions {
                keep_assertions: request.keep_assertions,
                strict: request.strict,
                rewrite: !request.drop_only,
                new_table_type: request.table_type.clone(),
                max_seconds: request.max_seconds,
                progress: Some(Arc::new(move |line: &str| {
                    lock(&progress_state).line = line.to_string()
                })),
                ..ReduceOptions::default()
            };
            let outcome = reduce_files(files, &request.keep, &options);
            let mut s = lock(&state);
            match outcome {
                Ok(result) => {
                    s.state = "done".into();
                    s.result = Some(result.to_json());
                }
                Err(error) => {
                    s.state = "error".into();
                    s.error = Some(error.to_string());
                }
            }
        });
        *lock(&self.thread) = Some(handle);
        Ok(self.status())
    }

    /// Block until the latest run finishes (tests and scripts); returns the final status.
    pub fn wait(&self) -> Value {
        if let Some(handle) = lock(&self.thread).take() {
            let _ = handle.join();
        }
        self.status()
    }
}

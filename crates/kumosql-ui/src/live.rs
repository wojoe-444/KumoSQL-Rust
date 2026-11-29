//! The project loaded into the server, its job history, and the payloads the query graph,
//! impact and overlap views read.
//!
//! **Two-stage loading.** A project becomes current as soon as its models are parsed
//! ([`set_project`]); the graph is served from that. The slow searches for repeated work and
//! shared logic (used by Cost and Change reports) run on a background thread, and those pages
//! answer `pending` with progress until it finishes ([`pending_payload`], `GET /api/status`).
//! Finished results are saved by content in `analysis-cache/`, the parsed project in
//! `parse-cache/` and the analysis behind the unscoped graph in `graph-cache/`, so the same commit
//! after a restart is shown at once while it is analysed again in the background.
//!
//! With nothing loaded every view answers an empty state that says what to load; there is no
//! sample data. Every graph payload carries the completeness block, so a partial graph is never
//! presented as complete.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use kumosql_analysis::overlap::OverlapChecker;
use kumosql_analysis::repeated_work::{repeated_work_report, RepeatOptions};
use kumosql_analysis::shared_logic::{propose_shared_logic, SharedLogicOptions};
use kumosql_pipeline::{
    assess_change_with, ChangeKind, ImpactOptions, LoadOptions, ObservedRead, Pipeline,
    ReportOptions,
};
use kumosql_refactor::scopes::{self, RecordContext, Scope, ScopeLookup, ScopePlan};
use kumosql_refactor::{catalogs, data_sources, tags, Workspace};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::app::App;

/// Most job-history records one upload may hold.
pub const MAX_JOB_RECORDS: usize = 200_000;
/// What the views say when they need a project.
pub const NOT_LOADED: &str = "load a project first";
/// Bumped when a saved cache file can no longer be read the same way.
pub const CACHE_VERSION: &str = "1";
const CACHE_KEEP: usize = 12;
const SNAPSHOT_KEEP: usize = 3;
const PENDING_WAIT: Duration = Duration::from_millis(500);

/// The git branch a project came from (what a change report compares against).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remote {
    pub url: String,
    pub branch: Option<String>,
    /// The branch git actually checked out.
    pub actual: Option<String>,
}

/// The loaded project.
#[derive(Clone)]
pub struct Loaded {
    /// Changes whenever another project becomes current.
    pub id: u64,
    pub pipeline: Arc<Pipeline>,
    pub label: String,
    pub remote: Option<Remote>,
    /// The project's text by relative path (what shared-model and reduction patches edit).
    pub files: Arc<BTreeMap<String, String>>,
    /// The content key of the files: the same files always give the same key.
    pub key: String,
    /// A digest of what was loaded beside the files (scheduled-job SQL, view definitions read
    /// from BigQuery), empty when nothing was: see [`Loaded::cache_key`].
    pub extras: String,
    /// The latest change comparison made for this project.
    pub report: Option<Value>,
}

impl Loaded {
    /// The key saved analyses of this project are kept under: the content key, and the digest
    /// of what was loaded beside the files when anything was, so the same files loaded with
    /// other job SQL or view definitions are analysed apart.
    pub fn cache_key(&self) -> String {
        if self.extras.is_empty() {
            self.key.clone()
        } else {
            format!("{}+{}", self.key, self.extras)
        }
    }
}

/// The digest of the models, gaps and notes that job SQL ([`kumosql_pipeline::job_sql`]) and
/// view definitions ([`kumosql_pipeline::view_definitions`]) added; empty when they added none.
/// When a view definition was fetched is left out, so the same definitions give the same key.
fn extras_digest(pipeline: &Pipeline) -> String {
    let models: Vec<Value> = pipeline
        .models
        .iter()
        .filter(|(_, m)| m.job_id.is_some() || !m.fetched_from.is_empty())
        .map(|(key, m)| json!([key, m.job_id, m.job_step, m.fetched_from, m.sql]))
        .collect();
    let notes: Vec<Value> = pipeline
        .diagnostics
        .iter()
        .filter(|d| d.code.starts_with("job_") || d.code.starts_with("view_"))
        .map(|d| json!([d.model, d.code, d.message]))
        .collect();
    if models.is_empty() && notes.is_empty() {
        return String::new();
    }
    let text = json!({"models": models, "notes": notes}).to_string();
    hex::encode(Sha256::digest(text.as_bytes()))[..16].to_string()
}

#[derive(Default)]
struct Jobs {
    records: Arc<Vec<Value>>,
    label: String,
    restored_from: Option<PathBuf>,
}

struct Analysis {
    id: u64,
    state: String,
    stage: String,
    started: Instant,
    finished: Option<Instant>,
    error: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct Results {
    repeated_work: Option<Value>,
    shared_logic: Option<Value>,
}

/// The loaded project, its job history, what is running, and the finished analyses.
#[derive(Default)]
pub struct Live {
    loaded: Mutex<Option<Loaded>>,
    jobs: Mutex<Jobs>,
    busy: Mutex<BTreeMap<u64, (String, Instant)>>,
    ids: AtomicU64,
    analysis: Mutex<Option<Analysis>>,
    finished: Condvar,
    results: Mutex<BTreeMap<String, Results>>,
    graph: Mutex<Option<(u64, Arc<Value>)>>,
    graph_state: Mutex<BTreeMap<u64, &'static str>>,
    timings: Mutex<VecDeque<Value>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Marks a task as running while it is alive; the sidebar shows it (`GET /api/status`).
pub struct Busy<'a> {
    live: &'a Live,
    id: u64,
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        lock(&self.live.busy).remove(&self.id);
    }
}

impl Live {
    fn next_id(&self) -> u64 {
        self.ids.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Show `label` as running until the returned guard is dropped.
    pub fn busy(&self, label: &str) -> Busy<'_> {
        let id = self.next_id();
        lock(&self.busy).insert(id, (label.to_string(), Instant::now()));
        Busy { live: self, id }
    }

    fn record_timing(&self, stage: &str, seconds: f64, detail: Value) {
        let mut timings = lock(&self.timings);
        timings.push_back(json!({"stage": stage, "seconds": round1(seconds), "detail": detail}));
        while timings.len() > 50 {
            timings.pop_front();
        }
    }

    /// Whether a project is loaded.
    pub fn is_loaded(&self) -> bool {
        lock(&self.loaded).is_some()
    }
}

fn round1(value: f64) -> f64 {
    kumosql_refactor::util::round_to(value, 1)
}

/// Run `work` as a named stage: one timing line in the log and `GET /api/status`.
pub fn stage<T>(app: &App, name: &str, detail: Value, work: impl FnOnce() -> T) -> T {
    let started = Instant::now();
    let out = work();
    let seconds = started.elapsed().as_secs_f64();
    app.live.record_timing(name, seconds, detail.clone());
    let detail = match detail.as_object() {
        Some(map) if !map.is_empty() => format!(
            " ({})",
            map.iter()
                .map(|(k, v)| format!("{k} {}", kumosql_refactor::util::py_str(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        _ => String::new(),
    };
    app.console.say(&format!("{name}: {seconds:.2}s{detail}"));
    out
}

// ------------------------------------------------------------------------ cache files

fn cache_tag(app: &App, kind: &str, key: &str) -> String {
    let limits = crate::settings::lineage_limits(app);
    let fetch = kumosql_bq::schema_fetch::cache_tag(&kumosql_bq::ProcessEnv, app.state());
    let digest = Sha256::digest(
        format!(
            "{CACHE_VERSION}|{}|{}|{}|{fetch}|{kind}|{key}",
            kumosql_core::VERSION,
            limits.per_model_secs,
            limits.total_secs
        )
        .as_bytes(),
    );
    hex::encode(digest)[..32].to_string()
}

fn cache_file(app: &App, folder: &str, key: &str) -> PathBuf {
    app.data_dir()
        .join(folder)
        .join(format!("{}.json", cache_tag(app, folder, key)))
}

/// Write JSON through a private temporary file and a rename; failures are ignored (a cache is
/// an optimisation and never fails a request).
pub(crate) fn write_json(path: &Path, value: &Value) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    std::io::Write::write_all(&mut temp, &serde_json::to_vec(value)?)?;
    temp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn prune(folder: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    for (_, path) in files.into_iter().skip(keep) {
        let _ = std::fs::remove_file(path);
    }
}

fn saved_results(app: &App, key: &str) -> Results {
    if let Some(found) = lock(&app.live.results).get(key) {
        return found.clone();
    }
    let stored = read_json(&cache_file(app, "analysis-cache", key)).unwrap_or(Value::Null);
    let results = Results {
        repeated_work: stored.get("repeated_work").cloned(),
        shared_logic: stored.get("shared_logic").cloned(),
    };
    if results.repeated_work.is_some() || results.shared_logic.is_some() {
        lock(&app.live.results).insert(key.to_string(), results.clone());
    }
    results
}

fn remember_results(app: &App, key: &str, change: impl FnOnce(&mut Results)) {
    let snapshot = {
        let mut all = lock(&app.live.results);
        let entry = all.entry(key.to_string()).or_default();
        change(entry);
        entry.clone()
    };
    let path = cache_file(app, "analysis-cache", key);
    let mut stored = Map::new();
    if let Some(v) = snapshot.repeated_work {
        stored.insert("repeated_work".into(), v);
    }
    if let Some(v) = snapshot.shared_logic {
        stored.insert("shared_logic".into(), v);
    }
    if write_json(&path, &Value::Object(stored)).is_ok() {
        if let Some(folder) = path.parent() {
            prune(folder, CACHE_KEEP);
        }
    }
}

// ------------------------------------------------------------------------ loading

/// Make `pipeline` the project the views show, and start its background analysis.
pub fn set_project(
    app: &Arc<App>,
    pipeline: Pipeline,
    label: &str,
    remote: Option<Remote>,
    files: BTreeMap<String, String>,
) -> Loaded {
    let key = kumosql_pipeline::git_repo::content_key(&files);
    let extras = extras_digest(&pipeline);
    let loaded = Loaded {
        id: app.live.next_id(),
        pipeline: Arc::new(pipeline),
        label: label.chars().take(200).collect(),
        remote,
        files: Arc::new(files),
        key,
        extras,
        report: None,
    };
    *lock(&app.live.loaded) = Some(loaded.clone());
    *lock(&app.live.graph) = None;
    save_snapshot(app, &loaded);
    start_background_analysis(app, &loaded);
    loaded
}

/// The loaded project, or `None`.
pub fn loaded(app: &App) -> Option<Loaded> {
    restore_jobs(app);
    lock(&app.live.loaded).clone()
}

/// The loaded project's job history (possibly empty).
pub fn job_records(app: &App) -> Arc<Vec<Value>> {
    restore_jobs(app);
    lock(&app.live.jobs).records.clone()
}

fn jobs_label(app: &App) -> String {
    lock(&app.live.jobs).label.clone()
}

/// Load options with the lineage limits in force.
pub fn load_options(app: &App) -> LoadOptions {
    LoadOptions {
        limits: Some(crate::settings::lineage_limits(app)),
        ..LoadOptions::default()
    }
}

/// Load `{relative path: text}` (an upload) and make it current.
pub fn load_files(app: &Arc<App>, files: &Value, label: Option<&str>) -> Result<Loaded, String> {
    let Some(map) = files.as_object().filter(|m| !m.is_empty()) else {
        return Err("files must be a non-empty object of path to text".into());
    };
    let mut texts = BTreeMap::new();
    for (path, text) in map {
        let Some(text) = text.as_str() else {
            return Err("file contents must be text".into());
        };
        texts.insert(path.clone(), text.to_string());
    }
    let label = label
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .unwrap_or("uploaded project")
        .to_string();
    let options = load_options(app);
    let mut pipeline = {
        let _busy = app.live.busy("Parsing project");
        stage(app, "parse project", json!({"files": texts.len()}), || {
            kumosql_pipeline::loader::load_from_files_with(&texts, &options)
        })
        .map_err(|e| e.to_string())?
    };
    remember_view_types(app, &mut pipeline);
    Ok(set_project(app, pipeline, &label, None, texts))
}

/// Load a Dataform or SQL folder (read only) and make it current: [`load_folder_with`] and no
/// job SQL.
pub fn load_folder(app: &Arc<App>, root: &Path) -> Result<Loaded, String> {
    load_folder_with(app, root, &[])
}

/// Load a Dataform or SQL folder (read only) and make it current, as `kumosql ui --project`
/// does: the scheduled-job SQL in `job_sql` (job folders or job-history exports) is loaded beside
/// it and joined by the tables the jobs write ([`kumosql_pipeline::job_sql::load_into`]), and the
/// views it reads are handled as [`with_views`] says. Nothing is written into any of the folders.
pub fn load_folder_with(
    app: &Arc<App>,
    root: &Path,
    job_sql: &[PathBuf],
) -> Result<Loaded, String> {
    if !root.is_dir() {
        return Err(format!("no such folder: {}", root.display()));
    }
    let options = load_options(app);
    let mut pipeline = {
        let _busy = app.live.busy("Parsing project");
        stage(app, "parse project", json!({}), || {
            kumosql_pipeline::loader::load_sqlx_project_with(root, &options)
        })
        .map_err(|e| e.to_string())?
    };
    if !job_sql.is_empty() {
        let _busy = app.live.busy("Loading job SQL");
        pipeline = stage(
            app,
            "load job SQL",
            json!({"inputs": job_sql.len()}),
            || kumosql_pipeline::job_sql::load_into(&pipeline, job_sql),
        )
        .map_err(|e| format!("could not load --job-sql: {e}"))?;
    }
    let pipeline = with_views(app, pipeline);
    let files = kumosql_refactor::shared_models::read_project_files(root);
    let label = root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| root.display().to_string());
    Ok(set_project(app, pipeline, &label, None, files))
}

/// What a git load reports.
#[derive(Debug, Clone)]
pub struct GitLoad {
    pub label: String,
    pub files: usize,
    pub content_key: String,
    pub actual_branch: Option<String>,
    pub note: Option<String>,
}

impl GitLoad {
    pub fn to_json(&self) -> Value {
        let mut out = json!({"loaded": true, "label": self.label, "files": self.files,
                             "content_key": self.content_key, "actual_branch": self.actual_branch});
        if let Some(note) = &self.note {
            out["note"] = json!(note);
        }
        out
    }
}

/// Load a Dataform repository through the local git CLI and make it current. Runs git only
/// because a request (or the command line) asked for this repository.
pub fn load_git(
    app: &Arc<App>,
    url: &str,
    branch: Option<&str>,
    refresh: bool,
) -> Result<GitLoad, String> {
    app.console.say(&format!(
        "repo load: {} branch {} ({})",
        app.redactor.reference("repo", url),
        match branch.filter(|b| !b.trim().is_empty()) {
            Some(b) => app.redactor.reference("branch", b),
            None => "default".to_string(),
        },
        if refresh {
            "fetch latest"
        } else {
            "use cached copy"
        }
    ));
    let fetched = {
        let _busy = app.live.busy("Loading repository with git");
        stage(app, "git fetch", json!({"refresh": refresh}), || {
            kumosql_pipeline::git_repo::fetch_project_with(&app.git, url, branch, refresh)
        })
        .map_err(|e| crate::redact::sanitize_credentials(&e.to_string()))?
    };
    app.console.say(&format!(
        "repo load: read {} SQL files from {} at {}",
        fetched.files.len(),
        app.redactor.reference("branch", &fetched.branch),
        fetched.commit
    ));
    let options = load_options(app);
    let mut pipeline = {
        let _busy = app.live.busy("Parsing project");
        stage(
            app,
            "parse project",
            json!({"files": fetched.files.len()}),
            || kumosql_pipeline::git_repo::pipeline_from_fetched(&fetched, &options),
        )
    };
    remember_view_types(app, &mut pipeline);
    let files: BTreeMap<String, String> = fetched
        .files
        .iter()
        .map(|(path, bytes)| (path.clone(), String::from_utf8_lossy(bytes).into_owned()))
        .collect();
    let label = format!(
        "{} ({} @ {})",
        fetched.repository, fetched.branch, fetched.commit
    );
    let remote = Remote {
        url: url.to_string(),
        branch: branch.map(str::to_string),
        actual: Some(fetched.branch.clone()).filter(|b| !b.is_empty()),
    };
    let count = files.len();
    let loaded = set_project(app, pipeline, &label, Some(remote), files);
    Ok(GitLoad {
        label,
        files: count,
        content_key: loaded.key,
        actual_branch: Some(fetched.branch).filter(|b| !b.is_empty()),
        note: fetched.note,
    })
}

// ------------------------------------------------------------------------ views the project reads

/// A transport that never reaches the network: the saved BigQuery catalog is read through it.
struct SavedOnly;

impl kumosql_bq::BqTransport for SavedOnly {
    fn post_json(
        &self,
        _url: &str,
        _headers: &[(String, String)],
        _body: &Value,
    ) -> Result<kumosql_bq::HttpResponse, kumosql_bq::TransportError> {
        Err(kumosql_bq::TransportError::Connect(
            "only the saved catalog is read".into(),
        ))
    }

    fn get_json(
        &self,
        url: &str,
        headers: &[(String, String)],
    ) -> Result<kumosql_bq::HttpResponse, kumosql_bq::TransportError> {
        self.post_json(url, headers, &Value::Null)
    }
}

/// The saved BigQuery catalog: the configured one when BigQuery access is on, otherwise the same
/// file in the data folder read with no transport at all.
fn saved_catalog(app: &App) -> kumosql_bq::Catalog {
    if let Some(catalog) = app.catalog() {
        return catalog.clone();
    }
    kumosql_bq::Catalog::new(
        Arc::new(SavedOnly),
        Arc::new(String::new()),
        app.state().clone(),
        kumosql_bq::CatalogOptions::default()
            .with_cache_path(app.data_dir().join(kumosql_bq::catalog::CACHE_FILE_NAME)),
    )
}

/// Copy the table types the saved BigQuery catalog knows (table entries and dataset listings)
/// into `pipeline.table_types`, so a trace that reaches a view with no definition stops there as
/// `opaque_view` instead of calling the view's columns sources. Calls nothing.
fn remember_view_types(app: &App, pipeline: &mut Pipeline) {
    kumosql_pipeline::view_definitions::remember_catalog_types(pipeline, &saved_catalog(app));
}

/// What `view_fetch_skipped` says when the schema lookup is on but nothing can be asked.
pub const VIEW_FETCH_SKIPPED: &str =
    "view definitions were not read: no BigQuery credentials were found, so views stay opaque";

/// The views a project reads, as `ui --project` handles them (`kumosql.view_definitions.attach`):
/// their types from the saved catalog, always and calling nothing; their definitions only when
/// the schema lookup is on (`KUMOSQL_SCHEMA_FETCH=1` or the Settings checkbox) and BigQuery
/// access with credentials is configured, through the free `tables.get` (never the billed
/// `INFORMATION_SCHEMA.VIEWS`). A view read becomes a model of kind `view` with `fetched_from`
/// and `fetched_at`; a view BigQuery will not describe is a `view_definition_unreadable` gap. With
/// the lookup on and no credentials, a `view_fetch_skipped` note says the views stay opaque.
pub fn with_views(app: &App, mut pipeline: Pipeline) -> Pipeline {
    remember_view_types(app, &mut pipeline);
    if !kumosql_bq::schema_fetch::enabled(&kumosql_bq::ProcessEnv, app.state()) {
        return pipeline;
    }
    let Some(catalog) = app.catalog().filter(|c| c.tokens().token().is_ok()) else {
        pipeline
            .diagnostics
            .push(kumosql_pipeline::PipelineDiagnostic::new(
                "",
                "view_fetch_skipped",
                VIEW_FETCH_SKIPPED,
            ));
        pipeline.invalidate();
        return pipeline;
    };
    let _busy = app.live.busy("Reading view definitions");
    stage(app, "read view definitions", json!({}), || {
        kumosql_pipeline::view_definitions::attach(
            &pipeline,
            catalog,
            kumosql_pipeline::view_definitions::AttachOptions {
                fetch: true,
                billed: false,
            },
        )
    })
}

/// Drop the loaded project and its job history.
pub fn clear_project(app: &App) {
    *lock(&app.live.loaded) = None;
    *lock(&app.live.graph) = None;
    clear_job_history(app);
}

/// Drop the loaded project and every saved analysis (job history stays).
pub fn forget_project(app: &App) {
    *lock(&app.live.loaded) = None;
    *lock(&app.live.graph) = None;
    lock(&app.live.results).clear();
    for folder in ["analysis-cache", "parse-cache", "graph-cache"] {
        let _ = std::fs::remove_dir_all(app.data_dir().join(folder));
    }
}

/// Keep the latest change comparison with the project it was made for.
pub fn set_report(app: &App, id: u64, report: Value) {
    if let Some(current) = lock(&app.live.loaded).as_mut() {
        if current.id == id {
            current.report = Some(report);
        }
    }
}

// ------------------------------------------------------------------------ parse snapshots

fn save_snapshot(app: &App, loaded: &Loaded) {
    let path = cache_file(app, "parse-cache", &loaded.cache_key());
    let Ok(pipeline) = serde_json::to_value(&*loaded.pipeline) else {
        return;
    };
    let value = json!({
        "version": CACHE_VERSION, "kumosql": kumosql_core::VERSION, "content_key": loaded.key,
        "pipeline": pipeline, "files": *loaded.files,
    });
    if write_json(&path, &value).is_ok() {
        if let Some(folder) = path.parent() {
            prune(folder, SNAPSHOT_KEEP);
        }
    }
}

/// Show the project saved for `key` without git or parsing; `false` when nothing usable is saved.
pub fn restore_snapshot(app: &Arc<App>, key: &str, label: &str, remote: Option<Remote>) -> bool {
    if key.is_empty() {
        return false;
    }
    let Some(saved) = read_json(&cache_file(app, "parse-cache", key)) else {
        return false;
    };
    if saved["version"] != CACHE_VERSION
        || saved["kumosql"] != kumosql_core::VERSION
        || saved["content_key"] != key
    {
        return false;
    }
    let Ok(mut pipeline) = serde_json::from_value::<Pipeline>(saved["pipeline"].clone()) else {
        return false;
    };
    let Ok(files) = serde_json::from_value::<BTreeMap<String, String>>(saved["files"].clone())
    else {
        return false;
    };
    if kumosql_pipeline::git_repo::content_key(&files) != key {
        return false;
    }
    pipeline.invalidate();
    set_project(app, pipeline, label, remote, files);
    true
}

// ------------------------------------------------------------------------ job history

/// Records from an exported job history: a JSON array, JSON lines or CSV. Exports name the
/// destination `destination_table`; the graph reads `destination`, so it is filled in. CSV cells
/// holding JSON are decoded.
pub fn parse_job_history(text: &str, filename: &str) -> Result<Vec<Value>, String> {
    let stripped = text.trim_start_matches('\u{feff}').trim();
    if stripped.is_empty() {
        return Err("the job history file is empty".into());
    }
    let csv_file = filename.to_lowercase().ends_with(".csv")
        || !(stripped.starts_with('[') || stripped.starts_with('{'));
    let records: Vec<Value> = if csv_file {
        let mut reader = csv::ReaderBuilder::new()
            .has_headers(true)
            .from_reader(stripped.as_bytes());
        let headers = reader
            .headers()
            .map_err(|e| format!("could not read the job history: {e}"))?
            .clone();
        let mut out = Vec::new();
        for row in reader.records() {
            let row = row.map_err(|e| format!("could not read the job history: {e}"))?;
            out.push(Value::Object(
                headers
                    .iter()
                    .zip(row.iter())
                    .map(|(h, v)| (h.to_string(), json!(v)))
                    .collect(),
            ));
        }
        out
    } else {
        kumosql_refactor::costs::parse_records_text(stripped)
            .map_err(|e| format!("could not read the job history: {e}"))?
    };
    if !records.iter().all(Value::is_object) {
        return Err("job history must be a list of job records".into());
    }
    if records.len() > MAX_JOB_RECORDS {
        return Err(format!("job history is limited to {MAX_JOB_RECORDS} jobs"));
    }
    let mut out = Vec::with_capacity(records.len());
    for mut row in records {
        let map = row.as_object_mut().expect("checked above");
        for key in [
            "referenced_tables",
            "destination_table",
            "destination",
            "labels",
        ] {
            let decoded = map
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| {
                    let t = s.trim_start();
                    t.starts_with('[') || t.starts_with('{')
                })
                .and_then(|s| serde_json::from_str::<Value>(s).ok());
            if let Some(value) = decoded {
                map.insert(key.into(), value);
            }
        }
        let missing = map
            .get("destination")
            .is_none_or(|d| d.is_null() || d.as_str().is_some_and(str::is_empty));
        if missing {
            if let Some(table) = map
                .get("destination_table")
                .filter(|d| !d.is_null())
                .cloned()
            {
                map.insert("destination".into(), table);
            }
        }
        out.push(row);
    }
    if out.is_empty() {
        return Err("the job history file has no jobs".into());
    }
    Ok(out)
}

fn jobs_file(app: &App) -> PathBuf {
    app.data_dir().join("job-history").join("jobs.jsonl")
}

fn restore_jobs(app: &App) {
    let path = jobs_file(app);
    let mut jobs = lock(&app.live.jobs);
    if jobs.restored_from.as_deref() == Some(path.as_path()) {
        return;
    }
    jobs.restored_from = Some(path.clone());
    if !jobs.records.is_empty() || !path.is_file() {
        return;
    }
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    let mut lines = text.lines();
    let label = lines
        .next()
        .and_then(|l| serde_json::from_str::<Value>(l).ok())
        .and_then(|h| h["label"].as_str().map(str::to_string))
        .unwrap_or_default();
    let records: Result<Vec<Value>, _> = lines
        .filter(|l| !l.trim().is_empty())
        .map(serde_json::from_str::<Value>)
        .collect();
    match records {
        Ok(records) => {
            jobs.records = Arc::new(records);
            jobs.label = if label.is_empty() {
                "saved job history".into()
            } else {
                label
            };
        }
        Err(e) => app.console.error(&format!(
            "could not read the saved job history in {}: {e}",
            path.display()
        )),
    }
}

/// Load a job-history export for the loaded project; returns the number of jobs.
pub fn load_job_history(app: &App, text: &Value, filename: &Value) -> Result<usize, String> {
    let text = text.as_str().unwrap_or("");
    let filename = filename.as_str().unwrap_or("");
    let records = parse_job_history(text, filename)?;
    let label: String = if filename.is_empty() {
        "job history".into()
    } else {
        filename.chars().take(120).collect()
    };
    if lock(&app.live.loaded).is_none() {
        return Err("load a project before its job history".into());
    }
    let count = records.len();
    let path = jobs_file(app);
    let mut body = serde_json::to_string(&json!({"label": label})).unwrap_or_default();
    body.push('\n');
    for record in &records {
        body.push_str(&serde_json::to_string(record).unwrap_or_default());
        body.push('\n');
    }
    let saved = path
        .parent()
        .map(std::fs::create_dir_all)
        .unwrap_or(Ok(()))
        .and_then(|_| {
            let mut temp =
                tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
            std::io::Write::write_all(&mut temp, body.as_bytes())?;
            temp.persist(&path).map(|_| ()).map_err(|e| e.error)
        });
    if let Err(e) = saved {
        app.console.error(&format!(
            "could not save the job history to {}; it is kept until KumoSQL stops: {e}",
            path.display()
        ));
    }
    {
        let mut jobs = lock(&app.live.jobs);
        jobs.records = Arc::new(records);
        jobs.label = label;
        jobs.restored_from = Some(path);
    }
    if let Some(current) = lock(&app.live.loaded).as_mut() {
        current.report = None;
    }
    *lock(&app.live.graph) = None;
    Ok(count)
}

/// Drop the job history and its saved copy.
pub fn clear_job_history(app: &App) {
    let path = jobs_file(app);
    let mut jobs = lock(&app.live.jobs);
    jobs.records = Arc::new(Vec::new());
    jobs.label.clear();
    if path.exists() {
        if let Err(e) = std::fs::remove_file(&path) {
            app.console.error(&format!(
                "could not delete the saved job history {}: {e}",
                path.display()
            ));
        }
    }
    jobs.restored_from = Some(path);
    drop(jobs);
    *lock(&app.live.graph) = None;
}

/// Job-history records as observed reads for the graph.
pub fn observed_reads(records: &[Value]) -> Vec<ObservedRead> {
    records
        .iter()
        .filter_map(|r| ObservedRead::from_json(r).ok())
        .collect()
}

// ------------------------------------------------------------------------ status blocks

/// The `source` block every view carries: what is loaded and from where.
pub fn source_info(app: &App) -> Value {
    let Some(current) = loaded(app) else {
        return json!({"kind": "none", "label": "", "jobs": null});
    };
    let count = job_records(app).len();
    let jobs = if count > 0 {
        json!({"label": jobs_label(app), "count": count})
    } else {
        Value::Null
    };
    json!({"kind": "project", "label": current.label, "git": current.remote.is_some(), "jobs": jobs})
}

/// What a view answers when it has nothing to show: what to load, never made-up numbers.
pub fn empty_payload(app: &App, needs: &str, message: &str, scope: Option<&str>) -> Value {
    json!({
        "empty": true, "needs": needs, "message": message, "source": source_info(app),
        "scope": scope.map(|name| json!({"name": name, "rule": null, "applied_to": [],
                                         "note": "Load a project to apply this scope."})),
    })
}

/// `GET /api/status`: what is running now (never waits on a build) and the latest timings.
pub fn server_status(app: &App) -> Value {
    let busy: Vec<Value> = lock(&app.live.busy)
        .values()
        .map(|(label, started)| json!({"label": label, "elapsed": round1(started.elapsed().as_secs_f64())}))
        .collect();
    let timings: Vec<Value> = {
        let all = lock(&app.live.timings);
        let skip = all.len().saturating_sub(12);
        all.iter().skip(skip).cloned().collect()
    };
    json!({"busy": busy, "analysis": analysis_status(app), "progress": null, "timings": timings})
}

/// `{"state": running|done|failed|idle, "stage", "elapsed"}` for the loaded project's slow analysis.
pub fn analysis_status(app: &App) -> Value {
    let current = lock(&app.live.loaded).as_ref().map(|l| l.id);
    let analysis = lock(&app.live.analysis);
    match (current, analysis.as_ref()) {
        (Some(id), Some(a)) if a.id == id => {
            let end = a.finished.unwrap_or_else(Instant::now);
            let mut out = json!({"state": a.state, "stage": a.stage,
                                 "elapsed": round1(end.duration_since(a.started).as_secs_f64())});
            if let Some(error) = &a.error {
                out["error"] = json!(error);
            }
            out
        }
        _ => json!({"state": "idle", "stage": "", "elapsed": 0}),
    }
}

fn set_stage(app: &App, id: u64, stage: &str) {
    if let Some(a) = lock(&app.live.analysis).as_mut().filter(|a| a.id == id) {
        a.stage = stage.to_string();
    }
}

fn finish_analysis(app: &App, id: u64, error: Option<String>) {
    let mut analysis = lock(&app.live.analysis);
    if let Some(a) = analysis.as_mut().filter(|a| a.id == id) {
        a.state = if error.is_some() { "failed" } else { "done" }.to_string();
        a.error = error;
        a.finished = Some(Instant::now());
    }
    drop(analysis);
    app.live.finished.notify_all();
}

/// Start (once per project) the slow analysis Cost and Change reports need, on a background thread.
pub fn start_background_analysis(app: &Arc<App>, loaded: &Loaded) {
    let saved = saved_results(app, &loaded.cache_key());
    let done = saved.repeated_work.is_some() && saved.shared_logic.is_some();
    {
        let mut analysis = lock(&app.live.analysis);
        let now = Instant::now();
        *analysis = Some(Analysis {
            id: loaded.id,
            state: if done { "done" } else { "running" }.to_string(),
            stage: String::new(),
            started: now,
            finished: done.then_some(now),
            error: None,
        });
    }
    if done {
        app.live.finished.notify_all();
        return;
    }
    let id = loaded.id;
    let worker = Arc::clone(app);
    let loaded = loaded.clone();
    let spawned = std::thread::Builder::new()
        .name("kumosql-analysis".into())
        .spawn(move || {
            let outcome = crate::console::catch(|| {
                let _busy = worker.live.busy("Analyzing repeated work");
                set_stage(&worker, loaded.id, "repeated work");
                repeated_work(&worker, &loaded);
                set_stage(&worker, loaded.id, "shared logic");
                shared_logic(&worker, &loaded, &[]);
            });
            let error = outcome.err().map(|failure| {
                let stage = lock(&worker.live.analysis)
                    .as_ref()
                    .filter(|a| a.id == loaded.id && !a.stage.is_empty())
                    .map(|a| a.stage.clone())
                    .unwrap_or_else(|| "start".into());
                let failure = failure.with_code("KS-ANALYSIS");
                worker.console.report_failure(
                    &format!(
                        "background analysis failed at stage '{stage}' (the pages compute it themselves)"
                    ),
                    &failure,
                );
                // what /api/status shows: where, never the panic's message
                format!("the analysis stopped unexpectedly ({})", failure.summary())
            });
            finish_analysis(&worker, loaded.id, error);
        });
    if spawned.is_err() {
        // the pages compute the analysis themselves
        finish_analysis(
            app,
            id,
            Some("could not start the background analysis".into()),
        );
    }
}

/// The repeated work of a project: from the finished analysis, else computed now.
pub fn repeated_work(app: &App, loaded: &Loaded) -> Value {
    if let Some(found) = saved_results(app, &loaded.cache_key()).repeated_work {
        return found;
    }
    let found = stage(
        app,
        "repeated work",
        json!({"models": loaded.pipeline.models.len()}),
        || repeated_work_report(&loaded.pipeline, &RepeatOptions::default()),
    );
    remember_results(app, &loaded.cache_key(), |r| {
        r.repeated_work = Some(found.clone())
    });
    found
}

/// Guided shared-logic refactors, computed once; saved by content when there is no job history.
pub fn shared_logic(app: &App, loaded: &Loaded, reads: &[Value]) -> Vec<Value> {
    if reads.is_empty() {
        if let Some(Value::Array(found)) = saved_results(app, &loaded.cache_key()).shared_logic {
            return found;
        }
    }
    let observed = observed_reads(reads);
    let proposals: Vec<Value> = stage(
        app,
        "shared logic proposals",
        json!({"models": loaded.pipeline.models.len()}),
        || {
            propose_shared_logic(&loaded.pipeline, &observed, &SharedLogicOptions::default())
                .iter()
                .map(|p| p.to_json())
                .collect()
        },
    );
    if reads.is_empty() {
        remember_results(app, &loaded.cache_key(), |r| {
            r.shared_logic = Some(Value::Array(proposals.clone()))
        });
    }
    proposals
}

/// What a page that needs the slow analysis answers while it is still running, else `None`.
pub fn pending_payload(app: &App, current: &Loaded) -> Option<Value> {
    {
        let deadline = Instant::now() + PENDING_WAIT;
        let mut analysis = lock(&app.live.analysis);
        loop {
            let running = analysis
                .as_ref()
                .is_some_and(|a| a.id == current.id && a.state == "running");
            let now = Instant::now();
            if !running || now >= deadline {
                break;
            }
            analysis = app
                .live
                .finished
                .wait_timeout(analysis, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
    let status = analysis_status(app);
    if status["state"] != "running" {
        return None;
    }
    Some(json!({
        "pending": status, "source": source_info(app), "scope": null,
        "message": "Looking for repeated work in your models. This runs in the background; the query graph is already available.",
    }))
}

/// Block until the loaded project's background analysis finishes (tests, the smoke test).
pub fn wait_for_analysis(app: &App, timeout: Duration) -> Value {
    let deadline = Instant::now() + timeout;
    let mut analysis = lock(&app.live.analysis);
    while analysis.as_ref().is_some_and(|a| a.state == "running") {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        analysis = app
            .live
            .finished
            .wait_timeout(analysis, deadline - now)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    drop(analysis);
    analysis_status(app)
}

// ------------------------------------------------------------------------ scopes

/// Everything a scope rule on models can read: the objects tags and catalogs apply to, and the
/// tags, catalogs and data-source rows joined to them.
pub struct ModelContext {
    pub objects: tags::Objects,
    pub record: RecordContext,
    pub joined: Vec<String>,
}

/// The saved BigQuery catalog listing (from the cache only; no request is made).
pub fn catalog_tables(app: &App, ws: &Workspace) -> Vec<tags::CatalogTable> {
    match app.catalog() {
        Some(catalog) => tags::saved_catalog_tables(ws, catalog),
        None => Vec::new(),
    }
}

/// Every object tags and catalogs apply to (the loaded project and the saved catalog).
pub fn objects(app: &App, ws: &Workspace) -> tags::Objects {
    let current = loaded(app);
    tags::collect_objects(
        current.as_ref().map(|l| &*l.pipeline),
        &catalog_tables(app, ws),
    )
}

pub fn model_context(app: &App, ws: &Workspace) -> ModelContext {
    let objects = objects(app, ws);
    let values = app.cached_values(ws);
    let record = RecordContext {
        tags: tags::tag_lookup(ws, &objects, &values),
        catalogs: catalogs::lookup(ws, &objects, &values),
        sources: data_sources::join_index(ws),
    };
    ModelContext {
        objects,
        record,
        joined: data_sources::joined_columns(ws),
    }
}

/// A saved scope applied to the loaded data.
pub struct Filtered {
    pub plan: Option<ScopePlan>,
    /// The job history the scope keeps.
    pub reads: Vec<Value>,
    /// The model keys in view (`None`: all).
    pub keep: Option<BTreeSet<String>>,
}

impl Filtered {
    pub fn plan_json(&self) -> Value {
        self.plan
            .as_ref()
            .map(ScopePlan::to_json)
            .unwrap_or(Value::Null)
    }
}

fn saved_scope(ws: &Workspace, name: &str) -> Result<(Scope, ScopeLookup), String> {
    let scope = scopes::get_scope(ws, name).ok_or_else(|| {
        format!(
            "no saved scope named {}",
            kumosql_refactor::util::quoted(name)
        )
    })?;
    Ok((scope, scopes::saved_lookup(ws)))
}

/// Apply the saved scope `name` (when given) to `current`: which models and job rows it keeps.
/// With `owned_only`, the models are also limited to the ones the active catalogs own.
pub fn filtered(
    app: &App,
    ws: &Workspace,
    current: &Loaded,
    name: Option<&str>,
    owned_only: bool,
) -> Result<Filtered, String> {
    let all = job_records(app);
    let needs_context = name.is_some() || owned_only;
    let context = needs_context.then(|| model_context(app, ws));
    let values = app.cached_values(ws);
    let mut out = Filtered {
        plan: None,
        reads: all.to_vec(),
        keep: None,
    };
    if let Some(name) = name {
        let (scope, lookup) = saved_scope(ws, name)?;
        let records: Vec<Map<String, Value>> = all.iter().map(scopes::job_record).collect();
        let plan = scopes::plan_scope(ws, &scope, &records, &lookup).map_err(|e| e.to_string())?;
        if plan.jobs {
            let mut kept = Vec::new();
            for (row, record) in all.iter().zip(&records) {
                if scope
                    .matches_with(record, &lookup, &values)
                    .map_err(|e| e.to_string())?
                {
                    kept.push(row.clone());
                }
            }
            out.reads = kept;
        }
        if plan.models {
            let context = context.as_ref().expect("built above");
            out.keep = Some(
                scopes::scope_keys(
                    &current.pipeline,
                    &scope,
                    &lookup,
                    None,
                    &context.record,
                    &context.joined,
                    &values,
                )
                .map_err(|e| e.to_string())?,
            );
        }
        out.plan = Some(plan);
    }
    if owned_only {
        let context = context.as_ref().expect("built above");
        if let Some(mine) = catalogs::model_keys(ws, &current.pipeline, &context.objects, &values) {
            out.keep = Some(match out.keep.take() {
                None => mine,
                Some(keep) => keep.intersection(&mine).cloned().collect(),
            });
        }
    }
    Ok(out)
}

// ------------------------------------------------------------------------ graph

fn split_key(key: &str) -> (String, String) {
    let parts: Vec<&str> = key.split('.').collect();
    let name = parts.last().copied().unwrap_or("").to_string();
    let dataset = if parts.len() > 1 {
        let start = parts.len().saturating_sub(3);
        parts[start..parts.len() - 1].join(".")
    } else {
        String::new()
    };
    (dataset, name)
}

/// The slow part of the graph payload: the pipeline analysis (graph, completeness, coverage,
/// lineage and output columns), plain JSON so the unscoped copy can be saved by content.
pub fn graph_inputs(
    pipeline: &Pipeline,
    reads: &[Value],
    keep: Option<&BTreeSet<String>>,
) -> Value {
    let report = pipeline.report(&ReportOptions {
        observed_reads: observed_reads(reads),
        ..ReportOptions::default()
    });
    let mut graph = report["graph"].clone();
    let mut lineage = pipeline.lineage_report();
    if let Some(keep) = keep {
        let id_to_key: BTreeMap<String, String> = graph["nodes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|n| {
                Some((
                    n["id"].as_str()?.to_string(),
                    n["key"].as_str()?.to_string(),
                ))
            })
            .collect();
        let key_of = |id: &Value| {
            id.as_str()
                .and_then(|i| id_to_key.get(i))
                .cloned()
                .unwrap_or_default()
        };
        let edges: Vec<Value> = graph["edges"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|e| {
                keep.contains(&key_of(&e["upstream_id"]))
                    || keep.contains(&key_of(&e["downstream_id"]))
            })
            .cloned()
            .collect();
        let mut wanted: BTreeSet<String> = keep.iter().cloned().collect();
        for edge in &edges {
            wanted.insert(key_of(&edge["upstream_id"]));
            wanted.insert(key_of(&edge["downstream_id"]));
        }
        let nodes: Vec<Value> = graph["nodes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|n| n["key"].as_str().is_some_and(|k| wanted.contains(k)))
            .cloned()
            .collect();
        graph["nodes"] = Value::Array(nodes);
        graph["edges"] = Value::Array(edges);
        lineage.retain(|row| row["node"].as_str().is_some_and(|n| keep.contains(n)));
    }
    let outputs: Map<String, Value> = pipeline
        .models
        .keys()
        .map(|key| (key.clone(), json!(pipeline.output_columns(key))))
        .collect();
    let mut inputs = json!({
        "graph": {"nodes": graph["nodes"], "edges": graph["edges"]},
        "completeness": report["completeness"],
        "coverage": report["coverage"],
        "lineage": lineage,
        "outputs": outputs,
    });
    // where a model came from when not the project: a scheduled job's step or a view
    // definition read from BigQuery (present only when there is one)
    if report["node_provenance"].is_object() {
        inputs["node_provenance"] = report["node_provenance"].clone();
    }
    inputs
}

/// Lineage rows with the filters every column of a model shares moved to one list per model.
fn share_row_filters(rows: &[Value]) -> (Vec<Value>, Map<String, Value>) {
    let mut by_node: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
    for row in rows {
        by_node
            .entry(row["node"].as_str().unwrap_or("").to_string())
            .or_default()
            .push(row);
    }
    let mut shared = Map::new();
    let mut compact = Vec::new();
    for (node, group) in by_node {
        let known: Vec<&Vec<Value>> = group
            .iter()
            .filter_map(|r| r["filters"].as_array())
            .collect();
        let common: Vec<Value> = match known.split_first() {
            Some((first, rest)) => first
                .iter()
                .filter(|f| rest.iter().all(|other| other.contains(f)))
                .cloned()
                .collect(),
            None => Vec::new(),
        };
        if !common.is_empty() {
            shared.insert(node.clone(), Value::Array(common.clone()));
        }
        for row in group {
            let mut row = row.clone();
            if let Some(filters) = row["filters"].as_array() {
                let own: Vec<Value> = filters
                    .iter()
                    .filter(|f| !common.contains(f))
                    .cloned()
                    .collect();
                if own.is_empty() {
                    row.as_object_mut()
                        .expect("lineage rows are objects")
                        .remove("filters");
                } else {
                    row["filters"] = Value::Array(own);
                }
            }
            compact.push(row);
        }
    }
    (compact, shared)
}

/// The `/api/graph` payload from [`graph_inputs`]; what depends on settings is read live.
pub fn graph_from_inputs(
    app: &App,
    ws: &Workspace,
    current: &Loaded,
    inputs: &Value,
    plan: Value,
) -> Value {
    let pipeline = &current.pipeline;
    let lineage_rows = inputs["lineage"].as_array().cloned().unwrap_or_default();
    let (lineage, model_filters) = share_row_filters(&lineage_rows);
    let mut columns: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut add = |node: &str, column: &str| {
        let seen = columns.entry(node.to_string()).or_default();
        if !column.is_empty() && !seen.iter().any(|c| c == column) {
            seen.push(column.to_string());
        }
    };
    for (key, names) in inputs["outputs"].as_object().into_iter().flatten() {
        for name in names
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            add(key, name);
        }
    }
    for row in &lineage {
        add(
            row["node"].as_str().unwrap_or(""),
            row["column"].as_str().unwrap_or(""),
        );
        for source in row["sources"].as_array().into_iter().flatten() {
            add(
                source["node"].as_str().unwrap_or(""),
                source["column"].as_str().unwrap_or(""),
            );
        }
    }
    let objects = tags::collect_objects(Some(pipeline), &catalog_tables(app, ws));
    let have = catalogs::owned(ws, &objects, &app.cached_values(ws));
    let completeness = &inputs["completeness"];
    let gaps: Vec<&Value> = completeness["gaps"]
        .as_array()
        .into_iter()
        .flatten()
        .collect();
    let gap_assets: BTreeSet<String> = gaps
        .iter()
        .filter(|g| g["blocking"] == true)
        .filter_map(|g| g["asset"].as_str().map(str::to_string))
        .collect();
    let graph = &inputs["graph"];
    let mut id_to_key: BTreeMap<String, String> = BTreeMap::new();
    let mut nodes: Vec<Value> = Vec::new();
    for item in graph["nodes"].as_array().into_iter().flatten() {
        let key = item["key"].as_str().unwrap_or("").to_string();
        id_to_key.insert(item["id"].as_str().unwrap_or("").to_string(), key.clone());
        let (dataset, name) = split_key(&key);
        let model = pipeline.models.get(&key);
        let kind = match model {
            Some(m) if m.kind == kumosql_pipeline::ModelKind::View => "view",
            Some(_) => "model",
            None => "source",
        };
        let mut entry = json!({
            "id": key, "dataset": dataset, "name": name, "kind": kind,
            "source": if model.is_some() { "declared" } else { "parsed" },
            "columns": columns.get(&key).cloned().unwrap_or_default(),
            "owned": have.contains(&key),
            "depth": item["depth"], "cyclic": item["cyclic"],
            "dataform_tags": model.map(|m| { let mut t = m.tags.clone(); t.sort(); t.dedup(); t }).unwrap_or_default(),
        });
        // a job step ({job_id, step}) or a fetched view definition ({fetched_from, fetched_at})
        if let Some(provenance) = inputs["node_provenance"]
            .get(&key)
            .filter(|p| p.is_object())
        {
            entry["provenance"] = provenance.clone();
        }
        // a BigQuery view the project reads with no definition loaded: lineage stops here
        if model.is_none() && kumosql_pipeline::view_definitions::is_opaque_view(pipeline, &key) {
            entry["opaque_view"] = json!(true);
        }
        if gap_assets.contains(&key) {
            entry["note"] = json!("Could not be fully analyzed; its reads are unknown.");
        }
        nodes.push(entry);
    }
    let known: BTreeSet<String> = nodes
        .iter()
        .filter_map(|n| n["id"].as_str().map(str::to_string))
        .collect();
    for key in gap_assets
        .iter()
        .filter(|k| !known.contains(*k) && pipeline.models.contains_key(*k))
    {
        let (dataset, name) = split_key(key);
        nodes.push(
            json!({"id": key, "dataset": dataset, "name": name, "kind": "unmatched",
                          "source": "declared", "columns": [], "note": "Could not be analyzed.",
                          "dataform_tags": []}),
        );
    }
    let key_of = |id: &Value| -> String {
        let id = id.as_str().unwrap_or("");
        id_to_key.get(id).cloned().unwrap_or_else(|| id.to_string())
    };
    let edges: Vec<Value> = graph["edges"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| {
            json!({"from": key_of(&e["upstream_id"]), "to": key_of(&e["downstream_id"]),
                   "source": if e["observed"] == true && (e["declared"] == true || e["parsed"] == true) { "both" }
                             else if e["declared"] == true { "declared" }
                             else if e["observed"] == true { "observed" } else { "parsed" },
                   "confidence": e["confidence"], "last_seen": e["last_seen"],
                   "observed_count": e["observed_count"]})
        })
        .collect();
    let mut coverage = inputs["coverage"].clone();
    if !coverage.is_object() {
        coverage = json!({});
    }
    if coverage.get("complete").is_none() {
        coverage["complete"] = completeness["complete"].clone();
    }
    let window = coverage
        .get("window")
        .filter(|w| w.is_object())
        .cloned()
        .unwrap_or_else(|| json!({"start": null, "end": null}));
    let mut payload = json!({
        "source": source_info(app),
        "scope": plan,
        "catalogs": have.catalogs,
        "window": window,
        "coverage": coverage,
        "nodes": nodes,
        "edges": edges,
        "column_lineage": lineage,
        "model_filters": model_filters,
        "gaps": gaps.iter().map(|g| json!({"asset": g["asset"], "kind": g["kind"], "message": g["message"], "blocking": g["blocking"]})).collect::<Vec<_>>(),
        "completeness": {
            "complete": completeness["complete"],
            "views": completeness["views"],
            "assets_not_analyzed": completeness["assets_not_analyzed"],
        },
    });
    if let Some(remote) = &current.remote {
        payload["workflow"] = crate::settings::workflow_annotation(app, &remote.url);
    }
    payload
}

fn saved_graph(app: &App, current: &Loaded) -> Option<Value> {
    let state = lock(&app.live.graph_state).get(&current.id).copied();
    if matches!(state, Some("fresh") | Some("failed")) || current.pipeline.is_analysed() {
        return None;
    }
    let saved = read_json(&cache_file(app, "graph-cache", &current.cache_key()))?;
    let inputs = saved.get("inputs")?;
    let complete = saved["content_key"] == current.key
        && ["graph", "completeness", "coverage", "lineage", "outputs"]
            .iter()
            .all(|k| inputs.get(*k).is_some());
    complete.then(|| inputs.clone())
}

fn analyse_graph(app: &App, current: &Loaded) -> Arc<Value> {
    let inputs = Arc::new(stage(
        app,
        "graph report",
        json!({"models": current.pipeline.models.len()}),
        || graph_inputs(&current.pipeline, &[], None),
    ));
    lock(&app.live.graph_state).insert(current.id, "fresh");
    let path = cache_file(app, "graph-cache", &current.cache_key());
    if write_json(
        &path,
        &json!({"content_key": current.key, "inputs": *inputs}),
    )
    .is_ok()
    {
        if let Some(folder) = path.parent() {
            prune(folder, SNAPSHOT_KEEP);
        }
    }
    *lock(&app.live.graph) = Some((current.id, inputs.clone()));
    inputs
}

fn refresh_graph(app: &Arc<App>, current: &Loaded) {
    {
        let mut states = lock(&app.live.graph_state);
        if states.get(&current.id) == Some(&"refreshing") {
            return;
        }
        states.insert(current.id, "refreshing");
    }
    let app = Arc::clone(app);
    let current = current.clone();
    let _ = std::thread::Builder::new()
        .name("kumosql-graph-refresh".into())
        .spawn(move || {
            let outcome = crate::console::catch(|| {
                let _busy = app.live.busy("Building graph");
                analyse_graph(&app, &current);
            });
            if let Err(failure) = outcome {
                lock(&app.live.graph_state).insert(current.id, "failed");
                app.console.report_failure(
                    "graph refresh failed (the next request analyses the project itself)",
                    &failure.with_code("KS-GRAPH-BUILD"),
                );
            }
        });
}

/// `GET /api/graph`: the graph of the loaded project, or the empty state.
pub fn graph_or_empty(app: &Arc<App>, scope: Option<&str>) -> Result<Value, String> {
    let Some(current) = loaded(app) else {
        return Ok(empty_payload(
            app,
            "project",
            "Load a Dataform project to see its query graph.",
            scope,
        ));
    };
    let ws = app.workspace();
    let reads = job_records(app);
    if scope.is_none() && reads.is_empty() {
        let memo = lock(&app.live.graph).clone();
        if let Some((id, inputs)) = memo.filter(|(id, _)| *id == current.id) {
            let _ = id;
            return Ok(graph_from_inputs(app, &ws, &current, &inputs, Value::Null));
        }
        if let Some(saved) = saved_graph(app, &current) {
            refresh_graph(app, &current);
            return Ok(stage(
                app,
                "graph payload from the saved copy",
                json!({}),
                || graph_from_inputs(app, &ws, &current, &saved, Value::Null),
            ));
        }
        let _busy = app.live.busy("Building graph");
        let inputs = analyse_graph(app, &current);
        return Ok(graph_from_inputs(app, &ws, &current, &inputs, Value::Null));
    }
    let filter = filtered(app, &ws, &current, scope, false)?;
    let _busy = app.live.busy("Building graph");
    let inputs = stage(
        app,
        "graph payload",
        json!({"models": current.pipeline.models.len()}),
        || graph_inputs(&current.pipeline, &filter.reads, filter.keep.as_ref()),
    );
    Ok(graph_from_inputs(
        app,
        &ws,
        &current,
        &inputs,
        filter.plan_json(),
    ))
}

/// `GET /api/impact`: the blast radius of one column change (`drop`, `rename` or `expression`).
pub fn impact_payload(
    app: &App,
    node: &str,
    column: &str,
    change: &str,
    scope: Option<&str>,
) -> Result<Value, String> {
    let kind = match change {
        "drop" => ChangeKind::DropColumn,
        "rename" => ChangeKind::RenameColumn,
        "expression" => ChangeKind::ChangeExpression,
        _ => return Err("change must be drop, rename or expression".into()),
    };
    let current = loaded(app).ok_or(NOT_LOADED)?;
    let ws = app.workspace();
    let filter = filtered(app, &ws, &current, scope, false)?;
    let context = model_context(app, &ws);
    let have = catalogs::owned(&ws, &context.objects, &app.cached_values(&ws));
    let owned: BTreeSet<String> = current
        .pipeline
        .models
        .keys()
        .filter(|k| have.contains(k))
        .cloned()
        .collect();
    let result = assess_change_with(
        &current.pipeline,
        kind,
        node,
        Some(column),
        &observed_reads(&filter.reads),
        &ImpactOptions {
            scope: filter.keep.clone(),
            owned: Some(owned),
        },
    )
    .map_err(|e| e.to_string())?;
    let mut payload = serde_json::to_value(&result).map_err(|e| e.to_string())?;
    payload["source"] = source_info(app);
    payload["scope_plan"] = filter.plan_json();
    payload["catalogs"] = json!(have.catalogs);
    Ok(payload)
}

/// `GET /api/overlaps`: tables that already provide what `node` provides. A comparison that
/// cannot run is `status: "unavailable"`, never an error, so the page keeps working.
pub fn overlaps_payload(app: &App, node: &str, scope: Option<&str>) -> Result<Value, String> {
    let current = loaded(app).ok_or(NOT_LOADED)?;
    let ws = app.workspace();
    let filter = filtered(app, &ws, &current, scope, false)?;
    if !current.pipeline.models.contains_key(node) {
        return Err("node is not a model in the loaded project".into());
    }
    let section = OverlapChecker::new(&current.pipeline, filter.keep.as_ref())
        .section(node, &BTreeMap::new());
    let mut payload = if section.is_object() {
        section
    } else {
        json!({"status": "unavailable"})
    };
    payload["node"] = json!(node);
    payload["scope"] = json!(scope);
    payload["scope_plan"] = filter.plan_json();
    payload["source"] = source_info(app);
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_history_reads_json_lines_csv_and_arrays() {
        let lines = "{\"job_id\": \"a\", \"destination_table\": {\"dataset_id\": \"d\", \"table_id\": \"t\"}}\n{\"job_id\": \"b\"}\n";
        let rows = parse_job_history(lines, "jobs.json").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["destination"]["table_id"], "t");
        let csv = "job_id,referenced_tables\nx,\"[{\"\"table_id\"\": \"\"t\"\"}]\"\n";
        let rows = parse_job_history(csv, "jobs.csv").unwrap();
        assert_eq!(rows[0]["referenced_tables"][0]["table_id"], "t");
        assert_eq!(parse_job_history("[{\"job_id\": 1}]", "").unwrap().len(), 1);
        assert!(parse_job_history("  ", "x").unwrap_err().contains("empty"));
        assert!(parse_job_history("[1, 2]", "x")
            .unwrap_err()
            .contains("list of job records"));
        assert!(parse_job_history("[]", "x")
            .unwrap_err()
            .contains("no jobs"));
    }

    #[test]
    fn shared_filters_move_to_the_model() {
        let f1 = json!({"kind": "where", "sql": "a > 1"});
        let f2 = json!({"kind": "where", "sql": "b"});
        let rows = vec![
            json!({"node": "m", "column": "a", "sources": [], "filters": [f1, f2]}),
            json!({"node": "m", "column": "b", "sources": [], "filters": [f1]}),
        ];
        let (compact, shared) = share_row_filters(&rows);
        assert_eq!(shared["m"], json!([f1]));
        assert_eq!(compact[0]["filters"], json!([f2]));
        assert!(compact[1].get("filters").is_none());
    }

    #[test]
    fn keys_split_into_dataset_and_name() {
        assert_eq!(split_key("p.d.t"), ("p.d".into(), "t".into()));
        assert_eq!(split_key("d.t"), ("d".into(), "t".into()));
        assert_eq!(split_key("t"), ("".into(), "t".into()));
        assert_eq!(split_key("a.p.d.t"), ("p.d".into(), "t".into()));
    }
}

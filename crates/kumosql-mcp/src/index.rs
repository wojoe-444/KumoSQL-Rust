//! The session: the project, built in the background, rebuilt after an edit.
//!
//! `initialize` is answered at once and the index is built in a thread. A tool call while it runs
//! waits up to `warm_wait` (default 3 s; zero never waits); when the index is still not ready the
//! call is answered, not failed: `index warming, 41% done: no answer yet, ask again in about 6 s`.
//! No tool answers from an unfinished analysis. The percent is 2 while reading and loading, 5 to
//! 90 while tracing columns, then 92 and 96 for profiles and roles, and 100 when ready.
//!
//! On each tool call (at most every `refresh_interval`) the watched files are compared with the
//! last build, first by size and modification time, then by content hash, so touching a file
//! without changing it rebuilds nothing. On a change the project is loaded again in the
//! background and the new index replaces the old one when it is complete, so an answer never mixes
//! the two.
//!
//! A build reads the saved index (see [`crate::cache`]) first: when every watched file and option
//! is unchanged, the project, its table profiles, roles and expression index are replayed instead
//! of computed. The saved index lives outside the project folder; nothing is ever written inside it.
//! With `--no-cache` ([`Options::no_cache`]) every build, the rebuild after an edit included, is a
//! cold analysis: nothing is read, saved or replayed, and `index warming, N% done` still counts.
//!
//! The load also reads the `--job-sql` folders and histories ([`Inputs::job_sql`], watched for
//! edits like the project's files) and the view types of the saved BigQuery catalog, so a trace
//! that reaches a view whose definition is not loaded stops there as `opaque_view`. View
//! definitions are read from BigQuery only with the schema-lookup opt-in
//! (`KUMOSQL_SCHEMA_FETCH=1` or Settings) and a BigQuery connection.
//!
//! A panic while loading fails the build with the place it was raised at; a panic while warming
//! up is reported and the index is still served (each question computes what it needs). Both go
//! to `ui.log` and one line to stderr ([`crate::failure`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use kumosql_assets::asset_index::AssetIndex;
use kumosql_pipeline::project_discovery::IgnoreRules;
use kumosql_pipeline::view_definitions::SavedViews;
use kumosql_pipeline::{LoadOptions, Pipeline, SchemaFile, SourceSchema};

use crate::cache::{self, FileState, SavedIndex};
use crate::json::J;
use crate::project::{Inputs, Project, Saved, Settings};
use crate::warehouse::Warehouse;

pub const DEFAULT_WAIT_SECONDS: f64 = 3.0;

/// The stack of the thread that builds the index: parsing recurses as deeply as the SQL nests, and
/// an overflow would stop the whole server.
const INDEX_STACK_BYTES: usize = 256 * 1024 * 1024;

/// What the server loads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A Dataform project folder or a folder of `.sql` files.
    Folder(PathBuf),
    /// The JSON of `dataform compile --json`.
    Compiled(PathBuf),
    /// A commit in an objects-only clone made by `kumosql mcp --git`.
    Git { path: PathBuf, commit: String },
}

impl Source {
    pub fn from_path(path: &Path) -> Source {
        if path.is_file() {
            Source::Compiled(path.to_path_buf())
        } else {
            Source::Folder(path.to_path_buf())
        }
    }

    pub fn path(&self) -> &Path {
        match self {
            Source::Folder(p) | Source::Compiled(p) | Source::Git { path: p, .. } => p,
        }
    }

    /// The project folder (the folder of a compiled graph file).
    pub fn folder(&self) -> PathBuf {
        match self {
            Source::Folder(p) | Source::Git { path: p, .. } => p.clone(),
            Source::Compiled(p) => p
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| p.clone()),
        }
    }
}

/// How the session loads and keeps the project.
#[derive(Debug, Clone)]
pub struct Options {
    pub source: Option<Source>,
    /// Column types of tables the project only reads: a table to column to type JSON map or any
    /// file [`kumosql_pipeline::SchemaFile`] reads (JSON, YAML, `CREATE TABLE` DDL, an
    /// `INFORMATION_SCHEMA.COLUMNS` export).
    pub source_schema: Option<PathBuf>,
    pub column_attributes: Option<PathBuf>,
    /// The JSON of `dataform compile --json` for a [`Source::Folder`]: its SQL, targets,
    /// dependencies and declarations are the truth and the folder keeps supplying the paths.
    pub compiled_graph: Option<PathBuf>,
    /// The folders of a project folder that are left out (`ignore` of `kumosql.yaml`).
    pub ignore: IgnoreRules,
    /// The comment that marks a generated file and how many header lines are searched for it
    /// (`generated_marker` and `generated_header_lines` of `kumosql.yaml`); `None` is the default.
    pub generated_marker: Option<String>,
    pub generated_header_lines: Option<usize>,
    /// `CREATE FUNCTION` texts of scalar SQL functions defined outside the project
    /// ([`Pipeline::add_function_definitions`]).
    pub functions: Vec<String>,
    /// Definitions of views that the project does not define
    /// ([`kumosql_pipeline::view_definitions::with_saved_views`]).
    pub views: SavedViews,
    /// Column lineage that the caller states ([`kumosql_pipeline::known_lineage`]).
    pub known_lineage: kumosql_pipeline::known_lineage::KnownLineage,
    /// `--cache-dir` (never inside the project; see [`cache::choose_dir`]).
    pub cache_dir: Option<PathBuf>,
    pub no_cache: bool,
    pub refresh_interval: Duration,
    pub warm_wait: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            source: None,
            source_schema: None,
            column_attributes: None,
            compiled_graph: None,
            ignore: IgnoreRules::minimal(),
            generated_marker: None,
            generated_header_lines: None,
            functions: Vec::new(),
            views: SavedViews::new(),
            known_lineage: Default::default(),
            cache_dir: None,
            no_cache: false,
            refresh_interval: Duration::ZERO,
            warm_wait: Duration::from_secs_f64(DEFAULT_WAIT_SECONDS),
        }
    }
}

/// What the last build did (the tests assert on these).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Counters {
    pub builds: usize,
    pub last_files_read: usize,
    pub last_pipeline_replayed: bool,
    pub last_profiles_replayed: bool,
    pub last_roles_replayed: bool,
    pub last_expressions_replayed: bool,
    pub last_cache_written: bool,
    pub last_models: usize,
}

#[derive(Debug, Clone)]
enum Phase {
    Idle,
    Warming {
        percent: u8,
        stage: String,
        reason: String,
        started: Instant,
    },
    Ready,
    Failed(String),
}

struct Inner {
    phase: Phase,
    project: Option<Arc<Project>>,
    files: BTreeMap<String, FileState>,
    fingerprint: String,
    building: bool,
    last_check: Option<Instant>,
}

/// The answer to "may this call run?".
pub enum Gate {
    Ready(Arc<Project>),
    /// Answer with this body (`true`: it is an error).
    Answer(J, bool),
}

/// The server's project, its background build and its saved index.
pub struct Session {
    pub settings: Arc<Settings>,
    pub options: Options,
    /// The inputs beyond [`Settings`] (job SQL, asset index, rules, results, data folder).
    pub inputs: Arc<Inputs>,
    cache_path: Option<PathBuf>,
    inner: Mutex<Inner>,
    signal: Condvar,
    pub counters: Mutex<Counters>,
    /// The `--asset-index` file, opened read-only on first use (or why it could not be).
    asset_file: OnceLock<Result<Arc<AssetIndex>, String>>,
}

impl Session {
    pub fn new(settings: Settings, options: Options) -> Arc<Session> {
        Session::with_inputs(settings, options, Inputs::default())
    }

    /// A session with the inputs beyond [`Settings`].
    pub fn with_inputs(settings: Settings, options: Options, inputs: Inputs) -> Arc<Session> {
        let cache_path = match (&options.source, options.no_cache) {
            (Some(source), false) => {
                cache::choose_dir(options.cache_dir.as_deref(), Some(&source.folder()))
                    .map(|dir| cache::cache_file(&dir, source.path()))
            }
            _ => None,
        };
        Arc::new(Session {
            settings: Arc::new(settings),
            options,
            inputs: Arc::new(inputs),
            cache_path,
            asset_file: OnceLock::new(),
            inner: Mutex::new(Inner {
                phase: Phase::Idle,
                project: None,
                files: BTreeMap::new(),
                fingerprint: String::new(),
                building: false,
                last_check: None,
            }),
            signal: Condvar::new(),
            counters: Mutex::new(Counters::default()),
        })
    }

    /// A session around an already loaded project (tests, embedding code): ready at once.
    pub fn with_project(project: Project) -> Arc<Session> {
        let settings = project.settings.clone();
        let inputs = project.inputs.clone();
        Arc::new(Session {
            settings,
            options: Options::default(),
            inputs,
            cache_path: None,
            asset_file: OnceLock::new(),
            inner: Mutex::new(Inner {
                phase: Phase::Ready,
                project: Some(Arc::new(project)),
                files: BTreeMap::new(),
                fingerprint: String::new(),
                building: false,
                last_check: None,
            }),
            signal: Condvar::new(),
            counters: Mutex::new(Counters::default()),
        })
    }

    /// The file the index is saved to, when it is saved.
    pub fn cache_path(&self) -> Option<&Path> {
        self.cache_path.as_deref()
    }

    /// Where an unexpected failure is logged (`ui.log` in the data folder, never in the project).
    pub fn ui_log(&self) -> Option<PathBuf> {
        crate::failure::log_file(
            self.inputs.data_dir.as_deref(),
            self.settings.root.as_deref(),
        )
    }

    /// The `--asset-index` file, opened read-only once: `None` without one, else the index or why
    /// it could not be read.
    pub fn asset_file(&self) -> Option<Result<Arc<AssetIndex>, String>> {
        let path = self.inputs.asset_index.as_ref()?;
        Some(
            self.asset_file
                .get_or_init(|| {
                    AssetIndex::open_read_only(path)
                        .map(Arc::new)
                        .map_err(|e| e.to_string())
                })
                .clone(),
        )
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Start the background build (no effect without a project or while one runs).
    pub fn start(self: &Arc<Self>) {
        self.start_build("after the server started");
    }

    fn start_build(self: &Arc<Self>, reason: &str) {
        if self.options.source.is_none() {
            return;
        }
        {
            let mut inner = self.lock();
            if inner.building {
                return;
            }
            inner.building = true;
            inner.phase = Phase::Warming {
                percent: 2,
                stage: "reading files".into(),
                reason: reason.into(),
                started: Instant::now(),
            };
        }
        let session = self.clone();
        let spawned = std::thread::Builder::new()
            .name("kumosql-mcp-index".into())
            .stack_size(INDEX_STACK_BYTES)
            .spawn(move || {
                // a panic here is in loading: warm-up panics are caught inside the build
                if let Err(place) = crate::failure::guarded(|| session.build()) {
                    let log = session.ui_log();
                    crate::failure::report(
                        log.as_deref(),
                        "the project could not be loaded",
                        &place,
                        "",
                    );
                    session.finish_failed(format!(
                        "the project could not be loaded (panic at {place}; the redacted failure report is in ui.log)"
                    ));
                }
            });
        if spawned.is_err() {
            self.finish_failed("the index could not be built (no thread)".into());
        }
    }

    fn stage(&self, percent: u8, stage: &str) {
        let mut inner = self.lock();
        if let Phase::Warming {
            percent: p,
            stage: s,
            ..
        } = &mut inner.phase
        {
            *p = percent;
            *s = stage.into();
        }
    }

    fn finish_failed(&self, error: String) {
        crate::log(&format!("project not loaded: {error}"));
        let mut inner = self.lock();
        inner.building = false;
        inner.phase = Phase::Failed(error);
        drop(inner);
        self.signal.notify_all();
    }

    fn watched(&self) -> BTreeMap<String, PathBuf> {
        let Some(source) = &self.options.source else {
            return BTreeMap::new();
        };
        let mut extra: Vec<PathBuf> = Vec::new();
        extra.extend(self.options.source_schema.clone());
        extra.extend(self.options.column_attributes.clone());
        extra.extend(self.options.compiled_graph.clone());
        extra.extend(self.settings.schema_snapshot.clone());
        extra.extend(self.inputs.boundary.clone());
        // the job folders and histories are part of what the index is built from
        extra.extend(kumosql_pipeline::job_sql::job_files(&self.inputs.job_sql));
        let folders: Vec<PathBuf> = self
            .settings
            .docs
            .iter()
            .chain(self.settings.malloy.iter())
            .cloned()
            .collect();
        let skip: Vec<PathBuf> = self
            .cache_path
            .as_ref()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .into_iter()
            .collect();
        cache::watched_files(source.path(), &extra, &folders, &skip)
    }

    fn options_key(&self) -> String {
        let mut parts = vec![format!("{:?}", self.options.source)];
        parts.push(format!("{:?}", self.settings.assume_grain));
        parts.push(format!("{:?}", self.settings.docs));
        parts.push(format!("{:?}", self.settings.malloy));
        parts.push(format!("{:?}", self.settings.schema_snapshot));
        parts.push(format!("{:?}", self.inputs.job_sql));
        parts.push(format!("views billed {}", self.inputs.fetch_views_billed));
        parts.push(format!("{:?}", self.options.compiled_graph));
        parts.push(format!("{:?}", self.options.ignore));
        parts.push(format!("{:?}", self.options.generated_marker));
        parts.push(format!("{:?}", self.options.generated_header_lines));
        parts.push(format!("{:?}", self.options.functions));
        parts.push(format!("{:?}", self.options.views));
        parts.push(format!("{:?}", self.options.known_lineage));
        cache::sha(parts.join("\n").as_bytes())
    }

    fn build(self: &Arc<Self>) {
        let started = Instant::now();
        let files = self.watched();
        let saved = self.cache_path.as_deref().and_then(cache::read);
        let (known, taken_at) = {
            let inner = self.lock();
            if inner.files.is_empty() {
                saved
                    .as_ref()
                    .map(|s| (s.files.clone(), s.taken_at_ns))
                    .unwrap_or_default()
            } else {
                (inner.files.clone(), cache::now_ns())
            }
        };
        let (states, read) = cache::file_states(&files, &known, taken_at);
        let fingerprint = cache::fingerprint(&states, &self.options_key());
        let mut counters = Counters {
            last_files_read: read,
            ..Counters::default()
        };
        let replay = saved.filter(|s| s.fingerprint == fingerprint);
        self.stage(2, "loading project");
        let (pipeline, saved_parts) = match replay.as_ref().and_then(|s| {
            let pipeline: Pipeline = serde_json::from_value(s.pipeline.clone()).ok()?;
            Some((pipeline, s))
        }) {
            Some((pipeline, s)) => {
                counters.last_pipeline_replayed = true;
                let parts = Saved {
                    profiles: serde_json::from_value(s.profiles.clone()).ok(),
                    roles: serde_json::from_value(s.roles.clone()).ok(),
                    expressions: Some(s.expressions.clone()).filter(|v| v.is_object()),
                };
                (pipeline, parts)
            }
            None => match load_with(
                &self.options,
                &self.settings.docs,
                &self.inputs,
                self.settings.warehouse.as_deref(),
            ) {
                Ok(pipeline) => (pipeline, Saved::default()),
                Err(error) => {
                    self.finish_failed(error);
                    return;
                }
            },
        };
        let project = Project::with_saved(pipeline, self.settings.clone(), saved_parts)
            .with_inputs(self.inputs.clone());
        let warmed = crate::failure::guarded(|| {
            self.stage(5, "tracing columns");
            let _ = project.records();
            self.stage(90, "tracing columns");
            self.stage(92, "profiling tables");
            let _ = project.profiles();
            self.stage(96, "inferring roles");
            let _ = project.roles();
            let _ = project.column_types();
            let _ = project.expression_index();
            // A merge key may be withheld from proofs, requiring a separate profiling pass.
            self.stage(98, "preparing comparison facts");
            let _ = crate::tools::compare::project_facts(&project);
        });
        if let Err(place) = &warmed {
            // the index is still served: each question computes what it needs and reports what fails
            let log = self.ui_log();
            crate::failure::report(
                log.as_deref(),
                "warm-up stopped",
                place,
                "the first question computes it again and reports what failed",
            );
        }
        {
            let replayed = project
                .replayed
                .lock()
                .map(|r| r.clone())
                .unwrap_or_default();
            counters.last_profiles_replayed = replayed.contains("profiles");
            counters.last_roles_replayed = replayed.contains("roles");
            counters.last_expressions_replayed = replayed.contains("expressions");
        }
        counters.last_models = project.pipeline.models.len();
        let everything_replayed = counters.last_pipeline_replayed
            && counters.last_profiles_replayed
            && counters.last_roles_replayed
            && counters.last_expressions_replayed;
        if let (Some(path), Some(source), true) =
            (&self.cache_path, &self.options.source, warmed.is_ok())
        {
            if !everything_replayed || read > 0 {
                let saved = SavedIndex {
                    format: cache::FORMAT,
                    kumosql: kumosql_core::VERSION.into(),
                    project: cache::normalized(source.path())
                        .to_string_lossy()
                        .into_owned(),
                    fingerprint: fingerprint.clone(),
                    taken_at_ns: cache::now_ns(),
                    files: states.clone(),
                    pipeline: serde_json::to_value(&project.pipeline).unwrap_or_default(),
                    profiles: serde_json::to_value(project.profiles()).unwrap_or_default(),
                    roles: serde_json::to_value(project.roles()).unwrap_or_default(),
                    expressions: project.expression_index().to_json(),
                };
                match cache::write(path, &saved) {
                    Ok(()) => counters.last_cache_written = true,
                    Err(e) => crate::log(&format!(
                        "the index could not be saved ({e}); the next start analyses again"
                    )),
                }
            }
        }
        let replayed = if counters.last_pipeline_replayed {
            counters.last_models
        } else {
            0
        };
        crate::log(&format!(
            "index ready: {} models analysed, {} replayed from the saved index ({:.1} s)",
            counters.last_models.saturating_sub(replayed),
            replayed,
            started.elapsed().as_secs_f64()
        ));
        {
            let mut all = match self.counters.lock() {
                Ok(c) => c,
                Err(p) => p.into_inner(),
            };
            let builds = all.builds + 1;
            *all = Counters { builds, ..counters };
        }
        let mut inner = self.lock();
        inner.project = Some(Arc::new(project));
        inner.files = states;
        inner.fingerprint = fingerprint;
        inner.building = false;
        inner.phase = Phase::Ready;
        inner.last_check = Some(Instant::now());
        drop(inner);
        self.signal.notify_all();
    }

    /// Look for edited files (at most every `refresh_interval`) and start a rebuild on a change.
    fn refresh(self: &Arc<Self>) {
        let files = {
            let mut inner = self.lock();
            if inner.building
                || !matches!(inner.phase, Phase::Ready)
                || self.options.source.is_none()
            {
                return;
            }
            if let Some(last) = inner.last_check {
                if last.elapsed() < self.options.refresh_interval {
                    return;
                }
            }
            inner.last_check = Some(Instant::now());
            inner.files.clone()
        };
        let watched = self.watched();
        if !cache::quick_changed(&watched, &files) {
            return;
        }
        let (states, _) = cache::file_states(&watched, &files, cache::now_ns());
        let fingerprint = cache::fingerprint(&states, &self.options_key());
        let unchanged = {
            let mut inner = self.lock();
            let same = inner.fingerprint == fingerprint;
            if same {
                inner.files = states;
            }
            same
        };
        if !unchanged {
            self.start_build("after an edit to the project");
        }
    }

    /// Whether a tool call may run now, waiting up to `warm_wait` for the index.
    pub fn before_call(self: &Arc<Self>) -> Gate {
        self.before_tool(false)
    }

    /// Only a deliberately unconfigured session can use an empty SQL context. An
    /// embedded project is already Ready even though it has no source path.
    pub(crate) fn before_tool(self: &Arc<Self>, accepts_draft: bool) -> Gate {
        self.refresh();
        let deadline = Instant::now() + self.options.warm_wait;
        let mut inner = self.lock();
        loop {
            match &inner.phase {
                Phase::Ready => {
                    if let Some(project) = &inner.project {
                        return Gate::Ready(project.clone());
                    }
                    return Gate::Answer(no_project(None), true);
                }
                Phase::Failed(error) => return Gate::Answer(no_project(Some(error)), true),
                Phase::Idle => {
                    if self.options.source.is_none() {
                        if accepts_draft {
                            return Gate::Ready(Arc::new(Project::draft(
                                self.settings.clone(),
                                self.inputs.clone(),
                            )));
                        }
                        return Gate::Answer(no_project(None), true);
                    }
                }
                Phase::Warming { .. } => {}
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            inner = match self.signal.wait_timeout(inner, deadline - now) {
                Ok((guard, _)) => guard,
                Err(poisoned) => poisoned.into_inner().0,
            };
        }
        let (percent, stage, reason, started) = match &inner.phase {
            Phase::Warming {
                percent,
                stage,
                reason,
                started,
            } => (*percent, stage.clone(), reason.clone(), *started),
            _ => (
                2,
                "starting".to_string(),
                "after the server started".to_string(),
                Instant::now(),
            ),
        };
        Gate::Answer(warming(percent, &stage, &reason, started.elapsed()), false)
    }

    /// Wait (up to `limit`) until the index is ready or failed; true when ready.
    pub fn wait_ready(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        let mut inner = self.lock();
        loop {
            match inner.phase {
                Phase::Ready => return true,
                Phase::Failed(_) => return false,
                _ => {}
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            inner = match self.signal.wait_timeout(inner, deadline - now) {
                Ok((guard, _)) => guard,
                Err(poisoned) => poisoned.into_inner().0,
            };
        }
    }

    /// The ready project, if any (no waiting).
    pub fn project(&self) -> Option<Arc<Project>> {
        let inner = self.lock();
        matches!(inner.phase, Phase::Ready)
            .then(|| inner.project.clone())
            .flatten()
    }

    pub fn counters(&self) -> Counters {
        self.counters.lock().map(|c| c.clone()).unwrap_or_default()
    }
}

fn no_project(error: Option<&String>) -> J {
    let mut next = vec!["Start the server with a project: kumosql mcp serve PROJECT_FOLDER (a Dataform folder, a folder of .sql files or a compiled graph JSON)."];
    if error.is_some_and(|e| e.contains("ui.log")) {
        // an unexpected failure, not a project that cannot be read
        next = vec![crate::failure::SEE_UI_LOG];
    }
    crate::obj! {
        "error" => error.cloned().unwrap_or_else(|| "no project is loaded".into()),
        "next" => next,
    }
}

fn warming(percent: u8, stage: &str, reason: &str, elapsed: Duration) -> J {
    let done = f64::from(percent.max(1)) / 100.0;
    let seconds = elapsed.as_secs_f64();
    let left = ((seconds / done) * (1.0 - done)).ceil().clamp(1.0, 60.0) as u64;
    crate::obj! {
        "answer" => format!("index warming, {percent}% done: no answer yet, ask again in about {left} s"),
        "index" => crate::obj! {
            "state" => "warming",
            "percent" => u64::from(percent),
            "stage" => stage,
            "reason" => reason,
            "ask_again_in_seconds" => left,
        },
        "next" => vec![format!("Ask the same question again in about {left} seconds. The project is being analysed {reason}; no tool answers from an unfinished analysis.")],
    }
}

/// Load the project as `pipeline-report` would: a Dataform folder, a folder of `.sql` files or a
/// compiled graph, with the optional source schema, column attributes and Markdown docs.
pub fn load(options: &Options, docs: &[PathBuf]) -> Result<Pipeline, String> {
    load_parts(options, docs, None)
}

/// [`load`] with the inputs beyond the project: the `--job-sql` folders and histories joined as
/// models ([`kumosql_pipeline::job_sql::load_into`]), the view types of the saved BigQuery catalog
/// in the data folder (a view the project reads but does not define stops a trace as
/// `opaque_view`), and, only with the schema-lookup opt-in and a BigQuery connection, the views'
/// definitions ([`kumosql_pipeline::view_definitions::attach`]).
pub fn load_with(
    options: &Options,
    docs: &[PathBuf],
    inputs: &Inputs,
    warehouse: Option<&Warehouse>,
) -> Result<Pipeline, String> {
    load_parts(options, docs, Some((inputs, warehouse)))
}

fn with_views(pipeline: Pipeline, views: &SavedViews) -> Pipeline {
    if views.is_empty() {
        return pipeline;
    }
    kumosql_pipeline::view_definitions::with_saved_views(&pipeline, views)
}

/// The view types (and, with the opt-in, the definitions) of the views `pipeline` reads.
fn attach_views(pipeline: Pipeline, inputs: &Inputs, warehouse: Option<&Warehouse>) -> Pipeline {
    use kumosql_pipeline::view_definitions::{attach, remember_catalog_types, AttachOptions};
    let state = kumosql_bq::StateStore::at(inputs.data_dir().join("state.json"));
    let fetch = kumosql_bq::schema_fetch::enabled(&kumosql_bq::ProcessEnv, &state);
    let mut pipeline = match (fetch, warehouse) {
        (true, Some(warehouse)) => {
            let catalog = kumosql_bq::Catalog::new(
                warehouse.transport.clone(),
                warehouse.token.clone(),
                state,
                kumosql_bq::CatalogOptions::default()
                    .with_cache_path(inputs.data_dir().join(kumosql_bq::catalog::CACHE_FILE_NAME)),
            );
            attach(
                &pipeline,
                &catalog,
                AttachOptions {
                    fetch: true,
                    billed: inputs.fetch_views_billed,
                },
            )
        }
        _ => pipeline,
    };
    remember_catalog_types(&mut pipeline, &crate::context::saved_catalog(inputs));
    pipeline
}

fn load_parts(
    options: &Options,
    docs: &[PathBuf],
    extra: Option<(&Inputs, Option<&Warehouse>)>,
) -> Result<Pipeline, String> {
    let Some(source) = &options.source else {
        return Err("no project was given".into());
    };
    let schema: Option<SourceSchema> = match &options.source_schema {
        Some(path) => {
            let text = kumosql_core::fs_paths::read_to_string(path).map_err(|e| {
                format!(
                    "source schema file {}: {e}",
                    kumosql_core::fs_paths::display_path(path)
                )
            })?;
            Some(match serde_json::from_str(&text) {
                Ok(schema) => schema,
                Err(_) => SchemaFile::parse(&text, "source schema file")
                    .map_err(|e| e.to_string())?
                    .to_source_schema(),
            })
        }
        None => None,
    };
    let mut pipeline = match source {
        Source::Folder(root) => {
            let mut load = LoadOptions::with_schema(schema);
            load.generated_marker = options.generated_marker.clone();
            load.generated_header_lines = options.generated_header_lines;
            if let Some(graph) = &options.compiled_graph {
                load = load
                    .with_compiled_graph_file(graph)
                    .map_err(|e| e.to_string())?;
            }
            kumosql_pipeline::loader::load_sqlx_project_ignoring(root, &load, &options.ignore)
                .map(|(pipeline, _)| pipeline)
        }
        Source::Compiled(path) => kumosql_pipeline::load_compiled_graph(path, schema),
        Source::Git { path, commit } => {
            use kumosql_pipeline::git_repo;
            git_repo::read_repository(path, commit).map(|project| {
                git_repo::pipeline_from_fetched(&project, &LoadOptions::with_schema(schema))
            })
        }
    }
    .map_err(|e| e.to_string())?;
    for text in &options.functions {
        pipeline.add_function_definitions(text);
    }
    if let Some((inputs, warehouse)) = extra {
        if !inputs.job_sql.is_empty() {
            pipeline = kumosql_pipeline::job_sql::load_into(&pipeline, &inputs.job_sql)
                .map_err(|e| format!("--job-sql: {e}"))?;
        }
        pipeline = with_views(pipeline, &options.views);
        pipeline = attach_views(pipeline, inputs, warehouse);
    } else {
        pipeline = with_views(pipeline, &options.views);
    }
    kumosql_pipeline::known_lineage::attach(&mut pipeline, &options.known_lineage)
        .map_err(|e| format!("--known-lineage: {e}"))?;
    if let Some(path) = &options.column_attributes {
        let declared =
            kumosql_pipeline::column_docs::read_attributes_file(path).map_err(|e| e.to_string())?;
        for note in kumosql_pipeline::apply_attributes(&mut pipeline, &declared) {
            crate::log(&note);
        }
    }
    apply_docs(&mut pipeline, docs);
    Ok(pipeline)
}

/// Apply Markdown docs folders to a loaded pipeline (lowest priority descriptions).
pub fn apply_docs(pipeline: &mut Pipeline, docs: &[PathBuf]) {
    let mut pages = Vec::new();
    for folder in docs {
        pages.extend(kumosql_pipeline::column_docs::markdown_files(folder, ".md"));
    }
    if !pages.is_empty() {
        let report = kumosql_pipeline::apply_markdown_docs(pipeline, &pages);
        if report.unmatched > 0 {
            crate::log(&format!(
                "--docs: {} rows matched no table of the project",
                report.unmatched
            ));
        }
    }
}

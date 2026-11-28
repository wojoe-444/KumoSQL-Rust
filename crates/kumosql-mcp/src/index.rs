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

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use kumosql_pipeline::{Pipeline, SourceSchema};

use crate::cache::{self, FileState, SavedIndex};
use crate::json::J;
use crate::project::{Project, Saved, Settings};

pub const DEFAULT_WAIT_SECONDS: f64 = 3.0;

/// What the server loads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A Dataform project folder or a folder of `.sql` files.
    Folder(PathBuf),
    /// The JSON of `dataform compile --json`.
    Compiled(PathBuf),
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
            Source::Folder(p) | Source::Compiled(p) => p,
        }
    }

    /// The project folder (the folder of a compiled graph file).
    pub fn folder(&self) -> PathBuf {
        match self {
            Source::Folder(p) => p.clone(),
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
    pub source_schema: Option<PathBuf>,
    pub column_attributes: Option<PathBuf>,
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
    cache_path: Option<PathBuf>,
    inner: Mutex<Inner>,
    signal: Condvar,
    pub counters: Mutex<Counters>,
}

impl Session {
    pub fn new(settings: Settings, options: Options) -> Arc<Session> {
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
            cache_path,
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
        Arc::new(Session {
            settings,
            options: Options::default(),
            cache_path: None,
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
            .spawn(move || {
                let outcome =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| session.build()));
                if outcome.is_err() {
                    session
                        .finish_failed("the project could not be loaded (internal error)".into());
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
        extra.extend(self.settings.schema_snapshot.clone());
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
            None => match load(&self.options, &self.settings.docs) {
                Ok(pipeline) => (pipeline, Saved::default()),
                Err(error) => {
                    self.finish_failed(error);
                    return;
                }
            },
        };
        let project = Project::with_saved(pipeline, self.settings.clone(), saved_parts);
        self.stage(5, "tracing columns");
        let _ = project.records();
        self.stage(90, "tracing columns");
        self.stage(92, "profiling tables");
        let _ = project.profiles();
        self.stage(96, "inferring roles");
        let _ = project.roles();
        let _ = project.column_types();
        let _ = project.expression_index();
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
        if let (Some(path), Some(source)) = (&self.cache_path, &self.options.source) {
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
    crate::obj! {
        "error" => error.cloned().unwrap_or_else(|| "no project is loaded".into()),
        "next" => vec!["Start the server with a project: kumosql-mcp PROJECT_FOLDER (a Dataform folder, a folder of .sql files or a compiled graph JSON)."],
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
    let Some(source) = &options.source else {
        return Err("no project was given".into());
    };
    let schema: Option<SourceSchema> = match &options.source_schema {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .map_err(|e| format!("source schema file {}: {e}", path.display()))?;
            Some(serde_json::from_str(&text).map_err(|e| {
                format!("source schema file must be a JSON object of table -> column -> type ({e})")
            })?)
        }
        None => None,
    };
    let mut pipeline = match source {
        Source::Folder(root) => kumosql_pipeline::load_sqlx_project(root, schema),
        Source::Compiled(path) => kumosql_pipeline::load_compiled_graph(path, schema),
    }
    .map_err(|e| e.to_string())?;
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

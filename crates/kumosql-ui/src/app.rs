//! The server's state: where settings live, the session secret, the loaded project, background
//! jobs and the (opt-in) connections to BigQuery and GitHub.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use kumosql_bq::{BqTransport, StateStore, TokenProvider};
use kumosql_refactor::reduction_app::ReductionJob;
use kumosql_refactor::scope_queries::{QueryValues, ScopeQueries};
use kumosql_refactor::workspace::OFFLINE_CONTEXT;
use kumosql_refactor::Workspace;
use serde_json::{json, Value};

use crate::console::Console;
use crate::github::GitHubTransport;
use crate::live::Live;
use crate::redact::Redactor;
use kumosql_pipeline::git_repo::GitOptions;

/// The port `kumosql ui` listens on unless told otherwise.
pub const DEFAULT_PORT: u16 = 8765;

/// BigQuery access: the transport and the credentials. Only used when a request asks for the
/// warehouse (catalog browsing, a scope query run, a data source populate).
#[derive(Clone)]
pub struct BigQueryAccess {
    pub transport: Arc<dyn BqTransport>,
    pub tokens: Arc<dyn TokenProvider>,
}

/// The outside services the server may reach, and only when a request asks for them.
#[derive(Clone, Default)]
pub struct Connections {
    pub bigquery: Option<BigQueryAccess>,
    pub github: Option<Arc<dyn GitHubTransport>>,
}

impl std::fmt::Debug for Connections {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connections")
            .field("bigquery", &self.bigquery.is_some())
            .field("github", &self.github.is_some())
            .finish()
    }
}

impl Connections {
    /// No outside service at all: BigQuery and GitHub endpoints answer that they are unavailable.
    pub fn offline() -> Self {
        Connections::default()
    }

    /// The real HTTPS transports (with the `network` feature): Application Default Credentials for
    /// BigQuery and unauthenticated read-only GitHub requests. Nothing is contacted until a request
    /// asks for it.
    pub fn system() -> Self {
        #[cfg(feature = "network")]
        {
            let mut connections = Connections::default();
            if let Ok(transport) = kumosql_bq::ReqwestTransport::new() {
                let transport: Arc<dyn BqTransport> = Arc::new(transport);
                let tokens: Arc<dyn TokenProvider> =
                    Arc::new(kumosql_bq::Authenticator::new(transport.clone()));
                connections.bigquery = Some(BigQueryAccess { transport, tokens });
            }
            if let Ok(github) = crate::github::ReqwestGitHub::new() {
                connections.github = Some(Arc::new(github));
            }
            connections
        }
        #[cfg(not(feature = "network"))]
        {
            Connections::default()
        }
    }
}

/// How the server starts. [`UiOptions::default`] is the terminal command (`kumosql ui`);
/// [`UiOptions::isolated`] is an embedded or test server with its own folder and no network.
#[derive(Debug, Clone)]
pub struct UiOptions {
    /// Local port; `0` lets the operating system pick a free one.
    pub port: u16,
    /// Print `PORT <number>` as the first line of standard output once bound.
    pub print_port: bool,
    /// Stop when standard input reaches end of file (the starting program went away).
    pub exit_on_stdin_close: bool,
    /// Do not open a browser.
    pub no_browser: bool,
    /// Show every request on the console (they always go to `ui.log`).
    pub verbose: bool,
    /// Print the banner and progress lines to standard error.
    pub console: bool,
    /// Where `state.json`, caches and `ui.log` live (default: the KumoSQL data folder).
    pub home: Option<PathBuf>,
    /// A Dataform or SQL folder to load at start (read only; nothing is written into it).
    pub project: Option<PathBuf>,
    /// A Dataform git remote to load at start (through the local git CLI).
    pub git: Option<String>,
    pub branch: Option<String>,
    /// With `git`: fetch the latest commit instead of reusing the cached clone.
    pub refresh: bool,
    /// A job-history export to load at start (needs a project).
    pub jobs: Option<PathBuf>,
    /// With `project`: job folders (SQL scripts plus a `jobs.yaml` manifest) or job-history
    /// exports whose statements are loaded as models beside the project, so lineage continues
    /// into the old scheduled jobs (`kumosql_pipeline::job_sql`). Read only, never run.
    pub job_sql: Vec<PathBuf>,
    /// Reload the active connected repository in the background at start.
    pub autoload: bool,
    /// Show real repository, branch and path names in the local log and on the console instead of
    /// placeholders (`repo#1`). For local debugging only: credentials are still removed, the
    /// diagnostics report stays redacted, and no log is ever part of it while this is on.
    pub no_redact: bool,
    /// Settings for the git processes of this server only (for example blocked SSH). The program
    /// environment is never changed.
    pub git_options: GitOptions,
    pub connections: Connections,
}

impl Default for UiOptions {
    fn default() -> Self {
        UiOptions {
            connections: Connections::system(),
            ..UiOptions::with_connections(Connections::offline())
        }
    }
}

impl UiOptions {
    /// The terminal defaults with these connections.
    pub fn with_connections(connections: Connections) -> Self {
        UiOptions {
            port: DEFAULT_PORT,
            print_port: false,
            exit_on_stdin_close: false,
            no_browser: false,
            verbose: false,
            console: true,
            home: None,
            project: None,
            git: None,
            branch: None,
            refresh: false,
            jobs: None,
            job_sql: Vec::new(),
            autoload: true,
            no_redact: false,
            git_options: GitOptions::default(),
            connections,
        }
    }

    /// An ephemeral-port server keeping everything in `home`: no browser, no console output, no
    /// repository autoload and no network.
    pub fn isolated(home: impl Into<PathBuf>) -> Self {
        UiOptions {
            port: 0,
            no_browser: true,
            console: false,
            home: Some(home.into()),
            autoload: false,
            ..UiOptions::with_connections(Connections::offline())
        }
    }

    /// Check the options that conflict, as the command line does.
    pub fn validate(&self) -> Result<(), String> {
        if self.git.is_some() && self.project.is_some() {
            return Err("use either --project or --git, not both".into());
        }
        if (self.branch.is_some() || self.refresh) && self.git.is_none() {
            return Err("--branch and --refresh need --git".into());
        }
        if self.jobs.is_some() && self.git.is_none() && self.project.is_none() {
            return Err("--jobs needs --project or --git".into());
        }
        if !self.job_sql.is_empty() && self.project.is_none() {
            return Err("--job-sql needs --project".into());
        }
        Ok(())
    }
}

/// One background refactor search at a time (`/api/refactor/run`).
#[derive(Default)]
pub struct RefactorJob {
    pub(crate) state: Arc<Mutex<Value>>,
    pub(crate) started: Arc<Mutex<Option<Instant>>>,
    pub(crate) cancel: Arc<AtomicBool>,
}

impl RefactorJob {
    /// `GET /api/refactor/status`: idle, running (with the front found so far), done, cancelled or error.
    pub fn status(&self) -> Value {
        let mut data = self.state.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if data.is_null() {
            data = json!({"state": "idle"});
        }
        if data["state"] == "running" {
            if let Some(started) = *self.started.lock().unwrap_or_else(|e| e.into_inner()) {
                data["elapsed"] = json!(kumosql_refactor::util::round_to(
                    started.elapsed().as_secs_f64(),
                    1
                ));
            }
        }
        data
    }

    pub fn cancel(&self) -> Value {
        self.cancel.store(true, Ordering::SeqCst);
        self.status()
    }

    pub(crate) fn update(&self, change: impl FnOnce(&mut Value)) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.is_null() {
            *state = json!({"state": "idle"});
        }
        change(&mut state);
    }
}

/// Everything one server holds.
pub struct App {
    token: String,
    port: AtomicU16,
    home: PathBuf,
    state: StateStore,
    data_dir: RwLock<PathBuf>,
    pub console: Console,
    /// Placeholders for names in the log, and the private map behind them.
    pub redactor: Redactor,
    /// Settings of the git processes this server starts.
    pub git: GitOptions,
    pub live: Live,
    pub scope_queries: ScopeQueries,
    pub reduction: ReductionJob,
    pub refactor: RefactorJob,
    pub connections: Connections,
    catalog: Option<kumosql_bq::Catalog>,
    context: Option<kumosql_bq::ExecutionContext>,
    pub started: Instant,
}

impl std::fmt::Debug for App {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("App")
            .field("port", &self.port())
            .field("home", &self.home)
            .field("connections", &self.connections)
            .finish()
    }
}

/// The settings section that remembers a chosen local data folder.
pub const STORAGE_SECTION: &str = "storage";

/// The local data folder for a server started with `home`: the folder chosen in Settings (an
/// absolute path saved in `state.json`), else `home` itself. Where caches, the private name map
/// and saved analyses live.
pub fn resolve_data_folder(home: &Path) -> PathBuf {
    StateStore::at(home.join("state.json"))
        .section_object(STORAGE_SECTION)
        .get("folder")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.to_path_buf())
}

impl App {
    /// A new server state over `home` (created if needed) with a fresh session secret.
    pub fn new(home: &Path, connections: Connections, console: Console) -> Self {
        let _ = std::fs::create_dir_all(home);
        let state = StateStore::at(home.join("state.json"));
        let data_dir = resolve_data_folder(home);
        let redactor = Redactor::new(true);
        redactor.set_data_folder(&data_dir);
        let catalog = connections.bigquery.as_ref().map(|access| {
            kumosql_bq::Catalog::new(
                access.transport.clone(),
                access.tokens.clone(),
                state.clone(),
                kumosql_bq::CatalogOptions::default()
                    .with_cache_path(data_dir.join(kumosql_bq::catalog::CACHE_FILE_NAME)),
            )
        });
        let context = connections.bigquery.as_ref().map(|_| {
            kumosql_bq::ExecutionContext::new(Arc::new(kumosql_bq::ProcessEnv), state.clone())
        });
        App {
            token: crate::http::new_session_token(),
            port: AtomicU16::new(0),
            home: home.to_path_buf(),
            state,
            data_dir: RwLock::new(data_dir),
            console,
            redactor,
            git: GitOptions::default(),
            live: Live::default(),
            scope_queries: ScopeQueries::new(),
            reduction: ReductionJob::new(),
            refactor: RefactorJob::default(),
            connections,
            catalog,
            context,
            started: Instant::now(),
        }
    }

    /// Use these git settings for every git process this server starts.
    pub fn with_git(mut self, git: GitOptions) -> Self {
        self.git = git;
        self
    }

    /// The per-process session secret (kept in memory only).
    pub fn session_token(&self) -> &str {
        &self.token
    }

    pub fn port(&self) -> u16 {
        self.port.load(Ordering::SeqCst)
    }

    pub(crate) fn set_port(&self, port: u16) {
        self.port.store(port, Ordering::SeqCst);
    }

    /// Where `state.json` lives.
    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn state(&self) -> &StateStore {
        &self.state
    }

    /// Where caches, job history and saved analyses live: the chosen data folder, else `home`.
    pub fn data_dir(&self) -> PathBuf {
        self.data_dir
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn set_data_dir(&self, dir: PathBuf) {
        self.redactor.set_data_folder(&dir);
        *self.data_dir.write().unwrap_or_else(|e| e.into_inner()) = dir;
    }

    /// The execution context cached warehouse answers are bound to.
    pub fn context(&self) -> String {
        match &self.context {
            Some(context) => {
                let project = kumosql_bq::catalog::billing_project(&self.state);
                context.execution_context(&project)
            }
            None => OFFLINE_CONTEXT.to_string(),
        }
    }

    /// The settings and caches every module of `kumosql-refactor` reads.
    pub fn workspace(&self) -> Workspace {
        Workspace::with_store(self.state.clone(), Some(self.data_dir()))
            .with_context(self.context())
    }

    /// The BigQuery catalog browser, when BigQuery access was configured.
    pub fn catalog(&self) -> Option<&kumosql_bq::Catalog> {
        self.catalog.as_ref()
    }

    /// Answers for `in_query` conditions from the cache only: nothing ever runs implicitly.
    pub fn cached_values<'a>(&'a self, ws: &'a Workspace) -> QueryValues<'a> {
        QueryValues {
            cache: &self.scope_queries,
            ws,
            executor: None,
        }
    }
}

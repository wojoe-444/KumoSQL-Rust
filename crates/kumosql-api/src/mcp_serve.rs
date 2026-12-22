//! The stdio Model Context Protocol server over local files (`kumosql mcp serve`).
//!
//! [`mcp_serve`] checks every path it is given, then hands the lines of `input` to
//! [`kumosql_mcp::serve`] until `input` closes. The server has no BigQuery connection: a call that
//! asks for a dry run or a warehouse profile is told so.
//!
//! What it touches on the machine: it reads the project, the files named in the options and the
//! KumoSQL data folder (saved profiles, crosswalk and catalog). It never writes inside the
//! project. It writes the index only to [`McpServeOptions::cache_dir`], and a redacted line to
//! `ui.log` in the data folder when a tool fails unexpectedly. A call of `profile_table` or
//! `join_profile` that names a DuckDB database inside the project folder starts the local DuckDB
//! program.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use kumosql_mcp::index::DEFAULT_WAIT_SECONDS;
use kumosql_mcp::{Options, Server, Session, Settings, Source};
use kumosql_pipeline::project_discovery::IgnoreRules;

use crate::parity_analysis::bad_args;
use crate::{
    find_project, load_schema, read_compiled_input, require_dir, require_file, CliError, ErrorKind,
    SemanticPaths, RUN_STACK_BYTES,
};

/// What the server loads and how it answers. Every field is optional: without a project it
/// answers the inline SQL tools and serves the saved data profiles.
#[derive(Debug, Clone, Default)]
pub struct McpServeOptions {
    /// A Dataform project folder, a folder of `.sql` files, or the JSON of
    /// `dataform compile --json`.
    pub project: Option<PathBuf>,
    /// The compiled graph of a project folder.
    pub compiled: Option<PathBuf>,
    /// Table schemas for tables the project does not declare.
    pub schema: Option<PathBuf>,
    /// The deployed columns (an `INFORMATION_SCHEMA.COLUMNS` export) that `deployed_status` and
    /// `check_query` compare with.
    pub schema_snapshot: Option<PathBuf>,
    /// Grains to assume, each `TABLE=COLUMN[,COLUMN...]`.
    pub assume_grain: Vec<String>,
    /// Column descriptions, time zones, units and scales kept outside the project.
    pub column_attributes: Option<PathBuf>,
    /// Folders of Markdown docs that describe tables and columns.
    pub docs: Vec<PathBuf>,
    /// Folders of `.malloy` files.
    pub malloy: Vec<PathBuf>,
    /// Producers and consumers outside the project.
    pub boundary: Option<PathBuf>,
    /// Folders of scheduled job SQL, or job-history exports, loaded as models.
    pub job_sql: Vec<PathBuf>,
    /// A saved asset index for the asset tools.
    pub asset_index: Option<PathBuf>,
    /// How people in job history are shown.
    pub principals: McpPrincipals,
    /// Known-difference rules, files or folders.
    pub rules: Vec<PathBuf>,
    /// Saved reconciliation results, files or folders.
    pub reconcile_results: Vec<PathBuf>,
    /// Contracts that `compare_queries` may rest a proof on.
    pub contracts: McpContracts,
    /// The KumoSQL data folder (default: `KUMOSQL_HOME`, else the platform's).
    pub data_dir: Option<PathBuf>,
    /// The folder of saved data profiles (default: `data-profiles` in the data folder).
    pub profiles_dir: Option<PathBuf>,
    /// Serve the saved data profiles as resources and no tools.
    pub profiles_only: bool,
    /// Save the project index in this folder and replay it at the next start; `None` saves
    /// nothing. It may not be inside the project.
    pub cache_dir: Option<PathBuf>,
    /// Folders of the project that are left out (`ignore` of `kumosql.yaml`).
    pub ignore: Vec<String>,
    /// The generated-file marker (`generated_marker` of `kumosql.yaml`).
    pub generated_marker: Option<String>,
    /// How many header lines are searched for the marker (`generated_header_lines`).
    pub generated_header_lines: Option<usize>,
    /// Scalar SQL functions defined outside the project (see [`crate::RunOptions::functions`]),
    /// read once at the start.
    pub functions: Vec<PathBuf>,
    /// Definitions of views that the project does not define (see [`crate::RunOptions::views`]),
    /// read once at the start.
    pub views: Vec<PathBuf>,
    /// Files with column lineage that the caller states (see
    /// [`crate::RunOptions::known_lineage`]), for the tools that trace columns.
    pub known_lineage: Vec<PathBuf>,
    /// The semantic-layer defaults of the semantic tools (`semantic:` of `kumosql.yaml`).
    pub semantic: SemanticPaths,
}

/// The files and folders beside the project that one [`crate::mcp_call_with_inputs`] reads: the
/// same inputs [`McpServeOptions`] gives the server.
///
/// The data folder (saved data profiles, crosswalk and BigQuery catalog) is read only when
/// `data_dir` or `profiles_dir` is given.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpCallInputs {
    /// The compiled graph of the project folder.
    pub compiled: Option<PathBuf>,
    /// The deployed columns `deployed_status` and `check_query` compare with.
    pub schema_snapshot: Option<PathBuf>,
    /// Grains to assume, each `TABLE=COLUMN[,COLUMN...]`.
    pub assume_grain: Vec<String>,
    /// Column descriptions, time zones, units and scales kept outside the project.
    pub column_attributes: Option<PathBuf>,
    /// Folders of Markdown docs that describe tables and columns.
    pub docs: Vec<PathBuf>,
    /// Folders of `.malloy` files.
    pub malloy: Vec<PathBuf>,
    /// Producers and consumers outside the project.
    pub boundary: Option<PathBuf>,
    /// Folders of scheduled job SQL, or job-history exports, loaded as models.
    pub job_sql: Vec<PathBuf>,
    /// A saved asset index the asset tools answer from, instead of the project's own code.
    pub asset_index: Option<PathBuf>,
    /// How people in job history are shown.
    pub principals: McpPrincipals,
    /// Known-difference rules, files or folders.
    pub rules: Vec<PathBuf>,
    /// Saved reconciliation results, files or folders.
    pub reconcile_results: Vec<PathBuf>,
    /// Contracts that `compare_queries` may rest a proof on.
    pub contracts: McpContracts,
    /// The KumoSQL data folder to read.
    pub data_dir: Option<PathBuf>,
    /// The folder of saved data profiles (default: `data-profiles` in the data folder).
    pub profiles_dir: Option<PathBuf>,
}

impl McpCallInputs {
    /// Whether the call may read the saved profiles, crosswalk and catalog.
    pub(crate) fn reads_data_folder(&self) -> bool {
        self.data_dir.is_some() || self.profiles_dir.is_some()
    }

    /// The server options that describe the same project and inputs.
    pub(crate) fn serve_options(
        &self,
        project: &Path,
        semantic: &SemanticPaths,
    ) -> McpServeOptions {
        McpServeOptions {
            project: Some(project.to_path_buf()),
            compiled: self.compiled.clone(),
            schema: None,
            schema_snapshot: self.schema_snapshot.clone(),
            assume_grain: self.assume_grain.clone(),
            column_attributes: self.column_attributes.clone(),
            docs: self.docs.clone(),
            malloy: self.malloy.clone(),
            boundary: self.boundary.clone(),
            job_sql: self.job_sql.clone(),
            asset_index: self.asset_index.clone(),
            principals: self.principals,
            rules: self.rules.clone(),
            reconcile_results: self.reconcile_results.clone(),
            contracts: self.contracts.clone(),
            data_dir: self.data_dir.clone(),
            profiles_dir: self.profiles_dir.clone(),
            profiles_only: false,
            cache_dir: None,
            ignore: crate::project_scan::configured_ignore(),
            generated_marker: crate::project_scan::configured_generated_marker(),
            generated_header_lines: crate::project_scan::configured_generated_header_lines(),
            functions: crate::project_scan::configured_functions(),
            views: crate::project_scan::configured_views(),
            known_lineage: crate::project_scan::configured_known_lineage(),
            semantic: semantic.clone(),
        }
    }
}

/// A contract manifest for the MCP tools, and the policy its contracts are admitted under.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpContracts {
    /// A contract manifest or a saved facts report, read once at the start.
    pub manifest: Option<PathBuf>,
    /// The policy (default: `contractual`, as for `prove --contracts`).
    pub policy: Option<crate::AdmitPolicy>,
}

impl McpContracts {
    fn bridge(&self) -> Result<Option<Arc<kumosql_contracts::ProverBridge>>, CliError> {
        let Some(path) = &self.manifest else {
            return match self.policy {
                Some(_) => Err(bad_args("--contracts-policy needs --contracts")),
                None => Ok(None),
            };
        };
        let mut set = crate::proofs::load_contracts(path)?;
        let policy = self.policy.unwrap_or(crate::AdmitPolicy::Contractual);
        let evidence = crate::ContractEvidence::default();
        let (policy, context) = evidence.admission(&mut set, policy, None, None)?;
        let bridge = kumosql_contracts::ProverBridge::from_contracts(&set, policy, &context);
        Ok(Some(Arc::new(bridge)))
    }
}

/// How people in job history are shown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
pub enum McpPrincipals {
    /// As written in the job history.
    Show,
    /// As stable pseudonyms.
    #[default]
    Redact,
    /// Left out.
    Hide,
}

impl McpPrincipals {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Show => "show",
            Self::Redact => "redact",
            Self::Hide => "hide",
        }
    }
}

/// The folder [`McpServeOptions::cache_dir`] is by default when the caller wants a saved index.
pub fn mcp_cache_dir() -> PathBuf {
    kumosql_mcp::cache::default_dir()
}

/// The session `options` describe, checked but not started: nothing of the project is loaded yet.
fn session(options: &McpServeOptions) -> Result<Arc<Session>, CliError> {
    let (settings, load, inputs) = session_parts(options)?;
    Ok(Session::with_inputs(settings, load, inputs))
}

/// What [`session`] is made of, with every path checked.
pub(crate) fn session_parts(
    options: &McpServeOptions,
) -> Result<(Settings, Options, kumosql_mcp::Inputs), CliError> {
    for (path, role) in [
        (&options.schema_snapshot, "schema snapshot"),
        (&options.column_attributes, "column attributes file"),
        (&options.boundary, "boundary file"),
        (&options.asset_index, "asset index"),
    ] {
        if let Some(path) = path {
            require_file(path, role)?;
        }
    }
    for (paths, role) in [
        (&options.job_sql, "job SQL path"),
        (&options.rules, "rules path"),
        (&options.reconcile_results, "reconcile results path"),
    ] {
        for path in paths {
            crate::saved_assets::require_path(path, role)?;
        }
    }
    for (paths, role) in [
        (&options.docs, "docs folder"),
        (&options.malloy, "Malloy folder"),
    ] {
        for path in paths {
            require_dir(path, role)?;
        }
    }
    load_schema(options.schema.as_deref())?;
    let assume_grain = kumosql_mcp::parse_assumed_grain(&options.assume_grain)
        .map_err(|_| bad_args("write an assumed grain as TABLE=COLUMN[,COLUMN...]"))?;
    let rules =
        IgnoreRules::new(&options.ignore).map_err(|m| CliError::new(ErrorKind::BadInput, m))?;

    let (source, ignore) = match &options.project {
        None => {
            if options.compiled.is_some() {
                return Err(bad_args(
                    "a compiled graph needs the project folder it is for",
                ));
            }
            (None, rules)
        }
        Some(graph) if graph.is_file() => {
            if options.compiled.is_some() {
                return Err(bad_args(
                    "give the project folder with a compiled graph, or the graph alone as the project",
                ));
            }
            read_compiled_input(graph)?;
            (Some(Source::Compiled(graph.clone())), rules)
        }
        Some(folder) => {
            let found = find_project(folder, &options.ignore)?;
            let folder = if found.folder.is_empty() {
                folder.clone()
            } else {
                folder.join(&found.folder)
            };
            if let Some(graph) = &options.compiled {
                read_compiled_input(graph)?;
            }
            (Some(Source::Folder(folder)), rules.under(&found.folder))
        }
    };
    let root = source.as_ref().map(Source::folder);
    if let (Some(cache), Some(project)) = (&options.cache_dir, &options.project) {
        let project = if project.is_file() {
            root.as_deref().unwrap_or(project)
        } else {
            project
        };
        if kumosql_mcp::cache::is_inside(cache, project) {
            return Err(bad_args(
                "the cache folder is inside the project folder; give a folder outside it with --cache-dir, or use --no-cache",
            ));
        }
    }

    // The folders the semantic tools' path arguments may name files in: the project as given.
    let mut inputs = crate::mcp_semantic_inputs(
        options.project.as_deref().unwrap_or(Path::new("")),
        &options.semantic,
    );
    inputs.semantic.roots = root.iter().cloned().collect();
    if let Some(project) = options.project.as_ref().filter(|p| p.is_dir()) {
        inputs.semantic.roots.push(project.clone());
    }
    inputs.job_sql = options.job_sql.clone();
    inputs.asset_index = options.asset_index.clone();
    inputs.boundary = options.boundary.clone();
    inputs.principals = options.principals.as_str().into();
    inputs.rules = options.rules.clone();
    inputs.reconcile_results = options.reconcile_results.clone();
    inputs.contracts = options.contracts.bridge()?;
    inputs.data_dir = options.data_dir.clone();
    let profiles_dir = options
        .profiles_dir
        .clone()
        .unwrap_or_else(|| match &options.data_dir {
            Some(dir) => dir.join("data-profiles"),
            None => kumosql_mcp::default_profiles_dir(),
        });
    let settings = Settings {
        root,
        profiles_dir,
        assume_grain,
        schema_snapshot: options.schema_snapshot.clone(),
        docs: options.docs.clone(),
        malloy: options.malloy.clone(),
        warehouse: None,
        duckdb_cli: None,
    };
    let load = Options {
        source,
        source_schema: options.schema.clone(),
        column_attributes: options.column_attributes.clone(),
        compiled_graph: options.compiled.clone(),
        ignore,
        generated_marker: options.generated_marker.clone(),
        generated_header_lines: options.generated_header_lines,
        functions: crate::script_lineage::load_functions(&options.functions)?,
        views: crate::script_lineage::load_views(&options.views)?,
        known_lineage: crate::script_lineage::load_known_lineage(&options.known_lineage)?,
        cache_dir: options.cache_dir.clone(),
        no_cache: options.cache_dir.is_none(),
        refresh_interval: Duration::ZERO,
        warm_wait: Duration::from_secs_f64(DEFAULT_WAIT_SECONDS),
    };
    Ok((settings, load, inputs))
}

/// Serve MCP over `input` and `output` until `input` closes: one JSON-RPC message per line each
/// way, progress on stderr. An error before the first message is an input error and leaves
/// `output` untouched.
pub fn mcp_serve(
    options: &McpServeOptions,
    input: impl BufRead + Send,
    output: impl Write + Send,
) -> Result<(), CliError> {
    let session = session(options)?;
    let server = if options.profiles_only {
        Server::profiles_only(session.clone())
    } else {
        Server::new(session.clone())
    };
    if !options.profiles_only {
        session.start();
    }
    // Tools parse on the thread that serves them, and parsing recurses as deeply as the SQL nests.
    let served = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("kumosql-mcp".into())
            .stack_size(RUN_STACK_BYTES)
            .spawn_scoped(scope, || kumosql_mcp::serve(&server, input, output))
            .map(|handle| handle.join())
    });
    match served {
        Ok(Ok(Ok(()))) => Ok(()),
        // The client went away: there is nobody left to answer.
        Ok(Ok(Err(e))) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Ok(Ok(Err(_))) => Err(CliError::new(
            ErrorKind::NotReadable,
            "the connection to the MCP client failed",
        )),
        Ok(Err(_)) | Err(_) => Err(CliError::new(
            ErrorKind::Internal,
            "the MCP server stopped unexpectedly",
        )),
    }
}

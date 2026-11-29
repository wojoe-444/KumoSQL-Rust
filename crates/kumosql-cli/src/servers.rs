//! Long-running commands: `ui` (the local browser UI), `smoke` (its offline end-to-end check),
//! `mcp` (the agent-facing MCP server) and `profile-mcp` (saved data profiles as MCP resources).

use std::io::{BufReader, BufWriter};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::Args;

use crate::common::{fail, warehouse, Failure, OrFail, Outcome, GATE, OK};

// ---------------------------------------------------------------------------------- ui

#[derive(Args, Debug)]
pub struct UiArgs {
    /// Local port; 0 picks a free one (see --print-port).
    #[arg(long, default_value_t = kumosql_ui::DEFAULT_PORT)]
    pub port: u16,
    /// Print `PORT <number>` as the first line of standard output once the server is bound.
    #[arg(long)]
    pub print_port: bool,
    /// Stop when standard input reaches end of file, so the UI ends with the program that started it.
    #[arg(long)]
    pub exit_on_stdin_close: bool,
    /// Print the URL without opening a browser.
    #[arg(long)]
    pub no_browser: bool,
    /// Show every request in the console (they are always written to ui.log).
    #[arg(long)]
    pub verbose: bool,
    /// Load a Dataform or SQL folder into the query graph page (read only).
    #[arg(long, value_name = "DIR", conflicts_with = "git")]
    pub project: Option<PathBuf>,
    /// Load a Dataform repository through the local git CLI.
    #[arg(long, value_name = "URL")]
    pub git: Option<String>,
    /// With --git (or --diagnose-repo): the branch to load (default: the remote's default branch).
    #[arg(long)]
    pub branch: Option<String>,
    /// With --git: fetch the latest commit instead of reusing the cached clone.
    #[arg(long)]
    pub refresh: bool,
    /// Load a BigQuery job-history export (JSON, JSON lines or CSV) for the cost page; needs --project or --git.
    #[arg(long, value_name = "FILE")]
    pub jobs: Option<PathBuf>,
    /// With --project: a job folder (SQL scripts plus a jobs.yaml manifest) or a job-history export whose statements are loaded as models beside the project, so lineage continues into the scheduled jobs. Repeatable; read only, never run.
    #[arg(long = "job-sql", value_name = "PATH")]
    pub job_sql: Vec<PathBuf>,
    /// Folder for state.json, caches and ui.log (default: the KumoSQL data folder).
    #[arg(long, value_name = "DIR")]
    pub home: Option<PathBuf>,
    /// Never contact BigQuery or GitHub, even when a page asks.
    #[arg(long)]
    pub offline: bool,
    /// Load a repository once and print a report of every git call (for bug reports); does not start the server. Names in the report are placeholders (repo#1); see --lookup.
    #[arg(long, value_name = "URL")]
    pub diagnose_repo: Option<String>,
    /// Log real repository, branch and folder names instead of placeholders such as repo#1 (local debugging only; never paste such a log). Credentials are still removed, and the diagnostics report and --diagnose-repo stay redacted. Also set by KUMOSQL_NO_REDACT=1.
    #[arg(long)]
    pub no_redact: bool,
    /// Print the real name behind a placeholder from a log or report, for example repo#1 or model#417 (read from the private map in the local data folder); does not start the server. Exit 1 when none is saved.
    #[arg(long, value_name = "PLACEHOLDER")]
    pub lookup: Option<String>,
}

pub fn ui(args: &UiArgs) -> Outcome {
    // --lookup and --diagnose-repo answer and return before anything else is checked or started
    if let Some(placeholder) = &args.lookup {
        let (text, found) = kumosql_ui::diagnose::lookup_report(placeholder, args.home.as_deref());
        println!("{text}");
        return Ok(if found { OK } else { 1 });
    }
    if let Some(url) = &args.diagnose_repo {
        println!(
            "{}",
            kumosql_ui::diagnose::diagnose_repo(url, args.branch.as_deref(), args.home.as_deref())
        );
        return Ok(OK);
    }
    if (args.branch.is_some() || args.refresh) && args.git.is_none() {
        return Err(fail("--branch and --refresh need --git"));
    }
    if args.jobs.is_some() && args.project.is_none() && args.git.is_none() {
        return Err(fail("--jobs needs --project or --git"));
    }
    check_job_sql(
        &args.job_sql,
        args.project.is_some(),
        "--job-sql needs --project",
    )?;
    let mut options = if args.offline {
        kumosql_ui::UiOptions::with_connections(kumosql_ui::Connections::offline())
    } else {
        kumosql_ui::UiOptions::default()
    };
    options.port = args.port;
    options.print_port = args.print_port;
    options.exit_on_stdin_close = args.exit_on_stdin_close;
    options.no_browser = args.no_browser;
    options.verbose = args.verbose;
    options.project = args.project.clone();
    options.git = args.git.clone();
    options.branch = args.branch.clone();
    options.refresh = args.refresh;
    options.jobs = args.jobs.clone();
    options.job_sql = args.job_sql.clone();
    options.home = args.home.clone();
    options.no_redact = args.no_redact || kumosql_ui::redact::no_redact_from_env();
    kumosql_ui::run(options).map_err(|e| fail(format!("ui: {e}")))?;
    Ok(OK)
}

/// Fail at start, not as a gap in every answer: `--job-sql` needs a project, and each job folder or
/// history must load.
fn check_job_sql(paths: &[PathBuf], has_project: bool, needs: &str) -> Result<(), Failure> {
    if paths.is_empty() {
        return Ok(());
    }
    if !has_project {
        return Err(fail(needs));
    }
    for path in paths {
        kumosql_pipeline::job_sql::load_job_sql(path)
            .map_err(|e| fail(format!("--job-sql: {e}")))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------- smoke

#[derive(Args, Debug)]
pub struct SmokeArgs {
    /// Connect this Dataform repository (https URL or a local path) instead of the built-in fixture; needs the local git CLI. Also read from KUMOSQL_SMOKE_REPO.
    #[arg(long)]
    pub repo: Option<String>,
    /// Branch to load (default: the remote's default branch).
    #[arg(long)]
    pub branch: Option<String>,
    /// Scratch folder for the data folder and the report (default: a new temporary folder).
    #[arg(long, value_name = "DIR")]
    pub work_dir: Option<PathBuf>,
    /// Keep a temporary work folder instead of deleting it.
    #[arg(long)]
    pub keep: bool,
    /// Seconds to wait for loading and the background analysis.
    #[arg(long, default_value_t = 900.0, value_name = "SECONDS")]
    pub timeout: f64,
    /// Fail if the graph has fewer nodes than this (default: the fixture's own count).
    #[arg(long)]
    pub min_nodes: Option<usize>,
    /// Fail if the graph has nodes in this dataset (empty to disable).
    #[arg(long)]
    pub forbid_dataset: Option<String>,
    /// Skip restarting the server to check what must survive a restart.
    #[arg(long)]
    pub no_second_start: bool,
    /// Seconds the saved project may take to appear after restart.
    #[arg(long, default_value = "20", value_name = "SECONDS", value_parser = positive_seconds)]
    pub second_start_limit: Duration,
    /// Do not print one line per step.
    #[arg(long)]
    pub quiet: bool,
    /// Drive a real, already installed browser through every page: auto (Edge, then Chrome, then Chromium), msedge, chrome or chromium. Without --browser or --browser-path the test runs offline with no browser.
    #[arg(long, value_name = "NAME", value_parser = ["auto", "msedge", "chrome", "chromium"])]
    pub browser: Option<String>,
    /// Drive this Chromium-based browser executable (implies a browser run; overrides --browser). Also read from KUMOSQL_SMOKE_BROWSER_PATH.
    #[arg(long, value_name = "PATH")]
    pub browser_path: Option<PathBuf>,
    /// Run without a browser, even when --browser, --browser-path or KUMOSQL_SMOKE_BROWSER_PATH ask for one.
    #[arg(long)]
    pub no_browser: bool,
    /// Seconds each page, and each wait inside it, may take in the browser.
    #[arg(long, default_value = "90", value_name = "SECONDS", value_parser = positive_seconds)]
    pub page_timeout: Duration,
    /// Do not block SSH during the test (default: blocked, like a locked-down laptop; the block applies to this test's git calls only).
    #[arg(long)]
    pub allow_ssh: bool,
}

fn positive_seconds(text: &str) -> Result<Duration, String> {
    text.parse::<f64>()
        .ok()
        .and_then(|value| Duration::try_from_secs_f64(value).ok())
        .filter(|value| !value.is_zero())
        .ok_or_else(|| "expected a finite, positive number of seconds".to_string())
}

/// Which browser, if any: --no-browser wins; then --browser-path (or KUMOSQL_SMOKE_BROWSER_PATH),
/// then --browser; with none of them the test is the offline one with no browser.
fn smoke_browser(args: &SmokeArgs) -> Result<kumosql_ui::BrowserMode, Failure> {
    use kumosql_ui::BrowserMode;
    if args.no_browser {
        return Ok(BrowserMode::Off);
    }
    let path = args.browser_path.clone().or_else(|| {
        std::env::var_os("KUMOSQL_SMOKE_BROWSER_PATH")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
    });
    if let Some(path) = path {
        return Ok(BrowserMode::Path(path));
    }
    match &args.browser {
        Some(name) => BrowserMode::parse(name)
            .ok_or_else(|| fail(format!("--browser: unknown browser {name:?}"))),
        None => Ok(BrowserMode::Off),
    }
}

pub fn smoke(args: &SmokeArgs) -> Outcome {
    let repo = args.repo.clone().or_else(|| {
        std::env::var("KUMOSQL_SMOKE_REPO")
            .ok()
            .filter(|r| !r.trim().is_empty())
    });
    if args.branch.is_some() && repo.is_none() {
        return Err(fail("--branch needs --repo (or KUMOSQL_SMOKE_REPO)"));
    }
    let browser = smoke_browser(args)?;
    let mut options = kumosql_ui::SmokeOptions {
        work_dir: args.work_dir.clone(),
        keep: args.keep,
        repo,
        branch: args.branch.clone(),
        timeout: Duration::from_secs_f64(args.timeout.max(1.0)),
        min_nodes: args.min_nodes,
        second_start: !args.no_second_start,
        second_start_limit: args.second_start_limit,
        print: !args.quiet,
        browser,
        page_timeout: args.page_timeout,
        allow_ssh: args.allow_ssh,
        ..kumosql_ui::SmokeOptions::default()
    };
    if let Some(dataset) = &args.forbid_dataset {
        options.forbid_dataset = dataset.clone();
    }
    let report = kumosql_ui::smoke::run(&options);
    // without --quiet the smoke test prints every step and its verdict itself
    if args.quiet {
        println!(
            "SMOKE TEST {}",
            if report.ok() { "PASSED" } else { "FAILED" }
        );
    }
    for step in report.failures() {
        eprintln!("failed: {}", step.name);
    }
    Ok(if report.ok() { OK } else { GATE })
}

// ---------------------------------------------------------------------------------- mcp

#[derive(Args, Debug)]
pub struct McpArgs {
    /// Dataform project root, folder of .sql files, or compiled graph JSON (without it only saved data profiles are served).
    pub root: Option<PathBuf>,
    /// Instead of a folder: load the specified Dataform Git repository.
    #[arg(long, value_name = "URL", conflicts_with = "root")]
    pub git: Option<String>,
    /// With --git: the branch to load.
    #[arg(long, requires = "git")]
    pub branch: Option<String>,
    /// With --git: fetch the latest commit instead of reusing the cached clone.
    #[arg(long, requires = "git")]
    pub refresh: bool,
    /// JSON mapping of source tables to columns, e.g. {"p.d.t": {"id": "INT64"}}.
    #[arg(long, value_name = "FILE")]
    pub source_schema: Option<PathBuf>,
    /// Column types of the project's tables, one row per column in INFORMATION_SCHEMA.COLUMNS shape (CSV or JSON lines). Only read.
    #[arg(long, value_name = "FILE")]
    pub schema_snapshot: Option<PathBuf>,
    /// Declare which columns identify a row of a table (TABLE=COL[,COL]); repeatable. Shown as declared, never derived.
    #[arg(long = "assume-grain", value_name = "TABLE=COLUMN[,COLUMN]")]
    pub assume_grain: Vec<String>,
    /// JSON or YAML file of declared column facts (description, timezone, unit, scale). Read only.
    #[arg(long, value_name = "FILE")]
    pub column_attributes: Option<PathBuf>,
    /// Folder of Markdown docs (primary keys and column descriptions); read only, repeatable.
    #[arg(long, value_name = "DIR")]
    pub docs: Vec<PathBuf>,
    /// Folder of Malloy files whose source primary_key states the grain of its table; read only, repeatable.
    #[arg(long, value_name = "DIR")]
    pub malloy: Vec<PathBuf>,
    /// YAML or JSON with the producers and consumers outside the project. Only read.
    #[arg(long, value_name = "FILE")]
    pub boundary: Option<PathBuf>,
    /// A job folder (one SQL script per scheduled job plus a jobs.yaml manifest) or a BigQuery job-history export (JSON, JSON lines or CSV): its statements are loaded as models beside the project, so lineage continues from a declaration into the job step that writes its table. Repeatable. Nothing is contacted.
    #[arg(long = "job-sql", value_name = "PATH")]
    pub job_sql: Vec<PathBuf>,
    /// When the BigQuery schema lookup is on (KUMOSQL_SCHEMA_FETCH=1 or Settings), also ask INFORMATION_SCHEMA.VIEWS (a billed query, under the byte cap) for the views the free tables.get call could not define.
    #[arg(long)]
    pub fetch_views_billed: bool,
    /// The asset index file built by kumosql assets ingest (read only): writers, readers, freshness, owner, where_defined and references answer from it, even with no project given.
    #[arg(long, value_name = "FILE")]
    pub asset_index: Option<PathBuf>,
    /// How job-history principals appear in answers (redact: people as pseudonyms with their domain, service accounts in full; show: as stored in the index; hide: counts by project only).
    #[arg(long, default_value = "redact", value_parser = ["show", "redact", "hide"])]
    pub principals: String,
    /// A known-difference rules file of kumosql reconcile (.yml, .yaml, .json), or a folder of them, for rules_list and crosswalk_lookup. Repeatable; read again on every call, never written.
    #[arg(long, value_name = "PATH")]
    pub rules: Vec<PathBuf>,
    /// A result of kumosql reconcile or rules check saved with -o FILE (.json), or a folder of them, for reconcile_summary. Repeatable; read again on every call, never written, and nothing is run.
    #[arg(long, value_name = "PATH")]
    pub reconcile_results: Vec<PathBuf>,
    /// Folder of saved data profiles (default: data-profiles in the KumoSQL data folder).
    #[arg(long, value_name = "DIR")]
    pub profiles: Option<PathBuf>,
    /// Folder where the analysed index is saved so the next start is warm (default: the per-user cache folder, which follows KUMOSQL_HOME; never inside the project).
    #[arg(long, value_name = "DIR")]
    pub cache_dir: Option<PathBuf>,
    /// Analyse cold every time: do not read, save or reuse the analysed index (not even in memory after an edit); 'index warming, N% done' still reports progress.
    #[arg(long)]
    pub no_cache: bool,
    /// Look for edited project files at most this often (0: on every call).
    #[arg(long, default_value_t = 0.0, value_name = "SECONDS")]
    pub refresh_interval: f64,
    /// How long a call waits for the index before answering 'index warming'.
    #[arg(long, default_value_t = kumosql_mcp::index::DEFAULT_WAIT_SECONDS, value_name = "SECONDS")]
    pub warm_wait: f64,
    /// Never reach BigQuery, even when a call asks for a dry run (those parts answer 'not checked').
    #[arg(long)]
    pub offline: bool,
    /// The DuckDB command-line program that profile_table and join_profile run for a database inside the project folder (default: KUMOSQL_DUCKDB_CLI, else duckdb on PATH; nothing starts it unless a call names a database).
    #[arg(long, value_name = "PATH")]
    pub duckdb_cli: Option<PathBuf>,
}

fn mcp_warehouse(offline: bool) -> Option<Arc<kumosql_mcp::Warehouse>> {
    if offline {
        return None;
    }
    match warehouse(None) {
        Ok(w) => Some(Arc::new(w)),
        Err(e) => {
            kumosql_mcp::log(&format!("{}; dry runs answer 'not checked'", e.message));
            None
        }
    }
}

fn serve(server: &kumosql_mcp::Server) -> Outcome {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    kumosql_mcp::serve(
        server,
        BufReader::new(stdin.lock()),
        BufWriter::new(stdout.lock()),
    )
    .map_err(|e| fail(format!("mcp: {e}")))?;
    Ok(OK)
}

pub fn mcp(args: &McpArgs) -> Outcome {
    use kumosql_mcp::{Inputs, Options, Server, Session, Settings, Source};
    let assume_grain = kumosql_mcp::parse_assumed_grain(&args.assume_grain)
        .map_err(|e| fail(format!("--assume-grain: {e}")))?;
    if let Some(path) = &args.schema_snapshot {
        // fail at start, not as a silent gap in every answer
        kumosql_types::check_schema_snapshot(path, 50)
            .map_err(|e| fail(format!("--schema-snapshot: {e}")))?;
    }
    if let Some(root) = &args.root {
        if !root.exists() {
            return Err(fail(format!("no such project: {}", root.display())));
        }
    }
    // bad --asset-index, --job-sql, --rules and --reconcile-results inputs fail at start too
    if let Some(path) = &args.asset_index {
        kumosql_assets::asset_index::AssetIndex::open_read_only(path)
            .map_err(|e| fail(format!("--asset-index: {e}")))?;
    }
    if let Some(path) = &args.boundary {
        kumosql_pipeline::boundary::read_boundary_file(path).or_fail("--boundary")?;
    }
    check_job_sql(
        &args.job_sql,
        args.root.is_some() || args.git.is_some(),
        "--job-sql needs a project",
    )?;
    if let Some(problem) =
        kumosql_mcp::tools::reconcile::start_problem(&args.rules, &args.reconcile_results)
    {
        return Err(fail(problem));
    }
    let source = if let Some(url) = &args.git {
        use kumosql_pipeline::git_repo;
        let remote = git_repo::parse_remote(url).or_fail("--git")?;
        let branch = git_repo::parse_branch(args.branch.as_deref()).or_fail("--branch")?;
        let path = git_repo::sync(&remote, branch.as_deref(), args.refresh).or_fail("--git")?;
        let commit = git_repo::git(&["rev-parse", "--verify", "HEAD"], Some(&path), None)
            .or_fail("--git")?;
        let commit = String::from_utf8(commit).or_fail("--git")?;
        Some(Source::Git {
            path,
            commit: commit.trim().to_owned(),
        })
    } else {
        args.root.as_deref().map(Source::from_path)
    };
    let settings = Settings {
        root: source.as_ref().map(Source::folder),
        profiles_dir: args
            .profiles
            .clone()
            .unwrap_or_else(kumosql_mcp::default_profiles_dir),
        assume_grain,
        schema_snapshot: args.schema_snapshot.clone(),
        docs: args.docs.clone(),
        malloy: args.malloy.clone(),
        warehouse: mcp_warehouse(args.offline),
        duckdb_cli: args.duckdb_cli.clone(),
    };
    let options = Options {
        source,
        source_schema: args.source_schema.clone(),
        column_attributes: args.column_attributes.clone(),
        cache_dir: args.cache_dir.clone(),
        no_cache: args.no_cache,
        refresh_interval: Duration::from_secs_f64(args.refresh_interval.max(0.0)),
        warm_wait: Duration::from_secs_f64(args.warm_wait.max(0.0)),
    };
    let inputs = Inputs {
        job_sql: args.job_sql.clone(),
        fetch_views_billed: args.fetch_views_billed,
        asset_index: args.asset_index.clone(),
        boundary: args.boundary.clone(),
        principals: args.principals.clone(),
        rules: args.rules.clone(),
        reconcile_results: args.reconcile_results.clone(),
        data_dir: Some(kumosql_core::paths::data_dir()),
    };
    let session = Session::with_inputs(settings, options, inputs);
    let server = Server::new(session.clone());
    // build the index in the background so `initialize` answers at once
    session.start();
    serve(&server)
}

// ---------------------------------------------------------------------------------- profile-mcp

#[derive(Args, Debug)]
pub struct ProfileMcpArgs {
    /// Folder of saved profiles (default: data-profiles in the KumoSQL data folder).
    #[arg(long, value_name = "DIR")]
    pub profiles: Option<PathBuf>,
}

pub fn profile_mcp(args: &ProfileMcpArgs) -> Outcome {
    use kumosql_mcp::{Options, Server, Session, Settings};
    let settings = Settings {
        profiles_dir: args
            .profiles
            .clone()
            .unwrap_or_else(kumosql_mcp::default_profiles_dir),
        ..Settings::default()
    };
    let session = Session::new(settings, Options::default());
    let server = Server::profiles_only(session);
    serve(&server)
}

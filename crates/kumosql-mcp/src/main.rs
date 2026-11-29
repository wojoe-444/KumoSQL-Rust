//! `kumosql-mcp PROJECT`: the agent-facing MCP server over stdio.
//!
//! Register it with an MCP client as the command `kumosql-mcp /path/to/project`. Messages are
//! JSON-RPC 2.0, one per line; progress logs go to stderr, never stdout. `initialize` is answered at
//! once and the project is analysed in the background. Without a project only the saved data
//! profiles are served (and, with `--asset-index FILE`, the asset-index questions);
//! `--profiles-only` is the resources-only `profile-mcp` server. Bad `--asset-index`, `--job-sql`,
//! `--rules` and `--reconcile-results` inputs fail at start, not as a gap in every answer.

use std::io::{BufReader, BufWriter};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use kumosql_mcp::{index, Inputs, Options, Server, Session, Settings, Source};

#[derive(Parser, Debug)]
#[command(
    name = "kumosql-mcp",
    version,
    about = "Answer questions about a Dataform project over stdio as a read-only MCP server (bounded answers, no network unless asked)"
)]
struct Cli {
    /// Dataform project root, folder of .sql files, or compiled graph JSON (without it only saved data profiles are served).
    root: Option<PathBuf>,
    /// JSON mapping of source tables to columns, e.g. {"p.d.t": {"id": "INT64"}}.
    #[arg(long)]
    source_schema: Option<PathBuf>,
    /// Column types of the project's tables, one row per column in INFORMATION_SCHEMA.COLUMNS shape (CSV or JSON lines). Only read.
    #[arg(long)]
    schema_snapshot: Option<PathBuf>,
    /// Declare which columns identify a row of a table (TABLE=COL[,COL]); repeatable. Shown as declared, never derived.
    #[arg(long = "assume-grain", value_name = "TABLE=COLUMN[,COLUMN]")]
    assume_grain: Vec<String>,
    /// JSON or YAML file of declared column facts (description, timezone, unit, scale). Read-only.
    #[arg(long)]
    column_attributes: Option<PathBuf>,
    /// Folder of Markdown docs (primary keys and column descriptions); read-only, repeatable.
    #[arg(long)]
    docs: Vec<PathBuf>,
    /// Folder of Malloy files whose source primary_key states the grain of its table; read-only, repeatable.
    #[arg(long)]
    malloy: Vec<PathBuf>,
    /// YAML or JSON with the producers and consumers outside the project. Read only.
    #[arg(long, value_name = "FILE")]
    boundary: Option<PathBuf>,
    /// A job folder (one SQL script per scheduled job plus a jobs.yaml manifest) or a BigQuery job-history export (JSON, JSON lines or CSV): its statements are loaded as models beside the project, so lineage continues from a declaration into the job step that writes its table. Repeatable. Nothing is contacted.
    #[arg(long = "job-sql", value_name = "PATH")]
    job_sql: Vec<PathBuf>,
    /// When the BigQuery schema lookup is on (KUMOSQL_SCHEMA_FETCH=1 or Settings), also ask INFORMATION_SCHEMA.VIEWS (a billed query, under the byte cap) for the views the free tables.get call could not define.
    #[arg(long)]
    fetch_views_billed: bool,
    /// The asset index file built by kumosql assets ingest (read-only): writers, readers, freshness, owner, where_defined and references answer from it, even with no project given.
    #[arg(long, value_name = "FILE")]
    asset_index: Option<PathBuf>,
    /// How job-history principals appear in answers (redact: people as pseudonyms with their domain, service accounts in full; show: as stored in the index; hide: counts by project only).
    #[arg(long, default_value = "redact", value_parser = ["show", "redact", "hide"])]
    principals: String,
    /// A known-difference rules file of kumosql reconcile (.yml, .yaml, .json), or a folder of them, for rules_list and crosswalk_lookup. Repeatable; read again on every call, never written.
    #[arg(long, value_name = "PATH")]
    rules: Vec<PathBuf>,
    /// A result of kumosql reconcile or rules check saved with -o FILE (.json), or a folder of them, for reconcile_summary. Repeatable; read again on every call, never written, and nothing is run.
    #[arg(long, value_name = "PATH")]
    reconcile_results: Vec<PathBuf>,
    /// Folder of saved data profiles (default: data-profiles in the KumoSQL data folder).
    #[arg(long)]
    profiles: Option<PathBuf>,
    /// Folder where the analysed index is saved so the next start is warm (default: the per-user cache folder; never inside the project).
    #[arg(long)]
    cache_dir: Option<PathBuf>,
    /// Analyse cold every time: do not read, save or reuse the analysed index (not even in memory after an edit); 'index warming, N% done' still reports progress.
    #[arg(long)]
    no_cache: bool,
    /// Look for edited project files at most this often (default 0: on every call).
    #[arg(long, default_value_t = 0.0, value_name = "SECONDS")]
    refresh_interval: f64,
    /// How long a call waits for the index before answering 'index warming'.
    #[arg(long, default_value_t = index::DEFAULT_WAIT_SECONDS, value_name = "SECONDS")]
    warm_wait: f64,
    /// Never reach BigQuery, even when a call asks for a dry run (those parts answer 'not checked').
    #[arg(long)]
    offline: bool,
    /// The DuckDB command-line program that profile_table and join_profile run for a database inside the project folder (default: KUMOSQL_DUCKDB_CLI, else duckdb on PATH; nothing starts it unless a call names a database).
    #[arg(long, value_name = "PATH")]
    duckdb_cli: Option<PathBuf>,
    /// Serve only the saved data profiles as resources (the profile-mcp server).
    #[arg(long)]
    profiles_only: bool,
}

#[cfg(feature = "bigquery")]
fn warehouse() -> Option<Arc<kumosql_mcp::Warehouse>> {
    let transport: Arc<dyn kumosql_bq::BqTransport> = match kumosql_bq::ReqwestTransport::new() {
        Ok(t) => Arc::new(t),
        Err(e) => {
            kumosql_mcp::log(&format!(
                "BigQuery transport unavailable ({e}); dry runs answer 'not checked'"
            ));
            return None;
        }
    };
    let auth = kumosql_bq::Authenticator::new(transport.clone());
    let state = kumosql_bq::StateStore::default_location();
    let cap = kumosql_bq::settings::max_bytes_billed(&state);
    let mut warehouse = kumosql_mcp::Warehouse::new(transport, Arc::new(auth), cap);
    let location = kumosql_bq::settings::execution_location(&state);
    if !location.trim().is_empty() {
        warehouse.location = Some(location);
    }
    Some(Arc::new(warehouse))
}

#[cfg(not(feature = "bigquery"))]
fn warehouse() -> Option<Arc<kumosql_mcp::Warehouse>> {
    None
}

fn main() {
    let cli = Cli::parse();
    let assume_grain = match kumosql_mcp::parse_assumed_grain(&cli.assume_grain) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("kumosql-mcp: --assume-grain: {e}");
            std::process::exit(2);
        }
    };
    if let Some(path) = &cli.schema_snapshot {
        // fail at start, not as a silent gap in every answer
        if let Err(e) = kumosql_types::check_schema_snapshot(path, 50) {
            eprintln!("kumosql-mcp: --schema-snapshot: {e}");
            std::process::exit(2);
        }
    }
    if let Some(root) = &cli.root {
        if !root.exists() {
            eprintln!("kumosql-mcp: no such project: {}", root.display());
            std::process::exit(2);
        }
    }
    // fail at start, not as a gap in every answer
    if let Some(path) = &cli.asset_index {
        if let Err(e) = kumosql_assets::asset_index::AssetIndex::open_read_only(path) {
            eprintln!("kumosql-mcp: --asset-index: {e}");
            std::process::exit(2);
        }
    }
    if let Some(path) = &cli.boundary {
        if let Err(error) = kumosql_pipeline::boundary::read_boundary_file(path) {
            eprintln!("kumosql-mcp: --boundary: {error}");
            std::process::exit(2);
        }
    }
    if !cli.job_sql.is_empty() {
        if cli.root.is_none() {
            eprintln!("kumosql-mcp: --job-sql needs a project");
            std::process::exit(2);
        }
        for path in &cli.job_sql {
            if let Err(e) = kumosql_pipeline::job_sql::load_job_sql(path) {
                eprintln!("kumosql-mcp: --job-sql: {e}");
                std::process::exit(2);
            }
        }
    }
    if let Some(problem) =
        kumosql_mcp::tools::reconcile::start_problem(&cli.rules, &cli.reconcile_results)
    {
        eprintln!("kumosql-mcp: {problem}");
        std::process::exit(2);
    }
    let source = cli.root.as_deref().map(Source::from_path);
    let settings = Settings {
        root: source.as_ref().map(Source::folder),
        profiles_dir: cli
            .profiles
            .clone()
            .unwrap_or_else(kumosql_mcp::default_profiles_dir),
        assume_grain,
        schema_snapshot: cli.schema_snapshot.clone(),
        docs: cli.docs.clone(),
        malloy: cli.malloy.clone(),
        warehouse: if cli.offline { None } else { warehouse() },
        duckdb_cli: cli.duckdb_cli.clone(),
    };
    let options = Options {
        source,
        source_schema: cli.source_schema.clone(),
        column_attributes: cli.column_attributes.clone(),
        cache_dir: cli.cache_dir.clone(),
        no_cache: cli.no_cache,
        refresh_interval: Duration::from_secs_f64(cli.refresh_interval.max(0.0)),
        warm_wait: Duration::from_secs_f64(cli.warm_wait.max(0.0)),
    };
    let inputs = Inputs {
        job_sql: cli.job_sql.clone(),
        fetch_views_billed: cli.fetch_views_billed,
        asset_index: cli.asset_index.clone(),
        boundary: cli.boundary.clone(),
        principals: cli.principals.clone(),
        rules: cli.rules.clone(),
        reconcile_results: cli.reconcile_results.clone(),
        data_dir: Some(kumosql_core::paths::data_dir()),
    };
    let session = Session::with_inputs(settings, options, inputs);
    let server = if cli.profiles_only {
        Server::profiles_only(session.clone())
    } else {
        Server::new(session.clone())
    };
    if !cli.profiles_only {
        // build the index in the background so `initialize` answers at once
        session.start();
    }
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    if let Err(e) = kumosql_mcp::serve(
        &server,
        BufReader::new(stdin.lock()),
        BufWriter::new(stdout.lock()),
    ) {
        eprintln!("kumosql-mcp: {e}");
        std::process::exit(1);
    }
}

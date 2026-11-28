//! `kumosql-mcp PROJECT`: the agent-facing MCP server over stdio.
//!
//! Register it with an MCP client as the command `kumosql-mcp /path/to/project`. Messages are
//! JSON-RPC 2.0, one per line; progress logs go to stderr, never stdout. `initialize` is answered at
//! once and the project is analysed in the background. Without a project only the saved data
//! profiles are served; `--profiles-only` is the resources-only `profile-mcp` server.

use std::io::{BufReader, BufWriter};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use kumosql_mcp::{index, Options, Server, Session, Settings, Source};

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
    /// Folder of saved data profiles (default: data-profiles in the KumoSQL data folder).
    #[arg(long)]
    profiles: Option<PathBuf>,
    /// Folder where the analysed index is saved so the next start is warm (default: the per-user cache folder; never inside the project).
    #[arg(long)]
    cache_dir: Option<PathBuf>,
    /// Do not save or read the analysed index.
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
    let session = Session::new(settings, options);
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

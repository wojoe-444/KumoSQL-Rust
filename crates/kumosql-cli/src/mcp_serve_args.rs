//! Argument parsing and startup of `kumosql mcp serve`, the stdio MCP server.

use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Args;
use kumosql_cli::{
    mcp_cache_dir, mcp_serve, LoadedConfig, McpPrincipals, McpServeOptions, Output, RunOptions,
};

#[derive(Debug, Args)]
pub struct Serve {
    /// A Dataform project folder, a folder of .sql files, or the JSON of `dataform compile
    /// --json` (default: `project_dir` of kumosql.yaml). Without one the server answers questions
    /// about inline SQL and serves the saved data profiles.
    #[arg(value_name = "PROJECT")]
    project: Option<PathBuf>,
    /// Local JSON output of `dataform compile --json` for the PROJECT folder (also
    /// --compiled-graph; default: `compiled` of kumosql.yaml).
    #[arg(long, visible_alias = "compiled-graph", value_name = "FILE")]
    compiled: Option<PathBuf>,
    /// Schemas of tables the project only reads: DDL, JSON, YAML or an
    /// INFORMATION_SCHEMA.COLUMNS export (default: `schema` of kumosql.yaml).
    #[arg(long, value_name = "FILE")]
    schema: Option<PathBuf>,
    /// The deployed columns (an INFORMATION_SCHEMA.COLUMNS export) that deployed_status and
    /// check_query compare the project with.
    #[arg(long, value_name = "FILE")]
    schema_snapshot: Option<PathBuf>,
    /// Assume these columns identify a row of TABLE; repeatable.
    #[arg(long, value_name = "TABLE=COL[,COL]")]
    assume_grain: Vec<String>,
    /// Column descriptions, tags and policy tags kept outside the project.
    #[arg(long, value_name = "FILE")]
    column_attributes: Option<PathBuf>,
    /// A folder of Markdown docs that describe tables and columns; repeatable.
    #[arg(long, value_name = "DIR")]
    docs: Vec<PathBuf>,
    /// A folder of .malloy files; repeatable.
    #[arg(long, value_name = "DIR")]
    malloy: Vec<PathBuf>,
    /// Producers and consumers outside the project (YAML or JSON, as for `kumosql boundary`).
    #[arg(long, value_name = "FILE")]
    boundary: Option<PathBuf>,
    /// A folder of scheduled job SQL or a job-history export, loaded as models beside the
    /// project; repeatable.
    #[arg(long, value_name = "PATH")]
    job_sql: Vec<PathBuf>,
    /// A saved asset index the asset tools read, instead of the project's own code.
    #[arg(long, value_name = "FILE")]
    asset_index: Option<PathBuf>,
    /// How people in job history are shown.
    #[arg(long, value_enum, default_value = "redact")]
    principals: McpPrincipals,
    /// Known-difference rules for rules_list, a file or folder; repeatable.
    #[arg(long, value_name = "PATH")]
    rules: Vec<PathBuf>,
    /// Saved reconciliation results for reconcile_summary, a file or folder; repeatable.
    #[arg(long, value_name = "PATH")]
    reconcile_results: Vec<PathBuf>,
    /// The KumoSQL data folder: saved profiles, crosswalk and catalog, and ui.log (default:
    /// KUMOSQL_HOME, else the platform's).
    #[arg(long, value_name = "DIR")]
    data_dir: Option<PathBuf>,
    /// The folder of saved data profiles (default: data-profiles in the data folder).
    #[arg(long, value_name = "DIR")]
    profiles: Option<PathBuf>,
    /// Serve only the saved data profiles, as resources, with no tools.
    #[arg(long, conflicts_with_all = ["project", "compiled"])]
    profiles_only: bool,
    /// Read local files only (the only mode: this binary has no warehouse access).
    #[arg(long)]
    offline: bool,
}

impl Serve {
    /// Serve stdin and stdout until stdin closes. `cache` is where the project index is saved
    /// (`None`: nowhere; `Some(None)`: the default folder).
    pub fn run(self, config: Option<&LoadedConfig>, cache: Option<Option<PathBuf>>) -> ExitCode {
        let run = config.map(RunOptions::from_config).unwrap_or_default();
        let configured = |value: &Option<String>| {
            config
                .zip(value.as_ref())
                .map(|(c, path)| c.resolve_path(path))
        };
        let settings = config.map(|c| &c.settings);
        let project = self.project.or_else(|| {
            settings
                .filter(|_| !self.profiles_only)
                .and_then(|s| configured(&s.project_dir))
        });
        // the file's graph belongs to a project folder; a graph given as PROJECT stands alone
        let compiled = self.compiled.or_else(|| {
            settings
                .filter(|_| project.as_ref().is_some_and(|p| p.is_dir()))
                .and_then(|s| configured(&s.compiled))
        });
        let schema = self
            .schema
            .or_else(|| settings.and_then(|s| configured(&s.schema)));
        let options = McpServeOptions {
            project,
            compiled,
            schema,
            schema_snapshot: self.schema_snapshot,
            assume_grain: self.assume_grain,
            column_attributes: self.column_attributes,
            docs: self.docs,
            malloy: self.malloy,
            boundary: self.boundary,
            job_sql: self.job_sql,
            asset_index: self.asset_index,
            principals: self.principals,
            rules: self.rules,
            reconcile_results: self.reconcile_results,
            data_dir: self.data_dir,
            profiles_dir: self.profiles,
            profiles_only: self.profiles_only,
            cache_dir: cache.map(|dir| dir.unwrap_or_else(mcp_cache_dir)),
            ignore: run.ignore,
            generated_marker: run.generated_marker,
            generated_header_lines: run.generated_header_lines,
            semantic: run.semantic,
        };
        let input = std::io::BufReader::new(std::io::stdin());
        match mcp_serve(&options, input, std::io::stdout()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => refuse(&Output::error(&error, false)),
        }
    }
}

/// Whether the arguments ask for the server, known before they are parsed.
pub fn requested(args: &[OsString]) -> bool {
    crate::config_args::command_arg(args).is_some_and(|command| command == "mcp")
        && args.iter().any(|arg| arg == "serve")
}

/// The error line alone, on stderr: stdout carries only MCP messages.
pub fn refuse(output: &Output) -> ExitCode {
    if let Some(line) = &output.stderr {
        let _ = writeln!(std::io::stderr().lock(), "{line}");
    }
    ExitCode::from(u8::try_from(output.exit_code).unwrap_or(1))
}

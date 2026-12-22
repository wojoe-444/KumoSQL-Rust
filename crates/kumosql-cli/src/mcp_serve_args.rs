//! Argument parsing and startup of `kumosql mcp serve`, the stdio MCP server.

use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Args;
use kumosql_cli::{
    mcp_cache_dir, mcp_serve, AdmitPolicy, LoadedConfig, McpCallInputs, McpContracts,
    McpPrincipals, McpServeOptions, Output, RunOptions,
};

use crate::project_definitions::Definitions;

/// What `mcp serve` and `mcp call` read beside the project.
#[derive(Debug, Args)]
pub struct ProjectInputs {
    /// Local JSON output of `dataform compile --json` for the project folder (also
    /// --compiled-graph; default: `compiled` of kumosql.yaml).
    #[arg(long, visible_alias = "compiled-graph", value_name = "FILE")]
    pub compiled: Option<PathBuf>,
    /// The deployed columns (an INFORMATION_SCHEMA.COLUMNS export) that deployed_status and
    /// check_query compare the project with.
    #[arg(long, value_name = "FILE")]
    pub schema_snapshot: Option<PathBuf>,
    /// Assume these columns identify a row of TABLE; repeatable.
    #[arg(long, value_name = "TABLE=COL[,COL]")]
    pub assume_grain: Vec<String>,
    /// Column descriptions, time zones, units and scales kept outside the project: a JSON or YAML
    /// object such as {"orders.created_at": {"timezone": "UTC"}}.
    #[arg(long, value_name = "FILE")]
    pub column_attributes: Option<PathBuf>,
    /// A folder of Markdown docs that describe tables and columns; repeatable.
    #[arg(long, value_name = "DIR")]
    pub docs: Vec<PathBuf>,
    /// A folder of .malloy files; repeatable.
    #[arg(long, value_name = "DIR")]
    pub malloy: Vec<PathBuf>,
    /// Producers and consumers outside the project (YAML or JSON, as for `kumosql boundary`).
    #[arg(long, value_name = "FILE")]
    pub boundary: Option<PathBuf>,
    /// A folder of scheduled job SQL or a job-history export, loaded as models beside the
    /// project; repeatable.
    #[arg(long, value_name = "PATH")]
    pub job_sql: Vec<PathBuf>,
    /// A saved asset index the asset tools read, instead of the project's own code.
    #[arg(long, value_name = "FILE")]
    pub asset_index: Option<PathBuf>,
    /// How people in job history are shown.
    #[arg(long, value_enum, default_value = "redact")]
    pub principals: McpPrincipals,
    /// Known-difference rules for rules_list, a file or folder; repeatable.
    #[arg(long, value_name = "PATH")]
    pub rules: Vec<PathBuf>,
    /// Saved reconciliation results for reconcile_summary, a file or folder; repeatable.
    #[arg(long, value_name = "PATH")]
    pub reconcile_results: Vec<PathBuf>,
    /// A contract manifest (JSON or YAML) or a saved `facts` report whose facts compare_queries
    /// may rest a proof on, as for `prove --contracts`.
    #[arg(long, value_name = "FILE")]
    pub contracts: Option<PathBuf>,
    /// How the contracts of --contracts are admitted (default: contractual).
    #[arg(long, value_enum, value_name = "POLICY", requires = "contracts")]
    pub contracts_policy: Option<AdmitPolicy>,
    /// The KumoSQL data folder: saved profiles, crosswalk and catalog, and the server's ui.log.
    /// `mcp serve` reads KUMOSQL_HOME, else the platform's folder, without it; `mcp call` reads no
    /// data folder unless --data-dir or --profiles is given.
    #[arg(long, value_name = "DIR")]
    pub data_dir: Option<PathBuf>,
    /// The folder of saved data profiles (default: data-profiles in the data folder).
    #[arg(long, value_name = "DIR")]
    pub profiles: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct Serve {
    /// A Dataform project folder, a folder of .sql files, or the JSON of `dataform compile
    /// --json` (default: `project_dir` of kumosql.yaml). Without one the server answers questions
    /// about inline SQL and serves the saved data profiles.
    #[arg(value_name = "PROJECT")]
    project: Option<PathBuf>,
    /// Schemas of tables the project only reads: DDL, JSON, YAML or an
    /// INFORMATION_SCHEMA.COLUMNS export (default: `schema` of kumosql.yaml).
    #[arg(long, value_name = "FILE")]
    schema: Option<PathBuf>,
    #[command(flatten)]
    inputs: ProjectInputs,
    /// Serve only the saved data profiles, as resources, with no tools.
    #[arg(long, conflicts_with_all = ["project", "compiled"])]
    profiles_only: bool,
    /// Read local files only (the only mode: this binary has no warehouse access).
    #[arg(long)]
    offline: bool,
}

impl ProjectInputs {
    fn contracts(&self) -> McpContracts {
        McpContracts {
            manifest: self.contracts.clone(),
            policy: self.contracts_policy,
        }
    }

    /// The inputs of one `mcp call`.
    pub fn for_call(self) -> McpCallInputs {
        McpCallInputs {
            contracts: self.contracts(),
            compiled: self.compiled,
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
        }
    }
}

impl Serve {
    /// Serve stdin and stdout until stdin closes. `cache` is where the project index is saved
    /// (`None`: nowhere; `Some(None)`: the default folder).
    pub fn run(
        self,
        config: Option<&LoadedConfig>,
        cache: Option<Option<PathBuf>>,
        definitions: Definitions,
    ) -> ExitCode {
        let run = config.map(RunOptions::from_config).unwrap_or_default();
        let definitions = definitions.or_configured(config);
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
        let inputs = self.inputs;
        let contracts = inputs.contracts();
        let compiled = inputs.compiled.or_else(|| {
            settings
                .filter(|_| project.as_ref().is_some_and(|p| p.is_dir()))
                .and_then(|s| configured(&s.compiled))
        });
        let schema = self
            .schema
            .or_else(|| settings.and_then(|s| configured(&s.schema)));
        let options = McpServeOptions {
            contracts,
            project,
            compiled,
            schema,
            schema_snapshot: inputs.schema_snapshot,
            assume_grain: inputs.assume_grain,
            column_attributes: inputs.column_attributes,
            docs: inputs.docs,
            malloy: inputs.malloy,
            boundary: inputs.boundary,
            job_sql: inputs.job_sql,
            asset_index: inputs.asset_index,
            principals: inputs.principals,
            rules: inputs.rules,
            reconcile_results: inputs.reconcile_results,
            data_dir: inputs.data_dir,
            profiles_dir: inputs.profiles,
            profiles_only: self.profiles_only,
            cache_dir: cache.map(|dir| dir.unwrap_or_else(mcp_cache_dir)),
            ignore: run.ignore,
            generated_marker: run.generated_marker,
            generated_header_lines: run.generated_header_lines,
            functions: definitions.functions,
            views: definitions.views,
            known_lineage: definitions.known_lineage,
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

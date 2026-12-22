//! Argument parsing for the local asset, refactor and MCP adapters.

use super::Common;
use clap::{Args, Subcommand, ValueEnum};
use kumosql_cli::{AssetKind, CatalogSources, Request, ToolArguments};
use std::path::PathBuf;

#[derive(Debug, Subcommand)]
#[allow(clippy::large_enum_variant)]
pub enum Local {
    /// Scan a Tableau workbook or Jupyter notebook, or a folder of them, for table references.
    Assets {
        #[arg(value_enum)]
        kind: Kind,
        path: PathBuf,
        /// The project of table names without one, in the SQL of a notebook.
        #[arg(long, value_name = "PROJECT")]
        project: Option<String>,
        /// The dataset of table names without one, in the SQL of a notebook.
        #[arg(long, value_name = "DATASET")]
        dataset: Option<String>,
        #[command(flatten)]
        output: OutputFlags,
    },
    /// Compare two local Dataform snapshots without applying changes.
    ChangeReport {
        /// The base: a Dataform project folder or a git revision (`origin/main`, `HEAD~2`, a tag,
        /// a commit id; `git:<name>` forces a revision). Also `--base`.
        #[arg(
            value_name = "BASE",
            required_unless_present = "base_flag",
            conflicts_with = "base_flag"
        )]
        base: Option<PathBuf>,
        /// The head: a folder or a git revision, as BASE. Also `--head`.
        #[arg(
            value_name = "HEAD",
            required_unless_present = "head_flag",
            conflicts_with = "head_flag"
        )]
        head: Option<PathBuf>,
        /// The base as a flag, instead of the first argument.
        #[arg(long = "base", value_name = "FOLDER_OR_REV")]
        base_flag: Option<PathBuf>,
        /// The head as a flag, instead of the second argument.
        #[arg(long = "head", value_name = "FOLDER_OR_REV")]
        head_flag: Option<PathBuf>,
        /// A folder inside the git repository that revisions are read from (default: the folder
        /// side, else the current folder). Only committed files are read; nothing is written.
        #[arg(long, value_name = "DIR")]
        repo: Option<PathBuf>,
        /// Compiled Dataform graph (dataform compile --json) of BASE.
        #[arg(long, value_name = "FILE")]
        base_compiled: Option<PathBuf>,
        /// Compiled Dataform graph (dataform compile --json) of HEAD (also --compiled).
        #[arg(long, visible_alias = "compiled", value_name = "FILE")]
        head_compiled: Option<PathBuf>,
        /// Usage exports of readers outside the project (a kumosql/usage/v1 document, rows of
        /// consumer, table and columns, job history, an assets report, a workbook or notebook);
        /// repeatable. Each change lists the consumers it reaches as external_consumers.
        #[arg(long, value_name = "FILE")]
        usage: Vec<PathBuf>,
        #[command(flatten)]
        cost: crate::cost_args::CostArgs,
        #[command(flatten)]
        costs: crate::cost_args::SuppliedCosts,
        /// Also compare each added or modified model with the other tables of HEAD, and with the
        /// tables HEAD removes, that may already compute the same thing (`overlaps` of each
        /// change). At most 25 models.
        #[arg(long)]
        overlaps: bool,
        #[command(flatten)]
        gates: crate::baseline_args::ChangeGateArgs,
        #[command(flatten)]
        render: crate::format_args::FormatArgs,
        #[command(flatten)]
        common: Common,
    },
    /// Serve MCP to an agent over stdio, or discover and call one local, read-only MCP tool.
    #[command(subcommand)]
    Mcp(Mcp),
    /// Semantic catalogs (kumosql/catalog/v1): check them, import or export OpenMetadata.
    #[command(subcommand)]
    Catalog(Catalog),
}

#[derive(Debug, Subcommand)]
pub enum Catalog {
    /// Import OpenMetadata entity documents (JSON or YAML files, or folders of them) into a
    /// kumosql/catalog/v1 catalog. Reads only the paths given; nothing is fetched over the
    /// network and nothing is written. The catalog is the `catalog` member of the report.
    Import {
        /// OpenMetadata entity files (.json, .yaml, .yml) or folders, read recursively.
        #[arg(required = true, value_name = "PATH")]
        paths: Vec<PathBuf>,
        #[command(flatten)]
        output: OutputFlags,
    },
    /// Check that catalog files, taken together, are a valid catalog: unique names, and no
    /// reference to a domain, glossary term or metric that is not there. With --malloy and
    /// --project, also that its measures and tables exist.
    Check {
        /// Catalog files (.yaml, .yml, .json) or folders, read recursively.
        #[arg(required = true, value_name = "PATH")]
        paths: Vec<PathBuf>,
        /// A folder of .malloy files: report each source_ref that is not one of their measures (or
        /// a column of a --project table); repeatable.
        #[arg(long, value_name = "DIR")]
        malloy: Vec<PathBuf>,
        /// A Dataform project folder: report each catalog table that is not one of its tables or
        /// declared sources.
        #[arg(long, value_name = "DIR")]
        project: Option<PathBuf>,
        #[command(flatten)]
        compiled: crate::shared_args::OptionalProjectGraphArg,
        /// The columns of the declared sources of --project.
        #[arg(long, value_name = "FILE", requires = "project")]
        schema: Option<PathBuf>,
        /// Exit with status 3 when the gate trips.
        #[arg(long = "fail-on", value_enum, value_name = "GATE")]
        fail_on: Option<CatalogGate>,
        #[command(flatten)]
        output: OutputFlags,
    },
    /// Print a valid catalog as OpenMetadata entities. Nothing is sent to a server.
    Export {
        /// Catalog files (.yaml, .yml, .json) or folders, read recursively.
        #[arg(required = true, value_name = "PATH")]
        paths: Vec<PathBuf>,
        #[command(flatten)]
        output: OutputFlags,
    },
}

/// The gate `catalog check --fail-on` knows.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum CatalogGate {
    /// The catalog has a finding.
    Findings,
}

#[derive(Debug, ValueEnum, Clone)]
pub enum Kind {
    Tableau,
    Notebook,
}

#[derive(Debug, Args)]
pub struct OutputFlags {
    /// Read local files only (the only mode).
    #[arg(long)]
    offline: bool,
    /// Indent the JSON.
    #[arg(long)]
    pretty: bool,
}

#[derive(Debug, Subcommand)]
#[allow(clippy::large_enum_variant)]
pub enum Mcp {
    /// Run the stdio Model Context Protocol server: one JSON-RPC message per line on stdin and
    /// stdout until stdin closes, progress on stderr.
    ///
    /// It loads the project once, keeps it in memory, reloads it after an edit and answers one
    /// question per call. It has no warehouse access and never writes inside the project. The
    /// project index is saved only with --cache or --cache-dir.
    Serve(crate::mcp_serve_args::Serve),
    /// List the available tools and their argument schemas.
    Tools {
        #[command(flatten)]
        output: OutputFlags,
    },
    /// Ask one tool about a local Dataform project.
    Call {
        project_dir: PathBuf,
        tool: String,
        /// Read arguments from a JSON object file (default: empty object).
        #[arg(long, value_name = "FILE")]
        arguments: Option<PathBuf>,
        #[command(flatten)]
        inputs: crate::mcp_serve_args::ProjectInputs,
        #[command(flatten)]
        common: Common,
    },
}

impl Local {
    /// The schema flags, for commands that take a table schema.
    pub fn common_mut(&mut self) -> Option<&mut Common> {
        match self {
            Self::ChangeReport { common, .. } | Self::Mcp(Mcp::Call { common, .. }) => Some(common),
            Self::Assets { .. }
            | Self::Mcp(Mcp::Serve(_) | Mcp::Tools { .. })
            | Self::Catalog(_) => None,
        }
    }

    pub fn request(self) -> (Request, bool) {
        match self {
            Self::Assets {
                kind,
                path,
                project,
                dataset,
                output,
            } => {
                let kind = match kind {
                    Kind::Tableau => AssetKind::Tableau,
                    Kind::Notebook => AssetKind::Notebook,
                };
                let request = Request::Assets {
                    kind,
                    path,
                    project,
                    dataset,
                };
                (request, output.pretty)
            }
            Self::ChangeReport {
                base,
                head,
                base_flag,
                head_flag,
                repo,
                base_compiled,
                head_compiled,
                usage,
                cost,
                costs,
                overlaps,
                gates,
                render,
                common,
            } => (
                render.apply(Request::ChangeReport {
                    base: base.or(base_flag).unwrap_or_default(),
                    head: head.or(head_flag).unwrap_or_default(),
                    repo,
                    base_compiled,
                    head_compiled,
                    schema: common.schema,
                    usage,
                    cost: cost.options(),
                    costs: costs.costs,
                    gates: gates.gates(),
                    overlaps,
                }),
                common.pretty,
            ),
            Self::Mcp(Mcp::Serve(_)) => unreachable!("handled before JSON report dispatch"),
            Self::Mcp(Mcp::Tools { output }) => (Request::McpTools, output.pretty),
            Self::Catalog(Catalog::Import { paths, output }) => {
                (Request::CatalogImport { paths }, output.pretty)
            }
            Self::Catalog(Catalog::Check {
                paths,
                malloy,
                project,
                compiled,
                schema,
                fail_on,
                output,
            }) => (
                Request::CatalogCheck {
                    paths,
                    sources: CatalogSources {
                        malloy,
                        project,
                        compiled: compiled.compiled,
                        schema,
                    },
                    fail_on_findings: fail_on.is_some(),
                },
                output.pretty,
            ),
            Self::Catalog(Catalog::Export { paths, output }) => {
                (Request::CatalogExport { paths }, output.pretty)
            }
            Self::Mcp(Mcp::Call {
                project_dir,
                tool,
                arguments,
                inputs,
                common,
            }) => (
                Request::McpCall {
                    project_dir,
                    tool,
                    arguments: arguments.map(ToolArguments::File).unwrap_or_default(),
                    schema: common.schema,
                    inputs: inputs.for_call(),
                },
                common.pretty,
            ),
        }
    }
}

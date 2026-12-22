//! Argument parsing for the commands that read a query against a schema file: `types`, `check`,
//! `query-cost` and `snapshot-check`.

use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use kumosql_cli::{
    CheckArgs, CliError, ErrorKind, McpCallInputs, QueryCostArgs, QueryProject, Request,
    SnapshotCheckArgs, SnapshotProject, TypeSources, TypeTool, TypesArgs,
};

use crate::cost_args::CostArgs;
use crate::parity_core_args::{check_single_stdin, is_stdin, resolve_json_input};
use crate::shared_args::{OptionalProjectGraphArg, ProjectKnowledgeArgs};

/// What the caller says about the tables and functions.
#[derive(Debug, Args)]
pub struct Sources {
    /// Table schema file with column names and types. Same formats as `prove --schema`. NULL
    /// modes and partitioning are used when the file has them.
    #[arg(long, value_name = "FILE")]
    schema: Option<PathBuf>,
    /// The definitions of your own functions: .sql files or folders with their CREATE FUNCTION
    /// statements, or an INFORMATION_SCHEMA.ROUTINES export (JSON, JSON lines or CSV); repeatable.
    #[arg(long, value_name = "FILE")]
    functions: Vec<PathBuf>,
    /// The schema lists every table: report a table it lacks as an error. Needs --schema.
    #[arg(long)]
    complete_schema: bool,
    /// A Dataform project (or a folder of .sql files) whose tables the query reads: their
    /// columns, types, keys and partitioning are used, and ref() names its tables.
    #[arg(long, value_name = "DIR")]
    project: Option<PathBuf>,
    #[command(flatten)]
    compiled: OptionalProjectGraphArg,
    /// With --project: the deployed columns (an INFORMATION_SCHEMA.COLUMNS export). They give
    /// types and partitioning, and `check` reports a column the deployed table lacks.
    #[arg(long, value_name = "FILE")]
    schema_snapshot: Option<PathBuf>,
    /// With --project: the table that ${self()} stands for.
    #[arg(long, value_name = "TABLE")]
    self_table: Option<String>,
}

impl Sources {
    /// `inputs` holds what else is read beside the project.
    fn into_sources(self, inputs: McpCallInputs) -> Result<TypeSources, CliError> {
        let Self {
            schema,
            functions,
            complete_schema,
            project,
            compiled,
            schema_snapshot,
            self_table,
        } = self;
        if project.is_none() && (schema_snapshot.is_some() || self_table.is_some()) {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                if schema_snapshot.is_some() {
                    "--schema-snapshot needs --project"
                } else {
                    "--self-table needs --project"
                },
            ));
        }
        Ok(TypeSources {
            schema,
            functions,
            complete: complete_schema,
            project: project.map(|dir| QueryProject {
                dir,
                self_table,
                inputs: McpCallInputs {
                    compiled: compiled.compiled,
                    schema_snapshot,
                    ..inputs
                },
            }),
        })
    }
}

#[derive(Debug, Args)]
pub struct Printing {
    /// Read local files only (the only mode).
    #[arg(long)]
    offline: bool,
    /// Indent the JSON.
    #[arg(long)]
    pretty: bool,
}

/// The gates of `types --fail-on`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TypesFailOn {
    /// The query has an error.
    Findings,
}

/// The gates of `check --fail-on`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CheckFailOn {
    /// A check or type inference found a problem.
    Findings,
    /// A result depends on ties, or that could not be told.
    Ties,
    /// There is a caution: a ratio averaged or summed again, or a date taken in the default time
    /// zone.
    Cautions,
}

/// The gates of `snapshot-check --fail-on`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SnapshotFailOn {
    /// A deployed table differs from its model.
    Drift,
    /// A table that the project builds is not in the export.
    Missing,
}

/// `types`, `check`, `query-cost` and `snapshot-check`.
#[derive(Debug, Subcommand)]
#[allow(clippy::large_enum_variant)]
pub enum TypeTools {
    /// The output columns of a query with their types, and the type errors it certainly has.
    Types {
        /// SQL or SQLX text. Omit or pass - to read UTF-8 from stdin.
        #[arg(default_value = "-")]
        sql: String,
        #[command(flatten)]
        sources: Sources,
        /// Also print the query with every column qualified by its table alias.
        #[arg(long)]
        qualify: bool,
        /// Exit with status 3 on this.
        #[arg(long = "fail-on", value_enum, value_name = "GATE")]
        fail_on: Vec<TypesFailOn>,
        #[command(flatten)]
        printing: Printing,
    },
    /// Check a query before it runs: BigQuery pitfalls, joins that repeat rows, averaged ratios
    /// and results that depend on ties. With --schema or --project, also types, NULL handling and
    /// partition filters.
    Check {
        /// SQL or SQLX text. Omit or pass - to read UTF-8 from stdin.
        #[arg(default_value = "-")]
        sql: String,
        #[command(flatten)]
        sources: Sources,
        /// JSON file (or - for stdin) mapping table names to {unique_keys, not_null, not_nan,
        /// functional_dependencies}, the format of `ties --facts`. The checks of ties and joins
        /// trust them.
        #[arg(long, value_name = "FILE", conflicts_with = "facts_json")]
        facts: Option<PathBuf>,
        /// The same as inline JSON.
        #[arg(long, value_name = "JSON", allow_hyphen_values = true)]
        facts_json: Option<String>,
        /// Contract manifest (JSON or YAML) or saved facts report whose facts count beside
        /// --facts.
        #[arg(long, value_name = "FILE")]
        contracts: Option<PathBuf>,
        /// Exit with status 3 on this; repeatable.
        #[arg(long = "fail-on", value_enum, value_name = "GATE")]
        fail_on: Vec<CheckFailOn>,
        #[command(flatten)]
        knowledge: ProjectKnowledgeArgs,
        #[command(flatten)]
        printing: Printing,
    },
    /// Estimate the bytes, slot time and money of one query from table sizes that you saved.
    ///
    /// The bytes are an upper bound, reduced by filters on a partition column. Nothing is run and
    /// BigQuery is not asked; a figure that the files do not settle names what is missing.
    QueryCost {
        /// SQL or SQLX text. Omit or pass - to read UTF-8 from stdin.
        #[arg(default_value = "-")]
        sql: String,
        #[command(flatten)]
        cost: CostArgs,
        /// Table schema file. Same formats as `prove --schema`. Only its partitioning is used.
        #[arg(long, value_name = "FILE")]
        schema: Option<PathBuf>,
        /// A Dataform project (or a folder of .sql files) whose tables the query reads: ref()
        /// names its tables, and their partitioning is used.
        #[arg(long, value_name = "DIR")]
        project: Option<PathBuf>,
        #[command(flatten)]
        compiled: OptionalProjectGraphArg,
        /// With --project: the table that ${self()} stands for.
        #[arg(long, value_name = "TABLE")]
        self_table: Option<String>,
        /// Exit with status 3 when the query reads more bytes than this, or the bytes are not
        /// known.
        #[arg(long, value_name = "BYTES")]
        max_bytes: Option<u64>,
        #[command(flatten)]
        printing: Printing,
    },
    /// Check an INFORMATION_SCHEMA.COLUMNS export before it is used as --schema: what it holds,
    /// what it skips and how old it is. With --project, compare the deployed tables with the
    /// project.
    SnapshotCheck {
        /// The export: CSV, JSON lines or a JSON array.
        #[arg(value_name = "FILE")]
        file: PathBuf,
        /// Exit with status 3 when the export is older than this, or its age is not known.
        #[arg(long, value_name = "DAYS")]
        max_age_days: Option<u32>,
        /// Compare every table of this Dataform project with the export: columns, types,
        /// partitioning and clustering.
        #[arg(long, value_name = "DIR")]
        project: Option<PathBuf>,
        #[command(flatten)]
        compiled: OptionalProjectGraphArg,
        /// Exit with status 3 on this; repeatable. Needs --project.
        #[arg(
            long = "fail-on",
            value_enum,
            value_name = "GATE",
            requires = "project"
        )]
        fail_on: Vec<SnapshotFailOn>,
        #[command(flatten)]
        printing: Printing,
    },
}

impl TypeTools {
    pub fn request(self) -> Result<(Request, bool), CliError> {
        let (tool, printing) = match self {
            TypeTools::Types {
                sql,
                sources,
                qualify,
                fail_on,
                printing,
            } => (
                TypeTool::Types(TypesArgs {
                    sql: crate::read_sql(sql)?,
                    sources: sources.into_sources(McpCallInputs::default())?,
                    qualify,
                    fail_on_findings: fail_on.contains(&TypesFailOn::Findings),
                }),
                printing,
            ),
            TypeTools::Check {
                sql,
                sources,
                facts,
                facts_json,
                contracts,
                fail_on,
                knowledge,
                printing,
            } => {
                check_single_stdin(usize::from(sql == "-") + usize::from(is_stdin(&facts)))?;
                if sources.project.is_none() && knowledge.any() {
                    return Err(CliError::new(
                        ErrorKind::BadArguments,
                        "--assume-grain, --column-attributes, --docs, --malloy and --profiles \
                         need --project (--facts states the keys of a table without one)",
                    ));
                }
                (
                    TypeTool::Check(CheckArgs {
                        sql: crate::read_sql(sql)?,
                        sources: sources.into_sources(knowledge.inputs())?,
                        facts: resolve_json_input(facts, facts_json, "table facts JSON")?,
                        contracts,
                        fail_on_findings: fail_on.contains(&CheckFailOn::Findings),
                        fail_on_ties: fail_on.contains(&CheckFailOn::Ties),
                        fail_on_cautions: fail_on.contains(&CheckFailOn::Cautions),
                    }),
                    printing,
                )
            }
            TypeTools::QueryCost {
                sql,
                cost,
                schema,
                project,
                compiled,
                self_table,
                max_bytes,
                printing,
            } => {
                let sources = Sources {
                    schema,
                    functions: Vec::new(),
                    complete_schema: false,
                    project,
                    compiled,
                    schema_snapshot: None,
                    self_table,
                };
                (
                    TypeTool::QueryCost(QueryCostArgs {
                        sql: crate::read_sql(sql)?,
                        sources: sources.into_sources(McpCallInputs::default())?,
                        cost: cost.options(),
                        max_bytes,
                    }),
                    printing,
                )
            }
            TypeTools::SnapshotCheck {
                file,
                max_age_days,
                project,
                compiled,
                fail_on,
                printing,
            } => (
                TypeTool::SnapshotCheck(SnapshotCheckArgs {
                    path: file,
                    max_age_days,
                    project: project.map(|dir| SnapshotProject {
                        dir,
                        compiled: compiled.compiled,
                        fail_on_drift: fail_on.contains(&SnapshotFailOn::Drift),
                        fail_on_missing: fail_on.contains(&SnapshotFailOn::Missing),
                    }),
                }),
                printing,
            ),
        };
        Ok((Request::TypeTool(tool), printing.pretty))
    }
}

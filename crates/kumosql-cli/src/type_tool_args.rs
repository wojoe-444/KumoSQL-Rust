//! Argument parsing for the commands that read a query against a schema file: `types`, `check`
//! and `snapshot-check`.

use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use kumosql_cli::{
    CheckArgs, CliError, Request, SnapshotCheckArgs, TypeSources, TypeTool, TypesArgs,
};

use crate::parity_core_args::{check_single_stdin, is_stdin, resolve_json_input};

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
}

impl Sources {
    fn into_sources(self) -> TypeSources {
        TypeSources {
            schema: self.schema,
            functions: self.functions,
            complete: self.complete_schema,
        }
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
}

/// `types`, `check` and `snapshot-check`.
#[derive(Debug, Subcommand)]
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
    /// Run static BigQuery checks and identify tie-dependent results. With --schema, also check
    /// types, NULL handling and partition filters.
    Check {
        /// SQL or SQLX text. Omit or pass - to read UTF-8 from stdin.
        #[arg(default_value = "-")]
        sql: String,
        #[command(flatten)]
        sources: Sources,
        /// JSON file (or - for stdin) mapping table names to {unique_keys, not_null, not_nan,
        /// functional_dependencies}, the format of `ties --facts`. The tie analysis trusts them.
        #[arg(long, value_name = "FILE", conflicts_with = "facts_json")]
        facts: Option<PathBuf>,
        /// The same as inline JSON.
        #[arg(long, value_name = "JSON", allow_hyphen_values = true)]
        facts_json: Option<String>,
        /// Exit with status 3 on this; repeatable.
        #[arg(long = "fail-on", value_enum, value_name = "GATE")]
        fail_on: Vec<CheckFailOn>,
        #[command(flatten)]
        printing: Printing,
    },
    /// Check an INFORMATION_SCHEMA.COLUMNS export before it is used as --schema: what it holds,
    /// what it skips and how old it is.
    SnapshotCheck {
        /// The export: CSV, JSON lines or a JSON array.
        #[arg(value_name = "FILE")]
        file: PathBuf,
        /// Exit with status 3 when the export is older than this, or its age is not known.
        #[arg(long, value_name = "DAYS")]
        max_age_days: Option<u32>,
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
                    sources: sources.into_sources(),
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
                fail_on,
                printing,
            } => {
                check_single_stdin(usize::from(sql == "-") + usize::from(is_stdin(&facts)))?;
                (
                    TypeTool::Check(CheckArgs {
                        sql: crate::read_sql(sql)?,
                        sources: sources.into_sources(),
                        facts: resolve_json_input(facts, facts_json, "table facts JSON")?,
                        fail_on_findings: fail_on.contains(&CheckFailOn::Findings),
                        fail_on_ties: fail_on.contains(&CheckFailOn::Ties),
                    }),
                    printing,
                )
            }
            TypeTools::SnapshotCheck {
                file,
                max_age_days,
                printing,
            } => (
                TypeTool::SnapshotCheck(SnapshotCheckArgs {
                    path: file,
                    max_age_days,
                }),
                printing,
            ),
        };
        Ok((Request::TypeTool(tool), printing.pretty))
    }
}

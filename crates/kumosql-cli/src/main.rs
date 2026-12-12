//! `kumosql`: parse the arguments, run the command from the `kumosql_cli` library, print its one
//! JSON document. Nothing else happens here.

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::error::ErrorKind as ClapErrorKind;
use clap::{Args, Parser, Subcommand};
use kumosql_cli::{run, CliError, Command, ErrorKind, Output, Request};

const ABOUT: &str =
    "Offline, deterministic JSON reports on SQL, SQLX, Dataform projects, Malloy models, \
Malloy serving and saved data profiles";

const LONG_ABOUT: &str =
    "Offline, deterministic JSON reports on SQL, SQLX, Dataform projects, Malloy models, \
Malloy serving and saved data profiles.

Pass inline queries or use - for stdin. Each command prints one JSON document to stdout. kumosql has no \
online mode: it never connects to a warehouse or any other service, sends no telemetry and writes \
no files.";

const AFTER_HELP: &str = "Each document starts with \"schema\": \"kumosql/<command>/v1\" and \
\"kumosql_version\". `kumosql schema <command>` prints its JSON Schema.

Exit status: 0 when the document was printed (also when it lists unknown entries); 2 on an input \
error (a missing or unreadable file or folder, a bad --schema file, bad arguments), with a \
kumosql/error/v1 document on stdout and one line on stderr; 1 on an internal error.";

#[derive(Parser, Debug)]
#[command(
    name = "kumosql",
    bin_name = "kumosql",
    version,
    about = ABOUT,
    long_about = LONG_ABOUT,
    after_help = AFTER_HELP,
    propagate_version = true,
    disable_help_subcommand = true
)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

/// Flags for commands that read files.
#[derive(Args, Debug, Clone, Default)]
struct Common {
    /// Table schema file: {"table": {"fields": [...]}} with nested records, or
    /// INFORMATION_SCHEMA.COLUMNS rows (CSV, JSON array or JSON lines). Used by `malloy resolve`
    /// (record paths), `transforms` and `facts` (declared tables), `serve` and `prove` (column types).
    /// Elsewhere it is read and checked but changes nothing.
    #[arg(long, value_name = "FILE")]
    schema: Option<PathBuf>,
    /// Read local files only (the default and the only mode: this binary has no warehouse
    /// access). Accepted so scripts can say so explicitly.
    #[arg(long)]
    offline: bool,
    /// Indent the JSON (default: one compact line).
    #[arg(long)]
    pretty: bool,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// One record per Dataform action: type, file, tags, refs, assertions.
    Actions {
        /// The Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        #[command(flatten)]
        common: Common,
    },
    /// One record per Malloy source, imports followed across files; or `malloy resolve`.
    Malloy(MalloyArgs),
    /// Per-table transform classes and whether each table only reshapes its inputs.
    Transforms {
        /// The Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// Only this table (its key, its name, or a unique trailing part).
        #[arg(long, value_name = "NAME")]
        table: Option<String>,
        #[command(flatten)]
        common: Common,
    },
    /// Whether a Malloy file's run: statements can serve a target table.
    Serve {
        /// The .malloy file holding the run: statements; imports are read relative to it.
        #[arg(value_name = "RUN_FILE")]
        run_file: PathBuf,
        /// The table the runs should serve: a model of --project, or a table of --schema.
        #[arg(long, value_name = "TABLE")]
        target: String,
        /// The Dataform project folder that builds the target.
        #[arg(long, value_name = "DIR")]
        project: Option<PathBuf>,
        /// Try a static equivalence proof of the stacked runs against the target's SQL.
        #[arg(long)]
        equivalence: bool,
        /// Compare the stacked runs and the target's SQL over seeded synthetic data (local).
        #[arg(long)]
        synthetic: bool,
        #[command(flatten)]
        common: Common,
    },
    /// Whether every value of column A appears in column B, from saved profiles.
    Containment {
        /// A profile JSON file (one profile, a list, or {"profiles": [...]}) or a folder of them.
        #[arg(value_name = "PROFILES")]
        profiles: PathBuf,
        /// Column A as TABLE.COLUMN.
        #[arg(value_name = "TABLE.COLUMN_A")]
        a: String,
        /// Column B as TABLE.COLUMN.
        #[arg(value_name = "TABLE.COLUMN_B")]
        b: String,
        #[command(flatten)]
        common: Common,
    },
    /// Format SQL or the query body of a SQLX model.
    Format(Query),
    /// Apply verified rewrites in canonical order or specify rules in order.
    Rewrite {
        #[command(flatten)]
        query: Query,
        /// Rule name. Repeat for a sequence of rules.
        #[arg(long)]
        rule: Vec<String>,
    },
    /// Prove equivalence of two queries.
    Prove {
        #[command(flatten)]
        pair: Pair,
        /// Contract manifest or saved facts report to assume under the contractual policy.
        #[arg(long, value_name = "FILE")]
        contracts: Option<PathBuf>,
        /// Local table schema with column names and types.
        #[arg(long, value_name = "FILE")]
        schema: Option<PathBuf>,
    },
    /// Run static BigQuery checks and identify tie-dependent results.
    Check(Query),
    /// Trace output columns in a query or a compiled Dataform graph.
    Lineage {
        /// SQL or SQLX text. Omit or pass - for stdin unless using --compiled-graph.
        #[arg(conflicts_with = "compiled_graph")]
        sql: Option<String>,
        /// Local JSON output of dataform compile --json.
        #[arg(long, value_name = "FILE")]
        compiled_graph: Option<PathBuf>,
        /// Local job history export, job manifest, or folder containing a manifest.
        #[arg(long, requires = "compiled_graph", value_name = "PATH")]
        jobs: Option<PathBuf>,
        /// Source table schema for expanding stars in the compiled graph.
        #[arg(long, requires = "compiled_graph", value_name = "FILE")]
        schema: Option<PathBuf>,
        #[command(flatten)]
        output: SqlOutput,
    },
    /// Is the first query contained in the second, including multiplicities by default?
    QueryContainment {
        #[command(flatten)]
        pair: Pair,
        /// Ignore duplicate rows.
        #[arg(long)]
        set: bool,
    },
    /// Extract Dataform assertion facts and a reusable contract manifest.
    Facts {
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        #[command(flatten)]
        common: Common,
    },
    /// Generate violation SQL and Dataform assertion text from a manifest or facts report.
    Checks {
        #[arg(value_name = "CONTRACTS")]
        contracts: PathBuf,
        #[command(flatten)]
        common: Common,
    },
    /// Print the JSON Schema of a command's output document.
    Schema {
        #[arg(value_enum, value_name = "COMMAND")]
        command: Command,
    },
}

#[derive(Args, Debug)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
struct MalloyArgs {
    #[command(subcommand)]
    sub: Option<MalloySub>,
    /// The folder of .malloy files (write ./resolve for a folder named resolve).
    #[arg(value_name = "MODELS_DIR", required = true)]
    models_dir: Option<PathBuf>,
    #[command(flatten)]
    common: Common,
}

#[derive(Subcommand, Debug)]
enum MalloySub {
    /// Resolve field paths (ALIAS.ALIAS2.FIELD, RECORD.CHILD) from a source through its joins
    /// and the records of --schema.
    Resolve {
        /// The folder of .malloy files.
        #[arg(value_name = "MODELS_DIR")]
        models_dir: PathBuf,
        /// The source the paths start from.
        #[arg(value_name = "SOURCE")]
        source: String,
        /// One or more field paths.
        #[arg(value_name = "PATH", required = true)]
        paths: Vec<String>,
        #[command(flatten)]
        common: Common,
    },
}

#[derive(Args, Debug)]
struct Query {
    /// SQL or SQLX text. Omit or pass - to read UTF-8 from stdin.
    #[arg(default_value = "-")]
    sql: String,
    #[command(flatten)]
    output: SqlOutput,
}

#[derive(Args, Debug)]
struct Pair {
    /// First SQL or SQLX query. Use - on either side for stdin.
    left: String,
    /// Second SQL or SQLX query.
    right: String,
    /// Assume ties are broken the same way in both queries.
    #[arg(long)]
    same_tie_breaking: bool,
    #[command(flatten)]
    output: SqlOutput,
}

#[derive(Args, Debug)]
struct SqlOutput {
    /// Run offline (the only mode).
    #[arg(long)]
    offline: bool,
    /// Indent the JSON.
    #[arg(long)]
    pretty: bool,
}

fn input(value: String) -> Result<String, CliError> {
    if value != "-" {
        return Ok(value);
    }
    std::io::read_to_string(std::io::stdin().lock())
        .map_err(|_| CliError::new(ErrorKind::NotReadable, "cannot read stdin as UTF-8"))
}

fn inputs(left: String, right: String) -> Result<(String, String), CliError> {
    if left == "-" && right == "-" {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "only one query can use stdin",
        ));
    }
    Ok((input(left)?, input(right)?))
}

/// The request and `--pretty`.
fn request(command: Cmd) -> Result<(Request, bool), CliError> {
    Ok(match command {
        Cmd::Actions {
            project_dir,
            common,
        } => (
            Request::Actions {
                project_dir,
                schema: common.schema,
            },
            common.pretty,
        ),
        Cmd::Malloy(args) => match args.sub {
            Some(MalloySub::Resolve {
                models_dir,
                source,
                paths,
                common,
            }) => (
                Request::MalloyResolve {
                    models_dir,
                    source,
                    paths,
                    schema: common.schema,
                },
                common.pretty,
            ),
            None => (
                Request::Malloy {
                    models_dir: args.models_dir.unwrap_or_default(),
                    schema: args.common.schema,
                },
                args.common.pretty,
            ),
        },
        Cmd::Transforms {
            project_dir,
            table,
            common,
        } => (
            Request::Transforms {
                project_dir,
                table,
                schema: common.schema,
            },
            common.pretty,
        ),
        Cmd::Serve {
            run_file,
            target,
            project,
            equivalence,
            synthetic,
            common,
        } => (
            Request::Serve {
                run_file,
                target,
                project,
                equivalence,
                synthetic,
                schema: common.schema,
            },
            common.pretty,
        ),
        Cmd::Containment {
            profiles,
            a,
            b,
            common,
        } => (
            Request::Containment {
                profiles,
                a,
                b,
                schema: common.schema,
            },
            common.pretty,
        ),
        Cmd::Format(q) => (Request::Format { sql: input(q.sql)? }, q.output.pretty),
        Cmd::Rewrite { query, rule } => (
            Request::Rewrite {
                sql: input(query.sql)?,
                rules: rule,
            },
            query.output.pretty,
        ),
        Cmd::Prove {
            pair,
            contracts,
            schema,
        } => {
            let (left, right) = inputs(pair.left, pair.right)?;
            (
                Request::ProveWithContracts {
                    contracts,
                    schema,
                    left,
                    right,
                    same_tie_breaking: pair.same_tie_breaking,
                },
                pair.output.pretty,
            )
        }
        Cmd::Check(q) => (Request::Check { sql: input(q.sql)? }, q.output.pretty),
        Cmd::Lineage {
            sql,
            compiled_graph,
            jobs,
            schema,
            output,
        } => {
            let request = match compiled_graph {
                Some(compiled_graph) => Request::CompiledLineage {
                    compiled_graph,
                    jobs,
                    schema,
                },
                None => Request::Lineage {
                    sql: input(sql.unwrap_or_else(|| "-".into()))?,
                },
            };
            (request, output.pretty)
        }
        Cmd::QueryContainment { pair, set } => {
            let (narrow, broad) = inputs(pair.left, pair.right)?;
            (
                Request::QueryContainment {
                    narrow,
                    broad,
                    set,
                    same_tie_breaking: pair.same_tie_breaking,
                },
                pair.output.pretty,
            )
        }
        Cmd::Facts {
            project_dir,
            common,
        } => (
            Request::Facts {
                project_dir,
                schema: common.schema,
            },
            common.pretty,
        ),
        Cmd::Checks { contracts, common } => (
            Request::Checks {
                contracts,
                schema: common.schema,
            },
            common.pretty,
        ),
        Cmd::Schema { command } => (Request::Schema { command }, false),
    })
}

fn emit(output: &Output) -> ExitCode {
    {
        let mut stdout = std::io::stdout().lock();
        // A closed pipe (`kumosql ... | head`) is not an error worth reporting.
        let _ = stdout.write_all(output.stdout.as_bytes());
        let _ = stdout.flush();
    }
    if let Some(line) = &output.stderr {
        let _ = writeln!(std::io::stderr().lock(), "{line}");
    }
    ExitCode::from(u8::try_from(output.exit_code).unwrap_or(1))
}

fn main() -> ExitCode {
    // A panic message could quote what was being read; the library turns a panic into an
    // `internal` error document instead.
    std::panic::set_hook(Box::new(|_| {}));
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            if matches!(
                e.kind(),
                ClapErrorKind::DisplayHelp | ClapErrorKind::DisplayVersion
            ) {
                let _ = e.print();
                return ExitCode::SUCCESS;
            }
            let pretty = std::env::args_os().any(|a| a == "--pretty");
            let rendered = e.render().to_string();
            // Clap can quote a whole unexpected argument, including a query.
            let message = if matches!(
                std::env::args_os()
                    .nth(1)
                    .as_deref()
                    .and_then(|a| a.to_str()),
                Some("format" | "rewrite" | "prove" | "check" | "lineage" | "query-containment")
            ) {
                "invalid query arguments".to_string()
            } else if e.kind() == ClapErrorKind::DisplayHelpOnMissingArgumentOrSubcommand {
                "a command is required".to_string()
            } else {
                // The first paragraph: the error and its details (missing arguments, possible
                // values), without the usage block. `CliError` joins it onto one line.
                let first = rendered
                    .trim()
                    .split("\n\n")
                    .next()
                    .unwrap_or("bad arguments")
                    .trim();
                first
                    .strip_prefix("error:")
                    .unwrap_or(first)
                    .trim()
                    .to_string()
            };
            let error = CliError::new(
                ErrorKind::BadArguments,
                format!("{message} (see kumosql --help)"),
            );
            return emit(&Output::error(&error, pretty));
        }
    };
    match request(cli.command) {
        Ok((request, pretty)) => emit(&run(&request, pretty)),
        Err(error) => emit(&Output::error(
            &error,
            std::env::args_os().any(|a| a == "--pretty"),
        )),
    }
}

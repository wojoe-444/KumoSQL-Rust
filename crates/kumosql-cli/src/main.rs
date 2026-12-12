//! `kumosql`: parse the arguments, run the command from the `kumosql_cli` library, print its one
//! JSON document. Nothing else happens here.

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::error::ErrorKind as ClapErrorKind;
use clap::{Args, Parser, Subcommand, ValueEnum};
use kumosql_cli::{run_with_schema_text, CliError, Command, ErrorKind, Output, Request};

const ABOUT: &str = "Offline, deterministic JSON reports on Dataform projects, Malloy models, \
Malloy serving and saved data profiles";

const LONG_ABOUT: &str =
    "Offline, deterministic JSON reports on Dataform projects, Malloy models, \
Malloy serving and saved data profiles.

Every command reads local inputs and prints one JSON document to stdout. kumosql has no \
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

/// Flags every analysis command takes.
#[derive(Args, Debug, Clone, Default)]
struct Common {
    /// Table schema file or - for stdin. Accepts CREATE TABLE DDL,
    /// {"table": {"fields": [...]}} with nested records, or
    /// INFORMATION_SCHEMA.COLUMNS rows (CSV, JSON array or JSON lines). Used by `malloy resolve`
    /// (record paths), `transforms` (columns of declared tables) and `serve` (column types);
    /// elsewhere it is read and checked but changes nothing.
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
    /// Whether every value of A appears in B. JSON on stdin is limited to 8 MiB.
    Containment {
        /// A v1 profile JSON file (one profile, a list, or {"profiles": [...]}), folder, or - for stdin.
        #[arg(value_name = "PROFILES", required_unless_present = "values")]
        profiles: Option<PathBuf>,
        /// Column A as TABLE.COLUMN.
        #[arg(value_name = "TABLE.COLUMN_A", required_unless_present = "values")]
        a: Option<String>,
        /// Column B as TABLE.COLUMN.
        #[arg(value_name = "TABLE.COLUMN_B", required_unless_present = "values")]
        b: Option<String>,
        /// Read {"a_values":["EU"],"b_values":["EU","US"],"a_complete":true,"b_complete":true}
        /// from stdin. Completeness defaults to false. Optional a_nulls adds to inline nulls.
        #[arg(long, conflicts_with_all = ["profiles", "a", "b"])]
        values: bool,
        #[command(flatten)]
        common: Common,
    },
    /// Print the JSON Schema of a command's output document.
    Schema {
        #[arg(value_enum, value_name = "COMMAND")]
        command: SchemaName,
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

#[derive(ValueEnum, Debug, Clone, Copy)]
enum SchemaName {
    Actions,
    Malloy,
    MalloyResolve,
    Transforms,
    Serve,
    Containment,
    Error,
}

impl SchemaName {
    fn command(self) -> Command {
        match self {
            SchemaName::Actions => Command::Actions,
            SchemaName::Malloy => Command::Malloy,
            SchemaName::MalloyResolve => Command::MalloyResolve,
            SchemaName::Transforms => Command::Transforms,
            SchemaName::Serve => Command::Serve,
            SchemaName::Containment => Command::Containment,
            SchemaName::Error => Command::Error,
        }
    }
}

/// Reserve stdin before reading any input, including when Malloy has a subcommand.
fn stdin_schema(command: &mut Cmd) -> Result<Option<String>, Output> {
    let (common, in_use) = match command {
        Cmd::Actions { common, .. }
        | Cmd::Transforms { common, .. }
        | Cmd::Serve { common, .. } => (common, false),
        Cmd::Malloy(args) => match &mut args.sub {
            Some(MalloySub::Resolve { common, .. }) => (common, false),
            None => (&mut args.common, false),
        },
        Cmd::Containment {
            common,
            profiles,
            values,
            ..
        } => (
            common,
            *values || profiles.as_deref() == Some(std::path::Path::new("-")),
        ),
        Cmd::Schema { .. } => return Ok(None),
    };
    if common.schema.as_deref() != Some(std::path::Path::new("-")) {
        return Ok(None);
    }
    if in_use {
        return Err(Output::error(
            &CliError::new(ErrorKind::BadArguments, "only one input may use stdin"),
            common.pretty,
        ));
    }
    common.schema = None;
    kumosql_cli::read_schema_text(std::io::stdin().lock())
        .map(Some)
        .map_err(|error| Output::error(&error, common.pretty))
}

/// The request and `--pretty`.
fn request(command: Cmd) -> Result<(Request, bool), Output> {
    let parsed = match command {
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
            values,
            common,
        } => {
            let pretty = common.pretty;
            let schema = common.schema;
            let stdin = || {
                kumosql_cli::read_containment_json(std::io::stdin().lock())
                    .map_err(|error| Output::error(&error, pretty))
            };
            let request = match (values, profiles, a, b) {
                (true, None, None, None) => Request::ContainmentValues {
                    json: stdin()?,
                    schema,
                },
                (false, Some(path), Some(a), Some(b)) if path.as_os_str() == "-" => {
                    Request::ContainmentJson {
                        profiles: stdin()?,
                        a,
                        b,
                        schema,
                    }
                }
                (false, Some(profiles), Some(a), Some(b)) => Request::Containment {
                    profiles,
                    a,
                    b,
                    schema,
                },
                _ => unreachable!("clap enforces the containment argument groups"),
            };
            (request, pretty)
        }
        Cmd::Schema { command } => (
            Request::Schema {
                command: command.command(),
            },
            false,
        ),
    };
    Ok(parsed)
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
    let mut cli = match Cli::try_parse() {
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
            let message = if e.kind() == ClapErrorKind::DisplayHelpOnMissingArgumentOrSubcommand {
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
    let schema = match stdin_schema(&mut cli.command) {
        Ok(schema) => schema,
        Err(output) => return emit(&output),
    };
    match request(cli.command) {
        Ok((request, pretty)) => emit(&run_with_schema_text(&request, pretty, schema.as_deref())),
        Err(output) => emit(&output),
    }
}

//! `--functions`, `--views` and `--known-lineage` of the commands that trace columns through a
//! project: scalar SQL functions and views defined outside it, and lineage the caller states. The flags say how the project is read, so they go into
//! the run's options ([`kumosql_cli::RunOptions`]) and not into the request of each command.

use std::path::PathBuf;

use clap::{Arg, ArgAction, ArgMatches, Command};
use kumosql_cli::LoadedConfig;

const FUNCTIONS: &str = "project_functions";
const VIEWS: &str = "project_views";
const KNOWN_LINEAGE: &str = "project_known_lineage";

/// The commands that take these flags. The `functions` key of `kumosql.yaml` reaches every
/// command that loads a project.
const COMMANDS: [&str; 16] = [
    "lineage",
    "impact",
    "unused-columns",
    "schema-change",
    "warehouse-lineage",
    "job-lineage-compare",
    "change-report",
    "ci-check",
    "metric-definition",
    "metric-diff",
    "metric-candidates",
    "metrics consistency",
    "metric-proof",
    "prove-models",
    "mcp serve",
    "mcp call",
];

/// The one of [`COMMANDS`] that does not take `--views` (and does not read the `views` key): it
/// compares the project's own reads with the jobs that ran.
const WITHOUT_VIEWS: &str = "job-lineage-compare";

/// The ones that prove queries equal. A proof does not open the body of a function.
const WITHOUT_FUNCTIONS: [&str; 2] = ["metric-proof", "prove-models"];

/// The ones that take `--known-lineage`: they follow columns and prove nothing.
const WITH_KNOWN_LINEAGE: [&str; 8] = [
    "lineage",
    "impact",
    "unused-columns",
    "schema-change",
    "change-report",
    "ci-check",
    "mcp serve",
    "mcp call",
];

/// Add the flags to each of their commands.
pub fn add(root: Command) -> Command {
    root.mut_subcommands(|command| {
        let name = command.get_name().to_string();
        if COMMANDS.contains(&name.as_str()) {
            return command.args(flags(&name));
        }
        command.mut_subcommands(|nested| {
            let name = format!("{name} {}", nested.get_name());
            if COMMANDS.contains(&name.as_str()) {
                return nested.args(flags(&name));
            }
            nested
        })
    })
}

fn flags(command: &str) -> Vec<Arg> {
    let flag = |id: &'static str, long: &'static str, help: &'static str| {
        let arg = Arg::new(id)
            .long(long)
            .value_name("PATH")
            .value_parser(clap::value_parser!(PathBuf))
            .action(ArgAction::Append)
            .help(help);
        if command == "lineage" {
            arg.requires("graph")
        } else {
            arg
        }
    };
    let mut flags = vec![
        flag(
            FUNCTIONS,
            "functions",
            "SQL functions defined outside the project: .sql files or folders with their CREATE \
             FUNCTION and CREATE TABLE FUNCTION statements, or an INFORMATION_SCHEMA.ROUTINES export (JSON, JSON \
             lines or CSV); repeatable (default: functions of kumosql.yaml). Calls of them are \
             traced through their bodies",
        ),
        flag(
            VIEWS,
            "views",
            "Views defined outside the project: .sql files or folders with their CREATE VIEW \
             statements, or an INFORMATION_SCHEMA.VIEWS export (JSON, JSON lines or CSV); \
             repeatable (default: views of kumosql.yaml). Those that the project reads, or that \
             read its tables, are traced like its models",
        ),
    ];
    if command == WITHOUT_VIEWS {
        flags.pop();
    }
    if WITHOUT_FUNCTIONS.contains(&command) {
        flags.remove(0);
    }
    if WITH_KNOWN_LINEAGE.contains(&command) {
        flags.push(flag(
            KNOWN_LINEAGE,
            "known-lineage",
            "Column lineage you state for tables whose code KumoSQL cannot read (Spark, Python, an \
             outside tool): a YAML or JSON file with tables: {TABLE: {columns: {COLUMN: \
             [dataset.table.column, ...]}}}, or CSV or JSON lines rows of table, column, \
             source_table, source_column; repeatable (default: known_lineage of kumosql.yaml). It \
             is not checked, and it replaces what the SQL of a model says about the same column",
        ));
    }
    flags
}

/// What the flags of a command name.
#[derive(Debug, Default)]
pub struct Definitions {
    pub functions: Vec<PathBuf>,
    pub views: Vec<PathBuf>,
    pub known_lineage: Vec<PathBuf>,
}

impl Definitions {
    /// The paths given to the flags; empty for a command without them.
    pub fn given(matches: &ArgMatches) -> Definitions {
        let mut matches = matches;
        while let Some((_, nested)) = matches.subcommand() {
            matches = nested;
        }
        let paths = |id: &str| match matches.try_get_many::<PathBuf>(id) {
            Ok(Some(paths)) => paths.cloned().collect(),
            _ => Vec::new(),
        };
        Definitions {
            functions: paths(FUNCTIONS),
            views: paths(VIEWS),
            known_lineage: paths(KNOWN_LINEAGE),
        }
    }

    /// The paths of `kumosql.yaml` where a flag gave none.
    pub fn or_configured(mut self, config: Option<&LoadedConfig>) -> Definitions {
        if let Some(config) = config {
            if self.functions.is_empty() {
                self.functions = config.function_paths();
            }
            if self.views.is_empty() {
                self.views = config.view_paths();
            }
            if self.known_lineage.is_empty() {
                self.known_lineage = config.known_lineage_paths();
            }
        }
        self
    }
}

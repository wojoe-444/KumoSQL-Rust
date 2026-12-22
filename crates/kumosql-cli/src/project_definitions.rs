//! `--functions` and `--views` of the commands that trace columns through a project: scalar SQL
//! functions and views defined outside it. The flags say how the project is read, so they go into
//! the run's options ([`kumosql_cli::RunOptions`]) and not into the request of each command.

use std::path::PathBuf;

use clap::{Arg, ArgAction, ArgMatches, Command};
use kumosql_cli::LoadedConfig;

const FUNCTIONS: &str = "project_functions";
const VIEWS: &str = "project_views";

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
    flags
}

/// What the flags of a command name.
#[derive(Debug, Default)]
pub struct Definitions {
    pub functions: Vec<PathBuf>,
    pub views: Vec<PathBuf>,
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
        }
        self
    }
}

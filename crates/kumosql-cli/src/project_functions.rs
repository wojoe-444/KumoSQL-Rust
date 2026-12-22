//! `--functions` of the commands that trace columns through a project: scalar SQL functions defined
//! outside it. The flag says how the project is read, so it goes into the run's options
//! ([`kumosql_cli::RunOptions::functions`]) and not into the request of each command.

use std::path::PathBuf;

use clap::{Arg, ArgAction, ArgMatches, Command};

const ID: &str = "project_functions";

/// The commands that take the flag. The `functions` key of `kumosql.yaml` reaches every command
/// that loads a project.
const COMMANDS: [&str; 14] = [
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
    "mcp serve",
    "mcp call",
];

/// Add the flag to each of its commands.
pub fn add(root: Command) -> Command {
    root.mut_subcommands(|command| {
        let name = command.get_name().to_string();
        if COMMANDS.contains(&name.as_str()) {
            return command.arg(flag(name == "lineage"));
        }
        command.mut_subcommands(|nested| {
            if COMMANDS.contains(&format!("{name} {}", nested.get_name()).as_str()) {
                return nested.arg(flag(false));
            }
            nested
        })
    })
}

fn flag(needs_project: bool) -> Arg {
    let arg = Arg::new(ID)
        .long("functions")
        .value_name("PATH")
        .value_parser(clap::value_parser!(PathBuf))
        .action(ArgAction::Append)
        .help(
            "Scalar SQL functions defined outside the project: .sql files or folders with their \
             CREATE FUNCTION statements, or an INFORMATION_SCHEMA.ROUTINES export (JSON, JSON \
             lines or CSV); repeatable (default: functions of kumosql.yaml). Calls of them are \
             traced through their bodies",
        );
    if needs_project {
        arg.requires("graph")
    } else {
        arg
    }
}

/// The paths given to the flag; empty for a command without it.
pub fn given(matches: &ArgMatches) -> Vec<PathBuf> {
    let mut matches = matches;
    while let Some((_, nested)) = matches.subcommand() {
        matches = nested;
    }
    match matches.try_get_many::<PathBuf>(ID) {
        Ok(Some(paths)) => paths.cloned().collect(),
        _ => Vec::new(),
    }
}

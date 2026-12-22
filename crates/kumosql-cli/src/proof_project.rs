//! `--project` and `--compiled` of the commands that prove something about queries. They go into
//! the run's options ([`kumosql_cli::RunOptions`]) and not into the request of each command.

use std::path::PathBuf;

use clap::{value_parser, Arg, ArgMatches, Command};
use kumosql_cli::ProofProject;

const PROJECT: &str = "project";
const COMPILED: &str = "compiled";

/// The commands that take the flags.
pub const COMMANDS: [&str; 12] = [
    "prove",
    "query-containment",
    "difference",
    "rewrite",
    "optimize",
    "canonicalize",
    "simplify-fd",
    "sample-check",
    "sample-data",
    "prove-backend",
    "contracts-withdraw",
    "ties",
];

/// Add the flags to each of their commands.
pub fn add(root: Command) -> Command {
    root.mut_subcommands(|command| {
        if !COMMANDS.contains(&command.get_name()) {
            return command;
        }
        command
            .arg(
                Arg::new(PROJECT)
                    .long("project")
                    .value_name("DIR")
                    .value_parser(value_parser!(PathBuf))
                    .help(
                        "Dataform project whose sources and models the SQL reads: their columns, \
                         types, and the unique keys and NOT NULL columns their assertions state are \
                         used as --schema and --facts are",
                    ),
            )
            .arg(
                Arg::new(COMPILED)
                    .long("compiled")
                    .value_name("FILE")
                    .value_parser(value_parser!(PathBuf))
                    .requires(PROJECT)
                    .help("Compiled Dataform graph (dataform compile --json) of --project"),
            )
    })
}

/// The project the flags name; `None` for a command without them.
pub fn given(matches: &ArgMatches) -> Option<ProofProject> {
    let (name, command) = matches.subcommand()?;
    if !COMMANDS.contains(&name) {
        return None;
    }
    Some(ProofProject {
        dir: command.get_one::<PathBuf>(PROJECT)?.clone(),
        compiled: command.get_one::<PathBuf>(COMPILED).cloned(),
    })
}

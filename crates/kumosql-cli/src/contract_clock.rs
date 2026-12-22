//! `--now` of the commands that read `--contracts` and have no moment to judge them at in their
//! request. It goes into the run's options ([`kumosql_cli::RunOptions`]).

use clap::{value_parser, Arg, ArgMatches, Command};

const NOW: &str = "contracts_now";

const COMMANDS: [&str; 20] = [
    "rewrite",
    "replay",
    "query-containment",
    "model-reuse",
    "consolidate",
    "prove-models",
    "reduce",
    "verify",
    "apply-plan",
    "plan-refactor",
    "cube-plan",
    "optimize",
    "canonicalize",
    "difference",
    "sample-check",
    "sample-data",
    "prove-backend",
    "ties",
    "check",
    "simplify-fd",
];

/// Add the option to each of its commands.
pub fn add(root: Command) -> Command {
    root.mut_subcommands(|command| {
        let name = command.get_name().to_string();
        if !COMMANDS.contains(&name.as_str()) {
            return command;
        }
        let now = Arg::new(NOW)
            .long("now")
            .value_name("SECONDS")
            .value_parser(value_parser!(i64))
            .help(
                "Judge --contracts at this Unix timestamp in seconds. A contract with an \
                 `expires_at` is used only when this is given and is before it",
            );
        // a proof record can hold the contracts itself
        command.arg(if name == "replay" {
            now
        } else {
            now.requires("contracts")
        })
    })
}

/// The value of the option; `None` for a command without it.
pub fn given(matches: &ArgMatches) -> Option<i64> {
    let (_, command) = matches.subcommand()?;
    command.try_get_one::<i64>(NOW).ok().flatten().copied()
}

//! `--timeout-seconds` of the commands that prove queries equal and have no time limit in their
//! request. The limit holds for each proof of the run, so it goes into the run's options
//! ([`kumosql_cli::RunOptions`]).

use clap::{value_parser, Arg, ArgMatches, Command};
use kumosql_cli::{CliError, FloatArg};

const LIMIT: &str = "proof_timeout_seconds";

const COMMANDS: [&str; 14] = [
    "prove",
    "query-containment",
    "rewrite",
    "optimize",
    "fix",
    "difference",
    "semantic-parity",
    "model-reuse",
    "shared-models",
    "change-report",
    "ci-check",
    "metrics consistency",
    "report-map",
    "replay",
];

/// The commands whose proofs have a limit without the option, and that limit.
const DEFAULTS: [(&str, &str); 2] = [("metrics consistency", "30"), ("report-map", "10")];

/// Add the option to each of its commands.
pub fn add(root: Command) -> Command {
    root.mut_subcommands(|command| {
        let name = command.get_name().to_string();
        if COMMANDS.contains(&name.as_str()) {
            return command.arg(option(&name));
        }
        command.mut_subcommands(|nested| {
            let name = format!("{name} {}", nested.get_name());
            if COMMANDS.contains(&name.as_str()) {
                return nested.arg(option(&name));
            }
            nested
        })
    })
}

fn option(command: &str) -> Arg {
    let default = DEFAULTS
        .iter()
        .find(|(name, _)| *name == command)
        .map_or("no limit".to_string(), |(_, seconds)| seconds.to_string());
    Arg::new(LIMIT)
        .long("timeout-seconds")
        .visible_alias("timeout")
        .value_name("SECONDS")
        .value_parser(value_parser!(f64))
        .help(format!(
            "Stop each proof attempt after this many seconds (above 0, at most 3600; default: \
             {default}). A proof cut short is unknown, never a verdict"
        ))
}

/// The value of the option; `None` for a command without it.
pub fn given(matches: &ArgMatches) -> Option<Result<FloatArg, CliError>> {
    let mut matches = matches;
    while let Some((_, nested)) = matches.subcommand() {
        matches = nested;
    }
    let seconds = matches.try_get_one::<f64>(LIMIT).ok().flatten()?;
    Some(FloatArg::from_f64(*seconds))
}

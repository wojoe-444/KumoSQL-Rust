//! Reading `kumosql.yaml` for the command line: finding the file, and turning its values into
//! argument defaults so that a flag or argument given on the command line wins.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use clap::builder::ArgPredicate;
use clap::{Arg, Command};
use kumosql_cli::{CliError, ErrorKind, LoadedConfig};

/// `--config FILE` and `--no-config`, read from the raw arguments (the file must be known before
/// the arguments are parsed, because its values become their defaults).
pub fn scan_flags(args: &[OsString]) -> (Option<PathBuf>, bool) {
    let mut explicit = None;
    let mut none = false;
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        if arg == "--no-config" {
            none = true;
        } else if arg == "--config" {
            explicit = iter.next().map(PathBuf::from);
        } else if let Some(value) = arg.to_str().and_then(|a| a.strip_prefix("--config=")) {
            explicit = Some(PathBuf::from(value));
        }
    }
    (explicit, none)
}

/// The subcommand: the first argument that is not `--config FILE` or `--no-config`.
pub fn command_arg(args: &[OsString]) -> Option<OsString> {
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "--config" {
            iter.next();
        } else if arg != "--no-config" && !arg.to_string_lossy().starts_with("--config=") {
            return Some(arg.clone());
        }
    }
    None
}

/// The config file to use: the explicit one, else the one discovered from the current folder.
pub fn load(explicit: Option<&Path>, none: bool) -> Result<Option<LoadedConfig>, CliError> {
    if none {
        return Ok(None);
    }
    if let Some(path) = explicit {
        return LoadedConfig::load_file(path).map(Some);
    }
    match std::env::current_dir() {
        Ok(cwd) => LoadedConfig::discover(&cwd),
        Err(_) => Err(CliError::new(
            ErrorKind::NotReadable,
            "cannot read the current folder to look for kumosql.yaml",
        )),
    }
}

/// Commands with a `--schema` that the file's `schema` key does not fill in: `replay` has the
/// schema of its record, and `mcp serve` reads the key itself.
const WITHOUT_SCHEMA_KEY: [&str; 2] = ["replay", "mcp serve"];

/// Commands with a `--compiled` that the file's `compiled` key does not fill in: `mcp serve` reads
/// the key itself.
const WITHOUT_COMPILED_KEY: [&str; 1] = ["mcp serve"];

/// Subcommands whose `--strict-admission` the file's `refactor_admission: strict` turns on.
const REFACTOR_COMMANDS: [&str; 6] = [
    "reduce",
    "verify",
    "apply-plan",
    "consolidate",
    "prove-models",
    "model-reuse",
];

/// Subcommands whose `--known-differences` the file's `known_differences` key fills in.
const KNOWN_DIFFERENCES_COMMANDS: [&str; 3] = ["semantic-parity", "reconcile-sql", "reconcile"];

/// Subcommands whose `--slot-ms-per-gb`, `--usd-per-tb` and `--usd-per-slot-hour` the file's
/// `cost_rates` key fills in.
const COST_COMMANDS: [&str; 10] = [
    "untangle",
    "change-report",
    "ci-check",
    "repeated-work",
    "cube-plan",
    "reduce",
    "suggest-tests",
    "advisor",
    "model-costs",
    "query-cost",
];

/// The argument of a command that takes the compiled graph of the project the file is about
/// (`change-report` takes the head project's). A flag beats the file's `compiled` key.
fn compiled_arg(command: &str) -> &'static str {
    match command {
        "verify" => "base_compiled",
        "change-report" | "ci-check" => "head_compiled",
        _ => "compiled",
    }
}

/// Give the arguments the file's values as defaults: a required positional `PROJECT_DIR` (when it
/// is the last required positional) becomes optional, `--schema` and `--usage` of the commands
/// that read them take the file's values.
pub fn apply(command: Command, config: &LoadedConfig) -> Command {
    walk(command, config, 0, "")
}

/// `parent` is the command that `command` belongs to, empty for the commands of one word.
fn walk(command: Command, config: &LoadedConfig, depth: usize, parent: &str) -> Command {
    let name = command.get_name().to_string();
    let path = format!("{parent} {name}").trim().to_string();
    if depth > 0 && (name == "config" || name == "schema") {
        return command;
    }
    let settings = &config.settings;
    // Positional indexes are assigned only when the command is built, so the order is the
    // definition order: `PROJECT_DIR` may become optional only when no required positional
    // follows it (`mcp call PROJECT_DIR TOOL` keeps it required).
    let last_required = command
        .get_positionals()
        .filter(|p| p.is_required_set())
        .last()
        .map(|p| p.get_id().as_str().to_string());
    // `baseline write` and `baseline update` score as `untangle` does: they read its defaults.
    let baseline_sub = depth == 2 && (name == "write" || name == "update");
    // `equivalence suggest` reads a project, as the commands of one word do.
    let suggest = depth == 2 && name == "suggest";
    let mcp_call = depth == 2 && name == "call";
    let metrics_sub = depth == 2 && (name == "consistency" || name == "acknowledge");
    let top = depth == 1 || baseline_sub || suggest || mcp_call || metrics_sub;
    let name = if baseline_sub {
        "untangle".to_string()
    } else if mcp_call {
        "mcp call".to_string()
    } else if metrics_sub {
        format!("metrics {name}")
    } else {
        name
    };
    let mut command = command.mut_args(|arg| {
        let id = arg.get_id().as_str().to_string();
        if arg.is_positional() && id == "project_dir" {
            if let (Some(dir), true) = (
                &settings.project_dir,
                arg.is_required_set() && last_required.as_deref() == Some("project_dir"),
            ) {
                let value = config.resolve_path(dir).to_string_lossy().into_owned();
                return arg.required(false).default_value(leak(value));
            }
        }
        if !WITHOUT_SCHEMA_KEY.contains(&path.as_str()) && !arg.is_positional() {
            if let (Some(schema), "schema") = (&settings.schema, id.as_str()) {
                let value = config.resolve_path(schema).to_string_lossy().into_owned();
                return project_default(arg, &path, value);
            }
        }
        if !WITHOUT_COMPILED_KEY.contains(&path.as_str()) && compiled_arg(&path) == id {
            if let Some(compiled) = &settings.compiled {
                let value = config.resolve_path(compiled).to_string_lossy().into_owned();
                return project_default(arg, &path, value);
            }
        }
        if top && KNOWN_DIFFERENCES_COMMANDS.contains(&name.as_str()) && id == "known_differences" {
            if let Some(file) = &settings.known_differences {
                let value = config.resolve_path(file).to_string_lossy().into_owned();
                return arg.default_value(leak(value));
            }
        }
        if top && COST_COMMANDS.contains(&name.as_str()) {
            if let Some(rates) = &settings.cost_rates {
                let rate = match id.as_str() {
                    "slot_ms_per_gb" => rates.slot_ms_per_gb,
                    "usd_per_tb" => rates.usd_per_tb,
                    "usd_per_slot_hour" => rates.usd_per_slot_hour,
                    _ => None,
                };
                // a price of 0 prices nothing: the figures stay bytes or slot milliseconds
                let prices_jobs =
                    matches!(name.as_str(), "advisor" | "model-costs" | "repeated-work");
                if let Some(rate) = rate.filter(|rate| !prices_jobs || *rate > 0.0) {
                    return arg.default_value(leak(rate.to_string()));
                }
            }
        }
        if top && name == "plan-refactor" {
            if let Some(existing) = &settings.existing_cubes {
                let globs = match id.as_str() {
                    "existing_schema" => &existing.schemas,
                    "existing_name" => &existing.names,
                    "existing_tag" => &existing.tags,
                    _ => &Vec::new(),
                };
                if !globs.is_empty() {
                    return arg
                        .default_values(globs.iter().map(|g| leak(g.clone())).collect::<Vec<_>>());
                }
            }
        }
        if top && name == "cube-plan" {
            if let Some(existing) = &settings.existing_cubes {
                let globs = match id.as_str() {
                    "existing_schema" => &existing.schemas,
                    "existing_name" => &existing.names,
                    "existing_tag" => &existing.tags,
                    _ => &Vec::new(),
                };
                if !globs.is_empty() {
                    return arg
                        .default_values(globs.iter().map(|g| leak(g.clone())).collect::<Vec<_>>());
                }
                if id == "project" {
                    if let Some(dir) = &settings.project_dir {
                        let value = config.resolve_path(dir).to_string_lossy().into_owned();
                        return arg.default_value(leak(value));
                    }
                }
            }
        }
        if top
            && REFACTOR_COMMANDS.contains(&name.as_str())
            && id == "strict_admission"
            && settings.refactor_admission.as_deref() == Some("strict")
        {
            // `--assume-assertions` still wins: it conflicts only with an explicit flag
            return arg.default_value("true");
        }
        if top && matches!(name.as_str(), "cube-plan" | "plan-refactor") && id == "schedule" {
            if let Some(schedules) = &settings.schedules {
                if !schedules.is_empty() {
                    return arg.default_values(
                        schedules
                            .iter()
                            .map(|(tag, when)| leak(format!("{tag}={when}")))
                            .collect::<Vec<_>>(),
                    );
                }
            }
        }
        if top
            && matches!(
                name.as_str(),
                "shared-models" | "cube-plan" | "plan-refactor"
            )
            && id == "conventions"
        {
            if let Some(path) = &settings.conventions {
                let value = config.resolve_path(path).to_string_lossy().into_owned();
                return arg.default_value(leak(value));
            }
        }
        if top && name == "to-sqlx" && id == "conventions" {
            if let Some(path) = &settings.conventions {
                let value = config.resolve_path(path).to_string_lossy().into_owned();
                return arg.default_value(leak(value));
            }
        }
        if top && name == "untangle" && id == "suppressions" {
            if let Some(path) = &settings.suppressions {
                let value = config.resolve_path(path).to_string_lossy().into_owned();
                return arg.default_value(leak(value));
            }
        }
        if top
            && matches!(
                name.as_str(),
                "reduce" | "change-report" | "verify" | "apply-plan" | "plan-refactor"
            )
        {
            if name == "reduce" {
                if id == "score_weights" && !settings.score_weights.is_empty() {
                    let values: Vec<&'static str> = settings
                        .score_weights
                        .iter()
                        // the other axes of `untangle` do not apply to a move
                        .filter(|(axis, _)| {
                            matches!(axis.as_str(), "complexity" | "duplication" | "depth")
                        })
                        .map(|(axis, weight)| leak(format!("{axis}={weight}")))
                        .collect();
                    return arg.default_values(values);
                }
                if let (Some(limit), "max_axis_worsening") =
                    (settings.max_axis_worsening, id.as_str())
                {
                    return arg.default_value(leak(limit.to_string()));
                }
            }
            let globs = match id.as_str() {
                "protect_schemas" => &settings.protected.schemas,
                "protect_names" => &settings.protected.names,
                _ => &Vec::new(),
            };
            if !globs.is_empty() {
                return arg
                    .default_values(globs.iter().map(|g| leak(g.clone())).collect::<Vec<_>>());
            }
        }
        if top
            && matches!(
                name.as_str(),
                "minimize" | "reduce" | "apply-plan" | "plan-refactor"
            )
            && id == "max_sql_bytes"
        {
            if let Some(bytes) = settings.max_sql_bytes {
                return arg.default_value(leak(bytes.to_string()));
            }
        }
        if top
            && matches!(name.as_str(), "assertions" | "to-sqlx" | "cube-plan")
            && id == "documented_keys"
            && !settings.documented_keys.is_empty()
        {
            let values: Vec<&'static str> = settings
                .documented_keys
                .iter()
                .map(|p| leak(config.resolve_path(p).to_string_lossy().into_owned()))
                .collect();
            return arg.default_values(values);
        }
        if top
            && matches!(
                name.as_str(),
                "reduce"
                    | "verify"
                    | "apply-plan"
                    | "plan-refactor"
                    | "suggest-tests"
                    | "shared-core"
                    | "stand-ins"
            )
            && id == "stand_ins"
        {
            // the stand-in contracts among `semantic.contracts` are read too (other contract
            // kinds there are skipped by the loader, and a path that does not exist is left to
            // the commands that read the semantic layer)
            let semantic: Vec<String> = settings
                .semantic
                .as_ref()
                .map(|s| s.contracts.clone())
                .unwrap_or_default()
                .into_iter()
                .filter(|p| config.resolve_path(p).exists())
                .collect();
            let values: Vec<&'static str> = settings
                .stand_ins
                .iter()
                .chain(semantic.iter())
                .map(|p| leak(config.resolve_path(p).to_string_lossy().into_owned()))
                .collect();
            if !values.is_empty() {
                return arg.default_values(values);
            }
        }
        if top
            && matches!(
                name.as_str(),
                "untangle"
                    | "reduce"
                    | "change-report"
                    | "ci-check"
                    | "impact"
                    | "verify"
                    | "apply-plan"
                    | "plan-refactor"
                    | "suggest-tests"
                    | "consolidate"
                    | "metric-candidates"
                    | "metrics consistency"
            )
            && id == "usage"
            && !settings.usage.is_empty()
        {
            let values: Vec<&'static str> = settings
                .usage
                .iter()
                .map(|u| leak(config.resolve_path(u).to_string_lossy().into_owned()))
                .collect();
            return arg.default_values(values);
        }
        arg
    });
    let parent = if depth == 0 { "" } else { path.as_str() };
    command = command.mut_subcommands(|sub| walk(sub, config, depth + 1, parent));
    command
}

/// The file's `schema` or `compiled` as the default of `arg`. They describe the project, so a
/// command that reads one only with `--project` gets them only then.
fn project_default(arg: Arg, command: &str, value: String) -> Arg {
    if command == "catalog check"
        || (arg.get_id() == "compiled" && crate::proof_project::COMMANDS.contains(&command))
    {
        return arg.default_value_if("project", ArgPredicate::IsPresent, leak(value));
    }
    arg.default_value(leak(value))
}

/// Defaults must outlive the parser; the process parses once and exits.
fn leak(value: String) -> &'static str {
    Box::leak(value.into_boxed_str())
}

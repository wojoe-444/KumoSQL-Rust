//! Arguments of the CI gates: `kumosql baseline write|update`, the gate flags of `untangle` and the
//! `--fail-on behavior_change` gate of `change-report`.

use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use kumosql_cli::{
    BaselineScoring, ChangeGates, CliError, ErrorKind, GateOptions, GroupBy, LoadedConfig, Request,
    UntangleGates, UntangleOptions, FINDING_KINDS,
};

use super::shared_args::CompiledArg;
use super::Common;

fn parse_group_by(text: &str) -> Result<GroupBy, String> {
    text.parse()
}

/// A gate `untangle --fail-on` knows: `new-findings` or `new-findings:KIND`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UntangleFailOn {
    /// The finding kind the gate is limited to; `None` is every kind.
    kind: Option<String>,
}

fn parse_untangle_fail_on(text: &str) -> Result<UntangleFailOn, String> {
    let (gate, kind) = match text.split_once(':') {
        Some((gate, kind)) => (gate, Some(kind.trim())),
        None => (text, None),
    };
    if gate.trim() != "new-findings" {
        return Err(format!(
            "unknown gate '{}' (use new-findings or new-findings:KIND)",
            gate.trim()
        ));
    }
    if let Some(kind) = kind {
        if !FINDING_KINDS.contains(&kind) {
            return Err(format!(
                "unknown finding kind '{kind}' (use {})",
                FINDING_KINDS.join(", ")
            ));
        }
    }
    Ok(UntangleFailOn {
        kind: kind.map(str::to_string),
    })
}

/// The gate flags of `kumosql untangle`: compare the run with a stored baseline.
#[derive(Args, Debug, Clone, Default)]
pub struct UntangleGateArgs {
    /// A baseline file written by `kumosql baseline write`. Gate flags compare this run with it;
    /// the report is printed in full and the exit status is 3 when a gate trips.
    #[arg(long, value_name = "FILE")]
    baseline: Option<PathBuf>,
    /// Gate: fail when an axis, or a group of a grouping the baseline holds, scores worse than the
    /// baseline by more than --tolerance. Needs --baseline.
    #[arg(long = "fail-on-regression")]
    fail_on_regression: bool,
    /// Score points an axis or group may rise before --fail-on-regression trips (default 0).
    #[arg(
        long,
        value_name = "X",
        default_value_t = 0.0,
        requires = "fail_on_regression"
    )]
    tolerance: f64,
    /// Gate: fail when the total score rose by more than N over the baseline. Needs --baseline.
    #[arg(long = "max-score-delta", value_name = "N")]
    max_score_delta: Option<f64>,
    /// Gate: `new-findings` fails on a finding whose fingerprint the baseline does not hold;
    /// `new-findings:KIND` only on findings of that kind (repeatable). Needs --baseline.
    #[arg(long = "fail-on", value_name = "GATE", value_parser = parse_untangle_fail_on)]
    fail_on: Vec<UntangleFailOn>,
}

impl UntangleGateArgs {
    pub fn gates(self) -> UntangleGates {
        // `new-findings` alone is every kind; each `new-findings:KIND` adds one kind.
        let new_findings = if self.fail_on.is_empty() {
            None
        } else if self.fail_on.iter().any(|g| g.kind.is_none()) {
            Some(Vec::new())
        } else {
            let mut kinds: Vec<String> =
                self.fail_on.iter().filter_map(|g| g.kind.clone()).collect();
            kinds.sort();
            kinds.dedup();
            Some(kinds)
        };
        UntangleGates {
            baseline: self.baseline,
            gates: GateOptions {
                regression: self.fail_on_regression,
                tolerance: self.tolerance,
                max_score_delta: self.max_score_delta,
                new_findings,
            },
        }
    }
}

/// The gates `--fail-on` knows for `change-report`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ChangeFailOn {
    /// A protected output whose model is classified `behavior_change`.
    #[value(name = "behavior_change")]
    BehaviorChange,
}

/// The gate flags of `kumosql change-report`.
#[derive(Args, Debug, Clone, Default)]
pub struct ChangeGateArgs {
    /// Gate: `behavior_change` fails (exit status 3) when a protected output's model is classified
    /// behavior_change. Protected outputs are the config's protected.schemas and protected.names,
    /// and --protect-schema and --protect-name.
    #[arg(long = "fail-on", value_enum, value_name = "GATE")]
    fail_on: Vec<ChangeFailOn>,
    /// Schema name glob of a protected output (repeatable, also config protected.schemas).
    #[arg(long = "protect-schema", value_name = "GLOB")]
    protect_schemas: Vec<String>,
    /// Table or model name glob of a protected output (repeatable, also config protected.names).
    #[arg(long = "protect-name", value_name = "GLOB")]
    protect_names: Vec<String>,
}

impl ChangeGateArgs {
    pub fn gates(self) -> ChangeGates {
        ChangeGates {
            fail_on_behavior_change: !self.fail_on.is_empty(),
            protect_schemas: self.protect_schemas,
            protect_names: self.protect_names,
        }
    }
}

/// How `baseline write` and `baseline update` score the project: as `untangle` does.
#[derive(Args, Debug)]
pub struct ScoringArgs {
    /// The Dataform project folder, or a git revision.
    #[arg(value_name = "PROJECT_DIR")]
    project_dir: PathBuf,
    #[command(flatten)]
    compiled: CompiledArg,
    /// Usage CSV or JSON file, as for untangle (repeatable). It decides the orphans axis.
    #[arg(long, value_name = "FILE")]
    usage: Vec<PathBuf>,
    /// Treat models with this tag as generated (repeatable), as for untangle.
    #[arg(long = "generated-tag", value_name = "TAG")]
    generated_tags: Vec<String>,
    /// Treat models under this path prefix as generated (repeatable), as for untangle.
    #[arg(long = "generated-path", value_name = "PREFIX")]
    generated_paths: Vec<String>,
    /// A model made for a reader outside the project (repeatable), as for untangle.
    #[arg(long = "endpoint", value_name = "MODEL")]
    endpoint_models: Vec<String>,
    /// Treat this model as generated (repeatable), as for untangle.
    #[arg(long = "generated-model", value_name = "MODEL")]
    generated_models: Vec<String>,
    /// Store scores per group of this grouping (tag, tag-group, folder or schema; repeatable).
    /// Default for `write`: folder. `update` keeps the groupings of the file.
    #[arg(long = "group-by", value_name = "BY", value_parser = parse_group_by)]
    group_by: Vec<GroupBy>,
}

impl ScoringArgs {
    fn scoring(self, config: Option<&LoadedConfig>) -> BaselineScoring {
        BaselineScoring {
            project_dir: self.project_dir,
            compiled: self.compiled.compiled,
            usage: self.usage,
            generated_tags: self.generated_tags,
            generated_paths: self.generated_paths,
            options: UntangleOptions {
                group_by: self.group_by,
                tag_groups: config
                    .map(|c| c.settings.tag_groups.clone())
                    .unwrap_or_default(),
                score_weights: config
                    .map(|c| c.settings.score_weights.clone())
                    .unwrap_or_default(),
                endpoint_models: self.endpoint_models,
                generated_models: self.generated_models,
                ..UntangleOptions::default()
            },
        }
    }
}

#[derive(Args, Debug)]
#[command(subcommand_required = true, arg_required_else_help = true)]
pub struct BaselineArgs {
    #[command(subcommand)]
    sub: BaselineSub,
}

#[derive(Subcommand, Debug)]
enum BaselineSub {
    /// Store the quality baseline of a project for the `untangle` gates.
    ///
    /// Scores the project as `untangle` does and writes one file: the weighted score of each axis
    /// and group, and a fingerprint per finding (kind, normalized content and model keys; no line
    /// numbers). Commit the file. It is written to --out, or to kumosql-baseline.json inside the
    /// project folder, and an existing file is replaced only with --force.
    Write {
        #[command(flatten)]
        scoring: ScoringArgs,
        /// The file to write (default: kumosql-baseline.json in the project folder).
        #[arg(long, value_name = "FILE")]
        out: Option<PathBuf>,
        /// Replace the file when it exists.
        #[arg(long)]
        force: bool,
        #[command(flatten)]
        common: Common,
    },
    /// Refresh a baseline file and print what improved.
    ///
    /// Scores the project again and rewrites the file when something changed. When a score rose
    /// or a finding is new, nothing is written and the exit status is 3, unless
    /// --accept-regressions says to record them.
    Update {
        #[command(flatten)]
        scoring: ScoringArgs,
        /// The baseline file to refresh.
        #[arg(long, value_name = "FILE")]
        baseline: PathBuf,
        /// Record regressions (a higher score, new findings) instead of refusing the update.
        #[arg(long = "accept-regressions")]
        accept_regressions: bool,
        /// Print what would change and write nothing. The exit status is the one the update
        /// would have.
        #[arg(long)]
        dry_run: bool,
        #[command(flatten)]
        common: Common,
    },
}

impl BaselineArgs {
    pub fn common_mut(&mut self) -> &mut Common {
        match &mut self.sub {
            BaselineSub::Write { common, .. } | BaselineSub::Update { common, .. } => common,
        }
    }

    pub fn request(self, config: Option<&LoadedConfig>) -> Result<(Request, bool), CliError> {
        Ok(match self.sub {
            BaselineSub::Write {
                scoring,
                out,
                force,
                common,
            } => (
                Request::BaselineWrite {
                    scoring: scoring.scoring(config),
                    out,
                    force,
                    schema: common.schema,
                },
                common.pretty,
            ),
            BaselineSub::Update {
                scoring,
                baseline,
                accept_regressions,
                dry_run,
                common,
            } => {
                if baseline.as_os_str().is_empty() {
                    return Err(CliError::new(
                        ErrorKind::BadArguments,
                        "--baseline needs a file",
                    ));
                }
                (
                    Request::BaselineUpdate {
                        scoring: scoring.scoring(config),
                        baseline,
                        accept_regressions,
                        dry_run,
                        schema: common.schema,
                    },
                    common.pretty,
                )
            }
        })
    }
}

//! `kumosql metrics`: the consistency report of the metric clusters and acknowledgements.

use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use kumosql_cli::{
    CliError, ConsistencyFormat, ErrorKind, MetricAcknowledgeParams, MetricCandidateParams,
    MetricConsistencyParams, Request,
};

use super::shared_args::{CompiledArg, SearchArgs};
use super::Common;

/// What `metrics consistency` prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ConsistencyFormatArg {
    /// The `kumosql/metric-consistency/v1` document.
    Json,
    /// A pull request comment (at most 60,000 characters).
    Markdown,
    /// SARIF 2.1.0, one result per open divergence.
    Sarif,
}

/// The gates `--fail-on` knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FailOn {
    /// A divergence (pair and kind) that the baseline does not have and nobody acknowledged.
    #[value(name = "new-metric-divergence")]
    NewMetricDivergence,
}

#[derive(Args, Debug)]
#[command(subcommand_required = true, arg_required_else_help = true)]
pub struct MetricsArgs {
    #[command(subcommand)]
    sub: MetricsSub,
}

#[derive(Subcommand, Debug)]
#[allow(clippy::large_enum_variant)]
enum MetricsSub {
    /// The ranked consistency report of the metric clusters.
    ///
    /// Clusters are ordered by consumer reach, difference severity and candidate confidence, each
    /// with a suggested canonical member and the diff of every other member against it. Acknowledged differences (crosswalk `differs` entries) are
    /// shown and never fail a gate. With --fail-on the exit status is 3 when the gate trips.
    Consistency {
        /// Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// Only models whose key or name matches this glob (repeatable; `*` and `?`).
        #[arg(long = "select", value_name = "GLOB")]
        select: Vec<String>,
        /// Only models with this tag (repeatable).
        #[arg(long = "tag", value_name = "TAG")]
        tags: Vec<String>,
        /// Only models whose file is in this project folder (repeatable).
        #[arg(long = "folder", value_name = "DIR")]
        folders: Vec<String>,
        /// Score from which two metrics are a candidate pair (0 to 1; default 0.4).
        #[arg(long = "candidate-threshold", value_name = "SCORE")]
        candidate_threshold: Option<f64>,
        /// Score below which a pair is a weak link when a group is split (0 to 1; default 0.5).
        #[arg(long = "split-threshold", value_name = "SCORE")]
        split_threshold: Option<f64>,
        /// An abbreviation as WORD=EXPANSION (repeatable).
        #[arg(long = "abbreviation", value_name = "WORD=EXPANSION")]
        abbreviations: Vec<String>,
        /// Also compare metrics that are columns of the same model.
        #[arg(long = "compare-within-model")]
        compare_within_model: bool,
        /// Assumed table grain as TABLE=col1,col2 (repeatable).
        #[arg(long = "assume-grain", value_name = "SPEC")]
        assume_grain: Vec<String>,
        /// Also compare the calculated fields of Tableau workbooks (a .twb or .twbx file, or a
        /// folder of them; repeatable). They count as consumers outside the project.
        #[arg(long = "assets", value_name = "PATH")]
        assets: Vec<PathBuf>,
        /// Also compare the measures of the .malloy files in this folder; repeatable.
        #[arg(long = "malloy", value_name = "DIR")]
        malloy: Vec<PathBuf>,
        /// A usage export naming readers outside the project (repeatable, also the `usage` config
        /// key). Metrics that the same reports read are more likely to be one metric.
        #[arg(long, value_name = "FILE")]
        usage: Vec<PathBuf>,
        /// Show only the first N clusters of the ranking.
        #[arg(long, value_name = "N")]
        top: Option<usize>,
        /// Show only clusters whose rank score is at least S.
        #[arg(long = "min-score", value_name = "S")]
        min_score: Option<f64>,
        /// Output format.
        #[arg(long, value_enum, default_value = "json")]
        format: ConsistencyFormatArg,
        /// Also try to prove each pair that differs by definition (the `metric-proof` verdict);
        /// an `unknown` stays `unknown`. Each proof is limited to 30 seconds, or --timeout-seconds.
        #[arg(long)]
        prove: bool,
        /// Maximum number of pairs to prove when --prove is set (default 25; 0 = unlimited).
        #[arg(long = "max-proofs", value_name = "N")]
        max_proofs: Option<usize>,
        #[command(flatten)]
        search: SearchArgs,
        /// A link to the JSON document, written into the Markdown report.
        #[arg(long = "json-link", value_name = "URL")]
        json_link: Option<String>,
        /// A previous metric-consistency JSON document, for the gate.
        #[arg(long, value_name = "FILE")]
        baseline: Option<PathBuf>,
        /// Fail (exit status 3) on this: new-metric-divergence. Needs --baseline.
        #[arg(long = "fail-on", value_enum, value_name = "GATE")]
        fail_on: Vec<FailOn>,
        /// An acknowledgement older than this many days is stale and no longer suppresses (beats
        /// the config file's metrics.acknowledgement_max_age_days).
        #[arg(long = "max-age-days", value_name = "DAYS")]
        max_age_days: Option<u32>,
        /// The date acknowledgements are aged at, YYYY-MM-DD (default: today).
        #[arg(long = "as-of", value_name = "DATE")]
        as_of: Option<String>,
        /// The folder of the saved crosswalk (default: the KumoSQL data folder).
        #[arg(long = "data-dir", value_name = "DIR")]
        data_dir: Option<PathBuf>,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
    /// Record an intended difference between two output columns in the crosswalk.
    ///
    /// Writes a `differs` entry dated today. The pair is then `acknowledged`: shown with the explanation and never in a
    /// gate, until the entry is older than the maximum age (then it is `stale_acknowledgement`).
    /// Writes crosswalk.json in the crosswalk folder.
    Acknowledge {
        /// `model.column` of the first side.
        #[arg(value_name = "LEFT")]
        left: String,
        /// `model.column` of the second side.
        #[arg(value_name = "RIGHT")]
        right: String,
        /// Dataform project folder.
        #[arg(value_name = "PROJECT_DIR")]
        project_dir: PathBuf,
        /// Why the two are meant to differ (up to 120 characters).
        #[arg(long, value_name = "TEXT")]
        explanation: String,
        /// Where the difference is documented (a link or a ticket).
        #[arg(long, value_name = "TEXT")]
        evidence: Option<String>,
        /// Replace an existing acknowledgement of exactly this pair.
        #[arg(long)]
        renew: bool,
        /// The date written as `verified_at`, YYYY-MM-DD (default: today).
        #[arg(long = "as-of", value_name = "DATE")]
        as_of: Option<String>,
        /// The folder of the saved crosswalk (default: the KumoSQL data folder).
        #[arg(long = "data-dir", value_name = "DIR")]
        data_dir: Option<PathBuf>,
        #[command(flatten)]
        compiled: CompiledArg,
        #[command(flatten)]
        common: Common,
    },
}

impl MetricsArgs {
    pub fn common_mut(&mut self) -> &mut Common {
        match &mut self.sub {
            MetricsSub::Consistency { common, .. } | MetricsSub::Acknowledge { common, .. } => {
                common
            }
        }
    }

    pub fn request(self) -> Result<(Request, bool), CliError> {
        Ok(match self.sub {
            MetricsSub::Consistency {
                project_dir,
                select,
                tags,
                folders,
                candidate_threshold,
                split_threshold,
                abbreviations,
                compare_within_model,
                assume_grain,
                assets,
                malloy,
                usage,
                top,
                min_score,
                format,
                prove,
                max_proofs,
                search,
                json_link,
                baseline,
                fail_on,
                max_age_days,
                as_of,
                data_dir,
                compiled,
                common,
            } => {
                for value in [candidate_threshold, split_threshold, min_score]
                    .into_iter()
                    .flatten()
                {
                    if !value.is_finite() {
                        return Err(CliError::new(
                            ErrorKind::BadArguments,
                            "numeric option must be finite",
                        ));
                    }
                }
                (
                    Request::MetricConsistency {
                        project_dir,
                        compiled: compiled.compiled,
                        params: MetricConsistencyParams {
                            candidates: MetricCandidateParams {
                                select,
                                tags,
                                folders,
                                candidate_threshold,
                                split_threshold,
                                abbreviations,
                                compare_within_model,
                                assume_grain,
                                // The loaded config file is added by the caller.
                                config: None,
                                assets,
                                malloy,
                                usage,
                            },
                            top,
                            min_score,
                            prove,
                            max_proofs,
                            search: search.bounds(),
                            max_age_days,
                            as_of,
                            baseline,
                            fail_on: fail_on
                                .iter()
                                .map(|_| "new-metric-divergence".to_string())
                                .collect(),
                            data_dir,
                        },
                        format: match format {
                            ConsistencyFormatArg::Json => ConsistencyFormat::Json,
                            ConsistencyFormatArg::Markdown => ConsistencyFormat::Markdown,
                            ConsistencyFormatArg::Sarif => ConsistencyFormat::Sarif,
                        },
                        json_link,
                        schema: common.schema,
                    },
                    common.pretty,
                )
            }
            MetricsSub::Acknowledge {
                left,
                right,
                project_dir,
                explanation,
                evidence,
                renew,
                as_of,
                data_dir,
                compiled,
                common,
            } => (
                Request::MetricAcknowledge {
                    project_dir,
                    compiled: compiled.compiled,
                    params: MetricAcknowledgeParams {
                        left,
                        right,
                        explanation,
                        evidence,
                        renew,
                        as_of,
                        data_dir,
                    },
                    schema: common.schema,
                },
                common.pretty,
            ),
        })
    }
}

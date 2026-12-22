//! Argument parsing for `contracts-withdraw`.

use std::path::PathBuf;

use clap::{Args, ValueEnum};
use kumosql_cli::{AdmitPolicy, CliError, ContractsWithdrawArgs, FloatArg, QueryPair, Request};

/// The gates of `contracts-withdraw --fail-on`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FailOn {
    /// A verdict changes when a contract is withdrawn.
    Changed,
}

/// `kumosql contracts-withdraw`.
#[derive(Debug, Args)]
pub struct ContractsWithdraw {
    /// Contract manifest (JSON or YAML) or saved facts report.
    #[arg(value_name = "CONTRACTS")]
    contracts: PathBuf,
    /// The label of a contract to withdraw; repeatable. Each one is withdrawn alone.
    #[arg(long = "contract", value_name = "LABEL", required = true)]
    labels: Vec<String>,
    /// The first query of a pair, or - for stdin.
    #[arg(long, value_name = "SQL", requires = "right")]
    left: Option<String>,
    /// The second query of the pair, or - for stdin.
    #[arg(long, value_name = "SQL", requires = "left")]
    right: Option<String>,
    /// JSON file with more pairs: [{"name": "orders", "left": "SELECT ...", "right": "SELECT ..."}].
    #[arg(long, value_name = "FILE")]
    pairs: Option<PathBuf>,
    /// Table schema file with column names and types. Same formats as `prove --schema`.
    #[arg(long, value_name = "FILE")]
    schema: Option<PathBuf>,
    /// Which contracts both proofs may use (default: contractual, as `prove --contracts`).
    #[arg(long, value_enum, default_value_t = AdmitPolicy::Contractual)]
    policy: AdmitPolicy,
    /// The moment the contracts are judged at: Unix timestamp in seconds.
    #[arg(long, value_name = "SECONDS")]
    now: Option<i64>,
    /// A recorded check older than this does not verify a contract.
    #[arg(long, value_name = "SECONDS")]
    max_age_seconds: Option<i64>,
    #[command(flatten)]
    evidence: crate::shared_args::ContractEvidenceArgs,
    /// The time limit of each proof, in seconds.
    #[arg(long, visible_alias = "timeout-seconds", value_name = "SECONDS")]
    timeout: Option<f64>,
    #[command(flatten)]
    search: crate::shared_args::SearchArgs,
    /// Exit with status 3 on this.
    #[arg(long = "fail-on", value_enum, value_name = "GATE")]
    fail_on: Vec<FailOn>,
    /// Read local files only (the only mode).
    #[arg(long)]
    offline: bool,
    /// Indent the JSON.
    #[arg(long)]
    pretty: bool,
}

impl ContractsWithdraw {
    pub fn request(self) -> Result<(Request, bool), CliError> {
        let Self {
            contracts,
            labels,
            left,
            right,
            pairs: pairs_file,
            schema,
            policy,
            now,
            max_age_seconds,
            evidence,
            timeout,
            search,
            fail_on,
            offline: _,
            pretty,
        } = self;
        let pairs = match (left, right) {
            (Some(left), Some(right)) => {
                let (left, right) = crate::inputs(left, right)?;
                vec![QueryPair {
                    name: "query".into(),
                    left,
                    right,
                }]
            }
            _ => Vec::new(),
        };
        Ok((
            Request::ContractsWithdraw(ContractsWithdrawArgs {
                contracts,
                labels,
                pairs,
                pairs_file,
                schema,
                policy,
                now,
                max_age_seconds,
                evidence: evidence.evidence(),
                timeout: timeout.map(FloatArg::from_f64).transpose()?,
                search: search.bounds(),
                fail_on_changed: fail_on.contains(&FailOn::Changed),
            }),
            pretty,
        ))
    }
}

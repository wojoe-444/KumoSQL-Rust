//! `contracts-withdraw`: which proofs are lost without one contract of a manifest.
//!
//! Nothing here reads a warehouse or writes a file. Error messages never name a contract or quote
//! a query.

use std::path::{Path, PathBuf};

use kumosql_analysis::baseline::GateResult;
use kumosql_contracts::{
    compare_withdrawal, ComparisonOutcome, QueryComparison, RunSummary, WithdrawalEffect,
    WithdrawalError, WithdrawalQuestion,
};
use kumosql_facts::FactId;
use kumosql_prover::{EquivalenceStatus, ProveOptions};
use serde::{Deserialize, Serialize};

use crate::gates::count_gate;
use crate::parity_analysis::{bad_args, bad_input, parse_timeout};
use crate::sql::{comparison_input, prover_schema_from_schema};
use crate::{
    display_name, AdmitPolicy, CliError, Command, ContractEvidence, Envelope, ErrorKind, FloatArg,
};

/// The most bytes of a `--pairs` file.
const MAX_PAIRS_BYTES: u64 = 4 * 1024 * 1024;

/// Two queries that should return the same rows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryPair {
    pub name: String,
    pub left: String,
    pub right: String,
}

/// The arguments of [`contracts_withdraw`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContractsWithdrawArgs {
    pub contracts: PathBuf,
    /// The labels of the contracts to withdraw, one at a time.
    pub labels: Vec<String>,
    pub pairs: Vec<QueryPair>,
    /// A JSON list of `{name, left, right}`, read after `pairs`.
    pub pairs_file: Option<PathBuf>,
    pub schema: Option<PathBuf>,
    /// Which contracts both proofs may use.
    pub policy: AdmitPolicy,
    /// The moment the contracts are judged at, in seconds since 1970.
    pub now: Option<i64>,
    /// A recorded check older than this does not verify a contract.
    pub max_age_seconds: Option<i64>,
    /// What the caller vouches for in the manifest.
    pub evidence: ContractEvidence,
    /// The time limit of each proof, in seconds.
    pub timeout: Option<FloatArg>,
    /// How hard each proof looks for a counterexample.
    pub search: crate::SearchBounds,
    pub fail_on_changed: bool,
}

/// One proof.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WithdrawalRun {
    pub status: EquivalenceStatus,
    pub timed_out: bool,
    pub counterexample: bool,
    /// How many assumptions the result lists.
    pub premises: usize,
    /// Whether the proof cites the contract. `None` when that cannot be traced.
    pub cites_contract: Option<bool>,
}

impl From<&RunSummary> for WithdrawalRun {
    fn from(run: &RunSummary) -> Self {
        WithdrawalRun {
            status: run.status,
            timed_out: run.timed_out,
            counterexample: run.counterexample,
            premises: run.premises,
            cites_contract: run.cites_rule,
        }
    }
}

/// What withdrawing the contract did to one pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WithdrawalPair {
    pub name: String,
    /// `changed`, `unchanged`, `unsupported`, `excluded` or `inconclusive`.
    pub effect: &'static str,
    pub detail: &'static str,
    #[serde(rename = "with")]
    pub with_contract: Option<WithdrawalRun>,
    #[serde(rename = "without")]
    pub without_contract: Option<WithdrawalRun>,
}

impl From<&ComparisonOutcome> for WithdrawalPair {
    fn from(outcome: &ComparisonOutcome) -> Self {
        WithdrawalPair {
            name: outcome.name.clone(),
            effect: outcome.effect.as_str(),
            detail: outcome.detail,
            with_contract: outcome.with_rule.as_ref().map(WithdrawalRun::from),
            without_contract: outcome.without_rule.as_ref().map(WithdrawalRun::from),
        }
    }
}

/// What withdrawing one contract did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WithdrawnContract {
    pub label: String,
    pub fact: FactId,
    /// `applied`, or why no proof uses the contract.
    #[serde(rename = "use")]
    pub usage: &'static str,
    /// What each claim of the contract that the caller trusted did for its fact: `relied`,
    /// `shared`, `superseded`, `not_applicable` or `unattributed`.
    pub trusted_claims: Vec<&'static str>,
    /// Another contract states the same fact.
    pub still_supplied: bool,
    /// Withdrawing it changed which other contracts are used, so every pair is inconclusive.
    pub other_contracts_changed: bool,
    pub pairs: Vec<WithdrawalPair>,
}

/// The report of [`contracts_withdraw`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ContractsWithdrawReport {
    pub policy: &'static str,
    pub withdrawn: Vec<WithdrawnContract>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<GateResult>,
}

fn read_pairs(path: &Path) -> Result<Vec<QueryPair>, CliError> {
    let text =
        crate::input::read_text_file(path, "--pairs file", MAX_PAIRS_BYTES, ErrorKind::BadInput)?;
    serde_json::from_str(&text).map_err(|_| {
        bad_input(format!(
            "the --pairs file {} must be a JSON list of {{name, left, right}}",
            display_name(path)
        ))
    })
}

/// The refusals of [`compare_withdrawal`] without the names they quote.
fn refusal(error: &WithdrawalError) -> CliError {
    use kumosql_contracts::withdrawal::{MAX_COMPARISONS, MAX_NAME_BYTES, MAX_QUERY_BYTES};
    bad_args(match error {
        WithdrawalError::UnknownLabel(_) => "no contract has a --contract label".to_string(),
        WithdrawalError::NoComparisons => {
            "give a pair of queries with --left and --right, or --pairs".to_string()
        }
        WithdrawalError::TooManyComparisons(_) => {
            format!("at most {MAX_COMPARISONS} pairs of queries are compared")
        }
        WithdrawalError::BadName(index) => format!(
            "pair {} needs a name of 1 to {MAX_NAME_BYTES} bytes without control characters",
            index + 1
        ),
        WithdrawalError::DuplicateName(_) => "two pairs of queries have the same name".to_string(),
        WithdrawalError::QueryTooLarge(_) => {
            format!("a query of a pair is longer than {MAX_QUERY_BYTES} bytes")
        }
    })
}

/// `kumosql contracts-withdraw`: prove each pair of queries with the contracts as given and again
/// without one of them, and say which verdicts change.
pub fn contracts_withdraw(
    args: &ContractsWithdrawArgs,
) -> Result<Envelope<ContractsWithdrawReport>, CliError> {
    let mut pairs = args.pairs.clone();
    if let Some(path) = &args.pairs_file {
        pairs.extend(read_pairs(path)?);
    }
    let timeout = parse_timeout(args.timeout, "--timeout")?;
    let mut comparisons = Vec::new();
    for pair in &pairs {
        comparisons.push(QueryComparison::new(
            pair.name.as_str(),
            comparison_input(&pair.left)?,
            comparison_input(&pair.right)?,
        ));
    }
    let schema = crate::load_schema(args.schema.as_deref())?;
    let mut contracts = crate::proofs::load_contracts(&args.contracts)?;
    let (policy, context) =
        args.evidence
            .admission(&mut contracts, args.policy, args.now, args.max_age_seconds)?;
    let mut tables = prover_schema_from_schema(schema.as_ref());
    crate::proof_project::add_tables(&mut tables, schema.as_ref())?;
    let sqls: Vec<&str> = comparisons
        .iter()
        .flat_map(|c| [c.left.as_str(), c.right.as_str()])
        .collect();
    crate::parity_core::align_prover_schema_to_sqls(&mut tables, &sqls);
    let options = ProveOptions {
        ignore_row_order: true,
        compare_names: true,
        schema: (!tables.is_empty()).then_some(tables),
        counterexamples: true,
        conditional: true,
        search: args.search.config()?,
        oracle: None,
        oracle_seeds: Vec::new(),
        extended_syntax: false,
        timeout,
        same_tie_breaking: false,
    };
    let mut withdrawn = Vec::new();
    let mut changed = 0;
    for label in &args.labels {
        let question = WithdrawalQuestion::new(&contracts, label, policy, &context)
            .with_options(options.clone());
        let found = compare_withdrawal(&question, &comparisons).map_err(|e| refusal(&e))?;
        changed += found.count(WithdrawalEffect::Changed);
        withdrawn.push(WithdrawnContract {
            pairs: found.comparisons.iter().map(WithdrawalPair::from).collect(),
            usage: found.rule_use.as_str(),
            trusted_claims: found.claim_roles.iter().map(|r| r.as_str()).collect(),
            still_supplied: found.still_supplied,
            other_contracts_changed: found.other_facts_changed,
            label: found.label,
            fact: found.fact,
        });
    }
    let gates = args
        .fail_on_changed
        .then(|| {
            count_gate(
                "changed",
                changed,
                "verdict(s) rest on a withdrawn contract",
            )
        })
        .into_iter()
        .collect();
    Ok(Envelope::new(
        Command::ContractsWithdraw,
        ContractsWithdrawReport {
            policy: args.policy.as_str(),
            withdrawn,
            gates,
        },
    ))
}

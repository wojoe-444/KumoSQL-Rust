//! Contracts and rows: what a check query states, and whether a contract holds on local rows.
//!
//! Neither contacts a warehouse, runs an assertion or admits a contract. [`contracts_check`] runs
//! the violation query of `kumosql checks` on the caller's machine.

use std::path::PathBuf;

use kumosql_analysis::assertion_facts::{mine_violation_sql, Shape, UnminedCode};
use kumosql_analysis::baseline::GateResult;
use kumosql_checks::{violation_sql, CheckOptions};
use kumosql_contracts::{Contract, ContractSet};
use kumosql_facts::FactId;
use serde::Serialize;
use serde_json::Value;

use crate::local_data::{Data, LocalTables, TableFile};
use crate::proofs::load_contracts;
use crate::{CliError, Command, Envelope, ErrorKind};

// ------------------------------------------------------------------------------ mine-facts

/// One fact that a check query states.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StatedFact {
    pub fact: FactId,
    pub kind: String,
    pub description: String,
    /// The shape of the query part it was read from.
    pub shape: Shape,
}

/// A part of a check query that states no fact the reader knows.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DeclinedPart {
    pub code: UnminedCode,
    pub detail: String,
}

/// The report of [`mine_facts`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MineFactsOutput {
    pub facts: Vec<StatedFact>,
    pub declined: Vec<DeclinedPart>,
    /// The facts as a `kumosql/contracts/v1` manifest, for `--contracts`.
    pub manifest: Value,
}

/// What a check query states when it returns no rows: a unique key, a column that is never
/// `NULL`, a foreign key and so on. The query is not run, so the manifest says what an assertion
/// checks and not that it passed.
pub fn mine_facts(sql: &str) -> Result<Envelope<MineFactsOutput>, CliError> {
    let body = crate::sql::query_body(sql)?;
    let mined = mine_violation_sql(&body, &|_| None);
    let mut set = ContractSet::named("check");
    let mut facts: Vec<StatedFact> = Vec::new();
    for part in mined.recognized {
        let fact = part.fact.id();
        // two branches of a UNION ALL can check one thing
        if facts.iter().any(|known| known.fact == fact) {
            continue;
        }
        facts.push(StatedFact {
            fact,
            kind: part.fact.kind_name().to_owned(),
            description: part.fact.to_string(),
            shape: part.shape,
        });
        set.add(Contract::asserted(part.fact)).map_err(|_| {
            CliError::new(
                ErrorKind::BadInput,
                "the check cannot be represented in a contract manifest",
            )
        })?;
    }
    let manifest = set
        .to_json()
        .ok()
        .and_then(|json| serde_json::from_str(&json).ok())
        .ok_or_else(|| CliError::internal("could not export the facts"))?;
    let declined = mined.declined.into_iter();
    Ok(Envelope::new(
        Command::MineFacts,
        MineFactsOutput {
            facts,
            declined: declined
                .map(|part| DeclinedPart {
                    code: part.code,
                    detail: part.detail,
                })
                .collect(),
            manifest,
        },
    ))
}

// ------------------------------------------------------------------------- contracts-check

/// The arguments of [`contracts_check`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ContractsCheckArgs {
    /// A contract manifest or a saved facts report.
    pub contracts: PathBuf,
    /// The rows, under the table names of the manifest.
    pub from: LocalTables,
    /// Trip a gate when a contract does not hold.
    pub fail_on_violated: bool,
    /// Trip a gate when a contract was not checked.
    pub fail_on_unchecked: bool,
}

/// What the rows say about one contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RowVerdict {
    /// No given row breaks it. Other rows still can.
    Holds,
    Violated,
    NotChecked,
}

/// Why a contract was not checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UncheckedReason {
    /// No rows were given for a table it is about.
    TableNotGiven,
    /// Its kind has no exact check query.
    NoCheckQuery,
    /// The query did not run on these rows: a column is missing, or a type does not fit.
    QueryFailed,
}

/// One contract, checked on the given rows.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ContractRowCheck {
    pub id: String,
    /// The manifest switches this contract off. It is checked all the same.
    pub disabled: bool,
    pub fact: FactId,
    pub kind: String,
    pub description: String,
    pub status: RowVerdict,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<UncheckedReason>,
    /// What went wrong when its query did not run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// With `violated`: how many keys, or groups of rows, break it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub violating_groups: Option<u64>,
    /// With `violated`: how many rows those hold.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub violating_rows: Option<u64>,
    /// With `violated`: the query that lists them. The report itself holds no value of a row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sql: Option<String>,
}

/// The report of [`contracts_check`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ContractsCheckOutput {
    pub holds: usize,
    pub violated: usize,
    pub not_checked: usize,
    pub contracts: Vec<ContractRowCheck>,
    /// The files the rows were read from (empty with DuckDB).
    pub files: Vec<TableFile>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<GateResult>,
}

/// Check every contract of a manifest on local rows, with the violation query that `checks`
/// writes for it.
pub fn contracts_check(
    args: &ContractsCheckArgs,
) -> Result<Envelope<ContractsCheckOutput>, CliError> {
    let set = load_contracts(&args.contracts)?;
    let mut data = Data::open(&args.from)?;
    let options = CheckOptions::new();
    let mut contracts = Vec::new();
    for contract in set.contracts() {
        let fact = &contract.fact;
        let missing = fact
            .relations()
            .into_iter()
            .any(|relation| !data.can_read(relation.as_str()));
        let query = violation_sql(fact, &options);
        let mut detail = None;
        let checked = match &query {
            _ if missing => Err(UncheckedReason::TableNotGiven),
            Err(_) => Err(UncheckedReason::NoCheckQuery),
            Ok(query) => data.profiler().run(&query.sql).map_err(|error| {
                detail = crate::eval_reasons::safe_text(&error.to_string(), &query.sql);
                UncheckedReason::QueryFailed
            }),
        };
        let mut check = ContractRowCheck {
            id: contract.label.clone().unwrap_or_default(),
            disabled: contract.disabled,
            fact: fact.id(),
            kind: fact.kind_name().to_owned(),
            description: fact.to_string(),
            status: RowVerdict::NotChecked,
            reason: None,
            detail,
            violating_groups: None,
            violating_rows: None,
            sql: None,
        };
        match checked {
            Err(reason) => check.reason = Some(reason),
            Ok(rows) if rows.is_empty() => check.status = RowVerdict::Holds,
            Ok(rows) => {
                check.status = RowVerdict::Violated;
                check.violating_groups = Some(rows.len() as u64);
                check.violating_rows = Some(rows.iter().map(broken_rows).sum());
                check.sql = query.ok().map(|query| query.sql);
            }
        }
        contracts.push(check);
    }
    let count = |status| contracts.iter().filter(|c| c.status == status).count();
    let (violated, not_checked) = (count(RowVerdict::Violated), count(RowVerdict::NotChecked));
    let gate = |name: &str, on: bool, n: usize, what: &str| {
        on.then(|| crate::gates::zero_gate(name, n, format!("{n} contracts {what}")))
    };
    let gates = [
        gate("violated", args.fail_on_violated, violated, "do not hold"),
        gate(
            "not_checked",
            args.fail_on_unchecked,
            not_checked,
            "were not checked",
        ),
    ];
    Ok(Envelope::new(
        Command::ContractsCheck,
        ContractsCheckOutput {
            holds: count(RowVerdict::Holds),
            violated,
            not_checked,
            contracts,
            files: data.into_files(),
            gates: gates.into_iter().flatten().collect(),
        },
    ))
}

/// The rows one row of a violation query stands for: its count columns, which come after the
/// keys (`violating_rows`, or `left_rows` and `right_rows`).
fn broken_rows(row: &std::collections::BTreeMap<String, Value>) -> u64 {
    const COUNTS: [&str; 3] = ["violating_rows", "left_rows", "right_rows"];
    let counted: u64 = row
        .iter()
        .filter(|(name, _)| COUNTS.contains(&name.trim_end_matches('_')))
        .filter_map(|(_, value)| value.as_u64())
        .sum();
    counted.max(1)
}

//! Local assertion mining, contract admission, query comparison and check rendering.

use std::io::Read;
use std::path::Path;

use kumosql_analysis::assertion_facts::{mine_pipeline, MiningReport};
use kumosql_checks::{
    dataform_assertion, violation_sql, CheckOptions, DataformAssertion, TableRef, ViolationSql,
};
use kumosql_contracts::{ApplyReport, Contract, ContractSet, ProverBridge, MAX_MANIFEST_BYTES};
use kumosql_facts::{AdmissionContext, Fact, FactId, SelectionPolicy};
use kumosql_pipeline::actions::{read_gaps, ActionUnknown};
use kumosql_pipeline::SchemaFile;
use kumosql_prover::{
    prove_equivalent, Condition, EquivalenceResult, EquivalenceStatus, ProveOptions, ProverSchema,
    TableSchema,
};
use serde::Serialize;
use serde_json::Value;

use crate::{load_project, load_schema, require_file, CliError, Command, Envelope, ErrorKind};

/// The manifest entries correspond to the mined claims in order, including disabled claims.
#[derive(Debug, Serialize)]
pub struct FactsOutput {
    #[serde(flatten)]
    pub report: MiningReport,
    pub unread: Vec<ActionUnknown>,
    pub manifest: Value,
}

/// Extract what Dataform assertions would establish if they passed. No assertion is run.
pub fn facts(project_dir: &Path, schema: Option<&Path>) -> Result<Envelope<FactsOutput>, CliError> {
    facts_with_schema(project_dir, load_schema(schema)?.as_ref())
}

pub(crate) fn facts_with_schema(
    project_dir: &Path,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<FactsOutput>, CliError> {
    let pipeline = load_project(project_dir, schema)?;
    let report = mine_pipeline(&pipeline);
    let mut set = ContractSet::named("assertion");
    for mined in &report.mined {
        let mut contract = Contract::asserted(mined.fact.clone());
        // Computed disabled flags cannot establish that an assertion actually runs.
        if !mined.status.is_enabled() {
            contract = contract.disabled();
        }
        set.add(contract).map_err(|_| {
            CliError::new(
                ErrorKind::BadInput,
                "the project assertions cannot be represented in one contract manifest",
            )
        })?;
    }
    let json = set
        .to_json()
        .map_err(|_| CliError::internal("could not export assertion facts"))?;
    let manifest =
        serde_json::from_str(&json).map_err(|_| CliError::internal("invalid exported manifest"))?;
    Ok(Envelope::new(
        Command::Facts,
        FactsOutput {
            report,
            unread: read_gaps(&pipeline),
            manifest,
        },
    ))
}

fn read_text(path: &Path, role: &str, limit: u64) -> Result<String, CliError> {
    require_file(path, role)?;
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(limit + 1).read_to_string(&mut text))
        .map_err(|_| {
            CliError::new(
                ErrorKind::NotReadable,
                format!("cannot read the {role} as UTF-8"),
            )
        })?;
    if text.len() as u64 > limit {
        return Err(CliError::new(
            ErrorKind::BadInput,
            format!("the {role} exceeds {limit} bytes"),
        ));
    }
    Ok(text)
}

/// A saved facts report is only a container. Only its strict manifest supplies evidence.
fn load_contracts(path: &Path) -> Result<ContractSet, CliError> {
    let invalid = || {
        CliError::new(
            ErrorKind::BadInput,
            "expected a valid kumosql/contracts/v1 manifest or facts report",
        )
    };
    let text = read_text(path, "contracts file", (MAX_MANIFEST_BYTES * 4) as u64)?;
    let mut doc: Value = serde_json::from_str(&text).map_err(|_| invalid())?;
    let manifest = if doc["schema"] == Command::Facts.schema_id() {
        doc.get_mut("manifest")
            .ok_or_else(invalid)?
            .take()
            .to_string()
    } else {
        text
    };
    ContractSet::from_json(&manifest).map_err(|_| invalid())
}

/// Evidence available to the prover is separate from the assumptions of its particular proof.
#[derive(Debug, Serialize)]
pub struct ProofDetails {
    pub limitations: Vec<&'static str>,
    pub conditions: Vec<Condition>,
    pub timed_out: bool,
    pub applied_facts: Vec<FactId>,
    pub contract_assumptions: Vec<String>,
    pub excluded_contracts: Vec<String>,
}

// Parser errors, normalization diagnostics and counterexample rows can contain input literals.
// Return a classification without exposing these, the normalized queries or verifier SQL.
fn reason(result: &EquivalenceResult) -> &str {
    match result.status {
        EquivalenceStatus::Proven => &result.reason,
        EquivalenceStatus::NotEquivalent if result.counterexample.is_some() => {
            "a checked counterexample produced different rows"
        }
        EquivalenceStatus::NotEquivalent => "the queries have different output columns",
        EquivalenceStatus::Unknown if result.timed_out => "the proof timed out",
        EquivalenceStatus::Unknown if !result.conditions.is_empty() => {
            "equivalence requires additional conditions"
        }
        EquivalenceStatus::Unknown => match result.reason.as_str() {
            "nondeterministic value or row selection was not proven stable"
            | "aggregation order may affect a floating-point result"
            | "cannot validate differing implicit output names without declared columns"
            | "the normalized query structures differ" => &result.reason,
            r if r.contains("references a column absent") => {
                "a column is absent from its declared table"
            }
            r if r.contains("could not be normalized") => "query normalization was inconclusive",
            r if r.contains("parse error") => "expected one supported query on each side",
            _ => "the prover could neither establish equivalence nor refute it",
        },
    }
}

// Bridge descriptions can quote predicate values. Identify exclusions by stable fact ID
// and reason instead. A manifest loaded here never has an authorization grant.
fn exclusions(set: &ContractSet, bridge: &ProverBridge, applied: &ApplyReport) -> Vec<String> {
    let mut lines: Vec<_> = set.claims().iter().map(|c| c.summary()).collect();
    for fact in bridge.excluded() {
        let codes: Vec<_> = fact.reasons.iter().map(|r| r.code.as_str()).collect();
        lines.push(format!(
            "{} was not admitted ({})",
            fact.fact,
            codes.join(", ")
        ));
    }
    for fact in bridge.carried() {
        lines.push(format!(
            "{} could not be represented in the proof schema ({:?})",
            fact.id, fact.reason
        ));
    }
    for fact in &applied.unresolved {
        lines.push(format!("{} was not applied ({})", fact.fact, fact.reason));
    }
    lines
}

fn limitations(result: &EquivalenceResult) -> Vec<&'static str> {
    let mut limits = vec!["compares row multiplicities and output names, ignoring row order"];
    if result
        .diagnostics
        .iter()
        .any(|d| d.starts_with("both apply the same ORDER BY ... LIMIT"))
    {
        limits.push("ORDER BY with LIMIT can select different rows when ordering values tie");
    }
    if result
        .diagnostics
        .iter()
        .any(|d| d == "masked SQLX expression")
    {
        limits.push("SQLX expressions were masked without compiling the project");
    }
    limits
}

/// Compare two inline SQL or SQLX queries as bags, including output names. The contractual
/// policy treats declarations as assumptions and grants no trust to passing check claims.
pub fn prove_with_contracts(
    left: &str,
    right: &str,
    same_tie_breaking: bool,
    contracts: Option<&Path>,
    schema: Option<&Path>,
) -> Result<Envelope<crate::ProofOutput<EquivalenceStatus>>, CliError> {
    let schema = load_schema(schema)?;
    prove_with_contracts_and_schema(left, right, same_tie_breaking, contracts, schema.as_ref())
}

pub(crate) fn prove_with_contracts_and_schema(
    left: &str,
    right: &str,
    same_tie_breaking: bool,
    contracts: Option<&Path>,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<crate::ProofOutput<EquivalenceStatus>>, CliError> {
    let l = crate::sql::comparison_input(left)?;
    let r = crate::sql::comparison_input(right)?;
    let mut tables = ProverSchema::new();
    if let Some(catalog) = schema {
        for (name, fields) in &catalog.tables {
            // Preserve unknown types. A repeated field is not its element type.
            let types = fields.iter().filter_map(|f| {
                let t = f.field_type.as_ref()?;
                let t = if f.is_repeated() {
                    format!("ARRAY<{t}>")
                } else {
                    t.clone()
                };
                Some((&f.name, t))
            });
            tables.add_table(
                name,
                TableSchema::new(fields.iter().map(|f| &f.name)).with_types(types),
            );
        }
    }
    let set = contracts
        .map(load_contracts)
        .transpose()?
        .unwrap_or_default();
    let bridge = ProverBridge::from_contracts(
        &set,
        SelectionPolicy::contractual(),
        &AdmissionContext::new(),
    );
    let applied = bridge.apply(&mut tables);
    let notes = bridge.notes(&applied);
    let excluded_contracts = exclusions(&set, &bridge, &applied);
    let options = ProveOptions {
        same_tie_breaking,
        schema: (!tables.is_empty()).then_some(tables),
        ..ProveOptions::default()
    };
    let result = prove_equivalent(&l, &r, &options);
    let assessment = kumosql_prover::assess(&l, &r, &result, &options);
    let admission = kumosql_prover::decide(&assessment, &Default::default());
    Ok(Envelope::new(
        Command::Prove,
        crate::ProofOutput {
            status: result.status,
            proof_outcome: assessment.outcome,
            admission: admission.summary(),
            semantics: None,
            reason: reason(&result).into(),
            details: Some(ProofDetails {
                limitations: limitations(&result),
                conditions: result.conditions,
                timed_out: result.timed_out,
                applied_facts: applied.applied.into_iter().map(|a| a.fact).collect(),
                contract_assumptions: notes.assumptions,
                excluded_contracts,
            }),
            method: result.proof_method,
            assumptions: crate::sql::assumptions(
                result.assumptions,
                left,
                right,
                same_tie_breaking,
            ),
        },
    ))
}

/// Either exact generated text or the reason this format cannot express the fact.
#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Generated<T> {
    Generated(T),
    Unsupported { reason: String },
}

impl<T> From<Result<T, kumosql_checks::CheckError>> for Generated<T> {
    fn from(value: Result<T, kumosql_checks::CheckError>) -> Self {
        match value {
            Ok(output) => Self::Generated(output),
            Err(e) => Self::Unsupported {
                reason: e.to_string(),
            },
        }
    }
}

/// A proposed check for one contract. Generating it does not admit the contract.
#[derive(Debug, Serialize)]
pub struct Check {
    pub id: String,
    pub disabled: bool,
    pub fact: FactId,
    pub violation_sql: Generated<ViolationSql>,
    pub dataform_assertion: Generated<DataformAssertion>,
}

#[derive(Debug, Serialize)]
pub struct ChecksOutput {
    pub checks: Vec<Check>,
}

// The Dataform generator supports one- and two-part refs. Dropping the project from
// a fully qualified name could silently point the assertion at a different table.
fn assertion_options(fact: &Fact) -> CheckOptions {
    let mut options = CheckOptions::new();
    for relation in fact.relations() {
        if let Some((schema, name)) = relation.as_str().split_once('.') {
            let binding = if name.contains('.') {
                TableRef::table(relation.as_str())
            } else {
                TableRef::dataform_in(schema, name)
            };
            options = options.bind(relation.clone(), binding);
        }
    }
    options
}

/// Render each format independently. SQLX can be unsafe even when plain SQL is supported.
pub fn checks(contracts: &Path, schema: Option<&Path>) -> Result<Envelope<ChecksOutput>, CliError> {
    load_schema(schema)?;
    let set = load_contracts(contracts)?;
    let options = CheckOptions::new();
    let checks = set
        .contracts()
        .iter()
        .map(|c| Check {
            id: c.label.clone().unwrap_or_default(),
            disabled: c.disabled,
            fact: c.fact.id(),
            violation_sql: violation_sql(&c.fact, &options).into(),
            dataform_assertion: dataform_assertion(&c.fact, &assertion_options(&c.fact)).into(),
        })
        .collect();
    Ok(Envelope::new(Command::Checks, ChecksOutput { checks }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_dependency_sql_distinguishes_duplicate_nulls_from_mixed_nulls() {
        use kumosql_prover::{
            evaluate_sql, Database, Table,
            Value::{Int, Null},
        };

        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/proofs/fd.json");
        let doc = checks(&manifest, None).unwrap();
        let Generated::Generated(query) = &doc.report.checks[0].violation_sql else {
            panic!("expected plain SQL for a functional dependency");
        };
        let mut db = Database::new();
        db.insert(
            "t",
            Table {
                columns: vec!["a".into(), "b".into()],
                rows: vec![
                    vec![Int(1), Null],
                    vec![Int(1), Null],
                    vec![Int(2), Null],
                    vec![Int(2), Int(7)],
                ],
            },
        );
        let violations = evaluate_sql(&query.sql, &db).unwrap();
        assert_eq!(violations.rows, vec![vec![Int(2), Int(2)]]);
    }
}

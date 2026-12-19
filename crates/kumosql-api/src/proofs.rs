//! Local assertion mining, contract admission, query comparison and check rendering.

use std::io::Read;
use std::path::Path;

use kumosql_analysis::assertion_facts::{mine_pipeline, MiningReport};
use kumosql_checks::{
    dataform_assertion, violation_sql, CheckOptions, DataformAssertion, TableRef, ViolationSql,
};
use kumosql_contracts::{
    prove_equivalent_with_bridge, ApplyReport, Contract, ContractSet, ProverBridge,
    MAX_MANIFEST_BYTES,
};
use kumosql_facts::{AdmissionContext, Fact, FactId, SelectionPolicy};
use kumosql_pipeline::actions::{read_gaps, ActionUnknown};
use kumosql_pipeline::SchemaFile;
use kumosql_prover::{
    AssumptionPolicy, Condition, EquivalenceResult, EquivalenceStatus, ProveOptions, ProverSchema,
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
pub(crate) fn load_contracts(path: &Path) -> Result<ContractSet, CliError> {
    let invalid = || {
        CliError::new(
            ErrorKind::BadInput,
            "expected a valid kumosql/contracts/v1 manifest or facts report",
        )
    };
    let text = read_text(path, "contracts file", (MAX_MANIFEST_BYTES * 4) as u64)?;
    if let Ok(mut doc) = serde_json::from_str::<Value>(&text) {
        if doc["schema"] == Command::Facts.schema_id() {
            let manifest = doc
                .get_mut("manifest")
                .ok_or_else(invalid)?
                .take()
                .to_string();
            return ContractSet::from_json(&manifest).map_err(|_| invalid());
        }
        return ContractSet::from_json(&text).map_err(|_| invalid());
    }
    let is_json = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("json"));
    if is_json {
        return Err(invalid());
    }
    ContractSet::from_yaml(&text).map_err(|_| invalid())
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
fn exclusions(
    set: &ContractSet,
    bridge: &ProverBridge,
    applied: &ApplyReport,
    consumed_carried: &[FactId],
) -> Vec<String> {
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
        if consumed_carried.contains(&fact.id) {
            continue;
        }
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
    prove_with_policy(
        left,
        right,
        same_tie_breaking,
        contracts,
        schema,
        &AssumptionPolicy::default(),
    )
}

/// As [`prove_with_contracts`], deciding admission under `policy` (assumption categories to
/// admit, and the rule for data assumptions). The output names the rule that admitted or
/// refused.
pub fn prove_with_policy(
    left: &str,
    right: &str,
    same_tie_breaking: bool,
    contracts: Option<&Path>,
    schema: Option<&Path>,
    policy: &AssumptionPolicy,
) -> Result<Envelope<crate::ProofOutput<EquivalenceStatus>>, CliError> {
    let schema = load_schema(schema)?;
    prove_with_contracts_and_schema(
        left,
        right,
        same_tie_breaking,
        contracts,
        schema.as_ref(),
        policy,
    )
}

pub(crate) fn prove_with_contracts_and_schema(
    left: &str,
    right: &str,
    same_tie_breaking: bool,
    contracts: Option<&Path>,
    schema: Option<&SchemaFile>,
    policy: &AssumptionPolicy,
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
    let options = ProveOptions {
        same_tie_breaking,
        schema: (!tables.is_empty()).then_some(tables),
        ..ProveOptions::default()
    };
    let bridged = prove_equivalent_with_bridge(&l, &r, &bridge, &options);
    let mut applied_facts: Vec<FactId> = bridged
        .applied
        .applied
        .iter()
        .map(|a| a.fact.clone())
        .collect();
    let mut consumed_carried = Vec::new();
    for sc in &bridged.applied_shortcuts {
        for p in &sc.premises {
            if !applied_facts.contains(p) {
                applied_facts.push(p.clone());
            }
            if !consumed_carried.contains(p) {
                consumed_carried.push(p.clone());
            }
        }
    }
    let excluded_contracts = exclusions(&set, &bridge, &bridged.applied, &consumed_carried);
    // a report compares two sources: identical text is the same query (by reflexivity)
    let mut result = kumosql_prover::EquivalenceResult::reflexive(bridged.result, &l, &r);
    let report = kumosql_prover::assess_assumptions(&l, &r, &result, &options);
    let assessment = &report.assessment;
    let decision = report.decide(policy);
    let admission = decision.admission;
    let mut listed = crate::sql::assumptions(
        std::mem::take(&mut result.assumptions),
        left,
        right,
        same_tie_breaking,
    );
    if report.error_caveat_dropped() {
        listed.retain(|t| t != kumosql_prover::canonical::ERRORS_ASSUMPTION);
    }
    let classified = report.assumptions();
    let mut assumption_details = crate::sql::assumption_details(&classified, &listed);
    for note in &bridged.notes.assumptions {
        let item = kumosql_prover::Assumption::declared(
            kumosql_prover::AssumptionCategory::Data,
            "contract_declaration",
            None,
            note,
        );
        if !assumption_details.contains(&item) {
            assumption_details.push(item);
        }
    }
    Ok(Envelope::new(
        Command::Prove,
        crate::ProofOutput {
            status: result.status,
            proof_outcome: assessment.outcome,
            admission: admission.summary(),
            admission_rules: decision.rules,
            semantics: None,
            unknown_reason: result.unknown_reason.clone(),
            reason: reason(&result).into(),
            details: Some(ProofDetails {
                limitations: limitations(&result),
                conditions: result.conditions,
                timed_out: result.timed_out,
                applied_facts,
                contract_assumptions: bridged.notes.assumptions,
                excluded_contracts,
            }),
            method: result.proof_method,
            assumptions: listed,
            assumption_details,
            error_preservation: Some(report.error_preservation.clone()),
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
    use kumosql_analysis::assertion_facts::mine_violation_sql;
    use kumosql_contracts::prove_equivalent_with_bridge;
    use kumosql_prover::ProofOutcome;
    use kumosql_sql::validate_readonly_query;

    #[test]
    fn column_agreement_full_roundtrip_mine_manifest_check_prove() {
        let none = |_: &str| None;
        let assertions = [
            "SELECT o.order_id FROM orders o INNER JOIN customers c ON o.customer_id = c.customer_id WHERE (o.sales_region IS DISTINCT FROM c.region OR o.sales_subregion IS DISTINCT FROM c.subregion)",
            "SELECT c.customer_id FROM customers c GROUP BY c.customer_id HAVING COUNT(*) > 1",
            "SELECT o.* FROM orders o LEFT JOIN customers c ON o.customer_id = c.customer_id WHERE c.customer_id IS NULL",
        ];
        let mut set = ContractSet::named("roundtrip");
        for sql in assertions {
            let mined = mine_violation_sql(sql, &none);
            assert!(
                mined.declined.is_empty(),
                "declined {sql}: {:?}",
                mined.declined
            );
            for r in mined.recognized {
                set.add(Contract::declared(r.fact)).unwrap();
            }
        }

        // Export and reload through strict manifest v1 JSON.
        let json = set.to_json().unwrap();
        let reloaded = ContractSet::from_json_named("roundtrip", &json).unwrap();
        assert_eq!(reloaded, set);

        // Every generated violation SQL is read-only valid and column_agreement roundtrips.
        let ca_fact = reloaded
            .contracts()
            .iter()
            .find(|c| matches!(c.fact, Fact::ColumnAgreement(_)))
            .unwrap()
            .fact
            .clone();
        let opts = CheckOptions::new();
        for c in reloaded.contracts() {
            let v = violation_sql(&c.fact, &opts).unwrap();
            validate_readonly_query(&v.sql)
                .unwrap_or_else(|e| panic!("not readonly: {e}\n{}", v.sql));
            if c.fact.id() == ca_fact.id() {
                let re_mined = mine_violation_sql(&v.sql, &none);
                assert!(re_mined.declined.is_empty(), "{:?}", re_mined.declined);
                assert_eq!(re_mined.recognized[0].fact.id(), ca_fact.id());
            }
        }

        // Direct bridge proof eliminates the redundant dimension join.
        let bridge = ProverBridge::from_contracts(
            &reloaded,
            SelectionPolicy::contractual(),
            &AdmissionContext::new(),
        );
        let left = "SELECT o.order_id, c.region, c.subregion FROM orders o LEFT JOIN customers c ON o.customer_id = c.customer_id";
        let right = "SELECT o.order_id, o.sales_region AS region, o.sales_subregion AS subregion FROM orders o";
        let opts = ProveOptions::default();
        let bridged = prove_equivalent_with_bridge(left, right, &bridge, &opts);
        assert_eq!(
            kumosql_prover::assess(left, right, &bridged.result, &opts).outcome,
            ProofOutcome::Conditional,
            "{:?}",
            bridged.result
        );
        assert_eq!(bridged.applied_shortcuts.len(), 1);
        assert!(bridged.applied_shortcuts[0]
            .premises
            .contains(&ca_fact.id()));

        // `prove_with_contracts` uses the same bridge and preserves prove.schema.json fields.
        let dir = std::env::temp_dir().join(format!("kumosql_ca_roundtrip_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("contracts.json");
        std::fs::write(&path, &json).unwrap();
        let env = prove_with_contracts(left, right, false, Some(&path), None).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        let body = serde_json::to_value(&env).unwrap();
        assert_eq!(body["status"], "proven");
        assert_eq!(env.report.proof_outcome, ProofOutcome::Conditional);
        let applied: Vec<String> = serde_json::from_value(body["applied_facts"].clone()).unwrap();
        assert!(applied.contains(&ca_fact.id().as_str().to_owned()));
        let excluded: Vec<String> =
            serde_json::from_value(body["excluded_contracts"].clone()).unwrap();
        assert!(
            !excluded.iter().any(|e| e.contains(ca_fact.id().as_str())),
            "consumed column agreement should not be listed as excluded: {excluded:?}"
        );
    }
}

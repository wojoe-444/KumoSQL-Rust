//! Local assertion mining, contract admission, query comparison and check rendering.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use kumosql_analysis::assertion_facts::{mine_pipeline, MiningReport};
use kumosql_checks::{
    dataform_assertion, violation_sql, CheckOptions, DataformAssertion, TableRef, ViolationSql,
};
use kumosql_contracts::{
    prove_equivalent_with_bridge, prove_statements_with_bridge, ApplyReport, Contract, ContractSet,
    ProverBridge, MAX_MANIFEST_BYTES,
};
use kumosql_facts::{Fact, FactId, Origin, SelectionPolicy};
use kumosql_pipeline::actions::{read_gaps, ActionUnknown};
use kumosql_pipeline::{InputResolution, SchemaFile};
use kumosql_prover::schema::TableFactsSpec;
use kumosql_prover::{
    AssumptionPolicy, Condition, EquivalenceResult, EquivalenceStatus, FactSource, ProofRecord,
    ProveOptions, ProverSchema, RecordFact, RecordInputs,
};
use serde::Serialize;
use serde_json::Value;

use crate::input::read_text_file;
use crate::parity_core::{admission_ctx, build_prover_schema, parse_table_facts, tables_named};
use crate::{load_project_with, load_schema, CliError, Command, Envelope, ErrorKind, JsonInput};

/// How `prove` reads its two texts, and what else the proof may use.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ProveTerms {
    /// Compare scripts, DML or whole SQLX files statement by statement, not two queries.
    pub statements: bool,
    /// Declared facts by table, as `ties` and `rewrite` read them. A proof that uses one lists it
    /// as a data assumption.
    pub facts: Option<JsonInput>,
    /// The moment the contracts are judged at, in seconds since 1970. A contract with an
    /// `expires_at` is used only when this is given and is before it.
    pub now: Option<i64>,
    /// Return the rows of a counterexample. They can hold literals of both queries, so they are
    /// left out unless asked for.
    pub counterexample: bool,
}

impl ProveTerms {
    fn read(&self) -> Result<ReadTerms, CliError> {
        Ok(ReadTerms {
            statements: self.statements,
            facts: parse_table_facts(self.facts.as_ref())?,
            now: self.now,
            counterexample: self.counterexample,
        })
    }
}

/// [`ProveTerms`] with the facts read.
#[derive(Default)]
struct ReadTerms {
    statements: bool,
    facts: BTreeMap<String, TableFactsSpec>,
    now: Option<i64>,
    counterexample: bool,
}

/// The refusal of a text that is no query, with the flag that reads it when it is a script or DML.
fn suggest_statements(error: CliError, sql: &str) -> CliError {
    let known = |s: &kumosql_sql::Statement| s.target_table().is_some() || s.query().is_some();
    match kumosql_sql::parse_statements(sql) {
        Ok(statements) if !statements.is_empty() && statements.iter().all(known) => CliError::new(
            ErrorKind::BadInput,
            "expected one query on each side; compare scripts and DML with --statements",
        ),
        _ => error,
    }
}

/// One side of `prove --statements`, checked to parse. SQLX blocks stay in the text: the prover
/// compares them.
fn script_input(sql: &str) -> Result<Cow<'_, str>, CliError> {
    let parses = if kumosql_sql::looks_like_sqlx(sql) {
        kumosql_sql::sqlx::split_sqlx_sections(sql)
            .ok()
            .map(|parts| {
                let body = parts.into_iter().filter(|p| !p.is_block());
                body.map(|p| p.text).collect::<Vec<_>>().join("\n")
            })
            .and_then(|body| kumosql_sql::mask_sqlx(&body).ok())
            .is_some_and(|m| kumosql_sql::parse_statements(&m.masked).is_ok())
    } else {
        kumosql_sql::parse_statements(sql).is_ok()
    };
    if parses {
        return Ok(Cow::Borrowed(sql));
    }
    Err(CliError::new(
        ErrorKind::BadInput,
        "expected BigQuery statements or a SQLX file on both sides",
    ))
}

/// The manifest entries correspond to the mined claims in order, including disabled claims.
#[derive(Debug, Serialize)]
pub struct FactsOutput {
    #[serde(flatten)]
    pub report: MiningReport,
    pub unread: Vec<ActionUnknown>,
    pub manifest: Value,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// files.
    pub resolution: InputResolution,
}

/// Extract what Dataform assertions would establish if they passed. No assertion is run.
pub fn facts(project_dir: &Path, schema: Option<&Path>) -> Result<Envelope<FactsOutput>, CliError> {
    facts_with_schema(project_dir, None, load_schema(schema)?.as_ref())
}

pub(crate) fn facts_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<FactsOutput>, CliError> {
    let pipeline = load_project_with(project_dir, schema, compiled)?;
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
            resolution: pipeline.input_resolution(),
            manifest,
        },
    ))
}

/// A saved report of `facts` or `mine-facts` is only a container. Only its strict manifest supplies evidence.
pub(crate) fn load_contracts(path: &Path) -> Result<ContractSet, CliError> {
    const EXPECTED: &str = "expected a valid kumosql/contracts/v1 manifest or facts report";
    let invalid = || CliError::new(ErrorKind::BadInput, EXPECTED);
    // the message names the place and the problem, never a value of the file
    let refused = |e: kumosql_contracts::ManifestError| {
        CliError::new(ErrorKind::BadInput, format!("{EXPECTED}: {e}"))
    };
    let text = read_text_file(
        path,
        "contracts file",
        (MAX_MANIFEST_BYTES * 4) as u64,
        ErrorKind::NotReadable,
    )?;
    if let Ok(mut doc) = serde_json::from_str::<Value>(&text) {
        if [Command::Facts, Command::MineFacts]
            .iter()
            .any(|report| doc["schema"] == report.schema_id())
        {
            let manifest = doc
                .get_mut("manifest")
                .ok_or_else(invalid)?
                .take()
                .to_string();
            return ContractSet::from_json(&manifest).map_err(refused);
        }
        return ContractSet::from_json(&text).map_err(refused);
    }
    let is_json = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("json"));
    if is_json {
        return ContractSet::from_json(&text).map_err(refused);
    }
    ContractSet::from_yaml(&text).map_err(refused)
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
    /// Joins that a column agreement contract could have removed, and why it did not.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped_joins: Vec<SkippedJoin>,
}

/// A join to a table whose columns the source also holds, by contract, that a proof kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkippedJoin {
    /// `left` or `right`: the query the join is in.
    pub side: &'static str,
    pub source: String,
    pub reference: String,
    pub reason: String,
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
            | "the normalized query structures differ"
            | kumosql_prover::star_columns::STAR_REFUSED_REASON => &result.reason,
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
        let mut codes: Vec<&str> = Vec::new();
        for r in &fact.reasons {
            let code = r.code.as_str();
            if !codes.contains(&code) {
                codes.push(code);
            }
        }
        lines.push(format!(
            "{} was not admitted ({}): {}",
            fact.fact,
            codes.join(", "),
            crate::unused_contracts::stated(set.graph(), &fact.fact)
        ));
    }
    for fact in bridge.carried() {
        if consumed_carried.contains(&fact.id) {
            continue;
        }
        lines.push(format!(
            "{} could not be represented in the proof schema ({:?}): {}",
            fact.id,
            fact.reason,
            crate::unused_contracts::stated(set.graph(), &fact.id)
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
    prove_recording_with_schema(
        left,
        right,
        same_tie_breaking,
        contracts,
        schema,
        None,
        policy,
        None,
        false,
        crate::SearchBounds::default(),
        &ProveTerms::default(),
    )
}

/// [`prove_with_contracts`] that also writes a replayable proof record to `record` (see
/// [`replay`]). The record holds both queries as written, so writing it is the caller's choice:
/// nothing is written without a path. The report always carries the record's evidence (version,
/// commit, rules, facts, assumptions, fingerprints) without the queries. Admission is decided
/// under `policy`, as in [`prove_with_policy`].
#[allow(clippy::too_many_arguments)]
pub fn prove_recording(
    left: &str,
    right: &str,
    same_tie_breaking: bool,
    contracts: Option<&Path>,
    schema: Option<&Path>,
    record: Option<&Path>,
    policy: &AssumptionPolicy,
    as_of: Option<&str>,
) -> Result<Envelope<crate::ProofOutput<EquivalenceStatus>>, CliError> {
    let schema = load_schema(schema)?;
    prove_recording_with_schema(
        left,
        right,
        same_tie_breaking,
        contracts,
        schema.as_ref(),
        record,
        policy,
        as_of,
        false,
        crate::SearchBounds::default(),
        &ProveTerms::default(),
    )
}

/// [`prove_recording`] that also assumes the enabled assertion contracts of `contracts` pass
/// (`--assume-assertions`): a proof may rest on a unique key, NOT NULL column or other fact an
/// asserted, enabled contract states, admitted under the rule `data.assume_assertion`. The proof
/// stays conditional and lists each such fact; a declaration alone is still refused unless data
/// assumptions are authorized, and `require_check_sql` still asks for the check SQL first.
#[allow(clippy::too_many_arguments)]
pub fn prove_assuming_assertions(
    left: &str,
    right: &str,
    same_tie_breaking: bool,
    contracts: Option<&Path>,
    schema: Option<&Path>,
    record: Option<&Path>,
    policy: &AssumptionPolicy,
    as_of: Option<&str>,
) -> Result<Envelope<crate::ProofOutput<EquivalenceStatus>>, CliError> {
    let schema = load_schema(schema)?;
    prove_recording_with_schema(
        left,
        right,
        same_tie_breaking,
        contracts,
        schema.as_ref(),
        record,
        policy,
        as_of,
        true,
        crate::SearchBounds::default(),
        &ProveTerms::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn prove_recording_with_schema(
    left: &str,
    right: &str,
    same_tie_breaking: bool,
    contracts: Option<&Path>,
    schema: Option<&SchemaFile>,
    record: Option<&Path>,
    policy: &AssumptionPolicy,
    as_of: Option<&str>,
    assume_assertions: bool,
    search: crate::SearchBounds,
    terms: &ProveTerms,
) -> Result<Envelope<crate::ProofOutput<EquivalenceStatus>>, CliError> {
    // `replay` takes the moment itself
    let recorded = ProveTerms {
        now: None,
        counterexample: false,
        ..terms.clone()
    };
    if record.is_some() && recorded != ProveTerms::default() {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "a proof record holds two queries, the contracts and the schema: leave out --record, or --statements and --facts",
        ));
    }
    if record.is_some() && crate::proof_project::given() {
        // the record would name facts that a replay cannot read again
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "a proof record holds the schema and the contracts, not a project: leave out --record or --project",
        ));
    }
    if record.is_some() && !search.is_default() {
        // a replay searches with the default bounds, so it could not repeat this answer
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "a proof record keeps no search bounds: leave out --record, or --search-trials, --search-rows and --search-seed",
        ));
    }
    let search = search.config()?;
    let terms = terms.read()?;
    let pin = as_of
        .map(kumosql_prover::SnapshotPin::parse)
        .transpose()
        .map_err(|e| CliError::new(ErrorKind::BadArguments, e.to_string()))?;
    if let Some(path) = record {
        check_record_target(path)?;
    }
    let set = contracts
        .map(load_contracts)
        .transpose()?
        .unwrap_or_default();
    let (envelope, evidence) = prove_core(
        left,
        right,
        same_tie_breaking,
        &set,
        schema,
        policy,
        pin.as_ref(),
        assume_assertions,
        search,
        &terms,
    )?;
    if let Some(path) = record {
        let inputs = RecordInputs {
            left_sql: left.to_owned(),
            right_sql: right.to_owned(),
            same_tie_breaking,
            contracts: if contracts.is_some() {
                let json = set
                    .to_json()
                    .map_err(|_| CliError::internal("could not export the contracts"))?;
                Some(
                    serde_json::from_str(&json)
                        .map_err(|_| CliError::internal("invalid exported manifest"))?,
                )
            } else {
                None
            },
            schema: schema
                .map(serde_json::to_value)
                .transpose()
                .map_err(|_| CliError::internal("could not export the schema"))?,
        };
        write_record(path, &evidence.clone().with_inputs(inputs))?;
    }
    Ok(envelope)
}

/// The tables of `schema` that either query reads, as proof facts from the schema.
fn schema_facts(left: &str, right: &str, schema: Option<&SchemaFile>) -> Vec<RecordFact> {
    let Some(schema) = schema else {
        return Vec::new();
    };
    let mut read = std::collections::BTreeSet::new();
    for sql in [left, right] {
        for table in tables_named(sql) {
            let key = table.key();
            if schema.tables.contains_key(&key)
                && schema.column_source(&key).is_none_or(|s| s.is_complete())
            {
                read.insert(key);
            }
        }
    }
    read.into_iter()
        .map(|table| RecordFact {
            id: format!("schema:{table}"),
            source: FactSource::Schema,
        })
        .collect()
}

fn fact_source(origin: Origin) -> FactSource {
    match origin {
        Origin::Declared => FactSource::Declaration,
        Origin::Asserted => FactSource::Assertion,
        Origin::Warehouse => FactSource::Warehouse,
        Origin::Hypothesis => FactSource::Hypothesis,
    }
}

// The unique, NOT NULL and inclusion facts behind each contract note, by the note's text. A note
// reads `contract fact <description> is assumed, not established (...)`.
fn contract_fact_checks(
    bridge: &ProverBridge,
    notes: &[String],
) -> Vec<kumosql_prover::ContractFactCheck> {
    use kumosql_contracts::ProverFact;
    use kumosql_prover::CheckTarget;
    let mut out = Vec::new();
    for c in bridge.converted() {
        let target = match &c.target {
            ProverFact::UniqueKey { table, columns } => CheckTarget::Unique {
                table: table.clone(),
                columns: columns.clone(),
            },
            ProverFact::NotNull { table, column } => CheckTarget::NotNull {
                table: table.clone(),
                column: column.clone(),
            },
            ProverFact::ForeignKey {
                table,
                columns,
                parent,
                parent_columns,
            } => CheckTarget::ForeignKey {
                table: table.clone(),
                columns: columns.clone(),
                parent: parent.clone(),
                parent_columns: parent_columns.clone(),
            },
            _ => continue,
        };
        let prefix = format!(
            "contract fact {} is assumed, not established",
            c.description
        );
        for note in notes.iter().filter(|n| n.starts_with(&prefix)) {
            out.push(kumosql_prover::ContractFactCheck {
                text: note.clone(),
                target: target.clone(),
            });
        }
    }
    out
}

/// The subset of `set` whose facts mention at least one table referenced by `left` or `right`.
/// Matches case-insensitively and across abbreviated vs. qualified table paths so unrelated
/// tables' contracts are neither evaluated nor attached to proof evidence.
fn relevant_contracts(left: &str, right: &str, set: &ContractSet) -> ContractSet {
    if set.contracts().is_empty() {
        return ContractSet::default();
    }
    let mut query_keys = std::collections::BTreeSet::new();
    for sql in [left, right] {
        for table in tables_named(sql) {
            let key = table.key();
            if !key.is_empty() {
                query_keys.insert(key);
            }
        }
    }
    if query_keys.is_empty() {
        return ContractSet::default();
    }
    let mut filtered = ContractSet::new();
    for contract in set.contracts() {
        let relevant = contract.fact.relations().into_iter().any(|rel| {
            let fk = kumosql_sql::TableName::parse(rel.as_str()).key();
            !fk.is_empty()
                && query_keys.iter().any(|qk| {
                    qk == &fk || qk.ends_with(&format!(".{fk}")) || fk.ends_with(&format!(".{qk}"))
                })
        });
        if relevant {
            let _ = filtered.add(contract.clone());
        }
    }
    filtered
}

/// The proof itself, from declarations already loaded: the report and the record of its evidence.
#[allow(clippy::too_many_arguments)]
fn prove_core(
    left: &str,
    right: &str,
    same_tie_breaking: bool,
    set: &ContractSet,
    schema: Option<&SchemaFile>,
    policy: &AssumptionPolicy,
    pin: Option<&kumosql_prover::SnapshotPin>,
    assume_assertions: bool,
    search: kumosql_prover::SearchConfig,
    terms: &ReadTerms,
) -> Result<(Envelope<crate::ProofOutput<EquivalenceStatus>>, ProofRecord), CliError> {
    let (l, r) = if terms.statements {
        (script_input(left)?, script_input(right)?)
    } else {
        let query = |name, sql| {
            crate::sql::comparison_input(sql)
                .map_err(|e| suggest_statements(crate::sql::on_side(name, e), sql))
        };
        (query("LEFT", left)?, query("RIGHT", right)?)
    };
    let mut tables = if terms.facts.is_empty() {
        crate::sql::prover_schema_from_schema(schema)
    } else {
        build_prover_schema(schema, &terms.facts)
    };
    crate::proof_project::add_tables(&mut tables, schema)?;
    crate::parity_core::align_prover_schema_to_sqls(&mut tables, &[&l, &r]);
    let relevant = relevant_contracts(&l, &r, set);
    let bridge = ProverBridge::from_contracts(
        &relevant,
        SelectionPolicy::contractual(),
        &admission_ctx(terms.now),
    );
    let options = ProveOptions::for_caller(
        (!tables.is_empty()).then_some(tables),
        same_tie_breaking,
        search,
    );
    let bridged = if terms.statements {
        prove_statements_with_bridge(&l, &r, &bridge, &options)
    } else {
        prove_equivalent_with_bridge(&l, &r, &bridge, &options)
    };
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
    let excluded_contracts = exclusions(&relevant, &bridge, &bridged.applied, &consumed_carried);
    // The dependencies the contracts add to the schema are part of what the proof used, so
    // assess assumptions and collect fd rule IDs against the contract-augmented schema.
    let mut effective = options.clone();
    let mut with_contracts = options.schema.clone().unwrap_or_default();
    bridge.apply(&mut with_contracts);
    effective.schema = (!with_contracts.is_empty()).then_some(with_contracts);
    // a report compares two sources: identical text is the same query (by reflexivity), and so
    // is text that differs only in layout
    let layout_only = !terms.statements
        && l != r
        && !bridged.result.proven()
        && !bridged.result.timed_out
        && kumosql_rewrite::layout_only_change(&l, &r);
    let mut result = if layout_only {
        kumosql_prover::EquivalenceResult::reflexive_layout_only(bridged.result)
    } else {
        kumosql_prover::EquivalenceResult::reflexive(bridged.result, &l, &r)
    };
    // A layout-only pair proven this way is one query: the report reads it as one, as it does
    // identical text (a re-cased function name is not another expression that can fail).
    let r = if layout_only { l.clone() } else { r };
    let star = if terms.statements {
        Vec::new()
    } else {
        kumosql_prover::star_columns::apply(&l, &r, &mut result, options.schema.as_ref())
    };
    let mut report = kumosql_prover::assess_assumptions(&l, &r, &result, &effective);
    for text in &star {
        report = report.with_data_assumption(text.clone());
    }
    // With --assume-assertions: the premises of the applied facts that an enabled assertion
    // contract states (the contractual bridge already leaves out disabled, expired and failed
    // contracts) are assumed to pass. Declared-only contracts are not among them.
    let assumed: Vec<String> = if assume_assertions {
        bridged
            .applied
            .applied
            .iter()
            .filter(|a| {
                relevant
                    .contracts()
                    .iter()
                    .filter(|c| c.fact.id() == a.fact)
                    .any(|c| c.origin == kumosql_facts::Origin::Asserted && !c.disabled)
            })
            .filter_map(|a| a.premise())
            .collect()
    } else {
        Vec::new()
    };
    let decision = report.decide_assuming(policy, &assumed);
    let admission = decision.admission;

    let mut facts: Vec<RecordFact> = applied_facts
        .iter()
        .map(|id| RecordFact {
            id: id.as_str().to_owned(),
            source: relevant
                .contracts()
                .iter()
                .find(|c| c.fact.id() == *id)
                .map_or(FactSource::Declaration, |c| fact_source(c.origin)),
        })
        .collect();
    facts.extend(schema_facts(&l, &r, schema));
    facts.sort_by(|a, b| a.id.cmp(&b.id));
    facts.dedup();
    let mut evidence = ProofRecord::from_result(&result, facts);
    evidence = evidence.with_fd_rules(kumosql_prover::fd_rule_ids(
        bridged.rewritten_left.as_deref().unwrap_or(&l),
        bridged.rewritten_right.as_deref().unwrap_or(&r),
        &effective,
    ));
    // the contract notes are assumptions of this proof too
    for note in &bridged.notes.assumptions {
        if !evidence.assumptions.contains(note) {
            evidence.assumptions.push(note.clone());
        }
    }
    for text in &star {
        if !evidence.assumptions.contains(text) {
            evidence.assumptions.push(text.clone());
        }
    }

    let mut listed = crate::sql::assumptions(
        std::mem::take(&mut result.assumptions),
        left,
        right,
        same_tie_breaking,
    );
    for text in &star {
        if !listed.contains(text) {
            listed.push(text.clone());
        }
    }
    if terms.statements {
        // the blocks around a SQLX query are compared too
        listed.retain(|t| t != crate::sql::SQLX_NOTE);
    }
    if report.error_caveat_dropped() {
        listed.retain(|t| t != kumosql_prover::canonical::ERRORS_ASSUMPTION);
    }
    let classified = report.assumptions();
    let mut assumption_details = crate::sql::assumption_details(&classified, &listed);
    // A contract fact is assumed under its description: the typed parts of the facts the bridge
    // converted give each note a subject and a check.
    let contract_facts = contract_fact_checks(&bridge, &bridged.notes.assumptions);
    for note in &bridged.notes.assumptions {
        let subject = contract_facts
            .iter()
            .find(|c| c.text == *note)
            .map(|c| c.target.subject());
        let item = kumosql_prover::Assumption::declared(
            kumosql_prover::AssumptionCategory::Data,
            "contract_declaration",
            subject,
            note,
        );
        if !assumption_details.contains(&item) {
            assumption_details.push(item);
        }
    }

    let assumption_sql = kumosql_prover::assumption_checks(
        &assumption_details,
        options.schema.as_ref(),
        pin,
        &contract_facts,
    );

    let envelope = Envelope::new(
        Command::Prove,
        crate::ProofOutput {
            status: result.status,
            proof_outcome: report.outcome(),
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
                skipped_joins: bridged
                    .skipped_shortcuts
                    .into_iter()
                    .map(|s| SkippedJoin {
                        side: s.side,
                        source: s.source,
                        reference: s.reference,
                        reason: s.reason,
                    })
                    .collect(),
            }),
            method: result.proof_method,
            assumptions: listed,
            assumption_details,
            assumption_sql,
            error_preservation: Some(report.error_preservation.clone()),
            counterexample: result.counterexample.filter(|_| terms.counterexample),
            record: Some(evidence.clone()),
        },
    );
    Ok((envelope, evidence))
}

// ================================================================================ proof records

/// The most a proof record may hold. A record holds two queries and the declarations they ran
/// under, never a project.
const MAX_RECORD_BYTES: u64 = 16 * 1024 * 1024;

// A record is never written through a link or over something that is not a file, and the folder
// it goes in must exist: the command creates one file and nothing else.
fn check_record_target(path: &Path) -> Result<(), CliError> {
    check_write_target(path, "--record")
}

/// The same check for the file that `flag` names.
pub(crate) fn check_write_target(path: &Path, flag: &str) -> Result<(), CliError> {
    let bad = |message: String| CliError::new(ErrorKind::BadArguments, message);
    if let Ok(meta) = kumosql_pipeline::fs_paths::symlink_metadata(path) {
        if !meta.is_file() {
            return Err(bad(format!(
                "the {flag} path exists and is not a regular file; nothing was written"
            )));
        }
    }
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    if !parent.is_dir() {
        return Err(bad(format!("the folder of the {flag} path does not exist")));
    }
    Ok(())
}

/// `path` made absolute with Windows' extended-length prefix, also when its last parts do not
/// exist yet (`extended_path` alone would prefix an unnormalized path then).
pub(crate) fn extended_target(path: &Path) -> std::path::PathBuf {
    let mut missing = Vec::new();
    let mut current = path;
    loop {
        if current.exists() {
            let mut base = kumosql_pipeline::loader::extended_path(current);
            for part in missing.iter().rev() {
                base.push(part);
            }
            return base;
        }
        match (current.file_name(), current.parent()) {
            (Some(name), Some(parent)) => {
                missing.push(name.to_owned());
                current = if parent.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    parent
                };
            }
            _ => return path.to_path_buf(),
        }
    }
}

fn write_record(path: &Path, record: &ProofRecord) -> Result<(), CliError> {
    let target = extended_target(path);
    kumosql_pipeline::fs_paths::write(&target, record.to_json_pretty()).map_err(|_| {
        CliError::new(
            ErrorKind::NotReadable,
            format!(
                "cannot write the proof record {}",
                crate::display_name(path)
            ),
        )
    })
}

/// What re-checking a proof record found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayVerdict {
    /// The pair reproduces: the same status and the same normalized fingerprints.
    StillHolds,
    Invalidated,
}

/// Why a record is, or is not, still good.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayReason {
    Reproduced,
    /// A fact the proof used is no longer declared (or no longer in the schema).
    FactsNotDeclared,
    /// The pair now has another status.
    StatusChanged,
    /// The normalized queries are no longer the ones the record names.
    FingerprintsChanged,
}

#[derive(Debug, Serialize)]
pub struct ReplayOutput {
    pub verdict: ReplayVerdict,
    pub reason_code: ReplayReason,
    pub reason: String,
    pub recorded_status: kumosql_prover::RecordStatus,
    pub current_status: kumosql_prover::RecordStatus,
    /// The recorded facts that are no longer declared, by fact ID or `schema:<table>`.
    pub missing_facts: Vec<String>,
    /// The set of rules that fired is not the recorded one.
    pub rules_changed: bool,
    pub recorded_version: String,
    pub recorded_commit: Option<String>,
    /// This build is not the one that made the record. Replay re-proves the pair with this
    /// build, so a differing version is a note, not a verdict.
    pub version_changed: bool,
}

/// Re-check a proof record offline. The record's own queries and declarations are proved again
/// with this build; `contracts` and `schema` replace the recorded declarations with the current
/// ones, which is how a changed declaration invalidates a record. Nothing is written, and no query
/// text appears in the report.
pub fn replay(
    record: &Path,
    contracts: Option<&Path>,
    schema: Option<&Path>,
) -> Result<Envelope<ReplayOutput>, CliError> {
    let schema = load_schema(schema)?;
    replay_with_schema(record, contracts, schema.as_ref())
}

pub(crate) fn replay_with_schema(
    record: &Path,
    contracts: Option<&Path>,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<ReplayOutput>, CliError> {
    let text = read_text_file(
        record,
        "proof record",
        MAX_RECORD_BYTES,
        ErrorKind::NotReadable,
    )?;
    let recorded =
        ProofRecord::from_json(&text).map_err(|e| CliError::new(ErrorKind::BadInput, e))?;
    let inputs = recorded.inputs.clone().ok_or_else(|| {
        CliError::new(
            ErrorKind::BadInput,
            "the proof record has no inputs to replay: write it with --record",
        )
    })?;
    let invalid = |what: &str| {
        CliError::new(
            ErrorKind::BadInput,
            format!("the proof record holds invalid {what}"),
        )
    };
    let set = match (contracts, &inputs.contracts) {
        (Some(path), _) => load_contracts(path)?,
        (None, Some(manifest)) => {
            ContractSet::from_json(&manifest.to_string()).map_err(|_| invalid("contracts"))?
        }
        (None, None) => ContractSet::default(),
    };
    let current_schema: Option<SchemaFile> = match (schema, &inputs.schema) {
        (Some(s), _) => Some(s.clone()),
        (None, Some(value)) => {
            Some(serde_json::from_value(value.clone()).map_err(|_| invalid("a schema"))?)
        }
        (None, None) => None,
    };
    let (_, fresh) = prove_core(
        &inputs.left_sql,
        &inputs.right_sql,
        inputs.same_tie_breaking,
        &set,
        current_schema.as_ref(),
        &AssumptionPolicy::default(),
        None,
        false,
        Default::default(),
        &ReadTerms {
            now: crate::project_scan::contracts_now(),
            ..Default::default()
        },
    )?;

    // for the report: the proof above admits only the contracts of its tables
    crate::unused_contracts::admit(
        &relevant_contracts(&inputs.left_sql, &inputs.right_sql, &set),
        SelectionPolicy::contractual(),
    );
    let declared: std::collections::BTreeSet<String> = set
        .contracts()
        .iter()
        .filter(|c| !c.disabled)
        .map(|c| c.fact.id().as_str().to_owned())
        .collect();
    let missing_facts: Vec<String> = recorded
        .facts
        .iter()
        .filter(|fact| match fact.source {
            FactSource::Schema => !fact.id.strip_prefix("schema:").is_some_and(|table| {
                current_schema
                    .as_ref()
                    .is_some_and(|s| s.tables.contains_key(table))
            }),
            _ => !declared.contains(&fact.id),
        })
        .map(|fact| fact.id.clone())
        .collect();

    let recorded_ids: std::collections::BTreeSet<&str> =
        recorded.facts.iter().map(|f| f.id.as_str()).collect();
    let unrecorded_facts: Vec<String> = fresh
        .facts
        .iter()
        .filter(|fact| !recorded_ids.contains(fact.id.as_str()))
        .map(|fact| fact.id.clone())
        .collect();

    let (verdict, reason_code, reason) = if !missing_facts.is_empty() {
        (
            ReplayVerdict::Invalidated,
            ReplayReason::FactsNotDeclared,
            format!(
                "{} fact(s) the proof used are no longer declared",
                missing_facts.len()
            ),
        )
    } else if !unrecorded_facts.is_empty() {
        (
            ReplayVerdict::Invalidated,
            ReplayReason::FactsNotDeclared,
            format!(
                "the replay relied on {} fact(s) not listed in the record",
                unrecorded_facts.len()
            ),
        )
    } else if fresh.status != recorded.status {
        (
            ReplayVerdict::Invalidated,
            ReplayReason::StatusChanged,
            format!(
                "the pair was {} and is now {}",
                status_word(recorded.status),
                status_word(fresh.status)
            ),
        )
    } else if fresh.left_fingerprint != recorded.left_fingerprint
        || fresh.right_fingerprint != recorded.right_fingerprint
    {
        (
            ReplayVerdict::Invalidated,
            ReplayReason::FingerprintsChanged,
            "the normalized queries differ from the ones the record names".to_string(),
        )
    } else {
        (
            ReplayVerdict::StillHolds,
            ReplayReason::Reproduced,
            format!(
                "the pair is {} again, with the same normalized fingerprints",
                status_word(fresh.status)
            ),
        )
    };
    Ok(Envelope::new(
        Command::Replay,
        ReplayOutput {
            verdict,
            reason_code,
            reason,
            recorded_status: recorded.status,
            current_status: fresh.status,
            missing_facts,
            rules_changed: fresh.rule_ids != recorded.rule_ids,
            version_changed: recorded.kumosql_version != kumosql_prover::KUMOSQL_VERSION
                || recorded.kumosql_commit.as_deref() != kumosql_prover::kumosql_commit(),
            recorded_version: recorded.kumosql_version,
            recorded_commit: recorded.kumosql_commit,
        },
    ))
}

fn status_word(status: kumosql_prover::RecordStatus) -> &'static str {
    match status {
        kumosql_prover::RecordStatus::Proven => "proven",
        kumosql_prover::RecordStatus::NotEquivalent => "not equivalent",
        kumosql_prover::RecordStatus::Unknown => "unknown",
    }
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

/// How `checks` names tables and the rows it finds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct CheckNaming {
    /// `TABLE=COLUMN[,COLUMN]`: the columns that identify a row of a table. A check of single
    /// rows then returns one row per bad row, with these columns, in place of a count.
    pub identity: Vec<String>,
    /// `TABLE=PATH`: the BigQuery path the violation query reads for a table of the manifest.
    pub tables: Vec<String>,
}

/// `TABLE=value[,value]` arguments by table, for tables that `known` has. No message repeats a
/// name.
fn by_table(
    flag: &str,
    form: &str,
    specs: &[String],
    known: &BTreeSet<&str>,
) -> Result<BTreeMap<String, Vec<String>>, CliError> {
    let bad = |message: String| CliError::new(ErrorKind::BadArguments, message);
    let mut entries = BTreeMap::new();
    for spec in specs {
        let clean = |text: &str| text.trim().trim_matches('`').to_string();
        let parsed = spec
            .split_once('=')
            .map(|(table, values)| (clean(table), values.split(',').map(clean).collect()))
            .filter(|(table, values): &(String, Vec<String>)| {
                !table.is_empty() && values.iter().all(|value| !value.is_empty())
            });
        let Some((table, values)) = parsed else {
            return Err(bad(format!("{flag} expects {form}")));
        };
        if !known.contains(table.as_str()) {
            return Err(bad(format!(
                "{flag} names a table that no contract of the manifest is about"
            )));
        }
        if entries.insert(table, values).is_some() {
            return Err(bad(format!("{flag} names one table twice")));
        }
    }
    Ok(entries)
}

/// Render each format independently. SQLX can be unsafe even when plain SQL is supported.
pub fn checks(contracts: &Path, schema: Option<&Path>) -> Result<Envelope<ChecksOutput>, CliError> {
    checks_with(contracts, &CheckNaming::default(), schema)
}

/// [`checks`] with the rows and tables named as `naming` says.
pub fn checks_with(
    contracts: &Path,
    naming: &CheckNaming,
    schema: Option<&Path>,
) -> Result<Envelope<ChecksOutput>, CliError> {
    load_schema(schema)?;
    let set = load_contracts(contracts)?;
    let known: BTreeSet<&str> = set
        .contracts()
        .iter()
        .flat_map(|c| c.fact.relations())
        .map(|relation| relation.as_str())
        .collect();
    let identity = by_table(
        "--identity",
        "TABLE=COLUMN[,COLUMN]",
        &naming.identity,
        &known,
    )?;
    let tables = by_table("--table", "TABLE=PATH", &naming.tables, &known)?;
    let identified = |mut options: CheckOptions| {
        for (table, columns) in &identity {
            options = options.identity(table.as_str(), columns.iter().map(String::as_str));
        }
        options
    };
    let mut options = identified(CheckOptions::new());
    for (table, path) in &tables {
        let [path] = path.as_slice() else {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "--table expects TABLE=PATH",
            ));
        };
        options = options.bind(table.as_str(), TableRef::table(path.as_str()));
    }
    let checks = set
        .contracts()
        .iter()
        .map(|c| Check {
            id: c.label.clone().unwrap_or_default(),
            disabled: c.disabled,
            fact: c.fact.id(),
            violation_sql: violation_sql(&c.fact, &options).into(),
            dataform_assertion: dataform_assertion(
                &c.fact,
                &identified(assertion_options(&c.fact)),
            )
            .into(),
        })
        .collect();
    Ok(Envelope::new(Command::Checks, ChecksOutput { checks }))
}

/// Write the facts of a contract manifest into `schema` under the contractual policy, as `prove
/// --contracts` does. Nothing a manifest says is
/// checked here: the caller decides whether to authorize the result.
pub(crate) fn apply_contracts(set: &ContractSet, schema: &mut ProverSchema) {
    let bridge = crate::unused_contracts::admit(set, SelectionPolicy::contractual());
    bridge.apply(schema);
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
            &admission_ctx(None),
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
        kumosql_pipeline::fs_paths::create_dir_all(&dir).unwrap();
        let path = dir.join("contracts.json");
        kumosql_pipeline::fs_paths::write(&path, &json).unwrap();
        let env = prove_with_contracts(left, right, false, Some(&path), None).unwrap();
        let _ = kumosql_pipeline::fs_paths::remove_dir_all(&dir);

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

    fn unique_contract(table: &str, col: &str, label: &str) -> Contract {
        let mut c = Contract::declared(Fact::Unique(kumosql_facts::UniqueFact {
            scope: kumosql_facts::Scope::all(table),
            columns: vec![col.into()],
            matching: kumosql_facts::Matching::NullSafe,
        }));
        c.label = Some(label.to_string());
        c
    }

    #[test]
    fn prove_filters_contracts_to_referenced_tables_and_replay_tracks_used_facts() {
        let mut set = ContractSet::named("filter");
        let orders_c = unique_contract("proj.ds.orders", "id", "orders_pk");
        let items_c = unique_contract("proj.ds.items", "item_id", "items_pk");
        let users_c = unique_contract("proj.ds.users", "user_id", "users_pk");
        let orders_id = orders_c.fact.id();
        let items_id = items_c.fact.id();
        let users_id = users_c.fact.id();
        set.add(orders_c.clone()).unwrap();
        set.add(items_c).unwrap();
        set.add(users_c).unwrap();

        let dir =
            std::env::temp_dir().join(format!("kumosql_filter_contracts_{}", std::process::id()));
        kumosql_pipeline::fs_paths::create_dir_all(&dir).unwrap();
        let contracts_path = dir.join("facts.json");
        let only_orders_path = dir.join("orders_only.json");
        let empty_path = dir.join("empty.json");
        let record_path = dir.join("record.json");
        kumosql_pipeline::fs_paths::write(&contracts_path, set.to_json().unwrap()).unwrap();

        let mut only_orders = ContractSet::named("orders_only");
        only_orders.add(orders_c).unwrap();
        kumosql_pipeline::fs_paths::write(&only_orders_path, only_orders.to_json().unwrap())
            .unwrap();
        kumosql_pipeline::fs_paths::write(
            &empty_path,
            ContractSet::named("empty").to_json().unwrap(),
        )
        .unwrap();

        // Zero tables read: no contracts attached anywhere.
        let env = prove_with_contracts(
            "SELECT 1 AS a",
            "SELECT 1 AS a",
            false,
            Some(&contracts_path),
            None,
        )
        .unwrap();
        let details = env.report.details.as_ref().unwrap();
        assert!(details.applied_facts.is_empty(), "{details:?}");
        assert!(details.contract_assumptions.is_empty(), "{details:?}");
        assert!(
            !env.report
                .assumption_details
                .iter()
                .any(|a| a.code == "contract_declaration"
                    || a.category == kumosql_prover::AssumptionCategory::Data),
            "{:?}",
            env.report.assumption_details
        );
        assert!(
            env.report.assumption_sql.is_empty(),
            "{:?}",
            env.report.assumption_sql
        );
        assert!(env.report.record.as_ref().unwrap().facts.is_empty());

        // Only `proj.ds.orders` read: unrelated `items` and `users` facts are excluded.
        let env = prove_recording(
            "SELECT DISTINCT id FROM proj.ds.orders",
            "SELECT id FROM proj.ds.orders",
            false,
            Some(&contracts_path),
            None,
            Some(&record_path),
            &AssumptionPolicy::default(),
            None,
        )
        .unwrap();
        assert_eq!(serde_json::to_value(&env).unwrap()["status"], "proven");
        let details = env.report.details.as_ref().unwrap();
        assert_eq!(details.applied_facts, vec![orders_id.clone()]);
        assert!(!details.applied_facts.contains(&items_id));
        assert!(!details.applied_facts.contains(&users_id));
        let rec_fact_ids: Vec<&str> = env
            .report
            .record
            .as_ref()
            .unwrap()
            .facts
            .iter()
            .map(|f| f.id.as_str())
            .collect();
        assert_eq!(rec_fact_ids, vec![orders_id.as_str()]);

        // Replay with full set or with unrelated contracts removed still holds.
        for path in [&contracts_path, &only_orders_path] {
            let replayed = replay(&record_path, Some(path), None).unwrap();
            assert_eq!(replayed.report.verdict, ReplayVerdict::StillHolds);
            assert_eq!(replayed.report.reason_code, ReplayReason::Reproduced);
        }
        // Replay with the genuinely used contract removed is invalidated.
        let invalidated = replay(&record_path, Some(&empty_path), None).unwrap();
        assert_eq!(invalidated.report.verdict, ReplayVerdict::Invalidated);
        assert_eq!(
            invalidated.report.reason_code,
            ReplayReason::FactsNotDeclared
        );
        assert!(invalidated
            .report
            .missing_facts
            .contains(&orders_id.as_str().to_owned()));

        let _ = kumosql_pipeline::fs_paths::remove_dir_all(&dir);
    }

    #[test]
    fn prove_with_schema_file_expands_uppercase_table_star() {
        let schema =
            SchemaFile::parse_ddl("CREATE TABLE `PROJ.DS.ORDERS` (c0 INT64, c1 STRING);").unwrap();
        let env = prove_with_contracts_and_schema(
            "SELECT * FROM `PROJ.DS.ORDERS`",
            "SELECT c0, c1 FROM `PROJ.DS.ORDERS`",
            false,
            None,
            Some(&schema),
            &AssumptionPolicy::default(),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&env).unwrap()["status"],
            "proven",
            "{:?}",
            env.report
        );
    }

    #[test]
    fn prove_with_policy_classifies_contract_key_and_exact_value_as_data() {
        let mut set = ContractSet::named("untyped_key");
        set.add(unique_contract("proj.ds.orders", "id", "orders_pk"))
            .unwrap();
        let dir = std::env::temp_dir().join(format!("kumosql_policy_data_{}", std::process::id()));
        kumosql_pipeline::fs_paths::create_dir_all(&dir).unwrap();
        let path = dir.join("facts.json");
        kumosql_pipeline::fs_paths::write(&path, set.to_json().unwrap()).unwrap();

        let left = "SELECT DISTINCT id FROM proj.ds.orders";
        let right = "SELECT id FROM proj.ds.orders";
        let strict = prove_with_policy(
            left,
            right,
            false,
            Some(&path),
            None,
            &AssumptionPolicy::default(),
        )
        .unwrap();
        assert!(!strict.report.admission.permitted);
        assert!(!strict.report.assumption_details.iter().any(|a| {
            a.category == kumosql_prover::AssumptionCategory::User || a.code == "unclassified"
        }));

        let no_data = prove_with_policy(
            left,
            right,
            false,
            Some(&path),
            None,
            &AssumptionPolicy::parse("universal,execution", None).unwrap(),
        )
        .unwrap();
        assert!(!no_data.report.admission.permitted);

        let with_data = prove_with_policy(
            left,
            right,
            false,
            Some(&path),
            None,
            &AssumptionPolicy::parse("universal,execution,data", None).unwrap(),
        )
        .unwrap();
        assert!(
            with_data.report.admission.permitted,
            "{:?}",
            with_data.report
        );

        let _ = kumosql_pipeline::fs_paths::remove_dir_all(&dir);
    }

    #[test]
    fn contracts_admit_deduplicates_reason_codes() {
        let mut set = ContractSet::named("dup_evidence");
        set.add(unique_contract("proj.ds.orders", "id", "orders_pk_a"))
            .unwrap();
        set.add(unique_contract("proj.ds.orders", "id", "orders_pk_b"))
            .unwrap();
        let dir =
            std::env::temp_dir().join(format!("kumosql_dedup_reasons_{}", std::process::id()));
        kumosql_pipeline::fs_paths::create_dir_all(&dir).unwrap();
        let path = dir.join("facts.json");
        kumosql_pipeline::fs_paths::write(&path, set.to_json().unwrap()).unwrap();

        let env =
            crate::contracts_admit(&path, crate::AdmitPolicy::Strict, None, None, None).unwrap();
        assert_eq!(env.report.excluded.len(), 1);
        assert_eq!(env.report.excluded[0].reason_codes, vec!["not_verified"]);

        let _ = kumosql_pipeline::fs_paths::remove_dir_all(&dir);
    }
}

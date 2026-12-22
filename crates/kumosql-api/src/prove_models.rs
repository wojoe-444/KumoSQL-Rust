//! `kumosql prove-models`: do two models of one project return the same rows?
//!
//! The proof goes layer by layer ([`kumosql_refactor::pipeline_equivalence::prove_models`]):
//! upstream models that are proved equal stand for each other, then the two models are compared,
//! and when that is not enough the models upstream are pasted in as subqueries. Columns are
//! compared by position.
//!
//! What the proof may rest on is stated by [`RefactorAdmission`]. Two kinds of premise come from
//! outside the project's own SQL and are never admitted on the strength of an assertion that
//! states something else:
//!
//! * the saved crosswalk (`kumosql equivalence add --whole`), read only when asked for and used
//!   only when no admitted proof does without it;
//! * the contracts of a manifest. By default only those that an enabled assertion states.
//!
//! When nothing is proved and both models can be written over source tables alone, a bounded
//! search looks for source rows on which they differ. Nothing is contacted or written.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use kumosql_contracts::{ContractSet, ProverBridge, ProverFact};
use kumosql_facts::admission::SelectionPolicy;
use kumosql_pipeline::actions::{read_gaps, ActionUnknown};
use kumosql_pipeline::{InputResolution, Pipeline, SchemaFile};
use kumosql_prover::admission::{Admission, AdmissionCode, AdmissionPolicy, AdmissionReason};
use kumosql_prover::{EquivalenceStatus, ProveOptions, ProverSchema};
use kumosql_refactor::assumed_facts::{
    add_active_assertions, assume_active_assertions, AssumedSchema, FactOutcome,
};
use kumosql_refactor::pipeline_equivalence::{
    self as engine, Equivalence, PipelineResult, ProveModelsOptions,
};
use serde::Serialize;
use serde_json::Value;

use crate::parity_analysis::{bad_args, bad_input, parse_timeout, FloatArg};
use crate::project_scan::load_project_and_views;
use crate::{
    load_schema, CliError, Command, CongruenceArgs, Envelope, RefactorAdmission, SearchBounds,
};

/// What `prove-models` takes besides the project.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProveModelsArgs {
    /// The two models: an exact key, or the one key that ends with the name.
    pub left: String,
    pub right: String,
    /// A compiled Dataform graph of the project.
    pub compiled: Option<PathBuf>,
    /// What the proof may rest on. Its `admit` takes `universal`, `data` and `execution`.
    pub admission: RefactorAdmission,
    /// Assume tied rows are broken the same way in both models.
    pub same_tie_breaking: bool,
    /// Accept that a `LIMIT` picks the same rows whenever it runs.
    pub stable_selection: bool,
    /// Also prove by congruence.
    pub congruence: CongruenceArgs,
    /// When nothing is proved, also list the facts the two would be equal under.
    pub conditions: bool,
    /// Let the proof assume the saved whole-table equivalences (`kumosql equivalence add
    /// --whole`). Only `--admit data` admits a proof that needs one.
    pub equivalences: bool,
    /// The folder of the saved crosswalk (default: the KumoSQL data folder).
    pub data_dir: Option<PathBuf>,
    /// How hard to look for rows on which the two differ.
    pub search: SearchBounds,
    /// A time limit for each proof, in seconds.
    pub timeout_seconds: Option<FloatArg>,
}

/// The body of a `kumosql/prove-models/v1` document.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProveModelsOutput {
    /// The keys the two names resolved to.
    pub left: String,
    pub right: String,
    /// `equivalent`, `conditional` (equal under `conditions`), `not_equivalent` (with a
    /// `counterexample`) or `unknown`. It says what was found; `admission` says whether the one
    /// may stand for the other.
    pub status: &'static str,
    pub reason: String,
    /// How it was proved: `same`, `layers`, `inlined` or `congruence`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    /// The upstream models found equal, `member ≡ representative`.
    pub lemmas: Vec<String>,
    /// The saved equivalences the proof used.
    pub equivalences: Vec<String>,
    /// The saved equivalences a proof cannot assume, and why.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped_equivalences: Vec<String>,
    pub assumptions: Vec<String>,
    pub admission: Admission,
    /// `unconditional`, `scoped`, `conditional` or `unresolved`.
    pub proof_outcome: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fact_dependencies: Vec<Value>,
    pub fact_admission: Value,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<Value>,
    /// Source rows on which the two models return different rows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counterexample: Option<Value>,
    /// Contract facts, and facts of the project's own configs, that the proof could not use.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub excluded_contracts: Vec<String>,
    /// Each prover call behind the verdict, and whether automatic use may rest on it.
    pub proofs: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timed_out: Option<bool>,
    pub unread: Vec<ActionUnknown>,
    pub resolution: InputResolution,
}

/// Prove that two models of a project return the same rows, or find source rows on which they
/// differ.
pub fn prove_models(
    project_dir: &Path,
    args: &ProveModelsArgs,
    schema: Option<&Path>,
) -> Result<Envelope<ProveModelsOutput>, CliError> {
    prove_models_with_schema(project_dir, args, load_schema(schema)?.as_ref())
}

pub(crate) fn prove_models_with_schema(
    project_dir: &Path,
    args: &ProveModelsArgs,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<ProveModelsOutput>, CliError> {
    // every field is listed: a new one does not compile until it is used here
    let ProveModelsArgs {
        left,
        right,
        compiled,
        admission,
        same_tie_breaking,
        stable_selection,
        congruence: CongruenceArgs {
            congruence,
            shared_choice,
        },
        conditions,
        equivalences,
        data_dir,
        search,
        timeout_seconds,
    } = args;
    if *shared_choice && !*congruence {
        return Err(bad_args("--shared-choice needs --congruence"));
    }
    if data_dir.is_some() && !*equivalences {
        return Err(bad_args("--data-dir needs --equivalences"));
    }
    let search = search.config()?;
    let timeout = parse_timeout(*timeout_seconds, "--timeout-seconds")?;
    let crate::refactor_admission::ResolvedAdmission {
        assume,
        policy,
        execution,
        check_sql,
        withheld,
        contracts,
    } = admission.resolve_admitting_execution()?;
    let (declared, skipped_equivalences) = if *equivalences {
        engine::saved_declarations(&crate::equivalence::readable(data_dir.as_deref())?)
    } else {
        (Vec::new(), Vec::new())
    };
    let pipeline = load_project_and_views(project_dir, schema, compiled.as_deref())?;
    let declared = in_project(&pipeline, declared);
    let left = resolve(&pipeline, left)?;
    let right = resolve(&pipeline, right)?;

    let mut facts = engine::prover_schema(&pipeline);
    if assume || check_sql || policy.authorized_facts {
        add_active_assertions(&pipeline, &mut facts, &Default::default());
    }
    let mut assumed = assume_active_assertions(
        &pipeline,
        &mut facts,
        &Default::default(),
        &withheld,
        assume,
        policy,
    );
    let bridge = contracts
        .as_ref()
        .map(|set| Arc::new(contract_facts(set, assume, &mut facts, &mut assumed)));
    if check_sql && !assumed.admission.authorized_facts {
        assumed.attach_checks();
    }

    let attempt = |declared: &[Equivalence]| {
        let options = ProveModelsOptions {
            declared: declared.to_vec(),
            schema: Some(facts.clone()),
            edited_copy: false,
            conditional: *conditions,
            // the search below reads the two models over source tables only
            bounded_check: None,
            timeout,
            contracts: bridge.clone(),
            admission: assumed.admission,
            stable_selection: *stable_selection,
            congruence: *congruence,
            shared_choice: *shared_choice,
            admit_execution: execution,
            same_tie_breaking: *same_tie_breaking,
        };
        engine::prove_models(&pipeline, &left, &right, &options)
            // the engine's message can quote the SQL it could not parse
            .map_err(|_| bad_input(format!("the query of {left} cannot be read")))
    };
    let mut result = attempt(&[])?;
    let mut used: &[Equivalence] = &[];
    if !declared.is_empty() && !result.admitted() {
        let mut with = attempt(&declared)?;
        if !policy.authorized_facts {
            refuse_declared(&mut with);
        }
        if !result.proven() || with.admitted() {
            result = with;
            used = &declared;
        }
    }

    let proved = result.proven();
    let counterexample = if proved || result.status == "conditional" {
        None
    } else {
        let mut schema = facts.clone();
        if let Some(bridge) = &bridge {
            bridge.apply(&mut schema);
        }
        let options = ProveOptions {
            compare_names: false,
            timeout,
            ..ProveOptions::for_caller(
                (!schema.is_empty()).then_some(schema),
                *same_tie_breaking,
                search,
            )
        };
        differing_rows(&pipeline, &left, &right, used, &options)?
    };
    let (status, reason, admission) = match &counterexample {
        Some((_, reason)) => (
            "not_equivalent",
            reason.clone(),
            Admission::refuse(AdmissionReason::new(
                AdmissionCode::Witness,
                "source rows were found on which the two models return different rows",
            )),
        ),
        None => (
            match result.status.as_str() {
                "equivalent" => "equivalent",
                "conditional" => "conditional",
                _ => "unknown",
            },
            result.reason.clone(),
            result.admission.clone(),
        ),
    };
    let proof_outcome = outcome(&assumed, &result);
    let (fact_dependencies, assumptions) = if proved {
        let mut lines = result.assumptions.clone();
        lines.extend(assumed.assumption_lines(&result.assumptions));
        (assumed.dependencies(&result.assumptions), lines)
    } else {
        (Vec::new(), result.assumptions.clone())
    };
    Ok(Envelope::new(
        Command::ProveModels,
        ProveModelsOutput {
            left,
            right,
            status,
            reason,
            method: (!result.method.is_empty()).then(|| result.method.clone()),
            lemmas: result.lemmas,
            equivalences: result.equivalences,
            skipped_equivalences,
            assumptions,
            admission,
            proof_outcome,
            fact_dependencies,
            fact_admission: assumed.to_json(),
            conditions: result.conditions,
            counterexample: counterexample.map(|(rows, _)| rows),
            excluded_contracts: result.excluded_contracts,
            proofs: result.proofs.iter().map(|p| p.to_json()).collect(),
            timed_out: result.timed_out.then_some(true),
            unread: read_gaps(&pipeline),
            resolution: pipeline.input_resolution(),
        },
    ))
}

/// The model `name` names. The message lists model keys only.
fn resolve(pipeline: &Pipeline, name: &str) -> Result<String, CliError> {
    if name.trim().is_empty() {
        return Err(bad_args("give the names of two models"));
    }
    engine::resolve_model(pipeline, name).map_err(bad_args)
}

/// The saved equivalences under the project's own keys: an entry may leave out the project (or
/// dataset) of a table that the project spells in full.
fn in_project(pipeline: &Pipeline, declared: Vec<Equivalence>) -> Vec<Equivalence> {
    let key = |name: &str| {
        pipeline
            .resolve(name)
            .filter(|key| key.to_lowercase().ends_with(&format!(".{name}")))
            .unwrap_or_else(|| name.to_string())
    };
    declared
        .iter()
        .map(|e| Equivalence::new(&key(&e.representative), &key(&e.member)))
        .filter(|e| e.representative != e.member)
        .collect()
}

/// The facts of a contract manifest, for [`ProveModelsOptions::contracts`].
///
/// Without `assume` they are declarations like the project's own: a proof may use them and only an
/// explicit authorization admits it. With `assume` only the contracts an enabled assertion states
/// take part, and they are authorized. That authorization covers the whole schema, so when no
/// assertion of the project had set it, the project's bare declarations are taken out first.
fn contract_facts(
    set: &ContractSet,
    assume: bool,
    facts: &mut ProverSchema,
    assumed: &mut AssumedSchema,
) -> ProverBridge {
    let policy = if assume {
        SelectionPolicy::active_assertions()
    } else {
        SelectionPolicy::contractual()
    };
    let bridge = ProverBridge::from_contracts(set, policy, &crate::unused_contracts::context());
    if !assume {
        return bridge;
    }
    let applied = bridge.apply(&mut facts.clone());
    if applied.applied.is_empty() {
        return bridge;
    }
    if !assumed.admission.authorized_facts {
        for table in facts.tables.values_mut() {
            table.unique_keys.clear();
            table.not_null.clear();
            table.scoped_unique_keys.clear();
            table.foreign_keys.clear();
            table.functional_dependencies.clear();
            table.not_nan.clear();
        }
        for fact in assumed.facts.iter_mut().filter(|f| f.withheld.is_none()) {
            fact.withheld = Some("declaration_only");
        }
        assumed.admission.authorized_facts = true;
    }
    for a in &applied.applied {
        let (fact, check) = match &a.target {
            ProverFact::UniqueKey { table, columns } => (
                format!("{table}: key ({})", columns.join(", ")),
                (table.clone(), true, columns.clone()),
            ),
            ProverFact::NotNull { table, column } => (
                format!("{table}: not null {column}"),
                (table.clone(), false, vec![column.clone()]),
            ),
            _ => continue,
        };
        let Some(premise) = a.premise() else {
            continue;
        };
        let labels: Vec<String> = bridge
            .converted()
            .iter()
            .filter(|c| c.fact == a.fact)
            .flat_map(|c| c.labels.iter().cloned())
            .collect();
        match assumed.facts.iter_mut().find(|f| f.premise == premise) {
            Some(known) => {
                known.withheld = None;
                known.assertions.extend(labels);
            }
            None => assumed.facts.push(FactOutcome {
                fact,
                assertions: labels,
                premise,
                check_sql: None,
                check: Some(check),
                withheld: None,
            }),
        }
    }
    bridge
}

/// Refuse a proof that rests on a saved equivalence. The policy of the proof may authorize facts
/// because an assertion states them; no assertion states an equivalence.
fn refuse_declared(result: &mut PipelineResult) {
    if result.equivalences.is_empty() {
        return;
    }
    let text = format!(
        "declared equivalences hold in the data: {}",
        result.equivalences.join("; ")
    );
    let mut rest = result.admission.clone();
    rest.reasons.retain(|r| r.detail != text);
    let declared = engine::declared_premises(&[text], &AdmissionPolicy::default());
    result.admission = engine::all_of([declared, rest.clone()], rest);
}

/// How the proof stands. [`AssumedSchema::proof_outcome`] reads the declared facts of an admitted
/// proof; this verdict may also be refused, or rest on an equivalence or an execution premise.
fn outcome(assumed: &AssumedSchema, result: &PipelineResult) -> &'static str {
    let mut any_scope = assumed.clone();
    any_scope.admission.accept_error_scope = true;
    let found = any_scope.proof_outcome(result.proven(), &result.assumptions);
    let premise = result.proofs.iter().any(|p| {
        p.admission.reasons.iter().any(|r| {
            r.code == AdmissionCode::ExternalPremise
                || (r.code == AdmissionCode::AuthorizedPremise
                    && r.detail != kumosql_prover::canonical::ERRORS_ASSUMPTION)
        })
    });
    match found {
        "scoped" | "unconditional" if premise || !result.equivalences.is_empty() => "conditional",
        found => found,
    }
}

/// Source rows on which the two models return different rows, and what differs. Only for models
/// whose tables hold the rows of their queries and that can be written over source tables alone:
/// rows of an intermediate model might be rows it never returns.
fn differing_rows(
    pipeline: &Pipeline,
    left: &str,
    right: &str,
    declared: &[Equivalence],
    options: &ProveOptions,
) -> Result<Option<(Value, String)>, CliError> {
    let flat = |key: &str| {
        let model = &pipeline.models[key];
        if engine::opaque(model) || !engine::stored_rows_differ(model).is_empty() {
            return None;
        }
        engine::inlined(pipeline, key, declared).map(|(sql, _)| sql)
    };
    let (Some(left), Some(right)) = (flat(left), flat(right)) else {
        return Ok(None);
    };
    let result = kumosql_prover::prove_equivalent_shared(&left, &right, options);
    let Some(found) = result
        .counterexample
        .filter(|_| result.status == EquivalenceStatus::NotEquivalent)
    else {
        return Ok(None);
    };
    let rows = serde_json::to_value(&found)
        .map_err(|_| CliError::internal("could not serialize the counterexample"))?;
    Ok(Some((rows, result.reason)))
}

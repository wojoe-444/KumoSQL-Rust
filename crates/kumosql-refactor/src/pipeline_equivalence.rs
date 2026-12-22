//! Prove two tables of a Dataform pipeline equivalent, layer by layer.
//!
//! Comparing `E` (A -> B -> C -> D -> E) with `E2` (A -> G -> H -> I -> E2) does not need the
//! pipelines flattened first. Models are visited from the sources upward; each model's SQL is read
//! with every table already shown equal to another replaced by that table (declared equivalences
//! and layer lemmas alike), and it is compared only with models that now read the same tables. Each
//! match is one prover call and becomes a lemma for the layers above.
//!
//! When layer matching cannot connect the two, the fallback inlines every upstream model as a
//! derived table and proves the flat queries, within a size limit. A verdict of `equivalent` needs
//! every step proven; anything else is `unknown` (or `conditional`, which is never counted as
//! proven), never wrong.
//!
//! A model is read as its query only when its stored rows are what that query returns: an
//! incremental model, one with pre or post operations, a script, or one whose values change from run
//! to run (a clock, RAND, a UUID) is never matched with another model nor inlined into a reader. Two
//! models with the same SQL are matched without the prover only when nothing in it depends on row
//! order or ties.
//!
//! A verdict says what was proved; [`PipelineResult::admission`] says whether a project edit may
//! rest on it (see docs/project-proof-admission.md). Every prover call behind an `equivalent`
//! verdict (the final pair and each layer lemma it used) is classified with
//! [`kumosql_prover::admission::assess`] and decided under [`ProveModelsOptions::admission`]; the
//! declared equivalences and contract notes the proof also rests on are external premises that
//! only [`AdmissionPolicy::authorized_facts`] authorizes. [`PipelineResult::proven`] keeps its
//! meaning (the claim was proved); [`PipelineResult::admitted`] is the permission.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use kumosql_pipeline::{
    AssertionClaimKind, ClaimOrigin, DisabledState, Model, ModelKind, Pipeline,
};
pub use kumosql_prover::admission::{
    Admission, AdmissionCode, AdmissionPolicy, AdmissionReason, Premise, PremiseKind, ProofOutcome,
    UnresolvedCause,
};
use kumosql_prover::smt::Condition;
use kumosql_prover::{
    prove_equivalent_shared, EquivalenceStatus, ProveOptions, ProverSchema, TableSchema,
};
use kumosql_sql::ast::*;
use serde::Serialize;
use serde_json::{json, Value};

// ---------------------------------------------------------------------------------- admission

/// One prover call behind a project verdict: what it established and whether automatic use may
/// rest on it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProofDecision {
    /// What was proved: `layers`, `inlined`, `lemma <member> ≡ <representative>`, or the model.
    pub step: String,
    pub outcome: ProofOutcome,
    /// The premises the proof consumed, with how each stands.
    pub premises: Vec<Premise>,
    /// Conditions a conditional proof still needs.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<Condition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unresolved: Option<UnresolvedCause>,
    pub admission: Admission,
}

impl ProofDecision {
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// What a consumer authorizes for one operation: the [`AdmissionPolicy`], plus the stable-selection
/// contract of [`crate::consolidate::ConsolidateOptions::stable_selection`] (a LIMIT picks the same
/// rows from a stored or a recomputed table), which no policy flag covers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Authority {
    pub policy: AdmissionPolicy,
    pub stable_selection: bool,
    /// Also try to prove a pair by congruence (see [`kumosql_prover::prove_by_congruence`]) when
    /// the layer and inlined proofs fail: the changed subtrees, each proven, plus an identical
    /// context. Off by default.
    pub congruence: bool,
    /// With `congruence`: state [`kumosql_prover::SHARED_CHOICE_ASSUMPTION`], so an unchanged
    /// tie-dependent clause does not block the proof. The proof then rests on a premise no policy
    /// authorizes, so the edit is reported as proved and refused.
    pub shared_choice: bool,
    /// Also report the facts a pair that stays unproven would hold under
    /// ([`PipelineResult::conditions`], status `conditional`). It never changes a verdict that is
    /// proved, and a `conditional` verdict is never admitted. Off by default.
    pub conditional: bool,
    /// Admit execution assumptions (`--admit execution`): stable-per-query calls
    /// (`CURRENT_DATE`, `CURRENT_TIMESTAMP()`, `SESSION_USER()`, ... see
    /// [`kumosql_prover::volatile::STABLE_QUERY_ASSUMPTION`]), deterministic routines, float
    /// aggregation order, same tie-breaking and exact arithmetic, as
    /// [`kumosql_prover::assumptions::AssumptionPolicy`] does for `admit.execution`. An admitted
    /// premise is listed as an `authorized_premise` reason. It never admits a result that
    /// depends on how ties are broken when the two sides order or window their rows
    /// differently, a per-row volatile call or any other premise. Off by default.
    pub admit_execution: bool,
    /// `--same-tie-breaking`: rows that tie on an ordering are broken the same way on both sides.
    /// A proof then holds for an edit that leaves every tie-dependent window and `LIMIT` as it was
    /// (see [`kumosql_prover::grant_same_tie_breaking`]) and states the assumption. Also granted
    /// by [`Authority::admit_execution`]. Off by default.
    pub same_tie_breaking: bool,
}

impl Authority {
    /// Whether the same tie-breaking assumption is authorized.
    pub fn ties_allowed(&self) -> bool {
        self.same_tie_breaking || self.admit_execution
    }

    /// The options a proof under this authority is made and judged with.
    pub(crate) fn prove_options(
        &self,
        schema: &ProverSchema,
        conditional: bool,
        timeout: Option<Duration>,
    ) -> ProveOptions {
        ProveOptions {
            same_tie_breaking: self.ties_allowed(),
            ..pair_options(schema, conditional, timeout)
        }
    }
}

impl From<AdmissionPolicy> for Authority {
    fn from(policy: AdmissionPolicy) -> Self {
        Authority {
            policy,
            stable_selection: false,
            congruence: false,
            shared_choice: false,
            conditional: false,
            admit_execution: false,
            same_tie_breaking: false,
        }
    }
}

/// The output names of `sql` when they are all known, lower case (BigQuery resolves column names
/// without regard to case).
fn known_output_names(sql: &str) -> Option<Vec<String>> {
    single_query(sql)?.known_output_names()
}

/// Classify `result` (the prover's answer for `left` versus `right` under `options`) and decide
/// automatic use under `authority`.
///
/// A positional proof (`compare_names = false`) covers the named observation only when the
/// output names are also the same: read from both texts, or `names_checked` when the caller
/// compared them itself (as the table minimizer does). Nothing else widens what was proved.
pub fn decide_proof(
    step: impl Into<String>,
    left: &str,
    right: &str,
    result: &kumosql_prover::EquivalenceResult,
    options: &ProveOptions,
    authority: Authority,
    names_checked: bool,
) -> ProofDecision {
    let assessment = kumosql_prover::admission::assess(left, right, result, options);
    let mut judged = assessment.clone();
    let mut notes: Vec<AdmissionReason> = Vec::new();
    if !judged.observation.names {
        let same = names_checked
            || matches!(
                (known_output_names(left), known_output_names(right)),
                (Some(l), Some(r)) if l == r
            );
        if same {
            judged.observation.names = true;
            notes.push(AdmissionReason::new(
                AdmissionCode::Proven,
                "the output names are the same in the same order, so the positional proof covers them",
            ));
        }
    }
    // Independently materialized results can differ even for identical expanded SQL.
    // The stable-selection contract covers LIMIT alone, never a window, unordered
    // aggregate, array or an input whose tie sites could not be inspected.
    if result.proven() {
        use kumosql_prover::tie_determinism::{check_tie_determinism_with, TieKind};
        let mut facts = options
            .schema
            .as_ref()
            .map(ProverSchema::tie_facts)
            .unwrap_or_default();
        if !authority.policy.authorized_facts {
            facts = kumosql_prover::tie_determinism::TieFacts {
                types: facts.types,
                ..Default::default()
            };
        }
        let reports = [left, right].map(|sql| check_tie_determinism_with(sql, &facts));
        let has_choice = reports.iter().any(|r| !r.deterministic());
        if has_choice && assessment.deterministic {
            // The identity shortcut in query rewriting preserves the computation,
            // but the two executions here need not pick the same rows.
            judged.deterministic = false;
            judged.deterministic_given_facts = false;
        }
        if authority.stable_selection
            && has_choice
            && reports.iter().all(|r| {
                r.unsupported.is_none() && r.findings.iter().all(|site| site.kind == TieKind::Limit)
            })
        {
            judged
                .premises
                .retain(|p| p.kind != PremiseKind::SameTieBreaking);
            judged.deterministic = true;
            notes.push(AdmissionReason::new(
                AdmissionCode::AuthorizedPremise,
                "the caller's stable-selection contract: a LIMIT picks the same rows from a stored or a recomputed table",
            ));
        }
        if authority.ties_allowed() && has_choice {
            notes.extend(kumosql_prover::grant_same_tie_breaking(
                &mut judged,
                left,
                right,
                &facts,
            ));
        }
    }
    // an execution admission discharges the execution premises, as `AssumptionPolicy` does
    let mut stable_refused = false;
    if authority.admit_execution {
        notes.extend(kumosql_prover::admission::grant_execution_premises(
            &mut judged,
        ));
    } else {
        stable_refused = judged.premises.iter().any(|p| {
            p.kind == PremiseKind::StableQuery
                && p.discharge == kumosql_prover::admission::Discharge::External
        });
    }
    let mut admission = kumosql_prover::admission::decide(&judged, &authority.policy);
    if admission.permitted {
        admission.reasons.extend(notes);
    } else {
        if stable_refused {
            admission.reasons.push(AdmissionReason::new(
                AdmissionCode::ExternalPremise,
                STABLE_QUERY_REFUSAL,
            ));
        }
        if !authority.policy.authorized_column_types {
            admission.reasons.extend(
                judged
                    .premises
                    .iter()
                    .filter_map(|p| column_type_refusal(&p.text)),
            );
        }
    }
    ProofDecision {
        step: step.into(),
        outcome: assessment.outcome,
        premises: assessment.premises,
        missing: assessment.missing,
        unresolved: assessment.unresolved,
        admission,
    }
}

/// The refusal reason added when a proof rests on the type of two `USING` columns: what would
/// establish it, and the query that checks it.
fn column_type_refusal(premise: &str) -> Option<AdmissionReason> {
    if !kumosql_prover::canonical::is_using_premise(premise) {
        return None;
    }
    let mut text = "the column types of a USING join are not declared: declare both in --schema, \
                    or accept the premise with data admission (--admit data)"
        .to_string();
    if let Some(sql) = kumosql_prover::using_type_check(premise) {
        text.push_str(&format!("; this returns no rows when they match: {sql}"));
    }
    Some(AdmissionReason::new(AdmissionCode::ExternalPremise, text))
}

/// The refusal reason added when a proof rests on stable-per-query calls and execution
/// assumptions are not admitted. Names no SQL.
pub const STABLE_QUERY_REFUSAL: &str = "the proof rests on the execution assumption stable_query (CURRENT_DATE-style calls return one value shared by both sides), which requires execution admission (--admit execution)";

/// Premises a consumer adds to a proof (declared equivalences, contract notes): external, so
/// permitted only when the policy authorizes the caller's declared facts.
pub fn declared_premises(texts: &[String], policy: &AdmissionPolicy) -> Admission {
    let mut out = Admission::permit(AdmissionReason::new(
        AdmissionCode::Proven,
        "no declared premise beyond the proof",
    ));
    if texts.is_empty() {
        return out;
    }
    let (code, permitted) = if policy.authorized_facts {
        (AdmissionCode::AuthorizedPremise, true)
    } else {
        (AdmissionCode::ExternalPremise, false)
    };
    out = Admission {
        permitted,
        reasons: texts
            .iter()
            .map(|t| AdmissionReason::new(code, t.clone()))
            .collect(),
    };
    out
}

/// The conjunction of several decisions (refusal reasons first); an empty list is `empty`.
pub fn all_of(admissions: impl IntoIterator<Item = Admission>, empty: Admission) -> Admission {
    admissions
        .into_iter()
        .reduce(Admission::and)
        .unwrap_or(empty)
}

/// One line for a proof the prover found but automatic use does not admit: the refusal reasons.
pub fn refusal_of(admission: &Admission) -> String {
    let reasons: Vec<&str> = admission
        .reasons
        .iter()
        .filter(|r| {
            !matches!(
                r.code,
                AdmissionCode::Proven | AdmissionCode::AuthorizedPremise | AdmissionCode::Unchanged
            )
        })
        .map(|r| r.detail.as_str())
        .collect();
    format!(
        "proved, but automatic use does not admit the proof: {}",
        reasons.join("; ")
    )
}

/// The admission of a verdict that is not `equivalent`.
fn refused_verdict(code: AdmissionCode, detail: impl Into<String>) -> Admission {
    Admission::refuse(AdmissionReason::new(code, detail))
}

use crate::sqltools::{
    bare_reads, cte_names, nondeterministic, print, query_or_error, replace_in_query,
    run_dependent, run_dependent_beyond_stable, single_query, table_for, ReplaceError,
};

pub const MAX_INLINE_CHARS: usize = 400_000;
pub const MAX_SOLVER_CALLS: usize = 300;

/// The verdict of [`prove_models`].
#[derive(Debug, Clone, PartialEq)]
pub struct PipelineResult {
    /// `equivalent`, `conditional` or `unknown`.
    pub status: String,
    pub reason: String,
    /// `same`, `layers` or `inlined`.
    pub method: String,
    pub lemmas: Vec<String>,
    pub equivalences: Vec<String>,
    pub assumptions: Vec<String>,
    /// The bounded check of the two flat queries, when nothing was proven.
    pub bounded: Option<Value>,
    /// The facts a `conditional` verdict holds under.
    pub conditions: Vec<Value>,
    /// Some proof attempt reached [`ProveModelsOptions::timeout`] and counted as not proven, so
    /// an `unknown` or `conditional` verdict may only mean "not decided in time".
    pub timed_out: bool,
    /// Contract facts ([`ProveModelsOptions::contracts`]) that did not reach the prover as schema
    /// facts, each with the reason: not admitted under the policy, admitted but not expressible
    /// in a schema, or not applicable to this project. Also the config facts of models that were
    /// not used (a merge key, the assertions of a disabled model, assertions a strict or snapshot
    /// policy does not admit; see [`model_proof_facts`]), with or without contracts.
    pub excluded_contracts: Vec<String>,
    /// Each prover call the verdict rests on (or, when nothing was proved, the attempts that
    /// decided it), classified and decided.
    pub proofs: Vec<ProofDecision>,
    /// Whether a project edit may rest on this verdict under
    /// [`ProveModelsOptions::admission`]: permitted only for an `equivalent` verdict whose every
    /// proof and declared premise is admitted, or for the same table.
    pub admission: Admission,
}

impl PipelineResult {
    fn unknown(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        PipelineResult {
            status: "unknown".into(),
            admission: refused_verdict(AdmissionCode::Inconclusive, reason.clone()),
            reason,
            method: String::new(),
            lemmas: Vec::new(),
            equivalences: Vec::new(),
            assumptions: Vec::new(),
            bounded: None,
            conditions: Vec::new(),
            timed_out: false,
            excluded_contracts: Vec::new(),
            proofs: Vec::new(),
        }
    }

    /// The two tables were proved to return the same rows, under the listed assumptions. A
    /// claim, not permission: see [`PipelineResult::admitted`].
    pub fn proven(&self) -> bool {
        self.status == "equivalent"
    }

    /// The verdict is `equivalent` and its admission permits automatic use.
    pub fn admitted(&self) -> bool {
        self.status == "equivalent" && self.admission.permitted
    }

    pub fn to_json(&self) -> Value {
        let mut out = json!({
            "status": self.status, "reason": self.reason, "method": self.method,
            "lemmas": self.lemmas, "equivalences": self.equivalences, "assumptions": self.assumptions,
            "admission": self.admission,
            "proofs": self.proofs.iter().map(ProofDecision::to_json).collect::<Vec<_>>(),
        });
        if let Some(bounded) = &self.bounded {
            out["bounded"] = bounded.clone();
        }
        if !self.conditions.is_empty() {
            out["conditions"] = json!(self.conditions);
        }
        if self.timed_out {
            out["timed_out"] = json!(true);
        }
        out
    }
}

/// What a layer lemma rests on.
struct LemmaSupport {
    /// The decision of its proof; `None` when both sides had the same SQL.
    decision: Option<ProofDecision>,
    assumptions: Vec<String>,
    /// The lemmas its two sides were read through.
    deps: Vec<Equivalence>,
}

/// A model visited by the lemma search and not matched.
struct Processed {
    key: String,
    sql: String,
    reads: BTreeSet<String>,
    names: Vec<String>,
    /// The lemmas its SQL was read through.
    through: Vec<Equivalence>,
}

/// A declared fact: two tables hold the same rows with the same column names. Proofs that use it
/// list it in their assumptions.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Equivalence {
    /// The table reads are rewritten to (lower case).
    pub representative: String,
    /// The table whose reads are rewritten (lower case).
    pub member: String,
}

impl Equivalence {
    pub fn new(representative: &str, member: &str) -> Self {
        Equivalence {
            representative: representative.to_lowercase(),
            member: member.to_lowercase(),
        }
    }

    pub fn label(&self) -> String {
        format!("{} ≡ {}", self.member, self.representative)
    }
}

/// Options of [`prove_models`].
#[derive(Clone, Default)]
pub struct ProveModelsOptions {
    pub declared: Vec<Equivalence>,
    /// Facts the prover may use (default: what the pipeline declares).
    pub schema: Option<ProverSchema>,
    /// `second` is `first` with its SQL edited and run the same way (the refactor check), so an
    /// incremental or operations model may be compared with it.
    pub edited_copy: bool,
    /// Try facts taken from the queries when nothing is proven outright (`conditional`).
    pub conditional: bool,
    /// Run when nothing was proven; its JSON is kept as its own evidence level.
    pub bounded_check: Option<std::sync::Arc<dyn Fn(&str, &str) -> Option<Value> + Send + Sync>>,
    /// Stop each prover call after this long (`None`, the default, is no limit). A call that is
    /// cut short counts as not proven, and the verdict then reports `timed_out`.
    pub timeout: Option<Duration>,
    /// Admitted contract facts to give the prover besides what the pipeline declares (see
    /// [`kumosql_contracts::ProverBridge`]). They are written into the schema (the pipeline's, or
    /// [`schema`](Self::schema) when set) by [`kumosql_contracts::ProverBridge::apply`], so only
    /// facts the bridge's policy admitted take part. A proof that rests on a fact the policy left
    /// conditional lists it in `assumptions`; what was left out is in
    /// [`PipelineResult::excluded_contracts`].
    pub contracts: Option<std::sync::Arc<kumosql_contracts::ProverBridge>>,
    /// What a project edit may rest on beyond an unconditional proof ([`PipelineResult::admission`]).
    /// The default admits only unconditional proofs: declared keys, NOT NULL columns, declared
    /// equivalences, contract facts and the successful-results scope are refused until authorized.
    /// It never changes the verdict itself.
    pub admission: AdmissionPolicy,
    /// The caller's stable-selection contract (see [`Authority`]).
    pub stable_selection: bool,
    /// Try congruence when nothing else proved the pair (see [`Authority::congruence`]).
    pub congruence: bool,
    /// See [`Authority::shared_choice`].
    pub shared_choice: bool,
    /// Admit execution assumptions (see [`Authority::admit_execution`]): a proof that rests on
    /// stable-per-query calls or float aggregation order is admitted and lists the premise as an
    /// `authorized_premise` reason. Off by default.
    pub admit_execution: bool,
    /// Assume tied rows are broken the same way in both models (see
    /// [`Authority::same_tie_breaking`]). Off by default.
    pub same_tie_breaking: bool,
}

impl ProveModelsOptions {
    /// Every field of both structs is listed: a new one does not compile until it is placed.
    fn authority(&self) -> Authority {
        let ProveModelsOptions {
            declared: _,
            schema: _,
            edited_copy: _,
            conditional,
            bounded_check: _,
            timeout: _,
            contracts: _,
            admission,
            stable_selection,
            congruence,
            shared_choice,
            admit_execution,
            same_tie_breaking,
        } = self;
        Authority {
            policy: *admission,
            stable_selection: *stable_selection,
            congruence: *congruence,
            shared_choice: *shared_choice,
            conditional: *conditional,
            admit_execution: *admit_execution,
            same_tie_breaking: *same_tie_breaking,
        }
    }
}

/// The text is not one query the prover can read.
pub fn opaque(model: &Model) -> bool {
    !model.is_query()
        || model.sql.contains("__sqlx_token_")
        || model.sql.contains("${")
        || single_query(&model.sql).is_none()
}

/// Why the table a model writes may hold other rows than its query returns, or `""`.
pub fn stored_rows_differ(model: &Model) -> &'static str {
    match model.kind {
        ModelKind::Incremental => "is incremental, so its rows depend on its run history",
        ModelKind::Unknown => {
            "has a config type that cannot be read without running the project, so it may be incremental"
        }
        _ if !model.pre_operations.is_empty() || !model.post_operations.is_empty() => {
            "runs pre or post operations, which can change its rows"
        }
        _ if may_be_off(model) => "is disabled, or may be, so Dataform does not rebuild its table",
        _ => "",
    }
}

/// The model `name` names: its exact key (ignoring case), or the one key ending with `.name`.
pub fn resolve_model(pipeline: &Pipeline, name: &str) -> Result<String, String> {
    let wanted = name.trim_matches('`').to_lowercase();
    if let Some(key) = pipeline.models.keys().find(|k| k.to_lowercase() == wanted) {
        return Ok(key.clone());
    }
    let matches: Vec<&String> = pipeline
        .models
        .keys()
        .filter(|k| k.to_lowercase().ends_with(&format!(".{wanted}")))
        .collect();
    if matches.len() == 1 {
        return Ok(matches[0].clone());
    }
    if matches.len() > 1 {
        let listed: Vec<&str> = matches.iter().map(|k| k.as_str()).collect();
        return Err(format!(
            "{wanted} is ambiguous: it could be {}; give more of the name",
            listed.join(", ")
        ));
    }
    Err(format!("{wanted} is not a model of the loaded project"))
}

/// What a model's own config lets a proof rest on, and what it does not.
///
/// [`Model::unique_keys`] mixes two different things: the merge `uniqueKey` of an incremental
/// table (how Dataform matches rows when it merges; nothing checks it) and the keys of the
/// model's `assertions` (which Dataform runs as checks). Only the second is a claim about the
/// stored rows, so only it is a premise. A model Dataform does not run (`disabled`), or whose
/// `disabled` is computed and so unknown, has no live assertions either.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelProofFacts {
    /// `assertions: {nonNull}` columns a proof may use (lower case).
    pub non_null: Vec<String>,
    /// Keys of `assertions: {uniqueKey, uniqueKeys}` (or the assertions Dataform generated for
    /// them) a proof may use. `NULL` keys count as equal, as the schema's unique key and the
    /// generated `GROUP BY` check both read them.
    pub unique_keys: Vec<Vec<String>>,
    /// Config facts left out, each with the reason. Empty when nothing was withheld.
    pub withheld: Vec<String>,
}

/// Whether Dataform runs a model: its own `disabled`, read from the `.sqlx` config when that is
/// computed (a project variable or a call).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    Live,
    Disabled,
    /// `disabled` is computed, so whether the model runs is not known.
    Unknown,
}

/// The config block of a `.sqlx` model, read again from its file text. `None` when the model did
/// not come from a `.sqlx` file (a `.js` action or a compiled graph keeps no config text).
fn sqlx_config(model: &Model) -> Option<kumosql_sql::SqlxConfig> {
    use kumosql_sql::sqlx::SqlxSectionKind;
    let sections = kumosql_sql::split_sqlx_sections(&model.raw_text).ok()?;
    let block = sections
        .iter()
        .find(|s| s.kind == SqlxSectionKind::Config)?;
    kumosql_sql::parse_sqlx_config(&block.text).ok()
}

fn standing(model: &Model) -> Standing {
    let states = [
        model.assertion_scope.model_disabled,
        model
            .standalone_assertion
            .as_ref()
            .map_or(DisabledState::Enabled, |a| a.disabled),
    ];
    if model.disabled || states.contains(&DisabledState::Disabled) {
        Standing::Disabled
    } else if states.contains(&DisabledState::Unknown)
        || sqlx_config(model).is_some_and(|c| c.computed.iter().any(|k| k == "disabled"))
    {
        Standing::Unknown
    } else {
        Standing::Live
    }
}

/// Whether Dataform may not run `model`: its table then holds whatever an earlier run left there,
/// so its query may be neither pasted into a reader nor taken for its rows.
pub(crate) fn may_be_off(model: &Model) -> bool {
    standing(model) != Standing::Live
}

fn same_columns(a: &[String], b: &[String]) -> bool {
    let set = |k: &[String]| -> BTreeSet<String> { k.iter().map(|c| c.to_lowercase()).collect() };
    set(a) == set(b)
}

/// Why the pipeline's own facts (a model's Dataform assertions; for `compare_queries` also the
/// grains and schema-snapshot columns of the project) may not be given to the prover next to
/// `contracts`, or `None` when they may. Without a bridge nobody chose a policy and they are used
/// (as before).
///
/// Only the contractual policy admits them, as the declared and asserted facts it is for. The
/// strict and snapshot policies admit only enforced or freshly verified facts, and a Dataform
/// assertion or a declared grain is a claim whose last result is not read here, so using it would
/// bypass the policy. The exploratory policy never authorizes a proof (`ProverBridge::apply`
/// writes nothing under it), so a legacy fact must not authorize one either: it would turn a
/// suggestion into an ordinary unique key. This is an allow list: a policy added later is denied
/// until someone decides what it authorizes.
pub fn assertions_denied(contracts: Option<&kumosql_contracts::ProverBridge>) -> Option<String> {
    let name = policy_name(contracts?);
    match name.as_str() {
        // the active-assertions policy admits exactly the live assertions of the project
        "contractual" | "active_assertions" => None,
        "exploratory" => Some(
            "the exploratory policy never authorizes a proof, so no fact of the project is written to the prover's schema under it"
                .to_owned(),
        ),
        other => Some(format!(
            "the {other} policy admits only enforced or verified facts, and a Dataform assertion or a declared grain is neither (its last result is not read)"
        )),
    }
}

/// The bridge's policy kind in snake case (`strict`, `contractual`, `active_assertions`,
/// `snapshot`, `exploratory`).
pub fn policy_name(bridge: &kumosql_contracts::ProverBridge) -> String {
    bridge.policy().kind.as_str().to_string()
}

/// The facts of `model`'s config a proof may use. `denied` is [`assertions_denied`]'s answer.
/// Generated claims need their action's status and are withheld without a pipeline.
pub fn model_proof_facts(model: &Model, denied: Option<&str>) -> ModelProofFacts {
    checked_model_facts(model, denied, None)
}

fn checked_model_facts(
    model: &Model,
    denied: Option<&str>,
    pipeline: Option<&Pipeline>,
) -> ModelProofFacts {
    let mut out = ModelProofFacts::default();
    if model.non_null.is_empty() && model.unique_keys.is_empty() {
        return out;
    }
    let name = model.key();
    let holds =
        |what: String, reason: &str| format!("{what} of model {name} was not used: {reason}");
    let label = |key: &[String]| format!("uniqueKey ({})", key.join(", "));
    match standing(model) {
        Standing::Disabled => {
            let reason = "the model is disabled, so Dataform runs neither it nor its assertions";
            for c in &model.non_null {
                out.withheld.push(holds(format!("nonNull ({c})"), reason));
            }
            for k in &model.unique_keys {
                out.withheld.push(holds(label(k), reason));
            }
            return out;
        }
        Standing::Unknown => {
            let reason =
                "its `disabled` is computed, so whether Dataform runs its assertions is not known";
            for c in &model.non_null {
                out.withheld.push(holds(format!("nonNull ({c})"), reason));
            }
            for k in &model.unique_keys {
                out.withheld.push(holds(label(k), reason));
            }
            return out;
        }
        Standing::Live => {}
    }
    // The loader also copies generated claims onto the parent, even for disabled actions.
    // An independent inline claim or another live action can still support the same fact.
    let unavailable = |columns: &[String], non_null: bool| {
        let mut generated = false;
        for claim in &model.assertion_scope.claims {
            let relevant = if non_null {
                claim.kind == AssertionClaimKind::NonNull
            } else {
                matches!(
                    claim.kind,
                    AssertionClaimKind::UniqueKey | AssertionClaimKind::UniqueKeys
                )
            };
            if !relevant || !claim.is_resolved() || !same_columns(columns, &claim.columns) {
                continue;
            }
            if claim.origin != ClaimOrigin::GeneratedAssertionSql {
                return false;
            }
            generated = true;
            if claim
                .derived_from
                .as_ref()
                .and_then(|key| pipeline?.models.get(key))
                .is_some_and(|action| {
                    action.kind == ModelKind::Assertion
                        && standing(action) == Standing::Live
                        && action
                            .standalone_assertion
                            .as_ref()
                            .and_then(|a| a.parent.as_ref())
                            .is_some_and(|parent| parent.key() == name)
                })
            {
                return false;
            }
        }
        generated
    };
    let inactive = "the generated assertion is disabled or could not be confirmed active";
    // a `.sqlx` model's config is read again: a key beyond its `assertions` is its merge key. A
    // compiled graph or `.js` action keeps no config text; on a table or view (which has no merge
    // key) a key beyond its `assertions` is an assertion Dataform generated
    let config_readable = sqlx_config(model).is_some();
    let merge_key_possible = matches!(model.kind, ModelKind::Incremental | ModelKind::Unknown);
    for key in &model.unique_keys {
        let asserted = model
            .assertion_unique_keys
            .iter()
            .any(|a| same_columns(a, key));
        let key: Vec<String> = key.iter().map(|c| c.to_lowercase()).collect();
        let merge_only = if unavailable(&key, false) {
            Some(inactive)
        } else if asserted {
            None
        } else if config_readable {
            Some("it is the merge key of an incremental table, which Dataform uses to match rows and never checks")
        } else if merge_key_possible {
            Some("it could be the merge key of an incremental table (which Dataform never checks) or a generated assertion, and the loaded project does not say which")
        } else {
            None
        };
        match (merge_only, denied) {
            (Some(reason), _) => out.withheld.push(holds(label(&key), reason)),
            (None, Some(why)) => out.withheld.push(holds(label(&key), why)),
            (None, None) => {
                if !out.unique_keys.contains(&key) {
                    out.unique_keys.push(key);
                }
            }
        }
    }
    for column in &model.non_null {
        if unavailable(std::slice::from_ref(column), true) {
            out.withheld
                .push(holds(format!("nonNull ({column})"), inactive));
            continue;
        }
        match denied {
            Some(why) => out.withheld.push(holds(format!("nonNull ({column})"), why)),
            None => {
                let column = column.to_lowercase();
                if !out.non_null.contains(&column) {
                    out.non_null.push(column);
                }
            }
        }
    }
    out
}

/// A copy of `pipeline` whose models hold only the config facts a proof may use
/// ([`model_proof_facts`]), with the reason each other one was left out, or `None` when nothing
/// changes. A consumer that reads `Model::unique_keys` through an analysis that cannot tell a
/// merge key from an assertion (grains, for one) is handed this copy for proofs; the loaded
/// pipeline keeps the merge keys for every other use. Assertion actions that are disabled, whose
/// `disabled` is computed, or that `denied` rules out are marked disabled in the copy, which is
/// how the analysis skips them.
pub fn proof_pipeline(
    pipeline: &Pipeline,
    denied: Option<&str>,
) -> Option<(Pipeline, Vec<String>)> {
    let mut view = pipeline.clone();
    let mut withheld: Vec<String> = Vec::new();
    let mut changed = false;
    let mut assertion_actions_skipped = false;
    for (key, model) in view.models.iter_mut() {
        if model.kind == ModelKind::Assertion {
            let standing = standing(model);
            if standing == Standing::Unknown {
                withheld.push(format!(
                    "assertion action {key} was not used: its `disabled` is computed, so whether Dataform runs it is not known"
                ));
            }
            if (denied.is_some() || standing != Standing::Live) && !model.disabled {
                assertion_actions_skipped |= standing == Standing::Live;
                model.disabled = true;
                changed = true;
            }
            continue;
        }
        let facts = checked_model_facts(model, denied, Some(pipeline));
        if !facts.withheld.is_empty() {
            changed = true;
            withheld.extend(facts.withheld);
        }
        model.non_null = facts.non_null;
        model.assertion_unique_keys = facts.unique_keys.clone();
        model.unique_keys = facts.unique_keys;
    }
    if assertion_actions_skipped {
        if let Some(why) = denied {
            withheld.push(format!(
                "the assertion actions of the project were not used: {why}"
            ));
        }
    }
    if !changed {
        return None;
    }
    view.invalidate();
    Some((view, withheld))
}

/// The prover facts a pipeline declares: source columns and types, model output columns, and the
/// NOT NULL columns and unique keys of assertions and declarations.
///
/// A model's merge `uniqueKey` and the assertions of a disabled model are not facts
/// ([`model_proof_facts`]).
pub fn prover_schema(pipeline: &Pipeline) -> ProverSchema {
    prover_schema_checked(pipeline, None).0
}

/// What [`prover_schema_checked`] did with the models' config facts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigFacts {
    /// How many NOT NULL columns and unique keys of models' assertions were written.
    pub used: usize,
    /// The config facts left out, each with the reason.
    pub withheld: Vec<String>,
}

/// [`prover_schema`], with the policy's say on the models' assertion facts (`denied` is
/// [`assertions_denied`]'s answer), and what was used and left out.
pub fn prover_schema_checked(
    pipeline: &Pipeline,
    denied: Option<&str>,
) -> (ProverSchema, ConfigFacts) {
    let mut config = ConfigFacts::default();
    let mut schema = ProverSchema::new();
    let listed = listed_tables(pipeline);
    for (key, columns) in &pipeline.source_schema {
        let table = TableSchema::new(columns.keys().map(|c| c.to_lowercase())).with_types(
            columns
                .iter()
                .filter(|(_, t)| !t.is_empty())
                .map(|(c, t)| (c.to_lowercase(), t.to_uppercase())),
        );
        schema.add_table(&source_table_key(pipeline, key, &listed), table);
    }
    for (key, keys) in &pipeline.source_unique_keys {
        let mut table = TableSchema::default();
        for k in keys {
            table = table.with_unique_key(k.iter().map(|c| c.to_lowercase()));
        }
        schema.add_table(key, table);
    }
    for (key, model) in &pipeline.models {
        let mut columns = pipeline.output_columns(key);
        // `*` and a template in the SELECT list stand for columns that are not known: a partial
        // list would make a query that reads the others look wrong
        if columns
            .iter()
            .any(|c| c == "*" || kumosql_sql::has_sqlx_placeholder(c))
        {
            columns.clear();
        }
        let mut table = TableSchema::new(columns.iter().map(|c| c.to_lowercase()));
        let facts = checked_model_facts(model, denied, Some(pipeline));
        config.withheld.extend(facts.withheld);
        config.used += facts.non_null.len() + facts.unique_keys.len();
        table = table.with_not_null(facts.non_null);
        for k in facts.unique_keys {
            table = table.with_unique_key(k);
        }
        if !table.columns.is_empty() || !table.unique_keys.is_empty() || !table.not_null.is_empty()
        {
            schema.add_table(key, table);
        }
    }
    (schema, config)
}

/// The tables of the project's schema, in lower case, for [`source_table_key`].
pub fn listed_tables(pipeline: &Pipeline) -> BTreeSet<String> {
    pipeline
        .source_schema
        .keys()
        .map(|k| k.to_lowercase())
        .collect()
}

/// The key the project reads the schema table `name` by. A schema may leave out the project (or
/// dataset) of a source that the project's SQL, once its `ref()`s are resolved, spells in full;
/// the prover matches a shorter name against a longer one, never the other way round. A name the
/// schema also `listed` in full ([`listed_tables`]), and the name of a model the project builds,
/// stay as written.
pub fn source_table_key(pipeline: &Pipeline, name: &str, listed: &BTreeSet<String>) -> String {
    let suffix = format!(".{}", name.to_lowercase());
    pipeline
        .resolve(name)
        .filter(|key| {
            let lower = key.to_lowercase();
            lower.ends_with(&suffix)
                && !listed.contains(&lower)
                && pipeline
                    .models
                    .get(key)
                    .is_none_or(|m| m.kind == ModelKind::Declaration)
        })
        .unwrap_or_else(|| name.to_string())
}

/// [`prover_schema`] plus the facts of `contracts` that the bridge's policy admitted and a schema
/// can state exactly (`not_null`, `unique_keys`, `foreign_keys`), written by
/// [`kumosql_contracts::ProverBridge::apply`]. The report says what was written and what could
/// not be; [`pipeline_contract_notes`] turns it into proof text. The models' own assertions
/// follow the bridge's policy ([`assertions_denied`]): under the strict and snapshot policies
/// they are not written.
pub fn prover_schema_with_contracts(
    pipeline: &Pipeline,
    contracts: &kumosql_contracts::ProverBridge,
) -> (ProverSchema, kumosql_contracts::ApplyReport) {
    let denied = assertions_denied(Some(contracts));
    let (mut schema, _) = prover_schema_checked(pipeline, denied.as_deref());
    let report = contracts.apply(&mut schema);
    (schema, report)
}

/// The text a proof carries about the contract facts it may rest on: the bridge's own notes (the
/// exact residual assumptions and exclusions), plus one line for each written fact that was
/// admitted only as the product of a derivation, since nothing here validates the derivation
/// rule (admission checks a derivation's premises, not its logic). The model config facts
/// [`prover_schema_checked`] left out are listed with the exclusions.
pub fn pipeline_contract_notes(
    bridge: &kumosql_contracts::ProverBridge,
    applied: &kumosql_contracts::ApplyReport,
    config: &ConfigFacts,
) -> kumosql_contracts::ContractNotes {
    use kumosql_contracts::Support;
    let mut notes = bridge.notes(applied);
    for a in &applied.applied {
        let derived = bridge
            .converted()
            .iter()
            .any(|c| c.fact == a.fact && c.support == Support::Derived);
        if derived {
            notes.assumptions.push(format!(
                "contract fact {} was derived from other facts by a rule this check does not validate; it is no stronger than the derivation is sound",
                a.description
            ));
        }
    }
    notes.exclusions.extend(config.withheld.iter().cloned());
    notes
}

/// One prover call: columns compared by position, no counterexample search.
pub fn prove_pair(
    left: &str,
    right: &str,
    schema: &ProverSchema,
    conditional: bool,
) -> kumosql_prover::EquivalenceResult {
    prove_pair_within(left, right, schema, conditional, None)
}

/// [`prove_pair`] with a time limit for this one call (`None`: no limit). A call cut short is
/// `Unknown` with `timed_out` set.
pub fn prove_pair_within(
    left: &str,
    right: &str,
    schema: &ProverSchema,
    conditional: bool,
    timeout: Option<Duration>,
) -> kumosql_prover::EquivalenceResult {
    prove_equivalent_shared(left, right, &pair_options(schema, conditional, timeout))
}

/// [`prove_pair_within`], answered from `cache` when it holds this exact question's proof.
pub fn prove_pair_cached(
    left: &str,
    right: &str,
    schema: &ProverSchema,
    conditional: bool,
    timeout: Option<Duration>,
    cache: Option<&kumosql_prover::ProofCache>,
) -> kumosql_prover::EquivalenceResult {
    let options = pair_options(schema, conditional, timeout);
    match cache {
        Some(cache) => cache.prove(left, right, &options),
        None => kumosql_prover::work::prove_equivalent(left, right, &options),
    }
}

/// The options of [`prove_pair_within`], for classifying its results.
pub fn pair_options(
    schema: &ProverSchema,
    conditional: bool,
    timeout: Option<Duration>,
) -> ProveOptions {
    ProveOptions {
        compare_names: false,
        counterexamples: false,
        conditional,
        timeout,
        ..ProveOptions::for_caller(
            Some(schema.clone()),
            false,
            kumosql_prover::SearchConfig::default(),
        )
    }
}

fn resolver(pipeline: &Pipeline) -> impl Fn(&str) -> Option<String> + '_ {
    move |name: &str| pipeline.resolve(name)
}

/// `query` with every read of a rewritten table pointed at its representative; the rules used.
fn rewrite_reads(
    pipeline: &Pipeline,
    query: &mut Query,
    rules: &[Equivalence],
) -> Vec<Equivalence> {
    if rules.is_empty() {
        return Vec::new();
    }
    let mut used = Vec::new();
    let resolve = resolver(pipeline);
    let resolve_any = |name: &str| resolve(name).or_else(|| Some(name.to_lowercase()));
    let mut swap = |_: &ObjectName, alias: Option<&Ident>, key: &str| {
        let lower = key.to_lowercase();
        match rules.iter().find(|r| r.member == lower) {
            Some(rule) => {
                if !used.contains(rule) {
                    used.push(rule.clone());
                }
                let target = pipeline
                    .models
                    .keys()
                    .chain(pipeline.sources.keys())
                    .find(|k| k.to_lowercase() == rule.representative)
                    .cloned()
                    .unwrap_or_else(|| rule.representative.clone());
                Ok(Some(table_for(
                    &target,
                    &crate::sqltools::alias_of(alias, key),
                )))
            }
            None => Ok(None),
        }
    };
    let _ = replace_in_query(query, &resolve_any, &mut swap);
    used
}

fn reads_of(pipeline: &Pipeline, query: &Query) -> BTreeSet<String> {
    crate::sqltools::physical_reads(query)
        .iter()
        .map(|r| pipeline.resolve(r).unwrap_or_else(|| r.to_lowercase()))
        .collect()
}

/// Prove two models of `pipeline` return the same rows (columns compared by position).
pub fn prove_models(
    pipeline: &Pipeline,
    first: &str,
    second: &str,
    options: &ProveModelsOptions,
) -> Result<PipelineResult, String> {
    let a = resolve_model(pipeline, first)?;
    let b = resolve_model(pipeline, second)?;
    if a == b {
        let mut same = PipelineResult::unknown("the same table");
        same.status = "equivalent".into();
        same.method = "same".into();
        same.admission = Admission::permit(AdmissionReason::new(
            AdmissionCode::Unchanged,
            "the same table",
        ));
        return Ok(same);
    }
    for key in [&a, &b] {
        if opaque(&pipeline.models[key]) {
            return Ok(PipelineResult::unknown(format!(
                "{key} could not be read as a plain query"
            )));
        }
    }
    if !options.edited_copy {
        for key in [&a, &b] {
            let why = stored_rows_differ(&pipeline.models[key]);
            if !why.is_empty() {
                return Ok(PipelineResult::unknown(format!("{key} {why}")));
            }
        }
    }
    // The pipeline's own facts, unless the caller gave a schema: a model's merge key and the
    // assertions of a model Dataform does not run are not facts, and under a strict or snapshot
    // policy its assertions are not admitted either.
    let denied = assertions_denied(options.contracts.as_deref());
    let (mut schema, config) = match &options.schema {
        Some(schema) => (schema.clone(), ConfigFacts::default()),
        None => prover_schema_checked(pipeline, denied.as_deref()),
    };
    // Only facts the bridge's policy admitted, and only those a schema states exactly.
    let contract_notes = match options.contracts.as_deref() {
        Some(bridge) => {
            let applied = bridge.apply(&mut schema);
            pipeline_contract_notes(bridge, &applied, &config)
        }
        None => kumosql_contracts::ContractNotes {
            exclusions: config.withheld.clone(),
            ..Default::default()
        },
    };
    let mut calls = 0usize;
    // whether some prover call was cut short by `options.timeout`
    let mut timed_out = false;
    let authority = options.authority();
    let prove = |left: &str, right: &str, conditional: bool| {
        prove_equivalent_shared(
            left,
            right,
            &authority.prove_options(&schema, conditional, options.timeout),
        )
    };
    let decide = |step: String,
                  left: &str,
                  right: &str,
                  result: &kumosql_prover::EquivalenceResult,
                  conditional: bool,
                  names_checked: bool| {
        decide_proof(
            step,
            left,
            right,
            result,
            &authority.prove_options(&schema, conditional, options.timeout),
            authority,
            names_checked,
        )
    };

    // upstream of both targets, sources first
    let upstream = pipeline.upstream();
    let mut needed: BTreeSet<String> = BTreeSet::new();
    let mut todo = vec![a.clone(), b.clone()];
    while let Some(key) = todo.pop() {
        if !pipeline.models.contains_key(&key) || !needed.insert(key.clone()) {
            continue;
        }
        todo.extend(upstream.get(&key).into_iter().flatten().cloned());
    }
    let order: Vec<String> = pipeline
        .topological_order()
        .iter()
        .filter(|k| needed.contains(*k))
        .cloned()
        .collect();

    let mut lemmas: Vec<Equivalence> = Vec::new();
    // per lemma, at the same index: what it rests on
    let mut support: Vec<LemmaSupport> = Vec::new();
    let mut used_declared: Vec<Equivalence> = Vec::new();
    let mut processed: Vec<Processed> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    // the SQL with declared equivalences and lemmas applied, its reads, and the lemmas it read
    // through
    let substituted = |key: &str,
                       lemmas: &[Equivalence],
                       used: &mut Vec<Equivalence>|
     -> Result<(String, BTreeSet<String>, Vec<Equivalence>), String> {
        let mut query = query_or_error(&pipeline.models[key].sql)?;
        for rule in rewrite_reads(pipeline, &mut query, &options.declared) {
            crate::util::push_unique(used, rule);
        }
        let through = rewrite_reads(pipeline, &mut query, lemmas);
        let reads = reads_of(pipeline, &query);
        Ok((print(&query), reads, through))
    };

    for key in &order {
        let model = &pipeline.models[key];
        if *key == a || *key == b || opaque(model) || !stored_rows_differ(model).is_empty() {
            continue;
        }
        let Ok((sql, reads, through)) = substituted(key, &lemmas, &mut used_declared) else {
            continue;
        };
        let Some(parsed) = single_query(&sql) else {
            continue;
        };
        let run_dependent = if options.admit_execution {
            run_dependent_beyond_stable(&parsed)
        } else {
            run_dependent(&parsed)
        };
        if !run_dependent.is_empty() {
            continue; // two runs of it differ, even when another model has the same SQL
        }
        let shortcut = nondeterministic(&parsed).is_empty();
        let Some(names) = parsed.output_names() else {
            continue; // a model with unknown columns stays out of the lemma search
        };
        let names: Vec<String> = names.iter().map(|n| n.to_lowercase()).collect();
        let mut matched_with: Option<(String, LemmaSupport)> = None;
        for other in &processed {
            if other.reads != reads || calls >= MAX_SOLVER_CALLS || other.names != names {
                continue;
            }
            let mut deps = through.clone();
            for d in &other.through {
                crate::util::push_unique(&mut deps, d.clone());
            }
            if shortcut && sql == other.sql {
                // the same SQL: no proof and no premise
                matched_with = Some((
                    other.key.clone(),
                    LemmaSupport {
                        decision: None,
                        assumptions: Vec::new(),
                        deps,
                    },
                ));
                break;
            }
            calls += 1;
            let proof = prove(&sql, &other.sql, false);
            timed_out |= proof.timed_out;
            if proof.status == EquivalenceStatus::Proven {
                // the output names were compared above, so the positional proof covers them
                let decision = decide(
                    format!("lemma {key} ≡ {}", other.key),
                    &sql,
                    &other.sql,
                    &proof,
                    false,
                    true,
                );
                matched_with = Some((
                    other.key.clone(),
                    LemmaSupport {
                        decision: Some(decision),
                        assumptions: proof.assumptions,
                        deps,
                    },
                ));
                break;
            }
        }
        match matched_with {
            Some((other, rests_on)) => {
                lemmas.push(Equivalence::new(&other, key));
                support.push(rests_on);
                notes.push(format!("{key} ≡ {other}"));
            }
            None => processed.push(Processed {
                key: key.clone(),
                sql,
                reads,
                names,
                through,
            }),
        }
    }

    let (left_sql, _, left_through) =
        substituted(&a, &lemmas, &mut used_declared).map_err(|e| format!("parse error: {e}"))?;
    let (right_sql, _, right_through) = match substituted(&b, &lemmas, &mut used_declared) {
        Ok(x) => x,
        Err(e) => return Ok(PipelineResult::unknown(format!("parse error: {e}"))),
    };
    // every lemma the final pair reads through, and the lemmas those were proved through
    let used_lemmas: Vec<usize> = {
        let mut seen: BTreeSet<usize> = BTreeSet::new();
        let mut todo: Vec<Equivalence> = left_through.into_iter().chain(right_through).collect();
        while let Some(rule) = todo.pop() {
            if let Some(i) = lemmas.iter().position(|l| *l == rule) {
                if seen.insert(i) {
                    todo.extend(support[i].deps.iter().cloned());
                }
            }
        }
        seen.into_iter().collect()
    };

    let finish = |method: &str,
                  result: &kumosql_prover::EquivalenceResult,
                  decision: ProofDecision,
                  used: &[Equivalence],
                  lemma_ids: &[usize]| {
        let mut extra: Vec<String> = schema.notes();
        let mut proofs = vec![decision];
        for &i in lemma_ids {
            extra.extend(support[i].assumptions.iter().cloned());
            if let Some(d) = &support[i].decision {
                proofs.push(d.clone());
            }
        }
        let mut declared: Vec<String> = Vec::new();
        if !used.is_empty() {
            declared.push(format!(
                "declared equivalences hold in the data: {}",
                used.iter()
                    .map(Equivalence::label)
                    .collect::<Vec<_>>()
                    .join("; ")
            ));
        }
        declared.extend(contract_notes.assumptions.iter().cloned());
        extra.extend(declared.iter().cloned());
        extra.extend(result.assumptions.iter().cloned());
        let mut admissions: Vec<Admission> = proofs.iter().map(|p| p.admission.clone()).collect();
        if !declared.is_empty() {
            admissions.push(declared_premises(&declared, &options.admission));
        }
        PipelineResult {
            status: "equivalent".into(),
            reason: result.reason.clone(),
            method: method.into(),
            lemmas: notes.clone(),
            equivalences: used.iter().map(Equivalence::label).collect(),
            assumptions: crate::util::dedup_keep_order(extra),
            bounded: None,
            conditions: Vec::new(),
            timed_out: false,
            excluded_contracts: contract_notes.exclusions.clone(),
            admission: all_of(
                admissions,
                refused_verdict(AdmissionCode::Inconclusive, "no proof"),
            ),
            proofs,
        }
    };

    // A proof that is found but not admitted is kept as the verdict unless another route is both
    // proved and admitted: the claim is reported, never upgraded by a weaker route.
    let mut attempts: Vec<ProofDecision> = Vec::new();
    let mut refused_proof: Option<PipelineResult> = None;
    let layered = prove(&left_sql, &right_sql, false);
    timed_out |= layered.timed_out;
    let layered_decision = decide(
        "layers".into(),
        &left_sql,
        &right_sql,
        &layered,
        false,
        false,
    );
    if layered.status == EquivalenceStatus::Proven {
        let verdict = finish(
            "layers",
            &layered,
            layered_decision,
            &used_declared,
            &used_lemmas,
        );
        if verdict.admission.permitted {
            return Ok(verdict);
        }
        refused_proof = Some(verdict);
    } else {
        attempts.push(layered_decision);
    }
    // Upstream stable-per-query calls are pasted in as well: a proof over them states the
    // stable-query premise, which `decide` refuses unless execution assumptions are admitted.
    let flat = |key: &str, stable: &mut BTreeSet<String>, blocked: &mut Option<String>| {
        let mut expansion = Expansion {
            through_stable: true,
            ..Expansion::default()
        };
        let flat = expansion.flat(pipeline, key, &options.declared);
        stable.append(&mut expansion.stable);
        if let Some(why) = expansion.blocked {
            blocked.get_or_insert(why);
        }
        flat
    };
    let mut stable_upstream = BTreeSet::new();
    let mut run_blocked = None;
    let flat_a = flat(&a, &mut stable_upstream, &mut run_blocked);
    let flat_b = flat(&b, &mut stable_upstream, &mut run_blocked);
    // a proof found only through such a call and refused for it: another route may need no premise
    let mut refused_stable: Option<PipelineResult> = None;
    let mut direct_reason = None;
    if let (Some((fa, ua)), Some((fb, ub))) = (&flat_a, &flat_b) {
        let direct = prove(fa, fb, false);
        timed_out |= direct.timed_out;
        let decision = decide("inlined".into(), fa, fb, &direct, false, false);
        if direct.status == EquivalenceStatus::Proven {
            let used: Vec<Equivalence> =
                crate::util::dedup_keep_order(ua.iter().chain(ub).cloned());
            let mut verdict = finish("inlined", &direct, decision, &used, &[]);
            if verdict.admission.permitted {
                return Ok(verdict);
            }
            if refused_proof.is_none() {
                if stable_upstream.is_empty() {
                    return Ok(verdict);
                }
                name_stable_upstream(&mut verdict.admission, &stable_upstream);
                refused_stable = Some(verdict);
            }
        } else {
            direct_reason = Some(direct.reason);
            attempts.push(decision);
        }
    }
    // The edit may sit in one subtree while an unrelated blocker keeps the whole pair unproven.
    let mut congruence_note: Option<String> = None;
    if options.congruence && refused_proof.is_none() {
        let congruent = kumosql_prover::prove_by_congruence(
            &left_sql,
            &right_sql,
            &kumosql_prover::CongruenceOptions::new(ProveOptions {
                compare_names: true,
                ..authority.prove_options(&schema, false, options.timeout)
            })
            .with_shared_choice(options.shared_choice),
        );
        timed_out |= congruent.result.timed_out;
        if congruent.congruence && congruent.result.status == EquivalenceStatus::Proven {
            // names were compared subtree by subtree
            let decision = decide(
                "congruence".into(),
                &left_sql,
                &right_sql,
                &congruent.result,
                false,
                true,
            );
            let mut verdict = finish(
                "congruence",
                &congruent.result,
                decision,
                &used_declared,
                &used_lemmas,
            );
            for s in &congruent.subtrees {
                verdict.lemmas.push(format!(
                    "changed subtree {} ({}): {}",
                    s.path,
                    s.changed.join(", "),
                    s.proof_method.as_deref().unwrap_or("proven")
                ));
            }
            return Ok(verdict);
        }
        congruence_note = congruent
            .fallback_reason
            .map(|why| format!("congruence did not apply: {why}"));
    }
    if let Some(verdict) = refused_proof.or(refused_stable) {
        return Ok(verdict);
    }
    if options.conditional {
        let mut pairs: Vec<(&str, String, String)> =
            vec![("layers", left_sql.clone(), right_sql.clone())];
        if let (Some((fa, _)), Some((fb, _))) = (&flat_a, &flat_b) {
            pairs.push(("inlined", fa.clone(), fb.clone()));
        }
        for (method, left, right) in pairs {
            let attempt = prove(&left, &right, true);
            timed_out |= attempt.timed_out;
            if attempt.status == EquivalenceStatus::Unknown && !attempt.conditions.is_empty() {
                let decision = decide(method.to_string(), &left, &right, &attempt, true, false);
                let mut extra = schema.notes();
                extra.extend(contract_notes.assumptions.iter().cloned());
                extra.extend(attempt.assumptions.iter().cloned());
                // what the conditional proof rests on besides its conditions
                extra.extend(attempt.conditional_assumptions.iter().cloned());
                return Ok(PipelineResult {
                    admission: decision.admission.clone(),
                    proofs: vec![decision],
                    status: "conditional".into(),
                    reason: attempt.reason.clone(),
                    method: method.into(),
                    lemmas: notes.clone(),
                    equivalences: if method == "layers" {
                        used_declared.iter().map(Equivalence::label).collect()
                    } else {
                        Vec::new()
                    },
                    assumptions: crate::util::dedup_keep_order(extra),
                    bounded: None,
                    conditions: attempt
                        .conditions
                        .iter()
                        .map(|c| serde_json::to_value(c).unwrap_or(Value::Null))
                        .collect(),
                    timed_out,
                    excluded_contracts: contract_notes.exclusions.clone(),
                });
            }
        }
    }
    let mut reason = direct_reason.unwrap_or(layered.reason);
    if let Some(why) = run_blocked {
        reason = format!("{why}; {reason}");
    }
    if let Some(note) = congruence_note {
        reason = format!("{reason}; {note}");
    }
    if timed_out && !kumosql_prover::deadline::is_timeout_reason(&reason) {
        // the reason is from a call that finished; say that another one did not
        let limit = options.timeout.map(|t| t.as_millis()).unwrap_or_default();
        reason = format!(
            "{reason}; another proof attempt {}the {limit} ms time limit was reached",
            kumosql_prover::deadline::TIMED_OUT_PREFIX
        );
    }
    let mut outcome = PipelineResult::unknown(reason);
    outcome.admission = all_of(
        attempts.iter().map(|d| d.admission.clone()),
        outcome.admission.clone(),
    );
    outcome.proofs = attempts;
    outcome.timed_out = timed_out;
    outcome.excluded_contracts = contract_notes.exclusions.clone();
    outcome.lemmas = notes;
    if let Some(check) = &options.bounded_check {
        let (left, right) = match (&flat_a, &flat_b) {
            (Some((fa, _)), Some((fb, _))) if stable_upstream.is_empty() => {
                (fa.clone(), fb.clone())
            }
            _ => (left_sql, right_sql),
        };
        outcome.bounded = check(&left, &right);
    }
    Ok(outcome)
}

/// `(sql, declarations used)` with every upstream model inlined as a derived table, or `None`.
pub fn inlined(
    pipeline: &Pipeline,
    key: &str,
    declared: &[Equivalence],
) -> Option<(String, Vec<Equivalence>)> {
    Expansion::default().flat(pipeline, key, declared)
}

/// One [`inlined`] run: what it may paste in, and what it met.
#[derive(Default)]
struct Expansion {
    /// Paste in upstream models that call stable-per-query functions, and list them in `stable`.
    /// A proof over the result rests on [`kumosql_prover::volatile::STABLE_QUERY_ASSUMPTION`],
    /// which the prover states itself. Off: such a model ends the expansion.
    through_stable: bool,
    used: Vec<Equivalence>,
    /// `<model> calls <functions>` for each pasted model with stable-per-query calls.
    stable: BTreeSet<String>,
    /// Why an upstream model could not be pasted in, when its rows change from run to run. Names
    /// functions, never SQL text.
    blocked: Option<String>,
}

impl Expansion {
    fn flat(
        &mut self,
        pipeline: &Pipeline,
        key: &str,
        declared: &[Equivalence],
    ) -> Option<(String, Vec<Equivalence>)> {
        let query = expand(pipeline, key, &[], declared, self)?;
        let sql = print(&query);
        (sql.len() <= MAX_INLINE_CHARS).then(|| (sql, std::mem::take(&mut self.used)))
    }

    /// Whether the query of upstream model `key` may stand for its table.
    fn admits(&mut self, key: &str, query: &Query) -> bool {
        if run_dependent(query).is_empty() {
            return true;
        }
        if self.through_stable && run_dependent_beyond_stable(query).is_empty() {
            let calls = crate::sqltools::stable_calls(query).join(", ");
            self.stable.insert(format!("{key} calls {calls}"));
            return true;
        }
        if let crate::sqltools::RunVolatility::Volatile(why) =
            crate::sqltools::query_volatility(query)
        {
            self.blocked.get_or_insert(format!(
                "{key} returns other rows on each run ({why}), so its query cannot stand for its table"
            ));
        }
        false
    }
}

/// Say in a refusal for stable-per-query calls which upstream models make them.
fn name_stable_upstream(admission: &mut Admission, stable: &BTreeSet<String>) {
    let refusal = admission
        .reasons
        .iter()
        .any(|r| r.detail == STABLE_QUERY_REFUSAL);
    if refusal {
        let calls: Vec<&str> = stable.iter().map(String::as_str).collect();
        admission.reasons.push(AdmissionReason::new(
            AdmissionCode::ExternalPremise,
            calls.join("; "),
        ));
    }
}

fn expand(
    pipeline: &Pipeline,
    key: &str,
    trail: &[String],
    declared: &[Equivalence],
    expansion: &mut Expansion,
) -> Option<Query> {
    let model = pipeline.models.get(key)?;
    if opaque(model) || trail.iter().any(|t| t == key) {
        return None;
    }
    let mut query = single_query(&model.sql)?;
    if !trail.is_empty()
        && (!stored_rows_differ(model).is_empty() || !expansion.admits(key, &query))
    {
        return None; // its stored rows are not what a fresh run of its query returns
    }
    let mut deeper = trail.to_vec();
    deeper.push(key.to_string());
    paste_upstream(pipeline, &mut query, &mut |found| {
        expand(pipeline, found, &deeper, declared, expansion)
            .map(Some)
            .ok_or(())
    })?;
    for rule in rewrite_reads(pipeline, &mut query, declared) {
        crate::util::push_unique(&mut expansion.used, rule);
    }
    Some(query)
}

/// The query of `key` as a text to run for a check, not to prove with: upstream queries are
/// pasted in, even run-dependent ones. A model whose stored rows are not its query's (or whose
/// query cannot be read) stays read by name, and is returned in the second value.
pub(crate) fn inlined_for_check(
    pipeline: &Pipeline,
    key: &str,
) -> Option<(String, BTreeSet<String>)> {
    let mut by_name = BTreeSet::new();
    let query = expand_for_check(pipeline, key, &[], &mut by_name)?;
    let sql = print(&query);
    (sql.len() <= MAX_INLINE_CHARS).then_some((sql, by_name))
}

fn expand_for_check(
    pipeline: &Pipeline,
    key: &str,
    trail: &[String],
    by_name: &mut BTreeSet<String>,
) -> Option<Query> {
    if trail.iter().any(|t| t == key) {
        return None;
    }
    let mut query = single_query(&pipeline.models.get(key)?.sql)?;
    let mut deeper = trail.to_vec();
    deeper.push(key.to_string());
    paste_upstream(pipeline, &mut query, &mut |found| {
        let model = &pipeline.models[found];
        if opaque(model) || !stored_rows_differ(model).is_empty() {
            by_name.insert(found.to_string());
            return Ok(None);
        }
        expand_for_check(pipeline, found, &deeper, by_name)
            .map(Some)
            .ok_or(())
    })?;
    Some(query)
}

/// Paste into `query`, for each model it reads, the query `body` gives for it (`None`: it stays
/// read by name). `None` when one cannot be pasted: `body` failed, a `WITH` name of `query` would
/// capture a read, or the text grew past [`MAX_INLINE_CHARS`].
fn paste_upstream(
    pipeline: &Pipeline,
    query: &mut Query,
    body: &mut dyn FnMut(&str) -> Result<Option<Query>, ()>,
) -> Option<()> {
    let ctes = cte_names(query);
    let resolve = |name: &str| -> Option<String> {
        let found = pipeline.resolve(name)?;
        pipeline.models.contains_key(&found).then_some(found)
    };
    let mut failed = false;
    let mut swap = |_: &ObjectName, alias: Option<&Ident>, found: &str| match body(found) {
        Ok(None) => Ok(None),
        Ok(Some(pasted)) if ctes.is_disjoint(&bare_reads(&pasted)) => {
            Ok(Some(TableFactor::Derived {
                subquery: Box::new(pasted),
                alias: Some(Ident::new(crate::sqltools::alias_of(alias, found))),
                sample: None,
            }))
        }
        Ok(Some(_)) => {
            failed = true;
            Err(ReplaceError::Captured(found.to_string()))
        }
        Err(()) => {
            failed = true;
            Err(ReplaceError::Parse("cannot inline".into()))
        }
    };
    let replaced = replace_in_query(query, &resolve, &mut swap);
    (replaced.is_ok() && !failed && print(query).len() <= MAX_INLINE_CHARS).then_some(())
}

/// Prove two pasted queries return the same rows, with the pipeline's declared facts.
pub fn prove_queries(
    left: &str,
    right: &str,
    schema: Option<&ProverSchema>,
) -> Result<Value, String> {
    if left.trim().is_empty() || right.trim().is_empty() {
        return Err("paste both queries".into());
    }
    let options = ProveOptions::for_caller(
        schema.cloned(),
        false,
        kumosql_prover::SearchConfig::default(),
    );
    let result = prove_equivalent_shared(left, right, &options);
    let status = match result.status {
        EquivalenceStatus::Proven => "proven_equivalent",
        EquivalenceStatus::NotEquivalent => "not_equivalent",
        EquivalenceStatus::Unknown if !result.conditions.is_empty() => "proven_conditionally",
        EquivalenceStatus::Unknown => "unknown",
    };
    // the status is what was proved; the admission whether it may replace the query as it stands
    let admission = result.admission(left, right, &options, &AdmissionPolicy::default());
    let mut data = json!({"status": status, "reason": result.reason, "assumptions": result.assumptions,
                          "admission": admission});
    if status == "proven_conditionally" {
        data["conditions"] = serde_json::to_value(&result.conditions).unwrap_or(Value::Null);
        data["conditional_assumptions"] = json!(result.conditional_assumptions);
    }
    if let Some(example) = &result.counterexample {
        data["counterexample"] = serde_json::to_value(example).unwrap_or(Value::Null);
    }
    Ok(data)
}

/// Prove two models in a plain `(name, sql)` pipeline equivalent, layer by layer, with an
/// optional [`kumosql_pipeline::SourceSchema`].
pub fn prove_sql_models(
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    source_schema: Option<kumosql_pipeline::SourceSchema>,
    first: &str,
    second: &str,
    options: &ProveModelsOptions,
) -> Result<PipelineResult, String> {
    let pipeline = Pipeline::from_queries(models, source_schema);
    prove_models(&pipeline, first, second, options)
}

/// The models of a pipeline by key (for building copies).
pub fn model_map(pipeline: &Pipeline) -> BTreeMap<String, Model> {
    pipeline.models.clone()
}

// ------------------------------------------------------------------ saved equivalences and the crosswalk

/// The saved `equal` declarations (in the data folder `dir`, as
/// [`kumosql_analysis::equivalences`] keeps them) that a layer proof can assume, and why each
/// other one is left out.
///
/// A [`Equivalence`] says two tables hold the same rows under the same column names, so only a
/// whole-table declaration whose listed pairs keep their names (or that lists none) becomes one:
/// its `left` is the representative, and reads of `right` are rewritten to it. A declaration of
/// renamed or of only some columns needs a column-level rewrite this prover does not do, so it is
/// left out (the proof may stay unknown, never wrong). `differs` and `missing` records are never
/// read: [`kumosql_analysis::equivalences::load`] returns `equal` entries only.
pub fn saved_declarations(dir: &std::path::Path) -> (Vec<Equivalence>, Vec<String>) {
    let mut usable = Vec::new();
    let mut skipped = Vec::new();
    for item in kumosql_analysis::equivalences::load(dir) {
        let (Some(left), Some(right)) = (&item.left, &item.right) else {
            continue;
        };
        let same_names = item.columns.iter().all(|(a, b)| a == b);
        if item.whole && same_names {
            usable.push(Equivalence::new(left, right));
        } else {
            skipped.push(format!(
                "{} is not assumed by layer proofs: only a whole-table declaration with unchanged column names is",
                item.label()
            ));
        }
    }
    (usable, skipped)
}

/// `equivalence list`: the saved entries as JSON, each with its `label`; with `table` or `column`
/// the matching entries as [`kumosql_analysis::equivalences::lookup`] lists them.
pub fn equivalence_list(
    dir: &std::path::Path,
    status: Option<&str>,
    table: Option<&str>,
    column: Option<&str>,
) -> Result<Value, String> {
    use kumosql_analysis::equivalences as saved;
    if table.is_some() || column.is_some() {
        return saved::lookup_saved(dir, table, column, status)
            .map(Value::Array)
            .map_err(|e| e.to_string());
    }
    if let Some(s) = status {
        saved::status(&json!(s)).map_err(|e| e.to_string())?;
    }
    Ok(Value::Array(
        saved::load_all(dir)
            .iter()
            .filter(|e| status.is_none_or(|s| e.status.eq_ignore_ascii_case(s)))
            .map(|e| {
                let mut v = e.to_json();
                v["label"] = json!(e.label());
                v
            })
            .collect(),
    ))
}

/// `equivalence add LEFT RIGHT [LEFTCOL=RIGHTCOL ...]`: save one entry. `-` names no table (with
/// `status` `missing`), and `LEFTCOL=` or `=RIGHTCOL` a column with no counterpart.
#[allow(clippy::too_many_arguments)]
pub fn equivalence_add(
    dir: &std::path::Path,
    left: &str,
    right: &str,
    columns: &[String],
    whole: bool,
    status: &str,
    explanation: Option<&str>,
    evidence: Option<&str>,
    verified_at: Option<&str>,
) -> Result<kumosql_analysis::equivalences::Equivalence, String> {
    let mut pairs = Vec::new();
    for pair in columns {
        let (a, b) = pair
            .split_once('=')
            .ok_or("write column pairs as LEFTCOL=RIGHTCOL")?;
        pairs.push(json!([a.trim(), b.trim()]));
    }
    let item = json!({
        "left": left, "right": right, "columns": pairs, "whole": whole, "status": status,
        "explanation": explanation, "evidence": evidence, "verified_at": verified_at,
    });
    kumosql_analysis::equivalences::add(dir, &item).map_err(|e| e.to_string())
}

/// `equivalence remove RIGHT [--left LEFT] [--status S]`: without `status`, every status.
pub fn equivalence_remove(
    dir: &std::path::Path,
    right: &str,
    left: Option<&str>,
    status: Option<&str>,
) -> Result<bool, String> {
    kumosql_analysis::equivalences::remove(dir, right, left, status).map_err(|e| e.to_string())
}

/// `equivalence suggest --left SPEC --right SPEC`: ranked crosswalk candidates between two sets
/// of tables of `pipeline`, with how each spec was matched (`selection`). Reads only: nothing is
/// saved, and the saved entries of `dir` only inform the meanings and `already_declared`.
pub fn equivalence_suggest(
    pipeline: &Pipeline,
    left_specs: &[String],
    right_specs: &[String],
    dir: &std::path::Path,
    top: Option<usize>,
    min_score: f64,
) -> Result<Value, String> {
    use kumosql_analysis::crosswalk;
    let (lefts, left_how) = crosswalk::select_tables(pipeline, left_specs)?;
    let (rights, right_how) = crosswalk::select_tables(pipeline, right_specs)?;
    let options = crosswalk::SuggestOptions {
        top,
        min_score,
        ..crosswalk::SuggestOptions::saved(dir)
    };
    let mut result = crosswalk::suggest_crosswalk(pipeline, &lefts, &rights, &options)?;
    result["selection"] = json!({"left": left_how, "right": right_how});
    Ok(result)
}

//! What a proof establishes, kept apart from permission to apply a rewrite automatically.
//!
//! [`assess`] reads an [`EquivalenceResult`] into a [`ProofAssessment`]: one [`ProofOutcome`]
//! (the analyst outcome of docs/equivalence-contract.md), the observation the prover compared,
//! every premise the proof consumed with its [`PremiseKind`] and [`Discharge`], the conditions a
//! conditional proof still needs, and why an unresolved pair stayed open. [`decide`] turns an
//! assessment and an [`AdmissionPolicy`] into one [`Admission`]: permitted or refused, with
//! machine-readable [`AdmissionReason`]s.
//!
//! Premises are recognized by identity with the texts this crate records: the public constants
//! (such as [`crate::canonical::ERRORS_ASSUMPTION`]) and the fact texts the supplied schema can
//! produce. Nothing is parsed out of prose, and a text that is not recognized fails closed: it
//! counts as an external premise, so the result is conditional at best and refused. This costs
//! coverage, never soundness.
//!
//! Discharges are structural and quantify over every input: a premise is discharged only by the
//! bound inputs (declared types and column lists), by a check that holds for every database
//! (no SQL operation of either query can raise an error; no value either query reads or computes
//! can be a FLOAT64), or by an explicit authorization in the policy. A planner check, a finite
//! sample or a solver suggestion never discharges anything.

use std::collections::HashMap;

use kumosql_sql::ast::*;
use serde::Serialize;

use crate::canonical::{
    is_using_premise, ERRORS_ASSUMPTION, FLOAT_AGGREGATION_ASSUMPTION, NAN_ASSUMPTION,
    QUALIFIED_ASSUMPTION, ROUTINE_ASSUMPTION, USING_ASSUMPTION,
};
use crate::equivalence::{EquivalenceResult, EquivalenceStatus, ProveOptions};
use crate::schema::{base_type, ProverSchema, DECLARED_FACTS_NOTE};
use crate::smt::{Condition, SAME_TIE_BREAKING_ASSUMPTION};
use crate::tie_determinism::{check_tie_determinism_with, TieFacts};

/// Why [`decide`] refuses a proof of a pair whose result depends on tied rows.
pub const TIE_REFUSAL: &str =
    "a result depends on how BigQuery breaks ties, so no single output can be promised";

/// The method note of a closed-query proof: it names the successful-results scope.
pub const CLOSED_EVALUATION_NOTE: &str =
    "queries that read no data are evaluated exactly by the bounded evaluator";

/// The analyst outcome for the requested question.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProofOutcome {
    /// Every input, the full requested observation, no premise beyond the bound inputs.
    Unconditional,
    /// A universal proof for a narrower observation or domain (for example only inputs on which
    /// both queries succeed, or positions without names).
    Scoped,
    /// A proof that consumes premises the inputs do not establish.
    Conditional,
    /// A checked discrepancy for the requested question. It takes precedence over any narrower
    /// theorem, which stays in [`ProofAssessment::missing`] and the premises.
    WitnessedDifference,
    /// Neither proved nor refuted; see [`ProofAssessment::unresolved`].
    Unresolved,
}

impl ProofOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            ProofOutcome::Unconditional => "unconditional",
            ProofOutcome::Scoped => "scoped",
            ProofOutcome::Conditional => "conditional",
            ProofOutcome::WitnessedDifference => "witnessed_difference",
            ProofOutcome::Unresolved => "unresolved",
        }
    }
}

/// Why an unresolved pair stayed open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnresolvedCause {
    /// A construct the prover does not model, or input it could not read.
    Unsupported,
    /// The time budget ran out ([`EquivalenceResult::timed_out`]).
    TimedOut,
    /// The supported search found neither a proof nor a witness.
    Inconclusive,
}

/// What kind of premise a recorded text is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PremiseKind {
    /// [`ERRORS_ASSUMPTION`]: only inputs on which both queries succeed are compared.
    SuccessfulResultsScope,
    /// [`CLOSED_EVALUATION_NOTE`]: names the successful-results scope of a closed proof.
    ClosedEvaluation,
    /// A declared column type or column list: part of the bound inputs.
    DeclaredType,
    /// A declared key, foreign key, NOT NULL or no-NaN fact, or the note that such facts hold.
    DeclaredFact,
    /// [`NAN_ASSUMPTION`].
    NoNan,
    /// [`FLOAT_AGGREGATION_ASSUMPTION`].
    FloatAggregationOrder,
    /// [`SAME_TIE_BREAKING_ASSUMPTION`].
    SameTieBreaking,
    /// [`ROUTINE_ASSUMPTION`].
    Routine,
    /// The exact-arithmetic hypotheses of [`crate::exact`].
    ExactArithmetic,
    /// [`USING_ASSUMPTION`], [`QUALIFIED_ASSUMPTION`].
    NameResolution,
    /// [`crate::volatile::STABLE_QUERY_ASSUMPTION`] (or its statement form): stable-per-query
    /// calls such as `CURRENT_DATE` return one value shared by both sides. Recognized after the
    /// premise registry, never discharged by it: it stays external, so the default policy
    /// refuses it and only an explicit execution admission authorizes it.
    StableQuery,
    /// A text this module does not recognize. Fails closed.
    Unrecognized,
}

/// How a premise stands for the question asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", content = "by", rename_all = "snake_case")]
pub enum Discharge {
    /// Established by the bound inputs (declared types and columns).
    Input,
    /// Proved for every admissible input by the named structural check.
    Proved(String),
    /// Restricts the claim: the result is scoped to the inputs where it holds.
    Scope,
    /// Holds only if something outside the inputs is true.
    External,
}

/// One premise a proof consumed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Premise {
    pub kind: PremiseKind,
    /// The recorded text, verbatim.
    pub text: String,
    pub discharge: Discharge,
}

/// The observation the prover compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Observation {
    /// Unordered bags of rows (`ignore_row_order`), not sequences.
    pub bag: bool,
    /// Output column names were compared (`compare_names`).
    pub names: bool,
    /// A bag proof would discard a change to the outer ORDER BY clause.
    pub order_change_ignored: bool,
}

/// What an [`EquivalenceResult`] establishes, classified once.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProofAssessment {
    pub outcome: ProofOutcome,
    pub observation: Observation,
    /// The premises the proof (or the conditional proof) consumed.
    pub premises: Vec<Premise>,
    /// Conditions a conditional proof still needs (unmet obligations).
    pub missing: Vec<Condition>,
    /// Set for [`ProofOutcome::Unresolved`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unresolved: Option<UnresolvedCause>,
    /// Neither query's result depends on how tied rows are broken (no unresolved peers at a
    /// `LIMIT`, positional window or order-dependent aggregate), judged without declared keys.
    pub deterministic: bool,
    /// The same once the declared keys, NOT NULL columns and dependencies are granted.
    pub deterministic_given_facts: bool,
}

impl ProofAssessment {
    /// Premises that remain external (unrecognized ones included).
    pub fn external(&self) -> impl Iterator<Item = &Premise> {
        self.premises
            .iter()
            .filter(|p| p.discharge == Discharge::External)
    }
}

/// Classify a result for the question `left` versus `right` under `options`.
///
/// `left` and `right` are the SQL that was proved; the structural discharges read them. Pass
/// the same options the result was produced with.
pub fn assess(
    left: &str,
    right: &str,
    result: &EquivalenceResult,
    options: &ProveOptions,
) -> ProofAssessment {
    let schema = options.schema.as_ref();
    let texts = if result.status == EquivalenceStatus::Unknown {
        &result.conditional_assumptions
    } else {
        &result.assumptions
    };
    // Only a pair of static query bodies can use the same masked relations
    // as the prover. Match the registry against the restored evidence.
    let pair = (left.contains("${") || right.contains("${"))
        .then(|| crate::sqlx::Input::pair(left, right).ok())
        .flatten()
        .filter(|(l, r)| l.static_query() && r.static_query());
    let (structure, premises) = if let Some((l, r)) = pair {
        let bound = schema.and_then(|s| l.schema(s));
        let schema = bound.as_ref().or(schema);
        let structure = Structure::of(&l.sql, &r.sql, schema);
        let mut registry = Registry::new(schema);
        registry.texts = registry
            .texts
            .into_iter()
            .map(|(text, kind)| (l.restore(text), kind))
            .collect();
        let premises = structure.classify(&registry, texts);
        (structure, premises)
    } else {
        let structure = Structure::of(left, right, schema);
        let premises = structure.premises(schema, texts);
        (structure, premises)
    };
    let observation = Observation {
        bag: options.ignore_row_order,
        names: options.compare_names,
        order_change_ignored: options.ignore_row_order && structure.order_changed,
    };
    let witness = result.status == EquivalenceStatus::NotEquivalent;
    let (outcome, unresolved) = match result.status {
        EquivalenceStatus::NotEquivalent => (ProofOutcome::WitnessedDifference, None),
        EquivalenceStatus::Unknown if result.timed_out => {
            (ProofOutcome::Unresolved, Some(UnresolvedCause::TimedOut))
        }
        EquivalenceStatus::Unknown if !result.conditions.is_empty() => {
            (ProofOutcome::Conditional, None)
        }
        EquivalenceStatus::Unknown if result.unsupported => {
            (ProofOutcome::Unresolved, Some(UnresolvedCause::Unsupported))
        }
        EquivalenceStatus::Unknown => (
            ProofOutcome::Unresolved,
            Some(UnresolvedCause::Inconclusive),
        ),
        EquivalenceStatus::Proven => {
            if premises.iter().any(|p| p.discharge == Discharge::External) {
                (ProofOutcome::Conditional, None)
            } else if premises.iter().any(|p| p.discharge == Discharge::Scope)
                || !observation.names
                || observation.order_change_ignored
            {
                (ProofOutcome::Scoped, None)
            } else {
                (ProofOutcome::Unconditional, None)
            }
        }
    };
    ProofAssessment {
        outcome,
        observation,
        premises,
        missing: if witness {
            Vec::new()
        } else {
            result.conditions.clone()
        },
        unresolved,
        deterministic: structure.deterministic,
        deterministic_given_facts: structure.deterministic_given_facts,
    }
}

/// What automatic use may rely on beyond an unconditional proof.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct AdmissionPolicy {
    /// The declared facts of the supplied schema (keys, foreign keys, NOT NULL and no-NaN
    /// columns) are authorized for this operation: proofs consuming only those premises may be
    /// applied. Off by default: a declaration alone authorizes nothing.
    pub authorized_facts: bool,
    /// Accept the successful-results scope: the edit may change which inputs raise an SQL error.
    /// Off by default.
    pub accept_error_scope: bool,
    /// Accept that the two sides of a `USING` join have one type where the inputs do not declare
    /// both (`--admit data`). No declaration and no assertion grants it. Off by default.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub authorized_column_types: bool,
}

/// Why automatic use was refused (or what a permitted use relied on).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AdmissionCode {
    /// The input is the output: nothing to authorize.
    Unchanged,
    /// An unconditional proof.
    Proven,
    /// A policy authorized a premise the proof consumed.
    AuthorizedPremise,
    /// A checked difference for the requested question.
    Witness,
    /// A premise that is neither discharged nor authorized.
    ExternalPremise,
    /// A conditional proof's missing obligation.
    UnmetCondition,
    /// The proof covers fewer inputs or a narrower observation than the edit needs.
    OutOfScope,
    /// Unsupported input.
    Unsupported,
    /// The time budget ran out.
    TimedOut,
    /// Neither proved nor refuted.
    Inconclusive,
    /// A check outside the proof refused the edit (order, determinism, layout, a rule failure).
    Refused,
}

/// One reason behind an [`Admission`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AdmissionReason {
    pub code: AdmissionCode,
    pub detail: String,
}

impl AdmissionReason {
    pub fn new(code: AdmissionCode, detail: impl Into<String>) -> Self {
        AdmissionReason {
            code,
            detail: detail.into(),
        }
    }
}

/// The single decision whether a change may be applied automatically.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Admission {
    pub permitted: bool,
    pub reasons: Vec<AdmissionReason>,
}

/// Decision for command and tool interfaces that must not echo SQL, identifiers
/// or free-form diagnostics. The scope is the observation of the enclosing report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AdmissionSummary {
    pub permitted: bool,
    pub reasons: Vec<AdmissionCode>,
}

impl Admission {
    pub fn summary(&self) -> AdmissionSummary {
        let mut reasons = Vec::new();
        for reason in &self.reasons {
            if !reasons.contains(&reason.code) {
                reasons.push(reason.code);
            }
        }
        AdmissionSummary {
            permitted: self.permitted,
            reasons,
        }
    }

    pub fn permit(reason: AdmissionReason) -> Self {
        Admission {
            permitted: true,
            reasons: vec![reason],
        }
    }

    pub fn refuse(reason: AdmissionReason) -> Self {
        Admission {
            permitted: false,
            reasons: vec![reason],
        }
    }

    /// Both must permit; reasons of a refusal come first.
    pub fn and(mut self, other: Admission) -> Admission {
        match (self.permitted, other.permitted) {
            (true, false) => other.and(self),
            (false, true) => self,
            _ => {
                for r in other.reasons {
                    if !self.reasons.contains(&r) {
                        self.reasons.push(r);
                    }
                }
                self
            }
        }
    }
}

/// Decide automatic use of a proved change. Refuses anything but an unconditional proof unless
/// the policy authorizes exactly the premises that remain.
pub fn decide(assessment: &ProofAssessment, policy: &AdmissionPolicy) -> Admission {
    let mut refusals: Vec<AdmissionReason> = Vec::new();
    let mut relied: Vec<AdmissionReason> = Vec::new();
    match assessment.outcome {
        ProofOutcome::WitnessedDifference => {
            return Admission::refuse(AdmissionReason::new(
                AdmissionCode::Witness,
                "a checked input separates the two queries",
            ));
        }
        ProofOutcome::Unresolved => {
            let (code, detail) = match assessment.unresolved {
                Some(UnresolvedCause::Unsupported) => (
                    AdmissionCode::Unsupported,
                    "the prover does not support the input",
                ),
                Some(UnresolvedCause::TimedOut) => {
                    (AdmissionCode::TimedOut, "the time budget ran out")
                }
                _ => (AdmissionCode::Inconclusive, "neither proved nor refuted"),
            };
            return Admission::refuse(AdmissionReason::new(code, detail));
        }
        _ => {}
    }
    for condition in &assessment.missing {
        refusals.push(AdmissionReason::new(
            AdmissionCode::UnmetCondition,
            condition.text.clone(),
        ));
    }
    if !assessment.deterministic
        && !(policy.authorized_facts && assessment.deterministic_given_facts)
    {
        refusals.push(AdmissionReason::new(AdmissionCode::OutOfScope, TIE_REFUSAL));
    }
    if !assessment.observation.names {
        refusals.push(AdmissionReason::new(
            AdmissionCode::OutOfScope,
            "output names were not compared",
        ));
    }
    if assessment.observation.order_change_ignored {
        refusals.push(AdmissionReason::new(
            AdmissionCode::OutOfScope,
            "a bag comparison cannot establish a change to the final ORDER BY",
        ));
    }
    check_premises(&assessment.premises, policy, &mut refusals, &mut relied);
    if !refusals.is_empty() {
        return Admission {
            permitted: false,
            reasons: refusals,
        };
    }
    let mut reasons = vec![AdmissionReason::new(
        AdmissionCode::Proven,
        match assessment.outcome {
            ProofOutcome::Unconditional => "an unconditional proof".to_string(),
            other => format!(
                "a {} proof whose premises the policy authorizes",
                other.as_str()
            ),
        },
    )];
    reasons.extend(relied);
    Admission {
        permitted: true,
        reasons,
    }
}

/// Grant the execution premises of `assessment` (`--admit execution`): each external one counts as
/// established, and is returned as an `authorized_premise` reason.
pub fn grant_execution_premises(assessment: &mut ProofAssessment) -> Vec<AdmissionReason> {
    let mut granted = Vec::new();
    for premise in &mut assessment.premises {
        if premise.discharge == Discharge::External
            && crate::assumptions::category_of(premise.kind)
                == crate::assumptions::AssumptionCategory::Execution
        {
            premise.discharge = Discharge::Input;
            granted.push(AdmissionReason::new(
                AdmissionCode::AuthorizedPremise,
                premise.text.clone(),
            ));
        }
    }
    granted
}

/// Grant the same tie-breaking premise (`--same-tie-breaking`, or `--admit execution`) to an
/// edit that leaves every tie-dependent site as it was: `left` and `right` have the same windows
/// and `LIMIT`s whose rows depend on ties, so only the premise that both runs break those ties
/// alike stands between the proof and the edit. The proof must have been made with
/// [`ProveOptions::same_tie_breaking`], which compares each such site structurally.
///
/// Nothing is granted when the two queries have different sites (the edit changed, added or
/// removed a window), when either cannot be inspected, or for a site whose choice is not between
/// rows tied on an ordering (`ANY_VALUE`, a `LIMIT` or collecting aggregate without `ORDER BY`,
/// approximate aggregates, arrays). What is granted is returned as `authorized_premise` reasons.
pub fn grant_same_tie_breaking(
    assessment: &mut ProofAssessment,
    left: &str,
    right: &str,
    facts: &TieFacts,
) -> Vec<AdmissionReason> {
    if !same_tie_sites(left, right, facts) {
        return Vec::new();
    }
    assessment.deterministic = true;
    assessment.deterministic_given_facts = true;
    let mut granted = Vec::new();
    for premise in &mut assessment.premises {
        if premise.discharge == Discharge::External && premise.kind == PremiseKind::SameTieBreaking
        {
            premise.discharge = Discharge::Input;
            granted.push(AdmissionReason::new(
                AdmissionCode::AuthorizedPremise,
                premise.text.clone(),
            ));
        }
    }
    if granted.is_empty() {
        granted.push(AdmissionReason::new(
            AdmissionCode::AuthorizedPremise,
            SAME_TIE_BREAKING_ASSUMPTION,
        ));
    }
    granted
}

/// Whether `left` and `right` have the same, non-empty set of windows and `LIMIT`s whose rows
/// depend on how ties are broken: an edit that changes, adds or removes one does not.
pub fn same_tie_sites(left: &str, right: &str, facts: &TieFacts) -> bool {
    let sites = |sql: &str| -> Option<Vec<(String, String)>> {
        let report = check_tie_determinism_with(sql, facts);
        if report.unsupported.is_some() {
            return None;
        }
        let mut sites = Vec::new();
        for f in report.findings {
            if !f.breaks_ties() {
                return None;
            }
            sites.push((f.function, f.detail));
        }
        sites.sort();
        Some(sites)
    };
    matches!((sites(left), sites(right)), (Some(a), Some(b)) if !a.is_empty() && a == b)
}

/// Whether `text` is the same tie-breaking assumption, on its own or naming its site.
pub(crate) fn is_same_tie_breaking(text: &str) -> bool {
    text.strip_prefix(SAME_TIE_BREAKING_ASSUMPTION)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(": "))
}

pub(crate) fn check_premises(
    premises: &[Premise],
    policy: &AdmissionPolicy,
    refusals: &mut Vec<AdmissionReason>,
    relied: &mut Vec<AdmissionReason>,
) {
    for premise in premises {
        match (&premise.discharge, premise.kind) {
            (Discharge::Input, _) | (Discharge::Proved(_), _) => {}
            (Discharge::Scope, _) if policy.accept_error_scope => relied.push(
                AdmissionReason::new(AdmissionCode::AuthorizedPremise, premise.text.clone()),
            ),
            (Discharge::Scope, _) => refusals.push(AdmissionReason::new(
                AdmissionCode::OutOfScope,
                format!(
                    "only inputs on which both queries succeed: {}",
                    premise.text
                ),
            )),
            (Discharge::External, PremiseKind::DeclaredFact) if policy.authorized_facts => relied
                .push(AdmissionReason::new(
                    AdmissionCode::AuthorizedPremise,
                    premise.text.clone(),
                )),
            (Discharge::External, PremiseKind::NameResolution)
                if policy.authorized_column_types && is_using_premise(&premise.text) =>
            {
                relied.push(AdmissionReason::new(
                    AdmissionCode::AuthorizedPremise,
                    premise.text.clone(),
                ))
            }
            (Discharge::External, _) => refusals.push(AdmissionReason::new(
                AdmissionCode::ExternalPremise,
                premise.text.clone(),
            )),
        }
    }
}

// ------------------------------------------------------------------ premise registry

/// The texts this crate records, by kind.
struct Registry {
    texts: HashMap<String, PremiseKind>,
}

impl Registry {
    fn new(schema: Option<&ProverSchema>) -> Self {
        let mut texts: HashMap<String, PremiseKind> = HashMap::new();
        let fixed: [(&str, PremiseKind); 11] = [
            (ERRORS_ASSUMPTION, PremiseKind::SuccessfulResultsScope),
            (CLOSED_EVALUATION_NOTE, PremiseKind::ClosedEvaluation),
            (NAN_ASSUMPTION, PremiseKind::NoNan),
            (
                FLOAT_AGGREGATION_ASSUMPTION,
                PremiseKind::FloatAggregationOrder,
            ),
            (SAME_TIE_BREAKING_ASSUMPTION, PremiseKind::SameTieBreaking),
            (ROUTINE_ASSUMPTION, PremiseKind::Routine),
            (
                crate::exact::EXACT_ARITHMETIC_ASSUMPTION,
                PremiseKind::ExactArithmetic,
            ),
            (
                crate::exact::OPERAND_ASSUMPTION,
                PremiseKind::ExactArithmetic,
            ),
            (crate::exact::ORDER_ASSUMPTION, PremiseKind::ExactArithmetic),
            (USING_ASSUMPTION, PremiseKind::NameResolution),
            (QUALIFIED_ASSUMPTION, PremiseKind::NameResolution),
        ];
        for (text, kind) in fixed {
            texts.insert(text.to_string(), kind);
        }
        texts.insert(
            crate::exact::FIXED_POINT_ASSUMPTION.to_string(),
            PremiseKind::ExactArithmetic,
        );
        if let Some(schema) = schema {
            texts.insert(DECLARED_FACTS_NOTE.to_string(), PremiseKind::DeclaredFact);
            for (key, table) in &schema.tables {
                if !table.columns.is_empty() {
                    texts.insert(
                        format!("{key} has exactly its declared columns (declared)"),
                        PremiseKind::DeclaredType,
                    );
                }
                for (c, t) in &table.types {
                    let t = base_type(t);
                    texts.insert(
                        crate::schema::using_type_fact(&format!("{key}.{c}"), &t),
                        PremiseKind::DeclaredType,
                    );
                    use crate::comparison::Domain;
                    if !matches!(
                        Domain::from_base_type(&t),
                        Domain::Unknown | Domain::Float64
                    ) {
                        texts.insert(
                            crate::schema::column_type_premise(&format!("{key}.{c}"), &t),
                            PremiseKind::DeclaredType,
                        );
                    }
                    if matches!(t.as_str(), "NUMERIC" | "BIGNUMERIC") {
                        texts.insert(
                            format!("{key}.{c} holds exact NUMERIC values (declared type)"),
                            PremiseKind::DeclaredType,
                        );
                    }
                }
                for c in &table.not_null {
                    texts.insert(
                        format!("{key}.{c} is NOT NULL (declared)"),
                        PremiseKind::DeclaredFact,
                    );
                }
                for c in &table.not_nan {
                    texts.insert(
                        crate::schema::not_nan_fact(key, c),
                        PremiseKind::DeclaredFact,
                    );
                }
                for k in &table.unique_keys {
                    texts.insert(
                        format!("({}) is unique in {key} (declared key)", k.join(", ")),
                        PremiseKind::DeclaredFact,
                    );
                }
                for k in &table.scoped_unique_keys {
                    texts.insert(k.text(key), PremiseKind::DeclaredFact);
                }
                for fk in &table.foreign_keys {
                    let parent = schema
                        .resolve_key(&fk.parent)
                        .unwrap_or_else(|| fk.parent.clone());
                    texts.insert(
                        format!(
                            "{key}({}) references {parent}({}) (declared foreign key)",
                            fk.columns.join(", "),
                            fk.parent_columns.join(", ")
                        ),
                        PremiseKind::DeclaredFact,
                    );
                }
            }
        }
        Registry { texts }
    }

    fn premise(&self, text: &str, structure: &Structure) -> Premise {
        let kind = self.texts.get(text).copied().unwrap_or_else(|| {
            // the prover records the site after the assumption
            if is_same_tie_breaking(text) {
                PremiseKind::SameTieBreaking
            } else if is_using_premise(text) {
                PremiseKind::NameResolution
            } else {
                PremiseKind::Unrecognized
            }
        });
        let discharge = match kind {
            PremiseKind::DeclaredType => Discharge::Input,
            PremiseKind::Unrecognized => Discharge::External,
            _ if structure.same_query => Discharge::Proved(
                "the queries are the same once grouping parentheses are removed".to_string(),
            ),
            PremiseKind::SuccessfulResultsScope | PremiseKind::ClosedEvaluation => {
                if structure.cannot_fail {
                    Discharge::Proved(
                        "no operation of either query can raise an SQL error".to_string(),
                    )
                } else {
                    Discharge::Scope
                }
            }
            PremiseKind::NoNan if structure.no_float => {
                Discharge::Proved("neither query reads or computes a FLOAT64 value".to_string())
            }
            _ => Discharge::External,
        };
        Premise {
            kind,
            text: text.to_string(),
            discharge,
        }
    }
}

// ------------------------------------------------------------------ structural discharges

/// Facts about both queries that hold on every database.
#[derive(Default)]
pub(crate) struct Structure {
    /// The two queries parse to the same tree once grouping parentheses are removed, so they
    /// are the same computation: no premise and no tie can tell them apart.
    same_query: bool,
    order_changed: bool,
    /// No SQL operation of either query can raise an error.
    cannot_fail: bool,
    /// Neither query reads or computes a FLOAT64 value.
    no_float: bool,
    /// Neither result depends on how tied rows are broken.
    pub(crate) deterministic: bool,
    /// The same, once declared keys and NOT NULL columns are granted.
    pub(crate) deterministic_given_facts: bool,
}

impl Structure {
    fn of(left: &str, right: &str, schema: Option<&ProverSchema>) -> Self {
        let parse = |sql: &str| -> Option<Query> {
            if kumosql_sql::looks_like_sqlx(sql) {
                return None;
            }
            kumosql_sql::parse_query(sql).ok()
        };
        match (parse(left), parse(right)) {
            (Some(l), Some(r)) => Self::pair(
                &l,
                &r,
                schema,
                without_parentheses(&l) == without_parentheses(&r),
            ),
            _ => Self::default(),
        }
    }

    // Equality of syntax can establish that an edit preserves the computation.
    // It cannot make two independent executions pick identical rows for containment.
    pub(crate) fn pair(
        l: &Query,
        r: &Query,
        schema: Option<&ProverSchema>,
        same_query: bool,
    ) -> Self {
        Self {
            same_query,
            order_changed: l.order_by != r.order_by,
            cannot_fail: query_cannot_fail(l) && query_cannot_fail(r),
            no_float: query_has_no_float(l, schema) && query_has_no_float(r, schema),
            deterministic: same_query
                || (deterministic(l, schema, false) && deterministic(r, schema, false)),
            deterministic_given_facts: same_query
                || (deterministic(l, schema, true) && deterministic(r, schema, true)),
        }
    }

    pub(crate) fn premises(&self, schema: Option<&ProverSchema>, texts: &[String]) -> Vec<Premise> {
        self.classify(&Registry::new(schema), texts)
    }

    fn classify(&self, registry: &Registry, texts: &[String]) -> Vec<Premise> {
        let mut out: Vec<Premise> = Vec::new();
        for text in texts {
            let mut premise = registry.premise(text, self);
            // the registry does not know the stable-per-query text; it stays external (as an
            // unrecognized text does) and is typed so an execution admission can name it
            if premise.kind == PremiseKind::Unrecognized
                && crate::volatile::is_stable_query_assumption(&premise.text)
            {
                premise.kind = PremiseKind::StableQuery;
            }
            if !out.contains(&premise) {
                out.push(premise);
            }
        }
        // The note that declared facts hold in the data accompanies any declared text, types
        // included. With no declared fact consumed, a recognized note asserts nothing.
        // Without the corresponding registry entry the text must stay external.
        let consumes_fact = out
            .iter()
            .any(|p| p.kind == PremiseKind::DeclaredFact && p.text != DECLARED_FACTS_NOTE);
        if !consumes_fact {
            for p in out.iter_mut().filter(|p| p.text == DECLARED_FACTS_NOTE) {
                if p.kind == PremiseKind::DeclaredFact && p.discharge == Discharge::External {
                    p.discharge = Discharge::Proved(
                        "no declared key, foreign key, NOT NULL or no-NaN fact is consumed"
                            .to_string(),
                    );
                }
            }
        }
        out
    }
}

/// `query` with every grouping parenthesis removed. The tree already records the grouping, so
/// removing `Expr::Nested` keeps the meaning.
fn without_parentheses(query: &Query) -> Query {
    let mut query = query.clone();
    walk_query_exprs_mut(&mut query, &mut |e| {
        if let Expr::Nested(inner) = e {
            let inner = std::mem::replace(&mut **inner, Expr::Default);
            *e = inner;
        }
    });
    query
}

/// Whether this expression node alone (its children are judged separately) cannot raise an SQL
/// error: the node list of [`query_cannot_fail`].
pub(crate) fn node_cannot_fail(e: &Expr) -> bool {
    match e {
        // the value can be any expression, and a large one is out of range
        Expr::Literal(Literal::Interval(_)) => false,
        Expr::Identifier(_)
        | Expr::CompoundIdentifier(_)
        | Expr::Literal(_)
        | Expr::Nested(_)
        | Expr::IsNull { .. }
        | Expr::IsBool { .. }
        | Expr::IsDistinctFrom { .. }
        | Expr::InList { .. }
        | Expr::InSubquery { .. }
        | Expr::InUnnest { .. }
        | Expr::Between { .. }
        | Expr::Case { .. }
        | Expr::Exists(_) => true,
        Expr::UnaryOp { op, .. } => *op == UnaryOperator::Not,
        Expr::BinaryOp { op, .. } => matches!(
            op,
            BinaryOperator::And
                | BinaryOperator::Or
                | BinaryOperator::Eq
                | BinaryOperator::NotEq
                | BinaryOperator::Lt
                | BinaryOperator::LtEq
                | BinaryOperator::Gt
                | BinaryOperator::GtEq
        ),
        Expr::Function(f) => {
            f.over.is_none()
                && f.limit.is_none()
                && matches!(
                    f.upper_name().as_str(),
                    "COUNT"
                        | "COUNTIF"
                        | "MIN"
                        | "MAX"
                        | "COALESCE"
                        | "IFNULL"
                        | "IF"
                        | "LOGICAL_AND"
                        | "LOGICAL_OR"
                )
        }
        _ => false,
    }
}

/// Whether no operation of `query` can raise an SQL error on any database: only column reads,
/// literals, comparisons, logical connectives, `IS`, `IN`, `EXISTS`, `CASE`, and `COUNT`,
/// `COUNTIF`, `MIN`, `MAX`, `COALESCE`, `IFNULL`, `IF`, `LOGICAL_AND`, `LOGICAL_OR` without a
/// window, over plain tables, derived tables, joins and `UNNEST`, with literal `LIMIT`/`OFFSET`.
/// Arithmetic, casts, `INTERVAL`, scalar subqueries, `LIKE` and any other function may fail.
pub fn query_cannot_fail(query: &Query) -> bool {
    struct Check(bool);
    impl Visitor for Check {
        fn visit_query(&mut self, q: &Query) {
            if !q.pipes.is_empty() {
                self.0 = false;
            }
            if let Some(limit) = &q.limit {
                let literal = |e: &Expr| matches!(e.unnested(), Expr::Literal(Literal::Int(_)));
                if !literal(&limit.count) || !limit.offset.as_ref().is_none_or(literal) {
                    self.0 = false;
                }
            }
        }
        fn visit_table_factor(&mut self, factor: &TableFactor) {
            if !matches!(
                factor,
                TableFactor::Table { .. }
                    | TableFactor::Derived { .. }
                    | TableFactor::Unnest { .. }
                    | TableFactor::NestedJoin { .. }
            ) {
                self.0 = false;
            }
        }
        fn visit_expr(&mut self, e: &Expr) {
            self.0 &= node_cannot_fail(e);
        }
    }
    let mut check = Check(true);
    walk_query(query, &mut check);
    check.0
}

/// Structural FLOAT64 check used to discharge the NaN premise. Requires known
/// non-floating declarations for every collected table and rejects floating literals,
/// parameters, division, potentially floating annotations, pipe CALL and unreviewed
/// functions. This relies on complete table references and the types of the reviewed
/// operations, including any implicit conversions.
pub fn query_has_no_float(query: &Query, schema: Option<&ProverSchema>) -> bool {
    let Some(schema) = schema else {
        return false;
    };
    let tables = query.referenced_tables();
    let tables_ok = tables.iter().all(|t| {
        schema.table(&t.dotted()).is_some_and(|table| {
            !table.columns.is_empty()
                && table.columns.iter().all(|c| {
                    table
                        .base_type_of(c)
                        .is_some_and(|ty| crate::schema::type_excludes_nan(&ty))
                })
        })
    });
    if !tables_ok {
        return false;
    }
    struct Check(bool);
    impl Visitor for Check {
        fn visit_query(&mut self, query: &Query) {
            for pipe in &query.pipes {
                match pipe {
                    // CALL has no Expr::Function callback and the result schema is unknown.
                    PipeOperator::Call { .. } => self.0 = false,
                    // The general expression walk treats UNPIVOT aliases as keys.
                    PipeOperator::Unpivot { columns, .. } => {
                        for column in columns {
                            if let Some(key) = &column.alias {
                                walk_expr(key, self);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        fn visit_table_factor(&mut self, factor: &TableFactor) {
            if !matches!(
                factor,
                TableFactor::Table { .. }
                    | TableFactor::Derived { .. }
                    | TableFactor::NestedJoin { .. }
            ) {
                self.0 = false;
            }
        }
        fn visit_expr(&mut self, e: &Expr) {
            self.0 &= expression_excludes_float(e);
        }
    }
    let mut check = Check(true);
    walk_query(query, &mut check);
    check.0
}

// This node only. The visitor checks the children too. A constructor
// can introduce a type by coercion even when every child is an integer.
fn expression_excludes_float(e: &Expr) -> bool {
    match e {
        Expr::Literal(Literal::Float(_)) | Expr::Parameter(_) => false,
        Expr::BinaryOp { op, .. } => *op != BinaryOperator::Divide,
        Expr::Cast { data_type, .. } => !may_hold_float(data_type),
        Expr::Literal(Literal::Range { element, .. }) => !may_hold_float(element),
        Expr::Array {
            element_type: Some(t),
            ..
        } => !may_hold_float(t),
        Expr::Struct {
            typed: Some(fields),
            ..
        } => !fields.iter().any(|f| may_hold_float(&f.data_type)),
        Expr::Function(f) => matches!(
            f.upper_name().as_str(),
            "COUNT"
                | "COUNTIF"
                | "MIN"
                | "MAX"
                | "SUM"
                | "COALESCE"
                | "IFNULL"
                | "IF"
                | "LOGICAL_AND"
                | "LOGICAL_OR"
                | "UPPER"
                | "LOWER"
                | "CONCAT"
                | "LENGTH"
                | "TRIM"
                | "SUBSTR"
        ),
        _ => true,
    }
}

/// Whether a value of this type can be or contain a FLOAT64 (unknown names can).
fn may_hold_float(t: &DataType) -> bool {
    match t {
        DataType::Float64 | DataType::Other(_) => true,
        DataType::Array(inner) | DataType::Range(inner) => may_hold_float(inner),
        DataType::Struct(fields) => fields.iter().any(|f| may_hold_float(&f.data_type)),
        DataType::Int64
        | DataType::Numeric(_)
        | DataType::BigNumeric(_)
        | DataType::Bool
        | DataType::String(_)
        | DataType::Bytes(_)
        | DataType::Date
        | DataType::Datetime
        | DataType::Time
        | DataType::Timestamp
        | DataType::Interval
        | DataType::Json
        | DataType::Geography => false,
    }
}

/// Whether no row choice or value of `query` depends on how ties are broken: judged from the
/// declared types alone, or (`facts`) also from declared keys, NOT NULL columns and functional
/// dependencies, which are then premises.
fn deterministic(query: &Query, schema: Option<&ProverSchema>, facts: bool) -> bool {
    let facts = match schema {
        Some(s) if facts => s.tie_facts(),
        Some(s) => crate::tie_determinism::TieFacts {
            types: s
                .tables
                .iter()
                .map(|(k, t)| (k.clone(), t.types.clone().into_iter().collect()))
                .collect(),
            ..Default::default()
        },
        None => Default::default(),
    };
    let report = crate::tie_determinism::check_query_ties_with(query, &facts);
    report.deterministic()
}

#[cfg(test)]
mod schema_replay {
    use super::*;
    use crate::{ForeignKey, ScopedUniqueKey, TableSchema};

    // Mirror the synthetic bound catalogs in SchemaCertificate.lean. Read the
    // actual private map so missing and extra entries are observable as well.
    #[test]
    #[ignore = "consumed by experiments/check_lean.py"]
    fn registry_rows() {
        let mut t = TableSchema::new(["k", "amount", "x", "y"])
            .with_not_nan(["x"])
            .with_unique_key(["k", "amount"])
            .with_scoped_unique_key(
                ScopedUniqueKey::new(["k"], ["x > 0", "y IS NULL"])
                    .unwrap()
                    .sql_matching(),
            );
        for (name, ty) in [
            ("k", " INTEGER "),
            ("amount", "BigDecimal(20, 2)"),
            ("x", "double"),
            ("y", "opaque"),
        ] {
            t.types.insert(name.into(), ty.into());
        }
        t.foreign_keys.push(ForeignKey {
            columns: vec!["k".into()],
            parent: "`parent`".into(),
            parent_columns: vec!["id".into()],
        });
        let unique = ProverSchema::new()
            .with_table("t", t)
            .with_table("dataset.parent", TableSchema::default());
        let ambiguous = unique
            .clone()
            .with_table("other.parent", TableSchema::default());
        let exact = ambiguous
            .clone()
            .with_table("parent", TableSchema::default());
        let collision = ProverSchema::new()
            .with_table("_ref_", TableSchema::default().with_not_null(["b.c"]))
            .with_table("_ref_.b", TableSchema::default().with_not_null(["c"]));
        for (i, schema) in [
            None,
            Some(ProverSchema::new()),
            Some(unique),
            Some(ambiguous),
            Some(exact),
            Some(collision),
        ]
        .iter()
        .enumerate()
        {
            let mut rows: Vec<_> = Registry::new(schema.as_ref()).texts.into_iter().collect();
            rows.sort_by(|a, b| a.0.cmp(&b.0));
            for (label, kind) in rows {
                println!("SCHEMA_ROW {i} {kind:?} {label:?}");
            }
        }
    }
}

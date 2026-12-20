//! Fact admission: which given facts may a proof rest on, and on what conditions.
//!
//! [`admit`] takes a [`FactGraph`] (logic), an [`EvidenceTable`] (origin, enforcement,
//! verification, freshness) and a [`SelectionPolicy`], and produces an [`AdmissionReport`]:
//! a [`Decision`] for **every** fact in the graph with the reasons it was admitted, excluded or
//! withheld.
//!
//! # Policies
//!
//! | Policy | A given fact is admitted when | Outstanding assumption |
//! | --- | --- | --- |
//! | [`PolicyKind::Analysis`] (default) | as strict, or a matching, non-vacuous pass qualifies except for its age | the stale claim |
//! | [`PolicyKind::Strict`] | the warehouse enforces it, or a passing check of exactly this fact is fresh and non-vacuous | none |
//! | [`PolicyKind::Contractual`] | as strict, or it is declared/asserted by a live (not disabled, expired or hypothetical) source | the unverified claim |
//! | [`PolicyKind::ActiveAssertions`] | as strict, or it is stated by a live (not disabled, expired or hypothetical) pipeline assertion ([`Origin::Asserted`]); a declaration alone does not qualify | the unverified claim |
//! | [`PolicyKind::Snapshot`] | a passing check of exactly this fact ran on the context snapshot (enforcement alone does not speak for a past snapshot) | none, but valid for that snapshot only |
//! | [`PolicyKind::Exploratory`] | any claim not disabled or refuted, including hypotheses, expired and unobserved claims | every one of them |
//!
//! Under every policy a **failed check** of the fact excludes it, a **disabled** source is
//! ignored, and a check that covered a **different fact or scope**, ran on a **different
//! snapshot**, is **stale**, is **inconclusive** or lacks a known **nonempty population** never
//! counts as verification. None of these can authorize a proof silently: each is reported in
//! [`Decision::reasons`] and, where a policy still admits the fact, as an [`Assumption`].
//!
//! A pinned snapshot requires a matching pass for unconditional given support under
//! every policy. Only snapshot policy ignores failures on a known different snapshot.
//! Applicable failures also exclude facts that individually imply the failed fact
//! over the failed population. Conflict checks ignore identifier backticks and
//! ASCII column case, but preserve relation case and do not change fact IDs.
//! For conjunctions, TRUE implies non-FALSE. The reverse holds
//! only for terms known to be two-valued. This failure analysis does not extend
//! positive derivation beyond strong predicates and NOT NULL. When qualifying
//! givens jointly imply a failure, admission withholds every contributing given
//! before recomputing support, even for separately exported conclusions.
//!
//! # Derivation
//!
//! A derived fact is admitted when a checked derivation has only admitted premises. It inherits
//! **every** outstanding assumption of that derivation's premises. A fact with several admitted
//! derivations carries one [`Conditions`] per minimal alternative: it holds if **any** of them
//! holds, and it is unconditional when one alternative has no assumption.
//!
//! # Conflicts
//!
//! Ordinary admission checks all initially supported facts with [`crate::check_consistency`].
//! Plan replay checks independent sources and exports before propagating their decisions.
//! Contradictory facts and claims exceeding the same-scope consistency budget receive
//! [`Status::Withheld`], as do facts that depend only on them. A fact with a surviving alternative
//! derivation stays admitted. Facts that hold only on an empty population are admitted with a
//! [`AssumptionKind::VacuousPopulation`] assumption, which flows to what depends on them.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};

use serde::{Deserialize, Serialize};

use crate::consistency::{check_for_admission, ConsistencyReport};
use crate::evidence::{
    Enforcement, Evidence, EvidenceTable, ObservationResult, Origin, Population, SnapshotId,
    Timestamp,
};
use crate::fact::{ColumnAgreementFact, DisjointKeysFact, Fact, Matching, Scope, UnknownHandling};
use crate::graph::{Derivation, FactGraph, GraphError};
use crate::ident::{Column, DerivationId, FactId};
use crate::predicate::{col, CmpOp, Predicate, Term};
use crate::propagation::PropagationPlan;

/// Most alternative condition sets kept per fact. Dropping alternatives is sound (each kept one
/// is a valid way to hold) and never drops an unconditional alternative.
pub const MAX_ALTERNATIVES: usize = 16;

/// Policies for selecting evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyKind {
    /// As strict, but allow an otherwise applicable stale pass as an assumption.
    Analysis,
    /// Only enforced or freshly verified facts.
    Strict,
    /// Also live declarations and assertions, as outstanding assumptions.
    Contractual,
    /// Also live pipeline assertions ([`Origin::Asserted`]) assumed to pass, as outstanding
    /// [`AssumptionKind::Unverified`] assumptions. A declaration alone is not admitted, a
    /// disabled assertion is ignored and a failed check excludes the fact, as under every
    /// policy. Nothing admitted this way is ever verified.
    ActiveAssertions,
    /// Only facts verified on the context snapshot.
    Snapshot,
    /// Anything not disabled or refuted, never authorizing.
    Exploratory,
}

impl PolicyKind {
    /// The policy's name in snake case, as reports print it.
    pub fn as_str(self) -> &'static str {
        self.name()
    }

    fn name(self) -> &'static str {
        match self {
            PolicyKind::Analysis => "analysis",
            PolicyKind::Strict => "strict",
            PolicyKind::Contractual => "contractual",
            PolicyKind::ActiveAssertions => "active_assertions",
            PolicyKind::Snapshot => "snapshot",
            PolicyKind::Exploratory => "exploratory",
        }
    }
}

/// A policy and its freshness limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectionPolicy {
    /// Which policy.
    pub kind: PolicyKind,
    /// A passing observation older than this many seconds is stale. `None`: no age limit.
    /// Ignored by [`PolicyKind::Snapshot`], whose observations are tied to an immutable
    /// snapshot instead of a clock. When set, a clock is required in the context.
    pub max_observation_age_seconds: Option<i64>,
}

impl Default for SelectionPolicy {
    fn default() -> Self {
        Self::analysis()
    }
}

impl SelectionPolicy {
    /// Default analysis uses a one-day freshness window. Older passes can
    /// support conditional analysis only. Supply a clock in [`AdmissionContext`].
    /// For a hard limit use [`Self::strict`] with [`Self::with_max_observation_age`].
    pub fn analysis() -> Self {
        Self::of(PolicyKind::Analysis).with_max_observation_age(86_400)
    }
    /// [`PolicyKind::Strict`] with no age limit.
    pub fn strict() -> Self {
        Self::of(PolicyKind::Strict)
    }
    /// [`PolicyKind::Contractual`] with no age limit.
    pub fn contractual() -> Self {
        Self::of(PolicyKind::Contractual)
    }
    /// [`PolicyKind::ActiveAssertions`] with no age limit.
    pub fn active_assertions() -> Self {
        Self::of(PolicyKind::ActiveAssertions)
    }
    /// [`PolicyKind::Snapshot`].
    pub fn snapshot() -> Self {
        Self::of(PolicyKind::Snapshot)
    }
    /// [`PolicyKind::Exploratory`].
    pub fn exploratory() -> Self {
        Self::of(PolicyKind::Exploratory)
    }
    fn of(kind: PolicyKind) -> Self {
        Self {
            kind,
            max_observation_age_seconds: None,
        }
    }
    /// Sets the staleness limit.
    #[must_use]
    pub fn with_max_observation_age(mut self, seconds: i64) -> Self {
        self.max_observation_age_seconds = Some(seconds);
        self
    }
}

/// What the caller knows about the moment of the proof.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AdmissionContext {
    /// The current time, for expiry and staleness. Never read from a clock by this crate.
    pub now: Option<Timestamp>,
    /// The snapshot the proof is about.
    pub snapshot: Option<SnapshotId>,
    /// Scopes known to contain at least one row (see
    /// [`check_consistency`](crate::check_consistency)).
    pub nonempty: BTreeSet<Scope>,
}

impl AdmissionContext {
    /// An empty context: no clock, no snapshot, no population knowledge.
    pub fn new() -> Self {
        Self::default()
    }
    /// Sets the current time.
    #[must_use]
    pub fn at(mut self, now: Timestamp) -> Self {
        self.now = Some(now);
        self
    }
    /// Pins the proof to this snapshot. Current enforcement no longer verifies
    /// a claim, regardless of policy. Age and failure rules still follow the policy.
    #[must_use]
    pub fn on_snapshot(mut self, snapshot: impl Into<SnapshotId>) -> Self {
        self.snapshot = Some(snapshot.into());
        self
    }
    /// Declares that `scope` contains at least one row.
    #[must_use]
    pub fn with_nonempty(mut self, scope: Scope) -> Self {
        self.nonempty.insert(scope);
        self
    }
}

/// How a given fact earned admission, best first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Basis {
    /// The warehouse enforces it.
    Enforced,
    /// A passing check of exactly this fact, applicable and fresh.
    Verified,
    /// Only a claim: declared, asserted or suggested.
    Contract,
}

/// What an outstanding assumption rests on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssumptionKind {
    /// No enforcement and no applicable passing check.
    Unverified,
    /// Only stale passing checks exist.
    StaleObservation,
    /// A check exists but covered a different fact or scope.
    ObservationMismatch,
    /// A check exists but ran on a different snapshot than the context's.
    OtherSnapshot,
    /// A check passed over an empty population.
    VacuousObservation,
    /// Freshness could not be judged (no clock, or an observation from the future).
    FreshnessUnknown,
    /// The source has expired.
    Expired,
    /// The only source is a suggestion.
    Hypothesis,
    /// No evidence is recorded at all.
    NoEvidence,
    /// The fact holds only if its scope contains no row.
    VacuousPopulation,
}

/// One thing a conclusion still rests on: a fact and why it is not fully established.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Assumption {
    /// The assumed fact.
    pub fact: FactId,
    /// Why it is an assumption, ascending.
    pub kinds: Vec<AssumptionKind>,
}

/// One alternative set of assumptions. Empty: unconditional.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Conditions {
    /// Ascending.
    pub assumptions: Vec<Assumption>,
}

impl Conditions {
    /// True when nothing is assumed.
    pub fn is_unconditional(&self) -> bool {
        self.assumptions.is_empty()
    }
}

/// The result for one fact.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// May be used, subject to [`Decision::conditions`].
    Admitted,
    /// Not supported: no qualifying evidence, or no derivation with admitted premises.
    Excluded,
    /// Would be admitted, but rests on facts that contradict each other.
    Withheld,
}

/// Machine-readable reason codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasonCode {
    /// Admitted: the warehouse enforces it.
    AdmittedEnforced,
    /// Admitted: a matching, fresh, non-vacuous passing check.
    AdmittedVerified,
    /// Admitted on a claim; assumptions are outstanding.
    AdmittedContract,
    /// Admitted by a derivation whose premises are all admitted.
    Derived,
    /// No evidence is recorded.
    NoEvidence,
    /// The evidence source is switched off.
    Disabled,
    /// The source is only a suggestion.
    Hypothesis,
    /// The source has expired.
    Expired,
    /// Freshness cannot be judged (no clock supplied, or an observation from the future).
    FreshnessUnknown,
    /// A check of this fact or a fact it implies found a violation.
    FailedCheck,
    /// A check covered a different fact or scope.
    MismatchedCheck,
    /// A check did not complete.
    InconclusiveCheck,
    /// A passing check is older than the policy allows.
    StaleObservation,
    /// A check ran on a different snapshot (informational when its failure is ignored).
    OtherSnapshot,
    /// The policy needs a snapshot and the context has none.
    SnapshotRequired,
    /// Evidence needed to check for conflicts has no corresponding fact.
    UnresolvedEvidence,
    /// Same-scope consistency exceeded the expansion limit.
    ConsistencyLimit,
    /// A check passed over an empty population.
    VacuousObservation,
    /// The policy requires enforcement or a passing check and there is neither.
    NotVerified,
    /// Enforcement was ignored by this policy.
    EnforcementIgnored,
    /// The premise facts do not establish the conclusion under the supported rules.
    UncheckedDerivation,
    /// No checked derivation has all premises admitted.
    NoSupportedDerivation,
    /// Directly contradicts other facts or contributes to a jointly failed check.
    Conflicting,
    /// Rests only on facts withheld for contradiction.
    Withheld,
    /// Holds only if its scope contains no row.
    Vacuous,
}

impl ReasonCode {
    /// A stable snake-case name.
    pub fn as_str(self) -> &'static str {
        match self {
            ReasonCode::AdmittedEnforced => "admitted_enforced",
            ReasonCode::AdmittedVerified => "admitted_verified",
            ReasonCode::AdmittedContract => "admitted_contract",
            ReasonCode::Derived => "derived",
            ReasonCode::NoEvidence => "no_evidence",
            ReasonCode::Disabled => "disabled",
            ReasonCode::Hypothesis => "hypothesis",
            ReasonCode::Expired => "expired",
            ReasonCode::FreshnessUnknown => "freshness_unknown",
            ReasonCode::FailedCheck => "failed_check",
            ReasonCode::MismatchedCheck => "mismatched_check",
            ReasonCode::InconclusiveCheck => "inconclusive_check",
            ReasonCode::StaleObservation => "stale_observation",
            ReasonCode::OtherSnapshot => "other_snapshot",
            ReasonCode::SnapshotRequired => "snapshot_required",
            ReasonCode::ConsistencyLimit => "consistency_limit",
            ReasonCode::UnresolvedEvidence => "unresolved_evidence",
            ReasonCode::VacuousObservation => "vacuous_observation",
            ReasonCode::NotVerified => "not_verified",
            ReasonCode::EnforcementIgnored => "enforcement_ignored",
            ReasonCode::UncheckedDerivation => "unchecked_derivation",
            ReasonCode::NoSupportedDerivation => "no_supported_derivation",
            ReasonCode::Conflicting => "conflicting",
            ReasonCode::Withheld => "withheld",
            ReasonCode::Vacuous => "vacuous",
        }
    }
}

/// One reason in a [`Decision`]. Text names structure and labels, never row values.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Reason {
    /// What kind of reason.
    pub code: ReasonCode,
    /// The evidence label it concerns, if any.
    pub evidence: Option<String>,
    /// Other facts involved (premises, conflicting facts, a mismatched check's target).
    pub facts: Vec<FactId>,
    /// Deterministic human-readable text.
    pub detail: String,
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.detail)?;
        if let Some(label) = &self.evidence {
            write!(f, " [evidence `{label}`]")?;
        }
        Ok(())
    }
}

/// The admission result for one fact.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    /// The fact.
    pub fact: FactId,
    /// Its human-readable description.
    pub description: String,
    /// Admitted, excluded or withheld.
    pub status: Status,
    /// When admitted: the minimal alternative assumption sets; the fact holds if any one holds.
    /// Empty when not admitted.
    pub conditions: Vec<Conditions>,
    /// True if alternatives beyond [`MAX_ALTERNATIVES`] were dropped.
    pub truncated: bool,
    /// Why, in a deterministic order.
    pub reasons: Vec<Reason>,
}

impl Decision {
    /// True when admitted with at least one alternative that assumes nothing.
    pub fn is_unconditional(&self) -> bool {
        self.status == Status::Admitted && self.conditions.iter().any(Conditions::is_unconditional)
    }
}

/// The result of [`admit`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionReport {
    /// The policy applied.
    pub policy: SelectionPolicy,
    /// The snapshot of the context.
    pub snapshot: Option<SnapshotId>,
    /// The time of the context.
    pub now: Option<Timestamp>,
    /// Contradictions and vacuities, including veto-only claims during plan replay.
    pub consistency: ConsistencyReport,
    /// Evidence keys with neither a given claim nor a considered veto.
    pub unused_evidence: Vec<FactId>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    replayed: BTreeSet<DerivationId>,
    decisions: BTreeMap<FactId, Decision>,
}

impl AdmissionReport {
    /// The decision for a fact.
    pub fn decision(&self, fact: &FactId) -> Option<&Decision> {
        self.decisions.get(fact)
    }

    /// Every decision, ascending by fact id.
    pub fn decisions(&self) -> impl Iterator<Item = &Decision> {
        self.decisions.values()
    }

    /// The facts with status [`Status::Admitted`].
    pub fn admitted(&self) -> BTreeSet<FactId> {
        self.with_status(Status::Admitted)
    }

    /// The facts with status [`Status::Excluded`].
    pub fn excluded(&self) -> BTreeSet<FactId> {
        self.with_status(Status::Excluded)
    }

    /// The facts with status [`Status::Withheld`].
    pub fn withheld(&self) -> BTreeSet<FactId> {
        self.with_status(Status::Withheld)
    }

    fn with_status(&self, status: Status) -> BTreeSet<FactId> {
        self.decisions
            .values()
            .filter(|d| d.status == status)
            .map(|d| d.fact.clone())
            .collect()
    }

    /// May a proof present this fact as established, with nothing left to assume? True only for
    /// an admitted fact with an assumption-free alternative under a non-exploratory policy.
    /// Everything else is a suggestion or a conditional result and must say so.
    pub fn authorizes(&self, fact: &FactId) -> bool {
        self.policy.kind != PolicyKind::Exploratory
            && self.decision(fact).is_some_and(Decision::is_unconditional)
    }

    /// The assumptions an admitted fact may rest on, as alternatives (`None` if not admitted).
    pub fn conditions(&self, fact: &FactId) -> Option<&[Conditions]> {
        self.decision(fact)
            .filter(|d| d.status == Status::Admitted)
            .map(|d| d.conditions.as_slice())
    }

    /// Explains the proof closure of `target` with each fact's decision and reasons, premises
    /// first.
    ///
    /// # Errors
    /// [`GraphError::UnknownFact`] if `target` is not in the graph the report was built from.
    pub fn explain(
        &self,
        graph: &FactGraph,
        target: &FactId,
    ) -> Result<AdmissionExplanation, GraphError> {
        let base = graph.explain(target)?;
        let steps = base
            .steps
            .iter()
            .map(|s| {
                let d = &self.decisions[&s.fact];
                AdmissionStep {
                    number: s.number,
                    fact: s.fact.clone(),
                    description: s.description.clone(),
                    status: d.status,
                    conditions: d.conditions.clone(),
                    reasons: d.reasons.clone(),
                    derivations: s
                        .derivations
                        .iter()
                        .map(|dv| AdmissionDerivation {
                            rule: dv.rule.clone(),
                            premises: dv.premises.clone(),
                            admitted: d.status == Status::Admitted
                                && (self.replayed.contains(&dv.id)
                                    || establishes(graph, &s.fact, &dv.premises))
                                && dv.premises.iter().all(|p| {
                                    self.decisions
                                        .get(p)
                                        .is_some_and(|x| x.status == Status::Admitted)
                                }),
                        })
                        .collect(),
                }
            })
            .collect();
        Ok(AdmissionExplanation {
            target: target.clone(),
            policy: self.policy,
            steps,
        })
    }
}

/// One fact in an [`AdmissionExplanation`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionStep {
    /// 1-based position; premises come first.
    pub number: usize,
    /// The fact.
    pub fact: FactId,
    /// Its description.
    pub description: String,
    /// Its status.
    pub status: Status,
    /// Its alternative assumption sets (empty unless admitted).
    pub conditions: Vec<Conditions>,
    /// Why.
    pub reasons: Vec<Reason>,
    /// Every recorded derivation with whether it supports the admitted conclusion.
    pub derivations: Vec<AdmissionDerivation>,
}

/// One derivation in an [`AdmissionStep`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionDerivation {
    /// The rule.
    pub rule: String,
    /// Exact premises.
    pub premises: Vec<FactId>,
    /// The inference was checked and the conclusion and all premises were admitted.
    pub admitted: bool,
}

/// A deterministic account of why each fact under a target was admitted or not.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionExplanation {
    /// The explained fact; the last step.
    pub target: FactId,
    /// The policy applied.
    pub policy: SelectionPolicy,
    /// Steps, premises first.
    pub steps: Vec<AdmissionStep>,
}

impl AdmissionExplanation {
    /// Plain text, identical for identical inputs.
    pub fn render(&self) -> String {
        let number: BTreeMap<&FactId, usize> =
            self.steps.iter().map(|s| (&s.fact, s.number)).collect();
        let mut out = String::new();
        let _ = writeln!(out, "policy: {}", self.policy.kind.name());
        for s in &self.steps {
            let status = match s.status {
                Status::Admitted if s.conditions.iter().any(Conditions::is_unconditional) => {
                    "admitted"
                }
                Status::Admitted => "admitted, conditional",
                Status::Excluded => "EXCLUDED",
                Status::Withheld => "WITHHELD",
            };
            let _ = writeln!(out, "[{}] {} ({status})", s.number, s.description);
            for r in &s.reasons {
                let _ = writeln!(out, "      - {r}");
            }
            if s.status == Status::Admitted {
                for (i, c) in s.conditions.iter().enumerate() {
                    if c.is_unconditional() {
                        continue;
                    }
                    let items: Vec<String> = c
                        .assumptions
                        .iter()
                        .map(|a| {
                            let kinds: Vec<String> =
                                a.kinds.iter().map(|k| format!("{k:?}")).collect();
                            let at = number
                                .get(&a.fact)
                                .map_or_else(|| a.fact.to_string(), |n| format!("[{n}]"));
                            format!("{at} ({})", kinds.join(", "))
                        })
                        .collect();
                    let _ = writeln!(
                        out,
                        "      assumes (alternative {}): {}",
                        i + 1,
                        items.join(", ")
                    );
                }
            }
            for d in &s.derivations {
                let premises: Vec<String> = d
                    .premises
                    .iter()
                    .map(|p| {
                        number
                            .get(p)
                            .map_or_else(|| p.to_string(), |n| format!("[{n}]"))
                    })
                    .collect();
                let note = if d.admitted {
                    ""
                } else {
                    " (derivation not admitted)"
                };
                let _ = writeln!(
                    out,
                    "      via `{}` from {}{note}",
                    d.rule,
                    if premises.is_empty() {
                        "nothing".to_owned()
                    } else {
                        premises.join(", ")
                    }
                );
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------------------------
// Evaluating the evidence of one given fact.
// ---------------------------------------------------------------------------------------------

struct Qualified {
    basis: Basis,
    kinds: BTreeSet<AssumptionKind>,
    reason: Reason,
    nonempty: bool,
}

#[derive(Default)]
struct RecordEval {
    hard: Vec<Reason>,
    qualified: Option<Qualified>,
    rejections: Vec<Reason>,
    notes: Vec<Reason>,
}

#[derive(Default)]
struct FactEval {
    hard_failed: bool,
    qualified: Option<Qualified>,
    reasons: Vec<Reason>,
}

fn reason(code: ReasonCode, label: Option<&str>, facts: Vec<FactId>, detail: &str) -> Reason {
    Reason {
        code,
        evidence: label.map(str::to_owned),
        facts,
        detail: detail.to_owned(),
    }
}

fn evaluate_record(
    id: &FactId,
    r: &Evidence,
    given: bool,
    policy: SelectionPolicy,
    ctx: &AdmissionContext,
) -> RecordEval {
    let label = Some(r.label.as_str());
    let snapshot_policy = policy.kind == PolicyKind::Snapshot;
    let mut ev = RecordEval::default();
    if r.disabled {
        if !given {
            return ev;
        }
        ev.rejections.push(reason(
            ReasonCode::Disabled,
            label,
            vec![],
            "the evidence source is switched off",
        ));
        return ev;
    }

    let mut why_not: Vec<Reason> = Vec::new();
    let mut problems: BTreeSet<AssumptionKind> = BTreeSet::new();
    let mut verified = false;
    for o in &r.observations {
        // Derived-only nodes have no source claim to qualify. Only an
        // exact refutation can affect admission through this record.
        if !given && (o.result != ObservationResult::Failed || &o.checked != id) {
            continue;
        }
        if &o.checked != id {
            problems.insert(AssumptionKind::ObservationMismatch);
            why_not.push(reason(
                ReasonCode::MismatchedCheck,
                label,
                vec![o.checked.clone()],
                "a check ran, but of a different fact or scope; it does not cover this fact",
            ));
            continue;
        }
        match o.result {
            ObservationResult::Failed => {
                let elsewhere = snapshot_policy
                    && matches!((&ctx.snapshot, &o.snapshot), (Some(a), Some(b)) if a != b);
                if elsewhere {
                    ev.notes.push(reason(
                        ReasonCode::OtherSnapshot,
                        label,
                        vec![],
                        "a failed check ran on a different snapshot and is ignored",
                    ));
                } else {
                    ev.hard.push(reason(
                        ReasonCode::FailedCheck,
                        label,
                        vec![],
                        "a check of this fact found a violation",
                    ));
                }
            }
            ObservationResult::Inconclusive => why_not.push(reason(
                ReasonCode::InconclusiveCheck,
                label,
                vec![],
                "a check did not complete and proves nothing",
            )),
            ObservationResult::Passed => {
                if ctx.now.is_some_and(|now| o.observed_at > now) {
                    problems.insert(AssumptionKind::FreshnessUnknown);
                    why_not.push(reason(
                        ReasonCode::FreshnessUnknown,
                        label,
                        vec![],
                        "a passing check is dated after the context time",
                    ));
                    continue;
                }
                if o.population == Population::Unknown {
                    why_not.push(reason(
                        ReasonCode::InconclusiveCheck,
                        label,
                        vec![],
                        "the passing check did not establish a nonempty population",
                    ));
                    continue;
                }
                if o.population == Population::Empty {
                    problems.insert(AssumptionKind::VacuousObservation);
                    why_not.push(reason(
                        ReasonCode::VacuousObservation,
                        label,
                        vec![],
                        "a check passed over no rows, which verifies nothing about future data",
                    ));
                    continue;
                }
                if snapshot_policy && ctx.snapshot.is_none() {
                    why_not.push(reason(
                        ReasonCode::SnapshotRequired,
                        label,
                        vec![],
                        "the snapshot policy needs a snapshot in the context",
                    ));
                    continue;
                }
                if let Some(want) = &ctx.snapshot {
                    if o.snapshot.as_ref() != Some(want) {
                        problems.insert(AssumptionKind::OtherSnapshot);
                        why_not.push(reason(
                            ReasonCode::OtherSnapshot,
                            label,
                            vec![],
                            "a passing check ran on a different or unrecorded snapshot",
                        ));
                        continue;
                    }
                }
                if !snapshot_policy {
                    if let Some(max) = policy.max_observation_age_seconds {
                        match ctx.now {
                            None => {
                                problems.insert(AssumptionKind::FreshnessUnknown);
                                why_not.push(reason(
                                    ReasonCode::FreshnessUnknown,
                                    label,
                                    vec![],
                                    "an age limit applies but the context has no clock",
                                ));
                                continue;
                            }
                            Some(now)
                                if i128::from(now.0) - i128::from(o.observed_at.0)
                                    > i128::from(max) =>
                            {
                                problems.insert(AssumptionKind::StaleObservation);
                                why_not.push(reason(
                                    ReasonCode::StaleObservation,
                                    label,
                                    vec![],
                                    "the passing check is older than the policy allows",
                                ));
                                continue;
                            }
                            Some(_) => {}
                        }
                    }
                }
                verified = true;
            }
        }
    }

    if !given {
        return ev;
    }

    // Trust in the source itself.
    let mut untrusted: Vec<Reason> = Vec::new();
    let mut untrusted_kinds: BTreeSet<AssumptionKind> = BTreeSet::new();
    match (r.expires_at, ctx.now) {
        (Some(at), Some(now)) if now >= at => {
            untrusted_kinds.insert(AssumptionKind::Expired);
            untrusted.push(reason(
                ReasonCode::Expired,
                label,
                vec![],
                "the evidence source has expired",
            ));
        }
        (Some(_), None) => {
            untrusted_kinds.insert(AssumptionKind::FreshnessUnknown);
            untrusted.push(reason(
                ReasonCode::FreshnessUnknown,
                label,
                vec![],
                "the source has an expiry but the context has no clock",
            ));
        }
        _ => {}
    }
    if r.origin == Origin::Hypothesis {
        untrusted_kinds.insert(AssumptionKind::Hypothesis);
        untrusted.push(reason(
            ReasonCode::Hypothesis,
            label,
            vec![],
            "the source is a suggestion, not a claim anyone stands behind",
        ));
    }
    if policy.kind != PolicyKind::Exploratory && !untrusted.is_empty() {
        ev.rejections = untrusted;
        ev.notes.extend(why_not);
        return ev;
    }

    let trusted = untrusted.is_empty();
    let needs_snapshot = snapshot_policy || ctx.snapshot.is_some();
    let enforcement_counts = !needs_snapshot && r.enforcement == Enforcement::Enforced;
    if needs_snapshot && r.enforcement == Enforcement::Enforced {
        ev.notes.push(reason(
            ReasonCode::EnforcementIgnored,
            label,
            vec![],
            "enforcement now does not show the property held on a past snapshot",
        ));
    }
    let (basis, kinds, admitted_reason) = if trusted && enforcement_counts {
        (
            Basis::Enforced,
            BTreeSet::new(),
            reason(
                ReasonCode::AdmittedEnforced,
                label,
                vec![],
                "the warehouse enforces it",
            ),
        )
    } else if trusted && verified {
        (
            Basis::Verified,
            BTreeSet::new(),
            reason(
                ReasonCode::AdmittedVerified,
                label,
                vec![],
                "a passing check of exactly this fact is applicable and fresh",
            ),
        )
    } else if policy.kind == PolicyKind::Analysis
        && problems.contains(&AssumptionKind::StaleObservation)
    {
        // Only a matching, nonempty pass reaches the age check. Do not
        // promote the stale pass to verification or infer nonemptiness now.
        (
            Basis::Contract,
            BTreeSet::from([AssumptionKind::Unverified, AssumptionKind::StaleObservation]),
            reason(
                ReasonCode::AdmittedContract,
                label,
                vec![],
                "the passing check is stale, so analysis assumes the fact still holds",
            ),
        )
    } else if matches!(
        policy.kind,
        PolicyKind::Contractual | PolicyKind::Exploratory
    ) || (policy.kind == PolicyKind::ActiveAssertions
        && trusted
        && r.origin == Origin::Asserted)
    {
        // Under active assertions the source is a live pipeline assertion assumed to pass: a
        // claim, never a verification.
        let mut kinds = BTreeSet::from([AssumptionKind::Unverified]);
        kinds.extend(untrusted_kinds);
        kinds.extend(problems);
        let detail = if policy.kind == PolicyKind::ActiveAssertions {
            "admitted on an enabled assertion assumed to pass, without applicable verification"
        } else if trusted {
            "admitted on a live claim without applicable verification"
        } else {
            "admitted for exploration only; the source is not trusted"
        };
        (
            Basis::Contract,
            kinds,
            reason(ReasonCode::AdmittedContract, label, vec![], detail),
        )
    } else {
        ev.rejections.extend(why_not);
        ev.rejections.push(reason(
            ReasonCode::NotVerified,
            label,
            vec![],
            if needs_snapshot {
                "no passing check of this fact on the context snapshot"
            } else {
                "neither enforced nor covered by a fresh passing check of this fact"
            },
        ));
        return ev;
    };
    ev.notes.extend(why_not);
    ev.qualified = Some(Qualified {
        basis,
        kinds,
        reason: admitted_reason,
        nonempty: basis == Basis::Verified,
    });
    ev
}

fn evaluate_fact(
    id: &FactId,
    records: &[Evidence],
    given: bool,
    policy: SelectionPolicy,
    ctx: &AdmissionContext,
) -> FactEval {
    if records.is_empty() {
        if !given {
            return FactEval::default();
        }
        return if policy.kind == PolicyKind::Exploratory {
            FactEval {
                hard_failed: false,
                qualified: Some(Qualified {
                    basis: Basis::Contract,
                    kinds: BTreeSet::from([AssumptionKind::NoEvidence, AssumptionKind::Unverified]),
                    reason: reason(
                        ReasonCode::AdmittedContract,
                        None,
                        vec![],
                        "admitted for exploration only; no evidence is recorded",
                    ),
                    nonempty: false,
                }),
                reasons: Vec::new(),
            }
        } else {
            FactEval {
                hard_failed: false,
                qualified: None,
                reasons: vec![reason(
                    ReasonCode::NoEvidence,
                    None,
                    vec![],
                    "no evidence is recorded for this assumption",
                )],
            }
        };
    }
    let evals: Vec<RecordEval> = records
        .iter()
        .map(|r| evaluate_record(id, r, given, policy, ctx))
        .collect();
    let hard_failed = evals.iter().any(|e| !e.hard.is_empty());
    let mut reasons = Vec::new();
    let mut best: Option<usize> = None;
    if !hard_failed {
        for (i, e) in evals.iter().enumerate() {
            if let Some(q) = &e.qualified {
                let better = best.is_none_or(|b| {
                    let bq = evals[b].qualified.as_ref().expect("best is qualified");
                    (q.basis, q.kinds.len()) < (bq.basis, bq.kinds.len())
                });
                if better {
                    best = Some(i);
                }
            }
        }
    }
    if let Some(b) = best {
        reasons.push(
            evals[b]
                .qualified
                .as_ref()
                .expect("best is qualified")
                .reason
                .clone(),
        );
    }
    for e in &evals {
        reasons.extend(e.hard.iter().cloned());
    }
    for e in &evals {
        reasons.extend(e.rejections.iter().cloned());
        reasons.extend(e.notes.iter().cloned());
    }
    let qualified = best.and_then(|b| {
        let mut evals = evals;
        evals[b].qualified.take()
    });
    FactEval {
        qualified,
        reasons,
        hard_failed,
    }
}

// ---------------------------------------------------------------------------------------------
// Propagation of conditions through derivations.
// ---------------------------------------------------------------------------------------------

type AssumptionSet = BTreeSet<Assumption>;

fn minimize(mut alts: Vec<AssumptionSet>) -> (Vec<AssumptionSet>, bool) {
    alts.sort_by(|a, b| (a.len(), a).cmp(&(b.len(), b)));
    alts.dedup();
    let mut kept: Vec<AssumptionSet> = Vec::new();
    for a in alts {
        if !kept.iter().any(|k| k.is_subset(&a)) {
            kept.push(a);
        }
    }
    let truncated = kept.len() > MAX_ALTERNATIVES;
    kept.truncate(MAX_ALTERNATIVES);
    (kept, truncated)
}

struct Propagated {
    alternatives: BTreeMap<FactId, Vec<AssumptionSet>>,
    truncated: BTreeSet<FactId>,
}

impl Propagated {
    fn supports(&self, edge: &Derivation) -> bool {
        edge.premises
            .iter()
            .all(|p| self.alternatives.contains_key(p))
    }
}

// An edge is provenance, including after deserialization. Reconstruct a small
// proof from the normalized facts alone. No rule label can grant authority.
fn conjuncts(fact: &Fact) -> Option<(&Scope, BTreeSet<Predicate>)> {
    match fact {
        Fact::NotNull(f) => Some((
            &f.scope,
            BTreeSet::from([Predicate::is_not_null(col(f.column.clone()))]),
        )),
        Fact::RowPredicate(f) => {
            let terms = match &f.predicate {
                Predicate::And { operands } => operands.iter().cloned().collect(),
                p => BTreeSet::from([p.clone()]),
            };
            Some((&f.scope, terms))
        }
        _ => None,
    }
}

// SQL AND is TRUE iff every term is TRUE, and non-FALSE iff every
// term is non-FALSE. A counterexample violates at least one such set.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum AllowedTruths {
    True,
    TrueOrUnknown,
}

fn two_valued(p: &Predicate) -> bool {
    let non_null = |term: &Term| matches!(term, Term::Value { value } if !value.is_null());
    match p {
        Predicate::True | Predicate::False | Predicate::IsNull { .. } => true,
        Predicate::Compare { cmp, left, right } => {
            matches!(cmp, CmpOp::Distinct | CmpOp::NotDistinct)
                || (non_null(left) && non_null(right))
        }
        Predicate::In { term, values } => {
            values.is_empty() || (non_null(term) && values.iter().all(|v| !v.is_null()))
        }
        Predicate::Not { operand } => two_valued(operand),
        Predicate::And { operands } | Predicate::Or { operands } => operands.iter().all(two_valued),
    }
}

type Requirement = (Predicate, AllowedTruths);

fn conflict_column(column: &Column) -> Column {
    column.as_str().replace('`', "").to_ascii_lowercase().into()
}

fn conflict_predicate(mut predicate: Predicate) -> Predicate {
    fn fold_term(term: &mut Term) {
        match term {
            Term::Column { name } => *name = conflict_column(name),
            Term::Value { .. } => {}
            Term::Arith { left, right, .. } => {
                fold_term(left);
                fold_term(right);
            }
        }
    }
    fn fold(predicate: &mut Predicate) {
        match predicate {
            Predicate::True | Predicate::False => {}
            Predicate::Compare { left, right, .. } => {
                fold_term(left);
                fold_term(right);
            }
            Predicate::IsNull { term } | Predicate::In { term, .. } => fold_term(term),
            Predicate::Not { operand } => fold(operand),
            Predicate::And { operands } | Predicate::Or { operands } => {
                operands.iter_mut().for_each(fold);
            }
        }
    }
    fold(&mut predicate);
    predicate.normalized()
}

fn conflict_scope(scope: &Scope) -> Scope {
    Scope::filtered(
        scope.relation.as_str().replace('`', ""),
        conflict_predicate(scope.filter.clone()),
    )
}

fn covers(source: &Scope, target: &Scope) -> bool {
    fn terms(filter: &Predicate) -> &[Predicate] {
        match filter {
            Predicate::True => &[],
            Predicate::And { operands } => operands,
            other => std::slice::from_ref(other),
        }
    }
    source.relation == target.relation
        && terms(&source.filter)
            .iter()
            .all(|term| terms(&target.filter).contains(term))
}

fn key_implies(
    source: &[Column],
    matching: Matching,
    target: &[Column],
    required: Matching,
) -> bool {
    (matching == Matching::NullSafe || required == Matching::Sql || source.is_empty())
        && source.iter().all(|column| target.contains(column))
}

fn relational_claim(fact: &Fact) -> Option<Fact> {
    let mut claim = fact.clone();
    let columns = |items: &mut Vec<Column>| {
        for item in items {
            *item = conflict_column(item);
        }
    };
    match &mut claim {
        Fact::Unique(key) => {
            key.scope = conflict_scope(&key.scope);
            columns(&mut key.columns);
        }
        Fact::FunctionalDependency(fd) => {
            fd.scope = conflict_scope(&fd.scope);
            columns(&mut fd.determinant);
            columns(&mut fd.dependent);
        }
        Fact::Inclusion(inc) => {
            inc.child = conflict_scope(&inc.child);
            inc.parent = conflict_scope(&inc.parent);
            columns(&mut inc.child_columns);
            columns(&mut inc.parent_columns);
        }
        Fact::DisjointKeys(d) => {
            d.left = conflict_scope(&d.left);
            d.right = conflict_scope(&d.right);
            columns(&mut d.left_columns);
            columns(&mut d.right_columns);
        }
        Fact::ColumnAgreement(ca) => {
            ca.source = conflict_scope(&ca.source);
            ca.reference = conflict_scope(&ca.reference);
            columns(&mut ca.source_keys);
            columns(&mut ca.reference_keys);
            columns(&mut ca.source_columns);
            columns(&mut ca.reference_columns);
        }
        _ => return None,
    }
    Some(claim)
}

/// Disjointness of `source` implies disjointness of `target` when the target's sides are
/// narrower (in either orientation), each source column pair is a target pair (agreement on more
/// columns implies agreement on fewer), and null-safe disjointness backs a SQL goal.
fn disjoint_implies(source: &DisjointKeysFact, target: &DisjointKeysFact) -> bool {
    let pairs = |a: &[Column], b: &[Column]| -> Vec<(Column, Column)> {
        a.iter().cloned().zip(b.iter().cloned()).collect()
    };
    let goal = pairs(&target.left_columns, &target.right_columns);
    let forward = covers(&source.left, &target.left)
        && covers(&source.right, &target.right)
        && pairs(&source.left_columns, &source.right_columns)
            .iter()
            .all(|p| goal.contains(p));
    let backward = covers(&source.right, &target.left)
        && covers(&source.left, &target.right)
        && pairs(&source.right_columns, &source.left_columns)
            .iter()
            .all(|p| goal.contains(p));
    (source.matching == Matching::NullSafe || target.matching == Matching::Sql)
        && (forward || backward)
}

/// Column agreement of `source` implies `target` when `source` covers wider scopes on both sides,
/// uses a subset of `target`'s join key pairs (matching on more columns implies matching on
/// fewer), covers all of `target`'s value column pairs, and null-safe key matching backs a SQL
/// goal.
fn column_agreement_implies(source: &ColumnAgreementFact, target: &ColumnAgreementFact) -> bool {
    let pairs = |a: &[Column], b: &[Column]| -> Vec<(Column, Column)> {
        a.iter().cloned().zip(b.iter().cloned()).collect()
    };
    let source_keys = pairs(&source.source_keys, &source.reference_keys);
    let target_keys = pairs(&target.source_keys, &target.reference_keys);
    let source_cols = pairs(&source.source_columns, &source.reference_columns);
    let target_cols = pairs(&target.source_columns, &target.reference_columns);
    covers(&source.source, &target.source)
        && covers(&source.reference, &target.reference)
        && (source.key_matching == Matching::NullSafe || target.key_matching == Matching::Sql)
        && source_keys.iter().all(|p| target_keys.contains(p))
        && target_cols.iter().all(|p| source_cols.contains(p))
}

fn relational_implies(source: &Fact, target: &Fact) -> bool {
    match (source, target) {
        (Fact::Unique(key), Fact::Unique(goal)) => {
            covers(&key.scope, &goal.scope)
                && key_implies(&key.columns, key.matching, &goal.columns, goal.matching)
        }
        (Fact::Unique(key), Fact::FunctionalDependency(goal)) => {
            covers(&key.scope, &goal.scope)
                && key_implies(
                    &key.columns,
                    key.matching,
                    &goal.determinant,
                    goal.determinant_matching,
                )
        }
        (Fact::FunctionalDependency(fd), Fact::FunctionalDependency(goal)) => {
            covers(&fd.scope, &goal.scope)
                && key_implies(
                    &fd.determinant,
                    fd.determinant_matching,
                    &goal.determinant,
                    goal.determinant_matching,
                )
                && goal.dependent.iter().all(|column| {
                    goal.determinant.contains(column) || fd.dependent.contains(column)
                })
        }
        (Fact::Inclusion(inc), Fact::Inclusion(goal)) => {
            covers(&inc.child, &goal.child)
                && covers(&goal.parent, &inc.parent)
                && inc.multiplicity >= goal.multiplicity
                && (inc.matching == Matching::NullSafe
                    || (goal.matching == Matching::Sql
                        && inc
                            .child_columns
                            .iter()
                            .all(|column| goal.child_columns.contains(column))))
                && goal
                    .child_columns
                    .iter()
                    .zip(&goal.parent_columns)
                    .all(|pair| {
                        inc.child_columns
                            .iter()
                            .zip(&inc.parent_columns)
                            .any(|candidate| candidate == pair)
                    })
        }
        (Fact::DisjointKeys(source), Fact::DisjointKeys(goal)) => disjoint_implies(source, goal),
        (Fact::ColumnAgreement(source), Fact::ColumnAgreement(goal)) => {
            column_agreement_implies(source, goal)
        }
        _ => false,
    }
}

fn requirements(fact: &Fact) -> Option<(Scope, BTreeSet<Requirement>)> {
    let (scope, terms) = conjuncts(fact)?;
    let weak = matches!(fact, Fact::RowPredicate(f) if f.unknown == UnknownHandling::Permitted);
    Some((
        conflict_scope(scope),
        terms
            .into_iter()
            .map(conflict_predicate)
            .map(|p| {
                let allowed = if weak && !two_valued(&p) {
                    AllowedTruths::TrueOrUnknown
                } else {
                    AllowedTruths::True
                };
                (p, allowed)
            })
            .collect(),
    ))
}

// Index each guarantee under every truth set it satisfies. This expansion
// is for detecting conflicts only and cannot authorize a derivation.
fn guarantees(fact: &Fact) -> Option<(Scope, BTreeSet<Requirement>)> {
    let (scope, mut terms) = requirements(fact)?;
    let weaker: Vec<_> = terms
        .iter()
        .filter(|(_, allowed)| *allowed == AllowedTruths::True)
        .map(|(p, _)| (p.clone(), AllowedTruths::TrueOrUnknown))
        .collect();
    terms.extend(weaker);
    Some((scope, terms))
}

fn strong_conjuncts(fact: &Fact) -> Option<(&Scope, BTreeSet<Predicate>)> {
    if matches!(fact, Fact::RowPredicate(f) if f.unknown == UnknownHandling::Permitted) {
        return None;
    }
    conjuncts(fact)
}

fn establishes(graph: &FactGraph, goal: &FactId, premises: &[FactId]) -> bool {
    let Some((scope, required)) = graph.fact(goal).and_then(strong_conjuncts) else {
        return false;
    };
    let mut known = BTreeSet::new();
    for id in premises {
        let Some((source, terms)) = graph.fact(id).and_then(strong_conjuncts) else {
            return false;
        };
        if source != scope || terms.is_disjoint(&required) {
            return false;
        }
        known.extend(terms);
    }
    !premises.is_empty() && required.is_subset(&known)
}

// Include replayed guarantees at their destination alongside qualifying
// givens. Several independent exports may jointly imply a failed check.
fn joint_conflicts<'a>(
    sources_in_scope: impl Iterator<Item = (&'a FactId, &'a Fact)>,
    failures: &BTreeMap<FactId, (Scope, BTreeSet<Requirement>)>,
) -> BTreeMap<FactId, BTreeSet<FactId>> {
    let mut conflicts = BTreeMap::<FactId, BTreeSet<FactId>>::new();
    if failures.is_empty() {
        return conflicts;
    }
    let mut sources = BTreeMap::<Scope, BTreeMap<Requirement, Vec<&FactId>>>::new();
    for (id, fact) in sources_in_scope {
        if let Some((scope, terms)) = guarantees(fact) {
            let index = sources.entry(scope).or_default();
            for term in terms {
                index.entry(term).or_default().push(id);
            }
        }
    }
    for (failed, (scope, required)) in failures {
        let Some(index) = sources.get(scope) else {
            continue;
        };
        if required.iter().all(|term| index.contains_key(term)) {
            for term in required {
                for &id in &index[term] {
                    conflicts
                        .entry(id.clone())
                        .or_default()
                        .insert(failed.clone());
                }
            }
        }
    }
    conflicts
}

fn propagate(
    checked: &BTreeSet<DerivationId>,
    graph: &FactGraph,
    order: &[FactId],
    given: &BTreeMap<FactId, (Basis, BTreeSet<AssumptionKind>)>,
    removed: &BTreeSet<FactId>,
    extra: &BTreeMap<FactId, AssumptionKind>,
) -> Propagated {
    let mut alternatives: BTreeMap<FactId, Vec<AssumptionSet>> = BTreeMap::new();
    let mut truncated = BTreeSet::new();
    for id in order {
        if removed.contains(id) {
            continue;
        }
        let own = |mut kinds: BTreeSet<AssumptionKind>| -> AssumptionSet {
            if let Some(k) = extra.get(id) {
                kinds.insert(*k);
            }
            if kinds.is_empty() {
                AssumptionSet::new()
            } else {
                AssumptionSet::from([Assumption {
                    fact: id.clone(),
                    kinds: kinds.into_iter().collect(),
                }])
            }
        };
        let mut alts: Vec<AssumptionSet> = Vec::new();
        if let Some((_, kinds)) = given.get(id) {
            alts.push(own(kinds.clone()));
        }
        let mut cut = false;
        for d in graph.derivations(id) {
            if !checked.contains(&d.id) || !d.premises.iter().all(|p| alternatives.contains_key(p))
            {
                continue;
            }
            let mut acc: Vec<AssumptionSet> = vec![AssumptionSet::new()];
            for p in &d.premises {
                let mut next = Vec::new();
                for a in &acc {
                    for b in &alternatives[p] {
                        next.push(a.union(b).cloned().collect());
                    }
                }
                let (m, t) = minimize(next);
                cut |= t;
                acc = m;
            }
            let own_extra = own(BTreeSet::new());
            alts.extend(
                acc.into_iter()
                    .map(|a| a.union(&own_extra).cloned().collect()),
            );
        }
        if !alts.is_empty() {
            let (m, t) = minimize(alts);
            if cut || t {
                truncated.insert(id.clone());
            }
            alternatives.insert(id.clone(), m);
        }
    }
    Propagated {
        alternatives,
        truncated,
    }
}

fn ancestors(checked: &BTreeSet<DerivationId>, graph: &FactGraph, id: &FactId) -> BTreeSet<FactId> {
    let mut seen = BTreeSet::new();
    let mut stack = vec![id.clone()];
    while let Some(cur) = stack.pop() {
        for d in graph.derivations(&cur) {
            if !checked.contains(&d.id) {
                continue;
            }
            for p in &d.premises {
                if seen.insert(p.clone()) {
                    stack.push(p.clone());
                }
            }
        }
    }
    seen
}

/// Decides which facts of `graph` may be used, under `policy`, with what assumptions and why.
///
/// Pure and deterministic: same inputs, same report. It reads no clock, file or network.
pub fn admit(
    graph: &FactGraph,
    evidence: &EvidenceTable,
    policy: SelectionPolicy,
    ctx: &AdmissionContext,
) -> AdmissionReport {
    admit_replayed(graph, evidence, policy, ctx, BTreeSet::new(), None)
}

pub(crate) fn admit_replayed(
    graph: &FactGraph,
    evidence: &EvidenceTable,
    policy: SelectionPolicy,
    ctx: &AdmissionContext,
    replayed: BTreeSet<DerivationId>,
    plan: Option<&PropagationPlan>,
) -> AdmissionReport {
    let order = graph.topological_order();
    let mut checked = replayed.clone();
    for id in &order {
        for d in graph.derivations(id) {
            if establishes(graph, id, &d.premises) {
                checked.insert(d.id.clone());
            }
        }
    }

    // 1. Only givens seed evidence. A failure blocks every path
    // to its conclusion, including paths to derived-only facts.
    let mut evaluated = BTreeMap::new();
    let mut blocked = BTreeSet::new();
    for id in &order {
        let given = graph.is_given(id);
        let records = evidence.records(id);
        if !given && records.is_empty() {
            continue;
        }
        let result = evaluate_fact(id, records, given, policy, ctx);
        if result.hard_failed {
            blocked.insert(id.clone());
        }
        if given || !result.reasons.is_empty() {
            evaluated.insert(id.clone(), result);
        }
    }
    // A counterexample to F refutes any single claim that establishes F.
    // Exclude these first so they cannot implicate independent givens.
    let failures: BTreeMap<_, _> = blocked
        .iter()
        .filter_map(|id| Some((id.clone(), requirements(graph.fact(id)?)?)))
        .collect();
    let relational_failures: BTreeMap<_, _> = blocked
        .iter()
        .filter_map(|id| Some((id.clone(), relational_claim(graph.fact(id)?)?)))
        .collect();
    let implied_failures = |fact: &Fact| -> Vec<FactId> {
        if !failures.is_empty() {
            if let Some((scope, known)) = guarantees(fact) {
                return failures
                    .iter()
                    .filter(|(_, (target, required))| {
                        covers(&scope, target) && required.is_subset(&known)
                    })
                    .map(|(failed, _)| failed.clone())
                    .collect();
            }
        }
        if !relational_failures.is_empty() {
            if let Some(source) = relational_claim(fact) {
                return relational_failures
                    .iter()
                    .filter(|(_, target)| relational_implies(&source, target))
                    .map(|(failed, _)| failed.clone())
                    .collect();
            }
        }
        Vec::new()
    };
    if !failures.is_empty() || !relational_failures.is_empty() {
        for id in &order {
            if blocked.contains(id) {
                continue;
            }
            let Some(fact) = graph.fact(id) else {
                continue;
            };
            let implied = implied_failures(fact);
            if !implied.is_empty() {
                blocked.insert(id.clone());
                let result = evaluated.entry(id.clone()).or_default();
                if let Some(q) = result.qualified.take() {
                    result.reasons.retain(|r| r != &q.reason);
                }
                result.reasons.push(reason(
                    ReasonCode::FailedCheck,
                    None,
                    implied,
                    "this fact implies a fact whose check found a violation",
                ));
            }
        }
    }
    // Plan consistency and joint failures both need possible contributors,
    // even if the graph omitted their given flag. Evaluate eligibility as a
    // given, but keep these claims out of evaluated and thus out of given_ok.
    let check_contributors = plan.is_some() || !failures.is_empty();
    let mut unresolved = Vec::new();
    let mut potential = BTreeMap::new();
    let mut unused_evidence = Vec::new();
    for id in evidence.facts().filter(|id| !graph.is_given(id)) {
        let result = evaluate_fact(id, evidence.records(id), true, policy, ctx);
        let contributor = check_contributors && result.qualified.is_some();
        match graph.fact(id) {
            Some(fact) if contributor && !blocked.contains(id) => {
                potential.insert(id.clone(), fact.clone());
            }
            // A digest alone cannot identify the affected scope.
            None if result.hard_failed || contributor => unresolved.push(id.clone()),
            _ if !evaluated.contains_key(id) => unused_evidence.push(id.clone()),
            _ => {}
        }
    }
    let missing_snapshot = policy.kind == PolicyKind::Snapshot
        && ctx
            .snapshot
            .as_ref()
            .is_none_or(|s| s.as_str().trim().is_empty());
    if missing_snapshot || !unresolved.is_empty() {
        blocked.extend(order.iter().cloned());
    }
    let given_ok: BTreeMap<FactId, (Basis, BTreeSet<AssumptionKind>)> = evaluated
        .iter()
        .filter_map(|(id, g)| {
            g.qualified
                .as_ref()
                .map(|q| (id.clone(), (q.basis, q.kinds.clone())))
        })
        .collect();
    let mut nonempty = ctx.nonempty.clone();
    for (id, g) in &evaluated {
        if g.qualified.as_ref().is_some_and(|q| q.nonempty) {
            if let Some(fact) = graph.fact(id) {
                if let [only] = fact.scopes().as_slice() {
                    nonempty.insert((*only).clone());
                }
            }
        }
    }

    // 2. Everything that holds before looking for contradictions.
    let no_extra = BTreeMap::new();
    let first = propagate(&checked, graph, &order, &given_ok, &blocked, &no_extra);

    // 3. Reconstruct possible vetoes even when no check has failed.
    let mut removed = blocked;
    let mut partners: BTreeMap<FactId, Vec<(String, Vec<FactId>)>> = BTreeMap::new();
    let sources = order.iter().filter(|id| {
        given_ok.contains_key(*id)
            || (first.alternatives.contains_key(*id)
                && graph
                    .derivations(id)
                    .iter()
                    .any(|d| replayed.contains(&d.id) && first.supports(d)))
    });
    if let Some(plan) = plan {
        let mut known = BTreeMap::<Scope, BTreeSet<_>>::new();
        // Same-scope derivations can only rearrange existing conjuncts.
        // Seed from evidence so removing a replay record cannot shrink this set.
        for fact in given_ok
            .keys()
            .filter(|id| !removed.contains(*id))
            .filter_map(|id| graph.fact(id))
            .chain(potential.values())
        {
            if let Some((scope, terms)) = strong_conjuncts(fact) {
                for term in terms {
                    if let Predicate::Not { operand } = term {
                        if let Predicate::IsNull {
                            term: Term::Column { name },
                        } = *operand
                        {
                            known.entry(scope.clone()).or_default().insert(name);
                        }
                    }
                }
            }
        }
        plan.conflict_exports(known, |fact| {
            let id = fact.id();
            if removed.contains(&id) || !implied_failures(&fact).is_empty() {
                return false;
            }
            potential.insert(id, fact);
            true
        });
    }
    // Same-scope derivations only rearrange strong conjuncts. Check the
    // independent sources and trusted plan exports directly, so optional
    // grouping nodes cannot change the constraints or spend branch budget.
    // Withholding and vacuity flow to derived facts through propagate.
    let constraints: BTreeMap<_, _> = if plan.is_some() {
        sources
            .clone()
            .filter(|id| !removed.contains(*id))
            .filter_map(|id| Some((id, graph.fact(id)?)))
            .chain(&potential)
            .collect()
    } else {
        first
            .alternatives
            .keys()
            .filter_map(|id| Some((id, graph.fact(id)?)))
            .collect()
    };
    let (consistency, exhausted) = check_for_admission(constraints, &nonempty);
    removed.extend(exhausted.iter().cloned());
    let claims = sources
        .filter_map(|id| Some((id, graph.fact(id)?)))
        .chain(&potential);
    for (id, failed) in joint_conflicts(claims, &failures) {
        removed.insert(id.clone());
        partners.entry(id).or_default().push((
            "this claim and other qualifying claims jointly imply a failed check".into(),
            failed.into_iter().collect(),
        ));
    }
    for c in &consistency.conflicts {
        for f in &c.facts {
            removed.insert(f.clone());
            partners.entry(f.clone()).or_default().push((
                c.detail.clone(),
                c.facts.iter().filter(|x| *x != f).cloned().collect(),
            ));
        }
    }
    let mut extra: BTreeMap<FactId, AssumptionKind> = BTreeMap::new();
    let mut vacuous: BTreeMap<FactId, Vec<String>> = BTreeMap::new();
    for v in &consistency.vacuities {
        for f in &v.facts {
            extra.insert(f.clone(), AssumptionKind::VacuousPopulation);
            vacuous.entry(f.clone()).or_default().push(v.detail.clone());
        }
    }

    // 4. Final support without the contradicted facts, vacuity carried as an assumption.
    let fin = propagate(&checked, graph, &order, &given_ok, &removed, &extra);

    // 5. One decision per fact.
    let mut decisions = BTreeMap::new();
    for id in &order {
        let fact = graph.fact(id).expect("ordered ids are in the graph");
        let mut reasons = Vec::new();
        if missing_snapshot {
            reasons.push(reason(
                ReasonCode::SnapshotRequired,
                None,
                vec![],
                "snapshot policy requires a nonempty snapshot identifier",
            ));
        }
        if !unresolved.is_empty() {
            reasons.push(reason(
                ReasonCode::UnresolvedEvidence,
                None,
                unresolved.clone(),
                "missing facts prevent checking applicable evidence for conflicts",
            ));
        }
        if let Some(g) = evaluated.get(id) {
            reasons.extend(g.reasons.iter().cloned());
        }
        for d in graph.derivations(id) {
            if !checked.contains(&d.id) {
                reasons.push(reason(ReasonCode::UncheckedDerivation, None, d.premises.clone(), "the premises do not establish this conclusion under the supported inference rules"));
            }
        }
        let in_first = first.alternatives.contains_key(id);
        let admitted = fin.alternatives.contains_key(id);
        let status = if admitted {
            Status::Admitted
        } else if in_first {
            Status::Withheld
        } else {
            Status::Excluded
        };

        match status {
            Status::Admitted => {
                for d in graph.derivations(id) {
                    if checked.contains(&d.id) && fin.supports(d) {
                        reasons.push(Reason {
                            code: ReasonCode::Derived,
                            evidence: None,
                            facts: d.premises.clone(),
                            detail: format!("derived by `{}` from admitted premises", d.rule),
                        });
                    }
                }
                for detail in vacuous.get(id).into_iter().flatten() {
                    reasons.push(reason(ReasonCode::Vacuous, None, vec![], detail));
                }
            }
            Status::Withheld => {
                if exhausted.contains(id) {
                    reasons.push(reason(
                        ReasonCode::ConsistencyLimit,
                        None,
                        vec![],
                        "same-scope consistency exceeded the alternative limit",
                    ));
                } else if let Some(list) = partners.get(id) {
                    for (detail, others) in list {
                        reasons.push(reason(
                            ReasonCode::Conflicting,
                            None,
                            others.clone(),
                            detail,
                        ));
                    }
                } else {
                    let culprits: Vec<FactId> = ancestors(&checked, graph, id)
                        .intersection(&removed)
                        .cloned()
                        .collect();
                    reasons.push(reason(
                        ReasonCode::Withheld,
                        None,
                        culprits,
                        "every support for this fact depends on withheld premises",
                    ));
                }
            }
            Status::Excluded => {
                if !removed.contains(id) && !graph.derivations(id).is_empty() {
                    let missing: BTreeSet<FactId> = graph
                        .derivations(id)
                        .iter()
                        .filter(|d| checked.contains(&d.id))
                        .flat_map(|d| d.premises.iter())
                        .filter(|p| !fin.alternatives.contains_key(*p))
                        .cloned()
                        .collect();
                    reasons.push(reason(
                        ReasonCode::NoSupportedDerivation,
                        None,
                        missing.into_iter().collect(),
                        "no checked derivation has all of its premises admitted",
                    ));
                }
            }
        }
        let (conditions, truncated) = match fin.alternatives.get(id) {
            Some(alts) => (
                alts.iter()
                    .map(|set| Conditions {
                        assumptions: set.iter().cloned().collect(),
                    })
                    .collect(),
                fin.truncated.contains(id),
            ),
            None => (Vec::new(), false),
        };
        decisions.insert(
            id.clone(),
            Decision {
                fact: id.clone(),
                description: fact.to_string(),
                status,
                conditions,
                truncated,
                reasons,
            },
        );
    }

    AdmissionReport {
        policy,
        snapshot: ctx.snapshot.clone(),
        now: ctx.now,
        consistency,
        unused_evidence,
        replayed,
        decisions,
    }
}

impl Basis {
    /// A stable snake-case name.
    pub fn as_str(self) -> &'static str {
        match self {
            Basis::Enforced => "enforced",
            Basis::Verified => "verified",
            Basis::Contract => "contract",
        }
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Status::Admitted => "admitted",
            Status::Excluded => "excluded",
            Status::Withheld => "withheld",
        })
    }
}

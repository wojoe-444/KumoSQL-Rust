//! What one contract is worth: which verdicts change when it is withdrawn.
//!
//! [`compare_withdrawal`] takes a contract set, one contract's label, a policy and a short list
//! of query pairs the caller supplies. It proves every pair twice: once with the set as given and
//! once with the selected contract disabled. Everything else is the same in both runs: the
//! [`SelectionPolicy`], the [`AdmissionContext`], the base schema and every other
//! [`ProveOptions`] field, and the [`AdmissionPolicy`] that decides whether each proof may be
//! applied. Each pair then gets one [`WithdrawalEffect`]:
//!
//! * **changed**: the verdict differs, in the direction a rule can explain. With the rule the
//!   pair is proven and without it it is not (and a traceable proof cites the rule, through
//!   [`ApplyReport::sources_of`]), or without the rule a counterexample exists that the rule
//!   rules out.
//! * **unchanged**: both runs give the same verdict.
//! * **unsupported**: the prover does not read the input, so no verdict exists to compare.
//! * **excluded**: the rule does not reach the prover under this policy (not admitted, admitted
//!   for inspection only, carried, or its table is ambiguous). Withdrawing it cannot change a
//!   proof, so no proof is run.
//! * **inconclusive**: a run timed out, the difference goes the way no rule can explain (a proof
//!   lost by adding a rule), a proof gained does not cite the rule, or withdrawing the rule
//!   changed which other facts reach the prover.
//!
//! The work is bounded: at most [`MAX_COMPARISONS`] pairs of at most [`MAX_QUERY_BYTES`] each,
//! two proofs per pair, and the caller's [`ProveOptions::timeout`] for each proof. Nothing is
//! read from a file, a clock or the network.
//!
//! Every proof's full [`EquivalenceResult`] is kept in [`ComparisonOutcome::results`]: it is the
//! caller's own evidence and contains their SQL (normalized queries, premises with literals,
//! counterexample rows). [`RunSummary`], [`WithdrawalReport::lines`] and the
//! [`WithdrawalError`] texts never contain SQL, a literal or a premise: they name the rule by its
//! quoted label and fact id, a pair by its quoted name, and verdicts and admission by code.

use std::collections::BTreeSet;

use kumosql_facts::{AdmissionContext, FactId, PolicyKind, SelectionPolicy};
use kumosql_prover::{
    admission::AdmissionSummary, prove_equivalent, AdmissionPolicy, EquivalenceResult,
    EquivalenceStatus, ProveOptions,
};

use crate::attribution::ClaimRole;
use crate::authorization::quoted;
use crate::bridge::{AppliedFact, ApplyReport, ProverBridge};
use crate::manifest::ContractSet;

/// Most query pairs one report compares.
pub const MAX_COMPARISONS: usize = 16;
/// Longest query text of a pair, in bytes.
pub const MAX_QUERY_BYTES: usize = 64 * 1024;
/// Longest pair name, in bytes.
pub const MAX_NAME_BYTES: usize = 64;

/// One question the caller supplies: are `left` and `right` equivalent?
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryComparison {
    /// The caller's name for the pair, echoed (quoted) in the report. Use a plain identifier,
    /// never SQL or data.
    pub name: String,
    /// The first query.
    pub left: String,
    /// The second query.
    pub right: String,
}

impl QueryComparison {
    /// A named pair.
    pub fn new(name: impl Into<String>, left: impl Into<String>, right: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            left: left.into(),
            right: right.into(),
        }
    }
}

/// The fixed inputs of a withdrawal comparison. Both runs use every field as given.
#[derive(Clone)]
pub struct WithdrawalQuestion<'a> {
    /// The contracts, with the caller's authorization already applied.
    pub contracts: &'a ContractSet,
    /// The label of the contract to withdraw.
    pub label: &'a str,
    /// The admission policy of both runs.
    pub policy: SelectionPolicy,
    /// The admission context of both runs.
    pub context: &'a AdmissionContext,
    /// The prove options of both runs. Its schema (types and columns, and any facts the caller
    /// adds outside the contracts) is the base each run writes the admitted contracts into.
    pub options: ProveOptions,
    /// Whether a proof may be applied automatically, judged the same way for both runs.
    pub admission: AdmissionPolicy,
}

impl<'a> WithdrawalQuestion<'a> {
    /// Withdraw the contract labelled `label` from `contracts`, under `policy` and `context`,
    /// with default prove options (no schema) and the default admission policy.
    pub fn new(
        contracts: &'a ContractSet,
        label: &'a str,
        policy: SelectionPolicy,
        context: &'a AdmissionContext,
    ) -> Self {
        Self {
            contracts,
            label,
            policy,
            context,
            options: ProveOptions::default(),
            admission: AdmissionPolicy::default(),
        }
    }

    /// Replaces the prove options of both runs.
    pub fn with_options(mut self, options: ProveOptions) -> Self {
        self.options = options;
        self
    }

    /// Replaces the admission policy of both runs.
    pub fn with_admission(mut self, admission: AdmissionPolicy) -> Self {
        self.admission = admission;
        self
    }
}

/// A request [`compare_withdrawal`] refuses before proving anything. The texts quote names and
/// labels and never contain query text.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum WithdrawalError {
    /// The set has no contract with this label.
    #[error("no contract is labelled {}", quoted(.0))]
    UnknownLabel(String),
    /// No pair was supplied.
    #[error("no query pair was supplied")]
    NoComparisons,
    /// More pairs than [`MAX_COMPARISONS`].
    #[error("{0} query pairs were supplied; at most {MAX_COMPARISONS} are compared")]
    TooManyComparisons(usize),
    /// An empty name, one longer than [`MAX_NAME_BYTES`], or one with a control character.
    #[error("query pair {0} has an empty, overlong or unprintable name")]
    BadName(usize),
    /// Two pairs share a name.
    #[error("two query pairs are named {}", quoted(.0))]
    DuplicateName(String),
    /// A query longer than [`MAX_QUERY_BYTES`].
    #[error("a query of pair {} is longer than {MAX_QUERY_BYTES} bytes", quoted(.0))]
    QueryTooLarge(String),
}

/// Whether the selected contract reaches the prover with the set as given.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RuleUse {
    /// Written to the prover schema of the run with the rule.
    Applied,
    /// Not admitted under the policy (disabled, expired, a hypothesis, failed, withheld, or no
    /// qualifying evidence).
    NotAdmitted,
    /// Admitted, but the policy authorizes no proof (the exploratory policy).
    NotAuthorized,
    /// Admitted, but the prover schema cannot state it; kept by the bridge, used by no proof.
    Carried,
    /// Admitted and expressible, but its table name fits more than one schema table or is
    /// spelled more than one way.
    Unresolved,
}

impl RuleUse {
    /// A stable snake-case name.
    pub fn as_str(self) -> &'static str {
        match self {
            RuleUse::Applied => "applied",
            RuleUse::NotAdmitted => "not_admitted",
            RuleUse::NotAuthorized => "not_authorized",
            RuleUse::Carried => "carried",
            RuleUse::Unresolved => "unresolved",
        }
    }

    fn sentence(self) -> &'static str {
        match self {
            RuleUse::Applied => "written to the prover schema",
            RuleUse::NotAdmitted => "not admitted under this policy, so no proof uses it",
            RuleUse::NotAuthorized => "admitted for inspection only, so no proof uses it",
            RuleUse::Carried => {
                "admitted but not expressible in the prover schema, so no proof uses it"
            }
            RuleUse::Unresolved => {
                "admitted but its table is ambiguous in the schema, so no proof uses it"
            }
        }
    }
}

/// What withdrawing the rule did to one pair's verdict.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WithdrawalEffect {
    /// The verdict differs, in a direction the rule explains.
    Changed,
    /// The same verdict with and without the rule.
    Unchanged,
    /// The prover does not read the input.
    Unsupported,
    /// The rule does not reach the prover under this policy; nothing was proved.
    Excluded,
    /// No conclusion: a timeout, an unexplained difference, or other facts changed too.
    Inconclusive,
}

impl WithdrawalEffect {
    /// A stable snake-case name.
    pub fn as_str(self) -> &'static str {
        match self {
            WithdrawalEffect::Changed => "changed",
            WithdrawalEffect::Unchanged => "unchanged",
            WithdrawalEffect::Unsupported => "unsupported",
            WithdrawalEffect::Excluded => "excluded",
            WithdrawalEffect::Inconclusive => "inconclusive",
        }
    }
}

/// One proof, without SQL: what a report may show anywhere.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunSummary {
    /// The verdict.
    pub status: EquivalenceStatus,
    /// The time budget ran out, so the verdict is not a conclusion.
    pub timed_out: bool,
    /// The prover does not read the input.
    pub unsupported: bool,
    /// A checked counterexample was found.
    pub counterexample: bool,
    /// How many premises the result lists (assumptions and conditional assumptions).
    pub premises: usize,
    /// Whether a premise traces to the selected rule: `Some(true)` when one does, `Some(false)`
    /// when none does, `None` when the rule's premise cannot be traced (a functional
    /// dependency's premise also names its position, see [`AppliedFact::premise`]) or the rule
    /// is not in this run's schema.
    pub cites_rule: Option<bool>,
    /// Whether the change may be applied automatically under the question's admission policy,
    /// with reason codes only.
    pub admission: AdmissionSummary,
}

/// The two full results of a pair. They contain the caller's SQL: keep them local.
#[derive(Clone, Debug)]
pub struct RunResults {
    /// With the set as given.
    pub with_rule: EquivalenceResult,
    /// With the selected contract disabled.
    pub without_rule: EquivalenceResult,
}

/// One supplied pair and what withdrawing the rule did to it.
#[derive(Clone, Debug)]
pub struct ComparisonOutcome {
    /// The caller's name for the pair.
    pub name: String,
    /// The effect.
    pub effect: WithdrawalEffect,
    /// Why, as a fixed sentence (no SQL, names or premises).
    pub detail: &'static str,
    /// The run with the rule; `None` when nothing was proved.
    pub with_rule: Option<RunSummary>,
    /// The run without it; `None` when nothing was proved.
    pub without_rule: Option<RunSummary>,
    /// Both full results, the caller's evidence; `None` when nothing was proved.
    pub results: Option<Box<RunResults>>,
}

/// What withdrawing one contract did to every supplied pair.
#[derive(Clone, Debug)]
pub struct WithdrawalReport {
    /// The selected contract's label.
    pub label: String,
    /// Its fact.
    pub fact: FactId,
    /// The policy of both runs.
    pub policy: SelectionPolicy,
    /// Whether the rule reaches the prover with the set as given.
    pub rule_use: RuleUse,
    /// What each claim of this contract the caller authorized did for its fact, from
    /// [`ProverBridge::claim_effects`] of the run with the rule.
    pub claim_roles: Vec<ClaimRole>,
    /// Another contract states the same fact, so the run without the rule still has it.
    pub still_supplied: bool,
    /// Withdrawing the rule changed which other facts reach the prover (a conflict it took part
    /// in, for example). Every proved pair is then inconclusive.
    pub other_facts_changed: bool,
    /// One outcome per supplied pair, in the order given.
    pub comparisons: Vec<ComparisonOutcome>,
}

impl WithdrawalReport {
    /// The pairs with this effect.
    pub fn with_effect(
        &self,
        effect: WithdrawalEffect,
    ) -> impl Iterator<Item = &ComparisonOutcome> + '_ {
        self.comparisons.iter().filter(move |c| c.effect == effect)
    }

    /// How many pairs have this effect.
    pub fn count(&self, effect: WithdrawalEffect) -> usize {
        self.with_effect(effect).count()
    }

    /// The report as plain-text lines: one for the rule, one per pair. They name the rule by
    /// quoted label and fact id and each pair by its quoted name; they contain no SQL, literal or
    /// premise. Render them as plain text.
    pub fn lines(&self) -> Vec<String> {
        let mut out = vec![format!(
            "contract {} (fact {}) under the {} policy: {}; compared by disabling it, with everything else unchanged",
            quoted(&self.label),
            quoted(self.fact.as_str()),
            policy_name(self.policy),
            self.rule_use.sentence(),
        )];
        if self.still_supplied {
            out.push(
                "another contract states the same fact, so it reaches the prover without this one"
                    .to_owned(),
            );
        }
        for c in &self.comparisons {
            let mut line = format!("{}: {}: {}", quoted(&c.name), c.effect.as_str(), c.detail);
            if let (Some(w), Some(wo)) = (&c.with_rule, &c.without_rule) {
                line.push_str(&format!(
                    " (with the rule {}, {}; without it {}, {})",
                    status_name(w),
                    permit_name(w),
                    status_name(wo),
                    permit_name(wo),
                ));
            }
            out.push(line);
        }
        out
    }
}

fn policy_name(policy: SelectionPolicy) -> &'static str {
    match policy.kind {
        PolicyKind::Analysis => "analysis",
        PolicyKind::Strict => "strict",
        PolicyKind::Contractual => "contractual",
        PolicyKind::ActiveAssertions => "active_assertions",
        PolicyKind::Snapshot => "snapshot",
        PolicyKind::Exploratory => "exploratory",
    }
}

fn status_name(run: &RunSummary) -> &'static str {
    if run.unsupported {
        return "unsupported";
    }
    if run.timed_out {
        return "timed out";
    }
    match run.status {
        EquivalenceStatus::Proven => "proven",
        EquivalenceStatus::NotEquivalent => "not equivalent",
        EquivalenceStatus::Unknown => "unknown",
    }
}

fn permit_name(run: &RunSummary) -> &'static str {
    if run.admission.permitted {
        "may be applied"
    } else {
        "may not be applied"
    }
}

fn validate(
    question: &WithdrawalQuestion<'_>,
    pairs: &[QueryComparison],
) -> Result<FactId, WithdrawalError> {
    let fact = question
        .contracts
        .fact_id(question.label)
        .ok_or_else(|| WithdrawalError::UnknownLabel(question.label.to_owned()))?;
    if pairs.is_empty() {
        return Err(WithdrawalError::NoComparisons);
    }
    if pairs.len() > MAX_COMPARISONS {
        return Err(WithdrawalError::TooManyComparisons(pairs.len()));
    }
    let mut names = BTreeSet::new();
    for (n, p) in pairs.iter().enumerate() {
        if p.name.is_empty()
            || p.name.len() > MAX_NAME_BYTES
            || p.name.chars().any(char::is_control)
        {
            return Err(WithdrawalError::BadName(n));
        }
        if !names.insert(p.name.as_str()) {
            return Err(WithdrawalError::DuplicateName(p.name.clone()));
        }
        if p.left.len() > MAX_QUERY_BYTES || p.right.len() > MAX_QUERY_BYTES {
            return Err(WithdrawalError::QueryTooLarge(p.name.clone()));
        }
    }
    Ok(fact)
}

fn rule_use(bridge: &ProverBridge, applied: &ApplyReport, fact: &FactId) -> RuleUse {
    if applied.applied.iter().any(|a| a.fact == *fact) {
        RuleUse::Applied
    } else if bridge.carried().iter().any(|c| c.id == *fact) {
        RuleUse::Carried
    } else if !bridge.converted().iter().any(|c| c.fact == *fact) {
        RuleUse::NotAdmitted
    } else if bridge.policy().kind == PolicyKind::Exploratory {
        RuleUse::NotAuthorized
    } else {
        RuleUse::Unresolved
    }
}

/// The facts `report` wrote other than `fact`, in order.
fn others<'r>(report: &'r ApplyReport, fact: &FactId) -> Vec<&'r AppliedFact> {
    report.applied.iter().filter(|a| a.fact != *fact).collect()
}

fn cites(result: &EquivalenceResult, applied: &ApplyReport, fact: &FactId) -> Option<bool> {
    let mine: Vec<&AppliedFact> = applied.applied.iter().filter(|a| a.fact == *fact).collect();
    if mine.is_empty() || mine.iter().any(|a| a.premise().is_none()) {
        return None;
    }
    Some(
        result
            .assumptions
            .iter()
            .chain(&result.conditional_assumptions)
            .any(|premise| applied.sources_of(premise).iter().any(|a| a.fact == *fact)),
    )
}

struct Run<'q> {
    options: ProveOptions,
    applied: ApplyReport,
    admission: &'q AdmissionPolicy,
}

impl Run<'_> {
    fn prove(&self, pair: &QueryComparison, fact: &FactId) -> (EquivalenceResult, RunSummary) {
        let result = prove_equivalent(&pair.left, &pair.right, &self.options);
        let admission = result
            .admission(&pair.left, &pair.right, &self.options, self.admission)
            .summary();
        let summary = RunSummary {
            status: result.status,
            timed_out: result.timed_out,
            unsupported: result.unsupported,
            counterexample: result.counterexample.is_some(),
            premises: result.assumptions.len() + result.conditional_assumptions.len(),
            cites_rule: cites(&result, &self.applied, fact),
            admission,
        };
        (result, summary)
    }
}

fn effect(
    with: &RunSummary,
    without: &RunSummary,
    other_facts_changed: bool,
) -> (WithdrawalEffect, &'static str) {
    use EquivalenceStatus::{NotEquivalent, Proven, Unknown};
    use WithdrawalEffect::{Changed, Inconclusive, Unchanged, Unsupported};
    if with.unsupported || without.unsupported {
        return (
            Unsupported,
            "the prover does not read this input, so there is no verdict to compare",
        );
    }
    if with.timed_out || without.timed_out {
        return (
            Inconclusive,
            "a run timed out, so its verdict is not a conclusion",
        );
    }
    if other_facts_changed {
        return (
            Inconclusive,
            "withdrawing the rule also changed other facts, so a difference cannot be credited to it",
        );
    }
    match (with.status, without.status) {
        (a, b) if a == b => (Unchanged, "the verdict is the same with and without the rule"),
        (Proven, _) if with.cites_rule == Some(false) => (
            Inconclusive,
            "the verdict differs but the proof does not cite the rule, so the difference is not explained",
        ),
        (Proven, _) if with.cites_rule.is_none() => (
            Changed,
            "proven only with the rule; the rule's premise cannot be traced in the proof, but it is the only input that differs",
        ),
        (Proven, _) => (Changed, "proven only with the rule, and the proof cites it"),
        (Unknown, NotEquivalent) => (
            Changed,
            "a counterexample is found only without the rule: counterexample search discards databases that break it",
        ),
        _ => (
            Inconclusive,
            "the verdict is weaker with the rule than without it, which no rule explains",
        ),
    }
}

/// Proves every pair with and without the selected contract under identical policy, context,
/// options and admission policy. See the [module documentation](self).
///
/// # Errors
/// [`WithdrawalError`] for an unknown label or a pair list outside the bounds; nothing is
/// proved then.
pub fn compare_withdrawal(
    question: &WithdrawalQuestion<'_>,
    comparisons: &[QueryComparison],
) -> Result<WithdrawalReport, WithdrawalError> {
    let fact = validate(question, comparisons)?;
    let base = question.options.schema.clone().unwrap_or_default();
    let run = |set: &ContractSet| {
        let bridge = ProverBridge::from_contracts(set, question.policy, question.context);
        let mut schema = base.clone();
        let applied = bridge.apply(&mut schema);
        let options = question.options.clone().with_schema(schema);
        (
            bridge,
            Run {
                options,
                applied,
                admission: &question.admission,
            },
        )
    };
    let (with_bridge, with_run) = run(question.contracts);
    let mut withdrawn = question.contracts.clone();
    withdrawn.disable(question.label);
    let (_, without_run) = run(&withdrawn);

    let rule_use = rule_use(&with_bridge, &with_run.applied, &fact);
    let claim_roles = with_bridge
        .claim_effects()
        .iter()
        .filter(|e| e.claim.label == question.label)
        .map(|e| e.role)
        .collect();
    let still_supplied = without_run.applied.applied.iter().any(|a| a.fact == fact);
    let other_facts_changed =
        others(&with_run.applied, &fact) != others(&without_run.applied, &fact);

    let comparisons = comparisons
        .iter()
        .map(|pair| {
            if rule_use != RuleUse::Applied {
                return ComparisonOutcome {
                    name: pair.name.clone(),
                    effect: WithdrawalEffect::Excluded,
                    detail: "the rule does not reach the prover under this policy, so withdrawing it changes no proof; nothing was proved",
                    with_rule: None,
                    without_rule: None,
                    results: None,
                };
            }
            let (with_result, with_summary) = with_run.prove(pair, &fact);
            let (without_result, without_summary) = without_run.prove(pair, &fact);
            let (effect, detail) = effect(&with_summary, &without_summary, other_facts_changed);
            ComparisonOutcome {
                name: pair.name.clone(),
                effect,
                detail,
                with_rule: Some(with_summary),
                without_rule: Some(without_summary),
                results: Some(Box::new(RunResults {
                    with_rule: with_result,
                    without_rule: without_result,
                })),
            }
        })
        .collect();

    Ok(WithdrawalReport {
        label: question.label.to_owned(),
        fact,
        policy: question.policy,
        rule_use,
        claim_roles,
        still_supplied,
        other_facts_changed,
        comparisons,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use EquivalenceStatus::{NotEquivalent, Proven, Unknown};
    use WithdrawalEffect::{Changed, Inconclusive, Unchanged, Unsupported};

    fn run(status: EquivalenceStatus, cites_rule: Option<bool>) -> RunSummary {
        RunSummary {
            status,
            timed_out: false,
            unsupported: false,
            counterexample: status == NotEquivalent,
            premises: 0,
            cites_rule,
            admission: AdmissionSummary {
                permitted: false,
                reasons: Vec::new(),
            },
        }
    }

    #[test]
    fn effects_follow_the_direction_a_rule_can_explain() {
        let cited = run(Proven, Some(true));
        let e = |w: &RunSummary, wo: &RunSummary| effect(w, wo, false).0;
        assert_eq!(e(&cited, &run(Unknown, None)), Changed);
        assert_eq!(e(&cited, &run(NotEquivalent, None)), Changed);
        assert_eq!(e(&run(Proven, None), &run(Unknown, None)), Changed);
        assert_eq!(
            e(&run(Unknown, Some(false)), &run(NotEquivalent, None)),
            Changed
        );
        assert_eq!(e(&cited, &run(Proven, None)), Unchanged);
        assert_eq!(
            e(&run(Unknown, Some(false)), &run(Unknown, None)),
            Unchanged
        );
        // a proof gained that does not cite the rule is not explained by it
        assert_eq!(
            e(&run(Proven, Some(false)), &run(Unknown, None)),
            Inconclusive
        );
        // adding a rule never loses a proof or creates a counterexample
        assert_eq!(
            e(&run(Unknown, Some(false)), &run(Proven, None)),
            Inconclusive
        );
        assert_eq!(
            e(&run(NotEquivalent, Some(false)), &run(Unknown, None)),
            Inconclusive
        );
        assert_eq!(
            e(&run(NotEquivalent, Some(false)), &run(Proven, None)),
            Inconclusive
        );
    }

    #[test]
    fn timeouts_unsupported_input_and_other_changes_come_first() {
        let cited = run(Proven, Some(true));
        let without = run(Unknown, None);
        assert_eq!(effect(&cited, &without, true).0, Inconclusive);
        let timed_out = RunSummary {
            timed_out: true,
            ..without.clone()
        };
        assert_eq!(effect(&cited, &timed_out, false).0, Inconclusive);
        let unsupported = RunSummary {
            unsupported: true,
            ..without.clone()
        };
        assert_eq!(effect(&cited, &unsupported, true).0, Unsupported);
        assert_eq!(effect(&unsupported, &timed_out, false).0, Unsupported);
    }
}

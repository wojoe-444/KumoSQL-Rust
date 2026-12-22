//! Which authorized claims a proof actually rests on.
//!
//! Authorizing a claim lets it into the evidence table. It does not mean a proof *relied* on
//! it: the fact may be admitted on other evidence, the claim may be stale, over no rows, tied to
//! another snapshot, or ignored by the policy (enforcement says nothing about a past snapshot),
//! and two claims can each be enough on their own. Reporting "relied on" because the fact was
//! used would credit the wrong claim, or credit a claim that did nothing.
//!
//! Attribution therefore re-judges the fact itself, on its own evidence, three ways with the
//! same policy and context the bridge used:
//!
//! * with every authorized claim (must reproduce the bridge's own verdict, or nothing is
//!   attributed);
//! * without this claim: if the support gets worse, the proof **relied** on the claim;
//! * with only this claim: if it still gives the support the claim is for, the claim is
//!   applicable; if the support did not get worse without it, it is one of several
//!   interchangeable sources and **no single claim is named**.
//!
//! Whenever the re-judgement cannot be reproduced, the claim is reported as unattributed and no
//! reliance is claimed. Nothing here reads a clock, a file or the network.

use std::collections::BTreeMap;

use kumosql_facts::{
    admit, AdmissionContext, EvidenceTable, FactGraph, FactId, PolicyKind, Reason, ReasonCode,
    SelectionPolicy, Status,
};

use crate::authorization::{ClaimKind, ClaimMask, ClaimNote};
use crate::bridge::{support_of, Support};
use crate::manifest::ContractSet;

/// What an authorized claim did for the fact it is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ClaimRole {
    /// Without this claim the fact would have weaker support: the proof rests on it.
    Relied,
    /// It would give the fact its support alone, and so would another authorized claim. The
    /// proof rests on the caller's word, but no single claim is named.
    Shared,
    /// Applicable, but another authorized claim gives the fact stronger support.
    Superseded,
    /// Authorized but of no use here: stale, over no rows, for another snapshot, ignored by the
    /// policy, on an expired or disabled source, for a fact that was not admitted, or under a
    /// policy that authorizes nothing.
    NotApplicable,
    /// The fact could not be re-judged on its own evidence to the same verdict, so which claim
    /// it rests on is unknown. No reliance is claimed.
    Unattributed,
}

impl ClaimRole {
    /// The role in snake case, for reports.
    pub fn as_str(self) -> &'static str {
        match self {
            ClaimRole::Relied => "relied",
            ClaimRole::Shared => "shared",
            ClaimRole::Superseded => "superseded",
            ClaimRole::NotApplicable => "not_applicable",
            ClaimRole::Unattributed => "unattributed",
        }
    }

    /// True when the proof rests on the caller's word through this claim, alone or with others.
    pub fn supports(self) -> bool {
        matches!(self, ClaimRole::Relied | ClaimRole::Shared)
    }
}

/// One authorized claim and what it did for its fact under a policy and a context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaimEffect {
    /// The claim.
    pub claim: ClaimNote,
    /// What it did.
    pub role: ClaimRole,
    /// Why, as a sentence about structure (labels are not repeated here).
    pub detail: String,
}

impl ClaimEffect {
    /// One line: the claim (label quoted, fact by id) and what it did.
    pub fn summary(&self) -> String {
        format!("{}: {}", self.claim.subject(), self.detail)
    }
}

struct Judged {
    support: Option<Support>,
    reasons: Vec<Reason>,
}

fn rank(support: Option<Support>) -> u8 {
    support.map_or(u8::MAX, |s| s as u8)
}

/// `fact` alone, with the evidence every contract of it gives under `mask`.
fn judge(
    set: &ContractSet,
    fact: &FactId,
    mask: ClaimMask<'_>,
    policy: SelectionPolicy,
    ctx: &AdmissionContext,
) -> Option<Judged> {
    let mut graph = FactGraph::new();
    graph.assume(set.graph().fact(fact)?.clone()).ok()?;
    let mut table = EvidenceTable::new();
    for e in set.evidence_of(fact, mask) {
        table.attach(fact.clone(), e).ok()?;
    }
    let report = admit(&graph, &table, policy, ctx);
    let d = report.decision(fact)?;
    Some(Judged {
        support: (d.status == Status::Admitted).then(|| support_of(&d.reasons)),
        reasons: d.reasons.clone(),
    })
}

/// Why `only` did not give the fact the support the claim is for, from admission's own reasons
/// about this contract (admission's texts are fixed sentences, never manifest text).
fn why_not(only: &Judged, label: &str) -> String {
    const RELEVANT: [ReasonCode; 12] = [
        ReasonCode::StaleObservation,
        ReasonCode::VacuousObservation,
        ReasonCode::OtherSnapshot,
        ReasonCode::SnapshotRequired,
        ReasonCode::FreshnessUnknown,
        ReasonCode::EnforcementIgnored,
        ReasonCode::MismatchedCheck,
        ReasonCode::Expired,
        ReasonCode::Hypothesis,
        ReasonCode::Disabled,
        ReasonCode::FailedCheck,
        ReasonCode::Conflicting,
    ];
    let mut parts: Vec<String> = Vec::new();
    for r in &only.reasons {
        if RELEVANT.contains(&r.code) && r.evidence.as_deref().is_none_or(|l| l == label) {
            let part = format!("{}: {}", r.code.as_str(), r.detail);
            if !parts.contains(&part) {
                parts.push(part);
            }
        }
    }
    if parts.is_empty() {
        "it does not strengthen the fact under this policy and context".to_owned()
    } else {
        parts.join("; ")
    }
}

/// What every authorized claim of `set` did for its fact. `actual` is each fact's support in the
/// bridge's own admission (`None`: not admitted).
pub(crate) fn effects(
    set: &ContractSet,
    policy: SelectionPolicy,
    ctx: &AdmissionContext,
    actual: &BTreeMap<FactId, Option<Support>>,
) -> Vec<ClaimEffect> {
    let mut full: BTreeMap<FactId, Option<Judged>> = BTreeMap::new();
    let mut out = Vec::new();
    for claim in set.claims().iter().filter(|c| c.outcome.accepted()) {
        let (role, detail) = classify(set, claim, policy, ctx, actual, &mut full);
        out.push(ClaimEffect {
            claim: claim.clone(),
            role,
            detail,
        });
    }
    out
}

fn classify(
    set: &ContractSet,
    claim: &ClaimNote,
    policy: SelectionPolicy,
    ctx: &AdmissionContext,
    actual: &BTreeMap<FactId, Option<Support>>,
    full: &mut BTreeMap<FactId, Option<Judged>>,
) -> (ClaimRole, String) {
    let not_applicable = |why: &str| {
        (
            ClaimRole::NotApplicable,
            format!("authorized by the caller, but not used: {why}"),
        )
    };
    let unattributed = |why: &str| {
        (
            ClaimRole::Unattributed,
            format!("authorized by the caller; no reliance is claimed: {why}"),
        )
    };
    if policy.kind == PolicyKind::Exploratory {
        return not_applicable("the exploratory policy authorizes no proof");
    }
    let Some(&actual) = actual.get(&claim.fact) else {
        return unattributed("the fact is not in the admission result");
    };
    let Some(actual) = actual else {
        return not_applicable("the fact was not admitted");
    };
    let all = full
        .entry(claim.fact.clone())
        .or_insert_with(|| judge(set, &claim.fact, ClaimMask::All, policy, ctx));
    if !all.as_ref().is_some_and(|j| j.support == Some(actual)) {
        return unattributed(
            "re-judging the fact on its own evidence does not reproduce its admission",
        );
    }
    let label = claim.label.as_str();
    let (Some(without), Some(only)) = (
        judge(
            set,
            &claim.fact,
            ClaimMask::Without(label, claim.claim),
            policy,
            ctx,
        ),
        judge(
            set,
            &claim.fact,
            ClaimMask::Only(label, claim.claim),
            policy,
            ctx,
        ),
    ) else {
        return unattributed("the fact could not be re-judged without this claim");
    };
    let wanted = match claim.claim {
        ClaimKind::Enforcement => Support::Enforced,
        ClaimKind::PassingObservation { .. } => Support::Verified,
    };
    // An old pass can qualify a conditional assumption for analysis. Even
    // when removing it excludes the fact, it established no verification.
    if actual == Support::Contract {
        not_applicable(&why_not(&only, label))
    } else if rank(without.support) > rank(Some(actual)) {
        (
            ClaimRole::Relied,
            "the fact is admitted on the strength of it: without it the fact's support would be weaker"
                .to_owned(),
        )
    } else if only.support == Some(wanted) && actual == wanted {
        (
            ClaimRole::Shared,
            "it would give the fact this support alone and so would another authorized claim, so no single claim is named"
                .to_owned(),
        )
    } else if only.support == Some(wanted) {
        (
            ClaimRole::Superseded,
            "authorized by the caller; applicable, but another authorized claim gives the fact stronger support".to_owned(),
        )
    } else {
        not_applicable(&why_not(&only, label))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authorization::{Authorization, Target};
    use crate::manifest::Contract;
    use kumosql_facts::Fact;

    /// When the fact re-judged on its own evidence does not match the verdict the bridge
    /// reports, no claim is called relied on.
    #[test]
    fn a_verdict_that_cannot_be_reproduced_is_unattributed() {
        let fact = Fact::unique("orders").columns(["id"]).build().unwrap();
        let mut set = ContractSet::named("m");
        set.add(Contract::warehouse_enforced(fact.clone()).label("pk"))
            .unwrap();
        set.authorize(Authorization::none().trust_enforcement(Target::all()))
            .unwrap();
        let ctx = AdmissionContext::new();
        let strict = SelectionPolicy::strict();

        let mut actual = BTreeMap::new();
        actual.insert(fact.id(), Some(Support::Enforced));
        let found = effects(&set, strict, &ctx, &actual);
        assert_eq!(found[0].role, ClaimRole::Relied);

        // the bridge says "verified" but the fact's own evidence gives "enforced"
        actual.insert(fact.id(), Some(Support::Verified));
        let found = effects(&set, strict, &ctx, &actual);
        assert_eq!(found[0].role, ClaimRole::Unattributed, "{found:?}");
        assert!(found[0].detail.contains("no reliance is claimed"));
        assert!(!found[0].role.supports());

        // the bridge has no verdict for the fact at all
        actual.clear();
        let found = effects(&set, strict, &ctx, &actual);
        assert_eq!(found[0].role, ClaimRole::Unattributed);
    }
}

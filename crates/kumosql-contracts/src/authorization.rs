//! What a manifest says about itself, and what the caller is willing to believe.
//!
//! A manifest is data written by someone else. Two of its statements would make the facts
//! crate admit a fact **unconditionally** (strict policy, no assumption in the proof) if they
//! were passed through unexamined:
//!
//! * `enforcement: enforced`: "the warehouse rejects violating writes". Nothing here can see the
//!   warehouse.
//! * a `passed` observation: "a check of exactly this fact found no violation". Nothing here
//!   ran it.
//!
//! Both are **claims**. A [`ContractSet`](crate::ContractSet) records them as written
//! ([`Contract::enforcement`](crate::Contract), [`Contract::observations`](crate::Contract))
//! and keeps them out of the evidence it hands to admission, with these exceptions that can only
//! ever *withhold* a fact:
//!
//! * a `failed` observation excludes the fact, whatever it says about what it checked (a
//!   failure whose `checked` is omitted is read as a failure of this contract's own fact);
//! * an `inconclusive` observation is kept (it verifies nothing).
//!
//! The caller promotes a claim to evidence with an [`Authorization`], which names what it
//! vouches for. Even an authorized passing observation counts only when it states **which fact
//! it checked**, states that its population was **non-empty**, and is **not dated after** the
//! moment the caller authorized it. What a claim became is reported per claim as a
//! [`ClaimNote`].
//!
//! Authorization is an in-memory value built by the calling program. No manifest can grant
//! itself trust, and nothing here reads a file, a clock or the network.

use kumosql_facts::{FactId, Timestamp};

/// Which contracts an authorization names.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Target {
    /// The contract with this label (`id` in a manifest).
    Label(String),
    /// Any contract whose fact has exactly this id. The grant ends when the fact is edited.
    Fact(FactId),
    /// Every contract of the set: "I vouch for this whole manifest". Use it only for a manifest
    /// the calling program produced or verified itself.
    All,
}

impl Target {
    /// The contract labelled `label`.
    pub fn label(label: impl Into<String>) -> Self {
        Self::Label(label.into())
    }

    /// Contracts of exactly this fact.
    pub fn fact(id: FactId) -> Self {
        Self::Fact(id)
    }

    /// Every contract of the set.
    pub fn all() -> Self {
        Self::All
    }

    pub(crate) fn covers(&self, label: &str, fact: &FactId) -> bool {
        match self {
            Target::Label(l) => l == label,
            Target::Fact(f) => f == fact,
            Target::All => true,
        }
    }
}

/// What the caller vouches for. The default vouches for nothing.
///
/// ```
/// use kumosql_contracts::{Authorization, Target};
/// use kumosql_facts::Timestamp;
///
/// let authorization = Authorization::none()
///     // the warehouse really enforces `orders_pk` (the caller checked the table DDL)
///     .trust_enforcement(Target::label("orders_pk"))
///     // the check results recorded for `customers_key` were produced by this caller's job,
///     // which ran no later than this moment
///     .trust_observations(Target::label("customers_key"), Timestamp::from_unix_seconds(1_700_000_000));
/// # let _ = authorization;
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Authorization {
    enforcement: Vec<Target>,
    observations: Vec<(Target, Timestamp)>,
}

impl Authorization {
    /// Vouches for nothing: every manifest statement of enforcement or success stays a claim.
    pub fn none() -> Self {
        Self::default()
    }

    /// Vouches that the warehouse enforces the contracts `target` names, wherever the manifest
    /// says `enforcement: enforced`.
    #[must_use]
    pub fn trust_enforcement(mut self, target: Target) -> Self {
        self.enforcement.push(target);
        self
    }

    /// Vouches for the passing observations recorded on the contracts `target` names, as
    /// produced no later than `as_of`. An observation dated after `as_of` is ignored: a result
    /// from the future is not a result.
    #[must_use]
    pub fn trust_observations(mut self, target: Target, as_of: Timestamp) -> Self {
        self.observations.push((target, as_of));
        self
    }

    /// True when nothing is vouched for.
    pub fn is_none(&self) -> bool {
        self.enforcement.is_empty() && self.observations.is_empty()
    }

    pub(crate) fn targets(&self) -> impl Iterator<Item = &Target> {
        self.enforcement
            .iter()
            .chain(self.observations.iter().map(|(t, _)| t))
    }

    pub(crate) fn enforcement_trusted(&self, label: &str, fact: &FactId) -> bool {
        self.enforcement.iter().any(|t| t.covers(label, fact))
    }

    /// The latest moment up to which observations of this contract are vouched for, if any.
    pub(crate) fn observations_as_of(&self, label: &str, fact: &FactId) -> Option<Timestamp> {
        self.observations
            .iter()
            .filter(|(t, _)| t.covers(label, fact))
            .map(|(_, at)| *at)
            .max()
    }
}

/// Why an authorization was refused.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AuthorizationError {
    /// A target names a label no contract of the set has. Refused, not ignored: a mistyped
    /// label would otherwise leave the caller believing something is trusted.
    #[error("authorization names the label `{0}`, which no contract of the set has")]
    UnknownLabel(String),
    /// A target names a fact no contract of the set states.
    #[error("authorization names the fact `{0}`, which no contract of the set states")]
    UnknownFact(String),
    /// The evidence table refused a record.
    #[error("{0}")]
    Evidence(#[from] kumosql_facts::EvidenceError),
}

/// What kind of claim a manifest made.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ClaimKind {
    /// `enforcement: enforced`.
    Enforcement,
    /// The `index`-th observation of the contract, a `passed` one.
    PassingObservation {
        /// Position in the contract's observation list.
        index: usize,
    },
}

/// What became of a claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ClaimOutcome {
    /// Kept as evidence because the caller authorized it (and, for an observation, it states
    /// what it checked, over a non-empty population, not dated after the authorization).
    Authorized,
    /// Not authorized: the manifest says so, nothing else does. The fact keeps only what the
    /// rest of its evidence supports (typically an unverified assumption).
    NotAuthorized,
    /// Authorized, but the observation does not say which fact it checked.
    CheckedNotStated,
    /// Authorized, but the observation does not say that rows were in scope.
    PopulationNotStated,
    /// Authorized, but the observation is dated after the authorization's moment.
    DatedAfterAuthorization,
}

impl ClaimOutcome {
    /// True when the claim became evidence.
    pub fn accepted(self) -> bool {
        self == ClaimOutcome::Authorized
    }

    fn text(self) -> &'static str {
        match self {
            ClaimOutcome::Authorized => "accepted: the caller authorized it",
            ClaimOutcome::NotAuthorized => {
                "ignored: the manifest's own statement is not evidence, and the caller did not authorize it"
            }
            ClaimOutcome::CheckedNotStated => {
                "ignored: it does not say which fact the check covered (set `checked` to the fact id)"
            }
            ClaimOutcome::PopulationNotStated => {
                "ignored: it does not say that any row was in scope (set `population` to `non_empty`)"
            }
            ClaimOutcome::DatedAfterAuthorization => {
                "ignored: it is dated after the moment the caller authorized observations"
            }
        }
    }
}

/// One claim of a manifest and what became of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaimNote {
    /// The contract's label.
    pub label: String,
    /// The contract's fact.
    pub fact: FactId,
    /// Which claim.
    pub claim: ClaimKind,
    /// What became of it.
    pub outcome: ClaimOutcome,
}

impl ClaimNote {
    /// One line, structure and labels only.
    pub fn summary(&self) -> String {
        let what = match self.claim {
            ClaimKind::Enforcement => "claimed warehouse enforcement".to_owned(),
            ClaimKind::PassingObservation { index } => {
                format!("claimed passing check (observations[{index}])")
            }
        };
        format!("contract `{}`: {what} {}", self.label, self.outcome.text())
    }
}

//! Evidence about facts: a side table keyed by [`FactId`].
//!
//! A [`Fact`](crate::Fact) says what is claimed. Evidence says **where the claim came from and
//! what has been done to check it**. The two are kept apart on purpose:
//!
//! * [`Origin`]: who states the claim (a hand-written contract, a pipeline assertion, warehouse
//!   metadata, or only a suggestion).
//! * [`Enforcement`]: whether the warehouse prevents violations, detects them after the fact, or
//!   does neither.
//! * [`Observation`]: a verification run: which fact it actually checked, on which snapshot, when,
//!   with what result, over how many rows (empty or not).
//! * freshness: [`Evidence::expires_at`] and the observation time, judged against the caller's
//!   clock by the admission policy.
//!
//! None of this is part of fact identity. Two records for one fact accumulate; every record is
//! judged separately by [`admit`](crate::admit).
//!
//! The crate never reads a clock. Times are caller-supplied [`Timestamp`]s.
//! Labels are caller-chosen identifiers of the evidence source (a file, an assertion name). They
//! are echoed in explanations, so never put row values or credentials in them; the table rejects
//! control characters and very long labels.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::fact::Fact;
use crate::ident::FactId;

/// Longest accepted evidence label, in bytes.
pub const MAX_LABEL_BYTES: usize = 200;

/// Seconds since the Unix epoch, supplied by the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Timestamp(pub i64);

impl Timestamp {
    /// Wraps seconds since the Unix epoch.
    pub fn from_unix_seconds(seconds: i64) -> Self {
        Self(seconds)
    }
}

/// An opaque identifier of a table snapshot or point in time (for example a BigQuery snapshot
/// decorator or a commit id). Compared byte for byte.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SnapshotId(String);

impl SnapshotId {
    /// Wraps a snapshot identifier.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// The identifier as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for SnapshotId {
    fn from(id: &str) -> Self {
        Self::new(id)
    }
}

/// Who states a claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// A person or manifest declares it as a contract.
    Declared,
    /// A pipeline assertion (for example a Dataform assertion) states it.
    Asserted,
    /// Warehouse metadata states it (a primary key, a `REQUIRED` column).
    Warehouse,
    /// A suggestion: never part of a proof unless the policy is exploratory.
    Hypothesis,
}

/// How a claim is kept true.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Enforcement {
    /// Nothing prevents or detects violations (for example a `NOT ENFORCED` constraint).
    None,
    /// Violations are detected after the data is written (an assertion that fails a run).
    Detective,
    /// The warehouse rejects violating writes.
    Enforced,
}

/// The outcome of a verification run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationResult {
    /// The check found no violation.
    Passed,
    /// The check found a violation.
    Failed,
    /// The check did not complete or could not decide (error, timeout, budget).
    Inconclusive,
}

/// Whether the rows a check covered existed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Population {
    /// The caller does not know.
    Unknown,
    /// No row was in scope: a pass is vacuous.
    Empty,
    /// At least one row was in scope.
    NonEmpty,
}

/// One verification run of a fact.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    /// The fact the check actually verified. It covers a fact only when this is that fact's own
    /// id: a check of a different scope or a different fact never covers it, even a stronger
    /// one (the crate does not decide implication between facts).
    pub checked: FactId,
    /// The result.
    pub result: ObservationResult,
    /// The snapshot the check ran on, if known.
    pub snapshot: Option<SnapshotId>,
    /// When the check ran.
    pub observed_at: Timestamp,
    /// Whether any row was in scope.
    pub population: Population,
}

impl Observation {
    /// A passing check of `checked` at `observed_at`.
    pub fn passed(checked: FactId, observed_at: Timestamp) -> Self {
        Self::new(checked, ObservationResult::Passed, observed_at)
    }

    /// A failing check of `checked` at `observed_at`.
    pub fn failed(checked: FactId, observed_at: Timestamp) -> Self {
        Self::new(checked, ObservationResult::Failed, observed_at)
    }

    /// A check of `checked` that did not complete.
    pub fn inconclusive(checked: FactId, observed_at: Timestamp) -> Self {
        Self::new(checked, ObservationResult::Inconclusive, observed_at)
    }

    fn new(checked: FactId, result: ObservationResult, observed_at: Timestamp) -> Self {
        Self {
            checked,
            result,
            snapshot: None,
            observed_at,
            population: Population::Unknown,
        }
    }

    /// Records the snapshot the check ran on.
    #[must_use]
    pub fn on_snapshot(mut self, snapshot: impl Into<SnapshotId>) -> Self {
        self.snapshot = Some(snapshot.into());
        self
    }

    /// Records whether any row was in scope.
    #[must_use]
    pub fn with_population(mut self, population: Population) -> Self {
        self.population = population;
        self
    }
}

/// One source of evidence for one fact.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    /// Caller-chosen label of the source. Echoed in explanations; keep it free of data.
    pub label: String,
    /// Who states the claim.
    pub origin: Origin,
    /// How the claim is kept true.
    pub enforcement: Enforcement,
    /// A disabled source is ignored everywhere and says so in explanations.
    pub disabled: bool,
    /// The source is no longer trusted at or after this time.
    pub expires_at: Option<Timestamp>,
    /// Verification runs.
    pub observations: Vec<Observation>,
}

impl Evidence {
    fn new(label: impl Into<String>, origin: Origin, enforcement: Enforcement) -> Self {
        Self {
            label: label.into(),
            origin,
            enforcement,
            disabled: false,
            expires_at: None,
            observations: Vec::new(),
        }
    }

    /// A declared contract: nothing enforces or checks it yet.
    pub fn declared(label: impl Into<String>) -> Self {
        Self::new(label, Origin::Declared, Enforcement::None)
    }

    /// A pipeline assertion, detective by nature.
    pub fn asserted(label: impl Into<String>) -> Self {
        Self::new(label, Origin::Asserted, Enforcement::Detective)
    }

    /// A warehouse constraint the warehouse enforces.
    pub fn warehouse_enforced(label: impl Into<String>) -> Self {
        Self::new(label, Origin::Warehouse, Enforcement::Enforced)
    }

    /// Warehouse metadata the warehouse does not enforce (for example `NOT ENFORCED`).
    pub fn warehouse_informational(label: impl Into<String>) -> Self {
        Self::new(label, Origin::Warehouse, Enforcement::None)
    }

    /// A suggestion. It is never admitted outside the exploratory policy.
    pub fn hypothesis(label: impl Into<String>) -> Self {
        Self::new(label, Origin::Hypothesis, Enforcement::None)
    }

    /// Overrides the enforcement.
    #[must_use]
    pub fn with_enforcement(mut self, enforcement: Enforcement) -> Self {
        self.enforcement = enforcement;
        self
    }

    /// Sets the expiry.
    #[must_use]
    pub fn expiring_at(mut self, at: Timestamp) -> Self {
        self.expires_at = Some(at);
        self
    }

    /// Switches the source off.
    #[must_use]
    pub fn disabled(mut self) -> Self {
        self.disabled = true;
        self
    }

    /// Adds a verification run.
    #[must_use]
    pub fn observed(mut self, observation: Observation) -> Self {
        self.observations.push(observation);
        self
    }
}

/// Why evidence was refused.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum EvidenceError {
    /// The label is empty, too long or has control characters.
    #[error("evidence label is empty, longer than {MAX_LABEL_BYTES} bytes or contains control characters")]
    BadLabel,
}

fn check_label(label: &str) -> Result<(), EvidenceError> {
    if label.is_empty() || label.len() > MAX_LABEL_BYTES || label.chars().any(char::is_control) {
        Err(EvidenceError::BadLabel)
    } else {
        Ok(())
    }
}

fn check_evidence(e: &Evidence) -> Result<(), EvidenceError> {
    check_label(&e.label)
}

/// Evidence records keyed by the fact they are about.
///
/// Attaching evidence to a fact never changes the fact or its id. Several records for one fact
/// are alternatives: each is judged on its own and the best qualifying one admits the fact,
/// while a failed check in any live record excludes it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    try_from = "BTreeMap<FactId, Vec<Evidence>>",
    into = "BTreeMap<FactId, Vec<Evidence>>"
)]
pub struct EvidenceTable {
    records: BTreeMap<FactId, Vec<Evidence>>,
}

impl TryFrom<BTreeMap<FactId, Vec<Evidence>>> for EvidenceTable {
    type Error = EvidenceError;

    fn try_from(records: BTreeMap<FactId, Vec<Evidence>>) -> Result<Self, EvidenceError> {
        for e in records.values().flatten() {
            check_evidence(e)?;
        }
        Ok(Self { records })
    }
}

impl From<EvidenceTable> for BTreeMap<FactId, Vec<Evidence>> {
    fn from(table: EvidenceTable) -> Self {
        table.records
    }
}

impl EvidenceTable {
    /// An empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a record for the fact with this id (the fact need not be in any graph yet).
    ///
    /// # Errors
    /// [`EvidenceError::BadLabel`].
    pub fn attach(&mut self, fact: FactId, evidence: Evidence) -> Result<(), EvidenceError> {
        check_evidence(&evidence)?;
        self.records.entry(fact).or_default().push(evidence);
        Ok(())
    }

    /// Adds a record for `fact`, returning its id.
    ///
    /// # Errors
    /// [`EvidenceError::BadLabel`].
    pub fn attach_to(&mut self, fact: &Fact, evidence: Evidence) -> Result<FactId, EvidenceError> {
        let id = fact.id();
        self.attach(id.clone(), evidence)?;
        Ok(id)
    }

    /// The records for a fact, in the order attached.
    pub fn records(&self, fact: &FactId) -> &[Evidence] {
        self.records.get(fact).map_or(&[], Vec::as_slice)
    }

    /// Switches off every record with this label, for any fact. Returns how many changed.
    pub fn disable_label(&mut self, label: &str) -> usize {
        let mut n = 0;
        for e in self.records.values_mut().flatten() {
            if e.label == label && !e.disabled {
                e.disabled = true;
                n += 1;
            }
        }
        n
    }

    /// The fact ids that have records, ascending.
    pub fn facts(&self) -> impl Iterator<Item = &FactId> {
        self.records.keys()
    }

    /// True when no record exists.
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}

//! As-of join diagnosis: how many period rows can one probe row join with?
//!
//! An as-of join attaches to each probe row (an order, an event) the version of an entity that was
//! valid at the probe's time:
//!
//! ```sql
//! SELECT ...
//! FROM orders AS o
//! LEFT JOIN prices AS p
//!   ON o.product_id = p.product_id
//!   AND p.valid_from <= o.ordered_at AND o.ordered_at < p.valid_to
//! ```
//!
//! [`diagnose`] says whether each probe row matches **at most one** period row. It concludes that
//! only from a recorded **passing run** of the [`PeriodOverlap`] check over exactly the joined
//! table, entity and bound columns, on the data the join reads. Then a `LEFT` as-of join returns
//! exactly one row per probe row and never fans out.
//!
//! Non-overlap is **not coverage**. A pass says no two periods of an entity share a point. It
//! does not say that any period contains a given probe time: a probe in a gap, before the first
//! start, at or after an exclusive end, with a `NULL` time or with an unknown entity matches
//! nothing. [`AsOfDiagnosis::coverage`] is always [`Coverage::NotEstablished`], so the diagnosis
//! never claims *exactly* one match or that an `INNER` as-of join keeps every probe row.
//!
//! ```
//! use kumosql_checks::asof::{diagnose, AsOfContext, AsOfJoin, MatchBound, OverlapRun};
//! use kumosql_checks::periods::PeriodOverlap;
//! use kumosql_facts::{SnapshotId, Timestamp};
//!
//! let rule = PeriodOverlap::new("proj.pricing.prices", ["product_id"], "valid_from", "valid_to");
//! let join = AsOfJoin::half_open(
//!     "proj.pricing.prices",
//!     [("product_id", "product_id")],
//!     "valid_from",
//!     "valid_to",
//!     "ordered_at",
//! );
//! let ctx = AsOfContext::on_snapshot(SnapshotId::new("2024-06-30"), Timestamp(1_719_800_000));
//!
//! // No evidence: no conclusion.
//! assert_eq!(diagnose(&join, &[], &ctx).unwrap().matches, MatchBound::Unknown);
//!
//! // A recorded zero-row run of the overlap check on the same snapshot.
//! let run = OverlapRun::passed(rule, Timestamp(1_719_790_000)).on_snapshot("2024-06-30");
//! let d = diagnose(&join, &[run], &ctx).unwrap();
//! assert_eq!(d.matches, MatchBound::AtMostOne);
//! assert!(d.left_join_preserves_probe_rows());
//! ```
//!
//! # What is admitted
//!
//! [`MatchBound::AtMostOne`] requires all of:
//!
//! * the join shape is admissible: at least one edge is exclusive. `[start, end)`, `(start, end]`
//!   and `(start, end)` qualify. A closed `[start, end]` does not: adjacent periods
//!   `[a, b)` and `[b, c)` pass the overlap check and both contain `b`;
//! * the join equates every checked entity column, each once, with SQL `=` (not
//!   `IS NOT DISTINCT FROM`), and nothing else;
//! * a run of the overlap check over the same table, entity columns (in any order) and the same
//!   start and end columns returned zero rows ([`ObservationResult::Passed`]), and
//! * that run speaks for the data the join reads: with a pinned [`AsOfContext::snapshot`] the run
//!   was on that snapshot; without one, the run was on live data (no snapshot) at most
//!   [`AsOfContext::max_age_seconds`] before [`AsOfContext::now`], and the diagnosis carries the
//!   assumption [`AsOfAssumption::UnchangedSinceRun`];
//! * no applicable run failed. An applicable failure blocks the conclusion even next to a pass,
//!   unless a pinned snapshot shows it was about other data. Inconclusive runs count for nothing.
//!
//! The `NULL` conventions of the run do not matter. Under `invalid` a pass means there is no
//! `NULL` bound at all; under `unbounded` the check compared `NULL` bounds as open, and the join
//! reads a `NULL` bound either the same way ([`JoinNullBound::Unbounded`]) or never matches it
//! ([`JoinNullBound::NoMatch`]), which can only remove matches.
//!
//! Evidence is the caller's record of a run: KumoSQL never runs the check and generated SQL is not
//! evidence that it ran. A run is about the rows it read. Table paths and column names are compared
//! as exact text, so a different spelling withholds; the caller vouches that equal paths name the
//! same table for the run and the join (use fully qualified paths). The bound and probe-time columns must
//! compare in one total order (one type, or a monotone coercion such as `DATE` to `TIMESTAMP`).
//!
//! The argument is proved in Lean in `experiments/lean-joins/AsOf.lean` (`AsOf.atMostOne`,
//! `AsOf.leftRows_preserved`), together with counterexamples for closed intervals, gaps, open
//! ends read as no match and `NULL` probe times. The proof is about a model of the check's pass and
//! of the join, not about this function's code.

use std::collections::BTreeSet;

use kumosql_facts::{ObservationResult, SnapshotId, Timestamp};
use serde::{Deserialize, Serialize};

use crate::periods::PeriodOverlap;
use crate::typed::{invalid, require_column, require_table, TypedCheckError};

/// Default largest age of a live-data run, in seconds: one day.
pub const DEFAULT_MAX_AGE_SECONDS: i64 = 24 * 60 * 60;

/// Lean theorems behind [`MatchBound::AtMostOne`], as `file.theorem`.
pub const MODEL: [&str; 2] = ["joins/AsOf.atMostOne", "joins/AsOf.leftRows_preserved"];

/// How one edge of the period compares with the probe time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Edge {
    /// `start <= t` or `t <= end`.
    Inclusive,
    /// `start < t` or `t < end`.
    Exclusive,
}

/// How the join reads a `NULL` start or end.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JoinNullBound {
    /// Plain comparisons (`p.valid_to > o.ordered_at`): a `NULL` bound never matches.
    NoMatch,
    /// `(p.valid_to IS NULL OR p.valid_to > o.ordered_at)`: a `NULL` bound is open.
    Unbounded,
}

/// One equality of the join condition: probe column `=` period-table entity column.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyPair {
    /// The probe-side column.
    pub probe: String,
    /// The period table's entity column.
    pub entity: String,
}

/// The join `probe JOIN table ON probe.k = table.e ... AND start ⋈ probe_time AND probe_time ⋈ end`.
///
/// Serialized, every field is required and unknown fields are rejected.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AsOfJoin {
    /// The period table, as in [`PeriodOverlap::table`].
    pub table: String,
    /// The key equalities, compared with SQL `=`.
    pub keys: Vec<KeyPair>,
    /// The period table's start column.
    pub start: String,
    /// The period table's end column.
    pub end: String,
    /// The probe-side time column.
    pub probe_time: String,
    /// `start <= probe_time` (inclusive) or `start < probe_time` (exclusive).
    pub lower: Edge,
    /// `probe_time < end` (exclusive) or `probe_time <= end` (inclusive).
    pub upper: Edge,
    /// How the join reads `NULL` bounds.
    pub null_bounds: JoinNullBound,
}

impl AsOfJoin {
    /// The usual half-open join `start <= t AND t < end`, with `NULL` bounds read as open.
    pub fn half_open<P: Into<String>, E: Into<String>>(
        table: impl Into<String>,
        keys: impl IntoIterator<Item = (P, E)>,
        start: impl Into<String>,
        end: impl Into<String>,
        probe_time: impl Into<String>,
    ) -> Self {
        Self {
            table: table.into(),
            keys: keys
                .into_iter()
                .map(|(p, e)| KeyPair {
                    probe: p.into(),
                    entity: e.into(),
                })
                .collect(),
            start: start.into(),
            end: end.into(),
            probe_time: probe_time.into(),
            lower: Edge::Inclusive,
            upper: Edge::Exclusive,
            null_bounds: JoinNullBound::Unbounded,
        }
    }

    /// Sets how each edge compares.
    #[must_use]
    pub fn edges(mut self, lower: Edge, upper: Edge) -> Self {
        self.lower = lower;
        self.upper = upper;
        self
    }

    /// Sets how the join reads `NULL` bounds.
    #[must_use]
    pub fn null_bounds(mut self, reading: JoinNullBound) -> Self {
        self.null_bounds = reading;
        self
    }

    /// Checks the structure: a table path, at least one key pair with valid names, two different
    /// bound columns that are not entity columns, and a probe time column.
    pub fn validate(&self) -> Result<(), TypedCheckError> {
        require_table("table", &self.table)?;
        if self.keys.is_empty() {
            return Err(invalid("keys", "at least one key pair is required"));
        }
        for k in &self.keys {
            require_column("keys", &k.probe)?;
            require_column("keys", &k.entity)?;
        }
        require_column("start", &self.start)?;
        require_column("end", &self.end)?;
        require_column("probe_time", &self.probe_time)?;
        if self.start == self.end {
            return Err(invalid("end", "start and end must be different columns"));
        }
        if self
            .keys
            .iter()
            .any(|k| k.entity == self.start || k.entity == self.end)
        {
            return Err(invalid(
                "keys",
                "a bound column must not be an entity column",
            ));
        }
        Ok(())
    }

    fn admissible(&self) -> bool {
        !(self.lower == Edge::Inclusive && self.upper == Edge::Inclusive)
    }

    /// The entity columns, when each is equated exactly once.
    fn entity_set(&self) -> Option<BTreeSet<&str>> {
        let set: BTreeSet<&str> = self.keys.iter().map(|k| k.entity.as_str()).collect();
        (set.len() == self.keys.len()).then_some(set)
    }

    /// True when `rule` checked the table, entity and bounds this join reads.
    fn checked_by(&self, rule: &PeriodOverlap) -> bool {
        let Some(entity) = self.entity_set() else {
            return false;
        };
        rule.validate().is_ok()
            && rule.table == self.table
            && rule.start == self.start
            && rule.end == self.end
            && rule.entity.len() == entity.len()
            && rule.entity.iter().all(|c| entity.contains(c.as_str()))
    }
}

/// A recorded run of a [`PeriodOverlap`] check. KumoSQL never runs checks: this is the caller's
/// record, and it is believed as recorded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverlapRun {
    /// The rule whose generated query ran.
    pub check: PeriodOverlap,
    /// `passed`: the query completed and returned zero rows. `failed`: it returned rows.
    /// `inconclusive`: it did not complete.
    pub result: ObservationResult,
    /// The snapshot the query read, or `None` for live data.
    pub snapshot: Option<SnapshotId>,
    /// When the query ran.
    pub observed_at: Timestamp,
}

impl OverlapRun {
    fn new(check: PeriodOverlap, result: ObservationResult, observed_at: Timestamp) -> Self {
        Self {
            check,
            result,
            snapshot: None,
            observed_at,
        }
    }

    /// A run of `check` on live data at `observed_at` that returned zero rows.
    pub fn passed(check: PeriodOverlap, observed_at: Timestamp) -> Self {
        Self::new(check, ObservationResult::Passed, observed_at)
    }

    /// A run that returned violation rows.
    pub fn failed(check: PeriodOverlap, observed_at: Timestamp) -> Self {
        Self::new(check, ObservationResult::Failed, observed_at)
    }

    /// A run that did not complete.
    pub fn inconclusive(check: PeriodOverlap, observed_at: Timestamp) -> Self {
        Self::new(check, ObservationResult::Inconclusive, observed_at)
    }

    /// Records the snapshot the run read.
    #[must_use]
    pub fn on_snapshot(mut self, snapshot: impl Into<SnapshotId>) -> Self {
        self.snapshot = Some(snapshot.into());
        self
    }
}

/// What the join reads, and the caller's clock.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AsOfContext {
    /// The snapshot the join reads, or `None` for live data.
    pub snapshot: Option<SnapshotId>,
    /// The caller's current time. The crate never reads a clock.
    pub now: Timestamp,
    /// Largest age of a live-data run, in seconds (ignored with a pinned snapshot). Not negative.
    pub max_age_seconds: i64,
}

impl AsOfContext {
    /// A join over live data at `now`, trusting runs up to [`DEFAULT_MAX_AGE_SECONDS`] old.
    pub fn live(now: Timestamp) -> Self {
        Self {
            snapshot: None,
            now,
            max_age_seconds: DEFAULT_MAX_AGE_SECONDS,
        }
    }

    /// A join over `snapshot`; only runs on that snapshot count.
    pub fn on_snapshot(snapshot: impl Into<SnapshotId>, now: Timestamp) -> Self {
        Self {
            snapshot: Some(snapshot.into()),
            now,
            max_age_seconds: DEFAULT_MAX_AGE_SECONDS,
        }
    }

    /// Sets the largest age of a live-data run.
    #[must_use]
    pub fn max_age_seconds(mut self, seconds: i64) -> Self {
        self.max_age_seconds = seconds;
        self
    }
}

/// The bound on matches per probe row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchBound {
    /// Every probe row matches at most one period row.
    AtMostOne,
    /// No conclusion: a probe row may match any number of period rows.
    Unknown,
}

/// Whether every probe row matches some period row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Coverage {
    /// Not established. Non-overlap never implies it: gaps, open ends read as no match, `NULL`
    /// probe times and unknown entities leave probe rows without a match.
    NotEstablished,
}

/// What an [`MatchBound::AtMostOne`] conclusion still rests on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AsOfAssumption {
    /// The live table was not changed between the run and the join.
    UnchangedSinceRun {
        /// When the admitted run read it.
        observed_at: Timestamp,
    },
}

/// Why the diagnosis withheld a conclusion or ignored a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasonCode {
    /// Both edges are inclusive; adjacent periods double-match the boundary time.
    ClosedInterval,
    /// The join equates some entity column more than once.
    RepeatedEntity,
    /// No run of the overlap check was supplied.
    NoEvidence,
    /// The run checked another table, bound columns or entity columns than the join reads, or an
    /// invalid rule.
    OtherRule,
    /// The run read another snapshot, or live data while the join reads a snapshot, or a snapshot
    /// while the join reads live data.
    DifferentSnapshot,
    /// A live-data run older than the context allows.
    Stale,
    /// A run recorded after the context's `now`.
    FromFuture,
    /// The run did not complete.
    Inconclusive,
    /// The run found violations.
    Failed,
    /// No applicable passing run remained.
    NoApplicablePass,
}

/// One reason, optionally about one run (its index in the supplied runs). Messages never contain
/// table names, column names or values.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reason {
    /// The reason.
    pub code: ReasonCode,
    /// The run it is about.
    pub run: Option<usize>,
    /// The reason in words.
    pub message: String,
}

/// The outcome of [`diagnose`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AsOfDiagnosis {
    /// The bound on matches per probe row.
    pub matches: MatchBound,
    /// Always [`Coverage::NotEstablished`]: no input of this diagnosis establishes coverage.
    pub coverage: Coverage,
    /// The index of the run the conclusion rests on.
    pub admitted_run: Option<usize>,
    /// What the conclusion still assumes.
    pub assumptions: Vec<AsOfAssumption>,
    /// Why runs were ignored or the conclusion withheld.
    pub reasons: Vec<Reason>,
    /// The Lean theorems of the argument when a conclusion is drawn; empty otherwise.
    pub model: Vec<String>,
}

impl AsOfDiagnosis {
    /// True when a `LEFT` as-of join returns exactly one row per probe row.
    pub fn left_join_preserves_probe_rows(&self) -> bool {
        self.matches == MatchBound::AtMostOne
    }
}

fn reason(code: ReasonCode, run: Option<usize>, message: &str) -> Reason {
    Reason {
        code,
        run,
        message: message.to_owned(),
    }
}

/// Diagnoses `join` against the recorded overlap-check `runs`.
///
/// # Errors
/// [`TypedCheckError::InvalidInput`] when [`AsOfJoin::validate`] fails or
/// [`AsOfContext::max_age_seconds`] is negative.
pub fn diagnose(
    join: &AsOfJoin,
    runs: &[OverlapRun],
    ctx: &AsOfContext,
) -> Result<AsOfDiagnosis, TypedCheckError> {
    join.validate()?;
    if ctx.max_age_seconds < 0 {
        return Err(invalid("max_age_seconds", "must not be negative"));
    }
    let mut reasons = Vec::new();
    let mut shape_ok = true;
    if !join.admissible() {
        shape_ok = false;
        reasons.push(reason(
            ReasonCode::ClosedInterval,
            None,
            "both edges are inclusive: adjacent periods both contain their shared boundary, so \
             a passing overlap check does not bound matches",
        ));
    }
    if join.entity_set().is_none() {
        shape_ok = false;
        reasons.push(reason(
            ReasonCode::RepeatedEntity,
            None,
            "an entity column is equated more than once; equate each checked entity column once",
        ));
    }
    if runs.is_empty() {
        reasons.push(reason(
            ReasonCode::NoEvidence,
            None,
            "no run of the overlap check was supplied",
        ));
    }

    let mut passes = Vec::new();
    let mut failed = false;
    for (i, run) in runs.iter().enumerate() {
        let at = Some(i);
        if !join.checked_by(&run.check) {
            reasons.push(reason(
                ReasonCode::OtherRule,
                at,
                "the run checked another table, other bound columns or other entity columns than \
                 the join equates",
            ));
            continue;
        }
        let about_other_data = match (&ctx.snapshot, &run.snapshot) {
            (Some(want), Some(got)) => want != got,
            (None, None) => false,
            _ => true,
        };
        if run.result == ObservationResult::Failed {
            // A failure only spares the conclusion when a pinned snapshot shows it read other data.
            if !(ctx.snapshot.is_some() && run.snapshot.is_some() && about_other_data) {
                failed = true;
                reasons.push(reason(
                    ReasonCode::Failed,
                    at,
                    "the overlap check found violations",
                ));
                continue;
            }
        }
        if about_other_data {
            reasons.push(reason(
                ReasonCode::DifferentSnapshot,
                at,
                "the run read other data than the join",
            ));
            continue;
        }
        match run.result {
            ObservationResult::Inconclusive => {
                reasons.push(reason(
                    ReasonCode::Inconclusive,
                    at,
                    "the run did not complete",
                ));
                continue;
            }
            ObservationResult::Failed => continue,
            ObservationResult::Passed => {}
        }
        if run.observed_at > ctx.now {
            reasons.push(reason(
                ReasonCode::FromFuture,
                at,
                "the run is recorded after the context's current time",
            ));
            continue;
        }
        if ctx.snapshot.is_none()
            && ctx.now.0.saturating_sub(run.observed_at.0) > ctx.max_age_seconds
        {
            reasons.push(reason(
                ReasonCode::Stale,
                at,
                "the live-data run is older than the context allows",
            ));
            continue;
        }
        passes.push(i);
    }

    // Prefer the newest qualifying pass (fewest unchanged seconds to assume).
    let chosen = passes
        .iter()
        .copied()
        .max_by_key(|&i| (runs[i].observed_at, std::cmp::Reverse(i)));
    if chosen.is_none() && !runs.is_empty() && !failed {
        reasons.push(reason(
            ReasonCode::NoApplicablePass,
            None,
            "no applicable passing run of the overlap check",
        ));
    }
    let admitted = chosen.filter(|_| shape_ok && !failed);
    let (matches, assumptions, model) = match admitted {
        Some(i) => {
            let assumptions = if ctx.snapshot.is_none() {
                vec![AsOfAssumption::UnchangedSinceRun {
                    observed_at: runs[i].observed_at,
                }]
            } else {
                Vec::new()
            };
            (
                MatchBound::AtMostOne,
                assumptions,
                MODEL.iter().map(|m| (*m).to_owned()).collect(),
            )
        }
        None => (MatchBound::Unknown, Vec::new(), Vec::new()),
    };
    Ok(AsOfDiagnosis {
        matches,
        coverage: Coverage::NotEstablished,
        admitted_run: admitted,
        assumptions,
        reasons,
        model,
    })
}

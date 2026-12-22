//! The data model of a metric proof: plain, serializable data.

use std::collections::BTreeMap;
use std::time::Duration;

use kumosql_analysis::metrics::{ColumnRef, DifferenceKind, MetricDefinitionOptions, MetricDiff};
use kumosql_prover::{NumericTolerance, SearchConfig, SnapshotPin, VerdictReason};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The schema id of the JSON document.
pub const METRIC_PROOF_SCHEMA: &str = "kumosql/metric-proof/v1";

/// How many keys the gap SQL lists by default.
pub const DEFAULT_TOP: usize = 10;

/// The upper bound on how many keys the gap SQL lists.
pub const MAX_TOP: usize = 10_000;

/// What to assume and how to write the SQL. The default assumes nothing beyond the project.
#[derive(Debug, Clone, Default)]
pub struct MetricProofOptions {
    /// Grains somebody declares (see [`kumosql_analysis::metrics::metric_definition`]).
    pub definition: MetricDefinitionOptions,
    /// How the gap and attribution SQL is written.
    pub gap: GapOptions,
    /// Stop each prover call after this long (`None`: no limit). A call cut short is `unknown`.
    pub timeout: Option<Duration>,
    /// How hard the counterexample search tries.
    pub search: SearchConfig,
}

/// How the SQL that sizes the gap is written. The SQL is never executed.
#[derive(Debug, Clone, PartialEq)]
pub struct GapOptions {
    /// Two values agree when they are within this tolerance (finite numbers only). `None`:
    /// values agree only when they are equal.
    pub tolerance: Option<NumericTolerance>,
    /// Read every base table `FOR SYSTEM_TIME AS OF` one shared timestamp, so concurrent loads
    /// cannot make the sides differ.
    pub snapshot: Option<SnapshotPin>,
    /// How many keys the top-N query lists.
    pub top: usize,
}

impl Default for GapOptions {
    fn default() -> Self {
        GapOptions {
            tolerance: None,
            snapshot: None,
            top: DEFAULT_TOP,
        }
    }
}

/// One shared grain key. `name` is the column the SQL gives it on both sides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrainKey {
    pub name: String,
    /// The source meaning both sides' keys resolve to (`col:proj.raw.orders.order_date`).
    pub meaning: String,
    /// The output column of the left model that carries the meaning.
    pub left_column: String,
    /// The output column of the right model that carries the meaning.
    pub right_column: String,
}

/// Why two metrics cannot be compared at one grain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotComparableKind {
    /// A definition could not be read, or one side's grain is unknown.
    UnresolvedDefinition,
    /// A key of the shared grain is not an output column of the model.
    KeyNotInOutput,
    /// Neither key set contains the other.
    IncomparableKeys,
    /// The finer side cannot be summed up to the coarser grain (`AVG`, `COUNT DISTINCT`, a ratio,
    /// a rounded or shifted value).
    NotAdditive,
}

/// The grain two metrics are compared at.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "relation", rename_all = "snake_case")]
pub enum SharedGrain {
    /// The same keys: compared as they are.
    Same { keys: Vec<GrainKey> },
    /// The left side has all of the right side's keys and more: the left value is summed (or
    /// minimized, maximized) up to the right side's keys.
    LeftRollsUpToRight { keys: Vec<GrainKey> },
    /// The mirror of `left_rolls_up_to_right`.
    RightRollsUpToLeft { keys: Vec<GrainKey> },
    /// No shared grain; nothing is compared.
    NotComparable {
        kind: NotComparableKind,
        reason: VerdictReason,
    },
}

impl SharedGrain {
    /// The shared keys, empty for a scalar comparison or when not comparable.
    pub fn keys(&self) -> &[GrainKey] {
        match self {
            SharedGrain::Same { keys }
            | SharedGrain::LeftRollsUpToRight { keys }
            | SharedGrain::RightRollsUpToLeft { keys } => keys,
            SharedGrain::NotComparable { .. } => &[],
        }
    }

    pub fn comparable(&self) -> bool {
        !matches!(self, SharedGrain::NotComparable { .. })
    }
}

/// A fact a verdict rests on, with where it comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsedFact {
    /// The premise as the prover states it (`proj.raw.orders.status is NOT NULL (declared)`).
    pub statement: String,
    /// Where the fact is declared: an assertion (`file:line`), or the project's schema and
    /// declarations.
    pub origins: Vec<String>,
}

/// What was decided about the pair.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MetricVerdict {
    /// The prover proved the two metric queries return the same rows at the shared grain, under
    /// the listed facts and assumptions. Nothing else is claimed: not that the facts hold in the
    /// data, and not that the two definitions are written alike. Both sides naming one column
    /// of one model is also `equivalent` (method `identical`), with or without a shared grain.
    Equivalent {
        /// The declared facts the proof used (a subset of `assumptions` that has a source).
        facts: Vec<UsedFact>,
        /// Every premise and modeling assumption the proof lists.
        assumptions: Vec<String>,
        /// How the prover got there.
        method: Option<String>,
    },
    /// A verified counterexample: source rows, within the declared constraints, on which the
    /// two metrics differ. It is in `counterexample`.
    Different { summary: String },
    /// Not proven equal and no counterexample found. Not "equal": the pair stays open.
    Unknown {
        reason: VerdictReason,
        /// The prover's own words.
        detail: String,
        /// When a search ran and found no counterexample, why that settles nothing.
        #[serde(skip_serializing_if = "Option::is_none")]
        no_counterexample: Option<VerdictReason>,
    },
}

impl MetricVerdict {
    pub fn name(&self) -> &'static str {
        match self {
            MetricVerdict::Equivalent { .. } => "equivalent",
            MetricVerdict::Different { .. } => "different",
            MetricVerdict::Unknown { .. } => "unknown",
        }
    }
}

/// A difference of the diff that project facts make vacuous.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VacuousDifference {
    /// The index into `diff.differences`.
    pub difference: usize,
    pub kind: DifferenceKind,
    /// The facts the proof of vacuity used (empty when it needs none).
    pub facts: Vec<UsedFact>,
    pub explanation: String,
}

/// The value of both metrics at one shared grain key of a counterexample.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeyValues {
    /// The key values, in the order of the grain's keys.
    pub key: Vec<Value>,
    /// The left value; omitted when the left query has no row for the key. `null` is a NULL
    /// value.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub left: Option<Value>,
    /// The right value, likewise.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub right: Option<Value>,
    pub differs: bool,
}

/// A value that is in the document: `null` stays a NULL value rather than reading as omitted.
fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

/// One table of a counterexample.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CounterexampleTable {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

/// Source rows on which the two metrics differ, within the declared constraints.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricCounterexample {
    /// Source table (`project.dataset.table`) to its rows.
    pub tables: BTreeMap<String, CounterexampleTable>,
    /// Both metric values per shared grain key, sorted by key.
    pub values: Vec<KeyValues>,
    /// The tables hold only the columns the queries read (no schema listed the rest).
    pub inferred_columns: bool,
    /// How it was checked: both queries were evaluated on exactly these rows, and the declared
    /// constraints (keys, NOT NULL, row conditions) hold in them.
    pub checked: String,
}

/// The read-only SQL that sizes the gap over the real tables. Never executed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GapSql {
    /// One row: keys compared, keys on one side only, keys that differ, their share, the largest
    /// and the total absolute difference.
    pub summary: String,
    /// The top keys by absolute difference, both values and the absolute and relative
    /// difference (a key present on one side only ranks by the size of its value).
    pub top_keys: String,
    /// What the SQL reads and assumes, in words.
    pub notes: Vec<String>,
}

/// Which side of the pair an adjustment is made to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdjustedSide {
    Left,
    Right,
}

/// Why a difference could not be turned off by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttributionBlock {
    /// The metric is a ratio; its parts are not rebuilt.
    Ratio,
    /// The metric reads more than one table (a join), or is not an aggregate over one.
    NotOneTable,
    /// The definition has parts that could not be read.
    Unresolved,
    /// The grain or a condition is not over plain source columns.
    NotPlainColumns,
    /// The change is not one a rebuilt query can make alone (for example removing a rounding).
    NotNeutralizable,
    /// No shared grain.
    NoSharedGrain,
    /// The generated SQL did not pass the read-only check or is too long.
    SqlRefused,
}

/// A query that turns off one difference and compares the adjusted metric with the other side.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttributionQuery {
    /// The index into `diff.differences` of the difference this query neutralizes.
    pub difference: usize,
    pub kind: DifferenceKind,
    /// The difference, in words.
    pub neutralizes: String,
    /// The side the change is made to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adjusted_side: Option<AdjustedSide>,
    /// What the adjusted side does differently, in words.
    pub adjustment: String,
    /// Two rows: the unchanged comparison (`baseline`) and the adjusted one, in the columns of
    /// the gap summary. `None` when the difference cannot be neutralized (see `blocked`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sql: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked: Option<BlockedAttribution>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BlockedAttribution {
    pub kind: AttributionBlock,
    pub reason: VerdictReason,
}

/// The result of [`prove_metric_pair`](super::prove_metric_pair).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricProof {
    pub left: ColumnRef,
    pub right: ColumnRef,
    pub grain: SharedGrain,
    pub verdict: MetricVerdict,
    /// The logic diff of the two definitions, as `metric-diff` prints it, with no assumptions
    /// about the data.
    pub diff: MetricDiff,
    /// The entries of `diff` that project facts make vacuous, each with the facts used. Only a
    /// proof marks an entry.
    pub vacuous: Vec<VacuousDifference>,
    /// Present when the verdict is `different`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counterexample: Option<MetricCounterexample>,
    /// Present when the metrics share a grain and both models can be read as tables.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gap_sql: Option<GapSql>,
    /// Why there is no `gap_sql`, when there is none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gap_sql_unavailable: Option<VerdictReason>,
    /// One entry per difference of the diff that can be turned off alone.
    pub attribution: Vec<AttributionQuery>,
    /// Facts the project declares that the proof could not use, and why. Context, never evidence.
    pub withheld_facts: Vec<String>,
}

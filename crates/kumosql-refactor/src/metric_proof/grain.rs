//! The grain two metrics are compared at: the same keys, or one side's keys a strict subset of
//! the other's, with the finer side summed up only when that is valid.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_analysis::metrics::{AggregateFunction, MetricDefinition, MetricGrain};
use kumosql_pipeline::table_profile::{normal_meaning, TableProfile};
use kumosql_prover::{Resolution, ResolutionKind, UnknownReasonCode, VerdictReason};

use super::types::{GrainKey, NotComparableKind, SharedGrain};

/// How a finer metric is brought up to a coarser grain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Roll {
    /// `SUM` of the finer values (a `SUM`; and a `COUNT`, with no group counted as 0).
    Sum,
    Count,
    Min,
    Max,
}

impl Roll {
    /// The aggregate over the finer values, `value` being their column.
    pub fn sql(self, value: &str) -> String {
        match self {
            Roll::Sum => format!("SUM({value})"),
            Roll::Count => format!("COALESCE(SUM({value}), 0)"),
            Roll::Min => format!("MIN({value})"),
            Roll::Max => format!("MAX({value})"),
        }
    }
}

/// One shared key and the output column that carries it on each side.
#[derive(Debug, Clone)]
pub(crate) struct PlannedKey {
    pub meaning: String,
    pub left: String,
    pub right: String,
}

#[derive(Debug, Clone)]
pub(crate) enum GrainPlan {
    Comparable {
        relation: Relation,
        keys: Vec<PlannedKey>,
        /// How the left value is brought to the shared keys; `None` when it already is there.
        left_roll: Option<Roll>,
        right_roll: Option<Roll>,
    },
    Not {
        kind: NotComparableKind,
        reason: VerdictReason,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Relation {
    Same,
    LeftFiner,
    RightFiner,
}

pub(crate) fn typed(
    code: UnknownReasonCode,
    kind: ResolutionKind,
    scope: &str,
    detail: impl Into<String>,
) -> VerdictReason {
    VerdictReason::new(
        code,
        scope,
        Resolution {
            kind,
            detail: detail.into(),
            rule_family: None,
        },
    )
}

fn not_comparable(
    kind: NotComparableKind,
    code: UnknownReasonCode,
    resolution: ResolutionKind,
    detail: impl Into<String>,
) -> GrainPlan {
    GrainPlan::Not {
        kind,
        reason: typed(code, resolution, resolution_scope(kind), detail),
    }
}

fn resolution_scope(kind: NotComparableKind) -> &'static str {
    match kind {
        NotComparableKind::UnresolvedDefinition => "metric definition: grain",
        NotComparableKind::KeyNotInOutput => "metric definition: grain keys",
        NotComparableKind::IncomparableKeys => "metric comparison: grain",
        NotComparableKind::NotAdditive => "metric comparison: roll-up",
    }
}

/// The keys of a definition's grain: `None` when unknown.
fn grain_keys(def: &MetricDefinition) -> Result<BTreeSet<String>, String> {
    match &def.grain {
        MetricGrain::Table => Ok(BTreeSet::new()),
        MetricGrain::Keys(keys) => Ok(keys.iter().cloned().collect()),
        MetricGrain::Unknown(reason) => Err(reason.clone()),
    }
}

/// Output column by normalized meaning, from the model's table profile (the first column by name
/// when two carry the same meaning).
pub(crate) fn outputs(profile: Option<&TableProfile>) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    let Some(profile) = profile else { return out };
    let mut attributes: Vec<_> = profile.attributes.iter().filter(|a| a.is_known()).collect();
    attributes.sort_by(|a, b| a.column.cmp(&b.column));
    for attribute in attributes {
        if let Some(meaning) = &attribute.meaning {
            let normal = normal_meaning(Some(meaning)).unwrap_or_else(|| meaning.clone());
            out.entry(normal)
                .or_insert_with(|| attribute.column.clone());
        }
    }
    out
}

/// How `def` can be summed up to a coarser grain, or why it cannot.
pub(crate) fn roll_of(def: &MetricDefinition) -> Result<Roll, String> {
    if def.ratio.is_some() {
        return Err(
            "a ratio cannot be summed up: the sum of ratios is not the ratio of sums".into(),
        );
    }
    let Some(aggregate) = &def.aggregate else {
        return Err("it is not an aggregate, so its rows cannot be combined".into());
    };
    if aggregate.distinct {
        return Err(
            "a distinct count cannot be summed up: a value in two groups would be counted twice"
                .into(),
        );
    }
    if def.scale.offset != "0" || def.scale.rounding.is_some() {
        return Err(
            "its value is shifted or rounded after aggregating, which does not survive summing"
                .into(),
        );
    }
    match aggregate.function {
        AggregateFunction::Sum => Ok(Roll::Sum),
        AggregateFunction::Count => Ok(Roll::Count),
        AggregateFunction::Min if def.scale.multiplier == "1" => Ok(Roll::Min),
        AggregateFunction::Max if def.scale.multiplier == "1" => Ok(Roll::Max),
        AggregateFunction::Min | AggregateFunction::Max => {
            Err("a scaled MIN or MAX is not rolled up".into())
        }
        AggregateFunction::Avg => {
            Err("an average cannot be summed up: it needs the counts behind it".into())
        }
        _ => Err("this aggregate has no exact roll-up".into()),
    }
}

/// Decide the shared grain of two metrics, and how each side reaches it.
pub(crate) fn plan(
    left: &MetricDefinition,
    right: &MetricDefinition,
    left_outputs: &BTreeMap<String, String>,
    right_outputs: &BTreeMap<String, String>,
) -> GrainPlan {
    let (kl, kr) = match (grain_keys(left), grain_keys(right)) {
        (Ok(l), Ok(r)) => (l, r),
        (l, r) => {
            let which = match (&l, &r) {
                (Err(_), Err(_)) => "both grains are",
                (Err(_), _) => "the left grain is",
                _ => "the right grain is",
            };
            let why = l.err().or(r.err()).unwrap_or_default();
            return not_comparable(
                NotComparableKind::UnresolvedDefinition,
                UnknownReasonCode::MissingDeclaration,
                ResolutionKind::Declaration,
                format!("{which} unknown ({why}); declare it (--assume-grain) or select the keys"),
            );
        }
    };
    let (relation, shared): (Relation, &BTreeSet<String>) = if kl == kr {
        (Relation::Same, &kl)
    } else if kl.is_superset(&kr) {
        (Relation::LeftFiner, &kr)
    } else if kr.is_superset(&kl) {
        (Relation::RightFiner, &kl)
    } else {
        return not_comparable(
            NotComparableKind::IncomparableKeys,
            UnknownReasonCode::InvalidRequest,
            ResolutionKind::ReviseInput,
            "neither grain's keys contain the other's, so there is no grain both can be compared at",
        );
    };
    let (mut left_roll, mut right_roll) = (None, None);
    match relation {
        Relation::Same => {}
        Relation::LeftFiner => match roll_of(left) {
            Ok(r) => left_roll = Some(r),
            Err(why) => return not_additive("left", &why),
        },
        Relation::RightFiner => match roll_of(right) {
            Ok(r) => right_roll = Some(r),
            Err(why) => return not_additive("right", &why),
        },
    }
    let mut keys = Vec::new();
    for meaning in shared {
        let (Some(l), Some(r)) = (left_outputs.get(meaning), right_outputs.get(meaning)) else {
            let side = if left_outputs.contains_key(meaning) {
                "right"
            } else {
                "left"
            };
            return not_comparable(
                NotComparableKind::KeyNotInOutput,
                UnknownReasonCode::InvalidRequest,
                ResolutionKind::ReviseInput,
                format!(
                    "the {side} model does not select a column with the meaning of the grain key {meaning}, so the two cannot be joined on it"
                ),
            );
        };
        keys.push(PlannedKey {
            meaning: meaning.clone(),
            left: l.clone(),
            right: r.clone(),
        });
    }
    GrainPlan::Comparable {
        relation,
        keys,
        left_roll,
        right_roll,
    }
}

fn not_additive(side: &str, why: &str) -> GrainPlan {
    not_comparable(
        NotComparableKind::NotAdditive,
        UnknownReasonCode::InvalidRequest,
        ResolutionKind::ReviseInput,
        format!(
            "the {side} metric is at a finer grain and {why}; compare the two at the same grain"
        ),
    )
}

impl GrainPlan {
    pub fn shared(&self) -> SharedGrain {
        match self {
            GrainPlan::Not { kind, reason } => SharedGrain::NotComparable {
                kind: *kind,
                reason: reason.clone(),
            },
            GrainPlan::Comparable { relation, keys, .. } => {
                let keys: Vec<GrainKey> = keys
                    .iter()
                    .enumerate()
                    .map(|(i, k)| GrainKey {
                        name: key_name(i),
                        meaning: k.meaning.clone(),
                        left_column: k.left.clone(),
                        right_column: k.right.clone(),
                    })
                    .collect();
                match relation {
                    Relation::Same => SharedGrain::Same { keys },
                    Relation::LeftFiner => SharedGrain::LeftRollsUpToRight { keys },
                    Relation::RightFiner => SharedGrain::RightRollsUpToLeft { keys },
                }
            }
        }
    }
}

/// The name a shared key has in the generated SQL.
pub(crate) fn key_name(index: usize) -> String {
    format!("key_{}", index + 1)
}

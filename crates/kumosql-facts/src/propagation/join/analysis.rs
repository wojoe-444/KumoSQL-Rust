//! What a join does to each input, from the facts that hold about the inputs.
//!
//! [`JoinAnalysis`] is a pure function of a [`JoinStep`] and the facts about its two input
//! relations. For each input it reports
//!
//! * **match bounds**: the lower and upper number of rows of the *other* input each row matches
//!   **under the actual `ON` condition** ([`MatchBounds`], [`Cardinality`]);
//! * whether its rows can be **dropped**, **duplicated** or **null-extended** by the join, and
//!   the facts each answer rests on ([`Finding`]);
//! * which of its unique keys survive as keys of the output ([`KeyGrain`]).
//!
//! Every positive answer names the exact input facts that justify it; every negative answer
//! names the first fact whose presence would change it ([`Missing`]). The same analysis drives
//! [`JoinRule`](crate::propagation::JoinRule), so what the query API says and what the graph
//! records cannot disagree.
//!
//! # Soundness boundaries
//!
//! * **Both sides.** Coverage of the left input says nothing about the right one, and
//!   uniqueness of the right input is what prevents *left* fanout. They are separate bounds.
//! * **The actual predicate.** A guarantee is used only if its columns are exactly the join's
//!   equated columns (or a superset the join does not test), the parent scope contains every
//!   `ON` conjunct that restricts the matched side, and no unmodeled residual can fail. A
//!   residual never defeats an *at most one* bound, always defeats an *at least one* bound.
//! * **NULL.** `=` matches nothing on `NULL`. A `MATCH SIMPLE` (SQL-matching) inclusion exempts
//!   child tuples that contain `NULL`, so coverage also needs the child columns to be non-null
//!   in the covered rows.
//! * **Inclusion is not uniqueness; mutual inclusion is not uniqueness.** Only a unique fact on
//!   the matched side bounds fanout. A shared spine does not imply coverage between two inputs:
//!   only an inclusion fact from one input into the other does, and none is composed.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::fact::{
    Fact, InclusionFact, InclusionMultiplicity, Matching, NotNullFact, RowPredicateFact, Scope,
    UniqueFact, UnknownHandling,
};
use crate::ident::{Column, FactId, Relation};
use crate::predicate::Predicate;
use crate::propagation::nullability::non_null_when_true;
use crate::propagation::remap::{conjunction, conjuncts, ColumnMap};
use crate::propagation::rule::InputFact;
use crate::propagation::step::{ColumnSource, JoinKind, JoinStep};

use super::conclude::{conclude, Conclusions};

/// One input of a join.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    /// [`JoinStep::left`].
    Left,
    /// [`JoinStep::right`].
    Right,
}

impl Side {
    /// The other input.
    pub fn other(self) -> Side {
        match self {
            Side::Left => Side::Right,
            Side::Right => Side::Left,
        }
    }

    /// A stable snake_case name.
    pub fn name(self) -> &'static str {
        match self {
            Side::Left => "left",
            Side::Right => "right",
        }
    }

    pub(crate) fn index(self) -> usize {
        match self {
            Side::Left => 0,
            Side::Right => 1,
        }
    }
}

impl fmt::Display for Side {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Why a guarantee is not established. `#[non_exhaustive]`: new kinds are additive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum MissingKind {
    /// The join condition has no `=` between the inputs, so no key guarantee can speak about it
    /// (a cross join, or only inequality conditions). No fact can discharge this.
    NoEquiKey,
    /// The join condition has a part this crate does not model (a residual that may read both
    /// sides). It can fail for any row, so no coverage can be claimed. No fact can discharge
    /// this.
    UnmodeledCondition,
    /// No inclusion fact from this input into the other on the join key.
    Inclusion,
    /// An inclusion exists but its parent scope does not contain every `ON` conjunct that
    /// restricts the matched rows (coverage against all customers is not coverage against the
    /// active ones).
    InclusionScope,
    /// The child columns of the inclusion may be `NULL`, and `=` never matches `NULL`.
    NotNull,
    /// A condition of the covered rows (the child scope or an `ON` conjunct over this input
    /// alone) is not guaranteed for every row, so coverage holds only for the rows that meet it.
    RowCondition,
    /// The other input is not known to be unique on the join key.
    Unique,
    /// A unique fact on the join key exists but is scoped to rows the join does not restrict to.
    UniqueScope,
    /// A cross join drops every row of one input when the other is empty, and no fact states
    /// non-emptiness. No fact in this vocabulary can discharge this.
    MayBeEmpty,
}

impl MissingKind {
    /// A stable snake_case code.
    pub fn code(self) -> &'static str {
        match self {
            MissingKind::NoEquiKey => "no_equi_key",
            MissingKind::UnmodeledCondition => "unmodeled_condition",
            MissingKind::Inclusion => "inclusion",
            MissingKind::InclusionScope => "inclusion_scope",
            MissingKind::NotNull => "not_null",
            MissingKind::RowCondition => "row_condition",
            MissingKind::Unique => "unique",
            MissingKind::UniqueScope => "unique_scope",
            MissingKind::MayBeEmpty => "may_be_empty",
        }
    }
}

/// The first premise that would make a guarantee hold.
///
/// `fact` is a concrete, well-formed fact that, **if it held and were added to the graph**,
/// discharges this step of the analysis (re-running the analysis may then report the next
/// missing premise). It is a suggestion, never an assumption: nothing is adopted. `None` for
/// the kinds no fact can discharge ([`MissingKind::NoEquiKey`],
/// [`MissingKind::UnmodeledCondition`], [`MissingKind::MayBeEmpty`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Missing {
    /// The class of premise.
    pub kind: MissingKind,
    /// The suggested fact.
    pub fact: Option<Box<Fact>>,
    /// Structure-only explanation (names of relations and columns, never data).
    pub detail: String,
}

impl fmt::Display for Missing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind.code(), self.detail)?;
        if let Some(fact) = &self.fact {
            write!(f, " (would be discharged by: {fact})")?;
        }
        Ok(())
    }
}

/// A lower bound on the number of matches each row of one input has in the other.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "bound", rename_all = "snake_case")]
pub enum LowerBound {
    /// No guarantee: a row may have no match.
    Zero {
        /// The first premise that would improve this.
        missing: Missing,
    },
    /// Only rows for which `filter` is `TRUE` are guaranteed a match.
    Scoped {
        /// The rows covered (a predicate over this input's own columns).
        filter: Predicate,
        /// The facts the guarantee rests on.
        support: Vec<FactId>,
        /// What would extend the guarantee to every row.
        missing: Missing,
    },
    /// Every row has at least one match.
    AtLeastOne {
        /// The facts the guarantee rests on.
        support: Vec<FactId>,
    },
}

/// An upper bound on the number of matches each row of one input has in the other.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "bound", rename_all = "snake_case")]
pub enum UpperBound {
    /// No bound: the other input is not known to be unique on the join key (fanout).
    Unbounded {
        /// The first premise that would bound it.
        missing: Missing,
    },
    /// Every row has at most one match.
    AtMostOne {
        /// The facts the guarantee rests on.
        support: Vec<FactId>,
    },
}

/// The class of a pair of bounds, per row of one input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cardinality {
    /// At most one match, possibly none.
    ZeroOrOne,
    /// Exactly one match.
    ExactlyOne,
    /// At least one match, possibly many.
    OneOrMore,
    /// Nothing is known: zero, one or many.
    Unknown,
}

impl Cardinality {
    /// A stable snake_case name.
    pub fn name(self) -> &'static str {
        match self {
            Cardinality::ZeroOrOne => "zero_or_one",
            Cardinality::ExactlyOne => "exactly_one",
            Cardinality::OneOrMore => "one_or_more",
            Cardinality::Unknown => "unknown",
        }
    }
}

/// Lower and upper match counts of one input, reported separately.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchBounds {
    /// How few matches a row has.
    pub lower: LowerBound,
    /// How many matches a row has at most.
    pub upper: UpperBound,
}

impl MatchBounds {
    /// The class of the bounds. A [`LowerBound::Scoped`] guarantee does not cover every row, so
    /// it counts as no lower bound here.
    pub fn cardinality(&self) -> Cardinality {
        let at_least_one = matches!(self.lower, LowerBound::AtLeastOne { .. });
        let at_most_one = matches!(self.upper, UpperBound::AtMostOne { .. });
        match (at_least_one, at_most_one) {
            (true, true) => Cardinality::ExactlyOne,
            (true, false) => Cardinality::OneOrMore,
            (false, true) => Cardinality::ZeroOrOne,
            (false, false) => Cardinality::Unknown,
        }
    }
}

/// Whether an input's columns can be `NULL` in output rows that carry no row of this input.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "extension", rename_all = "snake_case")]
pub enum Extension {
    /// Never. `support` is empty when the join kind guarantees it, and holds the coverage facts
    /// when an outer join collapses to an inner join.
    Never {
        /// The facts the guarantee rests on.
        support: Vec<FactId>,
    },
    /// Some output rows have only `NULL` in this input's columns.
    Possible {
        /// The first premise that would rule it out, when a fact can.
        missing: Option<Missing>,
    },
}

/// The answer to one question about a join, with its evidence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    /// Whether the property holds.
    pub holds: bool,
    /// The exact input facts it rests on. Empty when the join kind alone guarantees it (or when
    /// it does not hold).
    pub support: Vec<FactId>,
    /// When it does not hold: the first premise that would make it hold.
    pub missing: Option<Missing>,
    /// A structure-only sentence.
    pub summary: String,
}

/// One unique key of an input and whether it is still a key of the output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyGrain {
    /// The unique fact.
    pub fact: FactId,
    /// The key columns of the input.
    pub key: Vec<Column>,
    /// The scope the key is unique within, over input columns.
    pub scope: Scope,
    /// The matching of the unique fact.
    pub matching: Matching,
    /// The key columns in the output, when every one is selected unchanged.
    pub output_key: Option<Vec<Column>>,
    /// Whether the key is a key of the output.
    pub finding: Finding,
}

/// Per-input results.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideAnalysis {
    /// Which input.
    pub side: Side,
    /// Its relation.
    pub relation: Relation,
    /// False for the right input of a semi or anti join: it contributes no columns.
    pub appears_in_output: bool,
    /// True when the join kind alone keeps every row of this input (the preserved side of an
    /// outer join).
    pub preserved_by_kind: bool,
    /// How many rows of the other input each row of this input matches.
    pub matches: MatchBounds,
    /// Whether output rows can carry `NULL`s instead of a row of this input.
    pub extension: Extension,
    /// When each row of this input occurs at most once in the output: the facts that say so
    /// (empty when the join kind does), or `None`.
    pub(crate) at_most_once: Option<Vec<FactId>>,
}

/// The analysis of one join. See the module documentation.
#[derive(Clone, Debug)]
pub struct JoinAnalysis {
    pub(crate) step: JoinStep,
    pub(crate) facts: Vec<InputFact>,
    pub(crate) sides: [SideAnalysis; 2],
    pub(crate) maps: [ColumnMap; 2],
    pub(crate) pools: [Pool; 2],
    pub(crate) matched_only: bool,
}

/// Conjuncts known to hold for **every** row of a relation, with the fact that says so.
#[derive(Clone, Debug, Default)]
pub(crate) struct Pool {
    entries: Vec<(Predicate, FactId)>,
}

impl Pool {
    fn build(facts: &[InputFact], relation: &Relation) -> Pool {
        let mut entries = Vec::new();
        for f in facts {
            match &f.fact {
                Fact::RowPredicate(rp)
                    if rp.scope.relation == *relation
                        && rp.scope.filter.is_always()
                        && rp.unknown == UnknownHandling::Violates =>
                {
                    for c in conjuncts(&rp.predicate) {
                        entries.push((c, f.id.clone()));
                    }
                    for column in non_null_when_true(&rp.predicate) {
                        entries.push((not_null_predicate(&column), f.id.clone()));
                    }
                }
                Fact::NotNull(nn)
                    if nn.scope.relation == *relation && nn.scope.filter.is_always() =>
                {
                    entries.push((not_null_predicate(&nn.column), f.id.clone()));
                }
                _ => {}
            }
        }
        Pool { entries }
    }

    pub(crate) fn lookup(&self, conjunct: &Predicate) -> Option<&FactId> {
        self.entries
            .iter()
            .find(|(c, _)| c == conjunct)
            .map(|(_, id)| id)
    }
}

fn not_null_predicate(column: &Column) -> Predicate {
    Predicate::is_not_null(crate::predicate::col(column.clone())).normalized()
}

/// A candidate that failed, ranked so the closest failure is reported.
struct Near {
    rank: u8,
    missing: Missing,
}

impl JoinAnalysis {
    /// Analyzes `step` given `facts`, the facts about its two input relations. Facts about
    /// other relations are ignored. Pure: nothing is recorded anywhere.
    pub fn new(step: &JoinStep, facts: &[InputFact]) -> JoinAnalysis {
        // Facts that already mention the output are this join's own conclusions (from an earlier
        // run); they are not premises about its inputs.
        let relevant: Vec<InputFact> = facts
            .iter()
            .filter(|f| {
                let relations = f.fact.relations();
                relations
                    .iter()
                    .any(|r| **r == step.left.relation || **r == step.right.relation)
                    && !relations.iter().any(|r| **r == step.output)
            })
            .cloned()
            .collect();
        let maps = [
            ColumnMap::from_bindings(&step.left.columns),
            ColumnMap::from_bindings(&step.right.columns),
        ];
        let pools = [
            Pool::build(&relevant, &step.left.relation),
            Pool::build(&relevant, &step.right.relation),
        ];
        let mut me = JoinAnalysis {
            step: step.clone(),
            facts: relevant,
            sides: [
                placeholder(Side::Left, step),
                placeholder(Side::Right, step),
            ],
            maps,
            pools,
            matched_only: false,
        };
        let bounds = [
            MatchBounds {
                lower: me.lower(Side::Left),
                upper: me.upper(Side::Left),
            },
            MatchBounds {
                lower: me.lower(Side::Right),
                upper: me.upper(Side::Right),
            },
        ];
        let [lb, rb] = bounds;
        me.sides[0].matches = lb;
        me.sides[1].matches = rb;
        for side in [Side::Left, Side::Right] {
            let ext = me.extension(side);
            let amo = me.at_most_once(side);
            let s = &mut me.sides[side.index()];
            s.extension = ext;
            s.at_most_once = amo;
        }
        me.matched_only = matches!(
            step.kind,
            JoinKind::Inner | JoinKind::Left | JoinKind::Right | JoinKind::Full | JoinKind::Semi
        ) && me
            .sides
            .iter()
            .all(|s| matches!(s.extension, Extension::Never { .. }));
        me
    }

    /// Analyzes `step` against every fact of `graph` that mentions one of its inputs.
    pub fn from_graph(step: &JoinStep, graph: &crate::graph::FactGraph) -> JoinAnalysis {
        let facts: Vec<InputFact> = graph
            .ids()
            .filter_map(|id| {
                graph.fact(id).map(|fact| InputFact {
                    id: id.clone(),
                    fact: fact.clone(),
                })
            })
            .collect();
        JoinAnalysis::new(step, &facts)
    }

    /// The step analyzed.
    pub fn step(&self) -> &JoinStep {
        &self.step
    }

    /// The result for one input.
    pub fn side(&self, side: Side) -> &SideAnalysis {
        &self.sides[side.index()]
    }

    /// Lower and upper match counts of `side`'s rows in the other input.
    pub fn matches(&self, side: Side) -> &MatchBounds {
        &self.side(side).matches
    }

    /// The class of `side`'s match bounds: zero-or-one, exactly one, one-or-more or unknown.
    pub fn cardinality(&self, side: Side) -> Cardinality {
        self.matches(side).cardinality()
    }

    /// True when every output row is a matched pair (or, for a semi join, a matched left row):
    /// no output row carries `NULL`s in place of an input row.
    pub fn is_effectively_inner(&self) -> bool {
        self.matched_only
    }

    /// Does the join keep **every** row of `side`? (Can it drop rows?)
    ///
    /// Holds for the preserved side of an outer join, and for an input whose every row is
    /// guaranteed a match (**coverage**). Otherwise names the first missing premise, in this
    /// order: the join key, a modeled condition, the inclusion, its parent scope, non-null child
    /// columns, row conditions.
    pub fn preserves_rows(&self, side: Side) -> Finding {
        let s = self.side(side);
        let name = &s.relation;
        if !s.appears_in_output {
            return Finding {
                holds: false,
                support: Vec::new(),
                missing: None,
                summary: format!(
                    "rows of `{name}` are not output: the {} input of a {} join supplies no columns",
                    side.name(),
                    self.step.kind.name()
                ),
            };
        }
        if s.preserved_by_kind {
            return Finding {
                holds: true,
                support: Vec::new(),
                missing: None,
                summary: format!(
                    "every row of `{name}` is kept: it is the preserved side of a {} join",
                    self.step.kind.name()
                ),
            };
        }
        if self.step.kind == JoinKind::Anti {
            return Finding {
                holds: false,
                support: Vec::new(),
                missing: None,
                summary: format!(
                    "rows of `{name}` with a match are dropped by an anti join; no fact in this vocabulary says no row has a match"
                ),
            };
        }
        if self.step.kind == JoinKind::Cross {
            return Finding {
                holds: false,
                support: Vec::new(),
                missing: Some(Missing {
                    kind: MissingKind::MayBeEmpty,
                    fact: None,
                    detail: format!(
                        "an empty `{}` input leaves no row of `{name}` in a cross join",
                        side.other().name()
                    ),
                }),
                summary: format!("rows of `{name}` vanish when the other input is empty"),
            };
        }
        match &s.matches.lower {
            LowerBound::AtLeastOne { support } => Finding {
                holds: true,
                support: support.clone(),
                missing: None,
                summary: format!(
                    "every row of `{name}` has at least one match under the join condition"
                ),
            },
            LowerBound::Scoped { missing, filter, .. } => Finding {
                holds: false,
                support: Vec::new(),
                missing: Some(missing.clone()),
                summary: format!(
                    "only rows of `{name}` with {filter} are guaranteed a match; others may be dropped"
                ),
            },
            LowerBound::Zero { missing } => Finding {
                holds: false,
                support: Vec::new(),
                missing: Some(missing.clone()),
                summary: format!("a row of `{name}` may have no match and be dropped"),
            },
        }
    }

    /// Does every row of `side` occur **at most once** in the output? (Can it fan out?)
    ///
    /// Holds when the other input is unique on the join key (within the rows the condition
    /// admits), and always for the left input of a semi or anti join.
    pub fn avoids_fanout(&self, side: Side) -> Finding {
        let s = self.side(side);
        let name = &s.relation;
        if !s.appears_in_output {
            return Finding {
                holds: true,
                support: Vec::new(),
                missing: None,
                summary: format!("`{name}` is not output"),
            };
        }
        match &s.at_most_once {
            Some(support) => Finding {
                holds: true,
                support: support.clone(),
                missing: None,
                summary: format!("each row of `{name}` occurs at most once in the output"),
            },
            None => {
                let missing = match &s.matches.upper {
                    UpperBound::Unbounded { missing } => Some(missing.clone()),
                    UpperBound::AtMostOne { .. } => None,
                };
                Finding {
                    holds: false,
                    support: Vec::new(),
                    missing,
                    summary: format!("a row of `{name}` can match several rows and be duplicated"),
                }
            }
        }
    }

    /// Can no output row carry `NULL`s in place of a row of `side`?
    pub fn avoids_null_extension(&self, side: Side) -> Finding {
        let s = self.side(side);
        let name = &s.relation;
        match &s.extension {
            Extension::Never { support } => Finding {
                holds: true,
                support: support.clone(),
                missing: None,
                summary: format!("no output row is null-extended on `{name}`"),
            },
            Extension::Possible { missing } => Finding {
                holds: false,
                support: Vec::new(),
                missing: missing.clone(),
                summary: format!(
                    "an output row can carry NULL in place of a row of `{name}`, so facts about `{name}` need a guard"
                ),
            },
        }
    }

    /// Every unique key of `side` and whether it is a key of the output.
    pub fn grain(&self, side: Side) -> Vec<KeyGrain> {
        let s = self.side(side);
        let fanout = self.avoids_fanout(side);
        let mut out = Vec::new();
        for f in &self.facts {
            let Fact::Unique(u) = &f.fact else { continue };
            if u.scope.relation != s.relation {
                continue;
            }
            let output_key = self.maps[side.index()]
                .alias_product(&u.columns)
                .ok()
                .and_then(|mut p| (!p.is_empty()).then(|| p.remove(0)));
            let (holds, support, missing, summary) = if !s.appears_in_output {
                (
                    false,
                    Vec::new(),
                    None,
                    format!("`{}` is not output", s.relation),
                )
            } else if output_key.is_none() {
                (
                    false,
                    Vec::new(),
                    None,
                    "a key column is not selected unchanged".to_owned(),
                )
            } else if fanout.holds {
                let mut support = vec![f.id.clone()];
                support.extend(fanout.support.iter().cloned());
                (
                    true,
                    support,
                    None,
                    format!(
                        "key ({}) of `{}` is a key of the output: each row occurs at most once",
                        join_columns(&u.columns),
                        s.relation
                    ),
                )
            } else {
                (
                    false,
                    Vec::new(),
                    fanout.missing.clone(),
                    format!(
                        "key ({}) of `{}` is not a key of the output: its rows can be duplicated",
                        join_columns(&u.columns),
                        s.relation
                    ),
                )
            };
            out.push(KeyGrain {
                fact: f.id.clone(),
                key: u.columns.clone(),
                scope: u.scope.clone(),
                matching: u.matching,
                output_key,
                finding: Finding {
                    holds,
                    support,
                    missing,
                    summary,
                },
            });
        }
        out.sort_by(|a, b| (a.key.len(), &a.fact).cmp(&(b.key.len(), &b.fact)));
        out
    }

    /// Does the join preserve the grain of `side`: is some unique key of `side` still a key of
    /// the output?
    ///
    /// When no key survives, the finding carries the first missing premise: the uniqueness of
    /// the other input on the join key when `side` has a key but fans out, or a unique fact on
    /// `side` itself when it has none.
    pub fn preserves_grain(&self, side: Side) -> Finding {
        let grains = self.grain(side);
        let name = &self.side(side).relation;
        if let Some(g) = grains.iter().find(|g| g.finding.holds) {
            return g.finding.clone();
        }
        if let Some(g) = grains.iter().find(|g| g.output_key.is_some()) {
            return g.finding.clone();
        }
        let fanout = self.avoids_fanout(side);
        let missing = if grains.is_empty() {
            Some(Missing {
                kind: MissingKind::Unique,
                fact: None,
                detail: format!(
                    "no unique key of `{name}` is known, so there is no grain to preserve"
                ),
            })
        } else {
            fanout.missing
        };
        Finding {
            holds: false,
            support: Vec::new(),
            missing,
            summary: format!("no known key of `{name}` is a key of the output"),
        }
    }

    /// The unique keys the output is proven to have: preserved keys of either input and the
    /// pair key (a key of each input together). Each is exactly a [`Fact::Unique`] the rule
    /// derives, with the premises it rests on.
    pub fn output_keys(&self) -> Vec<OutputKey> {
        self.conclusions()
            .derived
            .into_iter()
            .filter_map(|d| match d.fact {
                Fact::Unique(u) if u.scope.relation == self.step.output => Some(OutputKey {
                    columns: u.columns,
                    matching: u.matching,
                    scope: u.scope,
                    rule: d.rule,
                    premises: d.premises,
                }),
                _ => None,
            })
            .collect()
    }

    /// Everything the join concludes and everything it drops, exactly as
    /// [`JoinRule`](crate::propagation::JoinRule) reports it.
    pub fn conclusions(&self) -> Conclusions {
        conclude(self)
    }

    /// A multi-line, structure-only explanation of both inputs, in a deterministic order.
    pub fn explain(&self) -> String {
        let mut out = format!(
            "{} join `{}` ({}{})\n",
            self.step.kind.name(),
            self.step.output,
            if self.matched_only {
                "every output row is a matched pair"
            } else {
                "output rows may be null-extended"
            },
            if self.step.residual.is_some() {
                "; has an unmodeled residual condition"
            } else {
                ""
            }
        );
        for side in [Side::Left, Side::Right] {
            let s = self.side(side);
            out.push_str(&format!(
                "  {} `{}`: matches {}\n",
                side.name(),
                s.relation,
                self.cardinality(side).name()
            ));
            for f in [
                self.preserves_rows(side),
                self.avoids_fanout(side),
                self.avoids_null_extension(side),
                self.preserves_grain(side),
            ] {
                out.push_str(&format!(
                    "    - {} [{}]",
                    f.summary,
                    if f.holds { "holds" } else { "does not hold" }
                ));
                if !f.support.is_empty() {
                    out.push_str(&format!(
                        " via {}",
                        f.support
                            .iter()
                            .map(|id| id.to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                if let Some(m) = &f.missing {
                    out.push_str(&format!("; missing {m}"));
                }
                out.push('\n');
            }
        }
        out
    }

    // ---------------------------------------------------------------- bounds

    /// `(this input's column, other input's column)` for every equated pair.
    pub(crate) fn pairs(&self, side: Side) -> Vec<(Column, Column)> {
        self.step
            .equi_keys
            .iter()
            .map(|(l, r)| match side {
                Side::Left => (l.clone(), r.clone()),
                Side::Right => (r.clone(), l.clone()),
            })
            .collect()
    }

    pub(crate) fn relation(&self, side: Side) -> &Relation {
        match side {
            Side::Left => &self.step.left.relation,
            Side::Right => &self.step.right.relation,
        }
    }

    /// The `ON` conjuncts over `side`'s own columns.
    pub(crate) fn own_condition(&self, side: Side) -> &Predicate {
        match side {
            Side::Left => &self.step.left_condition,
            Side::Right => &self.step.right_condition,
        }
    }

    fn suggest_unique(&self, y: Side, columns: &[Column]) -> Fact {
        let mut cols: Vec<Column> = Vec::new();
        for c in columns {
            if !cols.contains(c) {
                cols.push(c.clone());
            }
        }
        Fact::Unique(UniqueFact {
            scope: Scope::filtered(self.relation(y).clone(), self.own_condition(y).clone()),
            columns: cols,
            matching: Matching::Sql,
        })
    }

    fn upper(&self, x: Side) -> UpperBound {
        let y = x.other();
        let pairs = self.pairs(x);
        if matches!(self.step.kind, JoinKind::Cross) || pairs.is_empty() {
            return UpperBound::Unbounded {
                missing: Missing {
                    kind: MissingKind::NoEquiKey,
                    fact: None,
                    detail: "the join condition equates no columns, so any row can match any row"
                        .to_owned(),
                },
            };
        }
        let ycols: BTreeSet<Column> = pairs.iter().map(|(_, y)| y.clone()).collect();
        let ycol_list: Vec<Column> = pairs.iter().map(|(_, y)| y.clone()).collect();
        let gy: BTreeSet<Predicate> = conjuncts(self.own_condition(y)).into_iter().collect();
        let mut best: Option<(usize, FactId, Vec<FactId>)> = None;
        let mut scope_miss: Option<String> = None;
        for f in &self.facts {
            let Fact::Unique(u) = &f.fact else { continue };
            if u.scope.relation != *self.relation(y)
                || u.columns.is_empty()
                || !u.columns.iter().all(|c| ycols.contains(c))
            {
                continue;
            }
            let mut support = vec![f.id.clone()];
            let mut ok = true;
            for c in conjuncts(&u.scope.filter) {
                if gy.contains(&c) {
                    continue;
                }
                match self.pools[y.index()].lookup(&c) {
                    Some(id) => support.push(id.clone()),
                    None => {
                        ok = false;
                        scope_miss.get_or_insert_with(|| {
                            format!(
                                "`{}` is unique on the join key only where {c}, which the join condition does not require",
                                self.relation(y)
                            )
                        });
                        break;
                    }
                }
            }
            if !ok {
                continue;
            }
            let better = match &best {
                None => true,
                Some((len, id, _)) => (u.columns.len(), &f.id) < (*len, id),
            };
            if better {
                best = Some((u.columns.len(), f.id.clone(), support));
            }
        }
        match best {
            Some((_, _, mut support)) => {
                support.sort();
                support.dedup();
                UpperBound::AtMostOne { support }
            }
            None => {
                let fact = self.suggest_unique(y, &ycol_list);
                UpperBound::Unbounded {
                    missing: match scope_miss {
                        Some(detail) => Missing {
                            kind: MissingKind::UniqueScope,
                            fact: Some(Box::new(fact)),
                            detail,
                        },
                        None => Missing {
                            kind: MissingKind::Unique,
                            fact: Some(Box::new(fact)),
                            detail: format!(
                                "`{}` is not known to be unique on ({}), so one `{}` row can match several",
                                self.relation(y),
                                join_columns(&ycol_list),
                                self.relation(x)
                            ),
                        },
                    },
                }
            }
        }
    }

    fn lower(&self, x: Side) -> LowerBound {
        let y = x.other();
        let pairs = self.pairs(x);
        let xrel = self.relation(x).clone();
        let yrel = self.relation(y).clone();
        if matches!(self.step.kind, JoinKind::Cross) || pairs.is_empty() {
            return LowerBound::Zero {
                missing: Missing {
                    kind: MissingKind::NoEquiKey,
                    fact: None,
                    detail: "the join condition equates no columns, so no inclusion can guarantee a match"
                        .to_owned(),
                },
            };
        }
        if let Some(residual) = &self.step.residual {
            let _ = residual;
            return LowerBound::Zero {
                missing: Missing {
                    kind: MissingKind::UnmodeledCondition,
                    fact: None,
                    detail:
                        "the join condition has a part that is not modeled; it can reject any pair"
                            .to_owned(),
                },
            };
        }
        let xcols: Vec<Column> = pairs.iter().map(|(x, _)| x.clone()).collect();
        let ycols: Vec<Column> = pairs.iter().map(|(_, y)| y.clone()).collect();
        let suggested = Fact::Inclusion(InclusionFact {
            child: Scope::all(xrel.clone()),
            child_columns: xcols.clone(),
            parent: Scope::filtered(yrel.clone(), self.own_condition(y).clone()),
            parent_columns: ycols.clone(),
            matching: Matching::Sql,
            multiplicity: InclusionMultiplicity::Set,
        });
        let pair_set: BTreeSet<(Column, Column)> = pairs.iter().cloned().collect();
        let gy = conjuncts(self.own_condition(y));
        let gx = conjuncts(self.own_condition(x));

        let mut best_ok: Option<(bool, FactId, Vec<FactId>, Vec<Predicate>)> = None;
        let mut near: Option<Near> = None;
        for f in &self.facts {
            let Fact::Inclusion(inc) = &f.fact else {
                continue;
            };
            if inc.child.relation != xrel || inc.parent.relation != yrel {
                continue;
            }
            let inc_pairs: BTreeSet<(Column, Column)> = inc
                .child_columns
                .iter()
                .cloned()
                .zip(inc.parent_columns.iter().cloned())
                .collect();
            if !pair_set.is_subset(&inc_pairs) {
                continue;
            }
            match self.cover_with(x, &f.id, inc, &gx, &gy, &pairs) {
                Ok((rest, support)) => {
                    let whole = rest.is_empty();
                    let better = match &best_ok {
                        None => true,
                        Some((w, id, _, _)) => {
                            (whole, std::cmp::Reverse(&f.id)) > (*w, std::cmp::Reverse(id))
                        }
                    };
                    if better {
                        best_ok = Some((whole, f.id.clone(), support, rest));
                    }
                }
                Err(n) => {
                    if near.as_ref().is_none_or(|cur| n.rank < cur.rank) {
                        near = Some(n);
                    }
                }
            }
        }
        match best_ok {
            Some((true, _, mut support, _)) => {
                support.sort();
                support.dedup();
                LowerBound::AtLeastOne { support }
            }
            Some((false, _, mut support, rest)) => {
                support.sort();
                support.dedup();
                let missing = Missing {
                    kind: MissingKind::RowCondition,
                    fact: Some(Box::new(Fact::RowPredicate(RowPredicateFact {
                        scope: Scope::all(xrel.clone()),
                        predicate: conjunction(rest.clone()),
                        unknown: UnknownHandling::Violates,
                    }))),
                    detail: format!(
                        "rows of `{xrel}` that do not meet {} may have no match",
                        conjunction(rest.clone())
                    ),
                };
                LowerBound::Scoped {
                    filter: conjunction(rest),
                    support,
                    missing,
                }
            }
            None => LowerBound::Zero {
                missing: near.map(|n| n.missing).unwrap_or(Missing {
                    kind: MissingKind::Inclusion,
                    fact: Some(Box::new(suggested)),
                    detail: format!(
                        "no inclusion of `{xrel}` ({}) into `{yrel}` ({}) on the join key",
                        join_columns(&xcols),
                        join_columns(&ycols)
                    ),
                }),
            },
        }
    }

    /// Whether `inc` guarantees a match for the rows of `x`, as `(rest, support)`: `rest` are the
    /// conjuncts of the covered rows that are not guaranteed for every row (empty means every
    /// row is covered).
    fn cover_with(
        &self,
        x: Side,
        id: &FactId,
        inc: &InclusionFact,
        gx: &[Predicate],
        gy: &[Predicate],
        pairs: &[(Column, Column)],
    ) -> Result<(Vec<Predicate>, Vec<FactId>), Near> {
        let y = x.other();
        let xrel = self.relation(x);
        let yrel = self.relation(y);
        let mut support = vec![id.clone()];
        let xcols: Vec<Column> = pairs.iter().map(|(x, _)| x.clone()).collect();
        let ycols: Vec<Column> = pairs.iter().map(|(_, y)| y.clone()).collect();

        // The parent rows that witness the inclusion must satisfy every ON conjunct over the
        // matched side.
        let parent_have: BTreeSet<Predicate> = conjuncts(&inc.parent.filter).into_iter().collect();
        for c in gy {
            if parent_have.contains(c) {
                continue;
            }
            match self.pools[y.index()].lookup(c) {
                Some(pid) => support.push(pid.clone()),
                None => {
                    let mut parent_filter: Vec<Predicate> = parent_have.iter().cloned().collect();
                    parent_filter.extend(gy.iter().cloned());
                    parent_filter.sort();
                    parent_filter.dedup();
                    let suggestion = Fact::Inclusion(InclusionFact {
                        child: inc.child.clone(),
                        child_columns: inc.child_columns.clone(),
                        parent: Scope::filtered(yrel.clone(), conjunction(parent_filter)),
                        parent_columns: inc.parent_columns.clone(),
                        matching: inc.matching,
                        multiplicity: inc.multiplicity,
                    });
                    return Err(Near {
                        rank: 1,
                        missing: Missing {
                            kind: MissingKind::InclusionScope,
                            fact: Some(Box::new(suggestion)),
                            detail: format!(
                                "the inclusion into `{yrel}` does not restrict the parent to {c}, which the join condition requires of a match"
                            ),
                        },
                    });
                }
            }
        }

        // The rows covered: the child scope and the ON conjuncts over this input.
        let mut covered: Vec<Predicate> = conjuncts(&inc.child.filter);
        for c in gx {
            if !covered.contains(c) {
                covered.push(c.clone());
            }
        }
        let mut rest: Vec<Predicate> = Vec::new();
        for c in &covered {
            match self.pools[x.index()].lookup(c) {
                Some(pid) => support.push(pid.clone()),
                None => rest.push(c.clone()),
            }
        }

        // `=` never matches NULL, and a MATCH SIMPLE inclusion exempts child tuples with NULL.
        let needed: Vec<Column> = match inc.matching {
            Matching::Sql => inc.child_columns.clone(),
            Matching::NullSafe => xcols.clone(),
        };
        let mut seen = BTreeSet::new();
        for column in needed {
            if !seen.insert(column.clone()) {
                continue;
            }
            match self.non_null_for(x, &column, &covered) {
                Some(Some(pid)) => support.push(pid),
                Some(None) => {}
                None => {
                    return Err(Near {
                        rank: 0,
                        missing: Missing {
                            kind: MissingKind::NotNull,
                            fact: Some(Box::new(Fact::NotNull(NotNullFact {
                                scope: Scope::all(xrel.clone()),
                                column: column.clone(),
                            }))),
                            detail: format!(
                                "`{xrel}`.`{column}` may be NULL, and `=` never matches NULL (an inclusion exempts NULL child tuples)"
                            ),
                        },
                    });
                }
            }
        }
        let _ = ycols;
        Ok((rest, support))
    }

    /// Whether `column` is non-null in every row meeting all of `covered`. `Some(None)` means
    /// the covered conjuncts alone force it; `Some(Some(id))` a fact does.
    fn non_null_for(
        &self,
        x: Side,
        column: &Column,
        covered: &[Predicate],
    ) -> Option<Option<FactId>> {
        if covered
            .iter()
            .any(|c| non_null_when_true(c).contains(column))
        {
            return Some(None);
        }
        let xrel = self.relation(x);
        let covered_set: BTreeSet<&Predicate> = covered.iter().collect();
        let scope_within = |scope: &Scope| {
            conjuncts(&scope.filter)
                .iter()
                .all(|c| covered_set.contains(c))
        };
        for f in &self.facts {
            match &f.fact {
                Fact::NotNull(nn)
                    if nn.scope.relation == *xrel
                        && nn.column == *column
                        && scope_within(&nn.scope) =>
                {
                    return Some(Some(f.id.clone()));
                }
                Fact::RowPredicate(rp)
                    if rp.scope.relation == *xrel
                        && rp.unknown == UnknownHandling::Violates
                        && scope_within(&rp.scope)
                        && non_null_when_true(&rp.predicate).contains(column) =>
                {
                    return Some(Some(f.id.clone()));
                }
                _ => {}
            }
        }
        None
    }

    /// Whether `x`'s columns can be null-extended in some output rows.
    fn extension(&self, x: Side) -> Extension {
        let y = x.other();
        if !self.preserved_by_kind(y) {
            return Extension::Never {
                support: Vec::new(),
            };
        }
        match &self.side(y).matches.lower {
            LowerBound::AtLeastOne { support } => Extension::Never {
                support: support.clone(),
            },
            LowerBound::Scoped { missing, .. } | LowerBound::Zero { missing } => {
                Extension::Possible {
                    missing: Some(missing.clone()),
                }
            }
        }
    }

    pub(crate) fn preserved_by_kind(&self, x: Side) -> bool {
        match self.step.kind {
            JoinKind::Left => x == Side::Left,
            JoinKind::Right => x == Side::Right,
            JoinKind::Full => true,
            _ => false,
        }
    }

    fn at_most_once(&self, x: Side) -> Option<Vec<FactId>> {
        match self.step.kind {
            JoinKind::Semi | JoinKind::Anti => (x == Side::Left).then(Vec::new),
            _ => match &self.side(x).matches.upper {
                UpperBound::AtMostOne { support } => Some(support.clone()),
                UpperBound::Unbounded { .. } => None,
            },
        }
    }

    /// Does the join keep every row of `x`, and on what support?
    pub(crate) fn keeps_all_rows(&self, x: Side) -> Option<Vec<FactId>> {
        let s = self.side(x);
        if !s.appears_in_output {
            return None;
        }
        if s.preserved_by_kind {
            return Some(Vec::new());
        }
        if matches!(self.step.kind, JoinKind::Anti | JoinKind::Cross) {
            return None;
        }
        match &s.matches.lower {
            LowerBound::AtLeastOne { support } => Some(support.clone()),
            _ => None,
        }
    }

    /// The facts that make `x` never null-extended, or `None` when it can be.
    pub(crate) fn never_extended(&self, x: Side) -> Option<&[FactId]> {
        match &self.side(x).extension {
            Extension::Never { support } => Some(support),
            Extension::Possible { .. } => None,
        }
    }

    /// An output column of `x` that is non-`NULL` exactly when the row is matched: the output
    /// alias of an equated column of `x`.
    pub(crate) fn guard_column(&self, x: Side) -> Option<Column> {
        for (xc, _) in self.pairs(x) {
            if let Ok(aliases) = self.maps[x.index()].aliases(&xc) {
                if let Some(a) = aliases.into_iter().next() {
                    return Some(a);
                }
            }
        }
        None
    }

    /// The columns of `x` that are output unchanged: `(input column, first output column)`.
    pub(crate) fn direct_columns(&self, x: Side) -> Vec<(Column, Column)> {
        let bindings = match x {
            Side::Left => &self.step.left.columns,
            Side::Right => &self.step.right.columns,
        };
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for b in bindings {
            if let ColumnSource::Column { name } = &b.source {
                if seen.insert(name.clone()) {
                    out.push((name.clone(), b.output.clone()));
                }
            }
        }
        out
    }
}

fn placeholder(side: Side, step: &JoinStep) -> SideAnalysis {
    let (relation, appears) = match side {
        Side::Left => (step.left.relation.clone(), true),
        Side::Right => (
            step.right.relation.clone(),
            !matches!(step.kind, JoinKind::Semi | JoinKind::Anti),
        ),
    };
    let preserved = match step.kind {
        JoinKind::Left => side == Side::Left,
        JoinKind::Right => side == Side::Right,
        JoinKind::Full => true,
        _ => false,
    };
    let none = Missing {
        kind: MissingKind::NoEquiKey,
        fact: None,
        detail: String::new(),
    };
    SideAnalysis {
        side,
        relation,
        appears_in_output: appears,
        preserved_by_kind: preserved,
        matches: MatchBounds {
            lower: LowerBound::Zero {
                missing: none.clone(),
            },
            upper: UpperBound::Unbounded { missing: none },
        },
        extension: Extension::Possible { missing: None },
        at_most_once: None,
    }
}

/// A unique key of the join's output and what it rests on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputKey {
    /// The key columns of the output.
    pub columns: Vec<Column>,
    /// The matching of the derived unique fact.
    pub matching: Matching,
    /// The rows it is unique within.
    pub scope: Scope,
    /// The rule that derives it (`join/grain_preserved`, `join/pair_key_unique`, ...).
    pub rule: String,
    /// The exact premises.
    pub premises: Vec<FactId>,
}

pub(crate) fn join_columns(columns: &[Column]) -> String {
    columns
        .iter()
        .map(|c| c.as_str().to_owned())
        .collect::<Vec<_>>()
        .join(", ")
}

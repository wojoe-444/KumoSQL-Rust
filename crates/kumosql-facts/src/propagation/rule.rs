//! The extension interface: one trait, one outcome, and the reasons facts stop.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::fact::Fact;
use crate::graph::{Explanation, FactGraph, GraphError};
use crate::ident::{FactId, Relation};
use crate::propagation::step::Step;

/// Why a fact did not flow across a step. `#[non_exhaustive]`: new reasons are additive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DropReason {
    /// A column the fact needs is not available unchanged after the step: it is not selected,
    /// not a grouping key, or not carried by every branch.
    HiddenColumn,
    /// A column the fact needs only feeds an expression the rules do not model (a cast,
    /// arithmetic, a function). Facts about the input value say nothing about the result.
    OpaqueExpression,
    /// A column the fact needs only feeds a [`ValueTransform`](crate::propagation::ValueTransform)
    /// that does not carry this kind of fact: a guarantee the fact needs is violated or unknown,
    /// or the fact compares values (row predicates, scopes, inclusions), and those change.
    TransformedValue,
    /// The fact is an inclusion into a relation the step filters. Filtering the parent may
    /// destroy the inclusion, and the child does not guarantee the filter.
    ParentFilterMayDestroyInclusion,
    /// The fact is not preserved by this step's effect on row multiplicity or row identity.
    NotPreserved,
    /// The fact is scoped to rows the step cannot place, or its scope reads an unavailable
    /// column.
    ScopeNotCarried,
    /// A union branch lacks the matching fact, so the union cannot claim it.
    BranchMissing,
    /// A union is unique only if its branches are unique **and** provably disjoint on the key.
    /// The branches are not (provably) disjoint.
    BranchesNotDisjoint,
    /// The fact kind is not carried across this step (for example a functional dependency
    /// across a union, whose branches can disagree).
    NotCarriedByStep,
    /// The fact kind is unknown to the propagator (a custom fact or a later kind). Unknown
    /// kinds are never forwarded.
    UnknownFactKind,
    /// A join step no rule models: a join kind this crate does not know, or the conservative
    /// [`JoinPlaceholderRule`](crate::propagation::JoinPlaceholderRule), which drops every fact.
    JoinNotModeled,
    /// A join can match one row of this input to several rows of the other (the other side is
    /// not provably unique on the join key), so uniqueness of this input does not carry and a
    /// bag containment weakens to a set.
    JoinFanout,
    /// A join can drop rows of this input (they may have no match), which can break an
    /// inclusion *into* it.
    JoinMayDropRows,
    /// A join can null-extend this input, and no visible join-key column tells matched rows from
    /// null-extended ones, so the fact cannot be guarded.
    JoinNullExtension,
    /// The input contributes no columns to the output (the right side of a semi or anti join).
    JoinInputAbsent,
    /// An incremental model: facts about the inputs do not describe a table built over many
    /// runs.
    IncrementalBoundary,
    /// A step the rules do not model, or lineage that could not be established.
    UnmodeledStep,
    /// The step was malformed (a union branch repeated, column counts that do not line up).
    InvalidStep,
    /// The carried fact is trivially true and says nothing.
    Trivial,
    /// No rule consumed the fact. A defensive default: a rule that handles a step should name
    /// the reason itself.
    NotCarried,
}

impl DropReason {
    /// A stable snake_case code.
    pub fn code(self) -> &'static str {
        match self {
            DropReason::HiddenColumn => "hidden_column",
            DropReason::OpaqueExpression => "opaque_expression",
            DropReason::TransformedValue => "transformed_value",
            DropReason::ParentFilterMayDestroyInclusion => "parent_filter_may_destroy_inclusion",
            DropReason::NotPreserved => "not_preserved",
            DropReason::ScopeNotCarried => "scope_not_carried",
            DropReason::BranchMissing => "branch_missing",
            DropReason::BranchesNotDisjoint => "branches_not_disjoint",
            DropReason::NotCarriedByStep => "not_carried_by_step",
            DropReason::UnknownFactKind => "unknown_fact_kind",
            DropReason::JoinNotModeled => "join_not_modeled",
            DropReason::JoinFanout => "join_fanout",
            DropReason::JoinMayDropRows => "join_may_drop_rows",
            DropReason::JoinNullExtension => "join_null_extension",
            DropReason::JoinInputAbsent => "join_input_absent",
            DropReason::IncrementalBoundary => "incremental_boundary",
            DropReason::UnmodeledStep => "unmodeled_step",
            DropReason::InvalidStep => "invalid_step",
            DropReason::Trivial => "trivial",
            DropReason::NotCarried => "not_carried",
        }
    }
}

impl fmt::Display for DropReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// A fact of an input relation, as the rule sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputFact {
    /// Its id in the graph.
    pub id: FactId,
    /// The normalized fact.
    pub fact: Fact,
}

/// A fact a rule concludes, with the exact premises it used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DerivedFact {
    /// The conclusion.
    pub fact: Fact,
    /// The rule name recorded in the graph (`filter/where`, `project/rename`, ...).
    pub rule: String,
    /// The input facts the conclusion rests on. Empty when the step itself guarantees it.
    pub premises: Vec<FactId>,
}

/// A fact that did not flow across a step, as a rule reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DroppedFact {
    /// The input fact.
    pub fact: FactId,
    /// Why.
    pub reason: DropReason,
    /// Structure-only explanation (names of columns and relations, never data).
    pub detail: String,
}

/// What a rule concluded about one step.
#[derive(Clone, Debug, Default)]
pub struct Outcome {
    derived: Vec<DerivedFact>,
    dropped: Vec<DroppedFact>,
    consumed: BTreeSet<FactId>,
}

impl Outcome {
    /// An empty outcome.
    pub fn new() -> Self {
        Self::default()
    }

    /// Concludes `fact` by `rule` from exactly `premises`.
    ///
    /// `rule` should be a stable `family/name` string. Premises that are input facts count as
    /// consumed, so they are not reported as dropped.
    pub fn derive(
        &mut self,
        fact: Fact,
        rule: impl Into<String>,
        premises: impl IntoIterator<Item = FactId>,
    ) {
        let premises: Vec<FactId> = premises
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        self.consumed.extend(premises.iter().cloned());
        self.derived.push(DerivedFact {
            fact,
            rule: rule.into(),
            premises,
        });
    }

    /// Reports that an input fact did not flow, and why.
    pub fn drop_fact(&mut self, fact: FactId, reason: DropReason, detail: impl Into<String>) {
        self.dropped.push(DroppedFact {
            fact,
            reason,
            detail: detail.into(),
        });
    }

    /// The conclusions so far.
    pub fn derived(&self) -> &[DerivedFact] {
        &self.derived
    }

    /// The reported drops so far.
    pub fn dropped(&self) -> &[DroppedFact] {
        &self.dropped
    }

    pub(crate) fn is_consumed(&self, id: &FactId) -> bool {
        self.consumed.contains(id)
    }

    pub(crate) fn into_parts(self) -> (Vec<DerivedFact>, Vec<DroppedFact>) {
        (self.derived, self.dropped)
    }
}

/// An inference rule over one kind of [`Step`].
///
/// A rule is a pure function from the facts of the step's input relations to conclusions. It
/// never touches the graph: the [`Propagator`](crate::propagation::Propagator) records each
/// conclusion as a derivation of the rule name and the exact premise ids, so explanations,
/// loss queries and inherited assumptions work for rules written outside this crate.
///
/// **Soundness contract.** A conclusion must hold in the output of the step on **every**
/// database where all of its premises hold. When unsure, conclude nothing and say why with
/// [`Outcome::drop_fact`]. Unknown fact kinds must be dropped, not forwarded.
///
/// # Writing a rule
///
/// ```
/// use kumosql_facts::propagation::*;
///
/// struct MyJoinRule;
/// impl PropagationRule for MyJoinRule {
///     fn name(&self) -> &'static str { "join/coverage" }
///     fn handles(&self, step: &Step) -> bool { matches!(step, Step::Join(_)) }
///     fn propagate(&self, step: &Step, inputs: &[InputFact], out: &mut Outcome) {
///         // derive what is sound; drop the rest with a reason
///         for f in inputs {
///             out.drop_fact(f.id.clone(), DropReason::JoinNotModeled, "not yet");
///         }
///         let _ = step;
///     }
/// }
/// // Registered rules run before the built-ins, so this one wins for joins.
/// let propagator = Propagator::new().with_rule(MyJoinRule);
/// # let _ = propagator;
/// ```
pub trait PropagationRule: Send + Sync {
    /// A stable family name, for reports (`project`, `filter`, `join/coverage`).
    fn name(&self) -> &'static str;

    /// Whether this rule handles `step`. The first registered rule that does is used.
    fn handles(&self, step: &Step) -> bool;

    /// Carries facts across `step`. `inputs` holds every fact of the graph that mentions one of
    /// the step's input relations, in ascending id order.
    fn propagate(&self, step: &Step, inputs: &[InputFact], out: &mut Outcome);
}

/// A dropped fact with its step and its place in the derivation graph.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dropped {
    /// The input fact that stopped.
    pub fact: FactId,
    /// The relation the step produced (where the fact would have continued).
    pub output: Relation,
    /// The kind of step (`filter`, `union`, ...).
    pub step: String,
    /// Why it stopped.
    pub reason: DropReason,
    /// Structure-only explanation.
    pub detail: String,
}

impl Dropped {
    /// The premise path of the dropped fact: how it was itself established, back to the facts
    /// that were given. Combined with [`Dropped::reason`] this answers "where did this
    /// guarantee come from, and where and why did it stop".
    ///
    /// # Errors
    /// [`GraphError::UnknownFact`] if `graph` is not the graph the report was made against.
    pub fn path(&self, graph: &FactGraph) -> Result<Explanation, GraphError> {
        graph.explain(&self.fact)
    }
}

//! Carrying facts forward through relational steps.
//!
//! Given facts about the inputs of a query (a key, a non-null column, an inclusion, a row
//! condition), this module concludes what still holds of its output, and records **every**
//! conclusion as a derivation (rule name and exact premise ids) in a
//! [`FactGraph`](crate::FactGraph). Explanations and loss queries describe structural support.
//! For policy decisions use [`PropagationReport::admit_with_plan`] with an independently
//! trusted plan. Plain [`crate::admit`] cannot check a change of relation.
//!
//! # Where this lives
//!
//! The rules and the driver are here, in `kumosql-facts`, and describe queries only through
//! [`Step`]s: relation names, column maps and predicates. Reading SQL, resolving lineage and
//! loading projects stay out of this crate, so it remains usable from a hand-written manifest
//! or a different SQL front end. `kumosql-pipeline`'s `fact_propagation` module is the bridge
//! from a parsed query and its [`TracedQuery`](https://docs.rs/kumosql-pipeline) to steps.
//!
//! # Interfaces for extension
//!
//! * [`PropagationRule`] handles a kind of [`Step`] and concludes facts through an [`Outcome`].
//!   Register one with [`Propagator::with_rule`]; it runs ahead of the built-ins. The default
//!   [`JoinRule`] is itself such a rule; [`JoinPlaceholderRule`] is the conservative alternative
//!   that drops everything with [`DropReason::JoinNotModeled`].
//! * [`DropReason`] is `#[non_exhaustive]`; [`Dropped::path`] returns the premise path of a fact
//!   that stopped.
//!
//! # Rules
//!
//! | Step | What flows | What is added |
//! | --- | --- | --- |
//! | [`ProjectStep`] | every fact whose columns are selected unchanged, renamed | nothing |
//! | [`FilterStep`] | unique, non-null, dependencies, row conditions, inclusions **from** the relation; inclusions **into** it only if the child guarantees the filter | the condition as a row predicate; non-null for `NULL`-rejecting conditions; constants; uniqueness for `DISTINCT` |
//! | [`GroupStep`] | facts whose columns are all selected keys | `unique(keys)` (null-safe), `keys -> aggregates` |
//! | [`UnionStep`] | non-null (intersection), row condition (disjunction), unique (each branch unique **and** provably disjoint, by row conditions or a [`DisjointKeysFact`](crate::DisjointKeysFact) on the same projected key), inclusions | `unique(all)` for `UNION DISTINCT`; [`union_all_equivalence`] says when `UNION ALL` already equals it |
//! | [`JoinStep`] | per-input facts, guarded on null-extended sides (see [`JoinRule`]; query with [`JoinAnalysis`]) | key and match facts, grain preservation, pair-key uniqueness |
//! | [`OpaqueStep`] | nothing | nothing |
//!
//! # Soundness
//!
//! Every rule concludes a fact only when it holds in the step's output on every database where
//! its premises hold. The test suite checks that against the reference evaluator
//! ([`Fact::check`](crate::Fact::check)) on randomly generated databases. What a rule cannot
//! prove it drops, with a reason: unknown over wrong. See `docs/facts.md` for the limits.
//!
//! Propagation performs no I/O, reads no clock and never sees row values.

mod driver;
mod join;
mod nullability;
mod remap;
mod replay;
mod rule;
mod single;
mod step;
mod union;

pub use driver::{
    DerivationRecord, PropagationPlan, PropagationReport, Propagator, Refusal, SkipReason,
    SkippedStep, StepReport,
};
pub use join::{
    Cardinality, Conclusions, Extension, Finding, JoinAnalysis, JoinRule, KeyGrain, LowerBound,
    MatchBounds, Missing, MissingKind, OutputKey, Side, SideAnalysis, UpperBound,
};
pub use rule::{
    DerivedFact, DropReason, Dropped, DroppedFact, InputFact, Outcome, PropagationRule,
};
pub use single::{FilterRule, GroupRule, JoinPlaceholderRule, OpaqueRule, ProjectRule};
pub use step::{
    ColumnBinding, ColumnSource, FilterStep, GroupKey, GroupStep, JoinKind, JoinSide, JoinStep,
    OpaqueKind, OpaqueStep, ProjectStep, Step, TransferGuarantee, UnionBranch, UnionStep,
    ValueTransform,
};
pub use union::{union_all_equivalence, UnionAllEquivalence, UnionRule};

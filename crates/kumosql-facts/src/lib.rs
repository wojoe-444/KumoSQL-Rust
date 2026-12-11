//! Shared fact model for KumoSQL-Rust.
//!
//! * [`fact`]: scoped row predicates, uniqueness, non-nullness, inclusion and functional
//!   dependencies, with explicit comparison, NULL, multiplicity and predicate truth semantics.
//! * [`predicate`] and [`value`]: the row-predicate language and its three-valued evaluator.
//! * [`ident`]: relation and column names and stable [`FactId`]s.
//! * [`builder`]: `Fact::unique(..)`, `Fact::inclusion(..)` and friends.
//! * [`check`]: the reference semantics, executable on small in-memory instances.
//! * [`graph`]: [`FactGraph`], alternative derivations with exact premise ids, support and
//!   loss queries, deterministic explanations, circular-support rejection.
//!
//! The crate is data only. It does not load projects, run SQL or search for proofs, and it has
//! no network or file access. See `docs/facts.md` for semantics and extension points.

pub mod builder;
pub mod check;
pub mod fact;
pub mod graph;
pub mod ident;
pub mod predicate;
pub mod value;

pub use builder::{
    CustomBuilder, FunctionalDependencyBuilder, InclusionBuilder, NotNullBuilder,
    RowPredicateBuilder, UniqueBuilder,
};
pub use check::{row, Instance, Violation, ViolationReason};
pub use fact::{
    CustomFact, Fact, FactError, FunctionalDependencyFact, InclusionFact, InclusionMultiplicity,
    Matching, NotNullFact, RowPredicateFact, Scope, UniqueFact, UnknownHandling,
};
pub use graph::{
    Derivation, DerivationStep, Explanation, ExplanationStep, FactGraph, GraphError, GRAPH_SCHEMA,
};
pub use ident::{Column, DerivationId, FactId, Relation};
pub use predicate::{col, lit, CmpOp, Predicate, Term};
pub use value::{EvalError, Row, Truth, Value};

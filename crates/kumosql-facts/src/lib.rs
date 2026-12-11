//! Shared fact model for KumoSQL-Rust.
//!
//! * [`fact`]: scoped row predicates, uniqueness, non-nullness, inclusion and functional
//!   dependencies, with explicit comparison, NULL, multiplicity and predicate truth semantics.
//! * [`predicate`] and [`value`]: the row-predicate language and its three-valued evaluator.
//! * [`ident`]: relation and column names and stable [`FactId`]s.
//! * [`builder`]: `Fact::unique(..)`, `Fact::inclusion(..)` and friends.

pub mod builder;
pub mod fact;
pub mod ident;
pub mod predicate;
pub mod value;

pub use builder::{
    CustomBuilder, FunctionalDependencyBuilder, InclusionBuilder, NotNullBuilder,
    RowPredicateBuilder, UniqueBuilder,
};
pub use fact::{
    CustomFact, Fact, FactError, FunctionalDependencyFact, InclusionFact, InclusionMultiplicity,
    Matching, NotNullFact, RowPredicateFact, Scope, UniqueFact, UnknownHandling,
};
pub use ident::{Column, DerivationId, FactId, Relation};
pub use predicate::{col, lit, CmpOp, Predicate, Term};
pub use value::{EvalError, Row, Truth, Value};

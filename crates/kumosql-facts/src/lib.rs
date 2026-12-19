//! Shared fact model for KumoSQL-Rust.
//!
//! * [`fact`]: scoped row predicates, uniqueness, non-nullness, inclusion, functional
//!   dependencies, disjoint keys and column agreement through a join, with explicit comparison, NULL, multiplicity and predicate truth semantics.
//! * [`predicate`] and [`value`]: the row-predicate language and its three-valued evaluator.
//! * [`ident`]: relation and column names and stable [`FactId`]s.
//! * [`builder`]: `Fact::unique(..)`, `Fact::inclusion(..)` and friends.
//! * [`check`]: the reference semantics, executable on small in-memory instances.
//! * [`evidence`]: origin, enforcement, verification and freshness in a side table keyed by
//!   [`FactId`], never part of fact identity.
//! * [`admission`]: analysis, strict, contractual, snapshot and exploratory selection; inherited
//!   assumptions, alternative support, withheld conclusions, explanations of every decision.
//! * [`consistency`]: bounded direct-contradiction and vacuity detection.
//! * [`graph`]: [`FactGraph`], alternative derivations with exact premise ids, support and
//!   loss queries, deterministic explanations, circular-support rejection.
//! * [`propagation`]: rules that carry facts across projections, filters, grouping and unions,
//!   driven by plain step descriptions (no SQL, no project loading); every step is a recorded
//!   derivation and every dropped fact has a reason.
//!
//! The crate is data only. It does not load projects, run SQL or search for proofs, and it has
//! no network or file access. See `docs/facts.md` for semantics and extension points.

pub mod admission;
pub mod builder;
pub mod check;
pub mod consistency;
pub mod evidence;
pub mod fact;
pub mod graph;
pub mod ident;
pub mod predicate;
pub mod propagation;
pub mod value;

pub use admission::{
    admit, AdmissionContext, AdmissionDerivation, AdmissionExplanation, AdmissionReport,
    AdmissionStep, Assumption, AssumptionKind, Basis, Conditions, Decision, PolicyKind, Reason,
    ReasonCode, SelectionPolicy, Status, MAX_ALTERNATIVES,
};
pub use builder::{
    ColumnAgreementBuilder, CustomBuilder, DisjointKeysBuilder, FunctionalDependencyBuilder,
    InclusionBuilder, NotNullBuilder, RowPredicateBuilder, UniqueBuilder,
};
pub use check::{row, Instance, Violation, ViolationReason};
pub use consistency::{
    check_consistency, satisfiability, Conflict, ConflictKind, ConsistencyReport, Satisfiability,
    Vacuity,
};
pub use evidence::{
    Enforcement, Evidence, EvidenceError, EvidenceTable, Observation, ObservationResult, Origin,
    Population, SnapshotId, Timestamp, MAX_LABEL_BYTES,
};
pub use fact::{
    AgreementMode, ColumnAgreementFact, CustomFact, DisjointKeysFact, Fact, FactError,
    FunctionalDependencyFact, InclusionFact, InclusionMultiplicity, Matching, NotNullFact,
    RowPredicateFact, Scope, UniqueFact, UnknownHandling,
};
pub use graph::{
    Derivation, DerivationStep, Explanation, ExplanationStep, FactGraph, GraphError, GRAPH_SCHEMA,
};
pub use ident::{Column, DerivationId, FactId, Relation};
pub use predicate::{col, lit, CmpOp, Predicate, Term};
pub use value::{EvalError, Row, Truth, Value};

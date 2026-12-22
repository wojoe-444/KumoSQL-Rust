//! Standalone warehouse contracts and the bridge from admitted facts to the equivalence prover.
//!
//! * [`manifest`]: a versioned, framework-neutral JSON or YAML manifest (`kumosql/contracts/v1`) and a
//!   Rust builder path ([`Contract`], [`ContractSet`]) that load into the shared fact model of
//!   `kumosql-facts` with origin, enforcement, expiry and observations. What a manifest says about
//!   its own enforcement and passing checks stays a **claim** until the calling program
//!   authorizes it ([`Authorization`], [`authorization`]).
//! * [`bridge`]: [`ProverBridge`] admits those facts under a [`kumosql_facts::SelectionPolicy`]
//!   and hands the prover only what the policy admits, as `not_null`, `unique_keys` and
//!   `foreign_keys` of a [`kumosql_prover::ProverSchema`]. Facts the schema cannot express are
//!   carried with their conditions; everything else is reported as excluded, with the reason.
//! * [`fd`]: typed functional dependency contracts (`kumosql/fd-contract/v1`) covering `entity`,
//!   `rollup`, `pick` (a deterministic `tie_breaker` or a `pick_predicate`), and `as_of`
//!   (requiring temporal `as_of` rules), optionally derived from a `source_table`, with
//!   per-dependent null semantics, column aliases and related owners, and with read-only BigQuery
//!   violation SQL and Dataform assertion SQLX emission.
//! * [`contract_files`]: reading FD and stand-in documents in every accepted shape, including the
//!   header-less functional dependency spec and equivalence-file shapes.
//! * [`stand_in`]: typed stand-in equivalence/consistency contracts (`kumosql/stand-in/v1`): renamed
//!   keys, expression column maps, one-sided scopes, grouped sides, pivots and function stand-ins, with
//!   read-only BigQuery reconciliation SQL and Dataform assertion SQLX emission.
//! * [`premise_assertion`]: Dataform assertions (one row per violation) for the data premises a
//!   conditional proof rests on: unique keys, NOT NULL and not-NaN columns, foreign keys.
//! * [`withdrawal`]: [`compare_withdrawal`] proves a bounded list of caller-supplied query pairs
//!   with and without one contract under the same policy, and reports which verdicts change.
//!
//! The crate reads no file, clock or network: callers pass text and (for freshness) a context.
//! `kumosql-facts` stays free of the prover, and the prover stays usable without contracts.
//! See `docs/contracts.md`.

pub mod attribution;
pub mod authorization;
pub mod bridge;
pub mod contract_files;
pub mod fd;
pub mod join_shortcut;
pub mod manifest;
pub mod premise_assertion;
mod sql_emit;
pub mod stand_in;
pub mod withdrawal;

pub use attribution::{ClaimEffect, ClaimRole};
pub use authorization::{
    Authorization, AuthorizationError, ClaimKind, ClaimNote, ClaimOutcome, Target,
};
pub use bridge::{
    AppliedFact, ApplyReport, CarriedFact, CarryReason, ContractNotes, ConvertedFact, ExcludedFact,
    ProverBridge, ProverFact, Support, UnresolvedFact,
};
pub use contract_files::{
    document_shape, read_fd_document, read_stand_in_document, DocumentShape, LoadedFdContract,
    LoadedStandIn,
};
pub use fd::{
    AsOfRule, ColumnAlias, DependentNulls, DerivationMethod, DerivationRule, FdContract,
    FdContractError, FdKind, NullSemantics, RelatedOwner, RelatedOwnerSpec, ScopedAlias,
    SortDirection, TieBreakerKey, FD_CONTRACT_JSON_SCHEMA, FD_CONTRACT_SCHEMA,
};
pub use join_shortcut::{
    prove_equivalent_with_bridge, prove_statements_with_bridge, AppliedShortcut,
    ShortcutProofResult, SkippedShortcut,
};
pub use manifest::{
    Contract, ContractError, ContractSet, ManifestError, MANIFEST_SCHEMA, MAX_CONTRACTS,
    MAX_MANIFEST_BYTES,
};
pub use premise_assertion::PremiseAssertionError;
pub use sql_emit::{
    ContractAssertion, MAX_CONTRACT_DOCUMENT_BYTES, MAX_CONTRACT_ID_CHARS, MAX_DESCRIPTION_CHARS,
    MAX_OWNER_CHARS, MAX_PREDICATE_BYTES,
};
pub use stand_in::{
    Aggregate, ColumnMapping, GroupedSide, KeyColumn, KeyCoverage, KeyMapping, PivotAttribute,
    PivotSpec, StandInContract, StandInContractError, StandInFunction, StandInMode,
    STAND_IN_JSON_SCHEMA, STAND_IN_SCHEMA,
};
pub use withdrawal::{
    compare_withdrawal, ComparisonOutcome, QueryComparison, RuleUse, RunResults, RunSummary,
    WithdrawalEffect, WithdrawalError, WithdrawalQuestion, WithdrawalReport,
};

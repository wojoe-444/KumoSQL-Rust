//! Test support for seeded SQLancer-style ternary logic partitioning (TLP), unsafe rewrite mutations,
//! shrinking and replay (issue #308). See `docs/ternary-partition-testing.md`.
//!
//! Everything is synthetic and offline: generated tables and predicates, `kumosql_eval` as the only engine,
//! `kumosql_prover` and `kumosql_rewrite` as the systems under test. Nothing is written to disk unless the
//! opt-in extended run is given a report path.

#![allow(dead_code)]

pub mod classify;
pub mod data;
pub mod expr;
pub mod fixture;
pub mod oracle;
pub mod rng;
pub mod rules;
pub mod run;
pub mod shrink;

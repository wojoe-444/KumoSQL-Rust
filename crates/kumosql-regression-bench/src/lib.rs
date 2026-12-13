//! Development-only offline regression benchmark for KumoSQL-Rust.
//!
//! It restores, at a small and reviewable scale, three archived evals of the Python reference: real
//! BigQuery and Dataform projects, engine regression suites, and BigQuery behaviour cases. Every source
//! is a pinned public copy or an independently written fixture with provenance and
//! SHA-256 in [`manifest`]. See the crate README for the mapping, the counts and what is left out.
//!
//! * [`report`]: families, splits, evidence kinds, outcomes and counts.
//! * [`run`]: the offline sample, explicit local inputs for extended runs, selection and replay.
//! * [`dataform`], [`sqlfiles`]: structural checks of public projects (no data, nothing executed).
//! * [`engine`], [`edge`], [`udf`]: executed checks with the in-memory evaluator, against the suite's
//!   expected output, hand-written BigQuery results, or BigQuery Utils' expected values.
//! * [`checks`]: parse, format and reparse, types, and the rewrite pipeline judged by proof and
//!   structure or by execution.
//! * [`adjudication`]: the ledger every failure must be listed in.
//! * [`split`]: the held-out rule. [`log`]: resumable record logs.
//!
//! Nothing here uses the network, credentials or a warehouse, and nothing writes files except the
//! paths an extended run is given.

pub mod adjudication;
pub mod checks;
pub mod dataform;
pub mod edge;
pub mod engine;
pub mod log;
pub mod manifest;
mod md5;
pub mod report;
pub mod run;
pub mod slt;
pub mod split;
pub mod sqlfiles;
pub mod udf;
pub mod values;

pub use adjudication::Ledger;
pub use manifest::Manifest;
pub use report::{CheckRecord, Evidence, Family, Outcome, Report, Split};
pub use run::{run, run_streaming, Inputs, Selection};

//! Local SQL and Dataform analysis through ordinary Rust APIs.
//!
//! ```
//! # #[cfg(feature = "prover")] {
//! use kumosql::prover::{prove_equivalent, ProveOptions};
//!
//! let proof = prove_equivalent("SELECT 1 + 2 AS n", "SELECT 3 AS n", &ProveOptions::default());
//! assert!(proof.proven());
//! # }
//! ```
//!
//! KumoSQL has no telemetry or central service. Parsing, proving, rewriting, in-memory
//! evaluation, and analysis of local projects run on the caller's machine.
//! Enable the `bigquery` feature to use the built-in HTTP transport, and explicitly call
//! a BigQuery API to send requests to your Google Cloud project.
//! The `mcp` feature exposes the protocol library for use with caller-provided streams.
//!
//! # Features
//!
//! Every module except `core` has a Cargo feature of the same name. The default `local`
//! feature turns on all of them except `mcp`, so `kumosql = "…"` exposes the same modules as
//! before. To build less, turn the defaults off and name a profile or module:
//!
//! | Feature | Modules exposed |
//! | --- | --- |
//! | `parser`, `formatter`, `sql` | `core`, `sql` |
//! | `prover` | `core`, `sql`, `prover` |
//! | `proof` | `core`, `sql`, `prover`, `facts`, `contracts`, `checks` |
//! | `dataform`, `lineage`, `pipeline` | `core`, `sql`, `prover`, `facts`, `types`, `pipeline` |
//! | `rewrite` | the `pipeline` modules, `eval`, `rewrite` |
//! | `local` (default) | every module except `mcp` |
//! | `bigquery` | `bq`, with the built-in HTTPS transport (`bq::ReqwestTransport`) |
//! | `mcp` | `mcp` |
//!
//! With `prover`, the `types` feature also lets `prove_statements` infer the written column types
//! of `CREATE TABLE ... AS`, `CREATE VIEW ... AS` and `INSERT ... SELECT` pairs. Without it (as in
//! `proof`), pairs whose column types only inference would show to agree are Unknown.
//!
//! `docs/feature-profiles.md` lists every feature, the dependency counts of each profile and the
//! migration notes for `default-features = false`.
//!
//! # Query API (default or `rewrite`)
//!
//! For one query at a time, `Kumo` is the short path: tables, columns, lineage, checks,
//! formatting, inferred types and verified optimization, each cached on the `Query`.
//!
//! ```
//! # #[cfg(feature = "rewrite")] {
//! let query = kumosql::Kumo::new().query("SELECT a FROM d.t").unwrap();
//! assert_eq!(query.tables(), ["d.t"]);
//! # }
//! ```
//!
//! For editor buffers, `editor::Editor` wraps a `Kumo` with a bounded cache, byte limits,
//! deadlines and cooperative cancellation, and reports syntax errors as positioned diagnostics.

#[cfg(feature = "rewrite")]
pub mod editor;
#[cfg(feature = "rewrite")]
mod query;

#[cfg(feature = "rewrite")]
pub use query::{
    Checks, Formatted, Interpolation, Kumo, Lineage, Optimization, OptimizationStep, OutputColumn,
    Query, QueryError, Report, TableRef,
};

#[doc(inline)]
pub use kumosql_core as core;

#[cfg(feature = "analysis")]
#[doc(inline)]
pub use kumosql_analysis as analysis;
#[cfg(feature = "assets")]
#[doc(inline)]
pub use kumosql_assets as assets;
#[cfg(feature = "bq")]
#[doc(inline)]
pub use kumosql_bq as bq;
#[cfg(feature = "checks")]
#[doc(inline)]
pub use kumosql_checks as checks;
#[cfg(feature = "contracts")]
#[doc(inline)]
pub use kumosql_contracts as contracts;
#[cfg(feature = "duckdb")]
#[doc(inline)]
pub use kumosql_duckdb as duckdb;
#[cfg(feature = "eval")]
#[doc(inline)]
pub use kumosql_eval as eval;
#[cfg(feature = "facts")]
#[doc(inline)]
pub use kumosql_facts as facts;
#[cfg(feature = "mcp")]
#[doc(inline)]
pub use kumosql_mcp as mcp;
#[cfg(feature = "pipeline")]
#[doc(inline)]
pub use kumosql_pipeline as pipeline;
#[cfg(feature = "prover")]
#[doc(inline)]
pub use kumosql_prover as prover;
#[cfg(feature = "refactor")]
#[doc(inline)]
pub use kumosql_refactor as refactor;
#[cfg(feature = "rewrite")]
#[doc(inline)]
pub use kumosql_rewrite as rewrite;
#[cfg(feature = "rewrite")]
pub use kumosql_rewrite::{fix_sql, FixError, FixOutput, UniqueKeys, FIX_RULES};
#[cfg(feature = "sql")]
#[doc(inline)]
pub use kumosql_sql as sql;
#[cfg(feature = "types")]
#[doc(inline)]
pub use kumosql_types as types;

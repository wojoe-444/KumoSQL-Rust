//! Local SQL and Dataform analysis through ordinary Rust APIs.
//!
//! ```
//! use kumosql::prover::{prove_equivalent, ProveOptions};
//!
//! let proof = prove_equivalent("SELECT 1 + 2 AS n", "SELECT 3 AS n", &ProveOptions::default());
//! assert!(proof.proven());
//! ```
//!
//! KumoSQL has no telemetry or central service. Parsing, proving, rewriting, in-memory
//! evaluation, and analysis of local projects run on the caller's machine.
//! Enable the `bigquery` feature to use the built-in HTTP transport, and explicitly call
//! a BigQuery API to send requests to your Google Cloud project.
//! The `mcp` feature exposes the protocol library for use with caller-provided streams.
//!
//! For one query at a time, [`Kumo`] is the short path: tables, columns, lineage, checks,
//! formatting, inferred types and verified optimization, each cached on the [`Query`].
//!
//! ```
//! let query = kumosql::Kumo::new().query("SELECT a FROM d.t")?;
//! assert_eq!(query.tables(), ["d.t"]);
//! # Ok::<(), kumosql::QueryError>(())
//! ```

pub mod editor;
mod query;

pub use query::{
    Checks, Formatted, Interpolation, Kumo, Lineage, Optimization, OptimizationStep, OutputColumn,
    Query, QueryError, Report, TableRef,
};

#[doc(inline)]
pub use kumosql_analysis as analysis;
#[doc(inline)]
pub use kumosql_assets as assets;
#[doc(inline)]
pub use kumosql_bq as bq;
#[doc(inline)]
pub use kumosql_checks as checks;
#[doc(inline)]
pub use kumosql_contracts as contracts;
#[doc(inline)]
pub use kumosql_core as core;
#[doc(inline)]
pub use kumosql_duckdb as duckdb;
#[doc(inline)]
pub use kumosql_eval as eval;
#[doc(inline)]
pub use kumosql_facts as facts;
#[cfg(feature = "mcp")]
#[doc(inline)]
pub use kumosql_mcp as mcp;
#[doc(inline)]
pub use kumosql_pipeline as pipeline;
#[doc(inline)]
pub use kumosql_prover as prover;
#[doc(inline)]
pub use kumosql_refactor as refactor;
#[doc(inline)]
pub use kumosql_rewrite as rewrite;
#[doc(inline)]
pub use kumosql_sql as sql;
#[doc(inline)]
pub use kumosql_types as types;

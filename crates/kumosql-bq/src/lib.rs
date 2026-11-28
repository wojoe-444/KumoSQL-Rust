//! Read-only BigQuery access for KumoSQL-Rust.
//!
//! * [`auth`]: credentials in a fixed order of preference (explicit token, `BQ_ACCESS_TOKEN`,
//!   `GOOGLE_APPLICATION_CREDENTIALS_JSON`, `GOOGLE_APPLICATION_CREDENTIALS`, the default
//!   Application Default Credentials file, then `gcloud auth print-access-token`) and the
//!   non-secret [`auth::ExecutionContext`] namespace that cache keys are bound to.
//! * [`rs256`]: the built-in, pure-Rust RS256 [`RsaJwtSigner`] that signs service-account JWTs (PKCS#8 or PKCS#1 PEM
//!   keys), so `GOOGLE_APPLICATION_CREDENTIALS` service-account keys work with no extra setup.
//! * [`transport`]: the [`transport::BqTransport`] trait, a [`transport::MockTransport`] so every
//!   test runs offline, and (with the `reqwest-transport` feature) `ReqwestTransport`, the real
//!   HTTP transport over reqwest's blocking client.
//! * [`dryrun`]: free dry runs, output-schema comparison for rewrites, table schemas, and
//!   [`dryrun::run_bounded_query`] (dry run first, byte cap, job label, row cap).
//! * [`catalog`]: projects, datasets, tables, routines and schemas, with an in-memory and
//!   on-disk cache (`catalog-cache.json`).
//! * [`schema_fetch`]: the opt-in lookup of columns for tables a project reads but does not define.
//! * [`access_cache`]: per-account memory of denied tables, readable tables with their full-scan
//!   size, and dry-run estimates, plus [`access_cache::check_access_and_cost`].
//!
//! Nothing here writes to BigQuery: every request is a metadata read, a dry run, or a
//! read-only query guarded by a byte cap.
//!
//! # Features
//!
//! * `reqwest-transport` (off by default): compiles `transport::ReqwestTransport`. Every API in
//!   this crate takes an `Arc<dyn BqTransport>` or `&dyn BqTransport`, so the HTTP stack is only
//!   built by the crate that actually talks to BigQuery.

pub mod access_cache;
pub mod auth;
pub mod catalog;
pub mod dryrun;
pub mod env;
pub mod error;
pub mod rs256;
pub mod schema_fetch;
pub mod settings;
pub mod sql_validation;
pub mod transport;
pub mod util;

pub use access_cache::{check_access_and_cost, human_bytes, AccessCache, Assessment, CostCheck};
pub use auth::{
    execution_context, AccessToken, AuthError, Authenticator, CredentialSource, ExecutionContext,
    JwtSigner, SecretString, TokenProvider,
};
pub use catalog::{
    partitioning_of, table_metadata_from, Catalog, CatalogError, CatalogOptions, TableMetadata,
    TablePartitioning,
};
pub use dryrun::{
    bytes_accuracy_label, check_rewrite, dry_run, fetch_table_schemas, run_bounded_query,
    BoundedQueryOptions, DryRunResult, Field, QueryRun, RewriteCheck, RewriteOutcome,
};
pub use env::{EnvSource, MapEnv, ProcessEnv};
pub use error::BqError;
pub use rs256::RsaJwtSigner;
pub use schema_fetch::{ResolveStats, SchemaFetcher};
pub use settings::StateStore;
#[cfg(feature = "reqwest-transport")]
pub use transport::ReqwestTransport;
pub use transport::{BqTransport, HttpResponse, MockTransport, TransportError};
pub use util::{Clock, ManualClock};

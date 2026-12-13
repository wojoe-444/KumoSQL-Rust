//! Prototype for issue #317: the boundary KumoSQL would keep if BigQuery authentication or HTTPS
//! were delegated to maintained libraries. See README.md for the study and its recommendation.
//!
//! Nothing here is used by a shipped crate. Every test runs offline: BigQuery and token endpoints
//! are `kumosql_bq::MockTransport`, fake credentials, or a server on 127.0.0.1.

pub mod guard;
pub mod library_token;

pub use guard::{Destinations, GuardedTransport, Method, RequestKind, RetryPolicy, REFUSED};
pub use library_token::{
    ExternalCredentials, ExternalError, ExternalErrorKind, ExternalToken, LibraryTokenProvider,
};

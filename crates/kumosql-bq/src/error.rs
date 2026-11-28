//! The crate's umbrella error type.

use thiserror::Error;

use crate::access_cache::human_bytes;
use crate::auth::AuthError;
use crate::catalog::CatalogError;
use crate::transport::TransportError;

/// Anything a BigQuery call in this crate can fail with. Messages are written for a person and
/// never contain a token, a private key, or the SQL text.
#[derive(Debug, Error)]
pub enum BqError {
    /// No usable credentials, or they could not be refreshed.
    #[error(transparent)]
    Auth(#[from] AuthError),

    /// BigQuery could not be reached, or answered with something that is not JSON.
    #[error(transparent)]
    Transport(#[from] TransportError),

    /// A catalog (metadata) request failed.
    #[error(transparent)]
    Catalog(#[from] CatalogError),

    /// The input was refused before anything was sent (an invalid table path, a query that is
    /// not one read-only SELECT, an invalid label, ...).
    #[error("{0}")]
    InvalidInput(String),

    /// No billing project was chosen in Settings.
    #[error("A billing project is needed to run queries. Choose one under BigQuery projects in Settings.")]
    BillingProjectRequired,

    /// The dry run that precedes every query was rejected by BigQuery.
    #[error("BigQuery rejected the query: {0}")]
    Rejected(String),

    /// BigQuery answered a request with an error.
    #[error("{message}")]
    Api { status: u16, message: String },

    /// The dry-run estimate is over the byte cap, so the query was not run.
    #[error(
        "the query would process about {}, over the {} cap. Name the columns you need instead of `*` \
         (BigQuery bills the columns it reads) and filter on the table's partition column; \
         LIMIT does not cut bytes",
        human_bytes(*.estimated), human_bytes(*.cap)
    )]
    OverCap { estimated: u64, cap: u64 },

    /// The query returned more rows than the caller allowed.
    #[error("the query returns more than {0} rows; narrow it")]
    TooManyRows(usize),

    /// The query job did not complete before the polling deadline.
    #[error("the query did not finish in time; try again or make it cheaper")]
    Timeout,

    /// Local state (`state.json`) could not be written.
    #[error("could not save settings: {0}")]
    State(String),
}

impl From<BqError> for kumosql_core::KumoError {
    fn from(error: BqError) -> Self {
        kumosql_core::KumoError::BigQuery(error.to_string())
    }
}

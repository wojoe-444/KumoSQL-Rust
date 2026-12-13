//! The boundary at which a maintained auth library could supply tokens to KumoSQL.
//!
//! [`ExternalCredentials`] is the narrow, blocking shape an adapter over a library would expose:
//! one already-constructed credential, chosen by the caller, that returns a token or a classified
//! error. It deliberately has no "find credentials" entry point, so a library's discovery chain
//! (environment variables, well-known files, the metadata server, the gcloud CLI) is never reached
//! through it. [`LibraryTokenProvider`] turns such a credential into a [`TokenProvider`] with the
//! policy KumoSQL already applies to its own tokens:
//!
//! * a token is reused until shortly before it expires, and never longer than
//!   [`kumosql_bq::auth::TOKEN_CACHE_SECONDS`];
//! * concurrent callers share one refresh;
//! * a failed refresh is not retried on every call: further calls fail fast for a cool-down, so a
//!   broken credential cannot turn each BigQuery request into a token-endpoint request;
//! * while the previous token has not actually expired it is still served after a failed refresh;
//! * the library's own error text is never shown: only its class reaches [`AuthError`].

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use kumosql_bq::auth::TOKEN_CACHE_SECONDS;
use kumosql_bq::util::{system_clock, Clock};
use kumosql_bq::{AuthError, CredentialSource, SecretString, TokenProvider};

/// A token from an external credential.
#[derive(Debug, Clone)]
pub struct ExternalToken {
    pub value: SecretString,
    /// Seconds since the epoch, when the library knows it.
    pub expires_at: Option<f64>,
}

/// How an external credential failed. Only the class is ever displayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalErrorKind {
    /// Network trouble or a 5xx answer: a later attempt may work.
    Transient,
    /// The token request did not finish in time.
    Timeout,
    /// The credential was refused (`invalid_grant`, a revoked key, a disabled account).
    Rejected,
}

/// An external credential's failure. `detail` is the library's own text: it may contain a URL, a
/// response body or worse, so it is kept for a caller's debugger and never formatted.
#[derive(Clone)]
pub struct ExternalError {
    pub kind: ExternalErrorKind,
    detail: String,
}

impl ExternalError {
    pub fn new(kind: ExternalErrorKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
        }
    }

    /// The library's raw text, for code that has a reason to look at it. Never log it.
    pub fn untrusted_detail(&self) -> &str {
        &self.detail
    }
}

impl std::fmt::Debug for ExternalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExternalError")
            .field("kind", &self.kind)
            .field("detail", &"<redacted>")
            .finish()
    }
}

/// One caller-chosen credential from a maintained library, behind a blocking call.
pub trait ExternalCredentials: Send + Sync {
    fn fetch(&self) -> Result<ExternalToken, ExternalError>;
}

/// Refresh this long before the library's stated expiry.
pub const EXPIRY_MARGIN_SECONDS: f64 = 60.0;
/// After a failed refresh, fail fast for this long before asking the library again.
pub const FAILURE_COOLDOWN_SECONDS: f64 = 30.0;

struct State {
    token: Option<(
        SecretString,
        f64, /* refresh at */
        f64, /* hard expiry */
    )>,
    failed: Option<(ExternalErrorKind, f64 /* retry after */)>,
}

/// A [`TokenProvider`] over an [`ExternalCredentials`].
pub struct LibraryTokenProvider<C: ExternalCredentials> {
    credentials: C,
    clock: Clock,
    state: Mutex<State>,
    attempts: AtomicU64,
    obtained: AtomicU64,
}

impl<C: ExternalCredentials> LibraryTokenProvider<C> {
    pub fn new(credentials: C) -> Self {
        Self {
            credentials,
            clock: system_clock(),
            state: Mutex::new(State {
                token: None,
                failed: None,
            }),
            attempts: AtomicU64::new(0),
            obtained: AtomicU64::new(0),
        }
    }

    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// How many times the library was asked for a token (successful or not).
    pub fn attempts(&self) -> u64 {
        self.attempts.load(Ordering::Relaxed)
    }

    pub fn credentials(&self) -> &C {
        &self.credentials
    }

    fn failure(kind: ExternalErrorKind) -> AuthError {
        let reason = match kind {
            ExternalErrorKind::Transient => {
                "the credential provider could not reach its token service"
            }
            ExternalErrorKind::Timeout => "the credential provider timed out",
            ExternalErrorKind::Rejected => {
                "the credential was refused; sign in again or choose other credentials"
            }
        };
        // A production version would add `CredentialSource::External`; the prototype reuses
        // `Explicit` because the caller handed the credential in.
        AuthError::Refresh {
            origin: CredentialSource::Explicit,
            reason: reason.to_string(),
        }
    }
}

impl<C: ExternalCredentials> TokenProvider for LibraryTokenProvider<C> {
    fn token(&self) -> Result<String, AuthError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = (self.clock)();
        if let Some((token, refresh_at, _)) = &state.token {
            if now < *refresh_at {
                return Ok(token.expose().to_string());
            }
        }
        let stale = state
            .token
            .as_ref()
            .filter(|(_, _, hard)| now < *hard)
            .map(|(token, _, _)| token.expose().to_string());
        if let Some((kind, retry_after)) = state.failed {
            if now < retry_after {
                return stale.ok_or_else(|| Self::failure(kind));
            }
        }
        self.attempts.fetch_add(1, Ordering::Relaxed);
        match self.credentials.fetch() {
            Ok(fresh) => {
                let hard = fresh
                    .expires_at
                    .unwrap_or(now + TOKEN_CACHE_SECONDS)
                    .min(now + TOKEN_CACHE_SECONDS + EXPIRY_MARGIN_SECONDS);
                let refresh_at = (hard - EXPIRY_MARGIN_SECONDS).max(now);
                let value = fresh.value.expose().to_string();
                if value.is_empty() {
                    state.failed =
                        Some((ExternalErrorKind::Rejected, now + FAILURE_COOLDOWN_SECONDS));
                    return Err(Self::failure(ExternalErrorKind::Rejected));
                }
                state.token = Some((fresh.value, refresh_at, hard));
                state.failed = None;
                self.obtained.fetch_add(1, Ordering::Relaxed);
                Ok(value)
            }
            Err(error) => {
                state.failed = Some((error.kind, now + FAILURE_COOLDOWN_SECONDS));
                stale.ok_or_else(|| Self::failure(error.kind))
            }
        }
    }

    fn refreshes(&self) -> u64 {
        self.obtained.load(Ordering::Relaxed)
    }
}

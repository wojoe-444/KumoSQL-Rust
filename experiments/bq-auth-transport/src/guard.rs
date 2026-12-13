//! A policy layer around any [`BqTransport`]: where requests may go, which ones may be retried,
//! and what an error may say.
//!
//! This is the piece KumoSQL keeps however the HTTP client or the credential code is supplied. A
//! maintained HTTP client can sit underneath (`ReqwestTransport` already does); the decisions
//! below stay in KumoSQL because they depend on what a request means for the caller's bill:
//!
//! * **Destinations.** Only the configured BigQuery API base and token endpoints are reachable.
//!   Everything else (another host, plain `http`, the metadata server, a look-alike host name) is
//!   refused before the inner transport sees it.
//! * **Retries.** Only requests that cannot start billable work are retried: catalog `GET`s,
//!   `getQueryResults` polls, dry runs and token exchanges. `jobs.query` and non-dry-run
//!   `jobs.insert` are sent exactly once. BigQuery documents that a `requestId` does not make a
//!   read-only query idempotent, so a retry after a timeout can start a second billed job.
//! * **Diagnostics.** Errors that pass through are cut to a short, fixed shape with URLs, bearer
//!   tokens and OAuth fields removed, so a lower layer's message cannot leak a project path or a
//!   secret.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kumosql_bq::transport::{BIGQUERY_API, OAUTH_TOKEN_URL};
use kumosql_bq::{BqTransport, HttpResponse, TransportError};
use serde_json::Value;
use url::Url;

/// What a request can cost or change, decided from its method, path and body only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestKind {
    /// A metadata `GET` (projects, datasets, tables, routines).
    Metadata,
    /// `GET .../queries/{jobId}`: polls or pages an existing job; starts nothing.
    QueryResults,
    /// `POST .../jobs` with `configuration.dryRun == true`: free, starts nothing.
    DryRun,
    /// A form `POST` to a token endpoint.
    TokenExchange,
    /// `POST .../queries`, or `POST .../jobs` that is not a dry run: may start billable work.
    Billable,
}

impl RequestKind {
    /// Whether sending the request twice cannot start a second job.
    pub fn retry_safe(self) -> bool {
        !matches!(self, RequestKind::Billable)
    }
}

/// The endpoints a guarded transport may reach.
#[derive(Debug, Clone)]
pub struct Destinations {
    api: Url,
    token_endpoints: Vec<Url>,
}

impl Default for Destinations {
    fn default() -> Self {
        Self::new(BIGQUERY_API, &[OAUTH_TOKEN_URL]).expect("built-in endpoints parse")
    }
}

impl Destinations {
    /// `api` is the base every BigQuery URL must start with; `token_endpoints` are the exact token
    /// URLs credential refreshes may post to. Both must be `https`.
    pub fn new(api: &str, token_endpoints: &[&str]) -> Result<Self, String> {
        let parse = |raw: &str| -> Result<Url, String> {
            let url = Url::parse(raw).map_err(|_| "an endpoint is not a URL".to_string())?;
            if url.scheme() != "https" || url.host_str().is_none() {
                return Err("endpoints must be https URLs with a host".to_string());
            }
            Ok(url)
        };
        Ok(Self {
            api: parse(api)?,
            token_endpoints: token_endpoints
                .iter()
                .map(|raw| parse(raw))
                .collect::<Result<_, _>>()?,
        })
    }

    /// Plain-`http` endpoints for local test servers only; production keeps [`Destinations::new`].
    pub fn local_for_tests(api: &str, token_endpoints: &[&str]) -> Self {
        let parse = |raw: &str| Url::parse(raw).expect("test endpoint");
        Self {
            api: parse(api),
            token_endpoints: token_endpoints.iter().map(|raw| parse(raw)).collect(),
        }
    }

    fn same_origin(a: &Url, b: &Url) -> bool {
        a.scheme() == b.scheme()
            && a.host_str().map(str::to_ascii_lowercase)
                == b.host_str().map(str::to_ascii_lowercase)
            && a.port_or_known_default() == b.port_or_known_default()
    }

    fn is_api(&self, url: &Url) -> bool {
        let base = self.api.path().trim_end_matches('/');
        Self::same_origin(url, &self.api)
            && url.username().is_empty()
            && url.password().is_none()
            && (url.path() == base || url.path().starts_with(&format!("{base}/")))
    }

    fn is_token_endpoint(&self, url: &Url) -> bool {
        self.token_endpoints.iter().any(|allowed| {
            Self::same_origin(url, allowed)
                && url.path() == allowed.path()
                && url.query().is_none()
                && url.username().is_empty()
        })
    }
}

/// How often and how patiently retry-safe requests are repeated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Total attempts for a retry-safe request, the first included. 1 turns retries off.
    pub max_attempts: u32,
    /// The wait before the first retry; doubled for each later one.
    pub base_delay: Duration,
    /// The longest single wait.
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            base_delay: Duration::from_millis(250),
            max_delay: Duration::from_secs(4),
        }
    }
}

impl RetryPolicy {
    fn delay(&self, retry: u32) -> Duration {
        let factor = 1u32
            .checked_shl(retry.saturating_sub(1))
            .unwrap_or(u32::MAX);
        self.base_delay
            .checked_mul(factor)
            .unwrap_or(self.max_delay)
            .min(self.max_delay)
    }
}

/// Waits between attempts; tests record the waits instead of sleeping.
pub type Sleeper = Arc<dyn Fn(Duration) + Send + Sync>;

/// Counts kept for tests and for a caller's own logs. No URL, SQL or token is kept.
#[derive(Debug, Default)]
pub struct GuardStats {
    pub sent: AtomicU64,
    pub retried: AtomicU64,
    pub refused: AtomicU64,
}

/// A [`BqTransport`] that enforces [`Destinations`], retries only retry-safe requests under a
/// [`RetryPolicy`], and redacts the errors it returns.
pub struct GuardedTransport<T: BqTransport> {
    inner: T,
    destinations: Destinations,
    policy: RetryPolicy,
    sleeper: Sleeper,
    pub stats: GuardStats,
    waits: Mutex<Vec<Duration>>,
}

impl<T: BqTransport> std::fmt::Debug for GuardedTransport<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuardedTransport")
            .field("policy", &self.policy)
            .field("stats", &self.stats)
            .finish()
    }
}

/// HTTP statuses worth one more try for a retry-safe request.
fn transient_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504)
}

/// The fixed text of a refusal. It never repeats the URL (which carries project and table names).
pub const REFUSED: &str =
    "request refused: destination is not an allowed BigQuery or token endpoint";

impl<T: BqTransport> GuardedTransport<T> {
    pub fn new(inner: T, destinations: Destinations, policy: RetryPolicy) -> Self {
        Self {
            inner,
            destinations,
            policy,
            sleeper: Arc::new(std::thread::sleep),
            stats: GuardStats::default(),
            waits: Mutex::new(Vec::new()),
        }
    }

    pub fn with_sleeper(mut self, sleeper: Sleeper) -> Self {
        self.sleeper = sleeper;
        self
    }

    pub fn inner(&self) -> &T {
        &self.inner
    }

    /// Every wait between attempts so far.
    pub fn waits(&self) -> Vec<Duration> {
        self.waits.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Classify a request the way [`GuardedTransport`] does; `None` when it may not be sent.
    pub fn classify(&self, method: Method, url: &str, body: Option<&Value>) -> Option<RequestKind> {
        let parsed = Url::parse(url).ok()?;
        match method {
            Method::Form => self
                .destinations
                .is_token_endpoint(&parsed)
                .then_some(RequestKind::TokenExchange),
            Method::Get if self.destinations.is_api(&parsed) => {
                let path = parsed.path();
                let is_results = path
                    .rsplit_once("/queries/")
                    .is_some_and(|(_, id)| !id.is_empty() && !id.contains('/'));
                Some(if is_results {
                    RequestKind::QueryResults
                } else {
                    RequestKind::Metadata
                })
            }
            Method::Post if self.destinations.is_api(&parsed) => {
                let dry = parsed.path().ends_with("/jobs")
                    && body
                        .and_then(|b| b.pointer("/configuration/dryRun"))
                        .and_then(Value::as_bool)
                        == Some(true);
                Some(if dry {
                    RequestKind::DryRun
                } else {
                    RequestKind::Billable
                })
            }
            _ => None,
        }
    }

    fn run<F>(&self, kind: Option<RequestKind>, mut send: F) -> Result<HttpResponse, TransportError>
    where
        F: FnMut() -> Result<HttpResponse, TransportError>,
    {
        let Some(kind) = kind else {
            self.stats.refused.fetch_add(1, Ordering::Relaxed);
            return Err(TransportError::Connect(REFUSED.to_string()));
        };
        let attempts = if kind.retry_safe() {
            self.policy.max_attempts.max(1)
        } else {
            1
        };
        let mut attempt = 1;
        loop {
            self.stats.sent.fetch_add(1, Ordering::Relaxed);
            let outcome = send();
            let transient = match &outcome {
                Ok(response) => transient_status(response.status),
                Err(TransportError::Connect(_)) => true,
                Err(TransportError::Decode { .. }) => false,
            };
            if !transient || attempt >= attempts {
                return outcome.map_err(redact_error);
            }
            let wait = self.policy.delay(attempt);
            self.waits
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(wait);
            (self.sleeper)(wait);
            self.stats.retried.fetch_add(1, Ordering::Relaxed);
            attempt += 1;
        }
    }
}

/// The request shapes [`BqTransport`] has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Form,
}

impl<T: BqTransport> BqTransport for GuardedTransport<T> {
    fn post_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &Value,
    ) -> Result<HttpResponse, TransportError> {
        let kind = self.classify(Method::Post, url, Some(body));
        self.run(kind, || self.inner.post_json(url, headers, body))
    }

    fn get_json(
        &self,
        url: &str,
        headers: &[(String, String)],
    ) -> Result<HttpResponse, TransportError> {
        let kind = self.classify(Method::Get, url, None);
        self.run(kind, || self.inner.get_json(url, headers))
    }

    fn post_form(
        &self,
        url: &str,
        headers: &[(String, String)],
        form: &[(String, String)],
    ) -> Result<HttpResponse, TransportError> {
        let kind = self.classify(Method::Form, url, None);
        self.run(kind, || self.inner.post_form(url, headers, form))
    }
}

/// Strip what a lower layer's message must not carry: URLs, bearer tokens, Google access-token and
/// refresh-token shapes, OAuth form fields and PEM blocks. The result is at most 200 characters.
pub fn redact(text: &str) -> String {
    let mut words = Vec::new();
    let mut skip_next = false;
    for word in text.split_whitespace() {
        if skip_next {
            skip_next = false;
            words.push("<redacted>");
            continue;
        }
        let lower = word.to_ascii_lowercase();
        if lower.contains("-----begin") {
            // Whatever follows a PEM header may be key material: drop the rest of the message.
            words.push("<redacted>");
            break;
        }
        if lower == "bearer" {
            words.push(word);
            skip_next = true;
            continue;
        }
        let secret = lower.contains("://")
            || lower.starts_with("ya29.")
            || lower.starts_with("1//")
            || lower.contains("-----")
            || [
                "access_token",
                "refresh_token",
                "client_secret",
                "assertion",
                "private_key",
            ]
            .iter()
            .any(|field| lower.contains(field))
            || word.len() > 48;
        words.push(if secret { "<redacted>" } else { word });
    }
    let joined = words.join(" ");
    if joined.chars().count() > 200 {
        joined.chars().take(200).collect::<String>() + "..."
    } else {
        joined
    }
}

fn redact_error(error: TransportError) -> TransportError {
    match error {
        TransportError::Connect(message) => TransportError::Connect(redact(&message)),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kumosql_bq::MockTransport;
    use serde_json::json;

    fn guard() -> GuardedTransport<MockTransport> {
        GuardedTransport::new(
            MockTransport::new(),
            Destinations::default(),
            RetryPolicy::default(),
        )
        .with_sleeper(Arc::new(|_| {}))
    }

    #[test]
    fn classifies_requests_by_what_they_can_start() {
        let g = guard();
        let api = BIGQUERY_API;
        assert_eq!(
            g.classify(Method::Get, &format!("{api}/projects/p/datasets"), None),
            Some(RequestKind::Metadata)
        );
        assert_eq!(
            g.classify(
                Method::Get,
                &format!("{api}/projects/p/queries/job_1?timeoutMs=1"),
                None
            ),
            Some(RequestKind::QueryResults)
        );
        let dry = json!({"configuration": {"dryRun": true, "query": {"query": "SELECT 1"}}});
        assert_eq!(
            g.classify(Method::Post, &format!("{api}/projects/p/jobs"), Some(&dry)),
            Some(RequestKind::DryRun)
        );
        let real_job = json!({"configuration": {"query": {"query": "SELECT 1"}}});
        assert_eq!(
            g.classify(
                Method::Post,
                &format!("{api}/projects/p/jobs"),
                Some(&real_job)
            ),
            Some(RequestKind::Billable)
        );
        // A dryRun flag on jobs.query is not trusted as free: only the jobs.insert dry run is.
        let query = json!({"query": "SELECT 1", "dryRun": true});
        assert_eq!(
            g.classify(
                Method::Post,
                &format!("{api}/projects/p/queries"),
                Some(&query)
            ),
            Some(RequestKind::Billable)
        );
        assert_eq!(
            g.classify(Method::Form, OAUTH_TOKEN_URL, None),
            Some(RequestKind::TokenExchange)
        );
    }

    #[test]
    fn refuses_other_destinations() {
        let g = guard();
        for url in [
            "http://bigquery.googleapis.com/bigquery/v2/projects/p/datasets",
            "https://bigquery.googleapis.com.attacker.example/bigquery/v2/projects/p/datasets",
            "https://user@bigquery.googleapis.com/bigquery/v2/projects/p/datasets",
            "https://bigquery.googleapis.com/bigqueryX/projects/p",
            "https://bigquery.googleapis.com:8443/bigquery/v2/projects/p/datasets",
            "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token",
            "http://169.254.169.254/computeMetadata/v1/project/project-id",
            "https://oauth2.googleapis.com/token",
            "not a url",
        ] {
            assert_eq!(g.classify(Method::Get, url, None), None, "{url}");
        }
        for url in [
            "https://oauth2.googleapis.com/token?x=1",
            "https://oauth2.googleapis.com/token2",
            "https://accounts.google.com/o/oauth2/token",
            "https://bigquery.googleapis.com/bigquery/v2/projects/p/jobs",
        ] {
            assert_eq!(g.classify(Method::Form, url, None), None, "{url}");
        }
        let error = g
            .get_json(
                "https://attacker.example/projects/secret-project/datasets",
                &[],
            )
            .unwrap_err();
        assert_eq!(error, TransportError::Connect(REFUSED.to_string()));
        assert_eq!(g.inner().request_count(), 0);
        assert_eq!(g.stats.refused.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn retry_delays_double_and_are_capped() {
        let policy = RetryPolicy {
            max_attempts: 10,
            base_delay: Duration::from_millis(100),
            max_delay: Duration::from_millis(500),
        };
        let delays: Vec<u128> = (1..=5).map(|n| policy.delay(n).as_millis()).collect();
        assert_eq!(delays, [100, 200, 400, 500, 500]);
        assert_eq!(policy.delay(64), Duration::from_millis(500));
    }

    #[test]
    fn redaction_removes_urls_tokens_and_keys() {
        let raw = "error sending request for url (https://bigquery.googleapis.com/bigquery/v2/projects/secret-proj/queries): \
                   Authorization: Bearer ya29.a0AfH6SMfake refresh_token=1//0fake-refresh \
                   -----BEGIN PRIVATE KEY----- MIIEfake";
        let clean = redact(raw);
        for secret in [
            "secret-proj",
            "ya29.",
            "1//0fake",
            "PRIVATE KEY",
            "MIIEfake",
            "https://",
        ] {
            assert!(!clean.contains(secret), "{secret} survived in {clean}");
        }
        assert!(clean.starts_with("error sending request"));
        assert!(redact(&"x ".repeat(500)).len() <= 203);
    }
}

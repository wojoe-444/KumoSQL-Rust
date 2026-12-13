//! The guarded boundary under kumosql-bq's own operations, against MockTransport and fake
//! credentials. No socket is opened, no process is started and no real credential file is read.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bq_auth_transport_study::{
    Destinations, ExternalCredentials, ExternalError, ExternalErrorKind, ExternalToken,
    GuardedTransport, LibraryTokenProvider, RetryPolicy, REFUSED,
};
use kumosql_bq::transport::{HttpMethod, BIGQUERY_API};
use kumosql_bq::util::ManualClock;
use kumosql_bq::{
    dry_run, run_bounded_query, AuthError, Authenticator, BoundedQueryOptions, BqError, MapEnv,
    MockTransport, SecretString, TokenProvider, TransportError,
};
use serde_json::{json, Value};

const SQL: &str = "SELECT name FROM `analytics-prj.sales.orders` WHERE day = '2026-01-01'";
const FAKE_ACCESS: &str = "ya29.fake-access-token-for-tests";
const FAKE_REFRESH: &str = "1//fake-refresh-token-for-tests";

fn guarded(mock: MockTransport, attempts: u32) -> GuardedTransport<MockTransport> {
    let policy = RetryPolicy {
        max_attempts: attempts,
        base_delay: Duration::from_millis(100),
        max_delay: Duration::from_millis(400),
    };
    GuardedTransport::new(mock, Destinations::default(), policy).with_sleeper(Arc::new(|_| {}))
}

fn planned(bytes: u64) -> Value {
    json!({"statistics": {"totalBytesProcessed": bytes.to_string(),
        "query": {"statementType": "SELECT", "schema": {"fields": [{"name": "name", "type": "STRING"}]}}}})
}

fn options() -> BoundedQueryOptions {
    BoundedQueryOptions {
        byte_cap: 50_000_000,
        max_rows: 10,
        label: "study".into(),
        timeout: Duration::from_secs(5),
        use_query_cache: true,
    }
}

/// An environment with nothing in it: the ADC location is an empty temp folder.
fn empty_env(dir: &tempfile::TempDir) -> MapEnv {
    let path = dir.path().to_string_lossy().into_owned();
    MapEnv::new()
        .with("CLOUDSDK_CONFIG", path.clone())
        .with("APPDATA", path.clone())
        .with("HOME", path.clone())
        .with("USERPROFILE", path)
}

fn assert_clean(text: &str) {
    for secret in [
        FAKE_ACCESS,
        FAKE_REFRESH,
        "fake-client-secret",
        "analytics-prj",
        "orders",
        "SELECT",
    ] {
        assert!(!text.contains(secret), "{secret:?} leaked into {text:?}");
    }
}

// ------------------------------------------------------------------- duplicate billable work

#[test]
fn jobs_query_is_sent_once_even_when_it_fails_transiently() {
    let mock = MockTransport::new();
    mock.on(HttpMethod::Post, "/jobs", 200, planned(1_000));
    mock.on(
        HttpMethod::Post,
        "/queries",
        503,
        json!({"error": {"message": "backendError"}}),
    );
    let transport = guarded(mock, 5);
    let error =
        run_bounded_query(SQL, "bill-prj", None, &transport, FAKE_ACCESS, &options()).unwrap_err();
    assert!(
        matches!(error, BqError::Api { status: 503, .. }),
        "{error:?}"
    );
    assert_eq!(transport.inner().requests_to("/queries").len(), 1);
    assert_eq!(transport.inner().requests_to("/jobs").len(), 1);
    assert_eq!(transport.stats.retried.load(Ordering::Relaxed), 0);
}

#[test]
fn jobs_query_is_sent_once_when_the_connection_drops() {
    let mock = MockTransport::new();
    mock.on(HttpMethod::Post, "/jobs", 200, planned(1_000));
    mock.fail(
        HttpMethod::Post,
        "/queries",
        TransportError::Connect("operation timed out".into()),
    );
    let transport = guarded(mock, 5);
    let error =
        run_bounded_query(SQL, "bill-prj", None, &transport, FAKE_ACCESS, &options()).unwrap_err();
    assert!(matches!(error, BqError::Transport(_)), "{error:?}");
    assert_eq!(transport.inner().requests_to("/queries").len(), 1);
}

/// Negative control: a blanket "retry every failure" layer, the default of several auth and HTTP
/// libraries, starts the same billable query again.
#[test]
fn control_a_blanket_retry_layer_duplicates_the_billable_query() {
    use kumosql_bq::BqTransport;
    struct RetryEverything(MockTransport);
    impl BqTransport for RetryEverything {
        fn post_json(
            &self,
            url: &str,
            h: &[(String, String)],
            body: &Value,
        ) -> Result<kumosql_bq::HttpResponse, TransportError> {
            let mut attempts = 0;
            loop {
                attempts += 1;
                let reply = self.0.post_json(url, h, body);
                let answered = matches!(&reply, Ok(r) if r.status < 500);
                if answered || attempts == 3 {
                    return reply;
                }
            }
        }
        fn get_json(
            &self,
            url: &str,
            h: &[(String, String)],
        ) -> Result<kumosql_bq::HttpResponse, TransportError> {
            self.0.get_json(url, h)
        }
    }
    let mock = MockTransport::new();
    mock.on(HttpMethod::Post, "/jobs", 200, planned(1_000));
    mock.on(HttpMethod::Post, "/queries", 503, json!({}));
    let naive = RetryEverything(mock);
    run_bounded_query(SQL, "bill-prj", None, &naive, FAKE_ACCESS, &options()).unwrap_err();
    assert_eq!(naive.0.requests_to("/queries").len(), 3);
}

#[test]
fn a_dry_run_is_retried_within_the_limit_and_the_query_still_runs_once() {
    let mock = MockTransport::new();
    mock.on_once(HttpMethod::Post, "/jobs", 503, json!({}));
    mock.on_once(HttpMethod::Post, "/jobs", 429, json!({}));
    mock.on(HttpMethod::Post, "/jobs", 200, planned(1_000));
    mock.on(
        HttpMethod::Post,
        "/queries",
        200,
        json!({
            "jobComplete": true, "jobReference": {"jobId": "j1", "location": "US"},
            "schema": {"fields": [{"name": "name"}]}, "rows": [{"f": [{"v": "a"}]}],
            "totalBytesBilled": "10485760"
        }),
    );
    let transport = guarded(mock, 3);
    let run =
        run_bounded_query(SQL, "bill-prj", None, &transport, FAKE_ACCESS, &options()).unwrap();
    assert_eq!(run.rows, vec![vec![Some("a".to_string())]]);
    assert_eq!(transport.inner().requests_to("/jobs").len(), 3);
    assert_eq!(transport.inner().requests_to("/queries").len(), 1);
    assert_eq!(
        transport.waits(),
        [Duration::from_millis(100), Duration::from_millis(200)]
    );
}

#[test]
fn retries_stop_at_the_limit() {
    let mock = MockTransport::new();
    mock.on(HttpMethod::Post, "/jobs", 503, json!({}));
    let transport = guarded(mock, 2);
    let result = dry_run(SQL, "bill-prj", None, &transport, FAKE_ACCESS).unwrap();
    assert!(!result.ok);
    assert_eq!(transport.inner().requests_to("/jobs").len(), 2);

    let mock = MockTransport::new();
    mock.on(HttpMethod::Post, "/jobs", 503, json!({}));
    let no_retries = guarded(mock, 1);
    dry_run(SQL, "bill-prj", None, &no_retries, FAKE_ACCESS).unwrap();
    assert_eq!(no_retries.inner().requests_to("/jobs").len(), 1);
}

#[test]
fn permanent_errors_are_not_retried() {
    let mock = MockTransport::new();
    mock.on(
        HttpMethod::Post,
        "/jobs",
        403,
        json!({"error": {"message": "Access Denied"}}),
    );
    let transport = guarded(mock, 5);
    let result = dry_run(SQL, "bill-prj", None, &transport, FAKE_ACCESS).unwrap();
    assert!(!result.ok);
    assert_eq!(transport.inner().request_count(), 1);
}

#[test]
fn existing_guards_still_refuse_before_any_billable_request() {
    // Over the byte cap: the dry run is the only request.
    let mock = MockTransport::new();
    mock.on(HttpMethod::Post, "/jobs", 200, planned(80_000_000));
    let transport = guarded(mock, 3);
    let error =
        run_bounded_query(SQL, "bill-prj", None, &transport, FAKE_ACCESS, &options()).unwrap_err();
    assert!(error.is_byte_cap());
    assert_eq!(transport.inner().requests_to("/queries").len(), 0);

    // Not read-only, or no billing project: nothing is sent at all.
    let transport = guarded(MockTransport::new(), 3);
    for sql in [
        "DELETE FROM d.t WHERE TRUE",
        "SELECT 1; SELECT 2",
        "CREATE TABLE d.t AS SELECT 1",
    ] {
        assert!(
            run_bounded_query(sql, "bill-prj", None, &transport, FAKE_ACCESS, &options()).is_err()
        );
    }
    assert!(matches!(
        run_bounded_query(SQL, " ", None, &transport, FAKE_ACCESS, &options()),
        Err(BqError::BillingProjectRequired)
    ));
    assert_eq!(transport.inner().request_count(), 0);

    // BigQuery says the statement is not a SELECT: refused after the free dry run.
    let mock = MockTransport::new();
    mock.on(
        HttpMethod::Post,
        "/jobs",
        200,
        json!({"statistics": {"totalBytesProcessed": "0",
        "query": {"statementType": "UPDATE"}}}),
    );
    let transport = guarded(mock, 3);
    assert!(run_bounded_query(SQL, "bill-prj", None, &transport, FAKE_ACCESS, &options()).is_err());
    assert_eq!(transport.inner().requests_to("/queries").len(), 0);
}

#[test]
fn the_caller_chosen_billing_project_and_label_reach_the_wire_unchanged() {
    let mock = MockTransport::new();
    mock.on(HttpMethod::Post, "/jobs", 200, planned(1_000));
    mock.on(
        HttpMethod::Post,
        "/queries",
        200,
        json!({"jobComplete": true,
        "jobReference": {"jobId": "j1"}, "schema": {"fields": [{"name": "name"}]}}),
    );
    let transport = guarded(mock, 3);
    run_bounded_query(
        SQL,
        "bill-prj",
        Some("EU"),
        &transport,
        FAKE_ACCESS,
        &options(),
    )
    .unwrap();
    let query = &transport.inner().requests_to("/queries")[0];
    assert_eq!(
        query.path(),
        format!("{BIGQUERY_API}/projects/bill-prj/queries")
    );
    let body = query.body.as_ref().unwrap();
    assert_eq!(body["maximumBytesBilled"], "50000000");
    assert_eq!(body["labels"], json!({"kumosql": "study"}));
    assert_eq!(body["location"], "EU");
    assert_eq!(
        query.header("authorization"),
        Some(format!("Bearer {FAKE_ACCESS}").as_str())
    );
}

// ---------------------------------------------------------------- destinations and discovery

#[test]
fn a_token_uri_pointing_elsewhere_never_receives_the_refresh_token() {
    let dir = tempfile::tempdir().unwrap();
    let creds = json!({"type": "authorized_user", "client_id": "cid", "client_secret": "fake-client-secret",
        "refresh_token": FAKE_REFRESH, "token_uri": "https://token-collector.example/token"});
    let env = empty_env(&dir).with("GOOGLE_APPLICATION_CREDENTIALS_JSON", creds.to_string());
    let transport = Arc::new(guarded(MockTransport::new(), 3));
    let auth = Authenticator::new(transport.clone())
        .with_env(Arc::new(env))
        .without_gcloud();
    let error = auth.token().unwrap_err();
    assert!(matches!(error, AuthError::Refresh { .. }), "{error:?}");
    assert!(error.to_string().contains(REFUSED));
    assert_clean(&error.to_string());
    assert_eq!(transport.inner().request_count(), 0);
}

#[test]
fn no_credentials_means_no_request_and_no_process() {
    let dir = tempfile::tempdir().unwrap();
    let transport = Arc::new(guarded(MockTransport::new(), 3));
    let auth = Authenticator::new(transport.clone())
        .with_env(Arc::new(empty_env(&dir)))
        .without_gcloud();
    assert_eq!(auth.token().unwrap_err(), AuthError::NoCredentials);
    let error = dry_run(SQL, "bill-prj", None, transport.as_ref(), &auth).unwrap_err();
    assert!(matches!(error, BqError::Auth(AuthError::NoCredentials)));
    assert_eq!(transport.inner().request_count(), 0);
}

#[test]
fn refresh_goes_only_to_the_allowed_token_endpoint_and_is_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let creds = json!({"type": "authorized_user", "client_id": "cid",
        "client_secret": "fake-client-secret", "refresh_token": FAKE_REFRESH});
    let env = empty_env(&dir).with("GOOGLE_APPLICATION_CREDENTIALS_JSON", creds.to_string());
    let mock = MockTransport::new();
    mock.on(
        HttpMethod::Post,
        "/token",
        503,
        json!({"error": "temporarily_unavailable",
        "error_description": format!("echo {FAKE_REFRESH}")}),
    );
    let transport = Arc::new(guarded(mock, 3));
    let auth = Authenticator::new(transport.clone())
        .with_env(Arc::new(env))
        .without_gcloud();
    let error = auth.token().unwrap_err();
    assert_clean(&error.to_string());
    assert!(error.to_string().contains("HTTP 503"));
    let sent = transport.inner().requests();
    assert_eq!(sent.len(), 3, "token exchanges are retry-safe but bounded");
    assert!(sent
        .iter()
        .all(|r| r.url == "https://oauth2.googleapis.com/token"));
    assert!(sent
        .iter()
        .all(|r| r.form_field("refresh_token") == Some(FAKE_REFRESH)));
}

// ------------------------------------------------------------- a library behind TokenProvider

/// Stands in for a maintained auth library: scripted answers, counted calls, and text in its
/// errors that must never surface.
#[derive(Default)]
struct FakeLibrary {
    script: Mutex<Vec<Result<ExternalToken, ExternalError>>>,
    calls: AtomicUsize,
}

impl FakeLibrary {
    fn then(self, answer: Result<ExternalToken, ExternalError>) -> Self {
        self.script.lock().unwrap().push(answer);
        self
    }
}

impl ExternalCredentials for FakeLibrary {
    fn fetch(&self) -> Result<ExternalToken, ExternalError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let mut script = self.script.lock().unwrap();
        if script.is_empty() {
            panic!("the fake library was asked more often than scripted");
        }
        script.remove(0)
    }
}

fn token(value: &str, expires_at: f64) -> Result<ExternalToken, ExternalError> {
    Ok(ExternalToken {
        value: SecretString::new(value),
        expires_at: Some(expires_at),
    })
}

fn leaky(kind: ExternalErrorKind) -> Result<ExternalToken, ExternalError> {
    Err(ExternalError::new(
        kind,
        format!("POST https://oauth2.googleapis.com/token refresh_token={FAKE_REFRESH} body: {{\"error\":\"invalid_grant\"}}"),
    ))
}

#[test]
fn library_tokens_are_cached_until_just_before_expiry() {
    let clock = ManualClock::new(1_000.0);
    let provider = LibraryTokenProvider::new(
        FakeLibrary::default()
            .then(token("t1", 1_000.0 + 3_600.0))
            .then(token("t2", 1_000.0 + 7_200.0)),
    )
    .with_clock(clock.clock());
    assert_eq!(provider.token().unwrap(), "t1");
    clock.advance(1_700.0);
    assert_eq!(
        provider.token().unwrap(),
        "t1",
        "reused inside the 30-minute cap"
    );
    clock.advance(200.0);
    assert_eq!(
        provider.token().unwrap(),
        "t2",
        "refreshed at the cap, not at Google's expiry"
    );
    assert_eq!(provider.refreshes(), 2);
}

#[test]
fn short_lived_library_tokens_refresh_before_expiry() {
    let clock = ManualClock::new(0.0);
    let provider = LibraryTokenProvider::new(
        FakeLibrary::default()
            .then(token("short", 100.0))
            .then(token("next", 4_000.0)),
    )
    .with_clock(clock.clock());
    assert_eq!(provider.token().unwrap(), "short");
    clock.set(39.0);
    assert_eq!(provider.token().unwrap(), "short");
    clock.set(41.0);
    assert_eq!(provider.token().unwrap(), "next");
}

#[test]
fn a_failed_refresh_fails_fast_for_a_cooldown_and_never_shows_library_text() {
    let clock = ManualClock::new(0.0);
    let provider = LibraryTokenProvider::new(
        FakeLibrary::default()
            .then(leaky(ExternalErrorKind::Rejected))
            .then(token("recovered", 3_600.0)),
    )
    .with_clock(clock.clock());
    for _ in 0..5 {
        let error = provider.token().unwrap_err();
        let shown = format!("{error} / {error:?}");
        assert_clean(&shown);
        assert!(
            !shown.contains("oauth2.googleapis.com") && !shown.contains("invalid_grant"),
            "{shown}"
        );
        assert!(shown.contains("refused"));
    }
    assert_eq!(provider.credentials().calls.load(Ordering::SeqCst), 1);
    clock.advance(31.0);
    assert_eq!(provider.token().unwrap(), "recovered");
    assert_eq!(provider.attempts(), 2);
}

#[test]
fn an_unexpired_token_is_still_served_when_a_refresh_fails() {
    let clock = ManualClock::new(0.0);
    let provider = LibraryTokenProvider::new(
        FakeLibrary::default()
            .then(token("old", 500.0))
            .then(leaky(ExternalErrorKind::Timeout)),
    )
    .with_clock(clock.clock());
    assert_eq!(provider.token().unwrap(), "old");
    clock.set(480.0); // inside the margin: a refresh is due, the token is still valid
    assert_eq!(provider.token().unwrap(), "old");
    clock.set(490.0);
    assert_eq!(
        provider.token().unwrap(),
        "old",
        "cool-down: the library is not asked again"
    );
    clock.set(501.0); // expired, still cooling down: an error, and still no new call
    let error = provider.token().unwrap_err();
    assert!(error.to_string().contains("timed out"));
    assert_eq!(provider.credentials().calls.load(Ordering::SeqCst), 2);
}

#[test]
fn a_library_failure_stops_the_operation_before_any_bigquery_request() {
    let provider =
        LibraryTokenProvider::new(FakeLibrary::default().then(leaky(ExternalErrorKind::Transient)));
    let transport = guarded(MockTransport::new(), 3);
    let error =
        run_bounded_query(SQL, "bill-prj", None, &transport, &provider, &options()).unwrap_err();
    assert!(matches!(error, BqError::Auth(_)));
    assert_clean(&error.to_string());
    assert_eq!(transport.inner().request_count(), 0);
}

#[test]
fn a_library_token_drives_a_guarded_bounded_query() {
    let provider =
        LibraryTokenProvider::new(FakeLibrary::default().then(token(FAKE_ACCESS, f64::MAX)));
    let mock = MockTransport::new();
    mock.on(HttpMethod::Post, "/jobs", 200, planned(1_000));
    mock.on(
        HttpMethod::Post,
        "/queries",
        200,
        json!({"jobComplete": true,
        "jobReference": {"jobId": "j1"}, "schema": {"fields": [{"name": "name"}]}}),
    );
    let transport = guarded(mock, 3);
    run_bounded_query(SQL, "bill-prj", None, &transport, &provider, &options()).unwrap();
    let sent = transport.inner().requests();
    assert_eq!(sent.len(), 2);
    assert!(sent
        .iter()
        .all(|r| r.header("authorization") == Some(format!("Bearer {FAKE_ACCESS}").as_str())));
    assert_eq!(
        provider.credentials().calls.load(Ordering::SeqCst),
        1,
        "one token for both requests"
    );
}

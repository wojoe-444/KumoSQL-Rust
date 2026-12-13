//! The HTTP layer, behind [`BqTransport`] so every BigQuery call can be tested offline.
//!
//! A transport returns `Ok` for every HTTP answer, including 4xx and 5xx (callers read the
//! status and the `error` object), and `Err` only when no answer arrived or a successful answer
//! was not JSON. Error bodies that are not JSON become `{"error": {"message": <text>}}`.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Map, Value};
use thiserror::Error;

use crate::util::{clip, lock};

/// BigQuery REST API v2.
pub const BIGQUERY_API: &str = "https://bigquery.googleapis.com/bigquery/v2";
/// Google's OAuth 2.0 token endpoint.
pub const OAUTH_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
/// How long one request may take before the transport gives up.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// One HTTP answer with its JSON body (`{}` when the body was empty).
#[derive(Debug, Clone, PartialEq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Value,
}

impl HttpResponse {
    pub fn new(status: u16, body: Value) -> Self {
        Self { status, body }
    }

    /// A 200 answer.
    pub fn ok(body: Value) -> Self {
        Self::new(200, body)
    }

    /// Whether BigQuery reported a failure (HTTP 4xx/5xx or an `error` object).
    pub fn is_error(&self) -> bool {
        self.status >= 400 || self.body.get("error").is_some()
    }

    /// `error.message`, when the body has one.
    pub fn error_message(&self) -> Option<String> {
        self.body
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .filter(|message| !message.is_empty())
            .map(str::to_string)
    }
}

/// No usable answer arrived.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TransportError {
    #[error("Could not connect to BigQuery: {0}")]
    Connect(String),
    #[error("BigQuery answered HTTP {status} with a body that is not JSON")]
    Decode { status: u16 },
}

/// Sends JSON requests. Implementations must be shareable between threads.
pub trait BqTransport: Send + Sync {
    /// POST `body` as JSON.
    fn post_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &Value,
    ) -> Result<HttpResponse, TransportError>;

    /// GET and decode the JSON answer.
    fn get_json(
        &self,
        url: &str,
        headers: &[(String, String)],
    ) -> Result<HttpResponse, TransportError>;

    /// POST an `application/x-www-form-urlencoded` body (OAuth token exchanges). The default
    /// sends the fields as a JSON object, which Google's token endpoint also accepts.
    /// Custom transports used for OAuth must reject redirects for these requests.
    fn post_form(
        &self,
        url: &str,
        headers: &[(String, String)],
        form: &[(String, String)],
    ) -> Result<HttpResponse, TransportError> {
        let body: Map<String, Value> = form
            .iter()
            .map(|(key, value)| (key.clone(), Value::String(value.clone())))
            .collect();
        self.post_json(url, headers, &Value::Object(body))
    }
}

/// Turn a raw body into JSON the way the Python transport does: empty is `{}`, a non-JSON error
/// body becomes `{"error": {"message": ...}}`, a non-JSON success body is an error. Useful to any
/// [`BqTransport`] implementation.
pub fn decode_body(status: u16, bytes: &[u8]) -> Result<Value, TransportError> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(json!({}));
    }
    match serde_json::from_slice::<Value>(bytes) {
        Ok(value) => Ok(value),
        Err(_) if status >= 400 => {
            let text = String::from_utf8_lossy(bytes);
            Ok(json!({"error": {"message": clip(&text, 1000)}}))
        }
        Err(_) => Err(TransportError::Decode { status }),
    }
}

/// A real transport over `reqwest`'s blocking client (feature `reqwest-transport`). Do not call
/// it from inside an async runtime.
#[cfg(feature = "reqwest-transport")]
#[derive(Debug, Clone)]
pub struct ReqwestTransport {
    client: reqwest::blocking::Client,
    oauth_enabled: bool,
}

#[cfg(feature = "reqwest-transport")]
impl ReqwestTransport {
    /// A client with the default 60 second timeout.
    pub fn new() -> Result<Self, TransportError> {
        Self::with_timeout(DEFAULT_TIMEOUT)
    }

    pub fn with_timeout(timeout: Duration) -> Result<Self, TransportError> {
        Self::with_client_builder(
            reqwest::blocking::Client::builder()
                .timeout(timeout)
                .user_agent(concat!("kumosql-bq/", env!("CARGO_PKG_VERSION"))),
        )
    }

    /// Use caller-configured HTTP settings with redirects disabled.
    pub fn with_client_builder(
        builder: reqwest::blocking::ClientBuilder,
    ) -> Result<Self, TransportError> {
        let client = builder
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| TransportError::Connect(error.without_url().to_string()))?;
        Ok(Self {
            client,
            oauth_enabled: true,
        })
    }

    /// Use a client configured elsewhere (proxies, certificates, ...).
    /// OAuth exchanges require [`Self::with_client_builder`] so the transport can disable
    /// redirects. A prebuilt client can still use an existing access token.
    pub fn with_client(client: reqwest::blocking::Client) -> Self {
        Self {
            client,
            oauth_enabled: false,
        }
    }

    fn headers(headers: &[(String, String)]) -> reqwest::header::HeaderMap {
        use reqwest::header::{HeaderName, HeaderValue};
        let mut map = reqwest::header::HeaderMap::new();
        for (name, value) in headers {
            let (Ok(name), Ok(mut value)) = (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(value),
            ) else {
                continue;
            };
            if name == reqwest::header::AUTHORIZATION {
                value.set_sensitive(true);
            }
            map.insert(name, value);
        }
        map
    }

    fn send(request: reqwest::blocking::RequestBuilder) -> Result<HttpResponse, TransportError> {
        // `without_url` keeps project, dataset and table names out of the error text.
        let response = request
            .send()
            .map_err(|error| TransportError::Connect(error.without_url().to_string()))?;
        let status = response.status().as_u16();
        let bytes = response
            .bytes()
            .map_err(|error| TransportError::Connect(error.without_url().to_string()))?;
        Ok(HttpResponse::new(status, decode_body(status, &bytes)?))
    }
}

#[cfg(feature = "reqwest-transport")]
impl BqTransport for ReqwestTransport {
    fn post_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &Value,
    ) -> Result<HttpResponse, TransportError> {
        let mut map = Self::headers(headers);
        map.entry(reqwest::header::CONTENT_TYPE).or_insert(
            reqwest::header::HeaderValue::from_static("application/json"),
        );
        let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
        Self::send(self.client.post(url).headers(map).body(bytes))
    }

    fn get_json(
        &self,
        url: &str,
        headers: &[(String, String)],
    ) -> Result<HttpResponse, TransportError> {
        Self::send(self.client.get(url).headers(Self::headers(headers)))
    }

    fn post_form(
        &self,
        url: &str,
        headers: &[(String, String)],
        form: &[(String, String)],
    ) -> Result<HttpResponse, TransportError> {
        if url == OAUTH_TOKEN_URL && !self.oauth_enabled {
            return Err(TransportError::Connect(
                "OAuth exchanges require ReqwestTransport::with_client_builder to disable redirects"
                    .to_string(),
            ));
        }
        let mut map = Self::headers(headers);
        map.remove(reqwest::header::CONTENT_TYPE);
        Self::send(self.client.post(url).headers(map).form(form))
    }
}

// ------------------------------------------------------------------------------- mock

/// The HTTP method of a recorded request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpMethod {
    Get,
    Post,
}

/// One request the [`MockTransport`] received.
#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: HttpMethod,
    pub url: String,
    pub headers: Vec<(String, String)>,
    /// The JSON body of a `post_json`.
    pub body: Option<Value>,
    /// The fields of a `post_form`.
    pub form: Option<Vec<(String, String)>>,
}

impl RecordedRequest {
    /// The URL without its query string.
    pub fn path(&self) -> &str {
        self.url.split('?').next().unwrap_or("")
    }

    /// A header's value (names compare case-insensitively).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// A decoded query-string parameter.
    pub fn query_param(&self, name: &str) -> Option<String> {
        let query = self.url.split_once('?')?.1;
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    }

    /// A form field of a `post_form`.
    pub fn form_field(&self, name: &str) -> Option<&str> {
        self.form
            .as_ref()?
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// The SQL of a dry run or `jobs.query` request, when the body carries one.
    pub fn sql(&self) -> Option<&str> {
        let body = self.body.as_ref()?;
        body.pointer("/configuration/query/query")
            .or_else(|| body.get("query"))
            .and_then(Value::as_str)
    }
}

type Reply = Result<HttpResponse, TransportError>;
type Handler = Box<dyn Fn(&RecordedRequest) -> Option<Reply> + Send + Sync>;

struct Route {
    method: HttpMethod,
    suffix: String,
    once: VecDeque<Reply>,
    always: Option<Reply>,
}

/// A transport that answers from a script and records every request; it never opens a socket.
///
/// Answers are chosen in this order: the handler (if set and it returns `Some`), then the first
/// route whose method matches and whose suffix ends the URL path (one-shot answers before the
/// standing one), then the queue of answers for any request. With nothing left it fails with
/// [`TransportError::Connect`].
#[derive(Default)]
pub struct MockTransport {
    handler: Mutex<Option<Handler>>,
    routes: Mutex<Vec<Route>>,
    queue: Mutex<VecDeque<Reply>>,
    requests: Mutex<Vec<RecordedRequest>>,
}

impl std::fmt::Debug for MockTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MockTransport")
            .field("requests", &lock(&self.requests).len())
            .finish()
    }
}

impl MockTransport {
    pub fn new() -> Self {
        Self::default()
    }

    fn add(&self, method: HttpMethod, suffix: &str, reply: Reply, once: bool) -> &Self {
        let mut routes = lock(&self.routes);
        let position = routes
            .iter()
            .position(|route| route.method == method && route.suffix == suffix);
        let index = position.unwrap_or_else(|| {
            routes.push(Route {
                method,
                suffix: suffix.to_string(),
                once: VecDeque::new(),
                always: None,
            });
            routes.len() - 1
        });
        if once {
            routes[index].once.push_back(reply);
        } else {
            routes[index].always = Some(reply);
        }
        self
    }

    /// Always answer `method` requests whose URL path ends with `suffix`.
    pub fn on(&self, method: HttpMethod, suffix: &str, status: u16, body: Value) -> &Self {
        self.add(method, suffix, Ok(HttpResponse::new(status, body)), false)
    }

    /// Answer the next such request once (queued answers are used in order).
    pub fn on_once(&self, method: HttpMethod, suffix: &str, status: u16, body: Value) -> &Self {
        self.add(method, suffix, Ok(HttpResponse::new(status, body)), true)
    }

    /// Always fail such requests as if the network were down.
    pub fn fail(&self, method: HttpMethod, suffix: &str, error: TransportError) -> &Self {
        self.add(method, suffix, Err(error), false)
    }

    /// Queue an answer for the next request no route answers.
    pub fn push(&self, status: u16, body: Value) -> &Self {
        lock(&self.queue).push_back(Ok(HttpResponse::new(status, body)));
        self
    }

    /// Answer requests from a function; returning `None` falls through to routes and the queue.
    pub fn set_handler<F>(&self, handler: F) -> &Self
    where
        F: Fn(&RecordedRequest) -> Option<Result<HttpResponse, TransportError>>
            + Send
            + Sync
            + 'static,
    {
        *lock(&self.handler) = Some(Box::new(handler));
        self
    }

    /// Every request so far, in order.
    pub fn requests(&self) -> Vec<RecordedRequest> {
        lock(&self.requests).clone()
    }

    pub fn request_count(&self) -> usize {
        lock(&self.requests).len()
    }

    /// Requests whose URL path ends with `suffix`.
    pub fn requests_to(&self, suffix: &str) -> Vec<RecordedRequest> {
        lock(&self.requests)
            .iter()
            .filter(|request| request.path().ends_with(suffix))
            .cloned()
            .collect()
    }

    fn answer(&self, request: RecordedRequest) -> Reply {
        lock(&self.requests).push(request.clone());
        if let Some(handler) = lock(&self.handler).as_ref() {
            if let Some(reply) = handler(&request) {
                return reply;
            }
        }
        {
            let mut routes = lock(&self.routes);
            for route in routes.iter_mut() {
                if route.method != request.method || !request.path().ends_with(&route.suffix) {
                    continue;
                }
                if let Some(reply) = route.once.pop_front() {
                    return reply;
                }
                if let Some(reply) = &route.always {
                    return reply.clone();
                }
            }
        }
        if let Some(reply) = lock(&self.queue).pop_front() {
            return reply;
        }
        Err(TransportError::Connect(format!(
            "MockTransport has no answer for {:?} {}",
            request.method,
            request.path()
        )))
    }
}

impl BqTransport for MockTransport {
    fn post_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &Value,
    ) -> Result<HttpResponse, TransportError> {
        self.answer(RecordedRequest {
            method: HttpMethod::Post,
            url: url.to_string(),
            headers: headers.to_vec(),
            body: Some(body.clone()),
            form: None,
        })
    }

    fn get_json(
        &self,
        url: &str,
        headers: &[(String, String)],
    ) -> Result<HttpResponse, TransportError> {
        self.answer(RecordedRequest {
            method: HttpMethod::Get,
            url: url.to_string(),
            headers: headers.to_vec(),
            body: None,
            form: None,
        })
    }

    fn post_form(
        &self,
        url: &str,
        headers: &[(String, String)],
        form: &[(String, String)],
    ) -> Result<HttpResponse, TransportError> {
        self.answer(RecordedRequest {
            method: HttpMethod::Post,
            url: url.to_string(),
            headers: headers.to_vec(),
            body: None,
            form: Some(form.to_vec()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers() -> Vec<(String, String)> {
        vec![("Authorization".into(), "Bearer t".into())]
    }

    #[test]
    fn decode_body_mirrors_the_python_transport() {
        assert_eq!(decode_body(200, b"").unwrap(), json!({}));
        assert_eq!(decode_body(200, b"{\"a\":1}").unwrap(), json!({"a": 1}));
        assert_eq!(
            decode_body(502, b"<html>Bad gateway</html>").unwrap(),
            json!({"error": {"message": "<html>Bad gateway</html>"}})
        );
        assert_eq!(
            decode_body(200, b"<html>").unwrap_err(),
            TransportError::Decode { status: 200 }
        );
    }

    #[test]
    fn mock_prefers_handler_then_routes_then_queue() {
        let mock = MockTransport::new();
        mock.on(
            HttpMethod::Get,
            "/datasets",
            200,
            json!({"route": "always"}),
        );
        mock.on_once(HttpMethod::Get, "/datasets", 200, json!({"route": "once"}));
        mock.push(201, json!({"queued": true}));
        let first = mock
            .get_json("https://x/projects/p/datasets?maxResults=1", &headers())
            .unwrap();
        assert_eq!(first.body, json!({"route": "once"}));
        let second = mock
            .get_json("https://x/projects/p/datasets", &headers())
            .unwrap();
        assert_eq!(second.body, json!({"route": "always"}));
        let other = mock
            .post_json("https://x/projects/p/jobs", &headers(), &json!({}))
            .unwrap();
        assert_eq!(other.status, 201);
        assert!(mock.get_json("https://x/nothing", &headers()).is_err());

        mock.set_handler(|request| {
            (request.sql() == Some("SELECT 1"))
                .then(|| Ok(HttpResponse::ok(json!({"handled": true}))))
        });
        let body = json!({"configuration": {"query": {"query": "SELECT 1"}}});
        let handled = mock
            .post_json("https://x/projects/p/jobs", &headers(), &body)
            .unwrap();
        assert_eq!(handled.body, json!({"handled": true}));

        let recorded = mock.requests();
        assert_eq!(recorded.len(), 5);
        assert_eq!(recorded[0].query_param("maxResults").as_deref(), Some("1"));
        assert_eq!(recorded[0].header("authorization"), Some("Bearer t"));
        assert_eq!(mock.requests_to("/datasets").len(), 2);
    }

    #[test]
    fn mock_records_form_posts_and_failures() {
        let mock = MockTransport::new();
        mock.fail(
            HttpMethod::Post,
            "/token",
            TransportError::Connect("down".into()),
        );
        let form = vec![("grant_type".to_string(), "refresh_token".to_string())];
        let error = mock
            .post_form("https://oauth2.example/token", &[], &form)
            .unwrap_err();
        assert_eq!(error, TransportError::Connect("down".into()));
        assert_eq!(
            mock.requests()[0].form_field("grant_type"),
            Some("refresh_token")
        );
    }

    #[test]
    fn http_response_reports_errors() {
        assert!(HttpResponse::new(404, json!({})).is_error());
        assert!(HttpResponse::ok(json!({"error": {"message": "m"}})).is_error());
        assert_eq!(
            HttpResponse::ok(json!({"error": {"message": "m"}}))
                .error_message()
                .as_deref(),
            Some("m")
        );
        assert!(!HttpResponse::ok(json!({})).is_error());
    }

    /// Tests of the real transport against a one-shot HTTP server on 127.0.0.1 (no network).
    #[cfg(feature = "reqwest-transport")]
    mod live {
        use super::*;
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        /// Serve one canned HTTP answer on 127.0.0.1 and return the URL and the raw request.
        fn serve_once(
            status: &str,
            extra_headers: &'static str,
            body: &'static str,
        ) -> (String, std::thread::JoinHandle<String>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!(
                "http://{}/bigquery/v2/projects/p/jobs",
                listener.local_addr().unwrap()
            );
            let status = status.to_string();
            let handle = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    head.push_str(&line);
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                }
                let mut payload = vec![0u8; length];
                reader.read_exact(&mut payload).unwrap();
                head.push_str(&String::from_utf8_lossy(&payload));
                let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra_headers}Connection: close\r\n\r\n{body}",
                body.len()
            );
                stream.write_all(reply.as_bytes()).unwrap();
                head
            });
            (url, handle)
        }

        fn local_transport() -> ReqwestTransport {
            let client = reqwest::blocking::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap();
            ReqwestTransport::with_client(client)
        }

        #[test]
        fn reqwest_transport_posts_json_to_a_local_server() {
            let (url, server) = serve_once("200 OK", "", r#"{"ok": true}"#);
            let response = local_transport()
                .post_json(
                    &url,
                    &headers(),
                    &json!({"configuration": {"dryRun": true}}),
                )
                .unwrap();
            assert_eq!(response, HttpResponse::ok(json!({"ok": true})));
            let raw = server.join().unwrap();
            assert!(raw.starts_with("POST /bigquery/v2/projects/p/jobs"));
            assert!(raw
                .to_ascii_lowercase()
                .contains("content-type: application/json"));
            assert!(raw.contains(r#"{"configuration":{"dryRun":true}}"#));
        }

        #[test]
        fn reqwest_transport_returns_http_errors_as_answers() {
            let (url, server) = serve_once(
                "403 Forbidden",
                "",
                r#"{"error": {"message": "Access Denied"}}"#,
            );
            let response = local_transport().get_json(&url, &headers()).unwrap();
            assert_eq!(response.status, 403);
            assert_eq!(response.error_message().as_deref(), Some("Access Denied"));
            server.join().unwrap();
        }

        #[test]
        fn reqwest_transport_posts_forms() {
            let (url, server) = serve_once("200 OK", "", r#"{"access_token": "a"}"#);
            let form = vec![("grant_type".to_string(), "refresh_token".to_string())];
            let response = local_transport().post_form(&url, &[], &form).unwrap();
            assert_eq!(response.body["access_token"], "a");
            let raw = server.join().unwrap();
            assert!(raw
                .to_ascii_lowercase()
                .contains("application/x-www-form-urlencoded"));
            assert!(raw.ends_with("grant_type=refresh_token"));
        }

        #[test]
        fn reqwest_transport_does_not_follow_form_redirects() {
            let (url, server) =
                serve_once("307 Temporary Redirect", "Location: /redirected\r\n", "{}");
            let transport = ReqwestTransport::with_client_builder(
                reqwest::blocking::Client::builder()
                    .no_proxy()
                    .timeout(Duration::from_secs(10))
                    .redirect(reqwest::redirect::Policy::default()),
            )
            .unwrap();
            let form = [("grant_type".to_string(), "refresh_token".to_string())];
            let response = transport.post_form(&url, &[], &form);
            assert!(server.join().unwrap().ends_with("grant_type=refresh_token"));
            assert_eq!(response.unwrap().status, 307);
        }

        #[test]
        fn reqwest_transport_refuses_oauth_with_a_prebuilt_client() {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let proxy_url = format!("http://{}", listener.local_addr().unwrap());
            let client = reqwest::blocking::Client::builder()
                .proxy(reqwest::Proxy::all(proxy_url).unwrap())
                .timeout(Duration::from_secs(1))
                .build()
                .unwrap();
            let error = ReqwestTransport::with_client(client)
                .post_form(OAUTH_TOKEN_URL, &[], &[])
                .unwrap_err();
            assert!(error.to_string().contains("with_client_builder"));
        }

        #[test]
        fn reqwest_transport_reports_unreachable_hosts() {
            // Bind then drop a listener so the port is closed: the connection is refused locally.
            let port = TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let error = local_transport()
                .get_json(&format!("http://127.0.0.1:{port}/x"), &headers())
                .unwrap_err();
            assert!(matches!(error, TransportError::Connect(_)));
        }
    }
}

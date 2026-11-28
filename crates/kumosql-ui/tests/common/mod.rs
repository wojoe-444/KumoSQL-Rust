//! Shared helpers: an isolated server per test (its own temporary folder, an ephemeral port, no
//! network) and raw requests that cannot add a token implicitly.

#![allow(dead_code)]

use std::time::Duration;

use kumosql_ui::client::{self, Client, Response};
use kumosql_ui::{UiOptions, UiServer, SESSION_HEADER};
use serde_json::Value;

pub struct Running {
    pub server: UiServer,
    pub home: tempfile::TempDir,
}

impl Running {
    pub fn port(&self) -> u16 {
        self.server.port()
    }

    pub fn host(&self) -> String {
        format!("127.0.0.1:{}", self.port())
    }

    pub fn token(&self) -> String {
        self.server.session_token().to_string()
    }

    pub fn client(&self) -> Client {
        Client::new(self.port()).with_timeout(Duration::from_secs(120))
    }

    /// Exactly these headers (plus Content-Length and Connection: close).
    pub fn raw(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> Response {
        client::send(
            self.server.addr(),
            method,
            path,
            headers,
            body.map(str::as_bytes),
            Duration::from_secs(60),
        )
        .expect("the server answers")
    }

    /// A request with this server's host, the session token and a JSON content type.
    pub fn api(&self, method: &str, path: &str, body: Option<&Value>) -> Response {
        let mut client = self.client();
        client.bootstrap().expect("bootstrap");
        client
            .request(method, path, body)
            .expect("the server answers")
    }

    pub fn get(&self, path: &str) -> Value {
        let response = self.api("GET", path, None);
        assert_eq!(response.status, 200, "{path}: {}", response.text());
        response.json()
    }

    pub fn post(&self, path: &str, body: Value) -> Value {
        let response = self.api("POST", path, Some(&body));
        assert_eq!(response.status, 200, "{path}: {}", response.text());
        response.json()
    }

    pub fn put(&self, path: &str, body: Value) -> Value {
        let response = self.api("PUT", path, Some(&body));
        assert_eq!(response.status, 200, "{path}: {}", response.text());
        response.json()
    }

    pub fn ui_section(&self) -> Value {
        let path = self.home.path().join("state.json");
        let text = std::fs::read_to_string(path).unwrap_or_else(|_| "{}".into());
        serde_json::from_str::<Value>(&text).unwrap_or(Value::Null)["ui"].clone()
    }
}

pub fn start() -> Running {
    start_with(|_| {})
}

pub fn start_with(change: impl FnOnce(&mut UiOptions)) -> Running {
    let home = tempfile::tempdir().expect("a temporary folder");
    let mut options = UiOptions::isolated(home.path());
    change(&mut options);
    let server = UiServer::start(options).expect("the server starts");
    Running { server, home }
}

pub fn restart(previous: Running) -> Running {
    let Running { server, home } = previous;
    server.shutdown();
    let server = UiServer::start(UiOptions::isolated(home.path())).expect("the server restarts");
    Running { server, home }
}

pub fn assert_hardened(response: &Response) {
    assert_eq!(response.header("Cache-Control"), Some("no-store"));
    assert_eq!(response.header("X-Content-Type-Options"), Some("nosniff"));
    let csp = response.header("Content-Security-Policy").unwrap_or("");
    assert!(csp.contains("script-src 'self'"), "{csp}");
    assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
    assert!(!csp.contains("'unsafe-inline'"), "{csp}");
    assert!(
        !response
            .headers
            .iter()
            .any(|(k, _)| k.to_ascii_lowercase().starts_with("access-control-")),
        "{:?}",
        response.headers
    );
}

pub const SESSION: &str = SESSION_HEADER;

/// Wait for the loaded project's background analysis.
pub fn wait_for_analysis(running: &Running) -> Value {
    kumosql_ui::live::wait_for_analysis(running.server.app(), Duration::from_secs(300))
}

/// Load the smoke fixture through the API.
pub fn load_fixture(running: &Running) -> Value {
    running.post(
        "/api/project",
        serde_json::json!({"files": kumosql_ui::smoke::fixture_files(), "label": "fixture"}),
    )
}

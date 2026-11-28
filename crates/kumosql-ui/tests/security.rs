//! The local request boundary, exercised with raw requests that cannot add a token implicitly.

mod common;

use std::io::Cursor;
use std::time::Duration;

use common::{assert_hardened, start, Running, SESSION};
use kumosql_ui::client::{self, token_in_page};
use kumosql_ui::{assets, stop_when_stdin_closes, UiOptions, UiServer};
use serde_json::json;

fn bootstrap(running: &Running, path: &str) -> (String, client::Response) {
    let host = running.host();
    let response = running.raw("GET", path, &[("Host", &host)], None);
    assert_eq!(response.status, 200, "{path}");
    let token = token_in_page(&response.text()).expect("the page carries the token");
    (token, response)
}

#[test]
fn foreign_host_is_refused_before_assets_or_api() {
    let running = start();
    let (token, _) = bootstrap(&running, "/");
    let foreign = format!("other.invalid:{}", running.port());
    let origin = format!("http://{foreign}");
    for (method, path) in [
        ("GET", "/"),
        ("GET", "/assets/session.js"),
        ("GET", "/api/version"),
        ("PUT", "/api/settings/ui"),
        ("POST", "/api/project/clear"),
        ("POST", "/api/reduce/run"),
        ("DELETE", "/api/settings/ui"),
        ("OPTIONS", "/"),
    ] {
        let response = running.raw(
            method,
            path,
            &[
                ("Host", &foreign),
                ("Origin", &origin),
                (SESSION, &token),
                ("Content-Type", "application/json"),
            ],
            Some(r#"{"theme":"dark"}"#),
        );
        assert_eq!(response.status, 403, "{method} {path}");
        assert_hardened(&response);
    }
    assert!(running.ui_section().is_null());
}

#[test]
fn own_hosts_and_origins_allow_an_authenticated_write() {
    let running = start();
    let (token, _) = bootstrap(&running, "/");
    for host in ["localhost", "127.0.0.1", "[::1]", "LOCALHOST"] {
        let authority = format!("{host}:{}", running.port());
        let origin = format!("http://{authority}");
        let response = running.raw(
            "PUT",
            "/api/settings/ui",
            &[
                ("Host", &authority),
                ("Origin", &origin),
                (SESSION, &token),
                ("Content-Type", "application/json"),
            ],
            Some(r#"{"theme":"dark"}"#),
        );
        assert_eq!(response.status, 200, "{host}: {}", response.text());
        assert_eq!(response.json(), json!({"theme": "dark"}));
        assert_hardened(&response);
    }
    assert_eq!(running.ui_section(), json!({"theme": "dark"}));
}

#[test]
fn foreign_origins_are_refused_on_writes() {
    let running = start();
    let (token, _) = bootstrap(&running, "/");
    let host = running.host();
    for (method, path) in [
        ("PUT", "/api/settings/ui"),
        ("POST", "/api/project/clear"),
        ("POST", "/api/reduce/run"),
        ("DELETE", "/api/settings/ui"),
        ("PATCH", "/api/settings/ui"),
    ] {
        for origin in [
            format!("http://other.invalid:{}", running.port()),
            "null".to_string(),
            format!("https://127.0.0.1:{}", running.port()),
            "http://127.0.0.1:1".to_string(),
            format!("http://localhost:{}", running.port()),
        ] {
            let response = running.raw(
                method,
                path,
                &[
                    ("Host", &host),
                    ("Origin", &origin),
                    (SESSION, &token),
                    ("Content-Type", "application/json"),
                ],
                Some(r#"{"theme":"dark"}"#),
            );
            assert_eq!(response.status, 403, "{method} {path} {origin}");
            assert_hardened(&response);
        }
    }
    assert!(running.ui_section().is_null());
}

#[test]
fn every_api_call_requires_the_current_token() {
    let running = start();
    let host = running.host();
    for (method, path) in [
        ("GET", "/api/version"),
        ("GET", "/api/settings"),
        ("GET", "/api/catalog/projects?refresh=1"),
        ("PUT", "/api/settings/ui"),
        ("POST", "/api/project/clear"),
        ("POST", "/api/reduce/run"),
        ("DELETE", "/api/settings/ui"),
        ("GET", "/api/reduce"),
        ("GET", "/api/reduce/status"),
        ("GET", "/api"),
    ] {
        for token in [None, Some("wrong-session"), Some(""), Some("é")] {
            let mut headers = vec![
                ("Host", host.as_str()),
                ("Content-Type", "application/json"),
            ];
            if let Some(token) = token {
                headers.push((SESSION, token));
            }
            let response = running.raw(method, path, &headers, Some("{}"));
            assert_eq!(response.status, 403, "{method} {path} {token:?}");
            assert_hardened(&response);
        }
    }
    assert!(running.ui_section().is_null());
}

#[test]
fn duplicate_boundary_headers_are_refused() {
    let running = start();
    let (token, _) = bootstrap(&running, "/");
    let host = running.host();
    let origin = format!("http://{host}");
    for duplicate in ["Host", "Origin", SESSION] {
        let mut headers = vec![
            ("Host", host.as_str()),
            ("Origin", origin.as_str()),
            (SESSION, token.as_str()),
            ("Content-Type", "application/json"),
        ];
        let value = headers.iter().find(|(k, _)| *k == duplicate).unwrap().1;
        headers.push((duplicate, value));
        let response = running.raw("PUT", "/api/settings/ui", &headers, Some("{}"));
        assert_eq!(response.status, 403, "{duplicate}");
    }
}

#[test]
fn a_missing_host_or_another_port_is_refused() {
    let running = start();
    assert_eq!(running.raw("GET", "/", &[], None).status, 403);
    assert_eq!(
        running
            .raw("GET", "/", &[("Host", "127.0.0.1:1")], None)
            .status,
        403
    );
    assert_eq!(
        running
            .raw("GET", "/", &[("Host", "127.0.0.1")], None)
            .status,
        403
    );
}

#[test]
fn non_browser_clients_may_leave_out_origin() {
    let running = start();
    let (token, _) = bootstrap(&running, "/");
    let host = running.host();
    let response = running.raw(
        "GET",
        "/api/version",
        &[("Host", &host), (SESSION, &token)],
        None,
    );
    assert_eq!(response.status, 200);
    assert!(response.json()["version"].is_string());
    let response = running.raw(
        "PUT",
        "/api/settings/ui",
        &[
            ("Host", &host),
            (SESSION, &token),
            ("Content-Type", "application/json"),
        ],
        Some("{}"),
    );
    assert_eq!(response.status, 200);
}

#[test]
fn writes_must_be_json_and_no_cors_is_ever_sent() {
    let running = start();
    let (token, _) = bootstrap(&running, "/");
    let host = running.host();
    for (path, body) in [
        ("/api/project/clear", "{}"),
        ("/api/reduce/run", r#"{"keep": ["a"]}"#),
    ] {
        let response = running.raw(
            "POST",
            path,
            &[
                ("Host", &host),
                (SESSION, &token),
                ("Content-Type", "text/plain"),
            ],
            Some(body),
        );
        assert_eq!(response.status, 415, "{path}");
        assert_hardened(&response);
    }
    let missing = running.raw(
        "POST",
        "/api/project/clear",
        &[("Host", &host), (SESSION, &token)],
        Some("{}"),
    );
    assert_eq!(missing.status, 415);
    let response = running.raw(
        "OPTIONS",
        "/api/project/clear",
        &[
            ("Host", &host),
            (SESSION, &token),
            ("Origin", "http://evil.example"),
            ("Access-Control-Request-Method", "POST"),
        ],
        None,
    );
    assert_eq!(response.status, 501);
    assert_hardened(&response);
    let deleted = running.raw(
        "DELETE",
        "/api/settings/ui",
        &[("Host", &host), (SESSION, &token)],
        None,
    );
    assert_eq!(deleted.status, 501);
}

#[test]
fn bodies_need_a_length_a_size_limit_and_valid_json() {
    let running = start();
    let (token, _) = bootstrap(&running, "/");
    let host = running.host();
    let headers = [
        ("Host", host.as_str()),
        (SESSION, token.as_str()),
        ("Content-Type", "application/json"),
    ];
    assert_eq!(
        running
            .raw("POST", "/api/project/clear", &headers, None)
            .status,
        411
    );
    let large = format!("{{\"x\": \"{}\"}}", "a".repeat(70 * 1024));
    assert_eq!(
        running
            .raw("PUT", "/api/settings/ui", &headers, Some(&large))
            .status,
        413
    );
    let broken = running.raw("PUT", "/api/settings/ui", &headers, Some("{not json"));
    assert_eq!(broken.status, 400);
    assert!(broken.json()["error"].is_string());
    let not_object = running.raw("POST", "/api/project/clear", &headers, Some("[]"));
    assert_eq!(not_object.status, 400);
    assert_eq!(not_object.json()["error"], "request must be a JSON object");
    assert_eq!(
        running
            .raw("POST", "/api/nope", &headers, Some("{}"))
            .status,
        404
    );
    assert_eq!(
        running
            .raw("PUT", "/api/settings/other", &headers, Some("{}"))
            .status,
        404
    );
    assert_eq!(running.raw("GET", "/api/nope", &headers, None).status, 404);
    assert_eq!(
        running.raw("GET", "/nope", &[("Host", &host)], None).status,
        404
    );
}

#[test]
fn every_page_carries_the_token_before_its_scripts() {
    let running = start();
    for route in assets::page_routes() {
        let (token, response) = bootstrap(&running, route);
        assert_eq!(token, running.token(), "{route}");
        let body = response.text();
        assert!(!body.contains(assets::TOKEN_PLACEHOLDER), "{route}");
        let meta = body.find("kumosql-session-token").unwrap();
        let session = body.find("/assets/session.js").unwrap();
        let shell = body.find("/assets/shell.js").unwrap();
        assert!(meta < session && session < shell, "{route}");
        assert_eq!(
            response.header("Content-Type"),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(response.header("X-Frame-Options"), Some("DENY"));
        assert_hardened(&response);
    }
    // the token is never put into a script or stylesheet
    let host = running.host();
    let script = running.raw("GET", "/assets/session.js", &[("Host", &host)], None);
    assert!(!script.text().contains(&running.token()));
}

#[test]
fn the_token_is_replaced_when_the_server_restarts() {
    let first = start();
    let (token, _) = bootstrap(&first, "/");
    let second = start();
    let (replacement, _) = bootstrap(&second, "/");
    assert_ne!(token, replacement);
    assert!(replacement.len() >= 43);
    let host = second.host();
    assert_eq!(
        second
            .raw(
                "GET",
                "/api/version",
                &[("Host", &host), (SESSION, &token)],
                None
            )
            .status,
        403
    );
    assert_eq!(
        second
            .raw(
                "GET",
                "/api/version",
                &[("Host", &host), (SESSION, &replacement)],
                None
            )
            .status,
        200
    );
}

#[test]
fn the_smoke_client_uses_the_page_bootstrap() {
    let running = start();
    let mut client = running.client();
    let response = client.post("/api/project/clear", &json!({})).unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.json(), json!({"loaded": false}));
    assert_eq!(client.get("/api/version").unwrap().status, 200);
    assert_eq!(client.token(), Some(running.token().as_str()));
}

#[test]
fn port_zero_binds_a_free_local_port() {
    let a = start();
    let b = start();
    assert_ne!(a.port(), 0);
    assert_ne!(a.port(), b.port());
    assert_ne!(a.port(), kumosql_ui::DEFAULT_PORT);
    assert!(a.server.addr().ip().is_loopback());
    assert_eq!(a.server.url(), format!("http://127.0.0.1:{}/", a.port()));
}

#[test]
fn a_closed_stdin_stops_the_server_after_discarding_input() {
    let home = tempfile::tempdir().unwrap();
    let server = UiServer::start(UiOptions::isolated(home.path())).unwrap();
    let addr = server.addr();
    let watcher = stop_when_stdin_closes(
        server.shutdown_handle(),
        Cursor::new(b"ignored bytes".to_vec()),
    );
    watcher.join().unwrap();
    server.wait();
    let refused = client::send(addr, "GET", "/", &[], None, Duration::from_secs(2));
    assert!(refused.is_err(), "the server still answers");
}

#[test]
fn conflicting_start_options_are_refused() {
    let home = tempfile::tempdir().unwrap();
    let mut options = UiOptions::isolated(home.path());
    options.branch = Some("main".into());
    assert!(UiServer::start(options).unwrap_err().0.contains("--git"));
    let mut options = UiOptions::isolated(home.path());
    options.jobs = Some(home.path().join("jobs.json"));
    assert!(UiServer::start(options).unwrap_err().0.contains("--jobs"));
}

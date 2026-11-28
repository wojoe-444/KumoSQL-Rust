//! The local request boundary and the response every request gets.
//!
//! Before a page, an asset or an API route is served, a request must:
//!
//! * name this server in exactly one `Host` header: `127.0.0.1:<port>`, `localhost:<port>` or
//!   `[::1]:<port>` with the port the server listens on (DNS rebinding and proxies that present
//!   another name or port are refused);
//! * for `PUT`, `POST`, `PATCH` and `DELETE`, carry no `Origin`, or exactly the HTTP origin of
//!   that host (non-browser clients may leave it out);
//! * for every `/api` route, including `GET`, carry exactly one `X-KumoSQL-Session` header with the
//!   random secret this process generated at start-up (served only inside the pages' own
//!   `<meta name="kumosql-session-token">`).
//!
//! A refused request gets `403` and nothing is dispatched. Every response, refusals included,
//! carries a restrictive content security policy with `frame-ancestors 'none'`,
//! `Cache-Control: no-store`, `X-Content-Type-Options: nosniff` and `X-Frame-Options: DENY`; no
//! response ever carries a CORS header.

use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use base64::Engine;
use rand::RngCore;
use serde_json::{json, Value};

/// The header that carries the session secret on API requests.
pub const SESSION_HEADER: &str = "X-KumoSQL-Session";

/// The content security policy of every response.
pub const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// Largest JSON body most write endpoints accept.
pub const MAX_REQUEST_BYTES: usize = 5 * 1024 * 1024;
/// GitHub browsing requests.
pub const MAX_GITHUB_REQUEST_BYTES: usize = 8 * 1024 * 1024;
/// UI preferences and small settings.
pub const MAX_UI_STATE_BYTES: usize = 64 * 1024;
/// Job-history uploads.
pub const MAX_JOBS_REQUEST_BYTES: usize = 64 * 1024 * 1024;

/// A fresh session secret: 32 random bytes from the operating system, URL-safe base64 (43 characters).
pub fn new_session_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Compare two secrets without stopping at the first difference.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Whether `path` is an API route (the session header is required).
pub fn is_api(path: &str) -> bool {
    path == "/api" || path.starts_with("/api/")
}

/// Methods that change something: their `Origin`, when present, must be this server.
pub fn is_write(method: &Method) -> bool {
    matches!(
        *method,
        Method::PUT | Method::POST | Method::PATCH | Method::DELETE
    )
}

/// The authorities a request may name in `Host`.
pub fn authorities(port: u16) -> [String; 3] {
    [
        format!("127.0.0.1:{port}"),
        format!("localhost:{port}"),
        format!("[::1]:{port}"),
    ]
}

/// Check one request against the boundary; `Err` holds the message of the `403`.
pub fn check_boundary(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    port: u16,
    token: &str,
) -> Result<(), &'static str> {
    let hosts: Vec<&HeaderValue> = headers.get_all(header::HOST).iter().collect();
    let host = match hosts.as_slice() {
        [one] => one
            .to_str()
            .ok()
            .map(str::to_ascii_lowercase)
            .filter(|h| authorities(port).iter().any(|a| a == h)),
        _ => None,
    };
    let Some(host) = host else {
        return Err("use the local UI server address");
    };
    if is_write(method) {
        let origins: Vec<&HeaderValue> = headers.get_all(header::ORIGIN).iter().collect();
        if !origins.is_empty() {
            let expected = format!("http://{host}");
            let ok = origins.len() == 1
                && origins[0]
                    .to_str()
                    .is_ok_and(|o| o.to_ascii_lowercase() == expected);
            if !ok {
                return Err("request origin must match the local UI server");
            }
        }
    }
    if is_api(path) {
        let tokens: Vec<&HeaderValue> = headers.get_all(SESSION_HEADER).iter().collect();
        let ok = !token.is_empty()
            && tokens.len() == 1
            && constant_time_eq(tokens[0].as_bytes(), token.as_bytes());
        if !ok {
            return Err("reload the UI page for the current session");
        }
    }
    Ok(())
}

/// One response: a status, a body and its type.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
    /// Close the connection after this response (refusals).
    pub close: bool,
}

impl Reply {
    pub fn json(status: u16, value: &Value) -> Self {
        Reply {
            status,
            content_type: "application/json; charset=utf-8",
            body: serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec()),
            close: false,
        }
    }

    pub fn ok(value: Value) -> Self {
        Reply::json(200, &value)
    }

    pub fn error(status: u16, message: impl AsRef<str>) -> Self {
        Reply::json(status, &json!({"error": message.as_ref()}))
    }

    pub fn bytes(status: u16, content_type: &'static str, body: Vec<u8>) -> Self {
        Reply {
            status,
            content_type,
            body,
            close: false,
        }
    }

    pub fn closing(mut self) -> Self {
        self.close = true;
        self
    }

    /// The body as JSON (tests).
    pub fn json_body(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

/// The HTTP response with the hardening headers every answer carries.
pub fn into_response(reply: Reply) -> Response {
    let mut response = Response::new(Body::from(reply.body));
    *response.status_mut() =
        StatusCode::from_u16(reply.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(reply.content_type),
    );
    harden(headers);
    if reply.close {
        headers.insert(header::CONNECTION, HeaderValue::from_static("close"));
    }
    response
}

/// Add the security headers (and never a CORS header).
pub fn harden(headers: &mut HeaderMap) {
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    let cors: Vec<header::HeaderName> = headers
        .keys()
        .filter(|name| name.as_str().starts_with("access-control-"))
        .cloned()
        .collect();
    for name in cors {
        headers.remove(name);
    }
}

/// The media type of a request, lower-cased, without parameters.
pub fn media_type(headers: &HeaderMap) -> String {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// `Content-Length`, when present and a number.
pub fn content_length(headers: &HeaderMap) -> Option<usize> {
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<usize>().ok())
}

/// Parse a query string into `(key, value)` pairs, percent-decoded (`+` is a space).
pub fn parse_query(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (key, value) = part.split_once('=').unwrap_or((part, ""));
            (percent_decode(key), percent_decode(value))
        })
        .collect()
}

/// Decode `%XX` escapes and `+`; invalid escapes are kept as written.
pub fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(b) => {
                        out.push(b);
                        i += 3;
                    }
                    None => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (k, v) in pairs {
            map.append(
                header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_bytes(v.as_bytes()).unwrap(),
            );
        }
        map
    }

    #[test]
    fn tokens_are_long_random_and_url_safe() {
        let a = new_session_token();
        let b = new_session_token();
        assert_ne!(a, b);
        assert_eq!(a.len(), 43);
        assert!(a
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    }

    #[test]
    fn hosts_must_name_this_server_once() {
        let ok = headers(&[("host", "127.0.0.1:5000")]);
        assert!(check_boundary(&Method::GET, "/", &ok, 5000, "t").is_ok());
        for host in ["LOCALHOST:5000", "[::1]:5000"] {
            assert!(
                check_boundary(&Method::GET, "/", &headers(&[("host", host)]), 5000, "t").is_ok()
            );
        }
        for bad in [
            vec![("host", "127.0.0.1:5001")],
            vec![("host", "evil.example:5000")],
            vec![("host", "127.0.0.1")],
            vec![],
            vec![("host", "127.0.0.1:5000"), ("host", "127.0.0.1:5000")],
        ] {
            assert!(check_boundary(&Method::GET, "/", &headers(&bad), 5000, "t").is_err());
        }
    }

    #[test]
    fn write_origins_must_match_the_host() {
        let base = [("host", "localhost:9"), ("x-kumosql-session", "t")];
        let with = |origin: &str| {
            let mut h = headers(&base);
            h.append(header::ORIGIN, HeaderValue::from_str(origin).unwrap());
            h
        };
        assert!(check_boundary(&Method::POST, "/api/x", &headers(&base), 9, "t").is_ok());
        assert!(
            check_boundary(&Method::POST, "/api/x", &with("http://localhost:9"), 9, "t").is_ok()
        );
        for bad in [
            "http://127.0.0.1:9",
            "https://localhost:9",
            "null",
            "http://localhost:1",
        ] {
            assert!(
                check_boundary(&Method::PUT, "/api/x", &with(bad), 9, "t").is_err(),
                "{bad}"
            );
        }
        // reads ignore Origin
        assert!(check_boundary(&Method::GET, "/api/x", &with("http://evil"), 9, "t").is_ok());
    }

    #[test]
    fn api_routes_need_the_current_token() {
        let h = |t: &str| headers(&[("host", "127.0.0.1:1"), ("x-kumosql-session", t)]);
        assert!(check_boundary(&Method::GET, "/api/version", &h("secret"), 1, "secret").is_ok());
        assert!(check_boundary(&Method::GET, "/api/version", &h("wrong"), 1, "secret").is_err());
        assert!(check_boundary(&Method::GET, "/api", &h(""), 1, "secret").is_err());
        let none = headers(&[("host", "127.0.0.1:1")]);
        assert!(check_boundary(&Method::GET, "/api/version", &none, 1, "secret").is_err());
        assert!(check_boundary(&Method::GET, "/", &none, 1, "secret").is_ok());
        assert!(check_boundary(&Method::GET, "/apix", &none, 1, "secret").is_ok());
    }

    #[test]
    fn query_strings_are_decoded() {
        assert_eq!(
            parse_query("node=p.d.t&column=a%20b&x=1+2&bad=%zz&e"),
            vec![
                ("node".into(), "p.d.t".into()),
                ("column".into(), "a b".into()),
                ("x".into(), "1 2".into()),
                ("bad".into(), "%zz".into()),
                ("e".into(), "".into()),
            ]
        );
        assert_eq!(percent_decode("%"), "%");
        assert_eq!(percent_decode("a%2"), "a%2");
        assert_eq!(percent_decode("%C3%A9"), "é");
    }
}

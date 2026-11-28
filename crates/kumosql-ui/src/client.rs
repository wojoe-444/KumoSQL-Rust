//! A small HTTP/1.1 client for the local server, used by the smoke test and the tests.
//!
//! [`send`] writes exactly the headers it is given (so tests can send a foreign `Host`, a duplicate
//! header or none at all). [`Client`] behaves like the browser: it reads the session token from
//! the page's `<meta name="kumosql-session-token">` and sends it only on `/api` requests.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use serde_json::Value;

/// One answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    /// The first header of that name (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// The body as JSON (`Null` when it is not JSON).
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

fn decode_chunked(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(end) = data.windows(2).position(|w| w == b"\r\n") {
        let size_text = String::from_utf8_lossy(&data[..end]);
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .unwrap_or(0);
        data = &data[end + 2..];
        if size == 0 || data.len() < size {
            out.extend_from_slice(&data[..size.min(data.len())]);
            break;
        }
        out.extend_from_slice(&data[..size]);
        data = data.get(size + 2..).unwrap_or(&[]);
    }
    out
}

/// Send one request with exactly `headers` (plus `Content-Length` for a body and
/// `Connection: close`) and read the whole answer.
pub fn send(
    addr: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout: Duration,
) -> std::io::Result<Response> {
    let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let mut request = format!("{method} {target} HTTP/1.1\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    request.push_str("Connection: close\r\n\r\n");
    let mut bytes = request.into_bytes();
    if let Some(body) = body {
        bytes.extend_from_slice(body);
    }
    stream.write_all(&bytes)?;
    stream.flush()?;
    let mut raw = Vec::new();
    match stream.read_to_end(&mut raw) {
        Ok(_) => {}
        // a server that closes right after a refusal may reset the socket once the answer is in
        Err(e) if !raw.is_empty() && e.kind() == std::io::ErrorKind::ConnectionReset => {}
        Err(e) => return Err(e),
    }
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "no HTTP header"))?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "no HTTP status"))?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    let mut body = raw[split + 4..].to_vec();
    let chunked = headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked")
    });
    if chunked {
        body = decode_chunked(&body);
    } else if let Some(length) = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse::<usize>().ok())
    {
        body.truncate(length);
    }
    Ok(Response {
        status,
        headers,
        body,
    })
}

/// The session token a page carries, if any.
pub fn token_in_page(page: &str) -> Option<String> {
    let marker = r#"name="kumosql-session-token" content=""#;
    let start = page.find(marker)? + marker.len();
    let end = page[start..].find('"')? + start;
    Some(page[start..end].to_string())
}

/// A client that talks to the server the way its own pages do.
#[derive(Debug, Clone)]
pub struct Client {
    pub addr: SocketAddr,
    pub timeout: Duration,
    token: Option<String>,
}

impl Client {
    pub fn new(port: u16) -> Self {
        Client {
            addr: SocketAddr::from(([127, 0, 0, 1], port)),
            timeout: Duration::from_secs(120),
            token: None,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// `Host: 127.0.0.1:<port>`.
    pub fn host(&self) -> String {
        format!("127.0.0.1:{}", self.addr.port())
    }

    /// Read the session token from the main page (as `session.js` does in the browser).
    pub fn bootstrap(&mut self) -> std::io::Result<String> {
        let host = self.host();
        let page = send(
            self.addr,
            "GET",
            "/",
            &[("Host", &host)],
            None,
            self.timeout,
        )?;
        let token = token_in_page(&page.text()).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "the page carries no session token",
            )
        })?;
        self.token = Some(token.clone());
        Ok(token)
    }

    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    /// A request the way a page sends it: own host, own origin on writes, the session header on
    /// `/api` routes, and `application/json` for a JSON body.
    pub fn request(
        &mut self,
        method: &str,
        target: &str,
        body: Option<&Value>,
    ) -> std::io::Result<Response> {
        let path = target.split('?').next().unwrap_or(target);
        let api = path == "/api" || path.starts_with("/api/");
        if api && self.token.is_none() {
            self.bootstrap()?;
        }
        let host = self.host();
        let origin = format!("http://{host}");
        let mut headers: Vec<(&str, &str)> = vec![("Host", &host)];
        if method != "GET" {
            headers.push(("Origin", &origin));
        }
        let token = self.token.clone().unwrap_or_default();
        if api {
            headers.push((crate::http::SESSION_HEADER, &token));
        }
        let bytes = body.map(|b| serde_json::to_vec(b).unwrap_or_default());
        if bytes.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        send(
            self.addr,
            method,
            target,
            &headers,
            bytes.as_deref(),
            self.timeout,
        )
    }

    pub fn get(&mut self, target: &str) -> std::io::Result<Response> {
        self.request("GET", target, None)
    }

    pub fn post(&mut self, target: &str, body: &Value) -> std::io::Result<Response> {
        self.request("POST", target, Some(body))
    }

    pub fn put(&mut self, target: &str, body: &Value) -> std::io::Result<Response> {
        self.request("PUT", target, Some(body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunked_bodies_are_decoded() {
        assert_eq!(
            decode_chunked(b"3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n"),
            b"abcde"
        );
    }

    #[test]
    fn tokens_are_read_from_pages() {
        let page = r#"<meta name="kumosql-session-token" content="abc-123">"#;
        assert_eq!(token_in_page(page).as_deref(), Some("abc-123"));
        assert_eq!(token_in_page("<html>"), None);
    }
}

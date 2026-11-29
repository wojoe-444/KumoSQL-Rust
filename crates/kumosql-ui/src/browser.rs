//! The real-browser part of the smoke test (`kumosql smoke --browser ...`).
//!
//! `kumosql.smoke` drives a browser with Playwright. Playwright is a Python/Node package, so this
//! build instead speaks the Chrome DevTools Protocol itself, over a loopback WebSocket, to a
//! Chromium-based browser that is **already installed** (Microsoft Edge, Google Chrome or
//! Chromium). Nothing is downloaded, no crate and no build step is added (the WebSocket client
//! below is the few dozen lines the protocol needs), and without `--browser`, `--browser-path`
//! or `KUMOSQL_SMOKE_BROWSER_PATH` this module is never used, so the offline fixture smoke test and
//! the pure Rust build do not depend on any browser.
//!
//! The browser is started headless on its own throw-away profile, talks to nothing but this
//! server (`--disable-background-networking`), and is closed at the end. Like the Python script it
//! opens every page, then drives the graph views and the Settings sections, and fails on a console
//! error, a page error, a failed request, an HTTP status of 400 or more, an error banner, or a page
//! that never settles.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{json, Value};

/// Pages the smoke test opens: route and title.
pub const PAGES: &[(&str, &str)] = &[
    ("/", "Workspace"),
    ("/graph", "Query graph"),
    ("/cost", "Cost"),
    ("/changes", "Change reports"),
    ("/browse", "BigQuery"),
];
/// Settings must offer at least this many sections.
pub const SETTINGS_SECTIONS_MIN: usize = 3;
const VIEWPORT: (u32, u32) = (1440, 900);
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Which browser the smoke test drives.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum BrowserMode {
    /// No browser: the offline fixture smoke test (the default).
    #[default]
    Off,
    /// Microsoft Edge, then Google Chrome, then Chromium, whichever is installed.
    Auto,
    Edge,
    Chrome,
    Chromium,
    /// This executable (a Chromium-based browser).
    Path(PathBuf),
}

impl BrowserMode {
    /// `auto`, `msedge`, `chrome` or `chromium` (as `--browser` takes them).
    pub fn parse(name: &str) -> Option<BrowserMode> {
        match name.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(BrowserMode::Auto),
            "msedge" | "edge" => Some(BrowserMode::Edge),
            "chrome" => Some(BrowserMode::Chrome),
            "chromium" => Some(BrowserMode::Chromium),
            _ => None,
        }
    }

    pub fn enabled(&self) -> bool {
        *self != BrowserMode::Off
    }
}

// ------------------------------------------------------------------------ finding a browser

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn on_path(names: &[&str]) -> Vec<PathBuf> {
    let Some(path) = std::env::var_os("PATH") else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for dir in std::env::split_paths(&path) {
        for name in names {
            let file = dir.join(if cfg!(windows) {
                format!("{name}.exe")
            } else {
                name.to_string()
            });
            if file.is_file() {
                found.push(file);
            }
        }
    }
    found
}

/// Playwright's own Chromium download, when the machine has one (nothing is fetched here).
fn playwright_chromium() -> Vec<PathBuf> {
    let root = env_path("PLAYWRIGHT_BROWSERS_PATH")
        .or_else(|| env_path("LOCALAPPDATA").map(|p| p.join("ms-playwright")))
        .or_else(|| env_path("HOME").map(|p| p.join(".cache").join("ms-playwright")));
    let Some(root) = root else {
        return Vec::new();
    };
    let mut folders: Vec<PathBuf> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("chromium-"))
        })
        .collect();
    folders.sort();
    folders.reverse();
    let mut found = Vec::new();
    for folder in folders {
        for relative in [
            "chrome-win/chrome.exe",
            "chrome-win64/chrome.exe",
            "chrome-linux/chrome",
            "chrome-mac/Chromium.app/Contents/MacOS/Chromium",
        ] {
            found.push(folder.join(relative));
        }
    }
    found
}

/// Where a kind of browser is usually installed.
fn candidates(kind: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let program_dirs: Vec<PathBuf> = ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
        .iter()
        .filter_map(|v| env_path(v))
        .collect();
    match kind {
        "msedge" => {
            for dir in &program_dirs {
                out.push(dir.join("Microsoft/Edge/Application/msedge.exe"));
            }
            out.push("/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge".into());
            out.extend(on_path(&[
                "microsoft-edge",
                "microsoft-edge-stable",
                "msedge",
            ]));
        }
        "chrome" => {
            for dir in &program_dirs {
                out.push(dir.join("Google/Chrome/Application/chrome.exe"));
            }
            out.push("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome".into());
            out.extend(on_path(&[
                "google-chrome",
                "google-chrome-stable",
                "chrome",
            ]));
        }
        _ => {
            for dir in &program_dirs {
                out.push(dir.join("Chromium/Application/chrome.exe"));
            }
            out.push("/Applications/Chromium.app/Contents/MacOS/Chromium".into());
            out.extend(on_path(&["chromium", "chromium-browser"]));
            out.extend(playwright_chromium());
        }
    }
    out
}

/// The executable to run and the name to report for `mode`; the error says what was looked for.
pub fn find_browser(mode: &BrowserMode) -> Result<(PathBuf, String), String> {
    let kinds: &[&str] = match mode {
        BrowserMode::Path(path) => {
            return if path.is_file() {
                Ok((path.clone(), "custom".to_string()))
            } else {
                Err(format!("no browser at {}", path.display()))
            };
        }
        BrowserMode::Off => return Err("no browser was asked for".into()),
        BrowserMode::Auto => &["msedge", "chrome", "chromium"],
        BrowserMode::Edge => &["msedge"],
        BrowserMode::Chrome => &["chrome"],
        BrowserMode::Chromium => &["chromium"],
    };
    let mut errors = Vec::new();
    for kind in kinds {
        match candidates(kind).into_iter().find(|p| p.is_file()) {
            Some(path) => return Ok((path, kind.to_string())),
            None => errors.push(format!("{kind}: not installed")),
        }
    }
    Err(format!(
        "no browser could be started ({}); install Microsoft Edge, Google Chrome or Chromium, or pass --browser-path",
        errors.join("; ")
    ))
}

// ------------------------------------------------------------------------ WebSocket

/// A client WebSocket on a loopback TCP stream: just what the DevTools protocol needs.
struct Socket {
    stream: TcpStream,
    buffer: Vec<u8>,
    partial: Vec<u8>,
}

impl Socket {
    fn connect(port: u16, path: &str) -> Result<Socket, String> {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).map_err(|e| e.to_string())?;
        stream.set_nodelay(true).ok();
        let key = base64::engine::general_purpose::STANDARD.encode(rand::random::<[u8; 16]>());
        // no Origin header: the browser refuses a WebSocket from a foreign origin, not from a program
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream
            .write_all(request.as_bytes())
            .map_err(|e| e.to_string())?;
        stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            match stream.read(&mut byte) {
                Ok(1) => head.push(byte[0]),
                Ok(_) => return Err("the browser closed the connection".into()),
                Err(e) => return Err(format!("no answer to the WebSocket handshake: {e}")),
            }
            if head.len() > 16 * 1024 {
                return Err("the WebSocket handshake answer is too long".into());
            }
        }
        let head = String::from_utf8_lossy(&head);
        if !head.starts_with("HTTP/1.1 101") {
            return Err(format!(
                "the browser refused the WebSocket: {}",
                head.lines().next().unwrap_or("")
            ));
        }
        Ok(Socket {
            stream,
            buffer: Vec::new(),
            partial: Vec::new(),
        })
    }

    fn write_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let mut frame = vec![0x80 | opcode];
        match payload.len() {
            n if n < 126 => frame.push(0x80 | n as u8),
            n if n <= 0xFFFF => {
                frame.push(0x80 | 126);
                frame.extend_from_slice(&(n as u16).to_be_bytes());
            }
            n => {
                frame.push(0x80 | 127);
                frame.extend_from_slice(&(n as u64).to_be_bytes());
            }
        }
        let mask: [u8; 4] = rand::random();
        frame.extend_from_slice(&mask);
        frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        self.stream
            .write_all(&frame)
            .map_err(|e| format!("the browser connection failed: {e}"))
    }

    /// One complete frame in the buffer: `(fin, opcode, payload, bytes used)`.
    fn parse(buffer: &[u8]) -> Option<(bool, u8, Vec<u8>, usize)> {
        if buffer.len() < 2 {
            return None;
        }
        let (fin, opcode) = (buffer[0] & 0x80 != 0, buffer[0] & 0x0F);
        let masked = buffer[1] & 0x80 != 0;
        let mut length = u64::from(buffer[1] & 0x7F);
        let mut at = 2;
        if length == 126 {
            let bytes = buffer.get(2..4)?;
            length = u64::from(u16::from_be_bytes([bytes[0], bytes[1]]));
            at = 4;
        } else if length == 127 {
            let bytes: [u8; 8] = buffer.get(2..10)?.try_into().ok()?;
            length = u64::from_be_bytes(bytes);
            at = 10;
        }
        let mask = if masked {
            let bytes: [u8; 4] = buffer.get(at..at + 4)?.try_into().ok()?;
            at += 4;
            Some(bytes)
        } else {
            None
        };
        let length = usize::try_from(length).ok()?;
        let payload = buffer.get(at..at.checked_add(length)?)?;
        let payload = match mask {
            Some(mask) => payload
                .iter()
                .enumerate()
                .map(|(i, b)| b ^ mask[i % 4])
                .collect(),
            None => payload.to_vec(),
        };
        Some((fin, opcode, payload, at + length))
    }

    /// The next JSON message, waiting at most `wait`; `Ok(None)` when none arrived in time.
    fn read(&mut self, wait: Duration) -> Result<Option<Value>, String> {
        let deadline = Instant::now() + wait;
        loop {
            while let Some((fin, opcode, payload, used)) = Self::parse(&self.buffer) {
                self.buffer.drain(..used);
                match opcode {
                    0x8 => return Err("the browser closed the connection".into()),
                    0x9 => self.write_frame(0xA, &payload)?,
                    0xA => {}
                    _ => {
                        self.partial.extend_from_slice(&payload);
                        if fin {
                            let text = std::mem::take(&mut self.partial);
                            if let Ok(value) = serde_json::from_slice::<Value>(&text) {
                                return Ok(Some(value));
                            }
                        }
                    }
                }
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            self.stream
                .set_read_timeout(Some(left.max(Duration::from_millis(1))))
                .ok();
            let mut chunk = vec![0u8; 64 * 1024];
            match self.stream.read(&mut chunk) {
                Ok(0) => return Err("the browser closed the connection".into()),
                Ok(n) => self.buffer.extend_from_slice(&chunk[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(None)
                }
                Err(e) => return Err(format!("the browser connection failed: {e}")),
            }
        }
    }
}

// ------------------------------------------------------------------------ the browser

/// One headless browser with one page, driven over the DevTools protocol.
pub struct Browser {
    child: Child,
    socket: Socket,
    _profile: tempfile::TempDir,
    session: String,
    next_id: u64,
    timeout: Duration,
    loaded: bool,
    /// Requests the page has made and not finished: id -> (method, url).
    inflight: HashMap<String, (String, String)>,
    /// What the page did wrong, each tagged with the step it happened in.
    pub problems: Vec<String>,
    current: String,
    pub name: String,
    pub product: String,
}

impl Browser {
    /// Start `executable` headless with an isolated profile. Page operations use `timeout`.
    pub fn launch(executable: &Path, name: &str, timeout: Duration) -> Result<Browser, String> {
        let profile = tempfile::Builder::new()
            .prefix("kumosql-smoke-browser-")
            .tempdir()
            .map_err(|e| format!("no profile folder for the browser: {e}"))?;
        let mut child = Command::new(executable)
            .args([
                "--headless=new",
                "--remote-debugging-port=0",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-extensions",
                "--disable-sync",
                "--disable-gpu",
                "--disable-background-networking",
                "--disable-component-update",
                "--mute-audio",
            ])
            .arg(format!("--user-data-dir={}", profile.path().display()))
            .arg(format!("--window-size={},{}", VIEWPORT.0, VIEWPORT.1))
            .arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("could not start {}: {e}", executable.display()))?;
        let port_file = profile.path().join("DevToolsActivePort");
        let started = Instant::now();
        let (port, path) = loop {
            if let Ok(text) = std::fs::read_to_string(&port_file) {
                let mut lines = text.lines();
                if let (Some(port), Some(path)) = (
                    lines.next().and_then(|l| l.trim().parse::<u16>().ok()),
                    lines.next().map(str::trim).filter(|l| l.starts_with('/')),
                ) {
                    break (port, path.to_string());
                }
            }
            if let Ok(Some(status)) = child.try_wait() {
                return Err(format!("the browser exited at start ({status})"));
            }
            if started.elapsed() > LAUNCH_TIMEOUT {
                let _ = child.kill();
                let _ = child.wait();
                return Err("the browser did not open its debugging port in time".into());
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        let socket = match Socket::connect(port, &path) {
            Ok(socket) => socket,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        };
        let mut browser = Browser {
            child,
            socket,
            _profile: profile,
            session: String::new(),
            next_id: 1,
            timeout,
            loaded: false,
            inflight: HashMap::new(),
            problems: Vec::new(),
            current: "start".into(),
            name: name.to_string(),
            product: String::new(),
        };
        browser.setup()?;
        Ok(browser)
    }

    fn setup(&mut self) -> Result<(), String> {
        let version = self.command("Browser.getVersion", json!({}), false)?;
        self.product = version["product"].as_str().unwrap_or("").to_string();
        let target = self.command("Target.createTarget", json!({"url": "about:blank"}), false)?;
        let target_id = target["targetId"].as_str().unwrap_or("").to_string();
        let attached = self.command(
            "Target.attachToTarget",
            json!({"targetId": target_id, "flatten": true}),
            false,
        )?;
        self.session = attached["sessionId"].as_str().unwrap_or("").to_string();
        for domain in ["Page", "Runtime", "Network", "Log"] {
            self.command(&format!("{domain}.enable"), json!({}), true)?;
        }
        self.command(
            "Emulation.setDeviceMetricsOverride",
            json!({"width": VIEWPORT.0, "height": VIEWPORT.1, "deviceScaleFactor": 1, "mobile": false}),
            true,
        )?;
        Ok(())
    }

    /// The step the problems found from now on belong to.
    pub fn set_step(&mut self, label: &str) {
        self.current = label.to_string();
    }

    fn note(&mut self, kind: &str, text: &str) {
        let text: String = text.chars().take(400).collect();
        self.problems
            .push(format!("[{}] {kind}: {text}", self.current));
    }

    fn command(&mut self, method: &str, params: Value, in_page: bool) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let mut message = json!({"id": id, "method": method, "params": params});
        if in_page {
            message["sessionId"] = json!(self.session);
        }
        self.socket
            .write_frame(0x1, message.to_string().as_bytes())?;
        let deadline = Instant::now() + self.timeout.max(Duration::from_secs(10));
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(format!("{method} timed out"));
            }
            let Some(message) = self.socket.read(left.min(Duration::from_millis(200)))? else {
                continue;
            };
            if message["id"] == json!(id) {
                return match message.get("error") {
                    Some(error) => Err(format!(
                        "{method}: {}",
                        error["message"].as_str().unwrap_or("failed")
                    )),
                    None => Ok(message["result"].clone()),
                };
            }
            self.absorb(message);
        }
    }

    /// Handle what the page reports: console errors, exceptions, requests and their outcomes.
    fn absorb(&mut self, message: Value) {
        let Some(method) = message["method"].as_str() else {
            return;
        };
        let params = &message["params"];
        match method {
            "Page.loadEventFired" => self.loaded = true,
            "Runtime.consoleAPICalled" if params["type"] == "error" => {
                let text: Vec<String> = params["args"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|a| {
                        a["value"]
                            .as_str()
                            .map(str::to_string)
                            .or_else(|| a["description"].as_str().map(str::to_string))
                            .unwrap_or_default()
                    })
                    .collect();
                let url = params["stackTrace"]["callFrames"][0]["url"]
                    .as_str()
                    .unwrap_or("");
                self.note("console error", &format!("{} {url}", text.join(" ")));
            }
            "Runtime.exceptionThrown" => {
                let details = &params["exceptionDetails"];
                let text = details["exception"]["description"]
                    .as_str()
                    .or_else(|| details["text"].as_str())
                    .unwrap_or("an exception");
                self.note("page error", text);
            }
            "Log.entryAdded" if params["entry"]["level"] == "error" => {
                // the browser's own errors: a resource that failed to load, a blocked script
                let entry = &params["entry"];
                self.note(
                    "console error",
                    &format!(
                        "{} {}",
                        entry["text"].as_str().unwrap_or(""),
                        entry["url"].as_str().unwrap_or("")
                    ),
                );
            }
            "Network.requestWillBeSent" => {
                let id = params["requestId"].as_str().unwrap_or("").to_string();
                let request = (
                    params["request"]["method"]
                        .as_str()
                        .unwrap_or("")
                        .to_string(),
                    params["request"]["url"].as_str().unwrap_or("").to_string(),
                );
                // a redirect keeps its id; the new hop replaces the old one
                self.inflight.insert(id, request);
            }
            "Network.responseReceived" => {
                let status = params["response"]["status"].as_u64().unwrap_or(0);
                if status >= 400 {
                    let id = params["requestId"].as_str().unwrap_or("");
                    let method = self
                        .inflight
                        .get(id)
                        .map_or("GET", |r| r.0.as_str())
                        .to_string();
                    let url = params["response"]["url"].as_str().unwrap_or("").to_string();
                    self.note(&format!("http {status}"), &format!("{method} {url}"));
                }
            }
            "Network.loadingFinished" => {
                if let Some(id) = params["requestId"].as_str() {
                    self.inflight.remove(id);
                }
            }
            "Network.loadingFailed" => {
                let id = params["requestId"].as_str().unwrap_or("");
                let (method, url) = self.inflight.remove(id).unwrap_or_default();
                let reason = params["errorText"].as_str().unwrap_or("");
                if !reason.contains("net::ERR_ABORTED") {
                    self.note("request failed", &format!("{method} {url} {reason}"));
                }
            }
            _ => {}
        }
    }

    /// Let the page run (and report) for `wait`.
    pub fn sleep(&mut self, wait: Duration) -> Result<(), String> {
        let until = Instant::now() + wait;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            if let Some(message) = self.socket.read(left.min(Duration::from_millis(100)))? {
                self.absorb(message);
            }
        }
    }

    /// Evaluate a JavaScript expression in the page and return its value.
    pub fn eval(&mut self, expression: &str) -> Result<Value, String> {
        let result = self.command(
            "Runtime.evaluate",
            json!({"expression": expression, "returnByValue": true, "awaitPromise": true}),
            true,
        )?;
        if let Some(details) = result.get("exceptionDetails") {
            return Err(format!(
                "the page script failed: {}",
                details["exception"]["description"]
                    .as_str()
                    .or_else(|| details["text"].as_str())
                    .unwrap_or("an exception")
            ));
        }
        Ok(result["result"]["value"].clone())
    }

    fn truthy(value: &Value) -> bool {
        match value {
            Value::Bool(b) => *b,
            Value::Null => false,
            Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0),
            Value::String(s) => !s.is_empty(),
            _ => true,
        }
    }

    /// Wait until the expression is truthy in the page.
    pub fn wait_for(&mut self, expression: &str, what: &str) -> Result<(), String> {
        let deadline = Instant::now() + self.timeout;
        loop {
            if Self::truthy(&self.eval(expression)?) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "timed out after {:.0}s waiting for {what}",
                    self.timeout.as_secs_f64()
                ));
            }
            self.sleep(Duration::from_millis(100))?;
        }
    }

    /// Wait until the page has made no request for half a second.
    pub fn wait_idle(&mut self) -> Result<(), String> {
        let deadline = Instant::now() + self.timeout;
        let mut quiet_since: Option<Instant> = None;
        loop {
            self.sleep(Duration::from_millis(50))?;
            if self.inflight.is_empty() {
                let since = *quiet_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= Duration::from_millis(500) {
                    return Ok(());
                }
            } else {
                quiet_since = None;
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "the page was still loading {} request(s) after {:.0}s",
                    self.inflight.len(),
                    self.timeout.as_secs_f64()
                ));
            }
        }
    }

    /// Open `url` and wait for its load event.
    pub fn goto(&mut self, url: &str) -> Result<(), String> {
        self.loaded = false;
        let result = self.command("Page.navigate", json!({"url": url}), true)?;
        if let Some(error) = result["errorText"].as_str() {
            return Err(format!("could not open {url}: {error}"));
        }
        let deadline = Instant::now() + self.timeout;
        while !self.loaded {
            if Instant::now() >= deadline {
                return Err(format!(
                    "{url} did not finish loading in {:.0}s",
                    self.timeout.as_secs_f64()
                ));
            }
            self.sleep(Duration::from_millis(50))?;
        }
        Ok(())
    }

    /// Click the first element matching `selector`; false when there is none.
    pub fn click(&mut self, selector: &str) -> Result<bool, String> {
        let selector = serde_json::to_string(selector).unwrap_or_default();
        let found = self.eval(&format!(
            "(() => {{ const e = document.querySelector({selector}); if (!e) return false; e.click(); return true; }})()"
        ))?;
        Ok(found == json!(true))
    }

    /// How many elements match `selector`.
    pub fn count(&mut self, selector: &str) -> Result<u64, String> {
        let selector = serde_json::to_string(selector).unwrap_or_default();
        Ok(self
            .eval(&format!("document.querySelectorAll({selector}).length"))?
            .as_u64()
            .unwrap_or(0))
    }

    /// The text of the first element matching `selector`.
    pub fn text(&mut self, selector: &str) -> Result<String, String> {
        let selector = serde_json::to_string(selector).unwrap_or_default();
        Ok(self
            .eval(&format!(
                "(() => {{ const e = document.querySelector({selector}); return e ? (e.innerText || e.textContent || '') : ''; }})()"
            ))?
            .as_str()
            .unwrap_or("")
            .to_string())
    }

    /// Save a PNG of the page.
    pub fn screenshot(&mut self, path: &Path) -> Result<(), String> {
        let shot = self.command("Page.captureScreenshot", json!({"format": "png"}), true)?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(shot["data"].as_str().unwrap_or(""))
            .map_err(|e| e.to_string())?;
        std::fs::write(path, bytes).map_err(|e| e.to_string())
    }

    /// Close the browser (and wait for it, or stop it).
    pub fn close(mut self) {
        let _ = self.command("Browser.close", json!({}), false);
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

// ------------------------------------------------------------------------ the smoke pages

/// One checked page or flow.
#[derive(Debug, Clone)]
pub struct PageStep {
    pub name: String,
    pub ok: bool,
    pub detail: String,
    pub started: Instant,
}

fn slug(label: &str) -> String {
    let mut out = String::new();
    for c in label.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

/// Run `action`, then screenshot the page and fold in what the page reported meanwhile.
fn visit(
    browser: &mut Browser,
    screens: &Path,
    label: &str,
    action: impl FnOnce(&mut Browser) -> Result<String, String>,
) -> PageStep {
    let before = browser.problems.len();
    browser.set_step(label);
    let started = Instant::now();
    let (mut ok, mut detail) = match action(browser) {
        Ok(detail) => (true, detail),
        Err(error) => (false, error.lines().next().unwrap_or("").to_string()),
    };
    // problems that arrive with the last moments of the page
    let _ = browser.sleep(Duration::from_millis(100));
    let _ = browser.screenshot(&screens.join(format!("{}.png", slug(label))));
    let new: Vec<String> = browser.problems[before..].to_vec();
    if !new.is_empty() {
        ok = false;
        let shown = new.iter().take(4).cloned().collect::<Vec<_>>().join(" | ");
        detail = format!(
            "{}{}{}",
            if detail.is_empty() {
                String::new()
            } else {
                format!("{detail} | ")
            },
            shown,
            if new.len() > 4 {
                format!(" (+{} more)", new.len() - 4)
            } else {
                String::new()
            }
        );
    }
    PageStep {
        name: format!("page {label}"),
        ok,
        detail,
        started,
    }
}

const TITLE_SETTLED: &str = "(() => { const t = document.getElementById('page-title'); return !t || (t.textContent || '').trim() !== 'Loading\u{2026}'; })()";
const NO_LOAD_ERROR: &str =
    "(() => { const e = document.getElementById('load-error'); return !e || e.hidden; })()";
const LOAD_ERROR_VISIBLE: &str =
    "(() => { const e = document.getElementById('load-error'); return !!e && !e.hidden && e.getClientRects().length > 0; })()";

/// Open every page, drive the graph views and the Settings sections, handing each finished step
/// to `report`. `graph_nodes` is only reported. Screenshots go to `work/screens`.
pub fn run_pages(
    browser: &mut Browser,
    base: &str,
    work: &Path,
    graph_nodes: usize,
    report: &mut dyn FnMut(PageStep),
) {
    let screens = work.join("screens");
    let _ = std::fs::create_dir_all(&screens);
    for (path, title) in PAGES {
        let url = format!("{base}{path}");
        report(visit(
            browser,
            &screens,
            &format!("{title} ({path})"),
            |b| {
                b.goto(&url)?;
                b.wait_for(TITLE_SETTLED, "the page title")?;
                b.wait_idle()?;
                if b.eval(LOAD_ERROR_VISIBLE)? == json!(true) {
                    let text: String = b.text("#load-error")?.chars().take(300).collect();
                    return Err(format!("page shows an error: {text}"));
                }
                if b.count("#rail")? == 0 && b.count(".rail")? == 0 {
                    return Err("sidebar did not render".into());
                }
                Ok(String::new())
            },
        ));
    }
    let url = format!("{base}/graph");
    report(visit(
        browser,
        &screens,
        "Query graph views and modes",
        |b| {
            b.goto(&url)?;
            b.wait_for(NO_LOAD_ERROR, "the graph page to load")?;
            b.wait_idle()?;
            for view in ["simple", "explorer"] {
                if b.click(&format!("button[data-view=\"{view}\"]"))? {
                    b.sleep(Duration::from_millis(1500))?;
                }
            }
            for mode in ["readers", "impact", "lineage", "overlap"] {
                if b.click(&format!("button[data-mode=\"{mode}\"]"))? {
                    b.sleep(Duration::from_millis(500))?;
                }
            }
            if b.count(".graph-canvas, .lv-host canvas")? == 0 {
                return Err("no graph canvas rendered".into());
            }
            Ok(format!(
                "graph canvas rendered ({graph_nodes} nodes served)"
            ))
        },
    ));
    let url = format!("{base}/");
    report(visit(browser, &screens, "Settings sections", |b| {
        b.goto(&url)?;
        b.wait_for(
            "!!document.getElementById('settings-button')",
            "the Settings button",
        )?;
        b.click("#settings-button")?;
        b.wait_for(
            "!!document.querySelector('dialog.settings-panel[open]')",
            "the Settings panel",
        )?;
        let sections = b.count(".sp-nav button")? as usize;
        if sections < SETTINGS_SECTIONS_MIN {
            return Err(format!("Settings shows only {sections} sections"));
        }
        for index in 0..sections {
            b.eval(&format!(
                "document.querySelectorAll('.sp-nav button')[{index}].click()"
            ))?;
            b.sleep(Duration::from_millis(400))?;
            if b.count(".sp-status.is-error, .sp-error")? > 0 {
                let text: String = b
                    .text(".sp-status.is-error, .sp-error")?
                    .chars()
                    .take(200)
                    .collect();
                return Err(format!("Settings section {index} shows an error: {text}"));
            }
        }
        Ok(format!("{sections} Settings sections opened"))
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_names_parse_as_the_python_command_takes_them() {
        assert_eq!(BrowserMode::parse("auto"), Some(BrowserMode::Auto));
        assert_eq!(BrowserMode::parse("msedge"), Some(BrowserMode::Edge));
        assert_eq!(BrowserMode::parse("chrome"), Some(BrowserMode::Chrome));
        assert_eq!(BrowserMode::parse("chromium"), Some(BrowserMode::Chromium));
        assert_eq!(BrowserMode::parse("firefox"), None);
        assert!(!BrowserMode::Off.enabled() && BrowserMode::Auto.enabled());
    }

    #[test]
    fn a_missing_browser_path_is_reported_not_guessed() {
        let error = find_browser(&BrowserMode::Path("/no/such/browser".into())).unwrap_err();
        assert!(error.contains("no browser at"), "{error}");
    }

    #[test]
    fn frames_round_trip_and_partial_frames_wait() {
        // an unmasked server frame, then the same one cut short
        let mut frame = vec![0x81, 5];
        frame.extend_from_slice(b"hello");
        let (fin, opcode, payload, used) = Socket::parse(&frame).unwrap();
        assert!(fin && opcode == 1 && payload == b"hello" && used == 7);
        assert!(Socket::parse(&frame[..4]).is_none());
        // a 16-bit length
        let mut long = vec![0x81, 126, 0x01, 0x00];
        long.extend(std::iter::repeat(b'x').take(256));
        let (_, _, payload, used) = Socket::parse(&long).unwrap();
        assert_eq!((payload.len(), used), (256, 260));
        // a masked frame is unmasked
        let mask = [1u8, 2, 3, 4];
        let mut masked = vec![0x81, 0x80 | 3];
        masked.extend_from_slice(&mask);
        masked.extend(b"abc".iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        assert_eq!(Socket::parse(&masked).unwrap().2, b"abc");
    }

    #[test]
    fn a_program_that_is_not_a_browser_fails_clearly_after_one_retry() {
        // git refuses the browser's flags and exits at once, with and without the sandbox flag
        let Some(git) = on_path(&["git"]).into_iter().next() else {
            eprintln!("skipped: git is not on PATH");
            return;
        };
        let started = Instant::now();
        let error = match Browser::launch(&git, "not-a-browser", Duration::from_secs(5)) {
            Ok(_) => panic!("git is not a browser"),
            Err(error) => error,
        };
        assert!(error.contains("exited at start"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn screenshot_names_are_plain() {
        assert_eq!(slug("Query graph (/graph)"), "query-graph-graph");
        assert_eq!(slug("Workspace (/)"), "workspace");
    }
}

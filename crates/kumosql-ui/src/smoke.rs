//! End-to-end smoke test of the local UI, the release gate for anything touching loading, the
//! graph, the API or the request boundary (`kumosql smoke`).
//!
//! It reproduces a locked-down laptop without a browser or administrator rights: a scratch data
//! folder outside AppData, the real server on an ephemeral port in this process, no network. It
//! writes a small Dataform fixture project (or connects a git repository when one is given), loads
//! it through the API the way the pages do, waits for the two-stage analysis, checks every page
//! and asset, the core `/api/*` views and the security boundary (foreign `Host`, missing session
//! token, foreign `Origin`, non-JSON writes, hardening headers, token injection), restarts the
//! server on the same folder, and fails on an unresponsive server or an `ERROR` line in `ui.log`.
//!
//! Every step is reported; [`SmokeReport::ok`] is the verdict. A JSON report is written to the
//! work folder, which is removed afterwards unless it was given or `keep` is set.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use kumosql_pipeline::git_repo::{self, GitOptions};

use crate::app::UiOptions;
use crate::browser::{self, Browser, BrowserMode};
use crate::client::{self, Client};
use crate::http::SESSION_HEADER;
use crate::server::UiServer;
use crate::{assets, live};

/// A trivial request slower than this means the server is hung.
pub const SLOW_REQUEST_SECONDS: f64 = 10.0;
/// The fixture's default dataset: a node there means a reference resolved wrongly.
pub const FIXTURE_DEFAULT_DATASET: &str = "fx_scratch";

/// How to run the smoke test.
#[derive(Debug, Clone)]
pub struct SmokeOptions {
    /// Scratch folder for the data folder and the report (default: a new temporary folder).
    pub work_dir: Option<PathBuf>,
    /// Keep a temporary work folder instead of deleting it.
    pub keep: bool,
    /// Connect this Dataform git remote (or local path) the way Settings does, instead of the
    /// built-in fixture. Needs the local git CLI.
    pub repo: Option<String>,
    pub branch: Option<String>,
    /// Seconds to wait for loading and the background analysis.
    pub timeout: Duration,
    /// Fail if the graph has fewer nodes (default: the fixture's own count).
    pub min_nodes: Option<usize>,
    /// Fail if the graph has nodes in this dataset (empty to skip).
    pub forbid_dataset: String,
    /// Restart the server on the same folder and check what must survive a restart.
    pub second_start: bool,
    /// How soon a saved Git project's graph must be ready after restart.
    pub second_start_limit: Duration,
    /// Print one line per step.
    pub print: bool,
    /// Drive a real, already installed Chromium-based browser through every page (default: no
    /// browser, the offline fixture test).
    pub browser: BrowserMode,
    /// Seconds each page (and each wait inside it) may take in the browser.
    pub page_timeout: Duration,
    /// Do not block SSH. By default git cannot use SSH during the test, like a locked-down
    /// laptop; the block applies to the git processes of this test only.
    pub allow_ssh: bool,
}

impl Default for SmokeOptions {
    fn default() -> Self {
        SmokeOptions {
            work_dir: None,
            keep: false,
            repo: None,
            branch: None,
            timeout: Duration::from_secs(900),
            min_nodes: None,
            forbid_dataset: FIXTURE_DEFAULT_DATASET.to_string(),
            second_start: true,
            second_start_limit: Duration::from_secs(20),
            print: true,
            browser: BrowserMode::Off,
            page_timeout: Duration::from_secs(90),
            allow_ssh: false,
        }
    }
}

/// One checked step.
#[derive(Debug, Clone, PartialEq)]
pub struct SmokeStep {
    pub name: String,
    pub ok: bool,
    pub detail: String,
    pub seconds: f64,
}

/// Every step and where the report was written.
#[derive(Debug, Clone, Default)]
pub struct SmokeReport {
    pub steps: Vec<SmokeStep>,
    pub work_dir: PathBuf,
    print: bool,
}

impl SmokeReport {
    /// Every step passed.
    pub fn ok(&self) -> bool {
        !self.steps.is_empty() && self.steps.iter().all(|s| s.ok)
    }

    pub fn failures(&self) -> Vec<&SmokeStep> {
        self.steps.iter().filter(|s| !s.ok).collect()
    }

    fn step(&mut self, name: &str, ok: bool, detail: impl Into<String>, started: Instant) -> bool {
        let detail = detail.into();
        let seconds = kumosql_refactor::util::round_to(started.elapsed().as_secs_f64(), 1);
        if self.print {
            println!(
                "{}  {name} ({seconds:.1}s){}",
                if ok { "PASS" } else { "FAIL" },
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(": {detail}")
                }
            );
        }
        self.steps.push(SmokeStep {
            name: name.to_string(),
            ok,
            detail,
            seconds,
        });
        ok
    }

    pub fn to_json(&self) -> Value {
        json!({
            "ok": self.ok(),
            "steps": self.steps.iter().map(|s| json!({"step": s.name, "ok": s.ok, "detail": s.detail, "seconds": s.seconds})).collect::<Vec<_>>(),
        })
    }
}

// ------------------------------------------------------------------------ fixture

/// The fixture Dataform project: two declared sources, two staging views and two marts that
/// repeat the same `WITH` table, every model in an explicit dataset.
pub fn fixture_files() -> BTreeMap<String, String> {
    let files: &[(&str, &str)] = &[
        (
            "workflow_settings.yaml",
            "defaultProject: fx-project\ndefaultLocation: US\ndefaultDataset: fx_scratch\ndefaultAssertionDataset: fx_assertions\n",
        ),
        (
            "definitions/raw/orders.sqlx",
            "config {\n  type: \"declaration\",\n  schema: \"raw\",\n  name: \"orders\",\n  columns: {\n    order_id: \"order id\",\n    customer_id: \"customer\",\n    amount: \"amount\",\n    status: \"status\",\n    created_at: \"time\"\n  }\n}\n",
        ),
        (
            "definitions/raw/customers.sqlx",
            "config {\n  type: \"declaration\",\n  schema: \"raw\",\n  name: \"customers\",\n  columns: {\n    customer_id: \"customer\",\n    name: \"name\",\n    region: \"region\"\n  }\n}\n",
        ),
        (
            "definitions/staging/stg_orders.sqlx",
            "config { type: \"view\", schema: \"staging\", tags: [\"daily\"] }\n\nSELECT order_id, customer_id, amount, status, created_at\nFROM ${ref(\"orders\")}\nWHERE status != 'cancelled'\n",
        ),
        (
            "definitions/staging/stg_customers.sqlx",
            "config { type: \"view\", schema: \"staging\" }\n\nSELECT customer_id, name, region\nFROM ${ref(\"customers\")}\n",
        ),
        (
            "definitions/marts/customer_revenue.sqlx",
            "config { type: \"table\", schema: \"marts\", tags: [\"daily\"] }\n\nWITH paid AS (\n  SELECT customer_id, amount\n  FROM ${ref(\"stg_orders\")}\n  WHERE amount > 0\n)\nSELECT c.customer_id, c.region, SUM(p.amount) AS revenue\nFROM ${ref(\"stg_customers\")} AS c\nJOIN paid AS p ON p.customer_id = c.customer_id\nGROUP BY c.customer_id, c.region\n",
        ),
        (
            "definitions/marts/region_revenue.sqlx",
            "config { type: \"table\", schema: \"marts\" }\n\nWITH paid AS (\n  SELECT customer_id, amount\n  FROM ${ref(\"stg_orders\")}\n  WHERE amount > 0\n)\nSELECT c.region, SUM(p.amount) AS revenue\nFROM ${ref(\"stg_customers\")} AS c\nJOIN paid AS p ON p.customer_id = c.customer_id\nGROUP BY c.region\n",
        ),
    ];
    files
        .iter()
        .map(|(p, t)| (p.to_string(), t.to_string()))
        .collect()
}

/// Graph nodes the fixture has.
pub const FIXTURE_NODES: usize = 6;

/// Write the fixture project into `dir` (for `--project DIR` use).
pub fn write_fixture(dir: &Path) -> std::io::Result<()> {
    for (path, text) in fixture_files() {
        let target = dir.join(&path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(target, text)?;
    }
    Ok(())
}

/// A job-history export (JSON lines) over the fixture's tables.
pub fn fixture_jobs() -> String {
    let rows = [
        json!({"job_id": "fx-1", "creation_time": "2026-11-01T06:00:00Z", "user_email": "ana@example.com",
               "job_type": "QUERY", "statement_type": "CREATE_TABLE_AS_SELECT", "total_bytes_billed": 2_000_000_000u64,
               "total_bytes_processed": 2_000_000_000u64,
               "referenced_tables": [{"project_id": "fx-project", "dataset_id": "raw", "table_id": "orders"},
                                     {"project_id": "fx-project", "dataset_id": "raw", "table_id": "customers"}],
               "destination_table": {"project_id": "fx-project", "dataset_id": "marts", "table_id": "customer_revenue"}}),
        json!({"job_id": "fx-2", "creation_time": "2026-11-02T06:00:00Z", "user_email": "bo@example.com",
               "job_type": "QUERY", "statement_type": "SELECT", "total_bytes_billed": 10_485_760u64,
               "total_bytes_processed": 10_485_760u64,
               "referenced_tables": [{"project_id": "fx-project", "dataset_id": "marts", "table_id": "customer_revenue"}],
               "destination_table": {"project_id": "fx-project", "dataset_id": "_anon", "table_id": "anon_result"}}),
    ];
    rows.iter()
        .map(|r| r.to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

// ------------------------------------------------------------------------ watchdog

struct Watchdog {
    stop: Arc<AtomicBool>,
    slowest: Arc<Mutex<f64>>,
    failures: Arc<Mutex<Vec<String>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Watchdog {
    fn start(port: u16) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let slowest = Arc::new(Mutex::new(0.0f64));
        let failures = Arc::new(Mutex::new(Vec::new()));
        let (s, w, f) = (
            Arc::clone(&stop),
            Arc::clone(&slowest),
            Arc::clone(&failures),
        );
        let thread = std::thread::spawn(move || {
            let mut client =
                Client::new(port).with_timeout(Duration::from_secs_f64(SLOW_REQUEST_SECONDS * 3.0));
            while !s.load(Ordering::SeqCst) {
                let started = Instant::now();
                for attempt in 1..=2 {
                    match client.get("/api/version") {
                        Ok(r) if r.status == 200 => break,
                        Ok(r) => {
                            f.lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push(format!("/api/version answered {}", r.status));
                            break;
                        }
                        // Windows sometimes resets a fresh local connection while the server is busy;
                        // only a second failure in a row counts.
                        Err(_) if attempt == 1 => continue,
                        Err(e) => {
                            f.lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push(format!("/api/version failed twice: {e}"));
                        }
                    }
                }
                let took = started.elapsed().as_secs_f64();
                let mut slowest = w.lock().unwrap_or_else(|e| e.into_inner());
                *slowest = slowest.max(took);
                drop(slowest);
                for _ in 0..10 {
                    if s.load(Ordering::SeqCst) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        });
        Watchdog {
            stop,
            slowest,
            failures,
            thread: Some(thread),
        }
    }

    fn finish(mut self) -> (f64, Vec<String>) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let slowest = *self.slowest.lock().unwrap_or_else(|e| e.into_inner());
        let failures = self
            .failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        (slowest, failures)
    }
}

// ------------------------------------------------------------------------ checks

fn hardened(response: &client::Response) -> Result<(), String> {
    let csp = response.header("Content-Security-Policy").unwrap_or("");
    if !csp.contains("frame-ancestors 'none'")
        || !csp.contains("script-src 'self'")
        || csp.contains("'unsafe-inline'")
    {
        return Err(format!("content security policy is {csp:?}"));
    }
    if response.header("Cache-Control") != Some("no-store") {
        return Err("Cache-Control is not no-store".into());
    }
    if response.header("X-Content-Type-Options") != Some("nosniff") {
        return Err("X-Content-Type-Options is not nosniff".into());
    }
    if let Some((name, _)) = response
        .headers
        .iter()
        .find(|(k, _)| k.to_ascii_lowercase().starts_with("access-control-"))
    {
        return Err(format!("a CORS header was sent: {name}"));
    }
    Ok(())
}

fn security_checks(report: &mut SmokeReport, server: &UiServer, client: &mut Client) {
    let addr = server.addr();
    let host = client.host();
    let token = client.token().unwrap_or("").to_string();
    let timeout = Duration::from_secs(30);
    let started = Instant::now();
    let foreign = format!("evil.example:{}", server.port());
    let outcome = client::send(addr, "GET", "/", &[("Host", &foreign)], None, timeout)
        .map_err(|e| e.to_string())
        .and_then(|r| {
            if r.status == 403 {
                hardened(&r)
            } else {
                Err(format!("answered {}", r.status))
            }
        });
    report.step(
        "foreign Host is refused (DNS rebinding)",
        outcome.is_ok(),
        outcome.err().unwrap_or_default(),
        started,
    );

    let started = Instant::now();
    let outcome = client::send(
        addr,
        "GET",
        "/api/version",
        &[("Host", &host)],
        None,
        timeout,
    )
    .map_err(|e| e.to_string())
    .and_then(|r| {
        if r.status == 403 {
            Ok(())
        } else {
            Err(format!("answered {}", r.status))
        }
    })
    .and_then(|_| {
        client::send(
            addr,
            "GET",
            "/api/version",
            &[("Host", &host), (SESSION_HEADER, "wrong-session")],
            None,
            timeout,
        )
        .map_err(|e| e.to_string())
        .and_then(|r| {
            if r.status == 403 {
                Ok(())
            } else {
                Err(format!("a wrong token answered {}", r.status))
            }
        })
    });
    report.step(
        "API calls need the session token",
        outcome.is_ok(),
        outcome.err().unwrap_or_default(),
        started,
    );

    let started = Instant::now();
    let body = br#"{"theme":"dark"}"#;
    let outcome = client::send(
        addr,
        "PUT",
        "/api/settings/ui",
        &[
            ("Host", &host),
            ("Origin", "http://evil.example"),
            (SESSION_HEADER, &token),
            ("Content-Type", "application/json"),
        ],
        Some(body),
        timeout,
    )
    .map_err(|e| e.to_string())
    .and_then(|r| {
        if r.status == 403 {
            Ok(())
        } else {
            Err(format!("answered {}", r.status))
        }
    });
    report.step(
        "foreign Origin is refused on writes",
        outcome.is_ok(),
        outcome.err().unwrap_or_default(),
        started,
    );

    let started = Instant::now();
    let outcome = client::send(
        addr,
        "POST",
        "/api/project/clear",
        &[
            ("Host", &host),
            (SESSION_HEADER, &token),
            ("Content-Type", "text/plain"),
        ],
        Some(b"{}"),
        timeout,
    )
    .map_err(|e| e.to_string())
    .and_then(|r| {
        if r.status == 415 {
            hardened(&r)
        } else {
            Err(format!("answered {}", r.status))
        }
    });
    report.step(
        "JSON writes need application/json",
        outcome.is_ok(),
        outcome.err().unwrap_or_default(),
        started,
    );

    let started = Instant::now();
    let mut problems = Vec::new();
    for route in assets::page_routes() {
        match client::send(addr, "GET", route, &[("Host", &host)], None, timeout) {
            Ok(r) if r.status == 200 => {
                let text = r.text();
                if client::token_in_page(&text).as_deref() != Some(server.session_token()) {
                    problems.push(format!("{route}: no session token"));
                }
                if text.contains(assets::TOKEN_PLACEHOLDER) {
                    problems.push(format!("{route}: placeholder left"));
                }
                if let Err(e) = hardened(&r) {
                    problems.push(format!("{route}: {e}"));
                }
            }
            Ok(r) => problems.push(format!("{route}: {}", r.status)),
            Err(e) => problems.push(format!("{route}: {e}")),
        }
    }
    report.step(
        "every page carries the session token and hardening headers",
        problems.is_empty(),
        problems.join("; "),
        started,
    );
}

fn pages_and_assets(report: &mut SmokeReport, client: &mut Client) {
    let started = Instant::now();
    let mut problems = Vec::new();
    for (route, asset) in assets::ROUTES {
        match client.get(route) {
            Ok(r) if r.status == 200 => {
                if r.header("Content-Type") != Some(asset.content_type) {
                    problems.push(format!("{route}: type {:?}", r.header("Content-Type")));
                }
                if r.body.is_empty() {
                    problems.push(format!("{route}: empty"));
                }
            }
            Ok(r) => problems.push(format!("{route}: {}", r.status)),
            Err(e) => problems.push(format!("{route}: {e}")),
        }
    }
    report.step(
        &format!(
            "{} pages and assets are served from the binary",
            assets::ROUTES.len()
        ),
        problems.is_empty(),
        problems.join("; "),
        started,
    );
}

fn check_get(
    report: &mut SmokeReport,
    client: &mut Client,
    path: &str,
    check: impl FnOnce(&Value) -> Result<String, String>,
) -> Value {
    let started = Instant::now();
    match client.get(path) {
        Ok(r) if r.status == 200 => {
            let body = r.json();
            match check(&body) {
                Ok(detail) => report.step(&format!("GET {path}"), true, detail, started),
                Err(detail) => report.step(&format!("GET {path}"), false, detail, started),
            };
            body
        }
        Ok(r) => {
            report.step(
                &format!("GET {path}"),
                false,
                format!(
                    "{}: {}",
                    r.status,
                    r.text().chars().take(300).collect::<String>()
                ),
                started,
            );
            Value::Null
        }
        Err(e) => {
            report.step(&format!("GET {path}"), false, e.to_string(), started);
            Value::Null
        }
    }
}

fn check_post(
    report: &mut SmokeReport,
    client: &mut Client,
    name: &str,
    path: &str,
    body: &Value,
) -> Option<Value> {
    let started = Instant::now();
    match client.post(path, body) {
        Ok(r) if r.status == 200 => {
            report.step(name, true, "", started);
            Some(r.json())
        }
        Ok(r) => {
            report.step(
                name,
                false,
                format!(
                    "{}: {}",
                    r.status,
                    r.text().chars().take(600).collect::<String>()
                ),
                started,
            );
            None
        }
        Err(e) => {
            report.step(name, false, e.to_string(), started);
            None
        }
    }
}

fn ok_detail(_: &Value) -> Result<String, String> {
    Ok(String::new())
}

fn not_pending(body: &Value) -> Result<String, String> {
    if body.get("pending").is_some() {
        Err("still pending after the analysis finished".into())
    } else {
        Ok(String::new())
    }
}

/// The git settings of this test: SSH is blocked unless `allow_ssh`. They belong to the servers the
/// test starts and nothing else; the environment of this process is not touched.
fn git_options(options: &SmokeOptions) -> GitOptions {
    let git = GitOptions::default();
    if options.allow_ssh {
        git
    } else {
        git.with_blocked_ssh()
    }
}

/// A git call with the blocked SSH command must fail with its marker, or the block is not working.
fn check_ssh_blocked(report: &mut SmokeReport, git: &GitOptions, work: &Path) {
    let started = Instant::now();
    let outcome = git_repo::git_with(
        git,
        &[
            "ls-remote",
            "--",
            "ssh://git@example.org/octocat/Hello-World.git",
        ],
        Some(work),
        None,
    );
    let (blocked, detail) = match outcome {
        Err(error) if error.to_string().contains(git_repo::BLOCKED_SSH_MARKER) => (
            true,
            "git's SSH command is replaced by one that fails".to_string(),
        ),
        Err(error) => (
            false,
            format!(
                "the blocked SSH command was not used: {}",
                error.to_string().chars().take(200).collect::<String>()
            ),
        ),
        Ok(_) => (false, "git reached an SSH remote".to_string()),
    };
    report.step("SSH is blocked for the test", blocked, detail, started);
}

fn session(
    report: &mut SmokeReport,
    options: &SmokeOptions,
    work: &Path,
    home: &Path,
    data_dir: &Path,
) -> Option<UiServer> {
    let started = Instant::now();
    let git = git_options(options);
    if options.repo.is_some() && !options.allow_ssh {
        check_ssh_blocked(report, &git, work);
    }
    let server = match UiServer::start(UiOptions {
        git_options: git,
        ..UiOptions::isolated(home)
    }) {
        Ok(server) => server,
        Err(e) => {
            report.step("server starts", false, e.to_string(), started);
            return None;
        }
    };
    report.step(
        "server starts",
        true,
        format!("port {}", server.port()),
        started,
    );
    let mut client = Client::new(server.port()).with_timeout(options.timeout);
    let started = Instant::now();
    let bootstrapped = client.bootstrap();
    report.step(
        "the page hands out the session token",
        bootstrapped.is_ok(),
        bootstrapped
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default(),
        started,
    );
    security_checks(report, &server, &mut client);
    pages_and_assets(report, &mut client);

    check_post(
        report,
        &mut client,
        "choose local data folder",
        "/api/storage",
        &json!({"folder": data_dir.display().to_string()}),
    );
    let started = Instant::now();
    let loaded = match &options.repo {
        Some(repo) => {
            let saved = client
                .post(
                    "/api/repositories",
                    &json!({"repositories": [{"url": repo, "branch": options.branch}]}),
                )
                .map(|r| (r.status, r.json()));
            let id = match &saved {
                Ok((200, body)) => body["active"].as_str().map(str::to_string),
                _ => None,
            };
            report.step(
                "connect repository",
                id.is_some(),
                match &saved {
                    Ok((s, b)) if id.is_none() => format!("{s}: {b}"),
                    Err(e) => e.to_string(),
                    _ => String::new(),
                },
                started,
            );
            let Some(id) = id else { return Some(server) };
            let started = Instant::now();
            match client.post("/api/repositories/activate", &json!({"id": id})) {
                Ok(r) if r.status == 200 => {
                    let body = r.json();
                    report.step(
                        "load repository",
                        true,
                        format!(
                            "{}, {} files",
                            body["label"].as_str().unwrap_or(""),
                            body["files"]
                        ),
                        started,
                    )
                }
                Ok(r) => report.step(
                    "load repository",
                    false,
                    format!(
                        "{}: {}",
                        r.status,
                        r.text().chars().take(600).collect::<String>()
                    ),
                    started,
                ),
                Err(e) => report.step("load repository", false, e.to_string(), started),
            }
        }
        None => match client.post(
            "/api/project",
            &json!({"files": fixture_files(), "label": "smoke fixture"}),
        ) {
            Ok(r) if r.status == 200 && r.json()["files"] == json!(fixture_files().len()) => report
                .step(
                    "load the fixture project through the API",
                    true,
                    format!("{} files", fixture_files().len()),
                    started,
                ),
            Ok(r) => report.step(
                "load the fixture project through the API",
                false,
                format!("{}: {}", r.status, r.text()),
                started,
            ),
            Err(e) => report.step(
                "load the fixture project through the API",
                false,
                e.to_string(),
                started,
            ),
        },
    };
    if !loaded {
        return Some(server);
    }

    // stage one: the graph answers while the slow analysis may still run
    let min_nodes = options.min_nodes.unwrap_or(if options.repo.is_some() {
        1
    } else {
        FIXTURE_NODES
    });
    let forbid = options.forbid_dataset.clone();
    let graph = check_get(report, &mut client, "/api/graph", |body| {
        let nodes = body["nodes"].as_array().cloned().unwrap_or_default();
        let edges = body["edges"].as_array().map_or(0, Vec::len);
        let phantom: Vec<String> = nodes
            .iter()
            .filter_map(|n| n["id"].as_str())
            .filter(|id| !forbid.is_empty() && format!(".{id}.").contains(&format!(".{forbid}.")))
            .map(str::to_string)
            .collect();
        let detail = format!(
            "{} nodes, {edges} edges, complete: {}",
            nodes.len(),
            body["completeness"]["complete"]
        );
        if nodes.len() < min_nodes {
            Err(format!("{detail} (expected at least {min_nodes})"))
        } else if !phantom.is_empty() {
            Err(format!(
                "{detail}; {} nodes in {forbid} (first: {})",
                phantom.len(),
                phantom[0]
            ))
        } else {
            Ok(detail)
        }
    });

    let started = Instant::now();
    let status = live::wait_for_analysis(server.app(), options.timeout);
    let state = status["state"].as_str().unwrap_or("").to_string();
    report.step(
        "background analysis finishes",
        state == "done" || state == "idle",
        format!(
            "state {state} after {}s at stage {:?}",
            status["elapsed"],
            status["stage"].as_str().unwrap_or("")
        ),
        started,
    );

    if options.repo.is_none() {
        check_post(
            report,
            &mut client,
            "load job history",
            "/api/jobs",
            &json!({"filename": "jobs.jsonl", "text": fixture_jobs()}),
        );
    }
    check_get(report, &mut client, "/api/status", |b| {
        if b["analysis"]["state"] == "running" {
            Err("analysis still running".into())
        } else {
            Ok(String::new())
        }
    });
    check_get(report, &mut client, "/api/cost", |b| {
        not_pending(b)?;
        if b.get("opportunities").is_none() {
            return Err("no opportunities list".into());
        }
        Ok(format!(
            "has_jobs {}, {} opportunities",
            b["has_jobs"],
            b["opportunities"].as_array().map_or(0, Vec::len)
        ))
    });
    check_get(report, &mut client, "/api/changes", |b| {
        not_pending(b)?;
        Ok(format!(
            "{} proposals",
            b["proposals"].as_array().map_or(0, Vec::len)
        ))
    });
    if options.repo.is_none() {
        check_get(
            report,
            &mut client,
            "/api/impact?node=fx-project.staging.stg_orders&column=amount&change=drop",
            |b| {
                if b.get("source").is_none() {
                    Err("no source block".into())
                } else {
                    Ok(String::new())
                }
            },
        );
        check_get(
            report,
            &mut client,
            "/api/overlaps?node=fx-project.marts.region_revenue",
            ok_detail,
        );
        check_get(report, &mut client, "/api/shared-models", |b| {
            let groups = b["groups"].as_array().map_or(0, Vec::len);
            if groups == 0 {
                Err("the repeated WITH table was not found".into())
            } else {
                Ok(format!("{groups} repeated WITH tables"))
            }
        });
        check_post(
            report,
            &mut client,
            "POST /api/transform",
            "/api/transform",
            &json!({"sql": "SELECT id FROM t WHERE 1 = 1", "rules": ["remove_trivial_predicates"]}),
        );
    }
    check_get(report, &mut client, "/api/repositories", |b| {
        let errors: Vec<String> = b["repositories"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|i| i["error"].as_str().map(str::to_string))
            .collect();
        if errors.is_empty() {
            Ok(String::new())
        } else {
            Err(errors.join("; "))
        }
    });
    for path in [
        "/api/settings",
        "/api/storage",
        "/api/workflow-configs",
        "/api/rules",
        "/api/reduce",
        "/api/refactor",
        "/api/scope-fields",
        "/api/tags",
        "/api/catalogs",
        "/api/data-sources",
        "/api/scope-queries",
        "/api/equivalences",
        "/api/prover",
        "/api/lineage-limits",
        "/api/version",
    ] {
        check_get(report, &mut client, path, ok_detail);
    }
    let started = Instant::now();
    let saved = client.put("/api/settings/ui", &json!({"theme": "dark", "smoke": true}));
    report.step(
        "save a UI setting",
        saved.as_ref().is_ok_and(|r| r.status == 200),
        saved.err().map(|e| e.to_string()).unwrap_or_default(),
        started,
    );
    if options.browser.enabled() {
        let nodes = graph["nodes"].as_array().map_or(0, Vec::len);
        browser_steps(report, options, &server, work, nodes);
    }
    Some(server)
}

/// Open every page in a real browser (`--browser`, `--browser-path`). A browser that is not
/// installed, or does not start, is a failed step, since it was asked for.
fn browser_steps(
    report: &mut SmokeReport,
    options: &SmokeOptions,
    server: &UiServer,
    work: &Path,
    graph_nodes: usize,
) {
    let started = Instant::now();
    let launched = browser::find_browser(&options.browser)
        .and_then(|(path, name)| Browser::launch(&path, &name, options.page_timeout));
    let mut browser = match launched {
        Ok(browser) => browser,
        Err(error) => {
            report.step("browser available", false, error, started);
            return;
        }
    };
    report.step(
        "browser available",
        true,
        format!("{} ({})", browser.name, browser.product),
        started,
    );
    let base = format!("http://127.0.0.1:{}", server.port());
    browser::run_pages(&mut browser, &base, work, graph_nodes, &mut |step| {
        report.step(&step.name, step.ok, step.detail, step.started);
    });
    browser.close();
}

fn second_start(report: &mut SmokeReport, options: &SmokeOptions, home: &Path, old_token: &str) {
    let restarted = Instant::now();
    let server = match UiServer::start(UiOptions {
        autoload: options.repo.is_some(),
        git_options: git_options(options),
        ..UiOptions::isolated(home)
    }) {
        Ok(server) => server,
        Err(e) => {
            report.step("second start", false, e.to_string(), restarted);
            return;
        }
    };
    let mut client = Client::new(server.port()).with_timeout(Duration::from_secs(60));
    let fresh = client.bootstrap().unwrap_or_default();
    let stale = client::send(
        server.addr(),
        "GET",
        "/api/version",
        &[("Host", &client.host()), (SESSION_HEADER, old_token)],
        None,
        Duration::from_secs(30),
    )
    .map(|r| r.status)
    .unwrap_or(0);
    report.step(
        "a restart replaces the session token",
        !fresh.is_empty() && fresh != old_token && stale == 403,
        format!("old token answered {stale}"),
        restarted,
    );
    let started = Instant::now();
    let settings = client
        .get("/api/settings")
        .map(|r| r.json())
        .unwrap_or(Value::Null);
    report.step(
        "settings survive a restart",
        settings["ui"]["smoke"] == true,
        String::new(),
        started,
    );
    if options.repo.is_some() {
        let min_nodes = options.min_nodes.unwrap_or(1).max(1);
        let mut nodes = 0;
        let mut ready = false;
        while let Some(remaining) = options.second_start_limit.checked_sub(restarted.elapsed()) {
            if remaining.is_zero() {
                break;
            }
            client = client.with_timeout(remaining);
            let graph = client
                .get("/api/graph")
                .map(|r| r.json())
                .unwrap_or(Value::Null);
            nodes = graph["nodes"].as_array().map_or(0, Vec::len);
            if nodes >= min_nodes && graph.get("pending").is_none() {
                ready = restarted.elapsed() <= options.second_start_limit;
                break;
            }
            let remaining = options
                .second_start_limit
                .saturating_sub(restarted.elapsed());
            std::thread::sleep(remaining.min(Duration::from_millis(500)));
        }
        report.step(
            "second start shows the saved project",
            ready,
            format!(
                "{nodes} nodes (needed {min_nodes}, limit {:.2}s)",
                options.second_start_limit.as_secs_f64()
            ),
            restarted,
        );
    }
    server.shutdown();
}

/// Run the smoke test. Never panics on a failed step; the report says what failed.
pub fn run(options: &SmokeOptions) -> SmokeReport {
    let temp = if options.work_dir.is_none() {
        tempfile::Builder::new()
            .prefix("kumosql-smoke-")
            .tempdir()
            .ok()
    } else {
        None
    };
    let work = options
        .work_dir
        .clone()
        .or_else(|| temp.as_ref().map(|t| t.path().to_path_buf()))
        .unwrap_or_else(|| std::env::temp_dir().join("kumosql-smoke"));
    let mut report = SmokeReport {
        steps: Vec::new(),
        work_dir: work.clone(),
        print: options.print,
    };
    let started = Instant::now();
    let work = match std::path::absolute(work).and_then(|path| {
        std::fs::create_dir_all(&path)?;
        Ok(path)
    }) {
        Ok(path) => path,
        Err(error) => {
            report.step(
                "create the smoke work folder",
                false,
                error.to_string(),
                started,
            );
            return report;
        }
    };
    report.work_dir = work.clone();
    let (home, data_dir) = (work.join("home"), work.join("data"));
    let started = Instant::now();
    let in_appdata = data_dir
        .display()
        .to_string()
        .to_lowercase()
        .contains("appdata\\roaming")
        || data_dir
            .display()
            .to_string()
            .to_lowercase()
            .contains("appdata/roaming");
    report.step(
        "local data folder is outside AppData\\Roaming",
        !in_appdata,
        data_dir.display().to_string(),
        started,
    );

    let server = session(&mut report, options, &work, &home, &data_dir);
    let old_token = server
        .as_ref()
        .map(|s| s.session_token().to_string())
        .unwrap_or_default();
    if let Some(server) = server {
        let watchdog = Watchdog::start(server.port());
        // a burst of requests while the watchdog runs: the server must stay responsive
        let mut client = Client::new(server.port());
        for _ in 0..5 {
            let _ = client.get("/api/graph");
            let _ = client.get("/api/status");
        }
        std::thread::sleep(Duration::from_millis(1200));
        let (slowest, failures) = watchdog.finish();
        let started = Instant::now();
        report.step(
            "server stayed responsive",
            failures.is_empty() && slowest < SLOW_REQUEST_SECONDS,
            format!(
                "slowest trivial request {slowest:.2}s{}",
                if failures.is_empty() {
                    String::new()
                } else {
                    format!("; {failures:?}")
                }
            ),
            started,
        );
        server.shutdown();
        if options.second_start && report.ok() {
            second_start(&mut report, options, &home, &old_token);
        }
    }

    let started = Instant::now();
    let errors: Vec<String> = std::fs::read_to_string(home.join("ui.log"))
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains(" ERROR "))
        .map(str::to_string)
        .collect();
    report.step(
        "no errors in ui.log",
        errors.is_empty(),
        errors
            .iter()
            .take(5)
            .cloned()
            .collect::<Vec<_>>()
            .join(" | "),
        started,
    );
    let _ = std::fs::write(
        work.join("smoke-report.json"),
        serde_json::to_vec_pretty(&report.to_json()).unwrap_or_default(),
    );
    if options.print {
        println!(
            "\n{}. Report: {}",
            if report.ok() {
                "SMOKE TEST PASSED"
            } else {
                "SMOKE TEST FAILED"
            },
            work.join("smoke-report.json").display()
        );
    }
    if let Some(temp) = temp {
        if options.keep {
            let _ = temp.keep();
        }
    }
    report
}

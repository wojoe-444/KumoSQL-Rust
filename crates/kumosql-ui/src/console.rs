//! What the server tells the person running it: start-up lines, background tasks and errors on the
//! console, and everything (request lines included) in `ui.log` in the data folder, rotated at 1 MB.
//!
//! Request lines keep only the *keys* of a query string, never its values (which can name a
//! project or a table), and nothing here writes a session token.
//!
//! **Unexpected failures** (a panic in a request, the background analysis or a graph refresh, or an
//! error nobody expected) are described by a [`Failure`]: its kind (a type name), an error code
//! ([`classify`]) and where it happened ([`place`]: `kumosql-ui/live.rs:812`, a file name and a
//! line, never a folder). Mirrors `kumosql.console.log_failure` and `where`:
//!
//! * [`Console::log_failure`] writes one `ERROR [code] message (Kind at place)` line and the
//!   redacted trace to `ui.log` only, never to the console, and the trace only once per failure;
//!   it returns the place, which is safe to show anywhere.
//! * [`Console::report_failure`] does the same and shows one clean line on the console.
//! * [`catch`] runs work and turns a panic into a [`Failure`] that knows where the panic happened;
//!   the panic's message (which can hold SQL, a table name or a folder) is never written anywhere.
//!
//! Neither the log nor the console ever gets an error's message: only the caller's own summary
//! (with absolute paths replaced, [`scrub`]), the kind, the code, the place and a `Line N, Col: M`
//! position when the message had one.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

/// `ui.log` is renamed to `ui.log.1` once it grows past this.
pub const MAX_LOG_BYTES: u64 = 1024 * 1024;
const RECENT_LINES: usize = 300;
/// What [`place`] answers when nothing says where a failure happened.
pub const UNKNOWN_PLACE: &str = "an unknown place";
/// The trace line [`Console::log_failure`] writes instead of a second copy of a trace.
pub const ALREADY_LOGGED: &str = "  (its traceback is above, where the stage it stopped logged it)";

/// The console and the log file.
#[derive(Debug)]
pub struct Console {
    log: Option<PathBuf>,
    echo: bool,
    verbose: AtomicBool,
    /// Failure summaries keep their folders (`--no-redact`); credentials are removed either way.
    names_visible: AtomicBool,
    recent: Mutex<VecDeque<String>>,
    shown: Mutex<VecDeque<String>>,
}

impl Console {
    /// Log to `log` (when given); print to standard error only when `echo`.
    pub fn new(log: Option<PathBuf>, echo: bool) -> Self {
        Console {
            log,
            echo,
            verbose: AtomicBool::new(false),
            names_visible: AtomicBool::new(false),
            recent: Mutex::new(VecDeque::new()),
            shown: Mutex::new(VecDeque::new()),
        }
    }

    /// No console output and no file (tests).
    pub fn silent() -> Self {
        Console::new(None, false)
    }

    pub fn log_path(&self) -> Option<&Path> {
        self.log.as_deref()
    }

    pub fn set_verbose(&self, verbose: bool) {
        self.verbose.store(verbose, Ordering::Relaxed);
    }

    /// Keep folders and names in failure summaries (local debugging with `--no-redact`).
    /// Credentials are removed either way, and a failure's own message is never written.
    pub fn set_names_visible(&self, visible: bool) {
        self.names_visible.store(visible, Ordering::Relaxed);
    }

    /// A caller's own summary as it is written: one line, credentials removed, and folders replaced
    /// by `<path>` unless names are visible.
    fn summary(&self, message: &str) -> String {
        if self.names_visible.load(Ordering::Relaxed) {
            crate::redact::sanitize_credentials(message)
                .replace("\r\n", " | ")
                .replace(['\r', '\n'], " | ")
        } else {
            scrub(&crate::redact::sanitize_credentials(message))
        }
    }

    fn write(&self, level: &str, message: &str, show: bool) {
        // credentials never reach the log or the console, whatever the redaction setting
        let message = &crate::redact::sanitize_credentials(message);
        let stamp = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ");
        let line = format!("{stamp} {level} {message}");
        {
            let mut recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
            recent.push_back(line.clone());
            while recent.len() > RECENT_LINES {
                recent.pop_front();
            }
        }
        if let Some(path) = &self.log {
            append(path, &line);
        }
        if show {
            self.show(message);
        }
    }

    /// One line on the console only (standard error, when `echo`).
    fn show(&self, message: &str) {
        if !self.echo {
            return;
        }
        {
            let mut shown = self.shown.lock().unwrap_or_else(|e| e.into_inner());
            shown.push_back(message.to_string());
            while shown.len() > RECENT_LINES {
                shown.pop_front();
            }
        }
        eprintln!("{message}");
    }

    /// A line for the console and the log.
    pub fn say(&self, message: &str) {
        self.write("INFO", message, true);
    }

    /// A warning for the console and the log.
    pub fn warn(&self, message: &str) {
        self.write("WARNING", &format!("warning: {message}"), true);
    }

    /// An error: one clear line on the console, `ERROR` in the log.
    pub fn error(&self, message: &str) {
        self.write("ERROR", &format!("error: {message}"), true);
    }

    /// A request line: always in the log, on the console only with `--verbose`.
    pub fn request(&self, method: &str, path: &str, query: &str, status: u16) {
        let keys: Vec<&str> = query
            .split('&')
            .filter(|p| !p.is_empty())
            .map(|p| p.split('=').next().unwrap_or(""))
            .collect();
        let shown = if keys.is_empty() {
            path.to_string()
        } else {
            format!("{path}?{}", keys.join(","))
        };
        let verbose = self.verbose.load(Ordering::Relaxed);
        self.write("INFO", &format!("{method} {shown} {status}"), verbose);
    }

    /// Log an unexpected failure to `ui.log` only, never the console, so a thread may call it
    /// whatever its console is used for: one `ERROR [code] message (Kind at place)` line, then the
    /// redacted trace (`at place`, `Kind: [code]`), or, when this failure was logged before, a line
    /// saying the trace is above. `message` is the caller's own summary; it is [`scrub`]bed.
    /// Never panics; returns where the failure happened ([`Failure::place`]).
    pub fn log_failure(&self, message: &str, failure: &Failure) -> String {
        let summary = self.summary(message);
        self.write(
            "ERROR",
            &format!(
                "[{}] {summary} ({} at {})",
                failure.code, failure.kind, failure.place
            ),
            false,
        );
        if failure.place == UNKNOWN_PLACE {
            // no trace to write (and none written before)
        } else if failure.logged.swap(true, Ordering::SeqCst) {
            self.write("TRACE", ALREADY_LOGGED, false);
        } else {
            for line in failure.trace() {
                self.write("TRACE", &format!("  {line}"), false);
            }
        }
        failure.place.clone()
    }

    /// [`Console::log_failure`], then one line on the console: the summary, the code, the kind and
    /// the place, where the trace is, and what to do. Returns the place.
    pub fn report_failure(&self, message: &str, failure: &Failure) -> String {
        let place = self.log_failure(message, failure);
        self.show(&format!(
            "error [{}]: {} ({} at {place}); the redacted traceback is in ui.log. hint: {}",
            failure.code,
            self.summary(message),
            failure.kind,
            hint(&failure.code)
        ));
        place
    }

    /// The most recent lines (newest last).
    pub fn recent(&self, limit: usize) -> Vec<String> {
        let recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        let skip = recent.len().saturating_sub(limit);
        recent.iter().skip(skip).cloned().collect()
    }

    /// The most recent lines shown on the console (newest last); empty unless `echo`.
    pub fn shown(&self, limit: usize) -> Vec<String> {
        let shown = self.shown.lock().unwrap_or_else(|e| e.into_inner());
        let skip = shown.len().saturating_sub(limit);
        shown.iter().skip(skip).cloned().collect()
    }
}

fn append(path: &Path, line: &str) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_LOG_BYTES) {
        let _ = std::fs::rename(path, path.with_extension("log.1"));
    }
    // the log is a convenience: a failed write never fails a request
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{line}");
    }
}

/// The start-up banner.
pub fn banner(url: &str, data_dir: &Path, log: Option<&Path>) -> Vec<String> {
    let mut lines = vec![
        format!(
            "KumoSQL {}{}",
            kumosql_core::VERSION,
            kumosql_core::VERSION_COMMIT
                .map(|c| format!(" ({c})"))
                .unwrap_or_default()
        ),
        format!("Local data folder: {}", data_dir.display()),
    ];
    if let Some(log) = log {
        lines.push(format!("Log file: {}", log.display()));
    }
    lines.push(format!("KumoSQL UI listening on {url}"));
    lines.push("Press Ctrl+C to stop.".to_string());
    lines
}

// ------------------------------------------------------------------------ failures

/// An unexpected failure, described by what is safe to write anywhere: its kind, its code and
/// where it happened. It holds no message, folder, table name or SQL. A failure's trace is
/// written once ([`Console::log_failure`]); later reports of the same failure point to it.
#[derive(Debug)]
pub struct Failure {
    kind: String,
    code: String,
    place: String,
    position: Option<String>,
    causes: usize,
    logged: AtomicBool,
}

impl Failure {
    fn build(kind: &str, text: &str, io: Option<&std::io::Error>, place: String) -> Failure {
        Failure {
            kind: safe_kind(kind),
            code: classify(io, text).to_string(),
            place,
            position: position(text),
            causes: 0,
            logged: AtomicBool::new(false),
        }
    }

    /// A failure of `kind` that nothing says the place of (`an unknown place`).
    pub fn unplaced(kind: &str) -> Failure {
        Failure::build(kind, "", None, UNKNOWN_PLACE.to_string())
    }

    /// `error`, where this is called. The kind is the error's type name; the code comes from the
    /// error, its sources and their messages, which are read for that and dropped.
    #[track_caller]
    pub fn of_error<E: std::error::Error + 'static>(error: &E) -> Failure {
        let location = std::panic::Location::caller();
        let mut text = error.to_string();
        let mut io = (error as &(dyn std::error::Error + 'static)).downcast_ref::<std::io::Error>();
        let mut causes = 0;
        let mut source = error.source();
        while let Some(cause) = source {
            causes += 1;
            text.push(' ');
            text.push_str(&cause.to_string());
            io = io.or_else(|| cause.downcast_ref::<std::io::Error>());
            source = cause.source();
        }
        let mut failure = Failure::build(
            short_type_name(std::any::type_name::<E>()),
            &text,
            io,
            place(location.file(), location.line(), None),
        );
        failure.causes = causes;
        failure
    }

    /// A failure only known by a message (an error returned as text), where this is called. The
    /// message decides the code and is dropped.
    #[track_caller]
    pub fn of_message(kind: &str, message: &str) -> Failure {
        let location = std::panic::Location::caller();
        Failure::build(
            kind,
            message,
            None,
            place(location.file(), location.line(), None),
        )
    }

    /// A panic caught by [`catch`]: where it panicked (recorded as it happened), kind `panic`.
    /// The payload's text decides the code and is dropped.
    pub fn of_panic(payload: &(dyn Any + Send)) -> Failure {
        let text = payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| payload.downcast_ref::<&str>().copied())
            .unwrap_or("");
        let at = LAST_PANIC
            .try_with(|slot| slot.borrow_mut().take())
            .ok()
            .flatten()
            .unwrap_or_else(|| UNKNOWN_PLACE.to_string());
        Failure::build("panic", text, None, at)
    }

    /// The same failure with this code (`KS-REQUEST`, `KS-ANALYSIS`, `KS-GRAPH-BUILD`, ...).
    pub fn with_code(mut self, code: &str) -> Failure {
        if code_shaped(code) {
            self.code = code.to_string();
        }
        self
    }

    /// The same failure named in `function` (`place in function`).
    pub fn in_function(mut self, function: &str) -> Failure {
        if self.place != UNKNOWN_PLACE && function_shaped(function) {
            self.place = format!("{} in {function}", self.place);
        }
        self
    }

    pub fn kind(&self) -> &str {
        &self.kind
    }

    pub fn code(&self) -> &str {
        &self.code
    }

    /// Where it happened: `kumosql-ui/live.rs:812` (KumoSQL's own code, by crate and file name),
    /// `file.rs:12` (other code, by file name only) or `an unknown place`.
    pub fn place(&self) -> &str {
        &self.place
    }

    /// Whether [`Console::log_failure`] wrote this failure before.
    pub fn logged(&self) -> bool {
        self.logged.load(Ordering::SeqCst)
    }

    /// One line a person (or an API answer) may see: `panic at kumosql-ui/live.rs:812`.
    pub fn summary(&self) -> String {
        format!("{} at {}", self.kind, self.place)
    }

    /// The redacted trace: where, then the kind with its code (and position), then how many
    /// underlying errors there were.
    fn trace(&self) -> Vec<String> {
        let mut lines = vec![
            format!("at {}", self.place),
            format!(
                "{}: [{}]{}",
                self.kind,
                self.code,
                self.position
                    .as_ref()
                    .map(|p| format!(" {p}"))
                    .unwrap_or_default()
            ),
        ];
        if self.causes > 0 {
            lines.push(format!(
                "caused by {} more error{}; messages are not logged",
                self.causes,
                if self.causes == 1 { "" } else { "s" }
            ));
        }
        lines
    }
}

fn code_shaped(code: &str) -> bool {
    code.len() <= 40
        && code.starts_with("KS-")
        && code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-')
}

fn function_shaped(name: &str) -> bool {
    static SHAPE: OnceLock<regex::Regex> = OnceLock::new();
    SHAPE
        .get_or_init(|| regex::Regex::new(r"^[A-Za-z_<][\w<>.:-]{0,79}$").expect("a valid pattern"))
        .is_match(name)
}

/// The last path segment of a type name, generics left out: `std::io::Error` is `Error`.
fn short_type_name(name: &str) -> &str {
    let plain = name.split('<').next().unwrap_or(name);
    let plain = plain.trim_start_matches("dyn ").trim();
    plain.rsplit("::").next().unwrap_or(plain)
}

fn safe_kind(kind: &str) -> String {
    let short = short_type_name(kind);
    if function_shaped(short) && !short.contains(':') {
        short.to_string()
    } else {
        "Error".to_string()
    }
}

/// `Line 3, Col: 14` from a parser's message, the only part of a message ever kept.
fn position(text: &str) -> Option<String> {
    static SHAPE: OnceLock<regex::Regex> = OnceLock::new();
    SHAPE
        .get_or_init(|| regex::Regex::new(r"Line \d+, Col: \d+").expect("a valid pattern"))
        .find(text)
        .map(|m| m.as_str().to_string())
}

/// Where a source line is, safe to show anywhere: `kumosql-ui/live.rs:812` for a file of one of
/// KumoSQL's own crates (the crate folder's name, its version left out, and the file name), the
/// file name alone for any other file (`de.rs:120`), with ` in function` when `function` is a
/// plain name. Never a folder: `C:\Users\...` and `/home/...` never appear.
pub fn place(file: &str, line: u32, function: Option<&str>) -> String {
    let parts: Vec<&str> = file.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
    let Some(name) = parts.last().copied().filter(|n| file_shaped(n)) else {
        return UNKNOWN_PLACE.to_string();
    };
    let own = parts
        .iter()
        .rposition(|p| *p == "src")
        .and_then(|i| i.checked_sub(1))
        .and_then(|i| crate_folder(parts[i]));
    let shown = match own {
        Some(krate) => format!("{krate}/{name}:{line}"),
        None => format!("{name}:{line}"),
    };
    match function.filter(|f| function_shaped(f)) {
        Some(function) => format!("{shown} in {function}"),
        None => shown,
    }
}

fn file_shaped(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 80
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// `kumosql-ui` for the folder `kumosql-ui` or `kumosql-ui-0.3.0` (a registry copy).
fn crate_folder(folder: &str) -> Option<String> {
    let lower = folder.to_ascii_lowercase();
    if !lower.starts_with("kumosql") || !file_shaped(folder) {
        return None;
    }
    let segments: Vec<&str> = lower
        .split('-')
        .take_while(|s| !s.starts_with(|c: char| c.is_ascii_digit()))
        .collect();
    Some(segments.join("-")).filter(|s| !s.is_empty())
}

const AUTH_FAILURES: &[&str] = &[
    "authentication failed",
    "could not read username",
    "could not read password",
    "terminal prompts disabled",
    "permission denied (publickey",
    "repository not found",
    "http basic: access denied",
    "invalid username or password",
    "host key verification failed",
];
const NETWORK_FAILURES: &[&str] = &[
    "connection timed out",
    "connection refused",
    "network is unreachable",
    "no route to host",
    "could not resolve hostname",
    "kex_exchange_identification",
    "connection reset",
    "operation timed out",
];

/// A short error code for a failure: as `kumosql.console.classify`, from the I/O error (when there
/// is one) and the text.
pub fn classify(io: Option<&std::io::Error>, text: &str) -> &'static str {
    use std::io::ErrorKind;
    let text = text.to_lowercase();
    if let Some(io) = io {
        match io.kind() {
            ErrorKind::TimedOut => return "KS-TIMEOUT",
            ErrorKind::PermissionDenied => return "KS-IO-PERM",
            _ => {}
        }
        // ENOSPC, EDQUOT; ERROR_HANDLE_DISK_FULL, ERROR_DISK_FULL
        let full: &[i32] = if cfg!(windows) {
            &[39, 112]
        } else {
            &[28, 122]
        };
        if io.raw_os_error().is_some_and(|code| full.contains(&code)) {
            return "KS-IO-DISK";
        }
    }
    if text.contains("git was not found") {
        return "KS-GIT-MISSING";
    }
    if text.contains("timed out") && text.contains("git") {
        return "KS-GIT-TIMEOUT";
    }
    if AUTH_FAILURES.iter().any(|m| text.contains(m)) {
        return "KS-GIT-AUTH";
    }
    if NETWORK_FAILURES.iter().any(|m| text.contains(m)) {
        return "KS-GIT-NET";
    }
    if text.contains("403")
        || text.contains("access denied")
        || (text.contains("permission denied") && text.contains("bigquery"))
    {
        return "KS-BQ-ACCESS";
    }
    if io.is_some() {
        return "KS-IO";
    }
    "KS-INTERNAL"
}

/// What to do about a failure with `code`.
pub fn hint(code: &str) -> &'static str {
    match code {
        "KS-GIT-AUTH" => "sign in to git on this computer (Git Credential Manager, `gh auth login` or an SSH key) and load the repository again",
        "KS-GIT-NET" => "the remote could not be reached; SSH is often blocked on work networks, so use the https URL",
        "KS-GIT-TIMEOUT" => "git took too long; a large repository or a slow network",
        "KS-GIT-MISSING" => "install git and make sure `git --version` works in this window, then start again with: kumosql ui",
        "KS-IO-PERM" => "a file could not be written; choose a Local data folder in your home folder (Settings > Local data folder)",
        "KS-IO-DISK" => "the disk is full or over its quota; free space or choose another Local data folder in Settings",
        "KS-IO" => "a file could not be read or written; choose a Local data folder you control in Settings > Local data folder",
        "KS-BQ-ACCESS" => "BigQuery refused the request; check your sign-in with `gcloud auth application-default login` and the projects chosen in Settings > BigQuery projects",
        "KS-TIMEOUT" => "a step took too long and was stopped; try again, and use Settings > Diagnostics > Copy diagnostics if it repeats",
        "KS-GRAPH-BUILD" => "this is a KumoSQL bug, not a problem with the repository; use Settings > Diagnostics > Copy diagnostics and share the result",
        "KS-ANALYSIS" => "a background analysis failed; the Cost and Change pages compute what they need themselves. If they also fail, use Settings > Diagnostics > Copy diagnostics",
        _ => "unexpected failure; use Settings > Diagnostics > Copy diagnostics and share the result",
    }
}

/// A summary with every absolute path (`C:\Users\...`, `\\server\share`, `/home/...`) replaced by
/// `<path>` and line breaks flattened, so a log line is one line and names no folder.
pub fn scrub(text: &str) -> String {
    static PATHS: OnceLock<[regex::Regex; 3]> = OnceLock::new();
    let [unc, drive, posix] = PATHS.get_or_init(|| {
        let tail = r#"[^\s"'`<>|)\]]*"#;
        [
            regex::Regex::new(&format!(r"\\\\[^\s\\]+{tail}")),
            regex::Regex::new(&format!(r"(?i)\b[a-z]:[\\/]{tail}")),
            regex::Regex::new(&format!(
                r#"(?i)(^|[\s("'=\[])/(?:home|users|root|tmp|var|private|mnt|media|opt|srv|volumes|run|data|workspace)/{tail}"#
            )),
        ]
        .map(|r| r.expect("a valid pattern"))
    });
    let flat = text.replace("\r\n", " | ").replace(['\r', '\n'], " | ");
    let flat = unc.replace_all(&flat, "<path>");
    let flat = drive.replace_all(&flat, "<path>");
    posix.replace_all(&flat, "${1}<path>").into_owned()
}

// ------------------------------------------------------------------------ catching panics

thread_local! {
    static CATCHING: Cell<u32> = const { Cell::new(0) };
    static LAST_PANIC: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Once per process: a panic hook that, inside [`catch`], records where the panic happened (for
/// [`Failure::of_panic`]) and prints nothing, since its message can hold SQL or a folder; every
/// other panic goes to the hook that was there before (the test harness, a host program's own).
fn install_panic_hook() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let caught = CATCHING.try_with(|depth| depth.get() > 0).unwrap_or(false);
            if !caught {
                previous(info);
                return;
            }
            let at = info
                .location()
                .map(|l| place(l.file(), l.line(), None))
                .unwrap_or_else(|| UNKNOWN_PLACE.to_string());
            let _ = LAST_PANIC.try_with(|slot| *slot.borrow_mut() = Some(at));
        }));
    });
}

struct Catching;

impl Catching {
    fn enter() -> Catching {
        CATCHING.with(|depth| depth.set(depth.get() + 1));
        let _ = LAST_PANIC.try_with(|slot| slot.borrow_mut().take());
        Catching
    }
}

impl Drop for Catching {
    fn drop(&mut self) {
        let _ = CATCHING.try_with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

/// Run `work`; a panic becomes a [`Failure`] that knows where it happened, and is never printed.
pub fn catch<T>(work: impl FnOnce() -> T) -> Result<T, Failure> {
    install_panic_hook();
    let guard = Catching::enter();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
    let result = outcome.map_err(|payload| Failure::of_panic(&*payload));
    drop(guard);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_lines_keep_query_keys_but_not_values() {
        let dir = tempfile::tempdir().unwrap();
        let console = Console::new(Some(dir.path().join("ui.log")), false);
        console.request("GET", "/api/impact", "node=secret.table&column=ssn", 200);
        let text = std::fs::read_to_string(dir.path().join("ui.log")).unwrap();
        assert!(text.contains("GET /api/impact?node,column 200"));
        assert!(!text.contains("secret") && !text.contains("ssn"));
        assert_eq!(console.recent(1).len(), 1);
    }

    #[test]
    fn errors_are_marked_in_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let console = Console::new(Some(dir.path().join("ui.log")), false);
        console.error("something failed");
        let text = std::fs::read_to_string(dir.path().join("ui.log")).unwrap();
        assert!(text.contains(" ERROR error: something failed"));
    }

    /// An error whose message holds what must never be logged: SQL, a table and a folder.
    #[derive(Debug)]
    struct MemoError;

    impl std::fmt::Display for MemoError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("could not decode SELECT salary FROM `acme-prod.payroll.staff` in C:\\Users\\pat\\memo.json")
        }
    }

    impl std::error::Error for MemoError {}

    fn decode_delta() -> Result<(), MemoError> {
        Err(MemoError)
    }

    fn lines(dir: &Path) -> Vec<String> {
        std::fs::read_to_string(dir.join("ui.log"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn place_names_kumosqls_own_file_and_line_and_never_a_folder_or_message() {
        let error = decode_delta().unwrap_err();
        let failure = Failure::of_error(&error);
        let shape = regex::Regex::new(r"^kumosql-ui/console\.rs:\d+$").unwrap();
        assert!(shape.is_match(failure.place()), "{}", failure.place());
        assert_eq!(failure.kind(), "MemoError");
        assert_eq!(failure.code(), "KS-INTERNAL");
        let named = Failure::of_error(&error).in_function("decode_delta");
        assert!(
            named.place().ends_with(" in decode_delta"),
            "{}",
            named.place()
        );
        // a file of KumoSQL's, wherever it was built: the crate and the file, never the folder
        for file in [
            r"C:\Users\pat\src\KumoSQL-Rust\crates\kumosql-ui\src\live.rs",
            "/home/pat/.cargo/registry/src/index.crates.io-6f17d22bba15001f/kumosql-pipeline-0.3.0/src/job_sql.rs",
            "crates/kumosql-ui/src/nested/deeper.rs",
        ] {
            let shown = place(file, 12, Some("load_into"));
            assert!(
                shown == "kumosql-ui/live.rs:12 in load_into"
                    || shown == "kumosql-pipeline/job_sql.rs:12 in load_into"
                    || shown == "kumosql-ui/deeper.rs:12 in load_into",
                "{shown}"
            );
        }
        // anything else: the file name alone
        let outside = place(
            "/home/pat/.cargo/registry/src/x/serde_json-1.0.140/src/de.rs",
            2160,
            Some("from_trait"),
        );
        assert_eq!(outside, "de.rs:2160 in from_trait");
        assert!(!outside.contains('/') && !outside.contains('\\'));
        // a function that is not a plain name is left out; no file at all is an unknown place
        assert_eq!(place("src/a.rs", 1, Some("x y; DROP")), "a.rs:1");
        assert_eq!(place("", 1, None), UNKNOWN_PLACE);
        assert_eq!(Failure::unplaced("KeyError").place(), UNKNOWN_PLACE);
    }

    #[test]
    fn log_failure_writes_the_error_and_trace_to_ui_log_once_and_nothing_to_the_console() {
        let dir = tempfile::tempdir().unwrap();
        let console = Console::new(Some(dir.path().join("ui.log")), true);
        let caught = Failure::of_error(&decode_delta().unwrap_err());
        let place = caught.place().to_string();
        assert_eq!(console.log_failure("mcp: thing failed", &caught), place);
        assert!(caught.logged());
        console.log_failure("mcp: thing failed again", &caught);
        assert!(
            console.shown(10).is_empty(),
            "never the console: {:?}",
            console.shown(10)
        );
        let lines = lines(dir.path());
        assert!(
            lines[0].contains(&format!(
                "ERROR [KS-INTERNAL] mcp: thing failed (MemoError at {place})"
            )),
            "{lines:?}"
        );
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.ends_with(&format!("at {place}")))
                .count(),
            1,
            "the trace is written once: {lines:?}"
        );
        assert!(lines
            .iter()
            .any(|l| l.ends_with("MemoError: [KS-INTERNAL]")));
        assert!(lines.last().unwrap().contains("its traceback is above"));
        let text = lines.join("\n");
        for secret in ["acme-prod", "salary", "payroll", "pat", "memo.json"] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
        // the lines Settings > Diagnostics copies are the same safe lines
        assert!(!console.recent(50).join("\n").contains("salary"));
    }

    #[test]
    fn report_failure_adds_one_clean_console_line() {
        let dir = tempfile::tempdir().unwrap();
        let console = Console::new(Some(dir.path().join("ui.log")), true);
        let failure = Failure::of_error(&decode_delta().unwrap_err()).with_code("KS-REQUEST");
        let place = console.report_failure(
            "request for C:\\Users\\pat\\project failed\non two lines",
            &failure,
        );
        let shown = console.shown(10);
        assert_eq!(shown.len(), 1, "{shown:?}");
        assert!(
            shown[0].starts_with(
                "error [KS-REQUEST]: request for <path> failed | on two lines (MemoError at "
            ),
            "{}",
            shown[0]
        );
        assert!(shown[0].contains(&place) && shown[0].contains("ui.log"));
        assert!(!shown[0].contains("Users") && !shown[0].contains("salary"));
        // a code that is not one is ignored
        assert_eq!(
            Failure::unplaced("X").with_code("rm -rf").code(),
            "KS-INTERNAL"
        );
    }

    #[test]
    fn a_caught_panic_knows_where_it_happened_and_prints_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let console = Console::new(Some(dir.path().join("ui.log")), false);
        fn count(sql: &str) -> Result<u32, String> {
            sql.parse::<u32>().map_err(|_| sql.to_string())
        }
        let failure = catch(|| -> u32 {
            count("SELECT salary FROM `acme-prod.payroll.staff`").expect("Line 3, Col: 14 a parse")
        })
        .unwrap_err();
        assert_eq!(failure.kind(), "panic");
        let shape = regex::Regex::new(r"^kumosql-ui/console\.rs:\d+$").unwrap();
        assert!(shape.is_match(failure.place()), "{}", failure.place());
        console.log_failure(
            "background analysis failed",
            &failure.with_code("KS-ANALYSIS"),
        );
        let text = lines(dir.path()).join("\n");
        assert!(
            text.contains(
                "ERROR [KS-ANALYSIS] background analysis failed (panic at kumosql-ui/console.rs:"
            ),
            "{text}"
        );
        assert!(
            text.contains("panic: [KS-ANALYSIS] Line 3, Col: 14"),
            "{text}"
        );
        assert!(
            !text.contains("salary") && !text.contains("acme-prod"),
            "{text}"
        );
        // work that does not panic is returned as it is, nested or not
        assert_eq!(catch(|| catch(|| 7).unwrap()).unwrap(), 7);
        assert!(catch(|| panic!("plain")).is_err());
    }

    #[test]
    fn codes_follow_the_error() {
        let denied = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "x");
        assert_eq!(Failure::of_error(&denied).code(), "KS-IO-PERM");
        let gone = std::io::Error::new(std::io::ErrorKind::NotFound, "x");
        assert_eq!(Failure::of_error(&gone).code(), "KS-IO");
        assert_eq!(Failure::of_error(&gone).kind(), "Error");
        assert_eq!(
            classify(None, "git fetch failed: Authentication failed for repo"),
            "KS-GIT-AUTH"
        );
        assert_eq!(
            classify(None, "git clone timed out after 300s"),
            "KS-GIT-TIMEOUT"
        );
        assert_eq!(
            classify(None, "BigQuery said 403 Forbidden"),
            "KS-BQ-ACCESS"
        );
        assert_eq!(classify(None, "index out of bounds"), "KS-INTERNAL");
        assert_eq!(Failure::of_message("ParseError", "x").kind(), "ParseError");
        assert_eq!(Failure::unplaced("not a type name!").kind(), "Error");
    }

    #[test]
    fn scrub_replaces_folders_and_flattens_lines() {
        assert_eq!(
            scrub("could not read C:\\Users\\pat\\state.json (in /home/pat/x)\nthen \\\\srv\\share\\f"),
            "could not read <path> (in <path>) | then <path>"
        );
        assert_eq!(
            scrub("saved to /Users/pat/Library/kumosql and D:/work/x.sql"),
            "saved to <path> and <path>"
        );
        assert_eq!(scrub("GET /api/graph 500"), "GET /api/graph 500");
    }
}

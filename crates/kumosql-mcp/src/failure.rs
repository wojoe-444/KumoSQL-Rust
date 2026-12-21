//! Unexpected failures: answered, located, logged, and never allowed to stop the server.
//!
//! A tool that panics answers `{"error": "<tool> failed: panic", "where":
//! "kumosql-mcp/src/tools/trace.rs:120", "next": [...]}` and the server keeps running. `where` is
//! the file and line the panic was raised at, starting at the crate folder: never another folder,
//! never the panic's message (which can hold a table name or SQL). The same place goes to `ui.log`
//! in the KumoSQL data folder (an `ERROR [KS-INTERNAL]` line and a `TRACE` line) and one line to
//! stderr; stdout carries the protocol and nothing else. The background load and warm-up are
//! reported the same way ([`report`]).
//!
//! [`guarded`] runs a closure and turns a panic into its place. The process-wide panic hook it
//! installs records the place only inside a guarded call and leaves every other panic to the hook
//! that was there before, so tests and embedding programs keep their own panic output. With
//! `KUMOSQL_DEBUG_PANIC=1` that hook sees guarded panics as well, so Rust's default hook prints
//! their message (which can hold SQL) to stderr: for debugging on the caller's own machine.

use std::cell::{Cell, RefCell};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Once;

use crate::json::J;

/// The first next step of a failure answer.
pub const RETRY: &str = "Try a narrower question; the server is still running.";
/// The second: where the report is (`ui.log` is in KumoSQL's data folder, never in the project).
pub const SEE_UI_LOG: &str = "The redacted failure report (file names and line numbers, no names or SQL) is in ui.log in the KumoSQL data folder \
(KUMOSQL_HOME when set); include it, with 'where', when you report this.";
/// Where a panic with no location was raised.
pub const UNKNOWN_PLACE: &str = "an unknown place";
/// `ui.log` is renamed to `ui.log.1` once it grows past this (as the local UI does).
pub const MAX_LOG_BYTES: u64 = 1024 * 1024;

thread_local! {
    static GUARDED: Cell<usize> = const { Cell::new(0) };
    static PLACE: RefCell<Option<String>> = const { RefCell::new(None) };
}

static HOOK: Once = Once::new();

fn install() {
    HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        // `KUMOSQL_DEBUG_PANIC=1` hands guarded panics to the hook that was there before too
        let debug = kumosql_core::panic_report::debug_requested();
        std::panic::set_hook(Box::new(move |info| {
            if debug {
                previous(info);
            }
            if GUARDED.with(Cell::get) > 0 {
                let place = info
                    .location()
                    .map(|l| place_of(l.file(), l.line()))
                    .unwrap_or_else(|| UNKNOWN_PLACE.to_string());
                PLACE.with(|p| *p.borrow_mut() = Some(place));
            } else if !debug {
                previous(info);
            }
        }));
    });
}

/// `f()`, or the place a panic inside it was raised at. Nothing about the panic is printed.
pub fn guarded<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    install();
    GUARDED.with(|g| g.set(g.get() + 1));
    PLACE.with(|p| p.borrow_mut().take());
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    GUARDED.with(|g| g.set(g.get().saturating_sub(1)));
    outcome.map_err(|_| {
        PLACE
            .with(|p| p.borrow_mut().take())
            .unwrap_or_else(|| UNKNOWN_PLACE.to_string())
    })
}

/// A source location safe to show anywhere: the path from the `kumosql-*` crate folder on
/// (`kumosql-mcp/src/tools/trace.rs:120`), else the file name alone, with its line.
pub fn place_of(file: &str, line: u32) -> String {
    let posix = file.replace('\\', "/");
    let parts: Vec<&str> = posix.split('/').filter(|p| !p.is_empty()).collect();
    let start = parts
        .iter()
        .rposition(|p| p.starts_with("kumosql") && !p.ends_with(".rs"));
    let shown = match start {
        Some(i) => parts[i..].join("/"),
        None => parts.last().copied().unwrap_or("?").to_string(),
    };
    let shown: String = shown
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '.'))
        .take(120)
        .collect();
    format!("{shown}:{line}")
}

/// `ui.log` in `data_dir` (the KumoSQL data folder when `None`), unless that lies inside `root`:
/// the server never writes into the project.
pub fn log_file(data_dir: Option<&Path>, root: Option<&Path>) -> Option<PathBuf> {
    let dir = data_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(kumosql_core::paths::data_dir);
    let file = dir.join("ui.log");
    match root {
        Some(root) if crate::cache::is_inside(&file, root) => None,
        _ => Some(file),
    }
}

fn append(path: &Path, lines: &[String]) {
    if let Some(parent) = path.parent() {
        let _ = kumosql_core::fs_paths::create_dir_all(parent);
    }
    if kumosql_core::fs_paths::metadata(path).is_ok_and(|m| m.len() > MAX_LOG_BYTES) {
        let _ = kumosql_core::fs_paths::rename(path, path.with_extension("log.1"));
    }
    // the log is a convenience: a failed write never fails an answer
    if let Ok(mut file) =
        kumosql_core::fs_paths::open_with(OpenOptions::new().create(true).append(true), path)
    {
        for line in lines {
            let _ = writeln!(file, "{line}");
        }
    }
}

/// Log an unexpected failure: an `ERROR` and a `TRACE` line to `log` (when given) and one line
/// to stderr, `what`, the place, then `then`. Neither holds the panic's message, a folder, a
/// table name or SQL. Never panics.
pub fn report(log: Option<&Path>, what: &str, place: &str, then: &str) {
    let stamp = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ");
    if let Some(path) = log {
        append(
            path,
            &[
                format!("{stamp} ERROR [KS-INTERNAL] mcp: {what} (panic at {place})"),
                format!("{stamp} TRACE   at {place}"),
            ],
        );
    }
    let tail = if then.is_empty() {
        String::new()
    } else {
        format!("; {then}")
    };
    crate::log(&format!(
        "{what} (panic at {place}); the redacted failure report is in ui.log{tail}"
    ));
}

/// The bounded answer to a tool that panicked, after [`report`] logged it.
pub fn answer(tool: &str, place: &str, log: Option<&Path>) -> J {
    let what = format!("{tool} failed");
    report(log, &what, place, "");
    crate::obj! {
        "error" => crate::answer::clip(&format!("{what}: panic"), 200),
        "where" => crate::answer::clip(place, 160),
        "next" => vec![RETRY, SEE_UI_LOG],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_keeps_the_crate_folder_and_no_other() {
        assert_eq!(
            place_of(r"crates\kumosql-mcp\src\tools\trace.rs", 12),
            "kumosql-mcp/src/tools/trace.rs:12"
        );
        assert_eq!(
            place_of(
                "/home/me/secret/KumoSQL-Rust/crates/kumosql-pipeline/src/lineage.rs",
                3
            ),
            "kumosql-pipeline/src/lineage.rs:3"
        );
        assert_eq!(
            place_of("/rustc/abc/library/core/src/option.rs", 9),
            "option.rs:9"
        );
    }

    #[test]
    fn a_guarded_panic_gives_its_place_and_not_its_message() {
        let place =
            guarded(|| -> u8 { panic!("SELECT salary FROM `acme.payroll.staff`") }).unwrap_err();
        assert!(place.starts_with("kumosql-mcp/src/failure.rs:"), "{place}");
        assert!(!place.contains("salary"));
        assert_eq!(guarded(|| 7), Ok(7));
    }

    #[test]
    fn a_report_goes_to_ui_log_without_the_message() {
        let dir = tempfile::tempdir().unwrap();
        let log = log_file(Some(dir.path()), None).unwrap();
        let body = answer("trace_column", "kumosql-mcp/src/x.rs:1", Some(&log));
        assert_eq!(
            body.get("where").and_then(J::as_str),
            Some("kumosql-mcp/src/x.rs:1")
        );
        let text = kumosql_core::fs_paths::read_to_string(&log).unwrap();
        assert!(text.contains(
            "ERROR [KS-INTERNAL] mcp: trace_column failed (panic at kumosql-mcp/src/x.rs:1)"
        ));
        assert!(text.contains("TRACE   at kumosql-mcp/src/x.rs:1"));
        // never inside the project
        assert!(log_file(Some(&dir.path().join("home")), Some(dir.path())).is_none());
    }
}

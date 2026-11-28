//! What the server tells the person running it: start-up lines, background tasks and errors on the
//! console, and everything (request lines included) in `ui.log` in the data folder, rotated at 1 MB.
//!
//! Request lines keep only the *keys* of a query string, never its values (which can name a
//! project or a table), and nothing here writes a session token.

use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// `ui.log` is renamed to `ui.log.1` once it grows past this.
pub const MAX_LOG_BYTES: u64 = 1024 * 1024;
const RECENT_LINES: usize = 300;

/// The console and the log file.
#[derive(Debug)]
pub struct Console {
    log: Option<PathBuf>,
    echo: bool,
    verbose: AtomicBool,
    recent: Mutex<VecDeque<String>>,
}

impl Console {
    /// Log to `log` (when given); print to standard error only when `echo`.
    pub fn new(log: Option<PathBuf>, echo: bool) -> Self {
        Console {
            log,
            echo,
            verbose: AtomicBool::new(false),
            recent: Mutex::new(VecDeque::new()),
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

    fn write(&self, level: &str, message: &str, show: bool) {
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
        if show && self.echo {
            eprintln!("{message}");
        }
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

    /// The most recent lines (newest last).
    pub fn recent(&self, limit: usize) -> Vec<String> {
        let recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        let skip = recent.len().saturating_sub(limit);
        recent.iter().skip(skip).cloned().collect()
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
}

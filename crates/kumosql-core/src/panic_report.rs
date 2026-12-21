//! What KumoSQL reports about a panic.
//!
//! A panic message could quote the SQL or data being read, so by default the `kumosql` binary
//! prints none: the hook [`install`] sets only records where in the source the panic happened
//! (`file:line:col`, see [`location_line`]), and the binary prints that one line next to the
//! `internal` error document. The panic message itself never reaches stdout or stderr. The Python
//! bindings and the MCP server likewise print no panic message by default.
//!
//! Setting [`DEBUG_PANIC_VAR`] to `1` keeps Rust's default panic hook instead (see
//! [`debug_requested`]): the full message, and a backtrace when `RUST_BACKTRACE` is set. That
//! output can include SQL or data from the input, so it is for debugging on the caller's own
//! machine.

use std::ffi::OsStr;
use std::sync::Mutex;

/// The environment variable that keeps Rust's default panic hook (`KUMOSQL_DEBUG_PANIC=1`).
pub const DEBUG_PANIC_VAR: &str = "KUMOSQL_DEBUG_PANIC";

/// How a panic is reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanicReport {
    /// No message: at most the sanitized source location, with the `internal` error. The default.
    Location,
    /// Rust's default panic hook: message and, with `RUST_BACKTRACE`, a backtrace.
    Full,
}

/// The report a [`DEBUG_PANIC_VAR`] value asks for: `1`, `true` or `yes` (any case, surrounding
/// whitespace ignored) keeps the default hook; anything else, or no value, reports the location
/// only.
pub fn panic_report(value: Option<&OsStr>) -> PanicReport {
    let on = value
        .and_then(OsStr::to_str)
        .map(|v| v.trim().to_ascii_lowercase())
        .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes"));
    if on {
        PanicReport::Full
    } else {
        PanicReport::Location
    }
}

/// Whether [`DEBUG_PANIC_VAR`] asks for Rust's default panic hook in this process.
pub fn debug_requested() -> bool {
    panic_report(std::env::var_os(DEBUG_PANIC_VAR).as_deref()) == PanicReport::Full
}

/// The last panic location recorded by the hook [`install`] sets.
static LAST_LOCATION: Mutex<Option<String>> = Mutex::new(None);

/// Install the panic hook [`DEBUG_PANIC_VAR`] selects. With [`PanicReport::Full`] the default hook
/// stays; otherwise the hook records [`location_line`] for [`take_location`] and prints nothing.
pub fn install() {
    if debug_requested() {
        return;
    }
    std::panic::set_hook(Box::new(|info| {
        if let Some(location) = info.location() {
            let line = location_line(location.file(), location.line(), location.column());
            if let Ok(mut last) = LAST_LOCATION.lock() {
                *last = Some(line);
            }
        }
    }));
}

/// The location the hook recorded for the last panic, if any; clears it.
pub fn take_location() -> Option<String> {
    LAST_LOCATION.lock().ok().and_then(|mut last| last.take())
}

/// The one stderr line for a panic at `file:line:col`: `kumosql: panic at <file>:<line>:<col>`.
/// The file is a source path of KumoSQL or one of its dependencies, never an input file. A
/// relative path is kept; an absolute one (a dependency in the local Cargo registry, or the
/// standard library) is cut to its crate folder, so no home folder or user name is printed.
pub fn location_line(file: &str, line: u32, column: u32) -> String {
    format!("kumosql: panic at {}:{line}:{column}", source_path(file))
}

fn source_path(file: &str) -> String {
    let file = file.replace('\\', "/");
    let absolute = file.starts_with('/')
        || file
            .as_bytes()
            .get(1..3)
            .is_some_and(|b| b[0] == b':' && b[1] == b'/');
    if !absolute {
        return file;
    }
    let parts: Vec<&str> = file.split('/').filter(|p| !p.is_empty()).collect();
    // keep `<crate>/src/...`: the folder before the last `src`
    match parts.iter().rposition(|p| *p == "src") {
        Some(src) if src > 0 => parts[src - 1..].join("/"),
        _ => parts.last().map_or_else(String::new, |p| (*p).to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn the_variable_selects_the_full_report_only_when_set_on() {
        for on in ["1", "true", "TRUE", "yes", " 1 "] {
            let value = OsString::from(on);
            assert_eq!(panic_report(Some(&value)), PanicReport::Full, "{on:?}");
        }
        assert_eq!(panic_report(None), PanicReport::Location);
        for off in ["", "0", "false", "no", "2", "debug"] {
            let value = OsString::from(off);
            assert_eq!(panic_report(Some(&value)), PanicReport::Location, "{off:?}");
        }
    }

    #[test]
    fn a_workspace_location_is_printed_as_is() {
        assert_eq!(
            location_line("crates/kumosql-analysis/src/model_reuse.rs", 1950, 33),
            "kumosql: panic at crates/kumosql-analysis/src/model_reuse.rs:1950:33"
        );
        assert_eq!(
            location_line(r"crates\kumosql-analysis\src\model_reuse.rs", 7, 1),
            "kumosql: panic at crates/kumosql-analysis/src/model_reuse.rs:7:1"
        );
    }

    #[test]
    fn an_absolute_location_keeps_only_its_crate_folder() {
        assert_eq!(
            location_line(
                r"C:\Users\someone\.cargo\registry\src\index.crates.io-0000\chrono-0.4.45\src\naive\date.rs",
                10,
                5
            ),
            "kumosql: panic at chrono-0.4.45/src/naive/date.rs:10:5"
        );
        assert_eq!(
            location_line(
                "/home/someone/.cargo/registry/src/index.crates.io-0000/serde-1.0.0/src/de.rs",
                1,
                2
            ),
            "kumosql: panic at serde-1.0.0/src/de.rs:1:2"
        );
        assert_eq!(
            location_line("/rustc/0123abcd/library/core/src/slice/index.rs", 3, 4),
            "kumosql: panic at core/src/slice/index.rs:3:4"
        );
        assert_eq!(
            location_line("/home/someone/build/generated.rs", 3, 4),
            "kumosql: panic at generated.rs:3:4"
        );
    }

    #[test]
    fn a_real_location_names_this_file() {
        let here = std::panic::Location::caller();
        let line = location_line(here.file(), here.line(), here.column());
        assert!(
            line.starts_with("kumosql: panic at ") && line.contains("panic_report.rs:"),
            "{line}"
        );
        assert!(!line.contains('\\'), "{line}");
    }

    #[test]
    fn a_recorded_location_is_taken_once() {
        *LAST_LOCATION.lock().unwrap() = Some("kumosql: panic at a.rs:1:1".into());
        assert_eq!(
            take_location().as_deref(),
            Some("kumosql: panic at a.rs:1:1")
        );
        assert_eq!(take_location(), None);
    }
}

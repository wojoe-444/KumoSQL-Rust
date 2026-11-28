//! KumoSQL's persistent local state (`state.json`) and the rules that keep it safe.
//!
//! Every process may read the state; only KumoSQL's own programs (the `kumosql` command, the UI,
//! the agent server) change it in the user's real per-user data folder ([`writes_allowed`]). A
//! program that links the libraries can read the settings but must opt in ([`allow_writes`], or
//! `KUMOSQL_ALLOW_STATE_WRITES=1`) to change them, or point `KUMOSQL_HOME` at a folder of its own.
//! A write changes one section and keeps every other one ([`set_section_at`]), and refuses to run
//! when the file is there but cannot be read, rather than keep only the section it writes.

use crate::error::{KumoError, Result};
use crate::paths::data_dir;
use serde_json::{Map, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The state file's name inside the data folder.
pub const STATE_FILENAME: &str = "state.json";

/// Set to `1` to let a program change the saved settings in the user's real data folder.
pub const ALLOW_WRITES_ENV: &str = "KUMOSQL_ALLOW_STATE_WRITES";

/// How long a write waits for a state file another program holds open before it refuses.
const READ_RETRY: Duration = Duration::from_secs(2);

/// The executables that are KumoSQL commands (their file stem, without `.exe`).
const COMMAND_NAMES: &[&str] = &["kumosql", "kumosql-mcp", "kumosql-ui"];

static WRITES_ALLOWED: AtomicBool = AtomicBool::new(false);
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Path to KumoSQL's shared persistent local state file (`state.json`).
pub fn state_file_path() -> PathBuf {
    data_dir().join(STATE_FILENAME)
}

/// Let this process change the saved settings in the user's real data folder (see
/// [`writes_allowed`]). The UI and the commands call it when they start; a program calls it to
/// save a scope, a tag rule or a setting on purpose.
pub fn allow_writes(allowed: bool) {
    WRITES_ALLOWED.store(allowed, Ordering::SeqCst);
}

/// Whether this process may change the saved state in the user's real per-user data folder.
///
/// Always when `KUMOSQL_HOME` names the data folder (tests, a scratch copy for an experiment).
/// Otherwise only for a KumoSQL program (`kumosql`, `kumosql-mcp`, `kumosql-ui`), a process that
/// called [`allow_writes`], or one started with `KUMOSQL_ALLOW_STATE_WRITES=1`.
pub fn writes_allowed() -> bool {
    if std::env::var("KUMOSQL_HOME").is_ok_and(|home| !home.trim().is_empty()) {
        return true;
    }
    if WRITES_ALLOWED.load(Ordering::SeqCst) {
        return true;
    }
    if env_truthy(std::env::var(ALLOW_WRITES_ENV).ok().as_deref()) {
        return true;
    }
    launched_as_command()
}

fn env_truthy(value: Option<&str>) -> bool {
    value.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Whether the running executable is a KumoSQL command (its exact file stem, so test binaries such
/// as `kumosql_core-<hash>` are not).
fn launched_as_command() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.file_stem().map(|s| s.to_string_lossy().to_lowercase()))
        .is_some_and(|stem| is_command_name(&stem))
}

/// Whether an executable stem (lower case, no `.exe`) names a KumoSQL command.
pub fn is_command_name(stem: &str) -> bool {
    COMMAND_NAMES.contains(&stem)
}

/// The user's real per-user data folder, which the write guard protects: `None` when
/// `KUMOSQL_HOME` is set (then every folder is the caller's own).
fn protected_dir() -> Option<PathBuf> {
    if std::env::var("KUMOSQL_HOME").is_ok_and(|home| !home.trim().is_empty()) {
        return None;
    }
    Some(
        dirs::data_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("kumosql"),
    )
}

fn same_or_inside(path: &Path, dir: &Path) -> bool {
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let parent = path.parent().map(canon).unwrap_or_default();
    parent.starts_with(canon(dir))
}

/// Refuse (with [`KumoError::State`]) a write of `path` that lands in the user's real data
/// folder from a process that may not change it; `what` names what was about to change.
pub fn require_writes_at(path: &Path, what: &str) -> Result<()> {
    match protected_dir() {
        None => Ok(()),
        Some(protected) => check_write(path, &protected, writes_allowed(), what),
    }
}

/// The write guard with its inputs spelled out: refuse a write of `path` inside `protected`
/// unless `allowed`.
fn check_write(path: &Path, protected: &Path, allowed: bool, what: &str) -> Result<()> {
    if allowed || !same_or_inside(path, protected) {
        return Ok(());
    }
    Err(KumoError::State(format!(
        "not changing {what} in {}: this process is not a KumoSQL command or the UI. For an experiment, set KUMOSQL_HOME to a folder of its own; to change your real settings from a program, call kumosql_core::state::allow_writes(true) first or set {ALLOW_WRITES_ENV}=1",
        protected.display()
    )))
}

/// Load the persistent JSON state object from disk, returning an empty object if absent or unreadable.
pub fn load_state_at(path: &Path) -> Map<String, Value> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default(),
        Err(_) => Map::new(),
    }
}

/// Load the default `state.json`.
pub fn load_state() -> Map<String, Value> {
    load_state_at(&state_file_path())
}

/// The saved state a write starts from, read so that the write never drops a section it could not
/// read.
///
/// A missing file is empty state. A file that is there but cannot be read now (another program
/// holds it) is tried again for a moment, then the write fails with that error: writing anyway
/// would keep only the section being set. A file that is not a JSON object is copied beside it
/// (`state.json.unreadable-<time>`) before it is replaced, so what it held can be recovered.
pub fn load_for_update(path: &Path) -> Result<Map<String, Value>> {
    let deadline = Instant::now() + READ_RETRY;
    let raw = loop {
        match fs::read(path) {
            Ok(raw) => break raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
            Err(error) => {
                if Instant::now() >= deadline {
                    return Err(KumoError::Io(error));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    let parsed = std::str::from_utf8(&raw)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(text).ok());
    if let Some(Value::Object(map)) = parsed {
        return Ok(map);
    }
    if !raw.iter().all(u8::is_ascii_whitespace) {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| STATE_FILENAME.to_string());
        let aside = path.with_file_name(format!("{name}.unreadable-{}", stamp()));
        fs::write(aside, &raw)?;
    }
    Ok(Map::new())
}

fn stamp() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format!("{}-{:09}", now.as_secs(), now.subsec_nanos())
}

/// Atomically save the persistent JSON state object to disk (through a uniquely named temporary
/// file beside it). Refused in the user's real data folder unless [`writes_allowed`].
pub fn save_state_at(path: &Path, state: &Map<String, Value>) -> Result<()> {
    require_writes_at(path, "the saved settings")?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let unique = format!(
        ".state-{}-{}-{}.tmp",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::SeqCst),
        stamp()
    );
    let tmp = path.with_file_name(unique);
    let json = serde_json::to_string_pretty(&Value::Object(state.clone()))?;
    if let Err(error) = fs::write(&tmp, format!("{json}\n")) {
        let _ = fs::remove_file(&tmp);
        return Err(error.into());
    }
    if let Err(error) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(error.into());
    }
    Ok(())
}

/// Save to the default `state.json`.
pub fn save_state(state: &Map<String, Value>) -> Result<()> {
    save_state_at(&state_file_path(), state)
}

/// Replace one top-level section of the state at `path`, leaving the others untouched.
///
/// Refused in the user's real data folder for a process that may not change it
/// ([`writes_allowed`]), and when the file is there but cannot be read, so no other section is
/// ever lost.
pub fn set_section_at(path: &Path, name: &str, value: Value) -> Result<()> {
    require_writes_at(path, "the saved settings")?;
    let mut state = load_for_update(path)?;
    state.insert(name.to_string(), value);
    save_state_at(path, &state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn set_section_keeps_other_sections() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STATE_FILENAME);
        set_section_at(&path, "bigquery", json!({"location": "EU"})).unwrap();
        set_section_at(&path, "scopes", json!([1, 2])).unwrap();
        let state = load_state_at(&path);
        assert_eq!(state["bigquery"], json!({"location": "EU"}));
        assert_eq!(state["scopes"], json!([1, 2]));
        // no temporary files are left behind
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn unreadable_state_is_copied_aside_before_it_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STATE_FILENAME);
        fs::write(&path, "{not json").unwrap();
        set_section_at(&path, "bigquery", json!({"location": "US"})).unwrap();
        let aside: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("state.json.unreadable-"))
            .collect();
        assert_eq!(aside.len(), 1, "{aside:?}");
        assert_eq!(
            fs::read_to_string(dir.path().join(&aside[0])).unwrap(),
            "{not json"
        );
        assert_eq!(load_state_at(&path)["bigquery"], json!({"location": "US"}));
    }

    #[test]
    fn a_json_array_is_not_state_and_is_kept_aside() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STATE_FILENAME);
        fs::write(&path, "[1, 2]").unwrap();
        assert!(load_for_update(&path).unwrap().is_empty());
        assert!(fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e
                .file_name()
                .to_string_lossy()
                .starts_with("state.json.unreadable-")));
    }

    #[test]
    fn empty_or_missing_files_are_empty_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STATE_FILENAME);
        assert!(load_for_update(&path).unwrap().is_empty());
        fs::write(&path, "  \n").unwrap();
        assert!(load_for_update(&path).unwrap().is_empty());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_folder_that_is_not_the_data_dir_is_always_writable() {
        let dir = tempfile::tempdir().unwrap();
        assert!(require_writes_at(&dir.path().join(STATE_FILENAME), "x").is_ok());
    }

    #[test]
    fn the_real_data_dir_needs_permission() {
        let dir = tempfile::tempdir().unwrap();
        let inside = dir.path().join(STATE_FILENAME);
        let error = check_write(&inside, dir.path(), false, "the saved settings").unwrap_err();
        assert!(error.to_string().contains(ALLOW_WRITES_ENV), "{error}");
        assert!(check_write(&inside, dir.path(), true, "x").is_ok());
        let elsewhere = tempfile::tempdir().unwrap();
        assert!(check_write(
            &elsewhere.path().join(STATE_FILENAME),
            dir.path(),
            false,
            "x"
        )
        .is_ok());
    }

    #[test]
    fn command_names_are_exact() {
        assert!(is_command_name("kumosql"));
        assert!(is_command_name("kumosql-mcp"));
        assert!(!is_command_name("kumosql_core-0123abcd"));
        assert!(!is_command_name("python"));
        assert!(env_truthy(Some(" Yes ")));
        assert!(!env_truthy(Some("0")));
        assert!(!env_truthy(None));
    }
}

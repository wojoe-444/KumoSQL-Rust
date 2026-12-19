//! The saved index: what a start analysed, kept so the next start is warm.
//!
//! One JSON file per project path holds a header (format, KumoSQL version), the size,
//! modification time and content hash of every watched file, a fingerprint of all of them and of
//! the server's options, and the loaded project with its table profiles, roles and expression
//! index. Nothing is executed: the file holds names, strings and lists only, and a file that is
//! missing, unreadable, from another version or for other inputs is ignored and written again.
//!
//! The folder is `--cache-dir`, else `kumosql/mcp-cache` in the per-user cache folder, keyed by a
//! hash of the project's path. **It is never inside the project**: a folder that would be is
//! replaced by one in the system temporary folder, because the server never writes a project
//! file. The folder gets a `.gitignore` of `*`. A write goes to a private temporary file renamed
//! over the saved one, so a reader sees the old file or the new one and never half of either.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// The saved index's format: 2 since the job SQL, view types and hop logic joined the pipeline
/// (KumoSQL #958, #963, #970), so a file saved before is not read as one of this version.
pub const FORMAT: u32 = 2;
/// File extensions watched for edits.
pub const WATCHED: &[&str] = &["sqlx", "sql", "js", "json", "yaml", "yml"];
const SKIPPED_DIRS: &[&str] = &[".git", "node_modules", "target", ".dataform", "__pycache__"];
const MAX_FILES: usize = 20_000;

/// A path made absolute and normalized (`..` and `.` removed), resolved through the file system
/// when it exists.
pub fn normalized(path: &Path) -> PathBuf {
    if let Ok(real) = path.canonicalize() {
        return real;
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    // resolve the deepest existing ancestor, then add the rest lexically
    let mut out = PathBuf::new();
    for part in absolute.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    let mut existing = out.clone();
    let mut rest = Vec::new();
    while !existing.exists() {
        match existing.file_name() {
            Some(name) => rest.push(name.to_os_string()),
            None => break,
        }
        if !existing.pop() {
            break;
        }
    }
    let mut base = existing.canonicalize().unwrap_or(existing);
    for name in rest.into_iter().rev() {
        base.push(name);
    }
    base
}

/// Whether `path` is `root` or lies inside it.
pub fn is_inside(path: &Path, root: &Path) -> bool {
    let root = normalized(root);
    let root = if root.is_file() {
        root.parent().map(Path::to_path_buf).unwrap_or(root)
    } else {
        root
    };
    let path = normalized(path);
    let lower = |p: &Path| p.to_string_lossy().replace('\\', "/").to_lowercase();
    if cfg!(windows) {
        let (p, r) = (lower(&path), lower(&root));
        p == r || p.starts_with(&format!("{}/", r.trim_end_matches('/')))
    } else {
        path.starts_with(&root)
    }
}

/// The per-user default: `kumosql/mcp-cache` in the platform cache folder; with `KUMOSQL_HOME`
/// set, `mcp-cache` in that folder instead, as for KumoSQL's other files, so a run pointed at a
/// folder of its own (a test, an experiment) leaves nothing in the user's real cache.
pub fn default_dir() -> PathBuf {
    match std::env::var("KUMOSQL_HOME") {
        Ok(home) if !home.trim().is_empty() => PathBuf::from(home).join("mcp-cache"),
        _ => kumosql_core::paths::cache_dir().join("mcp-cache"),
    }
}

/// The folder the saved index goes to, never inside the project; `None` when no folder outside
/// it can be found.
pub fn choose_dir(requested: Option<&Path>, project: Option<&Path>) -> Option<PathBuf> {
    let wanted = requested.map(Path::to_path_buf).unwrap_or_else(default_dir);
    let Some(project) = project else {
        return Some(wanted);
    };
    if !is_inside(&wanted, project) {
        return Some(wanted);
    }
    crate::log(&format!(
        "the cache folder {} is inside the project; the server never writes there, so the system temporary folder is used",
        kumosql_core::fs_paths::display_path(&wanted)
    ));
    let fallback = std::env::temp_dir().join("kumosql-mcp-cache");
    if is_inside(&fallback, project) {
        crate::log("no cache folder outside the project; the index is not saved");
        return None;
    }
    Some(fallback)
}

pub fn sha(text: &[u8]) -> String {
    hex::encode(Sha256::digest(text))
}

/// The saved index file of a project: `<dir>/<hash of its path>.json`.
pub fn cache_file(dir: &Path, project: &Path) -> PathBuf {
    let key = sha(normalized(project).to_string_lossy().as_bytes());
    dir.join(format!("{}.json", &key[..16]))
}

/// What one watched file looked like.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileState {
    pub size: u64,
    pub modified_ns: u64,
    pub hash: String,
}

/// Size and modification time of a file (no read).
pub fn stat(path: &Path) -> Option<(u64, u64)> {
    let meta = kumosql_core::fs_paths::metadata(path).ok()?;
    let modified = meta
        .modified()
        .ok()
        .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    Some((meta.len(), modified))
}

fn hash_file(path: &Path) -> Option<String> {
    let mut file = kumosql_core::fs_paths::open_file(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 65536];
    loop {
        let n = file.read(&mut buffer).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Some(hex::encode(hasher.finalize()))
}

/// Every watched file under `root` (or `root` itself when it is a file), plus `extra` files and
/// the Markdown/Malloy files of `folders`, by display path. `skip` folders are left out.
pub fn watched_files(
    root: &Path,
    extra: &[PathBuf],
    folders: &[PathBuf],
    skip: &[PathBuf],
) -> BTreeMap<String, PathBuf> {
    let mut out = BTreeMap::new();
    if root.is_file() {
        out.insert(
            crate::reasons::posix(&root.to_string_lossy()),
            root.to_path_buf(),
        );
    } else {
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            if skip.iter().any(|s| is_inside(&dir, s)) {
                continue;
            }
            let Ok(entries) = kumosql_core::fs_paths::read_dir(&dir) else {
                continue;
            };
            let mut entries: Vec<_> = entries.flatten().collect();
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                let path = entry.path();
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_symlink() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if kind.is_dir() {
                    if !SKIPPED_DIRS.contains(&name.as_str()) {
                        stack.push(path);
                    }
                } else if kind.is_file()
                    && path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| WATCHED.contains(&e.to_lowercase().as_str()))
                    && out.len() < MAX_FILES
                {
                    let relative = path.strip_prefix(root).unwrap_or(&path);
                    out.insert(crate::reasons::posix(&relative.to_string_lossy()), path);
                }
            }
        }
    }
    for path in extra {
        out.insert(
            format!(
                "@extra/{}",
                crate::reasons::posix(&normalized(path).to_string_lossy())
            ),
            path.clone(),
        );
    }
    for folder in folders {
        let mut stack = vec![folder.clone()];
        if folder.is_file() {
            out.insert(
                format!(
                    "@extra/{}",
                    crate::reasons::posix(&normalized(folder).to_string_lossy())
                ),
                folder.clone(),
            );
            continue;
        }
        while let Some(dir) = stack.pop() {
            let Ok(entries) = kumosql_core::fs_paths::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| matches!(e.to_lowercase().as_str(), "md" | "malloy"))
                {
                    out.insert(
                        format!(
                            "@extra/{}",
                            crate::reasons::posix(&normalized(&path).to_string_lossy())
                        ),
                        path,
                    );
                }
            }
        }
    }
    out
}

/// The state of every file, reading only the files whose size or time changed since `known` (or
/// that changed within two seconds of `taken_at`, whose time cannot be trusted). Returns the
/// states and how many files were read.
pub fn file_states(
    files: &BTreeMap<String, PathBuf>,
    known: &BTreeMap<String, FileState>,
    taken_at_ns: u64,
) -> (BTreeMap<String, FileState>, usize) {
    let mut out = BTreeMap::new();
    let mut read = 0;
    for (name, path) in files {
        let Some((size, modified_ns)) = stat(path) else {
            continue;
        };
        if let Some(previous) = known.get(name) {
            let settled = modified_ns.saturating_add(2_000_000_000) < taken_at_ns;
            if previous.size == size && previous.modified_ns == modified_ns && settled {
                out.insert(name.clone(), previous.clone());
                continue;
            }
        }
        if let Some(hash) = hash_file(path) {
            read += 1;
            out.insert(
                name.clone(),
                FileState {
                    size,
                    modified_ns,
                    hash,
                },
            );
        }
    }
    (out, read)
}

/// Whether any file was added, removed or changed size or time.
pub fn quick_changed(
    files: &BTreeMap<String, PathBuf>,
    known: &BTreeMap<String, FileState>,
) -> bool {
    if files.len() != known.len() || files.keys().any(|k| !known.contains_key(k)) {
        return true;
    }
    files
        .iter()
        .any(|(name, path)| match (stat(path), known.get(name)) {
            (Some((size, modified)), Some(previous)) => {
                previous.size != size || previous.modified_ns != modified
            }
            _ => true,
        })
}

/// One fingerprint of every file's content and the options the index was built with.
pub fn fingerprint(states: &BTreeMap<String, FileState>, options_key: &str) -> String {
    let mut text = format!(
        "format {FORMAT}\nkumosql {}\noptions {options_key}\n",
        kumosql_core::VERSION
    );
    for (name, state) in states {
        text.push_str(&format!("{name}\t{}\n", state.hash));
    }
    sha(text.as_bytes())
}

/// The saved index.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedIndex {
    pub format: u32,
    pub kumosql: String,
    pub project: String,
    pub fingerprint: String,
    pub taken_at_ns: u64,
    pub files: BTreeMap<String, FileState>,
    pub pipeline: Value,
    pub profiles: Value,
    pub roles: Value,
    pub expressions: Value,
}

/// Read a saved index; anything unreadable, of another format or version is `None`.
pub fn read(path: &Path) -> Option<SavedIndex> {
    let text = kumosql_core::fs_paths::read_to_string(path).ok()?;
    let saved: SavedIndex = serde_json::from_str(&text).ok()?;
    (saved.format == FORMAT && saved.kumosql == kumosql_core::VERSION).then_some(saved)
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Write the saved index atomically (a private temporary file renamed over the saved one) and
/// make sure the folder has a `.gitignore` of `*`.
pub fn write(path: &Path, saved: &SavedIndex) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    kumosql_core::fs_paths::create_dir_all(dir)?;
    let ignore = dir.join(".gitignore");
    if !ignore.exists() {
        kumosql_core::fs_paths::write(&ignore, "*\n")?;
    }
    let text = serde_json::to_string(saved).map_err(std::io::Error::other)?;
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp = dir.join(format!(
        ".{}.{}.{unique}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("index"),
        std::process::id()
    ));
    kumosql_core::fs_paths::write(&temp, text)?;
    match kumosql_core::fs_paths::rename(&temp, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = kumosql_core::fs_paths::remove_file(&temp);
            Err(error)
        }
    }
}

pub fn now_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_inside_the_project_is_never_chosen() {
        let project = tempfile::tempdir().unwrap();
        let inside = project.path().join("cache");
        let chosen = choose_dir(Some(&inside), Some(project.path())).unwrap();
        assert!(
            !is_inside(&chosen, project.path()),
            "{}",
            kumosql_core::fs_paths::display_path(&chosen)
        );
        let outside = tempfile::tempdir().unwrap();
        assert_eq!(
            choose_dir(Some(outside.path()), Some(project.path())).unwrap(),
            outside.path()
        );
    }

    #[test]
    fn inside_is_lexical_and_case_aware() {
        let project = tempfile::tempdir().unwrap();
        assert!(is_inside(&project.path().join("a/../b/c"), project.path()));
        assert!(!is_inside(
            &project.path().join("../elsewhere"),
            project.path()
        ));
    }

    #[test]
    fn writes_atomically_with_a_gitignore() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x").join("index.json");
        let saved = SavedIndex {
            format: FORMAT,
            kumosql: kumosql_core::VERSION.into(),
            project: "p".into(),
            fingerprint: "f".into(),
            taken_at_ns: 1,
            files: BTreeMap::new(),
            pipeline: Value::Null,
            profiles: Value::Null,
            roles: Value::Null,
            expressions: Value::Null,
        };
        write(&path, &saved).unwrap();
        assert_eq!(
            kumosql_core::fs_paths::read_to_string(dir.path().join("x/.gitignore")).unwrap(),
            "*\n"
        );
        assert_eq!(read(&path).unwrap().fingerprint, "f");
        let leftovers: Vec<_> = kumosql_core::fs_paths::read_dir(dir.path().join("x"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }
}

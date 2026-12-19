//! Small file helpers shared by every writer in this crate: whole-file atomic replacement and
//! path spelling.

use std::fs;
use std::path::{Path, PathBuf};

/// Write `data` to a new file beside `target`, flush it to disk, then rename it over `target`, so a
/// reader sees the old file or the new one, never half of one. The temporary file is removed when
/// anything fails.
pub fn write_atomic(target: &Path, data: &[u8]) -> std::io::Result<()> {
    kumosql_core::write_atomic_with(
        target,
        data,
        kumosql_core::AtomicWriteOptions {
            create_parents: false,
            sync: true,
            unix_mode: None,
            preserve_permissions: true,
        },
    )
}

/// A path with forward slashes, as recorded in plans and indexes.
pub fn posix(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    match text.strip_prefix("//?/") {
        Some(rest) => rest.to_string(),
        None => text,
    }
}

/// The absolute form of `path` (resolved through the file system when it exists).
pub fn absolute(path: &Path) -> PathBuf {
    if let Ok(found) = fs::canonicalize(path) {
        return strip_verbatim(found);
    }
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|d| d.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

fn strip_verbatim(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path
}

/// A key that names one file however it is spelled (case folded on Windows).
pub fn path_key(path: &Path) -> String {
    let text = posix(&absolute(path));
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text
    }
}

/// `path` relative to `base` with forward slashes, or `None` when it is not under `base`.
pub fn relative_to(path: &Path, base: &Path) -> Option<String> {
    let path = absolute(path);
    let base = absolute(base);
    path.strip_prefix(&base).ok().map(posix)
}

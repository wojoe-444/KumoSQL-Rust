//! Small file helpers shared by every writer in this crate: whole-file atomic replacement and
//! path spelling.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use rand::Rng;

/// Write `data` to a new file beside `target`, flush it to disk, then rename it over `target`, so a
/// reader sees the old file or the new one, never half of one. The temporary file is removed when
/// anything fails.
pub fn write_atomic(target: &Path, data: &[u8]) -> std::io::Result<()> {
    let parent = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let mut rng = rand::thread_rng();
    let mut attempt = 0;
    let (temporary, mut file) = loop {
        let candidate = parent.join(format!(".{name}.{:016x}.tmp", rng.gen::<u64>()));
        match kumosql_core::fs_paths::open_with(
            OpenOptions::new().write(true).create_new(true),
            &candidate,
        ) {
            Ok(file) => break (candidate, file),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 8 => {
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    };
    let written = (|| {
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        if let Ok(meta) = kumosql_core::fs_paths::metadata(target) {
            let _ = kumosql_core::fs_paths::set_permissions(&temporary, meta.permissions());
        }
        kumosql_core::fs_paths::rename(&temporary, target)
    })();
    if written.is_err() {
        let _ = kumosql_core::fs_paths::remove_file(&temporary);
    }
    written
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

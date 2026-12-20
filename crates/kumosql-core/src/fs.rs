//! Atomic file writes with unique temporary files, durability controls, and error cleanup.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Maximum attempts to generate an unused temporary filename in the target directory.
const MAX_CREATE_ATTEMPTS: usize = 8;

/// Options controlling [`write_atomic_with`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtomicWriteOptions {
    /// Create missing parent directories before creating the temporary file.
    pub create_parents: bool,
    /// Call `File::sync_all` before renaming the temporary file into place.
    pub sync: bool,
    /// Optional Unix permission mode for newly created temporary files (e.g., `Some(0o600)`).
    /// Ignored on non-Unix platforms.
    pub unix_mode: Option<u32>,
    /// Copy permissions from the existing target file (if any) onto the temporary file
    /// before renaming it into place.
    pub preserve_permissions: bool,
}

impl Default for AtomicWriteOptions {
    fn default() -> Self {
        Self {
            create_parents: true,
            sync: true,
            unix_mode: None,
            preserve_permissions: false,
        }
    }
}

/// Atomically write `bytes` to `target` using default options (`create_parents: true`,
/// `sync: true`).
pub fn write_atomic(target: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_with(target, bytes, AtomicWriteOptions::default())
}

/// Atomically write `bytes` to `target` via a uniquely named sibling temporary file
/// opened with `create_new(true)`. Always attempts to remove the temporary file on error.
pub fn write_atomic_with(
    target: &Path,
    bytes: &[u8],
    options: AtomicWriteOptions,
) -> io::Result<()> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if options.create_parents {
        crate::fs_paths::create_dir_all(parent)?;
    }

    let existing_perms = if options.preserve_permissions {
        crate::fs_paths::metadata(target)
            .ok()
            .map(|m| m.permissions())
    } else {
        None
    };

    let (tmp_path, mut file) = create_unique_temp(parent, target, options.unix_mode)?;

    let write_res = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        if options.sync {
            file.sync_all()?;
        }
        Ok(())
    })();

    drop(file);

    if let Err(err) = write_res {
        let _ = crate::fs_paths::remove_file(&tmp_path);
        return Err(err);
    }

    if let Some(perms) = existing_perms {
        let _ = crate::fs_paths::set_permissions(&tmp_path, perms);
    }

    if let Err(err) = rename_with_retry(&tmp_path, target) {
        let _ = crate::fs_paths::remove_file(&tmp_path);
        return Err(err);
    }

    Ok(())
}

fn create_unique_temp(
    parent: &Path,
    target: &Path,
    unix_mode: Option<u32>,
) -> io::Result<(PathBuf, fs::File)> {
    let stem = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let pid = std::process::id();

    for _ in 0..MAX_CREATE_ATTEMPTS {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp_path = parent.join(format!(".{stem}.{pid}.{seq}.{nanos:x}.tmp"));

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if let Some(mode) = unix_mode {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(mode);
        }
        #[cfg(not(unix))]
        let _ = unix_mode;

        match crate::fs_paths::open_with(&opts, &tmp_path) {
            Ok(file) => return Ok((tmp_path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "could not allocate temporary file beside {}",
            target.display()
        ),
    ))
}

fn rename_with_retry(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        // Brief retry on Windows where a concurrent reader or AV scanner can transiently
        // cause PermissionDenied during atomic rename-replace.
        const RETRIES: usize = 5;
        let mut last_err = None;
        for attempt in 0..RETRIES {
            match crate::fs_paths::rename(from, to) {
                Ok(()) => return Ok(()),
                Err(err)
                    if err.kind() == io::ErrorKind::PermissionDenied && attempt + 1 < RETRIES =>
                {
                    last_err = Some(err);
                    std::thread::sleep(std::time::Duration::from_millis(10 * (attempt as u64 + 1)));
                }
                Err(err) => return Err(err),
            }
        }
        Err(last_err.unwrap_or_else(|| io::Error::other("rename failed")))
    }
    #[cfg(not(windows))]
    {
        crate::fs_paths::rename(from, to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_atomic_creates_parents_and_replaces_without_leftovers() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("nested").join("data.json");
        write_atomic(&target, b"first").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first");
        write_atomic(&target, b"second").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second");

        let leftovers: Vec<_> = fs::read_dir(target.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn write_atomic_without_create_parents_fails_on_missing_dir() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("missing").join("data.txt");
        let err = write_atomic_with(
            &target,
            b"hi",
            AtomicWriteOptions {
                create_parents: false,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }
}

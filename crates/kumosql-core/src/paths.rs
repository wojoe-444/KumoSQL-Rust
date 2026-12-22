use crate::error::{KumoError, Result};
use std::path::{Component, Path, PathBuf};

const RESERVED_WINDOWS_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// `path` with `.` and `..` folded away, without asking the file system.
pub fn fold_dots(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// Whether `path` has one of the given extensions, ignoring ASCII case.
pub fn has_extension(path: impl AsRef<Path>, extensions: &[&str]) -> bool {
    let extension = path.as_ref().extension().and_then(|e| e.to_str());
    extension.is_some_and(|e| extensions.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// Whether `path` is named as a JSON or YAML document.
pub fn is_json_or_yaml(path: &Path) -> bool {
    has_extension(path, &["json", "yaml", "yml"])
}

/// Validate that a project-relative path (from git or upload) is safe on both POSIX and Windows:
/// no drive prefixes, no colons (ADS), no leading slashes, no `..`, no reserved Windows device
/// names, and no trailing dots or spaces on path segments.
pub fn validate_relative_project_path(raw: &str) -> Result<PathBuf> {
    if raw.is_empty() {
        return Err(KumoError::InvalidPath("empty path".into()));
    }
    if raw.contains('\0') {
        return Err(KumoError::InvalidPath(format!("NUL byte in path: {raw:?}")));
    }
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err(KumoError::InvalidPath(format!(
            "rooted path not allowed: {raw:?}"
        )));
    }
    if raw.contains(':') {
        return Err(KumoError::InvalidPath(format!(
            "drive prefix or colon not allowed: {raw:?}"
        )));
    }

    let mut out = PathBuf::new();
    for segment in raw.split(['/', '\\']) {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(KumoError::InvalidPath(format!(
                "path traversal not allowed: {raw:?}"
            )));
        }
        if segment.ends_with('.') || segment.ends_with(' ') {
            return Err(KumoError::InvalidPath(format!(
                "trailing dot or space not allowed in path segment: {raw:?}"
            )));
        }
        let stem = segment.split('.').next().unwrap_or(segment);
        let upper = stem.to_ascii_uppercase();
        if RESERVED_WINDOWS_NAMES.contains(&upper.as_str()) {
            return Err(KumoError::InvalidPath(format!(
                "reserved Windows device name in path: {raw:?}"
            )));
        }
        out.push(segment);
    }

    if out.as_os_str().is_empty() {
        return Err(KumoError::InvalidPath(format!(
            "path resolves to empty: {raw:?}"
        )));
    }

    for comp in out.components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(KumoError::InvalidPath(format!(
                "non-normal path component in {raw:?}"
            )));
        }
    }
    Ok(out)
}

/// Resolve the per-user KumoSQL data directory (`KUMOSQL_HOME` env var, else platform standard).
pub fn data_dir() -> PathBuf {
    if let Ok(home) = std::env::var("KUMOSQL_HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home);
        }
    }
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("kumosql")
}

/// Resolve the per-user KumoSQL cache directory (`XDG_CACHE_HOME` / platform cache dir).
pub fn cache_dir() -> PathBuf {
    if let Ok(home) = std::env::var("KUMOSQL_CACHE_DIR") {
        if !home.trim().is_empty() {
            return PathBuf::from(home);
        }
    }
    dirs::cache_dir()
        .unwrap_or_else(|| data_dir().join("cache"))
        .join("kumosql")
}

/// Ensure a path is strictly contained within `root` (after normalizing lexical components).
pub fn ensure_within_root(root: &Path, candidate: &Path) -> Result<PathBuf> {
    let root_canon = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        root_canon.join(candidate)
    };
    let target_canon = joined.canonicalize().unwrap_or(joined);
    if !target_canon.starts_with(&root_canon) {
        return Err(KumoError::InvalidPath(format!(
            "path escapes root directory: {}",
            candidate.display()
        )));
    }
    Ok(target_canon)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_normal_relative_paths() {
        let p = validate_relative_project_path("definitions/staging/orders.sqlx").unwrap();
        assert_eq!(
            p,
            PathBuf::from("definitions")
                .join("staging")
                .join("orders.sqlx")
        );
    }

    #[test]
    fn rejects_traversal_drive_and_reserved_names() {
        assert!(validate_relative_project_path("../secret.sql").is_err());
        assert!(validate_relative_project_path("C:\\foo\\bar.sql").is_err());
        assert!(validate_relative_project_path("definitions/CON.sqlx").is_err());
        assert!(validate_relative_project_path("definitions/foo.sqlx ").is_err());
        assert!(validate_relative_project_path("definitions/foo.sqlx.").is_err());
        assert!(validate_relative_project_path("/etc/passwd").is_err());
    }
}

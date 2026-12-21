//! Path arguments of the semantic tools (`check_fd_contracts`, `check_stand_ins`,
//! `semantic_coverage`, `cube_plan`): where a named file or folder may be, and how it is read.
//!
//! A path argument is resolved against the permitted folders: the project folder
//! ([`Settings::root`](crate::Settings::root)), the `--malloy` folders,
//! [`SemanticInputs::roots`] and the configured semantic paths
//! ([`SemanticInputs`]). After symbolic links are resolved it must sit inside one of them, so a
//! call cannot read anywhere else. With no permitted folder at all (an in-memory project with no
//! configured paths), path arguments are refused. Files are read locally and bounded in size;
//! nothing is written. Answers name a file by its last path part only.

use std::path::{Path, PathBuf};

use crate::answer::ToolError;
use crate::project::{Project, SemanticInputs};

/// The most bytes read from one file.
pub const MAX_FILE_BYTES: u64 = 1024 * 1024;

/// The most files read from the folders of one argument.
pub const MAX_FILES: usize = 1000;

/// The message when a call names a path but the server has no folder to read from.
pub const NO_FOLDERS: &str = "file paths are not available without a project folder";

/// The message when a named path is not inside a permitted folder (or does not exist).
pub const NOT_PERMITTED: &str =
    "no such file or folder inside the project folder or the configured semantic paths";

/// The configured semantic paths of the project.
pub fn defaults(p: &Project) -> &SemanticInputs {
    &p.inputs.semantic
}

/// The folders (and configured files) a path argument may name something inside.
fn permitted(p: &Project) -> Vec<PathBuf> {
    let semantic = defaults(p);
    let mut out: Vec<PathBuf> = Vec::new();
    out.extend(p.root().map(Path::to_path_buf));
    out.extend(p.settings.malloy.iter().cloned());
    out.extend(semantic.roots.iter().cloned());
    out.extend(semantic.models.iter().cloned());
    out.extend(semantic.output_specs.iter().cloned());
    out.extend(semantic.contracts.iter().cloned());
    out.extend(semantic.catalog.iter().cloned());
    out.extend(semantic.logical_tables.iter().cloned());
    out.into_iter()
        .map(|r| r.canonicalize().unwrap_or(r))
        .collect()
}

/// Resolve the path argument `given` to an existing file or folder inside a permitted folder.
pub fn resolve(p: &Project, given: &str) -> Result<PathBuf, ToolError> {
    let roots = permitted(p);
    if roots.is_empty() {
        return Err(ToolError::new(NO_FOLDERS)
            .with_next("Pass the text inline instead, or load a project folder."));
    }
    let candidate = Path::new(given);
    let targets: Vec<PathBuf> = if candidate.is_absolute() {
        vec![candidate.to_path_buf()]
    } else {
        roots
            .iter()
            .filter(|r| r.is_dir())
            .map(|root| root.join(candidate))
            .collect()
    };
    for target in targets {
        let Ok(target) = target.canonicalize() else {
            continue;
        };
        if roots
            .iter()
            .any(|root| crate::cache::is_inside(&target, root))
        {
            return Ok(target);
        }
    }
    Err(ToolError::new(NOT_PERMITTED)
        .with_next("Pass the path relative to the project folder, or the text inline."))
}

/// Resolve every path of `given`.
pub fn resolve_all(p: &Project, given: &[String]) -> Result<Vec<PathBuf>, ToolError> {
    given.iter().map(|g| resolve(p, g)).collect()
}

/// A path's last part, for answers.
pub fn name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "(folder)".to_string())
}

fn is_document(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("json" | "yaml" | "yml")
    )
}

/// One file to read: its path and whether it came from a folder listing.
pub struct Listed {
    pub path: PathBuf,
    pub in_folder: bool,
}

/// The files of `paths`: each file as it is, and the `.json`, `.yaml` and `.yml` files directly
/// inside each folder, sorted by name.
pub fn list_documents(paths: &[PathBuf]) -> Result<Vec<Listed>, ToolError> {
    let mut out = Vec::new();
    for path in paths {
        if !path.is_dir() {
            if !path.is_file() {
                return Err(ToolError::new(NOT_PERMITTED));
            }
            out.push(Listed {
                path: path.clone(),
                in_folder: false,
            });
            continue;
        }
        let mut entries: Vec<PathBuf> = kumosql_core::fs_paths::read_dir(path)
            .map_err(|_| ToolError::new("a folder could not be read"))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|f| f.is_file() && is_document(f))
            .collect();
        entries.sort();
        out.extend(entries.into_iter().map(|path| Listed {
            path,
            in_folder: true,
        }));
        if out.len() > MAX_FILES {
            return Err(ToolError::new(format!(
                "at most {MAX_FILES} files may be read in one call"
            )));
        }
    }
    Ok(out)
}

/// The text of `path`, at most [`MAX_FILE_BYTES`] bytes.
pub fn read_text(path: &Path) -> Result<String, ToolError> {
    let too_big = kumosql_core::fs_paths::metadata(path)
        .map(|m| m.len() > MAX_FILE_BYTES)
        .unwrap_or(true);
    if too_big {
        return Err(ToolError::new(format!(
            "a file is larger than {MAX_FILE_BYTES} bytes or cannot be read"
        )));
    }
    let bytes = kumosql_core::fs_paths::read(path)
        .map_err(|_| ToolError::new("a file could not be read"))?;
    Ok(kumosql_pipeline::decode_text(&bytes))
}

/// The string member `key` (`schema`, `spec`) a JSON or YAML document declares, if any.
pub fn declared(source: &str, text: &str, key: &str) -> Option<String> {
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text).trim_start();
    let json = source.to_ascii_lowercase().ends_with(".json") || trimmed.starts_with('{');
    let value: serde_json::Value = if json {
        serde_json::from_str(trimmed).ok()?
    } else {
        let yaml: serde_yaml::Value = serde_yaml::from_str(trimmed).ok()?;
        serde_json::to_value(yaml).ok()?
    };
    value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

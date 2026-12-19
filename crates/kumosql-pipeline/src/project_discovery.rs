//! Finding the Dataform project under a repository root, and the folders a scan leaves out.
//!
//! [`discover_project`] takes the folder a caller names (often a repository root) and returns the
//! folder that holds the project, relative to it, plus every folder it ignored on the way.
//! It is the one place the rules live, so commands and callers that compare refs share them.
//!
//! # Rules
//!
//! * A folder is a Dataform project when it holds `workflow_settings.yaml`,
//!   `workflow_settings.yml` or `dataform.json`, else when it holds a `definitions/` folder.
//! * When the given folder is itself a project, it is the answer and nothing is searched.
//! * Otherwise the folders below are searched (symbolic links and junctions are not followed). A
//!   project folder is not searched further. One candidate is the answer. Several candidates are
//!   an error that lists them: name the one you want. No candidate is not an error: the given
//!   folder is used as it is (a plain folder of `.sql` files).
//! * `node_modules`, hidden folders (a name starting with `.`) and folders matching an ignore glob
//!   are skipped, never entered, and reported with the reason.
//! * An ignore glob without `/` matches a folder name at any depth (`build`, `legacy_*`); one with
//!   `/` matches the path relative to the given folder (`docs/site`, `**/generated`). `*` and `?`
//!   stay inside a path segment; `**` crosses them.
//! * Only an unreadable given folder, or a settings file that is there but cannot be read, stops
//!   discovery. A folder below that cannot be looked into is skipped and listed with the reason
//!   `unreadable: <kind>`.
//! * Every path in a result or an error is relative to the given folder, with forward slashes.
//!   Nothing but names and the OS error kind (never file text) appears in an error.

use std::fmt;
use std::path::Path;

use glob::{MatchOptions, Pattern};

use crate::loader::{extended_path, CONFIG_FILES};

/// A folder a scan did not enter.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct IgnoredFolder {
    /// Relative to the given folder, forward slashes.
    pub path: String,
    /// Why: `node_modules`, `hidden folder`, `ignore pattern "<glob>"` or `unreadable: <kind>`.
    pub reason: String,
}

/// Which folders a scan leaves out.
#[derive(Debug, Clone, Default)]
pub struct IgnoreRules {
    patterns: Vec<(String, Pattern)>,
    hidden: bool,
    prefix: String,
}

const MATCH: MatchOptions = MatchOptions {
    case_sensitive: true,
    require_literal_separator: true,
    require_literal_leading_dot: false,
};

impl IgnoreRules {
    /// `node_modules`, `.git` only: what [`crate::loader::collect_folder`] always did.
    pub fn minimal() -> Self {
        IgnoreRules::default()
    }

    /// The default rules plus `globs`: `node_modules` and every hidden folder.
    pub fn new(globs: &[String]) -> Result<Self, String> {
        let mut patterns = Vec::new();
        for glob in globs {
            let trimmed = glob.trim().trim_start_matches("./").trim_end_matches('/');
            if trimmed.is_empty() {
                return Err("an ignore glob is empty".into());
            }
            let pattern = Pattern::new(trimmed)
                .map_err(|_| format!("the ignore glob `{glob}` is not a valid glob"))?;
            patterns.push((glob.clone(), pattern));
        }
        Ok(IgnoreRules {
            patterns,
            hidden: true,
            prefix: String::new(),
        })
    }

    /// The same rules for a walk that starts at `prefix` (relative to the given folder), so globs
    /// keep matching paths relative to the given folder.
    pub fn under(&self, prefix: &str) -> Self {
        IgnoreRules {
            prefix: prefix.trim_matches('/').to_string(),
            ..self.clone()
        }
    }

    /// Whether a globs-and-hidden check applies (not the minimal rules).
    pub fn is_minimal(&self) -> bool {
        !self.hidden
    }

    /// `relative` (to the walk start) as a path relative to the given folder.
    pub fn prefixed(&self, relative: &str) -> String {
        join(&self.prefix, relative)
    }

    /// Why the folder `relative` (to the walk's start) named `name` is left out.
    pub fn reason(&self, relative: &str, name: &str) -> Option<String> {
        if name == "node_modules" {
            return Some("node_modules".into());
        }
        if !self.hidden {
            return (name == ".git").then(|| "hidden folder".into());
        }
        if name.starts_with('.') {
            return Some("hidden folder".into());
        }
        let full = if self.prefix.is_empty() {
            relative.to_string()
        } else {
            format!("{}/{relative}", self.prefix)
        };
        self.patterns.iter().find_map(|(glob, pattern)| {
            let text = if glob.contains('/') { &full } else { name };
            pattern
                .matches_with(text, MATCH)
                .then(|| format!("ignore pattern \"{glob}\""))
        })
    }
}

/// Check that every glob is valid (for a config file to report early).
pub fn validate_ignore_globs(globs: &[String]) -> Result<(), String> {
    IgnoreRules::new(globs).map(|_| ())
}

/// What discovery found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discovery {
    /// The project folder relative to the given folder, forward slashes; empty for the folder
    /// itself.
    pub folder: String,
    /// Folders left out while searching, sorted by path.
    pub ignored: Vec<IgnoredFolder>,
}

impl Discovery {
    /// `folder` for output: `.` for the given folder itself.
    pub fn label(&self) -> String {
        if self.folder.is_empty() {
            ".".into()
        } else {
            self.folder.clone()
        }
    }
}

/// Why discovery stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoveryError {
    /// A file or folder could not be read. `path` is relative to the given folder (`.` is the
    /// folder itself); `reason` is the OS error kind in words.
    Unreadable { path: String, reason: String },
    /// Several project folders and none at the root.
    Ambiguous { candidates: Vec<String> },
    /// An ignore glob is not valid.
    BadGlob(String),
}

impl fmt::Display for DiscoveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DiscoveryError::Unreadable { path, reason } => {
                write!(f, "cannot read {path}: {reason}")
            }
            DiscoveryError::Ambiguous { candidates } => write!(
                f,
                "found {} Dataform projects ({}); give the project folder",
                candidates.len(),
                candidates.join(", ")
            ),
            DiscoveryError::BadGlob(message) => f.write_str(message),
        }
    }
}

/// The OS error kind in words. The raw OS message can hold an absolute path, so it is not used.
pub fn io_reason(error: &std::io::Error) -> &'static str {
    use std::io::ErrorKind::*;
    match error.kind() {
        PermissionDenied => "permission denied",
        NotFound => "not found or a broken link",
        InvalidData => "not valid UTF-8",
        IsADirectory => "is a directory",
        NotADirectory => "not a directory",
        TimedOut => "timed out",
        Interrupted => "interrupted",
        _ => "could not be read",
    }
}

fn join(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}/{name}")
    }
}

/// Why a folder could not be probed.
#[derive(Debug, PartialEq, Eq)]
enum Probe {
    /// The folder's entries cannot be inspected (no permission to look inside).
    Folder(String),
    /// A settings file is there but cannot be read: the folder's own project file.
    Settings(DiscoveryError),
}

/// A failed `stat` of an entry of a folder means the folder cannot be looked into.
fn stat_failure(error: &std::io::Error) -> Probe {
    Probe::Folder(io_reason(error).into())
}

/// Whether `dir` (at `relative` from the given folder) holds a settings file or a `definitions/`
/// folder. A settings file that is there but cannot be read is an error naming it.
fn is_project(dir: &Path, relative: &str) -> Result<bool, Probe> {
    let mut found = false;
    for name in CONFIG_FILES {
        let path = dir.join(name);
        let metadata = match kumosql_core::fs_paths::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(stat_failure(&e)),
        };
        let unreadable = |reason: &str| {
            Probe::Settings(DiscoveryError::Unreadable {
                path: join(relative, name),
                reason: reason.into(),
            })
        };
        if !metadata.is_file() {
            return Err(unreadable(if metadata.is_dir() {
                "is a directory"
            } else {
                "not a regular file"
            }));
        }
        if let Err(e) = kumosql_core::fs_paths::open_file(&path) {
            return Err(unreadable(io_reason(&e)));
        }
        found = true;
    }
    if found {
        return Ok(true);
    }
    match kumosql_core::fs_paths::symlink_metadata(dir.join("definitions")) {
        Ok(m) => Ok(m.is_dir()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(stat_failure(&e)),
    }
}

/// Find the Dataform project under `root`, skipping `node_modules`, hidden folders and `ignore`.
///
/// `root` must be a folder. See the module documentation for the rules.
pub fn discover_project(root: &Path, ignore: &[String]) -> Result<Discovery, DiscoveryError> {
    let rules = IgnoreRules::new(ignore).map_err(DiscoveryError::BadGlob)?;
    let root = extended_path(root);
    if is_project(&root, "").map_err(|probe| match probe {
        Probe::Settings(error) => error,
        Probe::Folder(reason) => DiscoveryError::Unreadable {
            path: ".".into(),
            reason,
        },
    })? {
        return Ok(Discovery {
            folder: String::new(),
            ignored: Vec::new(),
        });
    }
    let relative_of = |path: &Path| -> String {
        path.strip_prefix(&root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default()
    };
    let mut candidates = Vec::new();
    let mut ignored = Vec::new();
    let mut walk = walkdir::WalkDir::new(&root)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter();
    while let Some(entry) = walk.next() {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                let reason = error
                    .io_error()
                    .map_or("could not be listed", io_reason)
                    .to_string();
                let path = error.path().map(relative_of).unwrap_or_default();
                if path.is_empty() {
                    return Err(DiscoveryError::Unreadable {
                        path: ".".into(),
                        reason,
                    });
                }
                ignored.push(IgnoredFolder {
                    path,
                    reason: format!("unreadable: {reason}"),
                });
                continue;
            }
        };
        if entry.depth() == 0 || !entry.file_type().is_dir() {
            continue;
        }
        let relative = relative_of(entry.path());
        let name = entry.file_name().to_string_lossy();
        if let Some(reason) = rules.reason(&relative, &name) {
            ignored.push(IgnoredFolder {
                path: relative,
                reason,
            });
            walk.skip_current_dir();
            continue;
        }
        match is_project(entry.path(), &relative) {
            Ok(true) => {
                candidates.push(relative);
                walk.skip_current_dir();
            }
            Ok(false) => {}
            // A folder that cannot be looked into during the search is skipped and listed.
            Err(Probe::Folder(reason)) => {
                ignored.push(IgnoredFolder {
                    path: relative,
                    reason: format!("unreadable: {reason}"),
                });
                walk.skip_current_dir();
            }
            Err(Probe::Settings(error)) => return Err(error),
        }
    }
    ignored.sort();
    ignored.dedup();
    candidates.sort();
    match candidates.len() {
        0 => Ok(Discovery {
            folder: String::new(),
            ignored,
        }),
        1 => Ok(Discovery {
            folder: candidates.remove(0),
            ignored,
        }),
        _ => Err(DiscoveryError::Ambiguous { candidates }),
    }
}

/// The folders and files of a listing of paths, for [`discover_in_listing`].
#[derive(Default)]
struct ListedDir {
    files: std::collections::BTreeSet<String>,
    dirs: std::collections::BTreeSet<String>,
}

/// [`discover_project`] over a list of file paths (relative to the given folder, forward slashes)
/// instead of a folder on disk: the files of a git tree. The rules are the same.
///
/// A path with an empty segment or a `.`/`..` segment is not part of the listing.
pub fn discover_in_listing(
    paths: &[String],
    ignore: &[String],
) -> Result<Discovery, DiscoveryError> {
    let rules = IgnoreRules::new(ignore).map_err(DiscoveryError::BadGlob)?;
    let mut tree: std::collections::BTreeMap<String, ListedDir> = Default::default();
    for path in paths {
        let parts: Vec<&str> = path.split('/').collect();
        if parts
            .iter()
            .any(|p| p.is_empty() || *p == "." || *p == "..")
        {
            continue;
        }
        let mut dir = String::new();
        for (i, part) in parts.iter().enumerate() {
            let entry = tree.entry(dir.clone()).or_default();
            if i + 1 == parts.len() {
                entry.files.insert((*part).to_string());
            } else {
                entry.dirs.insert((*part).to_string());
                dir = join(&dir, part);
            }
        }
    }
    let is_project = |dir: &str| -> bool {
        tree.get(dir).is_some_and(|d| {
            CONFIG_FILES.iter().any(|name| d.files.contains(*name))
                || d.dirs.contains("definitions")
        })
    };
    if is_project("") {
        return Ok(Discovery {
            folder: String::new(),
            ignored: Vec::new(),
        });
    }
    let mut candidates = Vec::new();
    let mut ignored = Vec::new();
    let mut stack = vec![String::new()];
    while let Some(dir) = stack.pop() {
        let Some(listed) = tree.get(&dir) else {
            continue;
        };
        for name in listed.dirs.iter().rev() {
            let relative = join(&dir, name);
            if let Some(reason) = rules.reason(&relative, name) {
                ignored.push(IgnoredFolder {
                    path: relative,
                    reason,
                });
            } else if is_project(&relative) {
                candidates.push(relative);
            } else {
                stack.push(relative);
            }
        }
    }
    ignored.sort();
    ignored.dedup();
    candidates.sort();
    match candidates.len() {
        0 => Ok(Discovery {
            folder: String::new(),
            ignored,
        }),
        1 => Ok(Discovery {
            folder: candidates.remove(0),
            ignored,
        }),
        _ => Err(DiscoveryError::Ambiguous { candidates }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(paths: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for path in paths {
            let full = dir.path().join(path);
            kumosql_core::fs_paths::create_dir_all(full.parent().unwrap()).unwrap();
            kumosql_core::fs_paths::write(full, "select 1").unwrap();
        }
        dir
    }

    #[test]
    fn the_given_folder_wins_when_it_is_a_project() {
        let dir = tree(&["workflow_settings.yaml", "other/definitions/a.sqlx"]);
        let found = discover_project(dir.path(), &[]).unwrap();
        assert_eq!(found.label(), ".");
        assert!(found.ignored.is_empty());
        let dir = tree(&["definitions/a.sqlx", "app/definitions/b.sqlx"]);
        assert_eq!(discover_project(dir.path(), &[]).unwrap().folder, "");
    }

    #[test]
    fn one_nested_project_is_found_by_settings_or_definitions() {
        let dir = tree(&["app/dataform.json", "readme.md"]);
        assert_eq!(discover_project(dir.path(), &[]).unwrap().folder, "app");
        let dir = tree(&["warehouse/etl/definitions/a.sqlx"]);
        assert_eq!(
            discover_project(dir.path(), &[]).unwrap().folder,
            "warehouse/etl"
        );
    }

    fn listing(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|p| p.to_string()).collect()
    }

    #[test]
    fn a_listing_follows_the_same_rules_as_a_folder() {
        let one = |paths: &[&str]| discover_in_listing(&listing(paths), &[]);
        assert_eq!(
            one(&["workflow_settings.yaml", "o/definitions/a.sqlx"])
                .unwrap()
                .folder,
            ""
        );
        assert_eq!(
            one(&["definitions/a.sqlx", "app/definitions/b.sqlx"])
                .unwrap()
                .folder,
            ""
        );
        assert_eq!(
            one(&["app/dataform.json", "readme.md"]).unwrap().folder,
            "app"
        );
        assert_eq!(
            one(&["warehouse/etl/definitions/a.sqlx"]).unwrap().folder,
            "warehouse/etl"
        );
        // No project: the given folder as it is.
        assert_eq!(one(&["a.sql", "b/c.sql"]).unwrap().folder, "");
        let error = one(&["a/dataform.json", "b/definitions/x.sqlx"]).unwrap_err();
        assert_eq!(
            error,
            DiscoveryError::Ambiguous {
                candidates: vec!["a".into(), "b".into()]
            }
        );
    }

    #[test]
    fn a_listing_skips_node_modules_hidden_folders_and_globs() {
        let paths = listing(&[
            "app/dataform.json",
            "node_modules/p/definitions/x.sqlx",
            ".github/definitions/y.sqlx",
            "docs/site/definitions/z.sqlx",
        ]);
        let found = discover_in_listing(&paths, &["docs/site".to_string()]).unwrap();
        assert_eq!(found.folder, "app");
        let ignored: Vec<(&str, &str)> = found
            .ignored
            .iter()
            .map(|f| (f.path.as_str(), f.reason.as_str()))
            .collect();
        assert_eq!(
            ignored,
            vec![
                (".github", "hidden folder"),
                ("docs/site", "ignore pattern \"docs/site\""),
                ("node_modules", "node_modules"),
            ]
        );
        // Paths with empty or dot segments are not part of a listing.
        let odd = listing(&[
            "../x/dataform.json",
            "a//dataform.json",
            "./b/dataform.json",
        ]);
        assert_eq!(discover_in_listing(&odd, &[]).unwrap().folder, "");
    }

    #[test]
    fn several_candidates_are_listed() {
        let dir = tree(&["a/dataform.json", "b/definitions/x.sqlx"]);
        let error = discover_project(dir.path(), &[]).unwrap_err();
        assert_eq!(
            error,
            DiscoveryError::Ambiguous {
                candidates: vec!["a".into(), "b".into()]
            }
        );
        assert!(error.to_string().contains("a, b"));
    }

    #[test]
    fn no_candidate_uses_the_given_folder() {
        let dir = tree(&["q/one.sql"]);
        assert_eq!(discover_project(dir.path(), &[]).unwrap().folder, "");
    }

    #[test]
    fn ignored_folders_are_skipped_and_reported() {
        let dir = tree(&[
            "node_modules/pkg/definitions/x.sqlx",
            ".cache/definitions/y.sqlx",
            "site/build/definitions/z.sqlx",
            "legacy_v1/definitions/w.sqlx",
            "app/definitions/a.sqlx",
        ]);
        let globs = vec!["site/build".to_string(), "legacy_*".to_string()];
        let found = discover_project(dir.path(), &globs).unwrap();
        assert_eq!(found.folder, "app");
        let listed: Vec<(&str, &str)> = found
            .ignored
            .iter()
            .map(|i| (i.path.as_str(), i.reason.as_str()))
            .collect();
        assert_eq!(
            listed,
            vec![
                (".cache", "hidden folder"),
                ("legacy_v1", "ignore pattern \"legacy_*\""),
                ("node_modules", "node_modules"),
                ("site/build", "ignore pattern \"site/build\""),
            ]
        );
        // Without the globs the other two projects make it ambiguous.
        assert!(matches!(
            discover_project(dir.path(), &[]),
            Err(DiscoveryError::Ambiguous { .. })
        ));
    }

    #[test]
    fn globs_with_a_slash_match_the_path_and_others_the_name() {
        let rules = IgnoreRules::new(&["docs/site".into(), "gen".into(), "**/out".into()]).unwrap();
        assert!(rules.reason("docs/site", "site").is_some());
        assert!(rules.reason("a/docs/site", "site").is_none());
        assert!(rules.reason("x/y/gen", "gen").is_some());
        assert!(rules.reason("x/y/out", "out").is_some());
        assert!(rules.reason("x/outer", "outer").is_none());
        assert!(IgnoreRules::new(&["[".into()]).is_err());
        assert!(IgnoreRules::new(&[" ".into()]).is_err());
    }

    #[test]
    fn a_folder_that_cannot_be_looked_into_is_a_folder_problem_not_a_settings_problem() {
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert_eq!(
            stat_failure(&denied),
            Probe::Folder("permission denied".into())
        );
        // A settings file that is there but unreadable stays fatal (see the next test).
        let dir = tempfile::tempdir().unwrap();
        kumosql_core::fs_paths::create_dir_all(dir.path().join("app/dataform.json")).unwrap();
        assert!(matches!(
            is_project(&dir.path().join("app"), "app"),
            Err(Probe::Settings(_))
        ));
    }

    #[test]
    fn a_settings_file_that_is_a_folder_is_named() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("dataform.json")).unwrap();
        let error = discover_project(dir.path(), &[]).unwrap_err();
        assert_eq!(
            error,
            DiscoveryError::Unreadable {
                path: "dataform.json".into(),
                reason: "is a directory".into()
            }
        );
        let dir = tempfile::tempdir().unwrap();
        kumosql_core::fs_paths::create_dir_all(dir.path().join("app/workflow_settings.yaml"))
            .unwrap();
        let error = discover_project(dir.path(), &[]).unwrap_err();
        assert!(error.to_string().contains("app/workflow_settings.yaml"));
    }
}

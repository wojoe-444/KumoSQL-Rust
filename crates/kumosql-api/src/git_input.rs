//! A side of a comparison that is a folder or a git revision.
//!
//! `change-report` and `untangle --compare` take two project states. Each is either a folder or a
//! git revision of a local repository (`origin/main`, `HEAD~2`, a tag, a commit id).
//!
//! # Telling a revision from a folder
//!
//! 1. A value starting with `git:` is a revision (`git:main` is the revision `main` even when a
//!    folder `main` exists).
//! 2. Otherwise an existing folder is a folder. A branch that shares its name with a folder is
//!    reached with `git:<name>`, `refs/heads/<name>` or the commit id.
//! 3. Anything else is tried as a revision that names a commit. A value that is neither is an
//!    input error that says so; nothing is guessed.
//!
//! # Which repository
//!
//! The repository is the one holding `--repo` when it is given, else the one holding the folder
//! side (the first, when both are folders), else the one holding the current folder. The folder
//! the repository is entered at is also the project folder inside every revision: with
//! `--repo analytics` (or `analytics` as the folder side) revisions are read from `analytics/` of
//! the tree. Discovery then looks for the project below it, as for a folder.
//!
//! # Local side effect
//!
//! A revision is read by running `git` as a read-only subprocess on this computer
//! ([`kumosql_pipeline::git_snapshot`]). Nothing is fetched, written, refreshed or checked out,
//! and the working tree is never read.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use kumosql_pipeline::git_snapshot::{GitError, Repository};
use kumosql_pipeline::loader::{load_from_bytes_with_gaps, LoadOptions};
use kumosql_pipeline::project_discovery::IgnoreRules;
use kumosql_pipeline::types::decode_text;
use kumosql_pipeline::{Pipeline, SchemaFile};
use serde::Serialize;

use crate::project_scan::{configured_ignore, entries, load_project_located, record};
use crate::project_scan::{discovery_error, ProjectLocation};
use crate::{display_name, read_compiled_input, require_dir, CliError, ErrorKind};

/// Where one side of a comparison was read from. Part of the output of the commands that compare.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SnapshotSource {
    /// `folder` or `git`.
    pub kind: &'static str,
    /// The revision as given, for a `git` side.
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// The full commit id the revision resolved to, for a `git` side.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// Whether the working tree, the index and untracked or ignored files were left out: `true`
    /// for a `git` side (only committed files are read), `false` for a folder.
    pub working_tree_ignored: bool,
}

impl SnapshotSource {
    pub(crate) fn folder() -> Self {
        SnapshotSource {
            kind: "folder",
            revision: None,
            commit: None,
            working_tree_ignored: false,
        }
    }
}

/// A side after loading.
pub(crate) struct Side {
    pub pipeline: Pipeline,
    pub source: SnapshotSource,
    /// The folder the project's files are relative to, for a folder side.
    pub root: Option<PathBuf>,
    /// The text of the project's files by relative path, for a `git` side.
    pub texts: Option<BTreeMap<String, String>>,
}

/// How a value names a project state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Spec {
    Folder,
    Revision { name: String, forced: bool },
}

pub(crate) fn classify(spec: &Path) -> Spec {
    let text = spec.to_string_lossy();
    if let Some(name) = text.strip_prefix("git:") {
        return Spec::Revision {
            name: name.to_string(),
            forced: true,
        };
    }
    if spec.is_dir() {
        Spec::Folder
    } else {
        Spec::Revision {
            name: text.into_owned(),
            forced: false,
        }
    }
}

/// Where the repository of a revision comes from.
pub(crate) struct Anchors {
    repo: Option<PathBuf>,
    folders: Vec<PathBuf>,
}

impl Anchors {
    /// For the given sides: `--repo`, then the folder sides, then the current folder.
    pub fn new(repo: Option<&Path>, sides: &[&Path]) -> Anchors {
        Anchors {
            repo: repo.map(Path::to_path_buf),
            folders: sides
                .iter()
                .filter(|s| classify(s) == Spec::Folder)
                .map(|s| s.to_path_buf())
                .collect(),
        }
    }

    fn open(&self) -> Result<Repository, GitError> {
        if let Some(repo) = &self.repo {
            return Repository::open(repo);
        }
        for folder in &self.folders {
            if let Ok(repository) = Repository::open(folder) {
                return Ok(repository);
            }
        }
        Repository::open(Path::new("."))
    }
}

fn git_error(error: GitError) -> CliError {
    let kind = match &error {
        GitError::UnknownRevision(_) | GitError::NoSuchFolder(_) => ErrorKind::NotFound,
        GitError::Unavailable | GitError::Unreadable => ErrorKind::NotReadable,
        GitError::Discovery(inner) => return discovery_error(inner),
        GitError::NotARepository | GitError::TooManyFiles | GitError::TooLarge => {
            ErrorKind::BadInput
        }
    };
    CliError::new(kind, error.to_string())
}

/// Load one side: a folder as [`load_project_located`] does, a revision from git.
pub(crate) fn load_side(
    spec: &Path,
    anchors: &Anchors,
    schema: Option<&SchemaFile>,
    compiled: Option<&Path>,
) -> Result<Side, CliError> {
    let (name, forced) = match classify(spec) {
        Spec::Folder => {
            let (pipeline, folder) = load_project_located(spec, schema, compiled)?;
            return Ok(Side {
                pipeline,
                source: SnapshotSource::folder(),
                root: Some(folder),
                texts: None,
            });
        }
        Spec::Revision { name, forced } => (name, forced),
    };
    // Resolving first keeps the old answer for a folder that is not there: not found, naming it.
    let resolved = anchors
        .open()
        .and_then(|repository| repository.resolve(&name).map(|commit| (repository, commit)));
    let (repository, commit) = match resolved {
        Ok(found) => found,
        Err(error) if !forced && !spec.exists() => {
            return Err(match error {
                GitError::UnknownRevision(_) => {
                    let shown = if spec.is_absolute() {
                        display_name(spec)
                    } else {
                        name.clone()
                    };
                    git_error(GitError::UnknownRevision(shown))
                }
                GitError::NotARepository => require_dir(spec, "project folder")
                    .err()
                    .unwrap_or_else(|| git_error(GitError::NotARepository)),
                other => git_error(other),
            });
        }
        Err(GitError::UnknownRevision(_)) if !forced => {
            return Err(CliError::new(
                ErrorKind::NotReadable,
                format!(
                    "the project folder {} is not a folder, and is not a git revision",
                    display_name(spec)
                ),
            ));
        }
        Err(error) => return Err(git_error(error)),
    };
    let ignore = configured_ignore();
    IgnoreRules::new(&ignore).map_err(|m| CliError::new(ErrorKind::BadArguments, m))?;
    let project = repository
        .read_project(&commit, &ignore)
        .map_err(git_error)?;
    let mut options = LoadOptions::with_schema(schema.map(SchemaFile::to_source_schema));
    options.generated_marker = crate::project_scan::configured_generated_marker();
    options.generated_header_lines = crate::project_scan::configured_generated_header_lines();
    options.cache = crate::project_scan::configured_cache();
    if let Some(graph) = compiled {
        options.compiled_graph = Some(read_compiled_input(graph)?);
    }
    let texts: BTreeMap<String, String> = project
        .files
        .iter()
        .map(|(path, bytes)| (path.clone(), decode_text(bytes)))
        .collect();
    let mut pipeline = load_from_bytes_with_gaps(project.files, project.gaps, &options);
    crate::project_scan::add_functions(&mut pipeline)?;
    record(ProjectLocation {
        folder: project.folder,
        ignored: entries(project.ignored),
    });
    Ok(Side {
        pipeline,
        source: SnapshotSource {
            kind: "git",
            revision: Some(name),
            commit: Some(project.commit),
            working_tree_ignored: true,
        },
        root: None,
        texts: Some(texts),
    })
}

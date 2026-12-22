//! Read a Dataform project at a git revision of a local repository, without touching the
//! repository: the files come straight from the object store.
//!
//! This is what `change-report` and `untangle --compare` use when a side is a git revision
//! (`origin/main`, `HEAD~3`, a tag, a commit id) instead of a folder. It is a local subprocess
//! (the `git` program), never a network call, and it only reads:
//!
//! * `git rev-parse --show-prefix` and `git rev-parse --verify <rev>^{commit}` resolve the
//!   revision to a commit id;
//! * `git ls-tree -r -z -l --full-tree <commit> -- <folder>` lists the files of the commit
//!   (never the working tree, so untracked and ignored files are absent by construction);
//! * `git cat-file --batch` reads the blobs the loaders want.
//!
//! No command that writes is used: no `status` (it refreshes the index), `fetch`, `checkout`,
//! `worktree` or `gc`. Every call runs with `--no-optional-locks`, `GIT_OPTIONAL_LOCKS=0`, no
//! prompts and no lazy fetch of missing objects (`GIT_NO_LAZY_FETCH=1`), so the repository's
//! index, refs and objects are left exactly as they were.
//!
//! # Hostile repositories
//!
//! The repository is treated as untrusted input:
//!
//! * the listing is capped in bytes ([`MAX_LISTING_BYTES`]); the files in count ([`MAX_FILES`])
//!   and size ([`MAX_TOTAL_BYTES`]), both checked before any blob is read;
//! * symbolic links (mode `120000`) and submodules (mode `160000`) are never followed or read:
//!   each becomes a gap (`linked_path`, `submodule_path`);
//! * only paths under the project folder are read, and every path passes the same checks as a
//!   folder load (no `..`, no drive prefix, no backslash, no trailing dot);
//! * a blob that is missing or whose size differs from the listing is an error that names no
//!   content.
//!
//! Project discovery and the ignore rules are the ones a folder load uses
//! ([`crate::project_discovery`]), applied to the paths of the tree.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::loader::{actions_yaml_gap, is_actions_yaml, wanted_file, MAX_FILES, MAX_TOTAL_BYTES};
use crate::project_discovery::{discover_in_listing, DiscoveryError, IgnoreRules, IgnoredFolder};
use crate::types::PipelineDiagnostic;

/// Most bytes of `git ls-tree` output read.
pub const MAX_LISTING_BYTES: usize = 128 * 1024 * 1024;

/// Why a revision could not be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GitError {
    #[error("git could not be started; install git to compare git revisions")]
    Unavailable,
    #[error("the folder is not inside a git repository (or git does not trust its owner)")]
    NotARepository,
    #[error("`{0}` is neither an existing folder nor a git revision that names a commit")]
    UnknownRevision(String),
    #[error("the project folder `{0}` does not exist in that commit")]
    NoSuchFolder(String),
    #[error("{0}")]
    Discovery(DiscoveryError),
    #[error("the commit holds more than {MAX_FILES} files under the project folder")]
    TooManyFiles,
    #[error(
        "the commit is too large to read (more than {MAX_TOTAL_BYTES} bytes of project files)"
    )]
    TooLarge,
    #[error("git could not read the files of the commit")]
    Unreadable,
}

/// A local git repository, entered at a folder inside it.
#[derive(Debug, Clone)]
pub struct Repository {
    anchor: PathBuf,
    prefix: String,
}

/// A project read at a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitProject {
    /// The full commit id.
    pub commit: String,
    /// The project folder under the folder the repository was entered at (`.` for itself).
    pub folder: String,
    /// File contents by path relative to the project folder.
    pub files: BTreeMap<String, Vec<u8>>,
    /// Entries skipped (links, submodules, unsafe paths).
    pub gaps: Vec<PipelineDiagnostic>,
    /// Folders left out, relative to the folder the repository was entered at.
    pub ignored: Vec<IgnoredFolder>,
}

struct Entry {
    path: String,
    mode: String,
    kind: String,
    oid: String,
    size: u64,
}

impl Repository {
    /// Enter the repository that holds `anchor`. A folder inside the repository is the project
    /// subfolder: revisions are read from that folder of the tree.
    pub fn open(anchor: &Path) -> Result<Repository, GitError> {
        let repository = Repository {
            anchor: anchor.to_path_buf(),
            prefix: String::new(),
        };
        let out = repository.run(&["rev-parse", "--show-prefix"], 4096)?;
        let prefix = String::from_utf8_lossy(&out).trim().replace('\\', "/");
        Ok(Repository {
            prefix: prefix.trim_matches('/').to_string(),
            ..repository
        })
    }

    /// The folder of the repository the anchor is at, relative to its root (empty at the root).
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new("git");
        command
            .arg("--no-optional-locks")
            .arg("-C")
            .arg(&self.anchor)
            .args(["-c", "core.longpaths=true"])
            .args(args)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_LITERAL_PATHSPECS", "1")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    /// Run git and return at most `limit` bytes of output.
    fn run(&self, args: &[&str], limit: usize) -> Result<Vec<u8>, GitError> {
        let mut child = self
            .command(args)
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|_| GitError::Unavailable)?;
        let mut out = Vec::new();
        let read = child
            .stdout
            .take()
            .map(|s| s.take(limit as u64 + 1).read_to_end(&mut out));
        if out.len() > limit || read.is_none_or(|r| r.is_err()) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(if out.len() > limit {
                GitError::TooLarge
            } else {
                GitError::Unreadable
            });
        }
        let status = child.wait().map_err(|_| GitError::Unreadable)?;
        if !status.success() {
            return Err(match args.first() {
                Some(&"rev-parse") => GitError::NotARepository,
                _ => GitError::Unreadable,
            });
        }
        Ok(out)
    }

    /// The full id of the commit `revision` names. The repository is not changed: a name that
    /// is not known is an error, nothing is fetched.
    pub fn resolve(&self, revision: &str) -> Result<String, GitError> {
        let unknown = || GitError::UnknownRevision(revision.to_string());
        if revision.is_empty()
            || revision.starts_with('-')
            || revision.contains(['\0', '\n', '\r'])
            || revision.len() > 512
        {
            return Err(unknown());
        }
        let spec = format!("{revision}^{{commit}}");
        let mut child = self
            .command(&["rev-parse", "--verify", "--quiet", &spec])
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|_| GitError::Unavailable)?;
        let mut out = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            let _ = stdout.take(256).read_to_end(&mut out);
        }
        let status = child.wait().map_err(|_| GitError::Unreadable)?;
        let id = String::from_utf8_lossy(&out).trim().to_string();
        let hex = matches!(id.len(), 40 | 64) && id.bytes().all(|b| b.is_ascii_hexdigit());
        if status.success() && hex {
            Ok(id)
        } else {
            Err(unknown())
        }
    }

    fn list(&self, commit: &str) -> Result<Vec<Entry>, GitError> {
        let pathspec = if self.prefix.is_empty() {
            String::new()
        } else {
            format!("{}/", self.prefix)
        };
        let mut args = vec!["ls-tree", "-r", "-z", "-l", "--full-tree", commit];
        if !pathspec.is_empty() {
            args.push("--");
            args.push(&pathspec);
        }
        let out = self.run(&args, MAX_LISTING_BYTES)?;
        let mut entries = Vec::new();
        for raw in out.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let Some(tab) = raw.iter().position(|b| *b == b'\t') else {
                return Err(GitError::Unreadable);
            };
            let meta = String::from_utf8_lossy(&raw[..tab]).into_owned();
            let mut fields = meta.split_whitespace();
            let (Some(mode), Some(kind), Some(oid), Some(size)) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                return Err(GitError::Unreadable);
            };
            let Ok(path) = std::str::from_utf8(&raw[tab + 1..]) else {
                continue;
            };
            let Some(relative) = (if self.prefix.is_empty() {
                Some(path)
            } else {
                path.strip_prefix(&pathspec)
            }) else {
                continue;
            };
            entries.push(Entry {
                path: relative.to_string(),
                mode: mode.to_string(),
                kind: kind.to_string(),
                oid: oid.to_string(),
                size: size.parse().unwrap_or(0),
            });
        }
        Ok(entries)
    }

    /// Read the project at `commit`: find it under the folder the repository was entered at
    /// (the rules of [`crate::project_discovery`]), skip `node_modules`, hidden folders and the
    /// `ignore` globs, and read the files the loaders want.
    pub fn read_project(&self, commit: &str, ignore: &[String]) -> Result<GitProject, GitError> {
        let entries = self.list(commit)?;
        if !self.prefix.is_empty() && entries.is_empty() {
            return Err(GitError::NoSuchFolder(self.prefix.clone()));
        }
        let regular =
            |e: &Entry| e.kind == "blob" && matches!(e.mode.as_str(), "100644" | "100755");
        let listed: Vec<String> = entries
            .iter()
            .filter(|e| regular(e))
            .map(|e| e.path.clone())
            .collect();
        let found = discover_in_listing(&listed, ignore).map_err(GitError::Discovery)?;
        let rules = IgnoreRules::new(ignore)
            .map_err(|m| GitError::Discovery(DiscoveryError::BadGlob(m)))?
            .under(&found.folder);
        let base = if found.folder.is_empty() {
            String::new()
        } else {
            format!("{}/", found.folder)
        };
        let mut ignored = found.ignored.clone();
        let mut skipped_dirs: HashMap<String, Option<String>> = HashMap::new();
        let mut gaps = Vec::new();
        let mut wanted: Vec<(String, String, u64)> = Vec::new();
        let mut total: u64 = 0;
        for entry in &entries {
            let Some(path) = entry.path.strip_prefix(&base) else {
                continue;
            };
            if path.is_empty() {
                continue;
            }
            // A folder the rules leave out is not entered: nothing below it is read or reported.
            let mut inside = String::new();
            let mut left_out = false;
            let parts: Vec<&str> = path.split('/').collect();
            for part in &parts[..parts.len() - 1] {
                if !inside.is_empty() {
                    inside.push('/');
                }
                inside.push_str(part);
                let verdict = skipped_dirs
                    .entry(inside.clone())
                    .or_insert_with(|| rules.reason(&inside, part))
                    .clone();
                if let Some(reason) = verdict {
                    if !ignored.iter().any(|i| i.path == rules.prefixed(&inside)) {
                        ignored.push(IgnoredFolder {
                            path: rules.prefixed(&inside),
                            reason,
                        });
                    }
                    left_out = true;
                    break;
                }
            }
            if left_out {
                continue;
            }
            if entry.kind == "commit" {
                gaps.push(PipelineDiagnostic::new(
                    path,
                    "submodule_path",
                    "submodules are not read; files inside were not analyzed",
                ));
                continue;
            }
            if entry.mode == "120000" {
                let last = parts[parts.len() - 1];
                if wanted_file(path) || !last.contains('.') {
                    gaps.push(PipelineDiagnostic::new(
                        path,
                        "linked_path",
                        "symbolic links are not read; asset was skipped",
                    ));
                }
                continue;
            }
            if regular(entry) && is_actions_yaml(path) {
                gaps.push(actions_yaml_gap(path.to_string()));
                continue;
            }
            if !regular(entry) || !wanted_file(path) {
                continue;
            }
            if path.contains('\\')
                || kumosql_core::paths::validate_relative_project_path(path).is_err()
            {
                gaps.push(PipelineDiagnostic::new(
                    path,
                    "path_rejected",
                    "a path that cannot be written safely; asset was skipped",
                ));
                continue;
            }
            if wanted.len() >= MAX_FILES {
                return Err(GitError::TooManyFiles);
            }
            total += entry.size;
            if total > MAX_TOTAL_BYTES as u64 {
                return Err(GitError::TooLarge);
            }
            wanted.push((path.to_string(), entry.oid.clone(), entry.size));
        }
        ignored.sort();
        let files = self.read_blobs(&wanted)?;
        Ok(GitProject {
            commit: commit.to_string(),
            folder: found.label(),
            files,
            gaps,
            ignored,
        })
    }

    fn read_blobs(
        &self,
        wanted: &[(String, String, u64)],
    ) -> Result<BTreeMap<String, Vec<u8>>, GitError> {
        let mut files = BTreeMap::new();
        if wanted.is_empty() {
            return Ok(files);
        }
        let mut child = self
            .command(&["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|_| GitError::Unavailable)?;
        let mut stdin = child.stdin.take().ok_or(GitError::Unreadable)?;
        let stdout = child.stdout.take().ok_or(GitError::Unreadable)?;
        let ids: Vec<String> = wanted.iter().map(|w| w.1.clone()).collect();
        let writer = std::thread::spawn(move || {
            for id in ids {
                if writeln!(stdin, "{id}").is_err() {
                    break;
                }
            }
        });
        let mut reader = BufReader::new(stdout);
        let result = (|| {
            for (path, oid, size) in wanted {
                let mut header = Vec::new();
                let read = reader
                    .by_ref()
                    .take(256)
                    .read_until(b'\n', &mut header)
                    .map_err(|_| GitError::Unreadable)?;
                let header = String::from_utf8_lossy(&header);
                let fields: Vec<&str> = header.split_whitespace().collect();
                if read == 0
                    || fields.len() != 3
                    || fields[0] != oid
                    || fields[1] != "blob"
                    || fields[2].parse::<u64>().ok() != Some(*size)
                {
                    return Err(GitError::Unreadable);
                }
                let mut bytes = Vec::new();
                reader
                    .by_ref()
                    .take(*size)
                    .read_to_end(&mut bytes)
                    .map_err(|_| GitError::Unreadable)?;
                let mut newline = [0u8; 1];
                reader
                    .read_exact(&mut newline)
                    .map_err(|_| GitError::Unreadable)?;
                if bytes.len() as u64 != *size || newline[0] != b'\n' {
                    return Err(GitError::Unreadable);
                }
                files.insert(path.clone(), bytes);
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = child.kill();
        }
        drop(reader);
        let _ = writer.join();
        let _ = child.wait();
        result.map(|()| files)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_revision_that_looks_like_an_option_is_unknown() {
        let repository = Repository {
            anchor: PathBuf::from("."),
            prefix: String::new(),
        };
        for revision in ["", "--help", "-x", "a\nb"] {
            assert_eq!(
                repository.resolve(revision),
                Err(GitError::UnknownRevision(revision.to_string()))
            );
        }
    }
}

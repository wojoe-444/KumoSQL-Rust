//! Opening an explicit local checkout of the upstream repository and verifying it.
//!
//! Nothing is downloaded: the caller passes a path. The checkout is accepted only when its
//! `*.test` files are exactly the manifest's (same names, same SHA-256). When git metadata is present
//! its `HEAD` must be the pin; reading it opens files under `.git` and starts no process. A directory
//! without git metadata (an exported tree) is accepted on the hashes alone and reported as such.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::case::{parse_file, sha256_hex, FixtureFile};
use crate::fbtd::FormatError;
use crate::manifest::{valid_file_name, Manifest};
use crate::pin::{PIN_COMMIT, TESTDATA_DIR};

/// What the checkout says about its revision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Revision {
    /// Git metadata names the pinned commit.
    Pinned,
    /// No git metadata, or it could not be read: only the hashes vouch for the files.
    Unknown { detail: String },
}

/// Why a checkout was refused.
#[derive(Debug)]
pub enum CheckoutError {
    NotFound(PathBuf),
    Io {
        path: PathBuf,
        error: std::io::Error,
    },
    /// Git metadata names another commit.
    WrongRevision {
        found: String,
    },
    /// The files differ from the manifest. Every difference is listed.
    Mismatch(Vec<Mismatch>),
    NotUtf8(String),
    Format {
        file: String,
        error: FormatError,
    },
}

/// One difference between a checkout and the manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Mismatch {
    Missing {
        file: String,
    },
    Unexpected {
        file: String,
    },
    Hash {
        file: String,
        expected: String,
        found: String,
    },
}

impl fmt::Display for CheckoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CheckoutError::NotFound(path) => {
                write!(
                    f,
                    "{} has neither {TESTDATA_DIR}/ nor .test files",
                    path.display()
                )
            }
            CheckoutError::Io { path, error } => write!(f, "{}: {error}", path.display()),
            CheckoutError::WrongRevision { found } => {
                write!(f, "the checkout is at {found}, not the pinned {PIN_COMMIT}")
            }
            CheckoutError::Mismatch(list) => {
                write!(f, "{} file(s) differ from the manifest", list.len())?;
                for m in list.iter().take(10) {
                    match m {
                        Mismatch::Missing { file } => write!(f, "; missing {file}")?,
                        Mismatch::Unexpected { file } => write!(f, "; unexpected {file}")?,
                        Mismatch::Hash { file, .. } => write!(f, "; changed {file}")?,
                    }
                }
                Ok(())
            }
            CheckoutError::NotUtf8(file) => write!(f, "{file} is not UTF-8"),
            CheckoutError::Format { file, error } => write!(f, "{file}: {error}"),
        }
    }
}

impl std::error::Error for CheckoutError {}

/// A located checkout, not yet verified.
#[derive(Clone, Debug)]
pub struct Checkout {
    /// The repository root, when the path given was one.
    pub root: Option<PathBuf>,
    pub testdata: PathBuf,
}

/// A verified, parsed corpus.
#[derive(Clone, Debug, Serialize)]
pub struct Corpus {
    pub testdata: PathBuf,
    pub revision: Revision,
    pub files: Vec<FixtureFile>,
}

impl Checkout {
    /// Accepts the repository root (containing `googlesql/compliance/testdata`) or the testdata
    /// directory itself.
    pub fn open(path: impl AsRef<Path>) -> Result<Checkout, CheckoutError> {
        let path = path.as_ref();
        let nested = path.join(TESTDATA_DIR);
        if nested.is_dir() {
            return Ok(Checkout {
                root: Some(path.to_path_buf()),
                testdata: nested,
            });
        }
        if path.is_dir() && !list_tests(path)?.is_empty() {
            return Ok(Checkout {
                root: None,
                testdata: path.to_path_buf(),
            });
        }
        Err(CheckoutError::NotFound(path.to_path_buf()))
    }

    /// The revision git metadata names, if any. A wrong revision is an error.
    pub fn revision(&self) -> Result<Revision, CheckoutError> {
        let Some(root) = &self.root else {
            return Ok(Revision::Unknown {
                detail: "a testdata directory was given, not a repository root".into(),
            });
        };
        match git_head(root) {
            Ok(Some(head)) if head == PIN_COMMIT => Ok(Revision::Pinned),
            Ok(Some(head)) => Err(CheckoutError::WrongRevision { found: head }),
            Ok(None) => Ok(Revision::Unknown {
                detail: "no .git metadata".into(),
            }),
            Err(detail) => Ok(Revision::Unknown { detail }),
        }
    }

    /// Reads every `.test` file, checks it against the manifest and parses it.
    pub fn verify(&self, manifest: &Manifest) -> Result<Corpus, CheckoutError> {
        let revision = self.revision()?;
        let files = read_verified(&self.testdata, manifest)?;
        let mut parsed = Vec::with_capacity(files.len());
        for (name, text) in files {
            parsed.push(
                parse_file(&name, &text)
                    .map_err(|error| CheckoutError::Format { file: name, error })?,
            );
        }
        Ok(Corpus {
            testdata: self.testdata.clone(),
            revision,
            files: parsed,
        })
    }
}

/// Opens, verifies against the historical manifest and parses a checkout.
pub fn load_checkout(path: impl AsRef<Path>) -> Result<Corpus, CheckoutError> {
    Checkout::open(path)?.verify(&Manifest::historical())
}

fn list_tests(dir: &Path) -> Result<Vec<String>, CheckoutError> {
    let io = |error| CheckoutError::Io {
        path: dir.to_path_buf(),
        error,
    };
    let mut names = Vec::new();
    for entry in fs::read_dir(dir).map_err(io)? {
        let entry = entry.map_err(io)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".test") && entry.path().is_file() {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

/// Reads the `.test` files of `dir` and checks them against `manifest`; returns `(name, text)`.
/// Every file of the manifest must be present and unchanged, and no other `.test` file may be.
pub fn read_verified(
    dir: &Path,
    manifest: &Manifest,
) -> Result<Vec<(String, String)>, CheckoutError> {
    read_against(dir, manifest, true)
}

/// Like [`read_verified`] but for a subset (the offline sample): every `.test` file present must be
/// in the manifest with the same hash; manifest files that are absent are not an error.
pub fn read_subset(
    dir: &Path,
    manifest: &Manifest,
) -> Result<Vec<(String, String)>, CheckoutError> {
    read_against(dir, manifest, false)
}

fn read_against(
    dir: &Path,
    manifest: &Manifest,
    complete: bool,
) -> Result<Vec<(String, String)>, CheckoutError> {
    let names = list_tests(dir)?;
    let mut mismatches = Vec::new();
    let mut out = Vec::new();
    for name in &names {
        let path = dir.join(name);
        let bytes = fs::read(&path).map_err(|error| CheckoutError::Io {
            path: path.clone(),
            error,
        })?;
        match manifest.sha256(name) {
            None => mismatches.push(Mismatch::Unexpected { file: name.clone() }),
            Some(expected) => {
                let found = sha256_hex(&bytes);
                if found != expected {
                    mismatches.push(Mismatch::Hash {
                        file: name.clone(),
                        expected: expected.to_string(),
                        found,
                    });
                    continue;
                }
                if !valid_file_name(name) {
                    mismatches.push(Mismatch::Unexpected { file: name.clone() });
                    continue;
                }
                let text =
                    String::from_utf8(bytes).map_err(|_| CheckoutError::NotUtf8(name.clone()))?;
                out.push((name.clone(), text));
            }
        }
    }
    if complete {
        for (name, _) in manifest.entries() {
            if !names.iter().any(|n| n == name) {
                mismatches.push(Mismatch::Missing {
                    file: name.to_string(),
                });
            }
        }
    }
    if !mismatches.is_empty() {
        return Err(CheckoutError::Mismatch(mismatches));
    }
    Ok(out)
}

/// `HEAD` of a git checkout at `root`, by reading `.git` (a directory, or a file naming one for a
/// worktree). `Ok(None)` when there is no `.git`.
fn git_head(root: &Path) -> Result<Option<String>, String> {
    let dot_git = root.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else if dot_git.is_file() {
        let text = fs::read_to_string(&dot_git).map_err(|e| e.to_string())?;
        let target = text
            .trim()
            .strip_prefix("gitdir:")
            .ok_or("unreadable .git file")?
            .trim();
        let target = Path::new(target);
        if target.is_absolute() {
            target.to_path_buf()
        } else {
            root.join(target)
        }
    } else {
        return Ok(None);
    };
    let head =
        fs::read_to_string(git_dir.join("HEAD")).map_err(|e| format!("reading HEAD: {e}"))?;
    let head = head.trim();
    let Some(reference) = head.strip_prefix("ref:") else {
        return Ok(Some(head.to_string()));
    };
    let reference = reference.trim();
    let common = match fs::read_to_string(git_dir.join("commondir")) {
        Ok(rel) => git_dir.join(rel.trim()),
        Err(_) => git_dir.clone(),
    };
    for dir in [&git_dir, &common] {
        if let Ok(sha) = fs::read_to_string(dir.join(reference)) {
            return Ok(Some(sha.trim().to_string()));
        }
    }
    if let Ok(packed) = fs::read_to_string(common.join("packed-refs")) {
        for line in packed.lines() {
            if let Some((sha, name)) = line.split_once(' ') {
                if name == reference {
                    return Ok(Some(sha.to_string()));
                }
            }
        }
    }
    Err(format!("cannot resolve {reference}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_head_detached_symbolic_and_packed() {
        let dir = tempfile::tempdir().unwrap();
        let git = dir.path().join(".git");
        fs::create_dir_all(git.join("refs/heads")).unwrap();
        fs::write(git.join("HEAD"), format!("{PIN_COMMIT}\n")).unwrap();
        assert_eq!(git_head(dir.path()).unwrap().as_deref(), Some(PIN_COMMIT));
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(git.join("refs/heads/main"), "abc\n").unwrap();
        assert_eq!(git_head(dir.path()).unwrap().as_deref(), Some("abc"));
        fs::remove_file(git.join("refs/heads/main")).unwrap();
        fs::write(
            git.join("packed-refs"),
            "# pack-refs\ndef refs/heads/main\n",
        )
        .unwrap();
        assert_eq!(git_head(dir.path()).unwrap().as_deref(), Some("def"));
        let other = tempfile::tempdir().unwrap();
        assert_eq!(git_head(other.path()).unwrap(), None);
    }
}

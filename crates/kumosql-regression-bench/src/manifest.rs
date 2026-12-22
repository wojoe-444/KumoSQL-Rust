//! The provenance manifest (`fixtures/sources.json`): where each vendored file came from, under which
//! licence, at which revision, its SHA-256, how it was selected and how it was adapted.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::report::Family;

/// One upstream source.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Source {
    /// Short name, also the folder under the family's fixture folder.
    pub id: String,
    pub family: Family,
    /// Upstream repository URL.
    pub repo: String,
    /// The pinned commit (full SHA-1).
    pub commit: String,
    /// SPDX identifier, or a short statement when there is none.
    pub licence: String,
    /// The licence file kept beside the copies, relative to `dir`.
    #[serde(default)]
    pub licence_file: Option<String>,
    /// The upstream folder the copies are taken from (empty: the repository root).
    #[serde(default)]
    pub upstream_root: String,
    /// The fixture folder, relative to `fixtures/`.
    pub dir: String,
    /// How the files were chosen, so the choice can be repeated.
    pub selection: String,
    /// Every change made on the way in; empty when the copies are byte for byte.
    #[serde(default)]
    pub adaptations: Vec<String>,
    /// Vendored file (relative to `dir`) -> SHA-256 of its bytes.
    pub files: BTreeMap<String, String>,
    /// A vendored file whose upstream path differs from its local one -> the upstream path.
    #[serde(default)]
    pub renamed_from: BTreeMap<String, String>,
    /// Hand-written or transcribed files in `dir` that are not upstream copies -> what they are.
    #[serde(default)]
    pub local_files: BTreeMap<String, String>,
}

/// The whole manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub about: String,
    /// When the copies were fetched (ISO date).
    pub fetched: String,
    pub sources: Vec<Source>,
    /// Sources considered and left out, with the reason.
    #[serde(default)]
    pub left_out: BTreeMap<String, String>,
}

/// The crate's fixture folder.
pub fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures")
}

/// Read a JSON file; an error names it.
pub(crate) fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
}

impl Manifest {
    /// Read `fixtures/sources.json`.
    pub fn load() -> Result<Manifest, String> {
        Manifest::load_from(&fixtures_dir().join("sources.json"))
    }

    pub fn load_from(path: &Path) -> Result<Manifest, String> {
        read_json(path)
    }

    pub fn source(&self, id: &str) -> Option<&Source> {
        self.sources.iter().find(|s| s.id == id)
    }

    /// Check every listed file against its SHA-256, and that each source folder holds nothing else
    /// besides its listed local files. Returns one message per problem.
    pub fn verify(&self, root: &Path) -> Vec<String> {
        let mut problems = Vec::new();
        for source in &self.sources {
            let dir = root.join(&source.dir);
            for (file, expected) in &source.files {
                match std::fs::read(dir.join(file)) {
                    Ok(bytes) => {
                        let actual = sha256_hex(&bytes);
                        if &actual != expected {
                            problems.push(format!(
                                "{}/{file}: SHA-256 {actual}, manifest {expected}",
                                source.id
                            ));
                        }
                    }
                    Err(e) => problems.push(format!("{}/{file}: {e}", source.id)),
                }
            }
            if let Some(licence) = &source.licence_file {
                if !source.files.contains_key(licence) {
                    problems.push(format!(
                        "{}: licence file {licence} is not listed",
                        source.id
                    ));
                }
            }
            for found in list_files(&dir) {
                if !source.files.contains_key(&found) && !source.local_files.contains_key(&found) {
                    problems.push(format!("{}/{found}: not in the manifest", source.id));
                }
            }
        }
        problems
    }
}

/// Lower-case hex SHA-256.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Every file under `dir`, relative, with forward slashes, sorted.
pub fn list_files(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(rel) = path.strip_prefix(dir) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    out.sort();
    out
}

//! The recovered historical manifest and per-file split record.
//!
//! * `manifest/testdata.sha256` is the archived `tests/fixtures/googlesql_results/testdata.sha256`,
//!   byte for byte: the SHA-256 of each of the 285 `.test` files at the pin.
//! * `manifest/historical-splits.tsv` records, per file, the split each archived scorer used and how
//!   many cases its fixture held. The types and conformance columns were read from the archived
//!   `googlesql_types/{dev,heldout}.json.gz` and `googlesql_conformance/{dev,heldout}.json.gz`; the
//!   expected-results column applies that scorer's rule (it kept no per-file list).

use std::collections::BTreeMap;
use std::fmt;

use serde::Serialize;

use crate::split::{Scheme, Split};

const HISTORICAL_MANIFEST: &str = include_str!("../manifest/testdata.sha256");
const HISTORICAL_SPLITS: &str = include_str!("../manifest/historical-splits.tsv");

/// A problem in a manifest file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestError {
    pub line: usize,
    pub message: String,
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "manifest line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for ManifestError {}

/// File name to lower-case hex SHA-256.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Manifest {
    files: BTreeMap<String, String>,
}

impl Manifest {
    /// The manifest recovered from the archived repository.
    pub fn historical() -> Manifest {
        Manifest::parse(HISTORICAL_MANIFEST).expect("the checked-in manifest is well formed")
    }

    /// Reads `sha256sum` output (`<64 hex>  <name>.test` per line), strictly: no duplicates, no paths.
    pub fn parse(text: &str) -> Result<Manifest, ManifestError> {
        let mut files = BTreeMap::new();
        for (index, line) in text.lines().enumerate() {
            let line_no = index + 1;
            let fail = |message: String| ManifestError {
                line: line_no,
                message,
            };
            if line.trim().is_empty() {
                continue;
            }
            let (digest, name) = line
                .split_once("  ")
                .ok_or_else(|| fail("expected '<sha256>  <file name>'".into()))?;
            if digest.len() != 64
                || !digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(fail(format!("not a lower-case SHA-256: {digest:?}")));
            }
            if !valid_file_name(name) {
                return Err(fail(format!("not a plain .test file name: {name:?}")));
            }
            if files.insert(name.to_string(), digest.to_string()).is_some() {
                return Err(fail(format!("duplicate entry for {name}")));
            }
        }
        if files.is_empty() {
            return Err(ManifestError {
                line: 0,
                message: "empty manifest".into(),
            });
        }
        Ok(Manifest { files })
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn sha256(&self, name: &str) -> Option<&str> {
        self.files.get(name).map(String::as_str)
    }

    /// `(file name, sha256)` in name order.
    pub fn entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.files.iter().map(|(n, d)| (n.as_str(), d.as_str()))
    }
}

pub(crate) fn valid_file_name(name: &str) -> bool {
    name.ends_with(".test")
        && name.len() > ".test".len()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
        && !name.starts_with('.')
}

/// One file's row of `historical-splits.tsv`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HistoricalFile {
    pub name: String,
    pub sha256: String,
    pub types_split: Split,
    /// Cases the archived type fixture held for the file (its own case definition: queries with one
    /// typed result and no parameters, plus `CREATE TABLE` preparation queries).
    pub types_cases: u32,
    pub conformance_split: Split,
    /// Non-preparation blocks the archived conformance fixture held for the file.
    pub conformance_cases: u32,
    /// `[prepare_database]` blocks the archived conformance fixture held for the file.
    pub conformance_prepare: u32,
    pub expected_results_split: Split,
}

impl HistoricalFile {
    pub fn split(&self, scheme: Scheme) -> Split {
        match scheme {
            Scheme::Types => self.types_split,
            Scheme::Conformance => self.conformance_split,
            Scheme::ExpectedResults => self.expected_results_split,
        }
    }

    pub fn stem(&self) -> &str {
        self.name.strip_suffix(".test").unwrap_or(&self.name)
    }
}

/// The per-file split record.
#[derive(Clone, Debug, Serialize)]
pub struct HistoricalSplits {
    pub files: Vec<HistoricalFile>,
}

impl HistoricalSplits {
    pub fn historical() -> HistoricalSplits {
        HistoricalSplits::parse(HISTORICAL_SPLITS)
            .expect("the checked-in split record is well formed")
    }

    pub fn parse(text: &str) -> Result<HistoricalSplits, ManifestError> {
        let mut files = Vec::new();
        for (index, line) in text.lines().enumerate() {
            let line_no = index + 1;
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            let fail = |message: String| ManifestError {
                line: line_no,
                message,
            };
            let cols: Vec<&str> = line.split('\t').collect();
            if cols.len() != 8 {
                return Err(fail(format!(
                    "expected 8 tab-separated columns, found {}",
                    cols.len()
                )));
            }
            let split =
                |text: &str| Split::parse(text).ok_or_else(|| fail(format!("bad split {text:?}")));
            let count = |text: &str| {
                text.parse::<u32>()
                    .map_err(|_| fail(format!("bad count {text:?}")))
            };
            files.push(HistoricalFile {
                name: cols[0].to_string(),
                sha256: cols[1].to_string(),
                types_split: split(cols[2])?,
                types_cases: count(cols[3])?,
                conformance_split: split(cols[4])?,
                conformance_cases: count(cols[5])?,
                conformance_prepare: count(cols[6])?,
                expected_results_split: split(cols[7])?,
            });
        }
        Ok(HistoricalSplits { files })
    }

    pub fn get(&self, name: &str) -> Option<&HistoricalFile> {
        self.files.iter().find(|f| f.name == name)
    }

    /// Files per split for a scheme.
    pub fn file_counts(&self, scheme: Scheme) -> BTreeMap<Split, usize> {
        let mut out = BTreeMap::new();
        for file in &self.files {
            *out.entry(file.split(scheme)).or_insert(0) += 1;
        }
        out
    }
}

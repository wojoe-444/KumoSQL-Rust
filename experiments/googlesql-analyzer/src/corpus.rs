//! The pin, the shared synthetic catalog and the cases.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pin {
    pub analyzer: Analyzer,
    pub common_flags: Vec<String>,
    pub profiles: Vec<Profile>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Analyzer {
    pub project: String,
    pub release: String,
    pub commit: String,
    pub asset: String,
    pub url: String,
    pub sha256: String,
    pub bytes: u64,
    pub licence: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    pub primary: bool,
    pub description: String,
    pub flags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Catalog {
    pub tables: Vec<Table>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Table {
    pub name: String,
    pub columns: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cases {
    pub cases: Vec<Case>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Case {
    pub id: String,
    pub group: String,
    pub sql: String,
    /// `configuration` or `planted`: a control whose disagreement is expected.
    #[serde(default)]
    pub control: Option<String>,
    /// KumoSQL-only column types (the planted control): table -> column -> type text.
    #[serde(default)]
    pub rust_catalog_override: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(default)]
    pub note: Option<String>,
}

/// The experiment directory (where this crate's Cargo.toml is).
pub fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> T {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("cannot parse {}: {e}", path.display()))
}

pub fn load_pin() -> Pin {
    read_json(&root().join("pin.json"))
}

pub fn load_catalog() -> Catalog {
    read_json(&root().join("corpus/catalog.json"))
}

pub fn load_cases() -> Vec<Case> {
    let cases: Cases = read_json(&root().join("corpus/cases.json"));
    let mut seen = std::collections::BTreeSet::new();
    for c in &cases.cases {
        assert!(seen.insert(c.id.clone()), "duplicate case id {}", c.id);
        assert!(!c.sql.contains(';'), "case {} contains a semicolon", c.id);
    }
    cases.cases
}

/// SHA-256 of a file, lower-case hex.
pub fn file_sha256(path: &Path) -> std::io::Result<String> {
    let bytes = std::fs::read(path)?;
    Ok(hex(&Sha256::digest(&bytes)))
}

pub fn text_sha256(text: &str) -> String {
    hex(&Sha256::digest(text.as_bytes()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl Catalog {
    /// The catalog as GoogleSQL DDL, one statement per line.
    pub fn ddl(&self) -> String {
        self.tables
            .iter()
            .map(|t| {
                let cols: Vec<String> = t
                    .columns
                    .iter()
                    .map(|(c, ty)| format!("{c} {ty}"))
                    .collect();
                format!("CREATE TEMP TABLE {} ({});\n", t.name, cols.join(", "))
            })
            .collect()
    }
}

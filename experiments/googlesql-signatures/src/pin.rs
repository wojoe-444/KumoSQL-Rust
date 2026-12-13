//! `pin.json`: the upstream revisions, the input files with their hashes, and the sample.

use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Deserialize)]
pub struct PinFile {
    pub repository: String,
    pub licence: String,
    pub pins: Vec<Pin>,
    pub functions: Vec<WantedFunction>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Pin {
    pub name: String,
    pub release: Option<String>,
    pub commit: String,
    /// Where the generated table for this pin is committed, relative to the crate.
    pub generated: String,
    /// `(path, sha256, bytes)`.
    pub files: Vec<(String, String, u64)>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WantedFunction {
    pub name: String,
    #[allow(dead_code)]
    pub why: String,
    /// Which registration to take when the name is registered more than once.
    pub occurrence: Option<usize>,
    pub condition: Option<String>,
}

pub fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

pub fn load() -> Result<PinFile, String> {
    let path = crate_dir().join("pin.json");
    let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("pin.json: {e}"))
}

impl PinFile {
    pub fn pin(&self, name: &str) -> Result<&Pin, String> {
        self.pins
            .iter()
            .find(|p| p.name == name)
            .ok_or_else(|| format!("no pin named `{name}` in pin.json"))
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Reads every input of `pin` from `checkout`, refusing a missing, changed or CRLF-converted file.
pub fn read_inputs(pin: &Pin, checkout: &Path) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    for (path, sha, bytes) in &pin.files {
        let full = checkout.join(path);
        let data = fs::read(&full).map_err(|e| format!("{}: {e}", full.display()))?;
        let got = sha256_hex(&data);
        if got != *sha || data.len() as u64 != *bytes {
            return Err(format!(
                "{path}: expected sha256 {sha} ({bytes} bytes) for pin {}, found {got} ({} bytes). \
                 Check the checkout's commit and that Git did not convert line endings.",
                pin.name,
                data.len()
            ));
        }
        let text = String::from_utf8(data).map_err(|_| format!("{path}: not UTF-8"))?;
        out.push((path.clone(), text));
    }
    Ok(out)
}

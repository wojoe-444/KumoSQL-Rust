//! Development experiment: compare KumoSQL's static analysis with a pinned local GoogleSQL
//! analyzer on a synthetic corpus. See README.md.

pub mod compare;
pub mod corpus;
pub mod facts;
pub mod gsql;
pub mod record;
pub mod report;
pub mod rust_side;
pub mod types;

use std::path::{Path, PathBuf};

use compare::{Report, Triage};
use record::{Recording, Timing};

pub const RECORDING: &str = "recorded/googlesql-2026.12.2.json";
/// Keep the published naming convention without overwriting custom recording names.
pub fn timing_path(recording: &Path) -> PathBuf {
    if let Some(suffix) = recording
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_prefix("googlesql-"))
    {
        return recording.with_file_name(format!("timing-{suffix}"));
    }
    let mut path = recording.as_os_str().to_owned();
    path.push(".timing.json");
    path.into()
}

fn read<T: for<'de> serde::Deserialize<'de>>(path: &Path) -> Result<T, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("cannot parse {}: {e}", path.display()))
}

/// Hashes of the corpus files with LF line ends, as `record` stores them.
pub fn corpus_hashes() -> (String, String) {
    let root = corpus::root();
    let h = |p: &str| {
        let text = std::fs::read_to_string(root.join(p)).expect("corpus file");
        corpus::text_sha256(&text.replace("\r\n", "\n"))
    };
    (h("corpus/catalog.json"), h("corpus/cases.json"))
}

/// The offline comparison against the committed recording.
pub fn offline_report(recording: &Path) -> Result<(Report, Option<Timing>), String> {
    let root = corpus::root();
    let timing_file = timing_path(recording);
    let recording: Recording = read(recording)?;
    let triage: Triage = read(&root.join("triage.json"))?;
    let timing: Option<Timing> = if timing_file.exists() {
        Some(read(&timing_file)?)
    } else {
        None
    };
    let report = compare::compare(
        &corpus::load_pin(),
        &corpus::load_catalog(),
        &corpus::load_cases(),
        &recording,
        &triage,
        corpus_hashes(),
    );
    Ok((report, timing))
}

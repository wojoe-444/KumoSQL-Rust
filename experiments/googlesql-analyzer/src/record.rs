//! The live step: run the pinned GoogleSQL analyzer over the corpus and record its raw output.
//!
//! This is the only part that starts a foreign program. It reads only the local binary, the
//! corpus and the generated input files under `.cache/run/`, and writes the recording it is given.
//! It uses no network.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::corpus::{file_sha256, text_sha256, Analyzer, Case, Catalog, Pin, Profile};
use crate::gsql::{marker_index, parse_blocks_raw, Block, MARKER_PREFIX};

/// One profile's recorded results.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileRecord {
    pub flags: Vec<String>,
    /// Case id -> raw analyzer output for that case's statement.
    pub cases: BTreeMap<String, CaseRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CaseRecord {
    /// The statement's raw output block (a resolved AST or one `ERROR:` line).
    pub output: String,
    /// The 1-based line of the case's first SQL line in the input file it was analyzed in.
    pub first_line: u32,
    /// `batch` or `single` (re-run alone because the batch output could not be attributed).
    pub run: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Recording {
    pub analyzer: Analyzer,
    /// Where the binary ran (`wsl:<distro>` or `native`).
    pub host: String,
    pub catalog_sha256: String,
    pub cases_sha256: String,
    pub common_flags: Vec<String>,
    pub profiles: BTreeMap<String, ProfileRecord>,
}

/// Run-time measurements, kept apart so the recording itself is reproducible.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Timing {
    pub host: String,
    pub runs: Vec<TimedRun>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimedRun {
    pub profile: String,
    pub what: String,
    pub statements: usize,
    pub millis: u128,
}

/// How to start the analyzer.
pub struct Launcher {
    pub binary: PathBuf,
    /// On Windows, the WSL distribution that runs the Linux binary.
    pub wsl: Option<String>,
}

impl Launcher {
    pub fn host(&self) -> String {
        match &self.wsl {
            Some(d) => format!("wsl:{d}"),
            None => "native".into(),
        }
    }

    fn path_arg(&self, path: &Path) -> String {
        if self.wsl.is_none() {
            return path.display().to_string();
        }
        let text = path.display().to_string().replace('\\', "/");
        let b = text.as_bytes();
        if b.len() > 2 && b[1] == b':' {
            format!("/mnt/{}{}", (b[0] as char).to_ascii_lowercase(), &text[2..])
        } else {
            text
        }
    }

    /// Run the analyzer on one input file; stdout only (the tool writes results and errors
    /// there).
    pub fn run(&self, flags: &[String], sql_file: &Path) -> Result<String, String> {
        let mut cmd = match &self.wsl {
            Some(distro) => {
                let mut c = Command::new("wsl");
                c.args(["-d", distro, "--cd", "/tmp", "--"])
                    .arg(self.path_arg(&self.binary));
                c
            }
            None => Command::new(&self.binary),
        };
        cmd.args(flags)
            .arg(format!("--sql_file={}", self.path_arg(sql_file)));
        let out = cmd
            .output()
            .map_err(|e| format!("cannot start the analyzer: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "the analyzer exited with {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
                    .lines()
                    .last()
                    .unwrap_or("")
            ));
        }
        String::from_utf8(out.stdout).map_err(|_| "the analyzer printed non-UTF-8 output".into())
    }
}

/// The batch input: the catalog DDL, then for each case a marker query and the case.
fn batch_input(catalog: &Catalog, cases: &[&Case]) -> (String, Vec<u32>) {
    let mut text = catalog.ddl();
    let mut first_lines = Vec::new();
    for (i, case) in cases.iter().enumerate() {
        text.push_str(&format!("SELECT '{MARKER_PREFIX}{i}' AS kumosql_marker;\n"));
        first_lines.push(text.lines().count() as u32 + 1);
        text.push_str(&case.sql);
        text.push_str(";\n");
    }
    (text, first_lines)
}

fn raw_blocks(stdout: &str) -> Vec<(Block, String)> {
    parse_blocks_raw(stdout)
}

/// Analyze every case under one profile. Cases whose output cannot be attributed in the batch
/// are re-run alone.
pub fn record_profile(
    launcher: &Launcher,
    pin: &Pin,
    profile: &Profile,
    catalog: &Catalog,
    cases: &[Case],
    work: &Path,
    timing: &mut Timing,
) -> Result<ProfileRecord, String> {
    let flags: Vec<String> = pin
        .common_flags
        .iter()
        .chain(&profile.flags)
        .cloned()
        .collect();
    let refs: Vec<&Case> = cases.iter().collect();
    let (input, first_lines) = batch_input(catalog, &refs);
    let path = work.join(format!("{}-batch.sql", profile.name));
    std::fs::write(&path, &input).map_err(|e| e.to_string())?;
    let start = Instant::now();
    let stdout = launcher.run(&flags, &path)?;
    timing.runs.push(TimedRun {
        profile: profile.name.clone(),
        what: "batch".into(),
        statements: catalog.tables.len() + 2 * cases.len(),
        millis: start.elapsed().as_millis(),
    });
    let blocks = raw_blocks(&stdout);
    let ddl = catalog.tables.len();
    if blocks.len() < 2 * ddl
        || blocks[..ddl * 2]
            .iter()
            .any(|(b, _)| matches!(b, Block::Error { .. }))
    {
        return Err(format!(
            "profile {}: the catalog DDL was not accepted",
            profile.name
        ));
    }
    // Attribute: marker i, then exactly one block, then marker i+1 (or the end).
    let rest = &blocks[ddl * 2..];
    let mut by_case: BTreeMap<usize, Vec<&(Block, String)>> = BTreeMap::new();
    let mut current: Option<usize> = None;
    for item in rest {
        if let Block::Tree(t) = &item.0 {
            if let Some(i) = marker_index(t) {
                current = Some(i);
                by_case.entry(i).or_default();
                continue;
            }
        }
        if let Some(i) = current {
            by_case.entry(i).or_default().push(item);
        }
    }
    let mut record = ProfileRecord {
        flags: flags.clone(),
        cases: BTreeMap::new(),
    };
    for (i, case) in cases.iter().enumerate() {
        let attributed = by_case
            .get(&i)
            .filter(|v| v.len() == 1)
            .map(|v| v[0].1.clone());
        let (output, first_line, run) = match attributed {
            Some(output) => (output, first_lines[i], "batch"),
            None => {
                let single = work.join(format!("{}-single.sql", profile.name));
                let text = format!("{}{};\n", catalog.ddl(), case.sql);
                std::fs::write(&single, &text).map_err(|e| e.to_string())?;
                let start = Instant::now();
                let stdout = launcher.run(&flags, &single)?;
                timing.runs.push(TimedRun {
                    profile: profile.name.clone(),
                    what: format!("single {}", case.id),
                    statements: catalog.tables.len() + 1,
                    millis: start.elapsed().as_millis(),
                });
                let blocks = raw_blocks(&stdout);
                let last = blocks
                    .last()
                    .map(|(_, raw)| raw.clone())
                    .ok_or_else(|| format!("no output for {}", case.id))?;
                (last, catalog.tables.len() as u32 + 1, "single")
            }
        };
        record.cases.insert(
            case.id.clone(),
            CaseRecord {
                output,
                first_line,
                run: run.into(),
            },
        );
    }
    Ok(record)
}

pub fn record_all(
    launcher: &Launcher,
    pin: &Pin,
    catalog: &Catalog,
    cases: &[Case],
    work: &Path,
) -> Result<(Recording, Timing), String> {
    let actual =
        file_sha256(&launcher.binary).map_err(|e| format!("cannot read the binary: {e}"))?;
    if actual != pin.analyzer.sha256 {
        return Err(format!(
            "the binary's SHA-256 is {actual}, not the pinned {}",
            pin.analyzer.sha256
        ));
    }
    std::fs::create_dir_all(work).map_err(|e| e.to_string())?;
    let mut timing = Timing {
        host: launcher.host(),
        runs: Vec::new(),
    };
    let mut profiles = BTreeMap::new();
    for profile in &pin.profiles {
        let rec = record_profile(launcher, pin, profile, catalog, cases, work, &mut timing)?;
        profiles.insert(profile.name.clone(), rec);
    }
    let catalog_text = std::fs::read_to_string(crate::corpus::root().join("corpus/catalog.json"))
        .map_err(|e| e.to_string())?;
    let cases_text = std::fs::read_to_string(crate::corpus::root().join("corpus/cases.json"))
        .map_err(|e| e.to_string())?;
    Ok((
        Recording {
            analyzer: pin.analyzer.clone(),
            host: launcher.host(),
            catalog_sha256: text_sha256(&catalog_text.replace("\r\n", "\n")),
            cases_sha256: text_sha256(&cases_text.replace("\r\n", "\n")),
            common_flags: pin.common_flags.clone(),
            profiles,
        },
        timing,
    ))
}

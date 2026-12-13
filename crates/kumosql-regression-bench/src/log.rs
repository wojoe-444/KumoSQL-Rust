//! One JSON array per completed case. Free-form details can contain SQL or values, so the log
//! retains IDs, outcomes and evidence labels only. Resume with the same inputs and settings.

use std::collections::BTreeSet;
use std::io::{BufRead, Write};
use std::path::Path;

use crate::report::{CheckRecord, Report};

/// The newline commits the entire case, including its last check. Read bytes so a write
/// interrupted in the middle of a UTF-8 character can also be recovered.
pub fn read(path: &Path) -> Result<Report, String> {
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Report::default()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let mut reader = std::io::BufReader::new(file);
    let mut report = Report::default();
    let mut line = Vec::new();
    for i in 1.. {
        line.clear();
        reader
            .read_until(b'\n', &mut line)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if !line.ends_with(b"\n") {
            break;
        }
        // A raw tab cannot occur in the compact JSON produced by append.
        if line.ends_with(b"\t\n") {
            continue;
        }
        let records: Vec<CheckRecord> = serde_json::from_slice(&line)
            .map_err(|e| format!("{} line {i}: {e}", path.display()))?;
        validate(&records)?;
        report.records.extend(records);
    }
    Ok(report)
}

/// Case IDs with records in `report`. A case's records are written together, so a listed case is
/// complete.
pub fn done(report: &Report) -> BTreeSet<String> {
    report.records.iter().map(|r| r.case.clone()).collect()
}

fn last_byte(path: &Path) -> Option<u8> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    file.seek(SeekFrom::End(-1)).ok()?;
    let mut byte = [0u8; 1];
    file.read_exact(&mut byte).ok()?;
    Some(byte[0])
}

fn validate(records: &[CheckRecord]) -> Result<(), String> {
    let first = records.first().ok_or("empty case in log")?;
    if records
        .iter()
        .any(|r| r.case != first.case || r.family != first.family || r.split != first.split)
    {
        return Err("mixed cases in log entry".into());
    }
    Ok(())
}

/// Append a case in one line. Mark any partial tail as abandoned without truncating the file.
pub fn append(path: &Path, records: &[CheckRecord]) -> Result<(), String> {
    validate(records)?;
    let mut public = records.to_vec();
    for r in &mut public {
        r.detail.clear();
    }
    let torn = last_byte(path).is_some_and(|b| b != b'\n');
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut text = String::new();
    if torn {
        text.push_str("\t\n");
    }
    text.push_str(&serde_json::to_string(&public).map_err(|e| e.to_string())?);
    text.push('\n');
    file.write_all(text.as_bytes())
        .and_then(|_| file.flush())
        .map_err(|e| format!("{}: {e}", path.display()))
}

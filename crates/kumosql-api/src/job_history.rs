//! The table reads that a job history export records, for the commands that take `--jobs`.
//!
//! The rows are read from the local file the caller names and nothing else. Errors name the file
//! and never a row: a row may hold SQL or a principal.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use kumosql_pipeline::pipeline::split_reference;
use kumosql_pipeline::{ObservedRead, Pipeline};
use kumosql_refactor::costs::{read_job_records, ObservedJob};
use kumosql_sql::scripts::{expand_script_jobs, is_temporary_reference};
use serde::Serialize;
use serde_json::Value;

use crate::parity_analysis::{bad_input, time_window};
use crate::{display_name, require_file, CliError};

/// The job history of a cost or usage report.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct JobHistory {
    /// The exports (JSON, JSON lines or CSV), read as one history: a job that two files hold
    /// counts once.
    pub files: Vec<PathBuf>,
    /// Only the jobs created at or after this time (a date or a timestamp).
    pub from: Option<String>,
    /// Only the jobs created before this time.
    pub to: Option<String>,
}

impl From<PathBuf> for JobHistory {
    fn from(file: PathBuf) -> Self {
        JobHistory {
            files: vec![file],
            ..JobHistory::default()
        }
    }
}

impl From<&Path> for JobHistory {
    fn from(file: &Path) -> Self {
        file.to_path_buf().into()
    }
}

impl JobHistory {
    /// The rows of the history, in the order of the files.
    pub(crate) fn records(&self) -> Result<Vec<Value>, CliError> {
        let (from, to) = time_window(self.from.as_deref(), self.to.as_deref())?;
        let mut rows = Vec::new();
        let mut seen = BTreeSet::new();
        for path in &self.files {
            require_file(path, "--jobs file")?;
            // The row that failed may hold SQL or a principal, so its text stays out of the message.
            let read = read_job_records(path).map_err(|_| {
                bad_input(format!(
                    "--jobs {} is not a job history (JSON, JSON lines or CSV)",
                    display_name(path)
                ))
            })?;
            let mut here = BTreeSet::new();
            for row in read {
                let job = ObservedJob::from_record(&row);
                if from.is_some() || to.is_some() {
                    let Some(created) = &job.creation_time else {
                        return Err(bad_input(format!(
                            "--from and --to need the creation_time of every job; --jobs {} has a job without one",
                            display_name(path)
                        )));
                    };
                    if from.as_ref().is_some_and(|t| created < t)
                        || to.as_ref().is_some_and(|t| created >= t)
                    {
                        continue;
                    }
                }
                if !job.job_id.is_empty() {
                    let id = (job.project, job.location, job.job_id);
                    if seen.contains(&id) {
                        continue;
                    }
                    here.insert(id);
                }
                rows.push(row);
            }
            seen.append(&mut here);
        }
        Ok(rows)
    }
}

/// The reads recorded in job history exports.
pub(crate) fn job_reads(paths: &[PathBuf]) -> Result<Vec<ObservedRead>, CliError> {
    let mut reads = Vec::new();
    for path in paths {
        require_file(path, "jobs file")?;
        reads.extend(file_reads(path).ok_or_else(|| {
            bad_input(format!(
                "the jobs file {} could not be read as job history records",
                display_name(path)
            ))
        })?);
    }
    Ok(reads)
}

/// The reads of an input that may also be a manifest or a job folder. Those record no reads, so
/// they give none, and neither does a history without the tables its jobs read.
pub(crate) fn recorded_reads(path: &Path) -> Vec<ObservedRead> {
    let mut reads = if path.is_file() {
        file_reads(path).unwrap_or_default()
    } else {
        Vec::new()
    };
    reads.retain(|read| !read.referenced_tables.is_empty());
    reads
}

/// Every job of a history file, or `None` when the file is not a job history.
pub(crate) fn file_reads(path: &Path) -> Option<Vec<ObservedRead>> {
    let rows = read_job_records(path).ok()?;
    if !rows.iter().all(Value::is_object) {
        return None;
    }
    script_reads(&rows)
}

/// The rows with script jobs reduced to the tables they read and wrote.
///
/// The expansion leaves out a statement whose temporary table no later statement reads. What such
/// a statement read stays as a read without a destination, so no reader is lost.
fn script_reads(rows: &[Value]) -> Option<Vec<ObservedRead>> {
    let (expanded, _) = expand_script_jobs(rows);
    let mut kept: BTreeSet<(String, String)> = BTreeSet::new();
    let mut reads = Vec::new();
    for row in &expanded {
        let read = ObservedRead::from_json(row).ok()?;
        for table in &read.referenced_tables {
            kept.insert((script_of(row), folded(table)));
        }
        reads.push(read);
    }
    for row in rows {
        let mut read = ObservedRead::from_json(row).ok()?;
        let script = script_of(row);
        read.referenced_tables.retain(|table| {
            !is_temporary_reference(&Value::String(table.clone()))
                && kept.insert((script.clone(), folded(table)))
        });
        if !read.referenced_tables.is_empty() {
            read.destination = None;
            reads.push(read);
        }
    }
    Some(reads)
}

/// The job a row belongs to: its parent script, or itself. A table that a script's text writes has
/// the job id with `#` and a number.
fn script_of(row: &Value) -> String {
    let text = |key: &str| row[key].as_str().filter(|id| !id.is_empty());
    let id = text("parent_job_id").or_else(|| text("job_id"));
    let id = id.unwrap_or_default();
    id.split('#').next().unwrap_or_default().to_string()
}

fn folded(table: &str) -> String {
    split_reference(table).join(".").to_lowercase()
}

/// Forget the hidden tables that BigQuery writes query results to. Such a job reads tables and
/// builds none.
pub(crate) fn forget_result_tables(reads: &mut [ObservedRead]) {
    for read in reads {
        let hidden = read.destination.as_deref().is_some_and(|table| {
            let parts = split_reference(table);
            parts.len() > 1 && parts[parts.len() - 2].starts_with('_')
        });
        if hidden {
            read.destination = None;
        }
    }
}

/// A table that jobs of the history read without writing a table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueriedTable {
    pub table: String,
    /// How many jobs read it that way.
    pub jobs: usize,
}

/// The jobs without a destination table that read one of `tables`.
pub(crate) fn queried_tables(
    pipeline: &Pipeline,
    reads: &[ObservedRead],
    tables: &BTreeSet<String>,
) -> Vec<QueriedTable> {
    let wanted: BTreeMap<String, &String> = tables.iter().map(|t| (t.to_lowercase(), t)).collect();
    let mut jobs: BTreeMap<&String, BTreeSet<String>> = BTreeMap::new();
    for (row, read) in reads.iter().enumerate() {
        if read.destination.is_some() {
            continue;
        }
        let job = match read.job_id.as_str() {
            "" => format!("row:{row}"),
            id => id.to_string(),
        };
        for reference in &read.referenced_tables {
            let key = pipeline.resolve_observed(reference);
            let key = key.unwrap_or_else(|| split_reference(reference).join("."));
            if let Some(table) = wanted.get(&key.to_lowercase()) {
                jobs.entry(*table).or_default().insert(job.clone());
            }
        }
    }
    jobs.into_iter()
        .map(|(table, jobs)| QueriedTable {
            table: table.clone(),
            jobs: jobs.len(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn edges(reads: &[ObservedRead]) -> Vec<(Option<&str>, Vec<&str>)> {
        reads
            .iter()
            .map(|r| {
                let read = r.referenced_tables.iter().map(String::as_str).collect();
                (r.destination.as_deref(), read)
            })
            .collect()
    }

    #[test]
    fn a_script_is_read_through_its_temporary_tables() {
        let child = |id: &str, time: &str, reads: &[&str], to: &str| {
            json!({"job_id": id, "parent_job_id": "script", "creation_time": time,
                "referenced_tables": reads, "destination_table": to})
        };
        let rows = [
            json!({"job_id": "script", "statement_type": "SCRIPT",
                "referenced_tables": ["p.d.orders", "p.d.unused", "p.d.gone"]}),
            child("a", "1", &["p.d.orders"], "p._script1.staged"),
            child("b", "2", &["p.d.unused"], "p._script1.idle"),
            child("c", "3", &["p._script1.staged"], "p.d.daily"),
            json!({"job_id": "query", "referenced_tables": ["p.d.daily"],
                "destination_table": "p._anon.r1"}),
        ];
        let mut reads = script_reads(&rows).unwrap();
        // what the script's lost statements read is kept, once each
        assert_eq!(
            edges(&reads),
            [
                (Some("p.d.daily"), vec!["p.d.orders"]),
                (Some("p._anon.r1"), vec!["p.d.daily"]),
                (None, vec!["p.d.unused", "p.d.gone"]),
            ]
        );
        forget_result_tables(&mut reads);
        assert_eq!(reads[1].destination, None);
        assert_eq!(reads[0].destination.as_deref(), Some("p.d.daily"));
    }
}

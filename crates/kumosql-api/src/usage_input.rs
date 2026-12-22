//! `kumosql usage` and the one reader of every `--usage` file.
//!
//! A usage file is read into [`ConsumerUsage`] (the `kumosql/usage/v1` format): a consumer export
//! in any accepted form, a Tableau workbook or notebook scanned in place, or a flat table usage
//! file (which becomes unattributed readers). The commands that take usage use it like this:
//!
//! * `change-report` and `impact` list the consumers a change reaches;
//! * `untangle` rolls the readers up as table counters ([`usage_table`]);
//! * `reduce` keeps every table a consumer reads ([`tables_read`]).
//!
//! Only the files the caller names are read, and nothing is written.

use std::path::{Path, PathBuf};

use kumosql_analysis::untangle::UsageTable;
use kumosql_refactor::consumer_usage::{self, Consumer, ConsumerRead, ConsumerUsage, UNATTRIBUTED};
use serde::Serialize;
use serde_json::Value;

use crate::{display_name, require_file, AssetKind, CliError, Command, Envelope, ErrorKind};

/// The body of a `kumosql/usage/v1` document.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsageOutput {
    /// The files read, by name, in the order given.
    pub sources: Vec<String>,
    /// One entry per consumer, sorted by type and name.
    pub consumers: Vec<Value>,
    /// How many rows were read and why some were left out.
    pub rows: Value,
}

fn bad_input(message: impl Into<String>) -> CliError {
    CliError::new(ErrorKind::BadInput, message)
}

/// The kind of workbook or notebook a path names, when it is one.
fn asset_kind(path: &Path) -> Option<AssetKind> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "twb" | "twbx" => Some(AssetKind::Tableau),
        "ipynb" => Some(AssetKind::Notebook),
        _ => None,
    }
}

/// A flat table usage file as unattributed readers: its `query_count` is their frequency.
fn from_table_usage(table: UsageTable) -> ConsumerUsage {
    let reads: Vec<ConsumerRead> = table
        .rows
        .iter()
        .map(|row| ConsumerRead {
            table: row.table.clone(),
            columns: None,
            last_seen: None,
            frequency: (row.query_count > 0).then_some(row.query_count),
        })
        .collect();
    ConsumerUsage {
        rows_read: table.rows.len(),
        consumers: vec![Consumer {
            name: UNATTRIBUTED.to_string(),
            kind: "other".to_string(),
            reads,
        }],
        skipped: Default::default(),
    }
}

fn parse_failed(path: &Path, error: impl std::fmt::Display) -> CliError {
    bad_input(format!(
        "the usage file {} could not be read: {error}",
        display_name(path)
    ))
}

/// One usage file in the unified format. The rows it leaves out go into the report of the run
/// ([`note_skipped`]).
pub fn load_usage_file(path: &Path) -> Result<ConsumerUsage, CliError> {
    let usage = read_usage_file(path)?;
    note_skipped(path, &usage);
    Ok(usage)
}

/// Keep how many rows of `path` were left out, and why, for the report of this run: a report that
/// lists the readers of a table must not hide that it could not read some. `kumosql usage` prints
/// the same counts as `rows.skipped`.
pub(crate) fn note_skipped(path: &Path, usage: &ConsumerUsage) {
    crate::project_scan::note_usage_skipped(path, &usage.skipped);
}

fn read_usage_file(path: &Path) -> Result<ConsumerUsage, CliError> {
    require_file(path, "usage file")?;
    if let Some(kind) = asset_kind(path) {
        let scanned = crate::scan_assets(kind, path)?;
        let text = serde_json::to_string(&scanned)
            .map_err(|_| CliError::internal("the scan could not be read back"))?;
        return consumer_usage::parse(&text)
            .map_err(|e| parse_failed(path, e))?
            .ok_or_else(|| CliError::internal("the scan is not a usage export"));
    }
    let text = crate::reduce_keep::read_text(path, "usage file")?;
    if let Some(usage) = consumer_usage::parse(&text).map_err(|e| parse_failed(path, e))? {
        return Ok(usage);
    }
    UsageTable::parse(&text)
        .map(from_table_usage)
        .map_err(|e| parse_failed(path, e))
}

/// Several usage files as one: readers of the same table add up.
pub fn load_usage(paths: &[PathBuf]) -> Result<ConsumerUsage, CliError> {
    let mut all = ConsumerUsage::default();
    for path in paths {
        all.merge(load_usage_file(path)?);
    }
    Ok(all)
}

/// Like [`load_usage`], or `None` when no file is named.
pub fn load_usage_opt(paths: &[PathBuf]) -> Result<Option<ConsumerUsage>, CliError> {
    if paths.is_empty() {
        return Ok(None);
    }
    load_usage(paths).map(Some)
}

/// A usage file as the table counters `untangle` rolls up. A consumer export counts each reader's
/// frequency (1 when it has none) as report views for workbooks and notebooks, dashboard views for
/// dashboards and queries for everything else.
pub fn usage_table(path: &Path) -> Result<UsageTable, CliError> {
    require_file(path, "usage file")?;
    if asset_kind(path).is_none() {
        let text = crate::reduce_keep::read_text(path, "usage file")?;
        if consumer_usage::parse(&text)
            .map_err(|e| parse_failed(path, e))?
            .is_none()
        {
            return UsageTable::parse(&text).map_err(|e| parse_failed(path, e));
        }
    }
    let usage = load_usage_file(path)?;
    let mut table = UsageTable::default();
    for consumer in &usage.consumers {
        for read in &consumer.reads {
            let views = read.frequency.unwrap_or(1);
            let mut row = kumosql_analysis::untangle::UsageRow {
                table: read.table.clone(),
                ..Default::default()
            };
            match consumer.kind.as_str() {
                "bi_workbook" | "notebook" => row.report_views = views,
                "dashboard" => row.dashboard_views = views,
                _ => row.query_count = views,
            }
            table.rows.push(row);
        }
    }
    Ok(table)
}

/// `kumosql usage <FILE>...`: read usage exports and print them as one `kumosql/usage/v1`
/// document.
pub fn usage(files: &[PathBuf]) -> Result<Envelope<UsageOutput>, CliError> {
    if files.is_empty() {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "name at least one usage file",
        ));
    }
    let mut all = ConsumerUsage::default();
    for file in files {
        all.merge(read_usage_file(file)?);
    }
    let mut body = all.to_json();
    Ok(Envelope::new(
        Command::Usage,
        UsageOutput {
            sources: files.iter().map(|f| display_name(f)).collect(),
            consumers: body["consumers"]
                .take()
                .as_array()
                .cloned()
                .unwrap_or_default(),
            rows: body["rows"].take(),
        },
    ))
}

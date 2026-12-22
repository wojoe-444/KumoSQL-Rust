//! What a saved job history says about a project: how its tables are read (`table-usage`), what
//! runs against it and how often (`workload`), and what deployed changes saved
//! (`measured-savings`).
//!
//! The history is a file; nothing asks a warehouse. Query text, job ids and the people who ran
//! jobs stay out of the reports: readers are counted.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use kumosql_analysis::baseline::GateResult;
use kumosql_pipeline::Pipeline;
use kumosql_refactor::backtest::{self, Change, MeasuredSaving};
use kumosql_refactor::costs::{
    is_temporary, jobs_from_records, read_job_records, resolve_observed, ObservedJob, Resolution,
};
use kumosql_refactor::observed_usage::observed_usage;
use kumosql_refactor::savings::CostWindow;
use kumosql_refactor::workload;
use serde::Serialize;
use serde_json::Value;

use crate::parity_analysis::{bad_args, bad_input};
use crate::project_reports::{document, known_table, ProjectReportOutput, ProjectSource};
use crate::{display_name, require_file, CliError, Command, Envelope, FloatArg};

type ProjectResult<T> = Result<Envelope<ProjectReportOutput<T>>, CliError>;

/// The rows of a job history file.
fn records(path: &Path) -> Result<Vec<Value>, CliError> {
    require_file(path, "--jobs file")?;
    // The row that failed may hold SQL or a principal, so its text stays out of the message.
    read_job_records(path).map_err(|_| {
        bad_input(format!(
            "--jobs {} is not a job history (JSON, JSON lines or CSV)",
            display_name(path)
        ))
    })
}

fn known_tables(pipeline: &Pipeline, names: &[String]) -> Result<BTreeSet<String>, CliError> {
    names
        .iter()
        .map(|name| known_table(pipeline, name))
        .collect()
}

// ---------------------------------------------------------------------------- table-usage

/// A column and how many readers use it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ColumnReaders {
    pub column: String,
    pub readers: usize,
}

fn ranked(columns: Vec<(String, usize)>) -> Vec<ColumnReaders> {
    columns
        .into_iter()
        .map(|(column, readers)| ColumnReaders { column, readers })
        .collect()
}

/// How one table is read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TableUsageRow {
    pub table: String,
    /// `low`, `medium` or `high`, from how many readers could be examined.
    pub confidence: String,
    pub reason: String,
    pub readers_examined: usize,
    pub readers_unexamined: usize,
    pub unexamined_reasons: BTreeMap<String, usize>,
    /// Readers by how they join it: `lookup_side`, `driving_side` or `not_joined`.
    pub joined_as: BTreeMap<String, usize>,
    pub join_columns: Vec<ColumnReaders>,
    pub columns_grouped: Vec<ColumnReaders>,
    pub columns_aggregated: Vec<ColumnReaders>,
    pub columns_selected: Vec<ColumnReaders>,
}

/// `kumosql table-usage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TableUsageReport {
    /// The tables of the project that the history reads, most readers first.
    pub tables: Vec<TableUsageRow>,
    /// Tables and declared sources that no record reads.
    pub not_read: Vec<String>,
    pub records_total: usize,
    pub records_examined: usize,
    /// Records that could not be examined, by reason.
    pub records_unexamined: BTreeMap<String, usize>,
    pub readers_examined: usize,
    pub readers_unexamined: usize,
    pub temporary_references_ignored: usize,
    pub sharded_references_folded: usize,
}

/// How the readers in a job history use each table of a project: how they join it, and which
/// columns they join on, group by, aggregate and select. A reader counts once, however often it
/// runs.
pub fn table_usage(
    project: &ProjectSource<'_>,
    jobs: &Path,
    tables: &[String],
) -> ProjectResult<TableUsageReport> {
    let records = records(jobs)?;
    let pipeline = project.load()?;
    let asked = known_tables(&pipeline, tables)?;
    let keep = |table: &str| asked.is_empty() || asked.contains(table);
    let usage = observed_usage(&pipeline, &records, None);
    let not_read: Vec<String> = pipeline
        .models
        .iter()
        .filter(|(_, model)| model.builds_a_table())
        .map(|(key, _)| key)
        .chain(pipeline.sources.keys())
        .filter(|key| keep(key) && !usage.tables.contains_key(*key))
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut rows: Vec<TableUsageRow> = usage
        .tables
        .into_values()
        .filter(|t| keep(&t.table))
        .map(|t| TableUsageRow {
            table: t.table,
            confidence: t.confidence,
            reason: t.reason,
            readers_examined: t.readers_examined,
            readers_unexamined: t.readers_unexamined,
            unexamined_reasons: t.unexamined_reasons,
            joined_as: t.joined_as,
            join_columns: ranked(t.join_columns),
            columns_grouped: ranked(t.columns_grouped),
            columns_aggregated: ranked(t.columns_aggregated),
            columns_selected: ranked(t.columns_selected),
        })
        .collect();
    let readers = |row: &TableUsageRow| row.readers_examined + row.readers_unexamined;
    rows.sort_by(|a, b| {
        readers(b)
            .cmp(&readers(a))
            .then_with(|| a.table.cmp(&b.table))
    });
    let report = TableUsageReport {
        tables: rows,
        not_read,
        records_total: usage.records_total,
        records_examined: usage.records_examined,
        records_unexamined: usage.records_unexamined,
        readers_examined: usage.readers_examined,
        readers_unexamined: usage.readers_unexamined,
        temporary_references_ignored: usage.temporary_references_ignored,
        sharded_references_folded: usage.sharded_references_folded,
    };
    document(Command::TableUsage, &pipeline, report)
}

// ------------------------------------------------------------------------------- workload

/// The options of [`workload_report`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorkloadArgs {
    pub jobs: PathBuf,
    /// The days the history covers (default: from its first to its last job).
    pub days: Option<FloatArg>,
    /// Report only these tables, and the queries that read them.
    pub tables: Vec<String>,
    /// List at most this many queries; the counts cover all of them.
    pub limit: usize,
}

/// `kumosql workload`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WorkloadReport {
    /// `start`, `end` and `days` of the history.
    pub window: Value,
    /// Each table: its builds, the reads of it, and how often per day.
    pub nodes: Vec<Value>,
    /// Reads with the same query text, most slot time first. The text itself is not reported.
    pub templates: Vec<Value>,
    pub templates_total: usize,
    /// Jobs left out, by reason.
    pub excluded: BTreeMap<String, u64>,
    /// Jobs that neither build nor read a table of the project.
    pub unplaced_jobs: u64,
}

/// What a job history runs against a project: how often each table is built and read, and which
/// queries cost the most.
pub fn workload_report(
    project: &ProjectSource<'_>,
    args: &WorkloadArgs,
) -> ProjectResult<WorkloadReport> {
    let days = args.days.map(FloatArg::get);
    if days.is_some_and(|d| !d.is_finite() || d <= 0.0) {
        return Err(bad_args("--days must be above 0"));
    }
    let jobs = jobs_from_records(&records(&args.jobs)?);
    let pipeline = project.load()?;
    let asked = known_tables(&pipeline, &args.tables)?;
    let mut found = workload::workload(&pipeline, &jobs, days);
    if !asked.is_empty() {
        found.nodes.retain(|key, _| asked.contains(key));
        found
            .templates
            .retain(|_, t| t.nodes.iter().any(|n| asked.contains(n)));
    }
    let templates_total = found.templates.len();
    let mut json = found.to_json();
    let mut list = |key: &str| match json[key].take() {
        Value::Array(items) => items,
        _ => Vec::new(),
    };
    let nodes = list("nodes");
    let mut templates = list("templates");
    templates.truncate(args.limit);
    let report = WorkloadReport {
        window: json["window"].take(),
        nodes,
        templates,
        templates_total,
        excluded: found.excluded,
        unplaced_jobs: found.unplaced,
    };
    document(Command::Workload, &pipeline, report)
}

// ----------------------------------------------------------------------- measured-savings

/// The options of [`measured_savings`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MeasuredSavingsArgs {
    pub jobs: PathBuf,
    /// The change log: `{id, deployed_at, nodes, ...}` records (JSON or JSON lines).
    pub changes: PathBuf,
    /// The days compared before and after each change.
    pub window_days: FloatArg,
    /// `bytes_billed`, `bytes_processed` or `slot_ms`.
    pub unit: String,
    /// How many of the largest predictions to check against the largest measurements.
    pub top: usize,
    pub fail_on_regression: bool,
}

/// The cost per day in one window.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SavingWindow {
    pub per_day: f64,
    pub runs: u64,
    pub window: String,
}

impl From<CostWindow> for SavingWindow {
    fn from(window: CostWindow) -> Self {
        SavingWindow {
            per_day: window.value,
            runs: window.n_runs,
            window: window.window,
        }
    }
}

/// What one change saved, or why that cannot be measured.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ChangeSaving {
    pub id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub kind: String,
    pub deployed_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reverted_at: Option<String>,
    pub nodes: Vec<String>,
    /// Names in the change log that are no table of the project.
    pub unknown_nodes: Vec<String>,
    /// The cost per day before minus after: negative for a regression.
    pub saving_per_day: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<SavingWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<SavingWindow>,
    /// Why there is no measurement.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The change log's `predicted_saving`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub predicted_per_day: Option<f64>,
}

/// `kumosql measured-savings`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MeasuredSavingsReport {
    pub unit: String,
    /// Each change, in the order it was deployed.
    pub changes: Vec<ChangeSaving>,
    pub measured: usize,
    /// How well the predictions ranked and sized the measured savings, when the change log has
    /// predictions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prediction_score: Option<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<GateResult>,
}

/// The jobs whose cost counts: not failed, and not a script whose child jobs are in the history
/// too, which would count twice.
fn counted_jobs(records: &[Value]) -> Vec<ObservedJob> {
    let mut jobs = jobs_from_records(records);
    let parents: BTreeSet<String> = jobs
        .iter()
        .filter(|j| !j.parent_job_id.is_empty())
        .map(|j| j.parent_job_id.clone())
        .collect();
    jobs.retain(|j| {
        let failed = j.error_result.as_ref().is_some_and(|e| {
            !matches!(e, Value::Null | Value::Bool(false)) && e.as_str() != Some("")
        });
        !failed && !parents.contains(&j.job_id)
    });
    jobs
}

/// The tables of the project a job writes or reads.
fn nodes_of(pipeline: &Pipeline, job: &ObservedJob) -> BTreeSet<String> {
    job.destination_table
        .iter()
        .filter(|d| !is_temporary(d))
        .chain(&job.referenced_tables)
        .filter_map(|reference| match resolve_observed(pipeline, reference) {
            Resolution::Matched(key) => Some(key),
            _ => None,
        })
        .collect()
}

/// What each deployed change saved: the cost per day of the jobs that write or read its tables,
/// in equal windows before and after it. With predictions in the change log, how good they were.
pub fn measured_savings(
    project: &ProjectSource<'_>,
    args: &MeasuredSavingsArgs,
) -> ProjectResult<MeasuredSavingsReport> {
    let days = args.window_days.get();
    if !days.is_finite() || days <= 0.0 || days > 3660.0 {
        return Err(bad_args("--window-days must be above 0 and at most 3660"));
    }
    if args.top == 0 {
        return Err(bad_args("--top must be at least 1"));
    }
    let jobs = counted_jobs(&records(&args.jobs)?);
    require_file(&args.changes, "--changes file")?;
    let mut changes: Vec<Change> = backtest::load_changes(&args.changes).map_err(|_| {
        bad_input(format!(
            "--changes {} is not a change log: give records with id, deployed_at (a time) and nodes (table names), as JSON or JSON lines",
            display_name(&args.changes)
        ))
    })?;
    let ids: BTreeSet<&str> = changes.iter().map(|c| c.id.as_str()).collect();
    if ids.len() != changes.len() {
        return Err(bad_input(format!(
            "--changes {} has two changes with the same id",
            display_name(&args.changes)
        )));
    }
    changes.sort_by(|a, b| {
        a.deployed_at
            .cmp(&b.deployed_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    let pipeline = project.load()?;
    let mut unknown: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for change in &mut changes {
        let mut known = Vec::new();
        for name in std::mem::take(&mut change.nodes) {
            match known_table(&pipeline, &name) {
                Ok(key) if known.contains(&key) => {}
                Ok(key) => known.push(key),
                Err(_) => unknown.entry(change.id.clone()).or_default().push(name),
            }
        }
        change.nodes = known;
    }

    // `measured_savings` asks about each job by reference, once per change.
    let nodes: HashMap<*const ObservedJob, BTreeSet<String>> = jobs
        .iter()
        .map(|job| (std::ptr::from_ref(job), nodes_of(&pipeline, job)))
        .collect();
    let touches = |job: &ObservedJob, change: &Change| {
        nodes
            .get(&std::ptr::from_ref(job))
            .is_some_and(|keys| change.nodes.iter().any(|n| keys.contains(n)))
    };
    #[allow(clippy::cast_possible_truncation)]
    let window = chrono::Duration::milliseconds((days * 86_400_000.0) as i64);
    let mut savings = backtest::measured_savings(&changes, &jobs, &touches, window, &args.unit)
        .map_err(|_| bad_args("--unit must be bytes_billed, bytes_processed or slot_ms"))?;

    let mut rows = Vec::new();
    let (mut predicted, mut measured) = (Vec::new(), Vec::new());
    for change in changes {
        let mut row = ChangeSaving {
            unknown_nodes: unknown.remove(&change.id).unwrap_or_default(),
            predicted_per_day: change
                .detail
                .get("predicted_saving")
                .and_then(Value::as_f64),
            deployed_at: change.deployed_at.to_rfc3339(),
            reverted_at: change.reverted_at.map(|t| t.to_rfc3339()),
            saving_per_day: None,
            before: None,
            after: None,
            reason: None,
            id: change.id,
            title: change.title,
            kind: change.kind,
            nodes: change.nodes,
        };
        match savings.remove(&row.id) {
            _ if row.nodes.is_empty() => {
                row.reason = Some("the change names no table of the project".into());
            }
            Some(MeasuredSaving::Claim(claim)) => {
                row.saving_per_day = Some(claim.value);
                row.before = claim.before.map(Into::into);
                row.after = claim.after.map(Into::into);
                if let Some(p) = row.predicted_per_day {
                    predicted.push(p);
                    measured.push(claim.value);
                }
            }
            Some(MeasuredSaving::Reason(reason)) => row.reason = Some(reason),
            None => row.reason = Some("not measured".into()),
        }
        rows.push(row);
    }
    let prediction_score = if predicted.is_empty() {
        None
    } else {
        let score = backtest::score(&predicted, &measured, args.top, 1000, 7, 0.95)
            .map_err(|_| CliError::internal("the predictions could not be scored"))?;
        Some(score)
    };
    let regressions = rows
        .iter()
        .filter(|r| r.saving_per_day.is_some_and(|s| s < 0.0))
        .count();
    let gates = args
        .fail_on_regression
        .then(|| GateResult {
            gate: "regression".into(),
            passed: regressions == 0,
            measured: regressions as f64,
            threshold: 0.0,
            offenders: Vec::new(),
            message: format!("{regressions} change(s) cost more per day after than before"),
        })
        .into_iter()
        .collect();
    let report = MeasuredSavingsReport {
        unit: args.unit.clone(),
        measured: rows.iter().filter(|r| r.saving_per_day.is_some()).count(),
        changes: rows,
        prediction_score,
        gates,
    };
    document(Command::MeasuredSavings, &pipeline, report)
}

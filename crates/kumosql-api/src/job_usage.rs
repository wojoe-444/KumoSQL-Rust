//! What a saved job history says about a project: how its tables are read (`table-usage`), what
//! runs against it and how often (`workload`), what each model costs (`model-costs`), and what
//! deployed changes saved (`measured-savings`).
//!
//! The history is a file; nothing asks a warehouse. Query text, job ids and the people who ran
//! jobs stay out of the reports: readers are counted.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;

use kumosql_analysis::baseline::{GateResult, Offender};
use kumosql_pipeline::Pipeline;
use kumosql_refactor::backtest::{self, Change, MeasuredSaving};
use kumosql_refactor::cost_model::Pricing;
use kumosql_refactor::costs::{
    attribute_costs, is_temporary, jobs_from_records, resolve_observed, Cost, ObservedJob,
    Resolution, DEFAULT_LABEL_KEYS, INVOICE_EXCLUSIONS, REASONS,
};
use kumosql_refactor::observed_usage::observed_usage;
use kumosql_refactor::savings::CostWindow;
use kumosql_refactor::workload;
use serde::Serialize;
use serde_json::{json, Value};

use crate::parity_analysis::{bad_args, bad_input};
use crate::project_reports::{document, known_table, ProjectReportOutput, ProjectSource};
use crate::{display_name, require_file, CliError, Command, Envelope, FloatArg, JobHistory};

type ProjectResult<T> = Result<Envelope<ProjectReportOutput<T>>, CliError>;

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
    jobs: &JobHistory,
    tables: &[String],
) -> ProjectResult<TableUsageReport> {
    let records = jobs.records()?;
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
    pub jobs: JobHistory,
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
    let jobs = jobs_from_records(&args.jobs.records()?);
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

// ---------------------------------------------------------------------------- model-costs

/// The options of [`model_costs`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ModelCostsArgs {
    pub jobs: JobHistory,
    /// How a job is priced. Without a rate the figures are bytes billed or slot milliseconds.
    pub pricing: crate::PricingArgs,
    /// Job labels whose value names the table a job is for, in order (default: `target` and
    /// `action_target`).
    pub labels: Vec<String>,
    /// How many of the jobs that no table is charged for are listed, the most expensive first.
    pub list_unattributed: usize,
}

impl ModelCostsArgs {
    /// The prices, once the labels are known to name something.
    pub(crate) fn checked_pricing(&self) -> Result<Pricing, CliError> {
        let pricing = self.pricing.pricing()?;
        if self.labels.iter().any(|l| l.trim().is_empty()) {
            return Err(bad_args("--label needs the name of a job label"));
        }
        Ok(pricing)
    }

    pub(crate) fn label_keys(&self) -> Vec<&str> {
        if self.labels.is_empty() {
            DEFAULT_LABEL_KEYS.to_vec()
        } else {
            self.labels.iter().map(String::as_str).collect()
        }
    }
}

/// What some jobs cost.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MeasuredCost {
    /// In the `unit` of the report.
    pub cost: f64,
    pub jobs: u64,
    pub bytes_billed: u64,
    pub bytes_processed: u64,
    pub slot_ms: u64,
}

impl MeasuredCost {
    pub(crate) fn new(cost: &Cost, pricing: &Pricing) -> Self {
        #[allow(clippy::cast_precision_loss)]
        let value = pricing.compute_cost(cost.bytes_billed as f64, cost.slot_ms as f64);
        MeasuredCost {
            cost: (value * 1e6).round() / 1e6,
            jobs: cost.job_count,
            bytes_billed: cost.bytes_billed,
            bytes_processed: cost.bytes_processed,
            slot_ms: cost.slot_ms,
        }
    }
}

/// What the jobs of one table cost.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelCost {
    pub node: String,
    #[serde(flatten)]
    pub measured: MeasuredCost,
    /// How the jobs were matched to the table: `destination_table`, `label` or `reader`.
    pub matched_by: BTreeMap<String, u64>,
}

/// The cost of the jobs no table could be given, for one reason.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UnattributedCost {
    pub reason: String,
    pub description: &'static str,
    #[serde(flatten)]
    pub measured: MeasuredCost,
}

/// A job that no table is charged for.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UnattributedJob {
    pub job_id: String,
    pub reason: String,
    #[serde(flatten)]
    pub measured: MeasuredCost,
}

/// A read the job history shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ObservedEdge {
    pub upstream: String,
    pub downstream: String,
    pub jobs: u64,
    /// Whether the project's code has this dependency too.
    pub declared: bool,
}

/// `kumosql model-costs`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelCostsReport {
    /// `bytes_billed`, `slot_ms` or `usd`.
    pub unit: &'static str,
    /// The rates used: `{compute, usd_per_tib, usd_per_slot_hour, ...}`.
    pub pricing: Value,
    /// `start` and `end` of the history.
    pub window: Value,
    /// Every measured job. `attributed` and `unattributed` add up to it.
    pub total: MeasuredCost,
    pub attributed: MeasuredCost,
    pub unattributed: MeasuredCost,
    /// Each table that jobs were matched to, the most expensive first.
    pub nodes: Vec<ModelCost>,
    /// Why the other jobs have no table, the most expensive reason first.
    pub unattributed_reasons: Vec<UnattributedCost>,
    /// The most expensive of those jobs, as many as asked for.
    pub unattributed_jobs: Vec<UnattributedJob>,
    /// The reads that builds of a table made.
    pub reads: Vec<ObservedEdge>,
    /// Jobs left out, by reason.
    pub excluded: BTreeMap<String, u64>,
    /// Counted jobs without a figure, by the name of the figure.
    pub missing_fields: BTreeMap<String, u64>,
    /// What an invoice has beyond these figures, when money is reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invoice_exclusions: Option<&'static str>,
}

/// What each table of a project costs, from job history: each job's whole cost goes to the table
/// it builds, the table a label names, or the one table it reads. What fits none of these is
/// reported apart, with the reason.
pub fn model_costs(
    project: &ProjectSource<'_>,
    args: &ModelCostsArgs,
) -> ProjectResult<ModelCostsReport> {
    let pricing = args.checked_pricing()?;
    let jobs = jobs_from_records(&args.jobs.records()?);
    let pipeline = project.load()?;
    let found = attribute_costs(&pipeline, &jobs, &args.label_keys(), None);
    let measured = |cost: &Cost| MeasuredCost::new(cost, &pricing);
    let mut nodes: Vec<ModelCost> = found
        .nodes
        .iter()
        .map(|(node, cost)| ModelCost {
            node: node.clone(),
            measured: measured(cost),
            matched_by: found.node_methods.get(node).cloned().unwrap_or_default(),
        })
        .collect();
    // both lists come in the order of their names
    nodes.sort_by(|a, b| b.measured.cost.total_cmp(&a.measured.cost));
    let mut reasons: Vec<UnattributedCost> = found
        .reasons
        .iter()
        .map(|(reason, cost)| UnattributedCost {
            description: REASONS
                .iter()
                .find(|(code, _)| code == reason)
                .map_or("", |(_, text)| text),
            reason: reason.clone(),
            measured: measured(cost),
        })
        .collect();
    reasons.sort_by(|a, b| b.measured.cost.total_cmp(&a.measured.cost));
    let costs: BTreeMap<&str, Cost> = jobs
        .iter()
        .filter_map(|job| Some((job.job_id.as_str(), job.cost().ok()?)))
        .collect();
    let mut unattributed_jobs: Vec<UnattributedJob> = found
        .attributions
        .iter()
        .filter(|a| a.node.is_none() && !a.job_id.is_empty())
        .filter_map(|a| {
            Some(UnattributedJob {
                job_id: a.job_id.clone(),
                reason: a.reason.clone()?,
                measured: measured(costs.get(a.job_id.as_str())?),
            })
        })
        .collect();
    unattributed_jobs.sort_by(|a, b| {
        let by_cost = b.measured.cost.total_cmp(&a.measured.cost);
        by_cost.then_with(|| a.job_id.cmp(&b.job_id))
    });
    unattributed_jobs.truncate(args.list_unattributed);
    let report = ModelCostsReport {
        unit: pricing.unit(),
        pricing: pricing.to_json(),
        window: json!({"start": found.window.0, "end": found.window.1}),
        total: measured(&found.total),
        attributed: measured(&found.attributed()),
        unattributed: measured(&found.unattributed),
        nodes,
        unattributed_reasons: reasons,
        unattributed_jobs,
        reads: found
            .edges
            .iter()
            .map(|((upstream, downstream), (jobs, declared))| ObservedEdge {
                upstream: upstream.clone(),
                downstream: downstream.clone(),
                jobs: *jobs,
                declared: *declared,
            })
            .collect(),
        excluded: found.skipped,
        missing_fields: found.missing_fields,
        invoice_exclusions: pricing.priced().then_some(INVOICE_EXCLUSIONS),
    };
    document(Command::ModelCosts, &pipeline, report)
}

// ----------------------------------------------------------------------- measured-savings

/// The options of [`measured_savings`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MeasuredSavingsArgs {
    pub jobs: JobHistory,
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
    /// The days compared on each side of a change.
    pub window_days: f64,
    pub jobs: SavingsJobs,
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

/// The jobs of a history that [`measured_savings`] compares.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct SavingsJobs {
    /// Rows of the history files, within `--from` and `--to`.
    pub rows: usize,
    /// Jobs whose cost was compared.
    pub counted: usize,
    /// Left out: failed jobs.
    pub failed: usize,
    /// Left out: scripts whose child jobs are in the history too.
    pub script_parents: usize,
    /// Left out: jobs without a value for the unit (`--unit`).
    pub without_unit: usize,
}

/// The jobs whose cost counts: not failed, and not a script whose child jobs are in the history
/// too, which would count twice.
fn counted_jobs(records: &[Value], unit: &str) -> (Vec<ObservedJob>, SavingsJobs) {
    let mut jobs = jobs_from_records(records);
    let (mut failed_jobs, mut script_parents) = (0, 0);
    let parents: BTreeSet<String> = jobs
        .iter()
        .filter(|j| !j.parent_job_id.is_empty())
        .map(|j| j.parent_job_id.clone())
        .collect();
    jobs.retain(|j| {
        let failed = j.error_result.as_ref().is_some_and(|e| {
            !matches!(e, Value::Null | Value::Bool(false)) && e.as_str() != Some("")
        });
        let parent = parents.contains(&j.job_id);
        failed_jobs += usize::from(failed);
        script_parents += usize::from(parent && !failed);
        !failed && !parent
    });
    let without_unit = jobs
        .iter()
        .filter(|job| backtest::unit_value(unit, job).is_none())
        .count();
    let counts = SavingsJobs {
        rows: records.len(),
        counted: jobs.len() - without_unit,
        failed: failed_jobs,
        script_parents,
        without_unit,
    };
    (jobs, counts)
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

/// Where a change log cannot be read: the place of a syntax error, or the first record that is no
/// change.
fn bad_change(path: &std::path::Path) -> String {
    let Ok(text) = kumosql_pipeline::fs_paths::read_to_string(path) else {
        return String::new();
    };
    match kumosql_refactor::costs::parse_records_text(&text) {
        Ok(records) => records
            .iter()
            .position(|record| Change::from_json(record).is_err())
            .map_or(String::new(), |n| format!(" (record {})", n + 1)),
        Err(_) => crate::json_place::json_place(&text),
    }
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
    let (jobs, counts) = counted_jobs(&args.jobs.records()?, &args.unit);
    require_file(&args.changes, "--changes file")?;
    let mut changes: Vec<Change> = backtest::load_changes(&args.changes).map_err(|_| {
        bad_input(format!(
            "--changes {} is not a change log{}: give records with id, deployed_at (a time) and nodes (table names), as JSON or JSON lines",
            display_name(&args.changes),
            bad_change(&args.changes)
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
    let worse: Vec<Offender> = rows
        .iter()
        .filter(|r| r.saving_per_day.is_some_and(|s| s < 0.0))
        .map(|r| Offender {
            subject: format!("change:{}", r.id),
            baseline: None,
            current: r.saving_per_day,
            delta: None,
            detail: None,
        })
        .collect();
    let regressions = worse.len();
    let gates = args
        .fail_on_regression
        .then(|| GateResult {
            gate: "regression".into(),
            passed: regressions == 0,
            measured: regressions as f64,
            threshold: 0.0,
            offenders: worse,
            message: format!("{regressions} change(s) cost more per day after than before"),
        })
        .into_iter()
        .collect();
    let report = MeasuredSavingsReport {
        unit: args.unit.clone(),
        window_days: days,
        jobs: counts,
        measured: rows.iter().filter(|r| r.saving_per_day.is_some()).count(),
        changes: rows,
        prediction_score,
        gates,
    };
    document(Command::MeasuredSavings, &pipeline, report)
}

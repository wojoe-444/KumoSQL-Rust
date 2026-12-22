//! A warehouse column-lineage table built from exports the caller made: job history, an
//! `INFORMATION_SCHEMA.COLUMNS` snapshot and a list of roots.
//!
//! [`LineageTableInputs`] gathers the inputs (one or more job-history exports as [`JobSet`]s, an
//! optional project [`Pipeline`] to extend, an optional [`WarehouseSchema`] snapshot, a
//! [`RootSet`], optional [`ProcedureSet`], the [`HistoryWindow`] the history covers and a
//! [`TableFilter`] of the tables to emit). [`LineageTableInputs::build`] returns a
//! [`LineageTable`]:
//!
//! * **Column rows** ([`LineageColumnRow`]), one per table, writer and column: the writer's job,
//!   step, statements and latest end time (the version of the table the row describes), the
//!   column's direct sources, transform and expression, the chain of intermediate tables upstream
//!   ([`ChainStep`]), how each upstream end ends ([`LineageEnd`]), filters and row scope, star
//!   expansions, and `complete` with one typed [`RowGap`] per reason it is not.
//! * **Table rows** ([`LineageTableRow`]), one per table any loaded SQL reads or writes: its
//!   [`TableStatusKind`] (produced, root, no writer in the window, missing, dropped, temporary,
//!   ...), its writers and readers, and a plain-language `detail`.
//! * A [`LineageSummary`] of counts for review.
//!
//! Everything derives `serde`; [`LineageTable::write_columns`] and
//! [`LineageTable::write_tables`] write JSON, JSON lines or CSV with the documented column names
//! ([`COLUMN_ROW_FIELDS`], [`TABLE_ROW_FIELDS`]) to a writer the caller opens, and
//! [`LineageTable::write_columns_file`] / [`LineageTable::write_tables_file`] create or replace
//! the one file the caller names. Nothing else is written.
//!
//! # Scale
//!
//! Job-history exports are read as a stream ([`job_sql::read_job_history`]): runs of one
//! scheduled query fold into one writer as they arrive, so memory grows with the number of
//! distinct (destination, SQL) pairs, not with the number of jobs. With [`TableFilter`] targets,
//! only the targets and everything upstream of them are column-traced
//! ([`Pipeline::trace_upstream_of`]); the rows are the same as the full table's rows for the
//! cone. A job-id list in a table's `detail` is capped ([`DEFAULT_DETAIL_JOB_IDS`]). A row's
//! `chain` repeats the steps upstream of every column, so [`ChainOutput`] can share each step
//! once, or leave chains out, and [`LineageTableOptions::compact`] drops the other bulky detail;
//! [`LineageTable::write_records`] writes the table as JSON lines, one record per line.
//!
//! All of it runs locally on what the caller loaded. Nothing contacts BigQuery or any other
//! service; the caller runs the export queries themselves (see `docs/warehouse-lineage.md`).
//!
//! ```
//! use kumosql_pipeline::job_sql::parse_job_history_str;
//! use kumosql_pipeline::lineage_table::{HistoryWindow, LineageTableInputs};
//! use kumosql_pipeline::RootSet;
//!
//! let history = r#"{"job_id": "j1", "end_time": "2026-11-01T06:05:00Z", "project_id": "proj", "statement_type": "CREATE_TABLE_AS_SELECT", "query": "CREATE OR REPLACE TABLE proj.mart.sales AS SELECT id, amount * 2 AS amount FROM proj.raw.orders", "destination_table": "proj.mart.sales"}"#;
//! let table = LineageTableInputs::new()
//!     .with_job_history(parse_job_history_str(history, "jobs.jsonl").unwrap())
//!     .with_roots(RootSet::from_patterns(["proj.raw.*"]))
//!     .with_window(HistoryWindow::new("2026-11-01T00:00:00Z", "2026-11-02T00:00:00Z"))
//!     .build();
//! let amount = table.columns.iter().find(|r| r.column == "amount").unwrap();
//! assert_eq!(amount.writer_job_id.as_deref(), Some("j1"));
//! assert!(amount.complete);
//! assert_eq!(amount.roots_reached, ["proj.raw.orders"]);
//! ```

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{PipelineError, Result};
use crate::job_sql::{self, JobSet};
use crate::lineage_status::{
    EndClassifier, IncompleteKind, RootSet, SourceEnd, TableProducer, TableStatus, TableStatusKind,
};
use crate::pipeline::Pipeline;
use crate::procedures::ProcedureSet;
use crate::types::{
    ColumnFilter, ColumnLineage, ColumnRef, LineageStatus, TableLifecycle, TraceHop, Transform,
};
use crate::view_definitions::{with_saved_views, SavedViews};
use crate::warehouse_schema::{ExpansionKind, SchemaExpansion, WarehouseSchema};
use crate::writers::{TableWriter, TableWriterReport};

// ------------------------------------------------------------------------ inputs

/// The time window a job-history export covers, as the caller queried it (`creation_time`
/// between `start` and `end`). It names the window in "no writer found" statuses and flags
/// writers whose latest end time falls outside it. It does not filter the history.
///
/// Times are kept as RFC 3339 in UTC with microseconds when they can be read (see
/// [`job_sql::normalize_timestamp`]), so they compare with job end times as text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryWindow {
    /// The start of the window (inclusive), when the caller gave one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
    /// The end of the window (exclusive), when the caller gave one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<String>,
}

impl HistoryWindow {
    /// A window from `start` to `end` (any form [`job_sql::normalize_timestamp`] reads, or a date
    /// alone for midnight UTC).
    pub fn new(start: impl AsRef<str>, end: impl AsRef<str>) -> Self {
        HistoryWindow {
            start: normalize_time(start.as_ref()),
            end: normalize_time(end.as_ref()),
        }
    }

    /// A window with no known bounds.
    pub fn unbounded() -> Self {
        HistoryWindow::default()
    }

    /// The window with this start.
    pub fn with_start(mut self, start: impl AsRef<str>) -> Self {
        self.start = normalize_time(start.as_ref());
        self
    }

    /// The window with this end.
    pub fn with_end(mut self, end: impl AsRef<str>) -> Self {
        self.end = normalize_time(end.as_ref());
        self
    }

    /// Whether either bound is known.
    pub fn is_bounded(&self) -> bool {
        self.start.is_some() || self.end.is_some()
    }

    /// Whether `time` (normalized as job times are) is inside the window; `true` when a bound is
    /// unknown on that side.
    pub fn contains(&self, time: &str) -> bool {
        let Some(time) = normalize_time(time) else {
            return true;
        };
        self.start.as_ref().is_none_or(|s| time >= *s)
            && self.end.as_ref().is_none_or(|e| time < *e)
    }

    /// The window in words: `between A and B`, `since A`, `before B` or `in the loaded history`.
    pub fn describe(&self) -> String {
        match (&self.start, &self.end) {
            (Some(s), Some(e)) => format!("between {s} and {e}"),
            (Some(s), None) => format!("since {s}"),
            (None, Some(e)) => format!("before {e}"),
            (None, None) => "in the loaded history".to_string(),
        }
    }
}

/// A time as job times are kept; a date alone (`2026-11-01`) is midnight UTC.
fn normalize_time(text: &str) -> Option<String> {
    let text = text.trim();
    let date_only = chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").is_ok();
    let text = if date_only {
        format!("{text}T00:00:00Z")
    } else {
        text.to_string()
    };
    job_sql::normalize_timestamp(&Value::String(text))
}

/// Which tables get column rows: every table, or the tables matching a set of names and
/// patterns (`*` any run of characters, `?` one character, matched as [`RootSet`] matches).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    patterns: Option<RootSet>,
}

impl TableFilter {
    /// Every table.
    pub fn all() -> Self {
        TableFilter::default()
    }

    /// Only tables matching one of `patterns` (exact keys such as `proj.mart.sales` or patterns
    /// such as `proj.mart.*`).
    pub fn matching<I, S>(patterns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        TableFilter {
            patterns: Some(RootSet::from_patterns(patterns)),
        }
    }

    /// Whether every table is selected.
    pub fn is_all(&self) -> bool {
        self.patterns.is_none()
    }

    /// The patterns, empty for [`TableFilter::all`].
    pub fn patterns(&self) -> &[String] {
        self.patterns.as_ref().map_or(&[], |p| p.patterns())
    }

    /// Whether `table` is selected.
    pub fn matches(&self, table: &str) -> bool {
        self.patterns.as_ref().is_none_or(|p| p.matches(table))
    }
}

/// Which column rows a [`LineageTable`] holds for a table with several writers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RowView {
    /// One row per writer and column, each with that writer's own lineage (the default).
    #[default]
    PerWriter,
    /// One row per column with the lineage unioned over every writer (`writer_*` fields empty
    /// when the table has more than one writer).
    Union,
    /// Both: the per-writer rows, then the union rows.
    Both,
}

/// What a column row describes: one writer's lineage or the union over the table's writers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RowKind {
    /// One writer's lineage of the column.
    Writer,
    /// The union over every traced writer of the table.
    Union,
}

impl RowKind {
    /// `writer` or `union`.
    pub fn code(self) -> &'static str {
        match self {
            RowKind::Writer => "writer",
            RowKind::Union => "union",
        }
    }
}

/// The most job ids a table's `detail` lists before it says "and K more".
pub const DEFAULT_DETAIL_JOB_IDS: usize = 10;

/// How the upstream chain of a column row is written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChainOutput {
    /// Each row carries its own `chain` (the default).
    #[default]
    Inline,
    /// Each distinct step is written once, in [`LineageTable::chain_steps`], and a row lists
    /// `chain_refs` (the step's number and its depth from the row's column) instead of a
    /// `chain`.
    Shared,
    /// Rows have no chain. The `sources` and `ends` of a row are still given.
    Omit,
}

impl ChainOutput {
    /// `inline`, `shared` or `omit`.
    pub fn code(self) -> &'static str {
        match self {
            ChainOutput::Inline => "inline",
            ChainOutput::Shared => "shared",
            ChainOutput::Omit => "omit",
        }
    }

    /// The mode a code names (`inline`, `shared`, `omit`; `none` is `omit`).
    pub fn from_code(code: &str) -> Option<ChainOutput> {
        match code.trim() {
            "inline" => Some(ChainOutput::Inline),
            "shared" => Some(ChainOutput::Shared),
            "omit" | "none" => Some(ChainOutput::Omit),
            _ => None,
        }
    }
}

/// How a [`LineageTable`] is built from a loaded pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LineageTableOptions {
    /// The tables lineage is meant to end at: a trace stops there, complete.
    pub roots: RootSet,
    /// The window the job history covers.
    pub window: HistoryWindow,
    /// The tables to give column rows (table rows cover these and every table they reach).
    pub targets: TableFilter,
    /// Per-writer rows, union rows or both.
    pub rows: RowView,
    /// How many job ids a table's `detail` lists before "and K more" ([`DEFAULT_DETAIL_JOB_IDS`]).
    /// With 0 it gives the number of jobs only.
    pub detail_job_ids: usize,
    /// How the chains of the column rows are written.
    pub chains: ChainOutput,
    /// Leave out detail that grows with the size of the graph rather than with the targets: the
    /// chains (unless they are [`ChainOutput::Shared`]), the column lists of `*` expansions, and
    /// all but the first `detail_job_ids` writers and readers of a table row (its
    /// `writers_total` and `readers_total` say how many there are).
    pub compact: bool,
}

impl Default for LineageTableOptions {
    fn default() -> Self {
        LineageTableOptions {
            roots: RootSet::default(),
            window: HistoryWindow::default(),
            targets: TableFilter::default(),
            rows: RowView::default(),
            detail_job_ids: DEFAULT_DETAIL_JOB_IDS,
            chains: ChainOutput::default(),
            compact: false,
        }
    }
}

impl LineageTableOptions {
    /// Every table, per-writer rows, no roots, no window, inline chains, ten job ids in a detail.
    pub fn new() -> Self {
        LineageTableOptions::default()
    }

    /// The options listing at most `n` job ids in a table's detail.
    pub fn with_detail_job_ids(mut self, n: usize) -> Self {
        self.detail_job_ids = n;
        self
    }

    /// The options writing chains this way.
    pub fn with_chains(mut self, chains: ChainOutput) -> Self {
        self.chains = chains;
        self
    }

    /// The options with or without the compact output.
    pub fn with_compact(mut self, compact: bool) -> Self {
        self.compact = compact;
        self
    }

    /// The options with these roots.
    pub fn with_roots(mut self, roots: RootSet) -> Self {
        self.roots = roots;
        self
    }

    /// The options with this history window.
    pub fn with_window(mut self, window: HistoryWindow) -> Self {
        self.window = window;
        self
    }

    /// The options with this target filter.
    pub fn with_targets(mut self, targets: TableFilter) -> Self {
        self.targets = targets;
        self
    }

    /// The options with this row view.
    pub fn with_rows(mut self, rows: RowView) -> Self {
        self.rows = rows;
        self
    }
}

/// Everything a [`LineageTable`] is built from. Build it with the `with_*` methods, or read the
/// exports from files with [`LineageTableInputs::read_job_history`],
/// [`LineageTableInputs::read_warehouse_schema`] or [`LineageTableInputs::from_files`].
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct LineageTableInputs {
    /// Job-history exports (or job folders), each as read by [`job_sql::read_job_history`],
    /// [`job_sql::parse_job_history_str`] or [`job_sql::load_job_sql`].
    pub job_history: Vec<JobSet>,
    /// A loaded Dataform or SQL project the jobs extend (`None`: an empty pipeline).
    pub project: Option<Pipeline>,
    /// An `INFORMATION_SCHEMA.COLUMNS` snapshot. It replaces any snapshot the project carries.
    pub warehouse_schema: Option<WarehouseSchema>,
    /// Stored procedures defined outside the loaded scripts.
    pub procedures: ProcedureSet,
    /// View definitions that neither the project nor the jobs hold.
    pub views: SavedViews,
    /// Roots, window, targets and row view.
    pub options: LineageTableOptions,
}

impl LineageTableInputs {
    /// No inputs yet.
    pub fn new() -> Self {
        LineageTableInputs::default()
    }

    /// Add one job-history export.
    pub fn with_job_history(mut self, jobs: JobSet) -> Self {
        self.job_history.push(jobs);
        self
    }

    /// Extend this project pipeline instead of an empty one.
    pub fn with_project(mut self, project: Pipeline) -> Self {
        self.project = Some(project);
        self
    }

    /// Resolve columns against this warehouse schema snapshot.
    pub fn with_warehouse_schema(mut self, schema: WarehouseSchema) -> Self {
        self.warehouse_schema = Some(schema);
        self
    }

    /// Inline `CALL`s of these procedures as well.
    pub fn with_procedures(mut self, procedures: ProcedureSet) -> Self {
        self.procedures = procedures;
        self
    }

    /// Trace through these views as well.
    pub fn with_views(mut self, views: SavedViews) -> Self {
        self.views = views;
        self
    }

    /// End lineage at these roots.
    pub fn with_roots(mut self, roots: RootSet) -> Self {
        self.options.roots = roots;
        self
    }

    /// The window the job history covers.
    pub fn with_window(mut self, window: HistoryWindow) -> Self {
        self.options.window = window;
        self
    }

    /// Only give these tables column rows.
    pub fn with_targets(mut self, targets: TableFilter) -> Self {
        self.options.targets = targets;
        self
    }

    /// Per-writer rows, union rows or both.
    pub fn with_rows(mut self, rows: RowView) -> Self {
        self.options.rows = rows;
        self
    }

    /// All options at once.
    pub fn with_options(mut self, options: LineageTableOptions) -> Self {
        self.options = options;
        self
    }

    /// Read a job-history export (JSON array, JSON lines or CSV, by the file suffix) and add it.
    /// Reads the one file; nothing is written.
    pub fn read_job_history(mut self, path: impl AsRef<Path>) -> Result<Self> {
        let jobs = job_sql::read_job_history(path).map_err(|e| PipelineError::Load(e.0))?;
        self.job_history.push(jobs);
        Ok(self)
    }

    /// Read an `INFORMATION_SCHEMA.COLUMNS` export (see
    /// [`crate::loader::read_information_schema_columns`]) and use it as the snapshot, merged
    /// into one already given. Reads the one file; nothing is written.
    pub fn read_warehouse_schema(mut self, path: impl AsRef<Path>) -> Result<Self> {
        let read = crate::warehouse_schema::read_information_schema_columns(path)?;
        match &mut self.warehouse_schema {
            Some(existing) => existing.merge(read),
            None => self.warehouse_schema = Some(read),
        }
        Ok(self)
    }

    /// Read job-history exports and an optional `INFORMATION_SCHEMA.COLUMNS` export.
    pub fn from_files<I, P>(job_history: I, columns: Option<&Path>) -> Result<Self>
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        let mut inputs = LineageTableInputs::new();
        for path in job_history {
            inputs = inputs.read_job_history(path)?;
        }
        if let Some(columns) = columns {
            inputs = inputs.read_warehouse_schema(columns)?;
        }
        Ok(inputs)
    }

    /// The pipeline the table is built from: the project (or an empty pipeline) with the
    /// snapshot attached, the jobs loaded ([`job_sql::with_jobs_and_procedures`]) and the views
    /// added ([`with_saved_views`]).
    pub fn pipeline(&self) -> Pipeline {
        let mut base = self.project.clone().unwrap_or_default();
        if let Some(schema) = &self.warehouse_schema {
            base.set_warehouse_schema(Some(schema.clone()));
        }
        let loaded = job_sql::with_jobs_and_procedures(&base, &self.job_history, &self.procedures);
        if self.views.is_empty() {
            loaded
        } else {
            with_saved_views(&loaded, &self.views)
        }
    }

    /// Load everything and build the lineage table.
    pub fn build(&self) -> LineageTable {
        let mut pipeline = self.pipeline();
        if !self.options.targets.is_all() {
            pipeline.trace_upstream_of(|key| self.options.targets.matches(key));
        }
        let mut table = LineageTable::from_pipeline(&pipeline, &self.options);
        table.inputs.job_sources = self.job_history.iter().map(|s| s.source.clone()).collect();
        table.inputs.jobs = self
            .job_history
            .iter()
            .map(|s| s.scripts.len() + s.unread.len())
            .sum();
        table
    }
}

/// Build a lineage table from in-memory inputs ([`LineageTableInputs::build`]).
pub fn build_lineage_table(inputs: &LineageTableInputs) -> LineageTable {
    inputs.build()
}

/// Read job-history exports and an optional `INFORMATION_SCHEMA.COLUMNS` export from the given
/// files and build a lineage table with `options`. Only those files are read; nothing is
/// written and nothing contacts BigQuery.
pub fn read_lineage_table<I, P>(
    job_history: I,
    columns: Option<&Path>,
    options: LineageTableOptions,
) -> Result<LineageTable>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    Ok(LineageTableInputs::from_files(job_history, columns)?
        .with_options(options)
        .build())
}

// ------------------------------------------------------------------------ output rows

/// How an upstream column the lineage ends on ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndKind {
    /// A table in the caller's roots: lineage is meant to end here.
    Root,
    /// A table the project declares, written by nothing loaded.
    Declared,
    /// Nothing loaded writes the table, and it is neither a root nor declared.
    NoProducer,
    /// Several loaded writers build the table and none was chosen.
    MultipleWriters,
    /// Loaded jobs write the table, but none of their writes could be traced.
    WritersUntraced,
    /// The table was dropped.
    Dropped,
    /// The warehouse schema snapshot shows the table does not exist.
    SourceTableMissing,
    /// The column could not be followed further (`reason` says why).
    Unknown,
}

impl EndKind {
    /// The `snake_case` code.
    pub fn code(self) -> &'static str {
        match self {
            EndKind::Root => "root",
            EndKind::Declared => "declared",
            EndKind::NoProducer => "no_producer",
            EndKind::MultipleWriters => "multiple_writers",
            EndKind::WritersUntraced => "writers_untraced",
            EndKind::Dropped => "dropped",
            EndKind::SourceTableMissing => "source_table_missing",
            EndKind::Unknown => "unknown",
        }
    }

    /// Whether lineage may end here and be complete (a root or a declared table).
    pub fn is_complete(self) -> bool {
        matches!(self, EndKind::Root | EndKind::Declared)
    }
}

impl From<SourceEnd> for EndKind {
    fn from(end: SourceEnd) -> Self {
        match end {
            SourceEnd::Root => EndKind::Root,
            SourceEnd::Declared => EndKind::Declared,
            SourceEnd::NoProducer => EndKind::NoProducer,
            SourceEnd::MultipleWriters => EndKind::MultipleWriters,
            SourceEnd::WritersUntraced => EndKind::WritersUntraced,
            SourceEnd::Dropped => EndKind::Dropped,
            SourceEnd::Missing => EndKind::SourceTableMissing,
        }
    }
}

/// One upstream column the lineage ends on, and how it ends.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LineageEnd {
    pub table: String,
    pub column: String,
    /// The struct field path below `column`, dotted, when the lineage reads one field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    pub end: EndKind,
    /// Why an [`EndKind::Unknown`] end could not be followed (a reason code).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// One column upstream of a row's column, on the way to its ends: an intermediate table of a
/// script, a job-built table, a model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainStep {
    /// How many hops upstream of the row's column (1: a direct source).
    pub depth: usize,
    pub table: String,
    pub column: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    /// The job whose step writes this table (for a table with several writers, the writer this
    /// step goes through).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<u32>,
    /// The script statements that build this table.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub statements: Vec<usize>,
    pub lifecycle: TableLifecycle,
    pub status: LineageStatus,
    pub transform: Transform,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expression: Option<String>,
    /// Why the step is unknown, as a reason code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The columns this step is built from, one hop further up (fully qualified keys).
    pub sources: Vec<ColumnRef>,
    /// The step's row filters could not be worked out.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub filters_unknown: bool,
}

/// A step of a shared chain, without the depth that depends on the row it is reached from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedChainStep {
    /// The step's number: its index in [`LineageTable::chain_steps`].
    pub id: usize,
    pub table: String,
    pub column: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub statements: Vec<usize>,
    pub lifecycle: TableLifecycle,
    pub status: LineageStatus,
    pub transform: Transform,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expression: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub sources: Vec<ColumnRef>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub filters_unknown: bool,
}

/// A row's use of a [`SharedChainStep`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainRef {
    /// The step's number ([`SharedChainStep::id`]).
    pub step: usize,
    /// How many hops upstream of the row's column it is (1: a direct source).
    pub depth: usize,
}

/// One reason a row's lineage is incomplete: the kind, where it is and what was found.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RowGap {
    pub kind: IncompleteKind,
    /// The reason code as the analysis gave it.
    pub reason: String,
    /// The table and column the gap is at.
    pub table: String,
    pub column: String,
    /// The job that builds that column, when one does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    /// What the gap means here, in words (never SQL text).
    pub detail: String,
}

impl RowGap {
    /// Whether this gap makes the row incomplete (unknown row filters do not).
    pub fn breaks_completeness(&self) -> bool {
        self.kind != IncompleteKind::FiltersUnknown
    }
}

/// A row filter with the table whose query applies it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowFilter {
    pub table: String,
    #[serde(flatten)]
    pub filter: ColumnFilter,
}

/// A known column list a model used on the way to a row's column: a `*` expanded or an `INSERT`
/// mapped by position, with where the columns came from.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct RowExpansion {
    /// The model whose query used the list.
    pub model: String,
    #[serde(flatten)]
    pub expansion: SchemaExpansion,
}

/// One row of the column lineage table: one column of one table as one writer (or the union of
/// the writers) builds it, traced to its ends. Field names are the stable column names of the
/// exports ([`COLUMN_ROW_FIELDS`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineageColumnRow {
    /// The table key (`project.dataset.table`, or a script-local `_script_…` key for a temporary
    /// table).
    pub table: String,
    pub column: String,
    /// `writer` (one writer's lineage) or `union` (every writer's).
    pub view: RowKind,
    /// The job id of the writer's latest run.
    pub writer_job_id: Option<String>,
    /// The writer's step in its job.
    pub writer_step: Option<u32>,
    /// The script statements of the writer that build the table.
    pub statements: Vec<usize>,
    /// `create_table`, `insert`, `merge`, `update`, `select`, `copy`, ... (empty for a project
    /// model).
    pub statement_kind: Option<String>,
    /// The end time of the writer's latest run: the version of the table this row describes.
    pub writer_last_end_time: Option<String>,
    /// The start (or creation) time of the writer's latest run.
    pub writer_last_run: Option<String>,
    /// The start (or creation) time of the writer's earliest run.
    pub writer_first_run: Option<String>,
    /// How many runs of the writer the history folded into it.
    pub writer_runs: Option<usize>,
    /// Every known writer of the table (traced or not).
    pub writers_total: usize,
    /// The writers whose lineage is known.
    pub writers_traced: usize,
    /// The table has writers whose lineage is not known (`writers_traced < writers_total`), other
    /// than job writers set aside because a project model builds the table.
    pub writers_untraced: bool,
    /// Whether the table outlives the script that builds it.
    pub lifecycle: TableLifecycle,
    pub status: LineageStatus,
    pub transform: Transform,
    /// The SQL expression that computes the column, when it was worked out.
    pub expression: Option<String>,
    /// The grain the value is computed at (`GROUP BY` keys; `[]` for one aggregate over all
    /// rows), when it is aggregated.
    pub aggregation_keys: Option<Vec<String>>,
    /// The columns the value is built from, one hop back (fully qualified keys).
    pub sources: Vec<ColumnRef>,
    /// Every column upstream on the way to the ends, nearest first (empty with
    /// [`ChainOutput::Shared`] or [`ChainOutput::Omit`]).
    pub chain: Vec<ChainStep>,
    /// With [`ChainOutput::Shared`]: the chain as references to [`LineageTable::chain_steps`],
    /// in the order of the `chain` it replaces.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chain_refs: Vec<ChainRef>,
    /// Where the lineage ends and how.
    pub ends: Vec<LineageEnd>,
    /// The root tables the lineage reached.
    pub roots_reached: Vec<String>,
    /// The row filters of the column's own query and every step upstream.
    pub filters: Vec<RowFilter>,
    /// Tables on the way whose row filters could not be worked out.
    pub filters_unknown: Vec<String>,
    /// The writer's row-scope conditions (`DELETE … WHERE`, a `MERGE`'s `ON` and
    /// `WHEN … THEN DELETE`).
    pub row_scope: Vec<ColumnFilter>,
    /// The `*` expansions and positional `INSERT` mappings on the way, with where their column
    /// lists came from (a `snapshot` entry has the snapshot's `captured_at`).
    pub expansions: Vec<RowExpansion>,
    /// Every column on the way was traced and every end is a root or declared.
    pub complete: bool,
    /// The distinct [`IncompleteKind`] codes of `incomplete`, sorted.
    pub incomplete_kinds: Vec<String>,
    /// Every gap, with its kind, where it is and what it means.
    pub incomplete: Vec<RowGap>,
}

/// One row of the table-status table: one table any loaded SQL reads or writes. Field names are
/// the stable column names of the exports ([`TABLE_ROW_FIELDS`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineageTableRow {
    pub table: String,
    pub status: TableStatusKind,
    /// The lifecycle of a table a loaded script builds.
    pub lifecycle: Option<TableLifecycle>,
    /// It matches the roots.
    pub root: bool,
    /// The root pattern it matches.
    pub root_pattern: Option<String>,
    /// The project declares it.
    pub declared: bool,
    /// Every writer: models and job writers, traced or not, with job ids and end times.
    pub writers: Vec<TableProducer>,
    pub writers_total: usize,
    pub writers_traced: usize,
    /// The latest end time of any of its writers.
    pub last_end_time: Option<String>,
    /// The models that read it (the first `detail_job_ids` of them in a compact table).
    pub readers: Vec<String>,
    /// How many models read it, when `readers` is cut short (a compact table).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readers_total: Option<usize>,
    /// How many column rows the table has (0 when it is not a target or has no lineage).
    pub column_rows: usize,
    /// How many of those are complete.
    pub complete_rows: usize,
    /// Codes of what decided its status, and `writers_untraced` / `writer_outside_window` notes.
    pub notes: Vec<String>,
    /// The status in words.
    pub detail: String,
}

/// Counts for review.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineageSummary {
    pub column_rows: usize,
    pub complete_rows: usize,
    pub incomplete_rows: usize,
    /// Rows having each kind of gap, by [`IncompleteKind`] code.
    pub rows_by_kind: BTreeMap<String, usize>,
    pub tables: usize,
    /// Tables with column rows.
    pub tables_with_rows: usize,
    /// Tables by [`TableStatusKind`] code.
    pub tables_by_status: BTreeMap<String, usize>,
    /// Every column row is complete and nothing is in `gaps`.
    #[serde(default)]
    pub complete: bool,
    /// What was loaded and could not be followed, so rows may be missing: a statement that was
    /// not read, a `CALL` without its procedure, a table function without its definition.
    #[serde(default)]
    pub gaps: Vec<LineageTableGap>,
}

/// A gap of the loaded project and jobs that makes the lineage incomplete.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LineageTableGap {
    /// The table, job or file.
    pub asset: String,
    /// The diagnostic code ([`crate::ASSET_FAILURE_CODES`]).
    pub code: String,
}

/// What a lineage table was built from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineageTableSource {
    /// The job-history inputs, by name.
    pub job_sources: Vec<String>,
    /// How many jobs (scripts, folded runs counted once, and jobs without text) were loaded.
    pub jobs: usize,
    pub window: HistoryWindow,
    pub roots: Vec<String>,
    pub targets: Vec<String>,
    /// The warehouse schema snapshot's source name.
    pub snapshot_source: Option<String>,
    /// When the snapshot was captured, as the caller gave it.
    pub snapshot_captured_at: Option<String>,
}

/// A complete, honest warehouse column-lineage table. See the [module docs](self).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineageTable {
    pub inputs: LineageTableSource,
    /// Column rows, by table, writer, then column order.
    pub columns: Vec<LineageColumnRow>,
    /// Table rows, by table key.
    pub tables: Vec<LineageTableRow>,
    pub summary: LineageSummary,
    /// With [`ChainOutput::Shared`]: every distinct chain step once, by number.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chain_steps: Vec<SharedChainStep>,
}

// ------------------------------------------------------------------------ building

/// A chain step by table, column, field path, job and step.
type StepKey = (String, String, Vec<String>, Option<String>, Option<u32>);

/// What is upstream of one column, worked out once and shared by every row that reads it.
#[derive(Debug, Default)]
struct Upstream {
    steps: Vec<ChainStep>,
    ends: Vec<LineageEnd>,
    gaps: Vec<RowGap>,
    filters: Vec<RowFilter>,
    filters_unknown: BTreeSet<String>,
    roots: BTreeSet<String>,
    expansions: Vec<RowExpansion>,
    complete: bool,
}

struct Builder<'p> {
    pipeline: &'p Pipeline,
    options: &'p LineageTableOptions,
    ends: EndClassifier<'p>,
    expansions: &'p BTreeMap<String, Vec<SchemaExpansion>>,
    records: &'p BTreeMap<ColumnRef, ColumnLineage>,
    /// Each job writer by job id, for the run fields of a model loaded from a job.
    runs: HashMap<&'p str, &'p TableWriter>,
    memo: HashMap<ColumnRef, Arc<Upstream>>,
}

impl LineageTable {
    /// Build the table from a loaded pipeline (jobs, snapshot and project already in it).
    pub fn from_pipeline(pipeline: &Pipeline, options: &LineageTableOptions) -> LineageTable {
        // with targets, column-trace only their upstream cone (the table graph stays whole)
        let scoped;
        let pipeline = if options.targets.is_all() || pipeline.is_trace_scoped() {
            pipeline
        } else {
            let mut copy = pipeline.clone();
            copy.trace_upstream_of(|key| options.targets.matches(key));
            scoped = copy;
            &scoped
        };
        let statuses = pipeline.table_statuses(&options.roots);
        let mut builder = Builder {
            pipeline,
            options,
            ends: EndClassifier::new(pipeline, &options.roots),
            expansions: pipeline.schema_expansions(),
            records: pipeline.explain_lineage(),
            runs: pipeline
                .job_writers
                .values()
                .flat_map(|w| w.writers.iter())
                .map(|w| (w.job_id.as_str(), w))
                .collect(),
            memo: HashMap::new(),
        };
        let reports: BTreeMap<String, TableWriterReport> = pipeline
            .all_table_writers()
            .into_iter()
            .map(|r| (r.table.clone(), r))
            .collect();

        // tables that get column rows: every table with a status or lineage, filtered
        let mut targets: BTreeSet<&str> = statuses.keys().map(String::as_str).collect();
        let mut previous = "";
        for r in builder.records.keys() {
            if r.table != previous {
                targets.insert(r.table.as_str());
                previous = r.table.as_str();
            }
        }
        let mut columns: Vec<LineageColumnRow> = Vec::new();
        for table in targets {
            if !options.targets.matches(table) {
                continue;
            }
            let report = reports.get(table);
            if matches!(options.rows, RowView::PerWriter | RowView::Both) {
                builder.writer_rows(table, report, &mut columns);
            }
            if matches!(options.rows, RowView::Union | RowView::Both) {
                builder.union_rows(table, report, &mut columns);
            }
        }

        // table rows: every referenced table when all are targets, else the targets and every
        // table their rows reach
        let mut wanted: BTreeSet<String> = BTreeSet::new();
        for row in &columns {
            wanted.insert(row.table.clone());
            wanted.extend(row.sources.iter().map(|s| s.table.clone()));
            wanted.extend(row.chain.iter().map(|s| s.table.clone()));
            wanted.extend(row.ends.iter().map(|e| e.table.clone()));
        }
        if options.targets.is_all() {
            wanted.extend(statuses.keys().cloned());
        } else {
            wanted.extend(
                statuses
                    .keys()
                    .filter(|t| options.targets.matches(t))
                    .cloned(),
            );
        }
        let mut counts: HashMap<&str, (usize, usize)> = HashMap::new();
        for row in &columns {
            let entry = counts.entry(row.table.as_str()).or_default();
            entry.0 += 1;
            entry.1 += usize::from(row.complete);
        }
        let mut tables: Vec<LineageTableRow> = wanted
            .iter()
            .map(|table| {
                let (rows, complete) = counts.get(table.as_str()).copied().unwrap_or_default();
                builder.table_row(
                    table,
                    statuses.get(table),
                    reports.get(table),
                    rows,
                    complete,
                )
            })
            .collect();
        let chain_steps = shape_output(&mut columns, &mut tables, options);

        let mut summary = LineageSummary {
            column_rows: columns.len(),
            complete_rows: columns.iter().filter(|r| r.complete).count(),
            tables: tables.len(),
            tables_with_rows: tables.iter().filter(|t| t.column_rows > 0).count(),
            ..LineageSummary::default()
        };
        summary.incomplete_rows = summary.column_rows - summary.complete_rows;
        let blocking: BTreeSet<LineageTableGap> = pipeline
            .completeness()
            .gaps
            .iter()
            .filter(|gap| gap.blocking && gap.effect.iter().any(|view| view == "lineage"))
            .map(|gap| LineageTableGap {
                asset: gap.asset.clone(),
                code: gap.code.clone(),
            })
            .collect();
        summary.gaps = blocking.into_iter().collect();
        summary.complete = summary.incomplete_rows == 0 && summary.gaps.is_empty();
        for row in &columns {
            for kind in &row.incomplete_kinds {
                *summary.rows_by_kind.entry(kind.clone()).or_default() += 1;
            }
        }
        for t in &tables {
            *summary
                .tables_by_status
                .entry(t.status.code().to_string())
                .or_default() += 1;
        }
        let snapshot = pipeline.warehouse_schema.as_ref();
        LineageTable {
            inputs: LineageTableSource {
                job_sources: Vec::new(),
                jobs: 0,
                window: options.window.clone(),
                roots: options.roots.patterns().to_vec(),
                targets: options.targets.patterns().to_vec(),
                snapshot_source: snapshot
                    .map(|s| s.source().to_string())
                    .filter(|s| !s.is_empty()),
                snapshot_captured_at: snapshot.and_then(|s| s.captured_at().map(str::to_string)),
            },
            columns,
            tables,
            summary,
            chain_steps,
        }
    }

    /// The column rows of one table.
    pub fn table_columns<'a>(
        &'a self,
        table: &'a str,
    ) -> impl Iterator<Item = &'a LineageColumnRow> + 'a {
        self.columns.iter().filter(move |r| r.table == table)
    }

    /// The table row of one table.
    pub fn table(&self, table: &str) -> Option<&LineageTableRow> {
        self.tables
            .binary_search_by(|t| t.table.as_str().cmp(table))
            .ok()
            .map(|i| &self.tables[i])
    }
}

impl<'p> Builder<'p> {
    /// The lineage records of a table's model, in output column order.
    fn model_records(&self, table: &str) -> Vec<&'p ColumnLineage> {
        let start = ColumnRef::new(table, "");
        let mut found: Vec<&ColumnLineage> = self
            .records
            .range(start..)
            .take_while(|(k, _)| k.table == table)
            .filter(|(k, _)| k.path.is_empty())
            .map(|(_, v)| v)
            .collect();
        let order = self.pipeline.output_columns(table);
        if !order.is_empty() {
            let position = |name: &str| {
                order
                    .iter()
                    .position(|o| o.eq_ignore_ascii_case(name))
                    .unwrap_or(usize::MAX)
            };
            found.sort_by(|x, y| {
                (position(&x.column.column), &x.column.column)
                    .cmp(&(position(&y.column.column), &y.column.column))
            });
        }
        found
    }

    fn lifecycle(&self, table: &str) -> TableLifecycle {
        self.pipeline
            .models
            .get(table)
            .map(|m| m.lifecycle)
            .unwrap_or_default()
    }

    /// One row per writer and column: each traced job writer's own records, or the model's
    /// records for a table no job writer traces.
    fn writer_rows(
        &mut self,
        table: &str,
        report: Option<&TableWriterReport>,
        out: &mut Vec<LineageColumnRow>,
    ) {
        let lifecycle = self.lifecycle(table);
        let job_table = report.filter(|r| r.kept_model.is_none());
        if let Some(report) = job_table {
            for lineage in &report.writers {
                for record in &lineage.columns {
                    let row = self.row(
                        table,
                        record,
                        RowKind::Writer,
                        Some(&lineage.writer),
                        report,
                        lifecycle,
                        &lineage.row_scope,
                    );
                    out.push(row);
                }
            }
            return;
        }
        let records = self.model_records(table);
        if records.is_empty() {
            return;
        }
        let single = single_report(table, report);
        let report = report.unwrap_or(&single);
        for record in records {
            let row = self.row(table, record, RowKind::Writer, None, report, lifecycle, &[]);
            out.push(row);
        }
    }

    /// One row per column with the table's unioned lineage.
    fn union_rows(
        &mut self,
        table: &str,
        report: Option<&TableWriterReport>,
        out: &mut Vec<LineageColumnRow>,
    ) {
        let records = self.model_records(table);
        if records.is_empty() {
            return;
        }
        let lifecycle = self.lifecycle(table);
        let single = single_report(table, report);
        let report = report.unwrap_or(&single);
        let valued: Vec<&TableWriter> = report
            .writers
            .iter()
            .map(|w| &w.writer)
            .filter(|w| w.writes_values())
            .collect();
        let writer = match valued.as_slice() {
            [one] if report.kept_model.is_none() => Some(*one),
            _ => None,
        };
        let scope: Vec<ColumnFilter> = report
            .writers
            .iter()
            .flat_map(|w| w.row_scope.iter().cloned())
            .fold(Vec::new(), |mut acc, f| {
                if !acc.contains(&f) {
                    acc.push(f);
                }
                acc
            });
        for record in records {
            let mut row = self.row(
                table,
                record,
                RowKind::Union,
                writer,
                report,
                lifecycle,
                &scope,
            );
            if report.writers_traced < report.writers_total && report.kept_model.is_none() {
                let untraced: Vec<String> = report
                    .untraced
                    .iter()
                    .map(|u| format!("job {} ({})", u.job_id, u.reason.as_str()))
                    .collect();
                row.incomplete.push(RowGap {
                    kind: IncompleteKind::WritersUntraced,
                    reason: "job_writer_untraced".into(),
                    table: table.to_string(),
                    column: record.column.column.clone(),
                    job_id: None,
                    detail: format!(
                        "{} of {} known writers of {table} are not traced ({}); the union leaves out what they write",
                        report.writers_total - report.writers_traced,
                        report.writers_total,
                        untraced.join(", ")
                    ),
                });
                finish(&mut row);
            }
            out.push(row);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn row(
        &mut self,
        table: &str,
        record: &ColumnLineage,
        view: RowKind,
        writer: Option<&TableWriter>,
        report: &TableWriterReport,
        lifecycle: TableLifecycle,
        row_scope: &[ColumnFilter],
    ) -> LineageColumnRow {
        let model = self.pipeline.models.get(table);
        let job_id = writer
            .map(|w| w.job_id.clone())
            .or_else(|| (view == RowKind::Writer).then(|| model.and_then(|m| m.job_id.clone()))?);
        let step = writer
            .map(|w| w.step)
            .or_else(|| (view == RowKind::Writer).then(|| model.and_then(|m| m.job_step))?);
        let statements = match writer {
            Some(w) if !w.statements.is_empty() => w.statements.clone(),
            Some(w) => vec![w.statement],
            None if view == RowKind::Writer => {
                model.map(|m| m.job_statements.clone()).unwrap_or_default()
            }
            None => Vec::new(),
        };
        // a model loaded from a job with no writer record (a project table) still has its run
        let run = writer.or_else(|| {
            (view == RowKind::Writer)
                .then(|| job_id.as_deref().and_then(|j| self.run_of(j)))
                .flatten()
        });
        let mut row = LineageColumnRow {
            table: table.to_string(),
            column: record.column.column.clone(),
            view,
            writer_job_id: job_id.clone(),
            writer_step: step,
            statements,
            statement_kind: writer
                .map(|w| w.statement_kind.clone())
                .filter(|k| !k.is_empty()),
            writer_last_end_time: run.and_then(|w| w.last_end_time.clone()),
            writer_last_run: run.and_then(|w| w.last_run.clone()),
            writer_first_run: run.and_then(|w| w.first_run.clone()),
            writer_runs: run.map(|w| w.runs),
            writers_total: report.writers_total,
            writers_traced: report.writers_traced,
            writers_untraced: report.writers_traced < report.writers_total
                && report.kept_model.is_none(),
            lifecycle,
            status: record.status,
            transform: record.transform,
            expression: record.expression.clone(),
            aggregation_keys: record.aggregation_keys.clone(),
            sources: record.sources.iter().cloned().collect(),
            chain: Vec::new(),
            chain_refs: Vec::new(),
            ends: Vec::new(),
            roots_reached: Vec::new(),
            filters: Vec::new(),
            filters_unknown: Vec::new(),
            row_scope: row_scope.to_vec(),
            expansions: Vec::new(),
            complete: record.status != LineageStatus::Unknown,
            incomplete_kinds: Vec::new(),
            incomplete: Vec::new(),
        };
        if record.status == LineageStatus::Unknown {
            let reason = record.reason.clone().unwrap_or_else(|| "unknown".into());
            row.incomplete
                .push(self.gap(&reason, &record.column, job_id.clone()));
        }
        match &record.filters {
            Some(found) => {
                for f in found {
                    let entry = RowFilter {
                        table: table.to_string(),
                        filter: f.clone(),
                    };
                    if !row.filters.contains(&entry) {
                        row.filters.push(entry);
                    }
                }
            }
            None => {
                row.filters_unknown.push(table.to_string());
                if record.status != LineageStatus::Unknown {
                    row.incomplete.push(self.gap(
                        "filters_unknown",
                        &record.column,
                        job_id.clone(),
                    ));
                }
            }
        }
        row.expansions
            .extend(self.expansions_at(table, &record.column, &record.sources));

        let mut chain: BTreeMap<StepKey, ChainStep> = BTreeMap::new();
        let mut ends: BTreeSet<LineageEnd> = BTreeSet::new();
        let mut roots: BTreeSet<String> = BTreeSet::new();
        let mut filters_unknown: BTreeSet<String> = row.filters_unknown.iter().cloned().collect();
        for source in &record.sources {
            let up = self.upstream(source);
            row.complete &= up.complete;
            for step in &up.steps {
                let key = (
                    step.table.clone(),
                    step.column.clone(),
                    step.field.iter().cloned().collect::<Vec<_>>(),
                    step.job_id.clone(),
                    step.step,
                );
                match chain.get_mut(&key) {
                    Some(found) => found.depth = found.depth.min(step.depth),
                    None => {
                        chain.insert(key, step.clone());
                    }
                }
            }
            ends.extend(up.ends.iter().cloned());
            roots.extend(up.roots.iter().cloned());
            filters_unknown.extend(up.filters_unknown.iter().cloned());
            for f in &up.filters {
                if !row.filters.contains(f) {
                    row.filters.push(f.clone());
                }
            }
            for e in &up.expansions {
                if !row.expansions.contains(e) {
                    row.expansions.push(e.clone());
                }
            }
            row.incomplete.extend(up.gaps.iter().cloned());
        }
        let mut chain: Vec<ChainStep> = chain.into_values().collect();
        chain.sort_by(|a, b| {
            (a.depth, &a.table, &a.column, &a.job_id, a.step)
                .cmp(&(b.depth, &b.table, &b.column, &b.job_id, b.step))
        });
        row.chain = chain;
        row.ends = ends.into_iter().collect();
        row.roots_reached = roots.into_iter().collect();
        row.filters_unknown = filters_unknown.into_iter().collect();
        finish(&mut row);
        row
    }

    /// The run fields of the job writer with this job id, from any table it writes.
    fn run_of(&self, job_id: &str) -> Option<&'p TableWriter> {
        self.runs.get(job_id).copied()
    }

    /// What is upstream of `source`, memoized.
    fn upstream(&mut self, source: &ColumnRef) -> Arc<Upstream> {
        if let Some(found) = self.memo.get(source) {
            return Arc::clone(found);
        }
        let computed = Arc::new(self.compute_upstream(source));
        self.memo.insert(source.clone(), Arc::clone(&computed));
        computed
    }

    fn compute_upstream(&self, source: &ColumnRef) -> Upstream {
        let mut up = Upstream {
            complete: true,
            ..Upstream::default()
        };
        if self.ends.is_root(&source.table) {
            up.ends.push(end_of(source, EndKind::Root, None));
            up.roots.insert(source.table.clone());
            return up;
        }
        let trace = self.pipeline.trace_column_inner(source, Some(&self.ends));
        if trace.hops.is_empty() && trace.unknown.is_empty() {
            // a column of a table with no model: classify the table
            let end = self.ends.end(&source.table);
            up.ends.push(end_of(source, end.into(), None));
            if let Some(kind) = end.kind() {
                up.complete = false;
                up.gaps.push(RowGap {
                    detail: self.detail(&kind, &source.table),
                    kind,
                    reason: end.code().to_string(),
                    table: source.table.clone(),
                    column: source.dotted(),
                    job_id: None,
                });
            }
            return up;
        }
        up.complete = trace.complete();
        // depth of each column: the source is one hop up from the row's column
        let mut depth: HashMap<&ColumnRef, usize> = HashMap::new();
        depth.insert(source, 1);
        for hop in &trace.hops {
            let d = depth.get(&hop.column).copied().unwrap_or(1);
            for s in &hop.sources {
                depth.entry(s).or_insert(d + 1);
            }
        }
        for hop in &trace.hops {
            let d = depth.get(&hop.column).copied().unwrap_or(1);
            up.steps.push(chain_step(hop, d));
            if hop.status == LineageStatus::Unknown && hop.sources.is_empty() {
                up.ends
                    .push(end_of(&hop.column, EndKind::Unknown, hop.reason.clone()));
            }
            up.expansions
                .extend(self.expansions_at(&hop.model, &hop.column, hop.sources.iter()));
        }
        for (column, end) in &trace.ends {
            up.ends.push(end_of(column, (*end).into(), None));
        }
        up.roots = trace.roots_reached();
        up.filters_unknown = trace.filters_unknown.iter().cloned().collect();
        for (table, filter) in &trace.filters {
            up.filters.push(RowFilter {
                table: table.clone(),
                filter: filter.clone(),
            });
        }
        for gap in trace.incompleteness() {
            up.gaps.push(RowGap {
                detail: self.detail(&gap.kind, &gap.at.table),
                kind: gap.kind,
                reason: gap.reason,
                table: gap.at.table.clone(),
                column: gap.at.dotted(),
                job_id: gap.job_id,
            });
        }
        up
    }

    fn gap(&self, reason: &str, at: &ColumnRef, job_id: Option<String>) -> RowGap {
        let kind = IncompleteKind::from_reason(reason);
        RowGap {
            detail: self.detail(&kind, &at.table),
            kind,
            reason: reason.to_string(),
            table: at.table.clone(),
            column: at.dotted(),
            job_id,
        }
    }

    /// The expansions `model` made over a table one of `sources` comes from (a `*`), or onto
    /// `column`'s own table (an `INSERT` mapped by position).
    fn expansions_at<'s>(
        &self,
        model: &str,
        column: &ColumnRef,
        sources: impl IntoIterator<Item = &'s ColumnRef>,
    ) -> Vec<RowExpansion> {
        let Some(found) = self.expansions.get(model) else {
            return Vec::new();
        };
        let sources: Vec<&ColumnRef> = sources.into_iter().collect();
        let lists = |e: &SchemaExpansion, name: &str| {
            e.columns.iter().any(|c| c.eq_ignore_ascii_case(name))
        };
        found
            .iter()
            .filter(|e| match e.kind {
                ExpansionKind::Star => sources.iter().any(|s| {
                    (s.table.eq_ignore_ascii_case(&e.table) || s.table.ends_with(&e.table))
                        && lists(e, &s.column)
                }),
                ExpansionKind::InsertColumns => lists(e, &column.column),
            })
            .map(|e| RowExpansion {
                model: model.to_string(),
                expansion: e.clone(),
            })
            .collect()
    }

    /// What a gap of `kind` at `table` means.
    fn detail(&self, kind: &IncompleteKind, table: &str) -> String {
        let window = self.options.window.describe();
        match kind {
            IncompleteKind::NoProducer => format!(
                "no loaded job wrote {table} {window}, and it is not a root or declared; load the history of the job that builds it, or add it to the roots"
            ),
            IncompleteKind::SourceMissing => format!(
                "{table} is not in the warehouse schema snapshot, which covers its dataset: the table does not exist (any more)"
            ),
            IncompleteKind::Dropped => {
                format!("{table} was dropped; its lineage is the definition of the script that built it")
            }
            IncompleteKind::WritersUntraced => format!(
                "{table} has known writers whose lineage could not be read (no query text, a CALL not inlined, dynamic SQL or SQL that could not be read)"
            ),
            IncompleteKind::MultipleWriters => {
                format!("{table} has several writers and none was chosen")
            }
            other => format!("{} at {table}", kind_detail(other)),
        }
    }

    fn table_row(
        &self,
        table: &str,
        status: Option<&TableStatus>,
        report: Option<&TableWriterReport>,
        column_rows: usize,
        complete_rows: usize,
    ) -> LineageTableRow {
        let fallback;
        let status = match status {
            Some(s) => s,
            None => {
                fallback = TableStatus {
                    kind: if self.ends.is_root(table) {
                        TableStatusKind::Root
                    } else {
                        TableStatusKind::NoWriterInWindow
                    },
                    writers: Vec::new(),
                    readers: BTreeSet::new(),
                    root: self.ends.is_root(table),
                    declared: self.pipeline.sources.contains_key(table),
                    notes: Vec::new(),
                };
                &fallback
            }
        };
        let (writers_total, writers_traced) = match report {
            Some(r) => (r.writers_total, r.writers_traced),
            None => (
                status.writers.len(),
                status.writers.iter().filter(|w| w.traced).count(),
            ),
        };
        let mut notes = status.notes.clone();
        if writers_traced < writers_total && report.is_none_or(|r| r.kept_model.is_none()) {
            notes.push("writers_untraced".into());
        }
        let window = &self.options.window;
        if window.is_bounded()
            && status.writers.iter().any(|w| {
                w.last_end_time
                    .as_deref()
                    .is_some_and(|t| !window.contains(t))
            })
        {
            notes.push("writer_outside_window".into());
        }
        notes.sort();
        notes.dedup();
        let last_end_time = status
            .writers
            .iter()
            .filter_map(|w| w.last_end_time.clone())
            .max();
        let root_pattern = self
            .options
            .roots
            .matching_pattern(table)
            .map(str::to_string)
            .filter(|_| status.root);
        let lifecycle = self
            .pipeline
            .models
            .get(table)
            .filter(|m| m.job_id.is_some())
            .map(|m| m.lifecycle);
        let detail = self.table_detail(
            table,
            status,
            writers_total,
            writers_traced,
            root_pattern.as_deref(),
        );
        LineageTableRow {
            table: table.to_string(),
            status: status.kind,
            lifecycle,
            root: status.root,
            root_pattern,
            declared: status.declared,
            writers: status.writers.clone(),
            writers_total,
            writers_traced,
            last_end_time,
            readers: status.readers.iter().cloned().collect(),
            readers_total: None,
            column_rows,
            complete_rows,
            notes,
            detail,
        }
    }

    fn table_detail(
        &self,
        table: &str,
        status: &TableStatus,
        total: usize,
        traced: usize,
        pattern: Option<&str>,
    ) -> String {
        let window = self.options.window.describe();
        let jobs = |only_traced: bool| {
            let ids: BTreeSet<&str> = status
                .writers
                .iter()
                .filter(|w| !only_traced || w.traced)
                .filter_map(|w| w.job_id.as_deref())
                .collect();
            let cap = self.options.detail_job_ids;
            if ids.is_empty() {
                String::new()
            } else if ids.len() <= cap {
                format!(" (jobs {})", ids.into_iter().collect::<Vec<_>>().join(", "))
            } else if cap == 0 {
                format!(" ({} jobs)", ids.len())
            } else {
                let more = ids.len() - cap;
                let shown: Vec<&str> = ids.into_iter().take(cap).collect();
                format!(" (jobs {} and {more} more)", shown.join(", "))
            }
        };
        let untraced = if traced < total {
            format!(
                "; {} of {total} known writers are not traced",
                total - traced
            )
        } else {
            String::new()
        };
        match status.kind {
            TableStatusKind::Root => format!(
                "a root (matches {}): lineage is meant to end here",
                pattern.unwrap_or(table)
            ),
            TableStatusKind::Dropped => format!(
                "built and later dropped by a loaded script{}; its lineage is kept, but the table no longer exists",
                jobs(false)
            ),
            TableStatusKind::Temporary => format!(
                "a temporary table of a loaded script{}; it is gone when the script ends",
                jobs(false)
            ),
            TableStatusKind::Produced => format!(
                "written by {traced} traced writer(s){}{untraced}",
                jobs(true)
            ),
            TableStatusKind::Missing => {
                let when = self
                    .pipeline
                    .warehouse_schema
                    .as_ref()
                    .and_then(|s| s.captured_at())
                    .map(|t| format!(" captured at {t}"))
                    .unwrap_or_default();
                format!("not in the warehouse schema snapshot{when}, which covers its dataset: the table does not exist")
            }
            TableStatusKind::WritersUntraced => format!(
                "loaded jobs write it{}, but none of their writes could be traced",
                jobs(false)
            ),
            TableStatusKind::MultipleWriters => {
                "several loaded writers build it and none was chosen".to_string()
            }
            TableStatusKind::OpaqueView => {
                "a view whose definition is not loaded; what it reads is not seen".to_string()
            }
            TableStatusKind::Declared => {
                format!("declared by the project; no loaded job wrote it {window}")
            }
            TableStatusKind::NoWriterInWindow => format!(
                "no loaded job wrote it {window}, and it is not a root or declared"
            ),
        }
    }
}

/// Write the chains of the column rows as the options say and drop the bulky detail of a compact
/// table. Returns the shared chain steps.
fn shape_output(
    columns: &mut [LineageColumnRow],
    tables: &mut [LineageTableRow],
    options: &LineageTableOptions,
) -> Vec<SharedChainStep> {
    let mut steps: Vec<SharedChainStep> = Vec::new();
    match (options.chains, options.compact) {
        (ChainOutput::Shared, _) => {
            let mut ids: HashMap<StepKey, usize> = HashMap::new();
            for row in columns.iter_mut() {
                for step in std::mem::take(&mut row.chain) {
                    let key: StepKey = (
                        step.table.clone(),
                        step.column.clone(),
                        step.field.iter().cloned().collect(),
                        step.job_id.clone(),
                        step.step,
                    );
                    let id = *ids.entry(key).or_insert_with(|| {
                        steps.push(SharedChainStep {
                            id: steps.len(),
                            table: step.table.clone(),
                            column: step.column.clone(),
                            field: step.field.clone(),
                            job_id: step.job_id.clone(),
                            step: step.step,
                            statements: step.statements.clone(),
                            lifecycle: step.lifecycle,
                            status: step.status,
                            transform: step.transform,
                            expression: step.expression.clone(),
                            reason: step.reason.clone(),
                            sources: step.sources.clone(),
                            filters_unknown: step.filters_unknown,
                        });
                        steps.len() - 1
                    });
                    row.chain_refs.push(ChainRef {
                        step: id,
                        depth: step.depth,
                    });
                }
            }
        }
        (ChainOutput::Omit, _) | (ChainOutput::Inline, true) => {
            for row in columns.iter_mut() {
                row.chain.clear();
            }
        }
        (ChainOutput::Inline, false) => {}
    }
    if options.compact {
        for row in columns.iter_mut() {
            for e in &mut row.expansions {
                e.expansion.columns.clear();
            }
        }
        let cap = options.detail_job_ids.max(1);
        for table in tables.iter_mut() {
            table.writers.truncate(cap);
            if table.readers.len() > cap {
                table.readers_total = Some(table.readers.len());
                table.readers.truncate(cap);
            }
        }
    }
    steps
}

/// A writer report for a table built by one model (a project model, or a job model whose
/// writers are not recorded).
fn single_report(table: &str, report: Option<&TableWriterReport>) -> TableWriterReport {
    report.cloned().unwrap_or_else(|| TableWriterReport {
        table: table.to_string(),
        writers_total: 1,
        writers_traced: 1,
        writers: Vec::new(),
        untraced: Vec::new(),
        kept_model: None,
    })
}

fn end_of(column: &ColumnRef, end: EndKind, reason: Option<String>) -> LineageEnd {
    LineageEnd {
        table: column.table.clone(),
        column: column.column.clone(),
        field: (!column.path.is_empty()).then(|| column.path.join(".")),
        end,
        reason,
    }
}

fn chain_step(hop: &TraceHop, depth: usize) -> ChainStep {
    ChainStep {
        depth,
        table: hop.column.table.clone(),
        column: hop.column.column.clone(),
        field: (!hop.column.path.is_empty()).then(|| hop.column.path.join(".")),
        job_id: hop.job_id.clone(),
        step: hop.step,
        statements: hop.statements.clone(),
        lifecycle: hop.lifecycle,
        status: hop.status,
        transform: hop.transform,
        expression: hop.expression.clone(),
        reason: hop.reason.clone(),
        sources: hop.sources.clone(),
        filters_unknown: hop.filters_unknown,
    }
}

/// Sort and de-duplicate the gaps, set `incomplete_kinds`, and make `complete` false when a gap
/// that counts is present.
fn finish(row: &mut LineageColumnRow) {
    row.incomplete.sort();
    row.incomplete.dedup();
    if row.incomplete.iter().any(RowGap::breaks_completeness) {
        row.complete = false;
    }
    let kinds: BTreeSet<&str> = row.incomplete.iter().map(|g| g.kind.code()).collect();
    row.incomplete_kinds = kinds.into_iter().map(str::to_string).collect();
}

/// What each kind of gap means, in words.
pub fn kind_detail(kind: &IncompleteKind) -> &'static str {
    match kind {
        IncompleteKind::FiltersUnknown => "the row filters could not be worked out",
        IncompleteKind::UnexpandedStar => {
            "a SELECT * over a table whose columns are not known (supply a warehouse schema snapshot)"
        }
        IncompleteKind::UnknownColumn => "the column is not among the known columns of its table",
        IncompleteKind::Unresolved => "a column reference could not be matched to one input",
        IncompleteKind::InsertColumnsUnknown => {
            "an INSERT without a column list into a table whose columns are not known"
        }
        IncompleteKind::TemporaryTable => "a script temporary table that could not be followed",
        IncompleteKind::Dropped => "the table was dropped",
        IncompleteKind::SourceMissing => "the table is not in the warehouse schema snapshot",
        IncompleteKind::OpaqueView => "a view whose definition is not loaded",
        IncompleteKind::UnparsedModel => "SQL that could not be read",
        IncompleteKind::CallNotInlined => "a CALL whose procedure body was not inlined",
        IncompleteKind::DynamicSql => "EXECUTE IMMEDIATE text not known before the script runs",
        IncompleteKind::Template => "a Dataform template expression that could not be resolved",
        IncompleteKind::UnsupportedSql => "SQL whose columns are not traced",
        IncompleteKind::TimeLimit => "column tracing was cut short by its time limit",
        IncompleteKind::NoProducer => "nothing loaded writes the table",
        IncompleteKind::MultipleWriters => "several writers and none chosen",
        IncompleteKind::WritersUntraced => "known writers whose lineage could not be read",
        IncompleteKind::Cycle => "the table is on a dependency cycle",
        IncompleteKind::Other(_) => "a gap this version does not classify",
    }
}

// ------------------------------------------------------------------------ export

/// A file format of the exports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportFormat {
    /// One JSON array of rows.
    Json,
    /// One JSON object per line (newline-delimited JSON, as BigQuery loads it).
    JsonLines,
    /// CSV with a header row; lists and nested values as JSON text, absent values empty.
    Csv,
}

impl ExportFormat {
    /// The format a file name's suffix names: `.csv`, `.jsonl` / `.ndjson`, else JSON.
    pub fn from_path(path: &Path) -> ExportFormat {
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        match ext.as_str() {
            "csv" => ExportFormat::Csv,
            "jsonl" | "ndjson" => ExportFormat::JsonLines,
            _ => ExportFormat::Json,
        }
    }
}

/// How a CSV cell holds a field: as text, or as JSON (numbers, booleans, lists, objects).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Cell {
    /// Text that is always present: an empty cell is an empty string.
    Text,
    /// Text that may be absent: an empty cell is absent.
    OptionalText,
    /// A number, boolean, list or object as JSON: an empty cell is absent.
    Json,
}

/// The column names of a column-row export, in order. Each is a field of [`LineageColumnRow`].
pub const COLUMN_ROW_FIELDS: &[&str] = &[
    "table",
    "column",
    "view",
    "writer_job_id",
    "writer_step",
    "statements",
    "statement_kind",
    "writer_last_end_time",
    "writer_last_run",
    "writer_first_run",
    "writer_runs",
    "writers_total",
    "writers_traced",
    "writers_untraced",
    "lifecycle",
    "status",
    "transform",
    "expression",
    "aggregation_keys",
    "sources",
    "chain",
    "ends",
    "roots_reached",
    "filters",
    "filters_unknown",
    "row_scope",
    "expansions",
    "complete",
    "incomplete_kinds",
    "incomplete",
];

/// Required text fields, then optional text fields; every other field is JSON.
const COLUMN_TEXT: (&[&str], &[&str]) = (
    &[
        "table",
        "column",
        "view",
        "lifecycle",
        "status",
        "transform",
    ],
    &[
        "writer_job_id",
        "statement_kind",
        "writer_last_end_time",
        "writer_last_run",
        "writer_first_run",
        "expression",
    ],
);

/// The column names of a table-row export, in order. Each is a field of [`LineageTableRow`].
pub const TABLE_ROW_FIELDS: &[&str] = &[
    "table",
    "status",
    "lifecycle",
    "root",
    "root_pattern",
    "declared",
    "writers",
    "writers_total",
    "writers_traced",
    "last_end_time",
    "readers",
    "column_rows",
    "complete_rows",
    "notes",
    "detail",
];

const TABLE_TEXT: (&[&str], &[&str]) = (
    &["table", "status", "detail"],
    &["lifecycle", "root_pattern", "last_end_time"],
);

fn cell_kind(text: (&[&str], &[&str]), field: &str) -> Cell {
    if text.0.contains(&field) {
        Cell::Text
    } else if text.1.contains(&field) {
        Cell::OptionalText
    } else {
        Cell::Json
    }
}

fn csv_cell(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn csv_error(e: csv::Error) -> PipelineError {
    match e.into_kind() {
        csv::ErrorKind::Io(io) => PipelineError::Io(io),
        other => PipelineError::Invalid(format!("CSV: {other:?}")),
    }
}

fn write_rows<T: Serialize, W: Write>(
    rows: &[T],
    fields: &[&str],
    format: ExportFormat,
    mut out: W,
) -> Result<()> {
    match format {
        ExportFormat::Json => {
            serde_json::to_writer_pretty(&mut out, rows)?;
            out.write_all(b"\n")?;
        }
        ExportFormat::JsonLines => {
            for row in rows {
                serde_json::to_writer(&mut out, row)?;
                out.write_all(b"\n")?;
            }
        }
        ExportFormat::Csv => {
            let mut writer = csv::Writer::from_writer(&mut out);
            writer.write_record(fields).map_err(csv_error)?;
            for row in rows {
                let value = serde_json::to_value(row)?;
                let record: Vec<String> = fields.iter().map(|f| csv_cell(value.get(*f))).collect();
                writer.write_record(&record).map_err(csv_error)?;
            }
            writer.flush()?;
        }
    }
    out.flush()?;
    Ok(())
}

fn read_csv_rows<T: for<'de> Deserialize<'de>>(
    text: &str,
    text_fields: (&[&str], &[&str]),
) -> Result<Vec<T>> {
    let mut reader = csv::Reader::from_reader(text.as_bytes());
    let headers = reader.headers().map_err(csv_error)?.clone();
    let mut out = Vec::new();
    for record in reader.records() {
        let record = record.map_err(csv_error)?;
        let mut map = serde_json::Map::new();
        for (name, cell) in headers.iter().zip(record.iter()) {
            let value = match cell_kind(text_fields, name) {
                Cell::Text => Value::String(cell.to_string()),
                _ if cell.is_empty() => Value::Null,
                Cell::OptionalText => Value::String(cell.to_string()),
                Cell::Json => serde_json::from_str(cell)?,
            };
            map.insert(name.to_string(), value);
        }
        out.push(serde_json::from_value(Value::Object(map))?);
    }
    Ok(out)
}

fn create_file(path: &Path) -> Result<std::io::BufWriter<std::fs::File>> {
    Ok(std::io::BufWriter::new(
        kumosql_core::fs_paths::create_file(path)?,
    ))
}

impl LineageTable {
    /// The whole table as JSON: `{inputs, columns, tables, summary}`.
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }

    /// Read a table back from [`LineageTable::to_json`].
    pub fn from_json(value: Value) -> Result<LineageTable> {
        Ok(serde_json::from_value(value)?)
    }

    /// Write the column rows to `out` in `format` (CSV with the [`COLUMN_ROW_FIELDS`] header).
    pub fn write_columns<W: Write>(&self, format: ExportFormat, out: W) -> Result<()> {
        write_rows(&self.columns, COLUMN_ROW_FIELDS, format, out)
    }

    /// Write the table rows to `out` in `format` (CSV with the [`TABLE_ROW_FIELDS`] header).
    pub fn write_tables<W: Write>(&self, format: ExportFormat, out: W) -> Result<()> {
        write_rows(&self.tables, TABLE_ROW_FIELDS, format, out)
    }

    /// Create (or replace) the file at `path` and write the column rows to it, in the format its
    /// suffix names ([`ExportFormat::from_path`]). Writes that one file only.
    pub fn write_columns_file(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        self.write_columns(ExportFormat::from_path(path), create_file(path)?)
    }

    /// Create (or replace) the file at `path` and write the table rows to it, in the format its
    /// suffix names ([`ExportFormat::from_path`]). Writes that one file only.
    pub fn write_tables_file(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        self.write_tables(ExportFormat::from_path(path), create_file(path)?)
    }

    /// Write the whole table as JSON lines, one record per line, in this order: an optional
    /// `header` (`{"record": "header", "schema": .., "kumosql_version": ..}` from the pair
    /// `(schema, version)` the caller gives), `inputs`, `summary`, one `table` record per table
    /// row, one `column` record per column row, one `chain_step` record per shared chain step.
    /// Each record is `{"record": <kind>, ...the fields of the row}`. The records are written in
    /// the order of the table, so the same inputs give the same bytes, and one record is held at
    /// a time.
    pub fn write_records<W: Write>(&self, mut out: W, header: Option<(&str, &str)>) -> Result<()> {
        #[derive(Serialize)]
        #[serde(tag = "record", rename_all = "snake_case")]
        enum Record<'a> {
            Header {
                schema: &'a str,
                kumosql_version: &'a str,
            },
            Inputs(&'a LineageTableSource),
            Summary(&'a LineageSummary),
            Table(&'a LineageTableRow),
            Column(&'a LineageColumnRow),
            ChainStep(&'a SharedChainStep),
        }
        fn line<W: Write>(out: &mut W, record: &Record<'_>) -> Result<()> {
            serde_json::to_writer(&mut *out, record)?;
            out.write_all(b"\n")?;
            Ok(())
        }
        if let Some((schema, kumosql_version)) = header {
            line(
                &mut out,
                &Record::Header {
                    schema,
                    kumosql_version,
                },
            )?;
        }
        line(&mut out, &Record::Inputs(&self.inputs))?;
        line(&mut out, &Record::Summary(&self.summary))?;
        for table in &self.tables {
            line(&mut out, &Record::Table(table))?;
        }
        for row in &self.columns {
            line(&mut out, &Record::Column(row))?;
        }
        for step in &self.chain_steps {
            line(&mut out, &Record::ChainStep(step))?;
        }
        out.flush()?;
        Ok(())
    }

    /// Column rows read back from a CSV export of [`LineageTable::write_columns`].
    pub fn read_columns_csv(text: &str) -> Result<Vec<LineageColumnRow>> {
        read_csv_rows(text, COLUMN_TEXT)
    }

    /// Table rows read back from a CSV export of [`LineageTable::write_tables`].
    pub fn read_tables_csv(text: &str) -> Result<Vec<LineageTableRow>> {
        read_csv_rows(text, TABLE_TEXT)
    }

    /// Rows read back from a JSON-lines export (column rows or table rows).
    pub fn read_json_lines<T: for<'de> Deserialize<'de>>(text: &str) -> Result<Vec<T>> {
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| Ok(serde_json::from_str(l)?))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_normalize_and_compare() {
        let w = HistoryWindow::new("2026-11-01 00:00:00 UTC", "2026-12-01T00:00:00Z");
        assert_eq!(w.start.as_deref(), Some("2026-11-01T00:00:00.000000Z"));
        let dates = HistoryWindow::new("2026-11-01", "2026-12-01");
        assert_eq!(dates.end.as_deref(), Some("2026-12-01T00:00:00.000000Z"));
        assert!(dates.contains("2026-11-30T23:59:59Z"));
        assert!(w.contains("2026-11-15T06:00:00Z"));
        assert!(!w.contains("2026-12-01T00:00:00Z"));
        assert!(!w.contains("2026-10-31T23:59:59Z"));
        assert!(HistoryWindow::unbounded().contains("2026-10-31T23:59:59Z"));
        assert_eq!(
            HistoryWindow::unbounded().describe(),
            "in the loaded history"
        );
    }

    #[test]
    fn field_lists_name_every_row_field() {
        let row = serde_json::to_value(LineageTableRow {
            table: "t".into(),
            status: TableStatusKind::Root,
            lifecycle: None,
            root: true,
            root_pattern: None,
            declared: false,
            writers: Vec::new(),
            writers_total: 0,
            writers_traced: 0,
            last_end_time: None,
            readers: Vec::new(),
            readers_total: None,
            column_rows: 0,
            complete_rows: 0,
            notes: Vec::new(),
            detail: String::new(),
        })
        .unwrap();
        let keys: Vec<&str> = row
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let mut fields = TABLE_ROW_FIELDS.to_vec();
        fields.sort();
        let mut keys = keys;
        keys.sort();
        assert_eq!(keys, fields);
    }

    #[test]
    fn filters_select_tables() {
        let all = TableFilter::all();
        assert!(all.matches("p.d.t"));
        let some = TableFilter::matching(["p.mart.*"]);
        assert!(some.matches("p.mart.sales"));
        assert!(!some.matches("p.raw.sales"));
    }
}

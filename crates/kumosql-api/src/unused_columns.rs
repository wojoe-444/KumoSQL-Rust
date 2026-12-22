//! `kumosql unused-columns`: the columns of a project's tables that nothing known reads.
//!
//! The readers are the models of the project and, with a job history, the queries it holds. A
//! column is listed only when every one of them could be read. Query text stays out of the report.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;

use kumosql_pipeline::{ColumnRef, DeadColumnsGap, ObservedRead, Pipeline};
use kumosql_refactor::observed_usage::UsageRecord;
use serde::Serialize;

use crate::parity_analysis::bad_args;
use crate::project_reports::{document, known_table, ProjectReportOutput, ProjectSource};
use crate::{CliError, Command, Envelope};

/// The options of [`unused_columns`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct UnusedColumnsArgs {
    /// Report only these tables.
    pub tables: Vec<String>,
    /// Job histories (exports, manifests or job folders) whose queries are readers too.
    pub jobs: Vec<PathBuf>,
    /// Stored procedures the jobs call and define nowhere (see
    /// [`crate::LineageView::procedures`]).
    pub procedures: Vec<PathBuf>,
}

/// A table with columns that nothing known reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnusedColumns {
    pub table: String,
    /// The file that defines the table, when it is known.
    pub file: Option<String>,
    pub columns_total: usize,
    pub unused: Vec<String>,
}

/// A table whose unused columns are not known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TableNotChecked {
    pub table: String,
    pub reason: DeadColumnsGap,
}

/// The queries of a job history that the project does not define.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct HistoryQueries {
    /// Distinct queries whose columns were read.
    pub read: usize,
    /// Distinct queries, or jobs without their text, that could not be read. The tables they are
    /// known to read are in `not_checked`.
    pub unread: usize,
}

/// `kumosql unused-columns`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnusedColumnsReport {
    pub tables: Vec<UnusedColumns>,
    pub columns_unused: usize,
    /// Tables whose readers and columns are all known, those without an unused column included.
    pub tables_checked: usize,
    pub not_checked: Vec<TableNotChecked>,
    /// With a job history.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history: Option<HistoryQueries>,
    /// Every table with a known reader was checked, and nothing that may read a table went unread.
    pub complete: bool,
}

/// The columns of each table that no model reads and, with a job history, no query in it. Readers
/// that are not in the project or the history are not known: an unused column may still be read.
pub fn unused_columns(
    project: &ProjectSource<'_>,
    args: &UnusedColumnsArgs,
) -> Result<Envelope<ProjectReportOutput<UnusedColumnsReport>>, CliError> {
    if args.jobs.is_empty() && !args.procedures.is_empty() {
        return Err(bad_args("--procedures needs --jobs"));
    }
    let project = project.load()?;
    let asked: BTreeSet<String> = args
        .tables
        .iter()
        .map(|name| known_table(&project, name))
        .collect::<Result<_, _>>()?;
    let mut history = None;
    let mut outside = BTreeMap::new();
    let mut pipeline = project.clone();
    crate::project_scan::add_views(&mut pipeline)?;
    crate::project_scan::add_known_lineage(&mut pipeline)?;
    let mut complete = pipeline.completeness().view("dead_columns");
    if !args.jobs.is_empty() {
        (pipeline, _, _) =
            crate::lineage::attach_recorded_jobs(&project, &args.jobs, &args.procedures)?;
        crate::project_scan::add_views(&mut pipeline)?;
        crate::project_scan::add_known_lineage(&mut pipeline)?;
        let (files, folders): (Vec<_>, Vec<_>) = args.jobs.iter().partition(|path| path.is_file());
        if !files.is_empty() {
            let reads = files
                .iter()
                .flat_map(|path| crate::job_history::file_reads(path).unwrap_or_default())
                .collect();
            let queries;
            (queries, outside) = history_readers(&pipeline, reads);
            complete &= queries.unread == 0;
            history = Some(queries);
        }
        if !folders.is_empty() {
            // Job files hold no plain queries, so whatever could not be read is a gap.
            complete &= pipeline.completeness().complete;
        }
    }
    let mut report = UnusedColumnsReport {
        tables: Vec::new(),
        columns_unused: 0,
        tables_checked: 0,
        not_checked: Vec::new(),
        complete,
        history,
    };
    for (table, unused) in pipeline.dead_columns_checked(&outside) {
        let Some(model) = project.models.get(&table) else {
            continue;
        };
        if !model.builds_a_table() || !(asked.is_empty() || asked.contains(&table)) {
            continue;
        }
        match unused {
            Ok(unused) => {
                report.tables_checked += 1;
                report.columns_unused += unused.len();
                if !unused.is_empty() {
                    report.tables.push(UnusedColumns {
                        file: model.path.clone(),
                        columns_total: pipeline.output_columns(&table).len(),
                        table,
                        unused,
                    });
                }
            }
            Err(reason) => {
                report.complete &= reason == DeadColumnsGap::NoReader;
                report.not_checked.push(TableNotChecked { table, reason });
            }
        }
    }
    document(Command::UnusedColumns, &project, report)
}

type Readers = BTreeMap<String, Option<BTreeSet<String>>>;

/// What the queries of a history read, apart from those that build a table of `pipeline`.
fn history_readers(pipeline: &Pipeline, mut reads: Vec<ObservedRead>) -> (HistoryQueries, Readers) {
    crate::job_history::forget_result_tables(&mut reads);
    // The jobs loaded whole: their statements are models of the pipeline.
    let mut loaded: BTreeSet<&str> = BTreeSet::new();
    loaded.extend(pipeline.models.values().filter_map(|m| m.job_id.as_deref()));
    for gap in pipeline.completeness().blocking() {
        if let Some(job) = gap.asset.strip_prefix("job ") {
            loaded.remove(job);
        }
    }
    reads.retain(|read| {
        let built = read.destination.as_deref();
        let built = built.and_then(|table| pipeline.resolve_observed(table));
        !built.is_some_and(|key| pipeline.models.contains_key(&key))
            && !loaded.contains(read.job_id.as_str())
    });

    let mut queries = HistoryQueries::default();
    let mut readers = Readers::new();
    let mut texts: Vec<String> = Vec::new();
    let mut tables: Vec<BTreeSet<String>> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    for read in &reads {
        let known = known_tables(pipeline, read);
        let record = UsageRecord::from(read);
        let text = record.query.filter(|_| !record.truncated);
        let Some(text) = text else {
            if !known.is_empty() {
                queries.unread += 1;
                readers.extend(known.into_iter().map(|table| (table, None)));
            }
            continue;
        };
        let words: Vec<&str> = text.split_whitespace().collect();
        let at = *seen.entry(words.join(" ")).or_insert_with(|| {
            texts.push(text.clone());
            tables.push(BTreeSet::new());
            texts.len() - 1
        });
        tables[at].extend(known);
    }
    let columns = pipeline.columns_read(texts.iter().map(String::as_str));
    for ((text, known), columns) in texts.iter().zip(tables).zip(columns) {
        match columns {
            Some(columns) => {
                queries.read += 1;
                for ColumnRef { table, column, .. } in columns {
                    let used = readers
                        .entry(table)
                        .or_insert_with(|| Some(BTreeSet::new()));
                    if let Some(used) = used {
                        used.insert(column.to_lowercase());
                    }
                }
            }
            None => {
                queries.unread += 1;
                let named = kumosql_sql::parse_statements(text).unwrap_or_default();
                let named = named.iter().flat_map(|s| s.referenced_tables());
                let named = named.filter_map(|name| pipeline.resolve_observed(&name.dotted()));
                readers.extend(known.into_iter().chain(named).map(|table| (table, None)));
            }
        }
    }
    (queries, readers)
}

fn known_tables(pipeline: &Pipeline, read: &ObservedRead) -> BTreeSet<String> {
    read.referenced_tables
        .iter()
        .filter_map(|table| pipeline.resolve_observed(table))
        .collect()
}

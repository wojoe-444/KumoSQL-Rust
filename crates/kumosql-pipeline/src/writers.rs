//! Every loaded scheduled-job statement that writes a table, with its own column lineage.
//!
//! A warehouse table often has several writers over a job-history window: two scheduled queries
//! appending to it, a backfill, a `CREATE OR REPLACE` and later `MERGE`s. [`crate::job_sql`]
//! keeps every one of them ([`TableWriters`], on [`crate::Pipeline::job_writers`]):
//!
//! * The table's model is built from one writer (the one that defines its shape: a `CREATE`, a
//!   scheduled query's destination, a copy; otherwise the latest run). Every other writer is
//!   traced as well, and the table's lineage ([`crate::Pipeline::explain_lineage`]) is the union
//!   over the writers, so a reader of the table depends on every writer's sources.
//! * [`crate::Pipeline::table_writers`] gives each writer's own lineage ([`WriterLineage`]): the job
//!   id of its latest run, its step and statement kind, its run count, first and last run and the
//!   end time of its latest run, and one [`ColumnLineage`] per column it writes.
//! * A trace ([`crate::Pipeline::trace_column`]) through a table with several writers has one
//!   [`crate::TraceHop`] per writer that writes the column, each naming its job and step.
//! * `DELETE ... WHERE` and a `MERGE`'s match condition and `WHEN ... THEN DELETE` clauses are
//!   row-scope filters of the writer ([`RowScope`], [`WriterLineage::row_scope`]); they are also
//!   added to the filters of the table's column lineage.
//! * Writers the job history shows but whose lineage could not be read are listed with the reason
//!   ([`UntracedWriter`], [`WriterGap`]), so [`TableWriterReport::writers_total`] can be compared
//!   with [`TableWriterReport::writers_traced`].

use serde::{Deserialize, Serialize};

use crate::types::{ColumnFilter, ColumnLineage};

/// One statement of a loaded job that writes a table.
///
/// The run fields describe the writer over the loaded history: runs of one scheduled query fold
/// into one writer, and `job_id` is the job id of its latest run. Times are RFC 3339 in UTC with
/// microseconds (`2026-11-01T06:00:00.000000Z`) when the export gave a time that could be read,
/// otherwise as exported. A job read from a job folder has one run and no times.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableWriter {
    /// The job id of the writer's latest run.
    pub job_id: String,
    /// The step of the job that writes the table (1-based); `0` for a writer that only removes
    /// rows (`DELETE`), which is not a step of its own.
    pub step: u32,
    /// The statement's number in the job's script (1-based).
    pub statement: usize,
    /// Every statement of the script (1-based) that builds the table in this writer, in order:
    /// the `CREATE` that defines it, then each statement that fills it (`statement` is the last).
    /// For a writer that only removes rows, its `DELETE` statements.
    #[serde(default)]
    pub statements: Vec<usize>,
    /// What the statement is: `create_table`, `create_view`, `insert`, `merge`, `update`,
    /// `delete`, `select` (a scheduled query's destination), `copy`, `clone`.
    pub statement_kind: String,
    /// `folder` or `history`.
    pub origin: String,
    /// The script file of a job folder.
    pub path: Option<String>,
    /// How many runs of the job were folded into this writer.
    pub runs: usize,
    /// The start (or creation) time of the earliest run.
    pub first_run: Option<String>,
    /// The start (or creation) time of the latest run.
    pub last_run: Option<String>,
    /// The end time of the latest run.
    pub last_end_time: Option<String>,
    /// The SQL the writer's lineage is read from (the statement and what it needs from earlier in
    /// the script). Empty for a writer that only removes rows.
    pub sql: String,
    /// The row-scope conditions of this writer on the table.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub row_scope: Vec<RowScope>,
}

impl TableWriter {
    /// `job <id> step <n>`.
    pub fn label(&self) -> String {
        format!("job {} step {}", self.job_id, self.step)
    }

    /// Whether the writer writes values into columns (it is not a `DELETE` alone).
    pub fn writes_values(&self) -> bool {
        !self.sql.is_empty()
    }
}

/// What kind of row-scope condition a writer has on its table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RowScopeKind {
    /// `DELETE FROM t WHERE condition`: rows that match are removed.
    Delete,
    /// A `MERGE`'s `WHEN [NOT] MATCHED ... THEN DELETE` clause: rows it matches are removed.
    MergeDelete,
    /// A `MERGE`'s `ON` condition: which target rows the merge pairs with source rows.
    MergeMatch,
}

/// One row-scope condition of a writer: a statement that decides which rows of the table are
/// removed or changed, rather than what values a column gets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowScope {
    /// The statement's number in the job's script (1-based).
    pub statement: usize,
    pub kind: RowScopeKind,
    /// The condition as SQL, names qualified with the job's project and dataset.
    pub condition: String,
    /// A query over the same rows (`SELECT * FROM t WHERE condition`) that the analysis reads to
    /// find the columns the condition uses.
    pub probe: String,
}

/// Why a known writer of a table has no lineage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriterGap {
    /// A model of the project builds the table; the project's own model is kept.
    ProjectModel,
    /// The job history has no query text for the job.
    NoQueryText,
    /// The job's SQL could not be read into steps.
    SqlUnread,
    /// The job writes the table through a `CALL` that was not inlined.
    CallNotInlined,
    /// The job writes the table through `EXECUTE IMMEDIATE` of SQL built at run time.
    DynamicSql,
    /// The job history says the job wrote the table, but no statement of its SQL does.
    NotFoundInSql,
    /// The writer's statement was read, but its column lineage could not be traced.
    NotTraced,
}

impl WriterGap {
    /// The reason as a short code (`call_not_inlined`).
    pub fn as_str(self) -> &'static str {
        match self {
            WriterGap::ProjectModel => "project_model",
            WriterGap::NoQueryText => "no_query_text",
            WriterGap::SqlUnread => "sql_unread",
            WriterGap::CallNotInlined => "call_not_inlined",
            WriterGap::DynamicSql => "dynamic_sql",
            WriterGap::NotFoundInSql => "not_found_in_sql",
            WriterGap::NotTraced => "not_traced",
        }
    }
}

/// A known writer of a table whose lineage is not part of the table's lineage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UntracedWriter {
    /// The job id of the writer's latest run.
    pub job_id: String,
    /// The step, when the statement was read.
    pub step: Option<u32>,
    /// The statement kind, when it is known (from the SQL or the job history's statement type).
    pub statement_kind: Option<String>,
    pub runs: usize,
    pub first_run: Option<String>,
    pub last_run: Option<String>,
    pub last_end_time: Option<String>,
    pub reason: WriterGap,
    /// What was found, in words; never the SQL text.
    pub detail: String,
}

impl UntracedWriter {
    /// A writer whose statement was read but not traced.
    pub fn from_writer(writer: &TableWriter, reason: WriterGap, detail: impl Into<String>) -> Self {
        UntracedWriter {
            job_id: writer.job_id.clone(),
            step: Some(writer.step),
            statement_kind: Some(writer.statement_kind.clone()),
            runs: writer.runs,
            first_run: writer.first_run.clone(),
            last_run: writer.last_run.clone(),
            last_end_time: writer.last_end_time.clone(),
            reason,
            detail: detail.into(),
        }
    }
}

/// The loaded writers of one table, as [`crate::job_sql::with_jobs`] found them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableWriters {
    /// The table's key.
    pub table: String,
    /// The writers whose statements were read. When the table has a job model, the first
    /// writer with SQL is the one the model was built from.
    pub writers: Vec<TableWriter>,
    /// Known writers that were not read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub untraced: Vec<UntracedWriter>,
    /// A model of the project builds the table and was kept (the job writers are then all in
    /// `untraced`, reason [`WriterGap::ProjectModel`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_model: Option<String>,
    /// The columns a `CREATE TABLE t (...)` in a loaded job declares for the table: an `INSERT`
    /// without a column list is mapped to them by position.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_columns: Option<Vec<String>>,
}

/// Statement kinds that define a table's rows and columns: the table is what the statement makes.
const DEFINING_KINDS: [&str; 5] = ["create_table", "create_view", "select", "copy", "clone"];

impl TableWriters {
    /// Whether the loaded history only adds to or changes a table that existed before it: every
    /// writer was read, none defines the table (a `CREATE`, a scheduled query's destination, a
    /// copy) and no `CREATE TABLE` in the loaded scripts lists its columns. A column no writer
    /// sets then holds values written before the history ([`crate::SourceEnd::PriorValues`]),
    /// rather than being a column the table does not have.
    pub fn table_predates_history(&self) -> bool {
        self.kept_model.is_none()
            && self.untraced.is_empty()
            && self.declared_columns.is_none()
            && self.writers.iter().any(TableWriter::writes_values)
            && !self
                .writers
                .iter()
                .any(|w| DEFINING_KINDS.contains(&w.statement_kind.as_str()))
    }

    /// Whether every row of the table predates the loaded history: [`Self::table_predates_history`]
    /// and no writer adds rows (each is an `UPDATE`, a `DELETE` or a `MERGE` with no `INSERT`
    /// clause). A writer that sets a column from its own value then reads values written before
    /// the history.
    pub fn rows_predate_history(&self) -> bool {
        self.table_predates_history()
            && self
                .writers
                .iter()
                .all(|w| match w.statement_kind.as_str() {
                    _ if !w.writes_values() => true,
                    "update" => true,
                    "merge" => !merge_adds_rows(&w.sql),
                    _ => false,
                })
    }
}

/// Whether the `MERGE` a writer's SQL ends with has a `WHEN NOT MATCHED ... THEN INSERT` clause
/// (true when the SQL cannot be read as one).
fn merge_adds_rows(sql: &str) -> bool {
    use kumosql_sql::ast::{MergeAction, Statement};
    match kumosql_sql::scripts::analyse_script(sql).final_statement() {
        Some(Statement::Merge(merge)) => merge
            .clauses
            .iter()
            .any(|c| matches!(c.action, MergeAction::Insert { .. })),
        _ => true,
    }
}

/// One writer of a table with its own lineage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriterLineage {
    pub writer: TableWriter,
    /// One record per column this writer writes. The filters include the writer's row scope.
    pub columns: Vec<ColumnLineage>,
    /// The writer's row-scope conditions as filters (and those of writers that only remove rows,
    /// which hold for every writer), with the columns they read.
    pub row_scope: Vec<ColumnFilter>,
}

/// Every known writer of one table, traced or not (see [`crate::Pipeline::table_writers`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableWriterReport {
    pub table: String,
    /// Every known writer: traced, untraced, and the project's own model when it was kept.
    pub writers_total: usize,
    /// The writers whose lineage is part of the table's lineage.
    pub writers_traced: usize,
    /// The traced job writers, the one the table's model was built from first.
    pub writers: Vec<WriterLineage>,
    /// The writers that are not traced, with the reason.
    pub untraced: Vec<UntracedWriter>,
    /// The project's own model, when it builds the table and was kept.
    pub kept_model: Option<String>,
}

impl TableWriterReport {
    /// Whether every known writer is traced.
    pub fn complete(&self) -> bool {
        self.writers_traced == self.writers_total
    }

    /// JSON rows, one per writer and column it writes, each with the writer's job id, step,
    /// statement kind, run count and times (for a lineage table stamped with the writer version).
    pub fn rows(&self) -> Vec<serde_json::Value> {
        let mut out = Vec::new();
        for lineage in &self.writers {
            let w = &lineage.writer;
            for record in &lineage.columns {
                let mut row = serde_json::json!({
                    "node": self.table,
                    "column": record.column.column,
                    "job_id": w.job_id,
                    "step": w.step,
                    "statement_kind": w.statement_kind,
                    "runs": w.runs,
                    "first_run": w.first_run,
                    "last_run": w.last_run,
                    "last_end_time": w.last_end_time,
                    "sources": record.sources.iter().map(crate::ColumnRef::to_row).collect::<Vec<_>>(),
                    "transform": record.transform,
                    "status": record.status,
                    "writers_total": self.writers_total,
                    "writers_traced": self.writers_traced,
                });
                if let Some(reason) = &record.reason {
                    row["reason"] = serde_json::json!(reason);
                }
                if let Some(expression) = &record.expression {
                    row["expression"] = serde_json::json!(expression);
                }
                match &record.filters {
                    None => row["filters_unknown"] = serde_json::json!(true),
                    Some(found) => {
                        row["filters"] = serde_json::Value::Array(
                            found.iter().map(ColumnFilter::to_json).collect(),
                        )
                    }
                }
                out.push(row);
            }
        }
        out
    }
}

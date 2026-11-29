//! `q run --duckdb PATH`: the same read-only path on a local DuckDB database file.
//!
//! The backend itself, one for every command that reads a DuckDB database, is the
//! `kumosql-duckdb` crate: the SQL is translated from its parsed tree (an allowlist, everything
//! else refused by name), the optional `duckdb` command-line program runs it read-only with
//! external access off, in a private folder and under a time limit, and the rows come back in the
//! form the BigQuery backend writes them. This module only fits that backend to `q run`: its
//! errors become exit codes and its cells become the summary's values.

use std::path::Path;

use kumosql_duckdb::{Cell, Column, DuckDb, DuckDbError, ErrorKind};

use super::{q_error, sql_error, usage_error, Plan, QError, QResult, EXIT_OTHER, Q};

pub use kumosql_duckdb::translate;

pub struct DuckDbRunner {
    db: DuckDb,
    columns: Vec<Column>,
    /// What the summary should say about this run (`not_checked`).
    pub notes: Vec<String>,
}

/// The exit code and kind `q run` gives a failure of the backend.
fn failure(error: DuckDbError) -> QError {
    match error.kind {
        ErrorKind::Usage => usage_error(error.message),
        ErrorKind::Sql => sql_error(error.message),
        ErrorKind::Timeout => q_error("timeout", EXIT_OTHER, error.message),
        ErrorKind::Output => q_error("output", EXIT_OTHER, error.message),
    }
}

fn cell(value: &Cell) -> Q {
    match value {
        Cell::Null => Q::Null,
        Cell::Bool(b) => Q::Bool(*b),
        Cell::Int(i) => Q::Int(*i),
        Cell::Float(f) => Q::Float(*f),
        Cell::Str(s) => Q::Str(s.clone()),
        Cell::List(items) => Q::List(items.iter().map(cell).collect()),
        Cell::Map(items) => Q::Map(items.iter().map(|(k, v)| (k.clone(), cell(v))).collect()),
    }
}

fn described(columns: &[Column]) -> Vec<(String, String)> {
    columns
        .iter()
        .map(|c| (c.name.clone(), c.type_name.clone()))
        .collect()
}

impl DuckDbRunner {
    /// Check `database` (a file, or `:memory:`), find the CLI and its version.
    pub fn open(database: &str, cli: Option<&Path>, timeout: f64) -> Result<DuckDbRunner, QError> {
        let mut db = DuckDb::open(database, cli, timeout).map_err(failure)?;
        let notes = std::mem::take(&mut db.notes);
        Ok(DuckDbRunner {
            db,
            columns: Vec::new(),
            notes,
        })
    }

    /// Bind the query without running it: its columns and their types.
    pub fn plan(&mut self, sql: &str) -> Result<Plan, QError> {
        self.columns = self.db.describe(sql).map_err(failure)?;
        for note in kumosql_duckdb::notes_for(&self.columns) {
            if !self.notes.contains(&note) {
                self.notes.push(note);
            }
        }
        Ok(Plan {
            columns: described(&self.columns),
            estimated_bytes: None,
            bytes_accuracy: None,
            statement_type: Some("SELECT".into()),
            check: "duckdb_bind",
        })
    }

    /// Run the query that was planned: the first `max_rows` rows are kept, the rest are counted.
    pub fn run(&mut self, sql: &str, max_rows: usize) -> Result<QResult, QError> {
        if self.columns.is_empty() {
            self.plan(sql)?;
        }
        let result = self
            .db
            .run_described(sql, &self.columns, max_rows)
            .map_err(failure)?;
        Ok(QResult {
            columns: described(&result.columns),
            truncated: result.truncated,
            rows: result
                .rows
                .iter()
                .map(|row| row.iter().map(cell).collect())
                .collect(),
            total_rows: Some(result.total_rows),
            bytes_processed: None,
            bytes_billed: None,
            job_id: None,
            cache_hit: None,
        })
    }
}

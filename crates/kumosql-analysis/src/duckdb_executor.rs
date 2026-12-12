//! The data commands on a local DuckDB database: profiles, reconciliation, key checks and join
//! profiles run the same generated queries they run anywhere, through the one contained backend of
//! `kumosql-duckdb`.
//!
//! * The generators write GoogleSQL, as for BigQuery and the local evaluator. Every query is first
//!   checked as one read-only `SELECT` ([`kumosql_sql::validate_readonly_query`]), then translated
//!   from its parsed tree ([`kumosql_duckdb::translate_generated`]; a construct without a sound
//!   DuckDB form is refused by name), then run by the `duckdb` command-line program on a database
//!   opened read-only, with external access off, in a private folder and under a time limit.
//! * Nothing here is billed: there is no byte estimate, no byte cap and no bytes billed, so those
//!   fields of a profile or a result stay empty.
//! * Table names are DuckDB's (`orders`, `main.orders`, `memory.main.orders`); a table's columns
//!   come from `DESCRIBE`, with STRUCT fields and lists nested the way the profile walks them.

use std::collections::BTreeMap;
use std::path::Path;

use kumosql_duckdb::types::{self, TypeNode};
use kumosql_duckdb::{DuckDb, DuckDbError, ErrorKind, SqlxBindings};
use serde_json::Value as Json;

use crate::data_profile::{Executor, Node, ProfileError};
use crate::reconcile::{columns_from_nodes, Column, ReconcileError, ReconcileExecutor};

/// The dialect name in profiles and results.
pub const DIALECT: &str = "duckdb";
/// The most result rows one query may return here (the generated queries return a handful).
pub const MAX_ROWS: usize = 100_000;
/// Seconds one query may run before it is stopped.
pub const DEFAULT_TIMEOUT: f64 = 600.0;

/// Runs generated queries on a DuckDB database file (or `:memory:`).
pub struct DuckDbExecutor {
    db: DuckDb,
    bindings: SqlxBindings,
}

fn invalid(text: impl Into<String>) -> ProfileError {
    ProfileError::Invalid(text.into())
}

/// A failure of the backend as the profile's error: a stopped run is final, anything else is the
/// query's.
fn profile_error(error: DuckDbError) -> ProfileError {
    match error.kind {
        ErrorKind::Timeout => ProfileError::Stopped(error.message),
        _ => ProfileError::Invalid(error.message),
    }
}

fn node_of(t: &TypeNode) -> Node {
    Node {
        name: t.name.clone(),
        r#type: t.type_name.clone(),
        repeated: t.repeated,
        children: t.children.as_ref().map(|c| c.iter().map(node_of).collect()),
    }
}

/// One part of a DuckDB table name: letters, digits and `_`, not starting with a digit.
fn plain(part: &str) -> bool {
    let mut chars = part.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `orders` or `main.orders` as GoogleSQL path text; a name that is not plain identifiers is
/// refused (a table name never reaches DuckDB as anything but quoted identifiers).
fn table_path(table: &str) -> Result<String, ProfileError> {
    let text = table.trim().trim_matches('`');
    let parts: Vec<&str> = text.split('.').collect();
    if !(1..=3).contains(&parts.len()) || !parts.iter().all(|p| plain(p)) {
        return Err(invalid(
            "a DuckDB table is named like `orders` or `main.orders`",
        ));
    }
    Ok(parts
        .iter()
        .map(|p| format!("`{p}`"))
        .collect::<Vec<_>>()
        .join("."))
}

impl DuckDbExecutor {
    /// Open `database` (a file; `:memory:` for none) with the DuckDB program `cli` (default:
    /// `KUMOSQL_DUCKDB_CLI`, else `duckdb` on `PATH`), each query stopped after `timeout` seconds.
    pub fn open(
        database: &str,
        cli: Option<&Path>,
        timeout: f64,
    ) -> Result<DuckDbExecutor, DuckDbError> {
        Ok(DuckDbExecutor {
            db: DuckDb::open(database, cli, timeout)?,
            bindings: SqlxBindings::default(),
        })
    }

    /// Supply local tables for literal SQLX relation calls in queries. By default
    /// every unresolved relation is refused, even if a same-named table exists.
    pub fn with_sqlx_bindings(mut self, bindings: SqlxBindings) -> Self {
        self.bindings = bindings;
        self
    }

    /// Notes about how the backend was found (for a summary's `not checked` part).
    pub fn notes(&self) -> &[String] {
        &self.db.notes
    }

    /// The DuckDB text of generated GoogleSQL.
    fn translate(&self, sql: &str) -> Result<String, ProfileError> {
        self.bindings.translate_generated(sql).map_err(|what| {
            invalid(format!(
                "DuckDB cannot run this query without changing its meaning: {what}"
            ))
        })
    }

    /// The columns a query (or a table, `SELECT * FROM ...`) binds to, without running it.
    fn bind(&self, sql: &str) -> Result<Vec<TypeNode>, ProfileError> {
        let duck = self.translate(sql)?;
        let columns = self.db.describe(&duck).map_err(profile_error)?;
        Ok(columns
            .iter()
            .map(|c| types::node(&c.name, &c.type_name))
            .collect())
    }
}

impl Executor for DuckDbExecutor {
    fn dialect(&self) -> &str {
        DIALECT
    }

    fn table_sql(&self, table: &str) -> Result<String, ProfileError> {
        table_path(table)
    }

    fn fields(&self, table: &str) -> Result<Vec<Node>, ProfileError> {
        let source = self.table_sql(table)?;
        let nodes = self
            .bind(&format!("SELECT * FROM {source}"))
            .map_err(|e| match e {
                ProfileError::Invalid(m) => invalid(format!(
                    "could not read the table {table}: {}",
                    m.strip_prefix("DuckDB rejected the query: ").unwrap_or(&m)
                )),
                other => other,
            })?;
        Ok(nodes.iter().map(node_of).collect())
    }

    fn run(&mut self, sql: &str) -> Result<Vec<BTreeMap<String, Json>>, ProfileError> {
        let duck = self.translate(sql)?;
        let result = self.db.run(&duck, MAX_ROWS).map_err(profile_error)?;
        if result.truncated {
            return Err(invalid(format!(
                "the query returned more than {MAX_ROWS} rows"
            )));
        }
        Ok(result
            .rows
            .iter()
            .map(|row| {
                result
                    .columns
                    .iter()
                    .map(|c| c.name.clone())
                    .zip(row.iter().map(|cell| cell.to_json()))
                    .collect()
            })
            .collect())
    }
}

impl ReconcileExecutor for DuckDbExecutor {
    fn as_executor(&self) -> &dyn Executor {
        self
    }

    fn columns(&mut self, source: &str) -> Result<Vec<Column>, ReconcileError> {
        // A complete SQLX model needs its header outside the query. Keep the
        // usual FROM wrapper for relation calls and parenthesized sources.
        let trimmed = source.trim_start();
        let wrapped;
        let sql = if kumosql_sql::looks_like_sqlx(source.trim_start_matches('\u{feff}'))
            && !trimmed.starts_with("${")
            && !trimmed.starts_with('(')
        {
            source
        } else {
            wrapped = format!("SELECT * FROM {source} AS kumo_src");
            &wrapped
        };
        let nodes = self.bind(sql).map_err(|e| match e {
            ProfileError::Invalid(m) => {
                ReconcileError::Invalid(format!("the column lookup failed: {m}"))
            }
            other => other.into(),
        })?;
        Ok(columns_from_nodes(
            &nodes.iter().map(node_of).collect::<Vec<_>>(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_names_are_plain_dotted_identifiers() {
        assert_eq!(table_path("orders").unwrap(), "`orders`");
        assert_eq!(table_path(" `main.orders` ").unwrap(), "`main`.`orders`");
        assert_eq!(
            table_path("memory.main.orders_2").unwrap(),
            "`memory`.`main`.`orders_2`"
        );
        for bad in [
            "",
            "a.b.c.d",
            "2orders",
            "or ders",
            "a;drop",
            "a..b",
            "read_csv('x')",
        ] {
            assert!(table_path(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_stopped_run_is_final_and_anything_else_is_the_querys() {
        let stopped = DuckDbError::new(ErrorKind::Timeout, "too slow");
        assert_eq!(
            profile_error(stopped),
            ProfileError::Stopped("too slow".into())
        );
        let rejected = DuckDbError::new(ErrorKind::Sql, "nope");
        assert_eq!(
            profile_error(rejected),
            ProfileError::Invalid("nope".into())
        );
    }
}

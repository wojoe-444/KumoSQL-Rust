//! Local validation for SQL sent by read-only BigQuery features.
//!
//! Mirrors `kumosql.sql_validation`: a query must be exactly one read-only `SELECT` (with CTEs,
//! subqueries, set operations or pipe operators), at most 20,000 characters, and nothing in its
//! tree may write, define or run anything. Errors never echo the SQL or the parser's excerpt.

use std::sync::OnceLock;

use regex::Regex;

use crate::ast::{walk_statement, Query, SetExpr, Statement, Visitor};
use crate::error::{Result, SqlError};
use crate::parser::parse_statements_strict;

/// The longest query (in characters) the read-only check accepts.
pub const MAX_READONLY_QUERY_CHARS: usize = 20_000;

/// The longest self-generated read-only query (in characters) KumoSQL accepts.
///
/// Untrusted user SQL keeps [`MAX_READONLY_QUERY_CHARS`]. KumoSQL's own generated comparison
/// and reconciliation SQL scales with table width, so it uses this larger bound while still
/// running full single-statement read-only AST validation.
pub const MAX_GENERATED_READONLY_QUERY_CHARS: usize = 500_000;

const READONLY_MESSAGE: &str = "the query must be exactly one read-only SELECT statement";
const TABLE_PATH_MESSAGE: &str = "table must be an unquoted project.dataset.table identifier";

fn refuse() -> SqlError {
    SqlError::Validation(READONLY_MESSAGE.to_string())
}

#[derive(Default)]
struct Writes {
    found: bool,
}

impl Visitor for Writes {
    fn visit_statement(&mut self, statement: &Statement) {
        if !matches!(statement, Statement::Query(_)) {
            self.found = true;
        }
    }
}

/// Whether every branch of the query is a query: a `SELECT`, a set operation of queries, a
/// parenthesized query or a pipe query.
pub fn is_query_shaped(query: &Query) -> bool {
    fn body(set: &SetExpr) -> bool {
        match set {
            SetExpr::Select(_) | SetExpr::From(_) => true,
            SetExpr::Query(q) => is_query_shaped(q),
            SetExpr::SetOperation { left, right, .. } => body(left) && body(right),
        }
    }
    body(&query.body)
        && query
            .with
            .as_ref()
            .is_none_or(|w| w.ctes.iter().all(|c| is_query_shaped(&c.query)))
}

/// Require exactly one read-only `SELECT` statement (CTEs, subqueries, set operations and pipe
/// syntax allowed) of at most [`MAX_READONLY_QUERY_CHARS`] characters. Comments, and semicolons
/// after the statement, are fine.
pub fn validate_readonly_query(sql: &str) -> Result<()> {
    validate_readonly_query_with_max(sql, MAX_READONLY_QUERY_CHARS)
}

/// [`validate_readonly_query`] for KumoSQL's own self-generated queries, using
/// [`MAX_GENERATED_READONLY_QUERY_CHARS`] while keeping full single-statement read-only AST
/// validation.
pub fn validate_generated_readonly_query(sql: &str) -> Result<()> {
    validate_readonly_query_with_max(sql, MAX_GENERATED_READONLY_QUERY_CHARS)
}

/// [`validate_readonly_query`] with another bound on the text: `max_chars` characters. Features
/// that store queries keep the 20,000 default; a one-off runner may allow more.
pub fn validate_readonly_query_with_max(sql: &str, max_chars: usize) -> Result<()> {
    if sql.trim().is_empty() || sql.chars().count() > max_chars {
        return Err(refuse());
    }
    let statements = parse_statements_strict(sql).map_err(|_| refuse())?;
    let [statement] = statements.as_slice() else {
        return Err(refuse());
    };
    let Statement::Query(query) = statement else {
        return Err(refuse());
    };
    if !is_query_shaped(query) {
        return Err(refuse());
    }
    let mut writes = Writes::default();
    walk_statement(statement, &mut writes);
    if writes.found || statement.contains_dml_or_ddl() {
        return Err(refuse());
    }
    Ok(())
}

fn table_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_-]*\.[A-Za-z_][A-Za-z0-9_]*\.[A-Za-z_][A-Za-z0-9_]*$")
            .expect("valid regex")
    })
}

/// Quote a strict `project.dataset.table` path in backticks, refusing any SQL punctuation.
pub fn quote_table_path(table: &str) -> Result<String> {
    if !table_path_re().is_match(table) {
        return Err(SqlError::Validation(TABLE_PATH_MESSAGE.to_string()));
    }
    Ok(format!("`{table}`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(sql: &str) {
        validate_readonly_query(sql).unwrap_or_else(|e| panic!("{sql:?} refused: {e}"));
    }

    fn refused(sql: &str) {
        let err = validate_readonly_query(sql).expect_err(sql);
        assert_eq!(err.to_string(), READONLY_MESSAGE);
    }

    #[test]
    fn max_chars_bounds_the_text() {
        let long = format!("SELECT {}1", " ".repeat(MAX_READONLY_QUERY_CHARS));
        refused(&long);
        validate_readonly_query_with_max(&long, MAX_READONLY_QUERY_CHARS * 2).unwrap();
        assert!(validate_readonly_query_with_max("SELECT 1", 7).is_err());
        validate_readonly_query_with_max("SELECT 1", 8).unwrap();
        assert!(validate_readonly_query_with_max("INSERT INTO t VALUES (1)", 1_000_000).is_err());
    }

    #[test]
    fn accepts_read_only_queries() {
        ok("SELECT 1");
        ok("SELECT a FROM `p.d.t` WHERE b > 1;");
        ok("WITH x AS (SELECT 1 AS a) SELECT a FROM x");
        ok("(SELECT 1) UNION ALL (SELECT 2)");
        ok("SELECT * FROM (SELECT 1 AS a) WHERE a IN (SELECT 1)");
        ok("FROM t |> WHERE x > 1 |> SELECT x");
        ok("SELECT 1; -- trailing comment");
        ok("/* lead */ SELECT 1 # tail");
    }

    #[test]
    fn refuses_writes_scripts_and_commands() {
        for sql in [
            "",
            "   ",
            "SELECT 1; SELECT 2",
            "DELETE FROM t WHERE TRUE",
            "INSERT INTO t VALUES (1)",
            "UPDATE t SET a = 1 WHERE TRUE",
            "MERGE t USING s ON TRUE WHEN MATCHED THEN DELETE",
            "CREATE TABLE t AS SELECT 1",
            "DROP TABLE t",
            "TRUNCATE TABLE t",
            "DECLARE x INT64",
            "SET x = 1",
            "BEGIN SELECT 1; END",
            "BEGIN TRANSACTION",
            "CALL p()",
            "EXECUTE IMMEDIATE 'SELECT 1'",
            "EXPORT DATA OPTIONS(uri = 'x') AS SELECT 1",
            "GRANT `roles/x` ON TABLE t TO 'user:a'",
            "SELECT FROM WHERE",
            "SELECT 1; DROP TABLE t",
        ] {
            refused(sql);
        }
    }

    #[test]
    fn generated_readonly_allows_wide_queries_but_still_refuses_writes_and_overlong() {
        let wide = format!("SELECT {}1", " ".repeat(MAX_READONLY_QUERY_CHARS + 500));
        refused(&wide);
        validate_generated_readonly_query(&wide).unwrap();
        let too_wide = format!(
            "SELECT '{}'",
            "x".repeat(MAX_GENERATED_READONLY_QUERY_CHARS)
        );
        assert!(validate_generated_readonly_query(&too_wide).is_err());
        assert!(validate_generated_readonly_query("DROP TABLE t").is_err());
        assert!(validate_generated_readonly_query("SELECT 1; SELECT 2").is_err());
    }

    #[test]
    fn refuses_overlong_queries() {
        let long = format!("SELECT '{}'", "x".repeat(MAX_READONLY_QUERY_CHARS));
        refused(&long);
    }

    #[test]
    fn quotes_strict_table_paths() {
        assert_eq!(
            quote_table_path("my-proj.ds.tbl").unwrap(),
            "`my-proj.ds.tbl`"
        );
        assert_eq!(quote_table_path("p1.d_1.t_2").unwrap(), "`p1.d_1.t_2`");
        for bad in [
            "ds.t",
            "p.d.t.x",
            "p.d.t`",
            "p.d.t; DROP",
            "-p.d.t",
            "p.1d.t",
            "p.d.t\n",
            " p.d.t",
            "`p.d.t`",
        ] {
            assert!(quote_table_path(bad).is_err(), "{bad:?}");
        }
    }
}

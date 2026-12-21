//! Dataform assertions for the data premises a conditional proof rests on.
//!
//! A conditional refactor (see `kumosql_refactor::proof_tiers`) holds when a premise holds in the
//! data: a key is unique, a column is never `NULL` or `NaN`, every child row finds its parent.
//! These functions turn one such premise into a Dataform `.sqlx` assertion
//! ([`ContractAssertion`]) whose query returns **a row per violation** (zero rows: the premise
//! holds), which is what a Dataform assertion needs (the prover's own `COUNT(*)` check always
//! returns one row).
//!
//! The queries select key columns and counts only, never `*`, and never embed a data value.
//! Every query is validated as one read-only `SELECT` before it is returned. Nothing here runs a
//! query or touches a file.

use crate::sql_emit::{build_sqlx_assertion, ensure_generated_readonly, quote_column, quote_table};
use crate::ContractAssertion;

/// Error returned when a premise cannot be emitted as an assertion: an identifier is not a plain
/// table path or column name. Names the field, never the identifier.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{field}: {message}")]
pub struct PremiseAssertionError {
    /// The field that failed (`table`, `columns[0]`, `parent`, ...).
    pub field: String,
    /// What failed.
    pub message: String,
}

impl From<(String, String)> for PremiseAssertionError {
    fn from((field, message): (String, String)) -> Self {
        Self { field, message }
    }
}

fn columns(names: &[String], field: &str) -> Result<Vec<String>, PremiseAssertionError> {
    if names.is_empty() {
        return Err(PremiseAssertionError {
            field: field.to_owned(),
            message: "must name at least one column".to_owned(),
        });
    }
    names
        .iter()
        .enumerate()
        .map(|(i, c)| quote_column(c, &format!("{field}[{i}]")).map_err(Into::into))
        .collect()
}

fn finish(
    id: &str,
    kind: &str,
    description: String,
    sql: String,
) -> Result<ContractAssertion, PremiseAssertionError> {
    ensure_generated_readonly(&sql)?;
    Ok(build_sqlx_assertion(
        id,
        "premise",
        None,
        kind,
        &description,
        sql,
    )?)
}

/// `columns` is unique in `table`: one row per duplicated key, with how often it occurs.
pub fn unique_assertion(
    table: &str,
    columns_: &[String],
    id: &str,
) -> Result<ContractAssertion, PremiseAssertionError> {
    let t = quote_table(table, "table")?;
    let cols = columns(columns_, "columns")?.join(", ");
    let sql = format!(
        "SELECT {cols}, COUNT(*) AS _kumosql_rows FROM {t} GROUP BY {cols} HAVING COUNT(*) > 1"
    );
    finish(
        id,
        "unique",
        format!("({}) is unique in {table}", columns_.join(", ")),
        sql,
    )
}

/// `column` of `table` is never `NULL`: one row when some value is.
pub fn not_null_assertion(
    table: &str,
    column: &str,
    id: &str,
) -> Result<ContractAssertion, PremiseAssertionError> {
    let t = quote_table(table, "table")?;
    let c = quote_column(column, "column")?;
    let sql =
        format!("SELECT COUNT(*) AS _kumosql_nulls FROM {t} WHERE {c} IS NULL HAVING COUNT(*) > 0");
    finish(id, "not_null", format!("{table}.{column} is NOT NULL"), sql)
}

/// `column` of `table` never holds a FLOAT64 `NaN`: one row when some value does.
pub fn not_nan_assertion(
    table: &str,
    column: &str,
    id: &str,
) -> Result<ContractAssertion, PremiseAssertionError> {
    let t = quote_table(table, "table")?;
    let c = quote_column(column, "column")?;
    let sql =
        format!("SELECT COUNT(*) AS _kumosql_nans FROM {t} WHERE IS_NAN({c}) HAVING COUNT(*) > 0");
    finish(id, "not_nan", format!("{table}.{column} is not NaN"), sql)
}

/// Every row of `table` whose `columns` are all set finds a row of `parent` with the same
/// `parent_columns`: one row per orphaned key.
pub fn foreign_key_assertion(
    table: &str,
    columns_: &[String],
    parent: &str,
    parent_columns: &[String],
    id: &str,
) -> Result<ContractAssertion, PremiseAssertionError> {
    if columns_.len() != parent_columns.len() {
        return Err(PremiseAssertionError {
            field: "parent_columns".to_owned(),
            message: "must name as many columns as columns".to_owned(),
        });
    }
    let t = quote_table(table, "table")?;
    let p = quote_table(parent, "parent")?;
    let child = columns(columns_, "columns")?;
    let parents = columns(parent_columns, "parent_columns")?;
    let selected: Vec<String> = child.iter().map(|c| format!("c.{c}")).collect();
    let present: Vec<String> = child.iter().map(|c| format!("c.{c} IS NOT NULL")).collect();
    let matched: Vec<String> = child
        .iter()
        .zip(&parents)
        .map(|(c, pc)| format!("p.{pc} = c.{c}"))
        .collect();
    let sql = format!(
        "SELECT DISTINCT {} FROM {t} AS c WHERE {} AND NOT EXISTS (SELECT 1 FROM {p} AS p WHERE {})",
        selected.join(", "),
        present.join(" AND "),
        matched.join(" AND ")
    );
    finish(
        id,
        "foreign_key",
        format!(
            "{table}({}) references {parent}({})",
            columns_.join(", "),
            parent_columns.join(", ")
        ),
        sql,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cols(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn unique_assertion_returns_a_row_per_duplicate() {
        let a = unique_assertion("p.raw.orders", &cols(&["id", "day"]), "t-1").unwrap();
        assert_eq!(
            a.sql,
            "SELECT `id`, `day`, COUNT(*) AS _kumosql_rows FROM `p.raw.orders` GROUP BY `id`, `day` HAVING COUNT(*) > 1"
        );
        assert!(kumosql_sql::validate_generated_readonly_query(&a.sql).is_ok());
        assert!(!a.sql.contains("SELECT *"));
        assert!(a.source.contains("type: \"assertion\""));
        assert_eq!(a.name, "premise_t_1");
    }

    #[test]
    fn not_null_and_not_nan_assertions_are_read_only() {
        for a in [
            not_null_assertion("d.t", "x", "t-2").unwrap(),
            not_nan_assertion("d.t", "x", "t-3").unwrap(),
        ] {
            assert!(kumosql_sql::validate_generated_readonly_query(&a.sql).is_ok());
            assert!(a.sql.contains("HAVING COUNT(*) > 0"));
            assert!(!a.sql.contains("SELECT *"));
        }
    }

    #[test]
    fn foreign_key_assertion_selects_child_keys_only() {
        let a = foreign_key_assertion("d.c", &cols(&["k"]), "d.p", &cols(&["id"]), "t-4").unwrap();
        assert!(a.sql.starts_with("SELECT DISTINCT c.`k` FROM `d.c` AS c"));
        assert!(kumosql_sql::validate_generated_readonly_query(&a.sql).is_ok());
        assert!(
            foreign_key_assertion("d.c", &cols(&["k", "j"]), "d.p", &cols(&["id"]), "t").is_err()
        );
    }

    #[test]
    fn unsafe_identifiers_are_refused_without_echoing_them() {
        let err = unique_assertion("d.t; DROP TABLE x", &cols(&["id"]), "t").unwrap_err();
        assert_eq!(err.field, "table");
        assert!(!err.to_string().contains("DROP"));
        let err = not_null_assertion("d.t", "a b", "t").unwrap_err();
        assert_eq!(err.field, "column");
        assert!(unique_assertion("d.t", &[], "t").is_err());
    }
}

//! Source column lists derived from how a project reads its tables.
//!
//! A project often reads raw tables nobody declared: the loader knows which columns the queries
//! name, but not the table. [`infer_source_schemas`] collects, for every table the loaded models
//! read that no model writes and no schema lists, the columns the project reads from it (select
//! lists, filters, joins, grouping: [`crate::Pipeline::consumed_columns`]) and labels the result
//! `inferred_from_usage`.
//!
//! An inferred list is **never complete**: the table may have more columns than any query names.
//! So it never reaches a step that needs the whole list. [`crate::SchemaFile::to_source_schema`]
//! leaves it out (a loader would expand a `*` to it), and the prover is never given it as a table's
//! columns. What it can be used for is a hint to read lineage by, and a check against the
//! warehouse: [`existence_check_sql`] builds a read-only query that lists which of the expected
//! columns the table does not have.
//!
//! Each table carries a [`Confidence`]:
//!
//! * `high`: every model that reads the table names its columns (no `*` over it), and no model
//!   that reads it has an output column whose lineage is unknown;
//! * `low`: some reading is partial: a `*` over the table, or a reading model with an unresolved
//!   column. The listed columns are still real, but others may be read that are not listed.
//!
//! Nothing here contacts a warehouse. The check query is returned as text; the caller decides
//! whether and where to run it.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_prover::star_columns::star_tables;
use serde::{Deserialize, Serialize};

use crate::schema_file::{ColumnSource, SchemaField, SchemaFile};
use crate::Pipeline;

/// The most columns one table's check lists. A longer list is cut and the table is marked.
pub const MAX_CHECK_COLUMNS: usize = 500;

/// How far an inferred column list covers what the project reads from a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    /// Every reading names its columns and every column resolved.
    High,
    /// A reading is partial (a `*`, or a column that did not resolve).
    Low,
}

impl Confidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Confidence::High => "high",
            Confidence::Low => "low",
        }
    }
}

/// The columns a project reads from one undeclared source table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InferredSource {
    /// The table key as the pipeline names it.
    pub table: String,
    /// Always `inferred_from_usage`.
    pub column_source: ColumnSource,
    pub confidence: Confidence,
    /// Always `false`: the table may have columns no query reads.
    pub complete: bool,
    /// The columns read, sorted, lower-case.
    pub columns: Vec<String>,
    /// The models that read the table.
    pub read_by: Vec<String>,
    /// The models that read it through a `*`.
    pub star_read_by: Vec<String>,
    /// Why the confidence is `low`, without SQL text.
    pub reasons: Vec<String>,
    /// A read-only query listing the expected columns the table does not have; `None` when the
    /// table has no columns to check or its name cannot be quoted safely.
    pub existence_check_sql: Option<String>,
    /// The check lists the first [`MAX_CHECK_COLUMNS`] columns only.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub check_truncated: bool,
}

/// The result of [`infer_source_schemas`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaInference {
    /// One entry per undeclared source table, by table key.
    pub sources: Vec<InferredSource>,
}

impl SchemaInference {
    /// The inferred lists as a [`SchemaFile`] whose tables are all `inferred_from_usage`, so a
    /// reader keeps them apart from declared columns. Written out and read back, they stay
    /// partial: see [`SchemaFile::complete`].
    pub fn to_schema_file(&self) -> SchemaFile {
        let mut file = SchemaFile::from_tables(self.sources.iter().map(|s| {
            (
                s.table.clone(),
                s.columns
                    .iter()
                    .map(|c| SchemaField {
                        name: c.clone(),
                        ..SchemaField::default()
                    })
                    .collect(),
            )
        }));
        for source in &self.sources {
            file = file.with_column_source(&source.table, ColumnSource::InferredFromUsage);
        }
        file
    }
}

fn is_internal_or_metadata_table(table: &str) -> bool {
    let normalized = table.replace('`', "").to_ascii_lowercase();
    normalized.split('.').any(|part| {
        part == "information_schema"
            || (part.starts_with("__sqlx_") && part.ends_with("__"))
            || part.contains("__sqlx_token_")
    })
}

/// Derive the columns of every undeclared source table from the project's reads of it.
///
/// A table is a source here when some model reads it, no model writes it, and neither the
/// pipeline's declared source columns nor `known` (a schema or snapshot) lists columns for it.
pub fn infer_source_schemas(pipeline: &Pipeline, known: Option<&SchemaFile>) -> SchemaInference {
    let model_keys: BTreeSet<String> = pipeline.models.keys().map(|k| k.to_lowercase()).collect();
    let reads = pipeline.table_reads();
    let consumed = pipeline.consumed_columns();
    let declared = |table: &str| {
        pipeline
            .source_schema
            .iter()
            .any(|(k, cols)| !cols.is_empty() && k.eq_ignore_ascii_case(table))
            || known
                .and_then(|k| k.fields(table))
                .is_some_and(|f| !f.is_empty())
                && known
                    .and_then(|k| k.column_source(table))
                    .is_some_and(|s| s.is_complete())
    };

    // table -> models that read it
    let mut readers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (model, tables) in &reads {
        for table in tables {
            if model_keys.contains(&table.to_lowercase())
                || declared(table)
                || is_internal_or_metadata_table(table)
            {
                continue;
            }
            readers
                .entry(table.clone())
                .or_default()
                .insert(model.clone());
        }
    }

    let mut sources = Vec::new();
    for (table, models) in readers {
        let mut columns: BTreeSet<String> = BTreeSet::new();
        for model in &models {
            if let Some(refs) = consumed.get(model) {
                for r in refs {
                    if r.table.eq_ignore_ascii_case(&table) && !r.column.is_empty() {
                        columns.insert(r.column.to_lowercase());
                    }
                }
            }
        }
        let mut star_read_by = Vec::new();
        let mut reasons: Vec<String> = Vec::new();
        for model in &models {
            let Some(query) = pipeline.model_query(model) else {
                reasons.push(format!("{model}: the query could not be read"));
                continue;
            };
            let starred = star_tables(query, None);
            let key = table.to_lowercase();
            let tail = key.rsplit('.').next().unwrap_or(&key).to_string();
            if starred
                .iter()
                .any(|s| s.to_lowercase() == key || key.ends_with(&format!(".{s}")) || *s == tail)
            {
                star_read_by.push(model.clone());
            }
            let unresolved = pipeline.explain_lineage().iter().any(|(col, rec)| {
                col.table.eq_ignore_ascii_case(model)
                    && rec.status == crate::types::LineageStatus::Unknown
            });
            if unresolved {
                reasons.push(format!("{model}: an output column could not be traced"));
            }
        }
        if !star_read_by.is_empty() {
            reasons.push(format!(
                "read through SELECT * in {} model(s): the columns it supplies are not listed",
                star_read_by.len()
            ));
        }
        reasons.sort();
        reasons.dedup();
        let confidence = if reasons.is_empty() && !columns.is_empty() {
            Confidence::High
        } else {
            Confidence::Low
        };
        if columns.is_empty() && reasons.is_empty() {
            reasons.push("no column of the table is read by name".into());
        }
        let columns: Vec<String> = columns.into_iter().collect();
        let (existence_check_sql, check_truncated) = match existence_check_sql(&table, &columns) {
            Ok((sql, truncated)) => (Some(sql), truncated),
            Err(_) => (None, false),
        };
        sources.push(InferredSource {
            table,
            column_source: ColumnSource::InferredFromUsage,
            confidence,
            complete: false,
            columns,
            read_by: models.into_iter().collect(),
            star_read_by,
            reasons,
            existence_check_sql,
            check_truncated,
        });
    }
    SchemaInference { sources }
}

/// Where one table's column list came from, as reported next to an analysis that used it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnList {
    /// The table key as the pipeline names it.
    pub table: String,
    /// `declared` (project declarations, DDL or a schema file written by hand), `snapshot` (an
    /// `INFORMATION_SCHEMA.COLUMNS` export) or `inferred_from_usage`.
    pub column_source: ColumnSource,
    /// Whether the list is the table's whole column list. An inferred list is not, and no
    /// analysis expands a `*` to it.
    pub complete: bool,
    /// How many columns the list has.
    pub columns: usize,
}

/// The column lists an analysis of `pipeline` read, each with where it came from: the declared
/// source columns the loader holds ([`Pipeline::source_schema`]), attributed to `schema` when
/// that file lists the table (a snapshot or a table map), plus any partial list `schema` carries,
/// which no analysis used for its columns.
pub fn column_lists(pipeline: &Pipeline, schema: Option<&SchemaFile>) -> Vec<ColumnList> {
    let model_keys: BTreeSet<String> = pipeline.models.keys().map(|k| k.to_lowercase()).collect();
    let mut out: BTreeMap<String, ColumnList> = BTreeMap::new();
    for (table, columns) in &pipeline.source_schema {
        if columns.is_empty() || model_keys.contains(&table.to_lowercase()) {
            continue;
        }
        let source = schema
            .and_then(|s| s.column_source(table))
            .unwrap_or(ColumnSource::Declared);
        out.insert(
            table.clone(),
            ColumnList {
                table: table.clone(),
                column_source: source,
                complete: source.is_complete(),
                columns: columns.len(),
            },
        );
    }
    if let Some(schema) = schema {
        for (table, source) in &schema.column_sources {
            if source.is_complete() || out.contains_key(table) {
                continue;
            }
            out.insert(
                table.clone(),
                ColumnList {
                    table: table.clone(),
                    column_source: *source,
                    complete: false,
                    columns: schema.tables.get(table).map_or(0, Vec::len),
                },
            );
        }
    }
    out.into_values().collect()
}

/// Why a check query cannot be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckError(pub String);

impl std::fmt::Display for CheckError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CheckError {}

/// A read-only query listing which of `columns` the table `table` (`[project.]dataset.name`) does
/// not have, read from the dataset's `INFORMATION_SCHEMA.COLUMNS`. An empty result means every
/// column exists. Names are compared case-insensitively, as BigQuery does. The text passes
/// [`kumosql_sql::validate_readonly_query`]. Returns the query and whether `columns` was cut at
/// [`MAX_CHECK_COLUMNS`].
pub fn existence_check_sql(
    table: &str,
    columns: &[String],
) -> std::result::Result<(String, bool), CheckError> {
    use kumosql_sql::token::{escape_identifier, escape_string, QuoteStyle};

    if columns.is_empty() {
        return Err(CheckError("there are no columns to check".into()));
    }
    let parts: Vec<&str> = table.split('.').collect();
    if parts.is_empty()
        || parts.len() > 3
        || parts
            .iter()
            .any(|p| p.is_empty() || p.chars().any(char::is_control))
    {
        return Err(CheckError("the table name cannot be quoted".into()));
    }
    let (table_name, scope) = parts.split_last().expect("not empty");
    let quote = |s: &str| format!("`{}`", escape_identifier(s));
    let literal = |s: &str| format!("'{}'", escape_string(s, QuoteStyle::Single));
    let info = if scope.is_empty() {
        "INFORMATION_SCHEMA.COLUMNS".to_string()
    } else {
        format!("{}.INFORMATION_SCHEMA.COLUMNS", quote(&scope.join(".")))
    };
    let truncated = columns.len() > MAX_CHECK_COLUMNS;
    let list = columns
        .iter()
        .take(MAX_CHECK_COLUMNS)
        .map(|c| literal(&c.to_lowercase()))
        .collect::<Vec<_>>()
        .join(", ");
    let table_name = table_name.to_lowercase();
    // `events_*` reads every table with that prefix
    let which = match table_name.strip_suffix('*') {
        Some(prefix) => format!("STARTS_WITH(LOWER(table_name), {})", literal(prefix)),
        None => format!("LOWER(table_name) = {}", literal(&table_name)),
    };
    let sql = format!(
        "SELECT expected AS missing_column\nFROM UNNEST([{list}]) AS expected\nWHERE expected NOT IN (\n  SELECT LOWER(column_name)\n  FROM {info}\n  WHERE {which}\n)\nORDER BY missing_column"
    );
    kumosql_sql::validate_readonly_query(&sql)
        .map_err(|_| CheckError("the generated check did not pass read-only validation".into()))?;
    Ok((sql, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project() -> Pipeline {
        Pipeline::from_sql([
            (
                "stg.orders",
                "SELECT order_id, amount FROM raw.orders WHERE status = 'ok'",
            ),
            (
                "stg.orders_by_day",
                "SELECT DATE(created_at) AS day, SUM(amount) AS total FROM raw.orders GROUP BY 1",
            ),
            ("stg.users", "SELECT * FROM raw.users"),
        ])
    }

    fn source<'a>(inference: &'a SchemaInference, table: &str) -> &'a InferredSource {
        inference
            .sources
            .iter()
            .find(|s| s.table == table)
            .unwrap_or_else(|| panic!("{table} is not a source: {inference:?}"))
    }

    #[test]
    fn columns_are_gathered_from_every_reading_model() {
        let inference = infer_source_schemas(&project(), None);
        let orders = source(&inference, "raw.orders");
        assert_eq!(
            orders.columns,
            ["amount", "created_at", "order_id", "status"]
        );
        assert_eq!(orders.read_by, ["stg.orders", "stg.orders_by_day"]);
        assert_eq!(orders.column_source, ColumnSource::InferredFromUsage);
        assert_eq!(orders.confidence, Confidence::High);
        assert!(!orders.complete, "an inferred list is never complete");
    }

    #[test]
    fn a_star_makes_the_confidence_low_and_lists_the_reader() {
        let inference = infer_source_schemas(&project(), None);
        let users = source(&inference, "raw.users");
        assert_eq!(users.confidence, Confidence::Low);
        assert_eq!(users.star_read_by, ["stg.users"]);
        assert!(users.columns.is_empty());
        assert!(users.existence_check_sql.is_none());
        assert!(!users.complete);
    }

    #[test]
    fn a_table_with_a_complete_list_is_not_inferred() {
        let known = SchemaFile::parse(
            "table_schema,table_name,column_name,data_type\nraw,orders,order_id,INT64\nraw,orders,amount,FLOAT64\n",
            "snapshot.csv",
        )
        .unwrap();
        let inference = infer_source_schemas(&project(), Some(&known));
        assert!(inference.sources.iter().all(|s| s.table != "raw.orders"));
        // a partial list does not stand in for the table
        let partial = known.with_column_source("raw.orders", ColumnSource::InferredFromUsage);
        let inference = infer_source_schemas(&project(), Some(&partial));
        assert!(inference.sources.iter().any(|s| s.table == "raw.orders"));
    }

    #[test]
    fn an_inferred_schema_never_reaches_a_star_expansion() {
        let inference = infer_source_schemas(&project(), None);
        let file = inference.to_schema_file();
        assert_eq!(
            file.column_source("raw.orders"),
            Some(ColumnSource::InferredFromUsage)
        );
        assert!(file.has_inferred());
        assert!(file.to_source_schema().is_empty());
        assert!(file.complete().is_empty());
        // and the label survives a round trip through JSON
        let json = serde_json::to_string(&file).unwrap();
        let back: SchemaFile = serde_json::from_str(&json).unwrap();
        assert_eq!(back, file);
    }

    #[test]
    fn the_check_passes_read_only_validation() {
        let (sql, truncated) =
            existence_check_sql("acme.shop.orders", &["order_id".into(), "Amount".into()]).unwrap();
        assert!(!truncated);
        kumosql_sql::validate_readonly_query(&sql).unwrap();
        assert!(
            sql.contains("`acme.shop`.INFORMATION_SCHEMA.COLUMNS"),
            "{sql}"
        );
        assert!(sql.contains("'orders'"));
        assert!(
            sql.contains("'amount'"),
            "names compare in lower case: {sql}"
        );
        let (shards, _) = existence_check_sql("acme.shop.events_*", &["a".into()]).unwrap();
        kumosql_sql::validate_readonly_query(&shards).unwrap();
        assert!(
            shards.contains("STARTS_WITH(LOWER(table_name), 'events_')"),
            "{shards}"
        );
        let (bare, _) = existence_check_sql("orders", &["a".into()]).unwrap();
        kumosql_sql::validate_readonly_query(&bare).unwrap();
    }

    #[test]
    fn identifiers_and_literals_are_escaped_not_spliced() {
        for column in [
            "it's",
            "a\\b",
            "line\nbreak",
            "x') OR 1=1 --",
            "tab\there",
            "`tick`",
            "ünï",
        ] {
            let (sql, _) = existence_check_sql("p.d.t", &[column.into()]).unwrap();
            kumosql_sql::validate_readonly_query(&sql)
                .unwrap_or_else(|_| panic!("{column}: {sql}"));
            let stmts = kumosql_sql::parse_statements(&sql).unwrap();
            assert_eq!(stmts.len(), 1, "{column}: one statement");
        }
        // a table name that cannot be quoted is refused, never spliced
        for table in ["", "a..b", "a.b.c.d", "p.d.t\n", "p.d.\u{7}"] {
            assert!(
                existence_check_sql(table, &["a".into()]).is_err(),
                "{table:?}"
            );
        }
        let (sql, _) = existence_check_sql("p.d`x.t", &["a".into()]).unwrap();
        kumosql_sql::validate_readonly_query(&sql).unwrap();
        assert!(sql.contains("\\`"), "the tick is escaped: {sql}");
        assert!(existence_check_sql("p.d.t", &[]).is_err());
    }

    #[test]
    fn a_long_list_is_cut_and_says_so() {
        let columns: Vec<String> = (0..MAX_CHECK_COLUMNS + 10)
            .map(|i| format!("c{i}"))
            .collect();
        let (sql, truncated) = existence_check_sql("p.d.t", &columns).unwrap();
        assert!(truncated);
        assert!(sql.contains("'c0'") && !sql.contains(&format!("'c{}'", MAX_CHECK_COLUMNS + 5)));
        kumosql_sql::validate_readonly_query(&sql).unwrap();
    }

    #[test]
    fn filters_internal_placeholders_and_information_schema() {
        let mut files = std::collections::BTreeMap::new();
        files.insert(
            "workflow_settings.yaml".to_string(),
            "defaultProject: proj\ndefaultDataset: ds\n".to_string(),
        );
        files.insert(
            "definitions/report.sqlx".to_string(),
            "config { type: \"table\" }\n\
             SELECT o.order_id, t.table_name\n\
             FROM `proj.ds.orders` o\n\
             JOIN `proj.ds.INFORMATION_SCHEMA.TABLES` t ON TRUE\n\
             JOIN `__sqlx_token_000__` m ON TRUE\n"
                .to_string(),
        );
        let pipeline = crate::loader::load_from_files(&files, None).unwrap();
        let inferred = infer_source_schemas(&pipeline, None);
        let names: Vec<&str> = inferred.sources.iter().map(|s| s.table.as_str()).collect();
        assert!(names.iter().any(|n| n.ends_with(".orders")), "{names:?}");
        assert!(
            !names
                .iter()
                .any(|n| n.to_ascii_lowercase().contains("information_schema")),
            "{names:?}"
        );
        assert!(!names.iter().any(|n| n.contains("__sqlx_")), "{names:?}");
    }
}

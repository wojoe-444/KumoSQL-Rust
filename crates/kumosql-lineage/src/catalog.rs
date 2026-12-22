//! What the caller supplies besides the script: the tables, views and routines that exist in
//! BigQuery outside the script, the columns of files `LOAD DATA` reads, and the SQL that child
//! jobs ran (for `EXECUTE IMMEDIATE` whose text depends on table data).
//!
//! Nothing here is fetched: every record comes from the caller (typically exports of
//! `INFORMATION_SCHEMA.COLUMNS`, `VIEWS`, `ROUTINES` and `JOBS`).

use std::collections::BTreeMap;

use kumosql_sql::ast::{ObjectName, TableName};
use serde::{Deserialize, Serialize};

/// One column of a table that exists outside the script.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnSchema {
    pub name: String,
    /// The BigQuery type as written (`INT64`, `STRUCT<a INT64, b STRING>`, ...), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_type: Option<String>,
    /// The column's `DEFAULT` expression as SQL, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
}

impl ColumnSchema {
    pub fn new(name: impl Into<String>) -> Self {
        ColumnSchema {
            name: name.into(),
            data_type: None,
            default: None,
        }
    }

    pub fn typed(name: impl Into<String>, data_type: impl Into<String>) -> Self {
        ColumnSchema {
            name: name.into(),
            data_type: Some(data_type.into()),
            default: None,
        }
    }
}

/// An executed child job of a script job (an `INFORMATION_SCHEMA.JOBS` row with
/// `parent_job_id`): the SQL BigQuery ran for one statement of the parent script.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildJob {
    pub job_id: String,
    pub parent_job_id: String,
    /// The SQL the child job ran.
    pub query: String,
    /// Creation time, used to order the children of one parent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creation_time: Option<String>,
    /// The line of the parent script that ran it and the column there (from the frame of the
    /// primary script in the job's script statistics, the last of `stackFrames`), when exported.
    /// A line inside a statement of the script, such as an `IF`, counts for that statement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub statement_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub statement_column: Option<usize>,
}

/// The records the interpreter resolves names and runtime-dependent SQL against.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Catalog {
    /// The project unqualified and partly qualified names resolve in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_project: Option<String>,
    /// The dataset unqualified names resolve in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_dataset: Option<String>,
    /// Tables that exist before the script runs, by name, with their columns.
    #[serde(default)]
    pub tables: BTreeMap<String, Vec<ColumnSchema>>,
    /// Views that exist before the script runs: name to `SELECT` text (`VIEWS.view_definition`).
    #[serde(default)]
    pub views: BTreeMap<String, String>,
    /// Routines that exist before the script runs: name to `CREATE ...` DDL (`ROUTINES.ddl`).
    #[serde(default)]
    pub routines: BTreeMap<String, String>,
    /// Columns of files `LOAD DATA` or an external table reads with schema auto-detection,
    /// by URI (as written in the statement).
    #[serde(default)]
    pub files: BTreeMap<String, Vec<ColumnSchema>>,
    /// Executed child jobs, for `EXECUTE IMMEDIATE` text that depends on table data.
    #[serde(default)]
    pub child_jobs: Vec<ChildJob>,
}

impl Catalog {
    pub fn new() -> Self {
        Catalog::default()
    }

    pub fn with_defaults(project: Option<&str>, dataset: Option<&str>) -> Self {
        Catalog {
            default_project: project.map(str::to_string),
            default_dataset: dataset.map(str::to_string),
            ..Catalog::default()
        }
    }

    /// Add a table with plain column names.
    pub fn table<I, S>(mut self, name: &str, columns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.tables.insert(
            name.to_string(),
            columns.into_iter().map(ColumnSchema::new).collect(),
        );
        self
    }

    pub fn table_schema(mut self, name: &str, columns: Vec<ColumnSchema>) -> Self {
        self.tables.insert(name.to_string(), columns);
        self
    }

    pub fn view(mut self, name: &str, sql: &str) -> Self {
        self.views.insert(name.to_string(), sql.to_string());
        self
    }

    pub fn routine(mut self, name: &str, ddl: &str) -> Self {
        self.routines.insert(name.to_string(), ddl.to_string());
        self
    }

    pub fn file<I, S>(mut self, uri: &str, columns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.files.insert(
            uri.to_string(),
            columns.into_iter().map(ColumnSchema::new).collect(),
        );
        self
    }

    pub fn child_job(mut self, job: ChildJob) -> Self {
        self.child_jobs.push(job);
        self
    }

    /// The canonical key of a table name: lower-cased `project.dataset.table`, with the default
    /// project and dataset filled in where the name leaves them out. A `_SESSION` table keeps the
    /// `_session` dataset and no project.
    pub fn key(&self, name: &TableName) -> String {
        let dataset = name.dataset.as_deref();
        if dataset.is_some_and(|d| d.eq_ignore_ascii_case("_session")) && name.project.is_none() {
            return format!("_session.{}", name.name).to_lowercase();
        }
        let mut parts: Vec<String> = Vec::new();
        match (&name.project, dataset) {
            (Some(p), Some(d)) => {
                parts.push(p.clone());
                parts.push(d.to_string());
            }
            (None, Some(d)) => {
                if let Some(p) = &self.default_project {
                    parts.push(p.clone());
                }
                parts.push(d.to_string());
            }
            (_, None) => {
                if let Some(p) = &self.default_project {
                    if self.default_dataset.is_some() {
                        parts.push(p.clone());
                    }
                }
                if let Some(d) = &self.default_dataset {
                    parts.push(d.clone());
                }
            }
        }
        parts.push(name.name.clone());
        parts.join(".").to_lowercase()
    }

    pub fn key_of(&self, name: &ObjectName) -> String {
        self.key(&name.table_name())
    }

    /// The key of a written name (`a.b.c`, with backticks or not).
    pub fn key_text(&self, name: &str) -> String {
        self.key(&TableName::parse(name))
    }

    /// The canonical form of every key in the catalog.
    pub(crate) fn normalized(&self) -> NormalizedCatalog {
        let mut tables = BTreeMap::new();
        for (name, cols) in &self.tables {
            tables.insert(self.key_text(name), cols.clone());
        }
        let mut views = BTreeMap::new();
        for (name, sql) in &self.views {
            views.insert(self.key_text(name), sql.clone());
        }
        let mut routines = BTreeMap::new();
        for (name, ddl) in &self.routines {
            routines.insert(self.key_text(name), ddl.clone());
        }
        let files = self
            .files
            .iter()
            .map(|(k, v)| (k.trim().to_string(), v.clone()))
            .collect();
        NormalizedCatalog {
            tables,
            views,
            routines,
            files,
        }
    }
}

pub(crate) struct NormalizedCatalog {
    pub tables: BTreeMap<String, Vec<ColumnSchema>>,
    pub views: BTreeMap<String, String>,
    pub routines: BTreeMap<String, String>,
    pub files: BTreeMap<String, Vec<ColumnSchema>>,
}

/// Why no lineage document could be produced. Every variant is about the input: a record the
/// caller must supply, or SQL that is not a valid BigQuery script. There is no partial result.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[serde(tag = "error", rename_all = "snake_case")]
pub enum LineageError {
    /// The SQL does not parse.
    #[error("{what} does not parse: {message}")]
    Parse { what: String, message: String },
    /// A table's columns are needed and no record gives them.
    #[error(
        "the columns of {table} are needed ({needed_for}) at {statement}: supply its \
         INFORMATION_SCHEMA.COLUMNS rows"
    )]
    MissingTableSchema {
        table: String,
        needed_for: String,
        statement: String,
    },
    /// A routine (procedure, function, table function) the script calls is not defined in the
    /// script and no record gives its definition.
    #[error(
        "{routine} is called at {statement} but its definition is not supplied: supply its \
         INFORMATION_SCHEMA.ROUTINES ddl"
    )]
    MissingRoutine { routine: String, statement: String },
    /// The columns of the files a statement loads are not known.
    #[error(
        "the columns of the files {uris} loaded at {statement} are not known: give the schema in \
         the statement or supply the file columns"
    )]
    MissingFileSchema { uris: String, statement: String },
    /// `EXECUTE IMMEDIATE` text that depends on table data, with no executed child-job records.
    #[error(
        "EXECUTE IMMEDIATE at {statement} runs SQL built from table data; supply the \
         INFORMATION_SCHEMA.JOBS rows of the child jobs of parent job {parent_job} for that \
         statement"
    )]
    MissingChildJobs {
        parent_job: String,
        statement: String,
    },
    /// The script cannot run in BigQuery: a statement that fails on every path outside an
    /// exception handler (a table that does not exist, a column it does not have, ...).
    #[error("the script cannot run at {statement}: {message}")]
    InvalidScript { statement: String, message: String },
}

pub type Result<T> = std::result::Result<T, LineageError>;

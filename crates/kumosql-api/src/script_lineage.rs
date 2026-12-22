//! `kumosql script-lineage`: the complete column lineage of BigQuery scripts.
//!
//! Every statement is interpreted, loops, branches, `CALL` and `EXECUTE IMMEDIATE` included
//! ([`kumosql_lineage`]). The answer is the whole lineage or the one record that is missing;
//! there is no partial result. Only the files named are read, and nothing is written.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use kumosql_analysis::baseline::GateResult;
use kumosql_lineage::{
    analyze_scripts, Catalog, ChildJob, ColumnSchema, LineageError, ScriptInput, StatementInfo,
    TableLineage,
};
use kumosql_pipeline::job_sql::{load_jobs, read_export};
use kumosql_pipeline::known_lineage::KnownLineage;
use kumosql_pipeline::view_definitions::SavedViews;
use kumosql_pipeline::ProcedureSet;
use kumosql_pipeline::{SchemaField, SchemaFile};
use kumosql_sql::ast::Statement;
use kumosql_sql::printer::to_sql;
use kumosql_sql::SqlError;
use serde::Serialize;
use serde_json::Value;

use crate::gates::gated;
use crate::{
    display_name, load_schema, require_file, CliError, Command, Envelope, ErrorKind, Output,
};

fn bad_input(message: impl Into<String>) -> CliError {
    CliError::new(ErrorKind::BadInput, message)
}

fn bad_args(message: impl Into<String>) -> CliError {
    CliError::new(ErrorKind::BadArguments, message)
}

/// Where a script comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScriptSource {
    /// A `.sql` file, or a folder whose `.sql` files run in path order.
    Path(PathBuf),
    /// The text itself (from standard input).
    Text(String),
}

/// The arguments of [`script_lineage`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScriptLineageArgs {
    /// The scripts, run one after another. Empty reads the script of `job_id` from `jobs`.
    pub scripts: Vec<ScriptSource>,
    /// The columns of the tables that exist before the scripts run.
    pub schema: Option<PathBuf>,
    /// Views and routines that exist before the scripts run: `.sql` files with their `CREATE`
    /// statements, folders of them, or `INFORMATION_SCHEMA.VIEWS` / `ROUTINES` exports.
    pub definitions: Vec<PathBuf>,
    /// The columns of files a `LOAD DATA` reads without a schema: a JSON object by URI.
    pub file_columns: Option<PathBuf>,
    /// Job histories, for the SQL that child jobs ran. A job that several of them hold counts
    /// once.
    pub jobs: Vec<PathBuf>,
    /// The job that ran the script.
    pub job_id: Option<String>,
    pub project: Option<String>,
    pub dataset: Option<String>,
    /// Report only this table.
    pub table: Option<String>,
    /// Report only this column of `table`.
    pub column: Option<String>,
    pub fail_on_incomplete: bool,
}

/// One script that was read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScriptRead {
    /// The file's name, `stdin`, or `job` for one read from the job history.
    pub name: String,
    pub statements: usize,
}

/// How many records the scripts were read against.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ScriptRecords {
    pub tables: usize,
    pub views: usize,
    pub routines: usize,
    pub files: usize,
    pub child_jobs: usize,
    /// Definitions not used: a row without a definition, a legacy SQL view, a view with its own
    /// column list. A script that reads one sees a table.
    pub definitions_skipped: usize,
}

/// Why there is no lineage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScriptLineageProblem {
    /// `missing_table_schema`, `missing_routine`, `missing_file_schema`, `missing_child_jobs`,
    /// `invalid_script` or `parse`.
    pub reason: &'static str,
    /// The table, routine, file URIs or parent job that has no record.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record: Option<String>,
    /// The statement that needs it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub statement: Option<String>,
    pub message: String,
    /// What to do about it.
    pub next: &'static str,
}

/// The report of [`script_lineage`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ScriptLineageOutput {
    pub scripts: Vec<ScriptRead>,
    pub records: ScriptRecords,
    /// Whether the lineage below is all of it. When false there is none, and `problem` says why.
    pub complete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<ScriptLineageProblem>,
    /// Every table and view the scripts write.
    pub tables: Vec<TableLineage>,
    /// Every statement, with what it did.
    pub statements: Vec<StatementInfo>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<GateResult>,
}

/// The `.sql` files of a folder and its subfolders, in path order. Links are not followed.
fn sql_files(folder: &Path, argument: &str) -> Result<Vec<PathBuf>, CliError> {
    let unreadable = |_| {
        CliError::new(
            ErrorKind::NotReadable,
            format!("{argument} {} could not be listed", display_name(folder)),
        )
    };
    let mut found = Vec::new();
    let mut folders = vec![folder.to_path_buf()];
    while let Some(next) = folders.pop() {
        for entry in std::fs::read_dir(&next).map_err(unreadable)? {
            let entry = entry.map_err(unreadable)?;
            let kind = entry.file_type().map_err(unreadable)?;
            let path = entry.path();
            if kind.is_dir() {
                folders.push(path);
            } else if kind.is_file() && has_extension(&path, "sql") {
                found.push(path);
            }
        }
    }
    found.sort();
    Ok(found)
}

fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(extension))
}

fn read_text(path: &Path, argument: &str) -> Result<String, CliError> {
    require_file(path, argument)?;
    kumosql_pipeline::fs_paths::read_to_string(path)
        .map(|text| text.trim_start_matches('\u{feff}').to_string())
        .map_err(|_| {
            CliError::new(
                ErrorKind::NotReadable,
                format!("{argument} {} could not be read", display_name(path)),
            )
        })
}

/// The BigQuery type of a schema field, or `None` when the file does not fully give it.
fn type_text(field: &SchemaField) -> Option<String> {
    let base = if field.fields.is_empty() {
        let written = field.field_type.as_deref()?.trim();
        if ["RECORD", "STRUCT"]
            .iter()
            .any(|t| written.eq_ignore_ascii_case(t))
        {
            return None;
        }
        written.to_string()
    } else {
        let fields: Option<Vec<String>> = field
            .fields
            .iter()
            .map(|f| Some(format!("`{}` {}", f.name, type_text(f)?)))
            .collect();
        format!("STRUCT<{}>", fields?.join(", "))
    };
    let repeated = field
        .mode
        .as_deref()
        .is_some_and(|m| m.eq_ignore_ascii_case("repeated"));
    let is_array = base.to_ascii_uppercase().starts_with("ARRAY");
    Some(if repeated && !is_array {
        format!("ARRAY<{base}>")
    } else {
        base
    })
}

/// The tables whose column list is known to be whole.
fn tables(schema: &SchemaFile) -> BTreeMap<String, Vec<ColumnSchema>> {
    schema
        .tables
        .iter()
        .filter(|(name, _)| {
            schema
                .column_sources
                .get(*name)
                .is_none_or(|source| source.is_complete())
        })
        .map(|(name, fields)| {
            let columns = fields
                .iter()
                .map(|field| ColumnSchema {
                    name: field.name.clone(),
                    data_type: type_text(field),
                    default: field.default.clone(),
                })
                .collect();
            (name.clone(), columns)
        })
        .collect()
}

/// Add the `CREATE VIEW`, `FUNCTION`, `TABLE FUNCTION` and `PROCEDURE` statements of `sql` to
/// the catalog. Returns how many it found and how many of them it had to leave out.
fn add_statements(catalog: &mut Catalog, sql: &str) -> Result<(usize, usize), SqlError> {
    let script = kumosql_sql::parse_script(sql)?;
    let (mut found, mut skipped) = (0, 0);
    for (statement, span) in script.statements.iter().zip(&script.spans) {
        let name = match statement {
            Statement::CreateView(view) => {
                found += 1;
                if view.columns.is_empty() {
                    let key = catalog.key_of(&view.name);
                    let query = to_sql(&Statement::Query(view.query.clone()));
                    catalog.views.insert(key, query);
                } else {
                    // The catalog holds a view's query only, which does not give these names.
                    skipped += 1;
                }
                continue;
            }
            Statement::CreateFunction(function) => &function.name,
            Statement::CreateTableFunction(function) => &function.name,
            Statement::CreateProcedure(procedure) => &procedure.name,
            _ => continue,
        };
        found += 1;
        let key = catalog.key_of(name);
        let ddl = sql
            .get(span.start..span.end)
            .ok_or_else(|| SqlError::Validation("a statement has no text".into()))?;
        catalog.routines.insert(key, ddl.to_string());
    }
    Ok((found, skipped))
}

/// A row of an `INFORMATION_SCHEMA` export, by lowercase column name.
struct ExportRow(BTreeMap<String, Value>);

impl ExportRow {
    fn new(row: serde_json::Map<String, Value>) -> ExportRow {
        let lower = |(key, value): (String, Value)| (key.to_ascii_lowercase(), value);
        ExportRow(row.into_iter().map(lower).collect())
    }

    fn text(&self, column: &str) -> Option<&str> {
        let value = self.0.get(column)?.as_str()?.trim();
        (!value.is_empty()).then_some(value)
    }

    /// The full name in `<kind>_catalog`, `<kind>_schema` and `<kind>_name`.
    fn name(&self, kind: &str) -> Option<String> {
        let part = |part: &str| self.text(&format!("{kind}_{part}"));
        let name = part("name")?;
        let parts: Vec<&str> = [part("catalog"), part("schema"), Some(name)]
            .into_iter()
            .flatten()
            .collect();
        Some(parts.join("."))
    }

    fn is_legacy_sql(&self) -> bool {
        self.text("use_standard_sql")
            .is_some_and(|v| v.eq_ignore_ascii_case("no"))
    }
}

/// Add the rows of an `INFORMATION_SCHEMA.VIEWS`, `ROUTINES` or `TABLES` export.
fn add_rows(catalog: &mut Catalog, rows: Vec<serde_json::Map<String, Value>>) -> (usize, usize) {
    let (mut found, mut skipped) = (0, 0);
    for row in rows {
        let row = ExportRow::new(row);
        if let Some(name) = row.name("routine") {
            found += 1;
            match row.text("ddl") {
                Some(ddl) => {
                    let key = catalog.key_text(&name);
                    catalog.routines.insert(key, ddl.to_string());
                }
                None => skipped += 1,
            }
        } else if let Some(name) = row.name("table") {
            match (row.text("view_definition"), row.text("ddl")) {
                (Some(_), _) if row.is_legacy_sql() => {
                    found += 1;
                    skipped += 1;
                }
                (Some(query), _) => {
                    found += 1;
                    let key = catalog.key_text(&name);
                    catalog.views.insert(key, query.to_string());
                }
                // A TABLES row: its DDL creates a table, which --schema describes, or a view.
                (None, Some(ddl)) => match add_statements(catalog, ddl) {
                    Ok((f, s)) => {
                        found += f;
                        skipped += s;
                    }
                    Err(_) => {
                        found += 1;
                        skipped += 1;
                    }
                },
                (None, None) => {
                    found += 1;
                    skipped += 1;
                }
            }
        }
    }
    (found, skipped)
}

/// The error for a file that is not BigQuery SQL: where the parser stopped, and no SQL.
fn unparsed_file(argument: &str, name: &str, error: &SqlError) -> CliError {
    let place = crate::sql::error_place(error).map_or(String::new(), |p| format!(": {p}"));
    bad_input(format!(
        "{argument} {name} does not parse as BigQuery SQL{place}"
    ))
}

/// Read one `--definitions` path into the catalog. Returns how many definitions were left out.
fn add_definitions(catalog: &mut Catalog, path: &Path) -> Result<usize, CliError> {
    const ARGUMENT: &str = "--definitions";
    let folder = path.is_dir();
    let files = if folder {
        sql_files(path, ARGUMENT)?
    } else {
        require_file(path, ARGUMENT)?;
        vec![path.to_path_buf()]
    };
    let (mut found, mut skipped) = (0, 0);
    for file in &files {
        let (f, s) = if has_extension(file, "sql") {
            add_statements(catalog, &read_text(file, ARGUMENT)?)
                .map_err(|e| unparsed_file(ARGUMENT, &display_name(file), &e))?
        } else {
            let rows = read_export(file, "an INFORMATION_SCHEMA export").map_err(|_| {
                bad_input(format!(
                    "{ARGUMENT} {} is not a .sql file or an INFORMATION_SCHEMA export (JSON, JSON lines or CSV)",
                    display_name(file)
                ))
            })?;
            add_rows(catalog, rows)
        };
        found += f;
        skipped += s;
    }
    if found == 0 {
        return Err(bad_input(format!(
            "{ARGUMENT} {} defines no view or routine: give CREATE statements, or VIEWS or ROUTINES rows",
            display_name(path)
        )));
    }
    Ok(skipped)
}

/// The stored procedures that `paths` (`--procedures`) define. The first path that defines a
/// procedure wins. Other routines are passed over.
pub(crate) fn load_procedures(paths: &[PathBuf]) -> Result<ProcedureSet, CliError> {
    let mut all = ProcedureSet::new();
    for path in paths {
        let mut here = ProcedureSet::new();
        for text in routine_texts(path, "--procedures")? {
            here.add_sql(&text);
        }
        if here.is_empty() {
            return Err(no_routine("--procedures", path, "procedure", "PROCEDURE"));
        }
        all = all.with_fallback(&here);
    }
    Ok(all)
}

/// The SQL texts of `paths` (`--functions`), each path with at least one SQL function, scalar or
/// table.
pub(crate) fn load_functions(paths: &[PathBuf]) -> Result<Vec<String>, CliError> {
    let mut all = Vec::new();
    for path in paths {
        let texts = routine_texts(path, "--functions")?;
        let table_functions =
            || kumosql_sql::scripts::collect_table_functions(texts.iter().map(String::as_str));
        let scalar = |text: &String| !kumosql_sql::udf::function_definitions(text).is_empty();
        if !texts.iter().any(scalar) && table_functions().is_empty() {
            return Err(no_routine("--functions", path, "function", "FUNCTION"));
        }
        all.extend(texts);
    }
    Ok(all)
}

/// The view definitions that `paths` (`--views`) hold: the `CREATE VIEW` statements of `.sql` files
/// or folders, or the rows of an `INFORMATION_SCHEMA.VIEWS` (or `TABLES`, with its `ddl`) export.
/// The first path that defines a view wins.
pub(crate) fn load_views(paths: &[PathBuf]) -> Result<SavedViews, CliError> {
    const ARGUMENT: &str = "--views";
    let mut all = SavedViews::new();
    for path in paths {
        let files = if path.is_dir() {
            sql_files(path, ARGUMENT)?
        } else {
            require_file(path, ARGUMENT)?;
            vec![path.to_path_buf()]
        };
        let mut here = SavedViews::new();
        for file in &files {
            if has_extension(file, "sql") {
                here.add_sql(&read_text(file, ARGUMENT)?)
                    .map_err(|e| unparsed_file(ARGUMENT, &display_name(file), &e))?;
                continue;
            }
            let rows = read_export(file, "an INFORMATION_SCHEMA.VIEWS export").map_err(|_| {
                bad_input(format!(
                    "{ARGUMENT} {} is not a .sql file or an INFORMATION_SCHEMA.VIEWS export (JSON, JSON lines or CSV)",
                    display_name(file)
                ))
            })?;
            for row in rows.into_iter().map(ExportRow::new) {
                match (row.name("table"), row.text("view_definition")) {
                    (Some(name), Some(_)) if row.is_legacy_sql() => here.add_legacy(&name),
                    (Some(name), Some(query)) => here.add(&name, query),
                    // a TABLES row: its DDL creates a view, or a table, which is passed over
                    _ => row.text("ddl").is_some_and(|ddl| here.add_sql(ddl).is_ok()),
                };
            }
        }
        if here.is_empty() {
            return Err(bad_input(format!(
                "{ARGUMENT} {} defines no view with its dataset: give CREATE VIEW statements, or VIEWS rows with their view_definition",
                display_name(path)
            )));
        }
        all = all.with_fallback(here);
    }
    Ok(all)
}

/// The column lineage that the files of `--known-lineage` state: a `tables` mapping (YAML or JSON)
/// or rows of `table, column, source_table, source_column` (CSV, JSON array or JSON lines).
pub(crate) fn load_known_lineage(paths: &[PathBuf]) -> Result<KnownLineage, CliError> {
    const ARGUMENT: &str = "--known-lineage";
    let mut known = KnownLineage::new();
    for path in paths {
        let text = read_text(path, ARGUMENT)?;
        let rows = ["csv", "jsonl", "ndjson"]
            .iter()
            .any(|extension| has_extension(path, extension))
            || text.trim_start().starts_with('[');
        let added = if rows {
            read_export(path, "a list of lineage rows")
                .map_err(|_| "is not a list of rows (JSON, JSON lines or CSV)".to_string())
                .and_then(|rows| known.add_rows(&rows))
        } else {
            known.add_text(&text)
        };
        added.map_err(|why| bad_input(format!("{ARGUMENT} {}: {why}", display_name(path))))?;
    }
    Ok(known)
}

fn no_routine(argument: &str, path: &Path, kind: &str, keyword: &str) -> CliError {
    bad_input(format!(
        "{argument} {} defines no SQL {kind}: give CREATE {keyword} statements, or ROUTINES rows with their ddl",
        display_name(path)
    ))
}

/// The routine definitions a path holds: `.sql` files or folders, or the `ddl` of the rows of an
/// `INFORMATION_SCHEMA.ROUTINES` export.
pub(crate) fn routine_texts(path: &Path, argument: &str) -> Result<Vec<String>, CliError> {
    let files = if path.is_dir() {
        sql_files(path, argument)?
    } else {
        require_file(path, argument)?;
        vec![path.to_path_buf()]
    };
    let mut texts = Vec::new();
    for file in &files {
        let exports = ["json", "jsonl", "ndjson", "csv"];
        if !exports.iter().any(|kind| has_extension(file, kind)) {
            texts.push(read_text(file, argument)?);
            continue;
        }
        let rows = read_export(file, "an INFORMATION_SCHEMA.ROUTINES export").map_err(|_| {
            bad_input(format!(
                "{argument} {} is not an INFORMATION_SCHEMA.ROUTINES export (JSON, JSON lines or CSV)",
                display_name(file)
            ))
        })?;
        for row in rows {
            let ddl = row
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("ddl"))
                .and_then(|(_, ddl)| ddl.as_str());
            texts.extend(ddl.map(str::to_string));
        }
    }
    Ok(texts)
}

/// `{"gs://bucket/x*.csv": ["a", {"name": "b", "type": "INT64"}]}`
fn file_columns(path: &Path) -> Result<BTreeMap<String, Vec<ColumnSchema>>, CliError> {
    let invalid = || {
        bad_input(format!(
            "--file-columns {} is not a JSON object of file URIs, each with a list of columns",
            display_name(path)
        ))
    };
    let text = read_text(path, "--file-columns")?;
    let map: BTreeMap<String, Vec<Value>> = serde_json::from_str(&text).map_err(|_| invalid())?;
    map.into_iter()
        .map(|(uri, columns)| {
            let columns: Option<Vec<ColumnSchema>> = columns
                .iter()
                .map(|column| match column {
                    Value::String(name) => Some(ColumnSchema::new(name.clone())),
                    Value::Object(field) => Some(ColumnSchema {
                        name: field.get("name")?.as_str()?.to_string(),
                        data_type: field
                            .get("type")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        default: None,
                    }),
                    _ => None,
                })
                .collect();
            Ok((uri, columns.ok_or_else(invalid)?))
        })
        .collect()
}

/// The line and column a parser's message names.
fn place_in(message: &str) -> Option<(usize, usize)> {
    let number = |after: &str| {
        let start = message.rfind(after)? + after.len();
        let digits = message[start..]
            .split(|c: char| !c.is_ascii_digit())
            .next()?;
        digits.parse().ok()
    };
    Some((number("line ")?, number("column ")?))
}

fn problem(error: LineageError) -> ScriptLineageProblem {
    let message = match &error {
        // The parser's message can quote the SQL.
        LineageError::Parse { what, message } if message.contains("is not a statement this") => {
            format!("{what} is of a kind that is not read")
        }
        LineageError::Parse { what, message } => match place_in(message) {
            Some((line, column)) => {
                format!("{what} does not parse, at line {line}, column {column} of its text")
            }
            None => format!("{what} does not parse"),
        },
        other => other.to_string(),
    };
    let (reason, record, statement, next) = match error {
        LineageError::Parse { .. } => (
            "parse",
            None,
            None,
            "correct the definition, or the SQL text that EXECUTE IMMEDIATE runs",
        ),
        LineageError::MissingTableSchema {
            table, statement, ..
        } => (
            "missing_table_schema",
            Some(table),
            Some(statement),
            "give the table's columns with --schema",
        ),
        LineageError::MissingRoutine { routine, statement } => (
            "missing_routine",
            Some(routine),
            Some(statement),
            "give its CREATE statement or ROUTINES row with --definitions",
        ),
        LineageError::MissingFileSchema { uris, statement } => (
            "missing_file_schema",
            Some(uris),
            Some(statement),
            "give the columns of the files with --file-columns, or in the statement",
        ),
        LineageError::MissingChildJobs {
            parent_job,
            statement,
        } => (
            "missing_child_jobs",
            Some(parent_job),
            Some(statement),
            "give the job history with --jobs, and the job that ran the script with --job-id",
        ),
        LineageError::InvalidScript { statement, .. } => (
            "invalid_script",
            None,
            Some(statement),
            "correct the script, or the --schema and --definitions it is read against",
        ),
    };
    ScriptLineageProblem {
        reason,
        record,
        statement,
        message,
        next,
    }
}

/// Keep what `--table` and `--column` ask for.
fn narrow(
    tables: Vec<TableLineage>,
    catalog: &Catalog,
    table: Option<&str>,
    column: Option<&str>,
) -> Result<Vec<TableLineage>, CliError> {
    let Some(table) = table else {
        return Ok(tables);
    };
    let key = catalog.key_text(table);
    let ending = format!(".{}", table.replace('`', "").to_lowercase());
    let exact = tables.iter().any(|t| t.table == key);
    let mut kept: Vec<TableLineage> = tables
        .into_iter()
        .filter(|t| t.table == key || (!exact && t.table.ends_with(&ending)))
        .collect();
    if kept.is_empty() {
        return Err(bad_args("--table names no table that the scripts write"));
    }
    if let Some(column) = column {
        for t in &mut kept {
            t.columns.retain(|c| c.column.eq_ignore_ascii_case(column));
        }
        kept.retain(|t| !t.columns.is_empty());
        if kept.is_empty() {
            return Err(bad_args("--column names no column of --table"));
        }
    }
    Ok(kept)
}

/// `kumosql script-lineage`: where every column that BigQuery scripts write comes from.
pub fn script_lineage(args: &ScriptLineageArgs) -> Result<Envelope<ScriptLineageOutput>, CliError> {
    if args.column.is_some() && args.table.is_none() {
        return Err(bad_args("--column needs --table"));
    }
    let mut catalog = Catalog::with_defaults(args.project.as_deref(), args.dataset.as_deref());

    let mut jobs = Vec::new();
    let mut seen = BTreeSet::new();
    for path in &args.jobs {
        require_file(path, "--jobs file")?;
        let read = load_jobs(path).map_err(|_| {
            bad_input(format!(
                "--jobs {} is not a job history (JSON, JSON lines or CSV)",
                display_name(path)
            ))
        })?;
        // overlapping exports repeat a job, and one of them may lack its query text
        jobs.extend(read.into_iter().filter(|job| {
            job.query.trim().is_empty()
                || job.job_id.is_empty()
                || seen.insert((job.project.clone(), job.job_id.clone()))
        }));
    }

    let mut scripts: Vec<ScriptInput> = Vec::new();
    for source in &args.scripts {
        match source {
            ScriptSource::Text(sql) => scripts.push(ScriptInput::new("stdin", sql.clone())),
            ScriptSource::Path(path) if path.is_dir() => {
                let files = sql_files(path, "SCRIPT")?;
                if files.is_empty() {
                    return Err(bad_input(format!(
                        "SCRIPT {} holds no .sql files",
                        display_name(path)
                    )));
                }
                for file in files {
                    let name = file
                        .strip_prefix(path)
                        .unwrap_or(&file)
                        .to_string_lossy()
                        .replace('\\', "/");
                    scripts.push(ScriptInput::new(name, read_text(&file, "SCRIPT")?));
                }
            }
            ScriptSource::Path(path) => {
                scripts.push(ScriptInput::new(
                    display_name(path),
                    read_text(path, "SCRIPT")?,
                ));
            }
        }
    }
    match (&args.job_id, scripts.as_mut_slice()) {
        (None, []) => {
            return Err(bad_args(
                "give a SCRIPT, or --jobs and --job-id to read one from a job history",
            ));
        }
        (Some(id), []) => {
            if args.jobs.is_empty() {
                return Err(bad_args("--job-id without a SCRIPT needs --jobs"));
            }
            let job = jobs
                .iter()
                .find(|job| job.job_id == *id && !job.query.trim().is_empty())
                .ok_or_else(|| bad_args("--jobs has no job --job-id with query text"))?;
            let project = Some(job.project.as_str()).filter(|p| !p.is_empty());
            scripts.push(
                ScriptInput::new("job", job.query.clone())
                    .job(id.clone())
                    .defaults(args.project.as_deref().or(project), None),
            );
        }
        (Some(id), [script]) => script.job_id = Some(id.clone()),
        (Some(_), _) => {
            return Err(bad_args(
                "--job-id is the job of one script: give one SCRIPT",
            ));
        }
        (None, _) => {}
    }

    if let Some(schema) = load_schema(args.schema.as_deref())? {
        catalog.tables = tables(&schema);
    }
    let mut definitions_skipped = 0;
    for path in &args.definitions {
        definitions_skipped += add_definitions(&mut catalog, path)?;
    }
    if let Some(path) = &args.file_columns {
        catalog.files = file_columns(path)?;
    }
    // A failed child wrote nothing, and a dry run ran nothing.
    catalog.child_jobs = jobs
        .into_iter()
        .filter(|job| {
            !job.parent_job_id.is_empty()
                && !job.query.trim().is_empty()
                && !job.failed
                && !job.dry_run
        })
        .map(|job| ChildJob {
            job_id: job.job_id,
            parent_job_id: job.parent_job_id,
            query: job.query,
            creation_time: job.creation_time,
            statement_line: job.script_line,
            statement_column: None,
        })
        .collect();

    let mut read = Vec::new();
    for script in &scripts {
        let parsed = kumosql_sql::parse_script(&script.sql)
            .map_err(|e| unparsed_file("SCRIPT", &script.name, &e))?;
        read.push(ScriptRead {
            name: script.name.clone(),
            statements: parsed.statements.len(),
        });
    }

    let records = ScriptRecords {
        tables: catalog.tables.len(),
        views: catalog.views.len(),
        routines: catalog.routines.len(),
        files: catalog.files.len(),
        child_jobs: catalog.child_jobs.len(),
        definitions_skipped,
    };
    let (tables, statements, problem) = match analyze_scripts(&scripts, &catalog) {
        Ok(document) => (
            narrow(
                document.tables,
                &catalog,
                args.table.as_deref(),
                args.column.as_deref(),
            )?,
            document.statements,
            None,
        ),
        Err(error) => (Vec::new(), Vec::new(), Some(problem(error))),
    };
    let complete = problem.is_none();
    let gates = args
        .fail_on_incomplete
        .then(|| GateResult {
            gate: "incomplete".into(),
            passed: complete,
            measured: f64::from(u8::from(!complete)),
            threshold: 0.0,
            offenders: Vec::new(),
            message: if complete {
                "the lineage is complete".into()
            } else {
                "a record the scripts need is missing or invalid: see problem".into()
            },
        })
        .into_iter()
        .collect();
    Ok(Envelope::new(
        Command::ScriptLineage,
        ScriptLineageOutput {
            scripts: read,
            records,
            complete,
            problem,
            tables,
            statements,
            gates,
        },
    ))
}

impl ScriptLineageArgs {
    pub(crate) fn run(&self, pretty: bool) -> Output {
        gated(script_lineage(self), |r| &r.gates, pretty)
    }
}

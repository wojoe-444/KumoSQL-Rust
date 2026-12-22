//! Checks that read rows: profiles, key checks, reconciliations and the results of a
//! `fingerprint-sql` run.
//!
//! The rows are the caller's. A data file (CSV, TSV, JSON or JSON lines) is read into memory and
//! the generated read-only query runs on the built-in evaluator. With [`LocalTables::duckdb`] the
//! same query runs on a local DuckDB database, opened read-only by the DuckDB program the caller
//! installed. With [`LocalTables::results`] the query runs nowhere: its rows are read from files
//! that hold what a warehouse returned for it. No warehouse is contacted. [`data_profile`] writes a file only when asked to save;
//! the others write nothing.
//!
//! An error never quotes a value or a column name: the first line of a file without a header is
//! data.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use kumosql_analysis::baseline::GateResult;
use kumosql_analysis::data_profile::{self as profiles, Executor, LocalExecutor, ProfileError};
use kumosql_analysis::duckdb_executor::{DuckDbExecutor, DEFAULT_TIMEOUT};
use kumosql_analysis::fingerprint::{self, ModelDiff};
use kumosql_analysis::joinorder::{table_data, TableData};
use kumosql_analysis::reconcile::{
    self as reconciling, InputSpec, ReconcileExecutor, ReconcileOptions,
};
use kumosql_analysis::reconcile_rules::{self, KnownDiffRule};
use kumosql_analysis::saved_results::{ResultFormat, SavedResult, SavedResults, REFUSED};
use kumosql_analysis::{audit_columns as audit, join_sql, key_check as keys_of};
use serde::Serialize;
use serde_json::{json, Value};

use crate::gates::gated;
use crate::parity_analysis::{bad_args, bad_input, known_reconcile_error, parse_split};
use crate::{
    display_name, load_schema, require_file, CliError, Command, Envelope, ErrorKind, FloatArg,
    Output,
};

/// The largest data file read into memory. DuckDB reads larger tables.
pub const MAX_DATA_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// The data file suffixes read into memory.
const DATA_SUFFIXES: [&str; 6] = ["csv", "tsv", "txt", "json", "jsonl", "ndjson"];

// ------------------------------------------------------------------ where the rows are

/// Where the rows are: data files, or a DuckDB database.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct LocalTables {
    /// `NAME=FILE`: data files that a side or a query names as tables.
    pub tables: Vec<String>,
    /// Read the tables of this DuckDB database file instead.
    pub duckdb: Option<PathBuf>,
    /// The DuckDB program (default: `KUMOSQL_DUCKDB_CLI`, else `duckdb` on `PATH`).
    pub duckdb_cli: Option<PathBuf>,
    /// Seconds one DuckDB query may run (default 600).
    pub duckdb_timeout: Option<FloatArg>,
    /// Read the rows of the generated queries from these files instead: what a warehouse returned
    /// for the queries of `profile-sql`, `key-check-sql` or `reconcile-sql` with the same options.
    /// A folder stands for its data files.
    pub results: Vec<PathBuf>,
    /// The columns and types of the tables, for `results`. Same formats as `prove --schema`.
    pub schema: Option<PathBuf>,
}

/// A data file that was read, and the name of its table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TableFile {
    pub table: String,
    pub file: String,
}

enum Engine {
    Memory(LocalExecutor),
    DuckDb(DuckDbExecutor),
    Saved(Box<SavedResults>),
}

pub(crate) struct Data {
    engine: Engine,
    files: Vec<TableFile>,
}

fn is_data_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| DATA_SUFFIXES.contains(&e.to_ascii_lowercase().as_str()))
}

/// `NAME=FILE`, or a file alone. A file whose own name holds `=` is a file.
fn named_file(text: &str) -> (Option<&str>, &Path) {
    match text.split_once('=') {
        Some((name, file)) if !Path::new(text).is_file() => (Some(name.trim()), Path::new(file)),
        _ => (None, Path::new(text)),
    }
}

/// Comma-separated or repeated names, each once.
pub(crate) fn split_names(values: &[String]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for name in values.iter().flat_map(|v| v.split(',')).map(str::trim) {
        if !name.is_empty() && !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
    }
    names
}

fn check_size(path: &Path, role: &str, advice: &str) -> Result<(), CliError> {
    require_file(path, role)?;
    let size = kumosql_pipeline::fs_paths::metadata(path).map_or(0, |m| m.len());
    if size > MAX_DATA_FILE_BYTES {
        return Err(bad_input(format!(
            "the {role} {} is larger than {} MB{advice}",
            display_name(path),
            MAX_DATA_FILE_BYTES / 1024 / 1024
        )));
    }
    Ok(())
}

/// The data files `paths` name. A folder stands for the ones in it, by name.
fn result_files(paths: &[PathBuf]) -> Result<Vec<PathBuf>, CliError> {
    let mut files = Vec::new();
    for path in paths {
        if !path.is_dir() {
            files.push(path.clone());
            continue;
        }
        let entries = std::fs::read_dir(path).map_err(|_| {
            bad_input(format!(
                "the --results folder {} could not be read",
                display_name(path)
            ))
        })?;
        let mut inside: Vec<PathBuf> = entries
            .filter_map(|entry| Some(entry.ok()?.path()))
            .filter(|file| is_data_file(file) && file.is_file())
            .collect();
        if inside.is_empty() {
            return Err(bad_input(format!(
                "the --results folder {} has no .csv, .tsv, .json or .jsonl file",
                display_name(path)
            )));
        }
        inside.sort();
        files.append(&mut inside);
    }
    Ok(files)
}

fn saved_result(path: &Path) -> Result<SavedResult, CliError> {
    check_size(path, "--results file", "")?;
    let name = display_name(path);
    let suffix = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let format = match suffix.to_ascii_lowercase().as_str() {
        "csv" | "txt" => ResultFormat::Csv,
        "tsv" => ResultFormat::Tsv,
        "json" | "jsonl" | "ndjson" => ResultFormat::Json,
        _ => {
            return Err(bad_input(format!(
                "the --results file {name} is not a .csv, .tsv, .json or .jsonl file"
            )))
        }
    };
    kumosql_pipeline::fs_paths::read_to_string(path)
        .ok()
        .and_then(|text| SavedResult::parse(&name, &text, format))
        .ok_or_else(|| {
            bad_input(format!(
                "the --results file {name} could not be read as the rows of a query"
            ))
        })
}

impl Data {
    fn saved(from: &LocalTables) -> Result<Self, CliError> {
        if from.duckdb.is_some() || !from.tables.is_empty() {
            return Err(bad_args(
                "--results holds the rows of the queries, so it takes no --table and no --duckdb",
            ));
        }
        let schema = from.schema.as_deref().ok_or_else(|| {
            bad_args("--results needs --schema: the columns the queries were written for")
        })?;
        let schema = load_schema(Some(schema))?.unwrap_or_default();
        let files = result_files(&from.results)?;
        let results = files.iter().map(|file| saved_result(file));
        let results = results.collect::<Result<Vec<_>, _>>()?;
        Ok(Data {
            engine: Engine::Saved(Box::new(SavedResults::new(schema, results))),
            files: Vec::new(),
        })
    }

    /// Refuse a file of `--results` that belongs to no query of the check.
    fn all_read(&self) -> Result<(), CliError> {
        let Engine::Saved(saved) = &self.engine else {
            return Ok(());
        };
        let unused = saved.unused();
        if unused.is_empty() {
            return Ok(());
        }
        Err(bad_input(format!(
            "{REFUSED}no query of these options has the rows of {}",
            unused.join(", ")
        )))
    }

    pub(crate) fn open(from: &LocalTables) -> Result<Self, CliError> {
        if !from.results.is_empty() {
            return Self::saved(from);
        }
        if from.schema.is_some() {
            return Err(bad_args("--schema needs --results here"));
        }
        let Some(database) = &from.duckdb else {
            if from.duckdb_cli.is_some() || from.duckdb_timeout.is_some() {
                return Err(bad_args("--duckdb-cli and --duckdb-timeout need --duckdb"));
            }
            let mut data = Data {
                engine: Engine::Memory(LocalExecutor::new()),
                files: Vec::new(),
            };
            for text in &from.tables {
                let (Some(name), file) = named_file(text) else {
                    return Err(bad_args("--table takes NAME=FILE"));
                };
                data.load(Some(name), file, "--table file")?;
            }
            return Ok(data);
        };
        if !from.tables.is_empty() {
            return Err(bad_args(
                "--table reads files into memory; with --duckdb, name the tables of the database",
            ));
        }
        require_file(database, "DuckDB database")?;
        let timeout = from.duckdb_timeout.map_or(DEFAULT_TIMEOUT, FloatArg::get);
        if timeout <= 0.0 {
            return Err(bad_args("--duckdb-timeout must be above 0"));
        }
        let db = DuckDbExecutor::open(
            &database.to_string_lossy(),
            from.duckdb_cli.as_deref(),
            timeout,
        )
        .map_err(|e| bad_input(e.message))?;
        Ok(Data {
            engine: Engine::DuckDb(db),
            files: Vec::new(),
        })
    }

    fn has(&self, table: &str) -> bool {
        self.files
            .iter()
            .any(|f| f.table.eq_ignore_ascii_case(table))
    }

    /// A table name made from a file's name that no table has yet.
    fn free_name(&self, file: &Path) -> String {
        let base: String = file
            .file_stem()
            .map(|s| s.to_string_lossy())
            .unwrap_or_default()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let mut name = base.clone();
        let mut n = 2;
        while self.has(&name) {
            name = format!("{base}_{n}");
            n += 1;
        }
        name
    }

    /// Read `file` as a table: `name`, else one made from the file's name.
    fn load(&mut self, name: Option<&str>, file: &Path, role: &str) -> Result<String, CliError> {
        let table = match name {
            Some(name) if self.has(name) => {
                return Err(bad_args("two data files are given the same table name"))
            }
            Some(name) => name.to_string(),
            None => self.free_name(file),
        };
        let tables = match &mut self.engine {
            Engine::Memory(tables) => tables,
            Engine::DuckDb(_) => {
                return Err(bad_args(
                    "with --duckdb, name a table of the database, not a data file",
                ))
            }
            Engine::Saved(_) => {
                return Err(bad_args(
                    "with --results, name a table of the schema file, not a data file",
                ))
            }
        };
        let plain = |part: &str| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        };
        if !table.split('.').all(plain) {
            return Err(bad_args(
                "a table name has letters, digits, - and _, in parts separated by dots",
            ));
        }
        check_size(
            file,
            role,
            "; load it into a DuckDB database and give --duckdb",
        )?;
        tables
            .load_file(&table, file)
            .map_err(|e| data_error(&e, file, role))?;
        self.files.push(TableFile {
            table: table.clone(),
            file: display_name(file),
        });
        Ok(table)
    }

    /// One side of a comparison as the engine reads it: a query and a `.sql` file stay as they
    /// are, a data file becomes the table it was read into.
    fn side(&mut self, spec: &str, flag: &str) -> Result<String, CliError> {
        let text = spec.trim();
        let name = match InputSpec::from_legacy(text) {
            InputSpec::Query(_) => return Ok(text.to_string()),
            InputSpec::File(path) => {
                require_file(path, &format!("{flag} SQL file"))?;
                return Ok(text.to_string());
            }
            InputSpec::Table(name) => name.trim_matches('`'),
        };
        let file = Path::new(name);
        let in_memory = matches!(self.engine, Engine::Memory(_));
        if self.has(name) || (!in_memory && !(is_data_file(file) && file.is_file())) {
            return Ok(name.to_string());
        }
        if is_data_file(file) {
            return self.load(None, file, &format!("{flag} file"));
        }
        Err(CliError::new(
            ErrorKind::NotFound,
            format!(
                "{flag} is not a data file (.csv, .tsv, .json, .jsonl), a .sql file, a SELECT query or a table loaded with --table NAME=FILE"
            ),
        ))
    }

    fn executor(&mut self) -> &mut dyn ReconcileExecutor {
        match &mut self.engine {
            Engine::Memory(tables) => tables,
            Engine::DuckDb(db) => db,
            Engine::Saved(saved) => saved.as_mut(),
        }
    }

    /// Whether there are rows under this name. A database says so only when it is queried.
    pub(crate) fn can_read(&self, table: &str) -> bool {
        matches!(self.engine, Engine::DuckDb(_)) || self.has(table)
    }

    pub(crate) fn into_files(self) -> Vec<TableFile> {
        self.files
    }

    pub(crate) fn profiler(&mut self) -> &mut dyn Executor {
        match &mut self.engine {
            Engine::Memory(tables) => tables,
            Engine::DuckDb(db) => db,
            Engine::Saved(saved) => saved.as_mut(),
        }
    }
}

/// The rows of `NAME=FILE` data files by table name, for a command that reads whole tables.
pub(crate) fn read_tables(tables: &[String]) -> Result<BTreeMap<String, TableData>, CliError> {
    let data = Data::open(&LocalTables {
        tables: tables.to_vec(),
        ..LocalTables::default()
    })?;
    let mut out = BTreeMap::new();
    if let Engine::Memory(rows) = &data.engine {
        for file in &data.files {
            let read = rows.table(&file.table).map(table_data);
            let read = read.and_then(Result::ok).ok_or_else(|| {
                bad_input(format!(
                    "the --table file {} has a column of lists or objects, which join statistics cannot hold",
                    file.file
                ))
            })?;
            out.insert(file.table.clone(), read);
        }
    }
    Ok(out)
}

/// The rows of `NAME=FILE` data files, for a command that runs a query of its own.
pub(crate) fn read_rows(tables: &[String]) -> Result<Vec<(String, kumosql_eval::Table)>, CliError> {
    let data = Data::open(&LocalTables {
        tables: tables.to_vec(),
        ..LocalTables::default()
    })?;
    let Engine::Memory(rows) = &data.engine else {
        return Ok(Vec::new());
    };
    let read = |file: &TableFile| Some((file.table.clone(), rows.table(&file.table)?.clone()));
    Ok(data.files.iter().filter_map(read).collect())
}

/// A failure to read a data file. The parsers name a line or a column number, never a value; an
/// operating-system error is not repeated.
fn data_error(error: &ProfileError, file: &Path, role: &str) -> CliError {
    let name = display_name(file);
    let message = error.to_string();
    if message.starts_with("expected a JSON") || message.starts_with("unknown file type") {
        return bad_input(format!("the {role} {name}: {message}"));
    }
    bad_input(format!(
        "the {role} {name} could not be read as UTF-8 rows (.csv, .tsv, .json or .jsonl)"
    ))
}

/// What a failed check says. Anything that can hold a value or a column name is replaced.
pub(crate) fn failure(error: impl std::fmt::Display) -> CliError {
    const SAFE: [&str; 9] = [
        REFUSED,
        "--key ",
        "--top ",
        "the growth factor ",
        "there are no rules",
        "the row filter ",
        "the sample percent ",
        "top values ",
        "a column name with ",
    ];
    let message = error.to_string();
    if let Some(text) = known_reconcile_error(&message) {
        return bad_input(text);
    }
    if SAFE.iter().any(|start| message.starts_with(start)) {
        return bad_input(message);
    }
    bad_input(if message.contains(" has no column ") {
        "a named column is not in its table"
    } else if message.starts_with("rule '") {
        "a rule names a column that its side does not have"
    } else if message.starts_with("--map saved:") {
        "the saved crosswalk has entries for more than one pair of tables with these names; load the files with --table and the full table names"
    } else if message.starts_with("the crosswalk maps") {
        "the crosswalk maps one left column to two right columns"
    } else if message.starts_with("--on") {
        "--on takes key_column=other_column pairs that map --key columns, each once"
    } else if message.starts_with("DuckDB cannot run this query") {
        "DuckDB cannot run this check without changing its meaning"
    } else {
        "the check could not run on these rows (the reason is not shown, because it can quote a value)"
    })
}

// ------------------------------------------------------------------ data-profile

/// What [`data_profile`] profiles.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DataProfileArgs {
    /// Data files, each `FILE` or `NAME=FILE`, or tables of the DuckDB database.
    pub tables: Vec<String>,
    pub from: LocalTables,
    /// Only these columns (empty: all).
    pub columns: Vec<String>,
    pub exclude: Vec<String>,
    /// Profile a random share of the rows.
    pub sample_percent: Option<FloatArg>,
    /// One SQL condition applied to the rows first.
    pub row_filter: Option<String>,
    /// How many of the most common values are listed per column.
    pub top_values: usize,
    /// Leave out the minimum and maximum of text columns and the most common values.
    pub hide_values: bool,
    pub max_columns: usize,
    /// The distinct values of `from.results` were counted with `APPROX_COUNT_DISTINCT`, as
    /// `profile-sql --approximate` writes the query.
    pub approximate: bool,
    /// Save each profile in this folder.
    pub save_in: Option<PathBuf>,
    /// Add a Markdown summary of the profiles.
    pub markdown: bool,
}

/// A column that identifies a row, or nearly.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KeyCandidate {
    pub table: String,
    pub columns: Vec<String>,
    /// No value repeats.
    pub unique: bool,
    pub rows: u64,
    pub null_rows: u64,
    pub duplicate_rows: u64,
    pub verdict: String,
}

/// A profile that was saved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SavedProfile {
    pub table: String,
    pub file: String,
}

/// The profiles, in the shape [`crate::containment`] reads.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DataProfileOutput {
    pub profiles: Vec<Value>,
    pub key_candidates: Vec<KeyCandidate>,
    /// The files the tables were read from (empty with DuckDB).
    pub files: Vec<TableFile>,
    /// The profiles written, when asked to save.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub saved: Vec<SavedProfile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub markdown: Option<String>,
}

/// How many key candidates are listed per table.
const KEY_CANDIDATES: usize = 10;

/// Row count and, per column, nulls, distinct values, range, quantiles and most common values.
/// The document can be given to `kumosql containment` as it is.
pub fn data_profile(args: &DataProfileArgs) -> Result<Envelope<DataProfileOutput>, CliError> {
    if args.tables.is_empty() {
        return Err(bad_args("give at least one data file or table"));
    }
    if let Some(dir) = &args.save_in {
        kumosql_core::state::require_writes_at(dir, "the profile")
            .map_err(|e| bad_args(e.to_string()))?;
    }
    let saved_rows = !args.from.results.is_empty();
    if saved_rows && args.tables.len() > 1 {
        // the queries of two tables return the same columns
        return Err(bad_args("with --results, profile one table at a time"));
    }
    if args.approximate && !saved_rows {
        return Err(bad_args(
            "--approximate says how the rows of --results were counted",
        ));
    }
    let mut data = Data::open(&args.from)?;
    let mut names = Vec::new();
    for table in &args.tables {
        names.push(if saved_rows || args.from.duckdb.is_some() {
            table.clone()
        } else {
            let (name, file) = named_file(table);
            data.load(name, file, "data file")?
        });
    }
    let columns = split_names(&args.columns);
    let options = profiles::ProfileOptions {
        include: (!columns.is_empty()).then_some(columns),
        exclude: split_names(&args.exclude),
        sample_percent: args.sample_percent.map(FloatArg::get),
        row_filter: args.row_filter.clone(),
        top_values: args.top_values,
        include_values: !args.hide_values,
        approximate: args.approximate,
        max_columns: args.max_columns,
        chunk_size: profiles::DEFAULT_CHUNK,
        generated_at: None,
    };
    let mut found = Vec::new();
    for name in &names {
        found.push(profiles::profile_table(name, data.profiler(), &options).map_err(stopped_or)?);
    }
    data.all_read()?;
    let mut saved = Vec::new();
    if let Some(dir) = &args.save_in {
        for profile in &found {
            let path = profiles::save_profile(profile, None, dir)
                .map_err(|_| bad_input("the profile could not be saved in the profile folder"))?;
            saved.push(SavedProfile {
                table: profile.table.clone(),
                file: kumosql_pipeline::fs_paths::display_path(&path).to_string(),
            });
        }
    }
    let key_candidates = found
        .iter()
        .flat_map(|profile| profiles::key_candidates(profile, KEY_CANDIDATES))
        .map(|key| KeyCandidate {
            unique: key.unique(),
            verdict: key.verdict(),
            table: key.table,
            columns: key.columns,
            rows: key.rows,
            null_rows: key.null_rows,
            duplicate_rows: key.duplicate_rows,
        })
        .collect();
    let markdown = args.markdown.then(|| {
        let summaries: Vec<String> = found.iter().map(profiles::to_markdown).collect();
        summaries.join("\n\n")
    });
    Ok(Envelope::new(
        Command::DataProfile,
        DataProfileOutput {
            profiles: found.iter().map(profiles::DataProfile::to_json).collect(),
            key_candidates,
            files: data.files,
            saved,
            markdown,
        },
    ))
}

fn stopped_or(error: ProfileError) -> CliError {
    match error {
        ProfileError::Stopped(text) if text.starts_with(REFUSED) => bad_input(text),
        ProfileError::Stopped(_) => {
            bad_input("the DuckDB query was stopped at its time limit (--duckdb-timeout)")
        }
        other => failure(other),
    }
}

// ------------------------------------------------------------------ key-check

/// What [`key_check`] checks.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct KeyCheckArgs {
    /// A data file, a loaded table, a `.sql` file or a `SELECT` query.
    pub table: String,
    pub keys: Vec<String>,
    /// A table the first is to be joined with, given the same way.
    pub join: Option<String>,
    /// `key_column=other_column` for keys named differently in the joined table.
    pub on: Vec<String>,
    /// `left:COL` or `right:COL`: count the rows without a partner by the values of this column
    /// of the table (`left`) or of the joined table. Needs `join`.
    pub split: Option<String>,
    /// Show the key values of the largest repeating groups.
    pub include_samples: bool,
    /// How many repeating groups, and values of `split`, are listed.
    pub top: usize,
    pub from: LocalTables,
    /// Trip a gate when the key repeats, has a NULL or fans out.
    pub fail_on_problems: bool,
}

/// The document of a check that ran one query.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LocalCheckOutput {
    #[serde(flatten)]
    pub result: Value,
    /// The files the tables were read from (empty with DuckDB).
    pub files: Vec<TableFile>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<GateResult>,
}

/// The rows without a partner in the join, by the values of one column.
fn unmatched_by(
    executor: &mut dyn ReconcileExecutor,
    plan: &keys_of::KeyCheckPlan,
    split: &join_sql::Split,
) -> Result<Value, CliError> {
    let Some(other) = &plan.other else {
        return Ok(Value::Null);
    };
    let (side, column) = split;
    let source = if side == "left" {
        &plan.table.source
    } else {
        &other.source
    };
    let columns = executor.columns(source).map_err(failure)?;
    let Some(column) = columns.iter().find(|c| c.name.eq_ignore_ascii_case(column)) else {
        return Err(bad_input("--split names a column that its table lacks"));
    };
    let split = (side.clone(), column.name.clone());
    let read = |source: &str| format!("{source} AS kumo_src");
    let (left, right) = (read(&plan.table.source), read(&other.source));
    let sql = join_sql::build_sql(
        &left,
        &right,
        &plan.on,
        &plan.dialect,
        Some(&split),
        plan.top,
    )
    .map_err(failure)?;
    kumosql_sql::validate_readonly_query(&sql).map_err(failure)?;
    let rows = executor.run(&sql).map_err(failure)?;
    let profile = join_sql::read_rows(
        &rows,
        &plan.table.spec,
        &other.spec,
        &plan.on,
        &plan.dialect,
        Some(&split),
        plan.top,
    )
    .map_err(failure)?;
    Ok(json!({"side": split.0, "column": split.1, "unmatched": profile.unmatched_by}))
}

/// Whether the key columns identify a row: repeated keys, NULLs and, with a join, how far it
/// fans out.
pub fn key_check(args: &KeyCheckArgs) -> Result<Envelope<LocalCheckOutput>, CliError> {
    let split = parse_split(args.split.as_deref(), args.join.is_some())?;
    let mut data = Data::open(&args.from)?;
    let table = data.side(&args.table, "TABLE")?;
    let join = args
        .join
        .as_deref()
        .map(|spec| data.side(spec, "--join"))
        .transpose()?;
    let options = keys_of::KeyCheckOptions {
        join,
        on: args.on.clone(),
        include_samples: args.include_samples,
        top: args.top,
    };
    let result =
        keys_of::key_check(&table, &args.keys, data.executor(), &options).map_err(failure)?;
    let mut document = result.to_json();
    if let Some(split) = &split {
        let plan = keys_of::plan_key_check(&table, &args.keys, data.executor(), &options)
            .map_err(failure)?;
        document["join"]["split"] = unmatched_by(data.executor(), &plan, split)?;
    }
    data.all_read()?;
    let problems = result.problems();
    let gate = args.fail_on_problems.then(|| {
        let message = if problems.is_empty() {
            "the key is unique and never NULL".into()
        } else {
            problems.join(", ")
        };
        crate::gates::zero_gate("problems", problems.len(), message)
    });
    Ok(Envelope::new(
        Command::KeyCheck,
        LocalCheckOutput {
            result: document,
            files: data.files,
            gates: gate.into_iter().collect(),
        },
    ))
}

// ------------------------------------------------------------------ reconcile, rules-check

/// The two sides of a reconciliation and how their rows are matched.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ReconcileSides {
    /// A data file, a loaded table, a `.sql` file or a `SELECT` query.
    pub left: String,
    pub right: String,
    /// `column`, or `left_column=right_column`.
    pub keys: Vec<String>,
    pub from: LocalTables,
    /// Columns that are not compared.
    pub ignore: Vec<String>,
    /// A crosswalk file (`.json`, `.yml`, `.yaml`), or `saved` for the saved crosswalk.
    pub map: Option<String>,
    /// The folder `saved` reads (default: the KumoSQL data folder).
    pub data_dir: Option<PathBuf>,
    pub float_tolerance: FloatArg,
    pub float_relative: FloatArg,
    /// `column=ABSOLUTE`, `column=ABSOLUTE:RELATIVE` or `column=exact`, comma separated.
    pub tolerance: Option<String>,
}

/// What [`reconcile`] compares.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ReconcileArgs {
    pub sides: ReconcileSides,
    /// A file of named known-difference rules; the first rule that holds explains a row.
    pub rules: Option<PathBuf>,
    /// A known-differences file, as `reconcile-sql` reads it.
    pub known_differences: Option<PathBuf>,
    /// The names its entries are matched against (default: the tables).
    pub old_model: Option<String>,
    pub new_model: Option<String>,
    /// Show the keys of up to `sample_limit` unexplained rows of each kind.
    pub include_samples: bool,
    pub sample_limit: usize,
    /// Trip a gate when a row is unexplained.
    pub fail_on_unexplained: bool,
}

/// What [`rules_check`] checks.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RulesCheckArgs {
    pub sides: ReconcileSides,
    pub rules: PathBuf,
    /// A rule grew when it explains more rows than `verified_count` times this and than
    /// `verified_count` plus `min_growth`.
    pub growth_factor: FloatArg,
    pub min_growth: u64,
    /// Trip a gate when a rule is flagged.
    pub fail_on_flagged: bool,
}

pub(crate) fn load_rules(path: &Path) -> Result<Vec<KnownDiffRule>, CliError> {
    require_file(path, "rules file")?;
    reconcile_rules::load_rules(path).map_err(|e| bad_input(e.0))
}

fn load_map(spec: &str, data_dir: Option<&Path>) -> Result<reconciling::Crosswalk, CliError> {
    let dir = data_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(kumosql_analysis::metrics::default_crosswalk_dir);
    if spec.trim().eq_ignore_ascii_case("saved") {
        kumosql_analysis::equivalences::check_files(&dir).map_err(|e| bad_input(e.to_string()))?;
    } else if data_dir.is_some() {
        return Err(bad_args("--data-dir needs --map saved"));
    } else {
        require_file(Path::new(spec.trim()), "crosswalk file")?;
    }
    reconciling::load_crosswalk_spec(spec, &dir, None, None).map_err(|e| bad_input(e.to_string()))
}

/// The crosswalk of `--map` and `--data-dir`.
pub(crate) fn crosswalk(
    map: Option<&str>,
    data_dir: Option<&Path>,
) -> Result<Option<reconciling::Crosswalk>, CliError> {
    match map {
        Some(spec) => load_map(spec, data_dir).map(Some),
        None if data_dir.is_some() => Err(bad_args("--data-dir needs --map saved")),
        None => Ok(None),
    }
}

/// The two sides as the engine reads them, and the options they share.
fn prepare(sides: &ReconcileSides) -> Result<(Data, String, String, ReconcileOptions), CliError> {
    let crosswalk = crosswalk(sides.map.as_deref(), sides.data_dir.as_deref())?;
    let mut data = Data::open(&sides.from)?;
    let left = data.side(&sides.left, "--left")?;
    let right = data.side(&sides.right, "--right")?;
    if left == right {
        return Err(bad_args("--left and --right are the same"));
    }
    let options = ReconcileOptions {
        ignore: sides.ignore.clone(),
        crosswalk,
        rules: Vec::new(),
        known: None,
        include_samples: false,
        sample_limit: reconciling::DEFAULT_SAMPLE_LIMIT,
        standalone: false,
        float_tolerance: sides.float_tolerance.get(),
        float_relative: sides.float_relative.get(),
        tolerance: sides.tolerance.clone(),
        snapshot: None,
    };
    Ok((data, left, right, options))
}

fn key_refs(keys: &[String]) -> Vec<&str> {
    keys.iter().map(String::as_str).collect()
}

/// Match the rows of two tables by key and sort every row: matched, explained by a known
/// difference, or unexplained. Saved as a file, the document is what `kumosql mcp serve
/// --reconcile-results` reads.
pub fn reconcile(args: &ReconcileArgs) -> Result<Envelope<LocalCheckOutput>, CliError> {
    let (mut data, left, right, mut options) = prepare(&args.sides)?;
    options.include_samples = args.include_samples;
    options.sample_limit = args.sample_limit;
    if let Some(path) = &args.rules {
        options.rules = load_rules(path)?;
    }
    options.known = crate::semantic_parity::load_known_opt(
        args.known_differences.as_deref(),
        args.old_model.as_deref(),
        args.new_model.as_deref(),
    )?;
    let result = reconciling::reconcile(
        &left,
        &right,
        &key_refs(&args.sides.keys),
        data.executor(),
        &options,
    )
    .map_err(failure)?;
    data.all_read()?;
    let gate = args.fail_on_unexplained.then(|| {
        let rows = result.unexplained_rows;
        crate::gates::zero_gate(
            "unexplained",
            rows as usize,
            format!("{rows} row(s) are unexplained"),
        )
    });
    Ok(Envelope::new(
        Command::Reconcile,
        LocalCheckOutput {
            result: result.to_json(),
            files: data.files,
            gates: gate.into_iter().collect(),
        },
    ))
}

/// Whether each known-difference rule still explains rows, and not far more than when it was
/// verified.
pub fn rules_check(args: &RulesCheckArgs) -> Result<Envelope<LocalCheckOutput>, CliError> {
    let (mut data, left, right, mut options) = prepare(&args.sides)?;
    options.rules = load_rules(&args.rules)?;
    let result = reconciling::check_rules(
        &left,
        &right,
        &key_refs(&args.sides.keys),
        data.executor(),
        &options,
        args.growth_factor.get(),
        args.min_growth,
    )
    .map_err(failure)?;
    data.all_read()?;
    let gate = args.fail_on_flagged.then(|| {
        let flagged = result.flagged().len();
        crate::gates::zero_gate("flagged", flagged, format!("{flagged} rule(s) are flagged"))
    });
    Ok(Envelope::new(
        Command::RulesCheck,
        LocalCheckOutput {
            result: result.to_json(),
            files: data.files,
            gates: gate.into_iter().collect(),
        },
    ))
}

// ------------------------------------------------------------------ compare-outputs, audit-columns

type Rows = Vec<BTreeMap<String, Value>>;

fn rows_of(path: &Path, role: &str) -> Result<Rows, CliError> {
    check_size(path, role, "")?;
    let rows = profiles::read_rows(path).map_err(|e| data_error(&e, path, role))?;
    Ok(rows
        .into_iter()
        .map(|row| row.into_iter().collect())
        .collect())
}

/// The rows of a query of `fingerprint-sql`, which have these columns.
fn results_of(path: &Path, query: &str, columns: &[&str]) -> Result<Rows, CliError> {
    let rows = rows_of(path, "results file")?;
    let complete = |row: &BTreeMap<String, Value>| columns.iter().all(|c| row.contains_key(*c));
    if rows.is_empty() || !rows.iter().all(complete) {
        return Err(bad_input(format!(
            "the results file {} does not hold the rows of a {query} of fingerprint-sql (columns {})",
            display_name(path),
            columns.join(", ")
        )));
    }
    Ok(rows)
}

/// Results of the queries `fingerprint-sql` generates.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum OutputResults {
    /// The rows of `compare_sql`, and those of an earlier run.
    Compared {
        results: PathBuf,
        previous: Option<PathBuf>,
    },
    /// The rows of `before_sql` and of `after_sql`, and a snapshot taken before both.
    Snapshots {
        before: PathBuf,
        after: PathBuf,
        previous: Option<PathBuf>,
    },
}

/// What [`compare_outputs`] reads.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CompareOutputsArgs {
    pub results: OutputResults,
    /// Trip a gate when a table differs or cannot be compared.
    pub fail_on_difference: bool,
}

/// The verdict per table.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CompareOutputsOutput {
    /// Every table matches.
    pub matches: bool,
    /// How many tables have each status.
    pub counts: BTreeMap<String, usize>,
    pub models: Vec<ModelDiff>,
    /// Columns that look like load times, with the flag that leaves them out. Never applied.
    pub audit_columns: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<GateResult>,
}

/// Whether the tables hold the same rows, from the results of the queries `fingerprint-sql`
/// generated.
pub fn compare_outputs(
    args: &CompareOutputsArgs,
) -> Result<Envelope<CompareOutputsOutput>, CliError> {
    const COMPARED: [&str; 7] = [
        "model",
        "column_name",
        "before_rows",
        "after_rows",
        "before_checksum",
        "after_checksum",
        "matches",
    ];
    const SNAPSHOT: [&str; 4] = ["model", "column_name", "row_count", "checksum"];
    let compared = |path: &PathBuf| results_of(path, "compare_sql", &COMPARED);
    let snapshot = |path: &PathBuf| results_of(path, "before_sql or after_sql", &SNAPSHOT);
    let (models, found) = match &args.results {
        OutputResults::Compared { results, previous } => {
            let rows = compared(results)?;
            let previous = previous.as_ref().map(compared).transpose()?;
            (
                fingerprint::summarize_comparison(&rows),
                fingerprint::audit_column_suggestions(&rows, None, previous.as_deref()),
            )
        }
        OutputResults::Snapshots {
            before,
            after,
            previous,
        } => {
            let (before, after) = (snapshot(before)?, snapshot(after)?);
            let previous = previous.as_ref().map(snapshot).transpose()?;
            (
                fingerprint::compare_snapshots(&before, &after),
                fingerprint::audit_column_suggestions(&before, Some(&after), previous.as_deref()),
            )
        }
    };
    let mut counts = BTreeMap::new();
    for model in &models {
        *counts.entry(model.status.clone()).or_insert(0) += 1;
    }
    let differing = models.iter().filter(|m| !m.matches()).count();
    let gate = args.fail_on_difference.then(|| {
        crate::gates::zero_gate(
            "difference",
            differing,
            format!("{differing} table(s) do not match"),
        )
    });
    Ok(Envelope::new(
        Command::CompareOutputs,
        CompareOutputsOutput {
            matches: differing == 0,
            counts,
            models,
            audit_columns: found
                .values()
                .flatten()
                .map(|column| column.to_json("compare-outputs"))
                .collect(),
            gates: gate.into_iter().collect(),
        },
    ))
}

/// One snapshot [`audit_columns`] read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SnapshotFile {
    pub file: String,
    pub rows: usize,
}

/// The proposed audit columns.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AuditColumnsOutput {
    pub snapshots: Vec<SnapshotFile>,
    pub keys: Vec<String>,
    pub audit_columns: Vec<Value>,
    /// Why nothing is proposed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Columns that changed on every row between snapshots of one table while every other column
/// stayed the same: load times. A third snapshot confirms the proposal of the first two.
pub fn audit_columns(
    snapshots: &[PathBuf],
    keys: &[String],
) -> Result<Envelope<AuditColumnsOutput>, CliError> {
    if snapshots.len() < 2 {
        return Err(bad_args(
            "give at least two snapshots of the table, oldest first",
        ));
    }
    let keys = split_names(keys);
    if keys.is_empty() {
        return Err(bad_args("give at least one --key column"));
    }
    let names = key_refs(&keys);
    let mut files = Vec::new();
    let mut keyed = Vec::new();
    for path in snapshots {
        let rows = rows_of(path, "snapshot")?;
        let has_key = |row: &BTreeMap<String, Value>| names.iter().all(|k| row.contains_key(*k));
        if !rows.iter().all(has_key) {
            return Err(bad_input(format!(
                "a row of the snapshot {} does not have the --key columns",
                display_name(path)
            )));
        }
        keyed.push(audit::rows_by_key(&rows, &names).map_err(|_| {
            bad_input(format!(
                "a key repeats in the snapshot {}: a snapshot has one row per key",
                display_name(path)
            ))
        })?);
        files.push(SnapshotFile {
            file: display_name(path),
            rows: rows.len(),
        });
    }
    let found = audit::propose_from_snapshots(&keyed, &BTreeMap::new(), audit::MIN_ROWS);
    let note = found.is_empty().then(|| {
        let keys_at = |i: usize| keyed[i].keys().collect::<BTreeSet<_>>();
        let last = keyed.len() - 1;
        if keys_at(last - 1) != keys_at(last) {
            "the last two snapshots do not have the same keys, so their rows cannot be compared"
        } else if keyed[last].len() < audit::MIN_ROWS {
            "the last two snapshots have too few rows"
        } else {
            "no load time stands out between the last two snapshots: nothing changed on every row, or another column changed too"
        }
        .to_string()
    });
    Ok(Envelope::new(
        Command::AuditColumns,
        AuditColumnsOutput {
            snapshots: files,
            keys,
            audit_columns: found.iter().map(|c| c.to_json("reconcile")).collect(),
            note,
        },
    ))
}

// ------------------------------------------------------------------ requests

/// One request that reads rows.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LocalDataRequest {
    /// [`data_profile`].
    Profile(Box<DataProfileArgs>),
    /// [`crate::profile_sql`].
    ProfileSql(Box<crate::ProfileSqlArgs>),
    /// [`key_check`].
    KeyCheck(Box<KeyCheckArgs>),
    /// [`reconcile`].
    Reconcile(Box<ReconcileArgs>),
    /// [`rules_check`].
    RulesCheck(Box<RulesCheckArgs>),
    /// [`compare_outputs`].
    CompareOutputs(CompareOutputsArgs),
    /// [`audit_columns`].
    AuditColumns {
        snapshots: Vec<PathBuf>,
        keys: Vec<String>,
    },
    /// [`crate::contracts_check`].
    ContractsCheck(Box<crate::ContractsCheckArgs>),
}

impl LocalDataRequest {
    pub(crate) fn run(&self, pretty: bool) -> Output {
        let checked = |result| gated(result, |o: &LocalCheckOutput| o.gates.as_slice(), pretty);
        match self {
            Self::Profile(args) => Output::document(data_profile(args), pretty),
            Self::ProfileSql(args) => Output::document(crate::profile_sql(args), pretty),
            Self::KeyCheck(args) => checked(key_check(args)),
            Self::Reconcile(args) => checked(reconcile(args)),
            Self::RulesCheck(args) => checked(rules_check(args)),
            Self::CompareOutputs(args) => gated(
                compare_outputs(args),
                |o: &CompareOutputsOutput| o.gates.as_slice(),
                pretty,
            ),
            Self::AuditColumns { snapshots, keys } => {
                Output::document(audit_columns(snapshots, keys), pretty)
            }
            Self::ContractsCheck(args) => gated(
                crate::contracts_check(args),
                |o: &crate::ContractsCheckOutput| o.gates.as_slice(),
                pretty,
            ),
        }
    }
}

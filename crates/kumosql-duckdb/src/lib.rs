//! One contained, read-only DuckDB backend, shared by `q run --duckdb`, the data commands
//! (`profile-table`, `reconcile`, `rules check`, `key-check`) and the MCP server's `profile_table`
//! and `join_profile`.
//!
//! KumoSQL-Rust builds no C code, so DuckDB is not linked in. It is an opt-in runtime
//! prerequisite: the `duckdb` command-line program (1.0 or newer; <https://duckdb.org/install>),
//! found as an explicit path, else `KUMOSQL_DUCKDB_CLI`, else `duckdb` on `PATH`. Nothing else in
//! KumoSQL needs it, and nothing starts it unless a DuckDB database is asked for.
//!
//! What keeps a run read-only and contained:
//!
//! * the query is parsed and checked as one `SELECT` first, then **translated** from the parsed
//!   tree ([`translate`]): only an allowlist of constructs has a translation, everything else is
//!   refused by name, and the text DuckDB receives is built from quoted identifiers, escaped
//!   strings, fixed keywords and allowlisted function names, on one line;
//! * the database file is opened with `-readonly` (`:memory:` for no file); the session then sets
//!   `enable_external_access=false` (no file reads or writes, no `ATTACH`, no `COPY`, no
//!   extension loading), turns the extension auto-install/auto-load off (no network) and locks
//!   the configuration, so the query cannot undo any of it;
//! * the process starts in a private empty folder with its home set there, so no `.duckdbrc`, no
//!   saved extension or secret is read, and its scratch files go there too; it is killed at the
//!   time limit and its output is read line by line with a size limit per line.
//!
//! The protocol is plain: the script goes to standard input (no argument length limit, no quoting),
//! the CLI prints JSON (`-json`, one object per row), and a begin and an end marker around the
//! statement tell a finished run from a crash. `DESCRIBE` plans (binds) the query without running
//! it, as BigQuery's dry run does; the run wraps the query so every column comes back in the form
//! the BigQuery backend writes the same type (DECIMAL and 128-bit integers as exact text,
//! timestamps as ISO 8601 in UTC, BLOB as base64, non-finite floats as `"NaN"`/`"Infinity"`).
//!
//! Local work has no bytes and no cost: nothing here reports either.
//!
//! [`translate_sql`] accepts GoogleSQL and static Dataform SQLX query bodies.
//! Use [`SqlxBindings`] for explicit local `ref`, `resolve` and `self` mappings.
//! No JS is run. Conditional SQL and operation blocks require compiled SQL.

mod sqlx;
pub mod translate;
pub mod types;

use std::borrow::Cow;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

pub use sqlx::{sanitize_reason, translate_sql, SqlxBindings};
pub use translate::{translate, translate_generated, Unsupported};

/// Environment variable naming the DuckDB command-line program.
pub const CLI_ENV: &str = "KUMOSQL_DUCKDB_CLI";

const BEGIN: &str = "kumosql:begin";
const END: &str = "kumosql:end";
/// The longest line of output read (one row), in bytes.
const MAX_LINE: usize = 64 << 20;
/// The most standard error text kept.
const MAX_STDERR: usize = 64 << 10;
/// The oldest DuckDB this is written for.
const MIN_MAJOR: u32 = 1;
const VERSION_WAIT: Duration = Duration::from_secs(30);

/// The session settings, run before the query. Order matters: `lock_configuration` is last.
const PRELUDE: [&str; 6] = [
    // BigQuery reads session times in UTC
    "SET TimeZone='UTC';",
    // BigQuery puts NULLs first when ascending and last when descending; DuckDB defaults to last
    "SET default_null_order='nulls_first_on_asc_last_on_desc';",
    // nothing is fetched from the network, nothing is installed
    "SET autoinstall_known_extensions=false;",
    "SET autoload_known_extensions=false;",
    // no file, no ATTACH, no COPY, no extension loading from the query
    "SET enable_external_access=false;",
    "SET lock_configuration=true;",
];

// ------------------------------------------------------------------------------------ errors

/// What kind of failure a [`DuckDbError`] is (callers map it to their own exit code or answer).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// The program or the database cannot be used: not found, too old, not a DuckDB file.
    Usage,
    /// DuckDB (or the translation) rejected the query, or its output could not be read.
    Sql,
    /// The time limit ran out; the process was stopped.
    Timeout,
    /// A scratch folder could not be made.
    Output,
}

/// A run that cannot go on: its kind and a one-line message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuckDbError {
    pub kind: ErrorKind,
    pub message: String,
}

impl DuckDbError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> DuckDbError {
        DuckDbError {
            kind,
            message: message.into(),
        }
    }

    fn usage(message: impl Into<String>) -> DuckDbError {
        DuckDbError::new(ErrorKind::Usage, message)
    }

    fn sql(message: impl Into<String>) -> DuckDbError {
        DuckDbError::new(ErrorKind::Sql, message)
    }
}

impl std::fmt::Display for DuckDbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DuckDbError {}

/// `text` cut to `limit` characters, with `...` when it was cut.
pub fn clip(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.to_string()
    } else {
        let cut: String = text.chars().take(limit.saturating_sub(3)).collect();
        format!("{cut}...")
    }
}

// ------------------------------------------------------------------------------------- cells

/// One result cell, in the form the BigQuery backend writes the same type. Objects keep the order
/// DuckDB's JSON gave them.
#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    List(Vec<Cell>),
    Map(Vec<(String, Cell)>),
}

impl Cell {
    fn from_json(v: &Value) -> Cell {
        match v {
            Value::Null => Cell::Null,
            Value::Bool(b) => Cell::Bool(*b),
            Value::Number(n) => n
                .as_i64()
                .map(Cell::Int)
                .unwrap_or_else(|| Cell::Float(n.as_f64().unwrap_or(f64::NAN))),
            Value::String(s) => Cell::Str(s.clone()),
            Value::Array(items) => Cell::List(items.iter().map(Cell::from_json).collect()),
            Value::Object(map) => Cell::Map(
                map.iter()
                    .map(|(k, v)| (k.clone(), Cell::from_json(v)))
                    .collect(),
            ),
        }
    }

    /// The cell as JSON (a non-finite float, which JSON cannot hold, is `null`).
    pub fn to_json(&self) -> Value {
        match self {
            Cell::Null => Value::Null,
            Cell::Bool(b) => Value::Bool(*b),
            Cell::Int(i) => Value::from(*i),
            Cell::Float(f) => serde_json::Number::from_f64(*f).map_or(Value::Null, Value::Number),
            Cell::Str(s) => Value::String(s.clone()),
            Cell::List(items) => Value::Array(items.iter().map(Cell::to_json).collect()),
            Cell::Map(items) => Value::Object(
                items
                    .iter()
                    .map(|(k, v)| (k.clone(), v.to_json()))
                    .collect(),
            ),
        }
    }
}

/// How a DuckDB column is brought back, from its type name.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// BOOLEAN, the integers that fit 64 bits, VARCHAR: JSON already has the right form.
    Native,
    /// DECIMAL, DATE, INTERVAL, UUID, ENUM, ...: DuckDB's own text, exact.
    Text,
    /// HUGEINT, UBIGINT, UHUGEINT, BIGNUM: text, read back as a number when it fits 64 bits.
    Hugeint,
    /// FLOAT, DOUBLE: text, so NaN and infinity survive.
    Float,
    Time,
    Timestamp,
    TimestampTz,
    Blob,
    /// LIST, ARRAY, STRUCT, MAP, UNION: DuckDB's JSON text, parsed.
    Nested,
}

/// A result column: its name, DuckDB's type name and how its values are read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub type_name: String,
    pub kind: Kind,
}

/// A run's result: the rows kept (at most the limit), and how many there were in all.
#[derive(Debug, Clone, PartialEq)]
pub struct Rows {
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<Cell>>,
    pub total_rows: u64,
    pub truncated: bool,
}

// ---------------------------------------------------------------------------------- the backend

/// A read-only DuckDB database (or none, `:memory:`) behind the command-line program.
pub struct DuckDb {
    cli: PathBuf,
    /// `None` for `:memory:`.
    database: Option<PathBuf>,
    timeout: Duration,
    sandbox: tempfile::TempDir,
    /// What a summary should say about this run (`not_checked`).
    pub notes: Vec<String>,
}

/// A private empty folder for the CLI's home, working directory and scratch files.
fn scratch_folder() -> std::io::Result<tempfile::TempDir> {
    let folder = tempfile::Builder::new()
        .prefix("kumosql-duckdb-")
        .tempdir()?;
    std::fs::create_dir(folder.path().join("home"))?;
    std::fs::create_dir(folder.path().join("spill"))?;
    std::fs::write(folder.path().join("init.sql"), b"")?;
    Ok(folder)
}

/// Kills the child if it is still running when this goes away (an error path or a panic).
struct Reaper(Option<Child>);

impl Drop for Reaper {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct End {
    success: bool,
    code: Option<i32>,
    stderr: String,
}

// The low-level API normally receives the translator's DuckDB dialect. Never
// reparse that dialect as GoogleSQL. Direct SQLX must go through the strict path.
fn duck_sql(sql: &str) -> Result<Cow<'_, str>, DuckDbError> {
    if kumosql_sql::looks_like_sqlx(sql.trim_start_matches('\u{feff}')) {
        return translate_sql(sql).map(Cow::Owned).map_err(DuckDbError::sql);
    }
    if sqlx::has_placeholder(sql) {
        return Err(DuckDbError::sql("unresolved SQLX placeholder"));
    }
    Ok(Cow::Borrowed(sql))
}

impl DuckDb {
    /// Check `database` (a file, or `:memory:`), find the CLI and its version. `cli` is an
    /// explicit program path; without one `KUMOSQL_DUCKDB_CLI`, then `duckdb` on `PATH`.
    pub fn open(
        database: &str,
        cli: Option<&Path>,
        timeout_seconds: f64,
    ) -> Result<DuckDb, DuckDbError> {
        let database = if database == ":memory:" {
            None
        } else {
            let path = Path::new(database);
            if !path.is_file() {
                return Err(DuckDbError::usage(format!(
                    "--duckdb: {database} is not a file"
                )));
            }
            Some(std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()))
        };
        let cli = match cli {
            Some(path) => path.to_path_buf(),
            None => match std::env::var_os(CLI_ENV).filter(|v| !v.is_empty()) {
                Some(value) => PathBuf::from(value),
                None => PathBuf::from("duckdb"),
            },
        };
        let sandbox = scratch_folder().map_err(|e| {
            DuckDbError::new(
                ErrorKind::Output,
                format!("could not make a scratch folder for the DuckDB CLI: {e}"),
            )
        })?;
        let mut db = DuckDb {
            cli,
            database,
            timeout: Duration::from_secs_f64(timeout_seconds.clamp(0.001, 6.0 * 3600.0)),
            sandbox,
            notes: Vec::new(),
        };
        db.check_version()?;
        Ok(db)
    }

    /// The program this backend runs.
    pub fn cli(&self) -> &Path {
        &self.cli
    }

    fn check_version(&mut self) -> Result<(), DuckDbError> {
        let mut first = None;
        let end = self.process(&["-version".into()], None, VERSION_WAIT, &mut |line| {
            if first.is_none() && !line.trim().is_empty() {
                first = Some(line.trim().to_string());
            }
            Ok(())
        })?;
        let Some(line) = first.filter(|_| end.success) else {
            return Err(DuckDbError::usage(format!(
                "--duckdb: {} did not report a DuckDB version{}",
                self.cli.display(),
                tail(&end.stderr)
            )));
        };
        match version_major(&line) {
            Some(major) if major < MIN_MAJOR => Err(DuckDbError::usage(format!(
                "--duckdb needs DuckDB {MIN_MAJOR}.0 or newer; {} is {}",
                self.cli.display(),
                clip(&line, 60)
            ))),
            Some(_) => Ok(()),
            None => {
                self.notes.push(format!(
                    "duckdb: the CLI answered {:?} to -version, so its version was not checked",
                    clip(&line, 60)
                ));
                Ok(())
            }
        }
    }

    // ------------------------------------------------------------------------------ process

    /// The arguments every session starts the CLI with.
    pub fn args(&self) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec!["-json".into(), "-bail".into(), "-batch".into()];
        args.push("-init".into());
        args.push(self.sandbox.path().join("init.sql").into());
        if let Some(database) = &self.database {
            args.push("-readonly".into());
            args.push(database.into());
        }
        args
    }

    /// The script a session sends: settings, a begin marker, the statement, an end marker.
    pub fn script(&self, statement: &str) -> String {
        let mut script = String::new();
        let spill = self.sandbox.path().join("spill");
        if let Some(text) = spill.to_str().filter(|t| !t.chars().any(char::is_control)) {
            script.push_str(&format!(
                "SET temp_directory='{}';\n",
                text.replace('\'', "''")
            ));
        }
        for setting in PRELUDE {
            script.push_str(setting);
            script.push('\n');
        }
        script.push_str(&format!("SELECT '{BEGIN}' AS marker;\n"));
        script.push_str(statement);
        script.push('\n');
        script.push_str(&format!("SELECT '{END}' AS marker;\n"));
        script
    }

    /// Start the CLI, feed it `script`, call `on_line` for every output line, and wait for it
    /// within `limit`. A line that `on_line` refuses, or the time running out, kills the process.
    fn process(
        &self,
        args: &[OsString],
        script: Option<String>,
        limit: Duration,
        on_line: &mut dyn FnMut(&str) -> Result<(), DuckDbError>,
    ) -> Result<End, DuckDbError> {
        let home = self.sandbox.path().join("home");
        let mut command = Command::new(&self.cli);
        command
            .args(args)
            .current_dir(self.sandbox.path())
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", &home)
            .env("XDG_DATA_HOME", &home)
            .env("XDG_CACHE_HOME", &home)
            .env_remove("HOMEDRIVE")
            .env_remove("HOMEPATH")
            .stdin(if script.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = command.spawn().map_err(|e| self.spawn_error(&e))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("piped");
        let stderr = child.stderr.take().expect("piped");
        let mut reaper = Reaper(Some(child));

        let writer = script.map(|text| {
            thread::spawn(move || {
                if let Some(mut stdin) = stdin {
                    let _ = stdin.write_all(text.as_bytes());
                }
            })
        });
        let (tx, rx) = mpsc::sync_channel::<Result<String, String>>(2048);
        let reader = thread::spawn(move || read_lines(stdout, &tx));
        let errors = thread::spawn(move || read_capped(stderr));

        let deadline = Instant::now() + limit;
        let mut failure: Option<DuckDbError> = None;
        loop {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(Ok(line)) => {
                    if let Err(e) = on_line(&line) {
                        failure = Some(e);
                        break;
                    }
                }
                Ok(Err(message)) => {
                    failure = Some(DuckDbError::sql(message));
                    break;
                }
                Err(RecvTimeoutError::Timeout) => {
                    failure = Some(self.timeout_error(limit));
                    break;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        drop(rx);
        let child = reaper.0.as_mut().expect("child");
        if failure.is_some() {
            let _ = child.kill();
        }
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    failure.get_or_insert_with(|| self.timeout_error(limit));
                    break child.wait().ok();
                }
                Ok(None) => thread::sleep(Duration::from_millis(5)),
                Err(_) => break None,
            }
        };
        reaper.0 = None;
        let _ = reader.join();
        let stderr = errors.join().unwrap_or_default();
        if let Some(writer) = writer {
            let _ = writer.join();
        }
        if let Some(failure) = failure {
            return Err(failure);
        }
        Ok(End {
            success: status.is_some_and(|s| s.success()),
            code: status.and_then(|s| s.code()),
            stderr,
        })
    }

    fn spawn_error(&self, error: &std::io::Error) -> DuckDbError {
        if error.kind() == std::io::ErrorKind::NotFound {
            DuckDbError::usage(format!(
                "--duckdb needs the DuckDB command-line program (1.0 or newer, https://duckdb.org/install): \
                 {} was not found. Put duckdb on PATH, or pass --duckdb-cli PATH, or set {CLI_ENV}",
                self.cli.display()
            ))
        } else {
            DuckDbError::usage(format!(
                "--duckdb: could not start {}: {error}",
                self.cli.display()
            ))
        }
    }

    fn timeout_error(&self, limit: Duration) -> DuckDbError {
        DuckDbError::new(
            ErrorKind::Timeout,
            format!(
                "the DuckDB query did not finish within {} seconds and was stopped; raise --timeout, or narrow the query",
                limit.as_secs_f64().round()
            ),
        )
    }

    /// Run one statement in a session; `on_row` gets every result row (a JSON object).
    fn session(&self, statement: &str, on_row: RowSink) -> Result<(), DuckDbError> {
        #[derive(PartialEq)]
        enum Seen {
            Nothing,
            Begun,
            Ended,
        }
        let mut seen = Seen::Nothing;
        let mut stray: Vec<String> = Vec::new();
        let end = self.process(
            &self.args(),
            Some(self.script(statement)),
            self.timeout,
            &mut |line| {
                let Some(text) = unframe(line) else {
                    return Ok(());
                };
                let object = match serde_json::from_str::<Value>(text) {
                    Ok(Value::Object(object)) => object,
                    _ => {
                        if seen == Seen::Begun {
                            stray.push(clip(text, 200));
                        }
                        return Ok(());
                    }
                };
                let marker = object.get("marker").and_then(Value::as_str);
                match seen {
                    Seen::Nothing => {
                        if marker == Some(BEGIN) {
                            seen = Seen::Begun;
                        }
                        Ok(())
                    }
                    Seen::Begun if marker == Some(END) => {
                        seen = Seen::Ended;
                        Ok(())
                    }
                    Seen::Begun => on_row(&object),
                    Seen::Ended => Ok(()),
                }
            },
        )?;
        if seen == Seen::Ended && end.success && stray.is_empty() {
            return Ok(());
        }
        let message = first_line(&end.stderr)
            .or_else(|| stray.first().cloned())
            .unwrap_or_else(|| match end.code {
                Some(code) => format!(
                    "the DuckDB CLI stopped with exit code {code} before the query finished"
                ),
                None => "the DuckDB CLI stopped before the query finished".to_string(),
            });
        if seen == Seen::Nothing {
            // before the first marker: the database could not be opened or a setting was refused
            return Err(DuckDbError::usage(format!(
                "--duckdb: DuckDB could not start the session: {message} (the CLI must be DuckDB 1.0 or newer, and the database a DuckDB file)"
            )));
        }
        Err(DuckDbError::sql(format!(
            "DuckDB rejected the query: {message}"
        )))
    }

    // -------------------------------------------------------------------------- plan and run

    /// Bind translated DuckDB SQL or a static SQLX query without running it.
    pub fn describe(&self, sql: &str) -> Result<Vec<Column>, DuckDbError> {
        self.describe_translated(&duck_sql(sql)?)
    }

    fn describe_translated(&self, sql: &str) -> Result<Vec<Column>, DuckDbError> {
        let mut columns = Vec::new();
        self.session(&format!("DESCRIBE {sql};"), &mut |row| {
            let name = row.get("column_name").and_then(Value::as_str);
            let type_name = row.get("column_type").and_then(Value::as_str);
            match (name, type_name) {
                (Some(name), Some(type_name)) => {
                    columns.push(Column {
                        name: name.to_string(),
                        type_name: type_name.to_string(),
                        kind: kind_of(type_name),
                    });
                    Ok(())
                }
                _ => Err(DuckDbError::sql(
                    "DuckDB's DESCRIBE answered in a shape this version does not know",
                )),
            }
        })?;
        if columns.is_empty() {
            return Err(DuckDbError::sql("DuckDB bound the query to no columns"));
        }
        Ok(columns)
    }

    /// Run the query whose columns [`DuckDb::describe`] returned: the first `max_rows` rows are
    /// kept, the rest are counted.
    pub fn run_described(
        &self,
        sql: &str,
        columns: &[Column],
        max_rows: usize,
    ) -> Result<Rows, DuckDbError> {
        self.run_translated(&duck_sql(sql)?, columns, max_rows)
    }

    fn run_translated(
        &self,
        sql: &str,
        columns: &[Column],
        max_rows: usize,
    ) -> Result<Rows, DuckDbError> {
        let list: Vec<String> = columns
            .iter()
            .enumerate()
            .map(|(i, c)| select_expr(&format!("c{i}"), c.kind))
            .collect();
        let names: Vec<String> = (0..columns.len()).map(|i| format!("\"c{i}\"")).collect();
        let statement = format!(
            "SELECT {} FROM ({sql}) AS \"t\"({});",
            list.join(", "),
            names.join(", ")
        );
        let mut rows: Vec<Vec<Cell>> = Vec::new();
        let mut total: u64 = 0;
        self.session(&statement, &mut |row| {
            total += 1;
            if rows.len() < max_rows {
                let mut cells = Vec::with_capacity(columns.len());
                for (i, column) in columns.iter().enumerate() {
                    let value = row.get(&format!("c{i}")).ok_or_else(|| {
                        DuckDbError::sql(
                            "a DuckDB result row is missing a column this version expects",
                        )
                    })?;
                    cells.push(decode(column.kind, value));
                }
                rows.push(cells);
            }
            Ok(())
        })?;
        Ok(Rows {
            columns: columns.to_vec(),
            truncated: total > rows.len() as u64,
            rows,
            total_rows: total,
        })
    }

    /// Bind and run translated DuckDB SQL or a static SQLX query. For GoogleSQL
    /// or SQLX with local bindings, use [`SqlxBindings::translate`] first.
    pub fn run(&self, sql: &str, max_rows: usize) -> Result<Rows, DuckDbError> {
        let sql = duck_sql(sql)?;
        let columns = self.describe_translated(&sql)?;
        self.run_translated(&sql, &columns, max_rows)
    }
}

/// What a summary should say about these result columns (`not_checked`): nested values are
/// DuckDB's JSON, in which a DECIMAL is a number, not exact text.
pub fn notes_for(columns: &[Column]) -> Vec<String> {
    if columns.iter().any(|c| {
        c.kind == Kind::Nested && c.type_name.to_ascii_uppercase().contains(NESTED_INEXACT)
    }) {
        vec!["duckdb: STRUCT, LIST and MAP values are written as DuckDB's JSON, so a DECIMAL or 128-bit integer inside one is a JSON number, not exact text".into()]
    } else {
        Vec::new()
    }
}

/// What a session calls for every result row (a JSON object).
type RowSink<'a> = &'a mut dyn FnMut(&Map<String, Value>) -> Result<(), DuckDbError>;

/// Types inside a nested value whose JSON form is not exact text.
const NESTED_INEXACT: &str = "DECIMAL";

fn tail(stderr: &str) -> String {
    first_line(stderr).map_or(String::new(), |l| format!(": {l}"))
}

/// The first line of the CLI's error text, without the `Error: ` the shell puts in front.
fn first_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| clip(l.strip_prefix("Error: ").unwrap_or(l), 240))
}

/// `v1.1.3 abcdef` / `1.2.0`: the major version.
fn version_major(line: &str) -> Option<u32> {
    let text = line.trim().strip_prefix('v').unwrap_or(line.trim());
    let digits: String = text.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() || !text[digits.len()..].starts_with('.') {
        return None;
    }
    digits.parse().ok()
}

// ------------------------------------------------------------------------------------ reading

/// Lines of `reader`, each at most [`MAX_LINE`] bytes, sent as text; a problem ends the stream.
fn read_lines(reader: impl Read, tx: &mpsc::SyncSender<Result<String, String>>) {
    let mut reader = BufReader::with_capacity(1 << 16, reader);
    let mut line: Vec<u8> = Vec::new();
    while let Ok(buffer) = reader.fill_buf() {
        if buffer.is_empty() {
            break;
        }
        let (used, newline) = match buffer.iter().position(|b| *b == b'\n') {
            Some(at) => {
                line.extend_from_slice(&buffer[..at]);
                (at + 1, true)
            }
            None => {
                line.extend_from_slice(buffer);
                (buffer.len(), false)
            }
        };
        reader.consume(used);
        if line.len() > MAX_LINE {
            let _ = tx.send(Err(format!(
                "a line of DuckDB's output is longer than {} MiB",
                MAX_LINE >> 20
            )));
            return;
        }
        if newline && !send_line(&mut line, tx) {
            return;
        }
    }
    send_line(&mut line, tx);
}

/// Send the bytes of one line as text (nothing for an empty line); `false` when reading should stop.
fn send_line(line: &mut Vec<u8>, tx: &mpsc::SyncSender<Result<String, String>>) -> bool {
    if line.is_empty() {
        return true;
    }
    match String::from_utf8(std::mem::take(line)) {
        Ok(text) => tx.send(Ok(text.trim_end_matches('\r').to_string())).is_ok(),
        Err(_) => {
            let _ = tx.send(Err("DuckDB printed text that is not UTF-8".to_string()));
            false
        }
    }
}

fn read_capped(reader: impl Read) -> String {
    let mut kept = Vec::new();
    let mut limited = reader.take(MAX_STDERR as u64);
    let _ = limited.read_to_end(&mut kept);
    let mut rest = limited.into_inner();
    let _ = std::io::copy(&mut rest, &mut std::io::sink());
    String::from_utf8_lossy(&kept).into_owned()
}

/// The JSON of one result line without the array brackets and commas `-json` wraps rows in.
fn unframe(line: &str) -> Option<&str> {
    let mut text = line.trim();
    if let Some(rest) = text.strip_prefix('[') {
        if rest.is_empty() || rest.starts_with(['{', ']']) {
            text = rest.trim_start();
        }
    }
    if let Some(rest) = text.strip_suffix(']') {
        if rest.is_empty() || rest.ends_with('}') {
            text = rest.trim_end();
        }
    }
    let text = text.strip_suffix(',').unwrap_or(text).trim();
    (!text.is_empty()).then_some(text)
}

// ------------------------------------------------------------------------------------- values

fn kind_of(type_name: &str) -> Kind {
    let t = type_name.trim().to_ascii_uppercase();
    if t.ends_with(']')
        || ["STRUCT(", "MAP(", "UNION(", "LIST("]
            .iter()
            .any(|p| t.starts_with(p))
    {
        return Kind::Nested;
    }
    let base = t.split('(').next().unwrap_or("").trim();
    match base {
        "BOOLEAN" | "BOOL" | "TINYINT" | "SMALLINT" | "INTEGER" | "INT" | "BIGINT" | "UTINYINT"
        | "USMALLINT" | "UINTEGER" | "VARCHAR" | "TEXT" | "STRING" | "CHAR" | "BPCHAR" => {
            Kind::Native
        }
        "HUGEINT" | "UHUGEINT" | "UBIGINT" | "BIGNUM" | "VARINT" => Kind::Hugeint,
        "FLOAT" | "DOUBLE" | "REAL" | "FLOAT4" | "FLOAT8" => Kind::Float,
        "TIME" => Kind::Time,
        "TIMESTAMP" | "TIMESTAMP_S" | "TIMESTAMP_MS" | "TIMESTAMP_NS" | "DATETIME" => {
            Kind::Timestamp
        }
        "TIMESTAMP WITH TIME ZONE" | "TIMESTAMPTZ" => Kind::TimestampTz,
        "BLOB" | "BYTEA" | "BINARY" | "VARBINARY" => Kind::Blob,
        _ => Kind::Text,
    }
}

/// The select-list entry that brings column `name` back in the form [`decode`] reads.
fn select_expr(name: &str, kind: Kind) -> String {
    let c = format!("\"{name}\"");
    match kind {
        Kind::Native => c,
        Kind::Float => format!(
            "CASE WHEN {c} IS NULL THEN NULL WHEN isnan({c}) THEN 'NaN' WHEN isinf({c}) THEN CASE WHEN {c} > 0 THEN 'Infinity' ELSE '-Infinity' END ELSE CAST(CAST({c} AS DOUBLE) AS VARCHAR) END AS {c}"
        ),
        Kind::Blob => format!("to_base64({c}) AS {c}"),
        Kind::Nested => format!("CAST(to_json({c}) AS VARCHAR) AS {c}"),
        Kind::Text | Kind::Hugeint | Kind::Time | Kind::Timestamp | Kind::TimestampTz => {
            format!("CAST({c} AS VARCHAR) AS {c}")
        }
    }
}

/// One cell, in the form the BigQuery backend writes the same type.
fn decode(kind: Kind, value: &Value) -> Cell {
    let Some(text) = value.as_str() else {
        return match value {
            Value::Null => Cell::Null,
            other => Cell::from_json(other),
        };
    };
    match kind {
        Kind::Native | Kind::Text | Kind::Blob => Cell::Str(text.to_string()),
        Kind::Hugeint => text
            .parse::<i64>()
            .map_or_else(|_| Cell::Str(text.to_string()), Cell::Int),
        Kind::Float => match text.parse::<f64>() {
            Ok(f) if f.is_finite() && !text.eq_ignore_ascii_case("nan") => Cell::Float(f),
            _ => Cell::Str(text.to_string()),
        },
        Kind::Time => Cell::Str(pad_fraction(text, 6)),
        Kind::Timestamp => Cell::Str(pad_fraction(&text.replacen(' ', "T", 1), 6)),
        Kind::TimestampTz => Cell::Str(utc_text(text)),
        Kind::Nested => serde_json::from_str::<Value>(text)
            .map_or_else(|_| Cell::Str(text.to_string()), |v| Cell::from_json(&v)),
    }
}

/// Fractional seconds padded to `width` digits (a value with none is left alone).
fn pad_fraction(text: &str, width: usize) -> String {
    let Some(dot) = text.find('.') else {
        return text.to_string();
    };
    let digits = text[dot + 1..]
        .chars()
        .take_while(char::is_ascii_digit)
        .count();
    if digits == 0 || digits >= width {
        return text.to_string();
    }
    let end = dot + 1 + digits;
    format!(
        "{}{}{}",
        &text[..end],
        "0".repeat(width - digits),
        &text[end..]
    )
}

/// `2024-01-01 00:00:00.5+00` as `2024-01-01T00:00:00.500000Z`; another offset, or infinity, as is.
fn utc_text(text: &str) -> String {
    let body = ["+00:00", "+00", "Z"]
        .iter()
        .find_map(|suffix| text.strip_suffix(suffix));
    let Some(body) = body.filter(|b| b.contains(':')) else {
        return text.to_string();
    };
    let body = body.replacen(' ', "T", 1);
    let body = if body.contains('.') {
        pad_fraction(&body, 6)
    } else {
        format!("{body}.000000")
    };
    format!("{body}Z")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn versions_are_read_from_the_cli_banner() {
        assert_eq!(version_major("v1.1.3 19864453f7"), Some(1));
        assert_eq!(version_major("1.2.0"), Some(1));
        assert_eq!(version_major("v0.10.2 1601d94f94"), Some(0));
        assert_eq!(version_major("v1.5.6 (Variegata) abc"), Some(1));
        assert_eq!(version_major("duckdb"), None);
        assert_eq!(version_major(""), None);
    }

    #[test]
    fn json_rows_are_unframed_whatever_the_line_breaks() {
        assert_eq!(unframe("[{\"a\":1},"), Some("{\"a\":1}"));
        assert_eq!(unframe("{\"a\":2},"), Some("{\"a\":2}"));
        assert_eq!(unframe("{\"a\":3}]"), Some("{\"a\":3}"));
        assert_eq!(unframe("[{\"a\":4}]"), Some("{\"a\":4}"));
        assert_eq!(unframe("{\"a\":[1,2]}"), Some("{\"a\":[1,2]}"));
        assert_eq!(unframe("[]"), None);
        assert_eq!(unframe("["), None);
        assert_eq!(unframe("]"), None);
        assert_eq!(unframe("  "), None);
        assert_eq!(unframe("Error: boom"), Some("Error: boom"));
    }

    #[test]
    fn duckdb_types_choose_how_a_column_is_read() {
        for (name, kind) in [
            ("INTEGER", Kind::Native),
            ("BIGINT", Kind::Native),
            ("VARCHAR", Kind::Native),
            ("BOOLEAN", Kind::Native),
            ("DECIMAL(18,3)", Kind::Text),
            ("DATE", Kind::Text),
            ("INTERVAL", Kind::Text),
            ("UUID", Kind::Text),
            ("HUGEINT", Kind::Hugeint),
            ("UBIGINT", Kind::Hugeint),
            ("DOUBLE", Kind::Float),
            ("FLOAT", Kind::Float),
            ("TIME", Kind::Time),
            ("TIMESTAMP", Kind::Timestamp),
            ("TIMESTAMP_NS", Kind::Timestamp),
            ("TIMESTAMP WITH TIME ZONE", Kind::TimestampTz),
            ("BLOB", Kind::Blob),
            ("INTEGER[]", Kind::Nested),
            ("INTEGER[3]", Kind::Nested),
            ("STRUCT(a INTEGER, b VARCHAR)", Kind::Nested),
            ("MAP(VARCHAR, INTEGER)", Kind::Nested),
            ("ENUM('a', 'b')", Kind::Text),
        ] {
            assert_eq!(kind_of(name), kind, "{name}");
        }
    }

    #[test]
    fn cells_are_written_like_the_bigquery_backend_writes_them() {
        let d = |kind, value: Value| decode(kind, &value);
        assert_eq!(d(Kind::Native, json!(7)), Cell::Int(7));
        assert_eq!(d(Kind::Native, json!("ann")), Cell::Str("ann".into()));
        assert_eq!(d(Kind::Native, json!(true)), Cell::Bool(true));
        assert_eq!(d(Kind::Native, Value::Null), Cell::Null);
        assert_eq!(d(Kind::Text, json!("2.50")), Cell::Str("2.50".into()));
        assert_eq!(d(Kind::Hugeint, json!("12")), Cell::Int(12));
        assert_eq!(
            d(Kind::Hugeint, json!("12345678901234567890123")),
            Cell::Str("12345678901234567890123".into())
        );
        assert_eq!(d(Kind::Float, json!("1.5")), Cell::Float(1.5));
        assert_eq!(d(Kind::Float, json!("1e+20")), Cell::Float(1e20));
        assert_eq!(d(Kind::Float, json!("NaN")), Cell::Str("NaN".into()));
        assert_eq!(
            d(Kind::Float, json!("-Infinity")),
            Cell::Str("-Infinity".into())
        );
        assert_eq!(
            d(Kind::Timestamp, json!("2024-01-02 03:04:05.5")),
            Cell::Str("2024-01-02T03:04:05.500000".into())
        );
        assert_eq!(
            d(Kind::Timestamp, json!("2024-01-02 03:04:05")),
            Cell::Str("2024-01-02T03:04:05".into())
        );
        assert_eq!(
            d(Kind::TimestampTz, json!("2024-01-02 03:04:05+00")),
            Cell::Str("2024-01-02T03:04:05.000000Z".into())
        );
        assert_eq!(
            d(Kind::TimestampTz, json!("2024-01-02 03:04:05.25+00")),
            Cell::Str("2024-01-02T03:04:05.250000Z".into())
        );
        assert_eq!(
            d(Kind::TimestampTz, json!("2024-01-02 03:04:05+02")),
            Cell::Str("2024-01-02 03:04:05+02".into())
        );
        assert_eq!(
            d(Kind::TimestampTz, json!("infinity")),
            Cell::Str("infinity".into())
        );
        assert_eq!(
            d(Kind::Time, json!("12:30:01.25")),
            Cell::Str("12:30:01.250000".into())
        );
        assert_eq!(d(Kind::Blob, json!("QUI=")), Cell::Str("QUI=".into()));
        assert_eq!(
            d(Kind::Nested, json!("{\"a\":[1,2],\"b\":null}")),
            Cell::Map(vec![
                ("a".into(), Cell::List(vec![Cell::Int(1), Cell::Int(2)])),
                ("b".into(), Cell::Null)
            ])
        );
    }

    #[test]
    fn every_column_kind_has_a_select_expression_that_keeps_its_name() {
        for kind in [
            Kind::Native,
            Kind::Text,
            Kind::Hugeint,
            Kind::Float,
            Kind::Time,
            Kind::Timestamp,
            Kind::TimestampTz,
            Kind::Blob,
            Kind::Nested,
        ] {
            let text = select_expr("c3", kind);
            assert!(text.contains("\"c3\""), "{text}");
            assert!(!text.contains('\n'));
        }
    }

    #[test]
    fn the_script_is_settings_markers_and_the_statement() {
        let opened = DuckDb::open(":memory:", Some(Path::new("cli-that-is-not-run")), 5.0);
        // opening probes the CLI version, which does not exist here
        assert!(opened.is_err());
        let sandbox = scratch_folder().unwrap();
        let db = DuckDb {
            cli: PathBuf::from("duckdb"),
            database: Some(PathBuf::from("/data/shop.duckdb")),
            timeout: Duration::from_secs(5),
            sandbox,
            notes: Vec::new(),
        };
        let script = db.script("DESCRIBE SELECT 1;");
        let lines: Vec<&str> = script.lines().collect();
        assert!(lines[0].starts_with("SET temp_directory='"), "{script}");
        assert!(script.contains("SET enable_external_access=false;"));
        assert!(script.contains("SET autoinstall_known_extensions=false;"));
        assert!(script.contains("SET autoload_known_extensions=false;"));
        assert!(script.contains("SET default_null_order='nulls_first_on_asc_last_on_desc';"));
        assert!(
            script.find("lock_configuration").unwrap()
                > script.find("enable_external_access").unwrap()
        );
        assert!(script.find(BEGIN).unwrap() < script.find("DESCRIBE").unwrap());
        assert!(script.find("DESCRIBE").unwrap() < script.find(END).unwrap());
        assert!(
            script.lines().all(|l| !l.starts_with('.')),
            "no dot command"
        );
        let args = db.args();
        let args: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"-readonly".to_string()));
        assert!(args.contains(&"-json".to_string()));
        assert!(args.contains(&"-bail".to_string()));
        assert_eq!(
            args.last().map(String::as_str),
            Some(&*db.database.as_ref().unwrap().to_string_lossy())
        );
        let memory = DuckDb {
            database: None,
            ..db
        };
        let args: Vec<String> = memory
            .args()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            !args.contains(&"-readonly".to_string()),
            "a transient database has nothing to protect"
        );
    }

    #[test]
    fn fractions_pad_to_microseconds() {
        assert_eq!(pad_fraction("12:00:00.5", 6), "12:00:00.500000");
        assert_eq!(pad_fraction("12:00:00", 6), "12:00:00");
        assert_eq!(pad_fraction("12:00:00.123456789", 6), "12:00:00.123456789");
    }
}

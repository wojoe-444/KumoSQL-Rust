//! Shared code of the #314 engine trial: the synthetic corpus, typed results in one form for
//! every engine, the runners for `kumosql-eval` and the contained DuckDB backend, and the
//! classification of an engine's answer against the native evaluator's.
//!
//! Nothing here uses the network or a warehouse. DuckDB runs only through the shipped
//! `kumosql_duckdb` translator and read-only backend; the one write is the setup that builds the
//! synthetic database file in a temporary folder. DataFusion is read from the results the Python
//! runner recorded (`datafusion/run.py`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

// ------------------------------------------------------------------------------------ corpus

#[derive(Debug, Clone, Deserialize)]
pub struct TableSpec {
    /// Column name and GoogleSQL type (`INT64`, `FLOAT64`, `STRING`).
    pub columns: Vec<(String, String)>,
    pub rows: Vec<Vec<Json>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Case {
    pub id: String,
    pub group: String,
    pub googlesql: String,
    /// Compare the result as a sequence only for a top-level ORDER BY.
    #[serde(default)]
    pub ordered: bool,
    /// A DataFusion respelling, when the GoogleSQL text does not mean the same there.
    #[serde(default)]
    pub datafusion: Option<String>,
    /// Record the optimized plans.
    #[serde(default)]
    pub plan: bool,
    /// Recorded outcome per engine key; a missing key means `agree`.
    #[serde(default)]
    pub expect: BTreeMap<String, String>,
    #[serde(default)]
    pub why: BTreeMap<String, String>,
}

impl Case {
    /// The recorded class for `engine` (`duckdb-1.5.6`, then `duckdb`; `datafusion`, ...).
    pub fn expected(&self, engine: &str) -> &str {
        if let Some(e) = self.expect.get(engine) {
            return e;
        }
        if let Some((family, _)) = engine.split_once('-') {
            if let Some(e) = self.expect.get(family) {
                return e;
            }
        }
        "agree"
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Corpus {
    pub tables: BTreeMap<String, TableSpec>,
    pub cases: Vec<Case>,
}

pub fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

pub fn corpus() -> Corpus {
    let text = fs::read_to_string(root().join("corpus/cases.json")).expect("corpus/cases.json");
    serde_json::from_str(&text).expect("a valid corpus")
}

impl Corpus {
    pub fn case(&self, id: &str) -> &Case {
        self.cases
            .iter()
            .find(|c| c.id == id)
            .unwrap_or_else(|| panic!("no case {id}"))
    }
}

// ------------------------------------------------------------------------------------ cells

/// One result value, typed by its column.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum Cell {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    /// A value outside the subset (a 128-bit integer, a decimal, ...), as text.
    Other(String),
}

impl Cell {
    /// Equal as BigQuery would print them: NaN equals NaN, and `-0.0` equals `0.0` (BigQuery
    /// leaves the sign of a zero group key unspecified). Inexact columns allow a relative
    /// difference of 1e-12.
    fn same(&self, other: &Cell, inexact: bool) -> bool {
        match (self, other) {
            (Cell::Float(a), Cell::Float(b)) => {
                (a.is_nan() && b.is_nan())
                    || a == b
                    || (inexact
                        && a.is_finite()
                        && b.is_finite()
                        && (a - b).abs() <= 1e-12 * a.abs().max(b.abs()))
            }
            (Cell::Int(a), Cell::Other(b)) | (Cell::Other(b), Cell::Int(a)) => a.to_string() == *b,
            (a, b) => a == b,
        }
    }

    /// The cell read from recorded JSON for a column of type `ty`.
    pub fn from_recorded(ty: &str, v: &Json) -> Cell {
        match v {
            Json::Null => Cell::Null,
            Json::Bool(b) => Cell::Bool(*b),
            Json::Number(n) => match n.as_i64() {
                Some(i) => Cell::Int(i),
                None => Cell::Float(n.as_f64().unwrap_or(f64::NAN)),
            },
            Json::String(s) if ty.starts_with("FLOAT") => Cell::Float(parse_float(s)),
            Json::String(s) => Cell::Str(s.clone()),
            other => Cell::Other(other.to_string()),
        }
    }

    pub fn to_json(&self) -> Json {
        match self {
            Cell::Null => Json::Null,
            Cell::Bool(b) => Json::Bool(*b),
            Cell::Int(i) => Json::from(*i),
            Cell::Float(f) => Json::String(float_text(*f)),
            Cell::Str(s) => Json::String(s.clone()),
            Cell::Other(s) => serde_json::json!({ "other": s }),
        }
    }
}

pub fn parse_float(s: &str) -> f64 {
    match s {
        "NaN" | "nan" => f64::NAN,
        "Infinity" | "inf" => f64::INFINITY,
        "-Infinity" | "-inf" => f64::NEG_INFINITY,
        other => other
            .parse()
            .unwrap_or_else(|_| panic!("not a float: {other}")),
    }
}

pub fn float_text(f: f64) -> String {
    if f.is_nan() {
        "NaN".into()
    } else if f.is_infinite() {
        if f > 0.0 { "Infinity" } else { "-Infinity" }.into()
    } else {
        format!("{f:?}")
    }
}

// ---------------------------------------------------------------------------------- outcomes

/// What one engine did with one query.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum Outcome {
    Rows {
        /// Column names and types, in GoogleSQL terms where the engine has the same type.
        columns: Vec<(String, String)>,
        rows: Vec<Vec<Cell>>,
    },
    /// The engine ran the query and raised an error.
    Error(String),
    /// The engine (or the translation to it) refused the query before running it.
    Unsupported(String),
}

impl Outcome {
    pub fn from_recorded(v: &Json) -> Outcome {
        let message = || v["message"].as_str().unwrap_or_default().to_string();
        match v["outcome"].as_str() {
            Some("rows") => {
                let columns: Vec<(String, String)> = v["columns"]
                    .as_array()
                    .expect("columns")
                    .iter()
                    .map(|c| {
                        (
                            c["name"].as_str().unwrap_or_default().to_string(),
                            c["type"].as_str().unwrap_or_default().to_string(),
                        )
                    })
                    .collect();
                let rows = v["rows"]
                    .as_array()
                    .expect("rows")
                    .iter()
                    .map(|r| {
                        r.as_array()
                            .expect("a row")
                            .iter()
                            .zip(&columns)
                            .map(|(cell, (_, ty))| Cell::from_recorded(ty, cell))
                            .collect()
                    })
                    .collect();
                Outcome::Rows { columns, rows }
            }
            Some("error") => Outcome::Error(message()),
            Some("unsupported") => Outcome::Unsupported(message()),
            other => panic!("unknown recorded outcome {other:?}"),
        }
    }

    pub fn to_json(&self) -> Json {
        match self {
            Outcome::Rows { columns, rows } => serde_json::json!({
                "outcome": "rows",
                "columns": columns.iter().map(|(n, t)| serde_json::json!({"name": n, "type": t})).collect::<Vec<_>>(),
                "rows": rows.iter().map(|r| r.iter().map(Cell::to_json).collect::<Vec<_>>()).collect::<Vec<_>>(),
            }),
            Outcome::Error(m) => serde_json::json!({"outcome": "error", "message": m}),
            Outcome::Unsupported(m) => serde_json::json!({"outcome": "unsupported", "message": m}),
        }
    }

    pub fn rows(&self) -> Option<&Vec<Vec<Cell>>> {
        match self {
            Outcome::Rows { rows, .. } => Some(rows),
            _ => None,
        }
    }
}

/// The native evaluator's answer: the outcome plus what the comparison must respect.
#[derive(Debug, Clone)]
pub struct Native {
    pub outcome: Outcome,
    /// An `ORDER BY` decides the row order.
    pub ordered: bool,
    /// Floating-point arithmetic whose last bits may differ took part.
    pub inexact: bool,
}

/// How an engine's answer compares with the native evaluator's, kept apart by cause.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    /// Same column types, same rows (as bags, or as sequences under `ORDER BY`).
    Agree,
    /// Same values, but a column type differs.
    TypeDifference,
    /// Both returned rows, and the rows differ.
    WrongResult,
    /// BigQuery semantics raise an error; the engine returned rows.
    MissedError,
    /// The engine raised an error at run time; the native evaluator returned rows.
    EngineError,
    /// Both raised an error.
    BothError,
    /// The engine, or the translation to it, refused the query.
    Unsupported,
    /// The native evaluator declined the query.
    NativeUnsupported,
}

impl Class {
    pub fn as_str(self) -> &'static str {
        match self {
            Class::Agree => "agree",
            Class::TypeDifference => "type_difference",
            Class::WrongResult => "wrong_result",
            Class::MissedError => "missed_error",
            Class::EngineError => "engine_error",
            Class::BothError => "both_error",
            Class::Unsupported => "unsupported",
            Class::NativeUnsupported => "native_unsupported",
        }
    }
}

fn same_rows(a: &[Vec<Cell>], b: &[Vec<Cell>], ordered: bool, inexact: bool) -> bool {
    let row = |x: &Vec<Cell>, y: &Vec<Cell>| {
        x.len() == y.len() && x.iter().zip(y).all(|(p, q)| p.same(q, inexact))
    };
    if a.len() != b.len() {
        return false;
    }
    if ordered {
        return a.iter().zip(b).all(|(x, y)| row(x, y));
    }
    // bags: match greedily (the corpus results are a few rows)
    let mut used = vec![false; b.len()];
    a.iter().all(
        |x| match (0..b.len()).find(|&j| !used[j] && row(x, &b[j])) {
            Some(j) => {
                used[j] = true;
                true
            }
            None => false,
        },
    )
}

pub fn classify(native: &Native, engine: &Outcome) -> Class {
    match (&native.outcome, engine) {
        (Outcome::Unsupported(_), _) => Class::NativeUnsupported,
        (_, Outcome::Unsupported(_)) => Class::Unsupported,
        (Outcome::Error(_), Outcome::Error(_)) => Class::BothError,
        (Outcome::Error(_), Outcome::Rows { .. }) => Class::MissedError,
        (Outcome::Rows { .. }, Outcome::Error(_)) => Class::EngineError,
        (
            Outcome::Rows {
                columns: nc,
                rows: nr,
            },
            Outcome::Rows {
                columns: ec,
                rows: er,
            },
        ) => {
            if !same_rows(nr, er, native.ordered, native.inexact) {
                Class::WrongResult
            } else if nc.iter().map(|c| &c.1).ne(ec.iter().map(|c| &c.1)) {
                Class::TypeDifference
            } else {
                Class::Agree
            }
        }
    }
}

// ------------------------------------------------------------------------------ native engine

pub fn native_database(corpus: &Corpus) -> kumosql_eval::Database {
    use kumosql_eval::{Database, Table, Value};
    Database::with_tables(corpus.tables.iter().map(|(name, spec)| {
        let columns: Vec<(&str, &str)> = spec
            .columns
            .iter()
            .map(|(c, t)| (c.as_str(), t.as_str()))
            .collect();
        let rows = spec
            .rows
            .iter()
            .map(|r| {
                r.iter()
                    .zip(&spec.columns)
                    .map(|(v, (_, ty))| match (v, ty.as_str()) {
                        (Json::Null, _) => Value::Null,
                        (v, "INT64") => Value::Int64(v.as_i64().expect("INT64")),
                        (Json::String(s), "FLOAT64") => Value::Float64(parse_float(s)),
                        (v, "FLOAT64") => Value::Float64(v.as_f64().expect("FLOAT64")),
                        (Json::String(s), "STRING") => Value::String(s.clone()),
                        (v, t) => panic!("{name}: {v} is not a {t}"),
                    })
                    .collect()
            })
            .collect();
        (
            name.as_str(),
            Table::with_types(&columns, rows).expect("a typed table"),
        )
    }))
}

pub fn native_cell(v: &kumosql_eval::Value) -> Cell {
    use kumosql_eval::Value;
    match v {
        Value::Null => Cell::Null,
        Value::Bool(b) => Cell::Bool(*b),
        Value::Int64(i) => Cell::Int(*i),
        Value::Float64(f) => Cell::Float(*f),
        Value::String(s) => Cell::Str(s.clone()),
        other => Cell::Other(format!("{other:?}")),
    }
}

pub fn run_native(sql: &str, db: &kumosql_eval::Database) -> Native {
    use kumosql_eval::{evaluate, EvalFailure, EvalOptions};
    match evaluate(sql, db, &EvalOptions::default()) {
        Ok(r) => Native {
            ordered: r.ordered,
            inexact: r.inexact,
            outcome: Outcome::Rows {
                columns: r
                    .columns
                    .iter()
                    .map(|(n, t)| (n.clone().unwrap_or_default(), t.to_string()))
                    .collect(),
                rows: r
                    .rows
                    .iter()
                    .map(|row| row.iter().map(native_cell).collect())
                    .collect(),
            },
        },
        Err(EvalFailure::RuntimeError(m)) => Native {
            outcome: Outcome::Error(m),
            ordered: false,
            inexact: false,
        },
        Err(e) => Native {
            outcome: Outcome::Unsupported(e.to_string()),
            ordered: false,
            inexact: false,
        },
    }
}

// ------------------------------------------------------------------------------ DuckDB engine

/// The DuckDB command-line programs to try: `ENGINE_TRIAL_DUCKDB` (paths separated by `;`), else
/// the pinned CLIs under `%LOCALAPPDATA%/KumoSQL-dev/duckdb-cli-v*/bin`. Missing ones are skipped.
pub fn duckdb_clis() -> Vec<PathBuf> {
    if let Some(list) = std::env::var_os("ENGINE_TRIAL_DUCKDB").filter(|v| !v.is_empty()) {
        let paths: Vec<_> = std::env::split_paths(&list).collect();
        for p in &paths {
            assert!(
                p.is_file(),
                "missing ENGINE_TRIAL_DUCKDB path: {}",
                p.display()
            );
        }
        return paths;
    }
    let Some(base) = std::env::var_os("LOCALAPPDATA") else {
        return Vec::new();
    };
    let exe = if cfg!(windows) {
        "duckdb.exe"
    } else {
        "duckdb"
    };
    ["v1.5.6", "v2.0.1"]
        .iter()
        .map(|v| {
            Path::new(&base)
                .join("KumoSQL-dev")
                .join(format!("duckdb-cli-{v}"))
                .join("bin")
                .join(exe)
        })
        .filter(|p| p.is_file())
        .collect()
}

/// `1.5.6` from `v1.5.6 (Variegata) 069cc9f9b5`, also when an informational line comes first.
pub fn duckdb_version(cli: &Path) -> String {
    let out = Command::new(cli)
        .arg("-version")
        .stdin(Stdio::null())
        .output()
        .expect("the DuckDB CLI starts");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "DuckDB version check failed");
    for (version, revision) in [("v1.5.6", "069cc9f9b5"), ("v2.0.1", "8d78114e90")] {
        if text.lines().any(|line| {
            let mut tokens = line.split_whitespace();
            tokens.next() == Some(version) && tokens.any(|s| s == revision)
        }) {
            return version[1..].to_owned();
        }
    }
    panic!("expected a pinned DuckDB version and revision, got {text:?}");
}

fn sql_literal(ty: &str, v: &Json) -> String {
    match (v, ty) {
        (Json::Null, _) => "NULL".into(),
        (v, "INT64") => v.as_i64().expect("INT64").to_string(),
        (Json::String(s), "FLOAT64") => format!("'{s}'::DOUBLE"),
        (v, "FLOAT64") => format!("{}::DOUBLE", v.as_f64().expect("FLOAT64")),
        (Json::String(s), "STRING") => format!("'{}'", s.replace('\'', "''")),
        (v, t) => panic!("{v} is not a {t}"),
    }
}

fn duck_type(ty: &str) -> &'static str {
    match ty {
        "INT64" => "BIGINT",
        "FLOAT64" => "DOUBLE",
        "STRING" => "VARCHAR",
        other => panic!("no DuckDB type for {other}"),
    }
}

/// The setup script for the corpus tables: experiment-only, never the scored path.
pub fn duckdb_setup(corpus: &Corpus) -> String {
    let mut sql = String::new();
    for (name, spec) in &corpus.tables {
        let cols: Vec<String> = spec
            .columns
            .iter()
            .map(|(c, t)| format!("\"{c}\" {}", duck_type(t)))
            .collect();
        sql.push_str(&format!("CREATE TABLE \"{name}\" ({});\n", cols.join(", ")));
        for row in &spec.rows {
            let vals: Vec<String> = row
                .iter()
                .zip(&spec.columns)
                .map(|(v, (_, t))| sql_literal(t, v))
                .collect();
            sql.push_str(&format!(
                "INSERT INTO \"{name}\" VALUES ({});\n",
                vals.join(", ")
            ));
        }
    }
    sql
}

/// Run `script` with the CLI in write mode on a new database file `folder/name.duckdb`, with
/// external access off. Setup only: scored queries go through [`DuckEngine`].
pub fn duckdb_build(cli: &Path, folder: &Path, name: &str, script: &str) -> PathBuf {
    let database = folder.join(format!("{name}.duckdb"));
    let home = folder.join("home");
    fs::create_dir_all(&home).expect("a home folder");
    // an empty init file, so no .duckdbrc is read
    fs::write(folder.join("no-init.sql"), "").expect("an init file");
    let script = format!(
        "SET autoinstall_known_extensions=false;\nSET autoload_known_extensions=false;\nSET enable_external_access=false;\n{script}"
    );
    let mut child = Command::new(cli)
        .arg("-bail")
        .arg("-batch")
        .arg("-init")
        .arg(folder.join("no-init.sql"))
        .arg(&database)
        .current_dir(folder)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the DuckDB CLI starts");
    {
        use std::io::Write;
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(script.as_bytes())
            .expect("the setup script is written");
    }
    let out = child.wait_with_output().expect("setup finishes");
    assert!(
        out.status.success(),
        "setup failed: {} {}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    database
}

/// The shipped path: read-only check, strict translation, then the contained backend.
pub struct DuckEngine {
    pub db: kumosql_duckdb::DuckDb,
    pub database: PathBuf,
    pub cli: PathBuf,
}

impl DuckEngine {
    pub fn open(cli: &Path, database: &Path, timeout_seconds: f64) -> DuckEngine {
        let db = kumosql_duckdb::DuckDb::open(
            database.to_str().expect("a UTF-8 path"),
            Some(cli),
            timeout_seconds,
        )
        .expect("the contained backend opens the database");
        DuckEngine {
            db,
            database: database.to_path_buf(),
            cli: cli.to_path_buf(),
        }
    }

    pub fn translate(sql: &str) -> Result<String, String> {
        kumosql_sql::validate_readonly_query(sql).map_err(|e| e.to_string())?;
        kumosql_duckdb::translate_sql(sql)
    }

    pub fn run(&self, sql: &str) -> Outcome {
        let duck = match Self::translate(sql) {
            Ok(d) => d,
            Err(why) => return Outcome::Unsupported(format!("translation: {why}")),
        };
        match self.db.run(&duck, 10_000) {
            Ok(rows) => Outcome::Rows {
                columns: rows
                    .columns
                    .iter()
                    .map(|c| (c.name.clone(), googlesql_type_of_duck(&c.type_name)))
                    .collect(),
                rows: rows
                    .rows
                    .iter()
                    .map(|r| {
                        r.iter()
                            .zip(&rows.columns)
                            .map(|(c, col)| duck_cell(c, &col.type_name))
                            .collect()
                    })
                    .collect(),
            },
            Err(e) if e.kind == kumosql_duckdb::ErrorKind::Sql => {
                // binder and parser errors are refusals; anything else happened while running
                let m = e.message;
                if [
                    "Binder Error",
                    "Parser Error",
                    "Catalog Error",
                    "Not implemented",
                ]
                .iter()
                .any(|p| m.contains(p))
                {
                    Outcome::Unsupported(m)
                } else {
                    Outcome::Error(m)
                }
            }
            Err(e) => panic!("the DuckDB backend failed: {e}"),
        }
    }

    /// The optimized physical plan of the translated query, from the CLI in read-only mode
    /// with external access off. Experiment-only: the backend has no plan entry point.
    pub fn explain(&self, sql: &str) -> Result<String, String> {
        let duck = Self::translate(sql)?;
        let folder = tempfile::tempdir().map_err(|e| e.to_string())?;
        fs::write(folder.path().join("no-init.sql"), "").map_err(|e| e.to_string())?;
        let script = format!(
            "SET autoinstall_known_extensions=false;\nSET autoload_known_extensions=false;\nSET enable_external_access=false;\nSET lock_configuration=true;\nEXPLAIN {duck};\n"
        );
        let mut child = Command::new(&self.cli)
            .args(["-list", "-batch", "-bail", "-readonly"])
            .arg("-init")
            .arg(folder.path().join("no-init.sql"))
            .arg(&self.database)
            .current_dir(folder.path())
            .env("HOME", folder.path())
            .env("USERPROFILE", folder.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        {
            use std::io::Write;
            child
                .stdin
                .take()
                .expect("stdin")
                .write_all(script.as_bytes())
                .map_err(|e| e.to_string())?;
        }
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).into_owned());
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

pub fn googlesql_type_of_duck(name: &str) -> String {
    match name.to_ascii_uppercase().as_str() {
        "BIGINT" => "INT64".into(),
        "DOUBLE" => "FLOAT64".into(),
        "VARCHAR" => "STRING".into(),
        "BOOLEAN" => "BOOL".into(),
        other => other.to_string(),
    }
}

fn duck_cell(c: &kumosql_duckdb::Cell, type_name: &str) -> Cell {
    use kumosql_duckdb::Cell as D;
    match c {
        D::Null => Cell::Null,
        D::Bool(b) => Cell::Bool(*b),
        D::Int(i) => Cell::Int(*i),
        D::Float(f) => Cell::Float(*f),
        D::Str(s) if type_name.eq_ignore_ascii_case("DOUBLE") => Cell::Float(parse_float(s)),
        D::Str(s) if type_name.eq_ignore_ascii_case("VARCHAR") => Cell::Str(s.clone()),
        D::Str(s) => Cell::Other(s.clone()),
        other => Cell::Other(other.to_json().to_string()),
    }
}

// ------------------------------------------------------------------------------- DataFusion

pub const DATAFUSION_RESULTS: &str = "results/datafusion-55.0.0.json";

/// The results the Python runner recorded.
pub fn datafusion_recorded() -> Json {
    let text = fs::read_to_string(root().join(DATAFUSION_RESULTS))
        .expect("recorded DataFusion results (run datafusion/run.py)");
    serde_json::from_str(&text).expect("valid recorded results")
}

// -------------------------------------------------------------------------------- reporting

/// Wall time of `f`, in milliseconds, with its value.
pub fn timed<T>(f: impl FnOnce() -> T) -> (T, f64) {
    let start = Instant::now();
    let v = f();
    (v, start.elapsed().as_secs_f64() * 1000.0)
}

pub fn median(mut xs: Vec<f64>) -> f64 {
    xs.sort_by(|a, b| a.partial_cmp(b).expect("finite"));
    xs[xs.len() / 2]
}

/// Write `value` under `results/` when `ENGINE_TRIAL_RECORD` is set.
pub fn record(name: &str, value: &Json) {
    if std::env::var_os("ENGINE_TRIAL_RECORD").is_some() {
        let path = root().join("results").join(name);
        fs::write(
            &path,
            serde_json::to_string_pretty(value).expect("JSON") + "\n",
        )
        .expect("results are written");
        println!("recorded {}", path.display());
    }
}

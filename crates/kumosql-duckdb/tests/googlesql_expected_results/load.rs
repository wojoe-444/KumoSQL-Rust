//! Input tables, built from the fixtures' printed rows and never from the query translator.
//!
//! Each `[prepare_database]` table becomes `CREATE TABLE` plus `INSERT` text written here from the
//! typed fixture values. The script is run once per file by the DuckDB program in write mode on a
//! scratch database file. That is test setup only. The scored queries then open the file through
//! the shipped read-only path. A table whose types or values have no exact DuckDB form is not
//! loaded, and the cases that read it are counted as `input_not_loadable`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use kumosql_googlesql_fixtures::types::{FixtureType, Scalar};
use kumosql_googlesql_fixtures::value::{Date, RowSet, Time, Value};
use kumosql_googlesql_fixtures::FixtureFile;

/// The DuckDB type that holds a fixture type exactly, or why there is none.
pub fn duck_type(ty: &FixtureType) -> Result<String, String> {
    Ok(match ty {
        FixtureType::Scalar(s) => match s {
            Scalar::Int64 => "BIGINT".into(),
            Scalar::Bool => "BOOLEAN".into(),
            Scalar::Double => "DOUBLE".into(),
            Scalar::Numeric => "DECIMAL(38,9)".into(),
            Scalar::String => "VARCHAR".into(),
            Scalar::Bytes => "BLOB".into(),
            Scalar::Date => "DATE".into(),
            Scalar::Time => "TIME".into(),
            Scalar::Datetime => "TIMESTAMP".into(),
            Scalar::Timestamp => "TIMESTAMPTZ".into(),
            Scalar::Interval => "INTERVAL".into(),
            other => {
                return Err(format!(
                    "{} has no exact DuckDB type here",
                    other.printed_name()
                ))
            }
        },
        FixtureType::Array(Some(elem)) => {
            if matches!(**elem, FixtureType::Array(_)) {
                return Err("an array of arrays".into());
            }
            format!("{}[]", duck_type(elem)?)
        }
        FixtureType::Array(None) => return Err("an array whose element type is unknown".into()),
        FixtureType::Struct(fields) => {
            let mut parts = Vec::new();
            for field in fields {
                let Some(name) = &field.name else {
                    return Err("an anonymous STRUCT field".into());
                };
                parts.push(format!("{} {}", ident(name), duck_type(&field.ty)?));
            }
            if parts.is_empty() {
                return Err("an empty STRUCT".into());
            }
            format!("STRUCT({})", parts.join(", "))
        }
        FixtureType::Parameterized { name, .. } => {
            return Err(format!("{name} has no exact DuckDB type here"))
        }
    })
}

pub fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Text as a DuckDB expression: plain printable ASCII as a literal, anything else from its UTF-8
/// bytes in hex, so no escape rule and no shell line handling can change it.
fn text_literal(s: &str) -> String {
    if s.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        format!("'{}'", s.replace('\'', "''"))
    } else {
        format!("decode(from_hex('{}'))", hex(s.as_bytes()))
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn date_text(d: &Date) -> Result<String, String> {
    if !(1..=9999).contains(&d.year) {
        return Err(format!("the year {}", d.year));
    }
    Ok(format!("{:04}-{:02}-{:02}", d.year, d.month, d.day))
}

fn micros_of(picos: u64) -> Result<u64, String> {
    if !picos.is_multiple_of(1_000_000) {
        return Err("a value below microseconds".into());
    }
    Ok(picos / 1_000_000)
}

fn time_text(t: &Time) -> Result<String, String> {
    Ok(format!(
        "{:02}:{:02}:{:02}.{:06}",
        t.hour,
        t.minute,
        t.second,
        micros_of(t.picos)?
    ))
}

/// A DuckDB expression for one fixture value of type `ty`, built from the value alone.
pub fn duck_literal(ty: &FixtureType, value: &Value) -> Result<String, String> {
    let t = duck_type(ty)?;
    Ok(match (ty, value) {
        (_, Value::Null) => format!("CAST(NULL AS {t})"),
        (_, Value::Bool(b)) => if *b { "TRUE" } else { "FALSE" }.into(),
        (_, Value::Int(i)) => format!("CAST({i} AS BIGINT)"),
        (_, Value::Double(f)) => format!("CAST('{}' AS DOUBLE)", float_text(*f)),
        (_, Value::Numeric(d)) => {
            if d.scale > 9 {
                return Err("a NUMERIC with more than 9 fraction digits".into());
            }
            format!("CAST('{d}' AS DECIMAL(38,9))")
        }
        (_, Value::String(s)) => text_literal(s),
        (_, Value::Bytes(b)) => format!("from_hex('{}')", hex(b)),
        (_, Value::Date(d)) => format!("DATE '{}'", date_text(d)?),
        (_, Value::Time(tm)) => format!("TIME '{}'", time_text(tm)?),
        (_, Value::Datetime { date, time }) => {
            format!("TIMESTAMP '{} {}'", date_text(date)?, time_text(time)?)
        }
        (_, Value::Timestamp(ts)) => {
            let micros = i128::from(ts.unix_seconds) * 1_000_000 + i128::from(micros_of(ts.picos)?);
            // exact: an instant is the epoch plus a whole number of microseconds
            format!("(TIMESTAMPTZ '1970-01-01 00:00:00+00' + to_microseconds(CAST({micros} AS BIGINT)))")
        }
        (_, Value::Interval(iv)) => {
            if iv.picos % 1_000_000 != 0 {
                return Err("an INTERVAL below microseconds".into());
            }
            format!(
                "(to_months(CAST({} AS INTEGER)) + to_days(CAST({} AS INTEGER)) + to_microseconds(CAST({} AS BIGINT)))",
                iv.months,
                iv.days,
                iv.picos / 1_000_000
            )
        }
        (FixtureType::Array(Some(elem)), Value::Array(array)) => {
            let items: Result<Vec<String>, String> = array
                .elements
                .iter()
                .map(|e| duck_literal(elem, e))
                .collect();
            format!("CAST([{}] AS {t})", items?.join(", "))
        }
        (FixtureType::Struct(fields), Value::Struct(values)) => {
            if fields.len() != values.len() {
                return Err("a STRUCT value with the wrong number of fields".into());
            }
            let mut parts = Vec::new();
            for (field, v) in fields.iter().zip(values) {
                let name = field.name.as_deref().ok_or("an anonymous STRUCT field")?;
                parts.push(format!(
                    "{} := {}",
                    ident(name),
                    duck_literal(&field.ty, v)?
                ));
            }
            format!("CAST(struct_pack({}) AS {t})", parts.join(", "))
        }
        (_, Value::Raw { type_name, .. }) => return Err(format!("a raw {type_name} value")),
        (ty, other) => return Err(format!("a {other:?} value for {ty}")),
    })
}

/// Shortest text that reads back as the same double.
pub fn float_text(f: f64) -> String {
    if f.is_nan() {
        "NaN".into()
    } else if f.is_infinite() {
        if f > 0.0 { "Infinity" } else { "-Infinity" }.into()
    } else {
        format!("{f:?}")
    }
}

/// `CREATE TABLE` and `INSERT` text for one fixture table.
pub fn table_sql(name: &str, rows: &RowSet) -> Result<String, String> {
    if rows.value_table {
        return Err("a value table".into());
    }
    let mut columns = Vec::new();
    for column in &rows.columns {
        let Some(col) = &column.name else {
            return Err("an anonymous column".into());
        };
        columns.push(format!(
            "{} {}",
            ident(col),
            duck_type(&column.resolved_type)?
        ));
    }
    let mut sql = format!("CREATE TABLE {} ({});\n", ident(name), columns.join(", "));
    let mut values = Vec::new();
    for row in &rows.rows {
        let mut cells = Vec::new();
        for (column, value) in rows.columns.iter().zip(row) {
            cells.push(duck_literal(&column.resolved_type, value)?);
        }
        values.push(format!("({})", cells.join(", ")));
    }
    for chunk in values.chunks(500) {
        sql.push_str(&format!(
            "INSERT INTO {} VALUES {};\n",
            ident(name),
            chunk.join(",\n")
        ));
    }
    Ok(sql)
}

/// What a file's database holds.
#[derive(Debug, Default)]
pub struct Loaded {
    /// `None` when the file has no loadable table (the run uses `:memory:`).
    pub database: Option<PathBuf>,
    /// Lower-cased name of each table that could not be loaded, and why.
    pub not_loaded: BTreeMap<String, String>,
    pub loaded: Vec<String>,
}

/// The scripts of a file's tables (in file order; a later table of the same name replaces an
/// earlier one, as later preparation blocks do), and the tables without one.
pub fn file_scripts(file: &FixtureFile) -> (Vec<(String, String)>, BTreeMap<String, String>) {
    let mut scripts: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut not_loaded = BTreeMap::new();
    for table in file.tables() {
        let key = table.name.to_ascii_lowercase();
        scripts.remove(&key);
        not_loaded.remove(&key);
        // Printed rows carry values and types, not column collations: such a table cannot be
        // rebuilt faithfully from them.
        let collated = file
            .prepare
            .iter()
            .find(|p| p.ordinal == table.source)
            .is_some_and(|p| {
                p.sql
                    .to_ascii_uppercase()
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .any(|w| w == "COLLATE")
            });
        if collated {
            not_loaded.insert(key, "a column COLLATE the printed rows do not carry".into());
            continue;
        }
        match table
            .contents
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|rows| table_sql(&table.name, rows))
        {
            Ok(sql) => {
                scripts.insert(key, (table.name.clone(), sql));
            }
            Err(why) => {
                not_loaded.insert(key, why);
            }
        }
    }
    (scripts.into_values().collect(), not_loaded)
}

/// Runs `script` with the DuckDB program in write mode on `database`. Setup only: the scored
/// queries never take this path.
fn run_setup(cli: &Path, database: &Path, script: &str, limit: Duration) -> Result<(), String> {
    let folder = database.parent().expect("a folder");
    let script_path = folder.join("setup.sql");
    std::fs::write(&script_path, script).map_err(|e| e.to_string())?;
    let mut child = Command::new(cli)
        .arg("-bail")
        .arg("-batch")
        .arg("-init")
        .arg(folder.join("empty-init.sql"))
        .arg(database)
        .arg(format!(".read '{}'", script_path.display()))
        .current_dir(folder)
        .env("HOME", folder)
        .env("USERPROFILE", folder)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(status) => {
                let mut err = String::new();
                if let Some(mut e) = child.stderr.take() {
                    use std::io::Read;
                    let _ = e.read_to_string(&mut err);
                }
                let _ = std::fs::remove_file(&script_path);
                return if status.success() {
                    Ok(())
                } else {
                    Err(err.lines().next().unwrap_or("setup failed").to_string())
                };
            }
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("setup did not finish in time".into());
            }
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

/// Builds `folder/<stem>.duckdb` from the file's tables. A table whose script DuckDB rejects is
/// retried alone and, if it still fails, recorded as not loaded.
pub fn build_database(cli: &Path, folder: &Path, file: &FixtureFile, limit: Duration) -> Loaded {
    let (scripts, mut not_loaded) = file_scripts(file);
    let mut loaded = Loaded::default();
    std::fs::write(folder.join("empty-init.sql"), b"").expect("write init");
    if scripts.is_empty() {
        loaded.not_loaded = not_loaded;
        return loaded;
    }
    let database = folder.join(format!("{}.duckdb", file.stem));
    let header = "SET TimeZone='UTC';\nSET autoinstall_known_extensions=false;\nSET autoload_known_extensions=false;\n";
    let all: String = scripts.iter().map(|(_, s)| s.as_str()).collect();
    let ok = run_setup(
        cli,
        &database,
        &format!("{header}BEGIN TRANSACTION;\n{all}COMMIT;\n"),
        limit,
    )
    .is_ok();
    let mut names = Vec::new();
    if ok {
        names = scripts.iter().map(|(n, _)| n.clone()).collect();
    } else {
        let _ = std::fs::remove_file(&database);
        let _ = std::fs::remove_file(database.with_extension("duckdb.wal"));
        for (name, script) in &scripts {
            match run_setup(
                cli,
                &database,
                &format!("{header}BEGIN TRANSACTION;\n{script}COMMIT;\n"),
                limit,
            ) {
                Ok(()) => names.push(name.clone()),
                Err(why) => {
                    not_loaded.insert(name.to_ascii_lowercase(), format!("DuckDB setup: {why}"));
                }
            }
        }
    }
    loaded.database = (!names.is_empty() && database.is_file()).then_some(database);
    loaded.loaded = names;
    loaded.not_loaded = not_loaded;
    loaded
}

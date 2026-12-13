//! Diagnostic re-runs, used only to localise a mismatch, never to score a case.
//!
//! A variant re-runs the translated text the shipped backend ran, with the shipped program
//! arguments (`DuckDb::args`) and the shipped session script (`DuckDb::script`: read-only database,
//! external access off, no extension loading, configuration locked). The only change is one or two
//! settings placed just before `SET lock_configuration=true;`. The result columns are wrapped the
//! way the backend wraps them, or, in the text variant, read as DuckDB's own text so the comparator
//! acts as an independent decoder. A `same` run with no change checks that this reproduction gives
//! exactly the shipped rows before any other variant is believed.

use std::io::Read;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use kumosql_duckdb::{Cell, Column, DuckDb, Kind};
use serde_json::Value as Json;

#[derive(Clone, Copy, Debug)]
pub struct Variant {
    pub label: &'static str,
    pub settings: &'static [&'static str],
    /// Read scalars as DuckDB text instead of the backend's forms.
    pub text: bool,
}

/// The shipped configuration, reproduced.
pub const SAME: Variant = Variant {
    label: "same",
    settings: &[],
    text: false,
};
/// The shipped configuration, every scalar read as DuckDB text.
pub const TEXT: Variant = Variant {
    label: "text_decode",
    settings: &[],
    text: true,
};
/// The compliance driver's default zone instead of BigQuery's UTC.
pub const DRIVER_ZONE: Variant = Variant {
    label: "driver_time_zone",
    settings: &["SET TimeZone='America/Los_Angeles';"],
    // read as text: instants in this session print with a -07/-08 offset
    text: true,
};
/// DuckDB's optimizer off, one thread.
pub const NO_OPTIMIZER: Variant = Variant {
    label: "optimizer_off",
    settings: &["PRAGMA disable_optimizer;", "SET threads=1;"],
    text: false,
};

const LOCK: &str = "SET lock_configuration=true;";
const BEGIN: &str = "kumosql:begin";
const END: &str = "kumosql:end";
const MAX_OUTPUT: u64 = 64 << 20;

/// The backend's select-list entry for a column (`select_expr` in `src/lib.rs`).
fn select_expr(name: &str, kind: Kind, text: bool) -> String {
    let c = format!("\"{name}\"");
    match kind {
        Kind::Nested => format!("CAST(to_json({c}) AS VARCHAR) AS {c}"),
        Kind::Native if !text => c,
        _ if text => format!("CAST({c} AS VARCHAR) AS {c}"),
        Kind::Float => format!(
            "CASE WHEN {c} IS NULL THEN NULL WHEN isnan({c}) THEN 'NaN' WHEN isinf({c}) THEN CASE WHEN {c} > 0 THEN 'Infinity' ELSE '-Infinity' END ELSE CAST(CAST({c} AS DOUBLE) AS VARCHAR) END AS {c}"
        ),
        Kind::Blob => format!("to_base64({c}) AS {c}"),
        _ => format!("CAST({c} AS VARCHAR) AS {c}"),
    }
}

fn cell_from_json(v: &Json) -> Cell {
    match v {
        Json::Null => Cell::Null,
        Json::Bool(b) => Cell::Bool(*b),
        Json::Number(n) => n
            .as_i64()
            .map(Cell::Int)
            .unwrap_or_else(|| Cell::Float(n.as_f64().unwrap_or(f64::NAN))),
        Json::String(s) => Cell::Str(s.clone()),
        Json::Array(items) => Cell::List(items.iter().map(cell_from_json).collect()),
        Json::Object(map) => Cell::Map(
            map.iter()
                .map(|(k, v)| (k.clone(), cell_from_json(v)))
                .collect(),
        ),
    }
}

fn pad_fraction(text: &str) -> String {
    let Some(dot) = text.find('.') else {
        return text.to_string();
    };
    let digits = text[dot + 1..]
        .chars()
        .take_while(char::is_ascii_digit)
        .count();
    if digits == 0 || digits >= 6 {
        return text.to_string();
    }
    let end = dot + 1 + digits;
    format!("{}{}{}", &text[..end], "0".repeat(6 - digits), &text[end..])
}

/// The backend's decoding (`decode` in `src/lib.rs`); in the text variant scalars stay text.
fn decode(kind: Kind, value: &Json, text: bool) -> Cell {
    let Some(s) = value.as_str() else {
        return cell_from_json(value);
    };
    if text && kind != Kind::Nested {
        return Cell::Str(s.to_string());
    }
    match kind {
        Kind::Native | Kind::Text | Kind::Blob => Cell::Str(s.to_string()),
        Kind::Hugeint => s
            .parse::<i64>()
            .map_or_else(|_| Cell::Str(s.to_string()), Cell::Int),
        Kind::Float => match s.parse::<f64>() {
            Ok(f) if f.is_finite() && !s.eq_ignore_ascii_case("nan") => Cell::Float(f),
            _ => Cell::Str(s.to_string()),
        },
        Kind::Time => Cell::Str(pad_fraction(s)),
        Kind::Timestamp => Cell::Str(pad_fraction(&s.replacen(' ', "T", 1))),
        Kind::TimestampTz => {
            let body = ["+00:00", "+00", "Z"]
                .iter()
                .find_map(|x| s.strip_suffix(x))
                .filter(|b| b.contains(':'));
            match body {
                Some(b) => {
                    let b = b.replacen(' ', "T", 1);
                    let b = if b.contains('.') {
                        pad_fraction(&b)
                    } else {
                        format!("{b}.000000")
                    };
                    Cell::Str(format!("{b}Z"))
                }
                None => Cell::Str(s.to_string()),
            }
        }
        Kind::Nested => serde_json::from_str::<Json>(s)
            .map_or_else(|_| Cell::Str(s.to_string()), |v| cell_from_json(&v)),
    }
}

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

/// Runs `translated` under `variant`; the rows (at most `max_rows`) and whether there were more.
pub fn run(
    db: &DuckDb,
    translated: &str,
    columns: &[Column],
    variant: Variant,
    limit: Duration,
    max_rows: usize,
) -> Result<(Vec<Vec<Cell>>, bool), String> {
    let list: Vec<String> = columns
        .iter()
        .enumerate()
        .map(|(i, c)| select_expr(&format!("c{i}"), c.kind, variant.text))
        .collect();
    let names: Vec<String> = (0..columns.len()).map(|i| format!("\"c{i}\"")).collect();
    let statement = format!(
        "SELECT {} FROM ({translated}) AS \"t\"({});",
        list.join(", "),
        names.join(", ")
    );
    let script = db.script(&statement);
    if script.matches(LOCK).count() != 1 {
        return Err("the shipped script changed shape; the variant cannot be placed".into());
    }
    let mut extra = String::new();
    for s in variant.settings {
        extra.push_str(s);
        extra.push('\n');
    }
    let script = script.replace(LOCK, &format!("{extra}{LOCK}"));
    let folder = tempfile::Builder::new()
        .prefix("kumosql-duckdb-diag-")
        .tempdir()
        .map_err(|e| e.to_string())?;
    let mut command = Command::new(db.cli());
    command
        .args(db.args())
        .current_dir(folder.path())
        .env("HOME", folder.path())
        .env("USERPROFILE", folder.path())
        .env("XDG_CONFIG_HOME", folder.path())
        .env("XDG_DATA_HOME", folder.path())
        .env("XDG_CACHE_HOME", folder.path())
        .env_remove("HOMEDRIVE")
        .env_remove("HOMEPATH")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    let mut stdin = child.stdin.take().expect("piped");
    let writer = thread::spawn(move || {
        use std::io::Write;
        let _ = stdin.write_all(script.as_bytes());
    });
    let stdout = child.stdout.take().expect("piped");
    let reader = thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stdout.take(MAX_OUTPUT).read_to_end(&mut out);
        out
    });
    let stderr = child.stderr.take().expect("piped");
    let errors = thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stderr.take(64 << 10).read_to_end(&mut out);
        out
    });
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = writer.join();
                return Err(format!(
                    "{} did not finish within the time limit",
                    variant.label
                ));
            }
            None => thread::sleep(Duration::from_millis(5)),
        }
    };
    let _ = writer.join();
    let out = reader.join().unwrap_or_default();
    let err = String::from_utf8_lossy(&errors.join().unwrap_or_default()).into_owned();
    let text = String::from_utf8(out).map_err(|_| "output is not UTF-8".to_string())?;
    let (mut begun, mut ended) = (false, false);
    let mut rows = Vec::new();
    let mut total = 0usize;
    for line in text.lines() {
        let Some(item) = unframe(line) else { continue };
        let Ok(Json::Object(object)) = serde_json::from_str::<Json>(item) else {
            continue;
        };
        let marker = object.get("marker").and_then(Json::as_str);
        if !begun {
            begun = marker == Some(BEGIN);
            continue;
        }
        if marker == Some(END) {
            ended = true;
            break;
        }
        total += 1;
        if rows.len() < max_rows {
            let mut cells = Vec::new();
            for (i, c) in columns.iter().enumerate() {
                let v = object
                    .get(&format!("c{i}"))
                    .ok_or("a row is missing a column")?;
                cells.push(decode(c.kind, v, variant.text));
            }
            rows.push(cells);
        }
    }
    if !(ended && status.success()) {
        let first = err
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("no end marker");
        return Err(format!(
            "{}: {}",
            variant.label,
            kumosql_duckdb::clip(first, 200)
        ));
    }
    Ok((rows, total > max_rows))
}

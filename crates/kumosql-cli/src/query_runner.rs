//! `q run FILE|-` (also `query run`): run one read-only query and behave the same in PowerShell,
//! cmd and bash. A port of KumoSQL's `query_runner.py` (#935, #964).
//!
//! * The SQL comes from a file or from standard input (`-`), never from an argument, so its lines
//!   arrive whole. A UTF-8 or UTF-16 byte-order mark is removed and Windows line ends become `\n`;
//!   standard input that is not text is refused with the fix for the shell that garbled it, and
//!   signs of garbling in text that decodes (U+FFFD, Windows-1252 mojibake, a `?` next to a letter
//!   piped by Windows PowerShell 5.1) are the summary's first warnings.
//! * Standard output carries exactly one line: a JSON summary in ASCII, fixed in shape, on success
//!   and on failure alike. Standard error is empty on success and one short line on failure.
//! * The full result goes to a JSON or CSV file (`-o`; without it, a new file in the temp folder
//!   named in the summary).
//! * Every kind of failure has its own exit code ([`EXIT_CODES`]).
//!
//! Before any job: the local read-only check (one `SELECT`), the BigQuery static checks
//! ([`kumosql_types::run_static_checks`]), unknown columns with `--schema-snapshot`, then the free
//! dry run (statement type, estimate and how exact it is) and the byte cap; the run itself carries
//! `maximumBytesBilled`. `--file NAME=FILE` runs the same path offline on local CSV/TSV/JSON
//! tables with the pure-Rust evaluator instead, and `--duckdb PATH` on a local DuckDB database
//! file (opened read-only) through the opt-in `duckdb` command-line program, with the BigQuery SQL
//! translated for it: see [`duckdb`], which other commands can use to run their own read-only
//! queries the same way.

pub(crate) mod duckdb;

use std::collections::HashMap;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use clap::{Args, Subcommand};
use regex::Regex;
use serde_json::Value;

use crate::common::pairs;

pub const EXIT_OK: u8 = 0;
pub const EXIT_OTHER: u8 = 1;
pub const EXIT_SQL: u8 = 2;
pub const EXIT_AUTH: u8 = 3;
pub const EXIT_NETWORK: u8 = 4;
pub const EXIT_BYTE_CAP: u8 = 5;
pub const EXIT_USAGE: u8 = 64;

/// The exit codes, as `--help` prints them.
pub const EXIT_CODES: &str = "\
Exit codes (q run):
  0   success (a --dry-run that planned is a success too)
  1   other: the results file could not be written, or an unexpected error
  2   SQL error: it does not parse, is not one read-only SELECT, a pre-flight check found an
      error, it uses something --duckdb cannot translate, or BigQuery (or the local evaluator
      or DuckDB) rejected it
  3   auth: no credentials, credentials refused, or access denied
  4   network: BigQuery could not be reached, timed out, or is busy (HTTP 5xx, rate or quota
      limits); the same query may work later
  5   byte cap: the dry-run estimate is over --max-bytes, or BigQuery refused the run under
      maximumBytesBilled
  64  usage: a bad option, a missing or unreadable SQL file, or no billing project (with
      --duckdb: no DuckDB command-line program, or a database file it cannot open)

stdout is exactly one line of ASCII JSON (the summary) on success and on failure; stderr is
empty on success and one line on failure. READ-ONLY: anything but one SELECT is refused.

Examples:
  kumosql q run query.sql -o result.json --project my-billing-project
  kumosql q run - --dry-run < query.sql
  kumosql q run query.sql --summarize --file orders=orders.csv
  kumosql q run query.sql --summarize --duckdb local.duckdb";

/// BigQuery accepts GoogleSQL query text up to 1,024 KB.
pub const MAX_SQL_CHARS: usize = 1_000_000;
pub const DEFAULT_MAX_ROWS: u64 = 100_000;
pub const MAX_ROWS_LIMIT: u64 = 1_000_000;
pub const DEFAULT_HEAD: u64 = 5;
pub const MAX_HEAD: u64 = 50;
pub const DEFAULT_SUMMARY_BYTES: u64 = 4_000;
pub const MIN_SUMMARY_BYTES: u64 = 1_000;
pub const MAX_SUMMARY_BYTES: u64 = 20_000;
pub const DEFAULT_TIMEOUT: f64 = 600.0;
const PAGE_ROWS: usize = 10_000;
const CELL_CHARS: usize = 80;
const MESSAGE_CHARS: usize = 300;
const LIST_ITEMS: usize = 5;

/// Static rules whose findings BigQuery rejects: they stop the run; the others are warnings.
const BLOCKING_STATIC: [&str; 2] = ["reserved_alias", "subquery"];
/// Type-checker findings that certainly fail in BigQuery: they stop the run.
const BLOCKING_TYPES: [&str; 5] = [
    "unknown_column",
    "ambiguous_column",
    "invalid_field_access",
    "star_except_missing",
    "set_operation_width",
];
/// BigQuery pseudo-columns: never listed in INFORMATION_SCHEMA.COLUMNS.
const PSEUDO_COLUMNS: [&str; 7] = [
    "_PARTITIONTIME",
    "_PARTITIONDATE",
    "_TABLE_SUFFIX",
    "_FILE_NAME",
    "_CHANGE_TYPE",
    "_CHANGE_TIMESTAMP",
    "_CHANGE_SEQUENCE_NUMBER",
];

const AUTH_REASONS: [&str; 11] = [
    "autherror",
    "unauthenticated",
    "unauthorized",
    "accessdenied",
    "billingnotenabled",
    "invaliduser",
    "termsofservicenotaccepted",
    "forbidden",
    "permission_denied",
    "blocked",
    "policyviolation",
];
const NETWORK_REASONS: [&str; 13] = [
    "backenderror",
    "internalerror",
    "ratelimitexceeded",
    "quotaexceeded",
    "jobratelimitexceeded",
    "apilimitexceeded",
    "jobbackenderror",
    "jobinternalerror",
    "tableunavailable",
    "unavailable",
    "internal",
    "resource_exhausted",
    "deadline_exceeded",
];
const CAP_REASONS: [&str; 1] = ["bytesbilledlimitexceeded"];

/// Only for tests: a loopback BigQuery API to send the dry run and the query to instead of
/// Google's. Any other value is ignored, so a token never leaves the machine through it.
const API_OVERRIDE_ENV: &str = "KUMOSQL_BIGQUERY_API";

/// What to run in Windows PowerShell 5.1 before piping non-ASCII SQL.
const PS_UTF8: &str = "$OutputEncoding = [System.Text.UTF8Encoding]::new($false)";

// ---------------------------------------------------------------------------------- arguments

#[derive(Args, Debug)]
#[command(after_help = EXIT_CODES)]
pub struct QArgs {
    #[command(subcommand)]
    pub command: QCommand,
}

#[derive(Subcommand, Debug)]
pub enum QCommand {
    /// Run one read-only SELECT from FILE, or from standard input with -: one ASCII JSON summary line on stdout, the full result in a file.
    #[command(after_help = EXIT_CODES)]
    Run(RunArgs),
}

#[derive(Args, Debug, Clone)]
pub struct RunArgs {
    /// The SQL file, or - to read the SQL from standard input.
    #[arg(value_name = "FILE|-")]
    pub source: String,
    /// Write the full result here (default: a new file in the temp folder; the summary names it).
    #[arg(short, long, value_name = "FILE")]
    pub output: Option<PathBuf>,
    /// Results file format (default: csv for an -o ending in .csv, else json).
    #[arg(long, value_parser = ["json", "csv"])]
    pub format: Option<String>,
    /// Plan only: report the bytes BigQuery estimates and whether the figure is exact or a bound; nothing runs and no file is written.
    #[arg(long)]
    pub dry_run: bool,
    /// BigQuery billing project the job runs in (default: the one chosen in Settings).
    #[arg(long)]
    pub project: Option<String>,
    /// BigQuery location such as US or EU (default: the one in Settings, else BigQuery's).
    #[arg(long)]
    pub location: Option<String>,
    /// Byte cap: refuse a query whose dry-run estimate is larger, and pass it as maximumBytesBilled (default: Settings; 1 GiB). Accepts 10GB, 1TiB.
    #[arg(long, value_name = "BYTES", value_parser = parse_bytes)]
    pub max_bytes: Option<u64>,
    /// Rows written to the results file; more are counted, not fetched (default 100,000, at most 1,000,000).
    #[arg(long, default_value_t = DEFAULT_MAX_ROWS, value_parser = clap::value_parser!(u64).range(1..=MAX_ROWS_LIMIT))]
    pub max_rows: u64,
    /// Seconds to wait for the job (default 600, at most 21600).
    #[arg(long, default_value_t = DEFAULT_TIMEOUT, value_parser = parse_seconds, value_name = "SECONDS")]
    pub timeout: f64,
    /// Run offline on local files instead of BigQuery: NAME=FILE (.csv, .tsv, .json, .jsonl) makes table NAME; repeatable. The pure-Rust evaluator runs the query.
    #[arg(long = "file", value_name = "NAME=FILE")]
    pub files: Vec<String>,
    /// Run on a local DuckDB database file instead of BigQuery (opened read-only; :memory: for none). Needs the DuckDB command-line program, 1.0 or newer (--duckdb-cli, KUMOSQL_DUCKDB_CLI, or duckdb on PATH). The BigQuery SQL is translated; a query with no sound translation is refused.
    #[arg(long, value_name = "PATH", conflicts_with = "files")]
    pub duckdb: Option<String>,
    /// The DuckDB command-line program for --duckdb (default: KUMOSQL_DUCKDB_CLI, else duckdb on PATH).
    #[arg(long, value_name = "PATH", requires = "duckdb")]
    pub duckdb_cli: Option<PathBuf>,
    /// Column list in INFORMATION_SCHEMA.COLUMNS shape (CSV or JSON lines): unknown and ambiguous columns are caught before any request.
    #[arg(long, value_name = "FILE")]
    pub schema_snapshot: Option<PathBuf>,
    /// Skip the static checks (the read-only check always runs).
    #[arg(long)]
    pub no_preflight: bool,
    /// Add column statistics and the first rows to the summary, within --summary-bytes.
    #[arg(long)]
    pub summarize: bool,
    /// Rows shown with --summarize (default 5, at most 50).
    #[arg(long, default_value_t = DEFAULT_HEAD, value_parser = clap::value_parser!(u64).range(0..=MAX_HEAD))]
    pub head: u64,
    /// Hard cap on the stdout summary in bytes (default 4,000; from 1,000 to 20,000).
    #[arg(long, default_value_t = DEFAULT_SUMMARY_BYTES, value_parser = clap::value_parser!(u64).range(MIN_SUMMARY_BYTES..=MAX_SUMMARY_BYTES))]
    pub summary_bytes: u64,
}

/// `1000000000`, `10GB`, `1TiB`, ... as bytes.
fn parse_bytes(text: &str) -> Result<u64, String> {
    static SIZE: OnceLock<Regex> = OnceLock::new();
    let size = SIZE.get_or_init(|| {
        Regex::new(r"(?i)^\s*(\d+(?:\.\d+)?)\s*([KMGT]i?B|B)?\s*$").expect("valid pattern")
    });
    let bad = || format!("not a byte count: {text:?} (examples: 1000000000, 10GB, 1TiB)");
    let found = size.captures(text).ok_or_else(bad)?;
    let number: f64 = found[1].parse().map_err(|_| bad())?;
    let unit = found
        .get(2)
        .map_or("B".to_string(), |m| m.as_str().to_ascii_uppercase());
    let scale: f64 = match unit.as_str() {
        "B" => 1.0,
        "KB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        "KIB" => 1024.0,
        "MIB" => 1024f64.powi(2),
        "GIB" => 1024f64.powi(3),
        "TIB" => 1024f64.powi(4),
        _ => return Err(bad()),
    };
    Ok((number * scale) as u64)
}

fn parse_seconds(text: &str) -> Result<f64, String> {
    let value: f64 = text
        .trim()
        .parse()
        .map_err(|_| "--timeout must be a number of seconds".to_string())?;
    if !(value > 0.0 && value <= 6.0 * 3600.0) {
        return Err(
            "--timeout must be above 0 and at most 21600 seconds (BigQuery's 6-hour limit)".into(),
        );
    }
    Ok(value)
}

// ---------------------------------------------------------------------------------- ordered JSON

/// A JSON value whose objects keep insertion order, written as Python's `json.dumps` writes it
/// (`", "` and `": "` separators), so the summary has one fixed shape.
#[derive(Debug, Clone, PartialEq)]
pub enum Q {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    List(Vec<Q>),
    Map(Vec<(String, Q)>),
}

impl Q {
    fn map() -> Q {
        Q::Map(Vec::new())
    }

    /// Set `key` (in place when present, else at the end).
    fn set(&mut self, key: &str, value: impl Into<Q>) {
        if let Q::Map(items) = self {
            let value = value.into();
            match items.iter_mut().find(|(k, _)| k == key) {
                Some(slot) => slot.1 = value,
                None => items.push((key.to_string(), value)),
            }
        }
    }

    fn with(mut self, key: &str, value: impl Into<Q>) -> Q {
        self.set(key, value);
        self
    }

    fn get(&self, key: &str) -> Option<&Q> {
        match self {
            Q::Map(items) => items.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn get_mut(&mut self, key: &str) -> Option<&mut Q> {
        match self {
            Q::Map(items) => items.iter_mut().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn remove(&mut self, key: &str) {
        if let Q::Map(items) = self {
            items.retain(|(k, _)| k != key);
        }
    }

    fn is_null(&self) -> bool {
        matches!(self, Q::Null)
    }

    fn as_list_mut(&mut self) -> Option<&mut Vec<Q>> {
        match self {
            Q::List(items) => Some(items),
            _ => None,
        }
    }

    fn list_len(&self) -> usize {
        match self {
            Q::List(items) => items.len(),
            _ => 0,
        }
    }

    /// JSON text; `ascii` escapes every character above U+007F (Python's `ensure_ascii`).
    pub fn dump(&self, ascii: bool) -> String {
        let mut out = String::new();
        self.write(&mut out, ascii, ", ", ": ");
        out
    }

    /// Compact JSON (`","` and `":"`), as a CSV cell or a clipped summary cell shows nested values.
    fn compact(&self) -> String {
        let mut out = String::new();
        self.write(&mut out, false, ",", ":");
        out
    }

    fn write(&self, out: &mut String, ascii: bool, item: &str, key: &str) {
        match self {
            Q::Null => out.push_str("null"),
            Q::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Q::Int(i) => out.push_str(&i.to_string()),
            Q::Float(f) if f.is_finite() => {
                out.push_str(&serde_json::to_string(f).unwrap_or_else(|_| "null".into()))
            }
            Q::Float(_) => out.push_str("null"),
            Q::Str(s) => write_string(out, s, ascii),
            Q::List(items) => {
                out.push('[');
                for (i, v) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(item);
                    }
                    v.write(out, ascii, item, key);
                }
                out.push(']');
            }
            Q::Map(items) => {
                out.push('{');
                for (i, (k, v)) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(item);
                    }
                    write_string(out, k, ascii);
                    out.push_str(key);
                    v.write(out, ascii, item, key);
                }
                out.push('}');
            }
        }
    }
}

fn write_string(out: &mut String, text: &str, ascii: bool) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c if ascii && (c as u32) > 0x7e => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

impl From<bool> for Q {
    fn from(v: bool) -> Q {
        Q::Bool(v)
    }
}
impl From<i64> for Q {
    fn from(v: i64) -> Q {
        Q::Int(v)
    }
}
impl From<u64> for Q {
    fn from(v: u64) -> Q {
        i64::try_from(v).map_or(Q::Float(v as f64), Q::Int)
    }
}
impl From<usize> for Q {
    fn from(v: usize) -> Q {
        Q::from(v as u64)
    }
}
impl From<u8> for Q {
    fn from(v: u8) -> Q {
        Q::Int(i64::from(v))
    }
}
impl From<f64> for Q {
    fn from(v: f64) -> Q {
        Q::Float(v)
    }
}
impl From<&str> for Q {
    fn from(v: &str) -> Q {
        Q::Str(v.to_string())
    }
}
impl From<String> for Q {
    fn from(v: String) -> Q {
        Q::Str(v)
    }
}
impl<T: Into<Q>> From<Option<T>> for Q {
    fn from(v: Option<T>) -> Q {
        v.map_or(Q::Null, Into::into)
    }
}
impl From<Vec<String>> for Q {
    fn from(v: Vec<String>) -> Q {
        Q::List(v.into_iter().map(Q::Str).collect())
    }
}
impl From<&Value> for Q {
    fn from(v: &Value) -> Q {
        match v {
            Value::Null => Q::Null,
            Value::Bool(b) => Q::Bool(*b),
            Value::Number(n) => n
                .as_i64()
                .map(Q::Int)
                .unwrap_or_else(|| Q::Float(n.as_f64().unwrap_or(f64::NAN))),
            Value::String(s) => Q::Str(s.clone()),
            Value::Array(items) => Q::List(items.iter().map(Q::from).collect()),
            Value::Object(map) => {
                Q::Map(map.iter().map(|(k, v)| (k.clone(), Q::from(v))).collect())
            }
        }
    }
}

// ---------------------------------------------------------------------------------- failures

/// A run that cannot go on: its kind, exit code and one-line message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QError {
    pub kind: &'static str,
    pub code: u8,
    pub message: String,
}

fn q_error(kind: &'static str, code: u8, message: impl AsRef<str>) -> QError {
    let one_line = message
        .as_ref()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    QError {
        kind,
        code,
        message: clip(&one_line, MESSAGE_CHARS),
    }
}

fn sql_error(message: impl AsRef<str>) -> QError {
    q_error("sql", EXIT_SQL, message)
}
fn auth_error(message: impl AsRef<str>) -> QError {
    q_error("auth", EXIT_AUTH, message)
}
fn network_error(message: impl AsRef<str>) -> QError {
    q_error("network", EXIT_NETWORK, message)
}
fn cap_error(message: impl AsRef<str>) -> QError {
    q_error("byte_cap", EXIT_BYTE_CAP, message)
}
fn usage_error(message: impl AsRef<str>) -> QError {
    q_error("usage", EXIT_USAGE, message)
}
fn output_error(message: impl AsRef<str>) -> QError {
    q_error("output", EXIT_OTHER, message)
}

fn clip(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.to_string()
    } else {
        let cut: String = text.chars().take(limit.saturating_sub(3)).collect();
        format!("{cut}...")
    }
}

/// The class of a BigQuery API refusal, from its HTTP status and error reason.
pub fn classify_api_error(
    status: Option<u16>,
    reason: Option<&str>,
    message: Option<&str>,
) -> QError {
    let folded = reason.unwrap_or("").to_lowercase();
    let text = match (message.filter(|m| !m.is_empty()), status) {
        (Some(m), _) => m.to_string(),
        (None, Some(s)) => format!("BigQuery returned HTTP {s}"),
        (None, None) => "BigQuery refused the request".to_string(),
    };
    if CAP_REASONS.contains(&folded.as_str()) {
        return cap_error(format!(
            "BigQuery refused to run it under the byte cap: {text}"
        ));
    }
    if status == Some(401) || AUTH_REASONS.contains(&folded.as_str()) {
        return auth_error(text);
    }
    if NETWORK_REASONS.contains(&folded.as_str())
        || status.is_some_and(|s| s >= 500 || s == 408 || s == 429)
    {
        return network_error(text);
    }
    if status == Some(403) && folded != "responsetoolarge" {
        return auth_error(text);
    }
    sql_error(text)
}

fn api_failure(status: u16, payload: &Value) -> QError {
    let error = match payload.get("error") {
        Some(Value::Object(map)) => Value::Object(map.clone()),
        Some(other) if !other.is_null() => serde_json::json!({"message": other.to_string()}),
        _ => serde_json::json!({}),
    };
    let first = error
        .get("errors")
        .and_then(Value::as_array)
        .and_then(|e| e.first())
        .cloned()
        .unwrap_or(Value::Null);
    let text = |v: &Value, key: &str| {
        v.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let reason = text(&first, "reason").or_else(|| text(&error, "status"));
    let message = text(&error, "message").or_else(|| text(&first, "message"));
    classify_api_error(Some(status), reason.as_deref(), message.as_deref())
}

// ---------------------------------------------------------------------------------- the SQL

/// The SQL text of a file or of standard input: a UTF-8 or UTF-16 byte-order mark removed,
/// `\r\n` and `\r` read as `\n`, trimmed. `None` for bytes that are not UTF-8 or UTF-16 text.
pub fn decode_sql(data: &[u8]) -> Option<String> {
    let text = if let Some(rest) = data.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        String::from_utf8(rest.to_vec()).ok()?
    } else if data.starts_with(&[0xFF, 0xFE]) || data.starts_with(&[0xFE, 0xFF]) {
        // what Windows PowerShell 5.1 writes by default
        let little = data[0] == 0xFF;
        let (pairs, remainder) = data[2..].as_chunks::<2>();
        if !remainder.is_empty() {
            return None;
        }
        let units: Vec<u16> = pairs
            .iter()
            .map(|&pair| {
                if little {
                    u16::from_le_bytes(pair)
                } else {
                    u16::from_be_bytes(pair)
                }
            })
            .collect();
        String::from_utf16(&units).ok()?
    } else {
        String::from_utf8(data.to_vec()).ok()?
    };
    let text = text
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    Some(text.trim().to_string())
}

/// Runs of the characters Windows-1252 has above ASCII: UTF-8 read as Windows-1252 turns `é` into
/// such a run (`Ã©`).
fn cp1252_run() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            "[\u{0080}-\u{00ff}\u{0152}\u{0153}\u{0160}\u{0161}\u{0178}\u{017d}\u{017e}\u{0192}\u{02c6}\u{02dc}\u{2013}\u{2014}\u{2018}-\u{201a}\u{201c}-\u{201e}\u{2020}-\u{2022}\u{2026}\u{2030}\u{2039}\u{203a}\u{20ac}\u{2122}]{2,}",
        )
        .expect("valid pattern")
    })
}

/// Quoted text and comments, where a `?` is part of the text (outside them it is a parameter).
fn quoted() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?s)'''.*?'''|""".*?"""|'(?:[^'\\\n]|\\.)*'|"(?:[^"\\\n]|\\.)*"|`[^`]*`|--[^\n]*|#[^\n]*|/\*.*?\*/"#,
        )
        .expect("valid pattern")
    })
}

/// A `?` that touches a letter: where Windows PowerShell 5.1 left a character it could not encode.
fn letter_mark() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\w?]*(?:[^\W\d_]\?|\?[^\W\d_])[\w?]*").expect("valid pattern"))
}

/// The bytes of `text` in Windows-1252 (its five undefined bytes read as the C1 controls Windows
/// gives them), or `None` when a character has no byte there.
fn cp1252_bytes(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for c in text.chars() {
        if matches!(c as u32, 0x81 | 0x8d | 0x8f | 0x90 | 0x9d) {
            out.push(c as u32 as u8);
            continue;
        }
        let mut buf = [0u8; 4];
        let (bytes, _, unmappable) = encoding_rs::WINDOWS_1252.encode(c.encode_utf8(&mut buf));
        if unmappable {
            return None;
        }
        out.extend_from_slice(&bytes);
    }
    Some(out)
}

/// The shells that are Windows PowerShell 5.1, whose default `$OutputEncoding` is ASCII.
const WINDOWS_POWERSHELL: [&str; 2] = ["powershell.exe", "powershell_ise.exe"];

/// Signs that the shell garbled the SQL on its way to standard input, as warnings (the query still
/// runs). `shell` is the program that piped it (lower case), when known.
pub fn stdin_warnings(text: &str, shell: &dyn Fn() -> Option<String>) -> Vec<String> {
    let mut found = Vec::new();
    if text.contains('\u{fffd}') {
        found.push("stdin: the SQL holds U+FFFD replacement characters, so a program before this one could not decode some of it and a string or name may differ from what was written; pass the SQL in a UTF-8 file".to_string());
    }
    for run in cp1252_run().find_iter(text) {
        let run = run.as_str();
        let Some(bytes) = cp1252_bytes(run) else {
            continue;
        };
        let Ok(fixed) = String::from_utf8(bytes) else {
            continue;
        };
        if fixed != run {
            found.push(format!(
                "stdin: {} looks like the UTF-8 text {} read as Windows-1252 (Get-Content in Windows PowerShell 5.1 reads a file without a byte-order mark that way); pass the file itself, or read it with Get-Content -Encoding UTF8",
                py_repr(&clip(run, 30)),
                py_repr(&clip(&fixed, 30))
            ));
            break;
        }
    }
    if text.is_ascii() {
        let marks: Vec<String> = quoted()
            .find_iter(text)
            .flat_map(|q| {
                letter_mark()
                    .find_iter(q.as_str())
                    .map(|m| m.as_str().to_string())
                    .collect::<Vec<_>>()
            })
            .collect();
        if let Some(first) = marks.first() {
            // the process table only when needed
            if shell().is_some_and(|s| WINDOWS_POWERSHELL.contains(&s.as_str())) {
                found.push(format!(
                    "stdin: {} has a ? next to a letter, as Windows PowerShell 5.1 leaves a non-ASCII character it pipes ('cafe' with an accent arrives as 'caf?'). If the ? is meant, ignore this; otherwise pass the SQL in a file, or run {PS_UTF8} first",
                    py_repr(&clip(first, 30))
                ));
            }
        }
    }
    found
}

/// Python's `repr` of a string: single quotes unless it holds one and no double quote.
fn py_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// The program that started this one, lower case (`powershell.exe`, `cmd.exe`, `bash.exe`), on
/// Windows only. `None` elsewhere, or when the process table cannot be read.
pub fn piping_shell() -> Option<String> {
    #[cfg(windows)]
    {
        windows_parent::shell()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

#[cfg(windows)]
mod windows_parent {
    //! The parent process's executable name, from the Toolhelp snapshot of kernel32 (which every
    //! Windows program links already; no C code is built).

    use std::collections::HashMap;

    #[repr(C)]
    struct ProcessEntry {
        size: u32,
        usage: u32,
        process_id: u32,
        default_heap_id: usize,
        module_id: u32,
        threads: u32,
        parent_process_id: u32,
        priority: i32,
        flags: u32,
        exe_file: [u16; 260],
    }

    type Handle = *mut core::ffi::c_void;
    const SNAPSHOT_PROCESS: u32 = 0x2;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> Handle;
        fn Process32FirstW(snapshot: Handle, entry: *mut ProcessEntry) -> i32;
        fn Process32NextW(snapshot: Handle, entry: *mut ProcessEntry) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    fn table() -> Option<HashMap<u32, (u32, String)>> {
        let mut out = HashMap::new();
        // SAFETY: the snapshot handle is checked before use and closed once; each entry is a
        // zeroed repr(C) PROCESSENTRY32W whose dwSize is set as the API requires.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(SNAPSHOT_PROCESS, 0);
            if snapshot.is_null() || snapshot as isize == -1 {
                return None;
            }
            let mut entry: ProcessEntry = std::mem::zeroed();
            entry.size = std::mem::size_of::<ProcessEntry>() as u32;
            let mut more = Process32FirstW(snapshot, &mut entry);
            while more != 0 {
                let len = entry.exe_file.iter().position(|c| *c == 0).unwrap_or(260);
                let name = String::from_utf16_lossy(&entry.exe_file[..len]).to_lowercase();
                out.insert(entry.process_id, (entry.parent_process_id, name));
                more = Process32NextW(snapshot, &mut entry);
            }
            CloseHandle(snapshot);
        }
        Some(out)
    }

    /// The first ancestor that is not this program itself (a launcher in between is skipped).
    pub fn shell() -> Option<String> {
        let table = table()?;
        let mut pid = std::process::id();
        for _ in 0..8 {
            let parent = table.get(&pid)?.0;
            let name = &table.get(&parent)?.1;
            if !(name.starts_with("kumosql") || name == "cargo.exe") {
                return Some(name.clone());
            }
            pid = parent;
        }
        None
    }
}

fn read_sql(source: &str) -> Result<String, QError> {
    let data = if source == "-" {
        let stdin = std::io::stdin();
        if stdin.is_terminal() {
            return Err(usage_error(
                "- reads the SQL from stdin, but nothing was piped in; pipe the SQL or give a file",
            ));
        }
        let mut data = Vec::new();
        stdin
            .lock()
            .read_to_end(&mut data)
            .map_err(|e| usage_error(format!("could not read the SQL from stdin: {e}")))?;
        let text = decode_sql(&data).ok_or_else(|| {
            usage_error(format!("the SQL piped to stdin is not valid UTF-8 or UTF-16 text: the shell encoded it in another code page. In Windows PowerShell 5.1 run {PS_UTF8} first, or pass the SQL in a UTF-8 file"))
        })?;
        return checked(text);
    } else {
        let path = Path::new(source);
        if !path.is_file() {
            let hint = if source.contains(char::is_whitespace) {
                " (the SQL goes in a file or on stdin, not in an argument)"
            } else {
                ""
            };
            return Err(usage_error(format!(
                "no SQL file {}{hint}",
                py_repr(source)
            )));
        }
        std::fs::read(path).map_err(|e| usage_error(format!("could not read the SQL file: {e}")))?
    };
    let text = decode_sql(&data).ok_or_else(|| {
        usage_error("the SQL is not valid UTF-8 or UTF-16 text; save the file as UTF-8")
    })?;
    checked(text)
}

fn checked(text: String) -> Result<String, QError> {
    if text.is_empty() {
        return Err(usage_error("the SQL is empty"));
    }
    if text.chars().count() > MAX_SQL_CHARS {
        return Err(sql_error(
            "the query is longer than 1,000,000 characters, the BigQuery limit",
        ));
    }
    Ok(text)
}

// ---------------------------------------------------------------------------------- pre-flight

#[derive(Debug, Default)]
struct Checks {
    checked: Vec<String>,
    not_checked: Vec<String>,
    warnings: Vec<String>,
}

/// The tables a statement reads (not its CTEs), lower case, as spelled.
fn tables_of(statement: &kumosql_sql::ast::Statement) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for t in statement.referenced_tables() {
        let spelled = [
            t.project.as_deref(),
            t.dataset.as_deref(),
            Some(t.name.as_str()),
        ]
        .into_iter()
        .flatten()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(".")
        .to_lowercase();
        if !spelled.is_empty() && !names.contains(&spelled) {
            names.push(spelled);
        }
    }
    names
}

/// `INSERT`, `CREATE TABLE`, ... for a statement.
fn statement_kind(statement: &kumosql_sql::ast::Statement) -> String {
    let debug = format!("{statement:?}");
    let name: String = debug
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect();
    let mut out = String::new();
    for (i, c) in name.chars().enumerate() {
        if i > 0 && c.is_ascii_uppercase() {
            out.push(' ');
        }
        out.push(c.to_ascii_uppercase());
    }
    if out.is_empty() {
        "STATEMENT".into()
    } else {
        out
    }
}

/// Local checks before anything reaches the warehouse. A query that cannot run is an `Err`; the
/// checks that passed until then are in `checks`. `need_tree`: the query must parse (the local
/// evaluator runs the parsed query; on BigQuery the dry run decides instead).
fn preflight(
    sql: &str,
    static_checks: bool,
    snapshot: Option<&Path>,
    need_tree: bool,
    checks: &mut Checks,
) -> Result<Option<kumosql_sql::ast::Statement>, QError> {
    let statements = match kumosql_sql::parse_statements(sql) {
        Ok(statements) => statements,
        Err(e) => {
            if static_checks {
                // a reserved word used as an alias breaks the parse; the static checks find it
                // (and say how to fix it) by quoting it and parsing again
                let found = kumosql_types::run_static_checks(
                    sql,
                    &kumosql_types::StaticCheckContext::new(),
                );
                if let Some(item) = found
                    .findings
                    .iter()
                    .find(|f| BLOCKING_STATIC.contains(&f.check.as_str()))
                {
                    return Err(sql_error(format!("{}. Fix: {}", item.what, item.fix)));
                }
            }
            let message = clip(e.message().lines().next().unwrap_or("a parse error"), 160);
            if need_tree {
                return Err(sql_error(format!("the SQL does not parse: {message}")));
            }
            checks.not_checked.push(format!("local checks: the parser could not read the SQL ({message}); BigQuery's dry run decides whether it is one read-only SELECT"));
            return Ok(None);
        }
    };
    if statements.len() != 1 {
        return Err(sql_error(format!(
            "the SQL holds {} statements; q run runs exactly one read-only SELECT",
            statements.len()
        )));
    }
    let statement = statements.into_iter().next().expect("one statement");
    if kumosql_sql::validation::validate_readonly_query_with_max(sql, MAX_SQL_CHARS).is_err() {
        return Err(sql_error(format!(
            "refused: KumoSQL only reads, and this is not one read-only SELECT ({}); writes, DDL and scripts are out of scope",
            statement_kind(&statement)
        )));
    }
    checks.checked.push("read_only".into());
    let tables = tables_of(&statement);
    if static_checks {
        let mut context = kumosql_types::StaticCheckContext::new();
        for name in &tables {
            context.tables.insert(name.clone(), Vec::new());
        }
        let found = kumosql_types::run_static_checks(sql, &context);
        for item in &found.findings {
            if BLOCKING_STATIC.contains(&item.check.as_str()) {
                return Err(sql_error(format!("{}. Fix: {}", item.what, item.fix)));
            }
            checks
                .warnings
                .push(clip(&format!("{}: {}", item.check, item.what), 200));
        }
        for (what, why) in &found.gaps {
            checks
                .not_checked
                .push(clip(&format!("{what}: {why}"), 200));
        }
        checks.checked.push("static".into());
    } else {
        checks
            .not_checked
            .push("static checks: skipped (--no-preflight)".into());
    }
    if let Some(path) = snapshot {
        snapshot_check(&statement, &tables, path, checks)?;
    }
    Ok(Some(statement))
}

fn snapshot_check(
    statement: &kumosql_sql::ast::Statement,
    tables: &[String],
    path: &Path,
    checks: &mut Checks,
) -> Result<(), QError> {
    let wanted: Vec<String> = tables
        .iter()
        .map(|t| t.rsplit('.').next().unwrap_or(t).to_lowercase())
        .collect();
    let keep = |_catalog: &str, _schema: &str, table: &str| wanted.contains(&table.to_lowercase());
    let snapshot = kumosql_types::load_schema_snapshot(path, Some(&keep))
        .map_err(|e| usage_error(format!("--schema-snapshot: {e}")))?;
    let catalog = snapshot.to_type_catalog();
    let missing: Vec<&String> = tables
        .iter()
        .filter(|t| snapshot.columns_of(t).is_none())
        .collect();
    let typed = kumosql_types::infer_statement(statement, &catalog);
    for finding in &typed.findings {
        let code = finding.code.as_str();
        let name = finding
            .message
            .split_whitespace()
            .last()
            .unwrap_or("")
            .trim_matches(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .to_string();
        if code == "unknown_column" && PSEUDO_COLUMNS.contains(&name.to_uppercase().as_str()) {
            checks.not_checked.push(format!(
                "pseudo-column {name}: a schema snapshot never lists it"
            ));
        } else if BLOCKING_TYPES.contains(&code) {
            return Err(sql_error(format!("{} (schema snapshot)", finding.message)));
        } else {
            checks
                .warnings
                .push(clip(&format!("types: {}", finding.message), 200));
        }
    }
    if let Some(error) = &typed.error {
        checks.not_checked.push(clip(
            &format!("column names: the type checker could not read the query ({error})"),
            200,
        ));
    }
    if !missing.is_empty() {
        let shown: Vec<&str> = missing.iter().take(3).map(|s| s.as_str()).collect();
        let more = if missing.len() > 3 { ", ..." } else { "" };
        checks.not_checked.push(clip(
            &format!(
                "columns of {} table(s) not in the schema snapshot: {}{more}",
                missing.len(),
                shown.join(", ")
            ),
            200,
        ));
    }
    checks.checked.push("schema_snapshot".into());
    Ok(())
}

// ---------------------------------------------------------------------------------- results

/// What planning learned. `bytes_accuracy` is `exact`, `upper_bound`, `lower_bound` or `unknown`,
/// or `None` without an estimate.
pub(crate) struct Plan {
    pub(crate) columns: Vec<(String, String)>,
    pub(crate) estimated_bytes: Option<u64>,
    pub(crate) bytes_accuracy: Option<String>,
    pub(crate) statement_type: Option<String>,
    pub(crate) check: &'static str,
}

/// A result: columns as `(name, type)`, the rows kept, and how many there were in all.
pub(crate) struct QResult {
    pub(crate) columns: Vec<(String, String)>,
    pub(crate) rows: Vec<Vec<Q>>,
    pub(crate) total_rows: Option<u64>,
    pub(crate) truncated: bool,
    pub(crate) bytes_processed: Option<u64>,
    pub(crate) bytes_billed: Option<u64>,
    pub(crate) job_id: Option<String>,
    pub(crate) cache_hit: Option<bool>,
}

enum Runner {
    BigQuery(BigQueryRunner),
    Local(LocalRunner),
    DuckDb(duckdb::DuckDbRunner),
}

impl Runner {
    fn backend(&self) -> &'static str {
        match self {
            Runner::BigQuery(_) => "bigquery",
            Runner::Local(_) => "local",
            Runner::DuckDb(_) => "duckdb",
        }
    }

    fn max_bytes(&self) -> Option<u64> {
        match self {
            Runner::BigQuery(r) => Some(r.max_bytes),
            Runner::Local(_) | Runner::DuckDb(_) => None,
        }
    }

    fn plan(&mut self, sql: &str) -> Result<Plan, QError> {
        match self {
            Runner::BigQuery(r) => r.plan(sql),
            Runner::Local(r) => r.plan(sql),
            Runner::DuckDb(r) => r.plan(sql),
        }
    }

    fn run(&mut self, sql: &str, max_rows: usize) -> Result<QResult, QError> {
        match self {
            Runner::BigQuery(r) => r.run(sql, max_rows),
            Runner::Local(r) => r.run(sql, max_rows),
            Runner::DuckDb(r) => r.run(sql, max_rows),
        }
    }
}

// ---------------------------------------------------------------------------------- BigQuery

fn bq_type(field: &Value) -> String {
    let kind = field.get("type").and_then(Value::as_str).unwrap_or("");
    let kind = match kind {
        "INTEGER" => "INT64",
        "FLOAT" => "FLOAT64",
        "BOOLEAN" => "BOOL",
        "RECORD" => "STRUCT",
        other => other,
    };
    if field
        .get("mode")
        .and_then(Value::as_str)
        .is_some_and(|m| m.eq_ignore_ascii_case("REPEATED"))
    {
        format!("ARRAY<{kind}>")
    } else {
        kind.to_string()
    }
}

/// Microseconds (or the older floating-point seconds) since the epoch as ISO 8601 UTC.
fn timestamp_text(value: &str) -> String {
    let micros: Option<i64> = if value
        .trim_start_matches('-')
        .chars()
        .all(|c| c.is_ascii_digit())
        && !value.is_empty()
    {
        value.parse().ok()
    } else {
        value
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .map(|f| (f * 1_000_000.0).round() as i64)
    };
    let Some(micros) = micros else {
        return value.to_string();
    };
    match chrono::DateTime::from_timestamp_micros(micros) {
        Some(moment) => moment.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string(),
        None => value.to_string(),
    }
}

/// A cell of a BigQuery REST response as a JSON value: INT64 a number, BOOL true/false, TIMESTAMP
/// ISO 8601 UTC, STRUCT an object, ARRAY a list; NUMERIC, DATE, BYTES and the rest stay text as
/// BigQuery sends them, so no precision is lost.
fn bq_value(field: &Value, value: Option<&Value>) -> Q {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Q::Null;
    };
    if field
        .get("mode")
        .and_then(Value::as_str)
        .is_some_and(|m| m.eq_ignore_ascii_case("REPEATED"))
    {
        let mut element = field.clone();
        element["mode"] = Value::String("NULLABLE".into());
        let items = value.as_array().cloned().unwrap_or_default();
        return Q::List(
            items
                .iter()
                .map(|item| match item.get("v") {
                    Some(v) if item.is_object() => bq_value(&element, Some(v)),
                    _ => bq_value(&element, Some(item)),
                })
                .collect(),
        );
    }
    let kind = field
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_uppercase();
    if kind == "RECORD" || kind == "STRUCT" {
        let cells = value
            .get("f")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let subs = field
            .get("fields")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        return Q::Map(
            subs.iter()
                .enumerate()
                .map(|(i, sub)| {
                    let name = sub
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|n| !n.is_empty())
                        .map_or_else(|| format!("f{i}"), str::to_string);
                    (name, bq_value(sub, cells.get(i).and_then(|c| c.get("v"))))
                })
                .collect(),
        );
    }
    let Some(text) = value.as_str() else {
        return Q::from(value);
    };
    match kind.as_str() {
        "INTEGER" | "INT64" => text.parse::<i64>().map_or(Q::Str(text.into()), Q::Int),
        "FLOAT" | "FLOAT64" => match text.parse::<f64>() {
            Ok(f) if f.is_finite() => Q::Float(f),
            _ => Q::Str(text.into()),
        },
        "BOOLEAN" | "BOOL" => Q::Bool(text.eq_ignore_ascii_case("true")),
        "TIMESTAMP" => Q::Str(timestamp_text(text)),
        _ => Q::Str(text.into()),
    }
}

fn count(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::String(s) => s.trim().parse().ok(),
        Value::Number(n) => n.as_u64(),
        _ => None,
    }
}

/// A path segment or query value with everything but RFC 3986 unreserved characters encoded.
fn quote(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The BigQuery API base: Google's, or a loopback test server named by [`API_OVERRIDE_ENV`].
fn api_base() -> String {
    if let Ok(value) = std::env::var(API_OVERRIDE_ENV) {
        let value = value.trim().trim_end_matches('/').to_string();
        let loopback = ["http://127.0.0.1:", "http://localhost:", "http://[::1]:"]
            .iter()
            .any(|p| value.starts_with(p));
        if loopback {
            return value;
        }
    }
    kumosql_bq::transport::BIGQUERY_API.to_string()
}

struct BigQueryRunner {
    project: String,
    location: Option<String>,
    max_bytes: u64,
    timeout: f64,
    transport: Arc<dyn kumosql_bq::BqTransport>,
    auth: kumosql_bq::Authenticator,
    token: Option<String>,
    api: String,
}

impl BigQueryRunner {
    fn bearer(&mut self) -> Result<Vec<(String, String)>, QError> {
        use kumosql_bq::auth::TokenProvider;
        if self.token.is_none() {
            self.token = Some(self.auth.token().map_err(|e| auth_error(e.to_string()))?);
        }
        Ok(vec![
            (
                "Authorization".into(),
                format!("Bearer {}", self.token.as_deref().unwrap_or("")),
            ),
            ("Content-Type".into(), "application/json".into()),
        ])
    }

    fn base(&self) -> String {
        format!("{}/projects/{}", self.api, quote(&self.project))
    }

    fn call(
        &self,
        result: Result<kumosql_bq::HttpResponse, kumosql_bq::TransportError>,
    ) -> Result<Value, QError> {
        let response =
            result.map_err(|e| network_error(format!("could not reach BigQuery: {e}")))?;
        if response.is_error() {
            return Err(api_failure(response.status, &response.body));
        }
        Ok(response.body)
    }

    fn plan(&mut self, sql: &str) -> Result<Plan, QError> {
        let headers = self.bearer()?;
        let mut body = serde_json::json!({
            "configuration": {"dryRun": true, "query": {"query": sql, "useLegacySql": false}},
        });
        if let Some(location) = &self.location {
            body["jobReference"] = serde_json::json!({"location": location});
        }
        let url = format!("{}/jobs", self.base());
        let response = self
            .transport
            .post_json(&url, &headers, &body)
            .map_err(|e| network_error(format!("could not reach BigQuery: {e}")))?;
        let result = kumosql_bq::DryRunResult::from_response(&response);
        if !result.ok {
            return Err(classify_api_error(
                result.http_status,
                result.error_reason.as_deref(),
                result.error_message.as_deref(),
            ));
        }
        let columns = result
            .schema
            .iter()
            .map(|f| {
                let ty = if f.mode.eq_ignore_ascii_case("REPEATED") {
                    format!("ARRAY<{}>", f.field_type)
                } else {
                    f.field_type.clone()
                };
                (f.name.clone(), ty)
            })
            .collect();
        Ok(Plan {
            columns,
            estimated_bytes: result.total_bytes_processed,
            bytes_accuracy: result.bytes_accuracy_label().map(str::to_string),
            statement_type: result.statement_type.clone(),
            check: "dry_run",
        })
    }

    fn run(&mut self, sql: &str, max_rows: usize) -> Result<QResult, QError> {
        let headers = self.bearer()?;
        let started = Instant::now();
        let timeout = self.timeout;
        let wait_ms = move || {
            let left = timeout - started.elapsed().as_secs_f64();
            (left.clamp(1.0, 10.0) * 1000.0) as u64
        };
        let page = PAGE_ROWS.min(max_rows);
        let mut body = serde_json::json!({
            "query": sql, "useLegacySql": false, "useQueryCache": true,
            "maximumBytesBilled": self.max_bytes.to_string(), "maxResults": page,
            "timeoutMs": wait_ms(), "labels": {"kumosql": "q_run"},
            "formatOptions": {"useInt64Timestamp": true},
        });
        if let Some(location) = &self.location {
            body["location"] = Value::String(location.clone());
        }
        let base = self.base();
        let mut payload = self.call(self.transport.post_json(
            &format!("{base}/queries"),
            &headers,
            &body,
        ))?;
        let job = payload.get("jobReference").cloned().unwrap_or(Value::Null);
        let job_id = job
            .get("jobId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let location = job
            .get("location")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| self.location.clone());
        let fetch = |params: &[(&str, String)]| -> Result<Value, QError> {
            let Some(id) = &job_id else {
                return Err(network_error(
                    "BigQuery returned no job id to read the results from",
                ));
            };
            let mut query: Vec<String> = Vec::new();
            if let Some(l) = &location {
                query.push(format!("location={}", quote(l)));
            }
            query.push("formatOptions.useInt64Timestamp=true".into());
            for (k, v) in params {
                query.push(format!("{k}={}", quote(v)));
            }
            let url = format!("{base}/queries/{}?{}", quote(id), query.join("&"));
            self.call(self.transport.get_json(&url, &headers))
        };
        while !payload
            .get("jobComplete")
            .and_then(Value::as_bool)
            .unwrap_or(true)
        {
            if started.elapsed().as_secs_f64() > self.timeout {
                return Err(network_error(format!(
                    "the query did not finish within {} seconds; it may still be running in BigQuery as job {}",
                    self.timeout,
                    job_id.as_deref().unwrap_or("?")
                )));
            }
            payload = fetch(&[
                ("timeoutMs", wait_ms().to_string()),
                ("maxResults", page.to_string()),
            ])?;
        }
        let fields: Vec<Value> = payload
            .get("schema")
            .and_then(|s| s.get("fields"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let columns: Vec<(String, String)> = fields
            .iter()
            .map(|f| {
                (
                    f.get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    bq_type(f),
                )
            })
            .collect();
        let total = count(payload.get("totalRows"));
        let processed = count(payload.get("totalBytesProcessed"));
        let billed = count(payload.get("totalBytesBilled"));
        let cache_hit = payload.get("cacheHit").and_then(Value::as_bool);
        let mut rows: Vec<Vec<Q>> = Vec::new();
        loop {
            for row in payload
                .get("rows")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if rows.len() >= max_rows {
                    break;
                }
                let cells = row.get("f").and_then(Value::as_array);
                rows.push(
                    fields
                        .iter()
                        .enumerate()
                        .map(|(i, f)| {
                            bq_value(f, cells.and_then(|c| c.get(i)).and_then(|c| c.get("v")))
                        })
                        .collect(),
                );
            }
            let token = payload
                .get("pageToken")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .map(str::to_string);
            let Some(token) = token.filter(|_| rows.len() < max_rows) else {
                break;
            };
            payload = fetch(&[
                ("pageToken", token),
                (
                    "maxResults",
                    PAGE_ROWS.min(max_rows - rows.len()).to_string(),
                ),
            ])?;
        }
        let truncated = match total {
            Some(total) => total > rows.len() as u64,
            None => payload
                .get("pageToken")
                .and_then(Value::as_str)
                .is_some_and(|t| !t.is_empty()),
        };
        Ok(QResult {
            columns,
            rows,
            total_rows: total,
            truncated,
            bytes_processed: processed,
            bytes_billed: billed,
            job_id,
            cache_hit,
        })
    }
}

// ---------------------------------------------------------------------------------- local files

struct LocalRunner {
    db: kumosql_eval::Database,
    result: Option<kumosql_eval::EvalResult>,
}

/// An evaluator value as JSON, written the way the BigQuery backend writes the same type: numbers
/// stay numbers when exact, NUMERIC and temporal values are text, STRUCT fields keep their order.
fn eval_value(value: &kumosql_eval::Value) -> Q {
    use kumosql_eval::Value as V;
    match value {
        V::Null => Q::Null,
        V::Bool(b) => Q::Bool(*b),
        V::Int64(i) => Q::Int(*i),
        V::Float64(f) if f.is_finite() => Q::Float(*f),
        V::Float64(f) => Q::Str(kumosql_eval::format_double(*f)),
        V::String(s) => Q::Str(s.clone()),
        V::Json(j) => Q::from(j),
        V::Array(items) => Q::List(items.iter().map(eval_value).collect()),
        V::Struct(fields) => Q::Map(
            fields
                .iter()
                .enumerate()
                .map(|(i, (n, v))| (n.clone().unwrap_or_else(|| format!("_{i}")), eval_value(v)))
                .collect(),
        ),
        other => Q::Str(other.display()),
    }
}

impl LocalRunner {
    fn open(files: &[String]) -> Result<LocalRunner, QError> {
        let mut db = kumosql_eval::Database::new();
        let named = pairs(files, "--file").map_err(|f| usage_error(f.message))?;
        for (name, file) in named {
            let path = Path::new(&file);
            if !path.is_file() {
                return Err(usage_error(format!("--file {name}: {file} is not a file")));
            }
            let records = crate::sql::records_from_file(path)
                .map_err(|f| usage_error(format!("--file {name}: {}", f.message)))?;
            let (_, table) = kumosql_analysis::data_profile::table_from_records(&records);
            db.add(&name, table);
        }
        Ok(LocalRunner { db, result: None })
    }

    fn plan(&mut self, sql: &str) -> Result<Plan, QError> {
        let options = kumosql_eval::EvalOptions::default().with_time_zone("UTC");
        let result = kumosql_eval::evaluate(sql, &self.db, &options).map_err(|failure| {
            let message = failure.message();
            match failure {
                kumosql_eval::EvalFailure::Unsupported(_) => sql_error(format!(
                    "the local evaluator does not support the query: {message}"
                )),
                _ => sql_error(format!("the local evaluator rejected the query: {message}")),
            }
        })?;
        let columns = result
            .columns
            .iter()
            .enumerate()
            .map(|(i, (n, t))| (n.clone().unwrap_or_else(|| format!("f{i}_")), t.to_string()))
            .collect();
        self.result = Some(result);
        Ok(Plan {
            columns,
            estimated_bytes: None,
            bytes_accuracy: None,
            statement_type: Some("SELECT".into()),
            check: "local_eval",
        })
    }

    fn run(&mut self, sql: &str, max_rows: usize) -> Result<QResult, QError> {
        if self.result.is_none() {
            self.plan(sql)?;
        }
        let result = self.result.take().expect("planned");
        let columns: Vec<(String, String)> = result
            .columns
            .iter()
            .enumerate()
            .map(|(i, (n, t))| (n.clone().unwrap_or_else(|| format!("f{i}_")), t.to_string()))
            .collect();
        let total = result.rows.len();
        let rows = result
            .rows
            .iter()
            .take(max_rows)
            .map(|r| r.iter().map(eval_value).collect())
            .collect();
        Ok(QResult {
            columns,
            rows,
            total_rows: Some(total as u64),
            truncated: total > max_rows,
            bytes_processed: None,
            bytes_billed: None,
            job_id: None,
            cache_hit: None,
        })
    }
}

// ---------------------------------------------------------------------------------- writing

fn csv_cell(value: &Q) -> String {
    match value {
        Q::Null => String::new(),
        Q::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Q::Str(s) => s.clone(),
        Q::List(_) | Q::Map(_) => value.compact(),
        other => other.dump(false),
    }
}

/// Write the result to `path` (JSON: one object, a row per line; CSV: a header row), replacing it
/// atomically.
fn write_results(path: &Path, format: &str, result: &QResult, meta: Q) -> Result<(), QError> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "results".into());
    let temp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let written = (|| -> Result<(), String> {
        let mut data: Vec<u8> = Vec::new();
        if format == "csv" {
            // the header row and CRLF record ends Python's csv module writes
            let mut writer = csv::WriterBuilder::new()
                .terminator(csv::Terminator::CRLF)
                .from_writer(&mut data);
            writer
                .write_record(result.columns.iter().map(|(n, _)| n.as_str()))
                .map_err(|e| e.to_string())?;
            for row in &result.rows {
                writer
                    .write_record(row.iter().map(csv_cell))
                    .map_err(|e| e.to_string())?;
            }
            writer.flush().map_err(|e| e.to_string())?;
        } else {
            let mut head = Q::map().with(
                "columns",
                Q::List(
                    result
                        .columns
                        .iter()
                        .map(|(n, t)| Q::map().with("name", n.as_str()).with("type", t.as_str()))
                        .collect(),
                ),
            );
            if let Q::Map(items) = meta {
                for (k, v) in items {
                    head.set(&k, v);
                }
            }
            let text = head.dump(false);
            let mut out = String::with_capacity(text.len() + 64);
            out.push_str(&text[..text.len() - 1]);
            out.push_str(", \"rows\": [");
            for (i, row) in result.rows.iter().enumerate() {
                out.push_str(if i == 0 { "\n" } else { ",\n" });
                out.push_str(&Q::List(row.clone()).dump(false));
            }
            out.push_str("\n]}\n");
            data = out.into_bytes();
        }
        std::fs::write(&temp, &data).map_err(|e| e.to_string())?;
        std::fs::rename(&temp, path).map_err(|e| e.to_string())
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(output_error(format!(
            "could not write the results file: {e}"
        )));
    }
    Ok(())
}

fn default_output(sql: &str, format: &str) -> PathBuf {
    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S");
    let digest = kumosql_core::redact::sha256_hex(sql);
    std::env::temp_dir().join("kumosql-results").join(format!(
        "q-{stamp}-{}-{}.{format}",
        std::process::id(),
        &digest[..8]
    ))
}

// ---------------------------------------------------------------------------------- summarizing

#[derive(Clone, Copy, Debug)]
enum Num {
    I(i64),
    F(f64),
}

impl Num {
    fn f(self) -> f64 {
        match self {
            Num::I(i) => i as f64,
            Num::F(f) => f,
        }
    }
    fn q(self) -> Q {
        match self {
            Num::I(i) => Q::Int(i),
            Num::F(f) => Q::Float(f),
        }
    }
}

/// A number from a value or from BigQuery's text; non-finite values are none.
fn number(value: &Q) -> Option<Num> {
    match value {
        Q::Int(i) => Some(Num::I(*i)),
        Q::Float(f) if f.is_finite() => Some(Num::F(*f)),
        Q::Str(s) => s.trim().parse::<i64>().map(Num::I).ok().or_else(|| {
            s.trim()
                .parse::<f64>()
                .ok()
                .filter(|f| f.is_finite())
                .map(Num::F)
        }),
        _ => None,
    }
}

fn key_of(value: &Q) -> String {
    match value {
        Q::Str(s) => format!("s{s}"),
        other => format!("v{}", other.compact()),
    }
}

/// A value for the summary: nested values as compact JSON text, text clipped.
fn cell(value: &Q) -> Q {
    match value {
        Q::List(_) | Q::Map(_) => Q::Str(clip(&value.compact(), CELL_CHARS)),
        Q::Str(s) => Q::Str(clip(s, CELL_CHARS)),
        other => other.clone(),
    }
}

fn plain_text(value: &Q) -> String {
    match value {
        Q::Str(s) => s.clone(),
        Q::Bool(true) => "True".into(),
        Q::Bool(false) => "False".into(),
        other => other.compact(),
    }
}

/// Compact statistics of one result column over the rows in the file.
fn column_stats(name: &str, type_name: &str, values: &[&Q]) -> Q {
    let kind = kumosql_analysis::data_profile::classify(type_name);
    let present: Vec<&Q> = values.iter().copied().filter(|v| !v.is_null()).collect();
    let mut entry = Q::map()
        .with("name", name)
        .with("type", type_name)
        .with("nulls", values.len() - present.len());
    if kind == "other" || present.is_empty() {
        return entry;
    }
    let mut counts: HashMap<String, (usize, &Q)> = HashMap::new();
    for v in &present {
        counts.entry(key_of(v)).or_insert((0, v)).0 += 1;
    }
    let distinct = counts.len();
    entry.set("distinct", distinct);
    match kind {
        "numeric" => {
            let numbers: Vec<Num> = present.iter().filter_map(|v| number(v)).collect();
            if let (Some(min), Some(max)) = (
                numbers
                    .iter()
                    .copied()
                    .min_by(|a, b| a.f().total_cmp(&b.f())),
                numbers
                    .iter()
                    .copied()
                    .max_by(|a, b| a.f().total_cmp(&b.f())),
            ) {
                let mean = numbers.iter().map(|n| n.f()).sum::<f64>() / numbers.len() as f64;
                entry.set("min", min.q());
                entry.set("max", max.q());
                entry.set("mean", (mean * 1e6).round() / 1e6);
            }
        }
        "temporal" => {
            let texts: Vec<String> = present.iter().map(|v| plain_text(v)).collect();
            entry.set("min", texts.iter().min().cloned());
            entry.set("max", texts.iter().max().cloned());
        }
        "string" => {
            let lengths: Vec<usize> = present
                .iter()
                .map(|v| plain_text(v).chars().count())
                .collect();
            entry.set("min_length", lengths.iter().min().copied());
            entry.set("max_length", lengths.iter().max().copied());
        }
        _ => {}
    }
    if matches!(kind, "string" | "boolean") && distinct < present.len() {
        let mut top: Vec<(usize, String, &Q)> = counts
            .values()
            .map(|(n, v)| (*n, plain_text(v), *v))
            .collect();
        top.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        entry.set(
            "top",
            Q::List(
                top.iter()
                    .take(3)
                    .map(|(n, _, v)| Q::map().with("value", cell(v)).with("count", *n))
                    .collect(),
            ),
        );
    }
    entry
}

/// The string at `path` in `summary` (`["error", "message"]` is the message of the error map).
fn field_text(summary: &Q, path: &[&str]) -> Option<String> {
    let mut at = summary;
    for key in path {
        at = at.get(key)?;
    }
    match at {
        Q::Str(text) => Some(text.clone()),
        _ => None,
    }
}

fn set_field_text(summary: &mut Q, path: &[&str], text: String) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let mut at = summary;
    for key in parents {
        match at.get_mut(key) {
            Some(next) => at = next,
            None => return,
        }
    }
    at.set(last, text);
}

/// Cut the string at `path` to the longest prefix (binary search) that keeps the whole summary
/// within `limit` bytes, or, on a first pass (`max_field_bytes > 0`), keeps the field's own JSON
/// within `max_field_bytes`, so one huge field does not wipe out the others.
fn fit_field(summary: &mut Q, path: &[&str], limit: usize, max_field_bytes: usize) {
    let size = |s: &Q| s.dump(true).len();
    let Some(text) = field_text(summary, path) else {
        return;
    };
    if text.is_empty() || size(summary) <= limit {
        return;
    }
    let chars: Vec<char> = text.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    let mut best = String::new();
    while lo <= hi {
        let mid = (lo + hi) / 2;
        let candidate = if mid == chars.len() {
            text.clone()
        } else if mid > 3 {
            clip(&text, mid)
        } else {
            chars[..mid].iter().collect()
        };
        set_field_text(summary, path, candidate.clone());
        let fits = size(summary) <= limit
            || (max_field_bytes > 0
                && Q::Str(candidate.clone()).dump(true).len() <= max_field_bytes);
        if fits {
            best = candidate;
            lo = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }
    set_field_text(summary, path, best);
}

/// `summary` as one line of at most `cap` bytes, the newline after it included: head rows go
/// first, then top values, then column statistics, then the lists of notes, then string fields
/// too long to fit (the output path, the job id, the error message). What was left out is counted
/// in `summary_omitted`.
fn fit(summary: &mut Q, cap: usize) -> String {
    let size = |s: &Q| s.dump(true).len();
    let cap = cap.saturating_sub(1); // the line's newline
    if size(summary) <= cap {
        return summary.dump(true);
    }
    summary.set("summary_truncated", true);
    if summary.get("summary_omitted").is_none() {
        summary.set(
            "summary_omitted",
            Q::map()
                .with("head_rows", 0i64)
                .with("columns", 0i64)
                .with("notes", 0i64),
        );
    }
    let bump = |summary: &mut Q, key: &str| {
        if let Some(Q::Int(n)) = summary
            .get_mut("summary_omitted")
            .and_then(|o| o.get_mut(key))
        {
            *n += 1;
        }
    };
    let head_rows = |summary: &Q| {
        summary
            .get("head")
            .and_then(|h| h.get("rows"))
            .map_or(0, Q::list_len)
    };
    while head_rows(summary) > 0 && size(summary) > cap {
        if let Some(rows) = summary
            .get_mut("head")
            .and_then(|h| h.get_mut("rows"))
            .and_then(Q::as_list_mut)
        {
            rows.pop();
        }
        bump(summary, "head_rows");
    }
    let has_head = |summary: &Q| summary.get("head").is_some_and(|h| !h.is_null());
    if has_head(summary) && head_rows(summary) == 0 && size(summary) > cap {
        summary.set("head", Q::Null);
    }
    let stats_len = |summary: &Q| summary.get("column_stats").map_or(0, Q::list_len);
    if stats_len(summary) > 0 && size(summary) > cap {
        if let Some(Q::List(entries)) = summary.get_mut("column_stats") {
            for entry in entries {
                entry.remove("top");
            }
        }
    }
    while stats_len(summary) > 0 && size(summary) > cap {
        if let Some(entries) = summary.get_mut("column_stats").and_then(Q::as_list_mut) {
            entries.pop();
        }
        bump(summary, "columns");
    }
    if has_head(summary) && size(summary) > cap {
        summary.set("head", Q::Null);
    }
    for key in ["warnings", "not_checked", "checked"] {
        while summary.get(key).map_or(0, Q::list_len) > 0 && size(summary) > cap {
            if let Some(items) = summary.get_mut(key).and_then(Q::as_list_mut) {
                items.pop();
            }
            bump(summary, "notes");
        }
    }
    if size(summary) > cap {
        if let Some(Q::Str(output)) = summary.get("output").cloned() {
            summary.set("output", clip(&output, 200));
        }
    }
    // Text outside ASCII is written escaped (up to 12 bytes a character), so a clipped path or
    // message can still be over: the first pass leaves each field some room, the second is the
    // hard cap.
    fit_field(summary, &["output"], cap, 160);
    fit_field(summary, &["job_id"], cap, 80);
    fit_field(summary, &["error", "message"], cap, 0);
    fit_field(summary, &["output"], cap, 0);
    fit_field(summary, &["job_id"], cap, 0);
    summary.dump(true)
}

// ---------------------------------------------------------------------------------- the command

fn base_summary() -> Q {
    Q::map()
        .with("status", "error")
        .with("exit_code", EXIT_OTHER)
        .with("error", Q::Null)
        .with("backend", Q::Null)
        .with("rows", Q::Null)
        .with("total_rows", Q::Null)
        .with("truncated", false)
        .with("columns", Q::Null)
        .with("bytes_estimated", Q::Null)
        .with("bytes_accuracy", Q::Null)
        .with("within_cap", Q::Null)
        .with("max_bytes_billed", Q::Null)
        .with("bytes_processed", Q::Null)
        .with("bytes_billed", Q::Null)
        .with("cache_hit", Q::Null)
        .with("job_id", Q::Null)
        .with("output", Q::Null)
        .with("format", Q::Null)
        .with("checked", Q::List(Vec::new()))
        .with("not_checked", Q::List(Vec::new()))
        .with("warnings", Q::List(Vec::new()))
}

/// `1.2 GB`: the size words of the byte-cap message.
fn size_words(count: u64) -> String {
    let mut value = count as f64;
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if value < 1000.0 || unit == "TB" {
            return if unit == "B" {
                format!("{value:.0} {unit}")
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1000.0;
    }
    format!("{value:.1} TB")
}

fn make_runner(args: &RunArgs) -> Result<Runner, QError> {
    if let Some(database) = &args.duckdb {
        return Ok(Runner::DuckDb(duckdb::DuckDbRunner::open(
            database,
            args.duckdb_cli.as_deref(),
            args.timeout,
        )?));
    }
    if !args.files.is_empty() {
        return Ok(Runner::Local(LocalRunner::open(&args.files)?));
    }
    let state = kumosql_bq::StateStore::default_location();
    let mut project = args.project.as_deref().unwrap_or("").trim().to_string();
    if project.is_empty() {
        project = kumosql_bq::catalog::billing_project(&state)
            .trim()
            .to_string();
    }
    if project.is_empty() {
        return Err(usage_error(
            "no billing project: pass --project ID (or choose one in Settings, BigQuery projects)",
        ));
    }
    use kumosql_bq::settings::{MAX_BYTES_BILLED, MIN_BYTES_BILLED};
    let max_bytes = match args.max_bytes {
        None => kumosql_bq::settings::max_bytes_billed(&state),
        Some(cap) if (MIN_BYTES_BILLED..=MAX_BYTES_BILLED).contains(&cap) => cap,
        Some(_) => {
            return Err(usage_error(
                "--max-bytes must be from 10,000,000 (10 MB, BigQuery's minimum bill) to 1,099,511,627,776 (1 TiB)",
            ))
        }
    };
    let location = match &args.location {
        Some(l) => Some(l.trim().to_string()),
        None => Some(kumosql_bq::settings::execution_location(&state)),
    }
    .filter(|l| !l.is_empty());
    let transport: Arc<dyn kumosql_bq::BqTransport> = Arc::new(
        kumosql_bq::ReqwestTransport::new()
            .map_err(|e| network_error(format!("the BigQuery transport is unavailable: {e}")))?,
    );
    let auth = kumosql_bq::Authenticator::new(transport.clone());
    Ok(Runner::BigQuery(BigQueryRunner {
        project,
        location,
        max_bytes,
        timeout: args.timeout,
        transport,
        auth,
        token: None,
        api: api_base(),
    }))
}

/// Fill `summary` for one run; an `Err` is a run that could not go on.
fn execute(args: &RunArgs, summary: &mut Q, checks: &mut Checks) -> Result<(), QError> {
    let sql = read_sql(&args.source)?;
    let mut runner = make_runner(args)?;
    summary.set("backend", runner.backend());
    summary.set("max_bytes_billed", runner.max_bytes());
    let format = args.format.clone().unwrap_or_else(|| {
        let csv = args.output.as_ref().is_some_and(|o| {
            o.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("csv"))
        });
        if csv { "csv" } else { "json" }.to_string()
    });
    if args.source == "-" {
        // first in the list, so a cut summary keeps them
        checks.warnings.extend(stdin_warnings(&sql, &piping_shell));
    }
    // the offline backends run the parsed query, so it must parse; BigQuery's dry run decides
    // for a query the parser cannot read
    let local = !matches!(runner, Runner::BigQuery(_));
    let tree = preflight(
        &sql,
        !args.no_preflight,
        args.schema_snapshot.as_deref(),
        local,
        checks,
    )?;
    let text = match (&runner, &tree) {
        (Runner::DuckDb(_), Some(statement)) => duckdb::translate(statement).map_err(|what| {
            sql_error(format!(
                "the DuckDB backend cannot run this query without changing its meaning: it uses {what}"
            ))
        })?,
        _ => sql.clone(),
    };
    let plan = runner.plan(&text)?;
    if let Runner::DuckDb(duck) = &mut runner {
        checks.not_checked.append(&mut duck.notes);
    }
    checks.checked.push(plan.check.to_string());
    let statement = plan
        .statement_type
        .clone()
        .unwrap_or_default()
        .to_uppercase();
    if !local && !statement.is_empty() && statement != "SELECT" {
        return Err(sql_error(format!(
            "refused: BigQuery reads this as a {} statement; KumoSQL only reads (one SELECT)",
            plan.statement_type.as_deref().unwrap_or("")
        )));
    }
    if !local && tree.is_none() && statement != "SELECT" {
        return Err(sql_error(
            "refused: the parser could not read the SQL and the dry run did not confirm it is one read-only SELECT",
        ));
    }
    summary.set("columns", plan.columns.len());
    summary.set("bytes_estimated", plan.estimated_bytes);
    summary.set("bytes_accuracy", plan.bytes_accuracy.clone());
    let within_cap = match (runner.max_bytes(), plan.estimated_bytes) {
        (Some(cap), Some(estimate)) => Some(estimate <= cap),
        _ => None,
    };
    summary.set("within_cap", within_cap);
    if args.summarize {
        summary.set(
            "column_stats",
            Q::List(
                plan.columns
                    .iter()
                    .map(|(n, t)| Q::map().with("name", n.as_str()).with("type", t.as_str()))
                    .collect(),
            ),
        );
    }
    if args.dry_run {
        summary.set("status", "dry_run");
        summary.set("exit_code", EXIT_OK);
        return Ok(());
    }
    if within_cap == Some(false) {
        let bound = match plan.bytes_accuracy.as_deref() {
            Some("upper_bound") => "at most",
            Some("exact") => "exactly",
            _ => "about",
        };
        return Err(cap_error(format!(
            "the dry run estimates {bound} {}, over the {} cap; narrow the query or raise --max-bytes",
            size_words(plan.estimated_bytes.unwrap_or(0)),
            size_words(runner.max_bytes().unwrap_or(0))
        )));
    }
    let output = args
        .output
        .clone()
        .unwrap_or_else(|| default_output(&sql, &format));
    let output = std::path::absolute(&output).unwrap_or(output);
    if let Some(parent) = output.parent().filter(|p| !p.as_os_str().is_empty()) {
        // before the job, so a folder that cannot be made never costs a query
        std::fs::create_dir_all(parent).map_err(|e| {
            output_error(format!(
                "could not create the folder for the results file: {e}"
            ))
        })?;
    }
    let max_rows = usize::try_from(args.max_rows).unwrap_or(usize::MAX);
    let result = runner.run(&text, max_rows)?;
    let meta = Q::map()
        .with("row_count", result.rows.len())
        .with("total_rows", result.total_rows)
        .with("truncated", result.truncated)
        .with("max_rows", args.max_rows)
        .with("backend", runner.backend())
        .with("job_id", result.job_id.clone())
        .with("bytes_processed", result.bytes_processed)
        .with("bytes_billed", result.bytes_billed);
    write_results(&output, &format, &result, meta)?;
    summary.set("status", "ok");
    summary.set("exit_code", EXIT_OK);
    summary.set("rows", result.rows.len());
    summary.set("total_rows", result.total_rows);
    summary.set("truncated", result.truncated);
    summary.set("columns", result.columns.len());
    summary.set("bytes_processed", result.bytes_processed);
    summary.set("bytes_billed", result.bytes_billed);
    summary.set("cache_hit", result.cache_hit);
    summary.set("job_id", result.job_id.clone());
    summary.set("output", output.display().to_string());
    summary.set("format", format.as_str());
    if args.summarize {
        let stats: Vec<Q> = result
            .columns
            .iter()
            .enumerate()
            .map(|(i, (n, t))| {
                let values: Vec<&Q> = result
                    .rows
                    .iter()
                    .map(|r| r.get(i).unwrap_or(&Q::Null))
                    .collect();
                column_stats(n, t, &values)
            })
            .collect();
        summary.set("column_stats", Q::List(stats));
        let head_rows: Vec<Q> = result
            .rows
            .iter()
            .take(usize::try_from(args.head).unwrap_or(0))
            .map(|r| Q::List(r.iter().map(cell).collect()))
            .collect();
        summary.set(
            "head",
            Q::map()
                .with(
                    "columns",
                    result
                        .columns
                        .iter()
                        .map(|(n, _)| n.clone())
                        .collect::<Vec<_>>(),
                )
                .with("rows", Q::List(head_rows)),
        );
        if result.truncated {
            checks.not_checked.push(format!(
                "column_stats describe the {} rows in the file, not every row",
                thousands(result.rows.len() as u64)
            ));
        }
    }
    Ok(())
}

fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Text as ASCII, every other character escaped as Python's `backslashreplace` does.
pub fn ascii_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let n = c as u32;
        if n < 0x80 {
            out.push(c);
        } else if n < 0x100 {
            out.push_str(&format!("\\x{n:02x}"));
        } else if n < 0x10000 {
            out.push_str(&format!("\\u{n:04x}"));
        } else {
            out.push_str(&format!("\\U{n:08x}"));
        }
    }
    out
}

fn finish(mut summary: Q, checks: Checks, error: Option<QError>, cap: usize) -> u8 {
    let code = match &error {
        Some(e) => e.code,
        None => match summary.get("exit_code") {
            Some(Q::Int(n)) => u8::try_from(*n).unwrap_or(EXIT_OTHER),
            _ => EXIT_OTHER,
        },
    };
    if let Some(e) = &error {
        summary.set("status", "error");
        summary.set("exit_code", e.code);
        summary.set(
            "error",
            Q::map()
                .with("kind", e.kind)
                .with("message", e.message.as_str()),
        );
    }
    for (key, mut items) in [
        ("checked", checks.checked),
        ("not_checked", checks.not_checked),
        ("warnings", checks.warnings),
    ] {
        if key != "checked" && items.len() > LIST_ITEMS {
            let extra = items.len() - LIST_ITEMS;
            items.truncate(LIST_ITEMS);
            items.push(format!("... and {extra} more"));
        }
        summary.set(key, items);
    }
    let line = fit(&mut summary, cap);
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(format!("{}\n", ascii_text(&line)).as_bytes());
    let _ = out.flush();
    if let Some(e) = &error {
        let mut err = std::io::stderr().lock();
        let _ = err.write_all(
            format!(
                "q: {} error (exit {}): {}\n",
                e.kind,
                e.code,
                ascii_text(&e.message)
            )
            .as_bytes(),
        );
        let _ = err.flush();
    }
    code
}

/// `q run`: always prints the summary line itself and returns the exit code.
pub fn q(args: &QArgs) -> u8 {
    match &args.command {
        QCommand::Run(run) => run_command(run),
    }
}

fn run_command(args: &RunArgs) -> u8 {
    let mut summary = base_summary();
    if args.summarize {
        summary.set("column_stats", Q::List(Vec::new()));
        summary.set("head", Q::Null);
        summary.set("summary_truncated", false);
    }
    let cap = usize::try_from(args.summary_bytes).unwrap_or(DEFAULT_SUMMARY_BYTES as usize);
    // nothing but the summary reaches the console, not even a panic's message
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let mut checks = Checks::default();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut local = Checks::default();
        let result = execute(args, &mut summary, &mut local);
        (result, local)
    }));
    std::panic::set_hook(previous);
    let error = match outcome {
        Ok((result, local)) => {
            checks = local;
            result.err()
        }
        Err(panic) => {
            let what = panic
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "a panic".into());
            Some(q_error(
                "internal",
                EXIT_OTHER,
                format!("unexpected error: {what}"),
            ))
        }
    };
    finish(summary, checks, error, cap)
}

/// A command line `q` could not parse (clap's error text): the fixed-shape summary with the
/// usage exit code, as for any other failure.
pub fn usage_failure(rendered: &str) -> u8 {
    let first = rendered
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("bad arguments");
    let message = first.strip_prefix("error: ").unwrap_or(first);
    finish(
        base_summary(),
        Checks::default(),
        Some(usage_error(message)),
        DEFAULT_SUMMARY_BYTES as usize,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_is_decoded_from_every_shell() {
        assert_eq!(decode_sql(b"\xEF\xBB\xBFSELECT 1\r\n").unwrap(), "SELECT 1");
        let utf16: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain(
                "SELECT 'é'\r\n"
                    .encode_utf16()
                    .flat_map(|u| u.to_le_bytes()),
            )
            .collect();
        assert_eq!(decode_sql(&utf16).unwrap(), "SELECT 'é'");
        assert_eq!(decode_sql(b"SELECT 1\rFROM t").unwrap(), "SELECT 1\nFROM t");
        assert!(decode_sql(b"\xff\x00\xfe garbage \x80").is_none());
    }

    #[test]
    fn garbling_is_warned_about() {
        let none = || None;
        let ps = || Some("powershell.exe".to_string());
        assert!(stdin_warnings("SELECT 'café'", &none).is_empty());
        assert!(stdin_warnings("SELECT 'cafÃ©'", &none)[0].contains("Windows-1252"));
        assert!(stdin_warnings("SELECT '\u{fffd}'", &none)[0].contains("U+FFFD"));
        assert!(stdin_warnings("SELECT 'caf?'", &none).is_empty());
        assert!(stdin_warnings("SELECT 'caf?'", &ps)[0].contains("PowerShell 5.1"));
        assert!(stdin_warnings("SELECT * FROM t WHERE a = ?", &ps).is_empty());
    }

    #[test]
    fn api_errors_have_classes() {
        assert_eq!(classify_api_error(Some(401), None, None).code, EXIT_AUTH);
        assert_eq!(
            classify_api_error(Some(403), Some("accessDenied"), Some("no")).code,
            EXIT_AUTH
        );
        assert_eq!(
            classify_api_error(Some(403), Some("rateLimitExceeded"), None).code,
            EXIT_NETWORK
        );
        assert_eq!(classify_api_error(Some(503), None, None).code, EXIT_NETWORK);
        assert_eq!(
            classify_api_error(Some(400), Some("bytesBilledLimitExceeded"), None).code,
            EXIT_BYTE_CAP
        );
        assert_eq!(
            classify_api_error(Some(400), Some("invalidQuery"), Some("Unrecognized name")).code,
            EXIT_SQL
        );
    }

    #[test]
    fn sizes_parse() {
        assert_eq!(parse_bytes("10GB").unwrap(), 10_000_000_000);
        assert_eq!(parse_bytes("1TiB").unwrap(), 1 << 40);
        assert_eq!(parse_bytes("123").unwrap(), 123);
        assert!(parse_bytes("lots").is_err());
        assert_eq!(size_words(1_500_000_000), "1.5 GB");
        assert_eq!(size_words(12), "12 B");
    }

    #[test]
    fn the_summary_is_ascii_and_fits() {
        let mut summary = base_summary()
            .with("status", "ok")
            .with("output", "C:/résultats/q.json");
        let line = fit(&mut summary, 4000);
        assert!(line.is_ascii(), "{line}");
        assert!(line.contains("\\u00e9"));
        assert!(line.starts_with("{\"status\": \"ok\", \"exit_code\": 1, \"error\": null"));
        let mut big = base_summary().with(
            "head",
            Q::map().with("columns", vec!["a".to_string()]).with(
                "rows",
                Q::List((0..200).map(|i| Q::List(vec![Q::Int(i)])).collect()),
            ),
        );
        let line = fit(&mut big, 1000);
        assert!(line.len() < 1000, "{}", line.len());
        assert!(line.contains("\"summary_truncated\": true"));
    }

    #[test]
    fn the_byte_cap_holds_with_non_ascii_error_path_and_job_id() {
        // escaped, each of these characters takes 6 or 12 bytes
        let mut summary = base_summary()
            .with("exit_code", EXIT_SQL)
            .with(
                "error",
                Q::map()
                    .with("kind", "sql")
                    .with("message", "東京é😀".repeat(100)),
            )
            .with(
                "output",
                format!("C:\\{}result.json", "日本語フォルダ\\".repeat(25)),
            )
            .with("job_id", format!("job_{}", "あ".repeat(100)));
        let line = fit(&mut summary, 1000);
        assert!(line.is_ascii());
        assert!(
            line.len() < 1000,
            "{} bytes and a newline: {line}",
            line.len()
        );
        let parsed: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["summary_truncated"], true);
        assert!(!parsed["error"]["message"].as_str().unwrap().is_empty());
        assert!(!parsed["output"].as_str().unwrap().is_empty());
        // the newline counts: a line exactly at the cap is cut
        let mut exact = base_summary().with("output", "x".repeat(50));
        let size = exact.dump(true).len();
        assert!(!fit(&mut exact.clone(), size + 1).contains("summary_truncated"));
        assert!(fit(&mut exact, size).contains("\"summary_truncated\": true"));
    }

    #[test]
    fn bigquery_cells_become_json() {
        let ts = serde_json::json!({"name": "t", "type": "TIMESTAMP"});
        assert_eq!(
            bq_value(&ts, Some(&Value::String("1700000000000000".into()))),
            Q::Str("2023-11-14T22:13:20.000000Z".into())
        );
        let int = serde_json::json!({"name": "n", "type": "INTEGER", "mode": "REPEATED"});
        assert_eq!(
            bq_value(&int, Some(&serde_json::json!([{"v": "1"}, {"v": "2"}]))),
            Q::List(vec![Q::Int(1), Q::Int(2)])
        );
        assert_eq!(ascii_text("é"), "\\xe9");
    }
}

//! Cost estimates (bytes, slot time and money) from files the caller provides.
//!
//! Nothing here talks to BigQuery. Every number comes from an offline file or a configured rate,
//! and every field of a [`CostEstimate`] says where it came from (`stats`, `dry_run` or
//! `estimate`) or which input is missing. A field is never a bare `null`.
//!
//! # Inputs
//!
//! * **Table statistics** ([`CostStats`]): `bq show --format=json` output, or exports of
//!   `INFORMATION_SCHEMA.TABLE_STORAGE`, `TABLES` and `PARTITIONS` (CSV, a JSON array, an object
//!   that wraps an array, or JSON lines). A row with a `partition_id` is a partition; a row with
//!   a `column` and an `approx_count_distinct` (also `distinct`, `ndv`) is a key profile.
//! * **Dry-run bytes** ([`DryRuns`]): a file that maps an action key or the hash of a query
//!   ([`sql_hash`]) to the bytes a dry run reported. Rows are `{key|action|model, bytes}` or
//!   `{sql_hash, bytes}`; a plain object `{"shop.orders": 1234}` is accepted too.
//! * **Rates** ([`CostRates`]): `slot_ms_per_gb`, `usd_per_tb` and `usd_per_slot_hour`, from the
//!   `cost_rates` key of `kumosql.yaml` or flags. A GB is 2^30 bytes and a TB 2^40 bytes, as
//!   BigQuery bills them.
//!
//! # Model
//!
//! The bytes of a query are the sum, over each table read, of that table's logical bytes. This is
//! an **upper bound**: column pruning is not applied, because no input says how big each column
//! is. A read that filters the table's partition column with literal date bounds counts only the
//! matching partitions when partition-level statistics were given ([`prune`]); without them the
//! whole table counts and the basis says so. A filter on a clustering column never reduces the
//! estimate: BigQuery's block pruning is not visible in any export, so no reduction is claimed.
//! A dry-run entry for the query replaces the estimate from statistics.
//!
//! Slot time is `bytes / 2^30 * slot_ms_per_gb`. Money is `bytes / 2^40 * usd_per_tb`, or when no
//! `usd_per_tb` is set, `slot_ms / 3 600 000 * usd_per_slot_hour`.

use kumosql_core::num::round_half_away;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::sqlutil::{select_sites, split_and_opt};
use kumosql_sql::ast::{BinaryOperator, Expr, Literal, TableFactor, TableWithJoins};

/// A file larger than this is refused.
pub const MAX_BYTES: u64 = 200_000_000;
const GIB: f64 = 1_073_741_824.0;
const TIB: f64 = 1_099_511_627_776.0;
const MS_PER_HOUR: f64 = 3_600_000.0;

/// An unusable input. The message names the file by its name only, never its contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CostError(pub String);

impl fmt::Display for CostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CostError {}

fn err(message: impl Into<String>) -> CostError {
    CostError(message.into())
}

// ================================================================================ output types

/// Where a figure came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// Read from a statistics export.
    Stats,
    /// Read from a dry-run file.
    DryRun,
    /// Computed from other figures and a configured rate or an assumption.
    Estimate,
}

/// A figure with its source, or the input that is missing. Never a bare null.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Field<T> {
    Value {
        value: T,
        source: Source,
        /// How the figure was reached (names tables and rates, never SQL).
        basis: String,
    },
    Missing {
        /// The input that would settle it.
        missing: String,
    },
}

impl<T: Copy> Field<T> {
    pub fn value(&self) -> Option<T> {
        match self {
            Field::Value { value, .. } => Some(*value),
            Field::Missing { .. } => None,
        }
    }
}

impl<T> Field<T> {
    pub fn missing(what: impl Into<String>) -> Self {
        Field::Missing {
            missing: what.into(),
        }
    }

    pub fn source(&self) -> Option<Source> {
        match self {
            Field::Value { source, .. } => Some(*source),
            Field::Missing { .. } => None,
        }
    }

    pub fn missing_input(&self) -> Option<&str> {
        match self {
            Field::Missing { missing } => Some(missing),
            Field::Value { .. } => None,
        }
    }
}

/// One table read and what it contributed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReadCost {
    pub table: String,
    /// Bytes counted for the read; absent when the table has no statistics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// Partitions counted and partitions known, when partition-level statistics were used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partitions: Option<PartitionsUsed>,
    /// Why the read was not reduced, or what was assumed.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

/// Partition pruning of one read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionsUsed {
    pub matched: usize,
    pub total: usize,
}

/// Bytes, slot time and money of one query, model or plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CostEstimate {
    pub bytes: Field<u64>,
    pub slot_ms: Field<u64>,
    pub money: Field<f64>,
    /// The tables read, when the estimate comes from reads.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reads: Vec<ReadCost>,
}

impl CostEstimate {
    /// Every field missing for the same reason.
    pub fn unavailable(what: &str) -> Self {
        CostEstimate {
            bytes: Field::missing(what),
            slot_ms: Field::missing(what),
            money: Field::missing(what),
            reads: Vec::new(),
        }
    }
}

/// The estimated cost of one model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelCost {
    /// The model's key, as in the score report.
    pub model: String,
    #[serde(flatten)]
    pub cost: CostEstimate,
}

// ================================================================================ rates

/// Measured rates, set per project (`cost_rates` of `kumosql.yaml`) or by flags.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CostRates {
    /// Slot milliseconds per GB (2^30 bytes) scanned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_ms_per_gb: Option<f64>,
    /// Money per TB (2^40 bytes) scanned (on-demand pricing).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usd_per_tb: Option<f64>,
    /// Money per slot hour (capacity pricing); used when `usd_per_tb` is not set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usd_per_slot_hour: Option<f64>,
}

impl Eq for CostRates {}

impl CostRates {
    pub fn is_empty(&self) -> bool {
        *self == CostRates::default()
    }

    /// Each rate must be a finite number, not below 0.
    pub fn validate(&self) -> Result<(), String> {
        for (name, value) in [
            ("slot_ms_per_gb", self.slot_ms_per_gb),
            ("usd_per_tb", self.usd_per_tb),
            ("usd_per_slot_hour", self.usd_per_slot_hour),
        ] {
            if value.is_some_and(|v| !v.is_finite() || v < 0.0) {
                return Err(format!(
                    "cost_rates.{name} must be a finite number, not below 0"
                ));
            }
        }
        Ok(())
    }
}

// ================================================================================ stats

/// One partition of a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionStat {
    pub id: String,
    pub bytes: Option<u64>,
    pub rows: Option<u64>,
}

/// What an export says about one table.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TableStats {
    pub bytes: Option<u64>,
    pub rows: Option<u64>,
    /// The partitioning column, when the export names it.
    pub partition_column: Option<String>,
    /// Time partitioning without a column: the pseudo columns `_PARTITIONDATE` / `_PARTITIONTIME`.
    pub ingestion_time: bool,
    pub clustering: Vec<String>,
    pub partitions: Vec<PartitionStat>,
    /// Approximate distinct counts of key columns (lower-case names).
    pub distinct: BTreeMap<String, u64>,
}

/// Table statistics read from exports, looked up by any spelling of a table name.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CostStats {
    tables: BTreeMap<String, TableStats>,
}

fn normalize_name(name: &str) -> String {
    name.replace('`', "")
        .replace(':', ".")
        .trim()
        .to_lowercase()
}

impl CostStats {
    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    pub fn len(&self) -> usize {
        self.tables.len()
    }

    /// The key a spelling finds: the exact name, or the one table whose name ends with the
    /// spelling (or that the spelling ends with). `None` when none or ambiguous.
    fn resolve(&self, name: &str) -> Option<&str> {
        let key = normalize_name(name);
        if let Some((k, _)) = self.tables.get_key_value(&key) {
            return Some(k);
        }
        let mut found = self.tables.keys().filter(|k| {
            k.ends_with(&format!(".{key}")) || key.ends_with(&format!(".{}", k.as_str()))
        });
        match (found.next(), found.next()) {
            (Some(k), None) => Some(k),
            _ => None,
        }
    }

    pub fn get(&self, name: &str) -> Option<&TableStats> {
        self.resolve(name).and_then(|k| self.tables.get(k))
    }

    /// The tables with statistics, by normalized name.
    pub fn tables(&self) -> impl Iterator<Item = &str> {
        self.tables.keys().map(String::as_str)
    }

    pub fn parse(text: &str, source: &str) -> Result<CostStats, CostError> {
        let rows = read_rows(text, source)?;
        let mut stats = CostStats::default();
        let mut used = false;
        for row in &rows {
            used |= stats.add_row(row);
        }
        if !used {
            return Err(err(format!(
                "{source}: no table statistics found (expected bq show JSON, or rows with a table name and bytes, rows, a partition_id or a column with approx_count_distinct)"
            )));
        }
        Ok(stats)
    }

    pub fn load(path: &Path) -> Result<CostStats, CostError> {
        let name = file_name(path);
        CostStats::parse(&read_text(path, &name)?, &name)
    }

    /// Add every table of `other`; its fields win, its partitions replace partitions of the same id.
    pub fn merge(&mut self, other: CostStats) {
        for (key, theirs) in other.tables {
            let mine = self.slot(key);
            mine.bytes = theirs.bytes.or(mine.bytes);
            mine.rows = theirs.rows.or(mine.rows);
            if theirs.partition_column.is_some() {
                mine.partition_column = theirs.partition_column;
            }
            mine.ingestion_time |= theirs.ingestion_time;
            if !theirs.clustering.is_empty() {
                mine.clustering = theirs.clustering;
            }
            for p in theirs.partitions {
                mine.partitions.retain(|q| q.id != p.id);
                mine.partitions.push(p);
            }
            mine.distinct.extend(theirs.distinct);
        }
    }

    /// The entry for `key`. A spelling that is a trailing part of one known table (or that ends
    /// with it) is that table, so exports that name a table with and without its dataset and
    /// project meet in one entry; the longer spelling becomes its name.
    fn slot(&mut self, key: String) -> &mut TableStats {
        if !self.tables.contains_key(&key) {
            let related: Vec<String> = self
                .tables
                .keys()
                .filter(|k| k.ends_with(&format!(".{key}")) || key.ends_with(&format!(".{k}")))
                .cloned()
                .collect();
            if let [old] = related.as_slice() {
                if key.len() > old.len() {
                    if let Some(entry) = self.tables.remove(old) {
                        self.tables.insert(key.clone(), entry);
                    }
                } else {
                    return self.tables.get_mut(old).expect("listed above");
                }
            }
        }
        self.tables.entry(key).or_default()
    }

    fn add_row(&mut self, row: &Row) -> bool {
        let Some(table) = row_table(row) else {
            return false;
        };
        // TABLE_STORAGE keeps a row for a deleted table, also when a new one has its name
        let deleted = match row.get("deleted") {
            Some(Value::Bool(deleted)) => *deleted,
            Some(Value::String(text)) => text.trim().eq_ignore_ascii_case("true"),
            _ => false,
        };
        if deleted {
            return false;
        }
        let key = normalize_name(&table);
        let entry = self.slot(key);
        let bytes = first_num(
            row,
            &[
                "totallogicalbytes",
                "numtotallogicalbytes",
                "numbytes",
                "sizebytes",
                "totalbytes",
                "bytes",
            ],
        )
        .or_else(|| {
            let active = first_num(row, &["activelogicalbytes", "numactivelogicalbytes"])?;
            let long =
                first_num(row, &["longtermlogicalbytes", "numlongtermlogicalbytes"]).unwrap_or(0.0);
            Some(active + long)
        })
        .map(to_u64);
        // A view or an external table has a size of 0 here, but reading it is not free.
        let stored_elsewhere = first_str(row, &["type", "tabletype"]).is_some_and(|kind| {
            ["VIEW", "EXTERNAL", "EXTERNAL TABLE"]
                .iter()
                .any(|k| kind.eq_ignore_ascii_case(k))
        });
        let bytes = bytes.filter(|&bytes| bytes > 0 || !stored_elsewhere);
        let rows = first_num(row, &["totalrows", "numrows", "rowcount", "rows"]).map(to_u64);
        if let Some(id) = first_str(row, &["partitionid"]) {
            entry.partitions.retain(|p| p.id != id);
            entry.partitions.push(PartitionStat { id, bytes, rows });
            return true;
        }
        if let Some(column) = first_str(row, &["column", "columnname", "col"]) {
            let distinct = first_num(
                row,
                &[
                    "approxcountdistinct",
                    "approxdistinct",
                    "distinctcount",
                    "distinct",
                    "ndv",
                ],
            );
            if let Some(distinct) = distinct {
                entry
                    .distinct
                    .insert(column.to_lowercase(), to_u64(distinct));
                return true;
            }
        }
        entry.bytes = bytes.or(entry.bytes);
        entry.rows = rows.or(entry.rows);
        if let Some(column) = first_str(row, &["partitioncolumn", "partitionfield"]) {
            entry.partition_column = Some(column);
        }
        for key in ["timepartitioning", "rangepartitioning"] {
            if let Some(Value::Object(tp)) = row.get(key) {
                match tp.get("field").and_then(Value::as_str) {
                    Some(f) if !f.is_empty() => entry.partition_column = Some(f.to_string()),
                    _ if key == "timepartitioning" => entry.ingestion_time = true,
                    _ => {}
                }
            }
        }
        if let Some(Value::Object(c)) = row.get("clustering") {
            if let Some(Value::Array(fields)) = c.get("fields") {
                entry.clustering = fields
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_lowercase)
                    .collect();
            }
        }
        if let Some(text) = first_str(row, &["clusteringcolumns", "clusterby"]) {
            entry.clustering = text
                .split(',')
                .map(|c| c.trim().to_lowercase())
                .filter(|c| !c.is_empty())
                .collect();
        }
        true
    }
}

// ================================================================================ dry runs

/// Dry-run byte counts keyed by action or by query hash.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DryRuns {
    by_key: BTreeMap<String, u64>,
    by_hash: BTreeMap<String, u64>,
}

/// The SHA-256 (lower-case hex) of a query with whitespace runs collapsed to one space. This is
/// the `sql_hash` a dry-run file may use.
pub fn sql_hash(sql: &str) -> String {
    let normalized = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    Sha256::digest(normalized.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn is_hash(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

impl DryRuns {
    pub fn is_empty(&self) -> bool {
        self.by_key.is_empty() && self.by_hash.is_empty()
    }

    pub fn len(&self) -> usize {
        self.by_key.len() + self.by_hash.len()
    }

    pub fn parse(text: &str, source: &str) -> Result<DryRuns, CostError> {
        let mut out = DryRuns::default();
        let trimmed = text.trim_start_matches('\u{feff}').trim();
        // `{"shop.orders": 1234}`: a plain map from key to bytes
        if trimmed.starts_with('{') {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
                if !map.is_empty() && map.values().all(|v| as_num(v).is_some()) {
                    for (k, v) in &map {
                        out.add(Some(k), None, to_u64(as_num(v).unwrap_or(0.0)));
                    }
                    return Ok(out);
                }
            }
        }
        for row in read_rows(text, source)? {
            let bytes = first_num(
                &row,
                &[
                    "bytes",
                    "totalbytesprocessed",
                    "bytesprocessed",
                    "estimatedbytes",
                    "dryrunbytes",
                    "totalbytes",
                    "estimatedbytesprocessed",
                ],
            );
            let key = first_str(
                &row,
                &["key", "actionkey", "action", "model", "target", "name"],
            )
            .or_else(|| row_table(&row));
            let hash = first_str(&row, &["sqlhash", "sqlsha256", "hash", "sha256"]);
            if let (Some(bytes), true) = (bytes, key.is_some() || hash.is_some()) {
                out.add(key.as_deref(), hash.as_deref(), to_u64(bytes));
            }
        }
        if out.is_empty() {
            return Err(err(format!(
                "{source}: no dry-run entries found (expected rows with a key or sql_hash and bytes)"
            )));
        }
        Ok(out)
    }

    pub fn load(path: &Path) -> Result<DryRuns, CostError> {
        let name = file_name(path);
        DryRuns::parse(&read_text(path, &name)?, &name)
    }

    fn add(&mut self, key: Option<&str>, hash: Option<&str>, bytes: u64) {
        if let Some(key) = key {
            if is_hash(key) {
                self.by_hash.insert(key.to_lowercase(), bytes);
            } else {
                self.by_key.insert(normalize_name(key), bytes);
            }
        }
        if let Some(hash) = hash.filter(|h| is_hash(h)) {
            self.by_hash.insert(hash.to_lowercase(), bytes);
        }
    }

    /// The bytes of the action `key`, or of the query `sql`.
    pub fn lookup(&self, key: &str, sql: &str) -> Option<u64> {
        let wanted = normalize_name(key);
        if let Some(bytes) = self.by_key.get(&wanted) {
            return Some(*bytes);
        }
        let mut hits = self
            .by_key
            .iter()
            .filter(|(k, _)| {
                k.ends_with(&format!(".{wanted}")) || wanted.ends_with(&format!(".{}", k.as_str()))
            })
            .map(|(_, b)| *b);
        if let (Some(b), None) = (hits.next(), hits.next()) {
            return Some(b);
        }
        self.by_hash.get(&sql_hash(sql)).copied()
    }
}

// ================================================================================ row reading

type Row = Map<String, Value>;

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "input file".into())
}

fn read_text(path: &Path, name: &str) -> Result<String, CostError> {
    let meta = std::fs::metadata(path).map_err(|_| err(format!("{name}: cannot be read")))?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return Err(err(format!(
            "{name}: not a readable file of up to {MAX_BYTES} bytes"
        )));
    }
    std::fs::read_to_string(path).map_err(|_| err(format!("{name}: not UTF-8 text")))
}

fn norm_key(key: &str) -> String {
    key.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn normalized(map: &Map<String, Value>) -> Row {
    map.iter().map(|(k, v)| (norm_key(k), v.clone())).collect()
}

/// Rows of a JSON array, a wrapped array, one object, JSON lines or CSV; keys lower-cased with
/// punctuation removed (`numBytes` and `num_bytes` are both `numbytes`).
fn read_rows(text: &str, source: &str) -> Result<Vec<Row>, CostError> {
    let trimmed = text.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err(err(format!("{source}: the file is empty")));
    }
    if trimmed.starts_with('[') || trimmed.starts_with('{') {
        match serde_json::from_str::<Value>(trimmed) {
            Ok(value) => return Ok(rows_of_value(&value)),
            Err(_) if trimmed.starts_with('{') => {
                let mut rows = Vec::new();
                for line in trimmed.lines().filter(|l| !l.trim().is_empty()) {
                    match serde_json::from_str::<Value>(line) {
                        Ok(Value::Object(map)) => rows.push(normalized(&map)),
                        _ => return Err(err(format!("{source}: not valid JSON lines"))),
                    }
                }
                return Ok(rows);
            }
            Err(_) => return Err(err(format!("{source}: not valid JSON"))),
        }
    }
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(true)
        .trim(csv::Trim::All)
        .from_reader(trimmed.as_bytes());
    let headers: Vec<String> = reader
        .headers()
        .map_err(|_| err(format!("{source}: the CSV header cannot be read")))?
        .iter()
        .map(norm_key)
        .collect();
    let mut rows = Vec::new();
    for record in reader.records() {
        let record = record.map_err(|_| err(format!("{source}: a CSV row cannot be read")))?;
        let mut row = Row::new();
        for (header, cell) in headers.iter().zip(record.iter()) {
            if !cell.is_empty() {
                row.insert(header.clone(), Value::String(cell.to_string()));
            }
        }
        rows.push(row);
    }
    Ok(rows)
}

const WRAPPERS: [&str; 5] = ["tables", "rows", "partitions", "items", "results"];
const STAT_KEYS: [&str; 8] = [
    "numbytes",
    "totallogicalbytes",
    "numrows",
    "totalrows",
    "bytes",
    "rows",
    "partitionid",
    "timepartitioning",
];

fn rows_of_value(value: &Value) -> Vec<Row> {
    match value {
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_object)
            .map(normalized)
            .collect(),
        Value::Object(map) => {
            for key in WRAPPERS {
                if let Some(Value::Array(_)) = map.get(key) {
                    return rows_of_value(&map[key]);
                }
            }
            let row = normalized(map);
            if row.contains_key("tablereference") || STAT_KEYS.iter().any(|k| row.contains_key(*k))
            {
                return vec![row];
            }
            // `{table: {...fields}}` or `{table: {column: distinct}}`
            let mut rows = Vec::new();
            for (table, inner) in map {
                let Value::Object(inner) = inner else {
                    continue;
                };
                let fields = normalized(inner);
                if STAT_KEYS.iter().any(|k| fields.contains_key(*k)) {
                    let mut fields = fields;
                    fields.insert("table".into(), Value::String(table.clone()));
                    rows.push(fields);
                } else {
                    for (column, count) in inner {
                        let mut r = Row::new();
                        r.insert("table".into(), Value::String(table.clone()));
                        r.insert("column".into(), Value::String(column.clone()));
                        r.insert("approxcountdistinct".into(), count.clone());
                        rows.push(r);
                    }
                }
            }
            rows
        }
        _ => Vec::new(),
    }
}

fn as_num(value: &Value) -> Option<f64> {
    let n = match value {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    (n.is_finite() && n >= 0.0).then_some(n)
}

fn to_u64(n: f64) -> u64 {
    n.round().min(u64::MAX as f64) as u64
}

fn first_num(row: &Row, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|k| row.get(*k).and_then(as_num))
}

fn first_str(row: &Row, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| match row.get(*k) {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    })
}

fn row_table(row: &Row) -> Option<String> {
    if let Some(Value::Object(tr)) = row.get("tablereference") {
        let tr = normalized(tr);
        let table = first_str(&tr, &["tableid"])?;
        let parts: Vec<String> = [
            first_str(&tr, &["projectid"]),
            first_str(&tr, &["datasetid"]),
            Some(table),
        ]
        .into_iter()
        .flatten()
        .collect();
        return Some(parts.join("."));
    }
    let raw = first_str(row, &["table", "tablename", "tableid", "id", "name"])?;
    if raw.contains('.') || raw.contains(':') {
        return Some(raw);
    }
    let dataset = first_str(row, &["tableschema", "dataset", "datasetid", "schema"]);
    let project = first_str(row, &["tablecatalog", "project", "projectid"]);
    let parts: Vec<String> = [project, dataset, Some(raw)]
        .into_iter()
        .flatten()
        .collect();
    Some(parts.join("."))
}

// ================================================================================ query reads

/// A closed range of days (since 0001-01-01), open at an end that has no bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DayRange {
    pub lo: Option<i32>,
    pub hi: Option<i32>,
}

impl DayRange {
    pub fn intersect(self, other: DayRange) -> DayRange {
        DayRange {
            lo: match (self.lo, other.lo) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            },
            hi: match (self.hi, other.hi) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            },
        }
    }

    fn overlaps(self, lo: i32, hi: i32) -> bool {
        self.lo.is_none_or(|l| hi >= l) && self.hi.is_none_or(|h| lo <= h)
    }
}

/// One read of a table by a query, with the literal date bounds its `WHERE` puts on columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryRead {
    pub table: String,
    /// Lower-case column name to the day range its filters allow.
    pub bounds: BTreeMap<String, DayRange>,
}

/// The first and the last UTC day that a date or timestamp text can mean. Partitions are UTC days,
/// so an offset moves the day, and a named time zone, which is not worked out, gives a day more on
/// both sides.
fn parse_days(text: &str) -> Option<(i32, i32)> {
    let text = text.trim();
    let date = chrono::NaiveDate::parse_from_str(text.get(..10)?, "%Y-%m-%d").ok()?;
    let day = chrono::Datelike::num_days_from_ce(&date);
    let rest = text[10..].trim_start_matches(['T', 't', ' ']);
    let zone = rest.trim_start_matches(|c: char| c.is_ascii_digit() || c == ':' || c == '.');
    let time = &rest[..rest.len() - zone.len()];
    let zone = zone.trim();
    if zone.is_empty() || zone.eq_ignore_ascii_case("z") || zone.eq_ignore_ascii_case("utc") {
        return Some((day, day));
    }
    let minutes = |clock: &str| -> Option<i32> {
        let mut parts = clock.split(':');
        let hours: i32 = parts.next()?.parse().ok()?;
        let minutes: i32 = parts.next().map_or(Some(0), |m| m.parse().ok())?;
        Some(hours * 60 + minutes)
    };
    let offset = match zone.split_at_checked(1) {
        Some(("+", offset)) => minutes(offset),
        Some(("-", offset)) => minutes(offset).map(|m| -m),
        _ => None,
    };
    let at = if time.is_empty() {
        Some(0)
    } else {
        minutes(time)
    };
    match (at, offset) {
        (Some(at), Some(offset)) if offset.abs() <= 24 * 60 => {
            let day = day + (at - offset).div_euclid(24 * 60);
            Some((day, day))
        }
        _ => Some((day - 1, day + 1)),
    }
}

fn fn_name(f: &kumosql_sql::ast::Function) -> String {
    f.name
        .0
        .iter()
        .map(|p| p.value.as_str())
        .collect::<Vec<_>>()
        .join(".")
}

/// The range that holds each of `days`.
fn any_of(days: &[(i32, i32)]) -> DayRange {
    DayRange {
        lo: days.iter().map(|d| d.0).min(),
        hi: days.iter().map(|d| d.1).max(),
    }
}

/// The day range a filter `column <op> values` allows, for `op` one of `=`, `<`, `<=`, `>`,
/// `>=` and `in` (case-insensitive), when every value is a date or timestamp text. `None`
/// otherwise: the filter then reduces nothing.
pub fn day_range(op: &str, values: &[String]) -> Option<DayRange> {
    let days: Option<Vec<(i32, i32)>> = values.iter().map(|v| parse_days(v)).collect();
    let days = days?;
    let (first, last) = *days.first()?;
    match op.to_ascii_lowercase().as_str() {
        "=" if days.len() == 1 => Some(DayRange {
            lo: Some(first),
            hi: Some(last),
        }),
        "<" | "<=" if days.len() == 1 => Some(DayRange {
            lo: None,
            hi: Some(last),
        }),
        ">" | ">=" if days.len() == 1 => Some(DayRange {
            lo: Some(first),
            hi: None,
        }),
        "in" => Some(any_of(&days)),
        _ => None,
    }
}

/// The days ([`parse_days`]) of a literal date, timestamp or datetime, or of `DATE('...')`, `TIMESTAMP('...')` and
/// a `CAST` of a string literal. A timestamp counts as its whole day, which keeps every bound on
/// the safe side (a larger range than the filter allows).
fn literal_days(e: &Expr) -> Option<(i32, i32)> {
    match e.unnested() {
        Expr::Literal(Literal::Date(s) | Literal::Timestamp(s) | Literal::Datetime(s)) => {
            parse_days(s)
        }
        Expr::Literal(Literal::String(s)) => parse_days(&s.value),
        Expr::Function(f) if f.args.len() == 1 => {
            let name = fn_name(f).to_uppercase();
            if matches!(name.as_str(), "DATE" | "TIMESTAMP" | "DATETIME") {
                match &f.args[0] {
                    kumosql_sql::ast::FunctionArg::Expr(inner) => literal_days(inner),
                    _ => None,
                }
            } else {
                None
            }
        }
        Expr::Cast { expr, .. } => literal_days(expr),
        _ => None,
    }
}

/// `(qualifier, column)` of a column reference, looking through `DATE(col)` and
/// `CAST(col AS DATE)`, which keep day bounds exact.
fn column_ref(e: &Expr) -> Option<(Option<String>, String)> {
    match e.unnested() {
        Expr::Identifier(i) => Some((None, i.value.to_lowercase())),
        Expr::CompoundIdentifier(parts) if parts.len() == 2 => Some((
            Some(parts[0].value.to_lowercase()),
            parts[1].value.to_lowercase(),
        )),
        Expr::Function(f) if f.args.len() == 1 && fn_name(f).eq_ignore_ascii_case("DATE") => {
            match &f.args[0] {
                kumosql_sql::ast::FunctionArg::Expr(inner) => column_ref(inner),
                _ => None,
            }
        }
        Expr::Cast {
            expr, data_type, ..
        } if kumosql_sql::printer::data_type_to_sql(data_type).eq_ignore_ascii_case("DATE") => {
            column_ref(expr)
        }
        _ => None,
    }
}

type Bound = (Option<String>, String, DayRange);

/// The range a conjunct puts on one column, when it is a comparison with literal days.
fn conjunct_bound(e: &Expr) -> Option<Bound> {
    match e.unnested() {
        Expr::BinaryOp { left, op, right } => {
            let (col, (first, last), flipped) = match (column_ref(left), literal_days(right)) {
                (Some(c), Some(d)) => (c, d, false),
                _ => match (column_ref(right), literal_days(left)) {
                    (Some(c), Some(d)) => (c, d, true),
                    _ => return None,
                },
            };
            let op = match (op, flipped) {
                (BinaryOperator::Lt, true) => BinaryOperator::Gt,
                (BinaryOperator::LtEq, true) => BinaryOperator::GtEq,
                (BinaryOperator::Gt, true) => BinaryOperator::Lt,
                (BinaryOperator::GtEq, true) => BinaryOperator::LtEq,
                (op, _) => *op,
            };
            let range = match op {
                BinaryOperator::Eq => DayRange {
                    lo: Some(first),
                    hi: Some(last),
                },
                BinaryOperator::Lt | BinaryOperator::LtEq => DayRange {
                    lo: None,
                    hi: Some(last),
                },
                BinaryOperator::Gt | BinaryOperator::GtEq => DayRange {
                    lo: Some(first),
                    hi: None,
                },
                _ => return None,
            };
            Some((col.0, col.1, range))
        }
        Expr::Between {
            expr,
            negated: false,
            low,
            high,
        } => {
            let col = column_ref(expr)?;
            Some((
                col.0,
                col.1,
                DayRange {
                    lo: Some(literal_days(low)?.0),
                    hi: Some(literal_days(high)?.1),
                },
            ))
        }
        Expr::InList {
            expr,
            list,
            negated: false,
        } if !list.is_empty() => {
            let col = column_ref(expr)?;
            let days: Option<Vec<(i32, i32)>> = list.iter().map(literal_days).collect();
            Some((col.0, col.1, any_of(&days?)))
        }
        _ => None,
    }
}

/// `(table, label)` of each table of a `FROM` item. A path to an array of an earlier item has the
/// empty table name. `others` counts what is neither (a derived table).
fn factor_tables(factor: &TableFactor, out: &mut Vec<(String, String)>, others: &mut usize) {
    match factor {
        TableFactor::Table { name, alias, .. } => {
            let table = name
                .0
                .iter()
                .map(|p| p.value.clone())
                .collect::<Vec<_>>()
                .join(".");
            let label = alias
                .as_ref()
                .map(|a| a.value.to_lowercase())
                .or_else(|| name.0.last().map(|p| p.value.to_lowercase()))
                .unwrap_or_default();
            // `FROM orders o, o.items i` reads an array of the row `o`, not a table
            let first = name.0.first().map(|p| p.value.to_lowercase());
            let array = name.0.len() > 1 && out.iter().any(|(_, l)| Some(l) == first.as_ref());
            out.push((if array { String::new() } else { table }, label));
        }
        TableFactor::NestedJoin { table, .. } => from_tables(table, out, others),
        // its elements come from a row that is read already. A column that is a table's partition
        // column cannot also be a field of an element: the query would be ambiguous.
        TableFactor::Unnest { .. } => {}
        _ => *others += 1,
    }
}

fn from_tables(item: &TableWithJoins, out: &mut Vec<(String, String)>, others: &mut usize) {
    factor_tables(&item.relation, out, others);
    for join in &item.joins {
        factor_tables(&join.relation, out, others);
    }
}

/// Every table a query reads (not CTEs), once per read, with the day bounds its `WHERE` puts on
/// the table's columns. A bound applies to a table when the column is qualified with the table's
/// alias or name, or unqualified in a `FROM` that holds only that table and arrays of its rows.
/// `None` when the query does not parse.
pub fn query_reads(sql: &str) -> Option<Vec<QueryRead>> {
    let query = kumosql_sql::parse_query(sql).ok()?;
    let mut reads = Vec::new();
    for site in select_sites(&query) {
        let select = site.select;
        let mut tables = Vec::new();
        let mut others = 0;
        for item in &select.from {
            from_tables(item, &mut tables, &mut others);
        }
        tables.retain(|(table, _)| !table.is_empty());
        let single = tables.len() == 1 && others == 0;
        let conjuncts = split_and_opt(select.where_clause.as_ref());
        let bounds: Vec<Bound> = conjuncts.into_iter().filter_map(conjunct_bound).collect();
        for (table, label) in tables {
            if !table.contains('.') && site.visible_ctes.contains(&table.to_lowercase()) {
                continue;
            }
            let mut mine: BTreeMap<String, DayRange> = BTreeMap::new();
            for (qualifier, column, range) in &bounds {
                let applies = match qualifier {
                    Some(q) => *q == label,
                    None => single,
                };
                if applies {
                    let entry = mine.entry(column.clone()).or_default();
                    *entry = entry.intersect(*range);
                }
            }
            reads.push(QueryRead {
                table,
                bounds: mine,
            });
        }
    }
    Some(reads)
}

// ================================================================================ pruning

/// The days a partition id covers: `YYYY`, `YYYYMM`, `YYYYMMDD` or `YYYYMMDDHH`. `None` for ids
/// that are not dates (integer ranges, `__NULL__`, `__UNPARTITIONED__`).
fn partition_days(id: &str) -> Option<(i32, i32)> {
    if !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let num = |a: usize, b: usize| id.get(a..b)?.parse::<u32>().ok();
    let ymd = |y: i32, m: u32, d: u32| chrono::NaiveDate::from_ymd_opt(y, m, d);
    let days = |d: chrono::NaiveDate| chrono::Datelike::num_days_from_ce(&d);
    match id.len() {
        4 => {
            let y = num(0, 4)? as i32;
            Some((days(ymd(y, 1, 1)?), days(ymd(y, 12, 31)?)))
        }
        6 => {
            let (y, m) = (num(0, 4)? as i32, num(4, 6)?);
            let first = ymd(y, m, 1)?;
            let next = if m == 12 {
                ymd(y + 1, 1, 1)?
            } else {
                ymd(y, m + 1, 1)?
            };
            Some((days(first), days(next) - 1))
        }
        8 | 10 => {
            let d = days(ymd(num(0, 4)? as i32, num(4, 6)?, num(6, 8)?)?);
            Some((d, d))
        }
        _ => None,
    }
}

/// The range of the partitioning column among `bounds`, with the column that carried it.
fn partition_range(
    stats: &TableStats,
    hint: Option<&str>,
    bounds: &BTreeMap<String, DayRange>,
) -> Option<DayRange> {
    let mut candidates: Vec<String> = Vec::new();
    if let Some(c) = stats.partition_column.as_deref().or(hint) {
        candidates.push(c.to_lowercase());
    }
    if stats.partition_column.is_none() && (hint.is_none() || stats.ingestion_time) {
        candidates.push("_partitiondate".into());
        candidates.push("_partitiontime".into());
    }
    candidates
        .iter()
        .filter_map(|c| bounds.get(c).copied())
        .reduce(DayRange::intersect)
}

/// The bytes of one read of a table. `Err` names the missing input.
pub fn prune(
    table: &str,
    stats: &TableStats,
    hint: Option<&str>,
    bounds: &BTreeMap<String, DayRange>,
) -> Result<ReadCost, String> {
    let total = stats.bytes.or_else(|| {
        let known: Option<Vec<u64>> = stats.partitions.iter().map(|p| p.bytes).collect();
        known
            .filter(|v| !v.is_empty())
            .map(|v| v.iter().fold(0u64, |a, b| a.saturating_add(*b)))
    });
    let Some(total) = total else {
        return Err(format!(
            "bytes of {table}: its statistics have no byte count (add TABLE_STORAGE or bq show output)"
        ));
    };
    let mut read = ReadCost {
        table: table.to_string(),
        bytes: Some(total),
        partitions: None,
        note: "whole table: upper bound, columns read are not subtracted".into(),
    };
    let clustered = stats.clustering.iter().any(|c| bounds.contains_key(c));
    let range = partition_range(stats, hint, bounds);
    match range {
        Some(range) if !stats.partitions.is_empty() => {
            let all_bytes = stats.partitions.iter().all(|p| p.bytes.is_some());
            if all_bytes {
                let mut sum = 0u64;
                let mut matched = 0usize;
                for p in &stats.partitions {
                    let hit = match partition_days(&p.id) {
                        Some((lo, hi)) => range.overlaps(lo, hi),
                        // not a date partition (`__NULL__`, `__UNPARTITIONED__`, an integer
                        // range): kept, never assumed away
                        None => true,
                    };
                    if hit {
                        matched += 1;
                        sum = sum.saturating_add(p.bytes.unwrap_or(0));
                    }
                }
                read.bytes = Some(sum);
                read.partitions = Some(PartitionsUsed {
                    matched,
                    total: stats.partitions.len(),
                });
                read.note = "partitions matching the filter on the partition column".into();
            } else {
                read.note = "whole table: some partitions have no byte count".into();
            }
        }
        Some(_) => {
            read.note =
                "whole table: the query filters the partition column, but no partition-level statistics were given (PARTITIONS export)".into();
        }
        None if !stats.partitions.is_empty() => {
            read.note = "whole table: no literal date bounds on the partition column".into();
        }
        None => {}
    }
    if clustered {
        read.note
            .push_str("; a filter on a clustering column is not counted as a reduction");
    }
    Ok(read)
}

// ================================================================================ context

/// Everything an estimate reads: statistics, dry runs, rates and partition hints.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CostContext {
    pub stats: CostStats,
    pub dry_runs: DryRuns,
    pub rates: CostRates,
    /// Table name to its partitioning column, from the project's own models (`partitionBy`).
    pub partition_hints: BTreeMap<String, String>,
}

/// The column a `partitionBy` expression partitions on: `DATE(ts)` and `DATE_TRUNC(d, MONTH)`
/// partition on `ts` and `d`.
pub fn partition_column_of(expr: &str) -> Option<String> {
    let text = expr.trim();
    let inner = match text.find('(') {
        Some(open) if text.ends_with(')') => &text[open + 1..text.len() - 1],
        _ => text,
    };
    let first = inner.split(',').next()?.trim().trim_matches('`');
    let ok = !first.is_empty() && first.chars().all(|c| c.is_alphanumeric() || c == '_');
    ok.then(|| first.to_lowercase())
}

impl CostContext {
    pub fn new(stats: CostStats, dry_runs: DryRuns, rates: CostRates) -> Self {
        CostContext {
            stats,
            dry_runs,
            rates,
            partition_hints: BTreeMap::new(),
        }
    }

    /// Whether any input at all was given.
    pub fn is_empty(&self) -> bool {
        self.stats.is_empty() && self.dry_runs.is_empty() && self.rates.is_empty()
    }

    fn hint(&self, table: &str) -> Option<&str> {
        let key = normalize_name(table);
        self.partition_hints
            .get(&key)
            .or_else(|| {
                self.partition_hints
                    .iter()
                    .find(|(k, _)| k.ends_with(&format!(".{key}")))
                    .map(|(_, v)| v)
            })
            .map(String::as_str)
    }

    /// Average bytes per row of a table, when its statistics give both.
    pub fn avg_row_bytes(&self, table: &str) -> Option<f64> {
        let stats = self.stats.get(table)?;
        match (stats.bytes, stats.rows) {
            (Some(b), Some(r)) if r > 0 => Some(b as f64 / r as f64),
            _ => None,
        }
    }

    /// The bytes of reading `table` once with the day bounds `bounds`.
    pub fn read_cost(
        &self,
        table: &str,
        bounds: &BTreeMap<String, DayRange>,
    ) -> Result<ReadCost, String> {
        let Some(stats) = self.stats.get(table) else {
            return Err(format!(
                "table statistics for {table}: pass a stats export (bq show --format=json, INFORMATION_SCHEMA.TABLE_STORAGE or PARTITIONS)"
            ));
        };
        prune(table, stats, self.hint(table), bounds)
    }

    /// Slot time and money from bytes and the rates; each missing input is named.
    pub fn priced(&self, bytes: Field<u64>, reads: Vec<ReadCost>) -> CostEstimate {
        let rates = &self.rates;
        let (slot_ms, slot_basis) = match (&bytes, rates.slot_ms_per_gb) {
            (Field::Value { value, .. }, Some(rate)) => (
                Field::Value {
                    value: (*value as f64 / GIB * rate).round() as u64,
                    source: Source::Estimate,
                    basis: format!("bytes / 2^30 * slot_ms_per_gb ({rate})"),
                },
                true,
            ),
            _ => (
                Field::missing(missing_both(
                    &bytes,
                    rates.slot_ms_per_gb.is_none(),
                    "slot_ms_per_gb",
                )),
                false,
            ),
        };
        let money = if let (Field::Value { value, .. }, Some(rate)) = (&bytes, rates.usd_per_tb) {
            Field::Value {
                value: round_half_away(*value as f64 / TIB * rate, 6),
                source: Source::Estimate,
                basis: format!("bytes / 2^40 * usd_per_tb ({rate})"),
            }
        } else if let (Field::Value { value, .. }, Some(rate), true) =
            (&slot_ms, rates.usd_per_slot_hour, slot_basis)
        {
            Field::Value {
                value: round_half_away(*value as f64 / MS_PER_HOUR * rate, 6),
                source: Source::Estimate,
                basis: format!("slot_ms / 3600000 * usd_per_slot_hour ({rate})"),
            }
        } else {
            let mut what: Vec<String> = Vec::new();
            if let Field::Missing { missing } = &bytes {
                what.push(missing.clone());
            }
            if rates.usd_per_tb.is_none() {
                if rates.usd_per_slot_hour.is_none() {
                    what.push(rate_hint("usd_per_tb or usd_per_slot_hour"));
                } else if let Field::Missing { missing } = &slot_ms {
                    what.push(missing.clone());
                }
            }
            what.dedup();
            Field::missing(what.join("; "))
        };
        CostEstimate {
            bytes,
            slot_ms,
            money,
            reads,
        }
    }

    /// Partition columns of the models of `pipeline` (their `partitionBy`), for reads of those
    /// tables whose statistics do not name the column.
    pub fn with_partition_hints(mut self, pipeline: &kumosql_pipeline::Pipeline) -> Self {
        for model in pipeline.models.values() {
            if let Some(column) = model.partition_by.as_deref().and_then(partition_column_of) {
                self.partition_hints
                    .insert(normalize_name(&model.key()), column);
            }
        }
        self
    }

    /// The cost of every model of `pipeline`, by model key, using the pipeline's own partition
    /// columns for reads of its tables.
    pub fn model_costs(&self, pipeline: &kumosql_pipeline::Pipeline) -> Vec<ModelCost> {
        let ctx = self.clone().with_partition_hints(pipeline);
        let mut out: Vec<ModelCost> = pipeline
            .models
            .iter()
            .map(|(key, model)| ModelCost {
                model: key.clone(),
                cost: ctx.estimate_model(model),
            })
            .collect();
        out.sort_by(|a, b| a.model.cmp(&b.model));
        out
    }

    /// The cost of running a model's query.
    pub fn estimate_model(&self, model: &kumosql_pipeline::Model) -> CostEstimate {
        if !model.is_query() {
            return CostEstimate::unavailable(
                "a query model: operations and declarations have no single query to price",
            );
        }
        self.estimate_query(&model.key(), &model.sql)
    }

    /// The cost of a query (`key` names the action for the dry-run file).
    pub fn estimate_query(&self, key: &str, sql: &str) -> CostEstimate {
        if let Some(bytes) = self.dry_runs.lookup(key, sql) {
            return self.priced(
                Field::Value {
                    value: bytes,
                    source: Source::DryRun,
                    basis: "bytes from the dry-run file".into(),
                },
                Vec::new(),
            );
        }
        let Some(reads) = query_reads(sql) else {
            return CostEstimate::unavailable(
                "a query that parses: the SQL could not be read, so its tables are unknown (or give a dry-run file entry for it)",
            );
        };
        self.estimate_reads(&reads)
    }

    /// The cost of reading `reads`.
    pub fn estimate_reads(&self, reads: &[QueryRead]) -> CostEstimate {
        if reads.is_empty() {
            return self.priced(
                Field::Value {
                    value: 0,
                    source: Source::Estimate,
                    basis: "the query reads no table".into(),
                },
                Vec::new(),
            );
        }
        let mut costs = Vec::new();
        let mut missing: BTreeSet<String> = BTreeSet::new();
        for read in reads {
            match self.read_cost(&read.table, &read.bounds) {
                Ok(cost) => costs.push(cost),
                Err(what) => {
                    missing.insert(what);
                }
            }
        }
        if !missing.is_empty() {
            let what = missing.into_iter().collect::<Vec<_>>().join("; ");
            let mut estimate = self.priced(Field::missing(what), costs);
            estimate.reads.sort_by(|a, b| a.table.cmp(&b.table));
            return estimate;
        }
        let total = costs
            .iter()
            .fold(0u64, |a, c| a.saturating_add(c.bytes.unwrap_or(0)));
        let pruned = costs.iter().filter(|c| c.partitions.is_some()).count();
        let basis = if pruned > 0 {
            format!(
                "sum over {} table read(s) from statistics, {pruned} pruned by partition; upper bound",
                costs.len()
            )
        } else {
            format!(
                "sum over {} table read(s) from statistics; upper bound",
                costs.len()
            )
        };
        costs.sort_by(|a, b| a.table.cmp(&b.table));
        self.priced(
            Field::Value {
                value: total,
                source: Source::Stats,
                basis,
            },
            costs,
        )
    }
}

/// The sum of byte figures. One missing part makes the sum missing and names every missing
/// input; parts of one source keep it, a mix of sources is an `estimate`.
pub fn sum_bytes(parts: &[Field<u64>], what: &str) -> Field<u64> {
    let mut missing: BTreeSet<&str> = BTreeSet::new();
    let mut sources: BTreeSet<Source> = BTreeSet::new();
    let mut total = 0u64;
    for part in parts {
        match part {
            Field::Value { value, source, .. } => {
                total = total.saturating_add(*value);
                sources.insert(*source);
            }
            Field::Missing { missing: m } => {
                missing.insert(m);
            }
        }
    }
    if !missing.is_empty() {
        return Field::missing(missing.into_iter().collect::<Vec<_>>().join("; "));
    }
    let source = match (sources.len(), sources.iter().next()) {
        (1, Some(s)) => *s,
        (0, _) => Source::Estimate,
        _ => Source::Estimate,
    };
    Field::Value {
        value: total,
        source,
        basis: what.to_string(),
    }
}

fn rate_hint(rate: &str) -> String {
    format!("rate {rate}: set cost_rates in kumosql.yaml or pass the flag")
}

fn missing_both(bytes: &Field<u64>, rate_missing: bool, rate: &str) -> String {
    let mut parts = Vec::new();
    if let Field::Missing { missing } = bytes {
        parts.push(missing.clone());
    }
    if rate_missing {
        parts.push(rate_hint(rate));
    }
    parts.join("; ")
}

/// Fill in `Default` for a context built only from rates.
impl From<CostRates> for CostContext {
    fn from(rates: CostRates) -> Self {
        CostContext {
            rates,
            ..CostContext::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BQ_SHOW: &str = r#"{"tableReference":{"projectId":"acme","datasetId":"shop","tableId":"orders"},
        "numBytes":"2147483648","numRows":"1000","timePartitioning":{"type":"DAY","field":"order_date"},
        "clustering":{"fields":["customer_id"]}}"#;

    fn ctx(parts: &[&str]) -> CostContext {
        let mut stats = CostStats::default();
        for p in parts {
            stats.merge(CostStats::parse(p, "t.json").unwrap());
        }
        CostContext::new(stats, DryRuns::default(), CostRates::default())
    }

    #[test]
    fn bq_show_output() {
        let stats = CostStats::parse(BQ_SHOW, "orders.json").unwrap();
        let t = stats.get("shop.orders").unwrap();
        assert_eq!(t.bytes, Some(2147483648));
        assert_eq!(t.rows, Some(1000));
        assert_eq!(t.partition_column.as_deref(), Some("order_date"));
        assert_eq!(t.clustering, ["customer_id"]);
        assert!(stats.get("acme.shop.orders").is_some());
        assert!(stats.get("orders").is_some());
    }

    #[test]
    fn a_view_has_no_size() {
        for (kind, bytes) in [
            (r#""type":"VIEW""#, None),
            (r#""table_type":"EXTERNAL""#, None),
            (r#""type":"TABLE""#, Some(0)),
        ] {
            let text = format!(r#"[{{"table_name":"shop.t",{kind},"numBytes":"0"}}]"#);
            let stats = CostStats::parse(&text, "t.json").unwrap();
            assert_eq!(stats.get("shop.t").unwrap().bytes, bytes, "{kind}");
        }
    }

    #[test]
    fn a_deleted_table_gives_no_size() {
        let csv = "table_schema,table_name,deleted,total_logical_bytes\nshop,orders,false,500\nshop,orders,true,0\nshop,old,true,70\n";
        let stats = CostStats::parse(csv, "x").unwrap();
        assert_eq!(stats.get("shop.orders").unwrap().bytes, Some(500));
        assert!(stats.get("shop.old").is_none());
    }

    #[test]
    fn a_time_zone_moves_the_day() {
        let day = parse_days("2026-01-02").unwrap().0;
        for (text, lo, hi) in [
            ("2026-01-02T23:00:00Z", 0, 0),
            ("2026-01-02 23:00:00 UTC", 0, 0),
            ("2026-01-02 23:00:00", 0, 0),
            ("2026-01-02 23:00:00-08", 1, 1),
            ("2026-01-02 01:00:00-08:00", 0, 0),
            ("2026-01-02 01:00:00+05:30", -1, -1),
            ("2026-01-02 01:00:00 Asia/Tokyo", -1, 1),
        ] {
            assert_eq!(parse_days(text), Some((day + lo, day + hi)), "{text}");
        }
        let range = |op: &str| day_range(op, &["2026-01-02 23:00:00-08".to_string()]).unwrap();
        assert_eq!(range("<").hi, Some(day + 1));
        assert_eq!(range(">=").lo, Some(day + 1));
    }

    #[test]
    fn arrays_of_a_row_are_no_tables() {
        for from in [
            "shop.orders o, o.items i",
            "shop.orders o CROSS JOIN o.items AS i",
            "shop.orders o, UNNEST(o.items) i",
            "shop.orders o LEFT JOIN UNNEST(items) i",
        ] {
            let sql = format!("SELECT * FROM {from} WHERE order_date = DATE '2026-01-02'");
            let reads = query_reads(&sql).unwrap();
            assert_eq!(reads.len(), 1, "{from}: {reads:?}");
            assert_eq!(reads[0].table, "shop.orders");
            assert!(reads[0].bounds.contains_key("order_date"), "{from}");
        }
        let two = query_reads("SELECT * FROM a.t o, b.t p WHERE d = DATE '2026-01-02'").unwrap();
        assert!(two.len() == 2 && two.iter().all(|r| r.bounds.is_empty()));
    }

    #[test]
    fn table_storage_csv_json_array_and_lines() {
        let csv = "table_schema,table_name,total_rows,total_logical_bytes\nshop,orders,10,500\nshop,items,20,700\n";
        let json = r#"[{"table_schema":"shop","table_name":"orders","total_rows":"10","total_logical_bytes":"500"},
                      {"table_schema":"shop","table_name":"items","total_rows":"20","total_logical_bytes":"700"}]"#;
        let lines = "{\"table_schema\":\"shop\",\"table_name\":\"orders\",\"total_rows\":10,\"total_logical_bytes\":500}\n{\"table_schema\":\"shop\",\"table_name\":\"items\",\"total_rows\":20,\"total_logical_bytes\":700}\n";
        for text in [csv, json, lines] {
            let stats = CostStats::parse(text, "x").unwrap();
            assert_eq!(stats.get("shop.orders").unwrap().bytes, Some(500));
            assert_eq!(stats.get("shop.items").unwrap().rows, Some(20));
        }
    }

    #[test]
    fn tables_export_with_active_and_long_term_bytes() {
        let csv = "table_schema,table_name,active_logical_bytes,long_term_logical_bytes\nshop,orders,100,50\n";
        assert_eq!(
            CostStats::parse(csv, "x")
                .unwrap()
                .get("orders")
                .unwrap()
                .bytes,
            Some(150)
        );
    }

    #[test]
    fn key_profiles_in_rows_and_map_form() {
        let csv = "table_name,column_name,approx_count_distinct\nshop.orders,customer_id,900\n";
        let map = r#"{"shop.orders": {"customer_id": 900}}"#;
        for text in [csv, map] {
            let stats = CostStats::parse(text, "x").unwrap();
            assert_eq!(
                stats.get("shop.orders").unwrap().distinct["customer_id"],
                900
            );
        }
    }

    #[test]
    fn unusable_stats_are_an_error_without_contents() {
        let e = CostStats::parse("{\"hello\": \"secret\"}", "s.json").unwrap_err();
        assert!(e.0.contains("s.json") && !e.0.contains("secret"), "{e}");
        assert!(CostStats::parse("", "s.json").is_err());
    }

    #[test]
    fn dry_run_by_key_hash_rows_and_map() {
        let sql = "SELECT 1  FROM shop.orders";
        let hash = sql_hash("SELECT 1 FROM shop.orders");
        let rows = "key,bytes\nshop.orders,111\n".to_string();
        let by_hash = format!("[{{\"sql_hash\":\"{hash}\",\"bytes\":\"222\"}}]");
        let map = r#"{"shop.orders": 333}"#;
        assert_eq!(
            DryRuns::parse(&rows, "d").unwrap().lookup("orders", sql),
            Some(111)
        );
        assert_eq!(
            DryRuns::parse(&by_hash, "d").unwrap().lookup("other", sql),
            Some(222)
        );
        assert_eq!(
            DryRuns::parse(map, "d").unwrap().lookup("shop.orders", sql),
            Some(333)
        );
        assert_eq!(
            DryRuns::parse(map, "d").unwrap().lookup("shop.items", sql),
            None
        );
    }

    #[test]
    fn query_bytes_come_from_stats_and_rates_price_them() {
        let mut c = ctx(&[BQ_SHOW]);
        c.rates = CostRates {
            slot_ms_per_gb: Some(1000.0),
            usd_per_tb: Some(6.25),
            usd_per_slot_hour: None,
        };
        let e = c.estimate_query("shop.report", "SELECT * FROM `acme.shop.orders`");
        assert_eq!(e.bytes.value(), Some(2147483648));
        assert_eq!(e.bytes.source(), Some(Source::Stats));
        assert_eq!(e.slot_ms.value(), Some(2000));
        assert_eq!(e.slot_ms.source(), Some(Source::Estimate));
        assert_eq!(e.money.value(), Some(0.012207));
    }

    #[test]
    fn money_from_slot_hours_when_no_per_tb_rate() {
        let mut c = ctx(&[BQ_SHOW]);
        c.rates = CostRates {
            slot_ms_per_gb: Some(1_800_000.0),
            usd_per_tb: None,
            usd_per_slot_hour: Some(0.04),
        };
        let e = c.estimate_query("m", "SELECT * FROM shop.orders");
        // 2 GiB * 1.8M ms/GB = 3.6M ms = 1 slot hour
        assert_eq!(e.slot_ms.value(), Some(3_600_000));
        assert_eq!(e.money.value(), Some(0.04));
    }

    #[test]
    fn dry_run_replaces_the_estimate_from_stats() {
        let mut c = ctx(&[BQ_SHOW]);
        c.dry_runs = DryRuns::parse("{\"shop.report\": 1000}", "d").unwrap();
        let e = c.estimate_query("shop.report", "SELECT * FROM shop.orders");
        assert_eq!(e.bytes.value(), Some(1000));
        assert_eq!(e.bytes.source(), Some(Source::DryRun));
    }

    const PARTITIONS: &str = "table_name,partition_id,total_rows,total_logical_bytes\n\
        orders,20240101,10,100\norders,20240102,10,200\norders,20240103,10,400\norders,__NULL__,1,1000\n";

    #[test]
    fn a_partition_filter_counts_matching_partitions_only() {
        let c = ctx(&[BQ_SHOW, PARTITIONS]);
        let e = c.estimate_query(
            "m",
            "SELECT * FROM shop.orders WHERE order_date BETWEEN '2024-01-02' AND '2024-01-03'",
        );
        // 200 + 400 + the __NULL__ partition, which is never assumed away
        assert_eq!(e.bytes.value(), Some(1600));
        assert_eq!(
            e.reads[0].partitions,
            Some(PartitionsUsed {
                matched: 3,
                total: 4
            })
        );
        let one = c.estimate_query(
            "m",
            "SELECT * FROM shop.orders AS o WHERE o.order_date = DATE '2024-01-01'",
        );
        assert_eq!(one.bytes.value(), Some(1100));
        let range = c.estimate_query(
            "m",
            "SELECT * FROM shop.orders WHERE '2024-01-03' <= order_date AND DATE(order_date) < TIMESTAMP '2024-02-01 10:00:00'",
        );
        assert_eq!(range.bytes.value(), Some(1400));
    }

    #[test]
    fn without_a_literal_bound_or_partition_stats_the_whole_table_counts() {
        let c = ctx(&[BQ_SHOW, PARTITIONS]);
        let none = c.estimate_query(
            "m",
            "SELECT * FROM shop.orders WHERE order_date >= CURRENT_DATE()",
        );
        assert_eq!(none.bytes.value(), Some(2147483648));
        let c = ctx(&[BQ_SHOW]);
        let whole = c.estimate_query(
            "m",
            "SELECT * FROM shop.orders WHERE order_date = '2024-01-01'",
        );
        assert_eq!(whole.bytes.value(), Some(2147483648));
        assert!(whole.reads[0]
            .note
            .contains("no partition-level statistics"));
    }

    #[test]
    fn a_clustering_filter_claims_no_reduction() {
        let c = ctx(&[BQ_SHOW]);
        let e = c.estimate_query("m", "SELECT * FROM shop.orders WHERE customer_id = 1");
        assert_eq!(e.bytes.value(), Some(2147483648));
        // a numeric filter is not a day bound, so the clustering column alone changes nothing
        let ds = DayRange {
            lo: Some(1),
            hi: Some(1),
        };
        let mut bounds = BTreeMap::new();
        bounds.insert("customer_id".to_string(), ds);
        let read = c.read_cost("shop.orders", &bounds).unwrap();
        assert_eq!(read.bytes, Some(2147483648));
        assert!(read.note.contains("clustering"));
    }

    #[test]
    fn cte_reads_are_not_table_reads_and_each_read_counts() {
        let c = ctx(&[BQ_SHOW]);
        let e = c.estimate_query(
            "m",
            "WITH o AS (SELECT * FROM shop.orders) SELECT * FROM o JOIN shop.orders AS x ON o.id = x.id",
        );
        assert_eq!(e.bytes.value(), Some(2 * 2147483648));
        assert_eq!(e.reads.len(), 2);
    }

    #[test]
    fn missing_inputs_are_named() {
        let c = ctx(&[BQ_SHOW]);
        let e = c.estimate_query("m", "SELECT * FROM shop.items");
        assert!(e.bytes.missing_input().unwrap().contains("shop.items"));
        assert!(e
            .slot_ms
            .missing_input()
            .unwrap()
            .contains("slot_ms_per_gb"));
        assert!(e.money.missing_input().unwrap().contains("usd_per_tb"));
        let priced = c.estimate_query("m", "SELECT * FROM shop.orders");
        assert!(priced.bytes.value().is_some());
        assert!(priced
            .slot_ms
            .missing_input()
            .unwrap()
            .contains("slot_ms_per_gb"));
        assert!(!priced
            .slot_ms
            .missing_input()
            .unwrap()
            .contains("shop.orders"));
        let none = CostContext::default().estimate_query("m", "SELECT * FROM shop.orders");
        assert!(none
            .bytes
            .missing_input()
            .unwrap()
            .contains("table statistics"));
        let json = serde_json::to_value(&none).unwrap();
        assert!(json["bytes"]["missing"].is_string());
    }

    #[test]
    fn partition_expressions_name_their_column() {
        assert_eq!(
            partition_column_of("DATE(created_at)").as_deref(),
            Some("created_at")
        );
        assert_eq!(
            partition_column_of("order_date").as_deref(),
            Some("order_date")
        );
        assert_eq!(
            partition_column_of("DATE_TRUNC(d, MONTH)").as_deref(),
            Some("d")
        );
        assert_eq!(partition_column_of("a + b"), None);
    }

    #[test]
    fn rates_must_be_finite_and_not_negative() {
        let bad = CostRates {
            usd_per_tb: Some(-1.0),
            ..CostRates::default()
        };
        assert!(bad.validate().unwrap_err().contains("usd_per_tb"));
        assert!(CostRates::default().validate().is_ok());
    }
}

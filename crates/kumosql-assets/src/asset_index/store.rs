//! The one file behind the asset index: its records, canonical table names, and lookups.
//!
//! Everything the index knows lives in one JSON file, written whole and atomically (a temporary
//! file beside it, flushed, then renamed over it), with a versioned schema and every collection in
//! a deterministic order, so two ingests of the same sources write the same bytes. A writer
//! ([`super::ingest`]) opens it with [`AssetIndex::open`]; every answer opens it with
//! [`AssetIndex::open_read_only`], so an agent-facing server can never change it. The records:
//!
//! * `meta`: `schema_version`, `created_at`, `principal_storage` (`raw` or `hashed`) and `salt`
//!   (random, for the pseudonyms shown to agents; never shown).
//! * `sources`: one per ingested source: its kind, location, the options to read it again
//!   ([`super::ingest::refresh`]), its default warehouse project, when it was first and last read,
//!   and the coverage gaps found while reading it.
//! * `assets`: one per warehouse table, keyed by its canonical name (lower case
//!   `project.dataset.table`; fewer parts when the source did not say).
//! * `definitions`: which file defines (builds or declares) a table: model kind, path, model name,
//!   declared owner, tags, and when the file last changed in git (date, short commit, author name).
//! * `columns`: columns per table with the origin of the fact (`parsed` or `declared`).
//! * `edges`: who reads or writes a table, with the evidence: `origin` (`declared`, `parsed` or
//!   `observed`), `first_seen`, `last_seen`, `confidence` and `count`.
//! * `jobs` and `job_refs`: observed job history (query text is never stored, only a hash of it).
//! * `files` and `refs`: the text files of each code source and every place a known table is named
//!   in them, with exact character offsets of each name part ([`super::references`]).
//! * `gaps`: what could not be seen, per source and scope (`project:P`, `table:K`, `file:F`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDate, NaiveDateTime, SecondsFormat, TimeZone, Utc};
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const SCHEMA_VERSION: u32 = 1;
pub const FORMAT: &str = "kumosql-asset-index";

/// The index file cannot be opened or is not an asset index; the message says why.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct AssetIndexError(pub String);

fn err<T>(message: impl Into<String>) -> Result<T, AssetIndexError> {
    Err(AssetIndexError(message.into()))
}

// ------------------------------------------------------------------------------------------- times

/// Now, in UTC, to the second, as `2026-11-28T10:00:00Z`.
pub fn now_iso() -> String {
    iso(&Utc::now())
}

/// A time as `2026-11-28T10:00:00Z` (no fraction of a second).
pub fn iso(value: &DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn epoch(number: f64) -> Option<DateTime<Utc>> {
    if !number.is_finite() {
        return None;
    }
    let seconds = if number > 1e11 {
        number / 1000.0
    } else {
        number
    };
    let whole = seconds.floor();
    let nanos = ((seconds - whole) * 1e9).round().clamp(0.0, 999_999_999.0) as u32;
    Utc.timestamp_opt(whole as i64, nanos).single()
}

/// A timestamp (ISO text, epoch seconds or milliseconds) in UTC, or `None`.
pub fn parse_time_text(text: &str) -> Option<DateTime<Utc>> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if text
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-'))
        && text.chars().next().is_some_and(|c| c.is_ascii_digit())
        && !text.contains('-')
    {
        if let Ok(number) = text.parse::<f64>() {
            return epoch(number);
        }
    }
    // BigQuery CSV exports write "2026-11-20 10:00:00.123000 UTC"
    let mut text = text.to_string();
    for suffix in [" UTC", "UTC", "Z", "z"] {
        if let Some(rest) = text.strip_suffix(suffix) {
            text = format!("{}+00:00", rest.trim_end());
            break;
        }
    }
    let spaced = text.replacen(' ', "T", 1);
    if let Ok(found) = DateTime::parse_from_rfc3339(&spaced) {
        return Some(found.with_timezone(&Utc));
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f%:z",
        "%Y-%m-%dT%H:%M%:z",
        "%Y-%m-%dT%H:%M:%S%.f%z",
    ] {
        if let Ok(found) = DateTime::parse_from_str(&spaced, format) {
            return Some(found.with_timezone(&Utc));
        }
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M",
    ] {
        if let Ok(found) = NaiveDateTime::parse_from_str(&spaced, format) {
            return Some(Utc.from_utc_datetime(&found));
        }
    }
    if let Ok(day) = NaiveDate::parse_from_str(&text, "%Y-%m-%d") {
        return Some(Utc.from_utc_datetime(&day.and_hms_opt(0, 0, 0)?));
    }
    None
}

/// [`parse_time_text`] for a JSON value: a string, or a number of epoch seconds or milliseconds.
pub fn parse_time(value: &Value) -> Option<DateTime<Utc>> {
    match value {
        Value::Number(n) => epoch(n.as_f64()?),
        Value::String(s) => parse_time_text(s),
        _ => None,
    }
}

// ---------------------------------------------------------------------------- canonical table names

/// A warehouse table as the index keys it: `key` is lower case, `name` keeps the spelling it was
/// first seen with.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TableName {
    pub key: String,
    pub name: String,
    pub project: String,
    pub dataset: String,
    pub table: String,
    pub partial: bool,
    /// `table` or `wildcard`.
    pub kind: String,
    pub folded_shard: bool,
}

impl TableName {
    /// The parts that are known.
    pub fn parts(&self) -> Vec<String> {
        [&self.project, &self.dataset, &self.table]
            .iter()
            .filter(|p| !p.is_empty())
            .map(|p| p.to_string())
            .collect()
    }
}

/// Options of [`table_name_with`].
#[derive(Debug, Clone, Default)]
pub struct NameOptions<'a> {
    pub default_project: &'a str,
    pub default_dataset: &'a str,
    /// A date-sharded name (`events_20260101`) becomes its wildcard (`events_*`).
    pub fold_shards: bool,
}

fn reference_parts(reference: &Value) -> Option<Vec<String>> {
    match reference {
        Value::Object(map) => {
            let map = match map.get("tableReference") {
                Some(Value::Object(nested)) => nested,
                _ => map,
            };
            let text = |v: &Value| match v {
                Value::String(s) => s.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            };
            for keys in [
                ["projectId", "datasetId", "tableId"],
                ["project_id", "dataset_id", "table_id"],
                ["database", "schema", "name"],
            ] {
                if keys.iter().all(|k| map.contains_key(*k)) {
                    let parts: Vec<String> = keys
                        .iter()
                        .map(|k| text(&map[*k]))
                        .filter(|p| !p.is_empty())
                        .collect();
                    return (!parts.is_empty()).then_some(parts);
                }
            }
            None
        }
        Value::String(s) => text_parts(s),
        _ => None,
    }
}

fn text_parts(text: &str) -> Option<Vec<String>> {
    let mut text = text.trim().trim_matches(';').trim();
    if text.is_empty() {
        return None;
    }
    if text.len() >= 2 && text.starts_with('`') && text.ends_with('`') {
        text = &text[1..text.len() - 1];
    }
    let mut parts: Vec<String> = text
        .split('.')
        .map(|p| p.trim().trim_matches('`').to_string())
        .collect();
    if parts.len() == 2 && parts[0].contains(':') {
        let (project, dataset) = parts[0].split_once(':').expect("contains a colon");
        parts = vec![project.to_string(), dataset.to_string(), parts[1].clone()];
    }
    let parts: Vec<String> = parts.into_iter().filter(|p| !p.is_empty()).collect();
    (!parts.is_empty()).then_some(parts)
}

fn is_shard(table: &str) -> Option<String> {
    // "events_20260101" -> "events_"
    if table.len() < 10 || !table.is_char_boundary(table.len() - 8) {
        return None;
    }
    let (base, digits) = table.split_at(table.len() - 8);
    (digits.chars().all(|c| c.is_ascii_digit()) && base.ends_with('_') && base.len() >= 2)
        .then(|| base.to_string())
}

/// The canonical name of a table reference (a string such as `` `p.d.t` `` or `p:d.t`, or an API
/// table reference object), or `None` for one that is no table anyone reads by name: system views
/// (`INFORMATION_SCHEMA`), temporary and anonymous results (a dataset starting with `_`), and
/// anything that does not read as a table name. Partition and snapshot decorators are dropped.
pub fn table_name_with(reference: &Value, options: &NameOptions) -> Option<TableName> {
    let mut parts = reference_parts(reference)?;
    if parts.len() == 1 && !options.default_dataset.is_empty() {
        parts = if options.default_project.is_empty() {
            vec![options.default_dataset.to_string(), parts[0].clone()]
        } else {
            vec![
                options.default_project.to_string(),
                options.default_dataset.to_string(),
                parts[0].clone(),
            ]
        };
    } else if parts.len() == 2 && !options.default_project.is_empty() {
        parts.insert(0, options.default_project.to_string());
    }
    if let Some(last) = parts.last_mut() {
        for marker in ['$', '@'] {
            if let Some(position) = last.find(marker).filter(|&p| p > 0) {
                last.truncate(position);
                break;
            }
        }
    }
    if parts
        .iter()
        .any(|p| p.eq_ignore_ascii_case("INFORMATION_SCHEMA"))
    {
        return None;
    }
    let mut kind = if parts.iter().any(|p| p.contains('*')) {
        "wildcard"
    } else {
        "table"
    };
    let mut parts: Vec<String> = parts
        .into_iter()
        .map(|p| p.trim().trim_matches('`').to_string())
        .collect();
    if parts.iter().any(|p| p.is_empty()) || parts.len() > 3 {
        return None;
    }
    if parts.len() >= 2 && parts[parts.len() - 2].starts_with('_') {
        return None;
    }
    if parts.len() == 1 && parts[0].starts_with('_') {
        return None;
    }
    let mut folded_shard = false;
    if options.fold_shards && kind == "table" {
        if let Some(base) = is_shard(parts.last().expect("not empty")) {
            *parts.last_mut().expect("not empty") = format!("{base}*");
            kind = "wildcard";
            folded_shard = true;
        }
    }
    let mut padded = vec![String::new(); 3 - parts.len()];
    padded.extend(parts.iter().cloned());
    let name = parts.join(".");
    Some(TableName {
        key: name.to_lowercase(),
        name,
        project: padded[0].clone(),
        dataset: padded[1].clone(),
        table: padded[2].clone(),
        partial: parts.len() < 3,
        kind: kind.into(),
        folded_shard,
    })
}

/// [`table_name_with`] for text, with no defaults.
pub fn table_name(reference: &str) -> Option<TableName> {
    table_name_with(
        &Value::String(reference.to_string()),
        &NameOptions::default(),
    )
}

/// The project part of a canonical key, or `""` when the key has fewer than three parts.
pub fn project_of(key: &str) -> String {
    let parts: Vec<&str> = key.split('.').collect();
    if parts.len() == 3 {
        parts[0].to_string()
    } else {
        String::new()
    }
}

// ------------------------------------------------------------------------------------------ records

/// A record with a natural key: what makes two records the same one.
pub trait Keyed {
    type Key: Ord + Clone;
    fn key(&self) -> Self::Key;
}

/// A map of records stored as a list of its values (in key order), keys rebuilt on load.
mod as_values {
    use super::Keyed;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;

    pub fn serialize<S: Serializer, V: Keyed + Serialize>(
        map: &BTreeMap<V::Key, V>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(map.values())
    }

    pub fn deserialize<'de, D: Deserializer<'de>, V: Keyed + Deserialize<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<V::Key, V>, D::Error> {
        let rows: Vec<V> = Vec::deserialize(deserializer)?;
        Ok(rows.into_iter().map(|row| (row.key(), row)).collect())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Meta {
    pub schema_version: u32,
    pub created_at: String,
    pub principal_storage: String,
    pub salt: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceRow {
    pub id: String,
    pub kind: String,
    pub location: String,
    pub options: Map<String, Value>,
    pub project: String,
    pub first_ingested: String,
    pub last_ingested: String,
    pub status: String,
    pub summary: Map<String, Value>,
}

impl SourceRow {
    /// In-memory sources carry labels, never filesystem locations.
    pub(crate) fn is_in_memory(&self) -> bool {
        self.location.starts_with("memory:")
    }
}

impl Keyed for SourceRow {
    type Key = String;
    fn key(&self) -> String {
        self.id.clone()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetRow {
    pub key: String,
    pub name: String,
    pub project: String,
    pub dataset: String,
    pub table_name: String,
    pub partial: bool,
    pub kind: String,
}

impl Keyed for AssetRow {
    type Key = String;
    fn key(&self) -> String {
        self.key.clone()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DefinitionRow {
    pub asset: String,
    pub source: String,
    pub kind: String,
    pub path: String,
    pub model: String,
    pub owner: String,
    pub owner_origin: String,
    pub tags: Vec<String>,
    pub last_changed: Option<String>,
    pub last_commit: Option<String>,
    pub last_author: Option<String>,
}

impl Keyed for DefinitionRow {
    type Key = (String, String, String, String);
    fn key(&self) -> Self::Key {
        (
            self.asset.clone(),
            self.source.clone(),
            self.path.clone(),
            self.kind.clone(),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ColumnRow {
    pub asset: String,
    pub column_name: String,
    pub column_folded: String,
    pub source: String,
    pub origin: String,
    pub path: String,
    pub data_type: String,
    pub description: String,
    pub role: String,
    pub from_columns: Vec<String>,
}

impl Keyed for ColumnRow {
    type Key = (String, String, String, String);
    fn key(&self) -> Self::Key {
        (
            self.asset.clone(),
            self.column_folded.clone(),
            self.source.clone(),
            self.origin.clone(),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct EdgeRow {
    /// `reads` or `writes`.
    pub relation: String,
    pub asset: String,
    pub actor_kind: String,
    pub actor: String,
    pub actor_project: String,
    /// `declared`, `parsed` or `observed`.
    pub origin: String,
    pub source: String,
    pub path: String,
    pub first_seen: String,
    pub last_seen: String,
    /// `high`, `medium` or `low`.
    pub confidence: String,
    pub count: u64,
    pub detail: Map<String, Value>,
}

/// relation, asset, actor kind, actor, actor project, origin, source.
pub type EdgeKey = (String, String, String, String, String, String, String);

impl Keyed for EdgeRow {
    type Key = EdgeKey;
    fn key(&self) -> EdgeKey {
        (
            self.relation.clone(),
            self.asset.clone(),
            self.actor_kind.clone(),
            self.actor.clone(),
            self.actor_project.clone(),
            self.origin.clone(),
            self.source.clone(),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct JobRow {
    pub job_key: String,
    pub source: String,
    pub project: String,
    pub principal: String,
    pub principal_kind: String,
    pub created: Option<String>,
    pub ended: Option<String>,
    pub statement_type: String,
    pub job_type: String,
    pub destination: String,
    pub query_hash: String,
    pub failed: bool,
    /// `job` (the warehouse listed the tables), `parsed_text` (read from the query) or `none`.
    pub refs_from: String,
}

impl Keyed for JobRow {
    type Key = String;
    fn key(&self) -> String {
        self.job_key.clone()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct JobRef {
    pub job_key: String,
    pub asset: String,
    /// `read`, `write` or `define` (a view definition).
    pub role: String,
}

impl Keyed for JobRef {
    type Key = (String, String, String);
    fn key(&self) -> Self::Key {
        (self.job_key.clone(), self.asset.clone(), self.role.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRow {
    pub source: String,
    pub path: String,
    pub size: u64,
    pub sha256: String,
    pub file_kind: String,
    pub generated: bool,
    pub scanned: bool,
}

impl Keyed for FileRow {
    type Key = (String, String);
    fn key(&self) -> Self::Key {
        (self.source.clone(), self.path.clone())
    }
}

/// One place a known table is named (see [`super::references::Reference`]), with its source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefRow {
    pub asset: String,
    pub source: String,
    pub path: String,
    pub line: usize,
    pub col: usize,
    pub end_col: usize,
    /// Character offset in the file's text; `-1` for a workbook relation.
    pub offset: i64,
    pub length: usize,
    pub text: String,
    /// `[role, start, end]` character offsets of each name part.
    pub parts: Vec<(String, usize, usize)>,
    pub kind: String,
    pub form: String,
    pub file_kind: String,
    pub generated: bool,
    pub file_sha256: String,
    pub context: String,
    pub ambiguity: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GapRow {
    pub source: String,
    pub scope: String,
    pub what: String,
    pub reason: String,
}

impl Keyed for GapRow {
    type Key = (String, String, String);
    fn key(&self) -> Self::Key {
        (self.source.clone(), self.scope.clone(), self.what.clone())
    }
}

/// Everything the index file holds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IndexData {
    pub format: String,
    pub meta: Meta,
    #[serde(with = "as_values")]
    pub sources: BTreeMap<String, SourceRow>,
    #[serde(with = "as_values")]
    pub assets: BTreeMap<String, AssetRow>,
    #[serde(with = "as_values")]
    pub definitions: BTreeMap<(String, String, String, String), DefinitionRow>,
    #[serde(with = "as_values")]
    pub columns: BTreeMap<(String, String, String, String), ColumnRow>,
    #[serde(with = "as_values")]
    pub edges: BTreeMap<EdgeKey, EdgeRow>,
    #[serde(with = "as_values")]
    pub jobs: BTreeMap<String, JobRow>,
    #[serde(with = "as_values")]
    pub job_refs: BTreeMap<(String, String, String), JobRef>,
    #[serde(with = "as_values")]
    pub files: BTreeMap<(String, String), FileRow>,
    pub refs: Vec<RefRow>,
    #[serde(with = "as_values")]
    pub gaps: BTreeMap<(String, String, String), GapRow>,
}

impl IndexData {
    fn new(hash_principals: bool) -> Self {
        let salt: [u8; 16] = rand::thread_rng().gen();
        IndexData {
            format: FORMAT.into(),
            meta: Meta {
                schema_version: SCHEMA_VERSION,
                created_at: now_iso(),
                principal_storage: if hash_principals { "hashed" } else { "raw" }.into(),
                salt: hex::encode(salt),
            },
            sources: BTreeMap::new(),
            assets: BTreeMap::new(),
            definitions: BTreeMap::new(),
            columns: BTreeMap::new(),
            edges: BTreeMap::new(),
            jobs: BTreeMap::new(),
            job_refs: BTreeMap::new(),
            files: BTreeMap::new(),
            refs: Vec::new(),
            gaps: BTreeMap::new(),
        }
    }
}

fn confidence_rank(confidence: &str) -> u8 {
    match confidence {
        "high" => 2,
        "medium" => 1,
        _ => 0,
    }
}

/// The stronger of two confidences.
pub fn best_confidence(a: &str, b: &str) -> String {
    if confidence_rank(a) >= confidence_rank(b) {
        a.to_string()
    } else {
        b.to_string()
    }
}

/// One open index. Use [`AssetIndex::open`] (read-write, creates the file),
/// [`AssetIndex::open_read_only`] or [`AssetIndex::in_memory`].
#[derive(Debug, Clone)]
pub struct AssetIndex {
    pub data: IndexData,
    pub path: Option<PathBuf>,
    pub read_only: bool,
}

fn load(path: &Path) -> Result<IndexData, AssetIndexError> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let bytes = kumosql_core::fs_paths::read(path)
        .map_err(|e| AssetIndexError(format!("{name} cannot be read ({e})")))?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| {
        AssetIndexError(format!(
            "{name} is not an asset index (not JSON); nothing was written to it"
        ))
    })?;
    if value.get("format").and_then(Value::as_str) != Some(FORMAT) {
        return err(format!(
            "{name} is a file but not an asset index; nothing was written to it"
        ));
    }
    let version = value
        .get("meta")
        .and_then(|m| m.get("schema_version"))
        .and_then(Value::as_u64);
    if version != Some(u64::from(SCHEMA_VERSION)) {
        return err(format!(
            "{name} was written by another version of the asset index; rebuild it (remove it and ingest again)"
        ));
    }
    serde_json::from_value(value)
        .map_err(|e| AssetIndexError(format!("{name} is not a readable asset index ({e})")))
}

impl AssetIndex {
    /// Open `path` for writing, creating it (and its folder) when missing.
    ///
    /// `hash_principals` decides how a *new* index stores principals; an existing index keeps the
    /// choice it was made with, and asking for the other one is an error rather than a silent mix.
    pub fn open(
        path: impl AsRef<Path>,
        hash_principals: Option<bool>,
    ) -> Result<AssetIndex, AssetIndexError> {
        let path = path.as_ref();
        if path.exists() {
            let data = load(path)?;
            if let Some(hashed) = hash_principals {
                if (data.meta.principal_storage == "hashed") != hashed {
                    return err(format!(
                        "this index stores principals {}; it cannot also store them {} (start a new index file for that)",
                        data.meta.principal_storage,
                        if hashed { "hashed" } else { "raw" }
                    ));
                }
            }
            return Ok(AssetIndex {
                data,
                path: Some(path.to_path_buf()),
                read_only: false,
            });
        }
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            kumosql_core::fs_paths::create_dir_all(parent).map_err(|e| {
                AssetIndexError(format!(
                    "{} cannot be created ({e})",
                    kumosql_core::fs_paths::display_path(parent)
                ))
            })?;
        }
        let index = AssetIndex {
            data: IndexData::new(hash_principals.unwrap_or(false)),
            path: Some(path.to_path_buf()),
            read_only: false,
        };
        index.commit()?;
        Ok(index)
    }

    /// Open an existing index for reading only: nothing done through this object can change the file.
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<AssetIndex, AssetIndexError> {
        let path = path.as_ref();
        if !path.is_file() {
            return err(format!(
                "no asset index at {}; build one through the asset_index::ingest APIs",
                kumosql_core::fs_paths::display_path(path)
            ));
        }
        Ok(AssetIndex {
            data: load(path)?,
            path: Some(path.to_path_buf()),
            read_only: true,
        })
    }

    /// A throwaway index in memory (the agent server builds one from a loaded project).
    pub fn in_memory() -> AssetIndex {
        AssetIndex {
            data: IndexData::new(false),
            path: None,
            read_only: false,
        }
    }

    pub fn meta(&self) -> &Meta {
        &self.data.meta
    }

    pub fn salt(&self) -> &str {
        &self.data.meta.salt
    }

    pub(crate) fn writable(&self) -> Result<(), AssetIndexError> {
        if self.read_only {
            return err("this index was opened read-only");
        }
        Ok(())
    }

    /// Write the index file (atomically). An in-memory index has nothing to write.
    pub fn commit(&self) -> Result<(), AssetIndexError> {
        self.writable()?;
        let Some(path) = &self.path else {
            return Ok(());
        };
        let mut data = self.data.clone();
        data.refs.sort_by(|a, b| {
            (&a.source, &a.path, a.offset, &a.kind, &a.asset)
                .cmp(&(&b.source, &b.path, b.offset, &b.kind, &b.asset))
        });
        let mut text = serde_json::to_string_pretty(&data)
            .map_err(|e| AssetIndexError(format!("the index cannot be written ({e})")))?;
        text.push('\n');
        crate::fsutil::write_atomic(path, text.as_bytes()).map_err(|e| {
            AssetIndexError(format!(
                "{} cannot be written ({e})",
                kumosql_core::fs_paths::display_path(path)
            ))
        })
    }

    // --------------------------------------------------------------------------------- writing

    pub fn add_asset(&mut self, name: &TableName) -> Result<String, AssetIndexError> {
        self.writable()?;
        self.data
            .assets
            .entry(name.key.clone())
            .or_insert_with(|| AssetRow {
                key: name.key.clone(),
                name: name.name.clone(),
                project: name.project.clone(),
                dataset: name.dataset.clone(),
                table_name: name.table.clone(),
                partial: name.partial,
                kind: name.kind.clone(),
            });
        Ok(name.key.clone())
    }

    pub fn upsert_source(
        &mut self,
        id: &str,
        kind: &str,
        location: &str,
        options: Map<String, Value>,
        project: &str,
        when: &str,
    ) -> Result<(), AssetIndexError> {
        self.writable()?;
        let entry = self
            .data
            .sources
            .entry(id.to_string())
            .or_insert_with(|| SourceRow {
                id: id.to_string(),
                kind: kind.to_string(),
                location: location.to_string(),
                options: Map::new(),
                project: project.to_string(),
                first_ingested: when.to_string(),
                last_ingested: when.to_string(),
                status: "ok".into(),
                summary: Map::new(),
            });
        entry.kind = kind.to_string();
        entry.location = location.to_string();
        entry.options = options;
        entry.project = project.to_string();
        entry.last_ingested = when.to_string();
        Ok(())
    }

    pub fn finish_source(
        &mut self,
        id: &str,
        status: &str,
        summary: Map<String, Value>,
    ) -> Result<(), AssetIndexError> {
        self.writable()?;
        if let Some(source) = self.data.sources.get_mut(id) {
            source.status = status.to_string();
            source.summary = summary;
        }
        Ok(())
    }

    /// Remove what a code source said last time, keeping each edge's `first_seen` to carry over.
    ///
    /// Returns `{edge identity (without the source): first_seen}`.
    pub fn clear_code_rows(
        &mut self,
        source: &str,
    ) -> Result<BTreeMap<EdgeKey, String>, AssetIndexError> {
        self.writable()?;
        let kept = self
            .data
            .edges
            .values()
            .filter(|e| e.source == source)
            .map(|e| (e.key(), e.first_seen.clone()))
            .collect();
        self.data.edges.retain(|_, e| e.source != source);
        self.data.definitions.retain(|_, d| d.source != source);
        self.data.columns.retain(|_, c| c.source != source);
        self.data.files.retain(|_, f| f.source != source);
        self.data.refs.retain(|r| r.source != source);
        self.data.gaps.retain(|_, g| g.source != source);
        Ok(kept)
    }

    /// Add an edge, or merge it into the one already there: the earliest first seen, the latest
    /// last seen, the counts added, the strongest confidence.
    pub fn add_edge(&mut self, edge: EdgeRow) -> Result<(), AssetIndexError> {
        self.writable()?;
        match self.data.edges.get_mut(&edge.key()) {
            Some(existing) => {
                if edge.first_seen < existing.first_seen {
                    existing.first_seen = edge.first_seen;
                }
                if edge.last_seen > existing.last_seen {
                    existing.last_seen = edge.last_seen;
                }
                existing.count += edge.count;
                existing.confidence = best_confidence(&existing.confidence, &edge.confidence);
            }
            None => {
                self.data.edges.insert(edge.key(), edge);
            }
        }
        Ok(())
    }

    pub fn add_gap(
        &mut self,
        source: &str,
        scope: &str,
        what: &str,
        reason: &str,
    ) -> Result<(), AssetIndexError> {
        self.writable()?;
        let row = GapRow {
            source: source.to_string(),
            scope: scope.to_string(),
            what: what.to_string(),
            reason: reason.to_string(),
        };
        self.data.gaps.insert(row.key(), row);
        Ok(())
    }

    // --------------------------------------------------------------------------------- reading

    /// The sources, in the order they were first read.
    pub fn sources(&self) -> Vec<&SourceRow> {
        let mut out: Vec<&SourceRow> = self.data.sources.values().collect();
        out.sort_by(|a, b| (&a.first_ingested, &a.id).cmp(&(&b.first_ingested, &b.id)));
        out
    }

    pub fn asset(&self, key: &str) -> Option<&AssetRow> {
        self.data.assets.get(key)
    }

    pub fn is_empty(&self) -> bool {
        self.data.assets.is_empty()
    }

    /// The one table `text` names (`table`, `dataset.table` or the full key, any case), or
    /// `(None, candidates)`. A date shard (`events_20260101`) also finds its folded wildcard.
    pub fn resolve(&self, text: &str) -> (Option<String>, Vec<String>) {
        let raw = text.trim().trim_matches('`').trim();
        if raw.is_empty() {
            return (None, Vec::new());
        }
        let value = Value::String(raw.to_string());
        for fold in [false, true] {
            let options = NameOptions {
                fold_shards: fold,
                ..NameOptions::default()
            };
            if let Some(name) = table_name_with(&value, &options) {
                if self.asset(&name.key).is_some() {
                    return (Some(name.key), Vec::new());
                }
            }
        }
        let folded = raw.to_lowercase().replace('`', "");
        let keys = self.ending_with(raw);
        if keys.len() == 1 {
            return (Some(keys[0].clone()), Vec::new());
        }
        if !keys.is_empty() {
            return (None, keys.into_iter().take(10).collect());
        }
        let everything: Vec<&String> = self.data.assets.keys().collect();
        let mut close = close_matches(&folded, everything.iter().map(|s| s.as_str()), 5, 0.6);
        let tail = folded.rsplit('.').next().unwrap_or(&folded).to_string();
        let mut tails: BTreeMap<String, String> = BTreeMap::new();
        for key in &everything {
            tails.insert(
                key.rsplit('.').next().unwrap_or(key).to_string(),
                key.to_string(),
            );
        }
        for t in close_matches(&tail, tails.keys().map(|s| s.as_str()), 5, 0.7) {
            let key = tails[&t].clone();
            if !close.contains(&key) {
                close.push(key);
            }
        }
        close.truncate(5);
        (None, close)
    }

    /// Keys equal to `text` or ending with `.text` (any case): the tables a partial name may mean.
    pub fn ending_with(&self, text: &str) -> Vec<String> {
        let folded = text
            .trim()
            .trim_matches('`')
            .to_lowercase()
            .replace('`', "");
        if folded.is_empty() {
            return Vec::new();
        }
        let suffix = format!(".{folded}");
        self.data
            .assets
            .keys()
            .filter(|k| **k == folded || k.ends_with(&suffix))
            .cloned()
            .collect()
    }

    /// `key` and the partial names it ends with (`ds.t` for `p.ds.t`), which other sources may have used.
    pub fn aliases(&self, key: &str) -> Vec<String> {
        let parts: Vec<&str> = key.split('.').collect();
        let mut found = vec![key.to_string()];
        for start in 1..parts.len() {
            let shorter = parts[start..].join(".");
            if self.asset(&shorter).is_some() {
                found.push(shorter);
            }
        }
        found
    }

    /// The gaps, all or those of the given scopes, ordered by scope and what.
    pub fn gaps(&self, scopes: &[String]) -> Vec<&GapRow> {
        let wanted: BTreeSet<&String> = scopes.iter().collect();
        let mut out: Vec<&GapRow> = self
            .data
            .gaps
            .values()
            .filter(|g| wanted.is_empty() || wanted.contains(&g.scope))
            .collect();
        out.sort_by(|a, b| (&a.scope, &a.what, &a.source).cmp(&(&b.scope, &b.what, &b.source)));
        out
    }

    /// The gaps in the reference scan (`what = 'references'`), the source-wide ones first: a scan
    /// cut short (`source`), then the overflow counts (`source:...`), then each file, by scope.
    /// A list cut to its first few rows so keeps the gaps that matter most.
    pub fn reference_gaps(&self) -> Vec<&GapRow> {
        fn rank(scope: &str) -> u8 {
            if scope == "source" {
                0
            } else if scope.starts_with("source:") {
                1
            } else {
                2
            }
        }
        let mut out: Vec<&GapRow> = self
            .data
            .gaps
            .values()
            .filter(|g| g.what == "references")
            .collect();
        out.sort_by(|a, b| (rank(&a.scope), &a.scope).cmp(&(rank(&b.scope), &b.scope)));
        out
    }

    /// The edges of a table (any of `keys`) with `relation`.
    pub fn edges_of<'a>(
        &'a self,
        keys: &'a [String],
        relation: &'a str,
    ) -> impl Iterator<Item = &'a EdgeRow> + 'a {
        self.data
            .edges
            .values()
            .filter(move |e| e.relation == relation && keys.contains(&e.asset))
    }
}

/// The ratio of two strings as Python's `difflib.SequenceMatcher(None, a, b).ratio()` computes it
/// (matching blocks found by longest common substrings).
pub fn similarity(a: &str, b: &str) -> f64 {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    fn matches(a: &[char], b: &[char]) -> usize {
        if a.is_empty() || b.is_empty() {
            return 0;
        }
        let mut best = (0, 0, 0);
        let mut previous = vec![0usize; b.len() + 1];
        for (i, ca) in a.iter().enumerate() {
            let mut current = vec![0usize; b.len() + 1];
            for (j, cb) in b.iter().enumerate() {
                if ca == cb {
                    current[j + 1] = previous[j] + 1;
                    if current[j + 1] > best.2 {
                        best = (
                            i + 1 - current[j + 1],
                            j + 1 - current[j + 1],
                            current[j + 1],
                        );
                    }
                }
            }
            previous = current;
        }
        let (i, j, k) = best;
        if k == 0 {
            return 0;
        }
        k + matches(&a[..i], &b[..j]) + matches(&a[i + k..], &b[j + k..])
    }
    2.0 * matches(&a, &b) as f64 / (a.len() + b.len()) as f64
}

/// Python's `difflib.get_close_matches`: the best `n` candidates scoring at least `cutoff`.
pub fn close_matches<'a>(
    word: &str,
    candidates: impl Iterator<Item = &'a str>,
    n: usize,
    cutoff: f64,
) -> Vec<String> {
    let mut scored: Vec<(f64, String)> = candidates
        .map(|c| (similarity(word, c), c.to_string()))
        .filter(|(score, _)| *score >= cutoff)
        .collect();
    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.1.cmp(&a.1))
    });
    scored.into_iter().take(n).map(|(_, c)| c).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_names_fold_case_skip_temporary_results_and_fold_shards() {
        assert_eq!(
            table_name("`Acme-Core.Sales.Orders`").unwrap().key,
            "acme-core.sales.orders"
        );
        assert!(table_name("acme-core._abc123.anon").is_none());
        assert!(table_name("p.ds.INFORMATION_SCHEMA.JOBS").is_none());
        let shard = table_name_with(
            &Value::String("p.ds.events_20260101".into()),
            &NameOptions {
                fold_shards: true,
                ..NameOptions::default()
            },
        )
        .unwrap();
        assert_eq!(shard.key, "p.ds.events_*");
        assert!(shard.folded_shard);
        assert_eq!(
            table_name("p.ds.events_20260101").unwrap().key,
            "p.ds.events_20260101"
        );
        let defaulted = table_name_with(
            &Value::String("ds.t".into()),
            &NameOptions {
                default_project: "p",
                ..NameOptions::default()
            },
        )
        .unwrap();
        assert_eq!(defaulted.key, "p.ds.t");
        assert_eq!(table_name("p:ds.t").unwrap().key, "p.ds.t");
        assert_eq!(table_name("p.ds.t$20260101").unwrap().key, "p.ds.t");
        let api = serde_json::json!({"projectId": "P", "datasetId": "d", "tableId": "t"});
        assert_eq!(
            table_name_with(&api, &NameOptions::default()).unwrap().name,
            "P.d.t"
        );
    }

    #[test]
    fn times_parse_like_the_exports_write_them() {
        let at = |s: &str| parse_time_text(s).map(|t| iso(&t));
        assert_eq!(
            at("2026-11-20 10:00:00.123000 UTC").as_deref(),
            Some("2026-11-20T10:00:00Z")
        );
        assert_eq!(
            at("2026-11-20T10:00:00Z").as_deref(),
            Some("2026-11-20T10:00:00Z")
        );
        assert_eq!(at("2026-09-01").as_deref(), Some("2026-09-01T00:00:00Z"));
        assert_eq!(at("1763632800000").as_deref(), Some("2025-11-20T10:00:00Z"));
        assert_eq!(at("last tuesday"), None);
    }

    #[test]
    fn similarity_matches_difflib() {
        assert!((similarity("abcd", "bcde") - 0.75).abs() < 1e-9);
        assert_eq!(
            close_matches(
                "amount_euro",
                ["amount_eur", "customer_id"].into_iter(),
                5,
                0.7
            ),
            ["amount_eur"]
        );
    }
}

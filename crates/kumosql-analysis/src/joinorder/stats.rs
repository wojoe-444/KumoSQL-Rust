//! Offline statistics for cardinality estimation.
//!
//! Everything an estimator needs at planning time is gathered once, ahead of time, from the data
//! itself (never from query results):
//!
//! * per table: the row count and a uniform row sample (the whole table when small), preceded by
//!   the rows whose unique key is a frequent join value, stored in full;
//! * per join-key domain (columns that are joined to each other, found by union-find over the
//!   join pairs): bins over the key values. The most frequent values get a bin each; the rest are
//!   split into value ranges (or groups of similar frequency) of equal total frequency;
//! * per (table, key column) and bin: the number of rows and of distinct key values.
//!
//! The saved form is gzip-compressed JSON with a version field, the same file the Python
//! implementation writes. [`Statistics::load`] validates its fields, scalar types, domain
//! references and bin sizes before use; pickles and anything else that is not this format are
//! refused and must be collected again. Files written by earlier Rust versions (plain JSON
//! without a version field, see [`super::legacy`]) are converted and validated on load; they
//! are saved in the versioned form from then on.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{Read, Write};

use kumosql_eval::Table;
use rand::seq::SliceRandom;
use rand::SeedableRng;
use serde_json::{Map, Number, Value as Json};

use super::scalar::Scalar;

/// The version field of the saved form.
pub const STATS_VERSION: i64 = 1;

/// The most a statistics file may expand to when read.
const MAX_STATS_BYTES: u64 = 1 << 30;

/// How the values without a bin of their own are grouped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Binning {
    /// Value ranges of equal total frequency.
    #[default]
    Range,
    /// Groups of values that occur about equally often (bins hold keys of similar popularity).
    Degree,
}

impl Binning {
    pub fn as_str(self) -> &'static str {
        match self {
            Binning::Range => "range",
            Binning::Degree => "degree",
        }
    }

    pub fn parse(text: &str) -> Option<Binning> {
        match text {
            "range" => Some(Binning::Range),
            "degree" => Some(Binning::Degree),
            _ => None,
        }
    }
}

/// A join-key domain: the frequent values with a bin each, and how many bins there are in all.
///
/// Estimates use the bins of the stored rows; the grouping of the rarer values is only needed
/// while collecting, so it is not kept.
#[derive(Debug, Clone, PartialEq)]
pub struct Domain {
    pub name: String,
    /// The values with a bin of their own, and their bins.
    pub heavy: Vec<(Scalar, usize)>,
    pub nbins: usize,
    pub binning: Binning,
    index: HashMap<String, usize>,
}

impl Domain {
    pub fn new(
        name: impl Into<String>,
        heavy: Vec<(Scalar, usize)>,
        nbins: usize,
        binning: Binning,
    ) -> Domain {
        let index = heavy.iter().map(|(v, b)| (v.key(), *b)).collect();
        Domain {
            name: name.into(),
            heavy,
            nbins,
            binning,
            index,
        }
    }

    /// The bin of a frequent value (`None` for any other value, and for NULL).
    pub fn heavy_bin(&self, value: &Scalar) -> Option<usize> {
        self.index.get(&value.key()).copied()
    }
}

/// Rows and distinct values per bin of one key column.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyStats {
    pub domain: String,
    /// Rows per bin.
    pub count: Vec<f64>,
    /// Distinct key values per bin.
    pub distinct: Vec<f64>,
    /// Bin of each stored row (`None` for NULL).
    pub sample_bins: Vec<Option<usize>>,
    /// Bins whose rows are all stored.
    pub exact_bins: BTreeSet<usize>,
}

/// Statistics of one table.
#[derive(Debug, Clone, PartialEq)]
pub struct TableStats {
    pub name: String,
    pub rows: u64,
    pub columns: Vec<String>,
    /// Pinned rows first, then a uniform sample of the rest.
    pub sample: Vec<Vec<Scalar>>,
    /// Rows stored because their key is a frequent value.
    pub pinned: usize,
    /// Table rows each uniformly sampled row stands for.
    pub weight: f64,
    pub keys: BTreeMap<String, KeyStats>,
}

impl TableStats {
    /// Whether every row is stored.
    pub fn exact(&self) -> bool {
        self.weight == 1.0
    }

    /// Table rows that stored row `i` stands for.
    pub fn row_weight(&self, i: usize) -> f64 {
        if i < self.pinned {
            1.0
        } else {
            self.weight
        }
    }

    /// The position of a column (case-insensitive).
    pub fn column(&self, name: &str) -> Option<usize> {
        self.columns
            .iter()
            .position(|c| c.eq_ignore_ascii_case(name))
    }
}

/// Everything an estimator needs at planning time.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Statistics {
    pub tables: BTreeMap<String, TableStats>,
    pub domains: BTreeMap<String, Domain>,
}

impl Statistics {
    /// `(table, column)` of every key column to the domain it belongs to.
    pub fn column_domain(&self) -> BTreeMap<(String, String), String> {
        self.tables
            .iter()
            .flat_map(|(t, ts)| {
                ts.keys
                    .iter()
                    .map(move |(c, ks)| ((t.clone(), c.clone()), ks.domain.clone()))
            })
            .collect()
    }

    /// The JSON document of the saved form. `Err` when a stored value is not one statistics can
    /// hold (a non-finite float or decimal).
    pub fn to_json_value(&self) -> Result<Json, String> {
        let mut tables = Map::new();
        for (name, ts) in &self.tables {
            let mut sample = Vec::with_capacity(ts.sample.len());
            for row in &ts.sample {
                let mut obj = Map::new();
                for (column, value) in ts.columns.iter().zip(row) {
                    obj.insert(column.clone(), value.to_json()?);
                }
                sample.push(Json::Object(obj));
            }
            let mut keys = Map::new();
            for (column, ks) in &ts.keys {
                keys.insert(
                    column.clone(),
                    json_object([
                        ("domain", Json::String(ks.domain.clone())),
                        ("count", floats(&ks.count)?),
                        ("distinct", floats(&ks.distinct)?),
                        (
                            "sample_bins",
                            Json::Array(
                                ks.sample_bins
                                    .iter()
                                    .map(|b| Json::Number(b.map_or(-1, |b| b as i64).into()))
                                    .collect(),
                            ),
                        ),
                        (
                            "exact_bins",
                            Json::Array(
                                ks.exact_bins
                                    .iter()
                                    .map(|b| Json::Number((*b as u64).into()))
                                    .collect(),
                            ),
                        ),
                    ]),
                );
            }
            tables.insert(
                name.clone(),
                json_object([
                    ("name", Json::String(ts.name.clone())),
                    ("rows", Json::Number(ts.rows.into())),
                    (
                        "columns",
                        Json::Array(ts.columns.iter().cloned().map(Json::String).collect()),
                    ),
                    ("sample", Json::Array(sample)),
                    ("pinned", Json::Number((ts.pinned as u64).into())),
                    ("weight", float(ts.weight)?),
                    ("keys", Json::Object(keys)),
                ]),
            );
        }
        let mut domains = Map::new();
        for (name, d) in &self.domains {
            let mut heavy = Vec::with_capacity(d.heavy.len());
            for (v, b) in &d.heavy {
                heavy.push(Json::Array(vec![
                    v.to_json()?,
                    Json::Number((*b as u64).into()),
                ]));
            }
            domains.insert(
                name.clone(),
                json_object([
                    ("name", Json::String(d.name.clone())),
                    ("heavy", Json::Array(heavy)),
                    ("nbins", Json::Number((d.nbins as u64).into())),
                    ("binning", Json::String(d.binning.as_str().into())),
                ]),
            );
        }
        let column_domain = self
            .column_domain()
            .into_iter()
            .map(|((t, c), d)| Json::Array(vec![Json::String(t), Json::String(c), Json::String(d)]))
            .collect();
        let data = json_object([
            ("version", Json::Number(STATS_VERSION.into())),
            ("tables", Json::Object(tables)),
            ("domains", Json::Object(domains)),
            ("column_domain", Json::Array(column_domain)),
        ]);
        // A saved file must always be readable by this version.
        Statistics::from_json_value(&data)?;
        Ok(data)
    }

    /// Read and validate the JSON document of the saved form (or of the older Rust form, which
    /// is converted).
    pub fn from_json_value(value: &Json) -> Result<Statistics, String> {
        if super::legacy::is_legacy(value) {
            return super::legacy::from_legacy_json(value);
        }
        let data = fields(value, &["version", "tables", "domains", "column_domain"])?;
        if integer(&data["version"], i64::MIN)? != STATS_VERSION {
            return Err("unsupported statistics version".into());
        }
        let mut domains = BTreeMap::new();
        for (name, raw) in mapping(&data["domains"])? {
            let obj = fields(raw, &["name", "heavy", "nbins", "binning"])?;
            let nbins = integer(&obj["nbins"], 1)? as usize;
            let binning = obj["binning"].as_str().and_then(Binning::parse);
            if obj["name"].as_str() != Some(name.as_str()) || binning.is_none() {
                return Err("invalid statistics domain".into());
            }
            let mut heavy: Vec<(Scalar, usize)> = Vec::new();
            let mut seen = BTreeSet::new();
            for pair in list(&obj["heavy"])? {
                let pair = pair
                    .as_array()
                    .filter(|p| p.len() == 2)
                    .ok_or("invalid statistics heavy value")?;
                let scalar = Scalar::from_json(&pair[0])?;
                let bin = integer(&pair[1], 0)? as usize;
                if scalar.is_null() || bin >= nbins || !seen.insert(scalar.key()) {
                    return Err("invalid statistics heavy bin".into());
                }
                heavy.push((scalar, bin));
            }
            domains.insert(
                name.clone(),
                Domain::new(name.clone(), heavy, nbins, binning.expect("checked")),
            );
        }
        let mut tables = BTreeMap::new();
        for (name, raw) in mapping(&data["tables"])? {
            let obj = fields(
                raw,
                &[
                    "name", "rows", "columns", "sample", "pinned", "weight", "keys",
                ],
            )?;
            let mut columns: Vec<String> = Vec::new();
            for c in list(&obj["columns"])? {
                columns.push(c.as_str().ok_or("invalid statistics columns")?.to_string());
            }
            let distinct: BTreeSet<&String> = columns.iter().collect();
            if obj["name"].as_str() != Some(name.as_str()) || distinct.len() != columns.len() {
                return Err("invalid statistics columns".into());
            }
            let mut sample = Vec::new();
            for row in list(&obj["sample"])? {
                let row = mapping(row)?;
                if row.len() != columns.len() || !columns.iter().all(|c| row.contains_key(c)) {
                    return Err("invalid statistics sample columns".into());
                }
                sample.push(
                    columns
                        .iter()
                        .map(|c| Scalar::from_json(&row[c]))
                        .collect::<Result<Vec<_>, _>>()?,
                );
            }
            let rows = integer(&obj["rows"], 0)? as u64;
            let pinned = integer(&obj["pinned"], 0)? as usize;
            let weight = number(&obj["weight"], 1.0)?;
            if pinned > sample.len() || sample.len() as u64 > rows {
                return Err("invalid statistics sample size".into());
            }
            let mut keys = BTreeMap::new();
            for (column, raw_key) in mapping(&obj["keys"])? {
                let key = fields(
                    raw_key,
                    &["domain", "count", "distinct", "sample_bins", "exact_bins"],
                )?;
                let domain = key["domain"]
                    .as_str()
                    .filter(|d| domains.contains_key(*d))
                    .ok_or("invalid statistics key domain")?;
                if !columns.contains(column) {
                    return Err("invalid statistics key domain".into());
                }
                let nbins = domains[domain].nbins;
                let count = list(&key["count"])?
                    .iter()
                    .map(|v| number(v, 0.0))
                    .collect::<Result<Vec<_>, _>>()?;
                let distinct = list(&key["distinct"])?
                    .iter()
                    .map(|v| number(v, 0.0))
                    .collect::<Result<Vec<_>, _>>()?;
                let bins = list(&key["sample_bins"])?
                    .iter()
                    .map(|v| integer(v, -1))
                    .collect::<Result<Vec<_>, _>>()?;
                let exact = list(&key["exact_bins"])?
                    .iter()
                    .map(|v| integer(v, 0))
                    .collect::<Result<Vec<_>, _>>()?;
                if count.len() != nbins
                    || distinct.len() != nbins
                    || bins.len() != sample.len()
                    || bins.iter().chain(&exact).any(|b| *b >= nbins as i64)
                {
                    return Err("invalid statistics bin shape".into());
                }
                keys.insert(
                    column.clone(),
                    KeyStats {
                        domain: domain.to_string(),
                        count,
                        distinct,
                        sample_bins: bins
                            .iter()
                            .map(|b| (*b >= 0).then_some(*b as usize))
                            .collect(),
                        exact_bins: exact.iter().map(|b| *b as usize).collect(),
                    },
                );
            }
            tables.insert(
                name.clone(),
                TableStats {
                    name: name.clone(),
                    rows,
                    columns,
                    sample,
                    pinned,
                    weight,
                    keys,
                },
            );
        }
        let stats = Statistics { tables, domains };
        let mut declared = BTreeMap::new();
        for entry in list(&data["column_domain"])? {
            let entry = entry
                .as_array()
                .filter(|e| e.len() == 3 && e.iter().all(Json::is_string))
                .ok_or("invalid statistics column domain")?;
            let (t, c, d) = (
                entry[0].as_str().expect("string").to_string(),
                entry[1].as_str().expect("string").to_string(),
                entry[2].as_str().expect("string").to_string(),
            );
            let ok = stats
                .tables
                .get(&t)
                .and_then(|ts| ts.keys.get(&c))
                .is_some_and(|ks| ks.domain == d);
            if !ok || declared.insert((t, c), d).is_some() {
                return Err("invalid statistics column domain reference".into());
            }
        }
        if declared != stats.column_domain() {
            return Err("missing statistics column domain".into());
        }
        Ok(stats)
    }

    /// The saved form as JSON text. Returns an empty string if serialization fails.
    pub fn to_json(&self) -> String {
        self.try_to_json().unwrap_or_default()
    }

    /// The saved form as JSON text, with an error if a value cannot be stored.
    pub fn try_to_json(&self) -> Result<String, String> {
        serde_json::to_string(&self.to_json_value()?).map_err(|e| e.to_string())
    }

    /// Read statistics from JSON text (versioned, or the older Rust form), validating them.
    pub fn from_json(text: &str) -> Result<Statistics, String> {
        let value: Json =
            serde_json::from_str(text).map_err(|e| format!("not a statistics file: {e}"))?;
        Statistics::from_json_value(&value)
    }

    /// The saved form: gzip-compressed JSON.
    pub fn to_gzip(&self) -> Result<Vec<u8>, String> {
        let text = self.try_to_json()?;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder
            .write_all(text.as_bytes())
            .map_err(|e| e.to_string())?;
        encoder.finish().map_err(|e| e.to_string())
    }

    /// Read the saved form: gzip-compressed JSON (plain JSON text is accepted too). Anything
    /// else, pickles included, is refused.
    pub fn from_bytes(bytes: &[u8]) -> Result<Statistics, String> {
        const REGENERATE: &str = "invalid statistics cache; regenerate statistics";
        let text = if bytes.starts_with(&[0x1f, 0x8b]) {
            let mut text = String::new();
            flate2::read::GzDecoder::new(bytes)
                .take(MAX_STATS_BYTES + 1)
                .read_to_string(&mut text)
                .map_err(|e| format!("{REGENERATE} ({e})"))?;
            if text.len() as u64 > MAX_STATS_BYTES {
                return Err(format!("{REGENERATE} (too large)"));
            }
            text
        } else {
            String::from_utf8(bytes.to_vec()).map_err(|_| REGENERATE.to_string())?
        };
        Statistics::from_json(&text).map_err(|e| format!("{REGENERATE} ({e})"))
    }

    /// Write the saved form (gzip-compressed JSON) to `path`.
    pub fn save(&self, path: &std::path::Path) -> std::io::Result<()> {
        let bytes = self
            .to_gzip()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        kumosql_core::fs_paths::write(path, bytes)
    }

    /// Read statistics saved by [`Statistics::save`], by the Python implementation or by an
    /// earlier Rust version.
    pub fn load(path: &std::path::Path) -> Result<Statistics, String> {
        Statistics::from_bytes(&kumosql_core::fs_paths::read(path).map_err(|e| e.to_string())?)
    }
}

/// The saved form as a serde value (the versioned document); deserializing accepts it and the
/// older Rust form.
impl serde::Serialize for Statistics {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let json = self.to_json_value().map_err(serde::ser::Error::custom)?;
        serde::Serialize::serialize(&json, serializer)
    }
}

impl<'de> serde::Deserialize<'de> for Statistics {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Statistics, D::Error> {
        let json = <Json as serde::Deserialize>::deserialize(deserializer)?;
        Statistics::from_json_value(&json).map_err(serde::de::Error::custom)
    }
}

fn json_object<const N: usize>(items: [(&str, Json); N]) -> Json {
    Json::Object(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn float(value: f64) -> Result<Json, String> {
    Number::from_f64(value)
        .map(Json::Number)
        .ok_or_else(|| "invalid statistics number".to_string())
}

fn floats(values: &[f64]) -> Result<Json, String> {
    Ok(Json::Array(
        values
            .iter()
            .map(|v| float(*v))
            .collect::<Result<Vec<_>, _>>()?,
    ))
}

pub(super) fn fields<'a>(value: &'a Json, keys: &[&str]) -> Result<&'a Map<String, Json>, String> {
    match value.as_object() {
        Some(obj) if obj.len() == keys.len() && keys.iter().all(|k| obj.contains_key(*k)) => {
            Ok(obj)
        }
        _ => Err("invalid statistics fields".into()),
    }
}

pub(super) fn mapping(value: &Json) -> Result<&Map<String, Json>, String> {
    value
        .as_object()
        .ok_or_else(|| "invalid statistics mapping".to_string())
}

pub(super) fn integer(value: &Json, minimum: i64) -> Result<i64, String> {
    match value.as_i64() {
        Some(i) if i >= minimum => Ok(i),
        _ => Err("invalid statistics integer".into()),
    }
}

pub(super) fn number(value: &Json, minimum: f64) -> Result<f64, String> {
    match value {
        Json::Number(n) => match n.as_f64() {
            Some(f) if f.is_finite() && f >= minimum => Ok(f),
            _ => Err("invalid statistics number".into()),
        },
        _ => Err("invalid statistics number".into()),
    }
}

pub(super) fn list(value: &Json) -> Result<&Vec<Json>, String> {
    value
        .as_array()
        .ok_or_else(|| "invalid statistics list".to_string())
}

// ------------------------------------------------------------------ collection

/// Join-key domains: columns joined to each other share one, by union-find. The domain is named
/// after its smallest `(table, column)`.
pub fn key_domains(
    pairs: &[((String, String), (String, String))],
) -> BTreeMap<(String, String), String> {
    let mut parent: BTreeMap<(String, String), (String, String)> = BTreeMap::new();
    fn find(
        parent: &mut BTreeMap<(String, String), (String, String)>,
        x: (String, String),
    ) -> (String, String) {
        parent.entry(x.clone()).or_insert_with(|| x.clone());
        let mut current = x;
        loop {
            let p = parent[&current].clone();
            if p == current {
                return current;
            }
            let grand = parent[&p].clone();
            parent.insert(current.clone(), grand);
            current = p;
        }
    }
    for (a, b) in pairs {
        let (ra, rb) = (find(&mut parent, a.clone()), find(&mut parent, b.clone()));
        if ra != rb {
            let (small, big) = if ra < rb { (ra, rb) } else { (rb, ra) };
            parent.insert(big, small);
        }
    }
    let members: Vec<(String, String)> = parent.keys().cloned().collect();
    members
        .into_iter()
        .map(|m| {
            let root = find(&mut parent, m.clone());
            (m, format!("{}.{}", root.0, root.1))
        })
        .collect()
}

/// Table data for [`collect_statistics`]: columns and rows.
pub type TableData = (Vec<String>, Vec<Vec<Scalar>>);

/// The data of an evaluator table, for [`collect_statistics`].
pub fn table_data(table: &Table) -> Result<TableData, String> {
    let columns = table.columns.iter().map(|(n, _)| n.clone()).collect();
    let mut rows = Vec::with_capacity(table.rows.len());
    for row in &table.rows {
        rows.push(
            row.iter()
                .map(Scalar::from_value)
                .collect::<Result<Vec<_>, _>>()?,
        );
    }
    Ok((columns, rows))
}

/// Options of [`collect_statistics_with`] (the Python implementation's collector).
#[derive(Debug, Clone)]
pub struct CollectOptions {
    /// Rows stored per table (the whole table when it is smaller).
    pub sample_rows: usize,
    /// Key values that get a bin each (the most frequent ones).
    pub heavy_bins: usize,
    /// Bins for all other values of a domain.
    pub range_bins: usize,
    pub seed: u64,
    pub binning: Binning,
    /// Store in full the rows of a large table whose unique key is a frequent join value
    /// (see the module documentation).
    pub pin_rows: bool,
}

impl Default for CollectOptions {
    fn default() -> Self {
        CollectOptions {
            sample_rows: 100_000,
            heavy_bins: 2000,
            range_bins: 1000,
            seed: 42,
            binning: Binning::Range,
            pin_rows: true,
        }
    }
}

/// Options of [`collect_statistics`], as they were before the Python-compatible collector:
/// kept so existing struct literals and callers keep compiling and meaning the same.
/// [`CollectOptions`] has the full set.
#[derive(Debug, Clone)]
pub struct StatsOptions {
    /// Rows stored per table (the whole table when it is smaller).
    pub sample_size: usize,
    /// Bins per join-key domain, frequent values included.
    pub nbins: usize,
    /// Frequent key values that get a bin each (at most half of `nbins`).
    pub heavy: usize,
    pub seed: u64,
}

impl Default for StatsOptions {
    fn default() -> Self {
        StatsOptions {
            sample_size: 2000,
            nbins: 32,
            heavy: 8,
            seed: 0,
        }
    }
}

impl StatsOptions {
    /// The same request for the full collector: a uniform sample of `sample_size` rows (no
    /// pinned rows), `min(heavy, nbins / 2)` frequent values and the other bins as ranges.
    pub fn to_collect_options(&self) -> CollectOptions {
        let heavy_bins = self.heavy.min(self.nbins / 2);
        CollectOptions {
            sample_rows: self.sample_size,
            heavy_bins,
            range_bins: self.nbins.saturating_sub(heavy_bins).max(1),
            seed: self.seed,
            binning: Binning::Range,
            pin_rows: false,
        }
    }
}

/// Where a key value falls, while collecting.
struct Binner {
    heavy: HashMap<String, usize>,
    heavy_len: usize,
    nbins: usize,
    mapping: Option<HashMap<String, usize>>,
    bounds: Vec<Scalar>,
}

impl Binner {
    fn bin(&self, value: &Scalar) -> Option<usize> {
        if value.is_null() {
            return None;
        }
        let key = value.key();
        if let Some(b) = self.heavy.get(&key) {
            return Some(*b);
        }
        if let Some(mapping) = &self.mapping {
            return Some(mapping.get(&key).copied().unwrap_or(self.nbins - 1));
        }
        if self.bounds.is_empty() {
            return Some(self.heavy_len);
        }
        let i = self
            .bounds
            .partition_point(|b| b.cmp_order(value) == std::cmp::Ordering::Less);
        Some(self.heavy_len + i.min(self.bounds.len() - 1))
    }
}

/// Gather statistics from the data of `tables`, binning the key columns of `joins` (`(table,
/// column)` pairs that are joined to each other), as [`StatsOptions`] asks: a uniform row
/// sample, frequent values and range bins. Names are matched case-insensitively and stored in
/// lower case. [`collect_statistics_with`] takes the full set of options.
pub fn collect_statistics(
    tables: &BTreeMap<String, TableData>,
    joins: &[((String, String), (String, String))],
    options: &StatsOptions,
) -> Statistics {
    collect_statistics_with(tables, joins, &options.to_collect_options())
}

/// Gather statistics like [`collect_statistics`], with the options of the Python collector.
pub fn collect_statistics_with(
    tables: &BTreeMap<String, TableData>,
    joins: &[((String, String), (String, String))],
    options: &CollectOptions,
) -> Statistics {
    let lower = |(t, c): &(String, String)| (t.to_lowercase(), c.to_lowercase());
    let joins: Vec<((String, String), (String, String))> =
        joins.iter().map(|(a, b)| (lower(a), lower(b))).collect();
    let column_domain = key_domains(&joins);
    // table (lower case) -> (lower-case columns, rows)
    let data: BTreeMap<String, (Vec<String>, &Vec<Vec<Scalar>>)> = tables
        .iter()
        .map(|(name, (columns, rows))| {
            (
                name.to_lowercase(),
                (columns.iter().map(|c| c.to_lowercase()).collect(), rows),
            )
        })
        .collect();
    let mut members: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for (col, dom) in &column_domain {
        members.entry(dom.clone()).or_default().push(col.clone());
    }
    let range_bins = options.range_bins.max(1);

    let mut domains: BTreeMap<String, Domain> = BTreeMap::new();
    let mut binners: BTreeMap<String, Binner> = BTreeMap::new();
    for (dom, cols) in &members {
        let mut freq: BTreeMap<String, (Scalar, u64)> = BTreeMap::new();
        for (t, c) in cols {
            let Some((names, rows)) = data.get(t) else {
                continue;
            };
            let Some(ci) = names.iter().position(|n| n == c) else {
                continue;
            };
            for row in rows.iter() {
                let v = row.get(ci).cloned().unwrap_or(Scalar::Null);
                if !v.is_null() {
                    freq.entry(v.key()).or_insert((v, 0)).1 += 1;
                }
            }
        }
        // by value, as a query ordering by the key returns them
        let mut totals: Vec<(Scalar, u64)> = freq.into_values().collect();
        totals.sort_by(|a, b| a.0.cmp_order(&b.0));
        let mut by_freq: Vec<usize> = (0..totals.len()).collect();
        by_freq.sort_by(|a, b| totals[*b].1.cmp(&totals[*a].1)); // stable: ties keep value order
        by_freq.truncate(options.heavy_bins);
        let heavy: Vec<(Scalar, usize)> = by_freq
            .iter()
            .enumerate()
            .map(|(bin, i)| (totals[*i].0.clone(), bin))
            .collect();
        let heavy_keys: HashMap<String, usize> = heavy.iter().map(|(v, b)| (v.key(), *b)).collect();
        let rest: Vec<&(Scalar, u64)> = totals
            .iter()
            .filter(|(v, _)| !heavy_keys.contains_key(&v.key()))
            .collect();
        let total: u64 = rest.iter().map(|(_, n)| *n).sum();
        let step = total.max(1) as f64 / range_bins as f64;
        let mut bounds: Vec<Scalar> = Vec::new();
        let mut mapping = None;
        let nbins;
        if options.binning == Binning::Degree {
            let mut map = HashMap::new();
            let mut by_degree = rest.clone();
            by_degree.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp_order(&b.0)));
            let (mut acc, mut b) = (0.0f64, 0usize);
            for (v, n) in by_degree {
                map.insert(v.key(), heavy.len() + b);
                acc += *n as f64;
                if acc >= step * (b + 1) as f64 && b + 1 < range_bins {
                    b += 1;
                }
            }
            nbins = heavy.len() + b + 1;
            mapping = Some(map);
        } else {
            let mut acc = 0.0f64;
            for (v, n) in &rest {
                acc += *n as f64;
                if acc >= step * (bounds.len() + 1) as f64 && bounds.len() + 1 < range_bins {
                    bounds.push(v.clone());
                }
            }
            if let Some((last, _)) = rest.last() {
                if bounds.last().is_none_or(|b| b.key() != last.key()) {
                    bounds.push(last.clone());
                }
            }
            nbins = heavy.len() + bounds.len().max(1);
        }
        binners.insert(
            dom.clone(),
            Binner {
                heavy: heavy_keys,
                heavy_len: heavy.len(),
                nbins,
                mapping,
                bounds,
            },
        );
        domains.insert(
            dom.clone(),
            Domain::new(dom.clone(), heavy, nbins, options.binning),
        );
    }

    let mut rng = rand::rngs::StdRng::seed_from_u64(options.seed);
    let mut out = BTreeMap::new();
    for (table, (columns, rows)) in &data {
        let width = columns.len();
        let rows: Vec<Vec<Scalar>> = rows
            .iter()
            .map(|r| {
                let mut r = r.clone();
                r.resize(width, Scalar::Null);
                r
            })
            .collect();
        let key_cols: Vec<&String> = columns
            .iter()
            .filter(|c| column_domain.contains_key(&(table.clone(), (*c).clone())))
            .collect();
        let mut counts: BTreeMap<String, Vec<(Scalar, u64)>> = BTreeMap::new();
        for c in &key_cols {
            let mut freq: BTreeMap<String, (Scalar, u64)> = BTreeMap::new();
            let ci = columns.iter().position(|n| n == *c).expect("key column");
            for row in &rows {
                if !row[ci].is_null() {
                    freq.entry(row[ci].key()).or_insert((row[ci].clone(), 0)).1 += 1;
                }
            }
            counts.insert((*c).clone(), freq.into_values().collect());
        }
        // Rows whose unique key is a frequent join value are stored in full: one such row (say,
        // a very active user) decides a large share of many joins.
        let mut pin: Option<(usize, String)> = None;
        if options.pin_rows && rows.len() > options.sample_rows {
            for c in &key_cols {
                let per = &counts[*c];
                if per.len() == rows.len() && per.iter().all(|(_, n)| *n == 1) {
                    let dom = &domains[&column_domain[&(table.clone(), (*c).clone())]];
                    if !dom.heavy.is_empty() {
                        let ci = columns.iter().position(|n| n == *c).expect("key column");
                        pin = Some((ci, dom.name.clone()));
                    }
                    break;
                }
            }
        }
        let mut pinned: Vec<Vec<Scalar>> = Vec::new();
        let mut rest_rows: Vec<Vec<Scalar>> = Vec::new();
        match &pin {
            Some((ci, dom)) => {
                let binner = &binners[dom];
                for row in rows.iter() {
                    if binner.heavy.contains_key(&row[*ci].key()) {
                        pinned.push(row.clone());
                    } else {
                        rest_rows.push(row.clone());
                    }
                }
            }
            None => rest_rows = rows.clone(),
        }
        let remaining = rows.len() - pinned.len();
        let sampled: Vec<Vec<Scalar>> = if remaining <= options.sample_rows {
            rest_rows
        } else {
            let mut indexes: Vec<usize> = (0..rest_rows.len()).collect();
            indexes.shuffle(&mut rng);
            indexes.truncate(options.sample_rows);
            indexes.sort_unstable();
            indexes.iter().map(|i| rest_rows[*i].clone()).collect()
        };
        let weight = if sampled.is_empty() {
            1.0
        } else {
            remaining as f64 / sampled.len() as f64
        };
        let n_pinned = pinned.len();
        let stored: Vec<Vec<Scalar>> = pinned.into_iter().chain(sampled).collect();
        let mut keys = BTreeMap::new();
        for c in &key_cols {
            let ci = columns.iter().position(|n| n == *c).expect("key column");
            let dom_name = &column_domain[&(table.clone(), (*c).clone())];
            let d = &domains[dom_name];
            let binner = &binners[dom_name];
            let mut count = vec![0.0; d.nbins];
            let mut distinct = vec![0.0; d.nbins];
            for (v, n) in &counts[*c] {
                if let Some(b) = binner.bin(v) {
                    count[b] += *n as f64;
                    distinct[b] += 1.0;
                }
            }
            let exact_bins: BTreeSet<usize> = match &pin {
                Some((pi, _)) if pi == &ci => d.heavy.iter().map(|(_, b)| *b).collect(),
                _ => BTreeSet::new(),
            };
            keys.insert(
                (*c).clone(),
                KeyStats {
                    domain: dom_name.clone(),
                    count,
                    distinct,
                    sample_bins: stored.iter().map(|r| binner.bin(&r[ci])).collect(),
                    exact_bins,
                },
            );
        }
        out.insert(
            table.clone(),
            TableStats {
                name: table.clone(),
                rows: rows.len() as u64,
                columns: columns.clone(),
                sample: stored,
                pinned: n_pinned,
                weight,
                keys,
            },
        );
    }
    Statistics {
        tables: out,
        domains,
    }
}

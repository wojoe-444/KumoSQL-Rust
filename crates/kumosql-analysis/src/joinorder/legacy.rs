//! Statistics files written before the versioned, Python-compatible format: plain JSON (never
//! compressed), no version field, with
//!
//! ```text
//! {"tables":  {name: {"name", "rows", "columns", "sample": [[scalar, ...]], "weight",
//!                     "keys": {column: {"domain", "count", "distinct", "sample_bins"}}}},
//!  "domains": {name: {"name", "heavy": {value key: bin}, "bounds": [scalar], "nbins"}}}
//! ```
//!
//! Scalars are plain JSON (null, boolean, integer, float, string). A frequent value is named by
//! the join key of that version: `n`, `b<true|false>`, `i<integer, zero padded to 20>`,
//! `f<float>` or `s<text>`. The range bounds are only needed while collecting, so conversion
//! checks them and drops them.
//!
//! [`from_legacy_json`] validates everything the versioned reader validates (and the
//! relations between the parts that these files always had) and returns the current
//! [`Statistics`]: no pinned rows, no exact bins, range binning.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value as Json;

use super::stats::{fields, integer, list, mapping, number};
use super::{Binning, Domain, KeyStats, Scalar, Statistics, TableStats};

const ERR_FIELDS: &str = "invalid legacy statistics fields";

/// Whether `value` is the older Rust form: an object of exactly `tables` and `domains`, no
/// version field.
pub(super) fn is_legacy(value: &Json) -> bool {
    value
        .as_object()
        .is_some_and(|o| o.len() == 2 && o.contains_key("tables") && o.contains_key("domains"))
}

/// A plain legacy scalar: null, boolean, integer, finite float or string.
fn scalar(value: &Json) -> Result<Scalar, String> {
    match value {
        Json::Null | Json::Bool(_) | Json::String(_) | Json::Number(_) => Scalar::from_json(value),
        _ => Err("invalid legacy statistics scalar".into()),
    }
}

/// The value a legacy frequent-value key names. Keys must be exactly what that version wrote,
/// so that no two spellings name one value.
fn key_scalar(key: &str) -> Result<Scalar, String> {
    let bad = || "invalid legacy statistics heavy value".to_string();
    let mut chars = key.chars();
    let tag = chars.next().ok_or_else(bad)?;
    let rest = chars.as_str();
    match tag {
        'b' => match rest {
            "true" => Ok(Scalar::Bool(true)),
            "false" => Ok(Scalar::Bool(false)),
            _ => Err(bad()),
        },
        'i' => {
            let i: i64 = rest.parse().map_err(|_| bad())?;
            (format!("{i:020}") == rest)
                .then_some(Scalar::Int(i))
                .ok_or_else(bad)
        }
        'f' => {
            let f: f64 = rest.parse().map_err(|_| bad())?;
            (f.is_finite() && format!("{f}") == rest)
                .then_some(Scalar::Float(f))
                .ok_or_else(bad)
        }
        's' => Ok(Scalar::Str(rest.to_string())),
        _ => Err(bad()),
    }
}

/// Convert and validate a legacy document.
pub(super) fn from_legacy_json(value: &Json) -> Result<Statistics, String> {
    let data = fields(value, &["tables", "domains"])?;
    let mut domains = BTreeMap::new();
    for (name, raw) in mapping(&data["domains"])? {
        let obj = fields(raw, &["name", "heavy", "bounds", "nbins"])
            .map_err(|_| ERR_FIELDS.to_string())?;
        if obj["name"].as_str() != Some(name.as_str()) {
            return Err("invalid legacy statistics domain".into());
        }
        let nbins = integer(&obj["nbins"], 1)? as usize;
        let mut heavy: Vec<(Scalar, usize)> = Vec::new();
        let (mut seen_values, mut seen_bins) = (BTreeSet::new(), BTreeSet::new());
        for (key, bin) in mapping(&obj["heavy"])? {
            let value = key_scalar(key)?;
            let bin = integer(bin, 0)? as usize;
            if bin >= nbins || !seen_values.insert(value.key()) || !seen_bins.insert(bin) {
                return Err("invalid legacy statistics heavy bin".into());
            }
            heavy.push((value, bin));
        }
        heavy.sort_by_key(|(_, bin)| *bin);
        // `nbins` is the frequent values plus one bin per range bound (at least one), and the
        // bounds ascend.
        let mut previous: Option<Scalar> = None;
        let mut bounds = 0usize;
        for bound in list(&obj["bounds"])? {
            let bound = scalar(bound)?;
            if bound.is_null()
                || previous
                    .as_ref()
                    .is_some_and(|p| p.cmp_order(&bound) == std::cmp::Ordering::Greater)
            {
                return Err("invalid legacy statistics bounds".into());
            }
            previous = Some(bound);
            bounds += 1;
        }
        if nbins != heavy.len() + bounds.max(1) {
            return Err("invalid legacy statistics bin count".into());
        }
        domains.insert(
            name.clone(),
            Domain::new(name.clone(), heavy, nbins, Binning::Range),
        );
    }

    let mut tables = BTreeMap::new();
    for (name, raw) in mapping(&data["tables"])? {
        let obj = fields(
            raw,
            &["name", "rows", "columns", "sample", "weight", "keys"],
        )
        .map_err(|_| ERR_FIELDS.to_string())?;
        if obj["name"].as_str() != Some(name.as_str()) {
            return Err("invalid legacy statistics columns".into());
        }
        // Names are stored in lower case, as the current collector does.
        let table = name.to_lowercase();
        let mut columns: Vec<String> = Vec::new();
        for c in list(&obj["columns"])? {
            columns.push(
                c.as_str()
                    .ok_or("invalid legacy statistics columns")?
                    .to_lowercase(),
            );
        }
        let distinct_columns: BTreeSet<&String> = columns.iter().collect();
        if distinct_columns.len() != columns.len() {
            return Err("invalid legacy statistics columns".into());
        }
        let mut sample: Vec<Vec<Scalar>> = Vec::new();
        for row in list(&obj["sample"])? {
            let mut row = list(row)?
                .iter()
                .map(scalar)
                .collect::<Result<Vec<_>, _>>()?;
            row.resize(columns.len(), Scalar::Null);
            sample.push(row);
        }
        let rows = integer(&obj["rows"], 0)? as u64;
        let weight = number(&obj["weight"], 1.0)?;
        let stored = sample.len() as u64;
        // A table is stored whole (weight 1) or as a uniform sample that its weight scales
        // back to the table's size.
        let consistent = if weight == 1.0 {
            stored == rows
        } else {
            stored < rows && (weight * stored as f64 - rows as f64).abs() <= 1e-6 * rows as f64
        };
        if !consistent {
            return Err("invalid legacy statistics sample size".into());
        }
        let mut keys = BTreeMap::new();
        for (column, raw_key) in mapping(&obj["keys"])? {
            let key = fields(raw_key, &["domain", "count", "distinct", "sample_bins"])
                .map_err(|_| ERR_FIELDS.to_string())?;
            let column = column.to_lowercase();
            let domain = key["domain"]
                .as_str()
                .filter(|d| domains.contains_key(*d))
                .ok_or("invalid legacy statistics key domain")?;
            if !columns.contains(&column) || keys.contains_key(&column) {
                return Err("invalid legacy statistics key domain".into());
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
            let bins = list(&key["sample_bins"])?;
            if count.len() != nbins
                || distinct.len() != nbins
                || bins.len() != sample.len()
                || count.iter().zip(&distinct).any(|(c, d)| d > c)
            {
                return Err("invalid legacy statistics bin shape".into());
            }
            let ci = columns.iter().position(|c| *c == column).expect("checked");
            let mut sample_bins = Vec::with_capacity(bins.len());
            for (bin, row) in bins.iter().zip(&sample) {
                // A NULL key has no bin; any other value has one of the domain's bins.
                let bin = match bin {
                    Json::Null => None,
                    other => Some(integer(other, 0)? as usize),
                };
                if bin.is_some_and(|b| b >= nbins) || bin.is_none() != row[ci].is_null() {
                    return Err("invalid legacy statistics bin shape".into());
                }
                sample_bins.push(bin);
            }
            keys.insert(
                column,
                KeyStats {
                    domain: domain.to_string(),
                    count,
                    distinct,
                    sample_bins,
                    exact_bins: BTreeSet::new(),
                },
            );
        }
        let stats = TableStats {
            name: table.clone(),
            rows,
            columns,
            sample,
            pinned: 0,
            weight,
            keys,
        };
        if tables.insert(table, stats).is_some() {
            return Err("invalid legacy statistics columns".into());
        }
    }
    Ok(Statistics { tables, domains })
}

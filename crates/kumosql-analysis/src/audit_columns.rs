//! Propose audit columns (load timestamps) from two snapshots or comparisons; never apply them.
//!
//! A column such as `_loaded_at`, `ingested_at` or `etl_updated_at` is rewritten every time a
//! table is rebuilt, so every comparison of two builds reports it as different even when the data
//! is the same. KumoSQL's comparisons take such columns by name: `ignore_columns` in
//! [`crate::fingerprint::plan_output_comparison`] (`--ignore-column` on `compare-outputs`) and
//! `--ignore` on `reconcile`. This module proposes the names. It never adds them to a comparison:
//! every proposal says `"applied": false` and leaves the next run to the person who reads it.
//!
//! Between two snapshots of the same rows, a timestamp-like column is proposed when it changed on
//! every row while every other column stayed equal. One pair of snapshots gives a `low`
//! confidence proposal; `high` needs two consecutive pairs (three snapshots, or two comparison
//! runs) that both propose it ([`confirm`]).
//!
//! How much the evidence shows depends on where it comes from:
//!
//! * `rows` ([`propose_from_rows`]): two snapshots keyed by row. The rule is checked row by row.
//! * `checksums` ([`propose_from_comparison`]): a `compare-outputs` comparison, or two fingerprint
//!   snapshots joined by [`crate::fingerprint::join_snapshots`]. Only per-column checksums are
//!   known, so "changed on every row" cannot be checked: the column's checksum changed, the row
//!   counts are equal and every other column's checksum matched.
//! * `counts` ([`propose_from_reconcile`]): a `reconcile` run. The column differs on nearly every
//!   key on both sides (`share`, 95% by default), and the other compared columns' differences,
//!   added up, touch at most the remaining 5% of those keys.
//!
//! "Timestamp-like" is the column's type when it is known (`TIMESTAMP`, `DATETIME`, or a `DATE`
//! whose name says it is a load date), its values otherwise (every one an ISO date or timestamp),
//! and its name when there are neither (`*_at`, `*_ts`, `*_time`, `loaded`...). A column of any
//! other known type is never proposed.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value as Json};

pub const DEFAULT_SHARE: f64 = 0.95;
pub const MIN_ROWS: usize = 2;
/// The whole-row checksum's column name in fingerprint results ([`crate::fingerprint::ROW`]).
pub const ROW: &str = "*";
pub const SURFACES: [&str; 3] = ["python", "compare-outputs", "reconcile"];

/// One row of a snapshot: column name to value.
pub type Row = BTreeMap<String, Json>;
/// A snapshot: row key (the key values as JSON text, see [`rows_by_key`]) to the row.
pub type Rows = BTreeMap<String, Row>;

fn time_name() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(^|_)(at|ts|time|timestamp|datetime|dttm)$|^(created|updated|modified|loaded|ingested|inserted|refreshed|synced)$")
            .expect("regex")
    })
}

fn load_word() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(^_)|(^|_)(etl|elt|dw|dwh|load|loaded|ingest|ingested|ingestion|insert|inserted|refresh|refreshed|processed|sync|synced|batch|audit|extracted|sdc|dbt|airbyte|fivetran)(_|$)")
            .expect("regex")
    })
}

fn temporal_text(value: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\d{4}-\d{2}-\d{2}([ T]\d{2}:\d{2}(:\d{2}(\.\d+)?)?)?( ?(Z|UTC|[+-]\d{2}(:?\d{2})?))?$")
            .expect("regex")
    })
    .is_match(value.trim())
}

/// Whether a column can be a load timestamp: by its type when known, else its values, else its
/// name.
///
/// Values come as JSON: a value is temporal when it is an ISO date or timestamp string (JSON has
/// no date type, so this is the closest a snapshot can say).
pub fn timestamp_like(name: &str, type_name: &str, values: &[&Json]) -> bool {
    let kind = type_name.trim().to_uppercase();
    if !kind.is_empty() {
        if kind.starts_with("TIMESTAMP") || kind.starts_with("DATETIME") {
            return true;
        }
        return kind == "DATE" && load_word().is_match(&name.to_lowercase());
    }
    let seen: Vec<&&Json> = values.iter().filter(|v| !v.is_null()).collect();
    if !seen.is_empty() {
        return seen.iter().all(|v| v.as_str().is_some_and(temporal_text));
    }
    time_name().is_match(&name.to_lowercase())
}

/// How to skip `columns` on one surface. Text for a person to apply; nothing calls it.
pub fn suggestion(columns: &[&str], surface: &str) -> Result<String, String> {
    match surface {
        "compare-outputs" => Ok(columns
            .iter()
            .map(|c| format!("--ignore-column {c}"))
            .collect::<Vec<_>>()
            .join(" ")),
        "reconcile" => Ok(format!("--ignore {}", columns.join(","))),
        "python" => Ok(format!(
            "ignore_columns=[{}]",
            columns
                .iter()
                .map(|c| format!("\"{c}\""))
                .collect::<Vec<_>>()
                .join(", ")
        )),
        _ => Err(format!("surface must be one of {}", SURFACES.join(", "))),
    }
}

/// One proposed audit column. `applied` is always false: a proposal changes no comparison.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditCandidate {
    pub column: String,
    /// `low`: one pair of snapshots; `high`: two consecutive pairs agree.
    pub confidence: String,
    /// `rows`, `checksums` or `counts`.
    pub evidence: String,
    pub reason: String,
    pub pairs: u32,
    pub model: Option<String>,
}

impl AuditCandidate {
    fn new(column: &str, evidence: &str, reason: String, model: Option<&str>) -> Self {
        AuditCandidate {
            column: column.into(),
            confidence: "low".into(),
            evidence: evidence.into(),
            reason,
            pairs: 1,
            model: model.map(str::to_string),
        }
    }

    /// Always false: nothing here changes a comparison.
    pub fn applied(&self) -> bool {
        false
    }

    /// The proposal as a JSON row, with how to skip it on `surface` (`python`,
    /// `compare-outputs` or `reconcile`; anything else reads as `python`).
    pub fn to_json(&self, surface: &str) -> Json {
        let suggested = suggestion(&[&self.column], surface)
            .unwrap_or_else(|_| suggestion(&[&self.column], "python").unwrap_or_default());
        let mut row = json!({
            "column": self.column, "confidence": self.confidence, "evidence": self.evidence,
            "pairs": self.pairs, "reason": self.reason, "suggested": suggested, "applied": false,
        });
        if let Some(model) = &self.model {
            row["model"] = json!(model);
        }
        row
    }
}

fn thousands(n: u64) -> String {
    crate::join_sql::thousands(n)
}

/// `{key: row}` for [`propose_from_rows`]: the key is the key columns' values as JSON text; a
/// repeated key is an error.
pub fn rows_by_key(rows: &[Row], keys: &[&str]) -> Result<Rows, String> {
    let mut out = Rows::new();
    for row in rows {
        let key: Vec<Json> = keys
            .iter()
            .map(|k| row.get(*k).cloned().unwrap_or(Json::Null))
            .collect();
        let text = Json::Array(key).to_string();
        if out.contains_key(&text) {
            return Err(format!(
                "key {text} repeats: snapshots must have one row per key"
            ));
        }
        out.insert(
            text,
            row.iter()
                .filter(|(n, _)| !keys.contains(&n.as_str()))
                .map(|(n, v)| (n.clone(), v.clone()))
                .collect(),
        );
    }
    Ok(out)
}

/// Columns that changed on every row between two snapshots while every other column stayed
/// equal.
///
/// Nothing is proposed unless both snapshots have the same keys, at least `min_rows` of them, and
/// the same columns; a column with a NULL in either snapshot, or not timestamp-like, is never
/// proposed; and if any other column changed on any row, nothing is proposed, because the
/// differences are then not only audit noise. Every proposal has `low` confidence.
pub fn propose_from_rows(
    previous: &Rows,
    current: &Rows,
    column_types: &BTreeMap<String, String>,
    min_rows: usize,
) -> Vec<AuditCandidate> {
    if previous.keys().ne(current.keys()) || previous.len() < min_rows {
        return Vec::new();
    }
    let Some(first) = previous.values().next() else {
        return Vec::new();
    };
    let columns: BTreeSet<&String> = first.keys().collect();
    for rows in [previous, current] {
        if rows
            .values()
            .any(|r| r.keys().collect::<BTreeSet<_>>() != columns)
        {
            return Vec::new();
        }
    }
    let types: BTreeMap<String, &String> = column_types
        .iter()
        .map(|(n, t)| (n.to_lowercase(), t))
        .collect();
    let (mut everywhere, mut somewhere) = (Vec::new(), Vec::new());
    for column in &columns {
        let flags: Vec<bool> = previous
            .keys()
            .map(|k| previous[k][*column] != current[k][*column])
            .collect();
        if flags.iter().all(|f| *f) {
            everywhere.push(*column);
        } else if flags.iter().any(|f| *f) {
            somewhere.push(*column);
        }
    }
    if !somewhere.is_empty() || everywhere.is_empty() {
        return Vec::new();
    }
    let mut found = Vec::new();
    for column in everywhere {
        let values: Vec<&Json> = [previous, current]
            .iter()
            .flat_map(|rows| rows.values().map(|r| &r[column]))
            .collect();
        let kind = types
            .get(&column.to_lowercase())
            .map(|t| t.as_str())
            .unwrap_or("");
        if values.iter().any(|v| v.is_null()) || !timestamp_like(column, kind, &values) {
            // A non-timestamp column changed on every row: a real difference, not a load time.
            return Vec::new();
        }
        found.push(AuditCandidate::new(
            column,
            "rows",
            format!(
                "changed on every one of {} rows while every other column stayed equal (one pair of snapshots)",
                thousands(previous.len() as u64)
            ),
            None,
        ));
    }
    found
}

/// [`propose_from_rows`] on the last pair of a series of snapshots, confirmed by the pair before
/// it. With three or more snapshots the last two pairs share a snapshot, so they are consecutive
/// by construction, and a column both propose is `high` confidence.
pub fn propose_from_snapshots(
    snapshots: &[Rows],
    column_types: &BTreeMap<String, String>,
    min_rows: usize,
) -> Vec<AuditCandidate> {
    let n = snapshots.len();
    if n < 2 {
        return Vec::new();
    }
    let latest = propose_from_rows(&snapshots[n - 2], &snapshots[n - 1], column_types, min_rows);
    if n == 2 {
        return latest;
    }
    let earlier = propose_from_rows(&snapshots[n - 3], &snapshots[n - 2], column_types, min_rows);
    confirm(&earlier, &latest)
}

/// `latest` proposals, `high` confidence where `earlier` (the previous pair) proposed the same
/// column. A proposal only the latest pair makes stays `low`.
pub fn confirm(earlier: &[AuditCandidate], latest: &[AuditCandidate]) -> Vec<AuditCandidate> {
    let before: BTreeSet<String> = earlier.iter().map(|c| c.column.to_lowercase()).collect();
    latest
        .iter()
        .map(|c| {
            if before.contains(&c.column.to_lowercase()) {
                AuditCandidate {
                    confidence: "high".into(),
                    pairs: c.pairs + 1,
                    reason: format!("{}; the earlier pair proposed it too", c.reason),
                    ..c.clone()
                }
            } else {
                c.clone()
            }
        })
        .collect()
}

/// Proposals per model, from [`propose_from_comparison`].
pub type ByModel = BTreeMap<String, Vec<AuditCandidate>>;

/// [`confirm`] model by model.
pub fn confirm_by_model(earlier: &ByModel, latest: &ByModel) -> ByModel {
    latest
        .iter()
        .map(|(model, found)| {
            let before = earlier.get(model).map(Vec::as_slice).unwrap_or(&[]);
            (model.clone(), confirm(before, found))
        })
        .collect()
}

fn cell_int(v: Option<&Json>) -> Option<i64> {
    match v? {
        Json::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Json::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

pub(crate) fn truthy(v: Option<&Json>) -> bool {
    match v {
        Some(Json::Bool(b)) => *b,
        Some(Json::String(s)) => s.trim().eq_ignore_ascii_case("true"),
        Some(Json::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        _ => false,
    }
}

fn text_of(v: Option<&Json>) -> String {
    match v {
        Some(Json::String(s)) => s.clone(),
        Some(Json::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn present(v: Option<&Json>) -> bool {
    v.is_some_and(|v| !v.is_null())
}

/// Proposals per model from the rows of a `compare-outputs` comparison (or joined fingerprint
/// snapshots).
///
/// A model qualifies when both sides have the same number of rows (at least `min_rows`), at least
/// one shared column's checksum differs, and every column whose checksum differs is
/// timestamp-like by name (the results carry no types). A model with any other differing column
/// gets no proposal. The evidence is `checksums` and the confidence `low` until a second
/// comparison agrees ([`confirm_by_model`]).
pub fn propose_from_comparison(rows: &[BTreeMap<String, Json>], min_rows: usize) -> ByModel {
    let mut by_model: BTreeMap<String, Vec<&BTreeMap<String, Json>>> = BTreeMap::new();
    for row in rows {
        by_model
            .entry(text_of(row.get("model")))
            .or_default()
            .push(row);
    }
    let mut out = ByModel::new();
    for (model, model_rows) in by_model {
        let Some(whole) = model_rows
            .iter()
            .find(|r| text_of(r.get("column_name")) == ROW)
        else {
            continue;
        };
        if !present(whole.get("before_checksum")) || !present(whole.get("after_checksum")) {
            continue;
        }
        let (before_rows, after_rows) = (
            cell_int(whole.get("before_rows")),
            cell_int(whole.get("after_rows")),
        );
        let Some(rows_each) = before_rows.filter(|b| Some(*b) == after_rows) else {
            continue;
        };
        if rows_each < min_rows as i64 {
            continue;
        }
        let differing: Vec<String> = model_rows
            .iter()
            .filter(|r| text_of(r.get("column_name")) != ROW)
            .filter(|r| present(r.get("before_checksum")) && present(r.get("after_checksum")))
            .filter(|r| !truthy(r.get("matches")))
            .map(|r| text_of(r.get("column_name")))
            .collect();
        if differing.is_empty() || !differing.iter().all(|c| timestamp_like(c, "", &[])) {
            continue;
        }
        let found = differing
            .iter()
            .map(|c| {
                AuditCandidate::new(
                    c,
                    "checksums",
                    format!(
                        "its checksum changed while every other column's matched, on {} rows on each side (one comparison; checksums cannot show that every row changed)",
                        thousands(rows_each.max(0) as u64)
                    ),
                    Some(&model),
                )
            })
            .collect();
        out.insert(model, found);
    }
    out
}

/// `--ignore` proposals from one reconcile run, as JSON rows for its result (never applied).
///
/// `compared` lists each compared column's left name and type, `column_mismatches` how many keys
/// on both sides differ in it, `keys_both` how many keys are on both sides. A timestamp-like
/// column is proposed when it differs on at least `share` of those keys and every other compared
/// column's differences, added up, touch at most `1 - share` of them. The confidence is `low`.
pub fn propose_from_reconcile(
    compared: &[(String, String)],
    column_mismatches: &BTreeMap<String, u64>,
    keys_both: u64,
    share: f64,
    min_rows: usize,
) -> Result<Vec<Json>, String> {
    if !(0.5..=1.0).contains(&share) {
        return Err("share must be between 0.5 and 1".into());
    }
    if keys_both < min_rows as u64 {
        return Ok(Vec::new());
    }
    let counts: BTreeMap<&String, u64> = compared
        .iter()
        .map(|(name, _)| (name, column_mismatches.get(name).copied().unwrap_or(0)))
        .collect();
    let candidates: Vec<&String> = compared
        .iter()
        .filter(|(name, kind)| {
            counts[name] as f64 >= share * keys_both as f64 && timestamp_like(name, kind, &[])
        })
        .map(|(name, _)| name)
        .collect();
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let others: u64 = counts
        .iter()
        .filter(|(name, _)| !candidates.contains(name))
        .map(|(_, n)| n)
        .sum();
    if others as f64 > (1.0 - share) * keys_both as f64 {
        return Ok(Vec::new());
    }
    Ok(candidates
        .into_iter()
        .map(|name| {
            let reason = format!(
                "differs on {} of the {} keys on both sides while the other compared columns differ on {} at most (one comparison). A known-difference rule would explain whole rows, hiding any other difference on them, so --ignore is the narrower fix",
                thousands(counts[name]),
                thousands(keys_both),
                thousands(others)
            );
            AuditCandidate::new(name, "counts", reason, None).to_json("reconcile")
        })
        .collect())
}

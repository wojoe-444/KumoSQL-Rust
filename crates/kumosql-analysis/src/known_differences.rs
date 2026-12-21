//! A known-differences file: documented, accepted gaps between an old model and a new one.
//!
//! Teams often accept a difference on purpose: a reclassification that moves a small share of
//! rows between categories, a column that is rounded differently. Without a record of it every
//! comparison reports a break. A known-differences file (YAML or JSON) is that record:
//!
//! ```yaml
//! known_differences:
//!   - id: legacy_tier_remap
//!     models: {old: shop.orders_v1, new: shop.orders_v2}
//!     columns: [tier]
//!     predicate: "l.tier = 'basic'"
//!     expected: {max_row_share: 0.02, max_rows: 500}
//!     reason: Basic accounts were merged into the standard tier.
//!     owner: data-platform
//! ```
//!
//! The file is a list of entries or a mapping with one key, `known_differences`. An entry has:
//!
//! * `id` (required): letters, digits, `_`, `.` or `-`; unique, case ignored.
//! * `models` (optional): `{old: NAME, new: NAME}` or `[OLD, NEW]`. An entry with `models` applies
//!   to a comparison only when the compared models are named and match (a name matches when it is
//!   equal to, or a dotted suffix of, the other); an entry without `models` applies to every
//!   comparison.
//! * `columns` (list) and/or `predicate`: where the difference may be. At least one is required.
//!   `columns` names output columns whose values may differ. `predicate` is one read-only SQL
//!   condition over the joined row of a keyed comparison (`l.col`, `r.col` or a bare `col`, as in
//!   [`crate::reconcile_rules`]); it is embedded as text in generated SQL and never run here.
//! * `expected` (optional): `max_row_share` (0 to 1, share of the keys of either side) and/or
//!   `max_rows`. Rows the entry accounts for beyond it are not known differences.
//! * `reason`, `owner` (optional text).
//!
//! Unknown keys, a duplicate `id` and a predicate that is not one condition are input errors that
//! name the entry or key, never the rest of the file.
//!
//! A comparison that differs only inside entries reports `known_difference` with their ids;
//! anything outside an entry is reported as before. An entry that accounts for nothing is `stale`.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use crate::reconcile_rules::{check_predicate, yaml_to_json};
use crate::semantic_parity::{
    check_semantic_parity, ParityBreak, ParityReport, ParityRequest, ParityStatus,
};

pub const MAX_ENTRIES: usize = 500;
pub const MAX_FILE_BYTES: u64 = 2_000_000;
pub const MAX_ID_CHARS: usize = 80;
pub const MAX_TEXT_CHARS: usize = 500;
/// Most re-checks spent on finding which entries a known difference really needs.
const MAX_MINIMIZE_RUNS: usize = 24;

/// A file or entry that cannot be used. The message names the entry or key, never other content.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct KnownDifferenceError(pub String);

fn err(text: impl Into<String>) -> KnownDifferenceError {
    KnownDifferenceError(text.into())
}

/// The accepted size of a difference.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Expected {
    /// At most this share (0 to 1) of the keys present on either side.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_row_share: Option<f64>,
    /// At most this many rows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_rows: Option<u64>,
}

// The share is checked finite on load, so equality is reflexive.
impl Eq for Expected {}

/// One documented difference.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnownDifference {
    pub id: String,
    pub old: Option<String>,
    pub new: Option<String>,
    pub columns: Vec<String>,
    pub predicate: Option<String>,
    pub expected: Option<Expected>,
    pub reason: Option<String>,
    pub owner: Option<String>,
}

fn normal(name: &str) -> String {
    name.trim()
        .trim_matches('`')
        .to_lowercase()
        .replace('`', "")
}

fn model_matches(declared: &str, actual: &str) -> bool {
    let (a, b) = (normal(declared), normal(actual));
    a == b || a.ends_with(&format!(".{b}")) || b.ends_with(&format!(".{a}"))
}

impl KnownDifference {
    /// Whether the entry is about the compared models. `None` is a model the caller cannot name.
    pub fn applies_to(&self, old: Option<&str>, new: Option<&str>) -> bool {
        let side = |declared: &Option<String>, actual: Option<&str>| match (declared, actual) {
            (None, _) => true,
            (Some(d), Some(a)) => model_matches(d, a),
            (Some(_), None) => false,
        };
        side(&self.old, old) && side(&self.new, new)
    }

    /// Whether the entry names this column (case ignored).
    pub fn has_column(&self, column: &str) -> bool {
        self.columns.iter().any(|c| c.eq_ignore_ascii_case(column))
    }

    /// Row-scoped entries need data to be checked; column-scoped ones do not.
    pub fn row_scoped(&self) -> bool {
        self.predicate.is_some()
    }
}

fn safe_key(key: &str) -> String {
    key.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .take(40)
        .collect()
}

fn text_field(
    map: &serde_json::Map<String, Json>,
    key: &str,
    id: &str,
) -> Result<Option<String>, KnownDifferenceError> {
    match map.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Json::String(s)) if s.chars().count() <= MAX_TEXT_CHARS => {
            Ok(Some(s.trim().to_string()))
        }
        Some(Json::String(_)) => Err(err(format!(
            "entry '{id}': {key} is longer than {MAX_TEXT_CHARS} characters"
        ))),
        Some(_) => Err(err(format!("entry '{id}': {key} must be text"))),
    }
}

fn model_name(value: &Json, id: &str) -> Result<String, KnownDifferenceError> {
    match value {
        Json::String(s) if !s.trim().is_empty() && s.chars().count() <= 200 => {
            Ok(s.trim().to_string())
        }
        _ => Err(err(format!(
            "entry '{id}': a model must be a non-empty name"
        ))),
    }
}

fn is_identifier(text: &str) -> bool {
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// One entry from a mapping.
pub fn parse_entry(item: &Json, index: usize) -> Result<KnownDifference, KnownDifferenceError> {
    let place = format!("entry {index}");
    let Json::Object(map) = item else {
        return Err(err(format!("{place} must be a mapping with an id")));
    };
    for key in map.keys() {
        if !matches!(
            key.as_str(),
            "id" | "models" | "columns" | "predicate" | "expected" | "reason" | "owner"
        ) {
            return Err(err(format!(
                "{place} has an unknown key '{}'; the keys are id, models, columns, predicate, expected, reason, owner",
                safe_key(key)
            )));
        }
    }
    let id = match map.get("id") {
        Some(Json::String(s)) if !s.is_empty() => s.clone(),
        _ => return Err(err(format!("{place} needs an id"))),
    };
    if id.chars().count() > MAX_ID_CHARS
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    {
        return Err(err(format!(
            "{place}: an id is letters, digits, _, . or -, at most {MAX_ID_CHARS} characters"
        )));
    }
    let (mut old, mut new) = (None, None);
    match map.get("models") {
        None | Some(Json::Null) => {}
        Some(Json::Object(models)) => {
            for (key, value) in models {
                match key.as_str() {
                    "old" => old = Some(model_name(value, &id)?),
                    "new" => new = Some(model_name(value, &id)?),
                    other => {
                        return Err(err(format!(
                            "entry '{id}': models has an unknown key '{}'; use old and new",
                            safe_key(other)
                        )))
                    }
                }
            }
        }
        Some(Json::Array(pair)) if pair.len() == 2 => {
            old = Some(model_name(&pair[0], &id)?);
            new = Some(model_name(&pair[1], &id)?);
        }
        Some(_) => {
            return Err(err(format!(
                "entry '{id}': models is {{old: NAME, new: NAME}} or [OLD, NEW]"
            )))
        }
    }
    let columns = match map.get("columns") {
        None | Some(Json::Null) => Vec::new(),
        Some(Json::Array(items)) => {
            let mut seen = BTreeSet::new();
            let mut out = Vec::new();
            for item in items {
                match item {
                    Json::String(s) if is_identifier(s.trim()) => {
                        if seen.insert(s.trim().to_lowercase()) {
                            out.push(s.trim().to_string());
                        }
                    }
                    _ => {
                        return Err(err(format!(
                            "entry '{id}': columns must be a list of plain column names"
                        )))
                    }
                }
            }
            out
        }
        Some(_) => {
            return Err(err(format!(
                "entry '{id}': columns must be a list of plain column names"
            )))
        }
    };
    let predicate = match map.get("predicate") {
        None | Some(Json::Null) => None,
        Some(Json::String(s)) => {
            check_predicate(s, "").map_err(|e| err(format!("entry '{id}': {}", e.0)))?;
            Some(s.trim().to_string())
        }
        Some(_) => return Err(err(format!("entry '{id}': predicate must be SQL text"))),
    };
    if columns.is_empty() && predicate.is_none() {
        return Err(err(format!(
            "entry '{id}' needs columns or a predicate: with neither it would excuse every difference"
        )));
    }
    let expected = match map.get("expected") {
        None | Some(Json::Null) => None,
        Some(Json::Object(e)) => {
            let mut out = Expected {
                max_row_share: None,
                max_rows: None,
            };
            for (key, value) in e {
                match (key.as_str(), value) {
                    ("max_row_share", Json::Number(n))
                        if n.as_f64().is_some_and(|f| (0.0..=1.0).contains(&f)) =>
                    {
                        out.max_row_share = n.as_f64();
                    }
                    ("max_rows", Json::Number(n)) if n.as_u64().is_some() => {
                        out.max_rows = n.as_u64();
                    }
                    ("max_row_share", _) => {
                        return Err(err(format!(
                            "entry '{id}': max_row_share must be a number from 0 to 1"
                        )))
                    }
                    ("max_rows", _) => {
                        return Err(err(format!(
                            "entry '{id}': max_rows must be a whole number of rows"
                        )))
                    }
                    (other, _) => {
                        return Err(err(format!(
                            "entry '{id}': expected has an unknown key '{}'; use max_row_share and max_rows",
                            safe_key(other)
                        )))
                    }
                }
            }
            if out.max_row_share.is_none() && out.max_rows.is_none() {
                return Err(err(format!(
                    "entry '{id}': expected needs max_row_share or max_rows"
                )));
            }
            Some(out)
        }
        Some(_) => {
            return Err(err(format!(
                "entry '{id}': expected is {{max_row_share: SHARE, max_rows: ROWS}}"
            )))
        }
    };
    Ok(KnownDifference {
        reason: text_field(map, "reason", &id)?,
        owner: text_field(map, "owner", &id)?,
        id,
        old,
        new,
        columns,
        predicate,
        expected,
    })
}

/// The entries of a parsed file: a list, or a mapping with one key, `known_differences`.
pub fn parse_entries(data: &Json) -> Result<Vec<KnownDifference>, KnownDifferenceError> {
    let list = match data {
        Json::Object(map) => {
            if map.len() != 1 || !map.contains_key("known_differences") {
                return Err(err(
                    "a known-differences file is a list of entries or a mapping with one key, `known_differences`",
                ));
            }
            &map["known_differences"]
        }
        other => other,
    };
    let items = match list {
        Json::Null => return Ok(Vec::new()),
        Json::Array(items) => items,
        _ => return Err(err("the known differences must be a list")),
    };
    if items.len() > MAX_ENTRIES {
        return Err(err(format!(
            "at most {MAX_ENTRIES} known differences are read at once"
        )));
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let entry = parse_entry(item, index + 1)?;
        if !seen.insert(entry.id.to_lowercase()) {
            return Err(err(format!(
                "two entries have the id '{}'; an id names one entry",
                entry.id
            )));
        }
        out.push(entry);
    }
    Ok(out)
}

/// Entries from file text. A `.json` file is JSON, `.yml` and `.yaml` are YAML; any other name is
/// read as JSON when the text starts with `{` or `[`, else as YAML.
pub fn parse_text(
    text: &str,
    extension: &str,
) -> Result<Vec<KnownDifference>, KnownDifferenceError> {
    let text = text.trim_start_matches('\u{feff}');
    let json = match extension.to_lowercase().as_str() {
        "json" => true,
        "yml" | "yaml" => false,
        _ => matches!(text.trim_start().chars().next(), Some('{' | '[')),
    };
    let data: Json = if json {
        serde_json::from_str(text)
            .map_err(|_| err("the known-differences file is not valid JSON"))?
    } else {
        let value: serde_yaml::Value = serde_yaml::from_str(text)
            .map_err(|_| err("the known-differences file is not valid YAML"))?;
        yaml_to_json(value)
    };
    parse_entries(&data)
}

/// Entries from a file, read locally and bounded by [`MAX_FILE_BYTES`].
pub fn load(path: &Path) -> Result<Vec<KnownDifference>, KnownDifferenceError> {
    let mut text = String::new();
    let shown = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("the file")
        .to_string();
    kumosql_core::fs_paths::open_file(path)
        .and_then(|f| f.take(MAX_FILE_BYTES + 1).read_to_string(&mut text))
        .map_err(|_| {
            err(format!(
                "cannot read the known-differences file {shown} as UTF-8 text"
            ))
        })?;
    if text.len() as u64 > MAX_FILE_BYTES {
        return Err(err(format!(
            "the known-differences file {shown} is larger than 2 MB"
        )));
    }
    parse_text(
        &text,
        path.extension().and_then(|e| e.to_str()).unwrap_or(""),
    )
}

/// Entries and the names of the two compared models.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct KnownSet {
    pub entries: Vec<KnownDifference>,
    pub old_model: Option<String>,
    pub new_model: Option<String>,
}

impl KnownSet {
    /// The entries about this comparison, and the ids of those about other models.
    pub fn select(&self) -> (Vec<&KnownDifference>, Vec<String>) {
        let mut applicable = Vec::new();
        let mut other = Vec::new();
        for entry in &self.entries {
            if entry.applies_to(self.old_model.as_deref(), self.new_model.as_deref()) {
                applicable.push(entry);
            } else {
                other.push(entry.id.clone());
            }
        }
        (applicable, other)
    }
}

/// One entry that accounted for part or all of a comparison.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedEntry {
    pub id: String,
    pub columns: Vec<String>,
    /// The entry has a row predicate, which only a data run can check.
    pub row_scoped: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<Expected>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

impl AppliedEntry {
    pub fn of(entry: &KnownDifference) -> Self {
        AppliedEntry {
            id: entry.id.clone(),
            columns: entry.columns.clone(),
            row_scoped: entry.row_scoped(),
            expected: entry.expected,
            reason: entry.reason.clone(),
            owner: entry.owner.clone(),
        }
    }
}

/// Where a magnitude check lives in generated SQL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MagnitudeCheck {
    pub id: String,
    /// The columns of the reconciliation query that hold the entry's row count and verdict.
    pub columns: Vec<String>,
}

/// What a known-differences file did to one comparison. Part of the output of `semantic-parity`
/// and `reconcile-sql`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownDifferenceReport {
    /// Entries read from the file.
    pub entries: usize,
    /// Entries that account for the differences (all of them when the status is
    /// `known_difference`; part of them when a difference outside them remains).
    pub applied: Vec<AppliedEntry>,
    /// Entries about these models that account for nothing in this run.
    pub stale: Vec<String>,
    /// Entries about other models.
    pub not_applicable: Vec<String>,
    /// Row-scoped entries that only a data run (the reconciliation SQL) can confirm.
    pub unchecked: Vec<String>,
    /// Entries with an expected size that nothing offline has checked; the reconciliation SQL
    /// carries the check.
    pub magnitude_unchecked: Vec<String>,
    /// The breaks the entries account for.
    pub known_breaks: Vec<ParityBreak>,
    /// Magnitude checks written into generated reconciliation SQL.
    pub checks: Vec<MagnitudeCheck>,
    pub notes: Vec<String>,
}

fn lower(names: &[String]) -> Vec<String> {
    names.iter().map(|n| n.to_lowercase()).collect()
}

/// Run `request`, then read the result through the known differences in `known`.
///
/// The verdict becomes `known_difference` only when the legacy query and the replacement are
/// proven (or equal under the report's assumptions) once the columns of the applicable
/// column-scoped entries are left out of both sides. A pair that stayed `broken` for a column
/// outside the entries keeps its verdict, with the entries that explain part of it listed. An
/// `equivalent` or `parity_with_assumptions` result is never changed: its entries are stale.
pub fn check_with_known_differences(request: &ParityRequest, known: &KnownSet) -> ParityReport {
    let mut report = check_semantic_parity(request);
    let (applicable, other) = known.select();
    let mut kd = KnownDifferenceReport {
        entries: known.entries.len(),
        not_applicable: other,
        ..Default::default()
    };
    let output = lower(&report.masked_columns);
    let row_scoped: Vec<&&KnownDifference> = applicable.iter().filter(|e| e.row_scoped()).collect();
    kd.unchecked = row_scoped.iter().map(|e| e.id.clone()).collect();
    let column_entries: Vec<&KnownDifference> = applicable
        .iter()
        .copied()
        .filter(|e| !e.row_scoped() && output.iter().any(|c| e.has_column(c)))
        .collect();
    // Entries that name no output column of this comparison can account for nothing.
    for entry in &applicable {
        if !entry.row_scoped() && !column_entries.iter().any(|e| e.id == entry.id) {
            kd.stale.push(entry.id.clone());
        }
    }
    match report.status {
        ParityStatus::Equivalent | ParityStatus::ParityWithAssumptions => {
            for entry in &column_entries {
                kd.stale.push(entry.id.clone());
            }
            kd.unchecked.clear();
            for entry in &row_scoped {
                kd.stale.push(entry.id.clone());
            }
            kd.notes
                .push("the comparison has no difference, so no entry accounts for anything".into());
        }
        ParityStatus::Unknown | ParityStatus::KnownDifference => {
            kd.notes.push(
                "the verdict is unknown, so the entries were not evaluated against a difference"
                    .into(),
            );
            kd.stale.clear();
            kd.unchecked = applicable.iter().map(|e| e.id.clone()).collect();
        }
        ParityStatus::Broken | ParityStatus::Unproven => {
            settle_broken(request, &mut report, &mut kd, &column_entries, &output);
        }
    }
    kd.stale.sort();
    kd.stale.dedup();
    kd.unchecked.sort();
    if known.entries.is_empty() {
        return report;
    }
    kd.magnitude_unchecked = kd
        .applied
        .iter()
        .filter(|a| a.expected.is_some())
        .map(|a| a.id.clone())
        .collect();
    if !kd.magnitude_unchecked.is_empty() {
        kd.notes.push(
            "an expected size is a claim about data: generate `reconcile-sql --known-differences` and run it to check it"
                .into(),
        );
    }
    report.known_differences = Some(kd);
    report
}

fn settle_broken(
    request: &ParityRequest,
    report: &mut ParityReport,
    kd: &mut KnownDifferenceReport,
    column_entries: &[&KnownDifference],
    output: &[String],
) {
    if column_entries.is_empty() {
        return;
    }
    let covered: BTreeSet<String> = column_entries
        .iter()
        .flat_map(|e| e.columns.iter().map(|c| c.to_lowercase()))
        .collect();
    let remaining_for = |entries: &[&KnownDifference]| -> Vec<String> {
        output
            .iter()
            .filter(|c| !entries.iter().any(|e| e.has_column(c)))
            .cloned()
            .collect()
    };
    let rerun = |entries: &[&KnownDifference]| -> Option<ParityReport> {
        let remaining = remaining_for(entries);
        if remaining.is_empty() {
            return None;
        }
        let mut again = request.clone();
        again.column_mask = Some(remaining);
        Some(check_semantic_parity(&again))
    };
    let confined = |r: &ParityReport| {
        matches!(
            r.status,
            ParityStatus::Equivalent | ParityStatus::ParityWithAssumptions
        )
    };
    let Some(all) = rerun(column_entries) else {
        kd.notes.push(
            "every output column is inside an entry, so nothing is left to prove the rows equal"
                .into(),
        );
        kd.stale.clear();
        return;
    };
    if !confined(&all) {
        // A difference outside every entry: the verdict stays. List the entries whose columns the
        // known breaks name.
        for entry in column_entries {
            let touched = report
                .breaks
                .iter()
                .any(|b| b.column.as_deref().is_some_and(|c| entry.has_column(c)));
            if touched {
                kd.applied.push(AppliedEntry::of(entry));
            } else {
                kd.unchecked.push(entry.id.clone());
            }
        }
        kd.known_breaks = report
            .breaks
            .iter()
            .filter(|b| {
                b.column
                    .as_deref()
                    .is_some_and(|c| covered.contains(&c.to_lowercase()))
            })
            .cloned()
            .collect();
        kd.notes.push(
            "a difference outside every known entry remains, so the verdict is unchanged".into(),
        );
        return;
    }
    // The pair agrees once the entries' columns are left out. Keep only the entries that were
    // needed: an entry whose columns can be put back without a break accounts for nothing.
    let mut needed: Vec<&KnownDifference> = column_entries.to_vec();
    // Only the first MAX_MINIMIZE_RUNS entries are tried; the rest are kept as needed.
    for entry in column_entries.iter().take(MAX_MINIMIZE_RUNS) {
        let without: Vec<&KnownDifference> = needed
            .iter()
            .copied()
            .filter(|e| e.id != entry.id)
            .collect();
        // With this entry's columns back in the comparison, does the pair still agree?
        let agrees = if without.is_empty() {
            false
        } else {
            rerun(&without).is_some_and(|r| confined(&r))
        };
        if agrees {
            kd.stale.push(entry.id.clone());
            needed = without;
        }
    }
    let Some(settled) = rerun(&needed) else {
        return;
    };
    if !confined(&settled) {
        return;
    }
    let breaks = std::mem::take(&mut report.breaks);
    kd.known_breaks = breaks;
    kd.applied = needed.iter().map(|e| AppliedEntry::of(e)).collect();
    let mut known = settled;
    known.status = ParityStatus::KnownDifference;
    // The pair is not equivalent: whatever the masked proof admitted, nothing is applied
    // automatically on the strength of a known difference.
    known.admission_permitted = Some(false);
    known.admission_rules = vec!["known_difference.not_equivalent".to_string()];
    known.unknown_reason = None;
    known.breaks = Vec::new();
    known.ignored_columns = report.ignored_columns.clone();
    *report = known;
}

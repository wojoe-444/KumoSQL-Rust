//! Conformed-value containment from saved profiles: does every value of column A appear in
//! (key) column B?
//!
//! The answer is read from two [`ColumnProfile`]s, never from the warehouse:
//!
//! ```text
//! A = sales.region_code   values: ["EU", "US"]            values_complete: true
//! B = regions.code        values: ["APAC", "EU", "US"]    values_complete: true
//! check_containment(A, B) -> contained
//! ```
//!
//! What a profile knows about a column's values:
//!
//! * `values` with `values_complete: true` is the column's whole set of distinct non-null values.
//!   [`crate::data_profile::profile_table`] writes it when the most common values it fetched were
//!   all of them (profile with `top_values` at least the column's distinct count); a caller may
//!   write it by hand.
//! * `values` without `values_complete`, and `top_values`, are values known to occur, not all of
//!   them. A value shortened for the profile (ending in `…`) is not used.
//! * With the table's [`DataProfile`] in hand ([`check_profile_containment`], the file helpers),
//!   a column whose distinct count is exact and equals the number of its most common values, on
//!   an unsampled and unfiltered profile, is complete as well; an approximate distinct count is
//!   not used at all. [`check_containment`] sees one column only, so it reads `distinct` as an
//!   exact count: pass profiles with approximate counts through [`check_profile_containment`].
//!
//! The answers:
//!
//! * `contained`: A's value set is complete and every value appears in B (B's complete set, or
//!   B's values known to occur, which is proof enough).
//! * `not_contained`: B's value set is complete and a value known to occur in A is missing from
//!   it (`missing_examples` lists some), or A has more distinct values than B's complete set.
//! * `unknown`: anything else, with the reason. Most common values alone never prove a value is
//!   missing: B may hold it below its top N.
//!
//! NULLs in A do not count against containment (a NULL never matches a key); they are reported in
//! `nulls_in_a`. Values are compared by kind: numbers by exact decimal value (`1`, `1.0` and
//! `1e0` are one value; `NaN` and the infinities by name), booleans case-insensitively, strings
//! and dates and times exactly as written. Columns of different kinds (a number and a string), or
//! of different temporal types, are `unknown`: their values only meet through a cast. Example
//! values are data; they come from the caller's own profiles.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use crate::data_profile::{classify, possibly_cut, ColumnProfile, DataProfile, ProfileError};

/// Missing values listed at most.
pub const MAX_EXAMPLES: usize = 10;
/// A profile file larger than this is refused.
pub const MAX_PROFILE_BYTES: u64 = 200_000_000;
/// Profile files read from a folder at most.
pub const MAX_PROFILE_FILES: usize = 2_000;

/// The answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainmentStatus {
    Contained,
    NotContained,
    Unknown,
}

/// Whether every value of A appears in B, and why.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Containment {
    pub status: ContainmentStatus,
    pub reason: String,
    /// Values known to occur in A and absent from B's complete value set (at most
    /// [`MAX_EXAMPLES`], sorted), as A's profile writes them.
    pub missing_examples: Vec<String>,
    /// NULLs in A, which do not count against containment.
    pub nulls_in_a: u64,
    /// How values were compared: `number`, `boolean`, `text`, or `none` when they were not.
    pub comparison: String,
    /// The size of A's complete value set, when complete.
    pub a_values: Option<usize>,
    /// The size of B's complete value set, when complete.
    pub b_values: Option<usize>,
}

/// What one column's profile says about its values.
#[derive(Debug, Clone)]
struct ValueSet {
    /// Normalized value -> the value as written.
    known: BTreeMap<String, String>,
    complete: bool,
    /// A distinct count known not to overstate the column's.
    distinct: Option<u64>,
    kind: String,
    type_name: String,
    nulls: u64,
}

fn kind_of(column: &ColumnProfile) -> String {
    let kind = column.kind.trim().to_ascii_lowercase();
    if kind.is_empty() {
        classify(&column.r#type).to_string()
    } else {
        kind
    }
}

impl ValueSet {
    fn new(column: &ColumnProfile, profile: Option<&DataProfile>) -> Self {
        let kind = kind_of(column);
        let mut known = BTreeMap::new();
        let mut add = |text: &str| {
            if !possibly_cut(text) {
                known
                    .entry(normalize(&kind, text))
                    .or_insert_with(|| text.to_string());
            }
        };
        for v in column.values.iter().flatten() {
            add(v);
        }
        for t in &column.top_values {
            add(&t.value);
        }
        // A listed value that may have been shortened is not used, so the list is no longer the
        // whole set.
        let explicit = column.values_complete
            && column.values.is_some()
            && column.values.iter().flatten().all(|v| !possibly_cut(v));
        let approximate = profile.is_some_and(|p| p.approximate_distinct);
        let distinct = if approximate { None } else { column.distinct };
        let inferred = profile.is_some_and(|p| {
            p.sample_percent.is_none()
                && p.row_filter.is_none()
                && !p.approximate_distinct
                && column.distinct == Some(column.top_values.len() as u64)
                && column.top_values.iter().all(|t| !possibly_cut(&t.value))
        });
        // An all-NULL column has the empty set as its values when its counts cover the table.
        let empty = profile.is_some_and(|p| p.sample_percent.is_none() && p.row_filter.is_none())
            && column.non_null == 0
            && column.null_count > 0;
        let complete = explicit || inferred || empty;
        if complete && explicit {
            // Only the explicit list is the set; top values are part of it anyway.
            let listed: BTreeSet<String> = column
                .values
                .iter()
                .flatten()
                .map(|v| normalize(&kind, v))
                .collect();
            known.retain(|k, _| listed.contains(k));
        }
        ValueSet {
            known,
            complete,
            distinct,
            kind,
            type_name: column.r#type.trim().to_ascii_uppercase(),
            nulls: column.null_count,
        }
    }
}

/// Whether every value of `a` appears in `b`, from the two columns alone (see the module docs:
/// `distinct` is read as exact).
pub fn check_containment(a: &ColumnProfile, b: &ColumnProfile) -> Containment {
    compare(&ValueSet::new(a, None), &ValueSet::new(b, None))
}

/// [`check_containment`] with each column's table profile, so sampling, filters and approximate
/// counts are taken into account and complete value sets can be read from most common values.
pub fn check_profile_containment(
    a_profile: &DataProfile,
    a: &ColumnProfile,
    b_profile: &DataProfile,
    b: &ColumnProfile,
) -> Containment {
    compare(
        &ValueSet::new(a, Some(a_profile)),
        &ValueSet::new(b, Some(b_profile)),
    )
}

fn infer_values_kind(values: &[Json]) -> Option<(&'static str, &'static str)> {
    let mut saw_num = false;
    let mut saw_bool = false;
    let mut saw_str = false;
    for v in values {
        match v {
            Json::Null => {}
            Json::Number(_) => saw_num = true,
            Json::Bool(_) => saw_bool = true,
            Json::String(_) => saw_str = true,
            Json::Array(_) | Json::Object(_) => return Some(("other", "OTHER")),
        }
    }
    match (saw_num, saw_bool, saw_str) {
        (true, false, false) => Some(("numeric", "NUMERIC")),
        (false, true, false) => Some(("boolean", "BOOL")),
        (false, false, true) => Some(("string", "STRING")),
        (false, false, false) => None,
        _ => Some(("other", "OTHER")),
    }
}

fn minimal_column_profile(
    name: &str,
    values: &[Json],
    nulls: u64,
    complete: bool,
    kind: &str,
    type_name: &str,
) -> ColumnProfile {
    let mut inline_nulls = 0u64;
    let texts: Vec<String> = values
        .iter()
        .filter_map(|v| match v {
            Json::Null => {
                inline_nulls = inline_nulls.saturating_add(1);
                None
            }
            Json::String(s) => Some(s.clone()),
            Json::Number(n) => Some(n.to_string()),
            Json::Bool(b) => Some(b.to_string()),
            other => Some(other.to_string()),
        })
        .collect();
    ColumnProfile {
        name: name.into(),
        r#type: type_name.into(),
        kind: kind.into(),
        non_null: texts.len() as u64,
        null_count: nulls.saturating_add(inline_nulls),
        null_fraction: None,
        distinct: None,
        unique_fraction: None,
        min: Json::Null,
        max: Json::Null,
        mean: None,
        stddev: None,
        p25: Json::Null,
        median: Json::Null,
        p75: Json::Null,
        min_length: None,
        max_length: None,
        mean_length: None,
        top_values: Vec::new(),
        flags: Vec::new(),
        unit: "rows".into(),
        values: Some(texts),
        values_complete: complete,
    }
}

/// Check value containment directly from raw distinct value lists without building a full
/// [`DataProfile`].
///
/// `a_complete` and `b_complete` control whether each value list is treated as the complete set
/// of distinct non-null values (`values_complete`).
pub fn check_values_containment(
    a_values: &[Json],
    b_values: &[Json],
    a_nulls: u64,
    a_complete: bool,
    b_complete: bool,
) -> Containment {
    let a_inferred = infer_values_kind(a_values);
    let b_inferred = infer_values_kind(b_values);
    let default = ("string", "STRING");
    let (a_kind, a_type) = a_inferred.or(b_inferred).unwrap_or(default);
    let (b_kind, b_type) = b_inferred.or(a_inferred).unwrap_or(default);
    let col_a = minimal_column_profile("a", a_values, a_nulls, a_complete, a_kind, a_type);
    let col_b = minimal_column_profile("b", b_values, 0, b_complete, b_kind, b_type);
    check_containment(&col_a, &col_b)
}

fn comparison_of(a: &ValueSet, b: &ValueSet) -> Result<&'static str, String> {
    let readable = |k: &str| matches!(k, "numeric" | "string" | "boolean" | "temporal");
    if !readable(&a.kind) || !readable(&b.kind) {
        return Err(format!(
            "values of {} and {} columns are not compared",
            a.kind, b.kind
        ));
    }
    if a.kind != b.kind {
        return Err(format!(
            "A holds {} values and B {} values: they only meet through a cast",
            a.kind, b.kind
        ));
    }
    match a.kind.as_str() {
        "numeric" => Ok("number"),
        "boolean" => Ok("boolean"),
        "temporal" if a.type_name.is_empty() || b.type_name.is_empty() => Err(
            "a temporal column without a type: DATE, DATETIME and TIMESTAMP values are not compared as text"
                .into(),
        ),
        "temporal" if a.type_name != b.type_name => Err(format!(
            "A is {} and B is {}: their values only meet through a cast",
            a.type_name, b.type_name
        )),
        _ => Ok("text"),
    }
}

fn compare(a: &ValueSet, b: &ValueSet) -> Containment {
    let mut out = Containment {
        status: ContainmentStatus::Unknown,
        reason: String::new(),
        missing_examples: Vec::new(),
        nulls_in_a: a.nulls,
        comparison: "none".into(),
        a_values: a.complete.then_some(a.known.len()),
        b_values: b.complete.then_some(b.known.len()),
    };
    let comparison = match comparison_of(a, b) {
        Ok(c) => c,
        Err(reason) => {
            out.reason = reason;
            return out;
        }
    };
    out.comparison = comparison.into();
    let missing: Vec<&String> = a
        .known
        .iter()
        .filter(|(k, _)| !b.known.contains_key(*k))
        .map(|(_, written)| written)
        .collect();
    if a.complete && a.known.is_empty() {
        out.status = ContainmentStatus::Contained;
        out.reason = "A has no non-null values".into();
        return out;
    }
    if b.complete {
        if !missing.is_empty() {
            let mut examples: Vec<String> = missing.iter().map(|s| s.to_string()).collect();
            examples.sort();
            examples.truncate(MAX_EXAMPLES);
            out.status = ContainmentStatus::NotContained;
            out.reason = format!(
                "{} value(s) known to occur in A are not in B's complete value set",
                missing.len()
            );
            out.missing_examples = examples;
            return out;
        }
        if a.complete {
            out.status = ContainmentStatus::Contained;
            out.reason = format!(
                "all {} value(s) of A are in B's complete value set of {}",
                a.known.len(),
                b.known.len()
            );
            return out;
        }
        if let Some(d) = a.distinct.filter(|d| *d > b.known.len() as u64) {
            out.status = ContainmentStatus::NotContained;
            out.reason = format!(
                "A has {d} distinct values and B's complete value set only {}",
                b.known.len()
            );
            return out;
        }
        out.reason = format!(
            "A's value set is not complete: the {} value(s) of A that are known all appear in B",
            a.known.len()
        );
        return out;
    }
    if a.complete && missing.is_empty() {
        out.status = ContainmentStatus::Contained;
        out.reason = format!(
            "all {} value(s) of A are values known to occur in B",
            a.known.len()
        );
        return out;
    }
    out.reason = if a.complete {
        format!(
            "B's value set is not complete: {} value(s) of A are not among B's known values, which proves nothing",
            missing.len()
        )
    } else {
        "neither value set is complete: most common values alone never prove containment".into()
    };
    out
}

/// The key a value is compared by (see the module docs).
fn normalize(kind: &str, text: &str) -> String {
    match kind {
        "numeric" => normalize_number(text),
        "boolean" => text.trim().to_ascii_lowercase(),
        _ => text.to_string(),
    }
}

/// An exact decimal key: `-1.50`, `-1.5` and `-15e-1` all give `-15e-1`; zero is `0`.
fn normalize_number(text: &str) -> String {
    let t = text.trim();
    let lower = t.to_ascii_lowercase();
    match lower.trim_start_matches('+') {
        "nan" | "-nan" => return "nan".into(),
        "inf" | "infinity" => return "inf".into(),
        "-inf" | "-infinity" => return "-inf".into(),
        _ => {}
    }
    let (negative, body) = match t.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let (mantissa, exponent) = match body.find(['e', 'E']) {
        Some(i) => (&body[..i], &body[i + 1..]),
        None => (body, "0"),
    };
    let Ok(exponent) = exponent.parse::<i64>() else {
        return format!("text:{t}");
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if whole.is_empty() && fraction.is_empty()
        || !whole.chars().all(|c| c.is_ascii_digit())
        || !fraction.chars().all(|c| c.is_ascii_digit())
    {
        return format!("text:{t}");
    }
    let digits = format!("{whole}{fraction}");
    let mut exponent = exponent - fraction.len() as i64;
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        return "0".into();
    }
    let significant = trimmed.trim_end_matches('0');
    exponent += (trimmed.len() - significant.len()) as i64;
    format!(
        "{}{significant}e{exponent}",
        if negative { "-" } else { "" }
    )
}

// ------------------------------------------------------------------------------ files

/// Read the profiles in a profile JSON file (one profile, an array of them, or
/// `{"profiles": [...]}`), or in every `.json` file of a folder (such as the folder
/// [`crate::data_profile::save_profile`] writes to). Nothing is written.
pub fn load_profiles(path: &Path) -> Result<Vec<DataProfile>, ProfileError> {
    let invalid = |m: String| ProfileError::Invalid(m);
    if path.is_dir() {
        let mut files: Vec<std::path::PathBuf> = kumosql_core::fs_paths::read_dir(path)
            .map_err(|e| {
                invalid(format!(
                    "cannot read {}: {e}",
                    kumosql_core::fs_paths::display_path(path)
                ))
            })?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .is_some_and(|x| x.eq_ignore_ascii_case("json"))
                    && !p
                        .file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with('.'))
            })
            .collect();
        files.sort();
        if files.len() > MAX_PROFILE_FILES {
            return Err(invalid(format!(
                "{} profile files in {}; at most {MAX_PROFILE_FILES} are read",
                files.len(),
                kumosql_core::fs_paths::display_path(path)
            )));
        }
        let mut all = Vec::new();
        for file in files {
            all.extend(read_profile_file(&file)?);
        }
        return Ok(all);
    }
    read_profile_file(path)
}

/// Parse profiles from JSON text (one profile, a list of them, or `{"profiles": [...]}`) with
/// no disk I/O.
pub fn parse_profiles(text: &str, source: &str) -> Result<Vec<DataProfile>, ProfileError> {
    let invalid = |m: String| ProfileError::Invalid(m);
    if text.len() as u64 > MAX_PROFILE_BYTES {
        return Err(invalid(format!("{source} is too large to read")));
    }
    let data: Json = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|e| invalid(format!("{source} is not a readable data profile: {e}")))?;
    let items: Vec<&Json> = match &data {
        Json::Array(items) => items.iter().collect(),
        Json::Object(map) if map.contains_key("profiles") => match &map["profiles"] {
            Json::Array(items) => items.iter().collect(),
            _ => return Err(invalid(format!("{source}: `profiles` is not a list"))),
        },
        other => vec![other],
    };
    items
        .into_iter()
        .map(|item| DataProfile::from_json(item).map_err(|e| invalid(format!("{source}: {e}"))))
        .collect()
}

fn read_profile_file(path: &Path) -> Result<Vec<DataProfile>, ProfileError> {
    let invalid = |m: String| ProfileError::Invalid(m);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "profile file".into());
    let meta = kumosql_core::fs_paths::metadata(path)
        .map_err(|e| invalid(format!("cannot read {name}: {e}")))?;
    if meta.len() > MAX_PROFILE_BYTES {
        return Err(invalid(format!("{name} is too large to read")));
    }
    let text = kumosql_core::fs_paths::read_to_string(path)
        .map_err(|_| invalid(format!("{name} is not UTF-8 text")))?;
    parse_profiles(&text, &name)
}

fn same_table(profile_table: &str, wanted: &str) -> bool {
    let clean = |s: &str| s.replace('`', "").trim().to_ascii_lowercase();
    let (have, want) = (clean(profile_table), clean(wanted));
    have == want || have.ends_with(&format!(".{want}"))
}

/// The column a `table.column` selector names among `profiles`. The table may be written in full
/// or by its trailing parts, and the column may be a nested field (`orders.customer.id`). An
/// ambiguous or unmatched selector is an error.
pub fn find_column<'p>(
    profiles: &'p [DataProfile],
    selector: &str,
) -> Result<(&'p DataProfile, &'p ColumnProfile), ProfileError> {
    let selector = selector.trim();
    let mut found: Vec<(&DataProfile, &ColumnProfile)> = Vec::new();
    for (i, _) in selector.match_indices('.') {
        let (table, column) = (&selector[..i], &selector[i + 1..]);
        let column = column.replace('`', "");
        for p in profiles.iter().filter(|p| same_table(&p.table, table)) {
            for c in p
                .columns
                .iter()
                .filter(|c| c.name.eq_ignore_ascii_case(&column))
            {
                if !found
                    .iter()
                    .any(|(fp, fc)| std::ptr::eq(*fp, p) && std::ptr::eq(*fc, c))
                {
                    found.push((p, c));
                }
            }
        }
    }
    match found.len() {
        1 => Ok(found[0]),
        0 => Err(ProfileError::Invalid(format!(
            "no profiled column matches `{selector}` (write it as table.column)"
        ))),
        n => Err(ProfileError::Invalid(format!(
            "`{selector}` matches {n} profiled columns; write more of the table name"
        ))),
    }
}

/// [`check_profile_containment`] for two `table.column` selectors among `profiles`.
pub fn check_containment_in(
    profiles: &[DataProfile],
    a: &str,
    b: &str,
) -> Result<Containment, ProfileError> {
    let (pa, ca) = find_column(profiles, a)?;
    let (pb, cb) = find_column(profiles, b)?;
    Ok(check_profile_containment(pa, ca, pb, cb))
}

/// [`check_containment_in`] over the profiles of a file or folder (see [`load_profiles`]).
pub fn check_containment_file(path: &Path, a: &str, b: &str) -> Result<Containment, ProfileError> {
    let profiles = load_profiles(path)?;
    check_containment_in(&profiles, a, b)
}

/// [`check_containment_in`] over profiles parsed from JSON text.
pub fn check_containment_json(text: &str, a: &str, b: &str) -> Result<Containment, ProfileError> {
    let profiles = parse_profiles(text, "profile")?;
    check_containment_in(&profiles, a, b)
}

#[cfg(test)]
mod tests {
    use super::normalize_number;

    #[test]
    fn numbers_normalize_exactly() {
        assert_eq!(normalize_number("1"), normalize_number("1.0"));
        assert_eq!(normalize_number("1"), normalize_number("1e0"));
        assert_eq!(normalize_number("-1.50"), normalize_number("-15e-1"));
        assert_eq!(normalize_number("0.0"), "0");
        assert_eq!(normalize_number("-0"), "0");
        assert_ne!(normalize_number("10"), normalize_number("1"));
        assert_eq!(
            normalize_number("9007199254740993"),
            "9007199254740993e0".to_string()
        );
        assert_ne!(
            normalize_number("9007199254740993"),
            normalize_number("9007199254740992")
        );
        assert_eq!(normalize_number("Infinity"), "inf");
        assert!(normalize_number("abc").starts_with("text:"));
    }
}

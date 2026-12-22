//! Saved column equivalences between tables, and the crosswalk records kept beside them.
//!
//! A declaration says "`left` and `right` hold the same rows, and `left.x` is `right.y`":
//! `{"left": "p.d.a", "right": "p.d.b", "columns": [["x", "y"]], "whole": false}`.
//!
//! * `whole` false: the listed columns of the two tables hold the same rows as a bag.
//! * `whole` true: the tables are the same bag of rows; columns not listed share their name.
//!
//! A declaration is an assumption about the data, never inferred and never written to BigQuery.
//! The same store is a crosswalk between two versions of a pipeline; every entry has a `status`:
//!
//! * `equal` (the default, and every entry of a file written before statuses existed): the
//!   declaration above. Only these may enter a proof.
//! * `differs`: the listed column pairs (or, with no columns, the two tables) correspond, but
//!   their values are known to differ, for example a timezone or a rounding.
//! * `missing`: a column (`[["x", null]]` or `[[null, "y"]]`) or a table (`right` or `left` null,
//!   no columns) has no counterpart on the other side.
//!
//! `explanation` names the known-difference rule behind a `differs` or `missing` entry,
//! `evidence` is free text (a query or a link) and `verified_at` the date (`YYYY-MM-DD`) someone
//! checked the entry. `equal` declarations live in [`EQUAL_FILE`] (`equivalences.json`);
//! `differs` and `missing` records live apart in [`CROSSWALK_FILE`] (`crosswalk.json`), so that
//! nothing reading the proof file (an older KumoSQL included) can take a recorded difference for an
//! equality. The files are the ones KumoSQL (Python), the local UI and the command line share: a
//! JSON list of entries in the data folder, each `{left, right, columns, whole, status,
//! explanation, evidence, verified_at}`.
//!
//! [`validate_candidate`] checks a proposed entry in memory. File operations take the data
//! folder explicitly.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{json, Value as Json};

pub const MAX_DECLARATIONS: usize = 2000;
pub const STATUSES: [&str; 3] = ["equal", "differs", "missing"];
/// The longest name a known-difference rule may have.
pub const MAX_EXPLANATION: usize = 120;
pub const MAX_EVIDENCE: usize = 4000;
/// What a proof may assume: `equal` declarations only.
pub const EQUAL_FILE: &str = "equivalences.json";
/// `differs` and `missing` records, never read by a proof.
pub const CROSSWALK_FILE: &str = "crosswalk.json";

static LOCK: Mutex<()> = Mutex::new(());

/// An entry is invalid, or the store could not be written; the message says what to change.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct EquivalenceError(pub String);

fn invalid(text: impl Into<String>) -> EquivalenceError {
    EquivalenceError(text.into())
}

/// One column pair; one side is `None` only in a `missing` entry.
pub type ColumnPair = (Option<String>, Option<String>);

/// One saved entry: `equal` is a proof assumption, `differs` and `missing` are records only.
///
/// `left` or `right` is `None` only in a `missing` entry for a table with no counterpart.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Equivalence {
    pub left: Option<String>,
    pub right: Option<String>,
    pub columns: Vec<ColumnPair>,
    pub whole: bool,
    pub status: String,
    pub explanation: Option<String>,
    pub evidence: Option<String>,
    pub verified_at: Option<String>,
}

impl Equivalence {
    /// An `equal` declaration of column pairs.
    pub fn equal(left: &str, right: &str, columns: &[(&str, &str)], whole: bool) -> Self {
        Equivalence {
            left: Some(left.to_lowercase()),
            right: Some(right.to_lowercase()),
            columns: columns
                .iter()
                .map(|(a, b)| (Some(a.to_lowercase()), Some(b.to_lowercase())))
                .collect(),
            whole,
            status: "equal".into(),
            explanation: None,
            evidence: None,
            verified_at: None,
        }
    }

    pub fn to_json(&self) -> Json {
        json!({
            "left": self.left, "right": self.right,
            "columns": self.columns.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>(),
            "whole": self.whole, "status": self.status, "explanation": self.explanation,
            "evidence": self.evidence, "verified_at": self.verified_at,
        })
    }

    /// A `missing` entry for a whole table: one side is `None`.
    pub fn lonely(&self) -> bool {
        self.left.is_none() || self.right.is_none()
    }

    pub fn is_equal(&self) -> bool {
        self.status == "equal"
    }

    pub fn label(&self) -> String {
        let side = |v: &Option<String>| v.clone().unwrap_or_default();
        let (left, right) = (side(&self.left), side(&self.right));
        match self.status.as_str() {
            "missing" => {
                if self.lonely() {
                    return format!(
                        "{} has no counterpart",
                        self.left.as_deref().or(self.right.as_deref()).unwrap_or("")
                    );
                }
                self.columns
                    .iter()
                    .map(|(a, b)| match b {
                        None => format!("{left}.{} has no counterpart in {right}", side(a)),
                        Some(b) => format!("{right}.{b} has no counterpart in {left}"),
                    })
                    .collect::<Vec<_>>()
                    .join("; ")
            }
            "differs" => {
                let pairs = self
                    .columns
                    .iter()
                    .map(|(a, b)| format!("{} vs {}", side(a), side(b)))
                    .collect::<Vec<_>>()
                    .join(", ");
                let mut text = format!("{left} differs from {right}");
                if !pairs.is_empty() {
                    text.push_str(&format!(" ({pairs})"));
                }
                if let Some(e) = &self.explanation {
                    text.push_str(&format!(" [{e}]"));
                }
                text
            }
            _ => {
                let pairs = self
                    .columns
                    .iter()
                    .map(|(a, b)| format!("{} = {}", side(a), side(b)))
                    .collect::<Vec<_>>()
                    .join(", ");
                let mut text = format!("{left} ≡ {right}");
                if !pairs.is_empty() {
                    text.push_str(&format!(" ({pairs})"));
                }
                text
            }
        }
    }
}

// ------------------------------------------------------------------ parsing

fn clean(value: &str) -> String {
    value.trim().trim_matches('`').trim().to_string()
}

/// No counterpart: `null`, an empty string or `-`.
fn absent(value: &Json) -> bool {
    match value {
        Json::Null => true,
        Json::String(s) => matches!(clean(s).as_str(), "" | "-"),
        _ => false,
    }
}

fn name(value: &Json, what: &str) -> Result<String, EquivalenceError> {
    match value {
        Json::String(s) if !absent(value) => Ok(clean(s).to_lowercase()),
        _ => Err(invalid(format!("{what} must be a table name"))),
    }
}

fn column(value: &Json) -> Result<String, EquivalenceError> {
    match value {
        Json::String(s) if !absent(value) => Ok(clean(s).to_lowercase()),
        _ => Err(invalid("a column must be a name")),
    }
}

fn text(
    value: &Json,
    what: &str,
    limit: usize,
    one_line: bool,
) -> Result<Option<String>, EquivalenceError> {
    match value {
        Json::Null => Ok(None),
        Json::String(s) => {
            let s = s.trim();
            if s.is_empty() {
                return Ok(None);
            }
            if s.chars().count() > limit {
                return Err(invalid(format!("{what} is longer than {limit} characters")));
            }
            if one_line && (s.contains('\n') || s.contains('\r')) {
                return Err(invalid(format!("{what} must be one line")));
            }
            Ok(Some(s.to_string()))
        }
        _ => Err(invalid(format!("{what} must be text"))),
    }
}

fn date(value: &Json) -> Result<Option<String>, EquivalenceError> {
    match value {
        Json::Null => Ok(None),
        Json::String(s) if s.trim().is_empty() => Ok(None),
        Json::String(s) => {
            let s = s.trim();
            let shaped = s.len() == 10
                && s.bytes().enumerate().all(|(i, b)| {
                    if i == 4 || i == 7 {
                        b == b'-'
                    } else {
                        b.is_ascii_digit()
                    }
                });
            if !shaped {
                return Err(invalid("verified_at must be a date written YYYY-MM-DD"));
            }
            chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
                .map(|d| Some(d.format("%Y-%m-%d").to_string()))
                .map_err(|_| invalid(format!("verified_at {s} is not a calendar date")))
        }
        _ => Err(invalid("verified_at must be a date written YYYY-MM-DD")),
    }
}

/// A status as stored: `equal` when absent.
pub fn status(value: &Json) -> Result<String, EquivalenceError> {
    match value {
        Json::Null => Ok("equal".into()),
        Json::String(s) if STATUSES.contains(&s.trim().to_lowercase().as_str()) => {
            Ok(s.trim().to_lowercase())
        }
        _ => Err(invalid(format!(
            "status must be one of {}",
            STATUSES.join(", ")
        ))),
    }
}

/// Validate one entry (as written in the files, or as given to [`add`]).
pub fn parse(item: &Json) -> Result<Equivalence, EquivalenceError> {
    let Some(map) = item.as_object() else {
        return Err(invalid("an equivalence must be an object"));
    };
    let get = |k: &str| map.get(k).cloned().unwrap_or(Json::Null);
    let status = status(&get("status"))?;
    let (raw_left, raw_right) = (get("left"), get("right"));
    let lonely = status == "missing" && (absent(&raw_left) || absent(&raw_right));
    if lonely && absent(&raw_left) && absent(&raw_right) {
        return Err(invalid("name the table that has no counterpart"));
    }
    let left = if lonely && absent(&raw_left) {
        None
    } else {
        Some(name(&raw_left, "left")?)
    };
    let right = if lonely && absent(&raw_right) {
        None
    } else {
        Some(name(&raw_right, "right")?)
    };
    if left == right {
        return Err(invalid("a table is already equivalent to itself"));
    }
    let raw = match get("columns") {
        Json::Null => Vec::new(),
        Json::Array(items) => items,
        _ => {
            return Err(invalid(
                "columns must be a list of [left column, right column]",
            ))
        }
    };
    let mut pairs: Vec<ColumnPair> = Vec::new();
    for pair in raw {
        let Some([a, b]) = pair
            .as_array()
            .map(Vec::as_slice)
            .and_then(|s| <&[Json; 2]>::try_from(s).ok())
        else {
            return Err(invalid(
                "columns must be a list of [left column, right column]",
            ));
        };
        let (a, b) = if status == "missing" {
            if lonely {
                return Err(invalid("a table with no counterpart takes no columns"));
            }
            if absent(a) == absent(b) {
                return Err(invalid("a missing column has a counterpart on one side only: write LEFTCOL= or =RIGHTCOL"));
            }
            (
                if absent(a) { None } else { Some(column(a)?) },
                if absent(b) { None } else { Some(column(b)?) },
            )
        } else {
            (Some(column(a)?), Some(column(b)?))
        };
        if pairs
            .iter()
            .any(|p| (a.is_some() && a == p.0) || (b.is_some() && b == p.1))
        {
            return Err(invalid(format!(
                "column {} is listed twice",
                a.clone().or(b.clone()).unwrap_or_default()
            )));
        }
        pairs.push((a, b));
    }
    let whole = match get("whole") {
        Json::Null => false,
        Json::Bool(b) => b,
        _ => return Err(invalid("whole must be true or false")),
    };
    let explanation = text(&get("explanation"), "explanation", MAX_EXPLANATION, true)?;
    if status == "equal" {
        if pairs.is_empty() && !whole {
            return Err(invalid(
                "list the columns that are equivalent, or declare the whole table",
            ));
        }
        if explanation.is_some() {
            return Err(invalid(
                "an explanation names a known difference, so it needs status differs or missing",
            ));
        }
    } else if whole {
        return Err(invalid("whole applies only to an equal declaration"));
    } else if status == "missing" && pairs.is_empty() && !lonely {
        return Err(invalid(
            "list the columns that have no counterpart, or name only the table that has none",
        ));
    }
    Ok(Equivalence {
        left,
        right,
        columns: pairs,
        whole,
        status,
        explanation,
        evidence: text(&get("evidence"), "evidence", MAX_EVIDENCE, false)?,
        verified_at: date(&get("verified_at"))?,
    })
}

// ------------------------------------------------------------------ the files

fn file(dir: &Path, name: &str) -> PathBuf {
    dir.join(name)
}

fn read(dir: &Path, name: &str) -> Vec<Equivalence> {
    let Ok(bytes) = kumosql_core::fs_paths::read(file(dir, name)) else {
        return Vec::new();
    };
    // Like KumoSQL: a file that does not parse as a whole reads as no entries (never a guess).
    match serde_json::from_slice::<Json>(&bytes) {
        Ok(Json::Array(items)) => items
            .iter()
            .map(parse)
            .collect::<Result<Vec<_>, _>>()
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Whether both files of `dir` can be read as a whole. A missing file is an empty one. [`load`]
/// and [`load_all`] read a damaged file as no entries, so anything that writes a file back, or
/// that shows its entries to a person, asks here first.
pub fn check_files(dir: &Path) -> Result<(), EquivalenceError> {
    for name in [EQUAL_FILE, CROSSWALK_FILE] {
        let bytes = match kumosql_core::fs_paths::read(file(dir, name)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err(invalid(format!("{name} cannot be read"))),
        };
        let Ok(Json::Array(items)) = serde_json::from_slice::<Json>(&bytes) else {
            return Err(invalid(format!("{name} is not a JSON list of entries")));
        };
        for (i, item) in items.iter().enumerate() {
            parse(item).map_err(|e| invalid(format!("entry {} of {name}: {e}", i + 1)))?;
        }
    }
    Ok(())
}

/// The `equal` declarations: the only entries a proof may assume.
pub fn load(dir: &Path) -> Vec<Equivalence> {
    read(dir, EQUAL_FILE)
        .into_iter()
        .filter(Equivalence::is_equal)
        .collect()
}

fn records(dir: &Path) -> Vec<Equivalence> {
    read(dir, CROSSWALK_FILE)
        .into_iter()
        .filter(|e| !e.is_equal())
        .collect()
}

/// Every saved entry: the `equal` declarations, then the `differs` and `missing` records.
pub fn load_all(dir: &Path) -> Vec<Equivalence> {
    let mut all = load(dir);
    all.extend(records(dir));
    all
}

/// One-space indented JSON, as KumoSQL writes the store.
fn pretty(value: &Json) -> Result<Vec<u8>, EquivalenceError> {
    use serde::Serialize;
    let mut out = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b" ");
    let mut serializer = serde_json::Serializer::with_formatter(&mut out, formatter);
    value
        .serialize(&mut serializer)
        .map_err(|e| invalid(e.to_string()))?;
    Ok(out)
}

fn save(dir: &Path, name: &str, items: &[Equivalence]) -> Result<(), EquivalenceError> {
    let value = Json::Array(items.iter().map(Equivalence::to_json).collect());
    kumosql_core::fs_paths::create_dir_all(dir).map_err(|e| {
        invalid(format!(
            "cannot create {}: {e}",
            kumosql_core::fs_paths::display_path(dir)
        ))
    })?;
    let path = file(dir, name);
    let temp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    kumosql_core::fs_paths::write(&temp, pretty(&value)?).map_err(|e| {
        invalid(format!(
            "cannot write {}: {e}",
            kumosql_core::fs_paths::display_path(&temp)
        ))
    })?;
    kumosql_core::fs_paths::rename(&temp, &path).map_err(|e| {
        let _ = kumosql_core::fs_paths::remove_file(&temp);
        invalid(format!(
            "cannot write {}: {e}",
            kumosql_core::fs_paths::display_path(&path)
        ))
    })
}

/// Whether `goal` is reached from `start` following right -> left rewrites.
fn reaches(items: &[Equivalence], start: &str, goal: &str) -> bool {
    let mut seen = BTreeSet::new();
    let mut todo = vec![start.to_string()];
    while let Some(node) = todo.pop() {
        if node == goal {
            return true;
        }
        if seen.insert(node.clone()) {
            for item in items.iter().filter(|i| i.is_equal()) {
                if item.right.as_deref() == Some(node.as_str()) {
                    if let Some(left) = &item.left {
                        todo.push(left.clone());
                    }
                }
            }
        }
    }
    false
}

/// `old`'s column pairs written as `new`'s left and right, or `None` when they name other tables.
fn oriented(old: &Equivalence, new: &Equivalence) -> Option<Vec<ColumnPair>> {
    if (&old.left, &old.right) == (&new.left, &new.right) {
        return Some(old.columns.clone());
    }
    if (&old.left, &old.right) == (&new.right, &new.left) {
        return Some(
            old.columns
                .iter()
                .map(|(a, b)| (b.clone(), a.clone()))
                .collect(),
        );
    }
    None
}

/// Why `new` repeats or contradicts a saved entry, or `None`.
///
/// A table with no counterpart appears in no other entry; a whole-table `equal` declaration
/// leaves no column of that pair to differ or be missing; and a column has one entry per pair of
/// tables.
fn conflict(items: &[Equivalence], new: &Equivalence) -> Option<String> {
    for old in items {
        if old.lonely() || new.lonely() {
            let olds: BTreeSet<&String> = [&old.left, &old.right].into_iter().flatten().collect();
            let shared: BTreeSet<&String> = [&new.left, &new.right]
                .into_iter()
                .flatten()
                .filter(|n| olds.contains(n))
                .collect();
            if !shared.is_empty() && old.lonely() && new.lonely() {
                return Some(format!("{} is already saved; remove it first", new.label()));
            }
            if let Some(first) = shared.iter().next() {
                let lonely = if old.lonely() { old } else { new };
                return Some(format!(
                    "{first} is in another entry, which contradicts {}; remove one first",
                    lonely.label()
                ));
            }
            continue;
        }
        let Some(pairs) = oriented(old, new) else {
            continue;
        };
        if old.columns.is_empty() && new.columns.is_empty() && old.status == new.status {
            return Some(format!("{} is already saved; remove it first", new.label()));
        }
        if old.status != new.status && (old.is_equal() || new.is_equal()) {
            let (equal, other) = if old.is_equal() {
                (old, new)
            } else {
                (new, old)
            };
            if equal.whole {
                return Some(format!(
                    "{} says every column holds the same rows, which contradicts {}; remove one first",
                    equal.label(),
                    other.label()
                ));
            }
        }
        let lefts: BTreeSet<&String> = pairs.iter().filter_map(|(a, _)| a.as_ref()).collect();
        let rights: BTreeSet<&String> = pairs.iter().filter_map(|(_, b)| b.as_ref()).collect();
        for (a, b) in &new.columns {
            if a.as_ref().is_some_and(|a| lefts.contains(a))
                || b.as_ref().is_some_and(|b| rights.contains(b))
            {
                return Some(format!(
                    "column {} already has a {} entry ({}); remove it first",
                    a.clone().or(b.clone()).unwrap_or_default(),
                    old.status,
                    old.label()
                ));
            }
        }
    }
    None
}

/// Validate and normalize a proposed entry against existing declarations without I/O.
///
/// Supply all statuses, as returned by [`load_all`] or previous successful validations.
/// Only the candidate is parsed. Acceptance checks consistency, without proving an equality.
pub fn validate_candidate(
    existing: &[Equivalence],
    candidate: &Equivalence,
) -> Result<Equivalence, EquivalenceError> {
    let new = parse(&candidate.to_json())?;
    check_add(existing, &new)?;
    Ok(new)
}

fn check_add(existing: &[Equivalence], new: &Equivalence) -> Result<(), EquivalenceError> {
    if new.is_equal() {
        if existing
            .iter()
            .any(|old| old.is_equal() && old.right == new.right)
        {
            return Err(invalid(format!(
                "{} already has an equivalence; remove it first",
                new.right.as_deref().unwrap_or("")
            )));
        }
        if reaches(
            existing,
            new.left.as_deref().unwrap_or(""),
            new.right.as_deref().unwrap_or(""),
        ) {
            return Err(invalid(format!(
                "{} is already defined through {}",
                new.left.as_deref().unwrap_or(""),
                new.right.as_deref().unwrap_or("")
            )));
        }
    }
    if let Some(why) = conflict(existing, new) {
        return Err(invalid(why));
    }
    if existing.len() >= MAX_DECLARATIONS {
        return Err(invalid("too many equivalences"));
    }
    Ok(())
}

/// Save an entry in `dir`.
///
/// An `equal` declaration is one per `right` table, with no cycles (a table cannot be defined
/// through itself). An entry that repeats or contradicts a saved one is refused, and so is any
/// write over a file that cannot be read as a whole ([`check_files`]).
pub fn add(dir: &Path, item: &Json) -> Result<Equivalence, EquivalenceError> {
    let new = parse(item)?;
    let _held = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    check_files(dir)?;
    let mut all = load_all(dir);
    check_add(&all, &new)?;
    let file = if new.is_equal() {
        EQUAL_FILE
    } else {
        CROSSWALK_FILE
    };
    all.retain(|old| old.is_equal() == new.is_equal());
    all.push(new.clone());
    save(dir, file, &all)?;
    Ok(new)
}

/// Remove the entries for `right`; for a table with no counterpart, `right` is the table it
/// names. `left` keeps only the entries from that table. `status` keeps only that status
/// (`Some("equal")` is what the declarations page shows); `None` removes every status.
pub fn remove(
    dir: &Path,
    right: &str,
    left: Option<&str>,
    status_filter: Option<&str>,
) -> Result<bool, EquivalenceError> {
    let target = name(&json!(right), "right")?;
    let other = left.map(|l| name(&json!(l), "left")).transpose()?;
    let wanted = status_filter.map(|s| status(&json!(s))).transpose()?;
    let hit = |item: &Equivalence| -> bool {
        if wanted.as_ref().is_some_and(|w| &item.status != w) {
            return false;
        }
        if item.right.as_deref() == Some(target.as_str()) {
            return other.is_none() || item.left == other;
        }
        item.right.is_none() && item.left.as_deref() == Some(target.as_str()) && other.is_none()
    };
    let _held = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    check_files(dir)?;
    let mut removed = false;
    for (name, items) in [(EQUAL_FILE, load(dir)), (CROSSWALK_FILE, records(dir))] {
        let kept: Vec<Equivalence> = items.iter().filter(|i| !hit(i)).cloned().collect();
        if kept.len() != items.len() {
            save(dir, name, &kept)?;
            removed = true;
        }
    }
    Ok(removed)
}

/// Remove exactly the one saved entry `entry` is (its JSON, as [`load_all`] lists it), and
/// nothing else. `false` when no saved entry is exactly `entry`.
pub fn remove_entry(dir: &Path, entry: &Json) -> Result<bool, EquivalenceError> {
    let wanted = parse(entry)?;
    let _held = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    check_files(dir)?;
    let (name, items) = if wanted.is_equal() {
        (EQUAL_FILE, load(dir))
    } else {
        (CROSSWALK_FILE, records(dir))
    };
    let kept: Vec<Equivalence> = items.iter().filter(|i| **i != wanted).cloned().collect();
    if kept.len() == items.len() {
        return Ok(false);
    }
    save(dir, name, &kept)?;
    Ok(true)
}

/// The equal declarations and the crosswalk records, kept apart, each with its `label`.
pub fn listing(dir: &Path) -> Json {
    let entries: Vec<Json> = load_all(dir)
        .iter()
        .map(|e| {
            let mut v = e.to_json();
            v["label"] = json!(e.label());
            v
        })
        .collect();
    let (equal, crosswalk): (Vec<Json>, Vec<Json>) =
        entries.into_iter().partition(|e| e["status"] == "equal");
    json!({"equivalences": equal, "crosswalk": crosswalk})
}

// ------------------------------------------------------------------ lookup

/// `query` and `name` are the same table: equal, or one is the last dotted parts of the other
/// (`orders` and `raw.orders` both name `proj.raw.orders`).
pub fn names_table(query: &str, name: Option<&str>) -> bool {
    let Some(name) = name else {
        return false;
    };
    let (a, b) = (query.to_lowercase(), name.to_lowercase());
    let (a, b): (Vec<&str>, Vec<&str>) = (a.split('.').collect(), b.split('.').collect());
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    !short.is_empty() && long[long.len() - short.len()..] == short[..]
}

fn column_matches(item: &Equivalence, side: &str, column: &str, implied: bool) -> Vec<Json> {
    let found: Vec<Json> = item
        .columns
        .iter()
        .filter(|(a, b)| {
            let named = if side == "left" { a } else { b };
            named.as_deref() == Some(column)
        })
        .map(|(a, b)| json!({"left_column": a, "right_column": b, "implied": false}))
        .collect();
    if !found.is_empty() || !item.whole || !implied {
        return found;
    }
    let listed = item
        .columns
        .iter()
        .flat_map(|(a, b)| [a, b])
        .any(|n| n.as_deref() == Some(column));
    // A whole-table declaration: a column it does not list keeps its name on the other side.
    if listed {
        Vec::new()
    } else {
        vec![json!({"left_column": column, "right_column": column, "implied": true})]
    }
}

/// The entries of `items` that name `table` (on either side, by full name or its last parts) and
/// `column`.
///
/// Each result is the entry's JSON plus `label`; `matched_on`, the side `table` names (`left`,
/// `right` or `both`; `null` without `table`); `counterpart`, the table on the other side (`null`
/// when the table has none, or without `table`); and `column_matches`, one `{left_column,
/// right_column, implied}` per pair naming `column`. `implied` marks a column a whole-table
/// declaration gives the same name on both sides without listing it; that needs `table`. `status`
/// keeps only entries of that status. Results keep their saved order.
pub fn lookup(
    items: &[Equivalence],
    table: Option<&str>,
    column_name: Option<&str>,
    status_filter: Option<&str>,
) -> Result<Vec<Json>, EquivalenceError> {
    let wanted = status_filter.map(|s| status(&json!(s))).transpose()?;
    let table_name = table.map(|t| name(&json!(t), "table")).transpose()?;
    let column_name = column_name.map(|c| column(&json!(c))).transpose()?;
    let mut found = Vec::new();
    for item in items {
        if wanted.as_ref().is_some_and(|w| &item.status != w) {
            continue;
        }
        let sides: Vec<&str> = match &table_name {
            None => vec!["left", "right"],
            Some(t) => [("left", &item.left), ("right", &item.right)]
                .into_iter()
                .filter(|(_, n)| names_table(t, n.as_deref()))
                .map(|(s, _)| s)
                .collect(),
        };
        if sides.is_empty() {
            continue;
        }
        let mut matches: Vec<Json> = Vec::new();
        if let Some(c) = &column_name {
            for side in &sides {
                for m in column_matches(item, side, c, table_name.is_some()) {
                    if !matches.contains(&m) {
                        matches.push(m);
                    }
                }
            }
            if matches.is_empty() {
                continue;
            }
        }
        let mut entry = item.to_json();
        entry["label"] = json!(item.label());
        if table_name.is_none() || sides.len() == 2 {
            entry["matched_on"] = if table_name.is_none() {
                Json::Null
            } else {
                json!("both")
            };
            entry["counterpart"] = Json::Null;
        } else {
            entry["matched_on"] = json!(sides[0]);
            entry["counterpart"] = json!(if sides[0] == "left" {
                &item.right
            } else {
                &item.left
            });
        }
        entry["column_matches"] = Json::Array(matches);
        found.push(entry);
    }
    Ok(found)
}

/// [`lookup`] over every entry saved in `dir`.
pub fn lookup_saved(
    dir: &Path,
    table: Option<&str>,
    column_name: Option<&str>,
    status_filter: Option<&str>,
) -> Result<Vec<Json>, EquivalenceError> {
    lookup(&load_all(dir), table, column_name, status_filter)
}

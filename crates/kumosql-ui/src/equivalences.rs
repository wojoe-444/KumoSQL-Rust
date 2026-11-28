//! Saved equivalence declarations and crosswalk records (`/api/equivalences`).
//!
//! An `equal` entry says two tables (or some of their columns) hold the same values: it is what a
//! proof may assume, kept in `equivalences.json`. `differs` and `missing` entries record known
//! differences and tables or columns with no counterpart; they live in `crosswalk.json` and are
//! never read by a proof. Both files are in the data folder.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{json, Value};

pub const MAX_DECLARATIONS: usize = 2000;
pub const STATUSES: &[&str] = &["equal", "differs", "missing"];
pub const MAX_EXPLANATION: usize = 120;
pub const MAX_EVIDENCE: usize = 4000;
pub const EQUAL_FILE: &str = "equivalences.json";
pub const CROSSWALK_FILE: &str = "crosswalk.json";

static LOCK: Mutex<()> = Mutex::new(());

/// One saved entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Equivalence {
    pub left: Option<String>,
    pub right: Option<String>,
    pub columns: Vec<(Option<String>, Option<String>)>,
    pub whole: bool,
    pub status: String,
    pub explanation: Option<String>,
    pub evidence: Option<String>,
    pub verified_at: Option<String>,
}

impl Equivalence {
    pub fn to_json(&self) -> Value {
        json!({
            "left": self.left, "right": self.right,
            "columns": self.columns.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>(),
            "whole": self.whole, "status": self.status, "explanation": self.explanation,
            "evidence": self.evidence, "verified_at": self.verified_at,
        })
    }

    /// A `missing` entry for a whole table: one side is absent.
    pub fn lonely(&self) -> bool {
        self.left.is_none() || self.right.is_none()
    }

    fn side(value: &Option<String>) -> &str {
        value.as_deref().unwrap_or("")
    }

    pub fn label(&self) -> String {
        let (left, right) = (Self::side(&self.left), Self::side(&self.right));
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
                        None => format!("{left}.{} has no counterpart in {right}", Self::side(a)),
                        Some(b) => format!("{right}.{b} has no counterpart in {left}"),
                    })
                    .collect::<Vec<_>>()
                    .join("; ")
            }
            "differs" => {
                let pairs = self
                    .columns
                    .iter()
                    .map(|(a, b)| format!("{} vs {}", Self::side(a), Self::side(b)))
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
                    .map(|(a, b)| format!("{} = {}", Self::side(a), Self::side(b)))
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

fn clean(value: &str) -> String {
    value.trim().trim_matches('`').trim().to_string()
}

fn absent(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(s) => matches!(clean(s).as_str(), "" | "-"),
        _ => false,
    }
}

fn name(value: &Value, what: &str) -> Result<String, String> {
    match value {
        Value::String(s) if !absent(value) => Ok(clean(s).to_lowercase()),
        _ => Err(format!("{what} must be a table name")),
    }
}

fn column(value: &Value) -> Result<String, String> {
    match value {
        Value::String(s) if !absent(value) => Ok(clean(s).to_lowercase()),
        _ => Err("a column must be a name".into()),
    }
}

fn text(value: &Value, what: &str, limit: usize, one_line: bool) -> Result<Option<String>, String> {
    match value {
        Value::Null => Ok(None),
        Value::String(s) => {
            let s = s.trim();
            if s.is_empty() {
                return Ok(None);
            }
            if s.chars().count() > limit {
                return Err(format!("{what} is longer than {limit} characters"));
            }
            if one_line && (s.contains('\n') || s.contains('\r')) {
                return Err(format!("{what} must be one line"));
            }
            Ok(Some(s.to_string()))
        }
        _ => Err(format!("{what} must be text")),
    }
}

fn date(value: &Value) -> Result<Option<String>, String> {
    match value {
        Value::Null => Ok(None),
        Value::String(s) if s.trim().is_empty() => Ok(None),
        Value::String(s) => {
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
                return Err("verified_at must be a date written YYYY-MM-DD".into());
            }
            chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
                .map(|d| Some(d.format("%Y-%m-%d").to_string()))
                .map_err(|_| format!("verified_at {s} is not a calendar date"))
        }
        _ => Err("verified_at must be a date written YYYY-MM-DD".into()),
    }
}

fn status(value: &Value) -> Result<String, String> {
    match value {
        Value::Null => Ok("equal".into()),
        Value::String(s) if STATUSES.contains(&s.trim().to_lowercase().as_str()) => {
            Ok(s.trim().to_lowercase())
        }
        _ => Err(format!("status must be one of {}", STATUSES.join(", "))),
    }
}

/// Validate one entry.
pub fn parse(item: &Value) -> Result<Equivalence, String> {
    let Some(map) = item.as_object() else {
        return Err("an equivalence must be an object".into());
    };
    let get = |k: &str| map.get(k).cloned().unwrap_or(Value::Null);
    let status = status(&get("status"))?;
    let (raw_left, raw_right) = (get("left"), get("right"));
    let lonely = status == "missing" && (absent(&raw_left) || absent(&raw_right));
    if lonely && absent(&raw_left) && absent(&raw_right) {
        return Err("name the table that has no counterpart".into());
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
        return Err("a table is already equivalent to itself".into());
    }
    let raw = match get("columns") {
        Value::Null => Vec::new(),
        Value::Array(items) => items,
        _ => return Err("columns must be a list of [left column, right column]".into()),
    };
    let mut pairs: Vec<(Option<String>, Option<String>)> = Vec::new();
    for pair in raw {
        let Some([a, b]) = pair
            .as_array()
            .map(Vec::as_slice)
            .and_then(|s| <&[Value; 2]>::try_from(s).ok())
        else {
            return Err("columns must be a list of [left column, right column]".into());
        };
        let (a, b) = if status == "missing" {
            if lonely {
                return Err("a table with no counterpart takes no columns".into());
            }
            if absent(a) == absent(b) {
                return Err("a missing column has a counterpart on one side only: write LEFTCOL= or =RIGHTCOL".into());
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
            return Err(format!(
                "column {} is listed twice",
                a.clone().or(b.clone()).unwrap_or_default()
            ));
        }
        pairs.push((a, b));
    }
    let whole = match get("whole") {
        Value::Null => false,
        Value::Bool(b) => b,
        _ => return Err("whole must be true or false".into()),
    };
    let explanation = text(&get("explanation"), "explanation", MAX_EXPLANATION, true)?;
    if status == "equal" {
        if pairs.is_empty() && !whole {
            return Err("list the columns that are equivalent, or declare the whole table".into());
        }
        if explanation.is_some() {
            return Err(
                "an explanation names a known difference, so it needs status differs or missing"
                    .into(),
            );
        }
    } else if whole {
        return Err("whole applies only to an equal declaration".into());
    } else if status == "missing" && pairs.is_empty() && !lonely {
        return Err(
            "list the columns that have no counterpart, or name only the table that has none"
                .into(),
        );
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

fn file(dir: &Path, name: &str) -> PathBuf {
    dir.join(name)
}

fn read(dir: &Path, name: &str) -> Vec<Equivalence> {
    let Ok(bytes) = std::fs::read(file(dir, name)) else {
        return Vec::new();
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Array(items)) => items.iter().filter_map(|i| parse(i).ok()).collect(),
        _ => Vec::new(),
    }
}

/// The `equal` declarations: the only entries a proof may assume.
pub fn load(dir: &Path) -> Vec<Equivalence> {
    read(dir, EQUAL_FILE)
        .into_iter()
        .filter(|e| e.status == "equal")
        .collect()
}

fn records(dir: &Path) -> Vec<Equivalence> {
    read(dir, CROSSWALK_FILE)
        .into_iter()
        .filter(|e| e.status != "equal")
        .collect()
}

/// Every saved entry: the `equal` declarations, then the `differs` and `missing` records.
pub fn load_all(dir: &Path) -> Vec<Equivalence> {
    let mut all = load(dir);
    all.extend(records(dir));
    all
}

fn save(dir: &Path, name: &str, items: &[Equivalence]) -> Result<(), String> {
    let value = Value::Array(items.iter().map(Equivalence::to_json).collect());
    crate::live::write_json(&file(dir, name), &value).map_err(|e| e.to_string())
}

fn reaches(items: &[Equivalence], start: &str, goal: &str) -> bool {
    let mut seen = std::collections::BTreeSet::new();
    let mut todo = vec![start.to_string()];
    while let Some(node) = todo.pop() {
        if node == goal {
            return true;
        }
        if seen.insert(node.clone()) {
            for item in items.iter().filter(|i| i.status == "equal") {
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

fn oriented(old: &Equivalence, new: &Equivalence) -> Option<Vec<(Option<String>, Option<String>)>> {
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

fn conflict(items: &[Equivalence], new: &Equivalence) -> Option<String> {
    for old in items {
        if old.lonely() || new.lonely() {
            let olds: std::collections::BTreeSet<&String> =
                [&old.left, &old.right].into_iter().flatten().collect();
            let shared: Vec<&String> = [&new.left, &new.right]
                .into_iter()
                .flatten()
                .filter(|n| olds.contains(n))
                .collect();
            if !shared.is_empty() && old.lonely() && new.lonely() {
                return Some(format!("{} is already saved; remove it first", new.label()));
            }
            if let Some(first) = shared.iter().min() {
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
        if old.status != new.status && (old.status == "equal" || new.status == "equal") {
            let (equal, other) = if old.status == "equal" {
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
        let lefts: Vec<&String> = pairs.iter().filter_map(|(a, _)| a.as_ref()).collect();
        let rights: Vec<&String> = pairs.iter().filter_map(|(_, b)| b.as_ref()).collect();
        for (a, b) in &new.columns {
            if a.as_ref().is_some_and(|a| lefts.contains(&a))
                || b.as_ref().is_some_and(|b| rights.contains(&b))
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

/// Save an entry; one that repeats or contradicts a saved one is refused.
pub fn add(dir: &Path, item: &Value) -> Result<Equivalence, String> {
    let new = parse(item)?;
    let _held = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (mut equal, mut crosswalk) = (load(dir), records(dir));
    if new.status == "equal" {
        if equal.iter().any(|old| old.right == new.right) {
            return Err(format!(
                "{} already has an equivalence; remove it first",
                new.right.as_deref().unwrap_or("")
            ));
        }
        if reaches(
            &equal,
            new.left.as_deref().unwrap_or(""),
            new.right.as_deref().unwrap_or(""),
        ) {
            return Err(format!(
                "{} is already defined through {}",
                new.left.as_deref().unwrap_or(""),
                new.right.as_deref().unwrap_or("")
            ));
        }
    }
    let all: Vec<Equivalence> = equal.iter().chain(&crosswalk).cloned().collect();
    if let Some(why) = conflict(&all, &new) {
        return Err(why);
    }
    if all.len() >= MAX_DECLARATIONS {
        return Err("too many equivalences".into());
    }
    if new.status == "equal" {
        equal.push(new.clone());
        save(dir, EQUAL_FILE, &equal)?;
    } else {
        crosswalk.push(new.clone());
        save(dir, CROSSWALK_FILE, &crosswalk)?;
    }
    Ok(new)
}

/// Remove the entries for `right` (for a table with no counterpart, the table it names); `left`
/// keeps only entries from that table, and `status` (`equal` by default) only that status.
pub fn remove(
    dir: &Path,
    right: &Value,
    left: &Value,
    status_value: &Value,
) -> Result<bool, String> {
    let target = name(right, "right")?;
    let other = if left.is_null() {
        None
    } else {
        Some(name(left, "left")?)
    };
    let wanted = if status_value.is_null() {
        "equal".to_string()
    } else {
        status(status_value)?
    };
    let hit = |item: &Equivalence| -> bool {
        if item.status != wanted {
            return false;
        }
        if item.right.as_deref() == Some(target.as_str()) {
            return other.is_none() || item.left == other;
        }
        item.right.is_none() && item.left.as_deref() == Some(target.as_str()) && other.is_none()
    };
    let _held = LOCK.lock().unwrap_or_else(|e| e.into_inner());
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

/// Remove exactly the one saved entry `entry` is (as [`load_all`] lists it).
pub fn remove_entry(dir: &Path, entry: &Value) -> Result<bool, String> {
    let wanted = parse(entry)?;
    let _held = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (name, items) = if wanted.status == "equal" {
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

/// `GET /api/equivalences`: the equal declarations and the crosswalk records, kept apart.
pub fn listing(dir: &Path) -> Value {
    let entries: Vec<Value> = load_all(dir)
        .iter()
        .map(|e| {
            let mut v = e.to_json();
            v["label"] = json!(e.label());
            v
        })
        .collect();
    let (equal, crosswalk): (Vec<Value>, Vec<Value>) =
        entries.into_iter().partition(|e| e["status"] == "equal");
    json!({"equivalences": equal, "crosswalk": crosswalk})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_lists_and_removes() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let added = add(
            d,
            &json!({"left": "p.d.a", "right": "p.d.b", "columns": [["x", "y"]]}),
        )
        .unwrap();
        assert_eq!(added.right.as_deref(), Some("p.d.b"));
        assert_eq!(listing(d)["equivalences"][0]["right"], "p.d.b");
        assert!(remove(d, &json!("p.d.b"), &Value::Null, &Value::Null).unwrap());
        assert_eq!(listing(d)["equivalences"], json!([]));
    }

    #[test]
    fn crosswalk_records_are_kept_apart_and_removed_one_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        add(
            d,
            &json!({"left": "old.orders", "right": "mart.orders", "columns": [["amt", "amount"]]}),
        )
        .unwrap();
        add(d, &json!({"left": "old.orders", "right": "mart.orders", "columns": [["ts", "ts_est"]], "status": "differs",
                       "explanation": "timezone_utc_vs_est", "evidence": "SELECT 1", "verified_at": "2026-11-20"})).unwrap();
        add(d, &json!({"left": "old.orders", "right": "mart.orders", "columns": [["note", "note_text"]], "status": "differs"})).unwrap();
        add(d, &json!({"left": "old.orders", "right": "mart.orders", "columns": [["legacy", null]], "status": "missing"})).unwrap();
        add(d, &json!({"left": "old.weekly", "right": null, "status": "missing", "explanation": "retired"})).unwrap();
        let listed = listing(d);
        assert_eq!(
            listed["equivalences"][0]["label"],
            "old.orders ≡ mart.orders (amt = amount)"
        );
        let records = listed["crosswalk"].as_array().unwrap().clone();
        assert_eq!(records.len(), 4);
        assert_eq!(
            records[0]["label"],
            "old.orders differs from mart.orders (ts vs ts_est) [timezone_utc_vs_est]"
        );
        assert_eq!(records[3]["label"], "old.weekly has no counterpart");
        assert!(remove_entry(d, &records[0]).unwrap());
        assert!(!remove_entry(d, &records[0]).unwrap());
        assert_eq!(listing(d)["crosswalk"].as_array().unwrap().len(), 3);
        assert!(remove_entry(
            d,
            &json!({"left": "a", "right": "a", "columns": [["x", "y"]]})
        )
        .is_err());
        // a repeated or contradicting entry is refused
        assert!(add(
            d,
            &json!({"left": "old.orders", "right": "mart.orders", "columns": [["amt", "x"]]})
        )
        .is_err());
        assert!(add(
            d,
            &json!({"left": "old.weekly", "right": "new.weekly", "whole": true})
        )
        .is_err());
    }

    #[test]
    fn invalid_entries_are_refused() {
        for bad in [
            json!({"left": "a", "right": "b"}),
            json!({"left": "a", "right": "b", "whole": true, "explanation": "x"}),
            json!({"left": "a", "right": "b", "columns": [["x", "y"]], "verified_at": "2026-02-30"}),
            json!({"left": "a", "right": "b", "columns": [["x", "y"], ["x", "z"]]}),
            json!({"left": "-", "right": "", "status": "missing"}),
            json!({"left": "a", "right": "b", "status": "maybe", "columns": [["x", "y"]]}),
        ] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
    }
}

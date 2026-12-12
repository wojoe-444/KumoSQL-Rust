//! The case file format (see `docs/four-mode-harness.md`) and its loader.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::Value as Json;

/// What the pair really is, as reasoned independently of the prover.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Expected {
    Equivalent,
    Different,
    Invalid,
    Unknown,
}

/// The four input modes, weakest first. Each mode adds inputs to the one before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Sql,
    Schema,
    Project,
    Contracts,
}

impl Mode {
    pub const ALL: [Mode; 4] = [Mode::Sql, Mode::Schema, Mode::Project, Mode::Contracts];

    pub fn name(self) -> &'static str {
        match self {
            Mode::Sql => "sql",
            Mode::Schema => "schema",
            Mode::Project => "project",
            Mode::Contracts => "contracts",
        }
    }

    pub fn parse(name: &str) -> Option<Mode> {
        Mode::ALL.into_iter().find(|m| m.name() == name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Split {
    Development,
    HeldOut,
}

impl Split {
    pub fn name(self) -> &'static str {
        match self {
            Split::Development => "development",
            Split::HeldOut => "held_out",
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Witness {
    #[serde(default)]
    pub tables: IndexMap<String, Vec<IndexMap<String, Json>>>,
    #[serde(default)]
    pub left_bag: Vec<Vec<Json>>,
    #[serde(default)]
    pub right_bag: Vec<Vec<Json>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ForeignKeyFact {
    pub columns: Vec<String>,
    pub parent: String,
    pub parent_columns: Vec<String>,
}

/// Facts an explicit contract states (`x_contracts`).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Contracts {
    #[serde(default)]
    pub not_null: IndexMap<String, Vec<String>>,
    #[serde(default)]
    pub unique_keys: IndexMap<String, Vec<Vec<String>>>,
    #[serde(default)]
    pub foreign_keys: IndexMap<String, Vec<ForeignKeyFact>>,
}

impl Contracts {
    pub fn is_empty(&self) -> bool {
        self.not_null.values().all(Vec::is_empty)
            && self.unique_keys.values().all(Vec::is_empty)
            && self.foreign_keys.values().all(Vec::is_empty)
    }
}

/// A case file as it is written. Unknown fields are ignored.
#[derive(Debug, Deserialize)]
struct Raw {
    id: String,
    family: String,
    left_sql: String,
    right_sql: String,
    expected: Expected,
    weakest_mode: Mode,
    split: Split,
    #[serde(default)]
    schema: IndexMap<String, IndexMap<String, String>>,
    #[serde(default)]
    witness: Option<Witness>,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    x_contracts: Contracts,
    #[serde(default)]
    x_project_models: IndexMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct Case {
    pub id: String,
    pub family: String,
    pub left_sql: String,
    pub right_sql: String,
    pub expected: Expected,
    pub weakest_mode: Mode,
    pub split: Split,
    /// Lower-cased table -> lower-cased column -> upper-cased type, in declaration order.
    pub schema: IndexMap<String, IndexMap<String, String>>,
    pub witness: Option<Witness>,
    pub notes: String,
    pub contracts: Contracts,
    pub project_models: IndexMap<String, String>,
    /// Which corpus the case came from (`smoke` or `corpus`).
    pub origin: &'static str,
    /// Both sides are the same text, ignoring case and whitespace.
    pub identity: bool,
}

fn squash(sql: &str) -> String {
    sql.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn parse_case(text: &str, origin: &'static str) -> Result<Case, String> {
    let raw: Raw = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let schema = raw
        .schema
        .into_iter()
        .map(|(table, columns)| {
            (
                table.to_lowercase(),
                columns
                    .into_iter()
                    .map(|(c, t)| (c.to_lowercase(), t.trim().to_uppercase()))
                    .collect(),
            )
        })
        .collect();
    let identity = squash(&raw.left_sql) == squash(&raw.right_sql);
    Ok(Case {
        id: raw.id,
        family: raw.family,
        left_sql: raw.left_sql,
        right_sql: raw.right_sql,
        expected: raw.expected,
        weakest_mode: raw.weakest_mode,
        split: raw.split,
        schema,
        witness: raw.witness,
        notes: raw.notes,
        contracts: raw.x_contracts,
        project_models: raw.x_project_models,
        origin,
        identity,
    })
}

/// One value as text, numbers by value. A string that spells a plain decimal number is read as
/// that number, because a `NUMERIC` result is rendered as text while a fixture may write a number.
fn norm(v: &Json) -> String {
    fn number(f: f64) -> String {
        if f.fract() == 0.0 && f.abs() < 9.0e15 {
            format!("n{}", f as i64)
        } else {
            format!("n{f:.11e}")
        }
    }
    match v {
        Json::Number(n) => n.as_f64().map(number).unwrap_or_else(|| format!("n{n}")),
        Json::String(s) => {
            let plain = !s.is_empty()
                && s.chars()
                    .all(|c| c.is_ascii_digit() || matches!(c, '-' | '.'))
                && s.chars().any(|c| c.is_ascii_digit());
            match s.parse::<f64>() {
                Ok(f) if plain => number(f),
                _ => format!("s{s:?}"),
            }
        }
        other => other.to_string(),
    }
}

/// Rows as sorted canonical text, so two bags compare regardless of row order.
pub fn canonical_bag(rows: &[Vec<Json>]) -> Vec<String> {
    let mut out: Vec<String> = rows
        .iter()
        .map(|r| r.iter().map(norm).collect::<Vec<_>>().join("\u{1f}"))
        .collect();
    out.sort();
    out
}

fn validate(case: &Case) -> Result<(), String> {
    let ok_id = !case.id.is_empty()
        && case
            .id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
    if !ok_id {
        return Err(format!(
            "id {:?} must use letters, digits, _, - or .",
            case.id
        ));
    }
    if case.family.trim().is_empty() {
        return Err("family is empty".into());
    }
    if case.notes.trim().is_empty() {
        return Err("notes must give the provenance and reasoning of the expected answer".into());
    }
    if case.left_sql.trim().is_empty() || case.right_sql.trim().is_empty() {
        return Err("left_sql and right_sql must not be empty".into());
    }
    for (table, columns) in &case.schema {
        for (column, ty) in columns {
            if ty.is_empty() {
                return Err(format!("schema {table}.{column} has no type"));
            }
        }
    }
    if let Some(w) = &case.witness {
        for (table, rows) in &w.tables {
            let Some(columns) = case.schema.get(&table.to_lowercase()) else {
                continue;
            };
            for row in rows {
                for column in row.keys() {
                    if !columns.contains_key(&column.to_lowercase()) {
                        return Err(format!(
                            "witness row of {table} has unknown column {column}"
                        ));
                    }
                }
            }
        }
        let same = canonical_bag(&w.left_bag) == canonical_bag(&w.right_bag);
        match case.expected {
            Expected::Different if same => {
                return Err("expected different, but the witness bags are equal".into())
            }
            Expected::Equivalent if !same => {
                return Err("expected equivalent, but the witness bags differ".into())
            }
            _ => {}
        }
    }
    if !case.contracts.is_empty() {
        for table in case
            .contracts
            .not_null
            .keys()
            .chain(case.contracts.unique_keys.keys())
            .chain(case.contracts.foreign_keys.keys())
        {
            if !case.schema.contains_key(&table.to_lowercase()) {
                return Err(format!("x_contracts names table {table} outside schema"));
            }
        }
    }
    Ok(())
}

fn json_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.extension().is_some_and(|e| e == "json")
                && !p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with('_'))
        })
        .collect();
    files.sort();
    Ok(files)
}

/// Every case under `dir`, or every problem found (a bad file never disappears silently).
pub fn load_dir(dir: &Path, origin: &'static str) -> Result<Vec<Case>, Vec<String>> {
    let files = json_files(dir).map_err(|e| vec![e])?;
    let mut cases = Vec::new();
    let mut problems = Vec::new();
    for path in files {
        let label = path.file_name().unwrap().to_string_lossy().into_owned();
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                problems.push(format!("{label}: {e}"));
                continue;
            }
        };
        match parse_case(&text, origin).and_then(|c| validate(&c).map(|()| c)) {
            Ok(case) => cases.push(case),
            Err(e) => problems.push(format!("{label}: {e}")),
        }
    }
    let mut seen = BTreeSet::new();
    for case in &cases {
        if !seen.insert(case.id.clone()) {
            problems.push(format!("duplicate id {}", case.id));
        }
    }
    if problems.is_empty() {
        Ok(cases)
    } else {
        Err(problems)
    }
}

/// The smoke set this harness owns.
pub fn smoke_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/four_mode_smoke")
}

/// The shared analyst corpus owned by another issue, when it exists in this checkout.
pub fn corpus_dir() -> Option<PathBuf> {
    let dir =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../kumosql-prover/tests/fixtures/bigquery_v1");
    dir.is_dir().then_some(dir)
}

/// Smoke cases plus the shared corpus when present. A corpus id that repeats a smoke id is an error.
pub fn load_all() -> Result<Vec<Case>, Vec<String>> {
    let mut cases = load_dir(&smoke_dir(), "smoke")?;
    if let Some(dir) = corpus_dir() {
        let corpus = load_dir(&dir, "corpus")?;
        let ids: BTreeMap<&str, ()> = cases.iter().map(|c| (c.id.as_str(), ())).collect();
        let clash: Vec<String> = corpus
            .iter()
            .filter(|c| ids.contains_key(c.id.as_str()))
            .map(|c| format!("corpus id {} repeats a smoke id", c.id))
            .collect();
        if !clash.is_empty() {
            return Err(clash);
        }
        cases.extend(corpus);
    }
    Ok(cases)
}

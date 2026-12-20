//! The case file format (see `docs/four-mode-harness.md`) and its loader.
//!
//! Two spellings of the same facts are read: this harness's own `x_contracts` / `x_project_models`
//! (the smoke set) and the canonical `contracts` array / `project_models` map of the shared
//! analyst corpus (#93). Both decode to the same [`Contracts`] and model map. Anything the decoder
//! cannot read with certainty fails the load or is recorded as a gap: a fact is never guessed,
//! dropped or merged with another spelling of itself.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use kumosql::prover::schema::{base_type, normalize_table_key};
use serde::Deserialize;
use serde_json::Value as Json;

use super::shape::{physical_names, table_key};

/// The model names the two sides of a case take inside the project adapter. A case's own models
/// may not use them.
pub const LEFT_MODEL: &str = "four_mode_case_left";
pub const RIGHT_MODEL: &str = "four_mode_case_right";

/// Table (normalized dotted name) -> column (lower-case) -> type (upper-case), in declaration order.
pub type Schema = IndexMap<String, IndexMap<String, String>>;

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

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForeignKeyFact {
    pub columns: Vec<String>,
    pub parent: String,
    pub parent_columns: Vec<String>,
}

/// Facts an explicit contract states, from either spelling. After loading, table names are
/// normalized dotted keys and column names are lower-case.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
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

    fn add_not_null(&mut self, table: &str, column: &str) {
        let list = self.not_null.entry(table.into()).or_default();
        if !list.iter().any(|c| c == column) {
            list.push(column.into());
        }
    }

    fn add_unique_key(&mut self, table: &str, key: Vec<String>) {
        let list = self.unique_keys.entry(table.into()).or_default();
        if !list.contains(&key) {
            list.push(key);
        }
    }

    fn add_foreign_key(&mut self, table: &str, fk: ForeignKeyFact) {
        let list = self.foreign_keys.entry(table.into()).or_default();
        if !list.contains(&fk) {
            list.push(fk);
        }
    }

    /// Whether every column of `key` is declared NOT NULL on `table`.
    fn key_is_not_null(&self, table: &str, key: &[String]) -> bool {
        self.not_null
            .get(table)
            .is_some_and(|cols| key.iter().all(|k| cols.contains(k)))
    }
}

/// A case file as it is written. Unknown top-level fields are ignored; the fields that carry
/// facts are decoded strictly.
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
    /// Canonical spelling of the shared corpus: an array of `{kind, table, columns}`.
    #[serde(default)]
    contracts: Option<Json>,
    /// Canonical spelling of the shared corpus: a map table -> SELECT.
    #[serde(default)]
    project_models: Option<IndexMap<String, String>>,
    /// This harness's own spelling, kept for the smoke set.
    #[serde(default)]
    x_contracts: Option<Contracts>,
    #[serde(default)]
    x_project_models: Option<IndexMap<String, String>>,
    #[serde(default)]
    format_version: Option<u64>,
    #[serde(default)]
    mode_verdicts: Option<IndexMap<String, Expected>>,
    #[serde(default)]
    below_mode_witness: Option<Witness>,
    /// This harness's own field: exact texts of prover assumptions the case discharges as an
    /// authorized premise.
    #[serde(default)]
    x_discharged_assumptions: Option<Vec<String>>,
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
    /// Normalized table -> lower-cased column -> upper-cased type, in declaration order.
    pub schema: Schema,
    pub witness: Option<Witness>,
    pub notes: String,
    pub contracts: Contracts,
    /// Why the contracts adapter cannot take the facts the case states: a kind it has no adapter
    /// for, or NULL semantics it cannot express. A case with a gap is `unsupported` in `contracts`
    /// mode, and none of its facts reach any other mode.
    pub contract_gaps: Vec<String>,
    /// Upstream models by normalized dotted name.
    pub project_models: IndexMap<String, String>,
    /// What an ideal engine answers in each mode, indexed by `Mode as usize`.
    pub mode_expected: [Expected; 4],
    /// A database that breaks the facts of `weakest_mode`, on which the bags differ.
    pub below_mode_witness: Option<Witness>,
    /// Which corpus the case came from (`smoke` or `corpus`).
    pub origin: &'static str,
    /// Both sides are the same text up to whitespace outside quotes. Case counts: a name or a
    /// string literal that differs only by case makes a different query.
    pub identity: bool,
    /// Prover assumptions the case states as discharged, by exact text. A proof that lists one
    /// rests on an authorized premise and is conditional, never an assertion-free proof.
    pub discharged: Vec<String>,
    /// Ambiguous table references are unsupported in every mode.
    pub name_gaps: Vec<String>,
}

impl Case {
    /// What an ideal engine answers with exactly the inputs of `mode`.
    pub fn expected_in(&self, mode: Mode) -> Expected {
        self.mode_expected[mode as usize]
    }
}

/// The text with whitespace outside quotes collapsed and nothing else changed. Case is kept: a
/// name or a string literal that differs only by case is a different query, so two sides are the
/// same pair only when they agree exactly.
pub fn exact_text(sql: &str) -> String {
    let mut out = String::new();
    let mut quote: Option<char> = None;
    let mut gap = false;
    let mut chars = sql.chars();
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            out.push(c);
            if c == '\\' {
                out.extend(chars.next());
            } else if c == q {
                quote = None;
            }
            continue;
        }
        if c.is_whitespace() {
            gap = !out.is_empty();
            continue;
        }
        if gap {
            out.push(' ');
            gap = false;
        }
        if matches!(c, '\'' | '"' | '`') {
            quote = Some(c);
        }
        out.push(c);
    }
    out
}

fn normalize_schema(raw: IndexMap<String, IndexMap<String, String>>) -> Result<Schema, String> {
    let mut schema = Schema::new();
    for (table, columns) in raw {
        let key = normalize_table_key(&table);
        if key.is_empty() {
            return Err(format!("schema table {table:?} has no name"));
        }
        let mut out = IndexMap::new();
        for (column, ty) in columns {
            let name = column.to_lowercase();
            if out.insert(name.clone(), ty.trim().to_uppercase()).is_some() {
                return Err(format!(
                    "schema {table} lists column {name} twice (names compare case-insensitively)"
                ));
            }
        }
        if schema.insert(key.clone(), out).is_some() {
            return Err(format!(
                "schema lists table {key} twice after removing quotes"
            ));
        }
    }
    Ok(schema)
}

/// The table's columns in `schema`, or why the table is not there. A table is found by its
/// exact normalized name only: a suffix match could pick a different table.
fn schema_table<'a>(
    schema: &'a Schema,
    table: &str,
    at: &str,
) -> Result<(String, &'a IndexMap<String, String>), String> {
    let key = normalize_table_key(table);
    schema
        .get(&key)
        .map(|columns| (key, columns))
        .ok_or_else(|| format!("{at} names table {table}, which is not in the schema"))
}

fn check_columns(
    columns: &IndexMap<String, String>,
    names: &[String],
    table: &str,
    at: &str,
) -> Result<(), String> {
    if names.is_empty() {
        return Err(format!("{at} on {table} lists no columns"));
    }
    for (i, name) in names.iter().enumerate() {
        if name.trim().is_empty() {
            return Err(format!("{at} on {table} has an empty column name"));
        }
        if !columns.contains_key(name) {
            return Err(format!(
                "{at} names column {table}.{name}, which is not in the schema"
            ));
        }
        if names[..i].contains(name) {
            return Err(format!("{at} on {table} lists column {name} twice"));
        }
    }
    Ok(())
}

/// Decode the canonical `contracts` array: `{kind, table, columns}` per fact, with an optional
/// `null_semantics` of `equal` (the default, how the prover reads a key) or `distinct`.
///
/// A malformed fact is an error. A well-formed fact the adapter cannot express exactly (an
/// unknown kind, or a key whose NULLs are distinct on columns not declared NOT NULL) becomes a
/// gap instead of being dropped, weakened or encoded as something else.
fn decode_contracts(value: &Json, schema: &Schema) -> Result<(Contracts, Vec<String>), String> {
    let entries = value
        .as_array()
        .ok_or("contracts must be an array of {kind, table, columns} objects")?;
    let mut out = Contracts::default();
    let mut gaps = Vec::new();
    let mut distinct_keys: Vec<(String, Vec<String>)> = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        let at = format!("contracts[{i}]");
        let object = entry
            .as_object()
            .ok_or_else(|| format!("{at} is not an object"))?;
        if let Some(extra) = object
            .keys()
            .find(|k| !matches!(k.as_str(), "kind" | "table" | "columns" | "null_semantics"))
        {
            return Err(format!(
                "{at} has the unknown field {extra:?}; a field that may change what a fact means is never ignored"
            ));
        }
        let text = |field: &str| -> Result<String, String> {
            object
                .get(field)
                .and_then(Json::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
                .ok_or_else(|| format!("{at} needs a non-empty string {field}"))
        };
        let kind = text("kind")?;
        let table = text("table")?;
        let columns: Vec<String> = object
            .get("columns")
            .and_then(Json::as_array)
            .ok_or_else(|| format!("{at} needs a columns array"))?
            .iter()
            .map(|c| {
                c.as_str()
                    .map(str::to_lowercase)
                    .ok_or_else(|| format!("{at} has a column that is not a string"))
            })
            .collect::<Result<_, _>>()?;
        let (key, schema_columns) = schema_table(schema, &table, &at)?;
        check_columns(schema_columns, &columns, &key, &at)?;
        let nulls = match object.get("null_semantics") {
            None => None,
            Some(Json::String(s)) if s == "equal" || s == "distinct" => Some(s.as_str()),
            Some(other) => {
                return Err(format!(
                    "{at} has null_semantics {other}, which is neither \"equal\" nor \"distinct\""
                ))
            }
        };
        match kind.as_str() {
            "unique_key" => {
                if nulls == Some("distinct") {
                    distinct_keys.push((key, columns));
                } else {
                    out.add_unique_key(&key, columns);
                }
            }
            "not_null" => {
                if nulls.is_some() {
                    return Err(format!("{at}: null_semantics belongs to unique_key facts"));
                }
                for column in &columns {
                    out.add_not_null(&key, column);
                }
            }
            other => gaps.push(format!(
                "{at}: no adapter for the contract kind {other:?} (known: unique_key, not_null)"
            )),
        }
    }
    // A key that treats NULLs as distinct says less than the prover's key (NULLs equal), unless
    // its columns can never be NULL. Encoding it as a plain key would add a fact nobody stated.
    for (table, key) in distinct_keys {
        if out.key_is_not_null(&table, &key) {
            out.add_unique_key(&table, key);
        } else {
            gaps.push(format!(
                "incompatible NULL semantics: unique_key {table}({}) treats NULLs as distinct, but the prover reads a key with NULLs equal and the columns are not all declared NOT NULL",
                key.join(", ")
            ));
        }
    }
    Ok((out, gaps))
}

/// Check and normalize the facts of `x_contracts` the same way as the canonical array.
fn normalize_x_contracts(raw: Contracts, schema: &Schema) -> Result<Contracts, String> {
    let mut out = Contracts::default();
    for (table, columns) in raw.not_null {
        let at = format!("x_contracts.not_null.{table}");
        let (key, known) = schema_table(schema, &table, &at)?;
        let names: Vec<String> = columns.iter().map(|c| c.to_lowercase()).collect();
        check_columns(known, &names, &key, &at)?;
        for column in names {
            out.add_not_null(&key, &column);
        }
    }
    for (table, keys) in raw.unique_keys {
        let at = format!("x_contracts.unique_keys.{table}");
        let (key, known) = schema_table(schema, &table, &at)?;
        for columns in keys {
            let names: Vec<String> = columns.iter().map(|c| c.to_lowercase()).collect();
            check_columns(known, &names, &key, &at)?;
            out.add_unique_key(&key, names);
        }
    }
    for (table, fks) in raw.foreign_keys {
        let at = format!("x_contracts.foreign_keys.{table}");
        let (key, known) = schema_table(schema, &table, &at)?;
        for fk in fks {
            let columns: Vec<String> = fk.columns.iter().map(|c| c.to_lowercase()).collect();
            let parent_columns: Vec<String> =
                fk.parent_columns.iter().map(|c| c.to_lowercase()).collect();
            check_columns(known, &columns, &key, &at)?;
            let (parent, parent_known) = schema_table(schema, &fk.parent, &at)?;
            check_columns(parent_known, &parent_columns, &parent, &at)?;
            if columns.len() != parent_columns.len() {
                return Err(format!("{at}: column and parent column counts differ"));
            }
            // a key between columns of different types compares different values: refuse it
            // rather than guess which side's type wins
            for (c, p) in columns.iter().zip(&parent_columns) {
                let (child_ty, parent_ty) = (base_type(&known[c]), base_type(&parent_known[p]));
                if child_ty != parent_ty {
                    return Err(format!(
                        "{at}: incompatible types: {key}.{c} is {child_ty}, but {parent}.{p} is {parent_ty}"
                    ));
                }
            }
            out.add_foreign_key(
                &key,
                ForeignKeyFact {
                    columns,
                    parent,
                    parent_columns,
                },
            );
        }
    }
    Ok(out)
}

/// Normalize model names and reject two spellings of one name.
fn normalize_models(raw: IndexMap<String, String>) -> Result<IndexMap<String, String>, String> {
    let mut out = IndexMap::new();
    for (name, sql) in raw {
        let key = normalize_table_key(&name).to_lowercase();
        if key.is_empty() || sql.trim().is_empty() {
            return Err(format!("project model {name:?} has no name or no SQL"));
        }
        if key == LEFT_MODEL || key == RIGHT_MODEL {
            return Err(format!(
                "project model name {key} is reserved by the harness"
            ));
        }
        if out.insert(key.clone(), sql).is_some() {
            return Err(format!(
                "project models list {key} twice (names compare case-insensitively)"
            ));
        }
    }
    Ok(out)
}

/// What an ideal engine answers per mode: the stated `mode_verdicts`, or when they are absent
/// the expected verdict, except that an equivalence is unknown below `weakest_mode`.
fn mode_expectations(
    expected: Expected,
    weakest: Mode,
    stated: Option<IndexMap<String, Expected>>,
) -> Result<[Expected; 4], String> {
    let derived = |mode: Mode| match expected {
        Expected::Equivalent if mode < weakest => Expected::Unknown,
        other => other,
    };
    let Some(stated) = stated else {
        return Ok(Mode::ALL.map(derived));
    };
    if let Some(odd) = stated.keys().find(|k| Mode::parse(k).is_none()) {
        return Err(format!("mode_verdicts names the unknown mode {odd:?}"));
    }
    let mut out = [Expected::Unknown; 4];
    for mode in Mode::ALL {
        let got = *stated
            .get(mode.name())
            .ok_or_else(|| format!("mode_verdicts has no verdict for {}", mode.name()))?;
        // the verdicts of the shared corpus: unknown below the weakest sufficient mode, the
        // expected verdict from it on, unknown everywhere for an unknown pair
        let want = match expected {
            Expected::Unknown => Expected::Unknown,
            other if mode >= weakest => other,
            _ => Expected::Unknown,
        };
        if got != want {
            return Err(format!(
                "mode_verdicts says {got:?} in {} mode, but expected {expected:?} with weakest_mode {} means {want:?}",
                mode.name(),
                weakest.name()
            ));
        }
        out[mode as usize] = got;
    }
    Ok(out)
}

fn parse_case(text: &str, origin: &'static str) -> Result<Case, String> {
    let raw: Raw = serde_json::from_str(text).map_err(|e| e.to_string())?;
    if let Some(version) = raw.format_version {
        if version != 1 {
            return Err(format!(
                "format_version {version} is not supported (only 1)"
            ));
        }
    }
    let schema = normalize_schema(raw.schema)?;
    // two spellings of one kind of fact are an error, not a merge: which one wins would be a guess
    if raw.contracts.is_some() && raw.x_contracts.is_some() {
        return Err("states contracts twice (contracts and x_contracts); use one".into());
    }
    if raw.project_models.is_some() && raw.x_project_models.is_some() {
        return Err(
            "states project models twice (project_models and x_project_models); use one".into(),
        );
    }
    let (contracts, contract_gaps) = match (&raw.contracts, raw.x_contracts) {
        (Some(value), None) => decode_contracts(value, &schema)?,
        (None, Some(x)) => (normalize_x_contracts(x, &schema)?, Vec::new()),
        _ => (Contracts::default(), Vec::new()),
    };
    let project_models = normalize_models(
        raw.project_models
            .or(raw.x_project_models)
            .unwrap_or_default(),
    )?;
    let mode_expected = mode_expectations(raw.expected, raw.weakest_mode, raw.mode_verdicts)?;
    let identity = exact_text(&raw.left_sql) == exact_text(&raw.right_sql);
    let discharged = raw.x_discharged_assumptions.unwrap_or_default();
    if discharged.iter().any(|d| d.trim().is_empty()) {
        return Err("x_discharged_assumptions lists an empty assumption".into());
    }
    let known: BTreeSet<_> = schema
        .keys()
        .chain(project_models.keys())
        .cloned()
        .collect();
    let mut sqls = vec![raw.left_sql.as_str(), raw.right_sql.as_str()];
    sqls.extend(project_models.values().map(String::as_str));
    let name_gaps = physical_names(&sqls)
        .iter()
        .filter_map(|name| table_key(name, &known).err())
        .collect();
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
        contracts,
        contract_gaps,
        project_models,
        mode_expected,
        below_mode_witness: raw.below_mode_witness,
        origin,
        identity,
        discharged,
        name_gaps,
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

/// Every witness row column must be a schema column. A witness table outside the schema is
/// tolerated for the plain witness; the below-mode witness must name only declared tables.
fn check_witness_rows(
    case: &Case,
    witness: &Witness,
    strict: bool,
    label: &str,
) -> Result<(), String> {
    for (table, rows) in &witness.tables {
        let key = table_key(table, case.schema.keys())?;
        let Some(columns) = case.schema.get(&key) else {
            if strict {
                return Err(format!(
                    "{label} has the table {table}, which is not in the schema"
                ));
            }
            continue;
        };
        for row in rows {
            for column in row.keys() {
                if !columns.contains_key(&column.to_lowercase()) {
                    return Err(format!(
                        "{label} row of {table} has unknown column {column}"
                    ));
                }
            }
        }
    }
    Ok(())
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
        check_witness_rows(case, w, false, "witness")?;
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
    if let Some(w) = &case.below_mode_witness {
        if case.expected != Expected::Equivalent || case.weakest_mode < Mode::Project {
            return Err(
                "below_mode_witness belongs to an equivalence whose weakest_mode is project or contracts".into(),
            );
        }
        check_witness_rows(case, w, true, "below_mode_witness")?;
        if canonical_bag(&w.left_bag) == canonical_bag(&w.right_bag) {
            return Err("the below_mode_witness bags are equal, so it shows no difference".into());
        }
    }
    if case.weakest_mode == Mode::Contracts
        && case.contracts.is_empty()
        && case.contract_gaps.is_empty()
    {
        return Err("weakest_mode is contracts, but the case states no contract fact".into());
    }
    Ok(())
}

pub fn json_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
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

/// Decode and validate one case file's text.
pub fn parse_checked(text: &str, origin: &'static str) -> Result<Case, String> {
    parse_case(text, origin).and_then(|c| validate(&c).map(|()| c))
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
        match parse_checked(&text, origin) {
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
/// `KUMOSQL_FOUR_MODE_CORPUS` names another directory of case files, so a candidate corpus can be
/// scored without copying it into the tree. A named directory that does not exist is reported by
/// the loader as a problem, never replaced by the default.
pub fn corpus_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("KUMOSQL_FOUR_MODE_CORPUS") {
        return Some(PathBuf::from(dir));
    }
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

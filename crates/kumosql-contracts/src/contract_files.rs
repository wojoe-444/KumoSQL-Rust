//! Reading FD and stand-in contract documents in every shape KumoSQL accepts.
//!
//! Besides the versioned `kumosql/fd-contract/v1` and `kumosql/stand-in/v1` documents (which
//! declare `schema` and parse strictly), two header-less shapes common in semantic repositories
//! are read and mapped onto the same models:
//!
//! * **functional dependency specs** ([`DocumentShape::FdSpec`]): a mapping with `version: 1`,
//!   `id`, `kind` (`entity`, `rollup`, `pick`, `as_of`), `source` (the table), `determinant`,
//!   `dependent` (the dependents), and optionally `description`, `where` (the filter) and
//!   `tie_breaker` (an `ORDER BY` list such as `site_id ASC, updated_at DESC NULLS LAST`). It is
//!   recognized only when it declares no `schema` and has `version`, `source`, `determinant` and
//!   `dependent`; any other member is refused.
//! * **equivalence files** ([`DocumentShape::StandInEquivalences`]): a mapping with `version: 1`
//!   and `contracts`, a list of stand-in contracts with `id`, `stand_in`, `canonical`, `mode`,
//!   `keys` (column names), `column_map` (a mapping of stand-in column to canonical column) and
//!   `rationale`, and optionally `key_coverage` (`both`, `stand_in_in_canonical`,
//!   `canonical_in_stand_in`), `grouped`, `stand_in_scope`, `canonical_scope` and
//!   `preconditions`. Each entry maps onto a `kumosql/stand-in/v1` contract; what the mapping
//!   changes is returned as notes (see [`read_stand_in_document`]).
//!
//! A document that declares a `schema` is never read as a header-less shape, and unknown members
//! are refused in every shape. Nothing here reads a file: callers pass the text.

use serde_yaml::Value;

use crate::fd::{FdContract, FdContractError, FdKind, SortDirection, TieBreakerKey};
use crate::sql_emit::{
    check_doc_size, has_extension, is_valid_column_ident, parse_scope_predicate,
    MAX_DESCRIPTION_CHARS,
};
use crate::stand_in::{
    ColumnMapping, KeyColumn, KeyCoverage, KeyMapping, StandInContract, StandInContractError,
    StandInMode,
};
use crate::{FD_CONTRACT_SCHEMA, STAND_IN_SCHEMA};

/// The shape of one contract document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DocumentShape {
    /// A `kumosql/fd-contract/v1` document.
    FdContractV1,
    /// A header-less functional dependency spec (`version`, `source`, `determinant`,
    /// `dependent`).
    FdSpec,
    /// A `kumosql/stand-in/v1` document.
    StandInV1,
    /// A header-less equivalence file (`version`, `contracts`).
    StandInEquivalences,
    /// A document that declares another `schema`.
    OtherSchema(String),
    /// Not a mapping, or a mapping of no known shape.
    Unknown,
}

impl DocumentShape {
    /// Snake-case label for reports.
    pub fn as_str(&self) -> &str {
        match self {
            Self::FdContractV1 => FD_CONTRACT_SCHEMA,
            Self::FdSpec => "fd_spec",
            Self::StandInV1 => STAND_IN_SCHEMA,
            Self::StandInEquivalences => "equivalences",
            Self::OtherSchema(s) => s,
            Self::Unknown => "unknown",
        }
    }

    /// An FD contract shape.
    pub fn is_fd(&self) -> bool {
        matches!(self, Self::FdContractV1 | Self::FdSpec)
    }

    /// A stand-in contract shape.
    pub fn is_stand_in(&self) -> bool {
        matches!(self, Self::StandInV1 | Self::StandInEquivalences)
    }
}

fn parse_value(source: &str, text: &str) -> Option<Value> {
    if check_doc_size(text).is_err() {
        return None;
    }
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text).trim_start();
    if has_extension(source, &["json"]) || trimmed.starts_with('{') {
        let json: serde_json::Value = serde_json::from_str(trimmed).ok()?;
        serde_yaml::to_value(json).ok()
    } else {
        serde_yaml::from_str(trimmed).ok()
    }
}

fn shape_of(value: &Value) -> DocumentShape {
    let Some(map) = value.as_mapping() else {
        return DocumentShape::Unknown;
    };
    let has = |k: &str| map.contains_key(Value::String(k.to_owned()));
    if let Some(schema) = map.get(Value::String("schema".into())) {
        return match schema.as_str() {
            Some(FD_CONTRACT_SCHEMA) => DocumentShape::FdContractV1,
            Some(STAND_IN_SCHEMA) => DocumentShape::StandInV1,
            Some(other) => DocumentShape::OtherSchema(other.to_owned()),
            None => DocumentShape::Unknown,
        };
    }
    if has("version") && has("source") && has("determinant") && has("dependent") {
        return DocumentShape::FdSpec;
    }
    if has("version") {
        if let Some(Value::Sequence(items)) = map.get(Value::String("contracts".into())) {
            let stand_ins = items.iter().all(|item| {
                item.as_mapping().is_some_and(|m| {
                    m.contains_key(Value::String("stand_in".into()))
                        && m.contains_key(Value::String("canonical".into()))
                })
            });
            if stand_ins {
                return DocumentShape::StandInEquivalences;
            }
        }
    }
    DocumentShape::Unknown
}

/// The shape of the JSON or YAML document `text` (`source` is a file name used as a format
/// hint).
pub fn document_shape(source: &str, text: &str) -> DocumentShape {
    parse_value(source, text)
        .as_ref()
        .map(shape_of)
        .unwrap_or(DocumentShape::Unknown)
}

/// An FD contract read from a document, with the shape it was written in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedFdContract {
    pub contract: FdContract,
    /// [`DocumentShape::FdContractV1`] or [`DocumentShape::FdSpec`].
    pub shape: DocumentShape,
    /// What reading a header-less spec changed (empty for v1 documents).
    pub notes: Vec<String>,
}

/// Read one FD contract document: a `kumosql/fd-contract/v1` document (strict), or a header-less
/// functional dependency spec mapped onto the v1 model. Any other document is parsed as v1, so
/// its error is the v1 parser's.
pub fn read_fd_document(source: &str, text: &str) -> Result<LoadedFdContract, FdContractError> {
    let value = parse_value(source, text);
    if let Some(value) = value.filter(|v| shape_of(v) == DocumentShape::FdSpec) {
        let (contract, notes) = fd_from_spec(&value)?;
        return Ok(LoadedFdContract {
            contract,
            shape: DocumentShape::FdSpec,
            notes,
        });
    }
    FdContract::from_str_auto_v1(source, text).map(|contract| LoadedFdContract {
        contract,
        shape: DocumentShape::FdContractV1,
        notes: Vec::new(),
    })
}

const FD_SPEC_FIELDS: &[&str] = &[
    "version",
    "id",
    "kind",
    "source",
    "determinant",
    "dependent",
    "description",
    "where",
    "tie_breaker",
];

fn fd_err(field: impl Into<String>, message: impl Into<String>) -> FdContractError {
    FdContractError {
        field: field.into(),
        message: message.into(),
    }
}

fn get<'a>(map: &'a serde_yaml::Mapping, key: &str) -> Option<&'a Value> {
    map.get(Value::String(key.to_owned()))
}

fn string_field(
    map: &serde_yaml::Mapping,
    key: &str,
    required: bool,
) -> Result<Option<String>, (String, String)> {
    match get(map, key) {
        None | Some(Value::Null) if !required => Ok(None),
        None | Some(Value::Null) => Err((key.to_owned(), "required".to_owned())),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err((key.to_owned(), "must be a string".to_owned())),
    }
}

fn string_list(
    map: &serde_yaml::Mapping,
    key: &str,
    required: bool,
) -> Result<Vec<String>, (String, String)> {
    match get(map, key) {
        None | Some(Value::Null) if !required => Ok(Vec::new()),
        None | Some(Value::Null) => Err((key.to_owned(), "required".to_owned())),
        Some(Value::Sequence(items)) => items
            .iter()
            .enumerate()
            .map(|(i, v)| {
                v.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| (format!("{key}[{i}]"), "must be a string".to_owned()))
            })
            .collect(),
        Some(_) => Err((key.to_owned(), "must be a list of strings".to_owned())),
    }
}

fn check_version(map: &serde_yaml::Mapping) -> Result<(), (String, String)> {
    match get(map, "version") {
        Some(v) if v.as_u64() == Some(1) => Ok(()),
        _ => Err(("version".to_owned(), "must be 1".to_owned())),
    }
}

fn unknown_member(map: &serde_yaml::Mapping, allowed: &[&str]) -> Option<String> {
    map.keys()
        .find(|k| k.as_str().is_none_or(|k| !allowed.contains(&k)))
        .map(|_| format!("unknown member (allowed: {})", allowed.join(", ")))
}

/// Cut `text` to the description limit, noting when it does.
fn description(text: String, notes: &mut Vec<String>, what: &str) -> String {
    if text.chars().count() <= MAX_DESCRIPTION_CHARS {
        return text;
    }
    notes.push(format!(
        "{what} is longer than {MAX_DESCRIPTION_CHARS} characters and was shortened"
    ));
    text.chars().take(MAX_DESCRIPTION_CHARS).collect()
}

/// Parse an `ORDER BY` list of bare columns into tie-breaker keys.
fn parse_tie_breaker(text: &str) -> Result<Vec<TieBreakerKey>, FdContractError> {
    let bad = || {
        fd_err(
            "tie_breaker",
            "must be a comma-separated list of columns, each optionally followed by ASC or DESC and NULLS FIRST or NULLS LAST",
        )
    };
    let mut keys = Vec::new();
    for item in text.split(',') {
        let words: Vec<String> = item
            .split_whitespace()
            .map(|w| w.to_ascii_uppercase())
            .collect();
        let Some(first) = item.split_whitespace().next() else {
            return Err(bad());
        };
        let column = first.trim_matches('`').to_owned();
        if !is_valid_column_ident(&column) {
            return Err(bad());
        }
        let rest: Vec<&str> = words[1..].iter().map(String::as_str).collect();
        let (direction, nulls) = match rest.as_slice() {
            [] => (SortDirection::Asc, None),
            ["ASC"] => (SortDirection::Asc, None),
            ["DESC"] => (SortDirection::Desc, None),
            ["NULLS", "FIRST"] => (SortDirection::Asc, Some(true)),
            ["NULLS", "LAST"] => (SortDirection::Asc, Some(false)),
            ["ASC", "NULLS", "FIRST"] => (SortDirection::Asc, Some(true)),
            ["ASC", "NULLS", "LAST"] => (SortDirection::Asc, Some(false)),
            ["DESC", "NULLS", "FIRST"] => (SortDirection::Desc, Some(true)),
            ["DESC", "NULLS", "LAST"] => (SortDirection::Desc, Some(false)),
            _ => return Err(bad()),
        };
        keys.push(TieBreakerKey {
            column,
            direction,
            nulls_first: nulls,
        });
    }
    Ok(keys)
}

fn fd_from_spec(value: &Value) -> Result<(FdContract, Vec<String>), FdContractError> {
    let map = value
        .as_mapping()
        .ok_or_else(|| fd_err("$", "must be a mapping"))?;
    if let Some(message) = unknown_member(map, FD_SPEC_FIELDS) {
        return Err(fd_err("$", message));
    }
    check_version(map)?;
    let mut notes = Vec::new();
    let id = string_field(map, "id", true)?.unwrap_or_default();
    let kind_text = string_field(map, "kind", true)?.unwrap_or_default();
    let kind = match kind_text.as_str() {
        "entity" => FdKind::Entity,
        "rollup" => FdKind::Rollup,
        "pick" => FdKind::Pick,
        "as_of" => FdKind::AsOf,
        _ => return Err(fd_err("kind", "must be entity, rollup, pick or as_of")),
    };
    let table = string_field(map, "source", true)?.unwrap_or_default();
    let determinant = string_list(map, "determinant", true)?;
    let dependents = string_list(map, "dependent", true)?;
    let description_text =
        string_field(map, "description", false)?.map(|d| description(d, &mut notes, "description"));
    let filter = string_field(map, "where", false)?;
    let tie_breaker = string_field(map, "tie_breaker", false)?
        .map(|t| parse_tie_breaker(&t))
        .transpose()?;
    let contract = FdContract {
        id,
        table,
        kind,
        determinant,
        dependents,
        description: description_text,
        filter,
        tie_breaker,
        ..FdContract::default()
    };
    contract.validate().map_err(|e| {
        // name the spec's own members
        let field = match e.field.as_str() {
            "table" => "source".to_owned(),
            "filter" => "where".to_owned(),
            f => f.replacen("dependents", "dependent", 1),
        };
        fd_err(field, e.message)
    })?;
    Ok((contract, notes))
}

/// A stand-in contract read from a document, with what mapping its shape changed.
#[derive(Clone, Debug, PartialEq)]
pub struct LoadedStandIn {
    pub contract: StandInContract,
    /// [`DocumentShape::StandInV1`] or [`DocumentShape::StandInEquivalences`].
    pub shape: DocumentShape,
    /// What reading an equivalence entry changed or left unchecked (empty for v1 documents).
    pub notes: Vec<String>,
}

/// Read one stand-in document: a `kumosql/stand-in/v1` contract (strict), or a header-less
/// equivalence file, whose entries each become a v1 contract. Any other document is parsed as
/// v1, so its error is the v1 parser's.
///
/// An equivalence entry maps as follows. `keys` stay shared names unless `column_map` maps a key
/// to another canonical column, which makes it a renamed key; the key entries leave
/// `column_map`. `key_coverage` `both`, `stand_in_in_canonical` and `canonical_in_stand_in` are
/// `exact`, `subset` and `superset` (`exact` when omitted for `equivalent`; required for
/// `consistent`). `rationale` becomes the description. Because v1 equivalence needs exact key
/// coverage, an `equivalent` entry with partial coverage is read as `consistent`. A scope that
/// is a read-only SQL predicate over its side is kept; a scope in prose cannot be checked, so it
/// is left out and the entry is read as `consistent` (a check then compares more rows, never
/// fewer, and no rewrite rests on it). `preconditions` are documented assumptions in this shape
/// and are kept only as notes. `grouped: true` is read as "the stand-in is already one row per
/// key"; no aggregation is applied.
pub fn read_stand_in_document(
    source: &str,
    text: &str,
) -> Result<Vec<LoadedStandIn>, StandInContractError> {
    let value = parse_value(source, text);
    if let Some(value) = value.filter(|v| shape_of(v) == DocumentShape::StandInEquivalences) {
        return equivalences(&value);
    }
    StandInContract::from_str_auto(source, text).map(|contract| {
        vec![LoadedStandIn {
            contract,
            shape: DocumentShape::StandInV1,
            notes: Vec::new(),
        }]
    })
}

const EQUIVALENCE_FILE_FIELDS: &[&str] = &["version", "contracts"];
const EQUIVALENCE_FIELDS: &[&str] = &[
    "id",
    "stand_in",
    "canonical",
    "mode",
    "keys",
    "column_map",
    "rationale",
    "key_coverage",
    "grouped",
    "stand_in_scope",
    "canonical_scope",
    "preconditions",
];

fn si_err(field: impl Into<String>, message: impl Into<String>) -> StandInContractError {
    StandInContractError {
        field: field.into(),
        message: message.into(),
    }
}

fn equivalences(value: &Value) -> Result<Vec<LoadedStandIn>, StandInContractError> {
    let map = value
        .as_mapping()
        .ok_or_else(|| si_err("$", "must be a mapping"))?;
    if let Some(message) = unknown_member(map, EQUIVALENCE_FILE_FIELDS) {
        return Err(si_err("$", message));
    }
    check_version(map)?;
    let Some(Value::Sequence(items)) = get(map, "contracts") else {
        return Err(si_err("contracts", "must be a list"));
    };
    let mut out = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let loaded = equivalence(item)
            .map_err(|e| si_err(format!("contracts[{i}].{}", e.field), e.message))?;
        out.push(loaded);
    }
    Ok(out)
}

fn equivalence(item: &Value) -> Result<LoadedStandIn, StandInContractError> {
    let map = item
        .as_mapping()
        .ok_or_else(|| si_err("$", "must be a mapping"))?;
    if let Some(message) = unknown_member(map, EQUIVALENCE_FIELDS) {
        return Err(si_err("$", message));
    }
    let mut notes = Vec::new();
    let id = string_field(map, "id", true)?.unwrap_or_default();
    let stand_in = string_field(map, "stand_in", true)?.unwrap_or_default();
    let canonical = string_field(map, "canonical", true)?.unwrap_or_default();
    let mut mode = match string_field(map, "mode", true)?.as_deref() {
        Some("equivalent") => StandInMode::Equivalent,
        Some("consistent") => StandInMode::Consistent,
        _ => return Err(si_err("mode", "must be equivalent or consistent")),
    };
    let key_coverage = match string_field(map, "key_coverage", false)?.as_deref() {
        Some("both") => KeyCoverage::Exact,
        Some("stand_in_in_canonical") => KeyCoverage::Subset,
        Some("canonical_in_stand_in") => KeyCoverage::Superset,
        Some(_) => {
            return Err(si_err(
                "key_coverage",
                "must be both, stand_in_in_canonical or canonical_in_stand_in",
            ))
        }
        None if mode == StandInMode::Equivalent => KeyCoverage::Exact,
        None => {
            return Err(si_err(
                "key_coverage",
                "required when mode is consistent (both, stand_in_in_canonical or canonical_in_stand_in)",
            ))
        }
    };
    if mode == StandInMode::Equivalent && key_coverage != KeyCoverage::Exact {
        mode = StandInMode::Consistent;
        notes.push(
            "mode equivalent with partial key_coverage is read as consistent (stand-in/v1 equivalence needs exact key coverage), so a NULL against a value is not checked".to_owned(),
        );
    }
    let key_names = string_list(map, "keys", true)?;
    let mut pairs: Vec<(String, String)> = Vec::new();
    match get(map, "column_map") {
        Some(Value::Mapping(cm)) => {
            for (k, v) in cm {
                let (Some(k), Some(v)) = (k.as_str(), v.as_str()) else {
                    return Err(si_err(
                        "column_map",
                        "must map stand-in column names to canonical column names",
                    ));
                };
                pairs.push((k.to_owned(), v.to_owned()));
            }
        }
        _ => {
            return Err(si_err(
                "column_map",
                "required: a mapping of stand-in column to canonical column",
            ))
        }
    }
    let mut keys = Vec::new();
    for key in &key_names {
        match pairs.iter().position(|(s, _)| s.eq_ignore_ascii_case(key)) {
            Some(pos) => {
                let (s, c) = pairs.remove(pos);
                if s.eq_ignore_ascii_case(&c) {
                    keys.push(KeyColumn::Same(key.clone()));
                } else {
                    keys.push(KeyColumn::Mapped(KeyMapping {
                        stand_in: s,
                        canonical: c,
                    }));
                }
            }
            None => keys.push(KeyColumn::Same(key.clone())),
        }
    }
    let column_map: Vec<ColumnMapping> = pairs
        .into_iter()
        .map(|(stand_in, canonical)| ColumnMapping {
            stand_in,
            canonical,
            ..ColumnMapping::default()
        })
        .collect();

    let mut scope = |side: &str, table: &str| -> Result<Vec<String>, StandInContractError> {
        let mut kept = Vec::new();
        for (i, text) in string_list(map, side, false)?.into_iter().enumerate() {
            if parse_scope_predicate(&text, table, side).is_ok() {
                kept.push(text);
            } else {
                notes.push(format!(
                    "{side}[{i}] is prose, not a SQL predicate: it is not checked, and the contract is read as consistent"
                ));
                mode = StandInMode::Consistent;
            }
        }
        Ok(kept)
    };
    let stand_in_scope = scope("stand_in_scope", &stand_in)?;
    let canonical_scope = scope("canonical_scope", &canonical)?;
    let preconditions = string_list(map, "preconditions", false)?;
    if !preconditions.is_empty() {
        notes.push(format!(
            "{} precondition(s) are documented assumptions in this shape and are not checked",
            preconditions.len()
        ));
    }
    match get(map, "grouped") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => {}
        Some(Value::Bool(true)) => notes.push(
            "grouped: true is read as: the stand-in is already one row per key (no aggregation is applied)".to_owned(),
        ),
        Some(_) => return Err(si_err("grouped", "must be a boolean")),
    }
    let rationale =
        string_field(map, "rationale", false)?.map(|r| description(r, &mut notes, "rationale"));

    let contract = StandInContract {
        id,
        stand_in,
        canonical,
        mode,
        key_coverage,
        keys,
        column_map,
        stand_in_scope,
        canonical_scope,
        description: rationale,
        ..StandInContract::default()
    };
    contract.validate()?;
    Ok(LoadedStandIn {
        contract,
        shape: DocumentShape::StandInEquivalences,
        notes,
    })
}

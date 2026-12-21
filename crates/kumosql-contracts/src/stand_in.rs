//! Typed Stand-In Equivalence Contracts (`kumosql/stand-in/v1`).
//!
//! Declares that a `stand_in` table/model can stand in for a `canonical` table/model either:
//!
//! * [`StandInMode::Equivalent`]: full key parity (`key_coverage: exact` is required) and
//!   null-safe agreement across all mapped columns (with optional numeric `tolerance`).
//! * [`StandInMode::Consistent`]: key coverage `subset`, `exact`, or `superset`, verifying
//!   required key presence and agreement on all mapped non-null columns (with optional numeric
//!   `tolerance`).
//!
//! Contracts parse strictly from JSON or YAML (`#[serde(deny_unknown_fields)]`), emit validated
//! read-only BigQuery reconciliation SQL, and render Dataform `.sqlx` assertion files without
//! executing queries or touching the network or filesystem.
//!
//! Beyond the basic shape (shared key names, one-to-one column renames, symmetric
//! `preconditions`), a contract may declare, all optionally:
//!
//! * **expression mappings**: a `column_map` side (or a side of a [`KeyMapping`]) may be a scalar
//!   SQL expression over that table's columns (`CAST(legacy_amount AS INT64)`,
//!   `UPPER(TRIM(code))`);
//! * **renamed keys**: a `keys` entry may be `{stand_in, canonical}` instead of one shared name;
//! * **asymmetric scopes**: `stand_in_scope` and `canonical_scope` predicates filter one side
//!   only. The claim is that the stand-in rows under `preconditions` and `stand_in_scope`
//!   correspond to the canonical rows under `preconditions` and `canonical_scope`;
//! * **grouping** (`grouped: true`): the finer side (`grouped_side`, default `stand_in`) is
//!   aggregated to the keys with each mapping's `aggregate` before comparing;
//! * **pivot**: stand-in rows `(keys..., attribute, value)` pivot into canonical columns;
//! * **function stand-ins** (`stand_in_function`): `stand_in` names a SQL function that is
//!   checked against the canonical crosswalk table.
//!
//! A contract that uses none of these ([`StandInContract::is_basic`]) emits exactly the SQL it
//! always did.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

pub use crate::sql_emit::Aggregate;
use crate::sql_emit::{
    build_sqlx_assertion, ensure_generated_readonly, function_reconciliation_sql, has_extension,
    is_valid_column_ident, mismatch_sql, parse_column_expr, parse_json_strict,
    parse_scope_predicate, parse_yaml_strict, predicate_columns, quote_column, quote_table,
    reconciliation_sql, validate_bounded_text, validate_description, validate_readonly_predicate,
    validate_table_ident, ColumnExpr, Comparison, ContractAssertion, Enumerate, SideSpec,
    SideValue, MAX_CONTRACT_ID_CHARS, MAX_OWNER_CHARS,
};

/// The `schema` value of every v1 stand-in equivalence contract.
pub const STAND_IN_SCHEMA: &str = "kumosql/stand-in/v1";

/// Embedded Draft 2020-12 JSON Schema for `kumosql/stand-in/v1`.
pub const STAND_IN_JSON_SCHEMA: &str = include_str!("../schemas/stand-in.schema.json");

/// Error returned when parsing, validating, or emitting SQL for a [`StandInContract`].
///
/// Messages identify fields, indexes, and constraint violations without echoing raw literal values
/// or sensitive SQL text.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{field}: {message}")]
pub struct StandInContractError {
    /// Field path (e.g. `key_coverage`, `column_map[0].tolerance`, `preconditions[0]`).
    pub field: String,
    /// What failed validation.
    pub message: String,
}

impl From<(String, String)> for StandInContractError {
    fn from((field, message): (String, String)) -> Self {
        Self { field, message }
    }
}

impl StandInContractError {
    fn new(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            message: message.into(),
        }
    }
}

/// Strength of the stand-in relationship.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StandInMode {
    /// Exact key set and null-safe agreement on all mapped columns (`key_coverage: exact` required).
    Equivalent,
    /// Agreement on mapped non-null columns over matched keys under the declared key coverage.
    Consistent,
}

impl StandInMode {
    /// Snake-case wire label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Equivalent => "equivalent",
            Self::Consistent => "consistent",
        }
    }
}

/// Key-set relationship between `stand_in` and `canonical`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyCoverage {
    /// `keys(stand_in) == keys(canonical)`.
    Exact,
    /// `keys(stand_in) ⊆ keys(canonical)`.
    Subset,
    /// `keys(stand_in) ⊇ keys(canonical)`.
    Superset,
}

impl KeyCoverage {
    /// Snake-case wire label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Subset => "subset",
            Self::Superset => "superset",
        }
    }
}

/// One column mapping between `stand_in` and `canonical`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ColumnMapping {
    /// Column name in the `stand_in` relation, or a scalar SQL expression over its columns.
    pub stand_in: String,
    /// Column name in the `canonical` relation, or a scalar SQL expression over its columns.
    pub canonical: String,
    /// Optional non-negative finite absolute tolerance for numeric comparisons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tolerance: Option<f64>,
    /// How the finer side reduces this value to one per key. Required for every mapping of a
    /// `grouped` or `pivot` contract, and refused otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aggregate: Option<Aggregate>,
}

impl ColumnMapping {
    /// The stand-in column when `stand_in` is a bare column name.
    pub fn stand_in_column(&self) -> Option<&str> {
        is_valid_column_ident(&self.stand_in).then_some(self.stand_in.as_str())
    }

    /// The canonical column when `canonical` is a bare column name.
    pub fn canonical_column(&self) -> Option<&str> {
        is_valid_column_ident(&self.canonical).then_some(self.canonical.as_str())
    }
}

/// A key whose stand-in and canonical sides differ: column names or scalar SQL expressions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyMapping {
    /// The key in the `stand_in` relation (column name or expression).
    pub stand_in: String,
    /// The key in the `canonical` relation (column name or expression).
    pub canonical: String,
}

/// One join key: a column both sides share by name, or a [`KeyMapping`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum KeyColumn {
    /// A key column with the same name on both sides.
    Same(String),
    /// A key with a different name or expression on each side.
    Mapped(KeyMapping),
}

impl KeyColumn {
    /// The key on the stand-in side (column name or expression).
    pub fn stand_in(&self) -> &str {
        match self {
            Self::Same(name) => name,
            Self::Mapped(m) => &m.stand_in,
        }
    }

    /// The key on the canonical side (column name or expression).
    pub fn canonical(&self) -> &str {
        match self {
            Self::Same(name) => name,
            Self::Mapped(m) => &m.canonical,
        }
    }

    /// The stand-in key column when it is a bare column name.
    pub fn stand_in_column(&self) -> Option<&str> {
        let s = self.stand_in();
        is_valid_column_ident(s).then_some(s)
    }

    /// The canonical key column when it is a bare column name.
    pub fn canonical_column(&self) -> Option<&str> {
        let c = self.canonical();
        is_valid_column_ident(c).then_some(c)
    }

    /// The name a check query reports the key under: the shared name, else the stand-in column,
    /// else the canonical column.
    pub fn label(&self) -> Option<&str> {
        match self {
            Self::Same(name) => Some(name),
            Self::Mapped(_) => self.stand_in_column().or_else(|| self.canonical_column()),
        }
    }
}

impl From<&str> for KeyColumn {
    fn from(name: &str) -> Self {
        Self::Same(name.to_owned())
    }
}

impl From<String> for KeyColumn {
    fn from(name: String) -> Self {
        Self::Same(name)
    }
}

impl std::fmt::Display for KeyColumn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Same(name) => f.write_str(name),
            Self::Mapped(m) => write!(f, "{} = {}", m.stand_in, m.canonical),
        }
    }
}

/// Which side of a `grouped` contract is at the finer grain and is aggregated to the keys.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupedSide {
    /// The stand-in has several rows per key (the default).
    #[default]
    StandIn,
    /// The canonical table has several rows per key; the stand-in is its rollup.
    Canonical,
}

impl GroupedSide {
    /// Snake-case wire label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StandIn => "stand_in",
            Self::Canonical => "canonical",
        }
    }
}

/// An attribute-row stand-in: rows `(keys..., attribute_column, value_column)` pivot into one
/// canonical row per key, one canonical column per listed attribute.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PivotSpec {
    /// The stand-in column that names the attribute of a row.
    pub attribute_column: String,
    /// The stand-in column that holds the attribute's value.
    pub value_column: String,
    /// The attributes that become canonical columns. Rows of other attributes are not compared.
    pub attributes: Vec<PivotAttribute>,
}

/// One attribute of a [`PivotSpec`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PivotAttribute {
    /// The attribute name as stored in `attribute_column` (compared as a string literal).
    pub attribute: String,
    /// The canonical column (or expression over canonical columns) it pivots into.
    pub canonical: String,
    /// Optional scalar expression over the stand-in's columns that converts the value (for
    /// example `SAFE_CAST(attribute_value AS INT64)`); defaults to `value_column`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Optional non-negative finite absolute tolerance for numeric comparisons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tolerance: Option<f64>,
}

/// A SQL function that stands in for a canonical crosswalk table: for every crosswalk row,
/// `stand_in(arguments...)` must equal `output`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StandInFunction {
    /// The call's arguments, in order: crosswalk columns or scalar expressions over them.
    /// Defaults to the key columns, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub arguments: Vec<String>,
    /// The crosswalk column (or expression) the function's result must equal.
    pub output: String,
    /// Optional non-negative finite absolute tolerance for numeric comparisons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tolerance: Option<f64>,
}

/// A versioned typed stand-in equivalence contract (`kumosql/stand-in/v1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StandInContract {
    /// Schema version string; must be [`STAND_IN_SCHEMA`].
    pub schema: String,
    /// Stable contract identifier.
    pub id: String,
    /// Canonical identifier of the stand-in table/model (or, with `stand_in_function`, of the
    /// SQL function).
    pub stand_in: String,
    /// Canonical identifier of the reference table/model (must differ from `stand_in`).
    pub canonical: String,
    /// Relationship strength (`equivalent` or `consistent`).
    pub mode: StandInMode,
    /// Expected key-set relationship (`exact`, `subset`, or `superset`).
    pub key_coverage: KeyCoverage,
    /// Non-empty list of join keys: shared column names or [`KeyMapping`]s.
    pub keys: Vec<KeyColumn>,
    /// Mapped value columns to reconcile. Required (non-empty) unless `pivot` or
    /// `stand_in_function` is given.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub column_map: Vec<ColumnMapping>,
    /// Optional read-only SQL filter predicates scoping both sides before reconciliation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preconditions: Vec<String>,
    /// Optional read-only SQL predicates over the stand-in only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stand_in_scope: Vec<String>,
    /// Optional read-only SQL predicates over the canonical table only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub canonical_scope: Vec<String>,
    /// The finer side is aggregated to the keys before comparing (see `grouped_side`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub grouped: bool,
    /// Which side `grouped` aggregates (default `stand_in`). Only with `grouped: true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grouped_side: Option<GroupedSide>,
    /// Attribute rows of the stand-in that pivot into canonical columns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pivot: Option<PivotSpec>,
    /// `stand_in` is a SQL function checked against the `canonical` crosswalk table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stand_in_function: Option<StandInFunction>,
    /// Optional owning team or steward.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Optional human-readable description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl Default for StandInContract {
    /// An empty `kumosql/stand-in/v1` contract (`equivalent`, `exact`) to fill in with struct
    /// update syntax; it does not validate until `id`, the tables, `keys` and a mapping are set.
    fn default() -> Self {
        Self {
            schema: STAND_IN_SCHEMA.to_owned(),
            id: String::new(),
            stand_in: String::new(),
            canonical: String::new(),
            mode: StandInMode::Equivalent,
            key_coverage: KeyCoverage::Exact,
            keys: Vec::new(),
            column_map: Vec::new(),
            preconditions: Vec::new(),
            stand_in_scope: Vec::new(),
            canonical_scope: Vec::new(),
            grouped: false,
            grouped_side: None,
            pivot: None,
            stand_in_function: None,
            owner: None,
            description: None,
        }
    }
}

/// Longest pivot attribute name accepted, in characters.
const MAX_ATTRIBUTE_CHARS: usize = 256;

fn check_tolerance(tol: Option<f64>, field: String) -> Result<(), StandInContractError> {
    if let Some(tol) = tol {
        if !tol.is_finite() || tol < 0.0 {
            return Err(StandInContractError::new(
                field,
                "tolerance must be a finite non-negative number",
            ));
        }
    }
    Ok(())
}

/// The normalized text of a column expression, for duplicate detection.
fn dedup_key(e: &ColumnExpr) -> String {
    e.bare
        .as_deref()
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| e.sql.to_ascii_lowercase())
}

/// The lower-case columns a column name or expression reads (empty when it does not parse).
fn text_columns(text: &str) -> Vec<String> {
    if is_valid_column_ident(text) {
        vec![text.to_ascii_lowercase()]
    } else {
        predicate_columns(text).unwrap_or_default()
    }
}

fn push_unique(out: &mut Vec<String>, items: impl IntoIterator<Item = String>) {
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
}

/// One validated key: its emitted SQL on each side (`None` on the stand-in side of a function),
/// and the quoted name the check reports it under.
struct ParsedKey {
    stand_in: Option<ColumnExpr>,
    canonical: ColumnExpr,
    label: String,
}

/// One validated compared value.
struct ParsedValue {
    stand_in: SideValue,
    canonical: SideValue,
    tolerance: Option<f64>,
}

/// A validated function stand-in.
struct ParsedFunction {
    name_sql: String,
    arguments: Vec<String>,
    output: ColumnExpr,
    tolerance: Option<f64>,
}

/// Everything [`StandInContract::analyze`] validated, ready to emit.
struct Analysis {
    keys: Vec<ParsedKey>,
    values: Vec<ParsedValue>,
    stand_in_filters: Vec<String>,
    canonical_filters: Vec<String>,
    function: Option<ParsedFunction>,
}

impl StandInContract {
    /// Parses and validates a JSON stand-in contract document.
    pub fn from_json(text: &str) -> Result<Self, StandInContractError> {
        let contract: Self = parse_json_strict(text)?;
        contract.validate()?;
        Ok(contract)
    }

    /// Parses and validates a YAML stand-in contract document.
    pub fn from_yaml(text: &str) -> Result<Self, StandInContractError> {
        let contract: Self = parse_yaml_strict(text)?;
        contract.validate()?;
        Ok(contract)
    }

    /// Parses and validates a JSON or YAML stand-in contract document using `source`'s extension
    /// (`.json`, `.yaml`, `.yml`) or leading character as a format hint.
    pub fn from_str_auto(source: &str, text: &str) -> Result<Self, StandInContractError> {
        let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text).trim_start();
        if has_extension(source, &["json"]) {
            Self::from_json(text)
        } else if has_extension(source, &["yaml", "yml"]) {
            Self::from_yaml(text)
        } else if trimmed.starts_with('{') || trimmed.starts_with('[') {
            Self::from_json(text)
        } else {
            Self::from_yaml(text)
        }
    }

    /// Serializes this contract as pretty-printed JSON after validating it.
    pub fn to_json(&self) -> Result<String, StandInContractError> {
        self.validate()?;
        serde_json::to_string_pretty(self)
            .map_err(|_| StandInContractError::new("$", "failed to serialize contract as JSON"))
    }

    /// Serializes this contract as YAML after validating it.
    pub fn to_yaml(&self) -> Result<String, StandInContractError> {
        self.validate()?;
        serde_yaml::to_string(self)
            .map_err(|_| StandInContractError::new("$", "failed to serialize contract as YAML"))
    }

    /// Whether the contract uses only the basic shape: shared key names, bare one-to-one column
    /// renames without `aggregate`, and no scope, grouping, pivot or function. A basic contract
    /// emits the original reconciliation query.
    pub fn is_basic(&self) -> bool {
        self.keys.iter().all(|k| matches!(k, KeyColumn::Same(_)))
            && self.column_map.iter().all(|m| {
                m.aggregate.is_none()
                    && m.stand_in_column().is_some()
                    && m.canonical_column().is_some()
            })
            && self.stand_in_scope.is_empty()
            && self.canonical_scope.is_empty()
            && !self.grouped
            && self.grouped_side.is_none()
            && self.pivot.is_none()
            && self.stand_in_function.is_none()
    }

    /// The side `grouped` aggregates, when the contract is grouped.
    pub fn grouped_on(&self) -> Option<GroupedSide> {
        self.grouped.then(|| self.grouped_side.unwrap_or_default())
    }

    /// Lower-case columns of the stand-in the contract reads anywhere: keys, mappings, pivot
    /// columns and values, `preconditions` and `stand_in_scope`. Empty for a function stand-in.
    pub fn stand_in_columns(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.stand_in_function.is_some() {
            return out;
        }
        for key in &self.keys {
            push_unique(&mut out, text_columns(key.stand_in()));
        }
        for m in &self.column_map {
            push_unique(&mut out, text_columns(&m.stand_in));
        }
        if let Some(p) = &self.pivot {
            push_unique(&mut out, text_columns(&p.attribute_column));
            push_unique(&mut out, text_columns(&p.value_column));
            for a in &p.attributes {
                if let Some(v) = &a.value {
                    push_unique(&mut out, text_columns(v));
                }
            }
        }
        for p in self.preconditions.iter().chain(&self.stand_in_scope) {
            push_unique(&mut out, text_columns(p));
        }
        out
    }

    /// Lower-case columns of the canonical table the contract reads anywhere: keys, mappings,
    /// pivot targets, function arguments and output, `preconditions` and `canonical_scope`.
    pub fn canonical_columns(&self) -> Vec<String> {
        let mut out = Vec::new();
        for key in &self.keys {
            push_unique(&mut out, text_columns(key.canonical()));
        }
        for m in &self.column_map {
            push_unique(&mut out, text_columns(&m.canonical));
        }
        if let Some(p) = &self.pivot {
            for a in &p.attributes {
                push_unique(&mut out, text_columns(&a.canonical));
            }
        }
        if let Some(f) = &self.stand_in_function {
            for a in &f.arguments {
                push_unique(&mut out, text_columns(a));
            }
            push_unique(&mut out, text_columns(&f.output));
        }
        for p in self.preconditions.iter().chain(&self.canonical_scope) {
            push_unique(&mut out, text_columns(p));
        }
        out
    }

    /// Lower-case stand-in columns a downstream reader may read and stay within the contract:
    /// bare stand-in keys and mapped columns, the pivot's attribute and value columns, and the
    /// columns `preconditions` and `stand_in_scope` filter on. A column that appears only inside
    /// a mapped expression is not covered: its raw value is not stated by the contract. Empty
    /// for a function stand-in.
    pub fn covered_stand_in_columns(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.stand_in_function.is_some() {
            return out;
        }
        for key in &self.keys {
            if let Some(c) = key.stand_in_column() {
                push_unique(&mut out, [c.to_ascii_lowercase()]);
            }
        }
        for m in &self.column_map {
            if let Some(c) = m.stand_in_column() {
                push_unique(&mut out, [c.to_ascii_lowercase()]);
            }
        }
        if let Some(p) = &self.pivot {
            push_unique(&mut out, text_columns(&p.attribute_column));
            push_unique(&mut out, text_columns(&p.value_column));
        }
        for p in self.preconditions.iter().chain(&self.stand_in_scope) {
            push_unique(&mut out, text_columns(p));
        }
        out
    }

    /// Performs full structural, semantic, and SQL identifier validation.
    pub fn validate(&self) -> Result<(), StandInContractError> {
        self.analyze().map(|_| ())
    }

    fn analyze(&self) -> Result<Analysis, StandInContractError> {
        if self.schema != STAND_IN_SCHEMA {
            return Err(StandInContractError::new(
                "schema",
                format!("unsupported schema; expected `{STAND_IN_SCHEMA}`"),
            ));
        }
        validate_bounded_text(&self.id, MAX_CONTRACT_ID_CHARS, "id")?;
        validate_table_ident(&self.stand_in, "stand_in")?;
        validate_table_ident(&self.canonical, "canonical")?;

        if self.stand_in == self.canonical {
            return Err(StandInContractError::new(
                "canonical",
                "must differ from `stand_in`",
            ));
        }

        if let Some(owner) = &self.owner {
            validate_bounded_text(owner, MAX_OWNER_CHARS, "owner")?;
        }
        if let Some(desc) = &self.description {
            validate_description(desc)?;
        }

        if self.mode == StandInMode::Equivalent && self.key_coverage != KeyCoverage::Exact {
            return Err(StandInContractError::new(
                "key_coverage",
                "`mode: equivalent` requires `key_coverage: exact`",
            ));
        }

        self.check_combinations()?;
        let keys = self.parse_keys()?;
        let mut values = self.parse_column_map()?;
        if let Some(pivot) = &self.pivot {
            values.extend(self.parse_pivot(pivot, &keys)?);
        }

        let mut stand_in_filters = Vec::new();
        let mut canonical_filters = Vec::new();
        for (i, pred) in self.preconditions.iter().enumerate() {
            let field = format!("preconditions[{i}]");
            validate_readonly_predicate(pred, &self.stand_in, &field)?;
            validate_readonly_predicate(pred, &self.canonical, &field)?;
            stand_in_filters.push(pred.clone());
            canonical_filters.push(pred.clone());
        }
        for (i, pred) in self.stand_in_scope.iter().enumerate() {
            let field = format!("stand_in_scope[{i}]");
            stand_in_filters.push(parse_scope_predicate(pred, &self.stand_in, &field)?.sql);
        }
        for (i, pred) in self.canonical_scope.iter().enumerate() {
            let field = format!("canonical_scope[{i}]");
            canonical_filters.push(parse_scope_predicate(pred, &self.canonical, &field)?.sql);
        }

        let function = match &self.stand_in_function {
            Some(f) => Some(self.parse_function(f, &keys)?),
            None => None,
        };

        Ok(Analysis {
            keys,
            values,
            stand_in_filters,
            canonical_filters,
            function,
        })
    }

    /// Feature combinations that do not make a single claim.
    fn check_combinations(&self) -> Result<(), StandInContractError> {
        if self.grouped_side.is_some() && !self.grouped {
            return Err(StandInContractError::new(
                "grouped_side",
                "is only allowed with `grouped: true`",
            ));
        }
        if self.pivot.is_some() && self.grouped {
            return Err(StandInContractError::new(
                "grouped",
                "a pivot already groups the stand-in's attribute rows to the keys; leave `grouped` unset",
            ));
        }
        if self.stand_in_function.is_some() {
            let refuse = |field: &str, why: &str| Err(StandInContractError::new(field, why));
            if !self.column_map.is_empty() {
                return refuse(
                    "column_map",
                    "must be empty for a function stand-in (declare stand_in_function.output)",
                );
            }
            if self.pivot.is_some() {
                return refuse("pivot", "is not allowed with stand_in_function");
            }
            if self.grouped {
                return refuse("grouped", "is not allowed with stand_in_function");
            }
            if !self.stand_in_scope.is_empty() {
                return refuse(
                    "stand_in_scope",
                    "is not allowed with stand_in_function (a function has no rows to filter)",
                );
            }
            if self.key_coverage == KeyCoverage::Subset {
                return refuse(
                    "key_coverage",
                    "`subset` cannot be checked for a function stand-in: a function's inputs cannot be enumerated",
                );
            }
        } else if self.column_map.is_empty() && self.pivot.is_none() {
            return Err(StandInContractError::new(
                "column_map",
                "must contain at least one column mapping",
            ));
        }
        Ok(())
    }

    fn parse_keys(&self) -> Result<Vec<ParsedKey>, StandInContractError> {
        if self.keys.is_empty() {
            return Err(StandInContractError::new(
                "keys",
                "must contain at least one key column",
            ));
        }
        let function = self.stand_in_function.is_some();
        let mut seen_src = BTreeSet::new();
        let mut seen_dst = BTreeSet::new();
        let mut labels = BTreeSet::new();
        let mut out = Vec::new();
        for (i, key) in self.keys.iter().enumerate() {
            let (stand_in, canonical) = match key {
                KeyColumn::Same(name) => {
                    let field = format!("keys[{i}]");
                    quote_column(name, &field)?;
                    if !seen_src.insert(name.to_ascii_lowercase()) {
                        return Err(StandInContractError::new(field, "duplicate key column"));
                    }
                    seen_dst.insert(name.to_ascii_lowercase());
                    let expr = parse_column_expr(name, &self.canonical, &field)?;
                    ((!function).then(|| expr.clone()), expr)
                }
                KeyColumn::Mapped(m) => {
                    if function {
                        return Err(StandInContractError::new(
                            format!("keys[{i}]"),
                            "keys of a function stand-in name crosswalk columns; write each as one column name",
                        ));
                    }
                    let src_field = format!("keys[{i}].stand_in");
                    let dst_field = format!("keys[{i}].canonical");
                    let s = parse_column_expr(&m.stand_in, &self.stand_in, &src_field)?;
                    let c = parse_column_expr(&m.canonical, &self.canonical, &dst_field)?;
                    if !seen_src.insert(dedup_key(&s)) {
                        return Err(StandInContractError::new(src_field, "duplicate key column"));
                    }
                    if !seen_dst.insert(dedup_key(&c)) {
                        return Err(StandInContractError::new(dst_field, "duplicate key column"));
                    }
                    (Some(s), c)
                }
            };
            let label = match key.label() {
                Some(name) if labels.insert(name.to_ascii_lowercase()) => {
                    quote_column(name, &format!("keys[{i}]"))?
                }
                _ => {
                    let fallback = format!("_kumosql_key_{i}");
                    labels.insert(fallback.clone());
                    fallback
                }
            };
            out.push(ParsedKey {
                stand_in,
                canonical,
                label,
            });
        }
        Ok(out)
    }

    fn parse_column_map(&self) -> Result<Vec<ParsedValue>, StandInContractError> {
        let grouped_on = self.grouped_on();
        let aggregated = grouped_on.is_some() || self.pivot.is_some();
        let mut seen_src = BTreeSet::new();
        let mut seen_dst = BTreeSet::new();
        let mut out = Vec::new();
        for (i, mapping) in self.column_map.iter().enumerate() {
            let src_field = format!("column_map[{i}].stand_in");
            let dst_field = format!("column_map[{i}].canonical");
            let s = parse_column_expr(&mapping.stand_in, &self.stand_in, &src_field)?;
            let c = parse_column_expr(&mapping.canonical, &self.canonical, &dst_field)?;
            if !seen_src.insert(dedup_key(&s)) {
                return Err(StandInContractError::new(
                    src_field,
                    "duplicate stand_in column mapping",
                ));
            }
            if !seen_dst.insert(dedup_key(&c)) {
                return Err(StandInContractError::new(
                    dst_field,
                    "duplicate canonical column mapping",
                ));
            }
            check_tolerance(mapping.tolerance, format!("column_map[{i}].tolerance"))?;
            match (aggregated, mapping.aggregate) {
                (true, None) => {
                    return Err(StandInContractError::new(
                        format!("column_map[{i}].aggregate"),
                        "is required for every mapping of a grouped or pivot contract",
                    ))
                }
                (false, Some(_)) => {
                    return Err(StandInContractError::new(
                        format!("column_map[{i}].aggregate"),
                        "is only allowed in a grouped or pivot contract",
                    ))
                }
                _ => {}
            }
            let stand_in_agg = match grouped_on {
                Some(GroupedSide::Canonical) => None,
                _ => mapping.aggregate,
            };
            let canonical_agg = match grouped_on {
                Some(GroupedSide::Canonical) => mapping.aggregate,
                _ => None,
            };
            out.push(ParsedValue {
                stand_in: SideValue::Plain {
                    sql: s.sql,
                    aggregate: stand_in_agg,
                },
                canonical: SideValue::Plain {
                    sql: c.sql,
                    aggregate: canonical_agg,
                },
                tolerance: mapping.tolerance,
            });
        }
        Ok(out)
    }

    fn parse_pivot(
        &self,
        pivot: &PivotSpec,
        keys: &[ParsedKey],
    ) -> Result<Vec<ParsedValue>, StandInContractError> {
        let attribute_column = quote_column(&pivot.attribute_column, "pivot.attribute_column")?;
        let value_column = quote_column(&pivot.value_column, "pivot.value_column")?;
        if pivot
            .attribute_column
            .eq_ignore_ascii_case(&pivot.value_column)
        {
            return Err(StandInContractError::new(
                "pivot.value_column",
                "must differ from pivot.attribute_column",
            ));
        }
        for key in keys {
            if let Some(s) = key.stand_in.as_ref().and_then(|s| s.bare.as_deref()) {
                for (field, col) in [
                    ("pivot.attribute_column", &pivot.attribute_column),
                    ("pivot.value_column", &pivot.value_column),
                ] {
                    if s.eq_ignore_ascii_case(col) {
                        return Err(StandInContractError::new(field, "must not be a key column"));
                    }
                }
            }
        }
        if pivot.attributes.is_empty() {
            return Err(StandInContractError::new(
                "pivot.attributes",
                "must contain at least one attribute",
            ));
        }
        let mut seen_attr = BTreeSet::new();
        let mut seen_dst: BTreeSet<String> = self
            .column_map
            .iter()
            .filter_map(|m| parse_column_expr(&m.canonical, &self.canonical, "c").ok())
            .map(|c| dedup_key(&c))
            .collect();
        let mut out = Vec::new();
        for (i, attr) in pivot.attributes.iter().enumerate() {
            let field = format!("pivot.attributes[{i}].attribute");
            validate_bounded_text(&attr.attribute, MAX_ATTRIBUTE_CHARS, &field)?;
            if !seen_attr.insert(attr.attribute.clone()) {
                return Err(StandInContractError::new(field, "duplicate attribute"));
            }
            let dst_field = format!("pivot.attributes[{i}].canonical");
            let c = parse_column_expr(&attr.canonical, &self.canonical, &dst_field)?;
            if !seen_dst.insert(dedup_key(&c)) {
                return Err(StandInContractError::new(
                    dst_field,
                    "duplicate canonical column mapping",
                ));
            }
            let value_sql = match &attr.value {
                Some(v) => {
                    parse_column_expr(v, &self.stand_in, &format!("pivot.attributes[{i}].value"))?
                        .sql
                }
                None => value_column.clone(),
            };
            check_tolerance(attr.tolerance, format!("pivot.attributes[{i}].tolerance"))?;
            out.push(ParsedValue {
                stand_in: SideValue::Attribute {
                    attribute_column: attribute_column.clone(),
                    attribute: attr.attribute.clone(),
                    value_sql,
                },
                canonical: SideValue::Plain {
                    sql: c.sql,
                    aggregate: None,
                },
                tolerance: attr.tolerance,
            });
        }
        Ok(out)
    }

    fn parse_function(
        &self,
        function: &StandInFunction,
        keys: &[ParsedKey],
    ) -> Result<ParsedFunction, StandInContractError> {
        let name_sql = quote_table(&self.stand_in, "stand_in")?;
        let arguments = if function.arguments.is_empty() {
            keys.iter().map(|k| k.canonical.sql.clone()).collect()
        } else {
            function
                .arguments
                .iter()
                .enumerate()
                .map(|(i, a)| {
                    parse_column_expr(
                        a,
                        &self.canonical,
                        &format!("stand_in_function.arguments[{i}]"),
                    )
                    .map(|e| e.sql)
                })
                .collect::<Result<Vec<_>, _>>()?
        };
        let output = parse_column_expr(
            &function.output,
            &self.canonical,
            "stand_in_function.output",
        )?;
        check_tolerance(function.tolerance, "stand_in_function.tolerance".into())?;
        Ok(ParsedFunction {
            name_sql,
            arguments,
            output,
            tolerance: function.tolerance,
        })
    }

    /// Emits a validated, read-only BigQuery reconciliation SQL query.
    ///
    /// Returning zero rows means the stand-in contract holds on the checked tables. Each row
    /// names its key and a `violation_reason`: `missing_in_stand_in`, `missing_in_canonical`,
    /// `column_mismatch`, `ambiguous_stand_in_value` / `ambiguous_canonical_value` (a grouped or
    /// pivoted key whose rows disagree on an `any_value` mapping or repeat an attribute), or
    /// `function_mismatch`.
    pub fn violation_sql(&self) -> Result<String, StandInContractError> {
        let analysis = self.analyze()?;
        let sql = if self.is_basic() {
            self.basic_violation_sql()?
        } else {
            self.extended_violation_sql(analysis)
        };
        ensure_generated_readonly(&sql)?;
        Ok(sql)
    }

    fn extended_violation_sql(&self, analysis: Analysis) -> String {
        let comparison = match self.mode {
            StandInMode::Equivalent => Comparison::NullSafe,
            StandInMode::Consistent => Comparison::NonNull,
        };
        let labels: Vec<String> = analysis.keys.iter().map(|k| k.label.clone()).collect();
        let canonical_table =
            quote_table(&self.canonical, "canonical").unwrap_or_else(|(_, _)| String::new());
        if let Some(function) = analysis.function {
            let side = SideSpec {
                cte_name: "_kumosql_canonical",
                table_sql: canonical_table,
                filters: analysis.canonical_filters,
                keys: analysis
                    .keys
                    .iter()
                    .map(|k| k.canonical.sql.clone())
                    .collect(),
                values: vec![SideValue::Plain {
                    sql: function.output.sql,
                    aggregate: None,
                }],
                grouped: false,
            };
            return function_reconciliation_sql(
                &side,
                &function.name_sql,
                &function.arguments,
                &labels,
                function.tolerance,
                comparison,
            );
        }
        let grouped_on = self.grouped_on();
        let mut stand_in_filters = analysis.stand_in_filters;
        if let Some(pivot) = &self.pivot {
            let column =
                quote_column(&pivot.attribute_column, "pivot.attribute_column").unwrap_or_default();
            let names = pivot
                .attributes
                .iter()
                .map(|a| kumosql_sql::quote_string_literal(&a.attribute))
                .collect::<Vec<_>>()
                .join(", ");
            stand_in_filters.insert(0, format!("{column} IN ({names})"));
        }
        let stand_in = SideSpec {
            cte_name: "_kumosql_stand_in",
            table_sql: quote_table(&self.stand_in, "stand_in").unwrap_or_default(),
            filters: stand_in_filters,
            keys: analysis
                .keys
                .iter()
                .filter_map(|k| k.stand_in.as_ref().map(|s| s.sql.clone()))
                .collect(),
            values: analysis.values.iter().map(|v| v.stand_in.clone()).collect(),
            grouped: grouped_on == Some(GroupedSide::StandIn) || self.pivot.is_some(),
        };
        let canonical = SideSpec {
            cte_name: "_kumosql_canonical",
            table_sql: canonical_table,
            filters: analysis.canonical_filters,
            keys: analysis
                .keys
                .iter()
                .map(|k| k.canonical.sql.clone())
                .collect(),
            values: analysis
                .values
                .iter()
                .map(|v| v.canonical.clone())
                .collect(),
            grouped: grouped_on == Some(GroupedSide::Canonical),
        };
        let tolerances: Vec<Option<f64>> = analysis.values.iter().map(|v| v.tolerance).collect();
        let enumerate = match self.key_coverage {
            KeyCoverage::Exact => Enumerate::Both,
            KeyCoverage::Subset => Enumerate::StandIn,
            KeyCoverage::Superset => Enumerate::Canonical,
        };
        reconciliation_sql(
            &stand_in,
            &canonical,
            &labels,
            &tolerances,
            comparison,
            enumerate,
        )
    }

    /// The original reconciliation query of a basic contract (see [`Self::is_basic`]).
    fn basic_violation_sql(&self) -> Result<String, StandInContractError> {
        let stand_in_table = quote_table(&self.stand_in, "stand_in")?;
        let canonical_table = quote_table(&self.canonical, "canonical")?;

        let where_sql = if self.preconditions.is_empty() {
            String::new()
        } else {
            let joined = self
                .preconditions
                .iter()
                .map(|p| format!("({p})"))
                .collect::<Vec<_>>()
                .join(" AND ");
            format!("\n  WHERE {joined}")
        };

        let keys: Vec<String> = self
            .keys
            .iter()
            .enumerate()
            .map(|(i, k)| quote_column(k.stand_in(), &format!("keys[{i}]")))
            .collect::<Result<Vec<_>, _>>()?;

        let join_on = keys
            .iter()
            .map(|k| format!("s.{k} IS NOT DISTINCT FROM c.{k}"))
            .collect::<Vec<_>>()
            .join(" AND ");

        let mismatches: Vec<String> = self
            .column_map
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let sc = quote_column(&m.stand_in, &format!("column_map[{i}].stand_in"))?;
                let cc = quote_column(&m.canonical, &format!("column_map[{i}].canonical"))?;
                Ok::<String, StandInContractError>(mismatch_expr(&sc, &cc, m.tolerance, self.mode))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let any_mismatch = mismatches.join("\n    OR ");

        let ctes = format!(
            "WITH _kumosql_stand_in AS (\n  SELECT\n    *,\n    TRUE AS _kumosql_present\n  FROM {stand_in_table}{where_sql}\n),\n\
             _kumosql_canonical AS (\n  SELECT\n    *,\n    TRUE AS _kumosql_present\n  FROM {canonical_table}{where_sql}\n)"
        );

        let sql = match (self.mode, self.key_coverage) {
            (StandInMode::Equivalent, KeyCoverage::Exact)
            | (StandInMode::Consistent, KeyCoverage::Exact) => {
                let key_proj = keys
                    .iter()
                    .map(|k| format!("COALESCE(s.{k}, c.{k}) AS {k}"))
                    .collect::<Vec<_>>()
                    .join(",\n  ");
                format!(
                    "{ctes}\n\
                     SELECT\n  {key_proj},\n  CASE\n    WHEN s._kumosql_present IS NULL THEN 'missing_in_stand_in'\n    WHEN c._kumosql_present IS NULL THEN 'missing_in_canonical'\n    ELSE 'column_mismatch'\n  END AS violation_reason\n\
                     FROM _kumosql_stand_in AS s\n\
                     FULL OUTER JOIN _kumosql_canonical AS c\n  ON {join_on}\n\
                     WHERE s._kumosql_present IS NULL\n  OR c._kumosql_present IS NULL\n  OR (\n    {any_mismatch}\n  )"
                )
            }
            (StandInMode::Consistent, KeyCoverage::Subset) => {
                let key_proj = keys
                    .iter()
                    .map(|k| format!("s.{k}"))
                    .collect::<Vec<_>>()
                    .join(",\n  ");
                format!(
                    "{ctes}\n\
                     SELECT\n  {key_proj},\n  CASE\n    WHEN c._kumosql_present IS NULL THEN 'missing_in_canonical'\n    ELSE 'column_mismatch'\n  END AS violation_reason\n\
                     FROM _kumosql_stand_in AS s\n\
                     LEFT JOIN _kumosql_canonical AS c\n  ON {join_on}\n\
                     WHERE c._kumosql_present IS NULL\n  OR (\n    {any_mismatch}\n  )"
                )
            }
            (StandInMode::Consistent, KeyCoverage::Superset) => {
                let key_proj = keys
                    .iter()
                    .map(|k| format!("c.{k}"))
                    .collect::<Vec<_>>()
                    .join(",\n  ");
                format!(
                    "{ctes}\n\
                     SELECT\n  {key_proj},\n  CASE\n    WHEN s._kumosql_present IS NULL THEN 'missing_in_stand_in'\n    ELSE 'column_mismatch'\n  END AS violation_reason\n\
                     FROM _kumosql_canonical AS c\n\
                     LEFT JOIN _kumosql_stand_in AS s\n  ON {join_on}\n\
                     WHERE s._kumosql_present IS NULL\n  OR (\n    {any_mismatch}\n  )"
                )
            }
            (StandInMode::Equivalent, _) => {
                return Err(StandInContractError::new(
                    "key_coverage",
                    "`mode: equivalent` requires `key_coverage: exact`",
                ));
            }
        };
        Ok(sql)
    }

    /// Emits this contract as a Dataform `.sqlx` `config { type: "assertion", ... }` file.
    ///
    /// When `assertion_name` is `None`, a safe identifier is derived from `stand_in_<id>`.
    pub fn dataform_assertion(
        &self,
        assertion_name: Option<&str>,
    ) -> Result<ContractAssertion, StandInContractError> {
        let sql = self.violation_sql()?;
        let default_desc = if self.stand_in_function.is_some() {
            format!(
                "{} stand-in function ({}) of {} by {}",
                self.mode.as_str(),
                self.key_coverage.as_str(),
                self.canonical,
                self.stand_in
            )
        } else {
            format!(
                "{} stand-in ({}) of {} by {}",
                self.mode.as_str(),
                self.key_coverage.as_str(),
                self.canonical,
                self.stand_in
            )
        };
        let desc = self.description.as_deref().unwrap_or(&default_desc);
        build_sqlx_assertion(
            &self.id,
            "stand_in",
            assertion_name,
            self.mode.as_str(),
            desc,
            sql,
        )
        .map_err(Into::into)
    }
}

fn mismatch_expr(sc: &str, cc: &str, tolerance: Option<f64>, mode: StandInMode) -> String {
    let comparison = match mode {
        StandInMode::Equivalent => Comparison::NullSafe,
        StandInMode::Consistent => Comparison::NonNull,
    };
    mismatch_sql(
        &format!("s.{sc}"),
        &format!("c.{cc}"),
        tolerance,
        comparison,
    )
}

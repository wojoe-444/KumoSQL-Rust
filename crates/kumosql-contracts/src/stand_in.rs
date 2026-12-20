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

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::sql_emit::{
    build_sqlx_assertion, ensure_generated_readonly, has_extension, parse_json_strict,
    parse_yaml_strict, quote_column, quote_table, validate_bounded_text, validate_description,
    validate_readonly_predicate, validate_table_ident, ContractAssertion, MAX_CONTRACT_ID_CHARS,
    MAX_OWNER_CHARS,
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ColumnMapping {
    /// Column name in the `stand_in` relation.
    pub stand_in: String,
    /// Column name in the `canonical` relation.
    pub canonical: String,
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
    /// Canonical identifier of the stand-in table/model.
    pub stand_in: String,
    /// Canonical identifier of the reference table/model (must differ from `stand_in`).
    pub canonical: String,
    /// Relationship strength (`equivalent` or `consistent`).
    pub mode: StandInMode,
    /// Expected key-set relationship (`exact`, `subset`, or `superset`).
    pub key_coverage: KeyCoverage,
    /// Non-empty list of shared join key columns.
    pub keys: Vec<String>,
    /// Non-empty list of mapped value columns to reconcile.
    pub column_map: Vec<ColumnMapping>,
    /// Optional read-only SQL filter predicates scoping both sides before reconciliation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preconditions: Vec<String>,
    /// Optional owning team or steward.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Optional human-readable description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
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

    /// Performs full structural, semantic, and SQL identifier validation.
    pub fn validate(&self) -> Result<(), StandInContractError> {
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

        if self.keys.is_empty() {
            return Err(StandInContractError::new(
                "keys",
                "must contain at least one key column",
            ));
        }
        let mut seen_keys = BTreeSet::new();
        for (i, key) in self.keys.iter().enumerate() {
            let field = format!("keys[{i}]");
            quote_column(key, &field)?;
            if !seen_keys.insert(key.to_ascii_lowercase()) {
                return Err(StandInContractError::new(field, "duplicate key column"));
            }
        }

        if self.column_map.is_empty() {
            return Err(StandInContractError::new(
                "column_map",
                "must contain at least one column mapping",
            ));
        }
        let mut seen_src = BTreeSet::new();
        let mut seen_dst = BTreeSet::new();
        for (i, mapping) in self.column_map.iter().enumerate() {
            let src_field = format!("column_map[{i}].stand_in");
            let dst_field = format!("column_map[{i}].canonical");
            quote_column(&mapping.stand_in, &src_field)?;
            quote_column(&mapping.canonical, &dst_field)?;
            if !seen_src.insert(mapping.stand_in.to_ascii_lowercase()) {
                return Err(StandInContractError::new(
                    src_field,
                    "duplicate stand_in column mapping",
                ));
            }
            if !seen_dst.insert(mapping.canonical.to_ascii_lowercase()) {
                return Err(StandInContractError::new(
                    dst_field,
                    "duplicate canonical column mapping",
                ));
            }
            if let Some(tol) = mapping.tolerance {
                if !tol.is_finite() || tol < 0.0 {
                    return Err(StandInContractError::new(
                        format!("column_map[{i}].tolerance"),
                        "tolerance must be a finite non-negative number",
                    ));
                }
            }
        }

        for (i, pred) in self.preconditions.iter().enumerate() {
            let field = format!("preconditions[{i}]");
            validate_readonly_predicate(pred, &self.stand_in, &field)?;
            validate_readonly_predicate(pred, &self.canonical, &field)?;
        }

        Ok(())
    }

    /// Emits a validated, read-only BigQuery reconciliation SQL query.
    ///
    /// Returning zero rows means the stand-in contract holds on the checked tables.
    pub fn violation_sql(&self) -> Result<String, StandInContractError> {
        self.validate()?;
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
            .map(|(i, k)| quote_column(k, &format!("keys[{i}]")))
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

        ensure_generated_readonly(&sql)?;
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
        let default_desc = format!(
            "{} stand-in ({}) of {} by {}",
            self.mode.as_str(),
            self.key_coverage.as_str(),
            self.canonical,
            self.stand_in
        );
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

fn format_tolerance(tol: f64) -> String {
    if tol == 0.0 {
        "0.0".to_owned()
    } else {
        let s = format!("{tol}");
        if s.contains('.') || s.contains('e') || s.contains('E') {
            s
        } else {
            format!("{s}.0")
        }
    }
}

fn mismatch_expr(sc: &str, cc: &str, tolerance: Option<f64>, mode: StandInMode) -> String {
    match (mode, tolerance) {
        (StandInMode::Equivalent, None) => format!("s.{sc} IS DISTINCT FROM c.{cc}"),
        (StandInMode::Consistent, None) => {
            format!("(s.{sc} IS NOT NULL AND c.{cc} IS NOT NULL AND s.{sc} != c.{cc})")
        }
        (StandInMode::Equivalent, Some(tol)) => {
            let t = format_tolerance(tol);
            format!(
                "((s.{sc} IS NULL) != (c.{cc} IS NULL) OR (s.{sc} IS NOT NULL AND c.{cc} IS NOT NULL AND ABS(CAST(s.{sc} AS FLOAT64) - CAST(c.{cc} AS FLOAT64)) > {t}))"
            )
        }
        (StandInMode::Consistent, Some(tol)) => {
            let t = format_tolerance(tol);
            format!(
                "(s.{sc} IS NOT NULL AND c.{cc} IS NOT NULL AND ABS(CAST(s.{sc} AS FLOAT64) - CAST(c.{cc} AS FLOAT64)) > {t})"
            )
        }
    }
}

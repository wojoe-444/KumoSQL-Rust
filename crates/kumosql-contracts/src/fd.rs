//! Typed Functional Dependency (FD) contracts (`kumosql/fd-contract/v1`).
//!
//! Supports four explicit dependency kinds:
//!
//! * [`FdKind::Entity`]: table/entity-level functional dependency (`determinant -> dependents`),
//!   convertible to [`kumosql_facts::Fact`] (when unfiltered) and
//!   [`kumosql_prover::FunctionalDependency`] for downstream proving and simplification.
//! * [`FdKind::Rollup`]: aggregation/hierarchy functional dependency (e.g. child key to parent
//!   rollup attribute).
//! * [`FdKind::Pick`]: deduplication/selection functional dependency that **requires** a non-empty
//!   [`TieBreakerKey`] list so non-deterministic picks fail validation immediately.
//! * [`FdKind::AsOf`]: temporal/effective-dated functional dependency that **requires** an
//!   [`AsOfRule`] describing the effective window.
//!
//! Contracts parse strictly from JSON or YAML (`#[serde(deny_unknown_fields)]`), emit validated
//! read-only BigQuery violation SQL, and render Dataform `.sqlx` assertion files without executing
//! any queries or touching the network or filesystem.

use std::collections::BTreeSet;

use kumosql_facts::{Fact, Matching};
use kumosql_prover::FunctionalDependency;
use serde::{Deserialize, Serialize};

use crate::sql_emit::{
    build_sqlx_assertion, ensure_generated_readonly, has_extension, parse_json_strict,
    parse_yaml_strict, quote_column, quote_table, validate_bounded_text, validate_description,
    validate_readonly_predicate, validate_table_ident, ContractAssertion, MAX_CONTRACT_ID_CHARS,
    MAX_OWNER_CHARS,
};

/// The `schema` value of every v1 typed functional dependency contract.
pub const FD_CONTRACT_SCHEMA: &str = "kumosql/fd-contract/v1";

/// Embedded Draft 2020-12 JSON Schema for `kumosql/fd-contract/v1`.
pub const FD_CONTRACT_JSON_SCHEMA: &str = include_str!("../schemas/fd-contract.schema.json");

/// Error returned when parsing, validating, converting, or emitting SQL for an [`FdContract`].
///
/// Messages identify fields, indexes, and constraint violations without echoing raw literal values
/// or sensitive SQL text.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{field}: {message}")]
pub struct FdContractError {
    /// Field path (e.g. `determinant[1]`, `tie_breaker`, `as_of.effective_to`).
    pub field: String,
    /// What failed validation.
    pub message: String,
}

impl From<(String, String)> for FdContractError {
    fn from((field, message): (String, String)) -> Self {
        Self { field, message }
    }
}

impl FdContractError {
    fn new(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            message: message.into(),
        }
    }
}

/// The kind of typed functional dependency contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FdKind {
    /// Entity/table-level functional dependency (`determinant -> dependents`).
    Entity,
    /// Aggregation/hierarchy rollup dependency.
    Rollup,
    /// Deterministic deduplication/selection dependency (requires `tie_breaker`).
    Pick,
    /// Effective-dated / temporal dependency (requires `as_of`).
    AsOf,
}

impl FdKind {
    /// Snake-case wire label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Entity => "entity",
            Self::Rollup => "rollup",
            Self::Pick => "pick",
            Self::AsOf => "as_of",
        }
    }
}

/// How `NULL` values in determinant columns are treated.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NullSemantics {
    /// Rows with any `NULL` determinant column are exempt from checking (`Matching::Sql`).
    #[default]
    IgnoreNulls,
    /// `NULL` equals `NULL` when grouping determinant tuples (`Matching::NullSafe`).
    DistinctNulls,
    /// Determinant columns must be non-null **and** uniquely determine dependents.
    NotNull,
}

impl NullSemantics {
    fn is_default(&self) -> bool {
        *self == Self::IgnoreNulls
    }

    fn to_matching(self) -> Matching {
        match self {
            Self::IgnoreNulls => Matching::Sql,
            Self::DistinctNulls | Self::NotNull => Matching::NullSafe,
        }
    }
}

/// Sort direction for a [`TieBreakerKey`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortDirection {
    /// Ascending order.
    #[default]
    Asc,
    /// Descending order.
    Desc,
}

impl SortDirection {
    fn is_default(&self) -> bool {
        *self == Self::Asc
    }
}

/// One deterministic ordering key required by [`FdKind::Pick`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TieBreakerKey {
    /// Column name used to break ties within a determinant group.
    pub column: String,
    /// Sort direction (`asc` by default).
    #[serde(default, skip_serializing_if = "SortDirection::is_default")]
    pub direction: SortDirection,
    /// Optional explicit null ordering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nulls_first: Option<bool>,
}

/// Effective-window rule required by [`FdKind::AsOf`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AsOfRule {
    /// Start column of the effective window.
    pub effective_from: String,
    /// Optional end column of the effective window. When omitted, each
    /// `(determinant..., effective_from)` must map to consistent dependents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_to: Option<String>,
    /// Optional window granularity descriptor (e.g. `"day"`, `"timestamp"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub granularity: Option<String>,
    /// Whether `effective_to` is inclusive (`[from, to]`) instead of half-open (`[from, to)`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inclusive_end: bool,
}

/// A versioned typed functional dependency contract (`kumosql/fd-contract/v1`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FdContract {
    /// Schema version string; must be [`FD_CONTRACT_SCHEMA`].
    pub schema: String,
    /// Stable contract identifier.
    pub id: String,
    /// Canonical table identifier (`table`, `dataset.table`, or `project.dataset.table`).
    pub table: String,
    /// Typed FD kind (`entity`, `rollup`, `pick`, or `as_of`).
    pub kind: FdKind,
    /// Non-empty list of determining columns.
    pub determinant: Vec<String>,
    /// Non-empty list of dependent columns (disjoint from `determinant`).
    pub dependents: Vec<String>,
    /// Optional owning team or steward.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Optional human-readable description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// How `NULL` determinant values are handled (default: `ignore_nulls`).
    #[serde(default, skip_serializing_if = "NullSemantics::is_default")]
    pub null_semantics: NullSemantics,
    /// Optional read-only SQL boolean predicate restricting checked rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    /// Deterministic tie-breaker keys; required and non-empty for [`FdKind::Pick`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tie_breaker: Option<Vec<TieBreakerKey>>,
    /// Temporal effective-window rule; required for [`FdKind::AsOf`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of: Option<AsOfRule>,
}

impl FdContract {
    /// Parses and validates a JSON FD contract document.
    pub fn from_json(text: &str) -> Result<Self, FdContractError> {
        let contract: Self = parse_json_strict(text)?;
        contract.validate()?;
        Ok(contract)
    }

    /// Parses and validates a YAML FD contract document.
    pub fn from_yaml(text: &str) -> Result<Self, FdContractError> {
        let contract: Self = parse_yaml_strict(text)?;
        contract.validate()?;
        Ok(contract)
    }

    /// Parses and validates a JSON or YAML FD contract document using `source`'s extension
    /// (`.json`, `.yaml`, `.yml`) or leading character as a format hint.
    pub fn from_str_auto(source: &str, text: &str) -> Result<Self, FdContractError> {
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
    pub fn to_json(&self) -> Result<String, FdContractError> {
        self.validate()?;
        serde_json::to_string_pretty(self)
            .map_err(|_| FdContractError::new("$", "failed to serialize contract as JSON"))
    }

    /// Serializes this contract as YAML after validating it.
    pub fn to_yaml(&self) -> Result<String, FdContractError> {
        self.validate()?;
        serde_yaml::to_string(self)
            .map_err(|_| FdContractError::new("$", "failed to serialize contract as YAML"))
    }

    /// Performs full structural and identifier validation.
    pub fn validate(&self) -> Result<(), FdContractError> {
        if self.schema != FD_CONTRACT_SCHEMA {
            return Err(FdContractError::new(
                "schema",
                format!("unsupported schema; expected `{FD_CONTRACT_SCHEMA}`"),
            ));
        }
        validate_bounded_text(&self.id, MAX_CONTRACT_ID_CHARS, "id")?;
        validate_table_ident(&self.table, "table")?;

        if let Some(owner) = &self.owner {
            validate_bounded_text(owner, MAX_OWNER_CHARS, "owner")?;
        }
        if let Some(desc) = &self.description {
            validate_description(desc)?;
        }

        if self.determinant.is_empty() {
            return Err(FdContractError::new(
                "determinant",
                "must contain at least one column",
            ));
        }
        if self.dependents.is_empty() {
            return Err(FdContractError::new(
                "dependents",
                "must contain at least one column",
            ));
        }

        let mut det_set = BTreeSet::new();
        for (i, col) in self.determinant.iter().enumerate() {
            let field = format!("determinant[{i}]");
            quote_column(col, &field)?;
            if !det_set.insert(col.to_ascii_lowercase()) {
                return Err(FdContractError::new(field, "duplicate determinant column"));
            }
        }

        let mut dep_set = BTreeSet::new();
        for (i, col) in self.dependents.iter().enumerate() {
            let field = format!("dependents[{i}]");
            quote_column(col, &field)?;
            let lower = col.to_ascii_lowercase();
            if !dep_set.insert(lower.clone()) {
                return Err(FdContractError::new(field, "duplicate dependent column"));
            }
            if det_set.contains(&lower) {
                return Err(FdContractError::new(
                    field,
                    "dependent column must be disjoint from determinant",
                ));
            }
        }

        if let Some(filter) = &self.filter {
            validate_readonly_predicate(filter, &self.table, "filter")?;
        }

        match self.kind {
            FdKind::Entity | FdKind::Rollup => {
                if self.tie_breaker.is_some() {
                    return Err(FdContractError::new(
                        "tie_breaker",
                        format!(
                            "`tie_breaker` is only valid when kind is `pick`, not `{}`",
                            self.kind.as_str()
                        ),
                    ));
                }
                if self.as_of.is_some() {
                    return Err(FdContractError::new(
                        "as_of",
                        format!(
                            "`as_of` is only valid when kind is `as_of`, not `{}`",
                            self.kind.as_str()
                        ),
                    ));
                }
            }
            FdKind::Pick => {
                if self.as_of.is_some() {
                    return Err(FdContractError::new(
                        "as_of",
                        "`as_of` is not valid when kind is `pick`",
                    ));
                }
                let Some(keys) = &self.tie_breaker else {
                    return Err(FdContractError::new(
                        "tie_breaker",
                        "required and must be non-empty when kind is `pick`",
                    ));
                };
                if keys.is_empty() {
                    return Err(FdContractError::new(
                        "tie_breaker",
                        "must contain at least one tie-breaker key when kind is `pick`",
                    ));
                }
                let mut seen_tb = BTreeSet::new();
                for (i, tb) in keys.iter().enumerate() {
                    let field = format!("tie_breaker[{i}].column");
                    quote_column(&tb.column, &field)?;
                    if !seen_tb.insert(tb.column.to_ascii_lowercase()) {
                        return Err(FdContractError::new(field, "duplicate tie-breaker column"));
                    }
                }
            }
            FdKind::AsOf => {
                if self.tie_breaker.is_some() {
                    return Err(FdContractError::new(
                        "tie_breaker",
                        "`tie_breaker` is not valid when kind is `as_of`",
                    ));
                }
                let Some(rule) = &self.as_of else {
                    return Err(FdContractError::new(
                        "as_of",
                        "required when kind is `as_of`",
                    ));
                };
                quote_column(&rule.effective_from, "as_of.effective_from")?;
                if let Some(eff_to) = &rule.effective_to {
                    quote_column(eff_to, "as_of.effective_to")?;
                    if eff_to.eq_ignore_ascii_case(&rule.effective_from) {
                        return Err(FdContractError::new(
                            "as_of.effective_to",
                            "must differ from `as_of.effective_from`",
                        ));
                    }
                }
                if let Some(gran) = &rule.granularity {
                    validate_bounded_text(gran, 64, "as_of.granularity")?;
                }
            }
        }

        Ok(())
    }

    /// Converts an unfiltered [`FdKind::Entity`] contract into a [`kumosql_facts::Fact`].
    ///
    /// Returns an error for non-entity kinds or filtered contracts rather than silently dropping
    /// `tie_breaker`, `as_of`, or raw SQL filter semantics.
    pub fn to_fact(&self) -> Result<Fact, FdContractError> {
        self.validate()?;
        if self.kind != FdKind::Entity {
            return Err(FdContractError::new(
                "kind",
                format!(
                    "only `entity` FD contracts convert directly to kumosql_facts::Fact (got `{}`)",
                    self.kind.as_str()
                ),
            ));
        }
        if self.filter.is_some() {
            return Err(FdContractError::new(
                "filter",
                "filtered entity FD contracts cannot be lowered losslessly to kumosql_facts::Fact; construct a Fact with a typed Predicate or use `to_prover_fd`",
            ));
        }
        Fact::functional_dependency(
            self.table.as_str(),
            self.determinant.iter().map(String::as_str),
            self.dependents.iter().map(String::as_str),
        )
        .determinant_matching(self.null_semantics.to_matching())
        .build()
        .map_err(|e| FdContractError::new("$", e.to_string()))
    }

    /// Converts an [`FdKind::Entity`] contract into a [`kumosql_prover::FunctionalDependency`],
    /// preserving any SQL `filter` predicate in `scope` and determinant null-matching semantics.
    pub fn to_prover_fd(&self) -> Result<FunctionalDependency, FdContractError> {
        self.validate()?;
        if self.kind != FdKind::Entity {
            return Err(FdContractError::new(
                "kind",
                format!(
                    "only `entity` FD contracts convert directly to kumosql_prover::FunctionalDependency (got `{}`)",
                    self.kind.as_str()
                ),
            ));
        }
        let mut fd = FunctionalDependency::new(&self.determinant, &self.dependents);
        if self.null_semantics == NullSemantics::IgnoreNulls {
            fd = fd.sql_matching();
        }
        if let Some(filter) = &self.filter {
            fd = fd.scoped(filter.clone());
        }
        Ok(fd)
    }

    /// Emits a validated, read-only BigQuery violation SQL query.
    ///
    /// Returning zero rows means the functional dependency contract holds on the checked table.
    pub fn violation_sql(&self) -> Result<String, FdContractError> {
        self.validate()?;
        let sql = match self.kind {
            FdKind::Entity | FdKind::Rollup => self.emit_value_fd_sql()?,
            FdKind::Pick => self.emit_pick_fd_sql()?,
            FdKind::AsOf => self.emit_as_of_fd_sql()?,
        };
        ensure_generated_readonly(&sql)?;
        Ok(sql)
    }

    /// Emits this contract as a Dataform `.sqlx` `config { type: "assertion", ... }` file.
    ///
    /// When `assertion_name` is `None`, a safe identifier is derived from `fd_<id>`.
    pub fn dataform_assertion(
        &self,
        assertion_name: Option<&str>,
    ) -> Result<ContractAssertion, FdContractError> {
        let sql = self.violation_sql()?;
        let default_desc = format!(
            "{} FD on {}: ({}) -> ({})",
            self.kind.as_str(),
            self.table,
            self.determinant.join(", "),
            self.dependents.join(", ")
        );
        let desc = self.description.as_deref().unwrap_or(&default_desc);
        build_sqlx_assertion(
            &self.id,
            "fd",
            assertion_name,
            self.kind.as_str(),
            desc,
            sql,
        )
        .map_err(Into::into)
    }

    fn quoted_det(&self) -> Result<Vec<String>, FdContractError> {
        self.determinant
            .iter()
            .enumerate()
            .map(|(i, c)| quote_column(c, &format!("determinant[{i}]")).map_err(Into::into))
            .collect()
    }

    fn quoted_dep(&self) -> Result<Vec<String>, FdContractError> {
        self.dependents
            .iter()
            .enumerate()
            .map(|(i, c)| quote_column(c, &format!("dependents[{i}]")).map_err(Into::into))
            .collect()
    }

    fn base_cte(&self) -> Result<String, FdContractError> {
        let table = quote_table(&self.table, "table")?;
        let mut clauses = Vec::new();
        if let Some(filter) = &self.filter {
            clauses.push(format!("({filter})"));
        }
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("\n  WHERE {}", clauses.join(" AND "))
        };
        Ok(format!(
            "WITH _kumosql_base AS (\n  SELECT *\n  FROM {table}{where_sql}\n)"
        ))
    }

    fn emit_value_fd_sql(&self) -> Result<String, FdContractError> {
        let base = self.base_cte()?;
        let det = self.quoted_det()?;
        let dep = self.quoted_dep()?;
        let det_list = det.join(", ");
        let det_not_null = det
            .iter()
            .map(|c| format!("{c} IS NOT NULL"))
            .collect::<Vec<_>>()
            .join(" AND ");
        let det_any_null = det
            .iter()
            .map(|c| format!("{c} IS NULL"))
            .collect::<Vec<_>>()
            .join(" OR ");
        let dep_conflict = dep
            .iter()
            .map(|c| {
                format!("(COUNT(DISTINCT {c}) > 1 OR (LOGICAL_OR({c} IS NULL) AND COUNT({c}) > 0))")
            })
            .collect::<Vec<_>>()
            .join("\n    OR ");

        match self.null_semantics {
            NullSemantics::IgnoreNulls => Ok(format!(
                "{base}\n\
                 SELECT\n  {det_list},\n  'multiple_dependent_values' AS violation_reason,\n  COUNT(*) AS row_count\n\
                 FROM _kumosql_base\n\
                 WHERE {det_not_null}\n\
                 GROUP BY {det_list}\n\
                 HAVING {dep_conflict}"
            )),
            NullSemantics::DistinctNulls => Ok(format!(
                "{base}\n\
                 SELECT\n  {det_list},\n  'multiple_dependent_values' AS violation_reason,\n  COUNT(*) AS row_count\n\
                 FROM _kumosql_base\n\
                 GROUP BY {det_list}\n\
                 HAVING {dep_conflict}"
            )),
            NullSemantics::NotNull => Ok(format!(
                "{base}\n\
                 SELECT\n  {det_list},\n  'null_determinant' AS violation_reason,\n  COUNT(*) AS row_count\n\
                 FROM _kumosql_base\n\
                 WHERE {det_any_null}\n\
                 GROUP BY {det_list}\n\
                 UNION ALL\n\
                 SELECT\n  {det_list},\n  'multiple_dependent_values' AS violation_reason,\n  COUNT(*) AS row_count\n\
                 FROM _kumosql_base\n\
                 WHERE {det_not_null}\n\
                 GROUP BY {det_list}\n\
                 HAVING {dep_conflict}"
            )),
        }
    }

    fn emit_pick_fd_sql(&self) -> Result<String, FdContractError> {
        let base = self.base_cte()?;
        let det = self.quoted_det()?;
        let det_list = det.join(", ");
        let tb_keys = self
            .tie_breaker
            .as_ref()
            .ok_or_else(|| FdContractError::new("tie_breaker", "required for pick FD"))?;
        let mut group_cols = det.clone();
        for (i, tb) in tb_keys.iter().enumerate() {
            let col = quote_column(&tb.column, &format!("tie_breaker[{i}].column"))?;
            if !group_cols.contains(&col) {
                group_cols.push(col);
            }
        }
        let group_list = group_cols.join(", ");
        let det_not_null = det
            .iter()
            .map(|c| format!("{c} IS NOT NULL"))
            .collect::<Vec<_>>()
            .join(" AND ");
        let det_any_null = det
            .iter()
            .map(|c| format!("{c} IS NULL"))
            .collect::<Vec<_>>()
            .join(" OR ");

        match self.null_semantics {
            NullSemantics::IgnoreNulls => Ok(format!(
                "{base}\n\
                 SELECT\n  {det_list},\n  'duplicate_tie_breaker' AS violation_reason,\n  COUNT(*) AS row_count\n\
                 FROM _kumosql_base\n\
                 WHERE {det_not_null}\n\
                 GROUP BY {group_list}\n\
                 HAVING COUNT(*) > 1"
            )),
            NullSemantics::DistinctNulls => Ok(format!(
                "{base}\n\
                 SELECT\n  {det_list},\n  'duplicate_tie_breaker' AS violation_reason,\n  COUNT(*) AS row_count\n\
                 FROM _kumosql_base\n\
                 GROUP BY {group_list}\n\
                 HAVING COUNT(*) > 1"
            )),
            NullSemantics::NotNull => Ok(format!(
                "{base}\n\
                 SELECT\n  {det_list},\n  'null_determinant' AS violation_reason,\n  COUNT(*) AS row_count\n\
                 FROM _kumosql_base\n\
                 WHERE {det_any_null}\n\
                 GROUP BY {det_list}\n\
                 UNION ALL\n\
                 SELECT\n  {det_list},\n  'duplicate_tie_breaker' AS violation_reason,\n  COUNT(*) AS row_count\n\
                 FROM _kumosql_base\n\
                 WHERE {det_not_null}\n\
                 GROUP BY {group_list}\n\
                 HAVING COUNT(*) > 1"
            )),
        }
    }

    fn emit_as_of_fd_sql(&self) -> Result<String, FdContractError> {
        let base = self.base_cte()?;
        let det = self.quoted_det()?;
        let dep = self.quoted_dep()?;
        let rule = self
            .as_of
            .as_ref()
            .ok_or_else(|| FdContractError::new("as_of", "required for as_of FD"))?;
        let eff_from = quote_column(&rule.effective_from, "as_of.effective_from")?;
        let det_list = det.join(", ");
        let det_not_null = det
            .iter()
            .map(|c| format!("{c} IS NOT NULL"))
            .collect::<Vec<_>>()
            .join(" AND ");
        let det_any_null = det
            .iter()
            .map(|c| format!("{c} IS NULL"))
            .collect::<Vec<_>>()
            .join(" OR ");

        let Some(eff_to_raw) = &rule.effective_to else {
            let mut group_cols = det.clone();
            if !group_cols.contains(&eff_from) {
                group_cols.push(eff_from);
            }
            let group_list = group_cols.join(", ");
            let dep_conflict = dep
                .iter()
                .map(|c| {
                    format!(
                        "(COUNT(DISTINCT {c}) > 1 OR (LOGICAL_OR({c} IS NULL) AND COUNT({c}) > 0))"
                    )
                })
                .collect::<Vec<_>>()
                .join("\n    OR ");

            return match self.null_semantics {
                NullSemantics::IgnoreNulls => Ok(format!(
                    "{base}\n\
                     SELECT\n  {det_list},\n  'conflicting_effective_start' AS violation_reason,\n  COUNT(*) AS row_count\n\
                     FROM _kumosql_base\n\
                     WHERE {det_not_null}\n\
                     GROUP BY {group_list}\n\
                     HAVING COUNT(*) > 1 AND ({dep_conflict})"
                )),
                NullSemantics::DistinctNulls => Ok(format!(
                    "{base}\n\
                     SELECT\n  {det_list},\n  'conflicting_effective_start' AS violation_reason,\n  COUNT(*) AS row_count\n\
                     FROM _kumosql_base\n\
                     GROUP BY {group_list}\n\
                     HAVING COUNT(*) > 1 AND ({dep_conflict})"
                )),
                NullSemantics::NotNull => Ok(format!(
                    "{base}\n\
                     SELECT\n  {det_list},\n  'null_determinant' AS violation_reason,\n  COUNT(*) AS row_count\n\
                     FROM _kumosql_base\n\
                     WHERE {det_any_null}\n\
                     GROUP BY {det_list}\n\
                     UNION ALL\n\
                     SELECT\n  {det_list},\n  'conflicting_effective_start' AS violation_reason,\n  COUNT(*) AS row_count\n\
                     FROM _kumosql_base\n\
                     WHERE {det_not_null}\n\
                     GROUP BY {group_list}\n\
                     HAVING COUNT(*) > 1 AND ({dep_conflict})"
                )),
            };
        };

        let eff_to = quote_column(eff_to_raw, "as_of.effective_to")?;
        let det_a_list = det
            .iter()
            .map(|c| format!("a.{c}"))
            .collect::<Vec<_>>()
            .join(", ");
        let join_on = match self.null_semantics {
            NullSemantics::IgnoreNulls | NullSemantics::NotNull => det
                .iter()
                .map(|c| format!("a.{c} = b.{c}"))
                .collect::<Vec<_>>()
                .join(" AND "),
            NullSemantics::DistinctNulls => det
                .iter()
                .map(|c| format!("a.{c} IS NOT DISTINCT FROM b.{c}"))
                .collect::<Vec<_>>()
                .join(" AND "),
        };
        let cmp = if rule.inclusive_end { "<=" } else { "<" };
        let invalid_cmp = if rule.inclusive_end { "<" } else { "<=" };
        let overlap_cond = format!(
            "(b.{eff_to} IS NULL OR a.{eff_from} {cmp} b.{eff_to}) AND (a.{eff_to} IS NULL OR b.{eff_from} {cmp} a.{eff_to})"
        );
        let dep_diff = dep
            .iter()
            .map(|c| format!("a.{c} IS DISTINCT FROM b.{c}"))
            .collect::<Vec<_>>()
            .join(" OR ");
        let overlap_where = match self.null_semantics {
            NullSemantics::IgnoreNulls | NullSemantics::NotNull => {
                let a_nn = det
                    .iter()
                    .map(|c| format!("a.{c} IS NOT NULL"))
                    .collect::<Vec<_>>()
                    .join(" AND ");
                format!("{a_nn} AND ({dep_diff})")
            }
            NullSemantics::DistinctNulls => format!("({dep_diff})"),
        };

        let mut branches = Vec::new();
        if self.null_semantics == NullSemantics::NotNull {
            branches.push(format!(
                "SELECT\n  {det_list},\n  'null_determinant' AS violation_reason,\n  COUNT(*) AS row_count\n\
                 FROM _kumosql_base\n\
                 WHERE {det_any_null}\n\
                 GROUP BY {det_list}"
            ));
        }
        branches.push(format!(
            "SELECT\n  {det_list},\n  'invalid_effective_window' AS violation_reason,\n  COUNT(*) AS row_count\n\
             FROM _kumosql_base\n\
             WHERE {eff_to} IS NOT NULL AND {eff_to} {invalid_cmp} {eff_from}\n\
             GROUP BY {det_list}"
        ));
        branches.push(format!(
            "SELECT\n  {det_a_list},\n  'overlapping_effective_window' AS violation_reason,\n  COUNT(*) AS row_count\n\
             FROM _kumosql_base AS a\n\
             INNER JOIN _kumosql_base AS b\n\
               ON {join_on}\n\
              AND {overlap_cond}\n\
             WHERE {overlap_where}\n\
             GROUP BY {det_a_list}"
        ));

        Ok(format!("{base}\n{}", branches.join("\nUNION ALL\n")))
    }
}

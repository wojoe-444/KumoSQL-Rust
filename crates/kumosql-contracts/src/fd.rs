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
//!
//! Beyond the basic shape, a contract may declare, all optionally and additively:
//!
//! * **derivation from another table** (`source_table` + [`DerivationRule`], `rollup` and `pick`
//!   only): the owner's dependents are derived from `source_table` at `rule.source_grain` via
//!   `rule.method` (`sum`, `max`, `latest`, `any_value`, ...) under `rule.scope_filter`; the check
//!   recomputes them from the source and compares them with the owner;
//! * **predicate picks** (`pick_predicate`): a `pick` defined by a flag such as
//!   `is_primary = TRUE`, checked as at most one picked row per determinant (`tie_breaker` stays
//!   supported, and may order the rows the predicate keeps);
//! * **per-dependent null semantics** (`dependent_null_semantics`, see [`DependentNulls`]), used by
//!   the check SQL and by the proof lowering ([`FdContract::to_prover_fd`]);
//! * **aliases** (the same column under another name in other tables), used when matching
//!   consumers and in the check SQL of the tables they name;
//! * **related owners** (other tables that carry the same FD), checked by
//!   [`FdContract::related_owner_checks`] or only reported.
//!
//! A contract that uses none of these ([`FdContract::is_basic`]) emits exactly the SQL it always
//! did. [`FdContract::from_str_auto`] also reads the header-less functional dependency spec shape
//! (`version: 1`, `source`, `dependent`, `where`, string `tie_breaker`); see
//! [`crate::contract_files`].

use std::collections::{BTreeMap, BTreeSet};

use kumosql_facts::{Fact, Matching};
use kumosql_prover::FunctionalDependency;
use serde::{Deserialize, Serialize};

use crate::sql_emit::{
    build_sqlx_assertion, ensure_generated_readonly, has_extension, is_valid_column_ident,
    parse_column_expr, parse_json_strict, parse_yaml_strict, quote_column, quote_table,
    validate_bounded_text, validate_description, validate_readonly_predicate, validate_table_ident,
    Aggregate, ContractAssertion, MAX_CONTRACT_ID_CHARS, MAX_OWNER_CHARS,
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

/// How `NULL` values of one dependent column are treated, by the check SQL and by proofs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DependentNulls {
    /// `NULL` is one value of the dependent (the default): two rows of one determinant agree only
    /// when both are `NULL` or both hold the same value, so `NULL` next to a value violates.
    #[default]
    NullIsValue,
    /// `NULL` means "unknown" and never conflicts: only the non-null values of a determinant must
    /// agree. A proof cannot rely on this dependent, so [`FdContract::to_prover_fd`] leaves it out.
    IgnoreNulls,
    /// The dependent is never `NULL` (reported as `null_dependent`), and agrees as
    /// `null_is_value` does.
    NotNull,
}

impl DependentNulls {
    /// Snake-case wire label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NullIsValue => "null_is_value",
            Self::IgnoreNulls => "ignore_nulls",
            Self::NotNull => "not_null",
        }
    }
}

/// How the rows of `source_table` determine one owner value per determinant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DerivationMethod {
    /// `SUM(x)`.
    Sum,
    /// `MIN(x)`.
    Min,
    /// `MAX(x)`.
    Max,
    /// `AVG(x)`.
    Avg,
    /// `COUNT(x)` (non-null values; a determinant without source rows counts 0).
    Count,
    /// `COUNT(DISTINCT x)` (a determinant without source rows counts 0).
    CountDistinct,
    /// `LOGICAL_OR(x)`.
    LogicalOr,
    /// `LOGICAL_AND(x)`.
    LogicalAnd,
    /// Every source row of the determinant holds the same value (`ambiguous_source_value`
    /// otherwise).
    AnyValue,
    /// The value of the source row with the highest `rule.order_by` (descending, nulls last).
    Latest,
    /// The value of the source row with the lowest `rule.order_by` (ascending, nulls last).
    Earliest,
}

impl DerivationMethod {
    /// Snake-case wire label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sum => "sum",
            Self::Min => "min",
            Self::Max => "max",
            Self::Avg => "avg",
            Self::Count => "count",
            Self::CountDistinct => "count_distinct",
            Self::LogicalOr => "logical_or",
            Self::LogicalAnd => "logical_and",
            Self::AnyValue => "any_value",
            Self::Latest => "latest",
            Self::Earliest => "earliest",
        }
    }

    fn aggregate(self) -> Option<Aggregate> {
        Some(match self {
            Self::Sum => Aggregate::Sum,
            Self::Min => Aggregate::Min,
            Self::Max => Aggregate::Max,
            Self::Avg => Aggregate::Avg,
            Self::Count => Aggregate::Count,
            Self::CountDistinct => Aggregate::CountDistinct,
            Self::LogicalOr => Aggregate::LogicalOr,
            Self::LogicalAnd => Aggregate::LogicalAnd,
            Self::AnyValue => Aggregate::AnyValue,
            Self::Latest | Self::Earliest => return None,
        })
    }

    fn is_ordered(self) -> bool {
        matches!(self, Self::Latest | Self::Earliest)
    }

    fn is_count(self) -> bool {
        matches!(self, Self::Count | Self::CountDistinct)
    }
}

/// How the owner's dependents derive from `source_table` (with [`FdContract::source_table`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DerivationRule {
    /// The columns that identify one source row (its grain). Optional; when given, the source must
    /// be unique on them (`source_grain_not_unique` otherwise) and they must include the source
    /// columns of the determinant.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_grain: Vec<String>,
    /// How the source rows of one determinant reduce to the owner's value. Required for `rollup`;
    /// refused for `pick`, whose value is the picked row's (`tie_breaker` / `pick_predicate`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<DerivationMethod>,
    /// Optional read-only SQL predicate over the source: only these source rows derive the owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_filter: Option<String>,
    /// The source columns that order rows for `latest` and `earliest` (required for them only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub order_by: Vec<String>,
    /// Owner column (a determinant or dependent) to the source column or scalar SQL expression it
    /// derives from. A column not listed is read under its alias scoped to `source_table`, else
    /// under its own name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub columns: BTreeMap<String, String>,
}

/// An alias scoped to one table: the column is named `column` in `table`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopedAlias {
    /// The column's name in `table`.
    pub column: String,
    /// The table that uses this name.
    pub table: String,
}

/// Another name of a determinant or dependent column.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ColumnAlias {
    /// A synonym used in some tables (matched when finding consumers only).
    Name(String),
    /// A synonym in one named table (matched when finding consumers, and used by the check SQL of
    /// that table: a related owner or the source table).
    Scoped(ScopedAlias),
}

impl ColumnAlias {
    /// The alias.
    pub fn column(&self) -> &str {
        match self {
            Self::Name(n) => n,
            Self::Scoped(s) => &s.column,
        }
    }

    /// The table it is scoped to, when it is.
    pub fn table(&self) -> Option<&str> {
        match self {
            Self::Name(_) => None,
            Self::Scoped(s) => Some(&s.table),
        }
    }
}

/// A related owner given with options.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelatedOwnerSpec {
    /// The other table that carries the same FD.
    pub table: String,
    /// Optional read-only SQL predicate over that table restricting the rows checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    /// `false`: only reported as related, never checked (default `true`).
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub check: bool,
}

fn default_true() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

/// Another table that carries the same FD (its columns named directly or by scoped aliases).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RelatedOwner {
    /// A table name: checked with the contract's own options.
    Table(String),
    /// A table with options.
    Detailed(RelatedOwnerSpec),
}

impl RelatedOwner {
    /// The related table.
    pub fn table(&self) -> &str {
        match self {
            Self::Table(t) => t,
            Self::Detailed(d) => &d.table,
        }
    }

    /// The related table's filter, when given.
    pub fn filter(&self) -> Option<&str> {
        match self {
            Self::Table(_) => None,
            Self::Detailed(d) => d.filter.as_deref(),
        }
    }

    /// Whether [`FdContract::related_owner_checks`] checks it.
    pub fn is_checked(&self) -> bool {
        match self {
            Self::Table(_) => true,
            Self::Detailed(d) => d.check,
        }
    }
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
    /// The table the dependents derive from, when it is not `table` (`rollup` and `pick` only;
    /// requires `rule`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_table: Option<String>,
    /// How the dependents derive from `source_table`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<DerivationRule>,
    /// A read-only SQL predicate that selects the picked row (`pick` only), e.g.
    /// `is_primary = TRUE`: at most one row per determinant may satisfy it. Over `source_table`
    /// when given, else over `table`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pick_predicate: Option<String>,
    /// Null handling per dependent column (default for every dependent: `null_is_value`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dependent_null_semantics: BTreeMap<String, DependentNulls>,
    /// Other names of determinant and dependent columns in other tables.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub aliases: BTreeMap<String, Vec<ColumnAlias>>,
    /// Other tables that carry the same FD.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related_owners: Vec<RelatedOwner>,
}

impl Default for FdContract {
    /// An empty `entity` contract to fill in with struct update syntax; it does not validate until
    /// `id`, `table`, `determinant` and `dependents` are set.
    fn default() -> Self {
        Self {
            schema: FD_CONTRACT_SCHEMA.to_owned(),
            id: String::new(),
            table: String::new(),
            kind: FdKind::Entity,
            determinant: Vec::new(),
            dependents: Vec::new(),
            owner: None,
            description: None,
            null_semantics: NullSemantics::IgnoreNulls,
            filter: None,
            tie_breaker: None,
            as_of: None,
            source_table: None,
            rule: None,
            pick_predicate: None,
            dependent_null_semantics: BTreeMap::new(),
            aliases: BTreeMap::new(),
            related_owners: Vec::new(),
        }
    }
}

/// The `{base}` CTE list's extra CTE names.
const SOURCE_CTE: &str = "_kumosql_source";
const DERIVED_CTE: &str = "_kumosql_derived";

fn same_table(a: &str, b: &str) -> bool {
    a.replace('`', "").eq_ignore_ascii_case(&b.replace('`', ""))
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
    ///
    /// Besides `kumosql/fd-contract/v1` documents, this reads the header-less functional
    /// dependency spec shape ([`crate::contract_files::read_fd_document`]); a document that
    /// declares the v1 `schema` is always parsed strictly as v1.
    pub fn from_str_auto(source: &str, text: &str) -> Result<Self, FdContractError> {
        crate::contract_files::read_fd_document(source, text).map(|loaded| loaded.contract)
    }

    /// [`FdContract::from_str_auto`] for `kumosql/fd-contract/v1` documents only.
    pub(crate) fn from_str_auto_v1(source: &str, text: &str) -> Result<Self, FdContractError> {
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

        self.validate_additions(&det_set, &dep_set)?;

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
                    if self.pick_predicate.is_some() {
                        return Ok(());
                    }
                    return Err(FdContractError::new(
                        "tie_breaker",
                        "required and must be non-empty when kind is `pick` (unless `pick_predicate` selects the picked row)",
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
        let dependents = self.provable_dependents()?;
        Fact::functional_dependency(
            self.table.as_str(),
            self.determinant.iter().map(String::as_str),
            dependents.iter().map(String::as_str),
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
        let dependents = self.provable_dependents()?;
        let mut fd = FunctionalDependency::new(&self.determinant, &dependents);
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
    /// Every row names the determinant, a `violation_reason` and a `row_count`. Besides the
    /// reasons of the basic kinds (`multiple_dependent_values`, `null_determinant`,
    /// `duplicate_tie_breaker`, `conflicting_effective_start`, `invalid_effective_window`,
    /// `overlapping_effective_window`), the optional additions report `multiple_picked_rows` (a
    /// `pick_predicate` keeps several rows of one determinant), `null_dependent` (a `not_null`
    /// dependent), `derived_value_mismatch` (the owner disagrees with the value derived from
    /// `source_table`), `ambiguous_source_value` (`any_value`, or rows tied on `order_by`, that
    /// disagree) and `source_grain_not_unique`.
    pub fn violation_sql(&self) -> Result<String, FdContractError> {
        self.validate()?;
        let main = match self.kind {
            FdKind::Entity | FdKind::Rollup => self.emit_value_fd_sql()?,
            FdKind::Pick if self.source_table.is_some() => self.emit_value_fd_sql()?,
            FdKind::Pick if self.pick_predicate.is_none() => self.emit_pick_fd_sql()?,
            FdKind::Pick => self.emit_predicate_pick_sql()?,
            FdKind::AsOf => self.emit_as_of_fd_sql()?,
        };
        let extra = self.extra_branches()?;
        let sql = if extra.is_empty() {
            main
        } else {
            format!("{main}\nUNION ALL\n{}", extra.join("\nUNION ALL\n"))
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
        let extra = self.derivation_ctes()?;
        Ok(format!(
            "WITH _kumosql_base AS (\n  SELECT *\n  FROM {table}{where_sql}\n){extra}"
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
        let dep_conflict = self.dep_conflicts(&dep);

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
            let dep_conflict = self.dep_conflicts(&dep);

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
        let dep_diff = self
            .dependents
            .iter()
            .zip(&dep)
            .map(|(raw, c)| self.dep_differs(raw, &format!("a.{c}"), &format!("b.{c}")))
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

// ------------------------------------------------------------------ optional additions

impl FdContract {
    /// Whether the contract uses none of the optional additions (`source_table`, `rule`,
    /// `pick_predicate`, `dependent_null_semantics`, `aliases`, `related_owners`). A basic
    /// contract emits exactly the SQL it did before they existed.
    pub fn is_basic(&self) -> bool {
        self.source_table.is_none()
            && self.rule.is_none()
            && self.pick_predicate.is_none()
            && self.dependent_null_semantics.is_empty()
            && self.aliases.is_empty()
            && self.related_owners.is_empty()
    }

    /// The null handling of dependent `column` (`null_is_value` unless
    /// `dependent_null_semantics` says otherwise).
    pub fn dependent_nulls(&self, column: &str) -> DependentNulls {
        self.dependent_null_semantics
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(column))
            .map(|(_, v)| *v)
            .unwrap_or_default()
    }

    /// The dependents a proof may rely on: every dependent except those whose nulls are ignored
    /// (a `NULL` there may sit next to any value, so the FD does not hold on it).
    pub fn provable_dependents(&self) -> Result<Vec<String>, FdContractError> {
        let kept: Vec<String> = self
            .dependents
            .iter()
            .filter(|d| self.dependent_nulls(d) != DependentNulls::IgnoreNulls)
            .cloned()
            .collect();
        if kept.is_empty() {
            return Err(FdContractError::new(
                "dependent_null_semantics",
                "every dependent ignores NULLs, so no dependent can be used as a proof premise",
            ));
        }
        Ok(kept)
    }

    /// The name determinant or dependent `column` has in `table`: its alias scoped to `table`,
    /// else `column` itself.
    pub fn column_in(&self, column: &str, table: &str) -> String {
        self.aliases
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(column))
            .and_then(|(_, entries)| {
                entries
                    .iter()
                    .find(|a| a.table().is_some_and(|t| same_table(t, table)))
            })
            .map(|a| a.column().to_owned())
            .unwrap_or_else(|| column.to_owned())
    }

    /// Every lower-case name determinant or dependent `column` may be read under in `table`:
    /// itself, its aliases without a table, and its aliases scoped to `table`.
    pub fn names_in(&self, column: &str, table: &str) -> Vec<String> {
        let mut names = vec![column.to_ascii_lowercase()];
        if let Some((_, entries)) = self
            .aliases
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(column))
        {
            for alias in entries {
                let applies = alias.table().is_none_or(|t| same_table(t, table));
                let name = alias.column().to_ascii_lowercase();
                if applies && !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        names
    }

    /// With `source_table`: every determinant and dependent column, in order, with the SQL that
    /// reads it from the source (a quoted column or a parenthesized expression). Empty without
    /// `source_table`.
    pub fn source_columns(&self) -> Result<Vec<(String, String)>, FdContractError> {
        if self.source_table.is_none() {
            return Ok(Vec::new());
        }
        self.determinant
            .iter()
            .chain(&self.dependents)
            .map(|c| Ok((c.clone(), self.source_column_sql(c, "rule.columns")?)))
            .collect()
    }

    /// The tables named by scoped aliases, in first-use order.
    pub fn alias_tables(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for alias in self.aliases.values().flatten() {
            if let Some(t) = alias.table() {
                if !out.iter().any(|o| same_table(o, t)) {
                    out.push(t.to_owned());
                }
            }
        }
        out
    }

    /// A copy whose table names (`table`, `source_table`, related owners, scoped alias tables)
    /// are replaced where `rename` returns a new name: to emit check SQL against the names a
    /// project uses. The copy is not validated.
    pub fn with_table_names(&self, rename: impl Fn(&str) -> Option<String>) -> FdContract {
        let swap = |t: &str| rename(t).unwrap_or_else(|| t.to_owned());
        let mut out = self.clone();
        out.table = swap(&self.table);
        out.source_table = self.source_table.as_deref().map(swap);
        for owner in &mut out.related_owners {
            match owner {
                RelatedOwner::Table(t) => *t = swap(t),
                RelatedOwner::Detailed(d) => d.table = swap(&d.table),
            }
        }
        for alias in out.aliases.values_mut().flatten() {
            if let ColumnAlias::Scoped(s) = alias {
                s.table = swap(&s.table);
            }
        }
        out
    }

    /// The read-only check of every related owner that is checked: `(table, sql)`. A related
    /// owner carries the value FD `determinant -> dependents` (with the `as_of` rule for
    /// `as_of` contracts), its columns named by the aliases scoped to it.
    pub fn related_owner_checks(&self) -> Result<Vec<(String, String)>, FdContractError> {
        self.validate()?;
        let mut out = Vec::new();
        for (i, owner) in self.related_owners.iter().enumerate() {
            if !owner.is_checked() {
                continue;
            }
            let table = owner.table();
            let rename = |c: &String| self.column_in(c, table);
            let related = FdContract {
                schema: self.schema.clone(),
                id: self.id.clone(),
                table: table.to_owned(),
                kind: if self.kind == FdKind::AsOf {
                    FdKind::AsOf
                } else {
                    FdKind::Entity
                },
                determinant: self.determinant.iter().map(rename).collect(),
                dependents: self.dependents.iter().map(rename).collect(),
                null_semantics: self.null_semantics,
                filter: owner.filter().map(str::to_owned),
                as_of: self.as_of.clone(),
                dependent_null_semantics: self
                    .dependent_null_semantics
                    .iter()
                    .map(|(k, v)| (self.column_in(k, table), *v))
                    .collect(),
                ..FdContract::default()
            };
            let sql = related.violation_sql().map_err(|e| {
                FdContractError::new(format!("related_owners[{i}].{}", e.field), e.message)
            })?;
            out.push((table.to_owned(), sql));
        }
        Ok(out)
    }

    /// Validation of the optional additions.
    fn validate_additions(
        &self,
        det_set: &BTreeSet<String>,
        dep_set: &BTreeSet<String>,
    ) -> Result<(), FdContractError> {
        for column in self.dependent_null_semantics.keys() {
            if !dep_set.contains(&column.to_ascii_lowercase()) {
                return Err(FdContractError::new(
                    "dependent_null_semantics",
                    "every key must be one of `dependents`",
                ));
            }
        }

        let mut scoped_names: BTreeSet<(String, String)> = BTreeSet::new();
        for (column, entries) in &self.aliases {
            let lower = column.to_ascii_lowercase();
            if !det_set.contains(&lower) && !dep_set.contains(&lower) {
                return Err(FdContractError::new(
                    "aliases",
                    "every key must be a `determinant` or `dependents` column",
                ));
            }
            if entries.is_empty() {
                return Err(FdContractError::new(
                    "aliases",
                    "every alias list must name at least one alias",
                ));
            }
            let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
            for (i, alias) in entries.iter().enumerate() {
                quote_column(alias.column(), &format!("aliases[{i}].column"))?;
                let scope = match alias.table() {
                    Some(t) => {
                        validate_table_ident(t, &format!("aliases[{i}].table"))?;
                        t.replace('`', "").to_ascii_lowercase()
                    }
                    None => String::new(),
                };
                let name = alias.column().to_ascii_lowercase();
                if !seen.insert((scope.clone(), name.clone())) {
                    return Err(FdContractError::new(
                        format!("aliases[{i}]"),
                        "duplicate alias",
                    ));
                }
                if !scope.is_empty() && !scoped_names.insert((scope, name)) {
                    return Err(FdContractError::new(
                        format!("aliases[{i}]"),
                        "two columns have the same alias in one table",
                    ));
                }
            }
            let tables: Vec<&str> = entries.iter().filter_map(ColumnAlias::table).collect();
            for (i, t) in tables.iter().enumerate() {
                if tables[..i].iter().any(|o| same_table(o, t)) {
                    return Err(FdContractError::new(
                        "aliases",
                        "a column has at most one alias per table",
                    ));
                }
            }
        }

        let mut related_seen: Vec<&str> = Vec::new();
        for (i, owner) in self.related_owners.iter().enumerate() {
            let field = format!("related_owners[{i}]");
            validate_table_ident(owner.table(), &format!("{field}.table"))?;
            if same_table(owner.table(), &self.table)
                || self
                    .source_table
                    .as_deref()
                    .is_some_and(|s| same_table(s, owner.table()))
            {
                return Err(FdContractError::new(
                    field,
                    "must differ from `table` and `source_table`",
                ));
            }
            if related_seen.iter().any(|o| same_table(o, owner.table())) {
                return Err(FdContractError::new(field, "duplicate related owner"));
            }
            related_seen.push(owner.table());
            if let Some(filter) = owner.filter() {
                validate_readonly_predicate(filter, owner.table(), &format!("{field}.filter"))?;
            }
        }

        if let Some(pred) = &self.pick_predicate {
            if self.kind != FdKind::Pick {
                return Err(FdContractError::new(
                    "pick_predicate",
                    format!(
                        "`pick_predicate` is only valid when kind is `pick`, not `{}`",
                        self.kind.as_str()
                    ),
                ));
            }
            let table = self.source_table.as_deref().unwrap_or(&self.table);
            validate_readonly_predicate(pred, table, "pick_predicate")?;
        }

        let Some(source) = &self.source_table else {
            if self.rule.is_some() {
                return Err(FdContractError::new("rule", "requires `source_table`"));
            }
            return Ok(());
        };
        if !matches!(self.kind, FdKind::Rollup | FdKind::Pick) {
            return Err(FdContractError::new(
                "source_table",
                format!(
                    "`source_table` is only valid when kind is `rollup` or `pick`, not `{}`",
                    self.kind.as_str()
                ),
            ));
        }
        validate_table_ident(source, "source_table")?;
        if same_table(source, &self.table) {
            return Err(FdContractError::new(
                "source_table",
                "must differ from `table`",
            ));
        }
        let Some(rule) = &self.rule else {
            return Err(FdContractError::new("rule", "required with `source_table`"));
        };
        match (self.kind, rule.method) {
            (FdKind::Rollup, None) => {
                return Err(FdContractError::new(
                    "rule.method",
                    "required when kind is `rollup`",
                ));
            }
            (FdKind::Pick, Some(_)) => {
                return Err(FdContractError::new(
                    "rule.method",
                    "not valid when kind is `pick`: the picked row (`tie_breaker` or `pick_predicate`) gives the value",
                ));
            }
            _ => {}
        }
        let ordered = rule.method.is_some_and(DerivationMethod::is_ordered);
        if ordered && rule.order_by.is_empty() {
            return Err(FdContractError::new(
                "rule.order_by",
                "required and non-empty for `latest` and `earliest`",
            ));
        }
        if !ordered && !rule.order_by.is_empty() {
            return Err(FdContractError::new(
                "rule.order_by",
                "only valid for `latest` and `earliest`",
            ));
        }
        let mut seen = BTreeSet::new();
        for (i, col) in rule.order_by.iter().enumerate() {
            let field = format!("rule.order_by[{i}]");
            quote_column(col, &field)?;
            if !seen.insert(col.to_ascii_lowercase()) {
                return Err(FdContractError::new(field, "duplicate column"));
            }
        }
        let mut grain = BTreeSet::new();
        for (i, col) in rule.source_grain.iter().enumerate() {
            let field = format!("rule.source_grain[{i}]");
            quote_column(col, &field)?;
            if !grain.insert(col.to_ascii_lowercase()) {
                return Err(FdContractError::new(field, "duplicate column"));
            }
        }
        for (column, expr) in &rule.columns {
            let lower = column.to_ascii_lowercase();
            if !det_set.contains(&lower) && !dep_set.contains(&lower) {
                return Err(FdContractError::new(
                    "rule.columns",
                    "every key must be a `determinant` or `dependents` column",
                ));
            }
            parse_column_expr(expr, source, "rule.columns")?;
        }
        if !grain.is_empty() {
            for (i, det) in self.determinant.iter().enumerate() {
                if let Some(bare) = self.source_column_name(det) {
                    if !grain.contains(&bare.to_ascii_lowercase()) {
                        return Err(FdContractError::new(
                            "rule.source_grain",
                            format!("must include the source column of `determinant[{i}]`"),
                        ));
                    }
                }
            }
        }
        if let Some(filter) = &rule.scope_filter {
            validate_readonly_predicate(filter, source, "rule.scope_filter")?;
        }
        Ok(())
    }

    /// The `HAVING` condition that flags a determinant whose rows disagree on any dependent
    /// (`quoted` are the quoted dependents, in order).
    fn dep_conflicts(&self, quoted: &[String]) -> String {
        self.dependents
            .iter()
            .zip(quoted)
            .map(|(raw, c)| match self.dependent_nulls(raw) {
                DependentNulls::IgnoreNulls => format!("(COUNT(DISTINCT {c}) > 1)"),
                DependentNulls::NullIsValue | DependentNulls::NotNull => {
                    format!(
                        "(COUNT(DISTINCT {c}) > 1 OR (LOGICAL_OR({c} IS NULL) AND COUNT({c}) > 0))"
                    )
                }
            })
            .collect::<Vec<_>>()
            .join("\n    OR ")
    }

    /// Whether two values `a` and `b` of dependent `raw` disagree under its null semantics.
    fn dep_differs(&self, raw: &str, a: &str, b: &str) -> String {
        match self.dependent_nulls(raw) {
            DependentNulls::IgnoreNulls => {
                format!("({a} IS NOT NULL AND {b} IS NOT NULL AND {a} != {b})")
            }
            DependentNulls::NullIsValue | DependentNulls::NotNull => {
                format!("{a} IS DISTINCT FROM {b}")
            }
        }
    }

    /// `AND`-joined `IS NOT NULL` over `cols` (prefixed), or `None` when determinant `NULL`s are
    /// grouped (`distinct_nulls`).
    fn det_filter(&self, cols: &[String], prefix: &str) -> Option<String> {
        (self.null_semantics != NullSemantics::DistinctNulls).then(|| {
            cols.iter()
                .map(|c| format!("{prefix}{c} IS NOT NULL"))
                .collect::<Vec<_>>()
                .join(" AND ")
        })
    }

    /// The bare source column an owner column derives from (`None` for an expression).
    fn source_column_name(&self, column: &str) -> Option<String> {
        let source = self.source_table.as_deref()?;
        if let Some(rule) = &self.rule {
            if let Some((_, expr)) = rule
                .columns
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(column))
            {
                return is_valid_column_ident(expr).then(|| expr.clone());
            }
        }
        Some(self.column_in(column, source))
    }

    /// The SQL that reads owner column `column` from the source.
    fn source_column_sql(&self, column: &str, field: &str) -> Result<String, FdContractError> {
        let source = self
            .source_table
            .as_deref()
            .ok_or_else(|| FdContractError::new("source_table", "required"))?;
        if let Some(rule) = &self.rule {
            if let Some((_, expr)) = rule
                .columns
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(column))
            {
                return Ok(parse_column_expr(expr, source, "rule.columns")?.sql);
            }
        }
        Ok(quote_column(&self.column_in(column, source), field)?)
    }

    /// The ordering columns of the source CTE (`_kumosql_o<i>`) with their `ORDER BY` suffix:
    /// the tie-breaker of a `pick`, or `rule.order_by` of `latest` / `earliest`.
    fn source_order(&self) -> Result<Vec<(String, String)>, FdContractError> {
        let mut out = Vec::new();
        if self.kind == FdKind::Pick {
            for (i, tb) in self.tie_breaker.iter().flatten().enumerate() {
                let col = quote_column(&tb.column, &format!("tie_breaker[{i}].column"))?;
                let dir = match tb.direction {
                    SortDirection::Asc => "ASC",
                    SortDirection::Desc => "DESC",
                };
                let nulls = match tb.nulls_first {
                    Some(true) => " NULLS FIRST",
                    Some(false) => " NULLS LAST",
                    None => "",
                };
                out.push((col, format!("{dir}{nulls}")));
            }
        } else if let Some(rule) = &self.rule {
            let dir = if rule.method == Some(DerivationMethod::Earliest) {
                "ASC NULLS LAST"
            } else {
                "DESC NULLS LAST"
            };
            for (i, col) in rule.order_by.iter().enumerate() {
                out.push((
                    quote_column(col, &format!("rule.order_by[{i}]"))?,
                    dir.to_owned(),
                ));
            }
        }
        Ok(out)
    }

    /// The source and derived CTEs (with a leading `,`), or empty without `source_table`.
    fn derivation_ctes(&self) -> Result<String, FdContractError> {
        let Some(source) = &self.source_table else {
            return Ok(String::new());
        };
        let rule = self
            .rule
            .as_ref()
            .ok_or_else(|| FdContractError::new("rule", "required with `source_table`"))?;
        let source_sql = quote_table(source, "source_table")?;
        let det = self.quoted_det()?;
        let dep = self.quoted_dep()?;
        let mut items = Vec::new();
        for (i, (raw, q)) in self.determinant.iter().zip(&det).enumerate() {
            items.push(format!(
                "{} AS {q}",
                self.source_column_sql(raw, &format!("determinant[{i}]"))?
            ));
        }
        for (i, (raw, q)) in self.dependents.iter().zip(&dep).enumerate() {
            items.push(format!(
                "{} AS {q}",
                self.source_column_sql(raw, &format!("dependents[{i}]"))?
            ));
        }
        let order = self.source_order()?;
        for (i, (col, _)) in order.iter().enumerate() {
            items.push(format!("{col} AS _kumosql_o{i}"));
        }
        for (i, col) in rule.source_grain.iter().enumerate() {
            items.push(format!(
                "{} AS _kumosql_g{i}",
                quote_column(col, &format!("rule.source_grain[{i}]"))?
            ));
        }
        if let Some(pred) = &self.pick_predicate {
            items.push(format!("({pred}) AS _kumosql_picked"));
        }
        let where_sql = match &rule.scope_filter {
            Some(f) => format!("\n  WHERE ({f})"),
            None => String::new(),
        };
        let source_cte = format!(
            ",\n{SOURCE_CTE} AS (\n  SELECT\n    {}\n  FROM {source_sql}{where_sql}\n)",
            items.join(",\n    ")
        );

        let det_list = det.join(", ");
        let mut conds: Vec<String> = Vec::new();
        if self.pick_predicate.is_some() {
            conds.push("_kumosql_picked".to_owned());
        }
        if let Some(f) = self.det_filter(&det, "") {
            conds.push(f);
        }
        let where_or_true = if conds.is_empty() {
            "TRUE".to_owned()
        } else {
            conds.join(" AND ")
        };
        let order_list = order
            .iter()
            .enumerate()
            .map(|(i, (_, dir))| format!("_kumosql_o{i} {dir}"))
            .collect::<Vec<_>>()
            .join(", ");
        let dep_list = dep.join(", ");
        let ordered_pick = format!(
            "SELECT {det_list}, {dep_list}\n  FROM {SOURCE_CTE}\n  WHERE {where_or_true}\n  QUALIFY ROW_NUMBER() OVER (PARTITION BY {det_list} ORDER BY {order_list}) = 1"
        );
        let grouped = |agg: Aggregate| {
            let values = dep
                .iter()
                .map(|c| format!("{} AS {c}", agg.apply(c)))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "SELECT {det_list}, {values}\n  FROM {SOURCE_CTE}\n  WHERE {where_or_true}\n  GROUP BY {det_list}"
            )
        };
        let derived = match (self.kind, rule.method) {
            (FdKind::Pick, _) if !order.is_empty() => ordered_pick,
            (FdKind::Pick, _) => grouped(Aggregate::AnyValue),
            (_, Some(m)) if m.is_ordered() => ordered_pick,
            (_, Some(m)) => grouped(m.aggregate().unwrap_or(Aggregate::AnyValue)),
            (_, None) => {
                return Err(FdContractError::new(
                    "rule.method",
                    "required when kind is `rollup`",
                ))
            }
        };
        Ok(format!("{source_cte},\n{DERIVED_CTE} AS (\n  {derived}\n)"))
    }

    /// The violation branches the optional additions add after the kind's own query.
    fn extra_branches(&self) -> Result<Vec<String>, FdContractError> {
        let mut out = Vec::new();
        let det = self.quoted_det()?;
        let dep = self.quoted_dep()?;
        let det_list = det.join(", ");

        let not_null: Vec<String> = self
            .dependents
            .iter()
            .zip(&dep)
            .filter(|(raw, _)| self.dependent_nulls(raw) == DependentNulls::NotNull)
            .map(|(_, q)| format!("{q} IS NULL"))
            .collect();
        if !not_null.is_empty() {
            out.push(format!(
                "SELECT\n  {det_list},\n  'null_dependent' AS violation_reason,\n  COUNT(*) AS row_count\n\
                 FROM _kumosql_base\n\
                 WHERE {}\n\
                 GROUP BY {det_list}",
                not_null.join(" OR ")
            ));
        }

        let (Some(_), Some(rule)) = (&self.source_table, &self.rule) else {
            return Ok(out);
        };
        let det_where = |extra: Option<&str>| -> String {
            let mut conds: Vec<String> = Vec::new();
            if let Some(e) = extra {
                conds.push(e.to_owned());
            }
            if let Some(f) = self.det_filter(&det, "") {
                conds.push(f);
            }
            if conds.is_empty() {
                String::new()
            } else {
                format!("\nWHERE {}", conds.join(" AND "))
            }
        };
        let order = self.source_order()?;
        let order_cols: Vec<String> = (0..order.len()).map(|i| format!("_kumosql_o{i}")).collect();

        if self.kind == FdKind::Pick {
            let (group, reason) = if order_cols.is_empty() {
                (det_list.clone(), "multiple_picked_rows")
            } else {
                (
                    format!("{det_list}, {}", order_cols.join(", ")),
                    "duplicate_tie_breaker",
                )
            };
            let picked = self.pick_predicate.as_ref().map(|_| "_kumosql_picked");
            out.push(format!(
                "SELECT\n  {det_list},\n  '{reason}' AS violation_reason,\n  COUNT(*) AS row_count\n\
                 FROM {SOURCE_CTE}{}\n\
                 GROUP BY {group}\n\
                 HAVING COUNT(*) > 1",
                det_where(picked)
            ));
        }
        match rule.method {
            Some(DerivationMethod::AnyValue) => out.push(format!(
                "SELECT\n  {det_list},\n  'ambiguous_source_value' AS violation_reason,\n  COUNT(*) AS row_count\n\
                 FROM {SOURCE_CTE}{}\n\
                 GROUP BY {det_list}\n\
                 HAVING {}",
                det_where(None),
                self.dep_conflicts(&dep)
            )),
            Some(m) if m.is_ordered() => out.push(format!(
                "SELECT\n  {det_list},\n  'ambiguous_source_value' AS violation_reason,\n  COUNT(*) AS row_count\n\
                 FROM {SOURCE_CTE}{}\n\
                 GROUP BY {det_list}, {}\n\
                 HAVING COUNT(*) > 1 AND ({})",
                det_where(None),
                order_cols.join(", "),
                self.dep_conflicts(&dep)
            )),
            _ => {}
        }
        if !rule.source_grain.is_empty() {
            let grain: Vec<String> = (0..rule.source_grain.len())
                .map(|i| format!("_kumosql_g{i}"))
                .collect();
            out.push(format!(
                "SELECT\n  {det_list},\n  'source_grain_not_unique' AS violation_reason,\n  COUNT(*) AS row_count\n\
                 FROM {SOURCE_CTE}\n\
                 GROUP BY {det_list}, {}\n\
                 HAVING COUNT(*) > 1",
                grain.join(", ")
            ));
        }

        let o_det = det
            .iter()
            .map(|c| format!("o.{c}"))
            .collect::<Vec<_>>()
            .join(", ");
        let join_on = det
            .iter()
            .map(|c| {
                if self.null_semantics == NullSemantics::DistinctNulls {
                    format!("o.{c} IS NOT DISTINCT FROM d.{c}")
                } else {
                    format!("o.{c} = d.{c}")
                }
            })
            .collect::<Vec<_>>()
            .join(" AND ");
        let count = rule.method.is_some_and(DerivationMethod::is_count);
        let mismatch = self
            .dependents
            .iter()
            .zip(&dep)
            .map(|(raw, c)| {
                let derived = if count {
                    format!("COALESCE(d.{c}, 0)")
                } else {
                    format!("d.{c}")
                };
                self.dep_differs(raw, &format!("o.{c}"), &derived)
            })
            .collect::<Vec<_>>()
            .join("\n    OR ");
        let o_filter = match self.det_filter(&det, "o.") {
            Some(f) => format!("{f} AND "),
            None => String::new(),
        };
        out.push(format!(
            "SELECT\n  {o_det},\n  'derived_value_mismatch' AS violation_reason,\n  COUNT(*) AS row_count\n\
             FROM _kumosql_base AS o\n\
             LEFT JOIN {DERIVED_CTE} AS d\n  ON {join_on}\n\
             WHERE {o_filter}({mismatch})\n\
             GROUP BY {o_det}"
        ));
        Ok(out)
    }

    /// A `pick` without `source_table` whose picked row is chosen by `pick_predicate` (and, when
    /// given, ordered by `tie_breaker`): at most one picked row per determinant.
    fn emit_predicate_pick_sql(&self) -> Result<String, FdContractError> {
        let base = self.base_cte()?;
        let det = self.quoted_det()?;
        let det_list = det.join(", ");
        let pred = self
            .pick_predicate
            .as_deref()
            .ok_or_else(|| FdContractError::new("pick_predicate", "required"))?;
        let mut group_cols = det.clone();
        for (i, tb) in self.tie_breaker.iter().flatten().enumerate() {
            let col = quote_column(&tb.column, &format!("tie_breaker[{i}].column"))?;
            if !group_cols.contains(&col) {
                group_cols.push(col);
            }
        }
        let reason = if self.tie_breaker.is_some() {
            "duplicate_tie_breaker"
        } else {
            "multiple_picked_rows"
        };
        let mut conds = vec![format!("({pred})")];
        if let Some(f) = self.det_filter(&det, "") {
            conds.push(f);
        }
        let mut branches = Vec::new();
        if self.null_semantics == NullSemantics::NotNull {
            let det_any_null = det
                .iter()
                .map(|c| format!("{c} IS NULL"))
                .collect::<Vec<_>>()
                .join(" OR ");
            branches.push(format!(
                "SELECT\n  {det_list},\n  'null_determinant' AS violation_reason,\n  COUNT(*) AS row_count\n\
                 FROM _kumosql_base\n\
                 WHERE {det_any_null}\n\
                 GROUP BY {det_list}"
            ));
        }
        branches.push(format!(
            "SELECT\n  {det_list},\n  '{reason}' AS violation_reason,\n  COUNT(*) AS row_count\n\
             FROM _kumosql_base\n\
             WHERE {}\n\
             GROUP BY {}\n\
             HAVING COUNT(*) > 1",
            conds.join(" AND "),
            group_cols.join(", ")
        ));
        Ok(format!("{base}\n{}", branches.join("\nUNION ALL\n")))
    }
}

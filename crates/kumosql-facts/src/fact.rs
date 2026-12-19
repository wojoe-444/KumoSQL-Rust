//! The fact types and their precise meaning.
//!
//! Every fact is a statement about the **bag** (multiset) of rows of one or more relations.
//! A fact never says anything about row order. Each fact carries [`Scope`]s: the statement is
//! about the rows of a relation for which the scope filter is `TRUE` (the `WHERE` rule, so
//! `FALSE` and `UNKNOWN` rows are out of scope).
//!
//! # Semantics at a glance
//!
//! | Fact | Holds when |
//! | --- | --- |
//! | [`RowPredicateFact`] | every in-scope row makes the predicate `TRUE` (or, with [`UnknownHandling::Permitted`], not `FALSE`) |
//! | [`UniqueFact`] | no two in-scope rows agree on the key columns under the fact's [`Matching`] |
//! | [`NotNullFact`] | no in-scope row has `NULL` in the column |
//! | [`InclusionFact`] | every in-scope child key tuple occurs among the in-scope parent key tuples |
//! | [`FunctionalDependencyFact`] | in-scope rows that agree on the determinant agree on the dependent columns |
//! | [`DisjointKeysFact`] | no in-scope left key tuple agrees with an in-scope right key tuple under the fact's [`Matching`] |
//! | [`ColumnAgreementFact`] | joining in-scope child rows to in-scope parent rows on the keys with SQL `=` (a `LEFT JOIN`, or only the matched pairs), each child payload column `IS NOT DISTINCT FROM` its parent column |
//!
//! Duplicate rows are legal everywhere unless a [`UniqueFact`] forbids them: a functional
//! dependency can hold on a bag with identical duplicate rows, and a set inclusion says nothing
//! about how often a tuple occurs.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::ident::{quote, Column, FactId, Relation};
use crate::predicate::{write_column, Predicate};

/// How two tuples are compared for agreement in keys, determinants and inclusion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Matching {
    /// SQL `=`: a tuple containing any `NULL` agrees with nothing, itself included. This is the
    /// semantics of a SQL `UNIQUE` constraint and of a `MATCH SIMPLE` foreign key: tuples with
    /// a `NULL` neither conflict (uniqueness, determinants) nor need a parent (inclusion).
    Sql,
    /// `IS NOT DISTINCT FROM`: `NULL` agrees with `NULL` and with nothing else. This is the
    /// semantics of `GROUP BY`, `DISTINCT` and Dataform's `uniqueKey` assertions. Strictly
    /// stronger than [`Matching::Sql`] for uniqueness and inclusion.
    NullSafe,
}

impl Matching {
    fn name(self) -> &'static str {
        match self {
            Matching::Sql => "sql",
            Matching::NullSafe => "null_safe",
        }
    }
}

/// What a row predicate does when it evaluates to `UNKNOWN`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownHandling {
    /// `UNKNOWN` violates the fact: the row must make the predicate `TRUE`. The strong reading,
    /// the one under which `status IN ('a', 'b')` also implies `status IS NOT NULL`.
    Violates,
    /// `UNKNOWN` is allowed: only `FALSE` violates. This is a Dataform `rowConditions`
    /// assertion, which selects rows where `NOT (condition)` is `TRUE`, and a SQL `CHECK`
    /// constraint. A passing check under this reading does **not** imply non-nullness.
    Permitted,
}

impl UnknownHandling {
    fn name(self) -> &'static str {
        match self {
            UnknownHandling::Violates => "violates",
            UnknownHandling::Permitted => "permitted",
        }
    }
}

/// Whether an inclusion constrains tuple multiplicity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InclusionMultiplicity {
    /// Set inclusion: each child tuple occurs at least once in the parent. Counts are ignored.
    Set,
    /// Bag containment: each tuple occurs in the child at most as often as in the parent.
    /// Implies [`InclusionMultiplicity::Set`]; the converse does not hold.
    Bag,
}

impl InclusionMultiplicity {
    fn name(self) -> &'static str {
        match self {
            InclusionMultiplicity::Set => "set",
            InclusionMultiplicity::Bag => "bag",
        }
    }
}

/// Which joined rows a [`ColumnAgreementFact`] compares.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum AgreementMode {
    /// `child LEFT JOIN parent`: every in-scope child row is compared. A child row that matches no
    /// in-scope parent row is compared with the `NULL`s the join supplies, so its payload columns
    /// must all be `NULL`. Reading the child's payload columns is then row for row the same as
    /// joining the parent and reading the parent's columns, whenever the join cannot fan out.
    #[default]
    LeftJoin,
    /// `child INNER JOIN parent`: only the matched (child, parent) pairs are compared. A child row
    /// without a match is unconstrained.
    MatchedOnly,
}

impl AgreementMode {
    fn name(self) -> &'static str {
        match self {
            AgreementMode::LeftJoin => "left_join",
            AgreementMode::MatchedOnly => "matched_only",
        }
    }
}

/// The rows of one relation selected by a filter: the rows a scoped fact is about.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Scope {
    /// The relation.
    pub relation: Relation,
    /// A row is in scope when this evaluates to `TRUE`. Defaults to `TRUE` (all rows).
    #[serde(default = "Predicate::always")]
    pub filter: Predicate,
}

impl Scope {
    /// All rows of `relation`.
    pub fn all(relation: impl Into<Relation>) -> Self {
        Self {
            relation: relation.into(),
            filter: Predicate::True,
        }
    }

    /// The rows of `relation` for which `filter` is `TRUE`.
    pub fn filtered(relation: impl Into<Relation>, filter: Predicate) -> Self {
        Self {
            relation: relation.into(),
            filter,
        }
    }

    fn normalized(&self) -> Scope {
        Scope {
            relation: self.relation.clone(),
            filter: self.filter.normalized(),
        }
    }

    fn canonical(&self) -> String {
        format!(
            "scope({},{})",
            quote(self.relation.as_str()),
            self.filter.canonical()
        )
    }

    fn validate(&self) -> Result<(), FactError> {
        check_name(self.relation.as_str(), "relation")?;
        validate_predicate(&self.filter)
    }
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.relation.as_str())?;
        if !self.filter.is_always() {
            write!(f, " WHERE {}", self.filter)?;
        }
        Ok(())
    }
}

/// Every in-scope row satisfies a predicate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowPredicateFact {
    /// The rows the fact is about.
    pub scope: Scope,
    /// The condition each in-scope row meets.
    pub predicate: Predicate,
    /// How `UNKNOWN` is treated.
    pub unknown: UnknownHandling,
}

/// No two in-scope rows agree on the key columns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UniqueFact {
    /// The rows the fact is about.
    pub scope: Scope,
    /// The key columns (non-empty, no repeats).
    pub columns: Vec<Column>,
    /// How key tuples with `NULL` compare. See [`Matching`].
    pub matching: Matching,
}

/// No in-scope row has `NULL` in the column.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotNullFact {
    /// The rows the fact is about.
    pub scope: Scope,
    /// The column that is never `NULL`.
    pub column: Column,
}

/// Every in-scope child key tuple occurs among the in-scope parent key tuples.
///
/// The parent columns need **not** be unique: this is inclusion, not a foreign key. Column `i`
/// of the child is matched with column `i` of the parent.
///
/// Filtering the child preserves the fact; filtering the parent may destroy it. That asymmetry
/// is why the two sides carry separate scopes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InclusionFact {
    /// The child (referencing) rows.
    pub child: Scope,
    /// The child key columns, matched positionally with `parent_columns`.
    pub child_columns: Vec<Column>,
    /// The parent (referenced) rows.
    pub parent: Scope,
    /// The parent key columns.
    pub parent_columns: Vec<Column>,
    /// How tuples with `NULL` compare. Under [`Matching::Sql`] a child tuple containing any
    /// `NULL` is exempt (and `NULL`-containing parent tuples match nothing); under
    /// [`Matching::NullSafe`] an all-or-partly-`NULL` child tuple needs an identical parent tuple.
    pub matching: Matching,
    /// Set inclusion or bag containment.
    pub multiplicity: InclusionMultiplicity,
}

/// In-scope rows that agree on the determinant agree on the dependent columns.
///
/// *Determinant agreement* follows `determinant_matching`. *Dependent agreement* is always
/// null-safe: `NULL` equals `NULL` and differs from every non-`NULL` value, so a group that
/// mixes `NULL` and a value violates the dependency. The determinant may be empty (the
/// dependent columns are constant across the scope). Duplicate identical rows are allowed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionalDependencyFact {
    /// The rows the fact is about.
    pub scope: Scope,
    /// The determining columns (possibly empty, no repeats).
    pub determinant: Vec<Column>,
    /// The determined columns (non-empty, no repeats, not all inside the determinant).
    pub dependent: Vec<Column>,
    /// How determinant tuples with `NULL` compare.
    pub determinant_matching: Matching,
}

/// No in-scope left key tuple agrees with an in-scope right key tuple: the two sides partition
/// the key space.
///
/// Column `i` of the left side is matched with column `i` of the right side. A set property:
/// it says nothing about duplicates **within** one side (that is a [`UniqueFact`]), and it is
/// the same whether a shared key occurs once or many times. The relation is symmetric, so the
/// two sides normalize into one order and a fact and its mirror image share an identity.
///
/// Under [`Matching::Sql`] a tuple containing any `NULL` agrees with nothing, so `NULL` keys
/// may occur on both sides. Under [`Matching::NullSafe`] `NULL` agrees with `NULL`, so a
/// `NULL` key on both sides breaks the fact. Null-safe disjointness implies SQL disjointness;
/// the converse needs non-null keys.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisjointKeysFact {
    /// One side (for example the active rows).
    pub left: Scope,
    /// The left key columns, matched positionally with `right_columns`.
    pub left_columns: Vec<Column>,
    /// The other side (for example the archived rows).
    pub right: Scope,
    /// The right key columns.
    pub right_columns: Vec<Column>,
    /// How key tuples with `NULL` compare.
    pub matching: Matching,
}

/// Payload columns a child relation carries agree with the columns a join to the parent supplies.
///
/// Join the in-scope `child` rows to the in-scope `parent` rows on `child_keys[i] =
/// parent_keys[i]` (SQL `=`: a key tuple containing a `NULL` matches nothing, as in a SQL join).
/// For every joined row, each `child_columns[i] IS NOT DISTINCT FROM parent_columns[i]`:
///
/// * a matched pair agrees on every payload column, `NULL` with `NULL` included; when the parent
///   has several rows with the child's key, **every** one of them must agree;
/// * under [`AgreementMode::LeftJoin`] a child row with no matching in-scope parent row is
///   compared with the `NULL`s of the outer join, so its payload columns must all be `NULL`; under
///   [`AgreementMode::MatchedOnly`] such a row is unconstrained.
///
/// The parent keys need **not** be unique: this fact says nothing about fan-out. Using it to drop
/// a join also needs a unique key on the parent. Value agreement is by value identity of the
/// reference semantics (`Value` equality), the same null-safe comparison a functional
/// dependency's dependents use.
///
/// Key pairs and payload pairs each normalize as aligned pairs (sorted, duplicates removed), so
/// the order the columns are listed in does not change the fact's identity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnAgreementFact {
    /// The rows that carry the pre-populated columns.
    pub child: Scope,
    /// The child join key columns, matched positionally with `parent_keys`.
    pub child_keys: Vec<Column>,
    /// The rows the join reads the canonical columns from.
    pub parent: Scope,
    /// The parent join key columns.
    pub parent_keys: Vec<Column>,
    /// The child payload columns, matched positionally with `parent_columns`.
    pub child_columns: Vec<Column>,
    /// The parent payload columns.
    pub parent_columns: Vec<Column>,
    /// Which joined rows are compared.
    #[serde(default)]
    pub mode: AgreementMode,
}

/// An extension fact whose meaning is owned by the crate that defines `kind`.
///
/// The facts crate stores, identifies, serializes and explains custom facts but gives them no
/// reference semantics. See the crate documentation for how to promote a custom fact into a
/// first-class kind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomFact {
    /// A namespaced kind such as `acme/monotone_sequence`: non-empty, no whitespace or control
    /// characters.
    pub kind: String,
    /// The scopes the fact is about, in a kind-defined order.
    pub scopes: Vec<Scope>,
    /// Kind-defined parameters. Object keys are sorted for identity.
    #[serde(default)]
    pub parameters: serde_json::Value,
}

/// A statement about the rows of one or more relations.
///
/// The enum is `#[non_exhaustive]`: later releases add kinds, so downstream `match`es need a
/// wildcard arm. Treat unknown kinds as opaque and keep their identity, never drop them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "fact", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Fact {
    /// See [`RowPredicateFact`].
    RowPredicate(RowPredicateFact),
    /// See [`UniqueFact`].
    Unique(UniqueFact),
    /// See [`NotNullFact`].
    NotNull(NotNullFact),
    /// See [`InclusionFact`].
    Inclusion(InclusionFact),
    /// See [`FunctionalDependencyFact`].
    FunctionalDependency(FunctionalDependencyFact),
    /// See [`DisjointKeysFact`].
    DisjointKeys(DisjointKeysFact),
    /// See [`ColumnAgreementFact`].
    ColumnAgreement(ColumnAgreementFact),
    /// See [`CustomFact`].
    Custom(CustomFact),
}

/// A fact that cannot be constructed because it is ill-formed. Messages name structure, never
/// data.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FactError {
    /// A relation, column or kind name is empty or has control characters.
    #[error("{what} name is empty or contains control characters")]
    BadName {
        /// Which kind of name.
        what: &'static str,
    },
    /// A column list that must be non-empty is empty.
    #[error("{what} must name at least one column")]
    EmptyColumns {
        /// Which list.
        what: &'static str,
    },
    /// A column occurs twice in a list that must not repeat.
    #[error("column `{column}` repeats in {what}")]
    DuplicateColumn {
        /// Which list.
        what: &'static str,
        /// The repeated column.
        column: Column,
    },
    /// Child and parent column lists of an inclusion differ in length.
    #[error("inclusion has {child} child columns but {parent} parent columns")]
    ArityMismatch {
        /// Number of child columns.
        child: usize,
        /// Number of parent columns.
        parent: usize,
    },
    /// Every dependent column is already in the determinant, so the dependency is trivially true.
    #[error("functional dependency is trivial: every dependent column is in the determinant")]
    TrivialDependency,
    /// An `IN` list is empty.
    #[error("`IN` list is empty")]
    EmptyInList,
    /// Left and right column lists of a disjoint-keys fact differ in length.
    #[error("disjoint keys have {left} left columns but {right} right columns")]
    KeyArityMismatch {
        /// Number of left columns.
        left: usize,
        /// Number of right columns.
        right: usize,
    },
    /// Child and parent column lists of a column agreement differ in length.
    #[error("column agreement has {child} child {what} but {parent} parent {what}")]
    AgreementArityMismatch {
        /// Which lists (`key columns` or `payload columns`).
        what: &'static str,
        /// Number of child columns.
        child: usize,
        /// Number of parent columns.
        parent: usize,
    },
}

fn check_name(name: &str, what: &'static str) -> Result<(), FactError> {
    if name.is_empty() || name.chars().any(char::is_control) {
        Err(FactError::BadName { what })
    } else {
        Ok(())
    }
}

fn validate_predicate(predicate: &Predicate) -> Result<(), FactError> {
    for column in predicate.columns() {
        check_name(column.as_str(), "column")?;
    }
    fn walk(p: &Predicate) -> Result<(), FactError> {
        match p {
            Predicate::In { values, .. } if values.is_empty() => Err(FactError::EmptyInList),
            Predicate::Not { operand } => walk(operand),
            Predicate::And { operands } | Predicate::Or { operands } => {
                operands.iter().try_for_each(walk)
            }
            _ => Ok(()),
        }
    }
    walk(predicate)
}

fn validate_columns(
    columns: &[Column],
    what: &'static str,
    allow_empty: bool,
) -> Result<(), FactError> {
    if columns.is_empty() && !allow_empty {
        return Err(FactError::EmptyColumns { what });
    }
    let mut seen = BTreeSet::new();
    for column in columns {
        check_name(column.as_str(), "column")?;
        if !seen.insert(column) {
            return Err(FactError::DuplicateColumn {
                what,
                column: column.clone(),
            });
        }
    }
    Ok(())
}

fn sorted_unique(columns: &[Column]) -> Vec<Column> {
    let mut v = columns.to_vec();
    v.sort();
    v.dedup();
    v
}

fn quoted_list(columns: &[Column]) -> String {
    let items: Vec<String> = columns.iter().map(|c| quote(c.as_str())).collect();
    format!("[{}]", items.join(","))
}

fn write_columns(f: &mut fmt::Formatter<'_>, columns: &[Column]) -> fmt::Result {
    for (i, c) in columns.iter().enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }
        write_column(f, c)?;
    }
    Ok(())
}

impl Fact {
    /// Checks that the fact is well-formed.
    ///
    /// # Errors
    /// A [`FactError`] naming the structural problem.
    pub fn validate(&self) -> Result<(), FactError> {
        match self {
            Fact::RowPredicate(f) => {
                f.scope.validate()?;
                validate_predicate(&f.predicate)
            }
            Fact::Unique(f) => {
                f.scope.validate()?;
                validate_columns(&f.columns, "unique key", false)
            }
            Fact::NotNull(f) => {
                f.scope.validate()?;
                check_name(f.column.as_str(), "column")
            }
            Fact::Inclusion(f) => {
                f.child.validate()?;
                f.parent.validate()?;
                if f.child_columns.is_empty() || f.parent_columns.is_empty() {
                    return Err(FactError::EmptyColumns {
                        what: "inclusion columns",
                    });
                }
                if f.child_columns.len() != f.parent_columns.len() {
                    return Err(FactError::ArityMismatch {
                        child: f.child_columns.len(),
                        parent: f.parent_columns.len(),
                    });
                }
                for c in f.child_columns.iter().chain(&f.parent_columns) {
                    check_name(c.as_str(), "column")?;
                }
                Ok(())
            }
            Fact::DisjointKeys(f) => {
                f.left.validate()?;
                f.right.validate()?;
                if f.left_columns.is_empty() || f.right_columns.is_empty() {
                    return Err(FactError::EmptyColumns {
                        what: "disjoint key columns",
                    });
                }
                if f.left_columns.len() != f.right_columns.len() {
                    return Err(FactError::KeyArityMismatch {
                        left: f.left_columns.len(),
                        right: f.right_columns.len(),
                    });
                }
                for c in f.left_columns.iter().chain(&f.right_columns) {
                    check_name(c.as_str(), "column")?;
                }
                Ok(())
            }
            Fact::ColumnAgreement(f) => {
                f.child.validate()?;
                f.parent.validate()?;
                for (what, child, parent) in [
                    ("key columns", &f.child_keys, &f.parent_keys),
                    ("payload columns", &f.child_columns, &f.parent_columns),
                ] {
                    if child.is_empty() || parent.is_empty() {
                        return Err(FactError::EmptyColumns {
                            what: if what == "key columns" {
                                "column agreement keys"
                            } else {
                                "column agreement payload"
                            },
                        });
                    }
                    if child.len() != parent.len() {
                        return Err(FactError::AgreementArityMismatch {
                            what,
                            child: child.len(),
                            parent: parent.len(),
                        });
                    }
                    for c in child.iter().chain(parent) {
                        check_name(c.as_str(), "column")?;
                    }
                }
                Ok(())
            }
            Fact::FunctionalDependency(f) => {
                f.scope.validate()?;
                validate_columns(&f.determinant, "determinant", true)?;
                validate_columns(&f.dependent, "dependent columns", false)?;
                if f.dependent.iter().all(|c| f.determinant.contains(c)) {
                    return Err(FactError::TrivialDependency);
                }
                Ok(())
            }
            Fact::Custom(f) => {
                if f.kind.is_empty() || f.kind.chars().any(|c| c.is_whitespace() || c.is_control())
                {
                    return Err(FactError::BadName { what: "fact kind" });
                }
                f.scopes.iter().try_for_each(Scope::validate)
            }
        }
    }

    /// The canonical form that identity is computed from. Logically equal facts normalize to
    /// equal facts:
    ///
    /// * scope filters and predicates use [`Predicate::normalized`];
    /// * key, determinant and dependent columns sort and deduplicate, and dependent columns
    ///   already in the determinant drop out;
    /// * inclusion column pairs sort together (pairs stay aligned) and deduplicate;
    /// * disjoint-key column pairs do the same, and the two sides are put in one order, since
    ///   disjointness is symmetric;
    /// * column-agreement key pairs and payload pairs each sort together and deduplicate;
    /// * custom parameters sort object keys.
    pub fn normalized(&self) -> Fact {
        match self {
            Fact::RowPredicate(f) => Fact::RowPredicate(RowPredicateFact {
                scope: f.scope.normalized(),
                predicate: f.predicate.normalized(),
                unknown: f.unknown,
            }),
            Fact::Unique(f) => Fact::Unique(UniqueFact {
                scope: f.scope.normalized(),
                columns: sorted_unique(&f.columns),
                matching: f.matching,
            }),
            Fact::NotNull(f) => Fact::NotNull(NotNullFact {
                scope: f.scope.normalized(),
                column: f.column.clone(),
            }),
            Fact::Inclusion(f) => {
                let mut pairs: Vec<(Column, Column)> = f
                    .child_columns
                    .iter()
                    .cloned()
                    .zip(f.parent_columns.iter().cloned())
                    .collect();
                pairs.sort();
                pairs.dedup();
                let (child_columns, parent_columns) = pairs.into_iter().unzip();
                Fact::Inclusion(InclusionFact {
                    child: f.child.normalized(),
                    child_columns,
                    parent: f.parent.normalized(),
                    parent_columns,
                    matching: f.matching,
                    multiplicity: f.multiplicity,
                })
            }
            Fact::DisjointKeys(f) => Fact::DisjointKeys(normalized_disjoint(f)),
            Fact::ColumnAgreement(f) => {
                let (child_keys, parent_keys) = sorted_pairs(&f.child_keys, &f.parent_keys);
                let (child_columns, parent_columns) =
                    sorted_pairs(&f.child_columns, &f.parent_columns);
                Fact::ColumnAgreement(ColumnAgreementFact {
                    child: f.child.normalized(),
                    child_keys,
                    parent: f.parent.normalized(),
                    parent_keys,
                    child_columns,
                    parent_columns,
                    mode: f.mode,
                })
            }
            Fact::FunctionalDependency(f) => {
                let determinant = sorted_unique(&f.determinant);
                let dependent: Vec<Column> = sorted_unique(&f.dependent)
                    .into_iter()
                    .filter(|c| !determinant.contains(c))
                    .collect();
                Fact::FunctionalDependency(FunctionalDependencyFact {
                    scope: f.scope.normalized(),
                    determinant,
                    dependent,
                    determinant_matching: f.determinant_matching,
                })
            }
            Fact::Custom(f) => Fact::Custom(CustomFact {
                kind: f.kind.clone(),
                scopes: f.scopes.iter().map(Scope::normalized).collect(),
                parameters: f.parameters.clone(),
            }),
        }
    }

    /// Validates the fact and returns its normalized form.
    ///
    /// # Errors
    /// See [`Fact::validate`].
    pub fn checked(&self) -> Result<Fact, FactError> {
        self.validate()?;
        Ok(self.normalized())
    }

    /// The deterministic text identity is hashed from. Stable across releases within one
    /// identity version (`fact1:`); never change it for an existing kind.
    pub fn canonical_text(&self) -> String {
        match self.normalized() {
            Fact::RowPredicate(f) => format!(
                "row_predicate({},{},{})",
                f.scope.canonical(),
                f.predicate.canonical(),
                f.unknown.name()
            ),
            Fact::Unique(f) => format!(
                "unique({},{},{})",
                f.scope.canonical(),
                quoted_list(&f.columns),
                f.matching.name()
            ),
            Fact::NotNull(f) => format!(
                "not_null({},{})",
                f.scope.canonical(),
                quote(f.column.as_str())
            ),
            Fact::Inclusion(f) => format!(
                "inclusion({},{},{},{},{},{})",
                f.child.canonical(),
                quoted_list(&f.child_columns),
                f.parent.canonical(),
                quoted_list(&f.parent_columns),
                f.matching.name(),
                f.multiplicity.name()
            ),
            Fact::DisjointKeys(f) => format!(
                "disjoint_keys({},{},{},{},{})",
                f.left.canonical(),
                quoted_list(&f.left_columns),
                f.right.canonical(),
                quoted_list(&f.right_columns),
                f.matching.name()
            ),
            Fact::ColumnAgreement(f) => format!(
                "column_agreement({},{},{},{},{},{},{})",
                f.child.canonical(),
                quoted_list(&f.child_keys),
                f.parent.canonical(),
                quoted_list(&f.parent_keys),
                quoted_list(&f.child_columns),
                quoted_list(&f.parent_columns),
                f.mode.name()
            ),
            Fact::FunctionalDependency(f) => format!(
                "functional_dependency({},{},{},{})",
                f.scope.canonical(),
                quoted_list(&f.determinant),
                quoted_list(&f.dependent),
                f.determinant_matching.name()
            ),
            Fact::Custom(f) => {
                let scopes: Vec<String> = f.scopes.iter().map(Scope::canonical).collect();
                let mut params = String::new();
                canonical_json(&f.parameters, &mut params);
                format!(
                    "custom({},[{}],{})",
                    quote(&f.kind),
                    scopes.join(","),
                    params
                )
            }
        }
    }

    /// The stable identity of the fact: a digest of [`Fact::canonical_text`].
    ///
    /// Equal for logically equal facts (see [`Fact::normalized`]), independent of origin,
    /// evidence and ordering of equivalent spellings.
    pub fn id(&self) -> FactId {
        FactId::from_canonical(&self.canonical_text())
    }

    /// A short machine-readable kind name (`unique`, `inclusion`, ...; the custom kind for
    /// [`CustomFact`]s).
    pub fn kind_name(&self) -> &str {
        match self {
            Fact::RowPredicate(_) => "row_predicate",
            Fact::Unique(_) => "unique",
            Fact::NotNull(_) => "not_null",
            Fact::Inclusion(_) => "inclusion",
            Fact::FunctionalDependency(_) => "functional_dependency",
            Fact::DisjointKeys(_) => "disjoint_keys",
            Fact::ColumnAgreement(_) => "column_agreement",
            Fact::Custom(f) => &f.kind,
        }
    }

    /// Every scope the fact mentions (child before parent for inclusions and column agreements,
    /// left before right for disjoint keys).
    pub fn scopes(&self) -> Vec<&Scope> {
        match self {
            Fact::RowPredicate(f) => vec![&f.scope],
            Fact::Unique(f) => vec![&f.scope],
            Fact::NotNull(f) => vec![&f.scope],
            Fact::Inclusion(f) => vec![&f.child, &f.parent],
            Fact::FunctionalDependency(f) => vec![&f.scope],
            Fact::DisjointKeys(f) => vec![&f.left, &f.right],
            Fact::ColumnAgreement(f) => vec![&f.child, &f.parent],
            Fact::Custom(f) => f.scopes.iter().collect(),
        }
    }

    /// Every relation the fact mentions, sorted and deduplicated.
    pub fn relations(&self) -> Vec<&Relation> {
        let set: BTreeSet<&Relation> = self.scopes().into_iter().map(|s| &s.relation).collect();
        set.into_iter().collect()
    }
}

/// Positionally matched columns as sorted, deduplicated pairs, split back into two lists.
fn sorted_pairs(left: &[Column], right: &[Column]) -> (Vec<Column>, Vec<Column>) {
    let mut pairs: Vec<(Column, Column)> =
        left.iter().cloned().zip(right.iter().cloned()).collect();
    pairs.sort();
    pairs.dedup();
    pairs.into_iter().unzip()
}

/// Sorted, deduplicated column pairs, with the sides in the order whose canonical text is
/// smaller. Both orders state the same fact.
fn normalized_disjoint(f: &DisjointKeysFact) -> DisjointKeysFact {
    let oriented = |a: &Scope, ac: &[Column], b: &Scope, bc: &[Column]| {
        let mut pairs: Vec<(Column, Column)> = ac.iter().cloned().zip(bc.iter().cloned()).collect();
        pairs.sort();
        pairs.dedup();
        let (left_columns, right_columns): (Vec<Column>, Vec<Column>) = pairs.into_iter().unzip();
        DisjointKeysFact {
            left: a.normalized(),
            left_columns,
            right: b.normalized(),
            right_columns,
            matching: f.matching,
        }
    };
    let forward = oriented(&f.left, &f.left_columns, &f.right, &f.right_columns);
    let backward = oriented(&f.right, &f.right_columns, &f.left, &f.left_columns);
    let text = |x: &DisjointKeysFact| {
        (
            x.left.canonical(),
            quoted_list(&x.left_columns),
            x.right.canonical(),
            quoted_list(&x.right_columns),
        )
    };
    if text(&backward) < text(&forward) {
        backward
    } else {
        forward
    }
}

fn canonical_json(value: &serde_json::Value, out: &mut String) {
    use serde_json::Value as J;
    match value {
        J::Null => out.push_str("null"),
        J::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        J::Number(n) => out.push_str(&n.to_string()),
        J::String(s) => out.push_str(&quote(s)),
        J::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonical_json(item, out);
            }
            out.push(']');
        }
        J::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&quote(key));
                out.push(':');
                canonical_json(&map[key], out);
            }
            out.push('}');
        }
    }
}

/// Human-readable text for diagnostics and explanations (not SQL, not an identity).
impl fmt::Display for Fact {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Fact::RowPredicate(x) => {
                write!(f, "every row of {} satisfies {}", x.scope, x.predicate)?;
                if x.unknown == UnknownHandling::Permitted {
                    f.write_str(" (UNKNOWN allowed)")?;
                }
                Ok(())
            }
            Fact::Unique(x) => {
                f.write_str("unique ")?;
                write!(f, "{} (", x.scope)?;
                write_columns(f, &x.columns)?;
                write!(f, ") [{} matching]", x.matching.name())
            }
            Fact::NotNull(x) => {
                write!(f, "not null {}.", x.scope)?;
                write_column(f, &x.column)
            }
            Fact::Inclusion(x) => {
                write!(f, "{} inclusion {} (", x.multiplicity.name(), x.child)?;
                write_columns(f, &x.child_columns)?;
                write!(f, ") in {} (", x.parent)?;
                write_columns(f, &x.parent_columns)?;
                write!(f, ") [{} matching]", x.matching.name())
            }
            Fact::FunctionalDependency(x) => {
                write!(f, "dependency in {}: (", x.scope)?;
                write_columns(f, &x.determinant)?;
                f.write_str(") -> (")?;
                write_columns(f, &x.dependent)?;
                write!(
                    f,
                    ") [{} determinant matching]",
                    x.determinant_matching.name()
                )
            }
            Fact::DisjointKeys(x) => {
                write!(f, "disjoint keys {} (", x.left)?;
                write_columns(f, &x.left_columns)?;
                write!(f, ") and {} (", x.right)?;
                write_columns(f, &x.right_columns)?;
                write!(f, ") [{} matching]", x.matching.name())
            }
            Fact::ColumnAgreement(x) => {
                write!(f, "{} column agreement {} (", x.mode.name(), x.child)?;
                write_columns(f, &x.child_columns)?;
                write!(f, ") with {} (", x.parent)?;
                write_columns(f, &x.parent_columns)?;
                f.write_str(") joined on (")?;
                write_columns(f, &x.child_keys)?;
                f.write_str(") = (")?;
                write_columns(f, &x.parent_keys)?;
                f.write_str(") [null-safe agreement]")
            }
            Fact::Custom(x) => {
                write!(f, "custom {}", x.kind)?;
                for (i, s) in x.scopes.iter().enumerate() {
                    f.write_str(if i == 0 { " over " } else { ", " })?;
                    write!(f, "{s}")?;
                }
                Ok(())
            }
        }
    }
}

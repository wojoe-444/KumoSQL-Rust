//! A small builder API: `Fact::unique("orders").columns(["order_id"]).build()?`.
//!
//! Builders validate and normalize in [`build`](UniqueBuilder::build), so a built [`Fact`] is
//! always well-formed and in canonical form.

use crate::fact::{
    AgreementMode, ColumnAgreementFact, CustomFact, DisjointKeysFact, Fact, FactError,
    FunctionalDependencyFact, InclusionFact, InclusionMultiplicity, Matching, NotNullFact,
    RowPredicateFact, Scope, UniqueFact, UnknownHandling,
};
use crate::ident::{Column, Relation};
use crate::predicate::Predicate;

fn columns<C: Into<Column>>(items: impl IntoIterator<Item = C>) -> Vec<Column> {
    items.into_iter().map(Into::into).collect()
}

impl Fact {
    /// Starts a uniqueness fact on `relation`.
    pub fn unique(relation: impl Into<Relation>) -> UniqueBuilder {
        UniqueBuilder {
            fact: UniqueFact {
                scope: Scope::all(relation),
                columns: Vec::new(),
                matching: Matching::NullSafe,
            },
        }
    }

    /// A non-null fact on `relation.column`.
    pub fn not_null(relation: impl Into<Relation>, column: impl Into<Column>) -> NotNullBuilder {
        NotNullBuilder {
            fact: NotNullFact {
                scope: Scope::all(relation),
                column: column.into(),
            },
        }
    }

    /// Starts an inclusion of `child_columns` of `child` in the parent given by
    /// [`InclusionBuilder::references`].
    pub fn inclusion<C: Into<Column>>(
        child: impl Into<Relation>,
        child_columns: impl IntoIterator<Item = C>,
    ) -> InclusionBuilder {
        InclusionBuilder {
            fact: InclusionFact {
                child: Scope::all(child),
                child_columns: columns(child_columns),
                parent: Scope::all(""),
                parent_columns: Vec::new(),
                matching: Matching::Sql,
                multiplicity: InclusionMultiplicity::Set,
            },
        }
    }

    /// Starts a disjoint-keys fact: no key of `left_columns` in `left` occurs among the keys
    /// given by [`DisjointKeysBuilder::from_keys_of`]. Defaults to [`Matching::Sql`].
    pub fn disjoint_keys<C: Into<Column>>(
        left: impl Into<Relation>,
        left_columns: impl IntoIterator<Item = C>,
    ) -> DisjointKeysBuilder {
        DisjointKeysBuilder {
            fact: DisjointKeysFact {
                left: Scope::all(left),
                left_columns: columns(left_columns),
                right: Scope::all(""),
                right_columns: Vec::new(),
                matching: Matching::Sql,
            },
        }
    }

    /// Starts a column agreement: joining `child` on `child_keys` to the parent given by
    /// [`ColumnAgreementBuilder::references`], the payload columns given by
    /// [`ColumnAgreementBuilder::columns`] (or [`ColumnAgreementBuilder::same_columns`]) agree
    /// null-safely. Defaults to [`AgreementMode::LeftJoin`].
    ///
    /// ```
    /// use kumosql_facts::Fact;
    ///
    /// let fact = Fact::column_agreement("ext_orders", ["location_id"])
    ///     .references("dim_location", ["location_id"])
    ///     .same_columns(["region", "subregion"])
    ///     .build()
    ///     .unwrap();
    /// assert_eq!(fact.kind_name(), "column_agreement");
    /// ```
    pub fn column_agreement<C: Into<Column>>(
        child: impl Into<Relation>,
        child_keys: impl IntoIterator<Item = C>,
    ) -> ColumnAgreementBuilder {
        ColumnAgreementBuilder {
            fact: ColumnAgreementFact {
                child: Scope::all(child),
                child_keys: columns(child_keys),
                parent: Scope::all(""),
                parent_keys: Vec::new(),
                child_columns: Vec::new(),
                parent_columns: Vec::new(),
                mode: AgreementMode::LeftJoin,
            },
        }
    }

    /// A functional dependency `determinant -> dependent` on `relation`.
    pub fn functional_dependency<D: Into<Column>, T: Into<Column>>(
        relation: impl Into<Relation>,
        determinant: impl IntoIterator<Item = D>,
        dependent: impl IntoIterator<Item = T>,
    ) -> FunctionalDependencyBuilder {
        FunctionalDependencyBuilder {
            fact: FunctionalDependencyFact {
                scope: Scope::all(relation),
                determinant: columns(determinant),
                dependent: columns(dependent),
                determinant_matching: Matching::NullSafe,
            },
        }
    }

    /// A row predicate: every row of `relation` satisfies `predicate`.
    pub fn row_predicate(
        relation: impl Into<Relation>,
        predicate: Predicate,
    ) -> RowPredicateBuilder {
        RowPredicateBuilder {
            fact: RowPredicateFact {
                scope: Scope::all(relation),
                predicate,
                unknown: UnknownHandling::Violates,
            },
        }
    }

    /// Starts a custom (extension) fact of a namespaced `kind`.
    pub fn custom(kind: impl Into<String>) -> CustomBuilder {
        CustomBuilder {
            fact: CustomFact {
                kind: kind.into(),
                scopes: Vec::new(),
                parameters: serde_json::Value::Null,
            },
        }
    }
}

macro_rules! finish {
    ($ty:ident, $variant:ident) => {
        impl $ty {
            /// Validates and normalizes the fact.
            ///
            /// # Errors
            /// A [`FactError`] if the fact is ill-formed.
            pub fn build(self) -> Result<Fact, FactError> {
                Fact::$variant(self.fact).checked()
            }
        }
    };
}

/// Builds a [`UniqueFact`]. Defaults to [`Matching::NullSafe`] (the `GROUP BY` reading).
#[derive(Clone, Debug)]
pub struct UniqueBuilder {
    fact: UniqueFact,
}

impl UniqueBuilder {
    /// Sets the key columns.
    #[must_use]
    pub fn columns<C: Into<Column>>(mut self, items: impl IntoIterator<Item = C>) -> Self {
        self.fact.columns = columns(items);
        self
    }
    /// Restricts the fact to rows where `filter` is `TRUE`.
    #[must_use]
    pub fn filter(mut self, filter: Predicate) -> Self {
        self.fact.scope.filter = filter;
        self
    }
    /// Sets how `NULL` key parts compare.
    #[must_use]
    pub fn matching(mut self, matching: Matching) -> Self {
        self.fact.matching = matching;
        self
    }
}
finish!(UniqueBuilder, Unique);

/// Builds a [`NotNullFact`].
#[derive(Clone, Debug)]
pub struct NotNullBuilder {
    fact: NotNullFact,
}

impl NotNullBuilder {
    /// Restricts the fact to rows where `filter` is `TRUE`.
    #[must_use]
    pub fn filter(mut self, filter: Predicate) -> Self {
        self.fact.scope.filter = filter;
        self
    }
}
finish!(NotNullBuilder, NotNull);

/// Builds an [`InclusionFact`]. Defaults to [`Matching::Sql`] and set inclusion.
#[derive(Clone, Debug)]
pub struct InclusionBuilder {
    fact: InclusionFact,
}

impl InclusionBuilder {
    /// Names the parent relation and its key columns, matched positionally with the child's.
    #[must_use]
    pub fn references<C: Into<Column>>(
        mut self,
        parent: impl Into<Relation>,
        parent_columns: impl IntoIterator<Item = C>,
    ) -> Self {
        self.fact.parent.relation = parent.into();
        self.fact.parent_columns = columns(parent_columns);
        self
    }
    /// Restricts the child rows. Filtering the child preserves the inclusion.
    #[must_use]
    pub fn child_filter(mut self, filter: Predicate) -> Self {
        self.fact.child.filter = filter;
        self
    }
    /// Restricts the parent rows. This weakens the premise a join needs: the child tuples must
    /// then occur among the *filtered* parent tuples.
    #[must_use]
    pub fn parent_filter(mut self, filter: Predicate) -> Self {
        self.fact.parent.filter = filter;
        self
    }
    /// Sets how `NULL` tuple parts compare.
    #[must_use]
    pub fn matching(mut self, matching: Matching) -> Self {
        self.fact.matching = matching;
        self
    }
    /// Requires bag containment instead of set inclusion.
    #[must_use]
    pub fn bag(mut self) -> Self {
        self.fact.multiplicity = InclusionMultiplicity::Bag;
        self
    }
}
finish!(InclusionBuilder, Inclusion);

/// Builds a [`DisjointKeysFact`]. Defaults to [`Matching::Sql`].
#[derive(Clone, Debug)]
pub struct DisjointKeysBuilder {
    fact: DisjointKeysFact,
}

impl DisjointKeysBuilder {
    /// Names the other relation and its key columns, matched positionally with the left ones.
    #[must_use]
    pub fn from_keys_of<C: Into<Column>>(
        mut self,
        right: impl Into<Relation>,
        right_columns: impl IntoIterator<Item = C>,
    ) -> Self {
        self.fact.right.relation = right.into();
        self.fact.right_columns = columns(right_columns);
        self
    }
    /// Restricts the left rows. Filtering either side preserves disjointness.
    #[must_use]
    pub fn left_filter(mut self, filter: Predicate) -> Self {
        self.fact.left.filter = filter;
        self
    }
    /// Restricts the right rows.
    #[must_use]
    pub fn right_filter(mut self, filter: Predicate) -> Self {
        self.fact.right.filter = filter;
        self
    }
    /// Sets how `NULL` key parts compare.
    #[must_use]
    pub fn matching(mut self, matching: Matching) -> Self {
        self.fact.matching = matching;
        self
    }
}
finish!(DisjointKeysBuilder, DisjointKeys);

/// Builds a [`ColumnAgreementFact`]. Defaults to [`AgreementMode::LeftJoin`].
#[derive(Clone, Debug)]
pub struct ColumnAgreementBuilder {
    fact: ColumnAgreementFact,
}

impl ColumnAgreementBuilder {
    /// Names the parent relation and its key columns, matched positionally with the child keys.
    #[must_use]
    pub fn references<C: Into<Column>>(
        mut self,
        parent: impl Into<Relation>,
        parent_keys: impl IntoIterator<Item = C>,
    ) -> Self {
        self.fact.parent.relation = parent.into();
        self.fact.parent_keys = columns(parent_keys);
        self
    }
    /// Sets the payload columns: `child_columns[i]` agrees with `parent_columns[i]`.
    #[must_use]
    pub fn columns<C: Into<Column>, P: Into<Column>>(
        mut self,
        child_columns: impl IntoIterator<Item = C>,
        parent_columns: impl IntoIterator<Item = P>,
    ) -> Self {
        self.fact.child_columns = columns(child_columns);
        self.fact.parent_columns = columns(parent_columns);
        self
    }
    /// Sets payload columns that have the same name on both sides.
    #[must_use]
    pub fn same_columns<C: Into<Column>>(mut self, names: impl IntoIterator<Item = C>) -> Self {
        let names = columns(names);
        self.fact.child_columns = names.clone();
        self.fact.parent_columns = names;
        self
    }
    /// Restricts the child rows (the rows that must agree).
    #[must_use]
    pub fn child_filter(mut self, filter: Predicate) -> Self {
        self.fact.child.filter = filter;
        self
    }
    /// Restricts the parent rows the join may match. Under [`AgreementMode::LeftJoin`] a child
    /// row whose only parent rows are filtered out is unmatched, so its payload must be `NULL`.
    #[must_use]
    pub fn parent_filter(mut self, filter: Predicate) -> Self {
        self.fact.parent.filter = filter;
        self
    }
    /// Sets which joined rows are compared.
    #[must_use]
    pub fn mode(mut self, mode: AgreementMode) -> Self {
        self.fact.mode = mode;
        self
    }
    /// Compares only matched pairs ([`AgreementMode::MatchedOnly`]).
    #[must_use]
    pub fn matched_only(self) -> Self {
        self.mode(AgreementMode::MatchedOnly)
    }
}
finish!(ColumnAgreementBuilder, ColumnAgreement);

/// Builds a [`FunctionalDependencyFact`]. Defaults to a null-safe determinant.
#[derive(Clone, Debug)]
pub struct FunctionalDependencyBuilder {
    fact: FunctionalDependencyFact,
}

impl FunctionalDependencyBuilder {
    /// Restricts the fact to rows where `filter` is `TRUE`.
    #[must_use]
    pub fn filter(mut self, filter: Predicate) -> Self {
        self.fact.scope.filter = filter;
        self
    }
    /// Sets how `NULL` determinant parts compare.
    #[must_use]
    pub fn determinant_matching(mut self, matching: Matching) -> Self {
        self.fact.determinant_matching = matching;
        self
    }
}
finish!(FunctionalDependencyBuilder, FunctionalDependency);

/// Builds a [`RowPredicateFact`]. Defaults to [`UnknownHandling::Violates`].
#[derive(Clone, Debug)]
pub struct RowPredicateBuilder {
    fact: RowPredicateFact,
}

impl RowPredicateBuilder {
    /// Restricts the fact to rows where `filter` is `TRUE`.
    #[must_use]
    pub fn filter(mut self, filter: Predicate) -> Self {
        self.fact.scope.filter = filter;
        self
    }
    /// Sets how an `UNKNOWN` predicate result is treated.
    #[must_use]
    pub fn unknown(mut self, unknown: UnknownHandling) -> Self {
        self.fact.unknown = unknown;
        self
    }
    /// Allows `UNKNOWN` (Dataform `rowConditions` and SQL `CHECK` semantics).
    #[must_use]
    pub fn unknown_permitted(self) -> Self {
        self.unknown(UnknownHandling::Permitted)
    }
}
finish!(RowPredicateBuilder, RowPredicate);

/// Builds a [`CustomFact`].
#[derive(Clone, Debug)]
pub struct CustomBuilder {
    fact: CustomFact,
}

impl CustomBuilder {
    /// Adds a scope the fact is about.
    #[must_use]
    pub fn scope(mut self, scope: Scope) -> Self {
        self.fact.scopes.push(scope);
        self
    }
    /// Sets the kind-defined parameters.
    #[must_use]
    pub fn parameters(mut self, parameters: serde_json::Value) -> Self {
        self.fact.parameters = parameters;
        self
    }
}
finish!(CustomBuilder, Custom);

//! How relations are named and which columns identify rows in a generated check.

use std::collections::BTreeMap;

use kumosql_facts::{Column, Relation};

/// How a relation of a fact is written in generated SQL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableRef {
    /// A BigQuery table path such as `project.dataset.table`, written as one quoted path.
    Table(String),
    /// A Dataform action: `${ref("name")}`, or `${ref("schema", "name")}` with a schema. Only
    /// valid for Dataform assertions; the reference also declares the dependency.
    Dataform {
        /// The schema (dataset) of the action, when not the default.
        schema: Option<String>,
        /// The action name.
        name: String,
    },
}

impl TableRef {
    /// A table path.
    pub fn table(path: impl Into<String>) -> Self {
        TableRef::Table(path.into())
    }

    /// A Dataform reference by action name.
    pub fn dataform(name: impl Into<String>) -> Self {
        TableRef::Dataform {
            schema: None,
            name: name.into(),
        }
    }

    /// A Dataform reference by schema and action name.
    pub fn dataform_in(schema: impl Into<String>, name: impl Into<String>) -> Self {
        TableRef::Dataform {
            schema: Some(schema.into()),
            name: name.into(),
        }
    }
}

/// Options shared by every generator. All are explicit; nothing is read from the environment
/// or from a project.
///
/// Relations that are not bound are written from their own name: in plain SQL the name is the
/// table path (so name relations `project.dataset.table`); in a Dataform assertion it is the
/// action name in `${ref("name")}`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckOptions {
    pub(crate) references: BTreeMap<Relation, TableRef>,
    pub(crate) identity: BTreeMap<Relation, Vec<Column>>,
    pub(crate) assertion_name: Option<String>,
}

impl CheckOptions {
    /// Default options.
    pub fn new() -> Self {
        Self::default()
    }

    /// Writes `relation` as `table` in generated SQL.
    #[must_use]
    pub fn bind(mut self, relation: impl Into<Relation>, table: TableRef) -> Self {
        self.references.insert(relation.into(), table);
        self
    }

    /// Row-level facts (`not_null`, `row_predicate`) return one row per violating row of
    /// `relation`, carrying these columns, instead of grouped counts. The columns are the
    /// caller's choice (typically a primary key), so sensitive values are returned only when
    /// asked for. Facts that already return keys (unique, inclusion, dependency) ignore this.
    #[must_use]
    pub fn identity<C: Into<Column>>(
        mut self,
        relation: impl Into<Relation>,
        columns: impl IntoIterator<Item = C>,
    ) -> Self {
        self.identity.insert(
            relation.into(),
            columns.into_iter().map(Into::into).collect(),
        );
        self
    }

    /// Names the Dataform assertion. Default: `kumosql_<kind>_<16 hex of the fact id>`.
    #[must_use]
    pub fn assertion_name(mut self, name: impl Into<String>) -> Self {
        self.assertion_name = Some(name.into());
        self
    }
}

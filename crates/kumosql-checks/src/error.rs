//! Why a fact has no check.

use kumosql_facts::FactError;

/// A fact for which no check could be produced. Messages name structure (kinds, relation and
/// option names), never literal values or row data.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CheckError {
    /// The fact is ill-formed (see [`kumosql_facts::Fact::validate`]).
    #[error("fact is ill-formed: {0}")]
    InvalidFact(#[from] FactError),
    /// The fact is well-formed but this crate cannot express it exactly.
    #[error("unsupported: {0}")]
    Unsupported(Unsupported),
}

impl CheckError {
    /// The reason when the fact is merely unsupported (as opposed to ill-formed).
    pub fn unsupported(&self) -> Option<&Unsupported> {
        match self {
            CheckError::Unsupported(u) => Some(u),
            CheckError::InvalidFact(_) => None,
        }
    }
}

impl From<Unsupported> for CheckError {
    fn from(value: Unsupported) -> Self {
        CheckError::Unsupported(value)
    }
}

/// The reasons a well-formed fact has no exact check. Each variant is a deliberate refusal: a
/// check that approximated the fact would report the wrong violations.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Unsupported {
    /// A [`kumosql_facts::Fact::Custom`] has no defined SQL meaning in this crate.
    #[error("custom fact kind `{kind}` has no defined check; express it as SQL yourself")]
    CustomFact {
        /// The kind of the custom fact.
        kind: String,
    },
    /// A relation is bound to a Dataform reference but plain SQL was requested.
    #[error(
        "relation `{relation}` is bound to a Dataform reference; plain SQL needs a table path \
         (`TableRef::Table`)"
    )]
    DataformReferenceInSql {
        /// The relation.
        relation: String,
    },
    /// A name cannot be used in a Dataform `ref(...)`.
    #[error(
        "relation `{relation}` cannot be written as a Dataform ref: names may only contain ASCII \
         letters, digits, `_` and `-`; bind it with `TableRef::Dataform` or `TableRef::Table`"
    )]
    DataformName {
        /// The relation.
        relation: String,
    },
    /// Text that SQLX would reinterpret (`${`) or that needs a backslash escape.
    #[error(
        "{what} contains text that Dataform SQLX could reinterpret (`${{`, or a character that \
         needs a backslash escape); use the plain SQL output instead"
    )]
    SqlxText {
        /// Which kind of text (`identifier` or `string literal`).
        what: &'static str,
    },
    /// The requested assertion name is not a plain identifier.
    #[error("assertion name `{name}` must match [A-Za-z_][A-Za-z0-9_]*")]
    AssertionName {
        /// The rejected name.
        name: String,
    },
}

//! Dataform assertion export.

use serde::{Deserialize, Serialize};

use kumosql_facts::{Fact, FactId};

use crate::error::{CheckError, Unsupported};
use crate::generate::{Gen, Mode};
use crate::options::CheckOptions;

/// A Dataform assertion file (`type: "assertion"`) holding one zero-row check.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataformAssertion {
    /// The identity of the fact the assertion checks.
    pub fact: FactId,
    /// The assertion (action) name.
    pub name: String,
    /// The suggested file name, `<name>.sqlx`.
    pub file_name: String,
    /// The file contents: a `config` block and the query. Relations are written as
    /// `${ref(...)}`, which also declares the dependency. With the `kumosql` crate's
    /// `mcp` feature, pass this complete string to `kumosql::mcp::parsecheck::check_sql`
    /// to check the query structure offline. The check does not run Dataform or JavaScript.
    pub source: String,
    /// The Dataform actions the query references, as written in `ref(...)` (`name` or
    /// `schema.name`). Relations bound to a literal table path are not listed.
    pub dependencies: Vec<String>,
}

/// Generates a Dataform assertion for `fact`: the same zero-row query as
/// [`violation_sql`](crate::violation_sql) with relations written as `${ref("name")}` (or
/// `ref("schema", "name")`) unless bound with [`TableRef::Table`](crate::TableRef::Table).
/// A Dataform assertion passes when its query returns no rows.
///
/// The text is returned, never written: place it in a project only after review.
///
/// # Errors
/// As [`violation_sql`](crate::violation_sql), plus [`Unsupported::DataformName`] for a relation
/// that is not a valid `ref` name, [`Unsupported::SqlxText`] for text SQLX could reinterpret and
/// [`Unsupported::AssertionName`] for a bad [`CheckOptions::assertion_name`].
pub fn dataform_assertion(
    fact: &Fact,
    options: &CheckOptions,
) -> Result<DataformAssertion, CheckError> {
    let id = fact.id();
    let built = Gen::new(options, Mode::Sqlx).build(fact)?;
    let name = match &options.assertion_name {
        Some(name) => {
            let mut chars = name.chars();
            let ok = chars
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
            if !ok {
                return Err(Unsupported::AssertionName { name: name.clone() }.into());
            }
            name.clone()
        }
        None => {
            let hex: String = id
                .as_str()
                .rsplit(':')
                .next()
                .unwrap_or_default()
                .chars()
                .take(16)
                .collect();
            format!("kumosql_{}_{hex}", fact.kind_name())
        }
    };
    let description = serde_json::to_string(&format!(
        "KumoSQL check, zero rows expected: {} [{}]",
        fact, id
    ))
    .expect("a string serializes");
    let source = format!(
        "config {{\n  type: \"assertion\",\n  name: \"{name}\",\n  description: {description},\n}}\n\n{}\n",
        built.sql
    );
    Ok(DataformAssertion {
        fact: id,
        file_name: format!("{name}.sqlx"),
        name,
        source,
        dependencies: built.dependencies,
    })
}

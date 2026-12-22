//! Shared text and validation helpers for the typed business checks ([`crate::periods`],
//! [`crate::reconciliation`]). Plain BigQuery SQL only; nothing here runs anything.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

/// Why a typed business check could not be generated. Messages name the input field and the
/// rule it breaks, never column names, table paths, literal values or row data.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum TypedCheckError {
    /// An input field breaks a structural rule.
    #[error("invalid `{field}`: {reason}")]
    InvalidInput {
        /// The input field, as named in the serialized request (`entity`, `lines.key`, ...).
        field: &'static str,
        /// The rule it breaks.
        reason: &'static str,
    },
}

pub(crate) fn invalid(field: &'static str, reason: &'static str) -> TypedCheckError {
    TypedCheckError::InvalidInput { field, reason }
}

/// A generated typed business check: one plain BigQuery query that returns **zero rows exactly
/// when the rule holds** on the data it reads. Generating it is not evidence that it ran.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BusinessCheckSql {
    /// The check kind (`period_overlap`, `invoice_reconciliation`).
    pub kind: String,
    /// The rule in words (diagnostic text naming the caller's tables and columns).
    pub description: String,
    /// The query. Zero rows means the rule holds; there is no trailing semicolon.
    pub sql: String,
    /// The output columns, in order.
    pub columns: Vec<String>,
}

impl BusinessCheckSql {
    /// A self-describing script: a comment header, then the query and a semicolon.
    pub fn standalone(&self) -> String {
        format!(
            "-- KumoSQL business check\n\
             -- kind: {}\n\
             -- meaning: {}\n\
             -- Zero rows: the rule holds on this data. Each row is one violation, labelled in `violation`.\n\
             -- Generated text only. KumoSQL does not run it.\n\
             {};\n",
            self.kind,
            crate::comment_text(&self.description),
            self.sql
        )
    }
}

/// A backtick-quoted identifier or table path; backtick and backslash are escaped.
pub(crate) fn ident(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 2);
    out.push('`');
    for c in name.chars() {
        match c {
            '`' => out.push_str("\\`"),
            '\\' => out.push_str("\\\\"),
            c => out.push(c),
        }
    }
    out.push('`');
    out
}

/// `base`, with trailing `_` added until it is not in `taken`.
pub(crate) fn fresh(base: &str, taken: &BTreeSet<String>) -> String {
    // BigQuery column names are case-insensitive: `Violation` and `violation` collide.
    let mut s = base.to_owned();
    while taken.iter().any(|t| t.to_lowercase() == s.to_lowercase()) {
        s.push('_');
    }
    s
}

pub(crate) fn require_table(field: &'static str, table: &str) -> Result<(), TypedCheckError> {
    if table.trim().is_empty() {
        return Err(invalid(field, "table path must not be empty"));
    }
    if table.chars().any(char::is_control) {
        return Err(invalid(
            field,
            "table path must not contain control characters",
        ));
    }
    Ok(())
}

pub(crate) fn require_column(field: &'static str, column: &str) -> Result<(), TypedCheckError> {
    if column.is_empty() {
        return Err(invalid(field, "column names must not be empty"));
    }
    if column.chars().any(char::is_control) {
        return Err(invalid(
            field,
            "column names must not contain control characters",
        ));
    }
    Ok(())
}

/// A non-empty list of valid, pairwise distinct column names.
pub(crate) fn require_columns(
    field: &'static str,
    columns: &[String],
) -> Result<(), TypedCheckError> {
    if columns.is_empty() {
        return Err(invalid(field, "at least one column is required"));
    }
    let mut seen = BTreeSet::new();
    for c in columns {
        require_column(field, c)?;
        if !seen.insert(c.as_str()) {
            return Err(invalid(field, "columns must be distinct"));
        }
    }
    Ok(())
}

/// `alias.k0 IS NOT NULL AND alias.k1 IS NOT NULL ...` style terms joined by `word`.
pub(crate) fn each(names: &[String], f: impl Fn(&str) -> String, word: &str) -> String {
    names.iter().map(|n| f(n)).collect::<Vec<_>>().join(word)
}

/// Internal positional aliases `k0, k1, ...` for key columns, so caller column names can never
/// collide with the generator's own names.
pub(crate) fn key_aliases(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("k{i}")).collect()
}

/// A Dataform assertion file (`type: "assertion"`) holding one [`BusinessCheckSql`]. The query
/// names its tables as literal quoted paths, so the file declares no `ref(...)` dependencies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BusinessAssertion {
    /// The check kind.
    pub kind: String,
    /// The assertion (action) name.
    pub name: String,
    /// The suggested file name, `<name>.sqlx`. Conventionally placed in `definitions/assertions/`.
    pub file_name: String,
    /// The file contents: a `config` block, a comment header and the query without a trailing
    /// semicolon. A Dataform assertion passes when its query returns no rows.
    pub source: String,
}

impl BusinessCheckSql {
    /// The check as a Dataform SQLX assertion named `name` (letters, digits and `_`, not starting
    /// with a digit). The text is returned, never written: place it in a project after review.
    ///
    /// # Errors
    /// [`TypedCheckError::InvalidInput`] for a bad name, or for text SQLX could reinterpret
    /// (`${`, or a backslash that needs escaping): the query is then still usable as plain SQL.
    pub fn dataform_assertion(&self, name: &str) -> Result<BusinessAssertion, TypedCheckError> {
        let mut chars = name.chars();
        let ok = chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !ok {
            return Err(invalid(
                "assertion_name",
                "an assertion name uses letters, digits and underscores and does not start with a digit",
            ));
        }
        let labelled = if self.columns.iter().any(|c| c == "violation") {
            ", labelled in `violation`"
        } else {
            ""
        };
        let header = format!(
            "-- KumoSQL business check\n\
             -- kind: {}\n\
             -- meaning: {}\n\
             -- Zero rows: the rule holds on this data. Each row is one violation{labelled}.\n\
             -- Generated text only. KumoSQL does not run it.\n",
            self.kind,
            crate::comment_text(&self.description),
        );
        let body = format!("{header}{}\n", self.sql);
        if body.contains("${") || body.contains('\\') {
            return Err(invalid(
                "sql",
                "the text contains characters Dataform SQLX could reinterpret",
            ));
        }
        let description = serde_json::to_string(&format!(
            "KumoSQL check, zero rows expected: {}",
            self.description
        ))
        .expect("a string serializes");
        let source = format!(
            "config {{\n  type: \"assertion\",\n  name: \"{name}\",\n  description: {description},\n}}\n\n{body}"
        );
        Ok(BusinessAssertion {
            kind: self.kind.clone(),
            name: name.to_owned(),
            file_name: format!("{name}.sqlx"),
            source,
        })
    }
}

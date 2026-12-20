//! Shared validation, quoting, and Dataform SQLX assertion emission helpers for typed contracts.

use std::path::Path;

use kumosql_sql::quote::quote_backtick_ident_strict;
use serde::{Deserialize, Serialize};

/// Longest contract ID accepted, in characters.
pub const MAX_CONTRACT_ID_CHARS: usize = 128;
/// Longest owner string accepted, in characters.
pub const MAX_OWNER_CHARS: usize = 128;
/// Longest description accepted, in characters.
pub const MAX_DESCRIPTION_CHARS: usize = 1024;
/// Longest single SQL predicate expression accepted, in bytes.
pub const MAX_PREDICATE_BYTES: usize = 4096;
/// Longest contract document accepted, in bytes.
pub const MAX_CONTRACT_DOCUMENT_BYTES: usize = 1024 * 1024;

/// A Dataform SQLX assertion file (`type: "assertion"`) generated from a typed contract.
///
/// The text is returned in memory and never written to disk or executed against a warehouse.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContractAssertion {
    /// The contract identifier that produced this assertion.
    pub contract_id: String,
    /// The Dataform assertion action name (`[A-Za-z_][A-Za-z0-9_]*`).
    pub name: String,
    /// Suggested file name (`<name>.sqlx`), conventionally placed in `definitions/assertions/`.
    pub file_name: String,
    /// Human-readable assertion description.
    pub description: String,
    /// The standalone read-only BigQuery violation SQL query (zero rows means the contract holds).
    pub sql: String,
    /// Complete Dataform `.sqlx` source (`config { type: "assertion", ... }` followed by the query).
    pub source: String,
}

/// Validates a non-empty printable identifier/label without ASCII control characters.
pub(crate) fn validate_bounded_text(
    value: &str,
    max_chars: usize,
    field: &str,
) -> Result<(), (String, String)> {
    if value.trim().is_empty() {
        return Err((field.to_owned(), "must not be empty".to_owned()));
    }
    if value.chars().count() > max_chars {
        return Err((
            field.to_owned(),
            format!("must be at most {max_chars} characters"),
        ));
    }
    if value.chars().any(|c| c.is_control()) {
        return Err((
            field.to_owned(),
            "must not contain control characters".to_owned(),
        ));
    }
    Ok(())
}

/// Validates an optional description (may contain newlines, rejects other control chars).
pub(crate) fn validate_description(value: &str) -> Result<(), (String, String)> {
    if value.trim().is_empty() {
        return Err(("description".to_owned(), "must not be empty".to_owned()));
    }
    if value.chars().count() > MAX_DESCRIPTION_CHARS {
        return Err((
            "description".to_owned(),
            format!("must be at most {MAX_DESCRIPTION_CHARS} characters"),
        ));
    }
    if value
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return Err((
            "description".to_owned(),
            "must not contain control characters".to_owned(),
        ));
    }
    Ok(())
}

/// Strict SQL column identifier: `[A-Za-z_][A-Za-z0-9_]*`, max 128 chars.
pub(crate) fn is_valid_column_ident(name: &str) -> bool {
    if name.is_empty() || name.len() > 128 {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Validates and backtick-quotes a strict column identifier without echoing unsafe text.
pub(crate) fn quote_column(name: &str, field: &str) -> Result<String, (String, String)> {
    if !is_valid_column_ident(name) {
        return Err((
            field.to_owned(),
            "must be a valid unquoted SQL column identifier".to_owned(),
        ));
    }
    quote_backtick_ident_strict(name)
        .map_err(|_| (field.to_owned(), "unsafe SQL column identifier".to_owned()))
}

fn is_valid_project_segment(seg: &str) -> bool {
    if seg.is_empty() || seg.len() > 128 {
        return false;
    }
    let mut chars = seg.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Validates a canonical unquoted table identifier with 1, 2, or 3 dot-separated segments
/// (`table`, `dataset.table`, or `project.dataset.table`).
pub(crate) fn validate_table_ident(table: &str, field: &str) -> Result<(), (String, String)> {
    if table.is_empty() || table.len() > 384 {
        return Err((
            field.to_owned(),
            "must be an unquoted table, dataset.table, or project.dataset.table identifier"
                .to_owned(),
        ));
    }
    let parts: Vec<&str> = table.split('.').collect();
    let ok = match parts.as_slice() {
        [t] => is_valid_column_ident(t),
        [d, t] => is_valid_column_ident(d) && is_valid_column_ident(t),
        [p, d, t] => {
            is_valid_project_segment(p) && is_valid_column_ident(d) && is_valid_column_ident(t)
        }
        _ => false,
    };
    if !ok || quote_backtick_ident_strict(table).is_err() {
        return Err((
            field.to_owned(),
            "must be an unquoted table, dataset.table, or project.dataset.table identifier"
                .to_owned(),
        ));
    }
    Ok(())
}

/// Validates and backtick-quotes a canonical 1-, 2-, or 3-segment table path.
pub(crate) fn quote_table(table: &str, field: &str) -> Result<String, (String, String)> {
    validate_table_ident(table, field)?;
    quote_backtick_ident_strict(table).map_err(|_| {
        (
            field.to_owned(),
            "must be an unquoted table identifier".to_owned(),
        )
    })
}

/// Validates a SQL boolean predicate expression as a single read-only expression without
/// trailing tokens, semicolons, or DML/DDL subqueries.
pub(crate) fn validate_readonly_predicate(
    expr: &str,
    table_ident: &str,
    field: &str,
) -> Result<(), (String, String)> {
    if expr.trim().is_empty() {
        return Err((field.to_owned(), "must not be empty".to_owned()));
    }
    if expr.len() > MAX_PREDICATE_BYTES {
        return Err((
            field.to_owned(),
            format!("must be at most {MAX_PREDICATE_BYTES} bytes"),
        ));
    }
    if expr.contains(';') {
        return Err((
            field.to_owned(),
            "must be a single SQL predicate expression without semicolons".to_owned(),
        ));
    }
    kumosql_sql::parse_expr(expr).map_err(|_| {
        (
            field.to_owned(),
            "must be a valid SQL predicate expression".to_owned(),
        )
    })?;
    let quoted_table = quote_table(table_ident, "table")?;
    let probe = format!("SELECT 1 FROM {quoted_table} WHERE ({expr})");
    kumosql_sql::validate_generated_readonly_query(&probe).map_err(|_| {
        (
            field.to_owned(),
            "must be a read-only SQL predicate expression".to_owned(),
        )
    })?;
    Ok(())
}

/// Validates that a generated SQL query is a single read-only SELECT statement.
pub(crate) fn ensure_generated_readonly(sql: &str) -> Result<(), (String, String)> {
    kumosql_sql::validate_generated_readonly_query(sql).map_err(|_| {
        (
            "sql".to_owned(),
            "generated query failed single-statement read-only validation".to_owned(),
        )
    })
}

/// Checks document size against [`MAX_CONTRACT_DOCUMENT_BYTES`].
pub(crate) fn check_doc_size(text: &str) -> Result<(), (String, String)> {
    if text.len() > MAX_CONTRACT_DOCUMENT_BYTES {
        return Err((
            "$".to_owned(),
            format!("contract document exceeds {MAX_CONTRACT_DOCUMENT_BYTES} bytes"),
        ));
    }
    Ok(())
}

/// Returns `true` when `source` has one of the given file extensions (ASCII case-insensitive).
pub(crate) fn has_extension(source: &str, exts: &[&str]) -> bool {
    Path::new(source)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| exts.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// Privacy-safe classification of a JSON parse error (never echoes input values).
pub(crate) fn json_error_detail(err: &serde_json::Error) -> String {
    use serde_json::error::Category;
    let class = match err.classify() {
        Category::Eof => "unexpected end of input",
        Category::Syntax => "syntax error",
        Category::Data => "invalid value, type, or unknown field",
        Category::Io => "input error",
    };
    format!(
        "not valid JSON (line {}, column {}): {class}",
        err.line(),
        err.column()
    )
}

/// Privacy-safe classification of a YAML parse error (never echoes input values).
pub(crate) fn yaml_error_detail(err: &serde_yaml::Error) -> String {
    let place = match err.location() {
        Some(loc) => format!(" (line {}, column {})", loc.line(), loc.column()),
        None => String::new(),
    };
    let raw = err.to_string();
    let class = if raw.starts_with("EOF while parsing") {
        "unexpected end of input"
    } else if raw.contains("more than one document") {
        "multiple YAML documents are not supported"
    } else if raw.contains("unknown field") {
        "unknown field"
    } else if raw.contains("missing field") {
        "missing required field"
    } else {
        "syntax error or invalid value"
    };
    format!("not valid YAML{place}: {class}")
}

/// Strips newlines and control characters so a label cannot break out of a SQL `--` comment.
pub(crate) fn comment_text(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() || c == '\n' || c == '\r' {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// Validates an explicit Dataform assertion name (`[A-Za-z_][A-Za-z0-9_]*`).
pub(crate) fn validate_assertion_name(name: &str) -> Result<(), (String, String)> {
    if !is_valid_column_ident(name) {
        return Err((
            "assertion_name".to_owned(),
            "assertion name must use ASCII letters, digits, and underscores and not start with a digit".to_owned(),
        ));
    }
    Ok(())
}

/// Derives a valid Dataform assertion name from a contract kind prefix and ID.
pub(crate) fn derive_assertion_name(prefix: &str, id: &str) -> String {
    let mut name = String::with_capacity(prefix.len() + 1 + id.len());
    name.push_str(prefix);
    name.push('_');
    let mut prev_underscore = true;
    for c in id.chars() {
        if c.is_ascii_alphanumeric() {
            name.push(c.to_ascii_lowercase());
            prev_underscore = false;
        } else if !prev_underscore {
            name.push('_');
            prev_underscore = true;
        }
    }
    while name.ends_with('_') {
        name.pop();
    }
    if name.len() <= prefix.len() {
        format!("{prefix}_assertion")
    } else if name.len() > 128 {
        name.truncate(128);
        while name.ends_with('_') {
            name.pop();
        }
        name
    } else {
        name
    }
}

/// Renders a validated read-only SQL query into a Dataform `.sqlx` assertion document.
pub(crate) fn build_sqlx_assertion(
    contract_id: &str,
    prefix: &str,
    assertion_name: Option<&str>,
    kind_label: &str,
    description: &str,
    sql: String,
) -> Result<ContractAssertion, (String, String)> {
    let name = match assertion_name {
        Some(n) => {
            validate_assertion_name(n)?;
            n.to_owned()
        }
        None => derive_assertion_name(prefix, contract_id),
    };
    let header = format!(
        "-- KumoSQL contract assertion\n\
         -- kind: {kind_label}\n\
         -- id: {}\n\
         -- meaning: {}\n\
         -- Zero rows: the contract holds on this data.\n\
         -- Generated text only. KumoSQL does not run it.\n",
        comment_text(contract_id),
        comment_text(description),
    );
    let body = format!("{header}{sql}\n");
    if body.contains("${") || body.contains('\\') {
        return Err((
            "sql".to_owned(),
            "generated assertion contains characters Dataform SQLX could reinterpret".to_owned(),
        ));
    }
    let desc_json = serde_json::to_string(&format!(
        "KumoSQL contract assertion, zero rows expected: {}",
        comment_text(description)
    ))
    .expect("serializing a string cannot fail");
    let source = format!(
        "config {{\n  type: \"assertion\",\n  name: \"{name}\",\n  description: {desc_json},\n}}\n\n{body}"
    );
    Ok(ContractAssertion {
        contract_id: contract_id.to_owned(),
        file_name: format!("{name}.sqlx"),
        name,
        description: description.to_owned(),
        sql,
        source,
    })
}

/// Parses a JSON value strictly (rejecting unknown fields via serde's `deny_unknown_fields`)
/// with privacy-safe error reporting.
pub(crate) fn parse_json_strict<T: serde::de::DeserializeOwned>(
    text: &str,
) -> Result<T, (String, String)> {
    check_doc_size(text)?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    serde_json::from_str(text).map_err(|e| ("$".to_owned(), json_error_detail(&e)))
}

/// Parses a YAML value strictly (rejecting unknown fields via serde's `deny_unknown_fields`)
/// with privacy-safe error reporting.
pub(crate) fn parse_yaml_strict<T: serde::de::DeserializeOwned>(
    text: &str,
) -> Result<T, (String, String)> {
    check_doc_size(text)?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.trim().is_empty() {
        return Err((
            "$".to_owned(),
            "not valid YAML: unexpected end of input".to_owned(),
        ));
    }
    serde_yaml::from_str(text).map_err(|e| ("$".to_owned(), yaml_error_detail(&e)))
}

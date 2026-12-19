//! Canonical BigQuery / GoogleSQL identifier and string-literal quoting helpers.

use crate::token::{escape_identifier, escape_string, QuoteStyle};

/// Validate and backtick-quote an identifier strictly: rejects empty names, backticks,
/// backslashes, and all control characters (including `\n`, `\r`, `\0`, `\t`, `\x7f`).
///
/// Intended for generated SQL queries (profiling, reconciliation, join checks) where
/// caller-supplied column names must never smuggle SQL syntax or control bytes.
pub fn quote_backtick_ident_strict(name: &str) -> Result<String, String> {
    if name.is_empty()
        || name
            .chars()
            .any(|c| matches!(c, '`' | '\\') || c.is_control())
    {
        return Err(format!("unsafe SQL identifier: {name:?}"));
    }
    Ok(format!("`{name}`"))
}

/// Escape and backtick-quote an arbitrary identifier using [`escape_identifier`] (escaping
/// `` ` ``, `\`, `\n`, `\r`, and control characters).
pub fn quote_backtick_ident_escaped(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 2);
    out.push('`');
    for ch in escape_identifier(name).chars() {
        match ch {
            '\r' => out.push_str("\\r"),
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('`');
    out
}

/// Quote a BigQuery single-quoted string literal with full backslash, newline, carriage-return,
/// tab, and control-character escaping.
pub fn quote_string_literal(text: &str) -> String {
    format!("'{}'", escape_string(text, QuoteStyle::Single))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_backtick_rejects_hazards_and_quotes_safe_names() {
        assert_eq!(
            quote_backtick_ident_strict("order_id").unwrap(),
            "`order_id`"
        );
        assert!(quote_backtick_ident_strict("").is_err());
        assert!(quote_backtick_ident_strict("a`b").is_err());
        assert!(quote_backtick_ident_strict("a\\b").is_err());
        assert!(quote_backtick_ident_strict("a\nb").is_err());
        assert!(quote_backtick_ident_strict("a\x07b").is_err());
    }

    #[test]
    fn string_literal_escapes_control_chars_and_quotes() {
        assert_eq!(
            quote_string_literal("a'b\\c\nd\re\tf"),
            "'a\\'b\\\\c\\nd\\re\\tf'"
        );
    }
}

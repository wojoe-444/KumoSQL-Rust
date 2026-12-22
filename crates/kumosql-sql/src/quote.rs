//! Canonical BigQuery / GoogleSQL identifier and string-literal quoting helpers.

use crate::token::{escape_identifier, escape_string, QuoteStyle};
use regex::{Captures, Regex};
use std::borrow::Cow;
use std::sync::OnceLock;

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

/// A dotted table name with each part quoted by [`quote_backtick_ident_escaped`].
pub fn quote_table_parts(table: &str) -> String {
    let parts = table.split('.').map(quote_backtick_ident_escaped);
    parts.collect::<Vec<_>>().join(".")
}

/// Quote a BigQuery single-quoted string literal with full backslash, newline, carriage-return,
/// tab, and control-character escaping.
pub fn quote_string_literal(text: &str) -> String {
    format!("'{}'", escape_string(text, QuoteStyle::Single))
}

/// Whether `text` is a name that needs no quotes: ASCII letters, digits and `_`, not starting
/// with a digit. Reserved words are the caller's question.
pub fn is_plain_name(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `text` with each masked `${...}` token (`__sqlx_token_N__`, `__kumo_x_…__`, in any case) put
/// back as the text `original` gives for it. A pair of backticks around a token (a printer's
/// quotes) goes with it; a single backtick and a token `original` does not know stay as written.
pub fn unmask_tokens<'t, 'o>(
    text: &'t str,
    original: impl Fn(&str) -> Option<&'o str>,
) -> Cow<'t, str> {
    static TOKENS: OnceLock<Regex> = OnceLock::new();
    let tokens = TOKENS.get_or_init(|| {
        let token = "__(?:sqlx_token_[0-9]+|kumo_x_[0-9a-f]{12})__";
        Regex::new(&format!("(?i)`{token}`|{token}")).expect("a fixed pattern")
    });
    tokens.replace_all(text, |found: &Captures| {
        original(found[0].trim_matches('`'))
            .unwrap_or(&found[0])
            .to_string()
    })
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

    #[test]
    fn plain_names_need_no_quotes() {
        for name in ["a", "_a1", "Orders"] {
            assert!(is_plain_name(name), "{name}");
        }
        for name in ["", "1a", "a-b", "a.b", "été"] {
            assert!(!is_plain_name(name), "{name}");
        }
    }

    #[test]
    fn a_token_takes_only_a_whole_pair_of_backticks_with_it() {
        let back = |token: &str| (token == "__sqlx_token_1__").then_some("${x}");
        assert_eq!(
            unmask_tokens(
                "`__sqlx_token_1__`, `a.__sqlx_token_1__` `__sqlx_token_1__.b` `__sqlx_token_2__`",
                back
            ),
            "${x}, `a.${x}` `${x}.b` `__sqlx_token_2__`"
        );
        assert_eq!(
            unmask_tokens("`__sqlx_token_1__``__sqlx_token_1__`", back),
            "${x}${x}"
        );
    }
}

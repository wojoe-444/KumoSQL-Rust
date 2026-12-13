//! Focus tags: documented heuristics that pick out the type rules the benchmark must report on.
//!
//! Case tags come from the SQL with string literals and comments removed; column tags from the
//! header and the printed values. A column carries every tag that applies, so tag counts overlap.
//! The tags select a report slice; they never change a verdict or a denominator.

use std::collections::BTreeSet;
use std::sync::OnceLock;

use kumosql_googlesql_fixtures::value::RowSet;
use regex::Regex;

use crate::bench::Label;

/// Every tag, in report order.
pub const ALL: [&str; 9] = [
    "overload",
    "implicit_coercion",
    "typed_null",
    "mixed_numeric",
    "numeric_boundary",
    "empty_result",
    "nested",
    "partial_label",
    "set_operation",
];

/// Functions whose result type depends on the argument types.
const OVERLOADED: &[&str] = &[
    "ABS",
    "SIGN",
    "ROUND",
    "TRUNC",
    "CEIL",
    "CEILING",
    "FLOOR",
    "MOD",
    "DIV",
    "POW",
    "POWER",
    "SUM",
    "AVG",
    "MIN",
    "MAX",
    "ANY_VALUE",
    "GREATEST",
    "LEAST",
    "SAFE_ADD",
    "SAFE_SUBTRACT",
    "SAFE_MULTIPLY",
    "SAFE_DIVIDE",
    "SAFE_NEGATE",
    "IEEE_DIVIDE",
    "CONCAT",
    "REVERSE",
    "SUBSTR",
    "SUBSTRING",
    "LEFT",
    "RIGHT",
    "LPAD",
    "RPAD",
    "REPEAT",
    "TRIM",
    "LTRIM",
    "RTRIM",
    "REPLACE",
    "LENGTH",
    "ARRAY_CONCAT",
    "ARRAY_REVERSE",
    "ARRAY_AGG",
    "STRING_AGG",
    "DATE_ADD",
    "DATE_SUB",
    "DATE_TRUNC",
    "DATETIME_TRUNC",
    "TIMESTAMP_TRUNC",
    "TIME_TRUNC",
    "EXTRACT",
    "LAG",
    "LEAD",
    "FIRST_VALUE",
    "LAST_VALUE",
    "NTH_VALUE",
    "PERCENTILE_CONT",
    "PERCENTILE_DISC",
];

/// Functions and constructs that pick a common supertype of their arguments.
const COERCING: &[&str] = &[
    "COALESCE", "IFNULL", "IF", "NULLIF", "GREATEST", "LEAST", "CASE", "BETWEEN", "IN",
];

const NUMERIC_WORDS: &[(&str, &str)] = &[
    ("INT64", "INT64"),
    ("INTEGER", "INT64"),
    ("FLOAT64", "FLOAT64"),
    ("DOUBLE", "FLOAT64"),
    ("NUMERIC", "NUMERIC"),
    ("DECIMAL", "NUMERIC"),
    ("BIGNUMERIC", "BIGNUMERIC"),
    ("BIGDECIMAL", "BIGNUMERIC"),
];

fn regex(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("tag pattern"))
}

/// The SQL with quoted strings, quoted identifiers' contents and comments blanked out.
pub fn strip(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'-' && bytes.get(i + 1) == Some(&b'-') || c == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            out.push(' ');
            continue;
        }
        if c == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i < bytes.len() && !(bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/')) {
                i += 1;
            }
            i += 2;
            out.push(' ');
            continue;
        }
        if c == b'\'' || c == b'"' || c == b'`' {
            let triple = bytes.get(i + 1) == Some(&c) && bytes.get(i + 2) == Some(&c);
            let close_len = if triple { 3 } else { 1 };
            i += close_len;
            while i < bytes.len() {
                if bytes[i] == b'\\' && c != b'`' {
                    i += 2;
                    continue;
                }
                if bytes[i] == c && (!triple || bytes[i..].starts_with(&[c, c, c])) {
                    break;
                }
                i += 1;
            }
            i += close_len;
            out.push_str(if c == b'`' { " `q` " } else { " 'x' " });
            continue;
        }
        // Keep multi-byte characters intact.
        let ch = sql[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// The tags a query's text gives every column of the case.
pub fn case_tags(sql: &str) -> BTreeSet<&'static str> {
    static CALL: OnceLock<Regex> = OnceLock::new();
    static WORD: OnceLock<Regex> = OnceLock::new();
    static SET_OP: OnceLock<Regex> = OnceLock::new();
    static ARRAY_LITERAL: OnceLock<Regex> = OnceLock::new();
    static FLOAT_LITERAL: OnceLock<Regex> = OnceLock::new();
    static BOUNDARY: OnceLock<Regex> = OnceLock::new();
    static SPECIAL_FLOAT: OnceLock<Regex> = OnceLock::new();

    let mut tags = BTreeSet::new();
    let text = strip(sql).to_ascii_uppercase();
    let calls: BTreeSet<&str> = regex(&CALL, r"\b([A-Z_][A-Z0-9_]*)\s*\(")
        .captures_iter(&text)
        .filter_map(|c| c.get(1).map(|m| m.as_str()))
        .collect();
    let words: BTreeSet<&str> = regex(&WORD, r"\b[A-Z_][A-Z0-9_]*\b")
        .find_iter(&text)
        .map(|m| m.as_str())
        .collect();
    if OVERLOADED.iter().any(|f| calls.contains(f)) {
        tags.insert("overload");
    }
    let set_op = regex(
        &SET_OP,
        r"\b(UNION|INTERSECT)\b|\bEXCEPT\s+(ALL|DISTINCT)\b",
    )
    .is_match(&text);
    if set_op {
        tags.insert("set_operation");
    }
    if set_op
        || COERCING.iter().any(|w| words.contains(w))
        || regex(
            &ARRAY_LITERAL,
            r"(?:\bARRAY\s*(?:<[^\[]*>)?|\bSELECT|\bUNNEST\s*\(|[,(=])\s*\[",
        )
        .is_match(&text)
    {
        tags.insert("implicit_coercion");
    }
    let mut numeric: BTreeSet<&str> = NUMERIC_WORDS
        .iter()
        .filter(|(w, _)| words.contains(w))
        .map(|(_, family)| *family)
        .collect();
    if regex(
        &FLOAT_LITERAL,
        r"(^|[^A-Z0-9_.])(\d+\.\d*|\.\d+|\d+E[+-]?\d+)",
    )
    .is_match(&text)
    {
        numeric.insert("FLOAT64");
    }
    if numeric.len() >= 2 {
        tags.insert("mixed_numeric");
    }
    // Literals at or near a type's limits: 18 or more digits, exponents of 30 or more, and the
    // special float strings (read from the raw SQL, since stripping removes strings).
    if regex(&BOUNDARY, r"\d{18,}|E[+-]?[3-9]\d").is_match(&text)
        || regex(&SPECIAL_FLOAT, r#"(?i)['"][+-]?(inf|infinity|nan)['"]"#).is_match(sql)
    {
        tags.insert("numeric_boundary");
    }
    static CAST_NULL: OnceLock<Regex> = OnceLock::new();
    if regex(&CAST_NULL, r"\b(SAFE_)?CAST\s*\(\s*NULL\s+AS\b").is_match(&text) {
        tags.insert("typed_null");
    }
    tags
}

/// The tags a column's header and printed values give it.
pub fn column_tags(rows: &RowSet, position: usize, label: &Label) -> BTreeSet<&'static str> {
    let mut tags = BTreeSet::new();
    if rows.rows.is_empty() {
        tags.insert("empty_result");
    } else if rows
        .rows
        .iter()
        .all(|row| row.get(position).is_some_and(|v| v.is_null()))
    {
        tags.insert("typed_null");
    }
    if label.nested() {
        tags.insert("nested");
    }
    if label.partial() {
        tags.insert("partial_label");
    }
    tags
}

//! Local checks for SQL sent by the read-only BigQuery features.
//!
//! The Python KumoSQL parses the query with sqlglot. This crate has no SQL parser, so the checks
//! run on a GoogleSQL-aware token stream instead: string literals (quoted, triple-quoted, raw and
//! bytes), backtick identifiers and comments are recognised, so a keyword inside any of them is
//! never mistaken for SQL. The checks are deliberately conservative:
//!
//! * exactly one statement (trailing semicolons and comments allowed);
//! * it starts with `SELECT`, `WITH` or a parenthesised query;
//! * no reserved word that only a writing statement uses (`INTO`, `CREATE`, `MERGE`, `SET`,
//!   `ASSERT_ROWS_MODIFIED`), and no `FOR UPDATE`/`FOR SHARE` lock.
//!
//! GoogleSQL has no data-modifying CTEs or subqueries, so a single statement that starts this
//! way is a query. [`crate::dryrun::run_bounded_query`] still checks BigQuery's own
//! `statementType` from the dry run before it runs anything.

use std::sync::OnceLock;

use regex::Regex;

use crate::error::BqError;

/// The message every refused query gets (it never quotes the SQL).
pub const READONLY_MESSAGE: &str = "the query must be exactly one read-only SELECT statement";
/// The longest query the read-only features accept, in characters.
pub const MAX_QUERY_CHARS: usize = 20_000;

/// Reserved words that never appear in a read-only query.
const FORBIDDEN: &[&str] = &["INTO", "CREATE", "MERGE", "SET", "ASSERT_ROWS_MODIFIED"];

/// GoogleSQL reserved keywords; normalisation upper-cases these and keeps every other word as spelled.
const RESERVED: &[&str] = &[
    "ALL",
    "AND",
    "ANY",
    "ARRAY",
    "AS",
    "ASC",
    "ASSERT_ROWS_MODIFIED",
    "AT",
    "BETWEEN",
    "BY",
    "CASE",
    "CAST",
    "COLLATE",
    "CONTAINS",
    "CREATE",
    "CROSS",
    "CUBE",
    "CURRENT",
    "DEFAULT",
    "DEFINE",
    "DESC",
    "DISTINCT",
    "ELSE",
    "END",
    "ENUM",
    "ESCAPE",
    "EXCEPT",
    "EXCLUDE",
    "EXISTS",
    "EXTRACT",
    "FALSE",
    "FETCH",
    "FOLLOWING",
    "FOR",
    "FROM",
    "FULL",
    "GROUP",
    "GROUPING",
    "GROUPS",
    "HASH",
    "HAVING",
    "IF",
    "IGNORE",
    "IN",
    "INNER",
    "INTERSECT",
    "INTERVAL",
    "INTO",
    "IS",
    "JOIN",
    "LATERAL",
    "LEFT",
    "LIKE",
    "LIMIT",
    "LOOKUP",
    "MERGE",
    "NATURAL",
    "NEW",
    "NO",
    "NOT",
    "NULL",
    "NULLS",
    "OF",
    "ON",
    "OR",
    "ORDER",
    "OUTER",
    "OVER",
    "PARTITION",
    "PRECEDING",
    "PROTO",
    "QUALIFY",
    "RANGE",
    "RECURSIVE",
    "RESPECT",
    "RIGHT",
    "ROLLUP",
    "ROWS",
    "SELECT",
    "SET",
    "SOME",
    "STRUCT",
    "TABLESAMPLE",
    "THEN",
    "TO",
    "TREAT",
    "TRUE",
    "UNBOUNDED",
    "UNION",
    "UNNEST",
    "USING",
    "WHEN",
    "WHERE",
    "WINDOW",
    "WITH",
    "WITHIN",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// An unquoted identifier or keyword.
    Word,
    /// A backtick-quoted identifier, backticks included.
    Quoted,
    /// A string or bytes literal, quotes and prefix included.
    Str,
    Number,
    /// Any other single character.
    Symbol,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Token<'a> {
    pub kind: Kind,
    pub text: &'a str,
}

impl Token<'_> {
    pub fn is_word(&self, word: &str) -> bool {
        self.kind == Kind::Word && self.text.eq_ignore_ascii_case(word)
    }

    pub fn is_symbol(&self, symbol: &str) -> bool {
        self.kind == Kind::Symbol && self.text == symbol
    }
}

/// Split GoogleSQL into tokens, dropping whitespace and comments. `None` when a string, quoted
/// identifier or block comment is never closed.
pub(crate) fn lex(sql: &str) -> Option<Vec<Token<'_>>> {
    let bytes = sql.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        let next = bytes.get(index + 1).copied();
        if byte.is_ascii_whitespace() {
            index += 1;
        } else if byte == b'#' || (byte == b'-' && next == Some(b'-')) {
            index = bytes[index..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(bytes.len(), |offset| index + offset + 1);
        } else if byte == b'/' && next == Some(b'*') {
            let close = sql[index + 2..].find("*/")?;
            index += 2 + close + 2;
        } else if byte == b'\'' || byte == b'"' {
            let end = scan_string(bytes, index)?;
            tokens.push(Token {
                kind: Kind::Str,
                text: &sql[index..end],
            });
            index = end;
        } else if byte == b'`' {
            let end = scan_until(bytes, index + 1, b'`')?;
            tokens.push(Token {
                kind: Kind::Quoted,
                text: &sql[index..end],
            });
            index = end;
        } else if byte.is_ascii_alphabetic() || byte == b'_' {
            let start = index;
            while index < bytes.len()
                && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_')
            {
                index += 1;
            }
            let word = &sql[start..index];
            let quote_follows = matches!(bytes.get(index), Some(b'\'' | b'"'));
            if quote_follows
                && matches!(word.to_ascii_lowercase().as_str(), "r" | "b" | "rb" | "br")
            {
                let end = scan_string(bytes, index)?;
                tokens.push(Token {
                    kind: Kind::Str,
                    text: &sql[start..end],
                });
                index = end;
            } else {
                tokens.push(Token {
                    kind: Kind::Word,
                    text: word,
                });
            }
        } else if byte.is_ascii_digit() {
            let start = index;
            while index < bytes.len()
                && (bytes[index].is_ascii_alphanumeric()
                    || bytes[index] == b'_'
                    || bytes[index] == b'.')
            {
                index += 1;
            }
            tokens.push(Token {
                kind: Kind::Number,
                text: &sql[start..index],
            });
        } else {
            let width = sql[index..].chars().next().map_or(1, char::len_utf8);
            tokens.push(Token {
                kind: Kind::Symbol,
                text: &sql[index..index + width],
            });
            index += width;
        }
    }
    Some(tokens)
}

/// The end (exclusive) of a quoted or triple-quoted literal starting at `start`.
fn scan_string(bytes: &[u8], start: usize) -> Option<usize> {
    let quote = bytes[start];
    let triple = bytes.len() >= start + 3 && bytes[start + 1] == quote && bytes[start + 2] == quote;
    if !triple {
        return scan_until(bytes, start + 1, quote);
    }
    let mut index = start + 3;
    while index < bytes.len() {
        if bytes[index] == b'\\' {
            index += 2;
        } else if bytes[index..].starts_with(&[quote, quote, quote]) {
            return Some(index + 3);
        } else {
            index += 1;
        }
    }
    None
}

/// The end (exclusive) of a literal closed by `close`, honouring backslash escapes. A backslash
/// also protects the next character in raw strings: there both are kept, but it still cannot
/// end the literal.
fn scan_until(bytes: &[u8], mut index: usize, close: u8) -> Option<usize> {
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            byte if byte == close => return Some(index + 1),
            _ => index += 1,
        }
    }
    None
}

/// The tokens of the one statement in `tokens`, if it is a single query.
fn single_query<'t, 'a>(tokens: &'t [Token<'a>]) -> Option<&'t [Token<'a>]> {
    let end = tokens
        .iter()
        .position(|token| token.is_symbol(";"))
        .unwrap_or(tokens.len());
    if tokens[end..].iter().any(|token| !token.is_symbol(";")) {
        return None;
    }
    let statement = &tokens[..end];
    let first = statement.iter().find(|token| !token.is_symbol("("))?;
    (first.is_word("SELECT") || first.is_word("WITH")).then_some(statement)
}

/// Whether `sql` is exactly one query (`SELECT`, `WITH ...` or a parenthesised query).
pub fn is_single_query(sql: &str) -> bool {
    lex(sql).is_some_and(|tokens| single_query(&tokens).is_some())
}

/// Require one read-only SELECT, optionally with CTEs, subqueries or set operations, of at most
/// [`MAX_QUERY_CHARS`] characters (the bound features that store queries keep).
pub fn validate_readonly_query(sql: &str) -> Result<(), BqError> {
    validate_readonly_query_with_max(sql, MAX_QUERY_CHARS)
}

/// [`validate_readonly_query`] with another bound on the text: `max_chars` characters.
pub fn validate_readonly_query_with_max(sql: &str, max_chars: usize) -> Result<(), BqError> {
    let refuse = || BqError::InvalidInput(READONLY_MESSAGE.to_string());
    if sql.trim().is_empty() || sql.chars().count() > max_chars {
        return Err(refuse());
    }
    let tokens = lex(sql).ok_or_else(refuse)?;
    let statement = single_query(&tokens).ok_or_else(refuse)?;
    for (index, token) in statement.iter().enumerate() {
        if token.kind != Kind::Word {
            continue;
        }
        // After a dot a word is a field or path segment, never a keyword.
        if index > 0 && statement[index - 1].is_symbol(".") {
            continue;
        }
        let upper = token.text.to_ascii_uppercase();
        if FORBIDDEN.contains(&upper.as_str()) {
            return Err(refuse());
        }
        let next = statement.get(index + 1);
        if upper == "FOR" && next.is_some_and(|n| n.is_word("UPDATE") || n.is_word("SHARE")) {
            return Err(refuse());
        }
    }
    Ok(())
}

/// Quote a strict `project.dataset.table` path for SQL, refusing anything with SQL punctuation.
pub fn quote_table_path(table: &str) -> Result<String, BqError> {
    static PATH: OnceLock<Regex> = OnceLock::new();
    let pattern = PATH.get_or_init(|| {
        Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_-]*\.[A-Za-z_][A-Za-z0-9_]*\.[A-Za-z_][A-Za-z0-9_]*$")
            .expect("valid table path pattern")
    });
    if pattern.is_match(table) {
        Ok(format!("`{table}`"))
    } else {
        Err(BqError::InvalidInput(
            "table must be an unquoted project.dataset.table identifier".to_string(),
        ))
    }
}

/// The query with comments, spacing, trailing semicolons and keyword case normalised; table,
/// column and literal spellings are kept. Unlexable text falls back to collapsed whitespace.
pub fn normalize_sql(sql: &str) -> String {
    let Some(tokens) = lex(sql) else {
        return sql.split_whitespace().collect::<Vec<_>>().join(" ");
    };
    let end = tokens
        .iter()
        .rposition(|token| !token.is_symbol(";"))
        .map_or(0, |last| last + 1);
    tokens[..end]
        .iter()
        .map(|token| {
            let upper = token.text.to_ascii_uppercase();
            if token.kind == Kind::Word && RESERVED.contains(&upper.as_str()) {
                upper
            } else {
                token.text.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether the query selects `*` or `t.*` (a `*` inside `COUNT(*)` does not count). Used to word
/// the over-cap remedy: naming columns is the first fix for a starred query.
pub fn selects_star(sql: &str) -> bool {
    let Some(tokens) = lex(sql) else {
        return false;
    };
    tokens.iter().enumerate().any(|(index, token)| {
        token.is_symbol("*") && index > 0 && {
            let previous = &tokens[index - 1];
            previous.is_word("SELECT")
                || previous.is_word("DISTINCT")
                || previous.is_word("ALL")
                || previous.is_symbol(",")
                || previous.is_symbol(".")
        }
    })
}

/// Whether `sql` is exactly `SELECT * FROM <table>` (its estimate is then the table's full-scan size).
pub fn is_plain_select_star(sql: &str, table: &str) -> bool {
    let Some(tokens) = lex(sql) else {
        return false;
    };
    let Some(statement) = single_query(&tokens) else {
        return false;
    };
    if statement.len() < 4
        || !statement[0].is_word("SELECT")
        || !statement[1].is_symbol("*")
        || !statement[2].is_word("FROM")
    {
        return false;
    }
    let mut path = String::new();
    for token in &statement[3..] {
        match token.kind {
            Kind::Word | Kind::Number => path.push_str(token.text),
            Kind::Quoted => path.push_str(&token.text[1..token.text.len() - 1]),
            Kind::Symbol if matches!(token.text, "." | "-" | ":") => path.push_str(token.text),
            _ => return false,
        }
    }
    path.replacen(':', ".", 1).eq_ignore_ascii_case(table)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fixed synthetic inputs only. Code points keep control characters,
    /// quotes and multibyte spelling intact across the test output stream.
    #[test]
    #[ignore = "used by experiments/check_lean.py"]
    fn warehouse_lex_replay() {
        fn points(text: &str) -> Vec<u32> {
            text.chars().map(u32::from).collect()
        }

        let inputs = [
            "",
            "\t\n \r\u{c}",
            "\u{a0}\u{2003}",
            "# SELECT 1",
            "/* hidden */",
            "SELECT 1",
            "((sElEcT 1));;;",
            "WITH x AS (SELECT 2) SELECT * FROM x",
            "SELECT 1; -- more\n SELECT 2",
            "SELECT 1; /* ; */ ; # UPDATE",
            "select 'x; SET', \"CREATE\"",
            "select r'\\'x', b\"a\", Br'c', RB\"d\"",
            "select '''a;''b\\'c'''",
            "SELECT \"\"\"; \\\" 😺 \"\"\"",
            "SELECT 𐐀, 😀, ä",
            "select 'a\\界''𐐀'",
            "select `a\\`;CREATE`",
            "select a.set, t . create, x.for update",
            "select x FOR /* a */ UPDATE",
            "select x for\nshare",
            "select * INTO y",
            "SELECT ASSERT_ROWS_MODIFIED",
            "SELECT MERGE",
            "SELECT x # ;\n-- ;\r\n;",
            "SELECT 1.2e3_a, _k2",
            "select/*/ 1",
            "select 'abc",
            "select R\"a\\",
            "select b'''x''",
            "select `x\\`",
            "SELECT 1;\u{b}",
            "select \u{0}",
            "select 1/*é*/;",
            "SELECT 1--𐐀",
            "SELECT /* **/ 1",
            "SELECT 1 #\rSET",
            "select r1'SET'",
            "select a.for share; ;",
            "select 1; /* ok */ +",
            "SELECT 1;#;\n;",
        ];
        for (i, sql) in inputs.into_iter().enumerate() {
            let tokens = lex(sql).map(|ts| {
                ts.into_iter()
                    .map(|t| {
                        let tag = match t.kind {
                            Kind::Word => "word",
                            Kind::Number => "number",
                            Kind::Quoted => "quoted",
                            Kind::Str => "str",
                            Kind::Symbol => "symbol",
                        };
                        (tag, points(t.text))
                    })
                    .collect::<Vec<_>>()
            });
            let n = sql.chars().count();
            let row = (
                i,
                points(sql),
                tokens,
                validate_readonly_query(sql).is_ok(),
                validate_readonly_query_with_max(sql, n).is_ok(),
                validate_readonly_query_with_max(sql, n.saturating_sub(1)).is_ok(),
            );
            println!("WAREHOUSE {}", serde_json::to_string(&row).unwrap());
        }
    }

    #[test]
    fn max_chars_bounds_the_text() {
        let long = format!("SELECT {}1", " ".repeat(MAX_QUERY_CHARS));
        assert!(validate_readonly_query(&long).is_err());
        assert!(validate_readonly_query_with_max(&long, MAX_QUERY_CHARS * 2).is_ok());
        assert!(validate_readonly_query_with_max("SELECT 1", 7).is_err());
        assert!(validate_readonly_query_with_max("SELECT 1", 8).is_ok());
        // the bound does not loosen the read-only check
        assert!(validate_readonly_query_with_max("DELETE d.t WHERE TRUE", 1_000_000).is_err());
    }

    #[test]
    fn accepts_read_only_queries() {
        for sql in [
            "SELECT 1",
            "select a from `p.d.t` where b = 'x'",
            "WITH c AS (SELECT 1 AS x) SELECT x FROM c",
            "(SELECT 1) UNION ALL (SELECT 2)",
            "SELECT 1;",
            "SELECT 1; -- trailing comment",
            "SELECT 1 ;\n/* done */ ;",
            "SELECT 'INSERT INTO t VALUES (1); DROP TABLE x' AS s",
            "SELECT \"\"\"multi\nline; CREATE\"\"\" AS s",
            "SELECT r'\\'; DELETE' AS s",
            "SELECT `into`, t.set FROM t FOR SYSTEM_TIME AS OF CURRENT_TIMESTAMP()",
            "SELECT 1 # SET x = 1",
        ] {
            assert!(validate_readonly_query(sql).is_ok(), "should accept: {sql}");
        }
    }

    #[test]
    fn refuses_writes_scripts_and_multiple_statements() {
        for sql in [
            "",
            "   ",
            "INSERT INTO d.t VALUES (1)",
            "DELETE d.t WHERE TRUE",
            "UPDATE d.t SET a = 1 WHERE TRUE",
            "MERGE d.t USING s ON FALSE WHEN NOT MATCHED THEN INSERT ROW",
            "CREATE TABLE d.t AS SELECT 1",
            "SELECT 1; SELECT 2",
            "SELECT 1; DROP TABLE d.t",
            "SELECT * INTO d.t FROM s",
            "DECLARE x INT64; SELECT x",
            "BEGIN SELECT 1; END",
            "EXPORT DATA OPTIONS(uri='gs://b/*') AS SELECT 1",
            "EXECUTE IMMEDIATE 'SELECT 1'",
            "SELECT * FROM t FOR UPDATE",
            "SELECT 'unterminated",
            "SELECT 1 /* unterminated",
            "SELECT `unterminated",
        ] {
            assert!(
                validate_readonly_query(sql).is_err(),
                "should refuse: {sql}"
            );
        }
        let long = format!("SELECT '{}'", "x".repeat(MAX_QUERY_CHARS));
        assert!(validate_readonly_query(&long).is_err());
        let message = validate_readonly_query("DROP TABLE secret_table")
            .unwrap_err()
            .to_string();
        assert_eq!(message, READONLY_MESSAGE);
    }

    #[test]
    fn single_query_check_ignores_the_length_limit() {
        assert!(is_single_query("SELECT 1"));
        assert!(is_single_query(&format!(
            "SELECT '{}'",
            "x".repeat(MAX_QUERY_CHARS)
        )));
        assert!(!is_single_query("SELECT 1; SELECT 2"));
        assert!(!is_single_query("DELETE FROM t WHERE TRUE"));
    }

    #[test]
    fn quote_table_path_is_strict() {
        assert_eq!(
            quote_table_path("my-proj.ds.tbl_1").unwrap(),
            "`my-proj.ds.tbl_1`"
        );
        assert_eq!(quote_table_path("1proj.ds.t").unwrap(), "`1proj.ds.t`");
        for bad in [
            "ds.t",
            "p.d.t.x",
            "p.d.t`; DROP",
            "p.d-x.t",
            "p.d.t\n",
            "-p.d.t",
            "p.d.1t",
            "",
        ] {
            assert!(quote_table_path(bad).is_err(), "should refuse {bad:?}");
        }
    }

    #[test]
    fn normalize_ignores_spacing_comments_and_keyword_case() {
        let a = normalize_sql("select  a -- note\nfrom `p.d.t`  where x = 'Y';");
        let b = normalize_sql("SELECT a\n/* other */ FROM `p.d.t` WHERE x = 'Y'");
        assert_eq!(a, b);
        assert_ne!(
            normalize_sql("SELECT A FROM t"),
            normalize_sql("SELECT a FROM t")
        );
        assert_eq!(normalize_sql("SELECT 'open"), "SELECT 'open");
    }

    #[test]
    fn star_detection() {
        assert!(selects_star("SELECT * FROM t"));
        assert!(selects_star("SELECT a, t.* FROM t"));
        assert!(selects_star("SELECT DISTINCT * FROM t"));
        assert!(!selects_star("SELECT COUNT(*) FROM t"));
        assert!(!selects_star("SELECT a * b FROM t"));
        assert!(!selects_star("SELECT '*' FROM t"));
    }

    #[test]
    fn plain_select_star_detection() {
        assert!(is_plain_select_star("SELECT * FROM `p.d.t`", "p.d.t"));
        assert!(is_plain_select_star(
            "select * from my-proj.d.T;",
            "my-proj.d.t"
        ));
        assert!(is_plain_select_star("SELECT * FROM `p`.`d`.`t`", "p.d.t"));
        assert!(!is_plain_select_star(
            "SELECT * FROM `p.d.t` LIMIT 10",
            "p.d.t"
        ));
        assert!(!is_plain_select_star(
            "SELECT * FROM `p.d.t` WHERE a = 1",
            "p.d.t"
        ));
        assert!(!is_plain_select_star("SELECT a FROM `p.d.t`", "p.d.t"));
        assert!(!is_plain_select_star(
            "SELECT * EXCEPT (a) FROM `p.d.t`",
            "p.d.t"
        ));
        assert!(!is_plain_select_star("SELECT * FROM `p.d.other`", "p.d.t"));
    }
}

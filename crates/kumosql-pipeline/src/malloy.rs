//! A small reader for Malloy semantic models: which warehouse table each source reads, which
//! columns it references and which `primary_key` it states.
//!
//! Mirrors `kumosql.malloy_reader` and `kumosql.malloy_keys`. [`read_malloy`] lists the sources of
//! one `.malloy` file:
//!
//! ```text
//! source: sales is duckdb.table('ds.orders') extend {
//!   primary_key: order_id
//!   join_one: customers with customer_id
//!   dimension: week is order_week
//!   measure: revenue is amount.sum()
//!   where: status = 'paid'
//! }
//! source: big_sales is sales extend { where: amount > 100 }
//! ```
//!
//! It is an approximation, not a Malloy compiler: `columns` holds every name an expression uses
//! that the source does not define itself, so a caller intersects it with known columns. What it
//! cannot read (a source from `sql(...)` or a query, a parent not in the file, an unclosed string)
//! is listed in [`MalloySources::unknown`], never skipped silently, and the reader never panics.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Bytes per file read at most.
pub const MAX_FILE: u64 = 1_000_000;
/// Files read at most.
pub const MAX_FILES: usize = 500;
/// Sources followed at most along one chain of `extends` and joins while resolving; a longer
/// chain is cut there and listed in `unknown`.
pub const MAX_CHAIN: usize = 100;
/// The reason a source (or a source it extends) with `rename:`, `accept:`, `except:` or an
/// `include` block carries: the reader does not apply them, so which columns and inherited
/// fields the source still has is not known.
pub const RESHAPED: &str = "rename:, accept:, except: or include changes which fields the source has and is not applied: its columns and inherited fields are not confirmed";

pub(crate) const STATEMENTS: &[&str] = &["source", "query", "run", "import", "explore", "export"];
pub(crate) const BLOCK_KEYWORDS: &[&str] = &[
    "primary_key",
    "dimension",
    "measure",
    "join_one",
    "join_many",
    "join_cross",
    "where",
    "view",
    "rename",
    "accept",
    "except",
    "timezone",
    "declare",
    "query",
    "index",
];
pub(crate) const WORDS: &[&str] = &[
    "is",
    "extend",
    "include",
    "refine",
    "on",
    "with",
    "and",
    "or",
    "not",
    "true",
    "false",
    "null",
    "pick",
    "when",
    "else",
    "then",
    "for",
    "to",
    "in",
    "like",
    "desc",
    "asc",
    "ungrouped",
    "all",
    "exclude",
    "now",
    "from",
    "number",
    "string",
    "date",
    "timestamp",
    "boolean",
    "year",
    "quarter",
    "month",
    "week",
    "day",
    "hour",
    "minute",
    "second",
    "private",
    "public",
    "internal",
    "table",
    "sql",
    "duckdb",
    "bigquery",
    "postgres",
    "snowflake",
    "mysql",
    "trino",
    "presto",
    "motherduck",
    "by",
    "that",
    "this",
    "is_null",
];

/// The `on` or `with` condition of a join as tokens, for planners that read join keys. Never
/// serialized, and ignored when records are compared (a record read back from JSON has none).
#[derive(Debug, Clone, Default)]
pub struct JoinCondition {
    /// The tokens in order.
    pub tokens: Vec<String>,
    /// The condition follows `with` (the joined source's primary key), not `on`.
    pub with_key: bool,
}

impl PartialEq for JoinCondition {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for JoinCondition {}

/// A join of a source.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MalloyJoin {
    pub name: String,
    /// `one`, `many` or `cross`.
    pub kind: String,
    pub table: Option<String>,
    pub source: Option<String>,
    /// Columns read from the joined side.
    pub columns: Vec<String>,
    /// Every column the `on`/`with` condition reads, as written (`customer_id`, `c.id`), sorted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub on_columns: Vec<String>,
    /// The ancestor source that defines the join; `None` for the source's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited_from: Option<String>,
    /// The condition as tokens. Never serialized.
    #[serde(skip)]
    pub condition: JoinCondition,
}

/// One Malloy source.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MalloySource {
    pub name: String,
    /// The table inside `table('...')` (connection prefix removed), or the parent's.
    pub table: Option<String>,
    pub extends: Option<String>,
    pub primary_key: Option<String>,
    /// Physical columns backing `primary_key`; when `primary_key` references a synthetic
    /// `concat(...)` dimension on the source, this holds the unpacked column names in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub primary_key_columns: Vec<String>,
    /// Names its expressions use that it does not define (sorted, case-insensitively).
    pub columns: Vec<String>,
    pub joins: Vec<MalloyJoin>,
    /// What could not be read about this source.
    pub unknown: Vec<String>,
    pub defines: Vec<String>,
    /// Each `dimension:` and `measure:` definition, a source's own replacing an inherited one of
    /// the same name.
    #[serde(default)]
    pub fields: Vec<MalloyField>,
    /// The source's `where:` conditions as written, inherited ones first.
    #[serde(default)]
    pub filters: Vec<String>,
    /// The query of a source built from `conn.sql("...")` (or inherited from one), as written.
    /// Never serialized: a query may be confidential.
    #[serde(skip)]
    pub sql: Option<String>,
    /// The names of its `view:` (and older `query:`) definitions, inherited ones first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub views: Vec<String>,
}

/// One `dimension:` or `measure:` definition of a source.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MalloyField {
    /// `dimension` or `measure`.
    pub kind: String,
    pub name: String,
    /// The expression as written, on one line, comments removed.
    pub expression: String,
    pub line: usize,
    /// The ancestor source that defines the field; `None` for the source's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited_from: Option<String>,
}

/// The sources of a file and what could not be read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MalloySources {
    pub sources: Vec<MalloySource>,
    /// `(what, reason)`.
    pub unknown: Vec<(String, String)>,
    pub imports: Vec<String>,
    /// Source names listed in top-level `export { ... }` declarations.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exports: Vec<String>,
}

/// A token produced by [`lex_malloy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MalloyTokenKind {
    Word,
    /// A backticked identifier.
    Quoted,
    Str,
    Num,
    Punct,
    /// `@2024-01-01` and the like.
    At,
}

/// One token from the char-by-char Malloy lexer ([`lex_malloy`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MalloyToken {
    pub kind: MalloyTokenKind,
    pub text: String,
    pub line: usize,
}

impl MalloyToken {
    pub fn is(&self, text: &str) -> bool {
        matches!(self.kind, MalloyTokenKind::Punct | MalloyTokenKind::Word) && self.text == text
    }

    pub fn word(&self) -> bool {
        matches!(self.kind, MalloyTokenKind::Word | MalloyTokenKind::Quoted)
    }

    pub fn word_is(&self, text: &str) -> bool {
        self.kind == MalloyTokenKind::Word && self.text.eq_ignore_ascii_case(text)
    }

    /// How a reason may name the token: words and punctuation as written, never string contents.
    pub fn describe(&self) -> String {
        match self.kind {
            MalloyTokenKind::Str => "a string".into(),
            MalloyTokenKind::Num => "a number".into(),
            MalloyTokenKind::At => "a time literal".into(),
            _ => format!("`{}`", self.text.chars().take(40).collect::<String>()),
        }
    }
}

const PUNCT2: [&str; 8] = ["->", "::", "!=", ">=", "<=", "!~", "=>", "<>"];
const CONTINUES_AFTER: [&str; 29] = [
    ",", "=", "!=", "~", "!~", "|", "&", ">", "<", ">=", "<=", "+", "-", "*", "/", "%", "(", "and",
    "or", "not", "is", "when", "else", "pick", "?", "::", "on", "with", "->",
];
const CONTINUES_BEFORE: [&str; 27] = [
    "=", "!=", "~", "!~", "|", "&", ">", "<", ">=", "<=", "+", "-", "*", "/", "%", "and", "or",
    "when", "else", "pick", "?", "::", "{", ".", "on", "with", "->",
];

/// Whether the line break between `prev` and `next` continues an expression rather than ending
/// an item; each is the text of a word or punctuation token, `None` of anything else. Every
/// Malloy reader breaks lines with this one rule.
fn continues_line(prev: Option<&str>, next: Option<&str>) -> bool {
    let listed = |list: &[&str], text: Option<&str>| {
        text.is_some_and(|t| list.contains(&t.to_ascii_lowercase().as_str()))
    };
    listed(&CONTINUES_AFTER, prev) || listed(&CONTINUES_BEFORE, next)
}

/// Tokenize Malloy source text char-by-char, preserving strings (unescaped), backticked names,
/// numbers (with decimals and exponents), `@` time literals, and two-character punctuation.
pub fn lex_malloy(text: &str) -> Result<Vec<MalloyToken>, String> {
    lex_malloy_spans(text).map(|(tokens, _)| tokens)
}

/// [`lex_malloy`], with the bytes of `text` each token was read from, for a reader that keeps
/// part of the text as written.
pub fn lex_malloy_spans(text: &str) -> Result<(Vec<MalloyToken>, Vec<Range<usize>>), String> {
    scan(text, false)
}

/// The lexer. A comment, string or backticked name that never closes is an error, unless
/// `tolerant`: then its opening character is punctuation and reading goes on, for the source
/// reader, which keeps what came before.
fn scan(text: &str, tolerant: bool) -> Result<(Vec<MalloyToken>, Vec<Range<usize>>), String> {
    let chars: Vec<char> = text.chars().collect();
    let bytes: Vec<usize> = text
        .char_indices()
        .map(|(at, _)| at)
        .chain([text.len()])
        .collect();
    let mut out = Vec::new();
    let mut spans = Vec::new();
    let mut i = 0;
    let mut line = 1;
    while i < chars.len() {
        let mut from = i;
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '\n' {
            line += 1;
            i += 1;
        } else if c.is_whitespace() {
            i += 1;
        } else if (c == '/' && next == Some('/')) || (c == '-' && next == Some('-')) || c == '#' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            let close = (i + 2..chars.len().saturating_sub(1))
                .find(|&k| chars[k] == '*' && chars[k + 1] == '/');
            if let Some(k) = close {
                line += chars[i..k].iter().filter(|&&c| c == '\n').count();
                i = k + 2;
            } else if tolerant {
                out.push(punct(c.to_string(), line));
                i += 1;
            } else {
                return Err(format!("a comment opened on line {line} never closes"));
            }
        } else if matches!(c, '\'' | '"')
            || (matches!(c, 'r' | 'R') && matches!(next, Some('\'' | '"')))
        {
            // `r'...'` is the word `r` and a string that keeps its backslashes
            let raw = !matches!(c, '\'' | '"');
            if raw {
                out.push(MalloyToken {
                    kind: MalloyTokenKind::Word,
                    text: c.to_string(),
                    line,
                });
                spans.push(bytes[i]..bytes[i + 1]);
                i += 1;
                from = i;
            }
            match string_literal(&chars, i, raw) {
                Some((value, end)) => {
                    out.push(MalloyToken {
                        kind: MalloyTokenKind::Str,
                        text: value,
                        line,
                    });
                    line += chars[i..end].iter().filter(|&&c| c == '\n').count();
                    i = end;
                }
                None if tolerant => {
                    out.push(punct(chars[i].to_string(), line));
                    i += 1;
                }
                None => return Err(format!("a string opened on line {line} never closes")),
            }
        } else if c == '`' {
            let start = i + 1;
            let close = (start..chars.len())
                .find(|&k| matches!(chars[k], '`' | '\n'))
                .filter(|&k| chars[k] == '`');
            if let Some(j) = close {
                out.push(MalloyToken {
                    kind: MalloyTokenKind::Quoted,
                    text: chars[start..j].iter().collect(),
                    line,
                });
                i = j + 1;
            } else if tolerant {
                out.push(punct(c.to_string(), line));
                i += 1;
            } else {
                return Err(format!("a backticked name on line {line} never closes"));
            }
        } else if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            out.push(MalloyToken {
                kind: MalloyTokenKind::Word,
                text: chars[start..i].iter().collect(),
                line,
            });
        } else if c.is_ascii_digit() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            if i + 1 < chars.len() && chars[i] == '.' && chars[i + 1].is_ascii_digit() {
                i += 1;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if i < chars.len() && (chars[i] == 'e' || chars[i] == 'E') {
                let mut j = i + 1;
                if j < chars.len() && (chars[j] == '+' || chars[j] == '-') {
                    j += 1;
                }
                if j < chars.len() && chars[j].is_ascii_digit() {
                    while j < chars.len() && chars[j].is_ascii_digit() {
                        j += 1;
                    }
                    i = j;
                }
            }
            out.push(MalloyToken {
                kind: MalloyTokenKind::Num,
                text: chars[start..i].iter().collect(),
                line,
            });
        } else if c == '@' {
            let start = i;
            i += 1;
            while i < chars.len()
                && !chars[i].is_whitespace()
                && !matches!(chars[i], ')' | ',' | ';' | '|' | '}' | ']' | '(' | '{')
            {
                i += 1;
            }
            out.push(MalloyToken {
                kind: MalloyTokenKind::At,
                text: chars[start..i].iter().collect(),
                line,
            });
        } else {
            let two: String = chars[i..(i + 2).min(chars.len())].iter().collect();
            if PUNCT2.contains(&two.as_str()) {
                out.push(punct(two, line));
                i += 2;
            } else {
                out.push(punct(c.to_string(), line));
                i += 1;
            }
        }
        if out.len() > spans.len() {
            spans.push(bytes[from]..bytes[i]);
        }
    }
    Ok((out, spans))
}

fn punct(text: String, line: usize) -> MalloyToken {
    MalloyToken {
        kind: MalloyTokenKind::Punct,
        text,
        line,
    }
}

/// The string literal opening at `chars[at]`, single or triple quoted: its value and the index
/// past its end; `None` when it never closes. A `raw` string keeps its backslashes.
fn string_literal(chars: &[char], at: usize, raw: bool) -> Option<(String, usize)> {
    let quote = chars[at];
    let closes = |i: usize, len: usize| (i..i + len).all(|k| chars.get(k) == Some(&quote));
    let marks = if closes(at, 3) { 3 } else { 1 };
    let mut value = String::new();
    let mut i = at + marks;
    while i < chars.len() && (marks == 3 || chars[i] != '\n') {
        if closes(i, marks) {
            return Some((value, i + marks));
        }
        if chars[i] == '\\' && i + 1 < chars.len() {
            let escaped = chars[i + 1];
            if raw {
                value.push('\\');
                value.push(escaped);
            } else {
                value.push(match escaped {
                    'n' => '\n',
                    't' => '\t',
                    'r' => '\r',
                    other => other,
                });
            }
            i += 2;
        } else {
            value.push(chars[i]);
            i += 1;
        }
    }
    None
}

fn bracket_depths<T>(tokens: &[T], punct: impl Fn(&T) -> Option<&str>) -> Option<Vec<i32>> {
    let mut depth = 0;
    let mut out = Vec::with_capacity(tokens.len());
    for t in tokens {
        if matches!(punct(t), Some(")" | "]" | "}")) {
            depth -= 1;
            if depth < 0 {
                return None;
            }
        }
        out.push(depth);
        if matches!(punct(t), Some("(" | "[" | "{")) {
            depth += 1;
        }
    }
    (depth == 0).then_some(out)
}

/// Bracket depth before each token; `None` when brackets or braces do not balance.
pub fn brace_depths(tokens: &[MalloyToken]) -> Option<Vec<i32>> {
    bracket_depths(tokens, |t| {
        (t.kind == MalloyTokenKind::Punct).then_some(t.text.as_str())
    })
}

/// The index of the bracket closing the one at `open`.
pub fn find_closing(tokens: &[MalloyToken], open: usize) -> Option<usize> {
    let mut depth = 0;
    for (i, t) in tokens.iter().enumerate().skip(open) {
        if t.kind != MalloyTokenKind::Punct {
            continue;
        }
        match t.text.as_str() {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// Split a list at depth-0 commas and semicolons, and at line breaks that cannot continue an
/// expression.
pub fn split_malloy_items(tokens: &[MalloyToken]) -> Vec<Vec<MalloyToken>> {
    let depth = brace_depths(tokens).unwrap_or_else(|| vec![0; tokens.len()]);
    let mut items: Vec<Vec<MalloyToken>> = Vec::new();
    let mut current: Vec<MalloyToken> = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        if depth[i] == 0 && (t.is(",") || t.is(";")) {
            if !current.is_empty() {
                items.push(std::mem::take(&mut current));
            }
            continue;
        }
        if depth[i] == 0 && !current.is_empty() {
            let prev = &tokens[i - 1];
            let text = |t: &'_ MalloyToken| {
                matches!(t.kind, MalloyTokenKind::Punct | MalloyTokenKind::Word)
                    .then(|| t.text.clone())
            };
            let breaks =
                t.line > prev.line && !continues_line(text(prev).as_deref(), text(t).as_deref());
            if breaks {
                items.push(std::mem::take(&mut current));
            }
        }
        current.push(t.clone());
    }
    if !current.is_empty() {
        items.push(current);
    }
    items
}

/// Split a block body at depth-0 `keyword:` marks (not `::`): `(keyword, body)` in order, and
/// whatever precedes the first mark under an empty keyword.
pub fn split_malloy_properties(tokens: &[MalloyToken]) -> Vec<(String, Vec<MalloyToken>)> {
    let depth = brace_depths(tokens).unwrap_or_else(|| vec![0; tokens.len()]);
    let marks: Vec<usize> = (0..tokens.len())
        .filter(|&i| {
            depth[i] == 0
                && tokens[i].kind == MalloyTokenKind::Word
                && tokens.get(i + 1).is_some_and(|n| n.is(":"))
                && !(i > 0 && tokens[i - 1].is("."))
        })
        .collect();
    let mut out = Vec::new();
    let first = marks.first().copied().unwrap_or(tokens.len());
    if first > 0 {
        let lead: Vec<MalloyToken> = tokens[..first]
            .iter()
            .filter(|t| !t.is(";"))
            .cloned()
            .collect();
        if !lead.is_empty() {
            out.push((String::new(), lead));
        }
    }
    for (n, &m) in marks.iter().enumerate() {
        let end = marks.get(n + 1).copied().unwrap_or(tokens.len());
        out.push((
            tokens[m].text.to_ascii_lowercase(),
            tokens[(m + 2).min(end)..end].to_vec(),
        ));
    }
    out
}

/// Whether token `i` names a definition (`name is ...`). `x.name` is a path, and `name is null` /
/// `name is not null` is a null test inside an expression, so neither starts a field; `name is
/// null::type` defines a typed null. Every Malloy reader splits fields with this one rule.
fn names_field<T>(
    tokens: &[T],
    i: usize,
    word: impl Fn(&T) -> Option<&str>,
    is_punct: impl Fn(&T, &str) -> bool,
) -> bool {
    let word_at = |k: usize, text: &str| {
        tokens
            .get(k)
            .and_then(&word)
            .is_some_and(|w| w.eq_ignore_ascii_case(text))
    };
    let null_test = (word_at(i + 2, "not") && word_at(i + 3, "null"))
        || (word_at(i + 2, "null")
            && !tokens
                .get(i + 3)
                .is_some_and(|t| is_punct(t, "::") || is_punct(t, ":")));
    tokens.get(i).and_then(&word).is_some()
        && word_at(i + 1, "is")
        && !null_test
        && !(i > 0 && is_punct(&tokens[i - 1], "."))
}

/// Whether token `i` starts a field definition: `name is ...`, but not `x.name is ...` nor the
/// null tests `name is null` and `name is not null`.
pub fn starts_malloy_field(tokens: &[MalloyToken], i: usize) -> bool {
    names_field(
        tokens,
        i,
        |t| t.word().then_some(t.text.as_str()),
        |t, p| t.is(p),
    )
}

/// [`starts_malloy_field`] over the tokens of the source reader.
pub(crate) fn starts_field(tokens: &[Token], i: usize) -> bool {
    names_field(
        tokens,
        i,
        |t| (t.kind == "word").then_some(t.text.as_str()),
        |t, p| t.is(p),
    )
}

/// `name is rest` or `rest`.
pub fn parse_named_entry(item: &[MalloyToken]) -> (Option<String>, &[MalloyToken]) {
    if starts_malloy_field(item, 0) {
        (Some(item[0].text.clone()), &item[2..])
    } else {
        (None, item)
    }
}

fn find_statement_starts<T>(
    tokens: &[T],
    depths: &[i32],
    as_word: impl Fn(&T) -> Option<&str>,
    is_punct: impl Fn(&T, &str) -> bool,
) -> Vec<usize> {
    (0..tokens.len())
        .filter(|&i| {
            let Some(word) = as_word(&tokens[i]) else {
                return false;
            };
            depths[i] == 0
                && STATEMENTS.contains(&word)
                && (word == "import"
                    || (word == "export" && tokens.get(i + 1).is_some_and(|n| is_punct(n, "{")))
                    || tokens.get(i + 1).is_some_and(|n| is_punct(n, ":")))
                && !(i > 0 && is_punct(&tokens[i - 1], "."))
        })
        .collect()
}

/// Top-level statements: `(keyword, line, tokens after the colon)`.
pub fn parse_malloy_statements(
    tokens: &[MalloyToken],
) -> Result<Vec<(String, usize, Vec<MalloyToken>)>, String> {
    let depth = brace_depths(tokens).ok_or("brackets or braces that do not balance")?;
    let starts = find_statement_starts(
        tokens,
        &depth,
        |t| (t.kind == MalloyTokenKind::Word).then_some(t.text.as_str()),
        |t, s| t.is(s),
    );
    Ok(starts
        .iter()
        .enumerate()
        .map(|(n, &s)| {
            let end = starts.get(n + 1).copied().unwrap_or(tokens.len());
            let skip = if matches!(tokens[s].text.as_str(), "import" | "export") {
                1
            } else {
                2
            };
            (
                tokens[s].text.clone(),
                tokens[s].line,
                tokens[(s + skip).min(end)..end]
                    .iter()
                    .filter(|t| !t.is(";"))
                    .cloned()
                    .collect(),
            )
        })
        .collect())
}

/// Remove a leading connection prefix from a Malloy `table('conn:dataset.table')` path.
pub fn strip_table_prefix(path: &str) -> Option<String> {
    let trimmed = path.trim();
    let stripped = trimmed.rsplit(':').next().unwrap_or(trimmed).trim();
    (!stripped.is_empty()).then(|| stripped.to_string())
}

/// Depth-first topological order over an import graph (imports before importers).
/// Back-edges into the active path are returned as `(importer, imported)` pairs to cut.
pub fn import_order(
    roots: impl IntoIterator<Item = String>,
    deps: impl Fn(&str) -> Vec<String>,
) -> (Vec<String>, BTreeSet<(String, String)>) {
    fn visit(
        name: &str,
        deps: &impl Fn(&str) -> Vec<String>,
        order: &mut Vec<String>,
        done: &mut BTreeSet<String>,
        visiting: &mut BTreeSet<String>,
        cut: &mut BTreeSet<(String, String)>,
    ) {
        if done.contains(name) || visiting.contains(name) {
            return;
        }
        visiting.insert(name.to_string());
        for target in deps(name) {
            if visiting.contains(&target) {
                cut.insert((name.to_string(), target));
            } else {
                visit(&target, deps, order, done, visiting, cut);
            }
        }
        visiting.remove(name);
        done.insert(name.to_string());
        order.push(name.to_string());
    }
    let mut order = Vec::new();
    let mut done = BTreeSet::new();
    let mut visiting = BTreeSet::new();
    let mut cut = BTreeSet::new();
    for root in roots {
        visit(&root, &deps, &mut order, &mut done, &mut visiting, &mut cut);
    }
    (order, cut)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Token {
    pub(crate) kind: &'static str,
    pub(crate) text: String,
    pub(crate) line: usize,
    /// Where the token sits in the file's text, so a definition can be quoted as written.
    pub(crate) start: usize,
    pub(crate) end: usize,
}

impl Token {
    pub(crate) fn is(&self, text: &str) -> bool {
        (self.kind == "punct" || self.kind == "word") && self.text == text
    }
}

/// [`lex_malloy`]'s tokens as the source reader takes them: punctuation one character at a time,
/// strings as written between their quotes, numbers and time literals under kinds of their own.
/// A comment or string that never closes is reported in `unknown`, and the rest is not read.
pub(crate) fn tokens(text: &str, unknown: &mut Vec<(String, String)>) -> Vec<Token> {
    let (lexed, spans) = scan(text, true).unwrap_or_default();
    let mut found = Vec::new();
    for (t, span) in lexed.into_iter().zip(spans) {
        let written = &text[span.clone()];
        let line = t.line;
        let mut push = |kind, text: String, start, end| {
            found.push(Token {
                kind,
                text,
                line,
                start,
                end,
            })
        };
        match t.kind {
            MalloyTokenKind::Punct => {
                let never_closes = if t.text == "'" || t.text == "\"" {
                    Some("string")
                } else if t.text == "/" && text[span.start..].starts_with("/*") {
                    Some("comment")
                } else {
                    None
                };
                if let Some(what) = never_closes {
                    unknown.push((
                        format!("line {line}"),
                        format!("a {what} that never closes; the rest of the file was not read"),
                    ));
                    break;
                }
                for (at, c) in written.char_indices() {
                    let start = span.start + at;
                    push("punct", c.to_string(), start, start + c.len_utf8());
                }
            }
            MalloyTokenKind::Str => {
                let marks = match written.get(..3) {
                    Some("'''" | "\"\"\"") => 3,
                    _ => 1,
                };
                let inside = written[marks..written.len() - marks].to_string();
                push("string", inside, span.start, span.end);
            }
            MalloyTokenKind::Word | MalloyTokenKind::Quoted => {
                push("word", t.text, span.start, span.end)
            }
            MalloyTokenKind::Num => push("number", t.text, span.start, span.end),
            MalloyTokenKind::At => push("time", t.text, span.start, span.end),
        }
    }
    found
}

pub(crate) fn depths(tokens: &[Token]) -> Option<Vec<i32>> {
    bracket_depths(tokens, |t| (t.kind == "punct").then_some(t.text.as_str()))
}

pub(crate) fn statement_starts(tokens: &[Token], depths: &[i32]) -> Vec<usize> {
    find_statement_starts(
        tokens,
        depths,
        |t| (t.kind == "word").then_some(t.text.as_str()),
        |t, s| t.is(s),
    )
}

pub(crate) fn source_head_and_brace(tokens: &[Token]) -> (Vec<Token>, Option<usize>) {
    let depth = depths(tokens).unwrap_or_else(|| vec![0; tokens.len()]);
    let brace = (0..tokens.len()).find(|&i| depth[i] == 0 && tokens[i].is("{"));
    let head = tokens[2..brace.unwrap_or(tokens.len())]
        .iter()
        .filter(|t| {
            !(t.kind == "word" && ["extend", "include", "refine"].contains(&t.text.as_str()))
                && !t.is("+")
        })
        .cloned()
        .collect();
    (head, brace)
}

pub(crate) fn block_inner(block: &[Token]) -> &[Token] {
    if block.len() >= 2 && block.last().is_some_and(|t| t.is("}")) {
        &block[1..block.len() - 1]
    } else {
        &block[1.min(block.len())..]
    }
}

pub(crate) fn block_starts(inner: &[Token], depths: &[i32]) -> Vec<usize> {
    (0..inner.len())
        .filter(|&i| {
            depths[i] == 0
                && inner[i].kind == "word"
                && BLOCK_KEYWORDS.contains(&inner[i].text.as_str())
                && inner.get(i + 1).is_some_and(|n| n.is(":"))
        })
        .collect()
}

#[derive(Debug, Clone, Default)]
struct Raw {
    table: Option<String>,
    extends: Option<String>,
    primary_key: Option<String>,
    columns: BTreeSet<String>,
    joins: Vec<MalloyJoin>,
    defined: BTreeSet<String>,
    self_read: BTreeSet<String>,
    unknown: Vec<String>,
    fields: Vec<MalloyField>,
    filters: Vec<String>,
    sql: Option<String>,
    views: Vec<String>,
}

/// The sources of one Malloy text. `known` holds sources of other files this one may extend.
pub fn read_malloy(text: &str, known: &BTreeMap<String, MalloySource>) -> MalloySources {
    let mut result = MalloySources::default();
    let tokens = tokens(text, &mut result.unknown);
    let Some(depth) = depths(&tokens) else {
        result.unknown.push((
            "file".into(),
            "brackets or braces that do not balance; its sources were not read".into(),
        ));
        return result;
    };
    let starts = statement_starts(&tokens, &depth);
    let mut raw: BTreeMap<String, Raw> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    for (n, &start) in starts.iter().enumerate() {
        let end = starts.get(n + 1).copied().unwrap_or(tokens.len());
        let statement = &tokens[start..end];
        let keyword = statement[0].text.as_str();
        if keyword == "import" {
            result.imports.extend(
                statement
                    .iter()
                    .filter(|t| t.kind == "string")
                    .map(|t| t.text.clone()),
            );
        } else if keyword == "export" {
            for exported in parse_export_names(&statement[1.min(statement.len())..]) {
                if !result.exports.contains(&exported) {
                    result.exports.push(exported);
                }
            }
        } else if keyword == "source" || keyword == "explore" {
            read_source(
                &statement[2.min(statement.len())..],
                statement[0].line,
                &mut raw,
                &mut order,
                &mut result,
                text,
            );
        } else {
            // Only flag inline table(...) when it appears in the statement base head,
            // not inside an `extend { join_one: ... is table(...) }` block.
            let body = &statement[2.min(statement.len())..];
            let head_end = body
                .iter()
                .position(|t| t.is("{") || t.is("->"))
                .unwrap_or(body.len());
            if body[..head_end]
                .windows(2)
                .any(|w| w[0].is("table") && w[1].is("("))
            {
                result.unknown.push((
                    format!("line {}", statement[0].line),
                    format!("a {keyword}: over an inline table() is not analysed"),
                ));
            }
        }
    }
    let mut done: BTreeMap<String, MalloySource> = BTreeMap::new();
    for name in &order {
        resolve(
            name,
            &raw,
            known,
            &mut done,
            &mut result.unknown,
            &BTreeSet::new(),
        );
    }
    result.sources = order.iter().filter_map(|n| done.get(n).cloned()).collect();
    result
}

/// Joins declared inside `run: <source> extend { ... }` blocks of `text`.
///
/// Returns `(source_name, run_line, join)` in source order.
pub fn read_run_joins(text: &str) -> Vec<(String, usize, MalloyJoin)> {
    let mut ignored_unknown = Vec::new();
    let toks = tokens(text, &mut ignored_unknown);
    let Some(depth) = depths(&toks) else {
        return Vec::new();
    };
    let starts = statement_starts(&toks, &depth);
    let mut out = Vec::new();
    for (n, &start) in starts.iter().enumerate() {
        let end = starts.get(n + 1).copied().unwrap_or(toks.len());
        let statement = &toks[start..end];
        if statement[0].text != "run" {
            continue;
        }
        let body = &statement[2.min(statement.len())..];
        if body.len() < 4 || body[0].kind != "word" || !body[1].is("extend") || !body[2].is("{") {
            continue;
        }
        let Some(rel_depths) = depths(&body[2..]) else {
            continue;
        };
        let Some(rel_close) = rel_depths.iter().enumerate().find_map(|(i, &d)| {
            if d == 0 && body[2 + i].is("}") {
                Some(i)
            } else {
                None
            }
        }) else {
            continue;
        };
        let block = &body[2..=2 + rel_close];
        let mut entry = Raw::default();
        read_block(&mut entry, block, text);
        let source = body[0].text.clone();
        let line = statement[0].line;
        for join in entry.joins {
            out.push((source.clone(), line, join));
        }
    }
    out
}

pub(crate) fn base(head: &[Token]) -> (&'static str, String) {
    for (i, t) in head.iter().enumerate() {
        if t.is("table") && head.get(i + 1).is_some_and(|n| n.is("(")) {
            if let Some(path) = head.get(i + 2).filter(|p| p.kind == "string") {
                if let Some(table) = strip_table_prefix(&path.text) {
                    return ("table", table);
                }
            }
        }
    }
    let words: Vec<&str> = head
        .iter()
        .filter(|t| t.kind == "word")
        .map(|t| t.text.as_str())
        .collect();
    if head
        .iter()
        .any(|t| t.is("sql") || t.is("from") || t.is("-") || t.is(">"))
    {
        return (
            "unknown",
            "a source built from sql(...) or a query: the tables it reads are not extracted".into(),
        );
    }
    if !head.is_empty() && head.iter().all(|t| t.kind == "word" || t.is(".")) && !words.is_empty() {
        return ("source", words.join("."));
    }
    (
        "unknown",
        "a source whose definition the reader does not recognise".into(),
    )
}

/// The query of a head that is only `conn.sql("...")` (or `sql("...")`).
fn sql_text(head: &[Token]) -> Option<String> {
    let i = head.iter().position(|t| t.is("sql"))?;
    let call = head.get(i + 1..)?;
    let leading_ok =
        head[..i].iter().all(|t| t.kind == "word" || t.is(".")) && (i == 0 || head[i - 1].is("."));
    match call {
        [open, text, close]
            if leading_ok && open.is("(") && text.kind == "string" && close.is(")") =>
        {
            Some(text.text.clone())
        }
        _ => None,
    }
}

fn read_source(
    tokens: &[Token],
    line: usize,
    raw: &mut BTreeMap<String, Raw>,
    order: &mut Vec<String>,
    result: &mut MalloySources,
    source: &str,
) {
    if tokens.len() < 3 || tokens[0].kind != "word" || !tokens[1].is("is") {
        result.unknown.push((
            format!("line {line}"),
            "a source statement that is not `name is ...`".into(),
        ));
        return;
    }
    let name = tokens[0].text.clone();
    let (head, brace) = source_head_and_brace(tokens);
    let mut entry = Raw {
        sql: sql_text(&head),
        ..Raw::default()
    };
    match base(&head) {
        ("table", path) => entry.table = Some(path),
        ("source", parent) => entry.extends = Some(parent),
        (_, reason) => {
            entry.unknown.push(reason.clone());
            result.unknown.push((name.clone(), reason));
        }
    }
    if let Some(b) = brace {
        read_block(&mut entry, &tokens[b..], source);
    }
    let include = tokens[2..brace.unwrap_or(tokens.len())]
        .iter()
        .any(|t| t.is("include"));
    if include && !entry.unknown.iter().any(|r| r == RESHAPED) {
        entry.unknown.push(RESHAPED.to_string());
    }
    if raw.contains_key(&name) {
        result.unknown.push((
            name.clone(),
            "defined twice in the file; the later definition was used".into(),
        ));
    } else {
        order.push(name.clone());
    }
    raw.insert(name, entry);
}

pub(crate) fn starts_line(tokens: &[Token], i: usize) -> bool {
    if i == 0 {
        return true;
    }
    let text = |t: &'_ Token| matches!(t.kind, "punct" | "word").then(|| t.text.clone());
    let (prev, next) = (&tokens[i - 1], &tokens[i]);
    next.line != prev.line && !continues_line(text(prev).as_deref(), text(next).as_deref())
}

pub(crate) fn split(keyword: &str, body: &[Token]) -> Vec<(Option<String>, Vec<Token>)> {
    split_with_boundary(keyword, body, false)
}

pub(crate) fn split_with_boundary(
    keyword: &str,
    body: &[Token],
    require_boundary: bool,
) -> Vec<(Option<String>, Vec<Token>)> {
    let check_boundary = require_boundary && !keyword.starts_with("join_");
    let depth = depths(body).unwrap_or_else(|| vec![0; body.len()]);
    let mut marks: Vec<usize> = (0..body.len())
        .filter(|&i| {
            depth[i] == 0
                && starts_field(body, i)
                && (!check_boundary || i == 0 || body[i - 1].is(",") || starts_line(body, i))
        })
        .collect();
    if marks.is_empty() && keyword.starts_with("join_") {
        marks = (0..body.len())
            .filter(|&i| {
                depth[i] == 0 && body[i].kind == "word" && (i == 0 || starts_line(body, i))
            })
            .collect();
        if !marks.is_empty() {
            return marks
                .iter()
                .enumerate()
                .map(|(k, &m)| {
                    (
                        Some(body[m].text.clone()),
                        body[m + 1..marks.get(k + 1).copied().unwrap_or(body.len())].to_vec(),
                    )
                })
                .collect();
        }
    }
    if marks.is_empty() {
        return vec![(None, body.to_vec())];
    }
    marks
        .iter()
        .enumerate()
        .map(|(k, &m)| {
            let end = marks.get(k + 1).copied().unwrap_or(body.len());
            (
                Some(body[m].text.clone()),
                body[(m + 2).min(end)..end].to_vec(),
            )
        })
        .collect()
}

pub(crate) fn references(tokens: &[Token]) -> Vec<String> {
    let mut found = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        if t.kind != "word" || WORDS.contains(&t.text.to_lowercase().as_str()) {
            continue;
        }
        let before = i.checked_sub(1).map(|j| &tokens[j]);
        let after = tokens.get(i + 1);
        if before.is_some_and(|b| b.is(".")) {
            continue;
        }
        if before.is_some_and(|b| b.is(":")) && i >= 2 && tokens[i - 2].is(":") {
            continue;
        }
        if after.is_some_and(|a| a.is("(")) || starts_field(tokens, i) {
            continue;
        }
        if after.is_some_and(|a| a.is(":")) && !tokens.get(i + 2).is_some_and(|n| n.is(":")) {
            continue;
        }
        found.push(t.text.clone());
    }
    found
}

fn read_join(entry: &mut Raw, keyword: &str, name: Option<&str>, rhs: &[Token]) -> MalloyJoin {
    let mut join = MalloyJoin {
        name: name.unwrap_or("").to_string(),
        kind: keyword.trim_start_matches("join_").to_string(),
        ..MalloyJoin::default()
    };
    let cut = rhs
        .iter()
        .position(|t| t.is("on") || t.is("with"))
        .unwrap_or(rhs.len());
    let (head, condition) = (
        &rhs[..cut],
        if cut < rhs.len() {
            &rhs[cut + 1..]
        } else {
            &[][..]
        },
    );
    let (kind, value) = if head.is_empty() {
        ("source", name.unwrap_or("").to_string())
    } else {
        base(head)
    };
    match kind {
        "table" => join.table = Some(value),
        "source" => join.source = Some(value),
        _ => entry.unknown.push(value),
    }
    let mut joined = BTreeSet::new();
    for (i, t) in condition.iter().enumerate() {
        if let Some(n) = name {
            if t.kind == "word" && t.text == n && condition.get(i + 1).is_some_and(|d| d.is(".")) {
                if let Some(c) = condition.get(i + 2).filter(|c| c.kind == "word") {
                    joined.insert(c.text.clone());
                }
            }
        }
    }
    join.columns = joined.into_iter().collect();
    join.on_columns = condition_paths(condition);
    // a string keeps its quotes, so that no reader takes it for a column
    join.condition.tokens = condition
        .iter()
        .map(|t| match t.kind {
            "string" => format!("'{}'", t.text),
            _ => t.text.clone(),
        })
        .collect();
    join.condition.with_key = cut < rhs.len() && rhs[cut].is("with");
    for w in references(condition) {
        if Some(w.as_str()) != name {
            entry.columns.insert(w);
        }
    }
    join
}

/// Every column path a join condition reads, as written (`customer_id`, `c.id`), sorted and
/// without repeats: names and dotted names that are not keywords, function calls or method calls.
fn condition_paths(condition: &[Token]) -> Vec<String> {
    let mut found = BTreeSet::new();
    let mut i = 0;
    while i < condition.len() {
        let t = &condition[i];
        let after_dot = i > 0 && condition[i - 1].is(".");
        if t.kind != "word" || after_dot {
            i += 1;
            continue;
        }
        let mut parts = vec![t.text.clone()];
        let mut j = i + 1;
        while j + 1 < condition.len() && condition[j].is(".") && condition[j + 1].kind == "word" {
            parts.push(condition[j + 1].text.clone());
            j += 2;
        }
        // `amount.sum()`: the last part is a method, not a column
        if condition.get(j).is_some_and(|n| n.is("(")) {
            parts.pop();
        }
        let keyword = parts.len() == 1 && WORDS.contains(&parts[0].to_lowercase().as_str());
        if !parts.is_empty() && !keyword {
            found.insert(parts.join("."));
        }
        i = j;
    }
    found.into_iter().collect()
}

/// The text between two offsets on one line: comments gone, runs of white space one space, a
/// trailing separator dropped.
fn written(source: &str, start: usize, stop: usize) -> String {
    let piece = source.get(start..stop.min(source.len())).unwrap_or("");
    let (_, spans) = scan(piece, true).unwrap_or_default();
    let mut out = String::new();
    let mut end = 0;
    for span in spans {
        if span.start > end && !out.is_empty() {
            out.push(' ');
        }
        end = span.end;
        out.push_str(&piece[span]);
    }
    out.trim().trim_end_matches([',', ';']).trim().to_string()
}

/// Each `dimension:` and `measure:` definition and each `where:` filter of a block, as written.
fn record_texts(
    entry: &mut Raw,
    keyword: &str,
    colon: &Token,
    body: &[Token],
    stop: usize,
    source: &str,
) {
    if keyword == "where" {
        let text = written(source, colon.end, stop);
        if !text.is_empty() {
            entry.filters.push(text);
        }
        return;
    }
    if keyword != "dimension" && keyword != "measure" {
        return;
    }
    let depth = depths(body).unwrap_or_else(|| vec![0; body.len()]);
    let marks: Vec<usize> = (0..body.len())
        .filter(|&i| depth[i] == 0 && starts_field(body, i))
        .collect();
    if body.first().is_some_and(|t| t.kind == "word") && marks.first() != Some(&0) {
        entry
            .unknown
            .push(format!("a `{keyword}:` entry without a name was not read"));
    }
    for (k, &m) in marks.iter().enumerate() {
        let end = marks.get(k + 1).map(|&n| body[n].start).unwrap_or(stop);
        entry.fields.push(MalloyField {
            kind: keyword.to_string(),
            name: body[m].text.clone(),
            expression: written(source, body[m + 1].end, end),
            line: body[m].line,
            inherited_from: None,
        });
    }
}

fn read_block(entry: &mut Raw, block: &[Token], source: &str) {
    let inner = block_inner(block);
    let depth = depths(inner).unwrap_or_else(|| vec![0; inner.len()]);
    let starts = block_starts(inner, &depth);
    let reshapes = starts
        .iter()
        .any(|&i| ["rename", "accept", "except"].contains(&inner[i].text.as_str()));
    if reshapes && !entry.unknown.iter().any(|r| r == RESHAPED) {
        entry.unknown.push(RESHAPED.to_string());
    }
    if !source.is_empty() {
        let block_end = match block.last() {
            Some(t) if t.is("}") => t.start,
            _ => source.len(),
        };
        for (n, &s) in starts.iter().enumerate() {
            let next = starts.get(n + 1).copied();
            let stop = next.map(|i| inner[i].start).unwrap_or(block_end);
            let body_end = next.unwrap_or(inner.len());
            let keyword = inner[s].text.clone();
            let colon = inner[s + 1].clone();
            let body: Vec<Token> = inner[(s + 2).min(body_end)..body_end].to_vec();
            record_texts(entry, &keyword, &colon, &body, stop, source);
        }
    }
    let mut definitions: Vec<(String, Option<String>, Vec<Token>)> = Vec::new();
    for (n, &s) in starts.iter().enumerate() {
        let end = starts.get(n + 1).copied().unwrap_or(inner.len());
        let keyword = inner[s].text.clone();
        for (name, rhs) in split(&keyword, &inner[(s + 2).min(end)..end]) {
            if let Some(n) = &name {
                if ![
                    "join_one",
                    "join_many",
                    "join_cross",
                    "where",
                    "primary_key",
                ]
                .contains(&keyword.as_str())
                {
                    entry.defined.insert(n.clone());
                }
            }
            definitions.push((keyword.clone(), name, rhs));
        }
    }
    let mut joins: Vec<MalloyJoin> = Vec::new();
    for (keyword, name, rhs) in &definitions {
        if keyword == "primary_key" {
            if let Some(first) = rhs.iter().find(|t| t.kind == "word") {
                entry.primary_key = Some(first.text.clone());
                entry.columns.insert(first.text.clone());
            }
        } else if keyword.starts_with("join_") {
            joins.push(read_join(entry, keyword, name.as_deref(), rhs));
        } else {
            if let ("view" | "query", Some(n)) = (keyword.as_str(), name) {
                entry.views.push(n.clone());
            }
            let words = references(rhs);
            if let Some(n) = name {
                if words.contains(n) {
                    entry.self_read.insert(n.clone());
                }
            }
            entry.columns.extend(words);
        }
    }
    entry.joins.extend(joins);
    for (keyword, name, _) in &definitions {
        if let (true, Some(n)) = (keyword.starts_with("join_"), name) {
            entry.defined.insert(n.clone());
        }
    }
    let defined = entry.defined.clone();
    let self_read = entry.self_read.clone();
    entry
        .columns
        .retain(|c| !defined.contains(c) || self_read.contains(c));
}

fn resolve(
    name: &str,
    raw: &BTreeMap<String, Raw>,
    known: &BTreeMap<String, MalloySource>,
    done: &mut BTreeMap<String, MalloySource>,
    unknown: &mut Vec<(String, String)>,
    trail: &BTreeSet<String>,
) -> MalloySource {
    if let Some(found) = done.get(name) {
        return found.clone();
    }
    let entry = &raw[name];
    let mut columns: BTreeSet<String> = entry.columns.clone();
    let mut defines: BTreeSet<String> = entry.defined.clone();
    let mut joins = entry.joins.clone();
    let mut table = entry.table.clone();
    let mut primary = entry.primary_key.clone();
    let mut reasons = entry.unknown.clone();
    let mut fields = entry.fields.clone();
    let mut filters = entry.filters.clone();
    let mut sql = entry.sql.clone();
    let mut views = entry.views.clone();
    if let Some(parent_name) = &entry.extends {
        let mut next_trail = trail.clone();
        next_trail.insert(name.to_string());
        let too_deep = trail.len() >= MAX_CHAIN;
        let parent =
            if raw.contains_key(parent_name) && !trail.contains(parent_name) && parent_name != name
            {
                (!too_deep).then(|| resolve(parent_name, raw, known, done, unknown, &next_trail))
            } else {
                known.get(parent_name).cloned()
            };
        match parent {
            None => {
                let reason = if too_deep && raw.contains_key(parent_name) {
                    format!(
                        "extends {parent_name} through a chain of more than {MAX_CHAIN} sources; not followed"
                    )
                } else if raw.contains_key(parent_name) {
                    format!("extends {parent_name} in a cycle")
                } else {
                    format!("extends {parent_name}, which is not defined in the file")
                };
                unknown.push((name.to_string(), reason.clone()));
                reasons.push(reason);
            }
            Some(parent) => {
                if table.is_none() {
                    table = parent.table.clone();
                    if sql.is_none() {
                        sql = parent.sql.clone();
                    }
                }
                if primary.is_none() {
                    primary = parent.primary_key.clone();
                }
                let inherited: BTreeSet<String> = parent.defines.iter().cloned().collect();
                columns.retain(|c| !inherited.contains(c) || entry.self_read.contains(c));
                columns.extend(parent.columns.iter().cloned());
                defines.extend(inherited);
                let mut all: Vec<MalloyJoin> = parent
                    .joins
                    .iter()
                    .cloned()
                    .map(|mut j| {
                        j.inherited_from.get_or_insert_with(|| parent_name.clone());
                        j
                    })
                    .collect();
                all.extend(joins);
                joins = all;
                let own: BTreeSet<String> = fields.iter().map(|f| f.name.clone()).collect();
                let mut inherited_fields: Vec<MalloyField> = parent
                    .fields
                    .iter()
                    .filter(|f| !own.contains(&f.name))
                    .cloned()
                    .map(|mut f| {
                        f.inherited_from.get_or_insert_with(|| parent_name.clone());
                        f
                    })
                    .collect();
                inherited_fields.extend(fields);
                fields = inherited_fields;
                let mut inherited_filters = parent.filters.clone();
                inherited_filters.extend(filters);
                filters = inherited_filters;
                let mut inherited_views = parent.views.clone();
                inherited_views.extend(views);
                views = inherited_views;
                if parent.table.is_none() {
                    reasons.push(format!("the table of {parent_name} is unknown"));
                }
                if parent.unknown.iter().any(|r| r == RESHAPED)
                    && !reasons.iter().any(|r| r == RESHAPED)
                {
                    reasons.push(RESHAPED.to_string());
                }
            }
        }
    }
    let mut out_joins = Vec::new();
    for mut join in joins {
        if let Some(target) = join.source.clone() {
            let followed = raw.contains_key(&target) && target != name && !trail.contains(&target);
            if followed && trail.len() >= MAX_CHAIN {
                if join.table.is_none() {
                    unknown.push((
                        name.to_string(),
                        format!(
                            "joins {target} through a chain of more than {MAX_CHAIN} sources, so its table is unknown"
                        ),
                    ));
                }
            } else if followed {
                let mut next_trail = trail.clone();
                next_trail.insert(name.to_string());
                let other = resolve(&target, raw, known, done, unknown, &next_trail);
                if join.table.is_none() {
                    join.table = other.table.clone();
                }
            } else if raw.contains_key(&target) && trail.contains(&target) {
                // sources that join each other: the table it names itself
                if join.table.is_none() {
                    join.table = raw[&target].table.clone();
                }
            } else if let Some(other) = known.get(&target) {
                if join.table.is_none() {
                    join.table = other.table.clone();
                }
            } else if join.table.is_none() {
                unknown.push((
                    name.to_string(),
                    format!(
                        "joins {target}, which is not defined in the file, so its table is unknown"
                    ),
                ));
            }
        }
        out_joins.push(join);
    }
    let mut columns: Vec<String> = columns.into_iter().collect();
    columns.sort_by_key(|c| c.to_lowercase());
    let primary_key_columns = resolve_primary_key_columns(primary.as_deref(), &fields);
    let source = MalloySource {
        name: name.to_string(),
        table,
        extends: entry.extends.clone(),
        primary_key: primary,
        primary_key_columns,
        columns,
        joins: out_joins,
        unknown: reasons,
        defines: defines.into_iter().collect(),
        fields,
        filters,
        sql,
        views,
    };
    done.insert(name.to_string(), source.clone());
    source
}

/// Extract exported source names from the tokens following a top-level `export` keyword
/// (e.g. `export { orders, customers }`).
pub(crate) fn parse_export_names(tokens: &[Token]) -> Vec<String> {
    if !tokens.first().is_some_and(|t| t.is("{")) {
        return Vec::new();
    }
    let inner = block_inner(tokens);
    let mut out = Vec::new();
    let mut item: Vec<&Token> = Vec::new();
    let flush = |item: &mut Vec<&Token>, out: &mut Vec<String>| {
        if item.is_empty() {
            return;
        }
        let chosen = if item.len() == 1 && item[0].kind == "word" {
            Some(item[0].text.clone())
        } else if item.len() == 3
            && item[0].kind == "word"
            && item[1].text.eq_ignore_ascii_case("as")
            && item[2].kind == "word"
        {
            Some(item[2].text.clone())
        } else {
            None
        };
        if let Some(name) = chosen {
            if !out.contains(&name) {
                out.push(name);
            }
        }
        item.clear();
    };
    for t in inner {
        if t.is(",") || t.is(";") {
            flush(&mut item, &mut out);
        } else if t.is("}") {
            break;
        } else {
            item.push(t);
        }
    }
    flush(&mut item, &mut out);
    out
}

/// Top-level `export { ... }` names declared in `text`.
pub fn read_exports(text: &str) -> Vec<String> {
    let mut ignored = Vec::new();
    let toks = tokens(text, &mut ignored);
    let Some(depth) = depths(&toks) else {
        return Vec::new();
    };
    let starts = statement_starts(&toks, &depth);
    let mut out = Vec::new();
    for (n, &start) in starts.iter().enumerate() {
        let end = starts.get(n + 1).copied().unwrap_or(toks.len());
        let statement = &toks[start..end];
        if statement[0].text == "export" {
            for name in parse_export_names(&statement[1.min(statement.len())..]) {
                if !out.contains(&name) {
                    out.push(name);
                }
            }
        }
    }
    out
}

/// If `expr` is a `concat(...)` expression combining physical columns with optional
/// `cast`/`safe_cast`/`coalesce`/`ifnull` wrappers, `::type` casts, and string literal
/// separators, return the underlying column names in order (deduplicated case-insensitively).
pub fn unpack_concat_key(expr: &str) -> Option<Vec<String>> {
    let toks = lex_malloy(expr).ok()?;
    let mut cols = Vec::new();
    if collect_concat_columns(&toks, true, &mut cols) && !cols.is_empty() {
        let mut seen = BTreeSet::new();
        cols.retain(|c| seen.insert(c.to_ascii_lowercase()));
        Some(cols)
    } else {
        None
    }
}

fn resolve_primary_key_columns(primary_key: Option<&str>, fields: &[MalloyField]) -> Vec<String> {
    let Some(pk) = primary_key else {
        return Vec::new();
    };
    if let Some(dim) = fields
        .iter()
        .rev()
        .find(|f| f.kind == "dimension" && f.name.eq_ignore_ascii_case(pk))
    {
        if let Some(unpacked) = unpack_concat_key(&dim.expression) {
            return unpacked;
        }
    }
    vec![pk.to_string()]
}

/// `tokens` without the parentheses that wrap all of it.
pub fn strip_outer_parens(mut tokens: &[MalloyToken]) -> &[MalloyToken] {
    while tokens.len() >= 2
        && tokens[0].is("(")
        && find_closing(tokens, 0) == Some(tokens.len() - 1)
    {
        tokens = &tokens[1..tokens.len() - 1];
    }
    tokens
}

fn split_top_level_commas(tokens: &[MalloyToken]) -> Vec<&[MalloyToken]> {
    let Some(depths) = brace_depths(tokens) else {
        return Vec::new();
    };
    let mut parts = Vec::new();
    let mut start = 0;
    for (i, t) in tokens.iter().enumerate() {
        if depths[i] == 0 && t.is(",") {
            parts.push(&tokens[start..i]);
            start = i + 1;
        }
    }
    if start < tokens.len() {
        parts.push(&tokens[start..]);
    } else if !parts.is_empty() {
        parts.push(&[]);
    }
    parts
}

fn is_literal_token(tokens: &[MalloyToken], allow_num: bool) -> bool {
    let tokens = strip_outer_parens(tokens);
    match tokens {
        [t] => {
            t.kind == MalloyTokenKind::Str
                || (allow_num && t.kind == MalloyTokenKind::Num)
                || t.word_is("null")
        }
        _ => false,
    }
}

fn collect_concat_columns(
    tokens: &[MalloyToken],
    require_concat: bool,
    out: &mut Vec<String>,
) -> bool {
    let tokens = strip_outer_parens(tokens);
    if tokens.is_empty() {
        return false;
    }
    if tokens.len() >= 3
        && tokens[0].kind == MalloyTokenKind::Word
        && tokens[1].is("(")
        && find_closing(tokens, 1) == Some(tokens.len() - 1)
    {
        let fn_name = tokens[0].text.to_ascii_lowercase();
        let inner = &tokens[2..tokens.len() - 1];
        let args = split_top_level_commas(inner);
        if fn_name == "concat" {
            if args.is_empty() {
                return false;
            }
            for arg in args {
                if arg.is_empty() {
                    return false;
                }
                if is_literal_token(arg, false) {
                    continue;
                }
                if !collect_concat_columns(arg, false, out) {
                    return false;
                }
            }
            return true;
        }
        if !require_concat && (fn_name == "coalesce" || fn_name == "ifnull") {
            if args.is_empty() || !collect_concat_columns(args[0], false, out) {
                return false;
            }
            return args[1..].iter().all(|a| is_literal_token(a, true));
        }
        if !require_concat && (fn_name == "cast" || fn_name == "safe_cast") {
            if args.len() != 1 {
                return false;
            }
            let arg = args[0];
            let Some(depths) = brace_depths(arg) else {
                return false;
            };
            let Some(as_pos) = arg
                .iter()
                .enumerate()
                .position(|(i, t)| depths[i] == 0 && t.word_is("as"))
            else {
                return false;
            };
            let ty = &arg[as_pos + 1..];
            if ty.len() != 1 || !ty[0].word() {
                return false;
            }
            return collect_concat_columns(&arg[..as_pos], false, out);
        }
        return false;
    }
    if require_concat {
        return false;
    }
    // Malloy cast syntax: `order_id::string`
    if let Some(depths) = brace_depths(tokens) {
        if let Some(pos) = tokens
            .iter()
            .enumerate()
            .rposition(|(i, t)| depths[i] == 0 && t.is("::"))
        {
            let ty = &tokens[pos + 1..];
            if pos > 0 && ty.len() == 1 && ty[0].word() {
                return collect_concat_columns(&tokens[..pos], false, out);
            }
            return false;
        }
    }
    if tokens.len() == 1
        && tokens[0].word()
        && !WORDS.contains(&tokens[0].text.to_ascii_lowercase().as_str())
    {
        out.push(tokens[0].text.clone());
        return true;
    }
    false
}

const MALLOY_IGNORE_MATCH: glob::MatchOptions = glob::MatchOptions {
    case_sensitive: true,
    require_literal_separator: true,
    require_literal_leading_dot: false,
};

/// Compile `malloy_ignore` glob patterns using the workspace ignore-glob syntax.
pub fn compile_ignore_globs(globs: &[String]) -> Result<Vec<(String, glob::Pattern)>, String> {
    let mut patterns = Vec::with_capacity(globs.len());
    for raw in globs {
        let trimmed = raw
            .trim()
            .replace('\\', "/")
            .trim_start_matches("./")
            .trim_end_matches('/')
            .to_string();
        if trimmed.is_empty() {
            return Err("an ignore glob is empty".into());
        }
        let pattern = glob::Pattern::new(&trimmed)
            .map_err(|_| format!("the ignore glob `{raw}` is not a valid glob"))?;
        patterns.push((trimmed, pattern));
    }
    Ok(patterns)
}

/// Whether a relative POSIX Malloy path matches any compiled `malloy_ignore` glob.
///
/// Globs containing `/` match against the full relative path (and directory prefixes);
/// globs without `/` match any path segment (folder or file name at any depth).
pub fn path_matches_ignore(relative: &str, patterns: &[(String, glob::Pattern)]) -> bool {
    if patterns.is_empty() {
        return false;
    }
    let normalized = relative.replace('\\', "/");
    let normalized = normalized.trim_start_matches("./").trim_matches('/');
    patterns.iter().any(|(raw, pattern)| {
        if raw.contains('/') {
            if pattern.matches_with(normalized, MALLOY_IGNORE_MATCH) {
                return true;
            }
            if !raw.ends_with("/**") {
                let mut prefix = normalized;
                while let Some((dir, _)) = prefix.rsplit_once('/') {
                    if pattern.matches_with(dir, MALLOY_IGNORE_MATCH) {
                        return true;
                    }
                    prefix = dir;
                }
            }
            false
        } else {
            normalized
                .split('/')
                .any(|seg| pattern.matches_with(seg, MALLOY_IGNORE_MATCH))
        }
    })
}

/// One stated key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MalloyKey {
    pub source: String,
    /// The table as written, without a connection prefix (`dataset.orders`).
    pub table: String,
    pub column: String,
    pub file: String,
}

/// Every source of `text` that reads a table and states a `primary_key` (not built on another source).
pub fn keys_in(text: &str, file: &str) -> Vec<MalloyKey> {
    read_malloy(text, &BTreeMap::new())
        .sources
        .into_iter()
        .filter(|s| s.extends.is_none())
        .filter_map(|s| {
            Some(MalloyKey {
                table: s.table?,
                column: s.primary_key?,
                source: s.name,
                file: file.to_string(),
            })
        })
        .collect()
}

/// The keys of every `.malloy` file under `folder`.
pub fn read_folder(folder: &Path) -> Vec<MalloyKey> {
    read_folder_ignoring(folder, &[])
}

/// [`read_folder`], skipping paths matching any glob in `ignore`.
pub fn read_folder_ignoring(folder: &Path, ignore: &[String]) -> Vec<MalloyKey> {
    let patterns = compile_ignore_globs(ignore).unwrap_or_default();
    let mut found = Vec::new();
    for (relative, text) in crate::column_docs::markdown_files(folder, ".malloy")
        .into_iter()
        .filter(|(rel, _)| !path_matches_ignore(rel, &patterns))
        .take(MAX_FILES)
    {
        if text.len() as u64 > MAX_FILE {
            continue;
        }
        found.extend(keys_in(&text, &relative));
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODEL: &str = r#"
import "other.malloy"
source: sales is duckdb.table('ds.orders') extend {
  primary_key: order_id
  join_one: customers with customer_id
  dimension: week is order_week
  measure: revenue is amount.sum()
  where: status = 'paid'
}
source: big_sales is sales extend { where: amount > 100 }
source: custom is duckdb.sql("select 1")
source: customers is bigquery.table('shop:ds.customers') extend { primary_key: id }
"#;

    #[test]
    fn reads_sources_keys_and_joins() {
        let read = read_malloy(MODEL, &BTreeMap::new());
        assert_eq!(read.imports, ["other.malloy"]);
        let sales = read.sources.iter().find(|s| s.name == "sales").unwrap();
        assert_eq!(sales.table.as_deref(), Some("ds.orders"));
        assert_eq!(sales.primary_key.as_deref(), Some("order_id"));
        assert!(sales.columns.contains(&"amount".to_string()));
        assert!(sales.columns.contains(&"status".to_string()));
        assert!(sales.columns.contains(&"customer_id".to_string()));
        assert!(!sales.columns.contains(&"week".to_string()));
        assert_eq!(sales.joins[0].table.as_deref(), Some("ds.customers"));
        let big = read.sources.iter().find(|s| s.name == "big_sales").unwrap();
        assert_eq!(big.table.as_deref(), Some("ds.orders"));
        assert!(read
            .unknown
            .iter()
            .any(|(w, r)| w == "custom" && r.contains("sql")));
        let keys = keys_in(MODEL, "m.malloy");
        let pairs: Vec<(&str, &str)> = keys
            .iter()
            .map(|k| (k.table.as_str(), k.column.as_str()))
            .collect();
        assert_eq!(pairs, [("ds.orders", "order_id"), ("ds.customers", "id")]);
    }

    #[test]
    fn numbers_time_literals_and_condition_lines_are_lexed_as_serve_lexes_them() {
        let text = r#"
source: orders is bigquery.table('ds.orders') extend {
  join_many: items is bigquery.table('ds.items')
    on id = items.order_id and items.line > 1
  dimension:
    big is amount > 100 and amount < 1e3 + 1
    recent is placed_at > @2024-01-01T00:00:00
    next_one is region
}
"#;
        let read = read_malloy(text, &BTreeMap::new());
        let source = &read.sources[0];
        assert_eq!(source.columns, ["amount", "id", "placed_at", "region"]);
        assert_eq!(source.joins.len(), 1, "{:?}", source.joins);
        let names: Vec<&str> = source.fields.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["big", "recent", "next_one"]);
        assert!(source.joins[0]
            .condition
            .tokens
            .ends_with(&[">".to_string(), "1".to_string()]));
    }

    #[test]
    fn join_conditions_ancestors_and_sql_text() {
        let text = r#"
source: a is bigquery.table('ds.a') extend {
  join_one: c is bigquery.table('ds.c') on c.id = c_id and upper(c.kind) = 'X'
  dimension: d is x
}
source: b is a extend { measure: m is count() }
source: q is bigquery.sql("SELECT 1 AS one")
source: q2 is q extend { where: one > 0 }
"#;
        let read = read_malloy(text, &BTreeMap::new());
        let a = &read.sources[0];
        assert_eq!(a.joins[0].on_columns, ["c.id", "c.kind", "c_id"]);
        assert_eq!(a.joins[0].inherited_from, None);
        // the condition is kept for planners, never serialized
        assert_eq!(a.joins[0].condition.tokens[..4], ["c", ".", "id", "="]);
        assert!(!a.joins[0].condition.with_key);
        assert!(!serde_json::to_string(&read).unwrap().contains("with_key"));
        let b = &read.sources[1];
        assert_eq!(b.joins[0].inherited_from.as_deref(), Some("a"));
        assert_eq!(b.fields[0].inherited_from.as_deref(), Some("a"));
        assert_eq!(b.fields[1].inherited_from, None);
        assert_eq!(read.sources[2].sql.as_deref(), Some("SELECT 1 AS one"));
        assert_eq!(read.sources[3].sql.as_deref(), Some("SELECT 1 AS one"));
        // the query text is never serialized
        assert!(!serde_json::to_string(&read).unwrap().contains("SELECT"));
    }

    #[test]
    fn never_panics_on_broken_text() {
        for text in [
            "source: x is t extend {",
            "source: 'oops",
            "/* never closed",
            "}}}",
            "source: a is b extend { join_one: }",
        ] {
            let read = read_malloy(text, &BTreeMap::new());
            let _ = read.sources.len();
        }
        assert!(!read_malloy("source: a is b extend {", &BTreeMap::new())
            .unknown
            .is_empty());
        let cycle = read_malloy("source: a is b\nsource: b is a\n", &BTreeMap::new());
        assert!(cycle.unknown.iter().any(|(_, r)| r.contains("cycle")));
    }

    #[test]
    fn long_chains_are_cut_not_overflowed() {
        // children written before their parents, and each source joining the next: resolving
        // the first one walks the whole chain
        let n = 5000;
        let mut text = String::new();
        for i in (1..n).rev() {
            text.push_str(&format!(
                "source: s{i} is s{} extend {{ join_one: s{} on x = s{}.x }}\n",
                i - 1,
                i + 1,
                i + 1
            ));
        }
        text.push_str("source: s0 is bigquery.table('ds.t')\n");
        // a 1 MiB stack, as the main thread has on Windows
        let read = std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(move || read_malloy(&text, &BTreeMap::new()))
            .unwrap()
            .join()
            .expect("no stack overflow");
        assert_eq!(read.sources.len(), n);
        assert!(read
            .unknown
            .iter()
            .any(|(_, r)| r.contains(&format!("more than {MAX_CHAIN} sources"))));
        // a short chain still resolves in full
        let short = read_malloy(
            "source: c is b\nsource: b is a\nsource: a is bigquery.table('ds.a')\n",
            &BTreeMap::new(),
        );
        assert!(short
            .sources
            .iter()
            .all(|s| s.table.as_deref() == Some("ds.a")));
    }

    #[test]
    fn unpacks_synthetic_concat_primary_keys() {
        assert_eq!(
            unpack_concat_key("concat(order_id, '|', line_num)"),
            Some(vec!["order_id".into(), "line_num".into()])
        );
        assert_eq!(
            unpack_concat_key(
                "concat(coalesce(cast(order_id as string), ''), '-', coalesce(cast(line_num as string), ''))"
            ),
            Some(vec!["order_id".into(), "line_num".into()])
        );
        assert_eq!(
            unpack_concat_key(
                "CONCAT(ifnull(order_id::string, ''), ':', coalesce(safe_cast(line_num as string), '0'))"
            ),
            Some(vec!["order_id".into(), "line_num".into()])
        );
        assert_eq!(
            unpack_concat_key("concat(order_id, concat('|', line_num))"),
            Some(vec!["order_id".into(), "line_num".into()])
        );
        assert_eq!(
            unpack_concat_key("concat(order_id, '|', order_id)"),
            Some(vec!["order_id".into()])
        );
        assert_eq!(unpack_concat_key("order_id"), None);
        assert_eq!(unpack_concat_key("concat('a', 'b')"), None);
        assert_eq!(
            unpack_concat_key("concat(order_id + 1, '|', line_num)"),
            None
        );

        let text = r#"
source: items is bigquery.table('shop.items') extend {
  dimension: pk is concat(coalesce(cast(order_id as string), ''), '|', coalesce(cast(line_num as string), ''))
  primary_key: pk
}
source: child_items is items extend {}
source: orders is bigquery.table('shop.orders') extend {
  primary_key: order_id
}
"#;
        let read = read_malloy(text, &BTreeMap::new());
        let items = read.sources.iter().find(|s| s.name == "items").unwrap();
        assert_eq!(items.primary_key.as_deref(), Some("pk"));
        assert_eq!(items.primary_key_columns, vec!["order_id", "line_num"]);
        let child = read
            .sources
            .iter()
            .find(|s| s.name == "child_items")
            .unwrap();
        assert_eq!(child.primary_key_columns, vec!["order_id", "line_num"]);
        let orders = read.sources.iter().find(|s| s.name == "orders").unwrap();
        assert_eq!(orders.primary_key_columns, vec!["order_id"]);
    }

    #[test]
    fn parses_export_blocks_and_ignore_globs() {
        let text = r#"
import "orders.malloy"
import "customers.malloy"

export {
  orders,
  customers, // trailing comment
}
export { orders }
"#;
        let read = read_malloy(text, &BTreeMap::new());
        assert!(read.unknown.is_empty(), "{:?}", read.unknown);
        assert_eq!(read.exports, vec!["orders", "customers"]);
        assert_eq!(read_exports(text), vec!["orders", "customers"]);

        let globs = compile_ignore_globs(&[
            "comparison/**".into(),
            "scratch/*.malloy".into(),
            "archive".into(),
        ])
        .unwrap();
        assert!(path_matches_ignore("comparison/orders.malloy", &globs));
        assert!(path_matches_ignore("comparison/sub/items.malloy", &globs));
        assert!(path_matches_ignore("scratch/draft.malloy", &globs));
        assert!(!path_matches_ignore("scratch/sub/draft.malloy", &globs));
        assert!(path_matches_ignore("models/archive/old.malloy", &globs));
        assert!(!path_matches_ignore("orders.malloy", &globs));
        assert!(compile_ignore_globs(&["   ".into()]).is_err());
        assert!(compile_ignore_globs(&["[unclosed".into()]).is_err());
    }
}

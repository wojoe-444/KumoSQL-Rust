//! Dataform SQLX handling shared by every reader and rewrite.
//!
//! Mirrors `kumo_sql_prover.sqlx` and `sqlx_fragments`. A SQLX file splits into `config`, `js`,
//! `pre_operations`, `post_operations` and `input "name"` blocks (kept byte for byte) and SQL
//! sections. `${...}` interpolations in SQL are masked with SQL-safe sentinels for parsing and
//! restored afterwards. Only AST rewrites may drop or repeat literal relation calls.
//!
//! Dataform leaves a `${...}` inside a `--` or `/* */` comment as text, so those are never masked
//! or read as references. A `#` comment is not one of them: `@dataform/cli` 3.0.71 evaluates
//! `${ref(...)}` after `#`.

use std::sync::OnceLock;

use indexmap::IndexMap;
use regex::{Match, Regex};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Result, SqlError};
use crate::js::{
    lenient_array_ranges, lenient_object_ranges, parse_lenient, parse_literal, skip_js_braces,
    split_arguments as arguments, JsScanner, JsValue,
};
use crate::token::{tokenize, Span, TokenKind};

// ------------------------------------------------------------------------ detection

fn block_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?i)\A[ \t]*(?:(config|js|pre_operations|post_operations)|input\s+(?:"([^"\n]*)"|'([^'\n]*)'))\s*\{"#,
        )
        .expect("valid regex")
    })
}

/// Whether `text` looks like Dataform SQLX: it has a block (`config {`, `js {`, ...) at the start
/// of a line, or a `${` anywhere.
pub fn looks_like_sqlx(text: &str) -> bool {
    text.contains("${")
        || SqlScanner::default()
            .next_block(text)
            .ok()
            .flatten()
            .is_some()
}

/// File text from bytes: UTF-8 with any byte-order mark dropped (it would hide a leading config
/// block), else Windows-1252.
pub fn decode_sqlx_bytes(bytes: &[u8]) -> String {
    let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    match std::str::from_utf8(body) {
        Ok(text) => text.to_string(),
        Err(_) => {
            let (text, _) = encoding_rs::WINDOWS_1252.decode_without_bom_handling(body);
            text.into_owned()
        }
    }
}

// ------------------------------------------------------------------------ sections

/// What a section of a SQLX file is.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SqlxSectionKind {
    Sql,
    Config,
    Js,
    PreOperations,
    PostOperations,
    /// `input "name" { ... }` of a Dataform test.
    Input(String),
}

/// One section with its exact text and where it sits in the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlxSection {
    pub kind: SqlxSectionKind,
    pub text: String,
    pub span: Span,
}

impl SqlxSection {
    pub fn is_block(&self) -> bool {
        self.kind != SqlxSectionKind::Sql
    }

    /// A block's text between its outer braces; a SQL section's whole text.
    pub fn body(&self) -> &str {
        if !self.is_block() {
            return &self.text;
        }
        match (block_re().find(&self.text), self.text.rfind('}')) {
            (Some(header), Some(close)) if close >= header.end() => &self.text[header.end()..close],
            _ => "",
        }
    }
}

/// SQLX evaluates interpolations even in SQL strings and after #. Only SQL code
/// can start a block, close an operations block or supply a synthetic clause.
#[derive(Default)]
struct SqlScanner {
    pos: usize,
    quote: Option<(u8, usize)>,
    hash: bool,
}

enum SqlPart {
    Code(u8),
    Comment,
    Interpolation,
    Text,
}

impl SqlScanner {
    fn in_code(&self) -> bool {
        self.quote.is_none() && !self.hash
    }

    fn step(&mut self, text: &str) -> Result<SqlPart> {
        let i = self.pos;
        let rest = &text.as_bytes()[i..];
        let c = rest[0];
        self.pos += 1;
        if rest.starts_with(b"${") {
            self.pos = skip_js_braces(text, i + 1).ok_or_else(|| {
                let (line, column) = crate::error::line_column(text, i);
                SqlError::Sqlx(format!(
                    "unterminated SQLX interpolation at line {line}, column {column}"
                ))
            })?;
            return Ok(SqlPart::Interpolation);
        }
        if self.hash {
            self.hash = !matches!(c, b'\r' | b'\n');
        } else if let Some((quote, width)) = self.quote {
            // Raw strings retain the backslash, but it still protects the next quote.
            if c == b'\\' && rest.len() > 1 && !rest[1..].starts_with(b"${") {
                self.pos += 1;
            } else if rest.starts_with(&[quote; 3][..width]) {
                self.pos = i + width;
                self.quote = None;
            }
        } else if c == b'#' {
            self.hash = true;
        } else if rest.starts_with(b"--") {
            self.pos = i + text[i..].find(['\r', '\n']).unwrap_or(rest.len());
            return Ok(SqlPart::Comment);
        } else if rest.starts_with(b"/*") {
            self.pos = text[i + 2..].find("*/").map_or(text.len(), |n| i + n + 4);
            return Ok(SqlPart::Comment);
        } else if matches!(c, b'\'' | b'"' | b'`') {
            let width = if c != b'`' && rest.starts_with(&[c; 3]) {
                3
            } else {
                1
            };
            self.quote = Some((c, width));
            self.pos = i + width;
        } else {
            return Ok(SqlPart::Code(c));
        }
        Ok(SqlPart::Text)
    }

    fn next_block<'a>(&mut self, text: &'a str) -> Result<Option<regex::Captures<'a>>> {
        let bytes = text.as_bytes();
        while self.pos < bytes.len() {
            if self.in_code() && (self.pos == 0 || matches!(bytes[self.pos - 1], b'\n' | b'\r')) {
                let mut probe = self.pos;
                while probe < bytes.len() && matches!(bytes[probe], b' ' | b'\t') {
                    probe += 1;
                }
                if probe < bytes.len()
                    && matches!(
                        bytes[probe],
                        b'c' | b'C' | b'j' | b'J' | b'p' | b'P' | b'i' | b'I'
                    )
                {
                    if let Some(header) = block_re().captures(&text[self.pos..]) {
                        return Ok(Some(header));
                    }
                }
            }
            self.step(text)?;
        }
        Ok(None)
    }

    fn skip_block(&mut self, text: &str, opening: usize, kind: &SqlxSectionKind) -> Result<()> {
        if matches!(kind, SqlxSectionKind::Config | SqlxSectionKind::Js) {
            let mut scanner = JsScanner::new(text, opening);
            if let Some(end) = scanner.group_end() {
                self.pos = end;
                return Ok(());
            }
            if let Some(offset) = scanner.line_break_in_string {
                let (line, column) = crate::error::line_column(text, offset);
                return Err(SqlError::Sqlx(format!(
                    "line break inside a string at line {line}, column {column}"
                )));
            }
        } else {
            self.pos = opening + 1;
            let mut depth = 1;
            while self.pos < text.len() {
                match self.step(text)? {
                    SqlPart::Code(b'{') => depth += 1,
                    SqlPart::Code(b'}') if depth == 1 => return Ok(()),
                    SqlPart::Code(b'}') => depth -= 1,
                    _ => {}
                }
            }
        }
        let (line, column) = crate::error::line_column(text, opening);
        Err(SqlError::Sqlx(format!(
            "unterminated SQLX block at line {line}, column {column}"
        )))
    }
}

/// Split SQLX into SQL sections and blocks, in order. The result always ends with a SQL section
/// (possibly empty), and joining the texts gives back the input.
pub fn split_sqlx_sections(text: &str) -> Result<Vec<SqlxSection>> {
    let mut pieces = Vec::new();
    let mut cursor = 0;
    let mut scanner = SqlScanner::default();
    while let Some(caps) = scanner.next_block(text)? {
        let start = scanner.pos;
        if start > cursor {
            pieces.push(SqlxSection {
                kind: SqlxSectionKind::Sql,
                text: text[cursor..start].to_string(),
                span: Span::new(cursor, start),
            });
        }
        let kind = match caps.get(1).map(|m| m.as_str()) {
            Some(word) if word.eq_ignore_ascii_case("config") => SqlxSectionKind::Config,
            Some(word) if word.eq_ignore_ascii_case("js") => SqlxSectionKind::Js,
            Some(word) if word.eq_ignore_ascii_case("pre_operations") => {
                SqlxSectionKind::PreOperations
            }
            Some(_) => SqlxSectionKind::PostOperations,
            None => SqlxSectionKind::Input(
                caps.get(2)
                    .or(caps.get(3))
                    .map_or(String::new(), |m| m.as_str().to_string()),
            ),
        };
        let opening = start + caps.get(0).expect("match").end() - 1;
        scanner.skip_block(text, opening, &kind)?;
        cursor = scanner.pos;
        pieces.push(SqlxSection {
            kind,
            text: text[start..cursor].to_string(),
            span: Span::new(start, cursor),
        });
    }
    pieces.push(SqlxSection {
        kind: SqlxSectionKind::Sql,
        text: text[cursor..].to_string(),
        span: Span::new(cursor, text.len()),
    });
    Ok(pieces)
}

// ------------------------------------------------------------------------ comments

/// `(start, end)` of every `--` and `/* */` comment in SQL.
///
/// Dataform leaves a `${...}` inside these as text. A `#` comment is not one of them, nor is a
/// `--` inside a string. Quotes inside a comment do not open a string, and comment markers inside
/// a string or a `${...}` do not open a comment. An unterminated block comment runs to the end.
pub fn sql_comment_spans(sql: &str) -> Vec<(usize, usize)> {
    let mut scanner = SqlScanner::default();
    let mut spans = Vec::new();
    while scanner.pos < sql.len() {
        let start = scanner.pos;
        match scanner.step(sql) {
            Ok(SqlPart::Comment) => spans.push((start, scanner.pos)),
            Err(_) => break,
            _ => {}
        }
    }
    spans
}

fn in_spans(spans: &[(usize, usize)], at: usize) -> bool {
    let idx = spans.partition_point(|(_, e)| *e <= at);
    spans.get(idx).is_some_and(|(s, e)| *s <= at && at < *e)
}

/// The matches of `pattern` in `sql` that do not start inside a `--` or `/* */` comment.
pub fn outside_sql_comments<'t>(sql: &'t str, pattern: &Regex) -> Vec<Match<'t>> {
    let spans = sql_comment_spans(sql);
    pattern
        .find_iter(sql)
        .filter(|m| !in_spans(&spans, m.start()))
        .collect()
}

/// `sql` with each `${` inside a `--` or `/* */` comment written `$ {`, so it is never read as an
/// interpolation (Dataform does not evaluate it).
pub fn defuse_comment_templates(sql: &str) -> String {
    if !sql.contains("${") {
        return sql.to_string();
    }
    let spans = sql_comment_spans(sql);
    if !spans.iter().any(|&(s, e)| sql[s..e].contains("${")) {
        return sql.to_string();
    }
    let mut out = String::with_capacity(sql.len());
    let mut cursor = 0;
    for (start, end) in spans {
        out.push_str(&sql[cursor..start]);
        if sql[start..end].contains("${") {
            out.push_str(&sql[start..end].replace("${", "$ {"));
        } else {
            out.push_str(&sql[start..end]);
        }
        cursor = end;
    }
    out.push_str(&sql[cursor..]);
    out
}

// ------------------------------------------------------------------------ masking

/// How to put one interpolation back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlxRestoration {
    /// The sentinel standing for it in the masked SQL (`__sqlx_token_000__`).
    pub token: String,
    /// The interpolation as written (`${ref("t")}`).
    pub original: String,
    /// A regex for the sentinel with the SQL written around it (`WHERE __sqlx_token_000__`).
    pub pattern: String,
    /// The sentinel stands for the interpolation together with SQL around it: restoring it
    /// anywhere else would change the meaning.
    pub whole: bool,
    /// Where the interpolation was in the input.
    pub span: Span,
}

/// A Dataform function called in an interpolation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RefFunction {
    Ref,
    Resolve,
    SelfRef,
    When,
}

/// A literal `ref`/`resolve` target.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub struct RefTarget {
    pub database: Option<String>,
    pub schema: Option<String>,
    pub name: String,
}

/// One `ref(...)`, `resolve(...)`, `self()` or `when(...)` call in a masked interpolation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefCall {
    pub function: RefFunction,
    /// The arguments; computed ones are [`JsValue::Expression`].
    pub args: Vec<JsValue>,
    /// The call as written (`ref("ds", "t")`).
    pub text: String,
    /// The sentinel of the interpolation the call is in.
    pub token: String,
    /// Inside another call's arguments (`when(incremental(), `... ${self()}`)`).
    pub nested: bool,
}

impl RefCall {
    /// The table a `ref`/`resolve` names when every argument is a literal: `("t")`,
    /// `("schema", "t")`, `("db", "schema", "t")` or `({database, schema, name})`.
    pub fn target(&self) -> Option<RefTarget> {
        if !matches!(self.function, RefFunction::Ref | RefFunction::Resolve) {
            return None;
        }
        RefTarget::from_args(&self.args)
    }
}

impl RefTarget {
    /// A path suitable for a quoted table identifier. Never shift a database
    /// into the schema position when the schema is missing.
    pub fn explicit_path(self) -> Option<String> {
        if self.database.is_some() && self.schema.is_none() {
            return None;
        }
        let path = self
            .database
            .into_iter()
            .chain(self.schema)
            .chain([self.name])
            .collect::<Vec<_>>()
            .join(".");
        if path.split('.').count() > 3
            || path
                .split('.')
                .any(|part| part.is_empty() || part.trim() != part || part.contains('`'))
        {
            return None;
        }
        Some(path)
    }

    fn from_args(args: &[JsValue]) -> Option<Self> {
        match args {
            [JsValue::String(name)] => Some(RefTarget {
                name: name.clone(),
                ..RefTarget::default()
            }),
            [JsValue::String(schema), JsValue::String(name)] => Some(RefTarget {
                schema: Some(schema.clone()),
                name: name.clone(),
                ..RefTarget::default()
            }),
            [JsValue::String(db), JsValue::String(schema), JsValue::String(name)] => {
                Some(RefTarget {
                    database: Some(db.clone()),
                    schema: Some(schema.clone()),
                    name: name.clone(),
                })
            }
            [JsValue::Object(map)] => {
                let name = map.get("name")?.as_str()?.to_string();
                let field = |key: &str| -> Option<Option<String>> {
                    match map.get(key) {
                        None => Some(None),
                        Some(JsValue::String(s)) => Some(Some(s.clone())),
                        Some(_) => None,
                    }
                };
                Some(RefTarget {
                    database: field("database")?.or(field("project")?),
                    schema: field("schema")?.or(field("dataset")?),
                    name,
                })
            }
            _ => None,
        }
    }
}

/// SQL with its interpolations replaced by sentinels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaskedSqlx {
    /// The input as given.
    pub original: String,
    /// The SQL with sentinels in place of interpolations.
    pub masked: String,
    pub restorations: Vec<SqlxRestoration>,
    /// Every Dataform call found in the masked interpolations.
    pub refs: Vec<RefCall>,
}

impl MaskedSqlx {
    /// Give identical literal relations the same name for AST comparisons.
    /// Only share bare identifiers, leaving the positional mask intact for
    /// strict restoration and preserving quotes in strings and table paths.
    pub fn rewrite_mask(&self) -> String {
        let mut sql = self.masked.clone();
        if self.restorations.len() < 2 {
            return sql;
        }
        let relations: IndexMap<_, _> = self
            .restorations
            .iter()
            .filter(|item| is_table_reference(&item.original))
            .map(|item| (item.token.as_str(), item.original.as_str()))
            .collect();
        if relations.len() < 2 {
            return sql;
        }
        let Ok(tokens) = tokenize(&sql) else {
            return sql;
        };
        let mut names = IndexMap::new();
        for token in tokens.iter().rev().filter(|t| t.is_word()) {
            if let Some(original) = relations.get(token.text.as_str()) {
                let name = names.entry(*original).or_insert(token.text.as_str());
                if *name != token.text {
                    sql.replace_range(token.span.start..token.span.end, name);
                }
            }
        }
        sql
    }

    /// Sentinels of interpolations that are not single relation references
    /// (see [`is_table_reference`]): they can compile to any SQL.
    pub fn opaque_tokens(&self) -> Vec<String> {
        self.restorations
            .iter()
            .filter(|r| !is_table_reference(&r.original))
            .map(|r| r.token.clone())
            .collect()
    }
}

/// Only a complete string or an actual branch of when() supplies SQL. A
/// keyword in a ref name, JS condition, comment or nested query is unrelated.
fn sql_fragment(body: &str) -> Option<&str> {
    let body = body.trim();
    let literal = |text: &str| {
        let mut scanner = JsScanner::new(text, 0);
        matches!(text.as_bytes().first(), Some(b'\'' | b'"' | b'`')) && scanner.next() == Some(text)
    };
    let branch = if literal(body) {
        body
    } else {
        let (RefFunction::When, args) = whole_call(body)? else {
            return None;
        };
        let args = arguments(args);
        let main = *args.get(1)?;
        if matches!(main, "''" | "\"\"" | "``") {
            *args.get(2)?
        } else {
            main
        }
    };
    literal(branch).then(|| branch[1..branch.len() - 1].trim())
}

/// Return the extra SQL on each side of a placeholder. It must be consumed
/// together with the placeholder on restoration.
fn clause_keywords(body: &str, prefix: &str) -> Option<(String, bool)> {
    static LEADING: OnceLock<Regex> = OnceLock::new();
    static TRAILING: OnceLock<Regex> = OnceLock::new();
    static PRECEDING: OnceLock<Regex> = OnceLock::new();
    let fragment = sql_fragment(body)?;
    let preceding = PRECEDING.get_or_init(|| {
        Regex::new(r"(?i)\b(?:WHERE|QUALIFY|HAVING|ORDER\s+BY|AND|OR)$").expect("valid regex")
    });
    if preceding.is_match(prefix) {
        let trailing =
            TRAILING.get_or_init(|| Regex::new(r"(?i)\b(AND|OR)$").expect("valid regex"));
        Some((trailing.find(fragment)?.as_str().to_ascii_uppercase(), true))
    } else {
        let leading = LEADING.get_or_init(|| {
            Regex::new(r"(?i)^(WHERE|QUALIFY|HAVING|ORDER\s+BY|AND|OR)\b").expect("valid regex")
        });
        let keyword = leading.find(fragment)?.as_str().to_ascii_uppercase();
        Some((
            if keyword.starts_with("ORDER") {
                "ORDER BY".into()
            } else {
                keyword
            },
            false,
        ))
    }
}

/// Replace every `${...}` outside `--`/`/* */` comments with a SQL-safe sentinel and record how
/// to restore it. An interpolation that opens or continues a condition
/// (`${when(incremental(), "WHERE x > 1")}`) is masked with the clause keyword beside it so the
/// masked text still parses.
///
/// Ordinals can skip values. The interior of each sentinel (for example,
/// `sqlx_token_000`) must be absent from the entire input, even in comments.
pub fn mask_sqlx(sql: &str) -> Result<MaskedSqlx> {
    mask_recording(sql, |_, _| {})
}

/// Mapping from byte offsets in masked SQL to the unmasked input.
#[derive(Debug, Clone, Default)]
pub struct SqlxSourceMap {
    replacements: Vec<(Span, Span)>,
}

impl SqlxSourceMap {
    /// Map a position in the masked text back to the source. A position inside a
    /// replacement (including a synthetic clause keyword) points at the opening `${`.
    pub fn original_offset(&self, offset: usize) -> usize {
        let count = self
            .replacements
            .partition_point(|(masked, _)| masked.start <= offset);
        let Some((masked, original)) = self.replacements[..count].last() else {
            return offset;
        };
        if offset < masked.end {
            original.start
        } else {
            original.end.saturating_add(offset - masked.end)
        }
    }
}

/// Like [`mask_sqlx`], retaining source locations for diagnostics on the masked text.
pub fn mask_sqlx_with_spans(sql: &str) -> Result<(MaskedSqlx, SqlxSourceMap)> {
    let mut map = SqlxSourceMap::default();
    let masked = mask_recording(sql, |masked, original| {
        map.replacements.push((masked, original))
    })?;
    Ok((masked, map))
}

pub(crate) fn mask_recording(sql: &str, mut record: impl FnMut(Span, Span)) -> Result<MaskedSqlx> {
    let mut scanner = SqlScanner::default();
    let mut output = String::with_capacity(sql.len());
    let mut restorations = Vec::new();
    let mut refs = Vec::new();
    let mut cursor = 0;
    let mut ordinal = 0usize;
    let mut last_code = 0;
    while scanner.pos < sql.len() {
        let opening = scanner.pos;
        let in_code = scanner.in_code();
        match scanner.step(sql)? {
            SqlPart::Interpolation => {}
            SqlPart::Comment => continue,
            SqlPart::Code(c) if c.is_ascii_whitespace() => continue,
            _ => {
                if in_code {
                    last_code = scanner.pos;
                }
                continue;
            }
        }
        output.push_str(&sql[cursor..opening]);
        let original = &sql[opening..scanner.pos];
        // Adjacent replacements can supply either pair of underscores.
        // Reserve the interior even when the source lacks those delimiters,
        // or a leftmost match could consume part of a neighboring token.
        let token = loop {
            let core = format!("sqlx_token_{ordinal:03}");
            ordinal += 1;
            if !sql.contains(&core) {
                break format!("__{core}__");
            }
        };

        let body = &original[2..original.len() - 1];
        // A printer can quote a bare identifier. Preserve quotes already in
        // the source, including backticks around a complete interpolation.
        let placeholder = if in_code && !sql[..opening].ends_with('`') {
            format!("(?:`{token}`|{token})")
        } else {
            token.clone()
        };
        let keywords = if in_code {
            clause_keywords(body, &sql[..last_code])
        } else {
            None
        };
        let whole = keywords.is_some();
        // A fragment can carry its own separating whitespace, e.g.
        // t${" WHERE x"}. Keep any spaces we insert inside its pattern.
        let word = |c: char| c.is_alphanumeric() || c == '_';
        let start = output.len();
        let separate_left = whole && output.ends_with(word);
        if separate_left {
            output.push(' ');
        }
        let mut pattern = match keywords {
            Some((keyword, true)) => {
                output.push_str(&format!("{token} {keyword}"));
                format!(r"{placeholder}\s+(?i:{keyword})\b")
            }
            Some((keyword, false)) => {
                output.push_str(&format!("{keyword} {token}"));
                let keyword = keyword.replace(' ', r"\s+");
                format!(r"\b(?i:{keyword})\s+{placeholder}")
            }
            None => {
                output.push_str(&token);
                placeholder
            }
        };
        if separate_left {
            pattern.insert_str(0, r"\s+");
        }
        if whole && sql[scanner.pos..].starts_with(word) {
            output.push(' ');
            pattern.push_str(r"\s+");
        }
        let span = Span::new(opening, scanner.pos);
        record(Span::new(start, output.len()), span);
        scan_calls(body, &token, false, &mut refs);
        restorations.push(SqlxRestoration {
            token,
            original: original.to_string(),
            pattern,
            whole,
            span,
        });
        cursor = scanner.pos;
        last_code = cursor;
    }
    output.push_str(&sql[cursor..]);
    Ok(MaskedSqlx {
        original: sql.to_string(),
        masked: output,
        restorations,
        refs,
    })
}

/// Put interpolations back, requiring exactly one copy of each placeholder.
pub fn restore_sqlx(masked: &MaskedSqlx, rewritten: &str) -> Result<String> {
    restore_sqlx_interpolations(rewritten, &masked.restorations)
}

/// [`restore_sqlx`] from the restorations alone.
pub fn restore_sqlx_interpolations(sql: &str, restorations: &[SqlxRestoration]) -> Result<String> {
    restore_interpolations(sql, restorations, false)
}

/// An AST rewrite may remove or duplicate a standalone literal relation call.
/// Dynamic expressions and synthetic clauses must still survive exactly once.
/// Overlapping copies are ambiguous and always produce a restoration error.
pub fn restore_sqlx_after_rewrite(masked: &MaskedSqlx, rewritten: &str) -> Result<String> {
    let restored = restore_interpolations(rewritten, &masked.restorations, true)?;
    static SENTINEL: OnceLock<Regex> = OnceLock::new();
    let sentinel =
        SENTINEL.get_or_init(|| Regex::new(r"(?i)__sqlx_token_\d+__").expect("valid regex"));
    if sentinel
        .find_iter(&restored)
        .any(|m| !masked.original.contains(m.as_str()))
    {
        return Err(SqlError::SqlxRestoration(
            "unrestored SQLX placeholder".into(),
        ));
    }
    Ok(restored)
}

// str::matches skips overlapping occurrences. A rewritten expression can
// make two copies share underscores, which cannot be replaced independently.
fn placeholder_count(sql: &str, token: &str) -> Result<usize> {
    let first = token
        .chars()
        .next()
        .ok_or_else(|| SqlError::SqlxRestoration("empty SQLX placeholder".into()))?;
    let mut count = 0;
    let mut cursor = 0;
    let mut end = 0;
    while let Some(offset) = sql[cursor..].find(token) {
        let start = cursor + offset;
        if start < end {
            return Err(SqlError::SqlxRestoration(
                "overlapping SQLX interpolation placeholders".into(),
            ));
        }
        count += 1;
        end = start + token.len();
        cursor = start + first.len_utf8();
    }
    Ok(count)
}

fn restore_interpolations(
    sql: &str,
    restorations: &[SqlxRestoration],
    rewrite: bool,
) -> Result<String> {
    let mut restored = sql.to_string();
    for item in restorations {
        let count = placeholder_count(sql, &item.token)?;
        if count != 1 && (!rewrite || item.whole || !is_table_reference(&item.original)) {
            return Err(SqlError::SqlxRestoration(format!(
                "SQLX interpolation placeholder was lost or duplicated during rewriting ({count} copies found; expected one)"
            )));
        }
        let pattern = Regex::new(&item.pattern)
            .map_err(|e| SqlError::SqlxRestoration(format!("bad restoration pattern: {e}")))?;
        if pattern.find_iter(&restored).count() != count {
            return Err(SqlError::SqlxRestoration(
                "a rewrite separated a SQLX interpolation from its synthetic SQL".into(),
            ));
        }
        restored = pattern
            .replace_all(&restored, regex::NoExpand(&item.original))
            .into_owned();
    }
    Ok(restored)
}

/// Names recognized as bare functions or members of the Dataform context.
fn function(name: &str) -> Option<RefFunction> {
    match name {
        "ref" => Some(RefFunction::Ref),
        "resolve" => Some(RefFunction::Resolve),
        "self" => Some(RefFunction::SelfRef),
        "when" => Some(RefFunction::When),
        _ => None,
    }
}

/// Return the argument source only when the call occupies the entire expression.
fn whole_call(body: &str) -> Option<(RefFunction, &str)> {
    let mut scanner = JsScanner::new(body, 0);
    let mut name = scanner.next()?;
    if name == "ctx" && scanner.next()? == "." {
        name = scanner.next()?;
    }
    let kind = function(name)?;
    if scanner.next()? != "(" {
        return None;
    }
    let end = skip_js_braces(body, scanner.pos - 1)?;
    body[end..]
        .trim()
        .is_empty()
        .then_some((kind, &body[scanner.pos..end - 1]))
}

/// Find calls in executable JS, including the expressions inside template literals.
/// Walk arguments in the same pass, tracking their ends for the nested flag.
fn scan_calls(text: &str, token: &str, nested: bool, out: &mut Vec<RefCall>) {
    let mut scanner = JsScanner::new(text, 0);
    let mut ends = Vec::new();
    let mut previous = "";
    let mut bare_ctx = false;
    let mut ctx_member = false;
    while let Some(word) = scanner.next() {
        let start = scanner.pos - word.len();
        while ends.last().is_some_and(|end| *end <= start) {
            ends.pop();
        }
        let inside = nested || !ends.is_empty();
        if word.starts_with('`') {
            let bytes = word.as_bytes();
            let mut i = 1;
            while i < bytes.len() - 1 {
                if bytes[i] == b'\\' {
                    i += 2;
                } else if bytes[i..].starts_with(b"${") {
                    let Some(end) = skip_js_braces(word, i + 1) else {
                        return;
                    };
                    scan_calls(&word[i + 2..end - 1], token, inside, out);
                    i = end;
                } else {
                    i += 1;
                }
            }
        } else if let Some(function) = function(word).filter(|_| previous != "." || ctx_member) {
            let mut after = JsScanner::new(text, scanner.pos);
            if after.next() == Some("(") {
                if let Some(end) = skip_js_braces(text, after.pos - 1) {
                    let args = arguments(&text[after.pos..end - 1])
                        .into_iter()
                        .map(|arg| {
                            parse_lenient(arg, 0)
                                .map_or_else(|| JsValue::Expression(arg.into()), |(value, _)| value)
                        })
                        .collect();
                    out.push(RefCall {
                        function,
                        args,
                        text: text[start..end].to_string(),
                        token: token.to_string(),
                        nested: inside,
                    });
                    ends.push(end);
                }
            }
        }
        ctx_member = bare_ctx && word == ".";
        bare_ctx = word == "ctx" && previous != ".";
        previous = word;
    }
}

fn relation_call(interpolation: &str) -> Option<(RefFunction, &str)> {
    let body = interpolation.strip_prefix("${")?.strip_suffix('}')?;
    match whole_call(body)? {
        (RefFunction::SelfRef, args) if args.trim().is_empty() => Some((RefFunction::SelfRef, "")),
        call @ (RefFunction::Ref | RefFunction::Resolve, _) => Some(call),
        _ => None,
    }
}

/// A standalone self() or ref/resolve with one to three literal names or a
/// literal target object. Only these can safely disappear or repeat in a rewrite.
pub fn is_table_reference(original: &str) -> bool {
    literal_table_reference(original).is_some()
}

/// A standalone relation with no computed arguments. A self reference
/// needs a caller-provided identity or a separate config lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TableReference {
    SelfRef,
    Target(RefTarget),
}

/// Decode the whole interpolation strictly. Unlike discovery via
/// [`RefCall::target`], this rejects computed and unknown object properties.
pub fn literal_table_reference(original: &str) -> Option<TableReference> {
    let (kind, args) = relation_call(original)?;
    if kind == RefFunction::SelfRef {
        return Some(TableReference::SelfRef);
    }
    let values = arguments(args)
        .into_iter()
        .map(|arg| {
            let (value, end) = parse_literal(arg, 0)?;
            (end == arg.len()).then_some(value)
        })
        .collect::<Option<Vec<_>>>()?;
    if let [JsValue::Object(map)] = values.as_slice() {
        if !map.keys().all(|key| {
            matches!(
                key.as_str(),
                "database" | "project" | "schema" | "dataset" | "name"
            )
        }) {
            return None;
        }
    }
    RefTarget::from_args(&values).map(TableReference::Target)
}

/// The verifier also recognizes computed arguments to one relation call. Keep
/// complex syntax opaque when the argument could hide another expression.
pub fn is_relation_reference(interpolation: &str) -> bool {
    is_table_reference(interpolation)
        || relation_call(interpolation).is_some_and(|(_, args)| !args.contains(['`', '/', '\\']))
}

/// The content-derived sentinel for an interpolation: `__sqlx_<16 hex of sha256>__`.
pub fn content_sentinel(original: &str) -> String {
    let digest = Sha256::digest(original.as_bytes());
    format!("__sqlx_{}__", &hex::encode(digest)[..16])
}

/// Mask with sentinels derived from each interpolation's text, so the same interpolation has the
/// same sentinel wherever a rewrite moves it.
pub fn mask_sqlx_by_content(sql: &str) -> Result<String> {
    let masked = mask_sqlx(sql)?;
    let mut text = masked.masked.clone();
    for item in &masked.restorations {
        text = text.replace(&item.token, &content_sentinel(&item.original));
    }
    Ok(text)
}

/// Content sentinels of every interpolation in `sql` that is not a relation reference.
pub fn dynamic_sentinels(sql: &str) -> Result<Vec<String>> {
    let masked = mask_sqlx(sql)?;
    let mut out: Vec<String> = masked
        .restorations
        .iter()
        .filter(|r| !is_relation_reference(&r.original))
        .map(|r| content_sentinel(&r.original))
        .collect();
    out.sort();
    out.dedup();
    Ok(out)
}

/// Refused: the text holds a positional sentinel, which means different things in different models.
pub const LOADER_TOKEN_REASON: &str = "unsupported: it holds a Dataform expression the loader masked by position (__sqlx_token_N__), which can expand to any SQL and stands for a different expression in each model; compile the SQLX to prove it";
/// Refused: a string literal holds a masked expression, so its value is unknown.
pub const STRING_REASON: &str = "unsupported: a string literal holds a masked Dataform expression, so its value is unknown; compile the SQLX to prove it";

/// Why a prover must not read these masked texts as they are, or `None`.
pub fn masked_template_problem(sqls: &[&str]) -> Option<&'static str> {
    static LOADER: OnceLock<Regex> = OnceLock::new();
    let loader = LOADER.get_or_init(|| Regex::new(r"__sqlx_token_\d+__").expect("valid regex"));
    for sql in sqls {
        if !sql.contains("__sqlx_") {
            continue;
        }
        if loader.is_match(sql) {
            return Some(LOADER_TOKEN_REASON);
        }
        match tokenize(sql) {
            Ok(tokens) => {
                if tokens.iter().any(|t| {
                    matches!(t.kind, TokenKind::String { .. } | TokenKind::Bytes { .. })
                        && t.text.contains("__sqlx_")
                }) {
                    return Some(STRING_REASON);
                }
            }
            Err(_) => return Some(STRING_REASON),
        }
    }
    None
}

/// Whether `text` contains either a positional SQLX loader token (`__sqlx_token_N__`) or a
/// content-derived SQLX sentinel (`__sqlx_<16-hex>__`), matched ASCII case-insensitively.
/// Ordinary identifiers like `__sqlx_count` return `false`.
pub fn has_sqlx_placeholder(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.match_indices("__sqlx_").any(|(i, prefix)| {
        let tail = &lower[i + prefix.len()..];
        if let Some(token) = tail.strip_prefix("token_") {
            let digits = token.bytes().take_while(u8::is_ascii_digit).count();
            return digits > 0 && token[digits..].starts_with("__");
        }
        tail.get(16..18) == Some("__") && tail.as_bytes()[..16].iter().all(u8::is_ascii_hexdigit)
    })
}

/// `transformed` with `original`'s leading and trailing whitespace.
pub fn with_preserved_whitespace(original: &str, transformed: &str) -> String {
    if transformed.is_empty() {
        return original.to_string();
    }
    let leading = &original[..original.len() - original.trim_start().len()];
    let trailing = &original[original.trim_end().len()..];
    format!("{leading}{}{trailing}", transformed.trim())
}

// ------------------------------------------------------------------------ config

/// A dependency named in `dependencies: [...]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SqlxDependency {
    Name(String),
    Target(RefTarget),
    /// Not a literal.
    Computed(String),
}

/// Documentation of one column (`columns: {a: "text"}` or `{a: {description, columns, bigqueryPolicyTags}}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SqlxColumn {
    pub description: Option<String>,
    pub columns: IndexMap<String, SqlxColumn>,
    pub policy_tags: Vec<String>,
}

/// The `bigquery: {...}` block (and its top-level spellings).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SqlxBigQuery {
    pub partition_by: Option<String>,
    pub cluster_by: Vec<String>,
    pub labels: IndexMap<String, String>,
    pub require_partition_filter: Option<bool>,
    pub partition_expiration_days: Option<String>,
    pub update_partition_filter: Option<String>,
}

/// The `assertions: {...}` block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SqlxAssertions {
    pub unique_key: Vec<String>,
    pub unique_keys: Vec<Vec<String>>,
    pub non_null: Vec<String>,
    pub row_conditions: Vec<String>,
    /// Each claim of the block as written, one per list entry, with where it is written. The four
    /// lists above drop what is computed; these keep it, marked unresolved.
    #[serde(default)]
    pub items: Vec<SqlxAssertionItem>,
}

/// Which config key an [`SqlxAssertionItem`] was written under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SqlxAssertionKind {
    /// The whole `assertions` value, when it is not an object literal.
    Block,
    NonNull,
    /// `uniqueKey`: one key (a column, or the columns of a composite key).
    UniqueKey,
    /// An entry of `uniqueKeys`: one key.
    UniqueKeys,
    /// An entry of `rowConditions`.
    RowConditions,
}

/// One claim of an `assertions` block (or the top-level incremental `uniqueKey`), read without
/// running the config.
///
/// `expression` is the text as written (`"id"`, `["a", "b"]`, `vars.keys`) and `span` its byte
/// range in the config block given to [`parse_sqlx_config`]. A claim that is computed, or is not
/// the shape its key takes, has `unresolved` set to why and no `columns` or `condition`: what it
/// states is not known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlxAssertionItem {
    pub kind: SqlxAssertionKind,
    pub expression: String,
    pub span: Option<std::ops::Range<usize>>,
    /// The column of a `nonNull` entry, or the columns of one key.
    pub columns: Vec<String>,
    /// A `rowConditions` entry.
    pub condition: Option<String>,
    pub unresolved: Option<String>,
}

/// What a config block says, read without running it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SqlxConfig {
    /// `type` (`table`, `view`, `incremental`, `operations`, `assertion`, `declaration`, `test`).
    pub action_type: Option<String>,
    pub schema: Option<String>,
    pub database: Option<String>,
    pub name: Option<String>,
    pub tags: Vec<String>,
    pub disabled: Option<bool>,
    pub protected: Option<bool>,
    pub has_output: Option<bool>,
    pub description: Option<String>,
    pub columns: IndexMap<String, SqlxColumn>,
    pub dependencies: Vec<SqlxDependency>,
    pub bigquery: SqlxBigQuery,
    pub assertions: SqlxAssertions,
    /// A top-level `uniqueKey` (incremental tables).
    pub unique_key: Vec<String>,
    /// The top-level `uniqueKey` as written: the merge key of an incremental table, which
    /// Dataform does not check.
    #[serde(default)]
    pub merge_key: Option<SqlxAssertionItem>,
    /// Keys whose values are computed (only known by running the project).
    pub computed: Vec<String>,
    /// What Dataform's compiler would reject: an unknown type or a key the type does not accept.
    pub problems: Vec<String>,
    /// The whole config as read.
    pub raw: IndexMap<String, JsValue>,
}

impl SqlxConfig {
    /// The action type, `table` when none is given.
    pub fn effective_type(&self) -> &str {
        self.action_type.as_deref().unwrap_or("table")
    }
}

const COMMON_CONFIG_KEYS: &[&str] = &[
    "additionalOptions",
    "assertions",
    "bigquery",
    "columns",
    "database",
    "dataset",
    "dependOnDependencyAssertions",
    "dependencies",
    "dependencyTargets",
    "description",
    "disabled",
    "filename",
    "hermetic",
    "iceberg",
    "incrementalPredicates",
    "labels",
    "metadata",
    "name",
    "preserveGovernanceControls",
    "project",
    "protected",
    "requirePartitionFilter",
    "schema",
    "tags",
    "type",
];

/// Whether Dataform knows `key` as a config key of some action type (`table`, `view`,
/// `incremental`, `assertion`, `operations`, `declaration`). A key outside every type is a
/// property Dataform's JavaScript `declare()` ignores (`primaryKey`, a team's own metadata); a key
/// of another type (`uniqueKey`, `partitionBy`) still changes what the action means.
pub fn is_known_config_key(key: &str) -> bool {
    COMMON_CONFIG_KEYS.contains(&key)
        || [
            "table",
            "view",
            "incremental",
            "assertion",
            "operations",
            "declaration",
        ]
        .iter()
        .any(|kind| type_keys(kind).is_some_and(|keys| keys.contains(&key)))
}

fn type_keys(action_type: &str) -> Option<&'static [&'static str]> {
    Some(match action_type {
        "table" | "test" => &[
            "clusterBy",
            "fileName",
            "partitionBy",
            "partitionExpirationDays",
            "reservation",
        ],
        "view" => &[
            "clusterBy",
            "fileName",
            "materialized",
            "partitionBy",
            "reservation",
        ],
        "incremental" => &[
            "clusterBy",
            "fileName",
            "incrementalStrategy",
            "onSchemaChange",
            "partitionBy",
            "partitionExpirationDays",
            "reservation",
            "uniqueKey",
            "updatePartitionFilter",
        ],
        "assertion" => &["fileName", "reservation"],
        "operations" => &["fileName", "hasOutput", "reservation"],
        "declaration" => &[],
        _ => return None,
    })
}

fn unique(items: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    items
        .into_iter()
        .filter(|i| seen.insert(i.clone()))
        .collect()
}

fn literal_string(
    map: &IndexMap<String, JsValue>,
    key: &str,
    computed: &mut Vec<String>,
) -> Option<String> {
    match map.get(key)? {
        JsValue::String(s) => Some(s.clone()),
        _ => {
            computed.push(key.to_string());
            None
        }
    }
}

fn literal_bool(
    map: &IndexMap<String, JsValue>,
    key: &str,
    computed: &mut Vec<String>,
) -> Option<bool> {
    match map.get(key)? {
        JsValue::Bool(b) => Some(*b),
        _ => {
            computed.push(key.to_string());
            None
        }
    }
}

fn literal_list(
    map: &IndexMap<String, JsValue>,
    key: &str,
    path: &str,
    computed: &mut Vec<String>,
) -> Vec<String> {
    match map.get(key) {
        None => Vec::new(),
        Some(value) => value.string_list().unwrap_or_else(|| {
            computed.push(format!("{path}{key}"));
            Vec::new()
        }),
    }
}

fn read_columns(value: &JsValue) -> IndexMap<String, SqlxColumn> {
    let mut out = IndexMap::new();
    if let Some(map) = value.as_object() {
        for (name, doc) in map {
            let column = match doc {
                JsValue::String(text) => SqlxColumn {
                    description: Some(text.clone()),
                    ..SqlxColumn::default()
                },
                JsValue::Object(fields) => SqlxColumn {
                    description: fields
                        .get("description")
                        .and_then(|d| d.as_str())
                        .map(str::to_string),
                    columns: fields.get("columns").map(read_columns).unwrap_or_default(),
                    policy_tags: fields
                        .get("bigqueryPolicyTags")
                        .and_then(JsValue::string_list)
                        .unwrap_or_default(),
                },
                _ => SqlxColumn::default(),
            };
            out.insert(name.clone(), column);
        }
    }
    out
}

fn read_dependency(value: &JsValue) -> SqlxDependency {
    match value {
        JsValue::String(name) => SqlxDependency::Name(name.clone()),
        JsValue::Object(map) => {
            let get = |k: &str| map.get(k).and_then(|v| v.as_str()).map(str::to_string);
            match get("name") {
                Some(name) => SqlxDependency::Target(RefTarget {
                    database: get("database").or_else(|| get("project")),
                    schema: get("schema").or_else(|| get("dataset")),
                    name,
                }),
                None => SqlxDependency::Computed(format!("{value:?}")),
            }
        }
        JsValue::Expression(text) => SqlxDependency::Computed(text.clone()),
        other => SqlxDependency::Computed(format!("{other:?}")),
    }
}

fn unique_keys(value: &JsValue) -> Option<Vec<Vec<String>>> {
    value
        .as_array()?
        .iter()
        .map(|entry| match entry {
            JsValue::Object(map) => map.get("uniqueKey").and_then(JsValue::string_list),
            other => other.string_list(),
        })
        .collect()
}

type ByteRange = std::ops::Range<usize>;

/// The text written in `range`, or the value spelled out when its place is not known.
fn written_text(text: &str, range: Option<&ByteRange>, value: &JsValue) -> String {
    match range.and_then(|r| text.get(r.clone())) {
        Some(written) => written.trim().to_string(),
        None => match value {
            JsValue::Expression(e) => e.clone(),
            other => other.to_json().to_string(),
        },
    }
}

/// The columns of one key: a column name, or a non-empty list of them.
fn key_columns_of(value: &JsValue) -> std::result::Result<Vec<String>, String> {
    match value {
        JsValue::String(s) => Ok(vec![s.clone()]),
        JsValue::Array(items) if items.is_empty() => {
            Err("an empty key lists no columns, so it states nothing".to_string())
        }
        JsValue::Array(items) => items
            .iter()
            .map(|i| i.as_str().map(str::to_string))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| "a column of the key is computed or not a string".to_string()),
        JsValue::Expression(_) => Err("the key is computed, so its columns are not known".into()),
        _ => Err("not a column name or a list of column names".to_string()),
    }
}

/// Each entry of a list value with where it is written; a value that is not a list is one entry.
fn list_entries<'v>(
    text: &str,
    value: &'v JsValue,
    range: Option<&ByteRange>,
) -> Vec<(&'v JsValue, Option<ByteRange>)> {
    match value {
        JsValue::Array(items) => {
            let ranges = range
                .and_then(|r| lenient_array_ranges(text, r.start))
                .filter(|ranges| ranges.len() == items.len());
            items
                .iter()
                .enumerate()
                .map(|(i, item)| {
                    let at = match &ranges {
                        Some(ranges) => Some(ranges[i].clone()),
                        None => range.cloned(),
                    };
                    (item, at)
                })
                .collect()
        }
        other => vec![(other, range.cloned())],
    }
}

/// The claims written in one `assertions` block, or as the top-level `uniqueKey`.
///
/// `ranges` are the byte ranges of the block's entries in `text`; `lead` is the width of the
/// whitespace `text` had in front of it in the block the caller passed, added to every span.
fn read_assertion_items(
    text: &str,
    lead: usize,
    block: &IndexMap<String, JsValue>,
    ranges: Option<&[(String, ByteRange)]>,
) -> Vec<SqlxAssertionItem> {
    let mut items = Vec::new();
    let place = |range: Option<ByteRange>| range.map(|r| r.start + lead..r.end + lead);
    let mut push =
        |kind: SqlxAssertionKind,
         value: &JsValue,
         range: Option<ByteRange>,
         read: std::result::Result<(Vec<String>, Option<String>), String>| {
            let (columns, condition, unresolved) = match read {
                Ok((columns, condition)) => (columns, condition, None),
                Err(reason) => (Vec::new(), None, Some(reason)),
            };
            items.push(SqlxAssertionItem {
                kind,
                expression: written_text(text, range.as_ref(), value),
                span: place(range),
                columns,
                condition,
                unresolved,
            });
        };
    for (key, kind) in [
        ("nonNull", SqlxAssertionKind::NonNull),
        ("uniqueKey", SqlxAssertionKind::UniqueKey),
        ("uniqueKeys", SqlxAssertionKind::UniqueKeys),
        ("rowConditions", SqlxAssertionKind::RowConditions),
    ] {
        let Some(value) = block.get(key) else {
            continue;
        };
        let range = ranges
            .and_then(|r| r.iter().rev().find(|(k, _)| k == key))
            .map(|(_, r)| r.clone());
        match kind {
            SqlxAssertionKind::UniqueKey => {
                let read = key_columns_of(value).map(|columns| (columns, None));
                push(kind, value, range, read);
            }
            SqlxAssertionKind::UniqueKeys => {
                if matches!(value, JsValue::Array(_)) {
                    for (entry, at) in list_entries(text, value, range.as_ref()) {
                        let key = match entry {
                            JsValue::Object(map) => match map.get("uniqueKey") {
                                Some(inner) => key_columns_of(inner),
                                None => Err("a `uniqueKeys` entry names no `uniqueKey`".into()),
                            },
                            other => key_columns_of(other),
                        };
                        push(kind, entry, at, key.map(|columns| (columns, None)));
                    }
                } else {
                    let reason = "`uniqueKeys` is computed or not a list, so how many keys it states, and which, is not known";
                    push(kind, value, range, Err(reason.to_string()));
                }
            }
            _ => {
                let computed =
                    "the list is computed, so how many entries it states, and which, is not known";
                if matches!(value, JsValue::Expression(_)) {
                    push(kind, value, range, Err(computed.to_string()));
                    continue;
                }
                for (entry, at) in list_entries(text, value, range.as_ref()) {
                    let read = match entry {
                        JsValue::String(s) if kind == SqlxAssertionKind::NonNull => {
                            Ok((vec![s.clone()], None))
                        }
                        JsValue::String(s) => Ok((Vec::new(), Some(s.clone()))),
                        JsValue::Expression(_) => Err("the entry is computed".to_string()),
                        _ => Err("the entry is not a string".to_string()),
                    };
                    push(kind, entry, at, read);
                }
            }
        }
    }
    items
}

/// Read a `config { ... }` block (or just its `{ ... }`) without running it. An empty block,
/// `tags: []`, trailing commas, unquoted keys, single-quoted strings and `//` comments are fine;
/// computed values are listed in [`SqlxConfig::computed`].
pub fn parse_sqlx_config(config_block: &str) -> Result<SqlxConfig> {
    let text = config_block.trim();
    if text.is_empty() {
        return Ok(SqlxConfig::default());
    }
    let start = if text
        .get(..6)
        .is_some_and(|head| head.eq_ignore_ascii_case("config"))
    {
        6
    } else {
        0
    };
    let rest = text[start..].trim_start();
    if !rest.starts_with('{') {
        return Err(SqlError::Sqlx(
            "a config block must be an object in braces".to_string(),
        ));
    }
    let offset = text.len() - rest.len();
    let (value, end) = parse_lenient(text, offset).ok_or_else(|| {
        SqlError::Sqlx("the config block is not a readable JavaScript object".to_string())
    })?;
    let trailing = crate::js::strip_comments(&text[end..]);
    if !trailing.trim().is_empty() {
        return Err(SqlError::Sqlx(
            "unexpected text after the config object".to_string(),
        ));
    }
    let JsValue::Object(map) = value else {
        return Err(SqlError::Sqlx(
            "a config block must be an object in braces".to_string(),
        ));
    };
    let mut config = SqlxConfig::default();
    let mut computed = Vec::new();
    let lead = config_block.len() - config_block.trim_start().len();
    let top_ranges = lenient_object_ranges(text, offset);
    let range_of = |key: &str| -> Option<ByteRange> {
        top_ranges
            .as_ref()?
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, r)| r.clone())
    };
    config.action_type = literal_string(&map, "type", &mut computed);
    config.schema = literal_string(&map, "schema", &mut computed)
        .or_else(|| literal_string(&map, "dataset", &mut computed));
    config.database = literal_string(&map, "database", &mut computed)
        .or_else(|| literal_string(&map, "project", &mut computed));
    config.name = literal_string(&map, "name", &mut computed);
    config.tags = unique(literal_list(&map, "tags", "", &mut computed));
    config.disabled = literal_bool(&map, "disabled", &mut computed);
    config.protected = literal_bool(&map, "protected", &mut computed);
    config.has_output = literal_bool(&map, "hasOutput", &mut computed);
    config.description = literal_string(&map, "description", &mut computed);
    if let Some(columns) = map.get("columns") {
        if columns.as_object().is_none() {
            computed.push("columns".to_string());
        }
        config.columns = read_columns(columns);
    }
    match map
        .get("dependencies")
        .or_else(|| map.get("dependencyTargets"))
    {
        Some(JsValue::Array(items)) => {
            config.dependencies = items.iter().map(read_dependency).collect()
        }
        Some(single @ (JsValue::String(_) | JsValue::Object(_))) => {
            config.dependencies = vec![read_dependency(single)]
        }
        Some(_) => computed.push("dependencies".to_string()),
        None => {}
    }
    let bq_map = match map.get("bigquery") {
        Some(JsValue::Object(m)) => Some(m.clone()),
        Some(_) => {
            computed.push("bigquery".to_string());
            None
        }
        None => None,
    };
    let empty = IndexMap::new();
    let bq = bq_map.as_ref().unwrap_or(&empty);
    let mut bigquery = SqlxBigQuery {
        partition_by: literal_string(bq, "partitionBy", &mut computed),
        cluster_by: literal_list(bq, "clusterBy", "bigquery.", &mut computed),
        require_partition_filter: literal_bool(bq, "requirePartitionFilter", &mut computed),
        update_partition_filter: literal_string(bq, "updatePartitionFilter", &mut computed),
        partition_expiration_days: bq.get("partitionExpirationDays").map(|v| match v {
            JsValue::Number(n) => n.clone(),
            other => format!("{other:?}"),
        }),
        labels: IndexMap::new(),
    };
    for (key, source) in [("labels", bq.get("labels")), ("labels", map.get("labels"))] {
        if let Some(JsValue::Object(labels)) = source {
            for (k, v) in labels {
                match v.as_str() {
                    Some(s) => {
                        bigquery.labels.insert(k.clone(), s.to_string());
                    }
                    None => computed.push(format!("{key}.{k}")),
                }
            }
        }
    }
    // Dataform 3 also accepts these at the top level
    if bigquery.partition_by.is_none() {
        bigquery.partition_by = literal_string(&map, "partitionBy", &mut computed);
    }
    if bigquery.cluster_by.is_empty() {
        bigquery.cluster_by = literal_list(&map, "clusterBy", "", &mut computed);
    }
    if bigquery.update_partition_filter.is_none() {
        bigquery.update_partition_filter =
            literal_string(&map, "updatePartitionFilter", &mut computed);
    }
    if bigquery.require_partition_filter.is_none() {
        bigquery.require_partition_filter =
            literal_bool(&map, "requirePartitionFilter", &mut computed);
    }
    config.bigquery = bigquery;
    match map.get("assertions") {
        Some(JsValue::Object(a)) => {
            config.assertions.unique_key =
                literal_list(a, "uniqueKey", "assertions.", &mut computed);
            if let Some(keys) = a.get("uniqueKeys") {
                match unique_keys(keys) {
                    Some(keys) => config.assertions.unique_keys = keys,
                    None => computed.push("assertions.uniqueKeys".to_string()),
                }
            }
            config.assertions.non_null = literal_list(a, "nonNull", "assertions.", &mut computed);
            config.assertions.row_conditions =
                literal_list(a, "rowConditions", "assertions.", &mut computed);
            let block = range_of("assertions");
            let inner = block
                .as_ref()
                .and_then(|r| lenient_object_ranges(text, r.start));
            config.assertions.items = read_assertion_items(text, lead, a, inner.as_deref());
        }
        Some(other) => {
            computed.push("assertions".to_string());
            let range = range_of("assertions");
            config.assertions.items.push(SqlxAssertionItem {
                kind: SqlxAssertionKind::Block,
                expression: written_text(text, range.as_ref(), other),
                span: range.map(|r| r.start + lead..r.end + lead),
                columns: Vec::new(),
                condition: None,
                unresolved: Some(
                    "the assertions block is not an object literal, so which claims it states is not known"
                        .to_string(),
                ),
            });
        }
        None => {}
    }
    config.unique_key = literal_list(&map, "uniqueKey", "", &mut computed);
    if let Some(value) = map.get("uniqueKey") {
        let only: IndexMap<String, JsValue> =
            IndexMap::from([("uniqueKey".to_string(), value.clone())]);
        let ranges: Vec<(String, ByteRange)> = range_of("uniqueKey")
            .map(|r| ("uniqueKey".to_string(), r))
            .into_iter()
            .collect();
        config.merge_key = read_assertion_items(text, lead, &only, Some(&ranges))
            .into_iter()
            .next();
    }
    // problems Dataform's compiler reports
    if map.contains_key("type") && config.action_type.is_some() {
        let declared = config.action_type.as_deref().unwrap_or("table");
        if type_keys(declared).is_none() {
            config.problems.push(format!(
                "type '{declared}' is not an action type Dataform recognizes"
            ));
        }
    }
    let type_is_known = !computed.iter().any(|c| c == "type");
    if type_is_known && config.problems.is_empty() {
        let declared = config.effective_type().to_string();
        if let Some(extra) = type_keys(&declared) {
            for key in map.keys() {
                if !COMMON_CONFIG_KEYS.contains(&key.as_str()) && !extra.contains(&key.as_str()) {
                    config.problems.push(format!(
                        "config key '{key}' is not accepted for type '{declared}'"
                    ));
                }
            }
        }
    }
    // @dataform/core 3.0.71 rejects a declaration's assertions block with anything in it (even
    // `{nonNull: []}`); `assertions: {}` passes. The keys in it are still read as the claim.
    if type_is_known && config.effective_type() == "declaration" {
        if let Some(JsValue::Object(block)) = map.get("assertions") {
            if !block.is_empty() {
                config.problems.push(
                    "config key 'assertions' must be empty ({}) for type 'declaration'".to_string(),
                );
            }
        }
    }
    config.computed = unique(computed);
    config.raw = map;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_sqlx() {
        assert!(looks_like_sqlx("config { type: \"table\" }\nSELECT 1"));
        assert!(looks_like_sqlx("SELECT * FROM ${ref(\"t\")}"));
        assert!(looks_like_sqlx("  input \"a\" {\n SELECT 1 }"));
        assert!(!looks_like_sqlx("SELECT 1 -- config"));
        assert!(!looks_like_sqlx("SELECT '{config}'"));
    }

    #[test]
    fn decodes_bytes() {
        assert_eq!(decode_sqlx_bytes(b"\xEF\xBB\xBFconfig {}"), "config {}");
        assert_eq!(
            decode_sqlx_bytes(b"caf\xE9 \x93q\x94"),
            "caf\u{e9} \u{201c}q\u{201d}"
        );
        assert_eq!(decode_sqlx_bytes("é".as_bytes()), "é");
    }

    #[test]
    fn splits_sections_with_js_comments() {
        let text = "config {\n  type: \"table\", // don't { break\n  tags: ['a'] /* } */\n}\njs {\n const x = '}';\n}\nSELECT ${ref(\"t\")} -- it's\npre_operations { SET x = 1 }\ninput \"src\" { SELECT 1 }\n";
        let sections = split_sqlx_sections(text).unwrap();
        let kinds: Vec<_> = sections.iter().map(|s| s.kind.clone()).collect();
        assert_eq!(
            kinds,
            vec![
                SqlxSectionKind::Config,
                SqlxSectionKind::Sql,
                SqlxSectionKind::Js,
                SqlxSectionKind::Sql,
                SqlxSectionKind::PreOperations,
                SqlxSectionKind::Sql,
                SqlxSectionKind::Input("src".into()),
                SqlxSectionKind::Sql,
            ]
        );
        let joined: String = sections.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(joined, text);
        assert!(sections[0].body().contains("tags"));
        assert!(split_sqlx_sections("config { type: 'x'").is_err());
    }

    #[test]
    fn comment_spans_skip_strings_and_interpolations() {
        let sql = "SELECT '--x', ${ref('a--b')} -- c\n/* d */ # e\n";
        let spans = sql_comment_spans(sql);
        assert_eq!(spans.len(), 2);
        assert_eq!(&sql[spans[0].0..spans[0].1], "-- c");
        assert_eq!(&sql[spans[1].0..spans[1].1], "/* d */");
        assert_eq!(
            defuse_comment_templates("-- ${x}\nSELECT ${y}"),
            "-- $ {x}\nSELECT ${y}"
        );
    }

    #[test]
    fn comment_spans_step_over_multibyte_characters() {
        let sql = "SELECT '\u{20ac}', \"caf\u{e9}\", `na\u{ef}ve`, \u{e9}t\u{e9} # \u{e9}\n-- \u{e9}\n'\\\u{e9}' /* \u{20ac} */ '''\u{20ac}'''";
        let spans = sql_comment_spans(sql);
        assert_eq!(spans.len(), 2);
        assert_eq!(&sql[spans[0].0..spans[0].1], "-- \u{e9}");
        assert_eq!(&sql[spans[1].0..spans[1].1], "/* \u{20ac} */");
    }

    #[test]
    fn masks_and_restores() {
        let sql = "SELECT * FROM ${ref(\"ds\", \"t\")} AS t -- ${ref(\"ignored\")}\n# ${ref(\"evaluated\")}\nWHERE ${when(incremental(), \"ts > 1 AND\")} x = 1";
        let masked = mask_sqlx(sql).unwrap();
        assert_eq!(masked.restorations.len(), 3);
        assert!(masked.masked.contains("FROM __sqlx_token_000__ AS t"));
        assert!(masked.masked.contains("-- ${ref(\"ignored\")}"));
        assert!(masked.masked.contains("WHERE __sqlx_token_002__ AND x = 1"));
        let targets: Vec<_> = masked.refs.iter().filter_map(RefCall::target).collect();
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].schema.as_deref(), Some("ds"));
        assert_eq!(targets[1].name, "evaluated");
        assert!(masked.refs.iter().any(|r| r.function == RefFunction::When));
        assert_eq!(restore_sqlx(&masked, &masked.masked).unwrap(), sql);
        // a rewrite that keeps every sentinel once restores
        let rewritten = masked.masked.replace("AS t", "AS u");
        assert!(restore_sqlx(&masked, &rewritten)
            .unwrap()
            .contains("${ref(\"ds\", \"t\")} AS u"));
        // Opaque interpolations still require exactly one copy.
        let lost = masked.masked.replace("__sqlx_token_002__", "x");
        assert!(matches!(
            restore_sqlx(&masked, &lost),
            Err(SqlError::SqlxRestoration(_))
        ));
        let dup = format!("{} {}", masked.masked, "__sqlx_token_002__");
        assert!(restore_sqlx(&masked, &dup).is_err());
        // separating a `whole` sentinel from its connective refuses
        let separated = masked
            .masked
            .replace("__sqlx_token_002__ AND", "__sqlx_token_002__ OR");
        assert!(restore_sqlx(&masked, &separated).is_err());
    }

    #[test]
    fn masked_locations_include_synthetic_separators() {
        let sql = "SELECT * FROM t${' WHERE x'}${' AND y'}LIMIT 1";
        let (masked, map) = mask_sqlx_with_spans(sql).unwrap();
        let start = masked.masked.find(" WHERE").unwrap();
        let limit = masked.masked.find("LIMIT").unwrap();
        assert_eq!(map.original_offset(start), sql.find("${").unwrap());
        assert_eq!(map.original_offset(limit - 1), sql.rfind("${").unwrap());
        assert_eq!(map.original_offset(limit), sql.find("LIMIT").unwrap());
    }

    #[test]
    fn masked_locations_cover_whole_replacements_and_original_gaps() {
        let sql = r#"SELECT 'λ', ${x} FROM ${ref(
            "a_long_table_name")} ${when(flag, 'WHERE n > 0')} LIMIT 3"#;
        let (masked, map) = mask_sqlx_with_spans(sql).unwrap();
        assert_eq!(masked, mask_sqlx(sql).unwrap());
        for text in ["SELECT", "λ", "FROM", " LIMIT", "3"] {
            assert_eq!(
                map.original_offset(masked.masked.find(text).unwrap()),
                sql.find(text).unwrap()
            );
        }
        for r in &masked.restorations {
            let start = masked.masked.find(&r.token).unwrap();
            assert_eq!(map.original_offset(start), r.span.start);
            assert_eq!(map.original_offset(start + r.token.len() - 1), r.span.start);
            assert_eq!(map.original_offset(start + r.token.len()), r.span.end);
        }
        assert_eq!(
            map.original_offset(masked.masked.find("WHERE").unwrap()),
            sql.find("${when").unwrap()
        );
        assert_eq!(map.original_offset(masked.masked.len()), sql.len());
    }

    #[test]
    fn masks_clause_interpolations() {
        let m = mask_sqlx(
            "SELECT * FROM t ${when(incremental(), `WHERE ts > (SELECT MAX(ts) FROM ${self()})`)}",
        )
        .unwrap();
        assert!(
            m.masked.ends_with("WHERE __sqlx_token_000__"),
            "{}",
            m.masked
        );
        assert!(m
            .refs
            .iter()
            .any(|r| r.function == RefFunction::SelfRef && r.nested));
        assert_eq!(restore_sqlx(&m, &m.masked).unwrap(), m.original);
        let m =
            mask_sqlx("SELECT * FROM t WHERE a > 0 ${when(incremental(), \"AND b > 1\")}").unwrap();
        assert!(
            m.masked.contains("a > 0 AND __sqlx_token_000__"),
            "{}",
            m.masked
        );
        let restored = restore_sqlx(&m, &m.masked.replace("a > 0 AND", "a > 0\n  AND")).unwrap();
        assert!(restored.contains("${when("));
        let m = mask_sqlx("SELECT 1 ${\"ORDER BY x\"}").unwrap();
        assert!(m.masked.ends_with("ORDER BY __sqlx_token_000__"));
    }

    #[test]
    fn sentinels_avoid_existing_text_and_backticks_restore() {
        let m = mask_sqlx("SELECT '__sqlx_token_000__', ${x}").unwrap();
        assert_eq!(m.restorations[0].token, "__sqlx_token_001__");
        let m = mask_sqlx("SELECT * FROM ${ref('t')}").unwrap();
        let quoted = m
            .masked
            .replace("__sqlx_token_000__", "`__sqlx_token_000__`");
        assert_eq!(restore_sqlx(&m, &quoted).unwrap(), m.original);
        let m = mask_sqlx("SELECT REGEXP_EXTRACT(a, r'\\d$1') FROM ${ref('t')}").unwrap();
        assert_eq!(restore_sqlx(&m, &m.masked).unwrap(), m.original);
    }

    #[test]
    fn relation_references() {
        assert!(is_table_reference("${ref(\"t\")}"));
        assert!(is_table_reference("${ ref('d', 't') }"));
        assert!(is_table_reference("${self()}"));
        assert!(is_table_reference("${ref({schema: 's', name: 't'})}"));
        assert!(is_relation_reference(
            "${ref({schema: vars.S, name: \"t\"})}"
        ));
        assert!(is_relation_reference("${resolve(\"t\")}"));
        assert!(!is_relation_reference("${ref(\"t\") + \" OR x\"}"));
        assert!(!is_relation_reference("${ref(a /* ( */) + x)}"));
        assert!(!is_relation_reference("${when(incremental(), \"x\")}"));
        let m = mask_sqlx("SELECT * FROM ${ref('t')} WHERE ${\"x OR y\"}").unwrap();
        assert_eq!(m.opaque_tokens(), vec!["__sqlx_token_001__".to_string()]);
    }

    #[test]
    fn content_masking_and_problems() {
        let a = mask_sqlx_by_content("SELECT * FROM ${ref('t')}").unwrap();
        let b = mask_sqlx_by_content("SELECT x FROM ${ref('t')} AS y").unwrap();
        let sentinel = content_sentinel("${ref('t')}");
        assert!(a.contains(&sentinel) && b.contains(&sentinel));
        assert_eq!(sentinel.len(), "__sqlx_".len() + 16 + 2);
        assert_eq!(
            dynamic_sentinels("SELECT ${x}, ${ref('t')}").unwrap(),
            vec![content_sentinel("${x}")]
        );
        assert_eq!(
            masked_template_problem(&["SELECT __sqlx_token_000__"]),
            Some(LOADER_TOKEN_REASON)
        );
        assert_eq!(
            masked_template_problem(&[&format!("SELECT '{sentinel}'")]),
            Some(STRING_REASON)
        );
        assert_eq!(
            masked_template_problem(&[&format!("SELECT * FROM {sentinel}")]),
            None
        );
        assert_eq!(with_preserved_whitespace("  a \n", "b"), "  b \n");
        assert_eq!(with_preserved_whitespace("  a \n", ""), "  a \n");
    }

    #[test]
    fn parses_config_blocks() {
        let config = parse_sqlx_config(
            r#"config {
  type: 'incremental', // it's incremental {
  schema: "analytics",
  name: `daily`,
  tags: ["a", 'b',],
  disabled: false,
  description: "Daily rollup",
  columns: { id: "the key", payload: { description: "nested", columns: { x: "inner" }, bigqueryPolicyTags: ["p"] } },
  dependencies: ["dep_one", {name: "dep_two", schema: "raw"}],
  uniqueKey: ["id"],
  bigquery: { partitionBy: "DATE(ts)", clusterBy: ["id", "kind"], labels: { team: "data" } },
  assertions: { uniqueKey: ["id"], uniqueKeys: [["a", "b"], {uniqueKey: ["c"]}], nonNull: "id", rowConditions: ["x > 0"] },
}"#,
        )
        .unwrap();
        assert_eq!(config.action_type.as_deref(), Some("incremental"));
        assert_eq!(config.schema.as_deref(), Some("analytics"));
        assert_eq!(config.name.as_deref(), Some("daily"));
        assert_eq!(config.tags, vec!["a", "b"]);
        assert_eq!(config.disabled, Some(false));
        assert_eq!(
            config.columns["payload"].columns["x"]
                .description
                .as_deref(),
            Some("inner")
        );
        assert_eq!(config.columns["payload"].policy_tags, vec!["p"]);
        assert_eq!(config.dependencies.len(), 2);
        assert!(
            matches!(&config.dependencies[1], SqlxDependency::Target(t) if t.schema.as_deref() == Some("raw"))
        );
        assert_eq!(config.bigquery.partition_by.as_deref(), Some("DATE(ts)"));
        assert_eq!(config.bigquery.cluster_by, vec!["id", "kind"]);
        assert_eq!(config.bigquery.labels["team"], "data");
        assert_eq!(
            config.assertions.unique_keys,
            vec![
                vec!["a".to_string(), "b".to_string()],
                vec!["c".to_string()]
            ]
        );
        assert_eq!(config.assertions.non_null, vec!["id"]);
        assert_eq!(config.assertions.row_conditions, vec!["x > 0"]);
        assert_eq!(config.unique_key, vec!["id"]);
        assert!(config.problems.is_empty(), "{:?}", config.problems);
        assert!(config.computed.is_empty(), "{:?}", config.computed);
    }

    #[test]
    fn tolerates_empty_and_computed_configs() {
        assert_eq!(parse_sqlx_config("").unwrap(), SqlxConfig::default());
        let c = parse_sqlx_config("config {}").unwrap();
        assert_eq!(c.effective_type(), "table");
        let c = parse_sqlx_config("config { tags: [] }").unwrap();
        assert!(c.tags.is_empty());
        let c = parse_sqlx_config(
            "{ schema: dataform.projectConfig.vars.s, type: \"view\", name: \"a\" + suffix }",
        )
        .unwrap();
        assert_eq!(c.schema, None);
        assert!(c.computed.contains(&"schema".to_string()));
        assert!(c.computed.contains(&"name".to_string()));
        let c = parse_sqlx_config("config { type: \"table\", uniqueKey: [\"id\"] }").unwrap();
        assert_eq!(
            c.problems,
            vec!["config key 'uniqueKey' is not accepted for type 'table'"]
        );
        let c = parse_sqlx_config("config { type: \"tabel\" }").unwrap();
        assert_eq!(c.problems.len(), 1);
        assert!(parse_sqlx_config("config { type: ").is_err());
        assert!(parse_sqlx_config("SELECT 1").is_err());
    }

    fn written<'a>(block: &'a str, item: &SqlxAssertionItem) -> &'a str {
        let span = item.span.clone().expect("a span");
        &block[span]
    }

    #[test]
    fn assertion_items_keep_expressions_and_places() {
        let block = "\n  config {\n    type: \"table\",\n    assertions: {\n      nonNull: [\"id\", 'email'],\n      uniqueKey: [\"a\", \"b\"],\n      uniqueKeys: [[\"x\"], {uniqueKey: [\"y\", \"z\"]}],\n      // a comment\n      rowConditions: [\"amount >= 0\", \"status IN ('a', 'b')\"],\n    },\n  }\n";
        let config = parse_sqlx_config(block).unwrap();
        let items = &config.assertions.items;
        let kinds: Vec<_> = items.iter().map(|i| i.kind).collect();
        use SqlxAssertionKind::*;
        assert_eq!(
            kinds,
            vec![
                NonNull,
                NonNull,
                UniqueKey,
                UniqueKeys,
                UniqueKeys,
                RowConditions,
                RowConditions
            ]
        );
        assert!(items.iter().all(|i| i.unresolved.is_none()));
        assert_eq!(items[0].columns, vec!["id"]);
        assert_eq!(written(block, &items[0]), "\"id\"");
        assert_eq!(written(block, &items[1]), "'email'");
        assert_eq!(items[2].columns, vec!["a", "b"]);
        assert_eq!(items[2].expression, "[\"a\", \"b\"]");
        assert_eq!(written(block, &items[2]), "[\"a\", \"b\"]");
        assert_eq!(items[3].columns, vec!["x"]);
        assert_eq!(items[4].columns, vec!["y", "z"]);
        assert_eq!(written(block, &items[4]), "{uniqueKey: [\"y\", \"z\"]}");
        assert_eq!(items[5].condition.as_deref(), Some("amount >= 0"));
        assert_eq!(written(block, &items[6]), "\"status IN ('a', 'b')\"");
        // the lists the loader has always read are unchanged
        assert_eq!(config.assertions.non_null, vec!["id", "email"]);
        assert_eq!(config.assertions.row_conditions.len(), 2);
    }

    #[test]
    fn computed_assertion_entries_stay_unresolved() {
        let block = "{ assertions: { nonNull: [\"id\", cols.second], uniqueKey: vars.key, uniqueKeys: [[\"a\"], [\"b\", prefix + \"c\"], [], keys], rowConditions: conditions } }";
        let config = parse_sqlx_config(block).unwrap();
        let items = &config.assertions.items;
        assert_eq!(items.len(), 8, "{items:#?}");
        assert!(items[0].unresolved.is_none());
        assert_eq!(items[0].columns, vec!["id"]);
        assert!(items[1].unresolved.is_some());
        assert_eq!(items[1].expression, "cols.second");
        assert!(items[1].columns.is_empty());
        assert!(items[2].unresolved.is_some());
        assert_eq!(items[2].expression, "vars.key");
        assert!(items[3].unresolved.is_none());
        assert_eq!(items[3].columns, vec!["a"]);
        assert!(items[4].unresolved.is_some());
        assert_eq!(items[4].expression, "[\"b\", prefix + \"c\"]");
        assert!(items[5].unresolved.as_deref().unwrap().contains("empty"));
        assert!(items[6].unresolved.is_some());
        assert_eq!(items[7].kind, SqlxAssertionKind::RowConditions);
        assert!(items[7].unresolved.is_some());
        assert_eq!(items[7].expression, "conditions");
        assert!(items
            .iter()
            .all(|i| i.unresolved.is_some() == (i.columns.is_empty() && i.condition.is_none())));
    }

    #[test]
    fn a_computed_assertions_block_is_one_unresolved_item() {
        let config = parse_sqlx_config("{ assertions: shared.assertions }").unwrap();
        assert_eq!(config.assertions.items.len(), 1);
        let item = &config.assertions.items[0];
        assert_eq!(item.kind, SqlxAssertionKind::Block);
        assert_eq!(item.expression, "shared.assertions");
        assert!(item.unresolved.is_some());
        let config = parse_sqlx_config("{ type: \"table\" }").unwrap();
        assert!(config.assertions.items.is_empty());
        assert_eq!(config.merge_key, None);
    }

    #[test]
    fn the_incremental_merge_key_is_not_an_assertion_item() {
        let block = "config { type: \"incremental\", uniqueKey: [\"k1\", \"k2\"], assertions: { nonNull: [\"k1\"] } }";
        let config = parse_sqlx_config(block).unwrap();
        let merge = config.merge_key.as_ref().expect("merge key");
        assert_eq!(merge.columns, vec!["k1", "k2"]);
        assert_eq!(written(block, merge), "[\"k1\", \"k2\"]");
        assert_eq!(config.assertions.items.len(), 1);
        assert_eq!(config.assertions.items[0].kind, SqlxAssertionKind::NonNull);
        let computed = parse_sqlx_config("{ type: \"incremental\", uniqueKey: keys }").unwrap();
        assert!(computed.merge_key.unwrap().unresolved.is_some());
    }
}

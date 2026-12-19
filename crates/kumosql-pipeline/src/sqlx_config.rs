//! Edit the `config {}` blocks of Dataform SQLX files in place: a code mod that keeps every byte it
//! does not change.
//!
//! Mirrors `kumosql.sqlx_config`. A config block is a JavaScript object literal. [`find_config`]
//! reads it without running it and keeps the source span of every key and value, so an edit is
//! spliced into the original text. Line endings, indentation, quotes, comments and the
//! trailing-comma habit of everything the edit does not touch stay as they were, and a file whose
//! edit would change nothing is left byte-identical. A computed part (a variable, a call, a
//! template literal with `${...}`, a spread) can be read around, but an edit that touches one is
//! refused, with the file and the reason.
//!
//! The edit language:
//!
//! ```text
//! labels.team = "finance" where type in (table, view)
//! tags += "finance"; tags -= "old"
//! delete bigquery.labels.tmp where name ~ "^stg_" and tags has "pii"
//! ```
//!
//! `labels.` is an alias for `bigquery.labels.`. Files with `type: "assertion"` are never edited
//! unless the where clause names that type. [`plan_edit`] only reads; [`apply_plan`] and
//! [`apply_saved_plan`] write atomically, re-reading each file to check that only the intended keys
//! changed, and refuse a file that changed since it was planned.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::js_tokens::{tokens, Token, TokenKind};

pub const PLAN_KIND: &str = "kumosql-sqlx-config-plan";
pub const PLAN_VERSION: u64 = 1;
/// Dataform's ITableConfig (tables, views and incremental tables) is the only config with
/// `bigquery.labels`.
pub const LABEL_TYPES: [&str; 3] = ["table", "view", "incremental"];
pub const ACTION_TYPES: [&str; 7] = [
    "table",
    "view",
    "incremental",
    "assertion",
    "operations",
    "declaration",
    "test",
];
const BOM: &[u8] = b"\xef\xbb\xbf";

// ------------------------------------------------------------------------------ errors

/// The text is not a JavaScript object literal this reader understands; `position` is a byte
/// offset into it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ConfigSyntaxError {
    pub message: String,
    pub position: usize,
}

fn syntax(message: impl Into<String>, position: usize) -> ConfigSyntaxError {
    ConfigSyntaxError {
        message: message.into(),
        position,
    }
}

/// A command that does not parse, with the byte offset where it went wrong.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct CommandError {
    pub message: String,
    pub position: usize,
}

fn command_error(message: impl Into<String>, position: usize) -> CommandError {
    CommandError {
        message: message.into(),
        position,
    }
}

// ------------------------------------------------------------------------------ parsing

/// A literal value of the block.
#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    Str(String),
    Num(f64),
    Bool(bool),
    Null,
}

/// A node of the block with its byte span.
#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    /// A literal; `quote` is a string's quote.
    Scalar {
        start: usize,
        end: usize,
        value: Literal,
        quote: String,
    },
    /// Only known by running the project, with a short reason.
    Computed {
        start: usize,
        end: usize,
        reason: String,
    },
    /// An object or array literal; `start` is the opening bracket, `end` just after the close.
    Container {
        object: bool,
        start: usize,
        end: usize,
        entries: Vec<Entry>,
    },
}

impl Node {
    pub fn start(&self) -> usize {
        match self {
            Node::Scalar { start, .. }
            | Node::Computed { start, .. }
            | Node::Container { start, .. } => *start,
        }
    }

    pub fn end(&self) -> usize {
        match self {
            Node::Scalar { end, .. } | Node::Computed { end, .. } | Node::Container { end, .. } => {
                *end
            }
        }
    }

    fn entries(&self) -> &[Entry] {
        match self {
            Node::Container { entries, .. } => entries,
            _ => &[],
        }
    }

    fn is_object(&self) -> bool {
        matches!(self, Node::Container { object: true, .. })
    }
}

/// What an entry of a container is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    Member,
    Item,
    Spread,
    ComputedKey,
}

/// An object member or array item; also a spread or a computed key.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub kind: EntryKind,
    pub start: usize,
    pub value: Node,
    pub key: Option<String>,
    /// `""` for a bare name, else the quote the key is written in.
    pub key_quote: String,
    /// Offset of the comma written after it.
    pub comma: Option<usize>,
}

impl Entry {
    pub fn end(&self) -> usize {
        self.value.end()
    }
}

fn decode(text: &str, token: &Token) -> Result<String, ConfigSyntaxError> {
    static BRACED: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"^\{([0-9a-fA-F]{1,6})\}").expect("valid"));
    static PLAIN: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"^[0-9a-fA-F]{4}").expect("valid"));
    let quote = text[token.start..].chars().next().unwrap_or('"');
    let body = &text[token.start + 1..token.end.saturating_sub(1).max(token.start + 1)];
    let chars: Vec<char> = body.chars().collect();
    let mut out = String::new();
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        if c == '\\' && index + 1 < chars.len() {
            let e = chars[index + 1];
            match e {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'b' => out.push('\u{8}'),
                'f' => out.push('\u{c}'),
                'v' => out.push('\u{b}'),
                '0' if !chars.get(index + 2).is_some_and(|c| c.is_ascii_digit()) => out.push('\0'),
                'x' if chars.len() >= index + 4
                    && chars[index + 2..index + 4]
                        .iter()
                        .all(|c| c.is_ascii_hexdigit()) =>
                {
                    let hex: String = chars[index + 2..index + 4].iter().collect();
                    out.push(
                        char::from_u32(u32::from_str_radix(&hex, 16).unwrap_or(0)).unwrap_or('\0'),
                    );
                    index += 4;
                    continue;
                }
                'u' => {
                    let rest: String = chars[index + 2..].iter().collect();
                    let braced = &*BRACED;
                    let plain = &*PLAIN;
                    if let Some(c) = braced.captures(&rest) {
                        let code = u32::from_str_radix(&c[1], 16).unwrap_or(0);
                        out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                        index += 2 + c[0].chars().count();
                        continue;
                    } else if let Some(m) = plain.find(&rest) {
                        let code = u32::from_str_radix(m.as_str(), 16).unwrap_or(0);
                        out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                        index += 6;
                        continue;
                    }
                    out.push('u');
                }
                '\r' => {
                    index += if chars.get(index + 2) == Some(&'\n') {
                        3
                    } else {
                        2
                    };
                    continue;
                }
                '\n' | '\u{2028}' | '\u{2029}' => {}
                other => out.push(other),
            }
            index += 2;
        } else if (c == '\r' || c == '\n') && quote != '`' {
            return Err(syntax("a line break inside a string", token.start));
        } else if c == '\r' && chars.get(index + 1) == Some(&'\n') {
            index += 1; // a template literal reads CRLF as LF
        } else {
            out.push(c);
            index += 1;
        }
    }
    Ok(out)
}

fn number(text: &str) -> f64 {
    let clean: String = text.replace('_', "");
    let clean = clean.trim_end_matches('n');
    let lower = clean.to_ascii_lowercase();
    for (prefix, radix) in [("0x", 16), ("0b", 2), ("0o", 8)] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            return u64::from_str_radix(rest, radix)
                .map(|v| v as f64)
                .unwrap_or(f64::NAN);
        }
    }
    clean.parse().unwrap_or(f64::NAN)
}

fn reason_of(text: &str, found: &[Token]) -> String {
    if found.len() == 1 && found[0].kind == TokenKind::Template {
        return "a template literal with ${...}".into();
    }
    if found.iter().all(|t| {
        t.kind == TokenKind::Name || (t.kind == TokenKind::Punct && &text[t.start..t.end] == ".")
    }) {
        return "a variable".into();
    }
    if found
        .iter()
        .any(|t| t.kind == TokenKind::Punct && &text[t.start..t.end] == "(")
    {
        return "a function call".into();
    }
    "an expression".into()
}

struct Parser<'t> {
    text: &'t str,
    toks: Vec<Token>,
    stop_words: &'static [&'static str],
}

impl<'t> Parser<'t> {
    fn tok(&self, index: usize) -> Result<&Token, ConfigSyntaxError> {
        self.toks
            .get(index)
            .ok_or_else(|| syntax("the text ends too early", self.text.len()))
    }

    fn punct_at(&self, index: usize) -> Option<char> {
        let t = self.toks.get(index)?;
        (t.kind == TokenKind::Punct).then(|| self.text[t.start..].chars().next().unwrap_or('\0'))
    }

    fn is_punct(&self, index: usize, chars: &str) -> bool {
        self.punct_at(index).is_some_and(|c| chars.contains(c))
    }

    fn word(&self, t: &Token) -> &'t str {
        &self.text[t.start..t.end]
    }

    fn ends_value(&self, index: usize) -> bool {
        if index >= self.toks.len() || self.is_punct(index, ",;}])") {
            return true;
        }
        let t = &self.toks[index];
        t.kind == TokenKind::Name && self.stop_words.contains(&self.word(t))
    }

    fn value(&self, index: usize) -> Result<(Node, usize), ConfigSyntaxError> {
        let token = *self.tok(index)?;
        let first = self.text[token.start..].chars().next().unwrap_or('\0');
        let mut after = index + 1;
        let mut node = None;
        if token.kind == TokenKind::Punct && (first == '{' || first == '[') {
            let (n, a) = self.container(index)?;
            node = Some(n);
            after = a;
        } else if token.kind == TokenKind::String {
            node = Some(Node::Scalar {
                start: token.start,
                end: token.end,
                value: Literal::Str(decode(self.text, &token)?),
                quote: first.to_string(),
            });
        } else if token.kind == TokenKind::Template && !token.computed {
            node = Some(Node::Scalar {
                start: token.start,
                end: token.end,
                value: Literal::Str(decode(self.text, &token)?),
                quote: "`".into(),
            });
        } else if token.kind == TokenKind::Number {
            node = Some(Node::Scalar {
                start: token.start,
                end: token.end,
                value: Literal::Num(number(self.word(&token))),
                quote: String::new(),
            });
        } else if token.kind == TokenKind::Name
            && matches!(self.word(&token), "true" | "false" | "null")
        {
            let value = match self.word(&token) {
                "true" => Literal::Bool(true),
                "false" => Literal::Bool(false),
                _ => Literal::Null,
            };
            node = Some(Node::Scalar {
                start: token.start,
                end: token.end,
                value,
                quote: String::new(),
            });
        } else if token.kind == TokenKind::Op
            && first == '-'
            && self
                .toks
                .get(after)
                .is_some_and(|t| t.kind == TokenKind::Number)
        {
            let n = self.toks[after];
            node = Some(Node::Scalar {
                start: token.start,
                end: n.end,
                value: Literal::Num(-number(self.word(&n))),
                quote: String::new(),
            });
            after += 1;
        }
        if let Some(node) = node {
            if self.ends_value(after) {
                return Ok((node, after));
            }
        }
        self.expression(index)
    }

    fn expression(&self, index: usize) -> Result<(Node, usize), ConfigSyntaxError> {
        let mut depth = 0i32;
        let mut cursor = index;
        let mut last: Option<Token> = None;
        let mut ternaries = 0;
        while cursor < self.toks.len() {
            let token = self.toks[cursor];
            let c = self.text[token.start..].chars().next().unwrap_or('\0');
            if token.kind == TokenKind::Punct {
                if "{[(".contains(c) {
                    depth += 1;
                } else if "}])".contains(c) {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                } else if depth == 0 && (c == ',' || c == ';') {
                    break;
                } else if depth == 0 && c == '?' {
                    ternaries += 1;
                } else if depth == 0 && c == ':' {
                    if ternaries == 0 {
                        return Err(syntax("expected ',' before the next key", token.start));
                    }
                    ternaries -= 1;
                }
            } else if depth == 0
                && token.kind == TokenKind::Name
                && self.stop_words.contains(&self.word(&token))
            {
                break;
            } else if depth == 0
                && last.is_some_and(|l| {
                    matches!(
                        l.kind,
                        TokenKind::String | TokenKind::Template | TokenKind::Number
                    )
                })
                && matches!(
                    token.kind,
                    TokenKind::String | TokenKind::Template | TokenKind::Number | TokenKind::Name
                )
                && !matches!(self.word(&token), "in" | "instanceof")
            {
                return Err(syntax("expected ',' between two values", token.start));
            }
            last = Some(token);
            cursor += 1;
        }
        let Some(last) = last else {
            return Err(syntax("a value is missing", self.tok(index)?.start));
        };
        if depth != 0 {
            return Err(syntax("brackets do not close", self.tok(index)?.start));
        }
        let start = self.toks[index].start;
        Ok((
            Node::Computed {
                start,
                end: last.end,
                reason: reason_of(self.text, &self.toks[index..cursor]),
            },
            cursor,
        ))
    }

    fn matching(&self, index: usize) -> Result<usize, ConfigSyntaxError> {
        let mut depth = 0i32;
        for cursor in index..self.toks.len() {
            if self.is_punct(cursor, "{[(") {
                depth += 1;
            } else if self.is_punct(cursor, "}])") {
                depth -= 1;
                if depth == 0 {
                    return Ok(cursor);
                }
            }
        }
        Err(syntax("brackets do not close", self.tok(index)?.start))
    }

    fn container(&self, index: usize) -> Result<(Node, usize), ConfigSyntaxError> {
        let opening = *self.tok(index)?;
        let object = self.text[opening.start..].starts_with('{');
        let closer = if object { "}" } else { "]" };
        let mut entries = Vec::new();
        let mut cursor = index + 1;
        loop {
            if self.is_punct(cursor, closer) {
                return Ok((
                    Node::Container {
                        object,
                        start: opening.start,
                        end: self.toks[cursor].end,
                        entries,
                    },
                    cursor + 1,
                ));
            }
            let (mut entry, after) = if object {
                self.member(cursor)?
            } else {
                self.item(cursor)?
            };
            cursor = after;
            if self.is_punct(cursor, ",") {
                entry.comma = Some(self.toks[cursor].start);
                cursor += 1;
            } else if !self.is_punct(cursor, closer) {
                return Err(syntax(
                    format!("expected ',' or '{closer}'"),
                    self.tok(cursor)?.start,
                ));
            }
            entries.push(entry);
        }
    }

    fn entry(kind: EntryKind, start: usize, value: Node) -> Entry {
        Entry {
            kind,
            start,
            value,
            key: None,
            key_quote: String::new(),
            comma: None,
        }
    }

    fn member(&self, index: usize) -> Result<(Entry, usize), ConfigSyntaxError> {
        let token = *self.tok(index)?;
        if token.kind == TokenKind::Spread {
            let (value, after) = self.value(index + 1)?;
            let node = Node::Computed {
                start: token.start,
                end: value.end(),
                reason: "a spread (...)".into(),
            };
            return Ok((Self::entry(EntryKind::Spread, token.start, node), after));
        }
        if token.kind == TokenKind::Punct && self.text[token.start..].starts_with('[') {
            let close = self.matching(index)?;
            if !self.is_punct(close + 1, ":") {
                return Err(syntax(
                    "expected ':' after a computed key",
                    self.tok(close + 1)?.start,
                ));
            }
            let (value, after) = self.value(close + 2)?;
            let node = Node::Computed {
                start: token.start,
                end: value.end(),
                reason: "a computed key".into(),
            };
            return Ok((
                Self::entry(EntryKind::ComputedKey, token.start, node),
                after,
            ));
        }
        if matches!(
            token.kind,
            TokenKind::Name | TokenKind::String | TokenKind::Number
        ) {
            let (key, quote) = if token.kind == TokenKind::String {
                (
                    decode(self.text, &token)?,
                    self.text[token.start..token.start + 1].to_string(),
                )
            } else {
                (self.word(&token).to_string(), String::new())
            };
            if self.is_punct(index + 1, ":") {
                let (value, after) = self.value(index + 2)?;
                let mut e = Self::entry(EntryKind::Member, token.start, value);
                e.key = Some(key);
                e.key_quote = quote;
                return Ok((e, after));
            }
            if token.kind == TokenKind::Name && self.is_punct(index + 1, ",}") {
                let node = Node::Computed {
                    start: token.start,
                    end: token.end,
                    reason: "a variable".into(),
                };
                let mut e = Self::entry(EntryKind::Member, token.start, node);
                e.key = Some(key);
                return Ok((e, index + 1));
            }
            if token.kind == TokenKind::Name && self.is_punct(index + 1, "(") {
                let (value, after) = self.expression(index)?;
                let node = Node::Computed {
                    start: token.start,
                    end: value.end(),
                    reason: "a function".into(),
                };
                let mut e = Self::entry(EntryKind::Member, token.start, node);
                e.key = Some(key);
                return Ok((e, after));
            }
        }
        Err(syntax("expected a key", token.start))
    }

    fn item(&self, index: usize) -> Result<(Entry, usize), ConfigSyntaxError> {
        let token = *self.tok(index)?;
        if token.kind == TokenKind::Spread {
            let (value, after) = self.value(index + 1)?;
            let node = Node::Computed {
                start: token.start,
                end: value.end(),
                reason: "a spread (...)".into(),
            };
            return Ok((Self::entry(EntryKind::Spread, token.start, node), after));
        }
        if self.is_punct(index, ",") {
            return Err(syntax("an empty slot in a list", token.start));
        }
        let (value, after) = self.value(index)?;
        Ok((Self::entry(EntryKind::Item, token.start, value), after))
    }
}

/// The tokens from `start` without whitespace and comments: up to the bracket that closes the
/// first one (`closing`), or to the end.
fn significant(text: &str, start: usize, closing: bool) -> Result<Vec<Token>, ConfigSyntaxError> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    for token in tokens(text, start) {
        if token.unterminated {
            return Err(syntax(
                "a string, template literal or comment never ends",
                token.start,
            ));
        }
        if matches!(token.kind, TokenKind::Space | TokenKind::Comment) {
            continue;
        }
        out.push(token);
        if closing && token.kind == TokenKind::Punct {
            let c = text[token.start..].chars().next().unwrap_or('\0');
            if "{[(".contains(c) {
                depth += 1;
            } else if "}])".contains(c) {
                depth -= 1;
                if depth <= 0 {
                    return Ok(out);
                }
            }
        }
    }
    if closing {
        return Err(syntax("the block never closes", start));
    }
    Ok(out)
}

/// The object literal whose `{` is at `brace`, with absolute source spans.
pub fn read_object(text: &str, brace: usize) -> Result<Node, ConfigSyntaxError> {
    let toks = significant(text, brace, true)?;
    let count = toks.len();
    let parser = Parser {
        text,
        toks,
        stop_words: &[],
    };
    let (node, after) = parser.value(0)?;
    if !node.is_object() || after != count {
        return Err(syntax("the config block is not an object literal", brace));
    }
    Ok(node)
}

/// The `config {...}` block of one SQLX text: `root` spans from its `{` to just after its `}`.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigBlock {
    pub keyword: usize,
    pub root: Node,
}

impl ConfigBlock {
    pub fn start(&self) -> usize {
        self.root.start()
    }

    pub fn end(&self) -> usize {
        self.root.end()
    }

    /// The last member named `key` of the block.
    pub fn member(&self, key: &str) -> Option<&Entry> {
        self.root
            .entries()
            .iter()
            .rev()
            .find(|e| e.kind == EntryKind::Member && e.key.as_deref() == Some(key))
    }
}

/// The config block of a SQLX text, found as the loader finds it (the first block that starts
/// `config`), or `None`. Two config blocks, or a block that is not an object literal this reader
/// understands, is an error.
pub fn find_config(text: &str) -> Result<Option<ConfigBlock>, ConfigSyntaxError> {
    let sections = kumosql_sql::split_sqlx_sections(text)
        .map_err(|e| syntax(format!("the file's blocks could not be split ({e})"), 0))?;
    let mut offset = 0usize;
    let mut found: Vec<(usize, &str)> = Vec::new();
    for section in &sections {
        if section.is_block() && section.text.trim_start().starts_with("config") {
            found.push((offset, &section.text));
        }
        offset += section.text.len();
    }
    let Some(&(start, body)) = found.first() else {
        return Ok(None);
    };
    if found.len() > 1 {
        return Err(syntax("the file has two config blocks", found[1].0));
    }
    let keyword = start + body.len() - body.trim_start().len();
    let brace = text[keyword..]
        .find('{')
        .map(|i| keyword + i)
        .ok_or_else(|| syntax("the config block has no '{'", keyword))?;
    let root = read_object(text, brace)?;
    if root.end() != start + body.len() {
        return Err(syntax(
            "the end of the config block is unclear (its braces read differently as JavaScript)",
            root.start(),
        ));
    }
    Ok(Some(ConfigBlock { keyword, root }))
}

// ------------------------------------------------------------------------------ values

/// A config value: computed parts are `Opaque`, compared by their source text.
#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Str(String),
    Num(f64),
    Bool(bool),
    Null,
    List(Vec<Val>),
    Obj(Vec<(Key, Val)>),
    Opaque(String),
}

/// An object key: a member, an earlier member with a repeated name, or a spread / computed key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Key {
    Name(String),
    Shadowed(String, usize),
    Special(String, usize),
}

impl Val {
    /// The value of member `key` of an object.
    pub fn get(&self, key: &str) -> Option<&Val> {
        match self {
            Val::Obj(items) => items
                .iter()
                .find(|(k, _)| *k == Key::Name(key.to_string()))
                .map(|(_, v)| v),
            _ => None,
        }
    }
}

fn opaque(text: &str) -> Val {
    Val::Opaque(text.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// A value for a node: computed parts become `Opaque`.
pub fn tree(node: &Node, text: &str) -> Val {
    match node {
        Node::Scalar { value, .. } => match value {
            Literal::Str(s) => Val::Str(s.clone()),
            Literal::Num(n) => Val::Num(*n),
            Literal::Bool(b) => Val::Bool(*b),
            Literal::Null => Val::Null,
        },
        Node::Computed { start, end, .. } => opaque(&text[*start..*end]),
        Node::Container {
            object: false,
            entries,
            ..
        } => Val::List(entries.iter().map(|e| tree(&e.value, text)).collect()),
        Node::Container { entries, .. } => {
            let mut out: Vec<(Key, Val)> = Vec::new();
            let mut seen: BTreeMap<String, usize> = BTreeMap::new();
            for (number, entry) in entries.iter().enumerate() {
                if entry.kind == EntryKind::Member {
                    let key = entry.key.clone().unwrap_or_default();
                    if let Some(pos) = out.iter().position(|(k, _)| *k == Key::Name(key.clone())) {
                        let (_, old) = out.remove(pos);
                        out.push((Key::Shadowed(key.clone(), seen[&key]), old));
                    }
                    *seen.entry(key.clone()).or_default() += 1;
                    out.push((Key::Name(key), tree(&entry.value, text)));
                } else {
                    let label = if entry.kind == EntryKind::Spread {
                        "spread"
                    } else {
                        "computed-key"
                    };
                    let count = entries[..number]
                        .iter()
                        .filter(|e| e.kind == entry.kind)
                        .count();
                    out.push((Key::Special(label.into(), count), tree(&entry.value, text)));
                }
            }
            Val::Obj(out)
        }
    }
}

fn num_text(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        let s = format!("{n:?}");
        s
    }
}

/// A canonical text of a value that tells `true` from `1` and ignores member order.
fn canon(value: &Val) -> String {
    match value {
        Val::Bool(b) => format!("b:{b}"),
        Val::Null => "null".into(),
        Val::Num(n) => format!("n:{}", (n + 0.0).to_bits()),
        Val::Str(s) => format!("s:{}", serde_json::to_string(s).unwrap_or_default()),
        Val::Opaque(t) => format!("c:{}", serde_json::to_string(t).unwrap_or_default()),
        Val::List(items) => format!(
            "l[{}]",
            items.iter().map(canon).collect::<Vec<_>>().join(",")
        ),
        Val::Obj(items) => {
            let mut parts: Vec<String> = items
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{}={}",
                        serde_json::to_string(&format!("{k:?}")).unwrap_or_default(),
                        canon(v)
                    )
                })
                .collect();
            parts.sort();
            parts.dedup();
            format!("o{{{}}}", parts.join(","))
        }
    }
}

fn same(left: &Val, right: &Val) -> bool {
    canon(left) == canon(right)
}

fn has_opaque(value: &Val) -> bool {
    match value {
        Val::Opaque(_) => true,
        Val::List(items) => items.iter().any(has_opaque),
        Val::Obj(items) => items
            .iter()
            .any(|(k, v)| !matches!(k, Key::Name(_)) || has_opaque(v)),
        _ => false,
    }
}

fn has_computed(node: &Node) -> bool {
    match node {
        Node::Computed { .. } => true,
        Node::Container { entries, .. } => entries.iter().any(|e| {
            !matches!(e.kind, EntryKind::Member | EntryKind::Item) || has_computed(&e.value)
        }),
        Node::Scalar { .. } => false,
    }
}

fn excerpt(text: &str, node: &Node) -> String {
    let snippet = text[node.start()..node.end()]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if snippet.chars().count() <= 60 {
        snippet
    } else {
        format!("{}...", snippet.chars().take(57).collect::<String>())
    }
}

fn describe(node: &Node, text: &str) -> String {
    match node {
        Node::Computed { reason, .. } => format!("computed ({reason}: {})", excerpt(text, node)),
        Node::Container { object: true, .. } => "an object".into(),
        Node::Container { .. } => "a list".into(),
        Node::Scalar { value, .. } => match value {
            Literal::Bool(_) => "true or false".into(),
            Literal::Null => "null".into(),
            Literal::Num(_) => "a number".into(),
            Literal::Str(_) => "a string".into(),
        },
    }
}

/// A compact rendering for messages and `show`.
pub fn show_value(value: &Val) -> String {
    match value {
        Val::Opaque(t) => format!("<computed: {t}>"),
        Val::Bool(b) => if *b { "true" } else { "false" }.into(),
        Val::Null => "null".into(),
        Val::Num(n) => num_text(*n),
        Val::Str(s) => serde_json::to_string(s).unwrap_or_default(),
        Val::List(items) => format!(
            "[{}]",
            items.iter().map(show_value).collect::<Vec<_>>().join(", ")
        ),
        Val::Obj(items) => format!(
            "{{{}}}",
            items
                .iter()
                .map(|(k, v)| match k {
                    Key::Name(name) => format!("{name}: {}", show_value(v)),
                    _ => show_value(v),
                })
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

// ------------------------------------------------------------------------------ commands

fn identifier_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z_$][A-Za-z0-9_$]*$").expect("valid"))
}

/// A path into the config block as written, and the keys it resolves to.
///
/// `labels.x` resolves to `bigquery.labels.x` (`alias`); `config.x` is `x`; in a where clause a
/// bare `type`, `name` or `file` is the action's type (a missing one is `table`), its name (else
/// the file name) and the file's path from the project folder (`special`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathRef {
    pub written: String,
    pub keys: Vec<String>,
    pub alias: bool,
    pub special: String,
}

impl PathRef {
    pub fn dotted(&self) -> String {
        self.keys
            .iter()
            .map(|k| {
                if identifier_re().is_match(k) {
                    k.clone()
                } else {
                    serde_json::to_string(k).unwrap_or_default()
                }
            })
            .collect::<Vec<_>>()
            .join(".")
    }
}

/// One edit: `set` (`=`), `add` (`+=`), `remove` (`-=`) or `delete`.
#[derive(Debug, Clone, PartialEq)]
pub struct Edit {
    pub op: String,
    pub path: PathRef,
    pub value: Option<Val>,
    pub written: String,
}

/// A where clause.
#[derive(Debug, Clone)]
pub enum Condition {
    And(Vec<Condition>),
    Or(Vec<Condition>),
    Not(Box<Condition>),
    /// `in`, `=`, `!=`, `~`, `like` or `has`.
    Compare {
        op: String,
        field: PathRef,
        operands: Vec<Val>,
        pattern: Option<Regex>,
    },
}

/// A parsed command: edits (empty for `show`), the paths `show` prints, and the where clause.
#[derive(Debug, Clone)]
pub struct Command {
    pub text: String,
    pub edits: Vec<Edit>,
    pub where_: Option<Condition>,
    pub paths: Vec<PathRef>,
}

impl Command {
    /// Whether the where clause names the `assertion` type, which lets assertion files be edited.
    ///
    /// Only a clause that selects assertions counts: `type != assertion`, `type not in
    /// (assertion)` and `not (type = assertion)` exclude them, so they leave assertion files alone
    /// (while `not (type != assertion)` selects them again).
    pub fn names_assertions(&self) -> bool {
        fn names(condition: &Condition, negated: bool) -> bool {
            match condition {
                Condition::Not(inner) => names(inner, !negated),
                Condition::And(parts) | Condition::Or(parts) => {
                    parts.iter().any(|part| names(part, negated))
                }
                Condition::Compare {
                    op,
                    field,
                    operands,
                    ..
                } => {
                    if field.special != "type" {
                        return false;
                    }
                    let excludes = negated != (op == "!=");
                    !excludes && operands.iter().any(|o| *o == Val::Str("assertion".into()))
                }
            }
        }
        self.where_.as_ref().is_some_and(|c| names(c, false))
    }

    pub fn uses_label_alias(&self) -> bool {
        self.edits.iter().any(|e| e.path.alias)
    }
}

fn path_ref(
    segments: Vec<String>,
    quoted_first: bool,
    written: &str,
    where_: bool,
) -> Result<PathRef, CommandError> {
    let plain = |keys: Vec<String>, alias: bool, special: &str| PathRef {
        written: written.to_string(),
        keys,
        alias,
        special: special.to_string(),
    };
    if where_
        && segments.len() == 1
        && !quoted_first
        && matches!(segments[0].as_str(), "type" | "name" | "file")
    {
        let special = segments[0].clone();
        return Ok(plain(segments, false, &special));
    }
    if segments[0] == "config" && !quoted_first {
        if segments.len() == 1 {
            return Err(command_error(
                "a path names a key inside the config block, such as config.labels",
                0,
            ));
        }
        return Ok(plain(segments[1..].to_vec(), false, ""));
    }
    if segments[0] == "labels" && !quoted_first {
        let mut keys = vec!["bigquery".to_string(), "labels".to_string()];
        keys.extend(segments[1..].iter().cloned());
        return Ok(plain(keys, true, ""));
    }
    Ok(plain(segments, false, ""))
}

const VALUE_STOPS: &[&str] = &["where", "and", "or"];

struct CommandParser<'t> {
    text: &'t str,
    toks: Vec<Token>,
    index: usize,
}

impl<'t> CommandParser<'t> {
    fn peek(&self, offset: usize) -> Option<Token> {
        self.toks.get(self.index + offset).copied()
    }

    fn word(&self, offset: usize) -> &'t str {
        match self.peek(offset) {
            Some(t) if t.kind == TokenKind::Name => &self.text[t.start..t.end],
            _ => "",
        }
    }

    fn word_before(&self) -> &'t str {
        let t = self.toks[self.index - 1];
        &self.text[t.start..t.end]
    }

    fn char_(&self, offset: usize) -> Option<char> {
        match self.peek(offset) {
            Some(t) if matches!(t.kind, TokenKind::Punct | TokenKind::Op) => {
                self.text[t.start..].chars().next()
            }
            _ => None,
        }
    }

    fn where_at(&self) -> usize {
        self.peek(0).map(|t| t.start).unwrap_or(self.text.len())
    }

    fn fail(&self, message: impl Into<String>) -> CommandError {
        command_error(message, self.where_at())
    }

    fn path(&mut self, where_: bool) -> Result<PathRef, CommandError> {
        let start = self.where_at();
        let mut segments: Vec<String> = Vec::new();
        let mut quoted_first = false;
        loop {
            let Some(token) = self.peek(0) else {
                return Err(self.fail("expected a key"));
            };
            match token.kind {
                TokenKind::Name => segments.push(self.text[token.start..token.end].to_string()),
                TokenKind::String => {
                    segments.push(
                        decode(self.text, &token)
                            .map_err(|e| command_error(e.message, e.position))?,
                    );
                    quoted_first = quoted_first || segments.len() == 1;
                }
                _ => {
                    return Err(self
                        .fail("expected a key (a name, or a quoted key such as \"cost-center\")"))
                }
            }
            self.index += 1;
            if self.char_(0) == Some('.')
                && self.peek(0).is_some_and(|t| t.kind == TokenKind::Punct)
            {
                self.index += 1;
                continue;
            }
            break;
        }
        let end = self.toks[self.index - 1].end;
        path_ref(segments, quoted_first, &self.text[start..end], where_)
            .map_err(|e| command_error(e.message, start))
    }

    fn literal(&mut self) -> Result<Val, CommandError> {
        let Some(token) = self.peek(0) else {
            return Err(self.fail("a value is missing"));
        };
        let parser = Parser {
            text: self.text,
            toks: self.toks.clone(),
            stop_words: VALUE_STOPS,
        };
        let word = self.word(0);
        if token.kind == TokenKind::Name
            && !matches!(word, "true" | "false" | "null")
            && parser.ends_value(self.index + 1)
        {
            self.index += 1;
            return Ok(Val::Str(word.to_string())); // a bare word is a string: no variables here
        }
        let (node, after) = parser
            .value(self.index)
            .map_err(|e| command_error(e.message, e.position))?;
        if has_computed(&node) {
            return Err(command_error(
                "a value must be written out: a string, number, true, false, null, a list or an object",
                token.start,
            ));
        }
        self.index = after;
        Ok(tree(&node, self.text))
    }

    fn edit(&mut self) -> Result<Edit, CommandError> {
        let start = self.where_at();
        if self.word(0) == "delete"
            && !matches!(self.char_(1), Some('=') | Some('+') | Some('-') | Some('.'))
        {
            self.index += 1;
            let path = self.path(false)?;
            let end = self.toks[self.index - 1].end;
            return Ok(Edit {
                op: "delete".into(),
                path,
                value: None,
                written: self.text[start..end].to_string(),
            });
        }
        let path = self.path(false)?;
        let (first, second) = (self.peek(0), self.peek(1));
        let joined = matches!((first, second), (Some(a), Some(b)) if a.end == b.start)
            && self.char_(1) == Some('=');
        let op = if self.char_(0) == Some('=') {
            self.index += 1;
            "set"
        } else if matches!(self.char_(0), Some('+') | Some('-')) && joined {
            let op = if self.char_(0) == Some('+') {
                "add"
            } else {
                "remove"
            };
            self.index += 2;
            op
        } else {
            return Err(self.fail(format!("expected =, += or -= after {}", path.written)));
        };
        let value = self.literal()?;
        if (op == "add" || op == "remove")
            && !matches!(value, Val::Str(_) | Val::Num(_) | Val::Bool(_))
        {
            return Err(command_error("+= and -= take one string or number", start));
        }
        let end = self.toks[self.index - 1].end;
        Ok(Edit {
            op: op.into(),
            path,
            value: Some(value),
            written: self.text[start..end].to_string(),
        })
    }

    fn operand(&mut self) -> Result<Val, CommandError> {
        let Some(token) = self.peek(0) else {
            return Err(self.fail("a value is missing"));
        };
        if token.kind == TokenKind::Name && !matches!(self.word(0), "true" | "false" | "null") {
            self.index += 1;
            return Ok(Val::Str(self.word_before().to_string()));
        }
        let allowed = matches!(
            token.kind,
            TokenKind::String | TokenKind::Number | TokenKind::Name | TokenKind::Template
        ) || (token.kind == TokenKind::Op && self.char_(0) == Some('-'));
        if !allowed {
            return Err(self.fail("expected a value"));
        }
        self.literal()
    }

    fn condition(&mut self) -> Result<Condition, CommandError> {
        let mut parts = vec![self.conjunction()?];
        while self.word(0) == "or" {
            self.index += 1;
            parts.push(self.conjunction()?);
        }
        Ok(if parts.len() == 1 {
            parts.remove(0)
        } else {
            Condition::Or(parts)
        })
    }

    fn conjunction(&mut self) -> Result<Condition, CommandError> {
        let mut parts = vec![self.negation()?];
        while self.word(0) == "and" {
            self.index += 1;
            parts.push(self.negation()?);
        }
        Ok(if parts.len() == 1 {
            parts.remove(0)
        } else {
            Condition::And(parts)
        })
    }

    fn negation(&mut self) -> Result<Condition, CommandError> {
        if self.word(0) == "not" {
            self.index += 1;
            return Ok(Condition::Not(Box::new(self.negation()?)));
        }
        if self.char_(0) == Some('(') {
            self.index += 1;
            let inner = self.condition()?;
            if self.char_(0) != Some(')') {
                return Err(self.fail("expected ')'"));
            }
            self.index += 1;
            return Ok(inner);
        }
        self.comparison()
    }

    fn comparison(&mut self) -> Result<Condition, CommandError> {
        let target = self.path(true)?;
        let mut negate = false;
        if self.word(0) == "not" && self.word(1) == "in" {
            negate = true;
            self.index += 1;
        }
        let (word, c) = (self.word(0), self.char_(0));
        let found = if word == "in" {
            self.index += 1;
            if self.char_(0) != Some('(') {
                return Err(self.fail("expected '(' after in"));
            }
            self.index += 1;
            let mut operands = vec![self.operand()?];
            while self.char_(0) == Some(',') {
                self.index += 1;
                operands.push(self.operand()?);
            }
            if self.char_(0) != Some(')') {
                return Err(self.fail("expected ',' or ')'"));
            }
            self.index += 1;
            Condition::Compare {
                op: "in".into(),
                field: target.clone(),
                operands,
                pattern: None,
            }
        } else if c == Some('=') || (c == Some('!') && self.char_(1) == Some('=')) {
            let op = if c == Some('=') { "=" } else { "!=" };
            self.index += if c == Some('=') { 1 } else { 2 };
            Condition::Compare {
                op: op.into(),
                field: target.clone(),
                operands: vec![self.operand()?],
                pattern: None,
            }
        } else if c == Some('~') || word == "like" {
            let like = word == "like";
            self.index += 1;
            let token = match self.peek(0) {
                Some(t) if t.kind == TokenKind::String => t,
                _ => {
                    return Err(self.fail(format!(
                        "{} takes a quoted pattern",
                        if like { "like" } else { "~" }
                    )))
                }
            };
            let raw = self.text[token.start + 1..token.end - 1].to_string();
            self.index += 1;
            let pattern = if like {
                glob_pattern(&raw)
            } else {
                raw.clone()
            };
            let compiled = Regex::new(&pattern).map_err(|e| {
                command_error(format!("not a regular expression: {e}"), token.start)
            })?;
            Condition::Compare {
                op: if like { "like" } else { "~" }.into(),
                field: target.clone(),
                operands: vec![Val::Str(raw)],
                pattern: Some(compiled),
            }
        } else if word == "has" {
            self.index += 1;
            Condition::Compare {
                op: "has".into(),
                field: target.clone(),
                operands: vec![self.operand()?],
                pattern: None,
            }
        } else {
            return Err(self.fail(format!(
                "expected in, =, !=, ~, like or has after {}",
                target.written
            )));
        };
        if target.special == "type" {
            if let Condition::Compare { operands, .. } = &found {
                if let Some(unknown) = operands.iter().find(|o| match o {
                    Val::Str(s) => !ACTION_TYPES.contains(&s.as_str()),
                    _ => true,
                }) {
                    return Err(command_error(
                        format!(
                            "{} is not a Dataform action type ({})",
                            show_value(unknown).replace('"', "'"),
                            ACTION_TYPES.join(", ")
                        ),
                        self.where_at(),
                    ));
                }
            }
        }
        Ok(if negate {
            Condition::Not(Box::new(found))
        } else {
            found
        })
    }

    fn end(&self) -> Result<(), CommandError> {
        if let Some(t) = self.peek(0) {
            return Err(self.fail(format!("unexpected '{}'", &self.text[t.start..t.end])));
        }
        Ok(())
    }
}

/// Parse an edit command (`PATH = VALUE`, `PATH += V`, `PATH -= V`, `delete PATH`; several joined
/// by `;`) or, with `show`, a list of paths; either may end with `where CONDITION`.
pub fn parse_command(text: &str, show: bool) -> Result<Command, CommandError> {
    let toks = significant(text, 0, false).map_err(|e| command_error(e.message, e.position))?;
    let mut parser = CommandParser {
        text,
        toks,
        index: 0,
    };
    let mut edits = Vec::new();
    let mut paths = Vec::new();
    if show {
        while parser.peek(0).is_some() && parser.word(0) != "where" {
            paths.push(parser.path(true)?);
            if parser.char_(0) == Some(',') {
                parser.index += 1;
            }
        }
    } else {
        if parser.peek(0).is_none() || parser.word(0) == "where" {
            return Err(parser.fail(
                "an edit is missing: PATH = VALUE, PATH += VALUE, PATH -= VALUE or delete PATH",
            ));
        }
        edits.push(parser.edit()?);
        while parser.char_(0) == Some(';') {
            parser.index += 1;
            if parser.peek(0).is_none() || parser.word(0) == "where" {
                break;
            }
            edits.push(parser.edit()?);
        }
    }
    let mut where_ = None;
    if parser.word(0) == "where" {
        parser.index += 1;
        where_ = Some(parser.condition()?);
    }
    parser.end()?;
    if edits.iter().any(|e| e.path.keys.is_empty()) {
        return Err(command_error(
            "a path names a key inside the config block",
            0,
        ));
    }
    Ok(Command {
        text: text.trim().to_string(),
        edits,
        where_,
        paths,
    })
}

/// A regular expression for a path glob: `**` crosses folders, `*` and `?` do not.
pub fn glob_pattern(glob: &str) -> String {
    let chars: Vec<char> = glob.chars().collect();
    let mut out = String::from(r"\A");
    let mut index = 0;
    while index < chars.len() {
        let rest: String = chars[index..].iter().collect();
        let c = chars[index];
        if rest.starts_with("**/") {
            out.push_str("(?:.*/)?");
            index += 3;
        } else if rest.starts_with("**") {
            out.push_str(".*");
            index += 2;
        } else if c == '*' {
            out.push_str("[^/]*");
            index += 1;
        } else if c == '?' {
            out.push_str("[^/]");
            index += 1;
        } else if c == '[' {
            match chars[index + 1..].iter().position(|x| *x == ']') {
                Some(offset) if offset > 0 => {
                    let close = index + 1 + offset;
                    let body: String = chars[index + 1..close].iter().collect();
                    let negate = body.starts_with('!') && body.chars().count() > 1;
                    let inner = if negate { &body[1..] } else { &body[..] };
                    let inner = inner.replace('\\', "\\\\").replace('^', "\\^");
                    out.push('[');
                    if negate {
                        out.push('^');
                    }
                    out.push_str(&inner);
                    out.push(']');
                    index = close + 1;
                }
                _ => {
                    out.push_str(&regex::escape("["));
                    index += 1;
                }
            }
        } else {
            out.push_str(&regex::escape(&c.to_string()));
            index += 1;
        }
    }
    out.push_str(r"\z");
    out
}

// ------------------------------------------------------------------------------ filters

enum Read {
    Value(Val),
    Missing,
    Unknown(String),
}

struct Facts<'a> {
    path: &'a str,
    text: &'a str,
    block: Option<&'a ConfigBlock>,
}

impl Facts<'_> {
    /// The action type, or the reason it is computed. A missing type is a table.
    fn action_type(&self) -> Result<String, String> {
        let Some(block) = self.block else {
            return Ok("table".into());
        };
        let Some(entry) = block.member("type") else {
            return Ok("table".into());
        };
        match &entry.value {
            Node::Scalar {
                value: Literal::Str(s),
                ..
            } => Ok(s.clone()),
            other => Err(format!("type is {}", describe(other, self.text))),
        }
    }

    fn top_level_labels(&self) -> bool {
        self.block.is_some_and(|b| b.member("labels").is_some())
    }

    fn read(&self, r: &PathRef) -> Read {
        match r.special.as_str() {
            "file" => return Read::Value(Val::Str(self.path.to_string())),
            "type" => {
                return match self.action_type() {
                    Ok(t) => Read::Value(Val::Str(t)),
                    Err(reason) => Read::Unknown(reason),
                }
            }
            "name" => {
                return match self.lookup(&["name".to_string()]) {
                    Read::Missing => Read::Value(Val::Str(
                        Path::new(self.path)
                            .file_stem()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                    )),
                    Read::Value(Val::Str(s)) => Read::Value(Val::Str(s)),
                    Read::Unknown(reason) => Read::Unknown(reason),
                    Read::Value(_) => Read::Unknown("name is not a string".into()),
                }
            }
            _ => {}
        }
        if r.alias && self.top_level_labels() {
            return Read::Unknown("the block has a top-level labels member, so labels. is ambiguous here (write bigquery.labels or config.labels)".into());
        }
        self.lookup(&r.keys)
    }

    fn lookup(&self, keys: &[String]) -> Read {
        let Some(block) = self.block else {
            return Read::Missing;
        };
        let mut node = &block.root;
        for (depth, key) in keys.iter().enumerate() {
            let where_ = if depth == 0 {
                "the config block".to_string()
            } else {
                keys[..depth].join(".")
            };
            if let Node::Computed { .. } = node {
                return Read::Unknown(format!("{where_} is {}", describe(node, self.text)));
            }
            if !node.is_object() {
                return Read::Missing;
            }
            let entries = node.entries();
            let matching: Vec<&Entry> = entries
                .iter()
                .filter(|e| e.kind == EntryKind::Member && e.key.as_deref() == Some(key))
                .collect();
            let others: Vec<&Entry> = entries
                .iter()
                .filter(|e| !matches!(e.kind, EntryKind::Member | EntryKind::Item))
                .collect();
            if let Some(last_other) = others.last() {
                if matching.is_empty()
                    || last_other.start > matching.last().expect("not empty").start
                {
                    let reason = match &last_other.value {
                        Node::Computed { reason, .. } => reason.clone(),
                        _ => "a computed part".into(),
                    };
                    return Read::Unknown(format!("{where_} holds {reason}, which may set {key}"));
                }
            }
            let Some(last) = matching.last() else {
                return Read::Missing;
            };
            node = &last.value;
        }
        let value = tree(node, self.text);
        if matches!(value, Val::Opaque(_)) {
            return Read::Unknown(format!(
                "{} is {}",
                keys.join("."),
                describe(node, self.text)
            ));
        }
        Read::Value(value)
    }
}

/// Three-valued: `(Some(true) | Some(false) | None, reason for None)`.
fn evaluate(condition: &Condition, facts: &Facts<'_>) -> (Option<bool>, String) {
    match condition {
        Condition::And(parts) | Condition::Or(parts) => {
            let decisive = matches!(condition, Condition::Or(_));
            let results: Vec<(Option<bool>, String)> =
                parts.iter().map(|p| evaluate(p, facts)).collect();
            if results.iter().any(|(v, _)| *v == Some(decisive)) {
                return (Some(decisive), String::new());
            }
            match results.iter().find(|(v, _)| v.is_none()) {
                Some((_, reason)) => (None, reason.clone()),
                None => (Some(!decisive), String::new()),
            }
        }
        Condition::Not(inner) => {
            let (v, reason) = evaluate(inner, facts);
            (v.map(|b| !b), reason)
        }
        Condition::Compare { field, .. } => match facts.read(field) {
            Read::Unknown(reason) => (None, reason),
            Read::Missing => compare(condition, None),
            Read::Value(v) => compare(condition, Some(&v)),
        },
    }
}

fn compare(condition: &Condition, value: Option<&Val>) -> (Option<bool>, String) {
    let Condition::Compare {
        op,
        field,
        operands,
        pattern,
    } = condition
    else {
        return (None, String::new());
    };
    let unknown = (None, format!("{} holds a computed part", field.written));
    let Some(value) = value else {
        return (Some(op == "!="), String::new());
    };
    if op == "=" || op == "!=" {
        if has_opaque(value) {
            return unknown;
        }
        return (
            Some(same(value, &operands[0]) == (op == "=")),
            String::new(),
        );
    }
    let items: Vec<&Val> = match value {
        Val::List(items) => items.iter().collect(),
        other => vec![other],
    };
    if op == "has" {
        if let Val::Obj(members) = value {
            if let Val::Str(wanted) = &operands[0] {
                if members.iter().any(|(k, _)| *k == Key::Name(wanted.clone())) {
                    return (Some(true), String::new());
                }
            }
            if members.iter().any(|(k, _)| !matches!(k, Key::Name(_))) {
                return unknown;
            }
            return (Some(false), String::new());
        }
    }
    if op == "has" || op == "in" {
        let wanted: &[Val] = if op == "in" { operands } else { &operands[..1] };
        if items
            .iter()
            .filter(|i| !matches!(i, Val::Opaque(_)))
            .any(|i| wanted.iter().any(|w| same(i, w)))
        {
            return (Some(true), String::new());
        }
        if items.iter().any(|i| matches!(i, Val::Opaque(_))) {
            return unknown;
        }
        return (Some(false), String::new());
    }
    let pattern = pattern.as_ref().expect("~ and like have a pattern");
    if items
        .iter()
        .any(|i| matches!(i, Val::Str(s) if pattern.is_match(s)))
    {
        return (Some(true), String::new());
    }
    if items.iter().any(|i| matches!(i, Val::Opaque(_))) {
        return unknown;
    }
    (Some(false), String::new())
}

// ------------------------------------------------------------------------------ edits

#[derive(Debug, Clone)]
struct Style {
    unit: String,
    quote: String,
    trailing_comma: bool,
    brace_space: bool,
    key_quote: String,
    newline: String,
}

impl Default for Style {
    fn default() -> Self {
        Style {
            unit: "  ".into(),
            quote: "\"".into(),
            trailing_comma: false,
            brace_space: true,
            key_quote: String::new(),
            newline: "\n".into(),
        }
    }
}

fn line_start(text: &str, position: usize) -> usize {
    text[..position].rfind('\n').map(|i| i + 1).unwrap_or(0)
}

fn line_indent(text: &str, position: usize) -> String {
    let start = line_start(text, position);
    text[start..]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

fn own_line_indent(text: &str, position: usize) -> Option<String> {
    let prefix = &text[line_start(text, position)..position];
    prefix
        .chars()
        .all(|c| c == ' ' || c == '\t')
        .then(|| prefix.to_string())
}

/// The offset just after the first line break between `start` and `stop` not inside a comment.
fn newline_after(text: &str, start: usize, stop: usize) -> Option<usize> {
    for token in tokens(text, start) {
        if token.start >= stop {
            return None;
        }
        match token.kind {
            TokenKind::Space => {
                let window = &text[token.start..token.end.min(stop)];
                if let Some(i) = window.find('\n') {
                    return Some(token.start + i + 1);
                }
            }
            TokenKind::Comment => {}
            _ => return None,
        }
    }
    None
}

fn containers<'n>(node: &'n Node, out: &mut Vec<&'n Node>) {
    if let Node::Container { entries, .. } = node {
        out.push(node);
        for e in entries {
            containers(&e.value, out);
        }
    }
}

fn anchor(container: &Node) -> usize {
    let last = container.entries().last().expect("entries");
    last.comma.map(|c| c + 1).unwrap_or_else(|| last.end())
}

fn multiline(text: &str, container: &Node) -> bool {
    let start = if container.entries().is_empty() {
        container.start() + 1
    } else {
        anchor(container)
    };
    newline_after(text, start, container.end() - 1).is_some()
}

fn most_common(
    counts: &BTreeMap<String, usize>,
    prefer: &dyn Fn(&str) -> (usize, usize),
) -> Option<String> {
    counts
        .iter()
        .min_by_key(|(k, v)| (usize::MAX - **v, prefer(k)))
        .map(|(k, _)| k.clone())
}

fn detect_style(text: &str, block: &ConfigBlock) -> Style {
    let mut all = Vec::new();
    containers(&block.root, &mut all);
    let mut style = Style::default();
    let piece = &text[block.start()..block.end()];
    let (mut crlf, mut lf) = (piece.matches("\r\n").count(), 0usize);
    lf += piece.matches('\n').count() - crlf;
    if crlf == 0 && lf == 0 {
        crlf = text.matches("\r\n").count();
        lf = text.matches('\n').count() - crlf;
    }
    style.newline = if crlf > lf { "\r\n" } else { "\n" }.into();
    let mut units: BTreeMap<String, usize> = BTreeMap::new();
    let mut quotes: BTreeMap<String, usize> = BTreeMap::new();
    let (mut commas_yes, mut commas_no, mut space_yes, mut space_no) = (0, 0, 0, 0);
    let mut keys: Vec<String> = Vec::new();
    for container in &all {
        let opening = line_indent(text, container.start());
        for entry in container.entries() {
            if let Some(indent) = own_line_indent(text, entry.start) {
                if indent.starts_with(&opening) && indent.len() > opening.len() {
                    *units
                        .entry(indent[opening.len()..].to_string())
                        .or_default() += 1;
                }
            }
            if let Node::Scalar {
                value: Literal::Str(_),
                quote,
                ..
            } = &entry.value
            {
                *quotes.entry(quote.clone()).or_default() += 1;
            }
            if entry.kind == EntryKind::Member {
                keys.push(entry.key_quote.clone());
            }
        }
        if !container.entries().is_empty() && multiline(text, container) {
            if container.entries().last().expect("entries").comma.is_some() {
                commas_yes += 1;
            } else {
                commas_no += 1;
            }
        } else if !container.entries().is_empty() && container.is_object() {
            if text[container.start() + 1..].starts_with([' ', '\t']) {
                space_yes += 1;
            } else {
                space_no += 1;
            }
        }
    }
    if let Some(unit) = most_common(&units, &|k| (k.len(), 0)) {
        style.unit = unit;
    }
    if let Some(quote) = most_common(&quotes, &|k| (usize::from(k != "\""), 0)) {
        style.quote = quote;
    }
    style.trailing_comma = commas_yes > commas_no;
    if space_yes + space_no > 0 {
        style.brace_space = space_yes >= space_no;
    }
    if !keys.is_empty() && keys.iter().all(|k| !k.is_empty()) {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for k in &keys {
            *counts.entry(k.clone()).or_default() += 1;
        }
        style.key_quote = most_common(&counts, &|_| (0, 0)).unwrap_or_default();
    }
    style
}

fn container_quote(container: &Node, style: &Style) -> String {
    let mut found: BTreeMap<String, usize> = BTreeMap::new();
    for e in container.entries() {
        if let Node::Scalar {
            value: Literal::Str(_),
            quote,
            ..
        } = &e.value
        {
            *found.entry(quote.clone()).or_default() += 1;
        }
    }
    most_common(&found, &|k| (usize::from(k != style.quote), 0))
        .unwrap_or_else(|| style.quote.clone())
}

fn container_key_quote(container: &Node, style: &Style) -> String {
    let members: Vec<&Entry> = container
        .entries()
        .iter()
        .filter(|e| e.kind == EntryKind::Member)
        .collect();
    if let Some(last) = members.last() {
        return if members.iter().all(|e| !e.key_quote.is_empty()) {
            last.key_quote.clone()
        } else {
            String::new()
        };
    }
    style.key_quote.clone()
}

/// `value` as a JavaScript string literal in `quote`.
pub fn js_string(value: &str, quote: &str) -> String {
    let mut body = value
        .replace('\\', "\\\\")
        .replace(quote, &format!("\\{quote}"));
    body = body
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t");
    if quote == "`" {
        body = body.replace("${", "\\${");
    }
    format!("{quote}{body}{quote}")
}

fn render_key(key: &str, key_quote: &str, quote: &str) -> String {
    if !key_quote.is_empty() {
        return js_string(key, key_quote);
    }
    if identifier_re().is_match(key) {
        return key.to_string();
    }
    js_string(key, if quote != "`" { quote } else { "\"" })
}

#[allow(clippy::too_many_arguments)]
fn render(
    value: &Val,
    style: &Style,
    quote: &str,
    key_quote: &str,
    indent: &str,
    multiline: bool,
    newline: &str,
) -> String {
    match value {
        Val::Bool(b) => if *b { "true" } else { "false" }.into(),
        Val::Null => "null".into(),
        Val::Num(n) => num_text(*n),
        Val::Str(s) => js_string(s, quote),
        Val::Opaque(t) => t.clone(),
        Val::List(items) => format!(
            "[{}]",
            items
                .iter()
                .map(|v| render(v, style, quote, key_quote, indent, false, newline))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Val::Obj(items) if items.is_empty() => "{}".into(),
        Val::Obj(items) => {
            let named: Vec<(&str, &Val)> = items
                .iter()
                .filter_map(|(k, v)| match k {
                    Key::Name(n) => Some((n.as_str(), v)),
                    _ => None,
                })
                .collect();
            if multiline {
                let inner = format!("{indent}{}", style.unit);
                let parts: Vec<String> = named
                    .iter()
                    .map(|(k, v)| {
                        format!(
                            "{inner}{}: {}",
                            render_key(k, key_quote, quote),
                            render(v, style, quote, key_quote, &inner, true, newline)
                        )
                    })
                    .collect();
                format!(
                    "{{{newline}{}{}{newline}{indent}}}",
                    parts.join(&format!(",{newline}")),
                    if style.trailing_comma { "," } else { "" }
                )
            } else {
                let pad = if style.brace_space { " " } else { "" };
                let parts: Vec<String> = named
                    .iter()
                    .map(|(k, v)| {
                        format!(
                            "{}: {}",
                            render_key(k, key_quote, quote),
                            render(v, style, quote, key_quote, indent, false, newline)
                        )
                    })
                    .collect();
                format!("{{{pad}{}{pad}}}", parts.join(", "))
            }
        }
    }
}

fn splice(text: &str, mut edits: Vec<(usize, usize, String)>) -> String {
    edits.sort_by_key(|e| std::cmp::Reverse(e.0));
    let mut out = text.to_string();
    for (start, end, new) in edits {
        out.replace_range(start..end, &new);
    }
    out
}

/// `text` with one entry added at the end of `container`, laid out like its neighbours.
fn insert_entry(
    text: &str,
    container: &Node,
    rendered: &dyn Fn(&str, bool, &str) -> String,
    style: &Style,
) -> String {
    let close = container.end() - 1;
    let entries = container.entries();
    if let Some(last) = entries.last() {
        let at = anchor(container);
        if let Some(after) = newline_after(text, at, close) {
            let newline = if after >= 2 && &text[after - 2..after] == "\r\n" {
                "\r\n"
            } else {
                "\n"
            };
            let indent = entries
                .iter()
                .rev()
                .find_map(|e| own_line_indent(text, e.start))
                .unwrap_or_else(|| {
                    format!("{}{}", line_indent(text, container.start()), style.unit)
                });
            let trailing = last.comma.is_some();
            let mut edits = vec![(
                after,
                after,
                format!(
                    "{indent}{}{}{newline}",
                    rendered(&indent, true, newline),
                    if trailing { "," } else { "" }
                ),
            )];
            if !trailing {
                edits.push((last.end(), last.end(), ",".into()));
            }
            return splice(text, edits);
        }
        if let Some(comma) = last.comma {
            return splice(
                text,
                vec![(
                    comma + 1,
                    comma + 1,
                    format!(" {},", rendered("", false, &style.newline)),
                )],
            );
        }
        return splice(
            text,
            vec![(
                last.end(),
                last.end(),
                format!(", {}", rendered("", false, &style.newline)),
            )],
        );
    }
    let inner = &text[container.start() + 1..close];
    if let Some(after) = newline_after(text, container.start() + 1, close) {
        let newline = if after >= 2 && &text[after - 2..after] == "\r\n" {
            "\r\n"
        } else {
            "\n"
        };
        let indent = format!("{}{}", line_indent(text, container.start()), style.unit);
        let body = format!(
            "{indent}{}{}{newline}",
            rendered(&indent, true, newline),
            if style.trailing_comma { "," } else { "" }
        );
        return splice(text, vec![(after, after, body)]);
    }
    let pad = if container.is_object() && style.brace_space {
        " "
    } else {
        ""
    };
    if inner.chars().all(|c| c == ' ' || c == '\t') {
        return splice(
            text,
            vec![(
                container.start() + 1,
                close,
                format!("{pad}{}{pad}", rendered("", false, &style.newline)),
            )],
        );
    }
    splice(
        text,
        vec![(
            container.start() + 1,
            container.start() + 1,
            format!("{pad}{},", rendered("", false, &style.newline)),
        )],
    )
}

fn rest_of_line(text: &str, position: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut index = position;
    while index < bytes.len() && (bytes[index] == b' ' || bytes[index] == b'\t') {
        index += 1;
    }
    if text[index..].starts_with("//") {
        return Some(
            text[index..]
                .find('\n')
                .map(|i| index + i + 1)
                .unwrap_or(text.len()),
        );
    }
    if text[index..].starts_with("\r\n") {
        return Some(index + 2);
    }
    if index >= bytes.len() || bytes[index] == b'\n' {
        return Some((index + 1).min(text.len()));
    }
    None
}

fn has_comment(text: &str, start: usize, end: usize) -> bool {
    tokens(&text[start..end], 0)
        .iter()
        .any(|t| t.kind == TokenKind::Comment)
}

/// `text` without entry `index` of `container`.
fn remove_entry(text: &str, container: &Node, index: usize) -> String {
    let entries = container.entries();
    let entry = &entries[index];
    let end = entry.comma.map(|c| c + 1).unwrap_or_else(|| entry.end());
    if entries.len() == 1 {
        let (inner_start, inner_end) = (container.start() + 1, container.end() - 1);
        if !has_comment(text, inner_start, entry.start) && !has_comment(text, end, inner_end) {
            return splice(text, vec![(inner_start, inner_end, String::new())]);
        }
        return splice(text, vec![(entry.start, end, String::new())]);
    }
    let last = index == entries.len() - 1;
    let line_end = rest_of_line(text, end);
    if own_line_indent(text, entry.start).is_some() {
        if let Some(line_end) = line_end {
            let mut edits = vec![(line_start(text, entry.start), line_end, String::new())];
            if last && entry.comma.is_none() {
                if let Some(comma) = entries[index - 1].comma {
                    edits.push((comma, comma + 1, String::new()));
                }
            }
            return splice(text, edits);
        }
    }
    if !last {
        let mut stop = end;
        let bytes = text.as_bytes();
        while stop < bytes.len() && (bytes[stop] == b' ' || bytes[stop] == b'\t') {
            stop += 1;
        }
        return splice(text, vec![(entry.start, stop, String::new())]);
    }
    let previous = &entries[index - 1];
    let previous_comma = previous.comma.unwrap_or_else(|| previous.end());
    if entry.comma.is_some() {
        return splice(text, vec![(previous_comma + 1, end, String::new())]);
    }
    splice(text, vec![(previous_comma, entry.end(), String::new())])
}

#[derive(Debug)]
struct Refused(String);

/// `(object, member index or None, depth)` at `keys`.
fn locate<'b>(
    text: &str,
    block: &'b ConfigBlock,
    keys: &[String],
) -> Result<(&'b Node, Option<usize>, usize), Refused> {
    let mut node = &block.root;
    for (depth, key) in keys.iter().enumerate() {
        let where_ = if depth == 0 {
            "the config block".to_string()
        } else {
            keys[..depth].join(".")
        };
        if let Node::Computed { .. } = node {
            return Err(Refused(format!("{where_} is {}", describe(node, text))));
        }
        if !node.is_object() {
            return Err(Refused(format!(
                "{where_} is {}, not an object",
                describe(node, text)
            )));
        }
        let entries = node.entries();
        if let Some(special) = entries
            .iter()
            .find(|e| matches!(e.kind, EntryKind::Spread | EntryKind::ComputedKey))
        {
            let reason = match &special.value {
                Node::Computed { reason, .. } => reason.clone(),
                _ => "a computed part".into(),
            };
            return Err(Refused(format!(
                "{where_} holds {reason} ({}), which may set any key",
                excerpt(text, &special.value)
            )));
        }
        let found: Vec<usize> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.kind == EntryKind::Member && e.key.as_deref() == Some(key))
            .map(|(i, _)| i)
            .collect();
        if found.len() > 1 {
            return Err(Refused(format!(
                "{} is written twice in one object",
                keys[..depth + 1].join(".")
            )));
        }
        let Some(&found) = found.first() else {
            return Ok((node, None, depth));
        };
        if depth == keys.len() - 1 {
            return Ok((node, Some(found), depth));
        }
        node = &entries[found].value;
    }
    unreachable!("keys is not empty")
}

/// `(new text, what changed)`; the text is unchanged (and the note empty) for a no-op.
fn apply_one(text: &str, block: &ConfigBlock, edit: &Edit) -> Result<(String, String), Refused> {
    let style = detect_style(text, block);
    let keys = &edit.path.keys;
    let dotted = edit.path.dotted();
    let (container, entry, depth) = locate(text, block, keys)?;
    let quote = container_quote(container, &style);
    let key_quote = container_key_quote(container, &style);
    let insert = |value: Val| -> String {
        let mut nested = value;
        for key in keys[depth + 1..].iter().rev() {
            nested = Val::Obj(vec![(Key::Name(key.clone()), nested)]);
        }
        let head = render_key(&keys[depth], &key_quote, &quote);
        let render_fn = |indent: &str, multi: bool, newline: &str| {
            format!(
                "{head}: {}",
                render(
                    &nested,
                    &style,
                    &quote,
                    &style.key_quote,
                    indent,
                    multi,
                    newline
                )
            )
        };
        insert_entry(text, container, &render_fn, &style)
    };
    if edit.op == "delete" {
        let Some(index) = entry else {
            return Ok((text.to_string(), String::new()));
        };
        let value = &container.entries()[index].value;
        if has_computed(value) {
            return Err(Refused(format!("{dotted} is {}", describe(value, text))));
        }
        return Ok((
            remove_entry(text, container, index),
            format!("{dotted}: deleted"),
        ));
    }
    let wanted = edit.value.clone().unwrap_or(Val::Null);
    let Some(index) = entry else {
        if edit.op == "remove" {
            return Ok((text.to_string(), String::new()));
        }
        let value = if edit.op == "set" {
            wanted
        } else {
            Val::List(vec![wanted])
        };
        let shown = show_value(&value);
        return Ok((insert(value), format!("{dotted}: added {shown}")));
    };
    let entry = &container.entries()[index];
    let old = &entry.value;
    if has_computed(old) {
        if (edit.op == "add" || edit.op == "remove") && matches!(old, Node::Container { .. }) {
            return Err(Refused(format!(
                "{dotted} holds a computed entry ({}), so whether {} is in it is unknown",
                excerpt(text, old),
                show_value(&wanted)
            )));
        }
        return Err(Refused(format!("{dotted} is {}", describe(old, text))));
    }
    let current = tree(old, text);
    if edit.op == "set" {
        if same(&current, &wanted) {
            return Ok((text.to_string(), String::new()));
        }
        let multi = matches!(old, Node::Container { entries, .. } if !entries.is_empty())
            && multiline(text, old);
        let indent = line_indent(text, entry.start);
        let new_quote = match old {
            Node::Scalar {
                value: Literal::Str(_),
                quote: q,
                ..
            } if !q.is_empty() => q.clone(),
            _ => quote.clone(),
        };
        let rendered = render(
            &wanted,
            &style,
            &new_quote,
            &style.key_quote,
            &indent,
            multi,
            &style.newline,
        );
        return Ok((
            splice(text, vec![(old.start(), old.end(), rendered)]),
            format!(
                "{dotted}: {} -> {}",
                show_value(&current),
                show_value(&wanted)
            ),
        ));
    }
    if let Node::Scalar {
        value, quote: q, ..
    } = old
    {
        if matches!(value, Literal::Str(_) | Literal::Num(_)) {
            if edit.op == "add" {
                if same(&current, &wanted) {
                    return Ok((text.to_string(), String::new()));
                }
                let item_quote = if q.is_empty() {
                    quote.clone()
                } else {
                    q.clone()
                };
                let rendered = format!(
                    "[{}, {}]",
                    &text[old.start()..old.end()],
                    render(&wanted, &style, &item_quote, "", "", false, "\n")
                );
                return Ok((
                    splice(text, vec![(old.start(), old.end(), rendered)]),
                    format!("{dotted}: added {}", show_value(&wanted)),
                ));
            }
            if same(&current, &wanted) {
                return Ok((
                    splice(text, vec![(old.start(), old.end(), "[]".into())]),
                    format!("{dotted}: removed {}", show_value(&wanted)),
                ));
            }
            return Ok((text.to_string(), String::new()));
        }
        return Err(Refused(format!(
            "{dotted} is {}, not a list",
            describe(old, text)
        )));
    }
    if old.is_object() {
        return Err(Refused(format!("{dotted} is an object, not a list")));
    }
    let matches: Vec<usize> = old
        .entries()
        .iter()
        .enumerate()
        .filter(|(_, e)| same(&tree(&e.value, text), &wanted))
        .map(|(i, _)| i)
        .collect();
    if edit.op == "add" {
        if !matches.is_empty() {
            return Ok((text.to_string(), String::new()));
        }
        let item_quote = container_quote(old, &style);
        let render_fn = |indent: &str, _multi: bool, newline: &str| {
            render(&wanted, &style, &item_quote, "", indent, false, newline)
        };
        return Ok((
            insert_entry(text, old, &render_fn, &style),
            format!("{dotted}: added {}", show_value(&wanted)),
        ));
    }
    let Some(&first) = matches.first() else {
        return Ok((text.to_string(), String::new()));
    };
    Ok((
        remove_entry(text, old, first),
        format!("{dotted}: removed {}", show_value(&wanted)),
    ))
}

/// Apply an edit to a parsed tree, as the text edit should have.
fn expected(tree: &mut Val, edit: &Edit) {
    fn object(v: &mut Val) -> Option<&mut Vec<(Key, Val)>> {
        match v {
            Val::Obj(items) => Some(items),
            _ => None,
        }
    }
    fn child<'v>(items: &'v mut [(Key, Val)], key: &str) -> Option<&'v mut Val> {
        items
            .iter_mut()
            .find(|(k, _)| *k == Key::Name(key.to_string()))
            .map(|(_, v)| v)
    }
    let keys = &edit.path.keys;
    let mut node = tree;
    for key in &keys[..keys.len() - 1] {
        let Some(items) = object(node) else {
            return;
        };
        if child(items, key).is_none() {
            if edit.op == "remove" || edit.op == "delete" {
                return;
            }
            items.push((Key::Name(key.clone()), Val::Obj(Vec::new())));
        }
        node = child(object(node).expect("object"), key).expect("present");
    }
    let last = keys.last().expect("keys").clone();
    let Some(items) = object(node) else {
        return;
    };
    let wanted = edit.value.clone().unwrap_or(Val::Null);
    match edit.op.as_str() {
        "set" => match child(items, &last) {
            Some(v) => *v = wanted,
            None => items.push((Key::Name(last), wanted)),
        },
        "delete" => items.retain(|(k, _)| *k != Key::Name(last.clone())),
        "add" => match child(items, &last) {
            None => items.push((Key::Name(last), Val::List(vec![wanted]))),
            Some(Val::List(list)) => {
                if !list.iter().any(|i| same(i, &wanted)) {
                    list.push(wanted);
                }
            }
            Some(other) => {
                if !same(other, &wanted) {
                    *other = Val::List(vec![other.clone(), wanted]);
                }
            }
        },
        _ => match child(items, &last) {
            Some(Val::List(list)) => list.retain(|i| !same(i, &wanted)),
            Some(other) if same(other, &wanted) => *other = Val::List(Vec::new()),
            _ => {}
        },
    }
}

fn apply_edits(
    text: &str,
    block: &ConfigBlock,
    command: &Command,
) -> Result<(String, Vec<String>), String> {
    let mut text = text.to_string();
    let mut block = block.clone();
    let mut notes = Vec::new();
    for edit in &command.edits {
        loop {
            let (new, note) = apply_one(&text, &block, edit).map_err(|r| r.0)?;
            let changed = new != text;
            if !note.is_empty() {
                notes.push(note.clone());
            }
            if changed {
                text = new;
                block = match find_config(&text) {
                    Ok(Some(b)) => b,
                    Ok(None) => {
                        return Err(
                            "internal check failed: the edited file has no config block".into()
                        )
                    }
                    Err(e) => return Err(format!("internal check failed: {e}")),
                };
            }
            if edit.op != "remove" || note.is_empty() {
                break; // -= removes every copy: run it again until it finds none
            }
        }
    }
    Ok((text, notes))
}

fn line_ends(text: &str) -> &'static str {
    let crlf = text.matches("\r\n").count();
    let lf = text.matches('\n').count() - crlf;
    match (crlf > 0, lf > 0) {
        (true, false) => "crlf",
        (false, true) => "lf",
        (true, true) => "mixed",
        (false, false) => "none",
    }
}

/// What an edited text must be: the same text around the block, and a block that reads back as
/// the expected value.
#[derive(Debug, Clone)]
pub struct Expectation {
    prefix: String,
    suffix: String,
    canon: String,
    line_ends: &'static str,
}

fn expectation(before: &str, block: &ConfigBlock, command: &Command) -> Expectation {
    let mut expected_tree = tree(&block.root, before);
    for edit in &command.edits {
        expected(&mut expected_tree, edit);
    }
    Expectation {
        prefix: before[..block.start()].to_string(),
        suffix: before[block.end()..].to_string(),
        canon: canon(&expected_tree),
        line_ends: line_ends(&before[block.start()..block.end()]),
    }
}

/// Why `after` is not exactly the intended result (empty when it is): it is read again from scratch.
fn verify(after: &str, expect: &Expectation) -> String {
    let block = match find_config(after) {
        Err(e) => return format!("the edited block does not read back ({e})"),
        Ok(None) => return "the edited file has no config block".into(),
        Ok(Some(b)) => b,
    };
    if after[..block.start()] != expect.prefix || after[block.end()..] != expect.suffix {
        return "text outside the config block changed".into();
    }
    if canon(&tree(&block.root, after)) != expect.canon {
        return "the block read back does not hold exactly the intended change".into();
    }
    let ends = line_ends(&after[block.start()..block.end()]);
    if matches!(expect.line_ends, "crlf" | "lf") && ends != expect.line_ends && ends != "none" {
        return format!(
            "the block's line ends changed from {} to {ends}",
            expect.line_ends
        );
    }
    String::new()
}

// ------------------------------------------------------------------------------ files

/// What an edit does to one file.
///
/// `status` is `changed`, `unchanged` (a no-op), `skipped` (an assertion file, or labels on a type
/// that has none), `refused` (`reason` names the computed part or the problem) or `unmatched` (the
/// where clause rules it out).
#[derive(Debug, Clone, Default)]
pub struct FileResult {
    pub path: String,
    pub status: String,
    pub reason: String,
    pub category: String,
    pub action_type: Option<String>,
    pub notes: Vec<String>,
    pub sha256: String,
    pub sha256_after: String,
    pub line_ends: String,
    pub bom: bool,
    pub inline_assertions: bool,
    pub diff: String,
    pub before: Vec<u8>,
    pub after: Vec<u8>,
    expect: Option<Expectation>,
}

impl FileResult {
    pub fn to_json(&self) -> Value {
        let mut out = json!({"path": self.path, "status": self.status});
        for (key, value) in [
            ("reason", &self.reason),
            ("category", &self.category),
            ("sha256", &self.sha256),
            ("sha256_after", &self.sha256_after),
            ("line_ends", &self.line_ends),
            ("diff", &self.diff),
        ] {
            if !value.is_empty() {
                out[key] = json!(value);
            }
        }
        if let Some(kind) = &self.action_type {
            out["action_type"] = json!(kind);
        }
        if !self.notes.is_empty() {
            out["edits"] = json!(self.notes);
        }
        if self.bom {
            out["bom"] = json!(true);
        }
        out
    }
}

fn sha(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn diff(path: &str, before: &str, after: &str, context: usize) -> String {
    let clean = |t: &str| {
        t.split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let (a, b) = (clean(before), clean(after));
    let text = similar::TextDiff::from_lines(&a, &b);
    let mut out = text
        .unified_diff()
        .context_radius(context)
        .header(&format!("a/{path}"), &format!("b/{path}"))
        .to_string();
    while out.ends_with('\n') {
        out.pop();
    }
    out
}

/// Plan `command` on one file's bytes (`path` is its POSIX path from the project folder). Writes
/// nothing.
pub fn edit_file(data: &[u8], path: &str, command: &Command, context: usize) -> FileResult {
    let mut result = FileResult {
        path: path.to_string(),
        status: "refused".into(),
        sha256: sha(data),
        before: data.to_vec(),
        bom: data.starts_with(BOM),
        ..FileResult::default()
    };
    let body = if result.bom { &data[BOM.len()..] } else { data };
    let Ok(text) = std::str::from_utf8(body) else {
        result.reason = "not UTF-8 text (this tool edits UTF-8 files only)".into();
        result.category = "unreadable".into();
        return result;
    };
    result.line_ends = line_ends(text).into();
    let block = match find_config(text) {
        Ok(b) => b,
        Err(e) => {
            let line = text[..e.position.min(text.len())].matches('\n').count() + 1;
            result.reason = format!("the config block could not be read: {e} (line {line})");
            result.category = "unreadable".into();
            return result;
        }
    };
    let facts = Facts {
        path,
        text,
        block: block.as_ref(),
    };
    let kind = facts.action_type();
    result.action_type = kind.clone().ok();
    let named = command.names_assertions();
    if kind.as_deref() == Ok("assertion") && !named {
        result.status = "skipped".into();
        result.category = "assertion".into();
        result.reason =
            "an assertion file (name the type, as in where type in (assertion), to edit it)".into();
        return result;
    }
    if let Some(condition) = &command.where_ {
        match evaluate(condition, &facts) {
            (Some(false), _) => {
                result.status = "unmatched".into();
                return result;
            }
            (None, why) => {
                result.reason = format!("the where clause cannot be decided: {why}");
                result.category = "computed".into();
                return result;
            }
            _ => {}
        }
    }
    if let (Err(reason), false) = (&kind, named) {
        result.reason = format!("{reason}, so it may be an assertion");
        result.category = "computed".into();
        return result;
    }
    let Some(block) = block.as_ref() else {
        result.reason = "no config block (this tool edits existing blocks only)".into();
        result.category = "no-config".into();
        return result;
    };
    result.inline_assertions = block.member("assertions").is_some();
    if command.uses_label_alias() {
        match &kind {
            Err(reason) => {
                result.reason = format!("{reason}, so whether labels apply is unknown");
                result.category = "computed".into();
                return result;
            }
            Ok(k) if !LABEL_TYPES.contains(&k.as_str()) => {
                result.status = "skipped".into();
                result.category = "labels-type".into();
                result.reason = format!(
                    "Dataform has table labels only for {} actions, not {k}",
                    LABEL_TYPES.join(", ")
                );
                return result;
            }
            _ => {}
        }
        if facts.top_level_labels() {
            result.reason = "the block has a top-level labels member, so labels. is ambiguous here (write bigquery.labels or config.labels)".into();
            result.category = "ambiguous".into();
            return result;
        }
    }
    let (new_text, notes) = match apply_edits(text, block, command) {
        Ok(found) => found,
        Err(reason) => {
            result.category = if reason.starts_with("internal check failed") {
                "check"
            } else {
                "computed"
            }
            .into();
            result.reason = reason;
            return result;
        }
    };
    if new_text == text {
        result.status = "unchanged".into();
        result.category = "no-op".into();
        return result;
    }
    let expect = expectation(text, block, command);
    let problem = verify(&new_text, &expect);
    if !problem.is_empty() {
        result.reason = format!("internal check failed: {problem}; nothing will be written");
        result.category = "check".into();
        return result;
    }
    result.expect = Some(expect);
    result.status = "changed".into();
    result.notes = notes;
    let mut after = if result.bom { BOM.to_vec() } else { Vec::new() };
    after.extend_from_slice(new_text.as_bytes());
    result.sha256_after = sha(&after);
    result.after = after;
    result.diff = diff(path, text, &new_text, context);
    result
}

// ------------------------------------------------------------------------------ projects

/// `([(posix path from the root, path to read)], problems)` for the project's `.sqlx` files,
/// chosen as the loader chooses them: under `definitions/` when there is one, without
/// `node_modules`, `.git` or a nested project.
pub fn project_files(root: &Path, globs: &[String]) -> (Vec<(String, PathBuf)>, Vec<String>) {
    let definitions = root.join("definitions");
    let search = if definitions.is_dir() && !definitions.is_symlink() {
        definitions
    } else {
        root.to_path_buf()
    };
    let patterns: Vec<Regex> = globs
        .iter()
        .filter_map(|g| Regex::new(&glob_pattern(&g.replace('\\', "/"))).ok())
        .collect();
    let markers = [".git", "workflow_settings.yaml", "dataform.json"];
    let mut problems = Vec::new();
    let mut found = Vec::new();
    let walker = walkdir::WalkDir::new(&search)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            if e.depth() == 0 {
                return true;
            }
            if e.file_type().is_dir() {
                if name == "node_modules" || name == ".git" {
                    return false;
                }
                // a nested project is not part of this one
                return !markers.iter().any(|m| e.path().join(m).exists());
            }
            true
        });
    for entry in walker {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                problems.push(format!(
                    "{}: {e}",
                    e.path()
                        .map(|p| kumosql_core::fs_paths::display_path(p).to_string())
                        .unwrap_or_default()
                ));
                continue;
            }
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if !path
            .extension()
            .is_some_and(|x| x.to_string_lossy().eq_ignore_ascii_case("sqlx"))
        {
            continue;
        }
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        let relative = relative
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        if !patterns.is_empty() && !patterns.iter().any(|p| p.is_match(&relative)) {
            continue;
        }
        found.push((relative, path.to_path_buf()));
    }
    (found, problems)
}

/// The planned result of one command on a project.
#[derive(Debug, Clone)]
pub struct EditPlan {
    pub root: PathBuf,
    pub command: Command,
    pub globs: Vec<String>,
    pub results: Vec<FileResult>,
    pub problems: Vec<String>,
}

impl EditPlan {
    pub fn changed(&self) -> Vec<&FileResult> {
        self.results
            .iter()
            .filter(|r| r.status == "changed")
            .collect()
    }

    pub fn refused(&self) -> Vec<&FileResult> {
        self.results
            .iter()
            .filter(|r| r.status == "refused")
            .collect()
    }

    pub fn summary(&self) -> Value {
        let count = |s: &str| self.results.iter().filter(|r| r.status == s).count();
        let skipped = |c: &str| {
            self.results
                .iter()
                .filter(|r| r.status == "skipped" && r.category == c)
                .count()
        };
        let edits_assertions = self
            .command
            .edits
            .iter()
            .any(|e| e.path.keys[0] == "assertions");
        json!({
            "files": self.results.len(),
            "matched": self.results.len() - count("unmatched") - skipped("assertion"),
            "changed": count("changed"),
            "unchanged": count("unchanged"),
            "skipped_assertion": skipped("assertion"),
            "skipped_labels_type": skipped("labels-type"),
            "refused": count("refused"),
            "unmatched": count("unmatched"),
            "inline_assertions_kept": self.changed().iter().filter(|r| r.inline_assertions && !edits_assertions).count(),
            "unlisted": self.problems.len(),
        })
    }

    pub fn to_json(&self) -> Value {
        json!({
            "kind": PLAN_KIND,
            "version": PLAN_VERSION,
            "kumosql_version": kumosql_core::VERSION,
            "created": chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            "project": kumosql_core::fs_paths::display_path(&self.root).to_string(),
            "command": self.command.text,
            "files_globs": self.globs,
            "summary": self.summary(),
            "files": self.changed().iter().map(|r| r.to_json()).collect::<Vec<_>>(),
            "refused": self.refused().iter().map(|r| json!({"path": r.path, "reason": r.reason})).collect::<Vec<_>>(),
            "skipped": self.results.iter().filter(|r| r.status == "skipped").map(|r| json!({"path": r.path, "reason": r.reason})).collect::<Vec<_>>(),
            "unlisted": self.problems,
        })
    }
}

/// Plan `command` on every `.sqlx` file of the project at `root` (optionally only those matching
/// `files`, path globs from the project folder). Reads only; nothing is written.
pub fn plan_edit(root: &Path, command: &Command, files: &[String], context: usize) -> EditPlan {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let (found, problems) = project_files(&root, files);
    let mut results = Vec::new();
    for (relative, path) in found {
        match kumosql_core::fs_paths::read(&path) {
            Ok(data) => results.push(edit_file(&data, &relative, command, context)),
            Err(e) => results.push(FileResult {
                path: relative,
                status: "refused".into(),
                reason: format!("could not be read ({e})"),
                category: "unreadable".into(),
                ..FileResult::default()
            }),
        }
    }
    EditPlan {
        root,
        command: command.clone(),
        globs: files.to_vec(),
        results,
        problems,
    }
}

fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let temporary = parent.join(format!(".{name}.{}.{stamp}.tmp", std::process::id()));
    let result = (|| {
        kumosql_core::fs_paths::write(&temporary, data)?;
        if let Ok(meta) = kumosql_core::fs_paths::metadata(path) {
            let _ = kumosql_core::fs_paths::set_permissions(&temporary, meta.permissions());
        }
        kumosql_core::fs_paths::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = kumosql_core::fs_paths::remove_file(&temporary);
    }
    result
}

/// The outcome of writing one planned file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Written {
    pub path: String,
    pub ok: bool,
    pub reason: String,
}

fn written(path: &str, ok: bool, reason: impl Into<String>) -> Written {
    Written {
        path: path.to_string(),
        ok,
        reason: reason.into(),
    }
}

/// Write one planned file if it still holds what was planned, then read it back and check it
/// again.
fn write_checked(path: &Path, result: &FileResult) -> Written {
    let current = match kumosql_core::fs_paths::read(path) {
        Ok(c) => c,
        Err(e) => return written(&result.path, false, format!("could not be read ({e})")),
    };
    if sha(&current) != result.sha256 {
        return written(
            &result.path,
            false,
            "changed since it was planned; nothing was written (plan again)",
        );
    }
    if let Err(e) = write_atomic(path, &result.after) {
        return written(&result.path, false, format!("could not be written ({e})"));
    }
    let Ok(back) = kumosql_core::fs_paths::read(path) else {
        return written(&result.path, false, "could not be read back after writing");
    };
    if back != result.after {
        return written(
            &result.path,
            false,
            "the file read back differs from what was written",
        );
    }
    let body = if result.bom {
        &back[BOM.len()..]
    } else {
        &back[..]
    };
    let problem = match (std::str::from_utf8(body), &result.expect) {
        (Ok(text), Some(expect)) => verify(text, expect),
        (Err(e), _) => e.to_string(),
        (Ok(_), None) => "no expectation was recorded".into(),
    };
    if !problem.is_empty() {
        return written(
            &result.path,
            false,
            format!("written, but the check after writing failed: {problem}"),
        );
    }
    written(&result.path, true, "")
}

/// Write every changed file of `plan` atomically; a file that changed since it was planned is
/// refused.
pub fn apply_plan(plan: &EditPlan) -> Vec<Written> {
    plan.changed()
        .iter()
        .map(|r| write_checked(&plan.root.join(&r.path), r))
        .collect()
}

/// Read a plan saved by `to_json` (kind and version checked).
pub fn load_plan(path: &Path) -> Result<Value, String> {
    let raw = kumosql_core::fs_paths::read_to_string(path)
        .map_err(|e| format!("{}: {e}", kumosql_core::fs_paths::display_path(path)))?;
    let saved: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("{}: {e}", kumosql_core::fs_paths::display_path(path)))?;
    if saved.get("kind").and_then(Value::as_str) != Some(PLAN_KIND) {
        return Err(format!(
            "{} is not a sqlx-config plan",
            kumosql_core::fs_paths::display_path(path)
        ));
    }
    if saved.get("version").and_then(Value::as_u64) != Some(PLAN_VERSION) {
        return Err(format!(
            "{} is a version {} plan; this KumoSQL reads version {PLAN_VERSION}",
            kumosql_core::fs_paths::display_path(path),
            saved.get("version").cloned().unwrap_or(Value::Null)
        ));
    }
    Ok(saved)
}

/// Whether a saved plan's `path` is a plain path inside the project, as plans write them: forward
/// slashes only, no backslash, drive, colon or NUL, not absolute, and no empty, `.` or `..` part.
fn safe_relative_project_path(relative: &str) -> bool {
    !relative.is_empty()
        && !relative.contains(['\\', ':', '\0'])
        && !relative.starts_with('/')
        && !relative
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
}

/// Apply a saved plan: each listed file must still have the sha256 it had when planned, and the
/// command must still give the planned bytes; files not in the plan are not touched.
pub fn apply_saved_plan(
    root: &Path,
    saved: &Value,
) -> Result<(Vec<Written>, Command), CommandError> {
    let command = parse_command(
        saved.get("command").and_then(Value::as_str).unwrap_or(""),
        false,
    )?;
    let base = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let mut out = Vec::new();
    for entry in saved
        .get("files")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let relative = entry.get("path").and_then(Value::as_str).unwrap_or("");
        if !safe_relative_project_path(relative) {
            out.push(written(relative, false, "not a path inside the project"));
            continue;
        }
        let path = base.join(relative);
        // the file itself, after every link: a link inside the project to a file outside it is
        // refused like a path that names one
        match path.canonicalize() {
            Ok(resolved) if resolved != base && resolved.starts_with(&base) => {}
            Ok(_) => {
                out.push(written(relative, false, "not a path inside the project"));
                continue;
            }
            Err(e) => {
                out.push(written(relative, false, format!("could not be read ({e})")));
                continue;
            }
        }
        let data = match kumosql_core::fs_paths::read(&path) {
            Ok(d) => d,
            Err(e) => {
                out.push(written(relative, false, format!("could not be read ({e})")));
                continue;
            }
        };
        if Some(sha(&data).as_str()) != entry.get("sha256").and_then(Value::as_str) {
            out.push(written(
                relative,
                false,
                "changed since the plan was made (its sha256 differs); nothing was written",
            ));
            continue;
        }
        let result = edit_file(&data, relative, &command, 3);
        if result.status != "changed"
            || Some(result.sha256_after.as_str())
                != entry.get("sha256_after").and_then(Value::as_str)
        {
            out.push(written(
                relative,
                false,
                "the command no longer gives the planned result; nothing was written",
            ));
            continue;
        }
        out.push(write_checked(&path, &result));
    }
    Ok((out, command))
}

/// One file `show` lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShowRow {
    pub path: String,
    pub action_type: Option<String>,
    pub values: Vec<(String, String)>,
    /// `matched`, `unknown` (the where clause cannot be decided) or `unreadable`.
    pub status: String,
    pub reason: String,
}

/// `(rows, files read, problems)`: the files the where clause selects, with the values of the
/// command's paths (by default type, name, tags and labels). Assertion files are listed too.
pub fn show_project(
    root: &Path,
    command: &Command,
    files: &[String],
) -> (Vec<ShowRow>, usize, Vec<String>) {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let paths: Vec<PathRef> = if command.paths.is_empty() {
        let p = |name: &str, where_: bool| {
            path_ref(vec![name.to_string()], false, name, where_).expect("a plain path")
        };
        vec![
            p("type", true),
            p("name", true),
            p("tags", false),
            p("labels", false),
        ]
    } else {
        command.paths.clone()
    };
    let (found, problems) = project_files(&root, files);
    let mut rows = Vec::new();
    for (relative, path) in &found {
        let read = kumosql_core::fs_paths::read(path)
            .map_err(|e| e.to_string())
            .and_then(|data| {
                let body = data.strip_prefix(BOM).unwrap_or(&data);
                String::from_utf8(body.to_vec()).map_err(|e| e.to_string())
            })
            .and_then(|text| {
                let block = find_config(&text).map_err(|e| e.to_string())?;
                Ok((text, block))
            });
        let (text, block) = match read {
            Ok(found) => found,
            Err(reason) => {
                rows.push(ShowRow {
                    path: relative.clone(),
                    action_type: None,
                    values: Vec::new(),
                    status: "unreadable".into(),
                    reason,
                });
                continue;
            }
        };
        let facts = Facts {
            path: relative,
            text: &text,
            block: block.as_ref(),
        };
        if let Some(condition) = &command.where_ {
            match evaluate(condition, &facts) {
                (Some(false), _) => continue,
                (None, why) => {
                    rows.push(ShowRow {
                        path: relative.clone(),
                        action_type: facts.action_type().ok(),
                        values: Vec::new(),
                        status: "unknown".into(),
                        reason: why,
                    });
                    continue;
                }
                _ => {}
            }
        }
        let values = paths
            .iter()
            .map(|r| {
                let shown = match facts.read(r) {
                    Read::Missing => "-".to_string(),
                    Read::Unknown(reason) => format!("<unknown: {reason}>"),
                    Read::Value(v) => show_value(&v),
                };
                (r.written.clone(), shown)
            })
            .collect();
        rows.push(ShowRow {
            path: relative.clone(),
            action_type: facts.action_type().ok(),
            values,
            status: "matched".into(),
            reason: String::new(),
        });
    }
    (rows, found.len(), problems)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(text: &str, command: &str) -> FileResult {
        let command = parse_command(command, false).unwrap();
        edit_file(text.as_bytes(), "definitions/x.sqlx", &command, 3)
    }

    fn after(result: &FileResult) -> String {
        String::from_utf8(result.after.clone()).unwrap()
    }

    #[test]
    fn reads_a_config_block_with_spans() {
        let text = "config {\n  type: \"table\", // the type\n  tags: ['a', \"b\"],\n  bigquery: { labels: { team: `x` } },\n}\nSELECT 1";
        let block = find_config(text).unwrap().unwrap();
        assert_eq!(
            &text[block.start()..block.end()],
            &text[7..text.find("\nSELECT").unwrap()]
        );
        let tags = block.member("tags").unwrap();
        assert_eq!(&text[tags.value.start()..tags.value.end()], "['a', \"b\"]");
        assert_eq!(
            tree(&block.root, text).get("tags"),
            Some(&Val::List(vec![Val::Str("a".into()), Val::Str("b".into())]))
        );
        assert!(find_config("SELECT 1").unwrap().is_none());
        assert!(find_config("config { a: 1 b: 2 }\nSELECT 1").is_err());
    }

    #[test]
    fn sets_a_label_keeping_every_other_byte() {
        let text = "config {\r\n  type: 'table',\r\n  // keep me\r\n  bigquery: {\r\n    labels: { cost: 'x' },\r\n  },\r\n}\r\nSELECT 'config { not: here }' AS s\r\n";
        let result = edit(
            text,
            "labels.team = \"finance\" where type in (table, view)",
        );
        assert_eq!(result.status, "changed", "{}", result.reason);
        let new = after(&result);
        assert!(
            new.contains("labels: { cost: 'x', team: 'finance' }"),
            "{new}"
        );
        assert!(new.contains("// keep me\r\n"));
        assert!(new.ends_with("SELECT 'config { not: here }' AS s\r\n"));
        assert_eq!(
            result.notes,
            vec!["bigquery.labels.team: added \"finance\"".to_string()]
        );
        // a second run is a no-op
        let again = edit(&new, "labels.team = \"finance\"");
        assert_eq!(again.status, "unchanged");
    }

    #[test]
    fn adds_and_removes_tags_in_multiline_lists() {
        let text = "config {\n  type: \"view\",\n  tags: [\n    \"daily\",\n    \"old\",\n  ],\n}\nSELECT 1";
        let result = edit(text, "tags += \"finance\"; tags -= \"old\"");
        assert_eq!(result.status, "changed", "{}", result.reason);
        assert_eq!(
            after(&result),
            "config {\n  type: \"view\",\n  tags: [\n    \"daily\",\n    \"finance\",\n  ],\n}\nSELECT 1"
        );
        let fresh = edit("config { type: \"table\" }\nSELECT 1", "tags += \"x\"");
        assert_eq!(
            after(&fresh),
            "config { type: \"table\", tags: [\"x\"] }\nSELECT 1"
        );
        let deleted = edit(
            "config { type: \"table\", tags: [\"x\"] }\nSELECT 1",
            "delete tags",
        );
        assert_eq!(after(&deleted), "config { type: \"table\" }\nSELECT 1");
    }

    #[test]
    fn refuses_computed_parts_and_skips_assertions() {
        let computed = edit(
            "config { type: \"table\", tags: someTags }\nSELECT 1",
            "tags += \"x\"",
        );
        assert_eq!(computed.status, "refused");
        assert!(
            computed.reason.contains("a variable"),
            "{}",
            computed.reason
        );
        let spread = edit(
            "config { type: \"table\", bigquery: { ...shared } }\nSELECT 1",
            "labels.a = \"b\"",
        );
        assert_eq!(spread.status, "refused");
        assert!(spread.reason.contains("spread"), "{}", spread.reason);
        let assertion = edit("config { type: \"assertion\" }\nSELECT 1", "tags += \"x\"");
        assert_eq!(assertion.status, "skipped");
        let named = edit(
            "config { type: \"assertion\" }\nSELECT 1",
            "tags += \"x\" where type in (assertion)",
        );
        assert_eq!(named.status, "changed");
        let labels_on_operations = edit(
            "config { type: \"operations\" }\nSELECT 1",
            "labels.a = \"b\"",
        );
        assert_eq!(labels_on_operations.category, "labels-type");
        let unknown = edit("config { type: kind }\nSELECT 1", "tags += \"x\"");
        assert_eq!(unknown.status, "refused");
    }

    #[test]
    fn where_clauses_are_three_valued() {
        let text = "config { type: \"table\", name: \"stg_orders\", tags: [\"pii\", x] }\nSELECT 1";
        let block = find_config(text).unwrap();
        let facts = Facts {
            path: "definitions/stg_orders.sqlx",
            text,
            block: block.as_ref(),
        };
        let check = |w: &str| {
            let c = parse_command(&format!("tags += \"y\" where {w}"), false).unwrap();
            evaluate(c.where_.as_ref().unwrap(), &facts).0
        };
        assert_eq!(check("name ~ \"^stg_\""), Some(true));
        assert_eq!(check("tags has \"pii\""), Some(true));
        assert_eq!(
            check("tags has \"other\""),
            None,
            "a computed item may be it"
        );
        assert_eq!(check("file like \"definitions/**/*.sqlx\""), Some(true));
        assert_eq!(check("not type in (view)"), Some(true));
        assert_eq!(check("type in (view) and tags has \"other\""), Some(false));
        assert!(parse_command("tags += \"y\" where type in (tabel)", false).is_err());
        assert!(parse_command("tags = ", false).is_err());
        assert!(parse_command("where type in (table)", false).is_err());
    }

    #[test]
    fn plans_are_applied_only_when_files_are_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        kumosql_core::fs_paths::create_dir_all(dir.path().join("definitions/sub")).unwrap();
        let a = dir.path().join("definitions/a.sqlx");
        let b = dir.path().join("definitions/sub/b.sqlx");
        kumosql_core::fs_paths::write(&a, "config { type: \"table\" }\nSELECT 1").unwrap();
        kumosql_core::fs_paths::write(&b, "config { type: \"view\", tags: [\"x\"] }\nSELECT 2")
            .unwrap();
        let command = parse_command("tags += \"finance\"", false).unwrap();
        let plan = plan_edit(dir.path(), &command, &[], 3);
        assert_eq!(plan.changed().len(), 2);
        assert_eq!(plan.summary()["changed"], 2);
        let saved = plan.to_json();
        assert_eq!(saved["files"].as_array().unwrap().len(), 2);
        // nothing is written by planning
        assert_eq!(
            kumosql_core::fs_paths::read_to_string(&a).unwrap(),
            "config { type: \"table\" }\nSELECT 1"
        );
        kumosql_core::fs_paths::write(&b, "config { type: \"view\", tags: [\"y\"] }\nSELECT 2")
            .unwrap();
        let (written, _) = apply_saved_plan(dir.path(), &saved).unwrap();
        assert!(written
            .iter()
            .any(|w| w.path == "definitions/a.sqlx" && w.ok));
        assert!(written
            .iter()
            .any(|w| w.path == "definitions/sub/b.sqlx" && !w.ok && w.reason.contains("sha256")));
        assert_eq!(
            kumosql_core::fs_paths::read_to_string(&a).unwrap(),
            "config { type: \"table\", tags: [\"finance\"] }\nSELECT 1"
        );
        let only_sub = plan_edit(
            dir.path(),
            &command,
            &["definitions/sub/*.sqlx".to_string()],
            3,
        );
        assert_eq!(only_sub.results.len(), 1);
        let show = parse_command("tags where type in (view)", true).unwrap();
        let (rows, read, _) = show_project(dir.path(), &show, &[]);
        assert_eq!(read, 2);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].values,
            vec![("tags".to_string(), "[\"y\"]".to_string())]
        );
    }

    #[test]
    fn globs_follow_folders() {
        let re = Regex::new(&glob_pattern("definitions/**/*.sqlx")).unwrap();
        assert!(re.is_match("definitions/a.sqlx"));
        assert!(re.is_match("definitions/x/y/a.sqlx"));
        assert!(!re.is_match("other/a.sqlx"));
        let single = Regex::new(&glob_pattern("definitions/*.sqlx")).unwrap();
        assert!(!single.is_match("definitions/x/a.sqlx"));
    }
}

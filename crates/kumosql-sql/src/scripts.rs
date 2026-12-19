//! BigQuery scripts: break them into statements and follow what flows between them.
//!
//! Mirrors `kumosql.scripts`. A script is several statements run together, with variables,
//! temporary tables, control flow and stored procedures between them. Reading happens in steps:
//!
//! 1. [`split_script`] cuts the text into statements with a small lexer that knows strings (raw,
//!    triple-quoted), comments, quoted names and nested `BEGIN ... END`, `IF`, `LOOP`, `WHILE`,
//!    `FOR`, `REPEAT` and `CASE` blocks. Semicolons inside any of those never split.
//! 2. Each statement is *kept* (it reads or writes tables), *ignored* (scalar `DECLARE`/`SET`,
//!    `ASSERT`, transactions, `LOAD DATA`, definitions outside tables, control-flow shells) or
//!    *unknown* (it might read tables and could not be understood). Unknown is never guessed.
//! 3. Kept statements are followed in order. A temporary table remembers what it was built from,
//!    a script variable remembers the tables its value came from, a statement inside an `IF`, loop
//!    or exception handler is a *possible* edge, and a temporary table one query defines is spliced
//!    into the final query as a CTE so column lineage reaches the real sources.
//! 4. `EXECUTE IMMEDIATE` is read as the statement it runs when its text is known without running
//!    anything: literals, and script variables that hold a constant on every path, joined by `||`,
//!    `CONCAT`, `REPLACE` or a plain `FORMAT` (see [`ScriptAnalysis::dynamic_sql`]).
//!
//! Nothing here echoes SQL text: [`ScriptAnalysis::report`] carries counts, kinds and line numbers.

use std::collections::HashSet;
use std::sync::OnceLock;

use indexmap::{IndexMap, IndexSet};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::ast::*;
use crate::parser::parse_statements;
use crate::printer::to_sql_compact;

#[cfg(test)]
#[path = "scripts/lean.rs"]
mod lean;

/// Deepest chain of `CALL`s followed.
pub const MAX_PROCEDURE_DEPTH: usize = 8;
/// Deepest nesting of `EXECUTE IMMEDIATE` followed.
pub const MAX_NESTED_SQL_DEPTH: usize = 3;
/// Longest text (in bytes) a script value may hold and still be read as `EXECUTE IMMEDIATE` SQL; a
/// longer value is unknown, so repeated concatenation cannot grow without bound.
pub const MAX_DYNAMIC_SQL_BYTES: usize = 1_000_000;
/// Trial runs of a loop body before its variables are called unsettled.
pub const MAX_LOOP_PASSES: usize = 12;
/// Deepest nesting of loops followed.
pub const MAX_LOOP_NESTING: usize = 4;

type Tables = IndexMap<String, TableName>;

// ------------------------------------------------------------------------ lexer

/// What a script token is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TokKind {
    Word,
    String,
    Quoted,
    Number,
    Punct,
    Semicolon,
}

/// A token of the script lexer (comments dropped, unterminated strings tolerated).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tok {
    pub kind: TokKind,
    pub text: String,
    pub start: usize,
    pub end: usize,
}

impl Tok {
    /// Upper-cased text of a word, empty otherwise.
    pub fn up(&self) -> String {
        if self.kind == TokKind::Word {
            self.text.to_ascii_uppercase()
        } else {
            String::new()
        }
    }
}

/// Exclusive token end and the delimiter width only if the literal closed.
fn scan_string(text: &str, start: usize) -> (usize, Option<usize>) {
    let bytes = text.as_bytes();
    let quote = bytes[start];
    let triple = bytes.get(start + 1) == Some(&quote) && bytes.get(start + 2) == Some(&quote);
    let closer_len = if triple { 3 } else { 1 };
    let mut i = start + closer_len;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
        } else if bytes[i] == quote
            && (!triple || (bytes.get(i + 1) == Some(&quote) && bytes.get(i + 2) == Some(&quote)))
        {
            return (i + closer_len, Some(closer_len));
        } else if !triple && bytes[i] == b'\n' {
            return (i, None); // an unterminated one-line string stops at the line end
        } else {
            i += 1;
        }
    }
    (bytes.len(), None)
}

fn char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

/// Tokens of BigQuery SQL with comments dropped. Unterminated strings run to the end of their line.
pub fn lex(text: &str) -> Vec<Tok> {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut tokens = Vec::new();
    let mut i = 0;
    let push = |tokens: &mut Vec<Tok>, kind: TokKind, start: usize, end: usize| {
        tokens.push(Tok {
            kind,
            text: text[start..end].to_string(),
            start,
            end,
        })
    };
    while i < n {
        let c = bytes[i];
        if c.is_ascii_whitespace() {
            i += 1;
        } else if c == b'#' || text[i..].starts_with("--") {
            i = text[i..].find('\n').map_or(n, |j| i + j + 1);
        } else if text[i..].starts_with("/*") {
            i = text[i + 2..].find("*/").map_or(n, |j| i + 2 + j + 2);
        } else if c == b'\'' || c == b'"' {
            let (end, _) = scan_string(text, i);
            push(&mut tokens, TokKind::String, i, end);
            i = end;
        } else if c == b'`' {
            let mut j = i + 1;
            while j < n && bytes[j] != b'`' {
                j += if bytes[j] == b'\\' { 2 } else { 1 };
            }
            let end = char_boundary(text, (j + 1).min(n));
            push(&mut tokens, TokKind::Quoted, i, end);
            i = end;
        } else if c == b';' {
            push(&mut tokens, TokKind::Semicolon, i, i + 1);
            i += 1;
        } else if c.is_ascii_alphabetic() || c == b'_' {
            let mut j = i;
            while j < n
                && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_' || bytes[j] == b'$')
            {
                j += 1;
            }
            let word = text[i..j].to_ascii_lowercase();
            if matches!(word.as_str(), "r" | "b" | "rb" | "br")
                && j < n
                && (bytes[j] == b'\'' || bytes[j] == b'"')
            {
                let (end, _) = scan_string(text, j);
                push(&mut tokens, TokKind::String, i, end);
                i = end;
            } else {
                push(&mut tokens, TokKind::Word, i, j);
                i = j;
            }
        } else if c.is_ascii_digit() {
            let mut j = i;
            while j < n
                && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_' || bytes[j] == b'.')
            {
                j += 1;
            }
            push(&mut tokens, TokKind::Number, i, j);
            i = j;
        } else {
            let len = text[i..].chars().next().map_or(1, char::len_utf8);
            push(&mut tokens, TokKind::Punct, i, i + len);
            i += len;
        }
    }
    tokens
}

/// The value of one complete string token. Returns `None` for bytes, missing
/// delimiters, trailing text or an escape it does not decode.
pub fn string_value(token: &str) -> Option<String> {
    let prefix_len = token.find(['\'', '"'])?;
    let prefix = token[..prefix_len].to_ascii_lowercase();
    if prefix.contains('b') {
        return None;
    }
    let (end, width) = scan_string(token, prefix_len);
    let q = width?;
    if end != token.len() {
        return None;
    }
    let inner = token.get(prefix_len + q..end - q)?;
    if prefix.contains('r') || !inner.contains('\\') {
        return Some(inner.to_string());
    }
    let mut out = String::new();
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            let next = chars.next()?;
            out.push(match next {
                'n' => '\n',
                't' => '\t',
                'r' => '\r',
                '\\' => '\\',
                '\'' => '\'',
                '"' => '"',
                '`' => '`',
                '?' => '?',
                _ => return None,
            });
        } else {
            out.push(c);
        }
    }
    Some(out)
}

// ------------------------------------------------------------------------ statement tree

/// The kind of a script node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NodeKind {
    Stmt,
    Begin,
    If,
    While,
    Loop,
    For,
    Repeat,
    Case,
    Procedure,
}

/// One statement or control structure of a script.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptNode {
    pub kind: NodeKind,
    pub start: usize,
    pub end: usize,
    /// A statement's text; a control structure's condition text.
    pub header: String,
    pub branches: Vec<Vec<ScriptNode>>,
    /// A procedure's name, a FOR loop's variable.
    pub name: String,
    /// A FOR loop's query.
    pub query: String,
    /// A procedure's parameter list.
    pub params: String,
    /// Every condition that picks a path: IF/ELSEIF, CASE and WHEN, WHILE, UNTIL.
    pub conditions: Vec<String>,
}

impl ScriptNode {
    fn new(kind: NodeKind, start: usize) -> Self {
        ScriptNode {
            kind,
            start,
            end: start,
            header: String::new(),
            branches: Vec::new(),
            name: String::new(),
            query: String::new(),
            params: String::new(),
            conditions: Vec::new(),
        }
    }
}

struct Splitter<'a> {
    text: &'a str,
    toks: Vec<Tok>,
    i: usize,
}

impl<'a> Splitter<'a> {
    fn peek(&self, offset: usize) -> Option<&Tok> {
        self.toks.get(self.i + offset)
    }

    fn word(&self, offset: usize) -> String {
        self.peek(offset).map(Tok::up).unwrap_or_default()
    }

    fn n(&self) -> usize {
        self.toks.len()
    }

    fn skip_to_semicolon(&mut self) {
        while self.i < self.n() && self.toks[self.i].kind != TokKind::Semicolon {
            self.i += 1;
        }
        if self.i < self.n() {
            self.i += 1;
        }
    }

    /// Token range up to a keyword in `stop` at parenthesis and CASE depth zero; leaves `i` on it.
    fn scan_until(&mut self, stop: &[&str]) -> (usize, usize) {
        let start = self.i;
        let mut depth = 0usize;
        let mut case = 0usize;
        while self.i < self.n() {
            let t = &self.toks[self.i];
            match t.kind {
                TokKind::Punct if t.text == "(" => depth += 1,
                TokKind::Punct if t.text == ")" => depth = depth.saturating_sub(1),
                TokKind::Word => {
                    let up = t.up();
                    if up == "CASE" {
                        case += 1;
                    } else if up == "END" && case > 0 {
                        case -= 1;
                    } else if depth == 0 && case == 0 && stop.contains(&up.as_str()) {
                        break;
                    }
                }
                TokKind::Semicolon if depth == 0 => break,
                _ => {}
            }
            self.i += 1;
        }
        (start, self.i)
    }

    /// Consume a header separator if present. For an unfinished header,
    /// leave the cursor at EOF so last_end can still read the last token.
    fn scan_through(&mut self, stop: &[&str]) -> (usize, usize) {
        let header = self.scan_until(stop);
        if self.i < self.n() {
            self.i += 1;
        }
        header
    }

    fn text_of(&self, a: usize, b: usize) -> String {
        if a >= b || a >= self.n() {
            return String::new();
        }
        self.text[self.toks[a].start..self.toks[b - 1].end].to_string()
    }

    fn block(&mut self, terminators: &[&str]) -> Vec<ScriptNode> {
        let mut nodes = Vec::new();
        while self.i < self.n() {
            let t = &self.toks[self.i];
            if t.kind == TokKind::Semicolon {
                self.i += 1;
                continue;
            }
            if t.kind == TokKind::Word && terminators.contains(&t.up().as_str()) {
                break;
            }
            if let Some(node) = self.statement(!terminators.is_empty()) {
                nodes.push(node);
            }
        }
        nodes
    }

    fn statement(&mut self, inside_block: bool) -> Option<ScriptNode> {
        // an optional `label:` before a block
        if self.peek(1).is_some_and(|t| t.text == ":")
            && self.toks[self.i].kind == TokKind::Word
            && ["BEGIN", "LOOP", "WHILE", "FOR", "REPEAT"].contains(&self.word(2).as_str())
        {
            self.i += 2;
        }
        let first = self.word(0);
        let begin = self.toks[self.i].start;
        if first == "BEGIN"
            && !["TRANSACTION", ""].contains(&self.word(1).as_str())
            && self.peek(1).is_some_and(|t| t.kind != TokKind::Semicolon)
        {
            return Some(self.begin_block(begin));
        }
        if first == "IF"
            && (self.peek(1).is_some_and(|t| t.text != "(") || self.control_if_call_is_statement())
        {
            return Some(self.if_block(begin));
        }
        match first.as_str() {
            "WHILE" => return Some(self.simple_loop(begin, NodeKind::While, &["DO"])),
            "LOOP" => return Some(self.simple_loop(begin, NodeKind::Loop, &[])),
            "REPEAT" => return Some(self.repeat_block(begin)),
            "FOR" if self.word(2) == "IN" => return Some(self.for_block(begin)),
            "CASE" => return Some(self.case_block(begin)),
            "CREATE" => {
                if let Some(node) = self.maybe_procedure(begin) {
                    return Some(node);
                }
            }
            _ => {}
        }
        self.simple(inside_block)
    }

    fn control_if_call_is_statement(&self) -> bool {
        // `IF(cond, a, b)` opens no statement of its own; an IF statement is `IF cond THEN`
        let mut depth = 0i32;
        for t in &self.toks[self.i..] {
            match t.kind {
                TokKind::Punct if t.text == "(" => depth += 1,
                TokKind::Punct if t.text == ")" => depth -= 1,
                TokKind::Semicolon => return false,
                TokKind::Word if t.up() == "THEN" && depth == 0 => return true,
                _ => {}
            }
        }
        false
    }

    fn end_statement(&mut self) {
        if self.word(0) == "END" {
            self.i += 1;
        }
        self.skip_to_semicolon();
    }

    fn last_end(&self, fallback: usize) -> usize {
        if self.i > 0 {
            self.toks[self.i - 1].end
        } else {
            fallback
        }
    }

    fn exception_handler(&mut self, node: &mut ScriptNode) {
        if self.word(0) == "EXCEPTION" {
            self.i += 1;
            if self.word(0) == "WHEN" {
                self.scan_through(&["THEN"]);
            }
            node.branches.push(self.block(&["END"]));
        }
    }

    fn begin_block(&mut self, begin: usize) -> ScriptNode {
        self.i += 1;
        let mut node = ScriptNode::new(NodeKind::Begin, begin);
        node.branches.push(self.block(&["END", "EXCEPTION"]));
        self.exception_handler(&mut node);
        self.end_statement();
        node.end = self.last_end(begin);
        node
    }

    fn if_block(&mut self, begin: usize) -> ScriptNode {
        self.i += 1;
        let (a, b) = self.scan_through(&["THEN"]);
        let mut node = ScriptNode::new(NodeKind::If, begin);
        node.header = self.text_of(a, b);
        node.conditions.push(node.header.clone());
        node.branches.push(self.block(&["ELSEIF", "ELSE", "END"]));
        while ["ELSEIF", "ELSE"].contains(&self.word(0).as_str()) {
            if self.word(0) == "ELSEIF" {
                self.i += 1;
                let (a, b) = self.scan_through(&["THEN"]);
                node.conditions.push(self.text_of(a, b));
            } else {
                self.i += 1; // ELSE
            }
            node.branches.push(self.block(&["ELSEIF", "ELSE", "END"]));
        }
        self.end_statement();
        node.end = self.last_end(begin);
        node
    }

    fn simple_loop(&mut self, begin: usize, kind: NodeKind, header_stop: &[&str]) -> ScriptNode {
        self.i += 1;
        let mut node = ScriptNode::new(kind, begin);
        if !header_stop.is_empty() {
            let (a, b) = self.scan_through(header_stop);
            node.header = self.text_of(a, b);
            node.conditions.push(node.header.clone());
        }
        node.branches.push(self.block(&["END"]));
        self.end_statement();
        node.end = self.last_end(begin);
        node
    }

    fn repeat_block(&mut self, begin: usize) -> ScriptNode {
        self.i += 1;
        let mut node = ScriptNode::new(NodeKind::Repeat, begin);
        node.branches.push(self.block(&["UNTIL", "END"]));
        if self.word(0) == "UNTIL" {
            self.i += 1;
            let (a, b) = self.scan_until(&["END"]);
            node.header = self.text_of(a, b);
            node.conditions.push(node.header.clone());
        }
        self.end_statement();
        node.end = self.last_end(begin);
        node
    }

    fn for_block(&mut self, begin: usize) -> ScriptNode {
        let variable = self.toks[self.i + 1].text.clone();
        self.i += 3; // FOR var IN
        let (a, b) = self.scan_through(&["DO"]);
        let mut query = self.text_of(a, b).trim().to_string();
        if query.starts_with('(') && query.ends_with(')') {
            query = query[1..query.len() - 1].to_string();
        }
        let mut node = ScriptNode::new(NodeKind::For, begin);
        node.name = variable;
        node.query = query;
        node.branches.push(self.block(&["END"]));
        self.end_statement();
        node.end = self.last_end(begin);
        node
    }

    fn case_block(&mut self, begin: usize) -> ScriptNode {
        self.i += 1;
        let (a, b) = self.scan_until(&["WHEN"]);
        let mut node = ScriptNode::new(NodeKind::Case, begin);
        node.header = self.text_of(a, b);
        if !node.header.trim().is_empty() {
            node.conditions.push(node.header.clone());
        }
        while ["WHEN", "ELSE"].contains(&self.word(0).as_str()) {
            if self.word(0) == "WHEN" {
                self.i += 1;
                let (a, b) = self.scan_through(&["THEN"]);
                node.conditions.push(self.text_of(a, b));
            } else {
                self.i += 1; // ELSE
            }
            node.branches.push(self.block(&["WHEN", "ELSE", "END"]));
        }
        self.end_statement();
        node.end = self.last_end(begin);
        node
    }

    fn maybe_procedure(&mut self, begin: usize) -> Option<ScriptNode> {
        let mut j = self.i + 1;
        while j < self.n()
            && ["OR", "REPLACE", "TEMP", "TEMPORARY"].contains(&self.toks[j].up().as_str())
        {
            j += 1;
        }
        if !(j < self.n() && self.toks[j].up() == "PROCEDURE") {
            return None;
        }
        j += 1;
        if j < self.n() && self.toks[j].up() == "IF" {
            j += 3; // IF NOT EXISTS
        }
        let mut name_parts = Vec::new();
        while j < self.n()
            && (matches!(self.toks[j].kind, TokKind::Word | TokKind::Quoted)
                || self.toks[j].text == ".")
        {
            name_parts.push(self.toks[j].text.clone());
            j += 1;
        }
        // parameter list, then OPTIONS(...) / LANGUAGE ..., then BEGIN
        let params_start = j;
        let mut k = j;
        let mut depth = 0i32;
        loop {
            if k >= self.n() {
                return None;
            }
            let t = &self.toks[k];
            match t.kind {
                TokKind::Punct if t.text == "(" => depth += 1,
                TokKind::Punct if t.text == ")" => depth -= 1,
                TokKind::Semicolon if depth == 0 => return None, // no body here (a language other than SQL)
                TokKind::Word if t.up() == "BEGIN" && depth == 0 => break,
                _ => {}
            }
            k += 1;
        }
        let mut node = ScriptNode::new(NodeKind::Procedure, begin);
        node.name = name_parts.concat().replace('`', "");
        node.params = self.text_of(params_start, k);
        self.i = k + 1;
        node.branches.push(self.block(&["END", "EXCEPTION"]));
        self.exception_handler(&mut node);
        self.end_statement();
        node.end = self.last_end(begin);
        Some(node)
    }

    fn simple(&mut self, inside_block: bool) -> Option<ScriptNode> {
        let start = self.i;
        let mut depth = 0usize;
        let mut case = 0usize;
        while self.i < self.n() {
            let t = &self.toks[self.i];
            match t.kind {
                TokKind::Semicolon => break,
                TokKind::Punct => {
                    if t.text == "(" {
                        depth += 1;
                    } else if t.text == ")" && depth > 0 {
                        depth -= 1;
                    }
                }
                TokKind::Word => {
                    let up = t.up();
                    if up == "CASE" {
                        case += 1;
                    } else if up == "END" {
                        if case > 0 {
                            case -= 1;
                        } else if inside_block && depth == 0 {
                            break; // the block's END closes a last statement written without its semicolon
                        }
                    }
                }
                _ => {}
            }
            self.i += 1;
        }
        let stop = self.i;
        if self.i < self.n() && self.toks[self.i].kind == TokKind::Semicolon {
            self.i += 1;
        }
        if stop == start {
            if self.i == start && self.i < self.n() {
                self.i += 1; // a stray END or keyword at the top level: step over it
            }
            return None;
        }
        let mut node = ScriptNode::new(NodeKind::Stmt, self.toks[start].start);
        node.end = self.toks[stop - 1].end;
        node.header = self.text_of(start, stop);
        Some(node)
    }
}

/// The statement tree of a script.
pub fn script_tree(text: &str) -> Vec<ScriptNode> {
    let mut splitter = Splitter {
        text,
        toks: lex(text),
        i: 0,
    };
    splitter.block(&[])
}

fn walk_nodes<'n>(nodes: &'n [ScriptNode], out: &mut Vec<&'n ScriptNode>) {
    for node in nodes {
        out.push(node);
        for branch in &node.branches {
            walk_nodes(branch, out);
        }
    }
}

fn line_index(text: &str) -> Vec<usize> {
    text.match_indices('\n').map(|(i, _)| i).collect()
}

fn line_at(breaks: &[usize], offset: usize) -> usize {
    breaks.partition_point(|&b| b < offset) + 1
}

/// A statement of a script, in order, with where it sits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptStatement {
    pub text: String,
    pub line: usize,
    /// Inside a branch, loop or exception handler: it may not run.
    pub conditional: bool,
    /// The procedure it is defined in, if any.
    pub in_procedure: String,
    pub span: crate::token::Span,
}

/// The statements of `text` in order. Blocks and control flow are opened, not returned as statements.
pub fn split_script(text: &str) -> Vec<ScriptStatement> {
    fn walk(
        nodes: &[ScriptNode],
        conditional: bool,
        procedure: &str,
        breaks: &[usize],
        out: &mut Vec<ScriptStatement>,
    ) {
        for node in nodes {
            if node.kind == NodeKind::Stmt {
                out.push(ScriptStatement {
                    text: node.header.clone(),
                    line: line_at(breaks, node.start),
                    conditional,
                    in_procedure: procedure.to_string(),
                    span: crate::token::Span::new(node.start, node.end),
                });
                continue;
            }
            let inner = if !procedure.is_empty() {
                procedure.to_string()
            } else if node.kind == NodeKind::Procedure {
                node.name.clone()
            } else {
                String::new()
            };
            for (index, branch) in node.branches.iter().enumerate() {
                let gated = conditional
                    || matches!(
                        node.kind,
                        NodeKind::If
                            | NodeKind::While
                            | NodeKind::For
                            | NodeKind::Repeat
                            | NodeKind::Case
                            | NodeKind::Loop
                    )
                    || (matches!(node.kind, NodeKind::Begin | NodeKind::Procedure) && index > 0);
                walk(branch, gated, &inner, breaks, out);
            }
        }
    }
    let breaks = line_index(text);
    let mut out = Vec::new();
    walk(&script_tree(text), false, "", &breaks, &mut out);
    out
}

/// Just the statement texts, in order.
pub fn split_statements(text: &str) -> Vec<String> {
    split_script(text).into_iter().map(|s| s.text).collect()
}

/// The statement nodes of `text` in order, with their offsets; blocks are opened.
pub fn leaf_statements(text: &str) -> Vec<ScriptNode> {
    let tree = script_tree(text);
    let mut all = Vec::new();
    walk_nodes(&tree, &mut all);
    all.into_iter()
        .filter(|n| n.kind == NodeKind::Stmt)
        .cloned()
        .collect()
}

/// Whether `text` has `BEGIN ... END`, `IF`, a loop or a procedure around its statements.
pub fn has_blocks(text: &str) -> bool {
    script_tree(text).iter().any(|n| n.kind != NodeKind::Stmt)
}

/// A statement whose query text a rewrite rule may change (not a declaration, assignment or call).
pub fn is_rewriteable(statement: &str) -> bool {
    first_words(statement, 1).first().is_some_and(|w| {
        [
            "SELECT", "WITH", "FROM", "CREATE", "INSERT", "MERGE", "UPDATE", "DELETE", "(",
        ]
        .contains(&w.as_str())
    })
}

fn block_words_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:BEGIN|LOOP|WHILE|REPEAT|THEN|DO)\b").expect("valid regex")
    })
}

fn block_start_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^\s*(?:BEGIN|IF|LOOP|WHILE|REPEAT|FOR|CASE)\b").expect("valid regex")
    })
}

/// The parsed statements a rewrite may change, in order, when `text` has blocks; `None` for plain SQL.
pub fn block_statements(text: &str) -> Option<crate::Result<Vec<Statement>>> {
    if !block_words_re().is_match(text) || !has_blocks(text) {
        return None;
    }
    let mut out = Vec::new();
    for node in leaf_statements(text) {
        if is_rewriteable(&node.header) {
            match parse_statements(&node.header) {
                Ok(statements) => out.extend(statements),
                Err(e) => return Some(Err(e)),
            }
        }
    }
    Some(Ok(out))
}

/// What a rewrite must leave alone in a script: its tokens with each rewriteable statement
/// replaced by one `<statement>` placeholder (words upper-cased, strings exact).
pub fn script_skeleton(text: &str) -> Vec<String> {
    skeleton(text, true)
}

/// Compare the tokens outside rewriteable statements without folding words.
/// The script lexer cannot distinguish keywords from case-sensitive table
/// and routine names in conditions, assignments and calls.
pub fn same_script_structure(before: &str, after: &str) -> bool {
    skeleton(before, false) == skeleton(after, false)
}

fn skeleton(text: &str, fold_words: bool) -> Vec<String> {
    let ranges: Vec<(usize, usize)> = leaf_statements(text)
        .into_iter()
        .filter(|n| is_rewriteable(&n.header))
        .map(|n| (n.start, n.end))
        .collect();
    let mut skeleton = Vec::new();
    let mut inside: Option<usize> = None;
    for token in lex(text) {
        let index = ranges
            .iter()
            .position(|(s, e)| *s <= token.start && token.start < *e);
        if let Some(index) = index {
            if inside != Some(index) {
                skeleton.push("<statement>".to_string());
            }
            inside = Some(index);
            continue;
        }
        inside = None;
        skeleton.push(if fold_words && token.kind == TokKind::Word {
            token.text.to_ascii_uppercase()
        } else {
            token.text
        });
    }
    skeleton
}

/// Every name the text could use as a column (lower-cased), or `None` when it selects `*`.
pub fn column_words(text: &str) -> Option<HashSet<String>> {
    let mut words = HashSet::new();
    let toks = lex(text);
    for (i, tok) in toks.iter().enumerate() {
        match tok.kind {
            TokKind::Word => {
                words.insert(tok.text.to_lowercase());
            }
            TokKind::Quoted => {
                for part in tok
                    .text
                    .trim_matches('`')
                    .split('.')
                    .filter(|p| !p.is_empty())
                {
                    words.insert(part.to_lowercase());
                }
            }
            TokKind::Punct if tok.text == "*" => {
                let before = i.checked_sub(1).and_then(|j| toks.get(j));
                let after = toks.get(i + 1);
                let star_select = before.is_some_and(|b| {
                    ["SELECT", "DISTINCT", "ALL", "STRUCT", "VALUE"].contains(&b.up().as_str())
                        || b.text == ","
                        || b.text == "."
                }) || after
                    .is_some_and(|a| ["EXCEPT", "REPLACE", "FROM"].contains(&a.up().as_str()));
                if star_select {
                    return None;
                }
            }
            _ => {}
        }
    }
    Some(words)
}

fn code_start(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
        } else if bytes[i] == b'#' || text[i..].starts_with("--") {
            i = text[i..].find('\n').map_or(bytes.len(), |j| i + j + 1);
        } else if text[i..].starts_with("/*") {
            i = text[i + 2..]
                .find("*/")
                .map_or(bytes.len(), |j| i + 2 + j + 2);
        } else {
            break;
        }
    }
    i
}

fn first_words(text: &str, count: usize) -> Vec<String> {
    // only the start is lexed, measured from the first code: a long header comment must not hide the kind
    let start = code_start(text);
    let end = char_boundary(text, start + 600);
    let mut words = Vec::new();
    for tok in lex(&text[start..end]) {
        if tok.kind == TokKind::Word {
            words.push(tok.up());
        } else if tok.text == "(" && words.is_empty() {
            words.push("(".to_string());
        } else {
            words.push(String::new());
        }
        if words.len() >= count {
            break;
        }
    }
    words
}

// ------------------------------------------------------------------------ token reads

const NOT_TABLES: &[&str] = &[
    "SELECT",
    "UNNEST",
    "LATERAL",
    "ONLY",
    "WHERE",
    "SET",
    "VALUES",
    "ON",
    "AS",
    "WITH",
    "GENERATE_ARRAY",
    "UNION",
    "ALL",
    "DISTINCT",
    "TABLE",
    "MODEL",
    "DELETE",
    "INSERT",
    "UPDATE",
    "MERGE",
    "INTO",
    "FROM",
    "JOIN",
    "USING",
    "NOT",
    "EXISTS",
    "IF",
    "NULL",
    "TRUE",
    "FALSE",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "OR",
    "AND",
    "REPLACE",
    "TEMP",
    "TEMPORARY",
    "VIEW",
    "MATERIALIZED",
    "EXTERNAL",
];
const CLAUSE_END: &[&str] = &[
    "WHERE",
    "GROUP",
    "ORDER",
    "HAVING",
    "LIMIT",
    "UNION",
    "INTERSECT",
    "EXCEPT",
    "WINDOW",
    "QUALIFY",
    "ON",
    "USING",
    "SET",
    "WHEN",
    "JOIN",
    "LEFT",
    "RIGHT",
    "INNER",
    "OUTER",
    "FULL",
    "CROSS",
    "NATURAL",
    "SELECT",
    "VALUES",
    "OPTIONS",
    "PARTITION",
    "CLUSTER",
];
const FROM_ARGUMENT_CALLS: &[&str] = &[
    "EXTRACT",
    "TRIM",
    "SUBSTRING",
    "SUBSTR",
    "OVERLAY",
    "POSITION",
];

/// The table named at `tokens[i]` and the index after it; `None` for a call or a subquery.
fn name_at(tokens: &[Tok], i: usize) -> (Option<TableName>, usize) {
    let Some(token) = tokens.get(i) else {
        return (None, i);
    };
    let (text, j) = match token.kind {
        TokKind::Quoted => (token.text.clone(), i + 1),
        TokKind::Word if !NOT_TABLES.contains(&token.up().as_str()) => {
            let mut parts = vec![token.text.clone()];
            let mut j = i + 1;
            while j + 1 < tokens.len()
                && tokens[j].text == "."
                && matches!(tokens[j + 1].kind, TokKind::Word | TokKind::Quoted)
            {
                parts.push(tokens[j + 1].text.clone());
                j += 2;
            }
            (parts.join("."), j)
        }
        _ => {
            let after = if token.kind == TokKind::Word
                && tokens.get(i + 1).is_some_and(|t| t.text == "(")
            {
                i + 1
            } else {
                i
            };
            return (None, after);
        }
    };
    if tokens.get(j).is_some_and(|t| t.text == "(") {
        return (None, j); // a function call such as UNNEST(x) or fn(TABLE t)
    }
    let table = TableName::parse(&text);
    if table.name.is_empty() {
        (None, j)
    } else {
        (Some(table), j)
    }
}

fn enclosing_call(tokens: &[Tok], index: usize) -> String {
    let mut depth = 0usize;
    for k in (0..index).rev() {
        if tokens[k].text == ")" {
            depth += 1;
        } else if tokens[k].text == "(" {
            if depth == 0 {
                return if k > 0 {
                    tokens[k - 1].up()
                } else {
                    String::new()
                };
            }
            depth -= 1;
        }
    }
    String::new()
}

/// `(tables read, tables written)` found in the tokens of a statement that could not be parsed.
///
/// A name after `FROM`, `JOIN`, `USING` or `TABLE` is read (`FROM a, b` reads both), one after
/// `INTO`, `UPDATE`, `MERGE` or `CREATE ... TABLE|VIEW` is written, and a `CREATE` also reads what it
/// `LIKE`s or `CLONE`s. A name is a CTE, not a table, only where its WITH is in scope.
pub fn token_reads(text: &str) -> (Vec<TableName>, Vec<TableName>) {
    let tokens: Vec<Tok> = lex(text)
        .into_iter()
        .filter(|t| t.kind != TokKind::Semicolon)
        .collect();
    let creates = tokens.first().is_some_and(|t| t.up() == "CREATE");
    let mut reads = Vec::new();
    let mut writes = Vec::new();
    let call_end = |start: usize| -> usize {
        let mut depth = 0i32;
        for (k, t) in tokens.iter().enumerate().skip(start) {
            if t.text == "(" {
                depth += 1;
            } else if t.text == ")" {
                depth -= 1;
                if depth == 0 {
                    return k + 1;
                }
            }
        }
        tokens.len()
    };
    let mut levels = Vec::with_capacity(tokens.len());
    let mut level = 0i32;
    for t in &tokens {
        if t.text == ")" {
            level -= 1;
        }
        levels.push(level);
        if t.text == "(" {
            level += 1;
        }
    }
    let cte_body = |k: usize| -> Option<usize> {
        let mut j = k + 1;
        if tokens.get(j).is_some_and(|t| t.text == "(")
            && k > 0
            && ["WITH", ",", "RECURSIVE"]
                .contains(&tokens[k - 1].text.to_ascii_uppercase().as_str())
        {
            j = call_end(j);
        }
        if tokens.get(j).map(Tok::up).as_deref() != Some("AS") {
            return None;
        }
        j += 1;
        if tokens.get(j).is_some_and(|t| t.up() == "NOT") {
            j += 1;
        }
        if tokens.get(j).is_some_and(|t| t.up() == "MATERIALIZED") {
            j += 1;
        }
        tokens.get(j).filter(|t| t.text == "(").map(|_| j)
    };
    let mut ctes: IndexMap<String, Vec<(usize, usize)>> = IndexMap::new();
    for k in 1..tokens.len() {
        if tokens[k].kind != TokKind::Word {
            continue;
        }
        let Some(body) = cte_body(k) else {
            continue;
        };
        let mut start = call_end(body); // a WITH table does not see itself
        let mut w = k as i64 - 1;
        while w >= 0
            && levels[w as usize] >= levels[k]
            && !(levels[w as usize] == levels[k] && tokens[w as usize].up() == "WITH")
        {
            w -= 1;
        }
        if w >= 0
            && levels[w as usize] == levels[k]
            && tokens[w as usize].up() == "WITH"
            && tokens
                .get(w as usize + 1)
                .is_some_and(|t| t.up() == "RECURSIVE")
        {
            start = w as usize;
        }
        let end = (start..tokens.len())
            .find(|&i| levels[i] < levels[k])
            .unwrap_or(tokens.len());
        ctes.entry(tokens[k].text.to_lowercase())
            .or_default()
            .push((start, end));
    }
    let is_cte = |table: &TableName, at: usize| {
        table.dataset.is_none()
            && table.project.is_none()
            && ctes
                .get(&table.name.to_lowercase())
                .is_some_and(|ranges| ranges.iter().any(|(s, e)| *s <= at && at < *e))
    };
    let mut i = 0;
    while i < tokens.len() {
        let word = tokens[i].up();
        let previous = if i > 0 {
            tokens[i - 1].up()
        } else {
            String::new()
        };
        let kind = if word == "FROM"
            && (previous == "DISTINCT"
                || FROM_ARGUMENT_CALLS.contains(&enclosing_call(&tokens, i).as_str()))
        {
            None
        } else if word == "FROM" {
            Some(if previous == "DELETE" {
                "write"
            } else {
                "read"
            })
        } else if word == "JOIN" || word == "USING" {
            Some("read")
        } else if ["INTO", "UPDATE", "MERGE", "INSERT"].contains(&word.as_str()) {
            Some("write")
        } else if word == "TABLE" {
            Some(
                if [
                    "TEMP",
                    "TEMPORARY",
                    "REPLACE",
                    "CREATE",
                    "EXTERNAL",
                    "SNAPSHOT",
                    "DROP",
                    "ALTER",
                    "TRUNCATE",
                ]
                .contains(&previous.as_str())
                {
                    "write"
                } else {
                    "read"
                },
            )
        } else if word == "VIEW" && creates {
            Some("write")
        } else if (word == "LIKE" || word == "CLONE") && creates {
            Some("read")
        } else if word == "DELETE" && tokens.get(i + 1).is_some_and(|t| t.up() != "FROM") {
            Some("write")
        } else {
            None
        };
        let Some(kind) = kind else {
            i += 1;
            continue;
        };
        let mut j = i + 1;
        while tokens
            .get(j)
            .is_some_and(|t| ["INTO", "IF", "NOT", "EXISTS"].contains(&t.up().as_str()))
        {
            j += 1;
        }
        let first = j;
        let mut scan_to = first;
        loop {
            let (table, after) = name_at(&tokens, j);
            let named = table.is_some();
            if let Some(table) = table {
                if !is_cte(&table, j) {
                    if kind == "read" {
                        reads.push(table);
                    } else {
                        writes.push(table);
                    }
                }
            }
            if j == first {
                scan_to = scan_to.max(after); // keep scanning inside a subquery or call argument list
            }
            let mut following = if !named && after < tokens.len() && tokens[after].text == "(" {
                call_end(after)
            } else {
                after
            };
            if kind != "read" || word != "FROM" {
                break;
            }
            // an alias, then a comma list (`FROM a, b`); stop at anything else
            if tokens.get(following).is_some_and(|t| t.up() == "AS") {
                following += 2;
            } else if tokens
                .get(following)
                .is_some_and(|t| t.kind == TokKind::Word && !CLAUSE_END.contains(&t.up().as_str()))
            {
                following += 1;
            }
            if tokens.get(following).is_some_and(|t| t.text == ",") {
                j = following + 1;
                continue;
            }
            break;
        }
        i = (i + 1).max(scan_to);
    }
    (reads, writes)
}

// ------------------------------------------------------------------------ analysis results

/// What was decided about a statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Disposition {
    /// It reads or writes tables and was understood.
    Kept,
    /// Thrown away on purpose (scalar variables, checks, transactions, control-flow shells).
    Ignored,
    /// It might read tables and could not be understood.
    Unknown,
}

/// What was decided about one statement. Carries no SQL text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnalysedStatement {
    pub index: usize,
    pub line: usize,
    pub kind: String,
    pub disposition: Disposition,
    pub reason: String,
    pub conditional: bool,
    /// `procedure` or `execute_immediate` when read from inside one.
    pub nested: String,
    /// Its columns are part of the output query's column lineage.
    pub traced: bool,
    /// Defines a routine: not a step of the data flow.
    pub definition: bool,
    /// Writes no column (DELETE, a delete-only MERGE): nothing is left to trace.
    pub complete: bool,
    /// Could not be parsed; its reads and writes come from its tokens.
    pub degraded: bool,
    /// Where the parser stopped (line and column, no SQL text).
    pub error: String,
    /// Real tables it reads directly.
    #[serde(skip)]
    pub reads: Tables,
}

impl AnalysedStatement {
    fn new(
        index: usize,
        line: usize,
        kind: &str,
        disposition: Disposition,
        reason: &str,
        conditional: bool,
    ) -> Self {
        AnalysedStatement {
            index,
            line,
            kind: kind.to_string(),
            disposition,
            reason: reason.to_string(),
            conditional,
            nested: String::new(),
            traced: false,
            definition: false,
            complete: false,
            degraded: false,
            error: String::new(),
            reads: Tables::new(),
        }
    }

    fn to_json(&self) -> serde_json::Value {
        let mut row = serde_json::json!({"line": self.line, "kind": self.kind, "disposition": self.disposition});
        let map = row.as_object_mut().expect("object");
        if !self.reason.is_empty() {
            map.insert("reason".into(), self.reason.clone().into());
        }
        if self.conditional {
            map.insert("conditional".into(), true.into());
        }
        if !self.nested.is_empty() {
            map.insert("nested".into(), self.nested.clone().into());
        }
        if self.definition {
            map.insert("definition".into(), true.into());
        }
        if self.degraded {
            map.insert("degraded".into(), true.into());
        }
        row
    }
}

/// A table a script writes and the real tables that feed it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptWrite {
    pub table: TableName,
    pub sources: Vec<TableName>,
    pub kind: String,
    pub conditional: bool,
    pub via_variable: bool,
}

/// The SQL text an `EXECUTE IMMEDIATE` runs, read without running anything: a literal or a value
/// built only from literals and script variables that hold one on every path (see
/// [`ScriptAnalysis::dynamic_sql`]). Holds SQL text; keep it out of logs and diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DynamicSql {
    /// Index of the `execute_immediate` statement in [`ScriptAnalysis::statements`].
    pub statement: usize,
    /// Byte range of the `EXECUTE IMMEDIATE` statement in the script text.
    pub start: usize,
    pub end: usize,
    /// The text it runs.
    pub sql: String,
    /// The text came through script variables, not only from literals in the statement.
    pub from_variables: bool,
    /// The statement has `USING` or `INTO`: the text is not the whole of what it does.
    pub binds: bool,
    /// For a statement with `USING` and no `INTO`: the text with each parameter replaced by the
    /// value bound to it, in parentheses (`?` by the positional values in order, `@name` by the
    /// value given `AS name`), which is the statement it runs. `None` when a parameter has no
    /// value, a positional value has no parameter, or the statement has no `USING`.
    pub bound_sql: Option<String>,
}

/// A stored procedure with a SQL body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Procedure {
    pub name: String,
    pub params: Vec<String>,
    /// `IN`, `OUT` or `INOUT` per parameter.
    pub modes: Vec<String>,
    pub body: Vec<ScriptNode>,
    /// The script text the body's offsets point into.
    pub text: String,
}

/// `CREATE TABLE FUNCTION name(params) AS query`: kept so a call can be read as the query it stands for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableFunction {
    pub name: String,
    /// `(name, is a table parameter, the columns it declares)`.
    pub params: Vec<(String, bool, Vec<String>)>,
    pub body: Query,
}

#[derive(Debug, Clone)]
struct Output {
    statement: usize,
    node: Statement,
    query: Query,
    temps: Vec<usize>,
    target: Option<TableName>,
    conditional: bool,
    top_level: bool,
}

/// The result of [`analyse_script`].
#[derive(Debug, Clone, Default)]
pub struct ScriptAnalysis {
    pub text: String,
    pub statements: Vec<AnalysedStatement>,
    pub writes: Vec<ScriptWrite>,
    /// Real tables read directly.
    pub reads: Tables,
    /// Tables read through variables or conditions.
    pub variable_reads: Tables,
    /// Tables the bodies of routine definitions read.
    pub definition_reads: Tables,
    /// Tables read outside the traced output query.
    pub side_reads: Tables,
    pub procedures: IndexMap<String, Procedure>,
    pub procedure_reports: Vec<serde_json::Value>,
    /// Temporary tables the final query reads whose query could not be followed, with why.
    pub opaque_temps: IndexMap<String, String>,
    pub temp_names: IndexSet<String>,
    /// Permanent tables a `CREATE TABLE` defines with a column list, and those columns
    /// in order (`CREATE TABLE IF NOT EXISTS t (a INT64, b STRING)`), as written.
    pub declared_columns: Vec<(TableName, Vec<String>)>,
    /// Permanent tables a `CREATE TABLE t LIKE source` defines, each with its source, as written:
    /// the table has the source's columns, in order.
    pub like_tables: Vec<(TableName, TableName)>,
    /// The SQL text each `EXECUTE IMMEDIATE` of the script itself (not of a procedure body or of
    /// other dynamic SQL) was read as, when that text is known before the script runs. Holds SQL
    /// text: [`ScriptAnalysis::report`] and [`ScriptAnalysis::summary`] never include it.
    pub dynamic_sql: Vec<DynamicSql>,
    outputs: Vec<Output>,
    final_output: Option<usize>,
    ctes: Vec<(String, Query)>,
}

impl ScriptAnalysis {
    fn new(text: &str) -> Self {
        ScriptAnalysis {
            text: text.to_string(),
            ..ScriptAnalysis::default()
        }
    }

    fn final_ref(&self) -> Option<&Output> {
        self.final_output.and_then(|i| self.outputs.get(i))
    }

    /// The statement whose columns define the script's output (its last unconditional query),
    /// with temporary tables renamed to the versions it reads.
    pub fn final_statement(&self) -> Option<&Statement> {
        self.final_ref().map(|o| &o.node)
    }

    /// The final statement's query.
    pub fn final_query(&self) -> Option<&Query> {
        self.final_ref().map(|o| &o.query)
    }

    /// The table the final statement writes, if any.
    pub fn final_target(&self) -> Option<&TableName> {
        self.final_ref().and_then(|o| o.target.as_ref())
    }

    /// `query` (the final one, with its own CTEs) with the temporary tables it reads defined in
    /// front of it as CTEs.
    pub fn with_temp_ctes(&self, mut query: Query) -> Query {
        if self.ctes.is_empty() {
            return query;
        }
        let ours: Vec<Cte> = self
            .ctes
            .iter()
            .map(|(alias, body)| Cte {
                name: Ident::new(alias.clone()),
                query: Box::new(body.clone()),
            })
            .collect();
        match &mut query.with {
            Some(with) => {
                let mut ctes = ours;
                ctes.append(&mut with.ctes);
                with.ctes = ctes;
            }
            None => {
                query.with = Some(With {
                    recursive: false,
                    ctes: ours,
                })
            }
        }
        query
    }

    /// The final query with every single-definition temporary table it reads spliced in as a CTE.
    pub fn final_query_with_temps(&self) -> Option<Query> {
        self.final_query().map(|q| self.with_temp_ctes(q.clone()))
    }

    /// Top-level statements by disposition.
    pub fn counts(&self) -> IndexMap<Disposition, usize> {
        let mut out: IndexMap<Disposition, usize> = [
            (Disposition::Kept, 0),
            (Disposition::Ignored, 0),
            (Disposition::Unknown, 0),
        ]
        .into_iter()
        .collect();
        for s in self.statements.iter().filter(|s| s.nested.is_empty()) {
            *out.entry(s.disposition).or_insert(0) += 1;
        }
        out
    }

    /// Every unknown statement, nested ones included.
    pub fn unknown(&self) -> Vec<&AnalysedStatement> {
        self.statements
            .iter()
            .filter(|s| s.disposition == Disposition::Unknown)
            .collect()
    }

    /// Statements that matter for lineage: kept or unknown, not definitions.
    pub fn considered(&self) -> usize {
        self.statements
            .iter()
            .filter(|s| {
                s.disposition != Disposition::Ignored && s.nested.is_empty() && !s.definition
            })
            .count()
    }

    pub fn traced(&self) -> usize {
        self.statements
            .iter()
            .filter(|s| s.traced && s.nested.is_empty())
            .count()
    }

    /// Kept statements whose columns are not part of the traced output.
    pub fn untraced_kept(&self) -> usize {
        self.statements
            .iter()
            .filter(|s| {
                s.disposition == Disposition::Kept
                    && !s.traced
                    && s.nested.is_empty()
                    && !s.definition
                    && !s.complete
            })
            .count()
    }

    /// Kinds of statements that matter but whose columns are not traced.
    pub fn untraced_kinds(&self) -> std::collections::BTreeMap<String, usize> {
        let mut kinds = std::collections::BTreeMap::new();
        for s in &self.statements {
            if !s.nested.is_empty()
                || s.definition
                || s.traced
                || s.complete
                || s.disposition == Disposition::Ignored
            {
                continue;
            }
            *kinds.entry(s.kind.clone()).or_insert(0) += 1;
        }
        kinds
    }

    /// Every table read, directly or through variables.
    pub fn all_reads(&self) -> Vec<TableName> {
        let mut merged = self.reads.clone();
        for (k, v) in &self.variable_reads {
            merged.insert(k.clone(), v.clone());
        }
        merged.into_values().collect()
    }

    /// Counts and kinds only: no SQL text, names or paths.
    pub fn report(&self) -> serde_json::Value {
        use std::collections::BTreeMap;
        let mut by_kind: BTreeMap<&str, BTreeMap<String, usize>> = BTreeMap::new();
        let label = |d: Disposition| match d {
            Disposition::Kept => "kept",
            Disposition::Ignored => "ignored",
            Disposition::Unknown => "unknown",
        };
        for s in self.statements.iter().filter(|s| s.nested.is_empty()) {
            *by_kind
                .entry(label(s.disposition))
                .or_default()
                .entry(s.kind.clone())
                .or_insert(0) += 1;
        }
        for s in self.unknown().into_iter().filter(|s| !s.nested.is_empty()) {
            *by_kind
                .entry("unknown")
                .or_default()
                .entry(s.kind.clone())
                .or_insert(0) += 1;
        }
        let counts = self.counts();
        let mut out = serde_json::json!({
            "statements": counts.values().sum::<usize>(),
            "kept": counts[&Disposition::Kept],
            "ignored": counts[&Disposition::Ignored],
            "unknown": self.unknown().len(),
            "by_kind": by_kind,
            "conditional": self.statements.iter().filter(|s| s.conditional && s.disposition == Disposition::Kept).count(),
            "expanded": self.statements.iter().filter(|s| !s.nested.is_empty()).count(),
            "traced": self.traced(),
            "temporary_tables": self.temp_names.len(),
            "variable_dependencies": self.variable_reads.len(),
            "writes": self.writes.len(),
            "detail": self
                .statements
                .iter()
                .filter(|s| s.disposition != Disposition::Ignored || s.nested.is_empty())
                .take(200)
                .map(AnalysedStatement::to_json)
                .collect::<Vec<_>>(),
        });
        let map = out.as_object_mut().expect("object");
        if !self.opaque_temps.is_empty() {
            map.insert(
                "temporary_tables_untraced".into(),
                self.opaque_temps.len().into(),
            );
        }
        if !self.procedure_reports.is_empty() {
            map.insert("procedures".into(), self.procedure_reports.clone().into());
        }
        out
    }

    /// A one-line description of what was kept, ignored and unknown, for a diagnostic.
    pub fn summary(&self) -> String {
        let c = self.counts();
        let mut parts = vec![
            format!("{} kept", c[&Disposition::Kept]),
            format!("{} ignored", c[&Disposition::Ignored]),
        ];
        let unknown = self.unknown();
        if unknown.is_empty() {
            parts.push("0 unknown".to_string());
        } else {
            let report = self.report();
            let detail = report["by_kind"]["unknown"]
                .as_object()
                .map(|m| {
                    m.iter()
                        .map(|(k, v)| format!("{k} x{v}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let nested = unknown.iter().filter(|s| !s.nested.is_empty()).count();
            let nested_text = if nested > 0 {
                format!("; {nested} nested")
            } else {
                String::new()
            };
            parts.push(format!("{} unknown ({detail}{nested_text})", unknown.len()));
        }
        let mut extra = Vec::new();
        if !self.temp_names.is_empty() {
            extra.push(format!(
                "{} temporary table(s) followed",
                self.temp_names.len()
            ));
        }
        if !self.variable_reads.is_empty() {
            extra.push(format!(
                "{} table(s) read through variables or conditions",
                self.variable_reads.len()
            ));
        }
        if self
            .statements
            .iter()
            .any(|s| s.conditional && s.disposition == Disposition::Kept)
        {
            extra.push("statements in branches count as possible edges".to_string());
        }
        let total: usize = c.values().sum();
        let mut text = format!("script of {total} statements: {}", parts.join(", "));
        if !extra.is_empty() {
            text.push_str("; ");
            text.push_str(&extra.join("; "));
        }
        text
    }
}

// ------------------------------------------------------------------------ definitions

fn norm(name: &str) -> String {
    name.replace('`', "").to_lowercase()
}

fn table_function_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\bCREATE\s+(?:OR\s+REPLACE\s+)?(?:TEMP(?:ORARY)?\s+)?TABLE\s+FUNCTION\b")
            .expect("valid regex")
    })
}

fn table_function_of(statement: &CreateTableFunction) -> TableFunction {
    let params = statement
        .params
        .iter()
        .map(|p| match &p.param_type {
            ParamType::Table(fields) => (
                p.name.value.clone(),
                true,
                fields
                    .iter()
                    .filter_map(|f| f.name.as_ref().map(|n| n.value.clone()))
                    .collect(),
            ),
            ParamType::AnyTable => (p.name.value.clone(), true, Vec::new()),
            _ => (p.name.value.clone(), false, Vec::new()),
        })
        .collect();
    TableFunction {
        name: statement.name.dotted(),
        params,
        body: (*statement.query).clone(),
    }
}

/// Table functions defined in `texts`, by lower-cased name and by bare name when unambiguous.
pub fn collect_table_functions<'t>(
    texts: impl IntoIterator<Item = &'t str>,
) -> IndexMap<String, TableFunction> {
    let mut found = IndexMap::new();
    let mut bare: IndexMap<String, Vec<TableFunction>> = IndexMap::new();
    for text in texts {
        if !table_function_re().is_match(text) {
            continue;
        }
        let tree = script_tree(text);
        let mut nodes = Vec::new();
        walk_nodes(&tree, &mut nodes);
        for node in nodes {
            if node.kind != NodeKind::Stmt || !table_function_re().is_match(&node.header) {
                continue;
            }
            if let Some(Statement::CreateTableFunction(def)) = parse_one(&node.header) {
                let function = table_function_of(&def);
                let key = norm(&function.name);
                let short = key.rsplit('.').next().unwrap_or(&key).to_string();
                bare.entry(short).or_default().push(function.clone());
                found.insert(key, function);
            }
        }
    }
    for (name, functions) in bare {
        if functions.len() == 1 && !found.contains_key(&name) {
            found.insert(name, functions.into_iter().next().expect("one"));
        }
    }
    found
}

/// `(name, mode)` of each procedure parameter (`IN` by default, `OUT` or `INOUT`).
fn parameters(params: &str) -> Vec<(String, String)> {
    let mut inner = params.trim();
    if let Some(rest) = inner.strip_prefix('(') {
        inner = rest;
    }
    let mut found = Vec::new();
    let mut depth = 0i32;
    let mut expecting = true;
    let mut mode = "IN".to_string();
    for tok in lex(inner) {
        if tok.kind == TokKind::Punct && tok.text == "(" {
            depth += 1;
        } else if tok.kind == TokKind::Punct && tok.text == ")" {
            if depth == 0 {
                break;
            }
            depth -= 1;
        } else if tok.kind == TokKind::Punct && tok.text == "," && depth == 0 {
            expecting = true;
            mode = "IN".to_string();
        } else if expecting && depth == 0 && matches!(tok.kind, TokKind::Word | TokKind::Quoted) {
            if tok.kind == TokKind::Word && ["IN", "OUT", "INOUT"].contains(&tok.up().as_str()) {
                mode = tok.up();
                continue;
            }
            found.push((tok.text.trim_matches('`').to_string(), mode.clone()));
            expecting = false;
        }
    }
    found
}

/// Procedures defined in `texts`, by lower-cased name and by bare name when unambiguous.
pub fn collect_procedures<'t>(
    texts: impl IntoIterator<Item = &'t str>,
) -> IndexMap<String, Procedure> {
    let mut found = IndexMap::new();
    let mut bare: IndexMap<String, Vec<Procedure>> = IndexMap::new();
    for text in texts {
        if !text.to_lowercase().contains("procedure") {
            continue;
        }
        let tree = script_tree(text);
        let mut nodes = Vec::new();
        walk_nodes(&tree, &mut nodes);
        for node in nodes {
            if node.kind == NodeKind::Procedure && !node.name.is_empty() {
                let params = parameters(&node.params);
                let procedure = Procedure {
                    name: node.name.clone(),
                    params: params.iter().map(|(n, _)| n.clone()).collect(),
                    modes: params.iter().map(|(_, m)| m.clone()).collect(),
                    body: node.branches.first().cloned().unwrap_or_default(),
                    text: text.to_string(),
                };
                let key = norm(&node.name);
                let short = key.rsplit('.').next().unwrap_or(&key).to_string();
                bare.entry(short).or_default().push(procedure.clone());
                found.insert(key, procedure);
            }
        }
    }
    for (name, procedures) in bare {
        if procedures.len() == 1 && !found.contains_key(&name) {
            found.insert(name, procedures.into_iter().next().expect("one"));
        }
    }
    found
}

fn routine_name(statement: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?i)\bFUNCTION\b\s*(?:IF\s+NOT\s+EXISTS\s+)?((?:`[^`]+`|[\w$]+)(?:\s*\.\s*(?:`[^`]+`|[\w$]+))*)\s*\(")
            .expect("valid regex")
    });
    re.captures(statement)
        .map(|c| {
            c[1].replace('`', "")
                .rsplit('.')
                .next()
                .unwrap_or("")
                .trim()
                .to_lowercase()
        })
        .unwrap_or_default()
}

// ------------------------------------------------------------------------ tree helpers

fn parse_one(sql: &str) -> Option<Statement> {
    let mut statements = parse_statements(sql).ok()?;
    if statements.len() != 1 {
        return None;
    }
    let statement = statements.remove(0);
    (!matches!(statement, Statement::Raw(_))).then_some(statement)
}

fn parse_error_line(sql: &str) -> String {
    match parse_statements(sql) {
        Ok(statements) if statements.iter().any(|s| matches!(s, Statement::Raw(_))) => {
            "statement kept as text by the parser".to_string()
        }
        Ok(_) => String::new(),
        Err(e) => match e {
            crate::SqlError::Parse {
                message,
                line,
                column,
                ..
            }
            | crate::SqlError::Lex {
                message,
                line,
                column,
                ..
            } => {
                let first = message
                    .split(", found")
                    .next()
                    .unwrap_or(&message)
                    .to_string();
                let mut text = format!("{first}. Line {line}, Col: {column}.");
                text.truncate(160);
                text
            }
            other => other.message().chars().take(160).collect(),
        },
    }
}

/// The data flow a statement reads from. Model a table copy or clone (it holds the source's rows)
/// as a star projection for lineage; a `LIKE` copies only the columns.
fn query_of(statement: &Statement) -> Option<Query> {
    match statement {
        Statement::Query(q) => Some((**q).clone()),
        Statement::CreateTable(c) => c.query.as_deref().cloned().or_else(|| {
            let copy = c.copy.as_ref().filter(|copy| copy.kind != CopyKind::Like)?;
            let mut select = Select::new(vec![SelectItem::Wildcard(WildcardOptions::default())]);
            select.from.push(TableWithJoins {
                relation: TableFactor::Table {
                    name: copy.source.clone(),
                    alias: None,
                    system_time: copy.system_time.clone(),
                    sample: None,
                },
                joins: Vec::new(),
            });
            Some(Query::from_select(select))
        }),
        Statement::CreateView(c) => Some((*c.query).clone()),
        Statement::Insert(i) => match &i.source {
            InsertSource::Query(q) => Some((**q).clone()),
            InsertSource::Values(_) => None,
        },
        _ => None,
    }
}

fn table_key(table: &TableName) -> String {
    norm(&table.dotted())
}

fn is_temp(table: &TableName) -> bool {
    table.is_temp_name()
}

fn output_names(query: &Query) -> Option<Vec<String>> {
    query.output_names()
}

/// `query` with its first SELECT's items renamed to `columns` (same count, no `*`).
fn alias_to(query: &Query, columns: &[String]) -> Option<Query> {
    let mut copy = query.clone();
    let head = copy.first_select_mut()?;
    if head.projection.len() != columns.len() || head.projection.iter().any(SelectItem::is_star) {
        return None;
    }
    for (item, name) in head.projection.iter_mut().zip(columns) {
        if let SelectItem::Expr { alias, .. } = item {
            *alias = Some(Ident::new(name.clone()));
        }
    }
    Some(copy)
}

/// `query` named by position to fit `columns`, or `None` when its columns cannot be matched safely.
fn arm(query: &Query, columns: &[String], insert_columns: Option<&[String]>) -> Option<Query> {
    let Some(insert_columns) = insert_columns else {
        return alias_to(query, columns);
    };
    let SetExpr::Select(select) = &query.body else {
        return None;
    };
    if query.with.is_some() || !query.pipes.is_empty() {
        return None;
    }
    if select.projection.len() != insert_columns.len()
        || select.projection.iter().any(SelectItem::is_star)
    {
        return None;
    }
    let mut given: IndexMap<String, Expr> = IndexMap::new();
    for (name, item) in insert_columns.iter().zip(&select.projection) {
        if let SelectItem::Expr { expr, .. } = item {
            given.insert(name.to_lowercase(), expr.clone());
        }
    }
    let lowered: Vec<String> = columns.iter().map(|c| c.to_lowercase()).collect();
    if !given.keys().all(|k| lowered.contains(k)) {
        return None;
    }
    let mut copy = query.clone();
    let projection = columns
        .iter()
        .map(|c| SelectItem::Expr {
            expr: given
                .get(&c.to_lowercase())
                .cloned()
                .unwrap_or_else(Expr::null),
            alias: Some(Ident::new(c.clone())),
        })
        .collect();
    if let SetExpr::Select(select) = &mut copy.body {
        select.projection = projection;
    }
    Some(copy)
}

/// A query as a set operation operand: a plain SELECT as itself, anything else in parentheses.
fn as_operand(query: Query) -> SetExpr {
    match query {
        Query {
            with: None,
            body: SetExpr::Select(select),
            order_by,
            limit: None,
            pipes,
        } if order_by.is_empty() && pipes.is_empty() => SetExpr::Select(select),
        other => SetExpr::Query(Box::new(other)),
    }
}

fn union_all(queries: Vec<Query>, by_name: bool) -> Option<Query> {
    let mut iter = queries.into_iter();
    let first = iter.next()?;
    let mut rest = iter.peekable();
    if rest.peek().is_none() {
        return Some(first);
    }
    let mut body = as_operand(first);
    for next in rest {
        body = SetExpr::SetOperation {
            op: SetOperator::Union,
            quantifier: SetQuantifier::All,
            mode: None,
            corresponding: by_name.then(|| Corresponding::ByName(Vec::new())),
            left: Box::new(body),
            right: Box::new(as_operand(next)),
        };
    }
    Some(Query::from_body(body))
}

/// The column and field path a `SET` writes: `t.v` and `v` are `[v]`, `t.a.b` and `a.b` are
/// `[a, b]` (field `b` of the struct column `a`).
fn target_path(path: &[Ident], names: &HashSet<String>) -> Option<Vec<Ident>> {
    let mut parts: Vec<Ident> = path.to_vec();
    if parts.len() > 1 && names.contains(&parts[0].value.to_lowercase()) {
        parts.remove(0);
    }
    (!parts.is_empty()).then_some(parts)
}

/// A temporary table `previous` defined, then defined again by `next` on one path only (an `IF`
/// branch, a loop, a handler): the rows of either, as `previous UNION ALL next` (by name when the
/// same columns come in another order). `None` when either is not known as a query or their
/// columns differ.
fn either_definition(previous: &Temp, next: &Temp) -> Option<Query> {
    if !previous.opaque_reason.is_empty() || !next.opaque_reason.is_empty() {
        return None;
    }
    let (Some(before), Some(after)) = (&previous.query, &next.query) else {
        return None;
    };
    let lower = |columns: &Option<Vec<String>>| -> Option<Vec<String>> {
        columns
            .as_ref()
            .map(|c| c.iter().map(|n| n.to_lowercase()).collect())
    };
    let (left, right) = (lower(&previous.columns)?, lower(&next.columns)?);
    if left == right {
        return union_all(vec![before.clone(), after.clone()], false);
    }
    let (mut a, mut b) = (left.clone(), right.clone());
    a.sort();
    b.sort();
    let unique = a.windows(2).all(|w| w[0] != w[1]);
    (a == b && unique).then(|| union_all(vec![before.clone(), after.clone()], true))?
}

/// The column a `SET` or `INSERT` writes: `t.v` and `v` are `v`, `t.a.b` is `a` (the struct column).
fn target_column(path: &[Ident], names: &HashSet<String>) -> Option<String> {
    let mut parts: Vec<&Ident> = path.iter().collect();
    if parts.len() > 1 && names.contains(&parts[0].value.to_lowercase()) {
        parts.remove(0);
    }
    parts.first().map(|p| p.value.clone())
}

/// `expr` with its bare column names (outside any subquery) qualified by `alias`.
fn qualified_with(expr: &Expr, alias: &str) -> Expr {
    let mut copy = expr.clone();
    walk_expr_mut(&mut copy, false, &mut |e| {
        if let Expr::Identifier(ident) = e {
            *e = Expr::CompoundIdentifier(vec![Ident::new(alias), ident.clone()]);
        }
    });
    copy
}

fn only_deletes(merge: &Merge) -> bool {
    !merge.clauses.is_empty()
        && merge
            .clauses
            .iter()
            .all(|c| c.action == MergeAction::Delete)
}

enum ArmKind {
    Set(Vec<(String, Expr)>),
    Row,
    Delete,
}

/// What flows into a MERGE target's columns, as a query lineage can trace; `None` when the MERGE
/// is not understood.
///
/// Each `WHEN` clause becomes one arm of a `UNION ALL` selecting the values it assigns (every
/// column it does not touch is `NULL`), from the `USING` source joined to the target on the `ON`
/// condition, filtered by the clause's own condition. `INSERT ROW` takes every column of the
/// source; a `DELETE` clause assigns nothing but still reads its condition.
pub fn merge_query(merge: &Merge) -> Option<Query> {
    let target_name = merge.target.table_name();
    let mut names: HashSet<String> = HashSet::new();
    if let Some(a) = &merge.target_alias {
        names.insert(a.value.to_lowercase());
    }
    names.insert(target_name.name.to_lowercase());
    let (using_alias, using_is_table) = match &merge.source {
        TableFactor::Table { name, alias, .. } => (
            alias
                .clone()
                .map(|a| a.value)
                .or_else(|| Some(name.base_name())),
            true,
        ),
        other => (other.alias().map(|a| a.value.clone()), false),
    };
    let referable = merge.source.alias().is_some() || using_is_table;
    let mut arms: Vec<(ArmKind, bool, bool, Option<Expr>)> = Vec::new();
    let mut columns: IndexMap<String, String> = IndexMap::new();
    for clause in &merge.clauses {
        let matched = clause.kind == MergeMatch::Matched;
        let by_source = clause.kind == MergeMatch::NotMatchedBySource;
        let condition = clause.condition.clone();
        match &clause.action {
            MergeAction::Update(assignments) => {
                let mut pairs = Vec::new();
                // `SET s.a = x, s.b = y`: the fields set in each struct column
                let mut fields: IndexMap<String, (String, Vec<StructExprField>)> = IndexMap::new();
                for a in assignments {
                    let path = target_path(&a.target, &names)?;
                    let column = path[0].value.clone();
                    columns
                        .entry(column.to_lowercase())
                        .or_insert_with(|| column.clone());
                    if path.len() > 1 {
                        fields
                            .entry(column.to_lowercase())
                            .or_insert_with(|| (column.clone(), Vec::new()))
                            .1
                            .push(StructExprField {
                                expr: a.value.clone(),
                                alias: path.last().cloned(),
                            });
                    } else {
                        pairs.push((column, a.value.clone()));
                    }
                }
                // the struct is the fields set, and the column itself for the fields it keeps
                let own = merge
                    .target_alias
                    .clone()
                    .unwrap_or_else(|| Ident::new(target_name.name.clone()));
                for (_, (column, mut set)) in fields {
                    set.push(StructExprField {
                        expr: Expr::CompoundIdentifier(vec![own.clone(), Ident::new(&column)]),
                        alias: Some(Ident::new(&column)),
                    });
                    pairs.push((
                        column,
                        Expr::Struct {
                            fields: set,
                            typed: None,
                        },
                    ));
                }
                arms.push((ArmKind::Set(pairs), matched, by_source, condition));
            }
            MergeAction::Insert {
                columns: cols,
                values,
                row,
            } => {
                if *row && cols.is_empty() {
                    arms.push((ArmKind::Row, matched, by_source, condition));
                    continue;
                }
                if cols.is_empty() || *row || cols.len() != values.len() {
                    return None; // positions need the target's schema
                }
                let mut pairs = Vec::new();
                for (c, v) in cols.iter().zip(values) {
                    let column = target_column(std::slice::from_ref(c), &names)?;
                    columns
                        .entry(column.to_lowercase())
                        .or_insert_with(|| column.clone());
                    pairs.push((column, v.clone()));
                }
                arms.push((ArmKind::Set(pairs), matched, by_source, condition));
            }
            MergeAction::Delete => arms.push((ArmKind::Delete, matched, by_source, condition)),
        }
    }
    let has_row = arms.iter().any(|(k, ..)| matches!(k, ArmKind::Row));
    if columns.is_empty() && !has_row {
        return None; // only deletes: nothing is written
    }
    let ordered: Vec<String> = columns.values().cloned().collect();
    let source_name = using_alias.clone().unwrap_or_default();
    let target_factor = TableFactor::table(merge.target.clone(), merge.target_alias.clone());
    let mut selects = Vec::new();
    for (kind, matched, by_source, condition) in &arms {
        let sees_target = *matched || *by_source;
        let fix = |e: &Expr| -> Expr {
            if sees_target || source_name.is_empty() {
                e.clone()
            } else {
                qualified_with(e, &source_name)
            }
        };
        let projection: Vec<SelectItem> = match kind {
            ArmKind::Row => vec![star_of(&merge.source)],
            ArmKind::Delete if ordered.is_empty() => vec![star_of(&merge.source)],
            ArmKind::Set(pairs) if has_row => pairs
                .iter()
                .map(|(c, v)| SelectItem::expr(fix(v), Some(c)))
                .collect::<Vec<_>>()
                .into_iter()
                .chain(
                    pairs
                        .is_empty()
                        .then(|| SelectItem::expr(Expr::null(), Some(&ordered[0]))),
                )
                .collect(),
            ArmKind::Delete if has_row => vec![SelectItem::expr(Expr::null(), Some(&ordered[0]))],
            ArmKind::Set(pairs) => {
                let given: IndexMap<String, &Expr> =
                    pairs.iter().map(|(c, v)| (c.to_lowercase(), v)).collect();
                ordered
                    .iter()
                    .map(|c| {
                        SelectItem::expr(
                            given
                                .get(&c.to_lowercase())
                                .map_or_else(Expr::null, |v| fix(v)),
                            Some(c),
                        )
                    })
                    .collect()
            }
            ArmKind::Delete => ordered
                .iter()
                .map(|c| SelectItem::expr(Expr::null(), Some(c)))
                .collect(),
        };
        let mut select = Select::new(projection);
        if *by_source {
            select.from = vec![TableWithJoins {
                relation: target_factor.clone(),
                joins: vec![Join {
                    kind: JoinKind::Left,
                    natural: false,
                    relation: merge.source.clone(),
                    constraint: JoinConstraint::On(merge.on.clone()),
                }],
            }];
        } else if matches!(kind, ArmKind::Row) && !referable {
            select.from = vec![TableWithJoins {
                relation: merge.source.clone(),
                joins: Vec::new(),
            }];
        } else {
            select.from = vec![TableWithJoins {
                relation: merge.source.clone(),
                joins: vec![Join {
                    kind: if *matched {
                        JoinKind::Inner
                    } else {
                        JoinKind::Left
                    },
                    natural: false,
                    relation: target_factor.clone(),
                    constraint: JoinConstraint::On(merge.on.clone()),
                }],
            }];
        }
        if let Some(c) = condition {
            select.where_clause = Some(fix(c));
        }
        selects.push(Query::from_select(select));
    }
    let by_name = has_row && selects.len() > 1 && !ordered.is_empty();
    union_all(selects, by_name)
}

fn star_of(source: &TableFactor) -> SelectItem {
    let qualifier = match source {
        TableFactor::Table { name, alias, .. } => Some(
            alias
                .clone()
                .unwrap_or_else(|| Ident::new(name.base_name())),
        ),
        other => other.alias().cloned(),
    };
    match qualifier {
        Some(q) => SelectItem::QualifiedWildcard {
            qualifier: Expr::Identifier(q),
            options: WildcardOptions::default(),
        },
        None => SelectItem::Wildcard(WildcardOptions::default()),
    }
}

/// Whether `expr` is a field of row variable `name` (lower case): `name.column`.
fn is_row_field(expr: &Expr, name: &str) -> bool {
    matches!(expr, Expr::CompoundIdentifier(parts)
        if parts.len() > 1 && parts[0].value.eq_ignore_ascii_case(name))
}

fn query_reads_row(query: &Query, name: &str) -> bool {
    let mut found = false;
    query.walk_exprs(|e| found |= is_row_field(e, name));
    found
}

fn statement_reads_row(statement: &Statement, name: &str) -> bool {
    let mut found = false;
    statement.walk_exprs(|e| found |= is_row_field(e, name));
    found
}

/// The name a `FROM` item is read by in its query, lower case.
fn factor_name(factor: &TableFactor) -> Option<String> {
    match factor {
        TableFactor::Table { name, alias, .. } => alias
            .as_ref()
            .map(|a| a.value.clone())
            .or_else(|| name.parts().last().cloned()),
        TableFactor::Derived { alias, .. }
        | TableFactor::Unnest { alias, .. }
        | TableFactor::TableFunction { alias, .. }
        | TableFactor::NestedJoin { alias, .. } => alias.as_ref().map(|a| a.value.clone()),
        _ => None,
    }
    .map(|n| n.to_lowercase())
}

/// The `FROM` item that gives a loop's rows the row variable's name: `(rows) AS name`.
fn row_factor(name: &str, rows: &Query) -> TableWithJoins {
    TableWithJoins {
        relation: TableFactor::Derived {
            subquery: Box::new(rows.clone()),
            alias: Some(Ident::new(name)),
            sample: None,
        },
        joins: Vec::new(),
    }
}

/// Reads `name.column` of each `SELECT` of `body` (the arms of a set operation) from `rows`, the
/// loop's query, joined to what the `SELECT` reads: run once for each row of `rows`, the `SELECT`
/// gives the rows it gives joined with them. `false` when a `SELECT` that reads the row variable
/// selects `*` (it would gain the loop's columns) or names a table of its own by that name.
fn for_row_body(body: &mut SetExpr, name: &str, rows: &Query) -> bool {
    match body {
        SetExpr::Select(select) => {
            if !query_reads_row(&Query::from_select((**select).clone()), name) {
                return true;
            }
            let shadowed = select.from.iter().any(|t| {
                factor_name(&t.relation).as_deref() == Some(name)
                    || t.joins
                        .iter()
                        .any(|j| factor_name(&j.relation).as_deref() == Some(name))
            });
            let star = select
                .projection
                .iter()
                .any(|item| matches!(item, SelectItem::Wildcard(_)));
            if shadowed || star {
                return false;
            }
            select.from.push(row_factor(name, rows));
            true
        }
        SetExpr::Query(query) => for_row_query(query, name, rows),
        SetExpr::SetOperation { left, right, .. } => {
            for_row_body(left, name, rows) && for_row_body(right, name, rows)
        }
        SetExpr::From(_) => false,
    }
}

/// `query`, run once for each row of `rows` (a `FOR name IN (rows)` loop around it), as one query
/// over those rows (see [`for_row_body`]). `false` when it cannot be read that way: a `WITH`
/// query or the `ORDER BY` / `LIMIT` of the whole reads the row variable, or a pipe query.
fn for_row_query(query: &mut Query, name: &str, rows: &Query) -> bool {
    if !query_reads_row(query, name) {
        return true;
    }
    if query.is_pipe() {
        return false;
    }
    if let Some(with) = &query.with {
        if with
            .ctes
            .iter()
            .any(|cte| query_reads_row(&cte.query, name))
        {
            return false;
        }
    }
    let tail = Query {
        with: None,
        body: SetExpr::Select(Box::new(Select::new(Vec::new()))),
        order_by: query.order_by.clone(),
        limit: query.limit.clone(),
        pipes: Vec::new(),
    };
    !query_reads_row(&tail, name) && for_row_body(&mut query.body, name, rows)
}

/// `statement`, the body of a `FOR name IN (rows) DO ... END FOR` loop, which runs once for each
/// row of `rows` with that row as `name`, read as one statement over the rows: an `INSERT ...
/// VALUES (name.a, ...)` as `INSERT ... SELECT name.a, ... FROM (rows) AS name`, a query (of an
/// `INSERT`, `CREATE TABLE ... AS`, a `SELECT`) with `(rows) AS name` joined to each `SELECT`
/// that reads it, an `UPDATE` with it added to its `FROM`, and a `DELETE` of the rows some loop
/// row matches. `None` for any other statement, or a shape that cannot be read that way.
fn for_row_statement(statement: &Statement, name: &str, rows: &Query) -> Option<Statement> {
    let mut out = statement.clone();
    match &mut out {
        Statement::Insert(insert) => match &mut insert.source {
            InsertSource::Values(values) => {
                if values.is_empty() || values.iter().flatten().any(|e| matches!(e, Expr::Default))
                {
                    return None;
                }
                let selects = values
                    .iter()
                    .map(|row| {
                        let mut select = Select::new(
                            row.iter()
                                .map(|e| SelectItem::expr(e.clone(), None))
                                .collect(),
                        );
                        select.from.push(row_factor(name, rows));
                        Query::from_select(select)
                    })
                    .collect();
                insert.source = InsertSource::Query(Box::new(union_all(selects, false)?));
            }
            InsertSource::Query(query) => {
                if !for_row_query(query, name, rows) {
                    return None;
                }
            }
        },
        Statement::Query(query) => {
            if !for_row_query(query, name, rows) {
                return None;
            }
        }
        Statement::CreateTable(create) => {
            let query = create.query.as_mut()?;
            if !for_row_query(query, name, rows) {
                return None;
            }
        }
        Statement::Update(update) => {
            let target = update
                .alias
                .as_ref()
                .map(|a| a.value.to_lowercase())
                .or_else(|| update.table.parts().last().map(|n| n.to_lowercase()));
            let shadowed = target.as_deref() == Some(name)
                || update.from.iter().any(|t| {
                    factor_name(&t.relation).as_deref() == Some(name)
                        || t.joins
                            .iter()
                            .any(|j| factor_name(&j.relation).as_deref() == Some(name))
                });
            if shadowed {
                return None;
            }
            update.from.push(row_factor(name, rows));
        }
        Statement::Delete(delete) => {
            let condition = delete.selection.take()?;
            let mut select = Select::new(vec![SelectItem::expr(
                Expr::Literal(Literal::Int("1".into())),
                None,
            )]);
            select.from.push(row_factor(name, rows));
            select.where_clause = Some(condition);
            delete.selection = Some(Expr::Exists(Box::new(Query::from_select(select))));
        }
        _ => return None,
    }
    Some(out)
}

/// `INSERT INTO t (a, b) VALUES (...), (...)` as `SELECT ... AS a, ... AS b UNION ALL ...`;
/// `None` without a column list or with `DEFAULT`.
pub fn insert_values_query(insert: &Insert) -> Option<Query> {
    let InsertSource::Values(rows) = &insert.source else {
        return None;
    };
    if insert.columns.is_empty() {
        return None;
    }
    let mut selects = Vec::new();
    for row in rows {
        if row.len() != insert.columns.len() || row.iter().any(|e| matches!(e, Expr::Default)) {
            return None;
        }
        let projection = row
            .iter()
            .zip(&insert.columns)
            .map(|(e, c)| SelectItem::Expr {
                expr: e.clone(),
                alias: Some(c.clone()),
            })
            .collect();
        selects.push(Query::from_select(Select::new(projection)));
    }
    union_all(selects, false)
}

/// A value a script expression is known to hold before the script runs: only what literals and
/// deterministic string functions of literals give. Anything read from tables, parameters, the
/// clock or the session is not a constant.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Constant {
    Str(String),
    Int(i64),
}

impl Constant {
    fn text(&self) -> String {
        match self {
            Constant::Str(s) => s.clone(),
            Constant::Int(i) => i.to_string(),
        }
    }

    /// Whether a variable declared with `declared` (upper case) can hold it.
    fn fits(&self, declared: &str) -> bool {
        match self {
            Constant::Str(_) => declared == "STRING",
            Constant::Int(_) => matches!(
                declared,
                "INT64" | "INT" | "INTEGER" | "BIGINT" | "SMALLINT" | "TINYINT" | "BYTEINT"
            ),
        }
    }

    /// The type a `DECLARE` without a type takes from this default.
    fn inferred_type(&self) -> &'static str {
        match self {
            Constant::Str(_) => "STRING",
            Constant::Int(_) => "INT64",
        }
    }
}

fn bounded(text: String) -> Option<Constant> {
    (text.len() <= MAX_DYNAMIC_SQL_BYTES).then_some(Constant::Str(text))
}

fn integer(text: &str, negative: bool) -> Option<Constant> {
    if !text.bytes().all(|b| b.is_ascii_digit()) {
        return None; // decimals, exponents and hex are left alone
    }
    let digits = if negative {
        format!("-{text}")
    } else {
        text.to_string()
    };
    digits.parse::<i64>().ok().map(Constant::Int)
}

/// `FORMAT` with only `%s`, `%d`, `%i` and `%%`, and exactly as many values as it uses.
fn format_constant(args: &[Constant]) -> Option<Constant> {
    let (Constant::Str(pattern), values) = args.split_first()? else {
        return None;
    };
    let mut out = String::new();
    let mut values = values.iter();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next()? {
            '%' => out.push('%'),
            's' => out.push_str(&values.next()?.text()),
            'd' | 'i' => match values.next()? {
                Constant::Int(i) => out.push_str(&i.to_string()),
                Constant::Str(_) => return None,
            },
            _ => return None, // flags, widths, precisions and other types are not read
        }
        if out.len() > MAX_DYNAMIC_SQL_BYTES {
            return None;
        }
    }
    if values.next().is_some() {
        return None;
    }
    Some(Constant::Str(out))
}

/// `REPLACE(text, from, to)` of strings.
fn replace_constant(args: &[Constant]) -> Option<Constant> {
    let [Constant::Str(text), Constant::Str(from), Constant::Str(to)] = args else {
        return None;
    };
    if from.is_empty() {
        return Some(Constant::Str(text.clone()));
    }
    let grows = to.len().saturating_sub(from.len());
    if grows > 0
        && text
            .len()
            .saturating_add(text.matches(from.as_str()).count().saturating_mul(grows))
            > MAX_DYNAMIC_SQL_BYTES
    {
        return None;
    }
    bounded(text.replace(from.as_str(), to))
}

/// The value of a constant expression: string and integer literals, script variables known to hold
/// one (`lookup`), `||`, `CONCAT`, `FORMAT` with `%s`/`%d`/`%i`/`%%`, and `REPLACE`. `None` for
/// anything else (a query, a parameter, `NULL`, a system variable, another function, a value over
/// [`MAX_DYNAMIC_SQL_BYTES`]), so a value is never guessed.
fn constant_of(tokens: &[Tok], lookup: &dyn Fn(&str) -> Option<Constant>) -> Option<Constant> {
    struct P<'t, 'l> {
        tokens: &'t [Tok],
        pos: usize,
        lookup: &'l dyn Fn(&str) -> Option<Constant>,
    }
    impl P<'_, '_> {
        fn punct(&self, offset: usize, text: &str) -> bool {
            self.tokens
                .get(self.pos + offset)
                .is_some_and(|t| t.kind == TokKind::Punct && t.text == text)
        }
        fn expression(&mut self) -> Option<Constant> {
            let mut value = self.term()?;
            while self.punct(0, "|") && self.punct(1, "|") {
                self.pos += 2;
                let (Constant::Str(left), Constant::Str(right)) = (value, self.term()?) else {
                    return None; // `||` with a number is not read
                };
                value = bounded(left + &right)?;
            }
            Some(value)
        }
        /// The arguments after `name (`, through the closing parenthesis.
        fn arguments(&mut self) -> Option<Vec<Constant>> {
            let mut values = vec![self.expression()?];
            while self.punct(0, ",") {
                self.pos += 1;
                values.push(self.expression()?);
            }
            if !self.punct(0, ")") {
                return None;
            }
            self.pos += 1;
            Some(values)
        }
        fn term(&mut self) -> Option<Constant> {
            let t = self.tokens.get(self.pos)?;
            match t.kind {
                TokKind::String => {
                    self.pos += 1;
                    return bounded(string_value(&t.text)?);
                }
                TokKind::Number => {
                    self.pos += 1;
                    return integer(&t.text, false);
                }
                TokKind::Quoted => {
                    self.pos += 1;
                    return (self.lookup)(t.text.trim_matches('`'));
                }
                TokKind::Punct if t.text == "-" => {
                    let n = self
                        .tokens
                        .get(self.pos + 1)
                        .filter(|n| n.kind == TokKind::Number)?;
                    self.pos += 2;
                    return integer(&n.text, true);
                }
                TokKind::Punct if t.text == "(" => {
                    self.pos += 1;
                    let value = self.expression()?;
                    if !self.punct(0, ")") {
                        return None;
                    }
                    self.pos += 1;
                    return Some(value);
                }
                TokKind::Word => {}
                _ => return None,
            }
            if self.punct(1, ".") {
                return None; // a field or a qualified name
            }
            if !self.punct(1, "(") {
                self.pos += 1;
                return (self.lookup)(&t.text);
            }
            let function = t.up();
            self.pos += 2;
            let args = self.arguments()?;
            match function.as_str() {
                "CONCAT" => {
                    let mut out = String::new();
                    for arg in args {
                        let Constant::Str(s) = arg else {
                            return None;
                        };
                        out.push_str(&s);
                        if out.len() > MAX_DYNAMIC_SQL_BYTES {
                            return None;
                        }
                    }
                    Some(Constant::Str(out))
                }
                "FORMAT" => format_constant(&args),
                "REPLACE" => replace_constant(&args),
                _ => None,
            }
        }
    }
    let tokens: Vec<Tok> = tokens
        .iter()
        .filter(|t| t.kind != TokKind::Semicolon)
        .cloned()
        .collect();
    let mut p = P {
        tokens: &tokens,
        pos: 0,
        lookup,
    };
    let value = p.expression()?;
    (p.pos == tokens.len()).then_some(value)
}

/// The text a constant string expression stands for, without script variables.
fn literal_text(tokens: &[Tok]) -> Option<String> {
    match constant_of(tokens, &|_| None)? {
        Constant::Str(s) => Some(s),
        Constant::Int(_) => None,
    }
}

fn split_arguments(text: &str) -> Vec<String> {
    let toks = lex(text);
    let mut args = Vec::new();
    let mut depth = 0i32;
    let mut start = 0;
    for t in &toks {
        if t.kind == TokKind::Punct && "([{".contains(t.text.as_str()) {
            depth += 1;
        } else if t.kind == TokKind::Punct && ")]}".contains(t.text.as_str()) {
            depth -= 1;
        } else if t.kind == TokKind::Punct && t.text == "," && depth == 0 {
            args.push(text[start..t.start].trim().to_string());
            start = t.end;
        }
    }
    if !toks.is_empty() {
        args.push(text[start..].trim().to_string());
    }
    args
}

/// `sql` with each query parameter replaced by the `USING` value bound to it, in parentheses:
/// `?` by the positional values in order, `@name` by the value given `AS name` (or by a bare
/// variable of that name). `None` when a parameter has no value, the positional values and `?`
/// do not pair up one to one, or both kinds of parameter are used. Strings, comments and
/// `@@system` variables are left as they are.
pub fn bind_parameters(sql: &str, using: &[String]) -> Option<String> {
    static NAMED: OnceLock<Regex> = OnceLock::new();
    let named_re =
        NAMED.get_or_init(|| Regex::new(r"(?is)^(.*?)\s+AS\s+`?(\w+)`?\s*$").expect("valid regex"));
    let mut positional: Vec<String> = Vec::new();
    let mut named: IndexMap<String, String> = IndexMap::new();
    for argument in using.iter().map(|a| a.trim()).filter(|a| !a.is_empty()) {
        match named_re.captures(argument) {
            Some(c) => {
                named.insert(c[2].to_lowercase(), c[1].trim().to_string());
            }
            None => positional.push(argument.to_string()),
        }
    }
    let toks = lex(sql);
    // (start, end, value)
    let mut spans: Vec<(usize, usize, String)> = Vec::new();
    let mut next = 0usize;
    let mut kinds = (false, false);
    for (i, t) in toks.iter().enumerate() {
        if t.kind != TokKind::Punct {
            continue;
        }
        if t.text == "?" {
            kinds.0 = true;
            let value = positional.get(next)?;
            next += 1;
            spans.push((t.start, t.end, value.clone()));
        } else if t.text == "@" {
            let after_at = i > 0 && toks[i - 1].text == "@" && toks[i - 1].end == t.start;
            let Some(word) = toks
                .get(i + 1)
                .filter(|w| w.start == t.end && matches!(w.kind, TokKind::Word | TokKind::Quoted))
            else {
                continue;
            };
            if after_at {
                continue; // `@@system_variable`
            }
            kinds.1 = true;
            let name = word.text.trim_matches('`').to_lowercase();
            let value = match named.get(&name) {
                Some(value) => value.clone(),
                None => positional
                    .iter()
                    .find(|p| p.trim_matches('`').eq_ignore_ascii_case(&name))?
                    .clone(),
            };
            spans.push((t.start, word.end, value));
        }
    }
    if kinds.0 && (kinds.1 || next != positional.len() || !named.is_empty()) {
        return None;
    }
    let mut out = String::with_capacity(sql.len());
    let mut at = 0;
    for (start, end, value) in spans {
        out.push_str(&sql[at..start]);
        out.push('(');
        out.push_str(&value);
        out.push(')');
        at = end;
    }
    out.push_str(&sql[at..]);
    Some(out)
}

// ------------------------------------------------------------------------ the run

#[derive(Debug, Clone)]
struct Temp {
    name: String,
    alias: String,
    sources: Tables,
    query: Option<Query>,
    columns: Option<Vec<String>>,
    deps: Vec<usize>,
    opaque_reason: String,
    sequence: usize,
    statements: Vec<usize>,
    empty: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Variable {
    sources: Tables,
    /// The value it holds on every path that reaches here, when that is a constant.
    value: Option<Constant>,
    /// Its declared type, upper case (empty when unknown).
    declared: String,
    /// How many loops it was declared inside: an assignment inside more of them is uncertain.
    level: usize,
    /// When it was last given a value (see `Run::stamps`).
    stamp: usize,
}

/// What a `CREATE TABLE`/`VIEW` names: target, kind, temporary, declared columns, copied table.
type CreateParts = (
    TableName,
    &'static str,
    bool,
    Vec<String>,
    Option<TableCopy>,
);

type TempSnapshot = (
    IndexMap<String, usize>,
    IndexMap<usize, (Tables, Vec<usize>)>,
);

struct SavedState {
    analysis: ScriptAnalysis,
    temps: TempSnapshot,
    versions: IndexMap<String, usize>,
    sequence: usize,
    function_reads: IndexMap<String, Tables>,
    transactions: Vec<TempSnapshot>,
    defaults: (String, String),
}

struct Run {
    a: ScriptAnalysis,
    external: IndexMap<String, Procedure>,
    functions: IndexMap<String, TableFunction>,
    function_reads: IndexMap<String, Tables>,
    arena: Vec<Temp>,
    temps: IndexMap<String, usize>,
    versions: IndexMap<String, usize>,
    variables: IndexMap<String, Variable>,
    sequence: usize,
    used_names: HashSet<String>,
    call_stack: Vec<String>,
    breaks: Vec<usize>,
    nested: String,
    anchor_line: usize,
    depth: usize,
    control: Vec<Tables>,
    scopes: Vec<IndexMap<String, Option<Variable>>>,
    transactions: Vec<TempSnapshot>,
    parameters: Option<IndexMap<String, Tables>>,
    default_dataset: String,
    default_project: String,
    loops: usize,
    /// The enclosing `FOR` loops, innermost last: each row variable (lower case) with the query
    /// its rows come from (itself read with the loops around it, see [`for_row_query`]).
    loop_rows: Vec<(String, Query)>,
    tvf_counter: usize,
    /// Where the statement being read sits in the script text.
    span: (usize, usize),
    /// Enclosing loops: an assignment inside one may or may not have run when a later statement
    /// reads the variable.
    uncertain: usize,
    /// Counts assignments, so an exception handler knows what its block may have changed.
    stamps: usize,
}

fn word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b[A-Za-z_]\w*\b").expect("valid regex"))
}

impl Run {
    fn new(
        analysis: ScriptAnalysis,
        external: IndexMap<String, Procedure>,
        functions: IndexMap<String, TableFunction>,
    ) -> Self {
        Run {
            a: analysis,
            external,
            functions,
            function_reads: IndexMap::new(),
            arena: Vec::new(),
            temps: IndexMap::new(),
            versions: IndexMap::new(),
            variables: IndexMap::new(),
            sequence: 0,
            used_names: HashSet::new(),
            call_stack: Vec::new(),
            breaks: Vec::new(),
            nested: String::new(),
            anchor_line: 0,
            depth: 0,
            control: Vec::new(),
            scopes: vec![IndexMap::new()],
            transactions: Vec::new(),
            parameters: None,
            default_dataset: String::new(),
            default_project: String::new(),
            loops: 0,
            loop_rows: Vec::new(),
            tvf_counter: 0,
            span: (0, 0),
            uncertain: 0,
            stamps: 0,
        }
    }

    fn run(&mut self, text: &str) {
        self.a.procedures = IndexMap::new();
        let nodes = if !text.contains(';') {
            // one statement, the common case
            if block_start_re().is_match(text) {
                script_tree(text)
            } else if text.trim().is_empty() {
                Vec::new()
            } else {
                let mut node = ScriptNode::new(NodeKind::Stmt, 0);
                node.end = text.len();
                node.header = text.trim().to_string();
                vec![node]
            }
        } else {
            let nodes = script_tree(text);
            for (_, procedure) in collect_procedures([text]) {
                self.a.procedures.insert(norm(&procedure.name), procedure);
            }
            if table_function_re().is_match(text) {
                let mut merged = collect_table_functions([text]);
                for (k, v) in std::mem::take(&mut self.functions) {
                    merged.insert(k, v);
                }
                self.functions = merged;
            }
            nodes
        };
        self.breaks = line_index(text);
        if text.contains(';') {
            self.used_names = word_re()
                .find_iter(text)
                .map(|m| m.as_str().to_lowercase())
                .collect();
        }
        self.nodes(&nodes, text, false, true);
        self.choose_final();
    }

    /// The line of `offset` in the text being read now (the script, a procedure body or the text
    /// of an `EXECUTE IMMEDIATE`).
    fn line_of(&self, _text: &str, offset: usize) -> usize {
        line_at(&self.breaks, offset)
    }

    fn nodes(&mut self, nodes: &[ScriptNode], text: &str, conditional: bool, top_level: bool) {
        for node in nodes {
            self.node(node, text, conditional, top_level);
        }
    }

    fn node(&mut self, node: &ScriptNode, text: &str, conditional: bool, top_level: bool) {
        let line = self.line_of(text, node.start);
        if node.kind == NodeKind::Stmt {
            self.span = (node.start, node.end);
            // a statement of a FOR loop's body that reads the loop's row variable, as one
            // statement that reads the loop's query
            let read = self.with_loop_rows(&node.header);
            self.statement(
                read.as_deref().unwrap_or(&node.header),
                line,
                conditional,
                top_level,
            );
            return;
        }
        if node.kind == NodeKind::Procedure {
            let index = self.a.statements.len();
            self.record(AnalysedStatement::new(
                index,
                line,
                "create_procedure",
                Disposition::Kept,
                "definition; read when called",
                conditional,
            ));
            self.describe_procedure(node, text);
            return;
        }
        let looping = matches!(
            node.kind,
            NodeKind::While | NodeKind::Loop | NodeKind::For | NodeKind::Repeat
        );
        let kind = match node.kind {
            NodeKind::Begin => "block",
            NodeKind::If => "if",
            NodeKind::While => "while",
            NodeKind::Loop => "loop",
            NodeKind::For => "for",
            NodeKind::Repeat => "repeat",
            NodeKind::Case => "case",
            _ => "block",
        };
        let index = self.a.statements.len();
        let statement = self.record(AnalysedStatement::new(
            index,
            line,
            kind,
            Disposition::Ignored,
            "control flow",
            conditional,
        ));
        if looping {
            self.settle_loop(node, text, statement);
        }
        self.control_flow(node, text, conditional, top_level, Some(statement));
    }

    fn control_flow(
        &mut self,
        node: &ScriptNode,
        text: &str,
        conditional: bool,
        top_level: bool,
        statement: Option<usize>,
    ) {
        let looping = matches!(
            node.kind,
            NodeKind::While | NodeKind::Loop | NodeKind::For | NodeKind::Repeat
        );
        let line = self.line_of(text, node.start);
        let mut guard = Tables::new();
        for condition in &node.conditions {
            let (sources, ok) = self.value_sources(condition);
            if !ok {
                if let Some(s) = statement {
                    self.set_unknown(s, "condition could not be read");
                }
            }
            guard.extend(sources);
        }
        let mut hidden: IndexMap<String, Option<Variable>> = IndexMap::new();
        let mut row_bound = false;
        if node.kind == NodeKind::For {
            let key = node.name.to_lowercase();
            hidden.insert(key.clone(), self.variables.get(&key).cloned());
            guard.extend(self.bind_loop_variable(node, line));
            if let Some(Statement::Query(query)) = parse_one(&node.query) {
                let mut query = *query;
                if self
                    .loop_rows
                    .iter()
                    .all(|(outer, rows)| for_row_query(&mut query, outer, rows))
                {
                    self.loop_rows.push((key, query));
                    row_bound = true;
                }
            }
        }
        self.note_reads(&guard);
        self.control.push(guard);
        self.scopes.push(hidden);
        // values: each IF/CASE branch starts from the values before it and the paths are merged
        // after; a loop or an exception handler may stop anywhere, so its assignments are uncertain
        let choice = matches!(node.kind, NodeKind::If | NodeKind::Case);
        let handled = node.kind == NodeKind::Begin && node.branches.len() > 1;
        if looping {
            self.uncertain += 1;
        }
        let before = self.values();
        let stamp = self.stamps;
        let mut outcomes = Vec::new();
        for (index, branch) in node.branches.iter().enumerate() {
            let gated = conditional
                || matches!(node.kind, NodeKind::If | NodeKind::Case)
                || looping
                || index > 0;
            if choice {
                self.set_values(&before);
            }
            if handled && index > 0 {
                // the handler starts wherever the block stopped
                outcomes.push(self.values());
                for v in self.variables.values_mut() {
                    if v.stamp > stamp {
                        v.value = None;
                    }
                }
            }
            self.nodes(branch, text, gated, top_level);
            if choice {
                outcomes.push(self.values());
            }
        }
        if handled {
            outcomes.push(self.values());
            self.merge_values(&outcomes);
        } else if choice {
            let whens = match node.kind {
                NodeKind::Case if !node.header.trim().is_empty() => {
                    node.conditions.len().saturating_sub(1)
                }
                _ => node.conditions.len(),
            };
            if node.branches.len() <= whens {
                outcomes.push(before); // no ELSE: no branch may run
            }
            self.merge_values(&outcomes);
        }
        if looping {
            self.uncertain -= 1;
        }
        if row_bound {
            self.loop_rows.pop();
        }
        self.control.pop();
        let hidden = self.scopes.pop().unwrap_or_default();
        self.close_scope(hidden);
    }

    fn set_unknown(&mut self, statement: usize, reason: &str) {
        if let Some(s) = self.a.statements.get_mut(statement) {
            s.disposition = Disposition::Unknown;
            s.reason = reason.to_string();
        }
    }

    fn close_scope(&mut self, hidden: IndexMap<String, Option<Variable>>) {
        for (name, previous) in hidden {
            match previous {
                None => {
                    self.variables.shift_remove(&name);
                }
                Some(v) => {
                    self.variables.insert(name, v);
                }
            }
        }
    }

    fn note_reads(&mut self, sources: &Tables) {
        for (key, table) in sources {
            if !self.a.reads.contains_key(key) {
                self.a
                    .variable_reads
                    .entry(key.clone())
                    .or_insert_with(|| table.clone());
            }
            self.a
                .side_reads
                .entry(key.clone())
                .or_insert_with(|| table.clone());
        }
    }

    fn guarded(&self) -> Tables {
        let mut found = Tables::new();
        for guard in &self.control {
            found.extend(guard.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        found
    }

    // -- loops

    fn settle_loop(&mut self, node: &ScriptNode, text: &str, statement: usize) {
        if self.loops >= MAX_LOOP_NESTING {
            self.set_unknown(statement, "loops nested too deeply to follow");
            return;
        }
        for _ in 0..MAX_LOOP_PASSES {
            let before = self.variable_state();
            let saved = self.save_state();
            self.loops += 1;
            self.control_flow(node, text, true, false, None);
            self.loops -= 1;
            self.restore_state(saved);
            if self.variable_state() == before {
                return;
            }
        }
        self.set_unknown(statement, "loop variables did not settle");
    }

    fn variable_state(&self) -> IndexMap<String, (Vec<String>, Option<Constant>)> {
        self.variables
            .iter()
            .map(|(name, var)| {
                let mut keys: Vec<String> = var.sources.keys().cloned().collect();
                keys.sort();
                (name.clone(), (keys, var.value.clone()))
            })
            .collect()
    }

    fn save_state(&mut self) -> SavedState {
        let mut scratch = ScriptAnalysis::new(&self.a.text);
        scratch.procedures = self.a.procedures.clone();
        let analysis = std::mem::replace(&mut self.a, scratch);
        SavedState {
            analysis,
            temps: self.temp_snapshot(),
            versions: self.versions.clone(),
            sequence: self.sequence,
            function_reads: self.function_reads.clone(),
            transactions: self.transactions.clone(),
            defaults: (self.default_dataset.clone(), self.default_project.clone()),
        }
    }

    fn restore_state(&mut self, saved: SavedState) {
        self.a = saved.analysis;
        self.restore_temps(saved.temps);
        self.versions = saved.versions;
        self.sequence = saved.sequence;
        self.function_reads = saved.function_reads;
        self.transactions = saved.transactions;
        (self.default_dataset, self.default_project) = saved.defaults;
    }

    fn temp_snapshot(&self) -> TempSnapshot {
        let inside = self
            .temps
            .values()
            .map(|&id| {
                (
                    id,
                    (
                        self.arena[id].sources.clone(),
                        self.arena[id].statements.clone(),
                    ),
                )
            })
            .collect();
        (self.temps.clone(), inside)
    }

    fn restore_temps(&mut self, snapshot: TempSnapshot) {
        let (temps, inside) = snapshot;
        for (id, (sources, statements)) in inside {
            self.arena[id].sources = sources;
            self.arena[id].statements = statements;
        }
        self.temps = temps;
    }

    fn record(&mut self, mut statement: AnalysedStatement) -> usize {
        if !self.nested.is_empty() {
            statement.nested = self.nested.clone();
            if self.anchor_line > 0 {
                statement.line = self.anchor_line;
            }
        }
        statement.index = self.a.statements.len();
        self.a.statements.push(statement);
        self.a.statements.len() - 1
    }

    fn stmt(&mut self, index: usize) -> &mut AnalysedStatement {
        &mut self.a.statements[index]
    }

    // -- procedures

    fn describe_procedure(&mut self, node: &ScriptNode, text: &str) {
        let mut runner = Run::new(
            ScriptAnalysis::new(text),
            self.external.clone(),
            IndexMap::new(),
        );
        runner.breaks = line_index(text);
        runner.used_names = self.used_names.clone();
        for (name, _) in parameters(&node.params) {
            runner
                .variables
                .insert(name.to_lowercase(), Variable::default());
        }
        if let Some(body) = node.branches.first() {
            runner.nodes(body, text, false, false);
        }
        let sub = runner.a;
        self.a.procedure_reports.push(serde_json::json!({
            "line": self.line_of(text, node.start),
            "statements": sub.statements.len(),
            "reads": sub.reads.len(),
            "writes": sub.writes.len(),
            "unknown": sub.unknown().len(),
        }));
    }

    fn known_procedure(&self, name: &str) -> Option<Procedure> {
        let key = norm(name);
        for registry in [&self.a.procedures, &self.external] {
            if let Some(p) = registry.get(&key) {
                return Some(p.clone());
            }
            let bare = key.rsplit('.').next().unwrap_or(&key).to_string();
            let mut hits: Vec<&Procedure> = Vec::new();
            for (k, p) in registry {
                if (*k == bare || k.ends_with(&format!(".{bare}")))
                    && !hits.iter().any(|h| norm(&h.name) == norm(&p.name))
                {
                    hits.push(p);
                }
            }
            if hits.len() == 1 {
                return Some(hits[0].clone());
            }
        }
        None
    }

    // -- variables

    /// `text`, a statement inside `FOR` loops, read as one statement over every row of the loops
    /// whose row variables it reads (see [`for_row_statement`]); `None` when it reads none of them
    /// or cannot be read that way (it is then read as written).
    fn with_loop_rows(&self, text: &str) -> Option<String> {
        if self.loop_rows.is_empty() {
            return None;
        }
        let toks = lex(text);
        let names_row = |name: &str| {
            toks.windows(2).any(|w| {
                matches!(w[0].kind, TokKind::Word | TokKind::Quoted)
                    && w[0].text.trim_matches('`').eq_ignore_ascii_case(name)
                    && w[1].text == "."
            })
        };
        if !self.loop_rows.iter().any(|(name, _)| names_row(name)) {
            return None;
        }
        let mut statement = parse_one(text)?;
        let mut changed = false;
        for (name, rows) in self.loop_rows.iter().rev() {
            if !statement_reads_row(&statement, name) {
                continue;
            }
            statement = for_row_statement(&statement, name, rows)?;
            changed = true;
        }
        changed.then(|| to_sql_compact(&statement))
    }

    fn bind_loop_variable(&mut self, node: &ScriptNode, line: usize) -> Tables {
        let (sources, ok) = self.value_sources(&node.query);
        self.variables.insert(
            node.name.to_lowercase(),
            Variable {
                sources: sources.clone(),
                ..Variable::default()
            },
        );
        if !ok {
            let index = self.a.statements.len();
            self.record(AnalysedStatement::new(
                index,
                line,
                "for_query",
                Disposition::Unknown,
                "loop query could not be read",
                false,
            ));
        }
        sources
    }

    fn value_sources(&mut self, expression: &str) -> (Tables, bool) {
        let (mut sources, ok) = self.sources_of_text(expression);
        for (key, table) in self.variable_sources_of_text(expression) {
            sources.entry(key).or_insert(table);
        }
        (sources, ok)
    }

    fn sources_of_text(&mut self, expression: &str) -> (Tables, bool) {
        static QUERY: OnceLock<Regex> = OnceLock::new();
        static FROM_JOIN: OnceLock<Regex> = OnceLock::new();
        let query =
            QUERY.get_or_init(|| Regex::new(r"(?i)^\s*(SELECT|WITH|\()").expect("valid regex"));
        let from_join =
            FROM_JOIN.get_or_init(|| Regex::new(r"(?i)\b(from|join)\b").expect("valid regex"));
        // a parenthesized subquery compared with something is an expression, not a statement
        let tree = if query.is_match(expression) {
            parse_one(expression).or_else(|| parse_one(&format!("SELECT {expression}")))
        } else {
            parse_one(&format!("SELECT {expression}"))
        };
        match tree {
            None => (Tables::new(), !from_join.is_match(expression)),
            Some(tree) => (self.reads_of(&tree).0, true),
        }
    }

    fn variable_sources_of_text(&self, expression: &str) -> Vec<(String, TableName)> {
        static QUERY: OnceLock<Regex> = OnceLock::new();
        let query =
            QUERY.get_or_init(|| Regex::new(r"(?i)^\s*(SELECT|WITH)\b").expect("valid regex"));
        let tree = if query.is_match(expression) {
            parse_one(expression)
        } else {
            parse_one(&format!("SELECT {expression}"))
        };
        match tree {
            Some(tree) => self.variable_sources(&tree).into_iter().collect(),
            None => Vec::new(),
        }
    }

    fn declare_variables(
        &mut self,
        names: &[String],
        sources: &Tables,
        declared: &str,
        value: Option<Constant>,
    ) {
        let guarded = self.guarded();
        let value = value.filter(|v| v.fits(declared));
        self.stamps += 1;
        for name in names {
            let key = name.to_lowercase();
            let previous = self.variables.get(&key).cloned();
            let scope = self.scopes.last_mut().expect("scope");
            scope.entry(key.clone()).or_insert(previous);
            let mut merged = sources.clone();
            merged.extend(guarded.clone());
            self.variables.insert(
                key,
                Variable {
                    sources: merged,
                    value: value.clone(),
                    declared: declared.to_string(),
                    level: self.uncertain,
                    stamp: self.stamps,
                },
            );
        }
    }

    /// Gives `name` the tables `sources` and, when it is a constant of the declared type, `value`.
    fn assign(&mut self, name: &str, sources: &Tables, value: Option<Constant>, conditional: bool) {
        let key = name.to_lowercase();
        let mut merged = sources.clone();
        merged.extend(self.guarded());
        let existing = self.variables.get(&key).cloned();
        let (declared, level) = existing
            .as_ref()
            .map(|v| (v.declared.clone(), v.level))
            .unwrap_or_default();
        let mut value = value.filter(|v| v.fits(&declared));
        if self.uncertain > level
            && existing.as_ref().and_then(|v| v.value.as_ref()) != value.as_ref()
        {
            value = None; // it may or may not have run
        }
        self.stamps += 1;
        let sources = match existing {
            Some(existing) if conditional => {
                let mut both = existing.sources;
                both.extend(merged);
                both
            }
            _ => merged,
        };
        self.variables.insert(
            key,
            Variable {
                sources,
                value,
                declared,
                level,
                stamp: self.stamps,
            },
        );
    }

    fn values(&self) -> IndexMap<String, Option<Constant>> {
        self.variables
            .iter()
            .map(|(name, v)| (name.clone(), v.value.clone()))
            .collect()
    }

    fn set_values(&mut self, values: &IndexMap<String, Option<Constant>>) {
        for (name, v) in self.variables.iter_mut() {
            v.value = values.get(name).cloned().flatten();
        }
    }

    /// Keeps a value only where every path agrees on it.
    fn merge_values(&mut self, outcomes: &[IndexMap<String, Option<Constant>>]) {
        for (name, v) in self.variables.iter_mut() {
            let mut seen = outcomes.iter().map(|o| o.get(name).cloned().flatten());
            let first = seen.next().flatten();
            v.value = first.filter(|f| seen.all(|o| o.as_ref() == Some(f)));
        }
    }

    fn variable_sources(&self, tree: &Statement) -> Tables {
        let mut found = Tables::new();
        let mut names: Vec<String> = Vec::new();
        let mut params: Vec<Option<String>> = Vec::new();
        tree.walk_exprs(|e| match e {
            Expr::Identifier(ident) => names.push(ident.value.to_lowercase()),
            Expr::CompoundIdentifier(parts) => {
                if let Some(first) = parts.first() {
                    names.push(first.value.to_lowercase());
                }
            }
            Expr::Parameter(Parameter::Named(name)) => params.push(Some(name.to_lowercase())),
            Expr::Parameter(Parameter::Positional) => params.push(None),
            _ => {}
        });
        if let Some(parameters) = &self.parameters {
            for p in params {
                let hit = p
                    .as_ref()
                    .and_then(|name| parameters.get(name))
                    .or_else(|| parameters.get(""));
                if let Some(sources) = hit {
                    found.extend(sources.clone());
                }
            }
        }
        if self.variables.is_empty() {
            return found;
        }
        for name in names {
            if let Some(var) = self.variables.get(&name) {
                found.extend(var.sources.clone());
            }
        }
        found
    }

    // -- reading tables out of a tree

    /// `(real tables, temporary table versions read directly, unqualified names no temp has yet)`.
    fn reads_of(&self, tree: &Statement) -> (Tables, Vec<usize>, Vec<String>) {
        let mut real = Tables::new();
        let mut temps: Vec<usize> = Vec::new();
        let mut late = Vec::new();
        let mut copy = tree.clone();
        copy.visit_table_names_mut(|name, is_cte| {
            if is_cte {
                return;
            }
            let table = name.table_name();
            if table.name.is_empty() {
                return;
            }
            let lower = table.name.to_lowercase();
            if is_temp(&table) {
                if let Some(&id) = self.temps.get(&lower) {
                    if !temps.contains(&id) {
                        temps.push(id);
                    }
                    real.extend(self.arena[id].sources.clone());
                    return;
                }
                if table.dataset.is_none() {
                    late.push(lower);
                }
            }
            real.insert(table_key(&table), table);
        });
        if !self.function_reads.is_empty() {
            tree.walk_exprs(|e| {
                if let Expr::Function(f) = e {
                    let name = f.name.base_name().to_lowercase();
                    if let Some(reads) = self.function_reads.get(&name) {
                        real.extend(reads.clone());
                    }
                }
            });
        }
        (real, temps, late)
    }

    // -- statements

    fn statement(&mut self, text: &str, line: usize, conditional: bool, top_level: bool) {
        let words = first_words(text, 8);
        let first = words.first().cloned().unwrap_or_default();
        let index = self.a.statements.len();
        let done = |kind: &str, d: Disposition, reason: &str| {
            AnalysedStatement::new(index, line, kind, d, reason, conditional)
        };
        match first.as_str() {
            "SELECT" | "WITH" | "FROM" | "TABLE" | "(" => {
                self.query_statement(text, line, conditional, top_level);
            }
            "CREATE" => self.create_statement(text, line, &words, conditional, top_level),
            "INSERT" => self.dml_statement(text, line, "insert", conditional),
            "MERGE" => self.dml_statement(text, line, "merge", conditional),
            "UPDATE" => self.dml_statement(text, line, "update", conditional),
            "DELETE" => self.dml_statement(text, line, "delete", conditional),
            "TRUNCATE" => self.ddl_statement(text, line, "truncate", conditional),
            "ALTER" | "DROP" => self.ddl_statement(text, line, &first.to_lowercase(), conditional),
            "GRANT" | "REVOKE" | "UNDROP" | "COMMENT" => {
                self.record(done(
                    &first.to_lowercase(),
                    Disposition::Ignored,
                    "definition change, no data flow",
                ));
            }
            "DECLARE" => self.declare_statement(text, line, conditional),
            "SET" => self.set_statement(text, line, conditional),
            "ASSERT" => {
                self.record(done(
                    "assert",
                    Disposition::Ignored,
                    "a check, not data flow",
                ));
            }
            "LOAD" => {
                self.record(done("load_data", Disposition::Ignored, "loads files"));
            }
            "EXPORT" => self.export_statement(text, line, conditional),
            "BEGIN" | "COMMIT" | "ROLLBACK" | "START" => {
                self.transaction(&first, conditional);
                self.record(done(
                    "transaction",
                    Disposition::Ignored,
                    "transaction control",
                ));
            }
            "RAISE" | "RETURN" | "BREAK" | "LEAVE" | "CONTINUE" | "ITERATE" => {
                self.record(done("flow", Disposition::Ignored, "control flow"));
            }
            "CALL" => self.call_statement(text, line, conditional),
            "EXECUTE" => self.execute_statement(text, line, conditional),
            _ => {
                let s = self.record(done(
                    "other",
                    Disposition::Unknown,
                    "statement not recognised",
                ));
                self.degrade(s, text);
            }
        }
    }

    fn transaction(&mut self, first: &str, conditional: bool) {
        if first == "BEGIN" || first == "START" {
            let snapshot = self.temp_snapshot();
            self.transactions.push(snapshot);
            return;
        }
        let Some(snapshot) = self.transactions.pop() else {
            return;
        };
        if first != "ROLLBACK" || conditional {
            return; // committed, or rolled back on a path that may not run
        }
        let kept: HashSet<usize> = snapshot
            .1
            .values()
            .flat_map(|(_, statements)| statements.iter().copied())
            .collect();
        let current: Vec<usize> = self.temps.values().copied().collect();
        for id in current {
            for &s in &self.arena[id].statements.clone() {
                if !kept.contains(&s) {
                    if let Some(st) = self.a.statements.get_mut(s) {
                        st.complete = true; // undone: nothing it wrote is left to trace
                    }
                }
            }
        }
        self.restore_temps(snapshot);
    }

    fn ddl_statement(&mut self, text: &str, line: usize, kind: &str, conditional: bool) {
        let index = self.a.statements.len();
        let tree = self.parse(text);
        let valid = matches!(
            (&tree, kind),
            (Some(Statement::AlterTable(_)), "alter")
                | (Some(Statement::Drop(_)), "drop")
                | (Some(Statement::Truncate { .. }), "truncate")
        );
        if !valid {
            // `ALTER SCHEMA`, `DROP ROW ACCESS POLICY`: kept as text by the parser, not about table data
            let words = first_words(text, 3);
            let object = words.get(1).cloned().unwrap_or_default();
            let object = if ["MATERIALIZED", "EXTERNAL", "SNAPSHOT"].contains(&object.as_str()) {
                words.get(2).cloned().unwrap_or_default()
            } else {
                object
            };
            if kind != "truncate" && !object.is_empty() && object != "TABLE" && object != "VIEW" {
                self.record(AnalysedStatement::new(
                    index,
                    line,
                    kind,
                    Disposition::Ignored,
                    "definition change outside tables",
                    conditional,
                ));
                return;
            }
            self.record(AnalysedStatement::new(
                index,
                line,
                kind,
                Disposition::Unknown,
                "could not be parsed",
                conditional,
            ));
            return;
        }
        let tree = tree.expect("valid");
        let (targets, rename): (Vec<TableName>, Option<TableName>) = match &tree {
            Statement::Truncate { name } => (vec![name.table_name()], None),
            Statement::Drop(d) => {
                if !d.object_type.is_relation() {
                    self.record(AnalysedStatement::new(
                        index,
                        line,
                        kind,
                        Disposition::Ignored,
                        "definition change outside tables",
                        conditional,
                    ));
                    return;
                }
                (vec![d.name.table_name()], None)
            }
            Statement::AlterTable(a) => {
                let rename = a.actions.iter().find_map(|action| match action {
                    AlterAction::RenameTo(to) => Some(to.table_name()),
                    _ => None,
                });
                (vec![a.name.table_name()], rename)
            }
            _ => unreachable!("checked above"),
        };
        if targets.iter().any(|t| t.name.is_empty()) {
            self.record(AnalysedStatement::new(
                index,
                line,
                kind,
                Disposition::Unknown,
                "target could not be read",
                conditional,
            ));
            return;
        }
        let s = self.record(AnalysedStatement::new(
            index,
            line,
            kind,
            Disposition::Kept,
            "table definition or rows changed",
            conditional,
        ));
        self.stmt(s).complete = true; // no output column values are assigned
        for target in targets {
            let lower = target.name.to_lowercase();
            if is_temp(&target) && self.temps.contains_key(&lower) {
                if kind == "drop" && !conditional {
                    self.temps.shift_remove(&lower);
                }
                if let Statement::AlterTable(alter) = &tree {
                    self.alter_temp(&lower, &alter.actions, s);
                }
                continue;
            }
            let mut sources = Tables::new();
            let mut destination = target.clone();
            if let Some(to) = &rename {
                sources.insert(table_key(&target), target.clone());
                for (k, v) in &sources {
                    self.a.reads.insert(k.clone(), v.clone());
                    self.stmt(s).reads.insert(k.clone(), v.clone());
                }
                destination = to.clone();
                if destination.dataset.is_none() {
                    destination.dataset = target.dataset.clone();
                }
                if destination.project.is_none() {
                    destination.project = target.project.clone();
                }
            }
            self.write(&destination, &sources, kind, conditional);
        }
    }

    /// The statement as a tree, with defaults qualified and table functions expanded.
    fn parse(&mut self, text: &str) -> Option<Statement> {
        let mut tree = parse_one(text)?;
        if !self.default_dataset.is_empty() || !self.default_project.is_empty() {
            self.qualify_defaults(&mut tree, text);
        }
        if !self.functions.is_empty() {
            self.expand_functions(&mut tree);
        }
        Some(tree)
    }

    fn qualify_defaults(&self, tree: &mut Statement, text: &str) {
        static TEMP: OnceLock<Regex> = OnceLock::new();
        let temp_re = TEMP.get_or_init(|| {
            Regex::new(r"(?i)^\s*CREATE\s+(OR\s+REPLACE\s+)?TEMP(ORARY)?\b").expect("valid regex")
        });
        let dataset = self.default_dataset.clone();
        let project = self.default_project.clone();
        let temps: HashSet<String> = self.temps.keys().cloned().collect();
        let qualify = |name: &mut ObjectName, is_cte: bool| {
            let table = name.table_name();
            if table.name.is_empty() || table.project.is_some() {
                return;
            }
            let mut parts = name.parts();
            if table.dataset.is_none() {
                if is_cte || temps.contains(&table.name.to_lowercase()) || dataset.is_empty() {
                    return;
                }
                parts.insert(0, dataset.clone());
            } else if table
                .dataset
                .as_deref()
                .is_some_and(|d| d.eq_ignore_ascii_case("_session"))
            {
                return;
            }
            if !project.is_empty() {
                parts.insert(0, project.clone());
            }
            *name = ObjectName(parts.into_iter().map(Ident::new).collect());
        };
        tree.visit_table_names_mut(qualify);
        // written targets
        let is_temp_create = temp_re.is_match(text);
        match tree {
            Statement::CreateTable(c) if !is_temp_create => qualify(&mut c.name, false),
            Statement::CreateView(c) => qualify(&mut c.name, false),
            Statement::Insert(i) => qualify(&mut i.table, false),
            Statement::Update(u) => qualify(&mut u.table, false),
            Statement::Delete(d) => qualify(&mut d.table, false),
            Statement::Merge(m) => qualify(&mut m.target, false),
            Statement::Drop(d) if d.object_type.is_relation() => qualify(&mut d.name, false),
            _ => {}
        }
    }

    fn expand_functions(&mut self, tree: &mut Statement) {
        let functions = self.functions.clone();
        let mut counter = self.tvf_counter;
        tree.visit_tables_mut(&mut |factor, _| {
            let TableFactor::TableFunction { function, alias } = factor else {
                return;
            };
            let name = norm(&function.name.dotted());
            let short = name.rsplit('.').next().unwrap_or(&name).to_string();
            let Some(definition) = functions.get(&name).or_else(|| functions.get(&short)) else {
                return;
            };
            if let Some(query) = inline_table_function(definition, function, &mut counter) {
                *factor = TableFactor::Derived {
                    subquery: Box::new(query),
                    alias: alias.clone(),
                    sample: None,
                };
            }
        });
        self.tvf_counter = counter;
    }

    /// A copy of `tree` reading each temporary table under the name of its current version.
    fn rewritten(&self, tree: &Statement, temps: &[usize]) -> Statement {
        let mut copy = tree.clone();
        if temps.is_empty() {
            return copy;
        }
        let by_name: IndexMap<String, &Temp> = temps
            .iter()
            .map(|&id| (self.arena[id].name.to_lowercase(), &self.arena[id]))
            .collect();
        let renamed = |table: &TableName| {
            is_temp(table)
                && by_name
                    .get(&table.name.to_lowercase())
                    .is_some_and(|v| v.alias != table.name || table.dataset.is_some())
        };
        // a version read under another name keeps the name the statement gives it (`a.amount`
        // reads `a`, now `a__v2`)
        copy.visit_tables_mut(&mut |factor, is_cte| {
            if let (false, TableFactor::Table { name, alias, .. }) = (is_cte, factor) {
                let table = name.table_name();
                if alias.is_none() && renamed(&table) {
                    *alias = Some(Ident::new(table.name.clone()));
                }
            }
        });
        copy.visit_table_names_mut(|name, is_cte| {
            if is_cte {
                return;
            }
            let table = name.table_name();
            if !is_temp(&table) {
                return;
            }
            if let Some(version) = by_name
                .get(&table.name.to_lowercase())
                .filter(|v| v.alias != table.name || table.dataset.is_some())
            {
                *name = ObjectName(vec![Ident::new(version.alias.clone())]);
            }
        });
        copy
    }

    fn degrade(&mut self, statement: usize, text: &str) {
        self.stmt(statement).error = parse_error_line(text);
        let (reads, writes) = token_reads(text);
        if reads.is_empty() && writes.is_empty() {
            return;
        }
        self.stmt(statement).degraded = true;
        let mut sources = Tables::new();
        for table in reads {
            if is_temp(&table) {
                if let Some(&id) = self.temps.get(&table.name.to_lowercase()) {
                    sources.extend(self.arena[id].sources.clone());
                    continue;
                }
            }
            sources.insert(table_key(&table), table);
        }
        for (k, v) in &sources {
            self.a.reads.entry(k.clone()).or_insert_with(|| v.clone());
        }
        self.stmt(statement).reads.extend(sources.clone());
        let conditional = self.a.statements[statement].conditional;
        for table in writes {
            if is_temp(&table) {
                continue;
            }
            let key = table_key(&table);
            let feeding: Tables = sources
                .iter()
                .filter(|(k, _)| **k != key)
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            self.write(&table, &feeding, "opaque", conditional);
        }
    }

    fn query_statement(&mut self, text: &str, line: usize, conditional: bool, top_level: bool) {
        let index = self.a.statements.len();
        let tree = self.parse(text);
        let query = tree.as_ref().and_then(query_of);
        match (tree, query) {
            (Some(tree), Some(query)) if matches!(tree, Statement::Query(_)) => {
                let s = self.record(AnalysedStatement::new(
                    index,
                    line,
                    "select",
                    Disposition::Kept,
                    "",
                    conditional,
                ));
                self.after_query(s, &tree, query, None, conditional, top_level);
            }
            _ => {
                let s = self.record(AnalysedStatement::new(
                    index,
                    line,
                    "select",
                    Disposition::Unknown,
                    "could not be parsed",
                    conditional,
                ));
                self.degrade(s, text);
            }
        }
    }

    fn after_query(
        &mut self,
        statement: usize,
        tree: &Statement,
        query: Query,
        target: Option<TableName>,
        conditional: bool,
        top_level: bool,
    ) -> (Tables, Vec<usize>) {
        let (sources, temps, _late) = self.reads_of(tree);
        let via = self.variable_sources(tree);
        for (k, v) in &sources {
            self.a.reads.entry(k.clone()).or_insert_with(|| v.clone());
        }
        self.stmt(statement).reads.extend(sources.clone());
        for (k, v) in &via {
            if !sources.contains_key(k) {
                self.a
                    .variable_reads
                    .entry(k.clone())
                    .or_insert_with(|| v.clone());
            }
            self.a
                .side_reads
                .entry(k.clone())
                .or_insert_with(|| v.clone());
        }
        let mut merged = sources;
        merged.extend(via);
        let node = self.rewritten(tree, &temps);
        let out_query = query_of(&node).unwrap_or(query);
        let top = top_level && self.nested.is_empty();
        self.a.outputs.push(Output {
            statement,
            node,
            query: out_query,
            temps: temps.clone(),
            target,
            conditional,
            top_level: top,
        });
        (merged, temps)
    }

    fn create_statement(
        &mut self,
        text: &str,
        line: usize,
        words: &[String],
        conditional: bool,
        top_level: bool,
    ) {
        static ROUTINE: OnceLock<Regex> = OnceLock::new();
        static RELATION: OnceLock<Regex> = OnceLock::new();
        let routine = ROUTINE.get_or_init(|| {
            Regex::new(r"^CREATE (OR REPLACE )?(TEMP |TEMPORARY )?(AGGREGATE )?(TABLE )?(FUNCTION|PROCEDURE)").expect("valid regex")
        });
        let relation = RELATION.get_or_init(|| {
            Regex::new(r"^CREATE (OR REPLACE )?(TEMP |TEMPORARY )?(EXTERNAL |MATERIALIZED |SNAPSHOT )?(TABLE|VIEW|MODEL)").expect("valid regex")
        });
        let index = self.a.statements.len();
        let head = words
            .iter()
            .take(6)
            .filter(|w| !w.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join(" ");
        if routine.is_match(&head) {
            let (body, table_params): (Option<Statement>, HashSet<String>) = match parse_one(text) {
                Some(Statement::CreateTableFunction(def)) => {
                    let params = def
                        .params
                        .iter()
                        .filter(|p| {
                            matches!(p.param_type, ParamType::Table(_) | ParamType::AnyTable)
                        })
                        .map(|p| p.name.value.to_lowercase())
                        .collect();
                    (Some(Statement::Query(def.query.clone())), params)
                }
                Some(Statement::CreateFunction(def)) => match &def.body {
                    FunctionBody::Expr(e) => (
                        Some(Statement::Query(Box::new(Query::from_select(Select::new(
                            vec![SelectItem::expr(e.clone(), None)],
                        ))))),
                        HashSet::new(),
                    ),
                    _ => (None, HashSet::new()),
                },
                _ => (None, HashSet::new()),
            };
            let found: Tables = match &body {
                Some(body) => self
                    .reads_of(body)
                    .0
                    .into_iter()
                    .filter(|(k, _)| !table_params.contains(k))
                    .collect(),
                None => Tables::new(),
            };
            if found.is_empty() {
                let s = self.record(AnalysedStatement::new(
                    index,
                    line,
                    "create_function",
                    Disposition::Ignored,
                    "defines a routine; read when called",
                    conditional,
                ));
                self.stmt(s).definition = true;
                return;
            }
            for (k, v) in &found {
                self.a.reads.entry(k.clone()).or_insert_with(|| v.clone());
                self.a
                    .definition_reads
                    .entry(k.clone())
                    .or_insert_with(|| v.clone());
                self.a
                    .side_reads
                    .entry(k.clone())
                    .or_insert_with(|| v.clone());
            }
            let name = routine_name(text);
            if !name.is_empty() {
                self.function_reads.insert(name, found);
            }
            let s = self.record(AnalysedStatement::new(
                index,
                line,
                "create_function",
                Disposition::Kept,
                "reads only: the tables its body reads when called",
                conditional,
            ));
            self.stmt(s).definition = true;
            return;
        }
        if !relation.is_match(&head) {
            self.record(AnalysedStatement::new(
                index,
                line,
                "ddl",
                Disposition::Ignored,
                "definition change, no data flow",
                conditional,
            ));
            return;
        }
        let tree = self.parse(text);
        let parsed: Option<CreateParts> = match &tree {
            Some(Statement::CreateTable(c)) => Some((
                c.name.table_name(),
                match (&c.query, c.copy.as_ref().map(|c| c.kind)) {
                    (None, Some(CopyKind::Copy)) => "copy",
                    (None, Some(CopyKind::Clone)) => "clone",
                    _ => "create_table",
                },
                c.temporary,
                c.columns.iter().map(|col| col.name.value.clone()).collect(),
                c.copy.clone(),
            )),
            Some(Statement::CreateView(c)) => {
                Some((c.name.table_name(), "create_view", false, Vec::new(), None))
            }
            _ => None,
        };
        let Some((target, mut kind, temporary, column_names, copy)) = parsed else {
            let kind = if words.iter().take(6).any(|w| w == "MODEL") {
                "create_model"
            } else {
                "create_table"
            };
            let s = self.record(AnalysedStatement::new(
                index,
                line,
                kind,
                Disposition::Unknown,
                "could not be parsed",
                conditional,
            ));
            self.degrade(s, text);
            return;
        };
        let tree = tree.expect("parsed");
        if target.name.is_empty() {
            let s = self.record(AnalysedStatement::new(
                index,
                line,
                "create_table",
                Disposition::Unknown,
                "could not be parsed",
                conditional,
            ));
            self.degrade(s, text);
            return;
        }
        if words.iter().take(6).any(|w| w == "VIEW") {
            kind = "create_view";
        }
        let temp = (temporary
            || words
                .iter()
                .take(6)
                .any(|w| w == "TEMP" || w == "TEMPORARY"))
            && is_temp(&target);
        let columns: Option<Vec<String>> = (!column_names.is_empty()).then_some(column_names);
        if let (false, "create_table", Some(names)) = (temp, kind, &columns) {
            self.a
                .declared_columns
                .push((target.clone(), names.clone()));
        }
        let query = query_of(&tree);
        if query.is_none() {
            if let Some(copy) = copy {
                // a `LIKE`: a copy or clone has a query (query_of)
                if copy.kind == CopyKind::Like && !temp && columns.is_none() {
                    self.a
                        .like_tables
                        .push((target.clone(), copy.source.table_name()));
                }
                let s = self.record(AnalysedStatement::new(
                    index,
                    line,
                    "like",
                    Disposition::Kept,
                    "",
                    conditional,
                ));
                let source_tree =
                    Statement::Query(Box::new(Query::from_body(SetExpr::From(vec![
                        TableWithJoins::table(copy.source.clone()),
                    ]))));
                let (sources, _, _) = self.reads_of(&source_tree);
                self.write_or_temp(
                    &target,
                    sources,
                    "clone",
                    conditional,
                    temp,
                    columns,
                    None,
                    s,
                );
                return;
            }
            let s = self.record(AnalysedStatement::new(
                index,
                line,
                kind,
                Disposition::Kept,
                "no source query",
                conditional,
            ));
            if temp {
                self.define_temp(&target, Tables::new(), None, columns, conditional, vec![s]);
            } else {
                self.write(&target, &Tables::new(), kind, conditional);
            }
            return;
        }
        let query = query.expect("query");
        let s = self.record(AnalysedStatement::new(
            index,
            line,
            kind,
            Disposition::Kept,
            "",
            conditional,
        ));
        let (sources, temps) = self.after_query(
            s,
            &tree,
            query,
            Some(target.clone()),
            conditional,
            top_level && !temp,
        );
        let output = self.a.outputs.len() - 1;
        let _ = temps;
        self.write_or_temp(
            &target,
            sources,
            kind,
            conditional,
            temp,
            columns,
            Some(output),
            s,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn write_or_temp(
        &mut self,
        target: &TableName,
        sources: Tables,
        kind: &str,
        conditional: bool,
        temp: bool,
        columns: Option<Vec<String>>,
        output: Option<usize>,
        statement: usize,
    ) {
        if temp {
            self.define_temp(
                target,
                sources,
                output,
                columns,
                conditional,
                vec![statement],
            );
            return;
        }
        for (k, v) in &sources {
            self.a.reads.entry(k.clone()).or_insert_with(|| v.clone());
        }
        if output.is_none() {
            self.stmt(statement).reads.extend(sources.clone());
        }
        self.write(target, &sources, kind, conditional);
    }

    fn write(&mut self, target: &TableName, sources: &Tables, kind: &str, conditional: bool) {
        let key = table_key(target);
        let mut merged = sources.clone();
        for (k, t) in self.guarded() {
            if k != key {
                merged.insert(k, t);
            }
        }
        self.a.writes.push(ScriptWrite {
            table: target.clone(),
            sources: merged.into_values().collect(),
            kind: kind.to_string(),
            conditional,
            via_variable: false,
        });
    }

    // -- temporary tables

    fn used_elsewhere(&self) -> HashSet<String> {
        self.used_names
            .iter()
            .filter(|n| !self.a.temp_names.contains(*n))
            .cloned()
            .collect()
    }

    fn define_temp(
        &mut self,
        target: &TableName,
        sources: Tables,
        output: Option<usize>,
        columns: Option<Vec<String>>,
        conditional: bool,
        statements: Vec<usize>,
    ) {
        let name = target.name.clone();
        let key = name.to_lowercase();
        self.a.temp_names.insert(key.clone());
        self.sequence += 1;
        let version = self.versions.get(&key).copied().unwrap_or(0) + 1;
        self.versions.insert(key.clone(), version);
        let alias = if version == 1 && !self.used_elsewhere().contains(&key) {
            name.clone()
        } else {
            format!("{name}__v{version}")
        };
        let mut all_sources = sources;
        all_sources.extend(self.guarded());
        let mut temp = Temp {
            name: name.clone(),
            alias,
            sources: all_sources,
            query: None,
            columns: None,
            deps: Vec::new(),
            opaque_reason: String::new(),
            sequence: self.sequence,
            statements,
            empty: false,
        };
        match output {
            Some(o) => {
                let out = self.a.outputs[o].clone();
                temp.deps = out.temps.clone();
                let query = match &columns {
                    Some(cols) => {
                        temp.columns = Some(cols.clone());
                        alias_to(&out.query, cols)
                    }
                    None => {
                        temp.columns = output_names(&out.query);
                        Some(out.query.clone())
                    }
                };
                if query.is_none() {
                    temp.opaque_reason =
                        "its columns do not line up with the declared ones".to_string();
                }
                temp.query = query;
            }
            None => {
                temp.columns = columns;
                temp.empty = true;
            }
        }
        if let Some(&previous) = self.temps.get(&key) {
            if conditional {
                let previous = self.arena[previous].clone();
                let mut merged = previous.sources.clone();
                merged.extend(temp.sources);
                temp.sources = merged;
                // defined on more than one path with the same columns: either definition's rows
                let either = either_definition(&previous, &temp);
                temp.empty = false;
                match either {
                    Some(query) => {
                        temp.query = Some(query);
                        temp.columns = previous.columns.clone();
                        for d in &previous.deps {
                            if !temp.deps.contains(d) {
                                temp.deps.push(*d);
                            }
                        }
                    }
                    None => {
                        temp.query = None;
                        temp.opaque_reason = "defined on more than one path".to_string();
                    }
                }
                let mut statements = previous.statements.clone();
                statements.extend(temp.statements);
                temp.statements = statements;
            }
        }
        self.arena.push(temp);
        self.temps.insert(key, self.arena.len() - 1);
    }

    /// `ALTER TABLE` of temporary table `key`: a new version with the columns as its `ADD
    /// COLUMN`, `DROP COLUMN` and `RENAME COLUMN` actions leave them, so later statements see
    /// them. An added column is `NULL` until a statement fills it. The new version selects from
    /// the previous one; one built empty (a column list only) stays empty. Other actions (`SET
    /// OPTIONS`, `ALTER COLUMN`) change no column.
    fn alter_temp(&mut self, key: &str, actions: &[AlterAction], statement: usize) {
        let changes_columns = actions.iter().any(|a| {
            matches!(
                a,
                AlterAction::AddColumn { .. }
                    | AlterAction::DropColumn { .. }
                    | AlterAction::RenameColumn { .. }
            )
        });
        if !changes_columns {
            return;
        }
        let previous_id = self.temps[key];
        let previous = self.arena[previous_id].clone();
        // (column, what it holds): an existing column by name, an added one as a typed NULL
        let mut known: Option<Vec<(String, Expr)>> = previous.columns.as_ref().map(|columns| {
            columns
                .iter()
                .map(|c| (c.clone(), Expr::Identifier(Ident::new(c.clone()))))
                .collect()
        });
        // without the column list: `* EXCEPT (dropped, renamed), renamed AS new, NULL AS added`
        let mut except: Vec<Ident> = Vec::new();
        let mut extra: Vec<(String, Expr)> = Vec::new();
        let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
        for action in actions {
            match action {
                AlterAction::AddColumn { column, .. } => {
                    let added = (
                        column.name.value.clone(),
                        Expr::Cast {
                            expr: Box::new(Expr::null()),
                            data_type: column.data_type.clone(),
                            safe: false,
                            format: None,
                            time_zone: None,
                        },
                    );
                    match &mut known {
                        // `ADD COLUMN IF NOT EXISTS` of a column it has: no change
                        Some(list) if list.iter().any(|(c, _)| same(c, &added.0)) => {}
                        Some(list) => list.push(added),
                        None => extra.push(added),
                    }
                }
                AlterAction::DropColumn { name, .. } => match &mut known {
                    Some(list) => list.retain(|(c, _)| !same(c, &name.value)),
                    None => {
                        let before = extra.len();
                        extra.retain(|(c, _)| !same(c, &name.value));
                        if extra.len() == before {
                            except.push(name.clone());
                        }
                    }
                },
                AlterAction::RenameColumn { from, to, .. } => match &mut known {
                    Some(list) => {
                        for (c, _) in list.iter_mut() {
                            if same(c, &from.value) {
                                *c = to.value.clone();
                            }
                        }
                    }
                    None => {
                        let moved = extra.iter_mut().find(|(c, _)| same(c, &from.value));
                        match moved {
                            Some((c, _)) => *c = to.value.clone(),
                            None => {
                                except.push(from.clone());
                                extra.push((
                                    to.value.clone(),
                                    Expr::Identifier(Ident::new(from.value.clone())),
                                ));
                            }
                        }
                    }
                },
                _ => {}
            }
        }
        self.sequence += 1;
        let version = self.versions.get(key).copied().unwrap_or(0) + 1;
        self.versions.insert(key.to_string(), version);
        let mut statements = previous.statements.clone();
        statements.push(statement);
        let columns = known
            .as_ref()
            .map(|list| list.iter().map(|(c, _)| c.clone()).collect::<Vec<_>>());
        let query = match (&previous.query, previous.empty) {
            (Some(_), false) => {
                let projection: Vec<SelectItem> = match &known {
                    Some(list) => list
                        .iter()
                        .map(|(c, e)| SelectItem::expr(e.clone(), Some(c)))
                        .collect(),
                    None => std::iter::once(SelectItem::Wildcard(WildcardOptions {
                        except,
                        replace: Vec::new(),
                    }))
                    .chain(
                        extra
                            .iter()
                            .map(|(c, e)| SelectItem::expr(e.clone(), Some(c))),
                    )
                    .collect(),
                };
                let mut select = Select::new(projection);
                select.from = vec![TableWithJoins {
                    relation: TableFactor::table(
                        ObjectName(vec![Ident::new(previous.alias.clone())]),
                        None,
                    ),
                    joins: Vec::new(),
                }];
                Some(Query::from_select(select))
            }
            _ => None,
        };
        let deps = if query.is_some() {
            vec![previous_id]
        } else {
            previous.deps.clone()
        };
        self.arena.push(Temp {
            name: previous.name.clone(),
            alias: format!("{}__v{version}", previous.name),
            sources: previous.sources.clone(),
            query,
            columns,
            deps,
            opaque_reason: previous.opaque_reason.clone(),
            sequence: self.sequence,
            statements,
            empty: previous.empty,
        });
        self.temps.insert(key.to_string(), self.arena.len() - 1);
    }

    fn temp_dml(
        &mut self,
        target: &TableName,
        kind: &str,
        output: Option<usize>,
        insert_columns: Option<Vec<String>>,
        sources: Tables,
        statement: usize,
    ) {
        let key = target.name.to_lowercase();
        let previous_id = self.temps[&key];
        let mut sources = sources;
        sources.extend(self.guarded());
        if kind == "delete" {
            // removes rows: the columns still come from the same query
            let previous = &mut self.arena[previous_id];
            for (k, t) in sources {
                previous.sources.entry(k).or_insert(t);
            }
            previous.statements.push(statement);
            return;
        }
        self.sequence += 1;
        let version = self.versions.get(&key).copied().unwrap_or(0) + 1;
        self.versions.insert(key.clone(), version);
        let previous = self.arena[previous_id].clone();
        let mut merged = previous.sources.clone();
        for (k, t) in sources {
            merged.entry(k).or_insert(t);
        }
        let mut statements = previous.statements.clone();
        statements.push(statement);
        let mut temp = Temp {
            name: previous.name.clone(),
            alias: format!("{}__v{version}", previous.name),
            sources: merged,
            query: previous.query.clone(),
            columns: previous.columns.clone(),
            deps: previous.deps.clone(),
            opaque_reason: previous.opaque_reason.clone(),
            sequence: self.sequence,
            statements,
            empty: previous.empty,
        };
        if let (true, Some(o), Some(columns), true) = (
            kind == "insert",
            output,
            temp.columns.clone(),
            temp.opaque_reason.is_empty(),
        ) {
            let out = self.a.outputs[o].clone();
            if let Some(arm) = arm(&out.query, &columns, insert_columns.as_deref()) {
                temp.query = if temp.empty || temp.query.is_none() {
                    Some(arm)
                } else {
                    union_all(vec![temp.query.clone().expect("query"), arm], false)
                };
                temp.empty = false;
                let mut deps = previous.deps.clone();
                for d in out.temps {
                    if !deps.contains(&d) {
                        deps.push(d);
                    }
                }
                temp.deps = deps;
                self.arena.push(temp);
                self.temps.insert(key, self.arena.len() - 1);
                return;
            }
        }
        temp.query = None;
        temp.empty = false;
        temp.opaque_reason = format!("changed by {kind} in a way it could not follow");
        self.arena.push(temp);
        self.temps.insert(key, self.arena.len() - 1);
    }

    fn dml_statement(&mut self, text: &str, line: usize, kind: &str, conditional: bool) {
        let index = self.a.statements.len();
        let tree = self.parse(text);
        let target = match (&tree, kind) {
            (Some(Statement::Insert(i)), "insert") => Some(i.table.table_name()),
            (Some(Statement::Merge(m)), "merge") => Some(m.target.table_name()),
            (Some(Statement::Update(u)), "update") => Some(u.table.table_name()),
            (Some(Statement::Delete(d)), "delete") => Some(d.table.table_name()),
            _ => None,
        };
        let Some(target) = target else {
            let s = self.record(AnalysedStatement::new(
                index,
                line,
                kind,
                Disposition::Unknown,
                "could not be parsed",
                conditional,
            ));
            self.degrade(s, text);
            return;
        };
        let tree = tree.expect("parsed");
        if target.name.is_empty() {
            self.record(AnalysedStatement::new(
                index,
                line,
                kind,
                Disposition::Unknown,
                "target could not be read",
                conditional,
            ));
            return;
        }
        let s = self.record(AnalysedStatement::new(
            index,
            line,
            kind,
            Disposition::Kept,
            "",
            conditional,
        ));
        let complete = kind == "delete" || matches!(&tree, Statement::Merge(m) if only_deletes(m));
        self.stmt(s).complete = complete;
        let into_temp = is_temp(&target) && self.temps.contains_key(&target.name.to_lowercase());
        let query = if kind == "insert" {
            query_of(&tree)
        } else {
            None
        };
        let mut output = None;
        let mut sources;
        if let Some(query) = query {
            let (merged, _) = self.after_query(
                s,
                &tree,
                query,
                Some(target.clone()),
                conditional,
                !into_temp,
            );
            output = Some(self.a.outputs.len() - 1);
            sources = merged;
        } else {
            let (direct, temps, _late) = self.reads_of(&tree);
            let via = self.variable_sources(&tree);
            for (k, v) in &direct {
                self.a.reads.entry(k.clone()).or_insert_with(|| v.clone());
            }
            self.stmt(s).reads.extend(direct.clone());
            for (k, v) in &via {
                if !direct.contains_key(k) {
                    self.a
                        .variable_reads
                        .entry(k.clone())
                        .or_insert_with(|| v.clone());
                }
                self.a
                    .side_reads
                    .entry(k.clone())
                    .or_insert_with(|| v.clone());
            }
            sources = direct;
            sources.extend(via);
            if (kind == "merge" || kind == "insert") && !into_temp {
                let node = self.rewritten(&tree, &temps);
                let built = match &node {
                    Statement::Merge(m) => merge_query(m),
                    Statement::Insert(i) => insert_values_query(i),
                    _ => None,
                };
                if let Some(built) = built {
                    let top = self.nested.is_empty();
                    self.a.outputs.push(Output {
                        statement: s,
                        node,
                        query: built,
                        temps,
                        target: Some(target.clone()),
                        conditional,
                        top_level: top,
                    });
                }
            }
        }
        if into_temp {
            let insert_columns = match &tree {
                Statement::Insert(i) if !i.columns.is_empty() => {
                    Some(i.columns.iter().map(|c| c.value.clone()).collect())
                }
                _ => None,
            };
            self.temp_dml(&target, kind, output, insert_columns, sources, s);
            return;
        }
        sources.shift_remove(&table_key(&target));
        self.write(&target, &sources, kind, conditional);
    }

    // -- variables

    fn declare_statement(&mut self, text: &str, line: usize, conditional: bool) {
        let toks = lex(text);
        let mut names = Vec::new();
        let mut j = 1;
        while j < toks.len()
            && matches!(toks[j].kind, TokKind::Word | TokKind::Punct)
            && !(toks[j].kind == TokKind::Word && toks[j].up() == "DEFAULT")
        {
            if toks[j].kind == TokKind::Word {
                names.push(toks[j].text.clone());
                j += 1;
                if j < toks.len() && toks[j].text == "," {
                    j += 1;
                    continue;
                }
                break;
            }
            j += 1;
        }
        let index = self.a.statements.len();
        let s = self.record(AnalysedStatement::new(
            index,
            line,
            "declare",
            Disposition::Ignored,
            "scalar variable",
            conditional,
        ));
        let default = toks
            .iter()
            .position(|t| t.kind == TokKind::Word && t.up() == "DEFAULT");
        let declared: String = toks
            .get(j..default.unwrap_or(toks.len()))
            .unwrap_or_default()
            .iter()
            .filter(|t| t.kind != TokKind::Semicolon)
            .map(|t| t.text.to_ascii_uppercase())
            .collect();
        match default {
            Some(d) => {
                let expression = toks
                    .get(d + 1)
                    .map(|t| text[t.start..].to_string())
                    .unwrap_or_default();
                let (sources, ok) = self.value_sources(&expression);
                if !ok {
                    self.set_unknown(s, "value could not be read");
                }
                let value = self.constant(&toks[d + 1..]);
                let declared = match &value {
                    Some(v) if declared.is_empty() => v.inferred_type().to_string(),
                    _ => declared,
                };
                self.declare_variables(&names, &sources, &declared, value);
            }
            // no DEFAULT: the value is NULL, which is never read as SQL text
            None => self.declare_variables(&names, &Tables::new(), &declared, None),
        }
    }

    /// The constant `tokens` stand for, reading script variables that hold one.
    fn constant(&self, tokens: &[Tok]) -> Option<Constant> {
        constant_of(tokens, &|name| {
            self.variables
                .get(&name.to_lowercase())
                .and_then(|v| v.value.clone())
        })
    }

    fn set_statement(&mut self, text: &str, line: usize, conditional: bool) {
        static RE: OnceLock<Regex> = OnceLock::new();
        let re = RE.get_or_init(|| {
            Regex::new(r"(?is)^\s*SET\s+(\([^)]*\)|[\w.@`]+)\s*=\s*(.*)$").expect("valid regex")
        });
        let index = self.a.statements.len();
        let s = self.record(AnalysedStatement::new(
            index,
            line,
            "set",
            Disposition::Ignored,
            "scalar variable",
            conditional,
        ));
        let Some(caps) = re.captures(text) else {
            return;
        };
        let target = caps[1].to_string();
        let expression = caps[2].to_string();
        let names: Vec<String> = if target.starts_with('(') {
            target
                .split(',')
                .map(|n| n.trim().trim_matches(['(', ')']).to_string())
                .collect()
        } else {
            vec![target.clone()]
        };
        let (sources, ok) = self.value_sources(&expression);
        if !ok {
            self.set_unknown(s, "value could not be read");
        }
        // only `SET name = constant` gives a value; a tuple or a field leaves it unknown
        let value = if names.len() == 1 && !target.contains('.') {
            self.constant(&lex(&expression))
        } else {
            None
        };
        for name in names {
            let name = name.split('.').next().unwrap_or("").trim().to_lowercase();
            if name.starts_with("@@") {
                self.set_system_variable(s, &name, &expression, conditional);
                continue;
            }
            self.assign(name.trim_matches('`'), &sources, value.clone(), conditional);
        }
    }

    fn set_system_variable(
        &mut self,
        statement: usize,
        name: &str,
        expression: &str,
        conditional: bool,
    ) {
        if name != "@@dataset_id" && name != "@@dataset_project_id" {
            return;
        }
        let toks = lex(expression);
        let value = if toks.len() == 1 && toks[0].kind == TokKind::String {
            string_value(&toks[0].text)
        } else {
            None
        };
        static NAME: OnceLock<Regex> = OnceLock::new();
        let name_re = NAME.get_or_init(|| Regex::new(r"^[\w\-]+$").expect("valid regex"));
        match value {
            Some(v) if !conditional && self.nested.is_empty() && name_re.is_match(&v) => {
                if name == "@@dataset_id" {
                    self.default_dataset = v;
                } else {
                    self.default_project = v;
                }
            }
            _ => self.set_unknown(
                statement,
                "changes the default dataset to a value that is not known here",
            ),
        }
    }

    // -- other statements

    fn export_statement(&mut self, text: &str, line: usize, conditional: bool) {
        static RE: OnceLock<Regex> = OnceLock::new();
        let re = RE.get_or_init(|| Regex::new(r"(?is)\bAS\b\s*(.*)$").expect("valid regex"));
        let index = self.a.statements.len();
        let tree = re.captures(text).and_then(|c| parse_one(&c[1]));
        let tree = tree.filter(|t| query_of(t).is_some());
        let Some(tree) = tree else {
            let s = self.record(AnalysedStatement::new(
                index,
                line,
                "export_data",
                Disposition::Unknown,
                "query could not be read",
                conditional,
            ));
            self.degrade(s, text);
            return;
        };
        let s = self.record(AnalysedStatement::new(
            index,
            line,
            "export_data",
            Disposition::Kept,
            "reads only: nothing is written to a table",
            conditional,
        ));
        let (sources, _, _) = self.reads_of(&tree);
        for (k, v) in &sources {
            self.a.reads.entry(k.clone()).or_insert_with(|| v.clone());
        }
        self.stmt(s).reads.extend(sources);
    }

    fn call_statement(&mut self, text: &str, line: usize, conditional: bool) {
        static RE: OnceLock<Regex> = OnceLock::new();
        let re = RE.get_or_init(|| {
            Regex::new(r"(?is)^\s*CALL\s+((?:`[^`]+`|[\w.\-]+)+)\s*\((.*)\)\s*$")
                .expect("valid regex")
        });
        let index = self.a.statements.len();
        let Some(caps) = re.captures(text) else {
            self.record(AnalysedStatement::new(
                index,
                line,
                "call",
                Disposition::Unknown,
                "could not be read",
                conditional,
            ));
            return;
        };
        let name = caps[1].replace('`', "");
        let Some(procedure) = self.known_procedure(&name) else {
            self.record(AnalysedStatement::new(
                index,
                line,
                "call",
                Disposition::Unknown,
                "procedure is not defined in the project",
                conditional,
            ));
            return;
        };
        if self.call_stack.contains(&norm(&procedure.name))
            || self.call_stack.len() >= MAX_PROCEDURE_DEPTH
        {
            self.record(AnalysedStatement::new(
                index,
                line,
                "call",
                Disposition::Unknown,
                "recursive or too deeply nested",
                conditional,
            ));
            return;
        }
        let s = self.record(AnalysedStatement::new(
            index,
            line,
            "call",
            Disposition::Kept,
            "expanded from its definition",
            conditional,
        ));
        let arguments = split_arguments(&caps[2]);
        let modes: Vec<String> = if procedure.modes.is_empty() {
            vec!["IN".to_string(); procedure.params.len()]
        } else {
            procedure.modes.clone()
        };
        // the body runs in its own scope; only OUT and INOUT parameters flow back
        let caller = self.variables.clone();
        // the body cannot read the caller's variables, so none of their values carry in
        for v in self.variables.values_mut() {
            v.value = None;
        }
        let caller_scopes = std::mem::replace(&mut self.scopes, vec![IndexMap::new()]);
        for (position, param) in procedure.params.iter().enumerate() {
            let mut sources = Tables::new();
            if position < arguments.len() && modes.get(position).map(String::as_str) != Some("OUT")
            {
                sources = self.value_sources(&arguments[position]).0;
            }
            sources.extend(self.guarded());
            self.variables.insert(
                param.to_lowercase(),
                Variable {
                    sources,
                    ..Variable::default()
                },
            );
        }
        self.call_stack.push(norm(&procedure.name));
        let inner_nested = if self.nested.is_empty() {
            "procedure".to_string()
        } else {
            self.nested.clone()
        };
        let previous_nested = std::mem::replace(&mut self.nested, inner_nested);
        let previous_anchor = self.anchor_line;
        if self.anchor_line == 0 {
            self.anchor_line = line;
        }
        let before_unknown = self.a.unknown().len();
        self.nodes_in_text(&procedure.body, &procedure.text, conditional);
        if self.a.unknown().len() > before_unknown {
            self.stmt(s).reason =
                "expanded from its definition; some of it could not be read".to_string();
        }
        let mut returned: Vec<(String, Tables)> = Vec::new();
        for (position, param) in procedure.params.iter().enumerate() {
            let mode = modes.get(position).map(String::as_str).unwrap_or("IN");
            if (mode == "OUT" || mode == "INOUT") && position < arguments.len() {
                let sources = self
                    .variables
                    .get(&param.to_lowercase())
                    .map(|v| v.sources.clone())
                    .unwrap_or_default();
                returned.push((arguments[position].clone(), sources));
            }
        }
        self.nested = previous_nested;
        self.anchor_line = previous_anchor;
        self.call_stack.pop();
        self.variables = caller;
        self.scopes = caller_scopes;
        static WORD: OnceLock<Regex> = OnceLock::new();
        let word = WORD.get_or_init(|| Regex::new(r"^\w+$").expect("valid regex"));
        for (argument, sources) in returned {
            let name = argument.trim().trim_matches('`').to_string();
            if word.is_match(&name) {
                self.assign(&name, &sources, None, conditional);
            } else {
                self.set_unknown(s, "an OUT argument is not a variable");
            }
        }
    }

    fn nodes_in_text(&mut self, nodes: &[ScriptNode], text: &str, conditional: bool) {
        let saved = std::mem::replace(&mut self.breaks, line_index(text));
        self.nodes(nodes, text, conditional, false);
        self.breaks = saved;
    }

    fn execute_statement(&mut self, text: &str, line: usize, conditional: bool) {
        let index = self.a.statements.len();
        let toks = lex(text);
        if toks.len() < 3 || toks[1].up() != "IMMEDIATE" {
            self.record(AnalysedStatement::new(
                index,
                line,
                "execute",
                Disposition::Unknown,
                "statement not recognised",
                conditional,
            ));
            return;
        }
        let mut body: Vec<Tok> = Vec::new();
        let mut starts: Vec<(String, usize, usize)> = Vec::new();
        let mut depth = 0i32;
        for t in &toks[2..] {
            if t.kind == TokKind::Punct && (t.text == "(" || t.text == "[") {
                depth += 1;
            } else if t.kind == TokKind::Punct && (t.text == ")" || t.text == "]") {
                depth -= 1;
            }
            if depth == 0 && t.kind == TokKind::Word && (t.up() == "INTO" || t.up() == "USING") {
                starts.push((t.up(), t.start, t.end));
            } else if starts.is_empty() {
                body.push(t.clone());
            }
        }
        let mut clauses: IndexMap<String, String> = IndexMap::new();
        for (i, (word, _start, end)) in starts.iter().enumerate() {
            let stop = starts.get(i + 1).map_or(text.len(), |n| n.1);
            clauses.insert(word.clone(), text[*end..stop].trim().to_string());
        }
        let literal = literal_text(&body);
        let from_variables = literal.is_none();
        let resolved = literal.or_else(|| match self.constant(&body) {
            Some(Constant::Str(text)) => Some(text),
            _ => None,
        });
        let Some(inner) = resolved else {
            for variable in split_arguments(clauses.get("INTO").map_or("", String::as_str)) {
                if !variable.is_empty() {
                    self.assign(variable.trim_matches('`'), &Tables::new(), None, true);
                    // what dynamic text puts in it is unknown
                }
            }
            self.record(AnalysedStatement::new(
                index,
                line,
                "execute_immediate",
                Disposition::Unknown,
                "dynamic SQL text",
                conditional,
            ));
            return;
        };
        if self.depth >= MAX_NESTED_SQL_DEPTH {
            self.record(AnalysedStatement::new(
                index,
                line,
                "execute_immediate",
                Disposition::Unknown,
                "nested too deeply to read",
                conditional,
            ));
            return;
        }
        let s = self.record(AnalysedStatement::new(
            index,
            line,
            "execute_immediate",
            Disposition::Kept,
            if from_variables {
                "text built from constant script values, read as a script"
            } else {
                "literal text, read as a script"
            },
            conditional,
        ));
        if self.nested.is_empty() {
            self.a.dynamic_sql.push(DynamicSql {
                statement: s,
                start: self.span.0,
                end: self.span.1,
                sql: inner.clone(),
                from_variables,
                binds: !clauses.is_empty(),
                bound_sql: match (clauses.get("USING"), clauses.contains_key("INTO")) {
                    (Some(using), false) => bind_parameters(&inner, &split_arguments(using)),
                    _ => None,
                },
            });
        }
        // USING binds values to the text's @name and ? parameters
        let mut parameters: IndexMap<String, Tables> = IndexMap::new();
        parameters.insert(String::new(), Tables::new());
        static NAMED: OnceLock<Regex> = OnceLock::new();
        let named_re = NAMED
            .get_or_init(|| Regex::new(r"(?is)^(.*?)\s+AS\s+`?(\w+)`?\s*$").expect("valid regex"));
        static WORD: OnceLock<Regex> = OnceLock::new();
        let word = WORD.get_or_init(|| Regex::new(r"^\w+$").expect("valid regex"));
        for argument in split_arguments(clauses.get("USING").map_or("", String::as_str)) {
            if argument.is_empty() {
                continue;
            }
            let (value, name) = match named_re.captures(&argument) {
                Some(c) => (c[1].to_string(), c[2].to_string()),
                None => (argument.clone(), String::new()),
            };
            let (sources, ok) = self.value_sources(&value);
            if !ok {
                self.set_unknown(s, "a USING value could not be read");
            }
            let key = if !name.is_empty() {
                name.to_lowercase()
            } else if word.is_match(value.trim()) {
                value.trim().to_lowercase()
            } else {
                String::new()
            };
            if !key.is_empty() {
                parameters.entry(key).or_default().extend(sources.clone());
            }
            parameters.entry(String::new()).or_default().extend(sources);
        }
        self.depth += 1;
        let inner_nested = if self.nested.is_empty() {
            "execute_immediate".to_string()
        } else {
            self.nested.clone()
        };
        let previous_nested = std::mem::replace(&mut self.nested, inner_nested);
        let previous_anchor = self.anchor_line;
        if self.anchor_line == 0 {
            self.anchor_line = line;
        }
        let previous_parameters = self.parameters.replace(parameters);
        let tree = script_tree(&inner);
        self.nodes_in_text(&tree, &inner, conditional);
        let mut into = Tables::new();
        if clauses.get("INTO").is_some_and(|c| !c.is_empty()) {
            let (sources, ok) = self.value_sources(&inner);
            if !ok {
                self.set_unknown(s, "the query read INTO variables could not be read");
            }
            into = sources;
        }
        self.nested = previous_nested;
        self.anchor_line = previous_anchor;
        self.parameters = previous_parameters;
        self.depth -= 1;
        for variable in split_arguments(clauses.get("INTO").map_or("", String::as_str)) {
            if !variable.is_empty() {
                self.assign(variable.trim_matches('`'), &into, None, conditional);
            }
        }
    }

    // -- output

    fn choose_final(&mut self) {
        self.pick_final();
        let untraced: Vec<Tables> = self
            .a
            .statements
            .iter()
            .filter(|s| !s.traced)
            .map(|s| s.reads.clone())
            .collect();
        for reads in untraced {
            for (k, v) in reads {
                self.a.side_reads.entry(k).or_insert(v);
            }
        }
    }

    fn pick_final(&mut self) {
        let candidates: Vec<usize> = (0..self.a.outputs.len())
            .filter(|&i| {
                let o = &self.a.outputs[i];
                o.top_level
                    && self
                        .a
                        .statements
                        .get(o.statement)
                        .is_some_and(|s| s.disposition == Disposition::Kept)
            })
            .collect();
        let unconditional: Vec<usize> = candidates
            .iter()
            .copied()
            .filter(|&i| !self.a.outputs[i].conditional)
            .collect();
        let Some(&final_index) = unconditional.last().or(candidates.last()) else {
            return;
        };
        self.a.final_output = Some(final_index);
        let statement = self.a.outputs[final_index].statement;
        self.a.statements[statement].traced = true;
        let mut needed: Vec<usize> = Vec::new();
        fn collect(id: usize, arena: &[Temp], needed: &mut Vec<usize>) {
            if needed.contains(&id) {
                return;
            }
            for &dep in &arena[id].deps {
                collect(dep, arena, needed);
            }
            needed.push(id);
        }
        for &id in &self.a.outputs[final_index].temps.clone() {
            collect(id, &self.arena, &mut needed);
        }
        needed.sort_by_key(|&id| self.arena[id].sequence);
        let mut ctes = Vec::new();
        for id in needed {
            let temp = &self.arena[id];
            match &temp.query {
                None => {
                    let reason = if temp.opaque_reason.is_empty() {
                        "no query".to_string()
                    } else {
                        temp.opaque_reason.clone()
                    };
                    self.a
                        .opaque_temps
                        .insert(temp.alias.to_lowercase(), reason);
                }
                Some(query) => {
                    ctes.push((temp.alias.clone(), query.clone()));
                    for &s in &temp.statements {
                        if let Some(st) = self.a.statements.get_mut(s) {
                            st.traced = true;
                        }
                    }
                }
            }
        }
        self.a.ctes = ctes;
    }
}

/// The function's query for one call: table arguments become CTEs the body reads, scalar
/// arguments replace the parameters. `None` when the arguments do not fit.
fn inline_table_function(
    definition: &TableFunction,
    call: &Function,
    counter: &mut usize,
) -> Option<Query> {
    let mut body = definition.body.clone();
    let mut bound: IndexMap<String, FunctionArg> = IndexMap::new();
    let mut position = 0;
    for argument in &call.args {
        match argument {
            FunctionArg::Expr(Expr::NamedArg { name, value }) => {
                bound.insert(
                    name.value.to_lowercase(),
                    FunctionArg::Expr((**value).clone()),
                );
            }
            other => {
                let (name, _, _) = definition.params.get(position)?;
                bound.insert(name.to_lowercase(), other.clone());
                position += 1;
            }
        }
    }
    let declared: HashSet<String> = definition
        .params
        .iter()
        .filter(|(_, is_table, _)| *is_table)
        .flat_map(|(_, _, cols)| cols.iter().map(|c| c.to_lowercase()))
        .collect();
    let mut ctes = Vec::new();
    for (name, is_table, _) in &definition.params {
        let argument = bound.get(&name.to_lowercase())?.clone();
        if *is_table {
            let source: Query = match argument {
                FunctionArg::Table(table) => Query::from_body(SetExpr::Select(Box::new(Select {
                    from: vec![TableWithJoins::table(table)],
                    ..Select::new(vec![SelectItem::Wildcard(WildcardOptions::default())])
                }))),
                FunctionArg::Expr(Expr::Subquery(q)) => *q,
                FunctionArg::Expr(Expr::Identifier(ident)) => {
                    Query::from_body(SetExpr::Select(Box::new(Select {
                        from: vec![TableWithJoins::table(ObjectName(vec![ident]))],
                        ..Select::new(vec![SelectItem::Wildcard(WildcardOptions::default())])
                    })))
                }
                _ => return None,
            };
            *counter += 1;
            let alias = format!("__tvf_{counter}_{name}");
            body.visit_tables_mut(&mut |factor, is_cte| {
                if is_cte {
                    return;
                }
                if let TableFactor::Table {
                    name: table,
                    alias: table_alias,
                    ..
                } = factor
                {
                    let t = table.table_name();
                    if t.dataset.is_none()
                        && t.project.is_none()
                        && t.name.eq_ignore_ascii_case(name)
                    {
                        *table = ObjectName(vec![Ident::new(alias.clone())]);
                        if table_alias.is_none() {
                            *table_alias = Some(Ident::new(name.clone())); // `t.k` in the body still resolves
                        }
                    }
                }
            });
            ctes.push(Cte {
                name: Ident::new(alias),
                query: Box::new(source),
            });
        } else if !declared.contains(&name.to_lowercase()) {
            let FunctionArg::Expr(value) = argument else {
                return None;
            };
            let replacement = match value {
                Expr::Literal(_) | Expr::Identifier(_) | Expr::CompoundIdentifier(_) => value,
                other => Expr::Nested(Box::new(other)),
            };
            walk_query_exprs_mut(&mut body, &mut |e| {
                if let Expr::Identifier(ident) = e {
                    if ident.value.eq_ignore_ascii_case(name) {
                        *e = replacement.clone();
                    }
                }
            });
        }
    }
    if !ctes.is_empty() {
        match &mut body.with {
            Some(with) => {
                ctes.append(&mut with.ctes);
                with.ctes = ctes;
            }
            None => {
                body.with = Some(With {
                    recursive: false,
                    ctes,
                })
            }
        }
    }
    Some(body)
}

/// Split `text` and follow what each statement reads and writes. Never fails.
pub fn analyse_script(text: &str) -> ScriptAnalysis {
    analyse_script_with(text, &IndexMap::new(), &IndexMap::new())
}

/// [`analyse_script`] with procedures and table functions defined elsewhere in the project.
pub fn analyse_script_with(
    text: &str,
    procedures: &IndexMap<String, Procedure>,
    functions: &IndexMap<String, TableFunction>,
) -> ScriptAnalysis {
    let mut run = Run::new(
        ScriptAnalysis::new(text),
        procedures.clone(),
        functions.clone(),
    );
    run.run(text);
    run.a
}

// ------------------------------------------------------------------------ jobs

/// A table in a script's hidden dataset (`_script...`, `_session`, anonymous results).
pub fn is_temporary_reference(reference: &serde_json::Value) -> bool {
    let (_, dataset, table) = reference_parts(reference);
    (!dataset.is_empty() && dataset.starts_with('_')) || (dataset.is_empty() && !table.is_empty())
}

fn reference_parts(reference: &serde_json::Value) -> (String, String, String) {
    if let Some(map) = reference.as_object() {
        let get = |keys: &[&str]| -> String {
            keys.iter()
                .find_map(|k| {
                    map.get(*k)
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or("")
                .to_string()
        };
        return (
            get(&["projectId", "project_id", "project"]),
            get(&["datasetId", "dataset_id", "dataset"]),
            get(&["tableId", "table_id", "table"]),
        );
    }
    let text = reference
        .as_str()
        .map(str::to_string)
        .unwrap_or_default()
        .replace('`', "");
    let mut parts: Vec<String> = text
        .split('.')
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect();
    while parts.len() < 3 {
        parts.insert(0, String::new());
    }
    let n = parts.len();
    (
        parts[n - 3].clone(),
        parts[n - 2].clone(),
        parts[n - 1].clone(),
    )
}

fn reference_key(reference: &serde_json::Value) -> String {
    let (p, d, t) = reference_parts(reference);
    format!("{p}.{d}.{t}")
}

/// Job-history records with script jobs reduced to the real tables they read and wrote.
///
/// Statements of a BigQuery script write temporary tables later statements read; a record that
/// reads or writes one is replaced by what the temporary table was built from. A script's parent
/// job with children is dropped; a script job with query text but no children is read with
/// [`analyse_script`]. Returns `(records, summary)` with counts only.
pub fn expand_script_jobs(
    records: &[serde_json::Value],
) -> (Vec<serde_json::Value>, serde_json::Value) {
    use serde_json::{json, Value};
    let rows: Vec<serde_json::Map<String, Value>> = records
        .iter()
        .filter_map(|r| r.as_object().cloned())
        .collect();
    let mut summary: IndexMap<&str, usize> = [
        ("scripts", 0),
        ("child_jobs", 0),
        ("temporary_tables_followed", 0),
        ("parents_dropped", 0),
        ("scripts_read_from_text", 0),
        ("records_added", 0),
        ("unreadable_scripts", 0),
    ]
    .into_iter()
    .collect();
    let mut by_parent: IndexMap<String, Vec<usize>> = IndexMap::new();
    for (index, row) in rows.iter().enumerate() {
        if let Some(parent) = row
            .get("parent_job_id")
            .and_then(|p| p.as_str())
            .filter(|p| !p.is_empty())
        {
            by_parent.entry(parent.to_string()).or_default().push(index);
        }
    }
    let mut drop: HashSet<usize> = HashSet::new();
    let mut out: IndexMap<usize, serde_json::Map<String, Value>> = IndexMap::new();
    for indices in by_parent.values() {
        *summary.get_mut("scripts").expect("key") += 1;
        *summary.get_mut("child_jobs").expect("key") += indices.len();
        let mut ordered = indices.clone();
        ordered.sort_by_key(|&i| {
            (
                rows[i]
                    .get("creation_time")
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
                i,
            )
        });
        let mut built: IndexMap<String, IndexSet<String>> = IndexMap::new();
        for i in ordered {
            let mut row = rows[i].clone();
            let refs = row
                .get("referenced_tables")
                .or_else(|| row.get("references"))
                .cloned()
                .unwrap_or(Value::Null);
            let refs: Vec<Value> = match refs {
                Value::Array(items) => items,
                Value::Null => Vec::new(),
                other => vec![other],
            };
            let mut expanded: Vec<Value> = Vec::new();
            let mut seen: HashSet<String> = HashSet::new();
            for reference in refs {
                let key = reference_key(&reference);
                if is_temporary_reference(&reference) {
                    let mut sources: Vec<&String> = built
                        .get(&key)
                        .map(|s| s.iter().collect())
                        .unwrap_or_default();
                    sources.sort();
                    for source in sources {
                        if seen.insert(source.clone()) {
                            expanded.push(Value::String(source.clone()));
                        }
                    }
                } else if seen.insert(key) {
                    expanded.push(reference);
                }
            }
            let destination = row
                .get("destination")
                .or_else(|| row.get("destination_table"))
                .cloned();
            if let Some(dest) = destination.filter(|d| !d.is_null() && is_temporary_reference(d)) {
                let entry = built.entry(reference_key(&dest)).or_default();
                for r in &expanded {
                    entry.insert(reference_key(r));
                }
                drop.insert(i);
                *summary.get_mut("temporary_tables_followed").expect("key") += 1;
                continue;
            }
            row.insert("referenced_tables".into(), Value::Array(expanded));
            row.remove("references");
            out.insert(i, row);
        }
    }
    let mut result = Vec::new();
    let dml = ["MERGE", "INSERT", "UPDATE", "DELETE"];
    for (index, original) in rows.iter().enumerate() {
        if drop.contains(&index) {
            continue;
        }
        let job_id = original
            .get("job_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let statement_type = original
            .get("statement_type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_uppercase();
        if !job_id.is_empty() && by_parent.contains_key(&job_id) && statement_type == "SCRIPT" {
            *summary.get_mut("parents_dropped").expect("key") += 1;
            continue;
        }
        let row = out.get(&index).cloned().unwrap_or_else(|| original.clone());
        let text = row
            .get("query")
            .or_else(|| row.get("query_text"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let nonempty = |v: Option<&Value>| {
            v.is_some_and(|v| {
                !(v.is_null() || v.as_array().is_some_and(Vec::is_empty) || v.as_str() == Some(""))
            })
        };
        let has_edges = (nonempty(row.get("referenced_tables")) || nonempty(row.get("references")))
            && (nonempty(row.get("destination")) || nonempty(row.get("destination_table")));
        let readable = text.is_some()
            && !has_edges
            && !nonempty(row.get("parent_job_id"))
            && (statement_type == "SCRIPT" || dml.contains(&statement_type.as_str()))
            && !row
                .get("query_truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            && !by_parent.contains_key(&job_id);
        if !readable {
            result.push(Value::Object(row));
            continue;
        }
        let analysis = analyse_script(text.as_deref().unwrap_or(""));
        let writes: Vec<&ScriptWrite> = analysis
            .writes
            .iter()
            .filter(|w| !w.table.name.is_empty())
            .collect();
        if dml.contains(&statement_type.as_str()) {
            *summary.entry("dml_read_from_text").or_insert(0) += 1;
            if writes.len() != 1 {
                *summary.get_mut("unreadable_scripts").expect("key") += 1;
                result.push(Value::Object(row));
                continue;
            }
            let mut added = row.clone();
            let dest = writes[0].table.dotted();
            added.insert("destination".into(), dest.clone().into());
            added.insert("destination_table".into(), dest.into());
            added.insert(
                "referenced_tables".into(),
                Value::Array(
                    writes[0]
                        .sources
                        .iter()
                        .map(|t| Value::String(t.dotted()))
                        .collect(),
                ),
            );
            result.push(Value::Object(added));
            *summary.get_mut("records_added").expect("key") += 1;
            continue;
        }
        *summary.get_mut("scripts_read_from_text").expect("key") += 1;
        if writes.is_empty() {
            *summary.get_mut("unreadable_scripts").expect("key") += 1;
            result.push(Value::Object(row));
            continue;
        }
        for (number, write) in writes.iter().enumerate() {
            let mut added = row.clone();
            let id = if job_id.is_empty() {
                format!("script#{}", number + 1)
            } else {
                format!("{job_id}#{}", number + 1)
            };
            added.insert("job_id".into(), id.into());
            added.insert("destination".into(), write.table.dotted().into());
            added.insert("destination_table".into(), write.table.dotted().into());
            added.insert(
                "referenced_tables".into(),
                Value::Array(
                    write
                        .sources
                        .iter()
                        .map(|t| Value::String(t.dotted()))
                        .collect(),
                ),
            );
            added.insert("statement_type".into(), "SCRIPT".into());
            result.push(Value::Object(added));
            *summary.get_mut("records_added").expect("key") += 1;
        }
    }
    let summary = json!(summary
        .into_iter()
        .collect::<std::collections::BTreeMap<_, _>>());
    (result, summary)
}

/// The compact SQL of an analysis's final query with its temporary tables spliced in.
pub fn final_sql(analysis: &ScriptAnalysis) -> Option<String> {
    analysis
        .final_query_with_temps()
        .map(|q| to_sql_compact(&Statement::Query(Box::new(q))))
}

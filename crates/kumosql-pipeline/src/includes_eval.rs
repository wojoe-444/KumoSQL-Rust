//! A safe-subset static evaluator for the JavaScript helpers of `includes/*.js`.
//!
//! A SQLX body may call a helper (`${calendar.fiscalWeekStart("order_date")}`) or read a constant
//! (`${constants.FACT_DATASET}`). Without a compiled graph the loader would mask such an
//! expression. This module evaluates it instead, when every step stays inside a tiny subset:
//!
//! * literals (strings, template literals, numbers, booleans, `null`), array and object literals,
//!   `const` / `let` bindings (including flat object destructuring), `if` / `else if` / `else`
//!   branches, local `let` updates, property lookups (`a.b`, `a["b"]`, `a[0]`);
//! * pure functions (`function f(a) { return ... }`, arrow functions) that return an expression
//!   built from `+`, `-`, `*`, `/`, `%`, comparisons, `&&`, `||`, `!`, `?:`, template literals,
//!   calls of other such functions and a few pure methods (`toUpperCase`, `toLowerCase`, `trim`,
//!   `join`, `map`, `replace`, `replaceAll`, `.length`), and the global conversions `Number(x)`
//!   and `String(x)` of text, numbers, booleans, `null` and `undefined`;
//! * `replace` and `replaceAll` with a text or a regular expression, when the expression means the
//!   same in Rust (see `js_regex`), with `$&`, `$1` and `$$` read as JavaScript reads them;
//! * `push` of a text, number, boolean, `null` or `undefined` onto an array the helper's module
//!   writes as a literal inside a function. A module is loaded once and shared by every action, so
//!   one that pushes onto anything else makes `push`, and every module array and object, refused;
//! * `ref` handed to a helper: each call is resolved and recorded as a read of the action;
//! * `throw` statements (a guard such as `if (!name) { throw new Error("...") }`): a `throw` that
//!   is not reached changes nothing; one that is reached fails the evaluation with
//!   [`HelperReasonKind::Throws`] (at the top level of a module, the whole module);
//! * `module.exports = {...}`, `exports.name = ...`.
//!
//! Strings with escaped quotes, comments and regular expression literals are lexed as JavaScript
//! reads them, so a quote inside `/"/g` does not desynchronize the rest of the file.
//!
//! Nothing here runs code: the source is tokenised and parsed into a small tree that is
//! interpreted with a step limit and a call-depth limit. There is no JavaScript engine, no
//! `require`, no global (`Date`, `Math`, `dataform`, ...), no assignment, no loop and no `new`.
//! Whatever falls outside the subset gives a [`HelperFailure`] naming the file, the function and a
//! typed [`HelperReasonKind`]; the caller leaves the expression masked and reports it.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use indexmap::IndexMap;
use kumosql_sql::js::{regex_end, skip_js_braces, skip_js_string};

use crate::js_regex::{is_js_space, replace_text, JsRegex};

/// Steps one evaluation may take.
const FUEL: usize = 20_000;
/// Nested calls one evaluation may make.
const MAX_DEPTH: usize = 24;
/// Characters one result may have.
const MAX_RESULT: usize = 64 * 1024;
/// Nested expressions (parentheses, brackets, unary operators, template interpolations) the parser
/// accepts. Deeper input is refused instead of overflowing the stack.
const MAX_PARSE_DEPTH: usize = 128;

/// Why a helper was not evaluated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HelperReasonKind {
    /// Syntax outside the subset (a loop, `new`, a spread, a regular expression, ...).
    UnsupportedSyntax,
    /// A name that no binding of the module defines (a global such as `Date` or `dataform`).
    UnknownIdentifier,
    /// A call of something that is not a pure function of the module or a listed method.
    UnsupportedCall,
    /// An argument of the interpolation is not a literal the evaluator can read.
    NonLiteralArgument,
    /// The value is missing (`undefined`) or is not text, a number or a boolean.
    NonScalarResult,
    /// The step, depth or size limit was reached.
    LimitExceeded,
    /// The module has no such export.
    NotExported,
    /// The helper reaches a `throw` statement for these arguments (or the module throws while it
    /// loads), so Dataform would fail to compile the expression.
    Throws,
}

impl HelperReasonKind {
    /// The stable code of the reason.
    pub fn code(self) -> &'static str {
        match self {
            Self::UnsupportedSyntax => "unsupported_syntax",
            Self::UnknownIdentifier => "unknown_identifier",
            Self::UnsupportedCall => "unsupported_call",
            Self::NonLiteralArgument => "non_literal_argument",
            Self::NonScalarResult => "non_scalar_result",
            Self::LimitExceeded => "limit_exceeded",
            Self::NotExported => "not_exported",
            Self::Throws => "throws",
        }
    }
}

impl fmt::Display for HelperReasonKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// An expression the evaluator could not evaluate: where, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperFailure {
    /// The project-relative file of the helper (`includes/calendar.js`).
    pub file: String,
    /// The function (or constant) that was not evaluated.
    pub function: String,
    pub kind: HelperReasonKind,
    /// A short description of the construct (never source text beyond a name or keyword).
    pub detail: String,
}

impl fmt::Display for HelperFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: {} was not evaluated ({}: {}); the expression stays masked",
            self.file, self.function, self.kind, self.detail
        )
    }
}

// ------------------------------------------------------------------------ tokens

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Tok {
    Ident(String),
    Num(f64),
    Str(String),
    /// Literal text and the source of each `${...}` part, in order.
    Template(Vec<TemplatePiece>),
    Punct(&'static str),
    /// A regular expression literal (`/"/g`), its source and flags: one token, so the quotes
    /// inside it do not start a string.
    Regex(String, String),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TemplatePiece {
    Text(String),
    Code(String),
}

#[derive(Debug, Clone)]
struct Fail {
    kind: HelperReasonKind,
    detail: String,
    site: Option<(String, String)>,
}

impl Fail {
    fn new(kind: HelperReasonKind, detail: impl Into<String>) -> Self {
        Fail {
            kind,
            detail: detail.into(),
            site: None,
        }
    }
    fn syntax(detail: impl Into<String>) -> Self {
        Fail::new(HelperReasonKind::UnsupportedSyntax, detail)
    }
}

type Res<T> = Result<T, Fail>;

const PUNCT: &[&str] = &[
    "===", "!==", "...", "=>", "==", "!=", "<=", ">=", "&&", "||", "?.", "??", "++", "--", "+=",
    "-=", "(", ")", "{", "}", "[", "]", ",", ";", ":", ".", "?", "+", "-", "*", "/", "%", "<", ">",
    "!", "=", "&", "|", "^", "~",
];

fn decode_escape(chars: &mut std::str::Chars<'_>, out: &mut String) -> Res<()> {
    match chars.next() {
        Some('n') => out.push('\n'),
        Some('t') => out.push('\t'),
        Some('r') => out.push('\r'),
        Some('b') => out.push('\u{0008}'),
        Some('f') => out.push('\u{000c}'),
        Some('v') => out.push('\u{000b}'),
        // `\01` and `\1` are legacy octal escapes
        Some('0') if !chars.as_str().starts_with(|c: char| c.is_ascii_digit()) => out.push('\0'),
        Some('0'..='7') => return Err(Fail::syntax("octal escape")),
        // Line continuation: a backslash before a line terminator yields no characters.
        Some('\n' | '\u{2028}' | '\u{2029}') => {}
        Some('\r') => {
            if chars.as_str().starts_with('\n') {
                chars.next();
            }
        }
        Some('u' | 'x') => return Err(Fail::syntax("unicode or hex escape")),
        Some(other) => out.push(other),
        None => {}
    }
    Ok(())
}

/// Words after which a `/` starts a regular expression rather than a division.
const OPERAND_WORDS: &[&str] = &[
    "return",
    "throw",
    "case",
    "typeof",
    "void",
    "delete",
    "in",
    "of",
    "instanceof",
    "new",
    "else",
    "do",
    "yield",
    "await",
];

/// Whether a token leaves the lexer expecting an operand, so a following `/` opens a regular
/// expression literal.
fn expects_operand(tok: &Tok) -> bool {
    match tok {
        Tok::Ident(word) => OPERAND_WORDS.contains(&word.as_str()),
        Tok::Num(_) | Tok::Str(_) | Tok::Template(_) | Tok::Regex(..) => false,
        Tok::Punct(p) => !matches!(*p, ")" | "]" | "}" | "++" | "--" | BAD_NUMBER),
    }
}

/// Stands for a numeric literal that is not read (`010`, `1n`, `1_000`): refused where it is used,
/// without giving up on the rest of the module.
const BAD_NUMBER: &str = "a numeric literal that is not supported";

/// The numeric literal starting at `start`: where it ends and, when it is read, its value.
fn number_literal(text: &str, start: usize) -> (usize, Option<f64>) {
    let bytes = text.as_bytes();
    let run = |mut at: usize, more: fn(u8) -> bool| {
        while bytes.get(at).is_some_and(|b| more(*b)) {
            at += 1;
        }
        at
    };
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80;
    let digit = |b: u8| b.is_ascii_digit();
    let radix = bytes[start] == b'0'
        && matches!(
            bytes.get(start + 1),
            Some(b'x' | b'X' | b'o' | b'O' | b'b' | b'B')
        );
    let mut end = if radix {
        run(start, word)
    } else {
        run(start, |b| b.is_ascii_digit() || b == b'.')
    };
    if !radix && matches!(bytes.get(end), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
        if bytes.get(end + 1 + sign).copied().is_some_and(digit) {
            end = run(end + 1 + sign, |b| b.is_ascii_digit());
        }
    }
    if bytes.get(end).copied().is_some_and(word) {
        return (run(end, word), None);
    }
    // `010` is octal
    let legacy = !radix && bytes[start] == b'0' && bytes.get(start + 1).copied().is_some_and(digit);
    let value = (!legacy)
        .then(|| js_number(&text[start..end]))
        .flatten()
        .filter(|n| !n.is_nan());
    (end, value)
}

/// Tokens of `text`. Comments are skipped here, not beforehand: a `//` or a quote inside a string,
/// a template or a regular expression literal is part of that literal.
fn lex(text: &str) -> Res<Vec<Tok>> {
    let mut toks: Vec<Tok> = Vec::new();
    let mut i = 0;
    let line_end = |c: char| matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}');
    // whether a line ended since the last token
    let mut broke = false;
    while i < text.len() {
        let c = text[i..].chars().next().unwrap_or(' ');
        if c.is_whitespace() {
            broke |= line_end(c);
            i += c.len_utf8();
            continue;
        }
        if text[i..].starts_with("//") {
            i = text[i..].find(line_end).map_or(text.len(), |e| i + e);
            continue;
        }
        if text[i..].starts_with("/*") {
            let end = text[i + 2..]
                .find("*/")
                .map(|e| i + 2 + e + 2)
                .ok_or_else(|| Fail::syntax("unterminated comment"))?;
            broke |= text[i..end].contains(line_end);
            i = end;
            continue;
        }
        // `return` at the end of a line returns nothing, whatever the next line says
        if broke
            && matches!(toks.last(), Some(Tok::Ident(word)) if word == "return")
            && !matches!(toks.iter().rev().nth(1), Some(Tok::Punct(".")))
        {
            toks.push(Tok::Punct(";"));
        }
        broke = false;
        let operand = toks.last().is_none_or(expects_operand);
        if c == '/' && operand {
            let end = regex_end(text, i).ok_or_else(|| Fail::syntax("regular expression"))?;
            let close = i + 1 + text[i + 1..end].rfind('/').unwrap_or_default();
            toks.push(Tok::Regex(
                text[i + 1..close].to_string(),
                text[close + 1..end].to_string(),
            ));
            i = end;
        } else if c.is_alphabetic() || c == '_' || c == '$' {
            let end = text[i..]
                .find(|ch: char| !(ch.is_alphanumeric() || ch == '_' || ch == '$'))
                .map_or(text.len(), |e| i + e);
            toks.push(Tok::Ident(text[i..end].to_string()));
            i = end;
        } else if c.is_ascii_digit() {
            let (end, value) = number_literal(text, i);
            toks.push(value.map_or(Tok::Punct(BAD_NUMBER), Tok::Num));
            i = end;
        } else if c == '\'' || c == '"' {
            let end = skip_js_string(text, i).ok_or_else(|| Fail::syntax("string"))?;
            let inner = &text[i + 1..end - 1];
            let mut out = String::new();
            let mut chars = inner.chars();
            while let Some(ch) = chars.next() {
                if ch == '\\' {
                    decode_escape(&mut chars, &mut out)?;
                } else {
                    out.push(ch);
                }
            }
            toks.push(Tok::Str(out));
            i = end;
        } else if c == '`' {
            let end = skip_js_string(text, i).ok_or_else(|| Fail::syntax("template"))?;
            let inner = &text[i + 1..end - 1];
            toks.push(Tok::Template(template_pieces(inner)?));
            i = end;
        } else {
            let rest = &text[i..];
            let Some(p) = PUNCT.iter().find(|p| rest.starts_with(**p)) else {
                return Err(Fail::syntax(format!("character {c:?}")));
            };
            toks.push(Tok::Punct(p));
            i += p.len();
        }
    }
    Ok(toks)
}

fn template_pieces(inner: &str) -> Res<Vec<TemplatePiece>> {
    let mut pieces = Vec::new();
    let mut text = String::new();
    let mut i = 0;
    while i < inner.len() {
        if inner[i..].starts_with("${") {
            let end = skip_js_braces(inner, i + 1)
                .ok_or_else(|| Fail::syntax("template interpolation"))?;
            if !text.is_empty() {
                pieces.push(TemplatePiece::Text(std::mem::take(&mut text)));
            }
            pieces.push(TemplatePiece::Code(inner[i + 2..end - 1].to_string()));
            i = end;
            continue;
        }
        let c = inner[i..].chars().next().unwrap_or(' ');
        // a template reads `\r\n` and a lone `\r` as `\n`
        if c == '\r' {
            if !inner[i + 1..].starts_with('\n') {
                text.push('\n');
            }
            i += 1;
        } else if c == '\\' {
            let mut chars = inner[i + 1..].chars();
            let before = chars.as_str().len();
            decode_escape(&mut chars, &mut text)?;
            i += 1 + (before - chars.as_str().len());
        } else {
            text.push(c);
            i += c.len_utf8();
        }
    }
    if !text.is_empty() {
        pieces.push(TemplatePiece::Text(text));
    }
    Ok(pieces)
}

// ------------------------------------------------------------------------ syntax tree

#[derive(Debug, Clone, PartialEq)]
enum Expr {
    Str(String),
    Num(f64),
    Bool(bool),
    Null,
    Undefined,
    Ident(String),
    Template(Vec<TemplatePart>),
    Array(Vec<Expr>),
    Object(Vec<(String, Expr)>),
    Member(Box<Expr>, String),
    Index(Box<Expr>, Box<Expr>),
    Regex(String, String),
    Call(Box<Expr>, Vec<Expr>),
    Binary(&'static str, Box<Expr>, Box<Expr>),
    Unary(&'static str, Box<Expr>),
    Cond(Box<Expr>, Box<Expr>, Box<Expr>),
    Func(Arc<FuncDef>),
}

#[derive(Debug, Clone, PartialEq)]
enum TemplatePart {
    Text(String),
    Expr(Expr),
}

#[derive(Debug, Clone, PartialEq)]
struct ObjectPropPat {
    key: String,
    binding: String,
    default: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
enum Pattern {
    Ident(String),
    Object(Vec<ObjectPropPat>),
}

#[derive(Debug, PartialEq)]
struct FuncDef {
    name: String,
    params: Vec<(Pattern, Option<Expr>)>,
    body: Vec<Stmt>,
}

#[derive(Debug, Clone, PartialEq)]
enum Stmt {
    Bind {
        pat: Pattern,
        expr: Expr,
        is_const: bool,
    },
    Assign(String, Expr),
    /// A `name.push(...)` statement.
    Expr(Expr),
    Return(Expr),
    If {
        cond: Expr,
        then_body: Vec<Stmt>,
        else_body: Option<Vec<Stmt>>,
    },
    /// `throw <expression>`. The thrown value is never evaluated: reaching the statement fails the
    /// evaluation with [`HelperReasonKind::Throws`].
    Throw,
}

const RESERVED: &[&str] = &[
    "new",
    "typeof",
    "void",
    "delete",
    "await",
    "yield",
    "this",
    "class",
    "super",
    "import",
    "in",
    "instanceof",
    "async",
    "var_",
];

struct Parser {
    toks: Vec<Tok>,
    at: usize,
    depth: usize,
}

impl Parser {
    fn new(text: &str) -> Res<Parser> {
        Ok(Parser {
            toks: lex(text)?,
            at: 0,
            depth: 0,
        })
    }

    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.at)
    }

    fn peek_at(&self, offset: usize) -> Option<&Tok> {
        self.toks.get(self.at + offset)
    }

    fn is_punct(&self, p: &str) -> bool {
        matches!(self.peek(), Some(Tok::Punct(q)) if *q == p)
    }

    fn eat_punct(&mut self, p: &str) -> bool {
        if self.is_punct(p) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn expect_punct(&mut self, p: &str) -> Res<()> {
        if self.eat_punct(p) {
            Ok(())
        } else {
            Err(Fail::syntax(format!("expected {p:?}")))
        }
    }

    fn is_ident(&self, name: &str) -> bool {
        matches!(self.peek(), Some(Tok::Ident(n)) if n == name)
    }

    fn ident(&mut self) -> Res<String> {
        match self.peek() {
            Some(Tok::Ident(n)) => {
                let n = n.clone();
                self.at += 1;
                Ok(n)
            }
            _ => Err(Fail::syntax("expected a name")),
        }
    }

    fn done(&self) -> bool {
        self.at >= self.toks.len()
    }

    /// The end of a top-level statement: a `;`, or a point where another can begin. Anything else
    /// means the expression goes on with something that is not read.
    fn end_statement(&mut self) -> Res<()> {
        if self.eat_punct(";") {
            return Ok(());
        }
        match self.peek() {
            None | Some(Tok::Punct("}")) => Ok(()),
            Some(Tok::Ident(word)) if !matches!(word.as_str(), "in" | "instanceof") => Ok(()),
            _ => Err(Fail::syntax("an operator that is not supported")),
        }
    }

    // expression := conditional
    fn expr(&mut self) -> Res<Expr> {
        self.nested(Parser::expr_inner)
    }

    /// Run `parse` one level deeper, failing past [`MAX_PARSE_DEPTH`].
    fn nested<T>(&mut self, parse: fn(&mut Parser) -> Res<T>) -> Res<T> {
        if self.depth >= MAX_PARSE_DEPTH {
            return Err(Fail::new(
                HelperReasonKind::LimitExceeded,
                "expression nested too deeply",
            ));
        }
        self.depth += 1;
        let result = parse(self);
        self.depth -= 1;
        result
    }

    /// One more link of a left-nested chain (`a + b + c`, `a.b.c`): the tree grows one level deeper.
    fn link(&mut self, added: &mut usize) -> Res<()> {
        if self.depth >= MAX_PARSE_DEPTH {
            return Err(Fail::new(
                HelperReasonKind::LimitExceeded,
                "expression nested too deeply",
            ));
        }
        self.depth += 1;
        *added += 1;
        Ok(())
    }

    fn expr_inner(&mut self) -> Res<Expr> {
        let cond = self.or()?;
        if self.eat_punct("?") {
            let yes = self.expr()?;
            self.expect_punct(":")?;
            let no = self.expr()?;
            return Ok(Expr::Cond(Box::new(cond), Box::new(yes), Box::new(no)));
        }
        Ok(cond)
    }

    fn binary(
        &mut self,
        operators: &[&'static str],
        next: fn(&mut Parser) -> Res<Expr>,
    ) -> Res<Expr> {
        let mut left = next(self)?;
        let mut added = 0;
        'outer: loop {
            for op in operators {
                if self.is_punct(op) {
                    self.at += 1;
                    self.link(&mut added)?;
                    let right = next(self)?;
                    left = Expr::Binary(op, Box::new(left), Box::new(right));
                    continue 'outer;
                }
            }
            self.depth -= added;
            return Ok(left);
        }
    }

    fn or(&mut self) -> Res<Expr> {
        self.binary(&["||"], Parser::and)
    }
    fn and(&mut self) -> Res<Expr> {
        self.binary(&["&&"], Parser::equality)
    }
    fn equality(&mut self) -> Res<Expr> {
        self.binary(&["===", "!==", "==", "!="], Parser::relational)
    }
    fn relational(&mut self) -> Res<Expr> {
        self.binary(&["<=", ">=", "<", ">"], Parser::additive)
    }
    fn additive(&mut self) -> Res<Expr> {
        self.binary(&["+", "-"], Parser::multiplicative)
    }
    fn multiplicative(&mut self) -> Res<Expr> {
        self.binary(&["*", "/", "%"], Parser::unary)
    }

    fn unary(&mut self) -> Res<Expr> {
        self.nested(Parser::unary_inner)
    }

    fn unary_inner(&mut self) -> Res<Expr> {
        for op in ["!", "-", "+"] {
            if self.is_punct(op) {
                self.at += 1;
                let operand = self.unary()?;
                return Ok(Expr::Unary(
                    match op {
                        "!" => "!",
                        "-" => "-",
                        _ => "+",
                    },
                    Box::new(operand),
                ));
            }
        }
        self.postfix()
    }

    fn postfix(&mut self) -> Res<Expr> {
        let mut expr = self.primary()?;
        let mut added = 0;
        loop {
            if self.is_punct(".") || self.is_punct("[") || self.is_punct("(") {
                self.link(&mut added)?;
            }
            if self.eat_punct(".") {
                let name = self.ident()?;
                expr = Expr::Member(Box::new(expr), name);
            } else if self.eat_punct("[") {
                let index = self.expr()?;
                self.expect_punct("]")?;
                expr = Expr::Index(Box::new(expr), Box::new(index));
            } else if self.eat_punct("(") {
                let args = self.arguments()?;
                expr = Expr::Call(Box::new(expr), args);
            } else if self.is_punct("?.") {
                return Err(Fail::syntax("optional chaining"));
            } else {
                self.depth -= added;
                return Ok(expr);
            }
        }
    }

    fn arguments(&mut self) -> Res<Vec<Expr>> {
        let mut args = Vec::new();
        while !self.eat_punct(")") {
            if self.is_punct("...") {
                return Err(Fail::syntax("spread"));
            }
            args.push(self.expr()?);
            if !self.is_punct(")") {
                self.expect_punct(",")?;
            }
        }
        Ok(args)
    }

    /// Whether an arrow function starts here: `x =>` or `( ... ) =>`.
    fn arrow_ahead(&self) -> bool {
        match self.peek() {
            Some(Tok::Ident(_)) => matches!(self.peek_at(1), Some(Tok::Punct("=>"))),
            Some(Tok::Punct("(")) => {
                let mut depth = 0usize;
                let mut i = self.at;
                while let Some(tok) = self.toks.get(i) {
                    match tok {
                        Tok::Punct("(") => depth += 1,
                        Tok::Punct(")") => {
                            depth -= 1;
                            if depth == 0 {
                                return matches!(self.toks.get(i + 1), Some(Tok::Punct("=>")));
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                }
                false
            }
            _ => false,
        }
    }

    fn pattern(&mut self) -> Res<Pattern> {
        if self.is_punct("...") {
            return Err(Fail::syntax("rest pattern"));
        }
        if self.is_punct("{") {
            return self.object_pattern();
        }
        if self.is_punct("[") {
            return Err(Fail::syntax("array destructuring"));
        }
        Ok(Pattern::Ident(self.ident()?))
    }

    fn object_pattern(&mut self) -> Res<Pattern> {
        self.expect_punct("{")?;
        let mut props = Vec::new();
        while !self.eat_punct("}") {
            if self.done() {
                return Err(Fail::syntax("unterminated destructuring pattern"));
            }
            if self.is_punct("...") {
                return Err(Fail::syntax("rest pattern"));
            }
            if self.is_punct("[") {
                return Err(Fail::syntax("computed property in destructuring"));
            }
            let key = match self.peek().cloned() {
                Some(Tok::Ident(n)) => n,
                Some(Tok::Str(s)) => s,
                Some(Tok::Num(n)) => number_text(n),
                _ => return Err(Fail::syntax("destructuring property")),
            };
            self.at += 1;
            let binding = if self.eat_punct(":") {
                if self.is_punct("{") || self.is_punct("[") {
                    return Err(Fail::syntax("nested destructuring"));
                }
                self.ident()?
            } else {
                key.clone()
            };
            let default = if self.eat_punct("=") {
                Some(self.expr()?)
            } else {
                None
            };
            props.push(ObjectPropPat {
                key,
                binding,
                default,
            });
            if !self.is_punct("}") {
                self.expect_punct(",")?;
            }
        }
        Ok(Pattern::Object(props))
    }

    fn params(&mut self) -> Res<Vec<(Pattern, Option<Expr>)>> {
        let mut params = Vec::new();
        self.expect_punct("(")?;
        while !self.eat_punct(")") {
            let pat = match self.peek() {
                Some(Tok::Ident(_))
                | Some(Tok::Punct("{"))
                | Some(Tok::Punct("..."))
                | Some(Tok::Punct("[")) => self.pattern()?,
                _ => {
                    return Err(Fail::syntax(
                        "a parameter that is not a plain name or object destructuring",
                    ));
                }
            };
            if self.is_punct("...") {
                return Err(Fail::syntax("rest parameter"));
            }
            let default = if self.eat_punct("=") {
                Some(self.expr()?)
            } else {
                None
            };
            params.push((pat, default));
            if !self.is_punct(")") {
                self.expect_punct(",")?;
            }
        }
        Ok(params)
    }

    fn block(&mut self) -> Res<Vec<Stmt>> {
        self.expect_punct("{")?;
        let mut body = Vec::new();
        while !self.eat_punct("}") {
            if self.done() {
                return Err(Fail::syntax("unterminated function body"));
            }
            if self.eat_punct(";") {
                continue;
            }
            body.push(self.statement()?);
        }
        Ok(body)
    }

    fn block_or_stmt(&mut self) -> Res<Vec<Stmt>> {
        if self.is_punct("{") {
            self.nested(Parser::block)
        } else {
            Ok(vec![self.nested(Parser::statement)?])
        }
    }

    /// Skip the expression of a `throw`: up to a `;` or the `}` that closes the enclosing block, at
    /// the statement's own nesting depth. The thrown value (`new Error(...)`) is never read.
    fn skip_thrown(&mut self) -> Res<()> {
        let mut depth = 0usize;
        while let Some(tok) = self.peek() {
            match tok {
                Tok::Punct("(" | "[" | "{") => depth += 1,
                Tok::Punct(")" | "]") => {
                    depth = depth
                        .checked_sub(1)
                        .ok_or_else(|| Fail::syntax("unbalanced `throw` expression"))?;
                }
                Tok::Punct("}") => {
                    if depth == 0 {
                        return Ok(());
                    }
                    depth -= 1;
                }
                Tok::Punct(";") if depth == 0 => return Ok(()),
                _ => {}
            }
            self.at += 1;
        }
        Ok(())
    }

    fn statement(&mut self) -> Res<Stmt> {
        let stmt = if self.is_ident("throw") {
            self.at += 1;
            self.skip_thrown()?;
            Stmt::Throw
        } else if self.is_ident("return") {
            self.at += 1;
            let expr = if self.is_punct(";") || self.is_punct("}") || self.done() {
                Expr::Undefined
            } else {
                self.expr()?
            };
            Stmt::Return(expr)
        } else if self.is_ident("const") || self.is_ident("let") {
            let is_const = self.is_ident("const");
            self.at += 1;
            let pat = self.pattern()?;
            let expr = if !is_const
                && matches!(pat, Pattern::Ident(_))
                && (self.is_punct(";") || self.is_punct("}") || self.done())
            {
                Expr::Undefined
            } else {
                self.expect_punct("=")?;
                self.expr()?
            };
            Stmt::Bind {
                pat,
                expr,
                is_const,
            }
        } else if self.is_ident("if") {
            self.at += 1;
            self.expect_punct("(")?;
            let cond = self.expr()?;
            self.expect_punct(")")?;
            let then_body = self.block_or_stmt()?;
            let else_body = if self.is_ident("else") {
                self.at += 1;
                Some(self.block_or_stmt()?)
            } else {
                None
            };
            return Ok(Stmt::If {
                cond,
                then_body,
                else_body,
            });
        } else if matches!(self.peek(), Some(Tok::Ident(_)))
            && matches!(self.peek_at(1), Some(Tok::Punct("=")))
        {
            let name = self.ident()?;
            self.expect_punct("=")?;
            Stmt::Assign(name, self.expr()?)
        } else if matches!(self.peek(), Some(Tok::Ident(_)))
            && matches!(self.peek_at(1), Some(Tok::Punct(".")))
            && matches!(self.peek_at(2), Some(Tok::Ident(n)) if n == "push")
        {
            Stmt::Expr(self.expr()?)
        } else {
            let word = match self.peek() {
                Some(Tok::Ident(n)) => n.clone(),
                Some(Tok::Punct(p)) => (*p).to_string(),
                _ => "statement".into(),
            };
            return Err(Fail::syntax(format!("statement `{word}`")));
        };
        self.eat_punct(";");
        Ok(stmt)
    }

    fn function_rest(&mut self, name: String) -> Res<Expr> {
        let params = self.params()?;
        let body = self.block()?;
        check_captures(&params, &body)?;
        Ok(Expr::Func(Arc::new(FuncDef { name, params, body })))
    }

    fn arrow(&mut self) -> Res<Expr> {
        let params = if self.is_punct("(") {
            self.params()?
        } else {
            vec![(Pattern::Ident(self.ident()?), None)]
        };
        self.expect_punct("=>")?;
        let body = if self.is_punct("{") {
            self.block()?
        } else {
            vec![Stmt::Return(self.expr()?)]
        };
        check_captures(&params, &body)?;
        Ok(Expr::Func(Arc::new(FuncDef {
            name: String::new(),
            params,
            body,
        })))
    }

    fn primary(&mut self) -> Res<Expr> {
        if self.arrow_ahead() {
            return self.arrow();
        }
        let Some(tok) = self.peek().cloned() else {
            return Err(Fail::syntax("the expression ends early"));
        };
        self.at += 1;
        match tok {
            Tok::Num(n) => Ok(Expr::Num(n)),
            Tok::Str(s) => Ok(Expr::Str(s)),
            Tok::Template(pieces) => {
                let mut parts = Vec::new();
                for piece in pieces {
                    parts.push(match piece {
                        TemplatePiece::Text(t) => TemplatePart::Text(t),
                        TemplatePiece::Code(code) => {
                            let mut inner = Parser::new(&code)?;
                            inner.depth = self.depth;
                            let expr = inner.expr()?;
                            if !inner.done() {
                                return Err(Fail::syntax("template interpolation"));
                            }
                            TemplatePart::Expr(expr)
                        }
                    });
                }
                Ok(Expr::Template(parts))
            }
            Tok::Ident(name) => match name.as_str() {
                "true" => Ok(Expr::Bool(true)),
                "false" => Ok(Expr::Bool(false)),
                "null" => Ok(Expr::Null),
                "undefined" => Ok(Expr::Undefined),
                "function" => {
                    let name = match self.peek() {
                        Some(Tok::Ident(_)) => self.ident()?,
                        _ => String::new(),
                    };
                    self.function_rest(name)
                }
                other if RESERVED.contains(&other) => {
                    Err(Fail::syntax(format!("the keyword `{other}`")))
                }
                _ => Ok(Expr::Ident(name)),
            },
            Tok::Punct("(") => {
                let inner = self.expr()?;
                self.expect_punct(")")?;
                Ok(inner)
            }
            Tok::Punct("[") => {
                let mut items = Vec::new();
                while !self.eat_punct("]") {
                    if self.is_punct("...") {
                        return Err(Fail::syntax("spread"));
                    }
                    items.push(self.expr()?);
                    if !self.is_punct("]") {
                        self.expect_punct(",")?;
                    }
                }
                Ok(Expr::Array(items))
            }
            Tok::Punct("{") => {
                let mut props = Vec::new();
                while !self.eat_punct("}") {
                    if self.is_punct("...") {
                        return Err(Fail::syntax("spread"));
                    }
                    if self.is_punct("[") {
                        return Err(Fail::syntax("computed property name"));
                    }
                    let key = match self.peek().cloned() {
                        Some(Tok::Ident(n)) => n,
                        Some(Tok::Str(s)) => s,
                        Some(Tok::Num(n)) => number_text(n),
                        _ => return Err(Fail::syntax("object member")),
                    };
                    self.at += 1;
                    // sets the prototype rather than a property
                    if key == "__proto__" {
                        return Err(Fail::syntax("`__proto__`"));
                    }
                    if self.eat_punct(":") {
                        props.push((key, self.expr()?));
                    } else if self.is_punct("(") {
                        // `if (a) {` in a module is read as a statement, not as a function
                        if matches!(key.as_str(), "if" | "for" | "while" | "switch" | "catch") {
                            return Err(Fail::syntax("a method named like a statement"));
                        }
                        props.push((key.clone(), self.function_rest(key)?));
                    } else {
                        props.push((key.clone(), Expr::Ident(key)));
                    }
                    if !self.is_punct("}") {
                        self.expect_punct(",")?;
                    }
                }
                Ok(Expr::Object(props))
            }
            Tok::Punct(p) => Err(Fail::syntax(format!("`{p}`"))),
            Tok::Regex(source, flags) => Ok(Expr::Regex(source, flags)),
        }
    }
}

/// The global conversion functions a helper may call (unless the module defines a name of its own
/// that shadows one): `Number(value)` and `String(value)`.
const GLOBAL_CONVERSIONS: &[&str] = &["Number", "String"];

/// `Number(value)` or `String(value)` as JavaScript computes them for text, numbers, booleans,
/// `null` and `undefined`. An array, object or function is refused rather than converted.
fn conversion(name: &str, value: Option<Value>) -> Res<Value> {
    // `Number()` is 0 and `String()` is empty, unlike the conversions of `undefined`
    let Some(value) = value else {
        return Ok(if name == "String" {
            Value::Str(String::new())
        } else {
            Value::Num(0.0)
        });
    };
    if name == "String" {
        return Ok(Value::Str(match value {
            Value::Null => "null".into(),
            Value::Undefined => "undefined".into(),
            other => other.scalar_text().ok_or_else(|| {
                Fail::new(
                    HelperReasonKind::NonScalarResult,
                    "`String` of a value that is not text, a number or a boolean",
                )
            })?,
        }));
    }
    Ok(Value::Num(match value {
        Value::Num(n) => n,
        Value::Bool(b) => f64::from(u8::from(b)),
        Value::Null => 0.0,
        Value::Undefined => f64::NAN,
        Value::Str(text) => js_number(&text).ok_or_else(|| {
            Fail::new(
                HelperReasonKind::LimitExceeded,
                "`Number` of a number too long to read",
            )
        })?,
        _ => {
            return Err(Fail::new(
                HelperReasonKind::NonScalarResult,
                "`Number` of a value that is not text, a number or a boolean",
            ))
        }
    }))
}

/// JavaScript's string-to-number conversion: surrounding white space is ignored, an empty string
/// is 0, `0x`/`0o`/`0b` prefixes and `Infinity` are read, and anything else that is not a decimal
/// literal is `NaN`. `None` for a prefixed number too long to round as JavaScript does.
fn js_number(text: &str) -> Option<f64> {
    let t = text.trim_matches(is_js_space);
    if t.is_empty() {
        return Some(0.0);
    }
    for (prefix, radix) in [
        ("0x", 16),
        ("0X", 16),
        ("0o", 8),
        ("0O", 8),
        ("0b", 2),
        ("0B", 2),
    ] {
        if let Some(digits) = t.strip_prefix(prefix) {
            if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
                return Some(f64::NAN);
            }
            // rounded once, from the exact integer
            return u128::from_str_radix(digits, radix).ok().map(|n| n as f64);
        }
    }
    let (sign, body) = match t.as_bytes()[0] {
        b'-' => (-1.0, &t[1..]),
        b'+' => (1.0, &t[1..]),
        _ => (1.0, t),
    };
    if body == "Infinity" {
        return Some(sign * f64::INFINITY);
    }
    // a decimal literal: digits with at most one point, then an optional exponent
    let (mantissa, exponent) = match body.find(['e', 'E']) {
        Some(at) => (&body[..at], Some(&body[at + 1..])),
        None => (body, None),
    };
    let digits = mantissa.chars().filter(char::is_ascii_digit).count();
    let mantissa_ok = digits > 0
        && mantissa.chars().all(|c| c.is_ascii_digit() || c == '.')
        && mantissa.matches('.').count() <= 1;
    let exponent_ok = exponent.is_none_or(|e| {
        let e = e.strip_prefix(['+', '-']).unwrap_or(e);
        !e.is_empty() && e.chars().all(|c| c.is_ascii_digit())
    });
    if !(mantissa_ok && exponent_ok) {
        return Some(f64::NAN);
    }
    Some(body.parse::<f64>().map_or(f64::NAN, |n| sign * n))
}

/// A number as JavaScript writes it (`Number.prototype.toString`): the shortest digits that read
/// back as the same value, with an exponent below `1e-6` and from `1e21` on.
fn number_text(n: f64) -> String {
    if n.is_nan() {
        return "NaN".into();
    }
    if n == 0.0 {
        return "0".into();
    }
    if n < 0.0 {
        return format!("-{}", number_text(-n));
    }
    if n.is_infinite() {
        return "Infinity".into();
    }
    // `1.2345e2`: the shortest digits that round-trip
    let mut scientific = format!("{n:e}");
    // of two equally near shortest forms JavaScript takes the even one, which rounding to that
    // many digits gives and the shortest form may not
    let shortest = scientific.split('e').next().unwrap_or_default();
    let precision = shortest
        .chars()
        .filter(char::is_ascii_digit)
        .count()
        .saturating_sub(1);
    let rounded = format!("{n:.precision$e}");
    if rounded.parse() == Ok(n) {
        scientific = rounded;
    }
    let Some((mantissa, exponent)) = scientific.split_once('e') else {
        return scientific;
    };
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let count = digits.len() as i32;
    // the value is 0.DIGITS times ten to the `point`
    let point = exponent.parse::<i32>().unwrap_or(0) + 1;
    if count <= point && point <= 21 {
        digits + &"0".repeat((point - count) as usize)
    } else if 0 < point && point <= 21 {
        let (whole, part) = digits.split_at(point as usize);
        format!("{whole}.{part}")
    } else if -6 < point && point <= 0 {
        format!("0.{}{digits}", "0".repeat((-point) as usize))
    } else {
        let (first, rest) = digits.split_at(1);
        let dot = if rest.is_empty() { "" } else { "." };
        let sign = if point > 0 { "+" } else { "-" };
        format!("{first}{dot}{rest}e{sign}{}", (point - 1).abs())
    }
}

// ------------------------------------------------------------------------ values

#[derive(Clone)]
enum Value {
    Str(String),
    Num(f64),
    Bool(bool),
    Null,
    Undefined,
    /// Shared, as in JavaScript: a `push` is seen through every name of the array.
    Array(List),
    Object(IndexMap<String, Value>),
    Func(Closure),
    Regex(String, String),
    /// The action's `ref`, handed to a helper.
    Ref,
    /// The exports of an `includes/` module (an index into [`Includes::modules`]).
    Module(usize),
}

type List = Arc<Mutex<Vec<Value>>>;

fn array(items: Vec<Value>) -> Value {
    Value::Array(Arc::new(Mutex::new(items)))
}

fn lock(list: &List) -> MutexGuard<'_, Vec<Value>> {
    list.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone)]
struct Closure {
    name: String,
    def: Arc<FuncDef>,
    module: usize,
    env: Arc<Env>,
}

struct Env {
    vars: HashMap<String, Value>,
    /// The call whose locals these are.
    call: usize,
    parent: Option<Arc<Env>>,
}

impl Env {
    fn root() -> Arc<Env> {
        Arc::new(Env {
            vars: HashMap::new(),
            call: 0,
            parent: None,
        })
    }

    /// The value of a local, and the call that declared it.
    fn get(&self, name: &str) -> Option<(Value, usize)> {
        self.vars
            .get(name)
            .map(|value| (value.clone(), self.call))
            .or_else(|| self.parent.as_ref().and_then(|p| p.get(name)))
    }
}

impl Value {
    fn truthy(&self) -> bool {
        match self {
            Value::Str(s) => !s.is_empty(),
            Value::Num(n) => *n != 0.0 && !n.is_nan(),
            Value::Bool(b) => *b,
            Value::Null | Value::Undefined => false,
            _ => true,
        }
    }

    fn scalar_text(&self) -> Option<String> {
        match self {
            Value::Str(s) => Some(s.clone()),
            Value::Num(n) => Some(number_text(*n)),
            Value::Bool(b) => Some(b.to_string()),
            _ => None,
        }
    }
}

/// One top-level binding of a module.
#[derive(Clone)]
enum Binding {
    Expr(Expr),
    /// An evaluated value from a top-level reassignment (avoids self-referential expressions).
    Value(Value),
    /// One property extracted by top-level object destructuring.
    DestructureProp {
        source: Expr,
        key: String,
        default: Option<Expr>,
    },
    /// A statement the parser could not read, named when it binds a name.
    Opaque(Fail),
}

struct Module {
    file: String,
    bindings: HashMap<String, Binding>,
    /// Names declared with `const` at module top level (cannot be reassigned).
    consts: HashSet<String>,
    /// Exported members in order: name -> expression (by binding name or literal).
    exports: Vec<(String, Expr)>,
    /// A whole-module `module.exports = <expression>` that is not an object literal.
    export_failure: Option<Fail>,
    /// A top-level `throw` that runs while the module loads: every member of the module fails
    /// with it, as `require` would.
    load_failure: Option<Fail>,
    /// `module.exports` has been replaced, so `exports` no longer names it.
    replaced_exports: bool,
    /// Some `push` or other change may reach an array or object that outlives the call making it.
    shared_push: bool,
    /// Names written through that are not locals: another module's, perhaps.
    writes_modules: Vec<String>,
}

/// The `includes/*.js` modules of a project, ready to evaluate expressions.
#[derive(Default)]
pub struct Includes {
    names: Vec<String>,
    modules: Vec<Module>,
    /// Some module's `push` could change what another action reads.
    shared_push: bool,
}

impl fmt::Debug for Includes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Includes")
            .field("modules", &self.names)
            .finish()
    }
}

impl Includes {
    /// Read the modules from `(project-relative path, text)` pairs; files under `includes/`
    /// (including subfolders such as `includes/helpers/calc.js`) with a `.js` suffix are modules.
    /// The module name is the path relative to `includes/` without `.js`.
    pub fn from_files<'a>(files: impl IntoIterator<Item = (&'a str, &'a str)>) -> Includes {
        let mut includes = Includes::default();
        for (path, text) in files {
            let Some(rest) = path.strip_prefix("includes/") else {
                continue;
            };
            let Some(stem) = rest.strip_suffix(".js") else {
                continue;
            };
            if !valid_module_stem(stem) {
                continue;
            }
            includes.names.push(stem.to_string());
            let module = read_module(path, text);
            includes.shared_push |= module.shared_push;
            includes.modules.push(module);
        }
        // a change to another module's exports is seen by whoever reads them
        let names = &includes.names;
        let foreign = includes.modules.iter().any(|module| {
            module.writes_modules.iter().any(|name| {
                name == "require" || (names.contains(name) && !module.bindings.contains_key(name))
            })
        });
        if foreign {
            for module in &mut includes.modules {
                module.unread(Fail::syntax("a module changes another module"));
            }
        }
        includes
    }

    /// Some function of a module may change an array or object it is handed.
    pub(crate) fn may_change_arguments(&self) -> bool {
        self.shared_push
    }

    /// The files of the modules nothing is read from: something they do while they load, or that
    /// other code does to them, is not known.
    pub(crate) fn unread_files(&self) -> Vec<&str> {
        let unread = |m: &&Module| m.load_failure.is_some();
        let files = self.modules.iter().filter(unread);
        files.map(|m| m.file.as_str()).collect()
    }

    /// Code outside `includes/` may change a module, so nothing read from one is sure.
    pub(crate) fn changed_from_outside(&mut self) {
        for module in &mut self.modules {
            module.unread(Fail::syntax("code outside includes/ changes a module"));
        }
    }

    /// Whether a module of this name exists.
    pub fn has_module(&self, name: &str) -> bool {
        self.names.iter().any(|n| n == name)
    }

    /// The module names, in the order read.
    pub fn module_names(&self) -> &[String] {
        &self.names
    }

    /// Whether there are no modules.
    pub fn is_empty(&self) -> bool {
        self.modules.is_empty()
    }

    /// Evaluate the text of one `${...}` interpolation, when it starts at an `includes/` module
    /// or references `require("includes/...")`.
    ///
    /// `shadowed` lists module names a local declaration of the action hides (a `js` block that
    /// declares its own `calendar`); expressions rooted there are left alone.
    ///
    /// `None`: the expression is not about an include module (nothing to report). `Some(Ok)`: the
    /// text it stands for. `Some(Err)`: it names a module (or `require("includes/...")`) but
    /// cannot be evaluated inside the subset.
    pub fn evaluate(
        &self,
        expression: &str,
        shadowed: &[String],
    ) -> Option<Result<String, HelperFailure>> {
        self.evaluate_reading(expression, shadowed, None, &mut Vec::new())
    }

    /// [`Self::evaluate`] for an expression of an action: with `resolve`, the expression may hand
    /// `ref` to a helper. `resolve` gives the SQL of the table the arguments of one call name, and
    /// `reads` collects the arguments of every call made, whether or not the evaluation succeeds.
    pub(crate) fn evaluate_reading(
        &self,
        expression: &str,
        shadowed: &[String],
        resolve: Option<Resolve<'_>>,
        reads: &mut Vec<String>,
    ) -> Option<Result<String, HelperFailure>> {
        let mut parser = match Parser::new(expression) {
            Ok(p) => p,
            Err(fail) => {
                if let Some(file) = mentions_include_require_text(expression) {
                    return Some(Err(HelperFailure {
                        file,
                        function: "require".to_string(),
                        kind: fail.kind,
                        detail: fail.detail,
                    }));
                }
                return None;
            }
        };
        let (root, file, function) =
            if let Some((raw_path, mod_name)) = leading_include_require(&parser.toks) {
                let file = include_file_label(&raw_path);
                let function = require_expression_name(&parser.toks[4..]);
                if !valid_module_stem(&mod_name) {
                    return Some(Err(HelperFailure {
                        file,
                        function,
                        kind: HelperReasonKind::UnsupportedSyntax,
                        detail: "invalid includes module path".to_string(),
                    }));
                }
                if !self.has_module(&mod_name) {
                    return Some(Err(HelperFailure {
                        file,
                        function,
                        kind: HelperReasonKind::UnknownIdentifier,
                        detail: format!("module `{mod_name}` is not defined"),
                    }));
                }
                parser.toks.splice(0..4, [Tok::Ident(mod_name.clone())]);
                (mod_name, file, function)
            } else {
                match parser.peek() {
                    Some(Tok::Ident(name)) if self.has_module(name) && !shadowed.contains(name) => {
                        let name = name.clone();
                        let module = self.names.iter().position(|n| *n == name).unwrap_or(0);
                        let file = self.modules[module].file.clone();
                        (name, file, expression_name(expression))
                    }
                    _ => {
                        if let Some(raw_path) = find_include_require_token(&parser.toks) {
                            return Some(Err(HelperFailure {
                            file: include_file_label(&raw_path),
                            function: "require".to_string(),
                            kind: HelperReasonKind::UnsupportedSyntax,
                            detail:
                                "require() of an includes module is not supported in this position"
                                    .to_string(),
                        }));
                        }
                        return None;
                    }
                }
            };
        let _ = root;
        let outcome = parser.expr().and_then(|expr| {
            if parser.done() {
                Ok(expr)
            } else {
                Err(Fail::syntax("trailing tokens"))
            }
        });
        let result = outcome.and_then(|expr| {
            let mut run = Run {
                names: &self.names,
                modules: &self.modules,
                fuel: FUEL,
                depth: 0,
                shared_push: self.shared_push,
                call: 0,
                resolve,
                reads: Vec::new(),
            };
            let value = run.eval(&expr, &Env::root(), None);
            reads.append(&mut run.reads);
            let text = value?.scalar_text().ok_or_else(|| {
                Fail::new(
                    HelperReasonKind::NonScalarResult,
                    "the value is not text, a number or a boolean",
                )
            })?;
            if text.len() > MAX_RESULT {
                return Err(Fail::new(HelperReasonKind::LimitExceeded, "result size"));
            }
            Ok(text)
        });
        Some(result.map_err(|fail| {
            let (file, function) = fail.site.unwrap_or((file, function));
            HelperFailure {
                file,
                function,
                kind: fail.kind,
                detail: fail.detail,
            }
        }))
    }
}

fn valid_module_stem(stem: &str) -> bool {
    !stem.is_empty()
        && stem
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != ".." && seg != "node_modules")
}

fn normalize_include_path(raw: &str) -> Option<String> {
    let rest = raw.strip_prefix("includes/")?;
    let stem = rest.strip_suffix(".js").unwrap_or(rest);
    Some(stem.to_string())
}

fn include_file_label(raw: &str) -> String {
    if raw.ends_with(".js") {
        raw.to_string()
    } else {
        format!("{raw}.js")
    }
}

fn leading_include_require(toks: &[Tok]) -> Option<(String, String)> {
    match toks {
        [Tok::Ident(req), Tok::Punct("("), Tok::Str(path), Tok::Punct(")"), ..]
            if req == "require" =>
        {
            let mod_name = normalize_include_path(path)?;
            Some((path.clone(), mod_name))
        }
        _ => None,
    }
}

fn find_include_require_token(toks: &[Tok]) -> Option<String> {
    for window in toks.windows(4) {
        if let [Tok::Ident(req), Tok::Punct("("), Tok::Str(path), Tok::Punct(")")] = window {
            if req == "require" && path.starts_with("includes/") {
                return Some(path.clone());
            }
        }
    }
    None
}

fn mentions_include_require_text(expression: &str) -> Option<String> {
    let compact: String = expression.chars().filter(|c| !c.is_whitespace()).collect();
    for needle in [r#"require("includes/"#, "require('includes/"] {
        if let Some(pos) = compact.find(needle) {
            let quote = needle.chars().last().unwrap_or('"');
            let after = &compact[pos + "require(".len() + 1..];
            let end = after.find(quote).unwrap_or(after.len());
            let raw = &after[..end];
            if raw.starts_with("includes/") {
                return Some(include_file_label(raw));
            }
            return Some("includes/".to_string());
        }
    }
    None
}

fn require_expression_name(rest: &[Tok]) -> String {
    let mut name: Option<String> = None;
    let mut i = 0;
    while i < rest.len() {
        match (&rest[i], rest.get(i + 1)) {
            (Tok::Punct("."), Some(Tok::Ident(member))) => {
                name = Some(member.clone());
                i += 2;
            }
            (Tok::Punct("["), Some(Tok::Str(member))) => {
                name = Some(member.clone());
                i += 2;
            }
            _ => break,
        }
    }
    name.unwrap_or_else(|| "require".to_string())
}

/// `calendar.fiscalWeekStart("x")` -> `fiscalWeekStart`; the last member name before the call or
/// the end of the access path.
fn expression_name(expression: &str) -> String {
    let path: String = expression
        .trim()
        .chars()
        .take_while(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '.'))
        .collect();
    path.rsplit('.')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("expression")
        .to_string()
}

// ------------------------------------------------------------------------ what a function reads

fn each_child<'a>(expr: &'a Expr, visit: &mut dyn FnMut(&'a Expr)) {
    match expr {
        Expr::Template(parts) => {
            for part in parts {
                if let TemplatePart::Expr(part) = part {
                    visit(part);
                }
            }
        }
        Expr::Array(items) => items.iter().for_each(visit),
        Expr::Object(props) => props.iter().for_each(|(_, value)| visit(value)),
        Expr::Member(object, _) | Expr::Unary(_, object) => visit(object),
        Expr::Index(a, b) | Expr::Binary(_, a, b) => {
            visit(a);
            visit(b);
        }
        Expr::Call(callee, args) => {
            visit(callee);
            args.iter().for_each(visit);
        }
        Expr::Cond(a, b, c) => {
            visit(a);
            visit(b);
            visit(c);
        }
        Expr::Str(_)
        | Expr::Num(_)
        | Expr::Bool(_)
        | Expr::Null
        | Expr::Undefined
        | Expr::Ident(_)
        | Expr::Regex(..)
        | Expr::Func(_) => {}
    }
}

/// The names `expr` reads from outside itself.
fn free_names(expr: &Expr, into: &mut HashSet<String>) {
    match expr {
        Expr::Ident(name) => {
            into.insert(name.clone());
        }
        Expr::Func(def) => function_names(def, into),
        _ => each_child(expr, &mut |child| free_names(child, into)),
    }
}

/// The names a function reads or assigns that it does not declare for its whole body.
fn function_names(def: &FuncDef, into: &mut HashSet<String>) {
    let mut read = HashSet::new();
    let mut own = HashSet::new();
    for (pattern, default) in &def.params {
        pattern_names(pattern, &mut own, &mut read);
        if let Some(default) = default {
            free_names(default, &mut read);
        }
    }
    for stmt in &def.body {
        if let Stmt::Bind { pat, .. } = stmt {
            pattern_names(pat, &mut own, &mut read);
        }
        statement_names(stmt, &mut read);
    }
    into.extend(read.into_iter().filter(|name| !own.contains(name)));
}

/// The names a pattern declares, and the names its defaults read.
fn pattern_names(pattern: &Pattern, declared: &mut HashSet<String>, read: &mut HashSet<String>) {
    match pattern {
        Pattern::Ident(name) => {
            declared.insert(name.clone());
        }
        Pattern::Object(props) => {
            for prop in props {
                declared.insert(prop.binding.clone());
                if let Some(default) = &prop.default {
                    free_names(default, read);
                }
            }
        }
    }
}

fn statement_names(stmt: &Stmt, into: &mut HashSet<String>) {
    match stmt {
        Stmt::Bind { expr, .. } | Stmt::Expr(expr) | Stmt::Return(expr) => free_names(expr, into),
        Stmt::Assign(name, expr) => {
            into.insert(name.clone());
            free_names(expr, into);
        }
        Stmt::If {
            cond,
            then_body,
            else_body,
        } => {
            free_names(cond, into);
            for stmt in then_body.iter().chain(else_body.iter().flatten()) {
                statement_names(stmt, into);
            }
        }
        Stmt::Throw => {}
    }
}

/// The names the functions written in `expr` close over.
fn captured_names(expr: &Expr, into: &mut HashSet<String>) {
    match expr {
        Expr::Func(def) => function_names(def, into),
        _ => each_child(expr, &mut |child| captured_names(child, into)),
    }
}

/// Refuses a body that declares or assigns a name after a function has closed over it: the
/// evaluator copies what a function closes over when it makes it, where JavaScript reads it when
/// the function is called.
fn check_captures(params: &[(Pattern, Option<Expr>)], body: &[Stmt]) -> Res<()> {
    fn walk(stmts: &[Stmt], captured: &mut HashSet<String>) -> Res<()> {
        for stmt in stmts {
            let mut declared = HashSet::new();
            match stmt {
                Stmt::Bind { pat, expr, .. } => {
                    captured_names(expr, captured);
                    pattern_names(pat, &mut declared, &mut HashSet::new());
                }
                Stmt::Assign(name, expr) => {
                    captured_names(expr, captured);
                    declared.insert(name.clone());
                }
                Stmt::Expr(expr) | Stmt::Return(expr) => captured_names(expr, captured),
                Stmt::If {
                    cond,
                    then_body,
                    else_body,
                } => {
                    captured_names(cond, captured);
                    walk(then_body, captured)?;
                    if let Some(else_body) = else_body {
                        walk(else_body, captured)?;
                    }
                }
                Stmt::Throw => {}
            }
            if declared.iter().any(|name| captured.contains(name)) {
                return Err(Fail::syntax("a name that changes after a function uses it"));
            }
        }
        Ok(())
    }
    let mut captured = HashSet::new();
    for (_, default) in params {
        if let Some(default) = default {
            captured_names(default, &mut captured);
        }
    }
    walk(body, &mut captured)
}

impl Module {
    /// Nothing of the module is read: something it does while it loads is not.
    fn unread(&mut self, fail: Fail) {
        self.load_failure.get_or_insert(fail);
    }

    /// `name` is about to be declared or assigned again. A value taken from it before is not what
    /// the new one gives, so it is not read.
    fn outdate(&mut self, name: &str) {
        let mentions = |expr: &Expr| {
            let mut read = HashSet::new();
            free_names(expr, &mut read);
            read.contains(name)
        };
        let mentioned = self.exports.iter().any(|(_, expr)| mentions(expr))
            || self.bindings.values().any(|binding| match binding {
                Binding::Expr(expr) => mentions(expr),
                Binding::DestructureProp { source, .. } => mentions(source),
                Binding::Value(_) | Binding::Opaque(_) => false,
            });
        if !mentioned {
            return;
        }
        let takes = |expr: &Expr| self.takes(expr, name, &mut HashSet::new());
        let old: Vec<String> = self
            .bindings
            .iter()
            .filter(|(other, binding)| {
                *other != name
                    && match binding {
                        Binding::Expr(expr) => takes(expr),
                        Binding::DestructureProp { source, .. } => takes(source),
                        Binding::Value(_) | Binding::Opaque(_) => false,
                    }
            })
            .map(|(other, _)| other.clone())
            .collect();
        let exported = self.exports.iter().any(|(_, expr)| takes(expr));
        let fail = Fail::syntax("a value taken from a name that changes later");
        for other in old {
            self.bindings.insert(other, Binding::Opaque(fail.clone()));
        }
        if exported {
            self.unread(fail);
        }
    }

    /// Whether evaluating `expr` reads `name`. A function does not: it reads when it is called.
    fn takes(&self, expr: &Expr, name: &str, seen: &mut HashSet<String>) -> bool {
        match expr {
            Expr::Func(_) => false,
            Expr::Ident(other) if other == name => true,
            Expr::Ident(other) => match self.bindings.get(other) {
                Some(Binding::Expr(expr)) if seen.insert(other.clone()) => {
                    self.takes(expr, name, seen)
                }
                _ => false,
            },
            Expr::Array(_) | Expr::Object(_) => {
                let mut found = false;
                each_child(expr, &mut |child| {
                    found = found || self.takes(child, name, seen);
                });
                found
            }
            _ => self.reaches(expr, name, &mut HashSet::new()),
        }
    }

    /// Whether `name` is among what `expr` reads, through functions too.
    fn reaches(&self, expr: &Expr, name: &str, seen: &mut HashSet<String>) -> bool {
        let mut read = HashSet::new();
        free_names(expr, &mut read);
        read.iter().any(|other| {
            other == name
                || matches!(self.bindings.get(other), Some(Binding::Expr(expr))
                    if seen.insert(other.clone()) && self.reaches(expr, name, seen))
        })
    }
}

// ------------------------------------------------------------------------ reading a module

fn read_module(file: &str, text: &str) -> Module {
    let mut module = Module {
        file: file.to_string(),
        bindings: HashMap::new(),
        consts: HashSet::new(),
        exports: Vec::new(),
        export_failure: None,
        load_failure: None,
        replaced_exports: false,
        shared_push: false,
        writes_modules: Vec::new(),
    };
    let toks = match lex(text) {
        Ok(t) => t,
        Err(fail) => {
            module.export_failure = Some(fail);
            module.shared_push = text.contains("push");
            return module;
        }
    };
    let writes = module_writes(&toks);
    module.shared_push = writes.shared;
    module.writes_modules = writes.through;
    let mut parser = Parser {
        toks,
        at: 0,
        depth: 0,
    };
    let mut fuel = FUEL;
    while !parser.done() {
        if parser.eat_punct(";") {
            continue;
        }
        let start = parser.at;
        match top_level_statement(&mut parser, &mut module, &mut fuel, true) {
            Ok(()) => {}
            Err(fail) => {
                // name the binding(s) the statement would have made, then skip to its end
                let names = binding_names(&parser.toks, start);
                parser.at = skip_statement(&parser.toks, start);
                // anything else may change what is read elsewhere in the module
                if names.is_empty() || !is_one_declaration(&parser.toks, start, parser.at) {
                    module.unread(fail);
                } else {
                    for name in names {
                        module.outdate(&name);
                        module.bindings.insert(name, Binding::Opaque(fail.clone()));
                    }
                }
            }
        }
    }
    for name in writes.rebound {
        if module.bindings.contains_key(&name) {
            let fail = Fail::syntax("a name a function of the module assigns");
            module.bindings.insert(name, Binding::Opaque(fail));
        }
    }
    if writes.own_exports {
        module.unread(Fail::syntax("a function changes what the module exports"));
    }
    module
}

/// Whether a top-level statement that is not read, from `start` to `end`, is one declaration and
/// nothing else, so that it affects no more than the names it declares.
fn is_one_declaration(toks: &[Tok], start: usize, end: usize) -> bool {
    let is = |i: usize, set: &[&str]| matches!(toks.get(i), Some(Tok::Punct(p)) if set.contains(p));
    if matches!(toks.get(start), Some(Tok::Ident(word)) if word == "function" || word == "async") {
        return true;
    }
    let mut depth = 0usize;
    let mut assigned = false;
    let mut i = start + 1;
    while i < end {
        match &toks[i] {
            // the body of a function runs when it is called
            Tok::Punct("{") if is(i - 1, &["=>", ")"]) => {
                let mut open = 0usize;
                while i < end {
                    if is(i, &["{"]) {
                        open += 1;
                    } else if is(i, &["}"]) {
                        open -= 1;
                        if open == 0 {
                            break;
                        }
                    }
                    i += 1;
                }
            }
            Tok::Punct("(" | "[" | "{") => depth += 1,
            Tok::Punct(")" | "]" | "}") => depth = depth.saturating_sub(1),
            Tok::Punct("=") if depth == 0 && !assigned => assigned = true,
            Tok::Punct("=" | "+=" | "-=" | "++" | "--") if assigned => return false,
            Tok::Ident(word) if !is(i - 1, &["."]) && !is(i + 1, &[":"]) => {
                let statement = matches!(
                    word.as_str(),
                    "const"
                        | "let"
                        | "var"
                        | "module"
                        | "exports"
                        | "if"
                        | "for"
                        | "while"
                        | "do"
                        | "switch"
                        | "try"
                        | "class"
                        | "throw"
                );
                // `function` begins a statement unless it is part of an expression
                let declares = word == "function"
                    && depth == 0
                    && !is(i - 1, &["=", "(", ",", ":", "[", "?", "=>"])
                    && !matches!(&toks[i - 1], Tok::Ident(before) if before == "async");
                if statement || declares {
                    return false;
                }
            }
            _ => {}
        }
        i += 1;
    }
    true
}

/// The tokens with the code of each template interpolation written out in parentheses, so a scan
/// for bindings sees it. `None`: an interpolation that cannot be read.
fn with_template_code(toks: &[Tok]) -> Option<Vec<Tok>> {
    let mut all = Vec::with_capacity(toks.len());
    for tok in toks {
        let Tok::Template(pieces) = tok else {
            all.push(tok.clone());
            continue;
        };
        all.push(Tok::Punct("("));
        for piece in pieces {
            if let TemplatePiece::Code(code) = piece {
                if code.contains("push") {
                    return None;
                }
                // code that cannot be read fails whatever runs it
                if let Ok(code) = lex(code) {
                    all.extend(with_template_code(&code)?);
                }
            }
        }
        all.push(Tok::Punct(")"));
    }
    Some(all)
}

/// The tokens of JavaScript code, with the code of each template interpolation in parentheses, or
/// `None` when some of it cannot be read.
pub(crate) fn code_tokens(text: &str) -> Option<Vec<Tok>> {
    fn expand(toks: Vec<Tok>, depth: usize, into: &mut Vec<Tok>) -> Option<()> {
        for tok in toks {
            let Tok::Template(pieces) = tok else {
                into.push(tok);
                continue;
            };
            into.push(Tok::Punct("("));
            for piece in pieces {
                if let TemplatePiece::Code(code) = piece {
                    if depth == 0 {
                        return None;
                    }
                    expand(lex(&code).ok()?, depth - 1, into)?;
                    into.push(Tok::Punct(";"));
                }
            }
            into.push(Tok::Punct(")"));
        }
        Some(())
    }
    let mut out = Vec::new();
    expand(lex(text).ok()?, 16, &mut out)?;
    Some(out)
}

/// What the functions and statements of a module change.
#[derive(Default)]
struct Writes {
    /// An array or object that outlives the call that changes it may change.
    shared: bool,
    /// Names a function assigns that it does not declare.
    rebound: Vec<String>,
    /// A function changes the module's own exports.
    own_exports: bool,
    /// Names written through, such as the `a` of `a.b = 1`, that are not locals.
    through: Vec<String>,
}

/// Methods that change the array they are called on, and those whose result is a new array.
pub(crate) const MUTATORS: &[&str] = &[
    "pop",
    "shift",
    "unshift",
    "splice",
    "sort",
    "reverse",
    "fill",
    "copyWithin",
];
const FRESH: &[&str] = &[
    "slice", "map", "filter", "concat", "split", "keys", "values", "entries",
];

/// What a module changes. A change is its function's own only when it is made to an array or object
/// that the very function body making it declares as a literal, under a name never bound or
/// assigned another way. A module is loaded once, so a closure that changes one from outside it
/// changes what later calls read.
fn module_writes(toks: &[Tok]) -> Writes {
    let mut writes = Writes::default();
    let Some(toks) = with_template_code(toks) else {
        writes.shared = true;
        return writes;
    };
    let punct = |i: usize, p: &str| matches!(toks.get(i), Some(Tok::Punct(q)) if *q == p);
    let any = |i: usize, set: &[&str]| set.iter().any(|p| punct(i, p));
    let word = |i: usize| match toks.get(i) {
        Some(Tok::Ident(n)) => Some(n.as_str()),
        _ => None,
    };
    let member = |i: usize| i > 0 && any(i - 1, &[".", "?."]);
    // a token that can end a value, so that a `[` after it is an index
    let value_end = |i: usize| word(i).is_some() || any(i, &[")", "]"]);

    // where each bracket closes and opens
    let mut closes = vec![toks.len(); toks.len()];
    let mut opens = vec![0; toks.len()];
    let mut open: Vec<usize> = Vec::new();
    for (i, start) in opens.iter_mut().enumerate() {
        if any(i, &["(", "[", "{"]) {
            open.push(i);
        } else if any(i, &[")", "]", "}"]) {
            if let Some(at) = open.pop() {
                closes[at] = i;
                *start = at;
            }
        }
    }

    // names bound some other way than a declaration, and the functions: the braces of each body,
    // the extent of each body that is an expression, and the parameters of each
    let mut other: HashSet<&str> = HashSet::new();
    let mut bodies: HashSet<usize> = HashSet::new();
    let mut functions: Vec<(usize, usize)> = Vec::new();
    // destructured declarations, and whether each takes from another module
    let mut patterns: Vec<(usize, usize, bool)> = Vec::new();
    // `(parameters, body)`: where each starts
    let mut parameter_lists: Vec<(usize, usize, usize)> = Vec::new();
    for (i, &close) in closes.iter().enumerate() {
        if punct(i, "=>") {
            if punct(i + 1, "{") {
                bodies.insert(i + 1);
            } else {
                functions.push((i + 1, expression_end(&toks, i + 1)));
            }
            if i > 0 && word(i - 1).is_some() {
                parameter_lists.push((i - 1, i, i + 1));
            }
        }
        if !any(i, &["(", "[", "{"]) {
            continue;
        }
        let before = i.checked_sub(1).and_then(word);
        let control = matches!(before, Some("if" | "while" | "for" | "switch"));
        let parameters = punct(i, "(")
            && (before == Some("function")
                || i.checked_sub(2).and_then(word) == Some("function")
                || punct(close + 1, "=>")
                // a method, whatever its key is, and the binding of a `catch`
                || (punct(close + 1, "{") && !control));
        if parameters && punct(close + 1, "{") && before != Some("catch") {
            bodies.insert(close + 1);
        }
        if parameters {
            let body = close + 1 + usize::from(punct(close + 1, "=>"));
            parameter_lists.push((i + 1, close, body));
        }
        let pattern = !punct(i, "(")
            && (matches!(before, Some("const" | "let" | "var"))
                // a destructuring assignment, or the target of a loop
                || punct(close + 1, "=")
                || matches!(word(close + 1), Some("of" | "in")));
        if parameters || pattern {
            other.extend((i + 1..close).filter_map(word));
        }
        if matches!(before, Some("const" | "let" | "var")) {
            let from_module = punct(close + 1, "=") && word(close + 2) == Some("require");
            patterns.push((i, close, from_module));
        }
    }
    functions.extend(bodies.iter().map(|body| (*body, closes[*body])));
    functions.sort_unstable();
    // the innermost function of each token, named by where it starts
    let mut inside: Vec<Option<usize>> = vec![None; toks.len()];
    for &(start, end) in &functions {
        for slot in &mut inside[start.min(toks.len())..end.min(toks.len())] {
            *slot = Some(start);
        }
    }

    // the names each function declares, by where it starts
    let mut locals: HashMap<usize, HashSet<&str>> = HashMap::new();
    for &(from, to, body) in &parameter_lists {
        locals
            .entry(body)
            .or_default()
            .extend((from..to).filter_map(word));
    }
    // the names bound to another module
    let mut required: HashSet<&str> = HashSet::new();
    for (i, around) in inside.iter().enumerate().skip(1) {
        let Some(name) = word(i) else { continue };
        let declares = matches!(
            word(i - 1),
            Some("const" | "let" | "var" | "function" | "class")
        );
        if let (true, Some(function)) = (declares, *around) {
            locals.entry(function).or_default().insert(name);
        }
        if punct(i + 1, "=") && word(i + 2) == Some("require") {
            required.insert(name);
        }
    }
    for &(from, to, from_module) in &patterns {
        let names = (from + 1..to).filter_map(word);
        if from_module {
            required.extend(names.clone());
        }
        if let Some(function) = inside[from] {
            locals.entry(function).or_default().extend(names);
        }
    }
    // every name the module declares or takes as a parameter
    let declared_here: HashSet<&str> = (1..toks.len())
        .filter(|i| {
            matches!(
                word(i - 1),
                Some("const" | "let" | "var" | "function" | "class")
            )
        })
        .filter_map(word)
        .chain(locals.values().flatten().copied())
        .chain(
            patterns
                .iter()
                .flat_map(|&(from, to, _)| (from + 1..to).filter_map(word)),
        )
        .collect();
    let local = |name: &str, at: usize| {
        functions.iter().any(|&(start, end)| {
            start <= at && at < end && locals.get(&start).is_some_and(|l| l.contains(name))
        })
    };

    // the receivers: the token of each `name` in a change such as `name.push(` or `name.a = 1`
    let mut changed: Vec<usize> = Vec::new();
    // a change to the object whose expression ends at `end`
    let through = |writes: &mut Writes, changed: &mut Vec<usize>, mut end: usize| {
        let mut deep = false;
        loop {
            if word(end).is_some() && member(end) && end >= 2 {
                end -= 2;
            } else if punct(end, "]") && opens[end] > 0 && value_end(opens[end] - 1) {
                end = opens[end] - 1;
            } else {
                break;
            }
            deep = true;
        }
        // at the top of the module these add to its exports, and are read
        let exports = matches!(word(end), Some("module" | "exports" | "this"));
        if exports && inside[end].is_none() {
            return;
        }
        writes.own_exports |= exports;
        match word(end) {
            Some(name) => {
                if required.contains(name) {
                    writes.through.push("require".to_string());
                } else if !local(name, end) {
                    writes.through.push(name.to_string());
                }
                if deep {
                    writes.shared = true;
                } else {
                    // `name` is changed directly
                    changed.push(end);
                }
            }
            None => {
                if punct(end, ")") && word(opens[end].saturating_sub(1)) == Some("require") {
                    writes.through.push("require".to_string());
                }
                writes.shared = true;
            }
        }
    };
    // a plain assignment to the name at `at`
    let rebinds = |writes: &mut Writes, at: usize| {
        if let Some(name) = word(at) {
            if inside[at].is_some() && !local(name, at) {
                writes.rebound.push(name.to_string());
            }
        }
    };
    for (i, tok) in toks.iter().enumerate() {
        match tok {
            Tok::Ident(n) if n == "push" && member(i) => match i.checked_sub(2) {
                Some(at) if !member(at) && punct(i + 1, "(") && word(at).is_some() => {
                    changed.push(at)
                }
                _ => writes.shared = true,
            },
            Tok::Str(s) if s == "push" && i > 0 && punct(i - 1, "[") => writes.shared = true,
            // whoever is handed the exports can change them
            Tok::Ident(n)
                if (n == "exports" || n == "this")
                    && (!member(i) || (i >= 2 && word(i - 2) == Some("module")))
                    && !any(i + 1, &[".", "[", "=", ":"]) =>
            {
                writes.own_exports = true;
            }
            Tok::Ident(n)
                if MUTATORS.contains(&n.as_str()) && member(i) && punct(i + 1, "(") && i >= 2 =>
            {
                let object = i - 2;
                let fresh = if punct(object, ")") {
                    let call = opens[object].saturating_sub(1);
                    member(call) && word(call).is_some_and(|w| FRESH.contains(&w))
                } else {
                    // an array literal, not an index
                    punct(object, "]") && !opens[object].checked_sub(1).is_some_and(value_end)
                };
                // on a name this module does not declare, it is a function of another one
                let elsewhere = !member(object)
                    && word(object).is_some_and(|name| {
                        required.contains(name) || !declared_here.contains(name)
                    });
                if !fresh && !elsewhere {
                    // an array method cannot replace a module's exports
                    let others = writes.through.len();
                    through(&mut writes, &mut changed, object);
                    writes.through.truncate(others);
                }
            }
            Tok::Ident(n)
                if n == "Object"
                    && punct(i + 1, ".")
                    && matches!(
                        word(i + 2),
                        Some("assign" | "defineProperty" | "defineProperties" | "setPrototypeOf")
                    )
                    && !any(i + 4, &["{", "["]) =>
            {
                if word(i + 4).is_some() && any(i + 5, &[",", ")"]) {
                    through(&mut writes, &mut changed, i + 4);
                } else {
                    writes.shared = true;
                }
            }
            Tok::Ident(n) if n == "delete" && !member(i) && !punct(i + 1, ":") => {
                writes.shared = true;
            }
            Tok::Punct(op @ ("=" | "+=" | "-=" | "++" | "--" | "<=" | ">=")) if i > 0 => {
                // the operators of a compound assignment, such as `||=` or `<<=`
                let mut start = i;
                while start > 0
                    && any(
                        start - 1,
                        &["*", "/", "%", "&", "|", "^", "<", ">", "||", "&&", "??"],
                    )
                {
                    start -= 1;
                }
                if matches!(*op, "<=" | ">=") && start == i {
                    continue;
                }
                // `++x`
                if matches!(*op, "++" | "--") && !value_end(i - 1) {
                    if any(i + 2, &[".", "["]) {
                        writes.shared = true;
                    } else {
                        rebinds(&mut writes, i + 1);
                    }
                    continue;
                }
                let Some(target) = start.checked_sub(1) else {
                    continue;
                };
                if word(target).is_some() && !member(target) {
                    let declaration = matches!(
                        target.checked_sub(1).and_then(word),
                        Some("const" | "let" | "var")
                    ) || parameter_lists
                        .iter()
                        .any(|&(from, to, _)| from <= target && target < to);
                    if !declaration {
                        rebinds(&mut writes, target);
                    }
                } else if word(target).is_some() {
                    through(&mut writes, &mut changed, target.saturating_sub(2));
                } else if punct(target, "]") && opens[target].checked_sub(1).is_some_and(value_end)
                {
                    through(&mut writes, &mut changed, opens[target] - 1);
                } else if any(target, &["]", "}"]) {
                    let from = opens[target];
                    if !matches!(
                        from.checked_sub(1).and_then(word),
                        Some("const" | "let" | "var")
                    ) {
                        for at in from + 1..target {
                            rebinds(&mut writes, at);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if changed.is_empty() {
        return writes;
    }
    let names: HashSet<&str> = changed.iter().filter_map(|at| word(*at)).collect();

    // each declaration: its name, its token and the brace around it
    let mut declared: Vec<(&str, usize, usize)> = Vec::new();
    let mut braces: Vec<usize> = Vec::new();
    for i in 0..toks.len() {
        if punct(i, "{") {
            braces.push(i);
        } else if punct(i, "}") {
            braces.pop();
        }
        let Some(name) = word(i).filter(|n| names.contains(n) && !member(i)) else {
            continue;
        };
        match i.checked_sub(1).and_then(word) {
            Some("const" | "let") => {
                let literal = punct(i + 1, "=")
                    && any(i + 2, &["[", "{"])
                    // the literal is the whole value: not `[list][0]`
                    && matches!(
                        toks.get(closes[i + 2] + 1),
                        None | Some(Tok::Ident(_) | Tok::Punct(";" | "}"))
                    );
                let in_function = inside[i].is_some_and(|start| bodies.contains(&start));
                match braces.last() {
                    Some(brace) if literal && in_function => declared.push((name, i, *brace)),
                    _ => writes.shared = true,
                }
            }
            Some("var" | "function" | "class") => writes.shared = true,
            _ => {
                // `=`, a compound assignment such as `||=`, `++`, or a loop target
                let mut end = i + 1;
                while any(
                    end,
                    &[
                        "*", "/", "%", "+", "-", "&", "|", "^", "<", ">", "||", "&&", "??",
                    ],
                ) {
                    end += 1;
                }
                if punct(end, "=")
                    || (end > i + 1 && any(end, &["<=", ">="]))
                    || any(i + 1, &["+=", "-=", "++", "--", "=>"])
                    || matches!(word(i + 1), Some("of" | "in"))
                {
                    writes.shared = true;
                }
            }
        }
    }
    writes.shared |= changed.iter().any(|&at| {
        let name = word(at).unwrap_or_default();
        other.contains(name)
            || !declared.iter().any(|&(declares, declaration, brace)| {
                declares == name
                    && declaration < at
                    && at < closes[brace]
                    && inside[declaration] == inside[at]
            })
    });
    writes
}

/// Where the expression body of an arrow that starts at `start` ends, or later: at a `,`, a `;`,
/// a bracket it did not open, or a word that must begin another statement.
fn expression_end(toks: &[Tok], start: usize) -> usize {
    let mut depth = 0usize;
    for (i, tok) in toks.iter().enumerate().skip(start) {
        match tok {
            Tok::Punct("(" | "[" | "{") => depth += 1,
            Tok::Punct(")" | "]" | "}") if depth > 0 => depth -= 1,
            Tok::Punct(")" | "]" | "}") => return i,
            Tok::Punct("," | ";") if depth == 0 => return i,
            Tok::Ident(word)
                if depth == 0
                    && i > start
                    && !matches!(word.as_str(), "in" | "instanceof")
                    && match &toks[i - 1] {
                        Tok::Punct(p) => matches!(*p, ")" | "]" | "}"),
                        Tok::Ident(before) => !matches!(
                            before.as_str(),
                            "typeof"
                                | "new"
                                | "await"
                                | "void"
                                | "delete"
                                | "yield"
                                | "async"
                                | "function"
                                | "class"
                        ),
                        _ => true,
                    } =>
            {
                return i
            }
            _ => {}
        }
    }
    toks.len()
}

fn binding_names(toks: &[Tok], start: usize) -> Vec<String> {
    let start = match (toks.get(start), toks.get(start + 1)) {
        (Some(Tok::Ident(a)), Some(Tok::Ident(b))) if a == "async" && b == "function" => start + 1,
        _ => start,
    };
    match (toks.get(start), toks.get(start + 1)) {
        (Some(Tok::Ident(k)), Some(Tok::Ident(n)))
            if matches!(k.as_str(), "const" | "let" | "var" | "function") =>
        {
            vec![n.clone()]
        }
        (Some(Tok::Ident(k)), Some(Tok::Punct("{" | "[")))
            if matches!(k.as_str(), "const" | "let" | "var") =>
        {
            let mut names = Vec::new();
            let mut depth = 0i32;
            let mut i = start + 1;
            let mut in_default = false;
            while let Some(tok) = toks.get(i) {
                match tok {
                    Tok::Punct("{" | "[") => {
                        depth += 1;
                        in_default = false;
                    }
                    Tok::Punct("}" | "]") => {
                        depth -= 1;
                        in_default = false;
                        if depth == 0 {
                            break;
                        }
                    }
                    Tok::Punct(",") => in_default = false,
                    Tok::Punct("=") => in_default = true,
                    Tok::Ident(n)
                        if depth >= 1
                            && !in_default
                            && !matches!(toks.get(i + 1), Some(Tok::Punct(":"))) =>
                    {
                        names.push(n.clone());
                    }
                    _ => {}
                }
                i += 1;
            }
            names
        }
        _ => Vec::new(),
    }
}

/// The index after the statement starting at `start`: past a `;` or a closing brace at depth 0.
fn skip_statement(toks: &[Tok], start: usize) -> usize {
    let mut depth = 0i32;
    let mut i = start;
    while let Some(tok) = toks.get(i) {
        match tok {
            Tok::Punct("(" | "[" | "{") => depth += 1,
            Tok::Punct(")" | "]") => depth -= 1,
            Tok::Punct("}") => {
                depth -= 1;
                if depth <= 0 {
                    let function_like = matches!(
                        toks.get(start),
                        Some(Tok::Ident(k)) if matches!(k.as_str(), "async" | "function" | "class" | "if" | "for" | "while" | "switch" | "try")
                    );
                    if function_like {
                        return i + 1;
                    }
                }
            }
            Tok::Punct(";") if depth <= 0 => return i + 1,
            _ => {}
        }
        i += 1;
    }
    toks.len()
}

fn eval_in_module(module: &Module, expr: &Expr, fuel: &mut usize) -> Res<Value> {
    let names: [String; 0] = [];
    let mut run = Run {
        names: &names,
        modules: std::slice::from_ref(module),
        fuel: *fuel,
        depth: 0,
        // the whole module is not read yet
        shared_push: true,
        call: 0,
        resolve: None,
        reads: Vec::new(),
    };
    let result = run.eval(expr, &Env::root(), Some(0));
    *fuel = run.fuel;
    result
}

/// The names a skipped `if` branch assigns, when it does nothing but assign names.
fn assigned_names(toks: &[Tok]) -> Option<Vec<String>> {
    let mut parser = Parser {
        toks: toks.to_vec(),
        at: 0,
        depth: 0,
    };
    let braced = parser.eat_punct("{");
    let mut names = Vec::new();
    while !parser.done() && !(braced && parser.is_punct("}")) {
        if parser.eat_punct(";") {
            continue;
        }
        names.push(parser.ident().ok()?);
        parser.expect_punct("=").ok()?;
        parser.expr().ok()?;
        parser.end_statement().ok()?;
    }
    Some(names)
}

fn top_level_block_or_stmt(
    parser: &mut Parser,
    module: &mut Module,
    fuel: &mut usize,
    active: bool,
) -> Res<()> {
    if parser.depth >= MAX_PARSE_DEPTH {
        return Err(Fail::new(
            HelperReasonKind::LimitExceeded,
            "expression nested too deeply",
        ));
    }
    parser.depth += 1;
    let res = if parser.eat_punct("{") {
        let mut out = Ok(());
        while !parser.eat_punct("}") {
            if parser.done() {
                out = Err(Fail::syntax("unterminated block"));
                break;
            }
            if parser.eat_punct(";") {
                continue;
            }
            if let Err(e) = top_level_statement(parser, module, fuel, active) {
                out = Err(e);
                break;
            }
        }
        out
    } else {
        top_level_statement(parser, module, fuel, active)
    };
    parser.depth -= 1;
    res
}

fn skip_top_branch(parser: &mut Parser) -> Res<(usize, usize)> {
    let from = parser.at;
    if parser.eat_punct("{") {
        let mut depth = 1usize;
        while depth > 0 {
            match parser.peek() {
                Some(Tok::Punct("{")) => depth += 1,
                Some(Tok::Punct("}")) => depth -= 1,
                None => return Err(Fail::syntax("unterminated block")),
                _ => {}
            }
            parser.at += 1;
        }
        return Ok((from, parser.at));
    }
    parser.at = skip_statement(&parser.toks, from);
    Ok((from, parser.at))
}

fn top_level_statement(
    parser: &mut Parser,
    module: &mut Module,
    fuel: &mut usize,
    active: bool,
) -> Res<()> {
    // a directive such as `"use strict"`
    if matches!(parser.peek(), Some(Tok::Str(_)))
        && matches!(
            parser.peek_at(1),
            None | Some(Tok::Ident(_) | Tok::Punct(";"))
        )
    {
        parser.at += 1;
        return parser.end_statement();
    }
    if parser.is_ident("const") || parser.is_ident("let") || parser.is_ident("var") {
        let is_const = parser.is_ident("const");
        let is_var = parser.is_ident("var");
        parser.at += 1;
        let pat = parser.pattern()?;
        let mut initialised = true;
        let expr = if !is_const
            && matches!(pat, Pattern::Ident(_))
            && (parser.is_punct(";") || parser.is_punct("}") || parser.done())
        {
            initialised = false;
            Expr::Undefined
        } else {
            parser.expect_punct("=")?;
            parser.expr()?
        };
        parser.end_statement()?;
        // inside a block, `const` and `let` are not the module's
        if !is_var && parser.depth > 0 {
            return Err(Fail::syntax("a declaration inside a block"));
        }
        // `var x;` leaves an earlier `x` as it was
        if matches!(&pat, Pattern::Ident(name) if !initialised && module.bindings.contains_key(name))
        {
            return Ok(());
        }
        if active {
            match &pat {
                Pattern::Ident(name) => module.outdate(name),
                Pattern::Object(props) => {
                    for prop in props {
                        module.outdate(&prop.binding);
                    }
                }
            }
            match pat {
                Pattern::Ident(name) => {
                    if is_const {
                        module.consts.insert(name.clone());
                    } else {
                        module.consts.remove(&name);
                    }
                    module.bindings.insert(name, Binding::Expr(expr));
                }
                Pattern::Object(props) => {
                    for prop in props {
                        if is_const {
                            module.consts.insert(prop.binding.clone());
                        } else {
                            module.consts.remove(&prop.binding);
                        }
                        module.bindings.insert(
                            prop.binding,
                            Binding::DestructureProp {
                                source: expr.clone(),
                                key: prop.key,
                                default: prop.default,
                            },
                        );
                    }
                }
            }
        }
        return Ok(());
    }
    if parser.is_ident("function") {
        parser.at += 1;
        let name = parser.ident()?;
        let func = parser.function_rest(name.clone())?;
        if active {
            // a first declaration is hoisted above everything that reads it
            if module.bindings.contains_key(&name) {
                module.outdate(&name);
            }
            module.consts.remove(&name);
            module.bindings.insert(name, Binding::Expr(func));
        }
        return Ok(());
    }
    if parser.is_ident("if") {
        parser.at += 1;
        parser.expect_punct("(")?;
        let cond = parser.expr()?;
        parser.expect_punct(")")?;
        if !active {
            top_level_block_or_stmt(parser, module, fuel, false)?;
            if parser.is_ident("else") {
                parser.at += 1;
                top_level_block_or_stmt(parser, module, fuel, false)?;
            }
            return Ok(());
        }
        match eval_in_module(module, &cond, fuel) {
            Ok(val) => {
                let take_then = val.truthy();
                top_level_block_or_stmt(parser, module, fuel, take_then)?;
                if parser.is_ident("else") {
                    parser.at += 1;
                    top_level_block_or_stmt(parser, module, fuel, !take_then)?;
                }
                return Ok(());
            }
            Err(fail) => {
                let (from, to) = skip_top_branch(parser)?;
                let mut touched = assigned_names(&parser.toks[from..to]);
                if parser.is_ident("else") {
                    parser.at += 1;
                    let (from, to) = skip_top_branch(parser)?;
                    let other = assigned_names(&parser.toks[from..to]);
                    touched = touched.zip(other).map(|(mut names, other)| {
                        names.extend(other);
                        names
                    });
                }
                match touched {
                    Some(names) if !names.is_empty() => {
                        for name in names {
                            module.outdate(&name);
                            module.bindings.insert(name, Binding::Opaque(fail.clone()));
                        }
                    }
                    _ => module.unread(fail),
                }
                return Ok(());
            }
        }
    }
    if parser.is_ident("throw") {
        parser.at = expression_end(&parser.toks, parser.at + 1);
        parser.eat_punct(";");
        // a guard whose branch is not taken changes nothing; one that is taken stops the module
        // while it loads, as Dataform would
        if active && module.load_failure.is_none() {
            module.load_failure = Some(Fail::new(
                HelperReasonKind::Throws,
                "the module throws while it loads",
            ));
        }
        return Ok(());
    }
    if parser.is_ident("module") || parser.is_ident("exports") {
        let whole = parser.is_ident("module");
        parser.at += 1;
        if whole {
            parser.expect_punct(".")?;
            if !parser.is_ident("exports") {
                return Err(Fail::syntax("module member"));
            }
            parser.at += 1;
        }
        if parser.eat_punct(".") {
            let member = parser.ident()?;
            parser.expect_punct("=")?;
            let expr = parser.expr()?;
            parser.end_statement()?;
            // `exports.a` is not an export once `module.exports` is another object
            if active && (whole || !module.replaced_exports) {
                module.exports.retain(|(n, _)| *n != member);
                module.exports.push((member, expr));
            }
            return Ok(());
        }
        if !whole {
            return Err(Fail::syntax("exports"));
        }
        parser.expect_punct("=")?;
        let expr = parser.expr()?;
        parser.end_statement()?;
        if active {
            module.exports.clear();
            module.replaced_exports = true;
            match expr {
                Expr::Object(props) => {
                    for (name, value) in props {
                        module.exports.retain(|(n, _)| *n != name);
                        module.exports.push((name, value));
                    }
                }
                _ => {
                    module.export_failure = Some(Fail::syntax("module.exports is not an object"));
                }
            }
        }
        return Ok(());
    }
    if matches!(parser.peek(), Some(Tok::Ident(_)))
        && matches!(parser.peek_at(1), Some(Tok::Punct("=")))
    {
        let name = parser.ident()?;
        parser.expect_punct("=")?;
        let expr = parser.expr()?;
        parser.end_statement()?;
        if active {
            if module.consts.contains(&name) {
                return Err(Fail::syntax("assignment to const"));
            }
            if !module.bindings.contains_key(&name) {
                return Err(Fail::new(
                    HelperReasonKind::UnknownIdentifier,
                    format!("`{name}` is not defined by the module"),
                ));
            }
            let value = eval_in_module(module, &expr, fuel);
            module.outdate(&name);
            match value {
                Ok(value) => {
                    module.bindings.insert(name, Binding::Value(value));
                }
                Err(fail) => {
                    module.bindings.insert(name, Binding::Opaque(fail));
                }
            }
        }
        return Ok(());
    }
    let word = match parser.peek() {
        Some(Tok::Ident(n)) => n.clone(),
        Some(Tok::Punct(p)) => (*p).to_string(),
        _ => "statement".into(),
    };
    Err(Fail::syntax(format!("statement `{word}`")))
}

// ------------------------------------------------------------------------ interpreter

/// The SQL of the table the arguments of one `ref()` call name, when they name one.
pub(crate) type Resolve<'a> = &'a dyn Fn(&str) -> Option<String>;

struct Run<'a> {
    names: &'a [String],
    modules: &'a [Module],
    fuel: usize,
    depth: usize,
    shared_push: bool,
    /// The call being evaluated (0 outside every function).
    call: usize,
    resolve: Option<Resolve<'a>>,
    /// The arguments of each `ref()` called.
    reads: Vec<String>,
}

#[derive(Default)]
struct Frame {
    vars: HashMap<String, Value>,
    consts: HashSet<String>,
}

enum Flow {
    Next,
    Return(Value),
}

/// The number of the next call.
static CALLS: AtomicUsize = AtomicUsize::new(1);

fn build_env(frames: &[Frame], parent: &Arc<Env>, call: usize) -> Arc<Env> {
    let mut env = Arc::clone(parent);
    for frame in frames {
        env = Arc::new(Env {
            vars: frame.vars.clone(),
            call,
            parent: Some(env),
        });
    }
    env
}

fn site(module: Option<&Module>, function: &str) -> Option<(String, String)> {
    module.map(|m| (m.file.clone(), function.to_string()))
}

impl Run<'_> {
    fn tick(&mut self) -> Res<()> {
        if self.fuel == 0 {
            return Err(Fail::new(HelperReasonKind::LimitExceeded, "step limit"));
        }
        self.fuel -= 1;
        Ok(())
    }

    fn module(&self, index: usize) -> &Module {
        &self.modules[index]
    }

    /// A name in scope: locals, then the module's own bindings, then (at the top) a module name.
    fn lookup(&mut self, name: &str, env: &Arc<Env>, module: Option<usize>) -> Res<Value> {
        if let Some((value, call)) = env.get(name) {
            // a closure keeps what it captured alive between calls
            if self.shared_push
                && call != self.call
                && matches!(value, Value::Array(_) | Value::Object(_))
            {
                return Err(Fail::new(
                    HelperReasonKind::UnsupportedCall,
                    "a value a closure keeps that a change may reach",
                ));
            }
            return Ok(value);
        }
        if let Some(index) = module {
            let binding = self.module(index).bindings.get(name).cloned();
            return match binding {
                Some(Binding::Expr(expr)) => {
                    let value = self
                        .eval(&expr, &Env::root(), Some(index))
                        .map_err(|mut f| {
                            f.site.get_or_insert_with(|| {
                                (self.module(index).file.clone(), name.into())
                            });
                            f
                        })?;
                    self.module_value(index, name, value)
                }
                Some(Binding::Value(value)) => self.module_value(index, name, value),
                Some(Binding::DestructureProp {
                    source,
                    key,
                    default,
                }) => {
                    let obj = self
                        .eval(&source, &Env::root(), Some(index))
                        .map_err(|mut f| {
                            f.site.get_or_insert_with(|| {
                                (self.module(index).file.clone(), name.into())
                            });
                            f
                        })?;
                    if matches!(obj, Value::Null | Value::Undefined) {
                        let mut fail = Fail::new(
                            HelperReasonKind::NonScalarResult,
                            "cannot destructure null or undefined",
                        );
                        fail.site = site(Some(self.module(index)), name);
                        return Err(fail);
                    }
                    let extracted = self.member(obj, &key)?;
                    let value = if matches!(extracted, Value::Undefined) {
                        match default {
                            Some(def) => self.eval(&def, &Env::root(), Some(index))?,
                            None => Value::Undefined,
                        }
                    } else {
                        extracted
                    };
                    self.module_value(index, name, value)
                }
                Some(Binding::Opaque(mut fail)) => {
                    fail.site = site(Some(self.module(index)), name);
                    Err(fail)
                }
                None => Err(Fail::new(
                    HelperReasonKind::UnknownIdentifier,
                    format!("`{name}` is not defined by the module"),
                )),
            };
        }
        if module.is_none() && name == "ref" && self.resolve.is_some() {
            return Ok(Value::Ref);
        }
        match self.names.iter().position(|n| n == name) {
            Some(index) => Ok(Value::Module(index)),
            None => Err(Fail::new(
                HelperReasonKind::UnknownIdentifier,
                format!("`{name}` is not an includes module"),
            )),
        }
    }

    /// What a binding or export of a module gives. A module is loaded once, so when some change
    /// could reach it, what an array or object holds depends on what ran before.
    fn module_value(&self, module: usize, name: &str, value: Value) -> Res<Value> {
        if self.shared_push && matches!(value, Value::Array(_) | Value::Object(_)) {
            let mut fail = Fail::new(
                HelperReasonKind::UnsupportedCall,
                "a module value that a change elsewhere may reach",
            );
            fail.site = site(Some(self.module(module)), name);
            return Err(fail);
        }
        Ok(named(value, name))
    }

    fn member(&mut self, object: Value, name: &str) -> Res<Value> {
        match object {
            Value::Module(index) => {
                if let Some(fail) = &self.module(index).load_failure {
                    let mut fail = fail.clone();
                    fail.site = Some((self.module(index).file.clone(), name.to_string()));
                    return Err(fail);
                }
                let found = self
                    .module(index)
                    .exports
                    .iter()
                    .find(|(n, _)| n == name)
                    .map(|(_, e)| e.clone());
                match found {
                    Some(expr) => {
                        let value =
                            self.eval(&expr, &Env::root(), Some(index))
                                .map_err(|mut f| {
                                    f.site.get_or_insert_with(|| {
                                        (self.module(index).file.clone(), name.into())
                                    });
                                    f
                                })?;
                        self.module_value(index, name, value)
                    }
                    None => {
                        let file = self.module(index).file.clone();
                        let mut fail =
                            self.module(index)
                                .export_failure
                                .clone()
                                .unwrap_or_else(|| {
                                    Fail::new(
                                        HelperReasonKind::NotExported,
                                        format!("the module exports no `{name}`"),
                                    )
                                });
                        fail.site = Some((file, name.to_string()));
                        Err(fail)
                    }
                }
            }
            Value::Object(map) => match map.get(name) {
                Some(value) => Ok(value.clone()),
                // every object has these from its prototype
                None if PROTOTYPE_MEMBERS.contains(&name) => Err(Fail::new(
                    HelperReasonKind::UnsupportedCall,
                    format!("`{name}` of an object's prototype"),
                )),
                None => Ok(Value::Undefined),
            },
            Value::Array(items) if name == "length" => Ok(Value::Num(lock(&items).len() as f64)),
            Value::Str(s) if name == "length" => Ok(Value::Num(s.encode_utf16().count() as f64)),
            _ => Err(Fail::new(
                HelperReasonKind::NonScalarResult,
                format!("a property `{name}` of a value that has none"),
            )),
        }
    }

    fn eval(&mut self, expr: &Expr, env: &Arc<Env>, module: Option<usize>) -> Res<Value> {
        self.tick()?;
        Ok(match expr {
            Expr::Str(s) => Value::Str(s.clone()),
            Expr::Num(n) => Value::Num(*n),
            Expr::Bool(b) => Value::Bool(*b),
            Expr::Null => Value::Null,
            Expr::Undefined => Value::Undefined,
            Expr::Ident(name) => self.lookup(name, env, module)?,
            Expr::Template(parts) => {
                let mut out = String::new();
                for part in parts {
                    match part {
                        TemplatePart::Text(t) => out.push_str(t),
                        TemplatePart::Expr(e) => {
                            let value = self.eval(e, env, module)?;
                            out.push_str(&value.scalar_text().ok_or_else(|| {
                                Fail::new(
                                    HelperReasonKind::NonScalarResult,
                                    "a template part that is not text, a number or a boolean",
                                )
                            })?);
                        }
                    }
                }
                Value::Str(out)
            }
            Expr::Array(items) => array(
                items
                    .iter()
                    .map(|e| self.eval(e, env, module))
                    .collect::<Res<_>>()?,
            ),
            Expr::Regex(source, flags) => Value::Regex(source.clone(), flags.clone()),
            Expr::Object(props) => {
                let mut map = IndexMap::new();
                for (key, e) in props {
                    let value = self.eval(e, env, module)?;
                    map.insert(key.clone(), named(value, key));
                }
                Value::Object(map)
            }
            Expr::Member(object, name) => {
                let object = self.eval(object, env, module)?;
                self.member(object, name)?
            }
            Expr::Index(object, index) => {
                let object = self.eval(object, env, module)?;
                let index = self.eval(index, env, module)?;
                match (&object, &index) {
                    (Value::Array(items), Value::Num(n)) if n.fract() == 0.0 && *n >= 0.0 => {
                        lock(items)
                            .get(*n as usize)
                            .cloned()
                            .unwrap_or(Value::Undefined)
                    }
                    (Value::Object(_), Value::Num(n)) => {
                        let key = number_text(*n);
                        self.member(object, &key)?
                    }
                    (_, Value::Str(key)) => self.member(object, key)?,
                    _ => {
                        return Err(Fail::syntax(
                            "an index that is not a text key or a position",
                        ))
                    }
                }
            }
            Expr::Func(def) => Value::Func(Closure {
                name: def.name.clone(),
                def: Arc::clone(def),
                module: module.unwrap_or(usize::MAX),
                env: Arc::clone(env),
            }),
            Expr::Unary(op, operand) => {
                let value = self.eval(operand, env, module)?;
                match (*op, value) {
                    ("!", v) => Value::Bool(!v.truthy()),
                    ("-", Value::Num(n)) => Value::Num(-n),
                    ("+", Value::Num(n)) => Value::Num(n),
                    _ => {
                        return Err(Fail::new(
                            HelperReasonKind::NonScalarResult,
                            "a numeric operator on a value that is not a number",
                        ))
                    }
                }
            }
            Expr::Cond(test, yes, no) => {
                if self.eval(test, env, module)?.truthy() {
                    self.eval(yes, env, module)?
                } else {
                    self.eval(no, env, module)?
                }
            }
            Expr::Binary(op, left, right) => {
                let l = self.eval(left, env, module)?;
                match *op {
                    "&&" => {
                        return if l.truthy() {
                            self.eval(right, env, module)
                        } else {
                            Ok(l)
                        }
                    }
                    "||" => {
                        return if l.truthy() {
                            Ok(l)
                        } else {
                            self.eval(right, env, module)
                        }
                    }
                    _ => {}
                }
                let r = self.eval(right, env, module)?;
                binary(op, l, r)?
            }
            Expr::Call(callee, args) => self.call(callee, args, env, module)?,
        })
    }

    fn call(
        &mut self,
        callee: &Expr,
        args: &[Expr],
        env: &Arc<Env>,
        module: Option<usize>,
    ) -> Res<Value> {
        let mut values = Vec::with_capacity(args.len());
        if let Expr::Ident(name) = callee {
            if GLOBAL_CONVERSIONS.contains(&name.as_str())
                && env.get(name).is_none()
                && !module.is_some_and(|i| self.module(i).bindings.contains_key(name))
            {
                for arg in args {
                    values.push(self.eval(arg, env, module)?);
                }
                return conversion(name, values.into_iter().next());
            }
        }
        let function = if let Expr::Member(object, name) = callee {
            if matches!(object.as_ref(), Expr::Ident(id) if id == "Object")
                && matches!(name.as_str(), "keys" | "values" | "entries")
                && env.get("Object").is_none()
                && !module.is_some_and(|i| self.module(i).bindings.contains_key("Object"))
            {
                for arg in args {
                    values.push(self.eval(arg, env, module)?);
                }
                return self.object_builtin(name, values);
            }
            let object = self.eval(object, env, module)?;
            if matches!(
                object,
                Value::Str(_) | Value::Array(_) | Value::Num(_) | Value::Bool(_)
            ) {
                for arg in args {
                    values.push(self.eval(arg, env, module)?);
                }
                return self.method(object, name, values);
            }
            self.member(object, name)?
        } else {
            self.eval(callee, env, module)?
        };
        for arg in args {
            values.push(self.eval(arg, env, module)?);
        }
        match function {
            Value::Func(closure) => self.apply(&closure, values),
            Value::Ref => self.call_ref(values),
            _ => Err(Fail::new(
                HelperReasonKind::UnsupportedCall,
                match callee {
                    Expr::Member(_, name) => format!("`{name}` is not a function of the module"),
                    Expr::Ident(name) => format!("`{name}` is not a function"),
                    _ => "a call of a value that is not a function".into(),
                },
            )),
        }
    }

    fn bind_pattern(
        &mut self,
        pat: &Pattern,
        value: Value,
        is_const: bool,
        frames: &mut [Frame],
        parent: &Arc<Env>,
        module: Option<usize>,
    ) -> Res<()> {
        let Some(frame) = frames.last_mut() else {
            return Err(Fail::syntax("missing scope frame"));
        };
        match pat {
            Pattern::Ident(name) => {
                if is_const {
                    frame.consts.insert(name.clone());
                } else {
                    frame.consts.remove(name);
                }
                frame.vars.insert(name.clone(), named(value, name));
                Ok(())
            }
            Pattern::Object(props) => {
                if matches!(value, Value::Null | Value::Undefined) {
                    return Err(Fail::new(
                        HelperReasonKind::NonScalarResult,
                        "cannot destructure null or undefined",
                    ));
                }
                for prop in props {
                    let extracted = self.member(value.clone(), &prop.key)?;
                    let bound = if matches!(extracted, Value::Undefined) {
                        match &prop.default {
                            Some(def) => {
                                let scope = build_env(frames, parent, self.call);
                                self.eval(def, &scope, module)?
                            }
                            None => Value::Undefined,
                        }
                    } else {
                        extracted
                    };
                    if let Some(frame) = frames.last_mut() {
                        if is_const {
                            frame.consts.insert(prop.binding.clone());
                        } else {
                            frame.consts.remove(&prop.binding);
                        }
                        frame
                            .vars
                            .insert(prop.binding.clone(), named(bound, &prop.binding));
                    }
                }
                Ok(())
            }
        }
    }

    fn exec_block(
        &mut self,
        stmts: &[Stmt],
        frames: &mut Vec<Frame>,
        parent: &Arc<Env>,
        module: Option<usize>,
    ) -> Res<Flow> {
        frames.push(Frame::default());
        let mut flow = Flow::Next;
        for stmt in stmts {
            match self.exec_stmt(stmt, frames, parent, module) {
                Ok(Flow::Next) => {}
                Ok(ret @ Flow::Return(_)) => {
                    flow = ret;
                    break;
                }
                Err(fail) => {
                    frames.pop();
                    return Err(fail);
                }
            }
        }
        frames.pop();
        Ok(flow)
    }

    fn exec_stmt(
        &mut self,
        stmt: &Stmt,
        frames: &mut Vec<Frame>,
        parent: &Arc<Env>,
        module: Option<usize>,
    ) -> Res<Flow> {
        self.tick()?;
        match stmt {
            Stmt::Bind {
                pat,
                expr,
                is_const,
            } => {
                let scope = build_env(frames, parent, self.call);
                let value = self.eval(expr, &scope, module)?;
                self.bind_pattern(pat, value, *is_const, frames, parent, module)?;
                Ok(Flow::Next)
            }
            Stmt::Assign(name, expr) => {
                let scope = build_env(frames, parent, self.call);
                let value = self.eval(expr, &scope, module)?;
                for frame in frames.iter_mut().rev() {
                    if frame.vars.contains_key(name) {
                        if frame.consts.contains(name) {
                            return Err(Fail::syntax("assignment to const"));
                        }
                        frame.vars.insert(name.clone(), named(value, name));
                        return Ok(Flow::Next);
                    }
                }
                Err(Fail::new(
                    HelperReasonKind::UnknownIdentifier,
                    format!("`{name}` is not a local variable"),
                ))
            }
            Stmt::Expr(expr) => {
                let scope = build_env(frames, parent, self.call);
                self.eval(expr, &scope, module)?;
                Ok(Flow::Next)
            }
            Stmt::Return(expr) => {
                let scope = build_env(frames, parent, self.call);
                Ok(Flow::Return(self.eval(expr, &scope, module)?))
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
            } => {
                let scope = build_env(frames, parent, self.call);
                if self.eval(cond, &scope, module)?.truthy() {
                    self.exec_block(then_body, frames, parent, module)
                } else if let Some(else_body) = else_body {
                    self.exec_block(else_body, frames, parent, module)
                } else {
                    Ok(Flow::Next)
                }
            }
            Stmt::Throw => Err(Fail::new(
                HelperReasonKind::Throws,
                "a `throw` statement is reached for these arguments",
            )),
        }
    }

    fn apply(&mut self, closure: &Closure, args: Vec<Value>) -> Res<Value> {
        let caller = self.call;
        // unique across runs: a value made while the module loads is read by a later one
        self.call = CALLS.fetch_add(1, Ordering::Relaxed);
        let result = self.apply_call(closure, args);
        self.call = caller;
        result
    }

    fn apply_call(&mut self, closure: &Closure, args: Vec<Value>) -> Res<Value> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            self.depth -= 1;
            return Err(Fail::new(HelperReasonKind::LimitExceeded, "call depth"));
        }
        let module = (closure.module != usize::MAX).then_some(closure.module);
        let mut frames = vec![Frame::default()];
        let fn_label = if closure.name.is_empty() {
            "(anonymous function)"
        } else {
            &closure.name
        };
        let attach_site = |mut fail: Fail, this: &Run<'_>| {
            if fail.site.is_none() {
                fail.site = site(module.map(|m| this.module(m)), fn_label);
            }
            fail
        };
        for (i, (param, default)) in closure.def.params.iter().enumerate() {
            let value = match args.get(i) {
                Some(v) if !matches!(v, Value::Undefined) => v.clone(),
                _ => match default {
                    Some(expr) => {
                        let scope = build_env(&frames, &closure.env, self.call);
                        match self.eval(expr, &scope, module) {
                            Ok(v) => v,
                            Err(fail) => {
                                self.depth -= 1;
                                return Err(attach_site(fail, self));
                            }
                        }
                    }
                    None => Value::Undefined,
                },
            };
            if let Err(fail) =
                self.bind_pattern(param, value, false, &mut frames, &closure.env, module)
            {
                self.depth -= 1;
                return Err(attach_site(fail, self));
            }
        }
        let mut result = Ok(Value::Undefined);
        for stmt in &closure.def.body {
            match self.exec_stmt(stmt, &mut frames, &closure.env, module) {
                Ok(Flow::Next) => {}
                Ok(Flow::Return(v)) => {
                    result = Ok(v);
                    break;
                }
                Err(f) => {
                    result = Err(f);
                    break;
                }
            }
        }
        self.depth -= 1;
        result.map_err(|fail| attach_site(fail, self))
    }

    /// A helper calling the action's `ref`.
    fn call_ref(&mut self, args: Vec<Value>) -> Res<Value> {
        let unresolved = || {
            Fail::new(
                HelperReasonKind::NonLiteralArgument,
                "a `ref` call that does not name one table",
            )
        };
        let text = ref_arguments(&args).ok_or_else(unresolved)?;
        let sql = self.resolve.and_then(|resolve| resolve(&text));
        self.reads.push(text);
        sql.map(Value::Str).ok_or_else(unresolved)
    }

    fn object_builtin(&mut self, name: &str, args: Vec<Value>) -> Res<Value> {
        let Some(Value::Object(map)) = args.first() else {
            return Err(Fail::new(
                HelperReasonKind::NonLiteralArgument,
                format!("`Object.{name}` needs an object argument"),
            ));
        };
        // keys that are array positions come first, in numeric order; the rest as written
        let position = |key: &str| {
            key.parse::<u32>()
                .ok()
                .filter(|n| *n != u32::MAX && n.to_string() == key)
        };
        let mut entries: Vec<(&String, &Value)> = map.iter().collect();
        entries.sort_by_key(|(key, _)| position(key).map_or((true, 0), |n| (false, n)));
        Ok(array(match name {
            "keys" => entries
                .into_iter()
                .map(|(k, _)| Value::Str(k.clone()))
                .collect(),
            "values" => entries.into_iter().map(|(_, v)| v.clone()).collect(),
            _ => entries
                .into_iter()
                .map(|(k, v)| array(vec![Value::Str(k.clone()), v.clone()]))
                .collect(),
        }))
    }

    fn method(&mut self, object: Value, name: &str, args: Vec<Value>) -> Res<Value> {
        let text_arg = |i: usize| -> Res<String> {
            match args.get(i) {
                Some(Value::Str(s)) => Ok(s.clone()),
                _ => Err(Fail::new(
                    HelperReasonKind::NonLiteralArgument,
                    format!("`{name}` needs a text argument"),
                )),
            }
        };
        match (object, name) {
            (Value::Str(s), "toUpperCase" | "toLowerCase") => {
                if s.chars().any(case_is_unsettled) {
                    return Err(Fail::new(
                        HelperReasonKind::UnsupportedCall,
                        "a letter whose case depends on the version of Unicode",
                    ));
                }
                Ok(Value::Str(if name == "toUpperCase" {
                    s.to_uppercase()
                } else {
                    s.to_lowercase()
                }))
            }
            (Value::Str(s), "trim") => Ok(Value::Str(s.trim_matches(is_js_space).to_string())),
            (Value::Str(s), "toString") => Ok(Value::Str(s)),
            (Value::Str(s), "replace" | "replaceAll") => {
                let all = name == "replaceAll";
                let replacement = text_arg(1)?;
                let replaced = match args.first() {
                    Some(Value::Regex(source, flags)) => {
                        let regex = JsRegex::new(source, flags).map_err(Fail::syntax)?;
                        if all && !regex.is_global() {
                            return Err(Fail::new(
                                HelperReasonKind::Throws,
                                "`replaceAll` with a regular expression needs the `g` flag",
                            ));
                        }
                        regex.replace(&s, &replacement, MAX_RESULT)
                    }
                    _ => replace_text(&s, &text_arg(0)?, &replacement, all, MAX_RESULT),
                };
                replaced
                    .map(Value::Str)
                    .map_err(|why| Fail::new(HelperReasonKind::UnsupportedCall, why))
            }
            (Value::Array(items), "push") => {
                // inside a module function every `push` of an unshared project is onto a local
                if self.depth == 0 || self.shared_push {
                    return Err(Fail::new(
                        HelperReasonKind::UnsupportedCall,
                        "a `push` whose change other actions could see",
                    ));
                }
                // no arrays or objects, so an array cannot come to hold itself
                if !args.iter().all(|a| {
                    matches!(
                        a,
                        Value::Str(_)
                            | Value::Num(_)
                            | Value::Bool(_)
                            | Value::Null
                            | Value::Undefined
                    )
                }) {
                    return Err(Fail::new(
                        HelperReasonKind::NonScalarResult,
                        "a `push` of an array, object or function",
                    ));
                }
                let mut list = lock(&items);
                list.extend(args);
                Ok(Value::Num(list.len() as f64))
            }
            (Value::Array(items), "join") => {
                let separator = match args.first() {
                    None => ",".to_string(),
                    Some(Value::Str(s)) => s.clone(),
                    _ => {
                        return Err(Fail::new(
                            HelperReasonKind::NonLiteralArgument,
                            "`join` needs a text separator",
                        ))
                    }
                };
                let mut parts = Vec::new();
                for item in lock(&items).iter() {
                    parts.push(item.scalar_text().ok_or_else(|| {
                        Fail::new(
                            HelperReasonKind::NonScalarResult,
                            "an array item that is not text, a number or a boolean",
                        )
                    })?);
                }
                Ok(Value::Str(parts.join(&separator)))
            }
            (Value::Array(list), "map") => {
                let Some(Value::Func(function)) = args.first() else {
                    return Err(Fail::new(
                        HelperReasonKind::UnsupportedCall,
                        "`map` needs a function",
                    ));
                };
                let mut mapped = Vec::new();
                // `map` visits the items the array had when it was called
                let items = lock(&list).clone();
                for (i, item) in items.into_iter().enumerate() {
                    let args = vec![item, Value::Num(i as f64), Value::Array(Arc::clone(&list))];
                    mapped.push(self.apply(function, args)?);
                }
                Ok(array(mapped))
            }
            (_, other) => Err(Fail::new(
                HelperReasonKind::UnsupportedCall,
                format!("the method `{other}` is not in the safe subset"),
            )),
        }
    }
}

/// The arguments of a `ref()` call as they would be written in an action: one to three names, or
/// one object of `database`, `schema` and `name`.
fn ref_arguments(args: &[Value]) -> Option<String> {
    let quoted = |value: &Value| match value {
        Value::Str(s) if !s.contains(|c: char| matches!(c, '"' | '\\') || c.is_control()) => {
            Some(format!("\"{s}\""))
        }
        _ => None,
    };
    if let [Value::Object(map)] = args {
        if !map.contains_key("name") {
            return None;
        }
        let fields: Option<Vec<String>> = map
            .iter()
            .map(|(key, value)| {
                matches!(key.as_str(), "database" | "schema" | "name")
                    .then(|| quoted(value))
                    .flatten()
                    .map(|value| format!("{key}: {value}"))
            })
            .collect();
        return Some(format!("{{{}}}", fields?.join(", ")));
    }
    if !(1..=3).contains(&args.len()) {
        return None;
    }
    let names: Option<Vec<String>> = args.iter().map(quoted).collect();
    Some(names?.join(", "))
}

/// Letters that newer versions of Node and this build do not case alike.
fn case_is_unsettled(c: char) -> bool {
    matches!(
        c,
        '\u{277}'
            | '\u{27c}'
            | '\u{a7dd}'
            | '\u{a7e2}'
            | '\u{ab4b}'
            | '\u{ab4c}'
            | '\u{ab6c}'
            | '\u{ab6d}'
            | '\u{1df40}'..='\u{1df95}'
    )
}

/// The members every plain object inherits.
const PROTOTYPE_MEMBERS: &[&str] = &[
    "__defineGetter__",
    "__defineSetter__",
    "__lookupGetter__",
    "__lookupSetter__",
    "__proto__",
    "constructor",
    "hasOwnProperty",
    "isPrototypeOf",
    "propertyIsEnumerable",
    "toLocaleString",
    "toString",
    "valueOf",
];

/// A function value takes the name it was bound or exported under when it has none.
fn named(value: Value, name: &str) -> Value {
    match value {
        Value::Func(mut closure) if closure.name.is_empty() => {
            closure.name = name.to_string();
            Value::Func(closure)
        }
        other => other,
    }
}

fn binary(op: &str, l: Value, r: Value) -> Res<Value> {
    let numbers = || {
        Fail::new(
            HelperReasonKind::NonScalarResult,
            "arithmetic on non-numbers",
        )
    };
    Ok(match op {
        "+" => match (&l, &r) {
            (Value::Num(a), Value::Num(b)) => Value::Num(a + b),
            (Value::Str(_), _) | (_, Value::Str(_)) => {
                let (Some(a), Some(b)) = (l.scalar_text(), r.scalar_text()) else {
                    return Err(Fail::new(
                        HelperReasonKind::NonScalarResult,
                        "a text join with a missing or non-scalar value",
                    ));
                };
                Value::Str(a + &b)
            }
            _ => return Err(numbers()),
        },
        "-" | "*" | "/" | "%" => {
            let (Value::Num(a), Value::Num(b)) = (&l, &r) else {
                return Err(numbers());
            };
            if matches!(op, "/" | "%") && *b == 0.0 {
                return Err(Fail::new(
                    HelperReasonKind::NonScalarResult,
                    "a division by zero",
                ));
            }
            Value::Num(match op {
                "-" => a - b,
                "*" => a * b,
                "/" => a / b,
                _ => a % b,
            })
        }
        "===" | "!==" | "==" | "!=" => {
            let same = match (&l, &r) {
                (Value::Str(a), Value::Str(b)) => a == b,
                (Value::Num(a), Value::Num(b)) => a == b,
                (Value::Bool(a), Value::Bool(b)) => a == b,
                (Value::Null | Value::Undefined, Value::Null | Value::Undefined) => {
                    op.len() == 2
                        || matches!(
                            (&l, &r),
                            (Value::Null, Value::Null) | (Value::Undefined, Value::Undefined)
                        )
                }
                (a, b) if std::mem::discriminant(a) != std::mem::discriminant(b) => {
                    if op.len() == 2 {
                        return Err(Fail::syntax("loose equality across different types"));
                    }
                    false
                }
                _ => return Err(Fail::syntax("comparison of objects or arrays")),
            };
            Value::Bool(if op.starts_with('!') { !same } else { same })
        }
        "<" | ">" | "<=" | ">=" => {
            let ordering = match (&l, &r) {
                (Value::Num(a), Value::Num(b)) => a.partial_cmp(b),
                // by UTF-16 code units, as JavaScript compares
                (Value::Str(a), Value::Str(b)) => Some(a.encode_utf16().cmp(b.encode_utf16())),
                _ => return Err(numbers()),
            };
            let Some(ordering) = ordering else {
                return Ok(Value::Bool(false));
            };
            Value::Bool(match op {
                "<" => ordering.is_lt(),
                ">" => ordering.is_gt(),
                "<=" => ordering.is_le(),
                _ => ordering.is_ge(),
            })
        }
        _ => return Err(Fail::syntax(format!("operator `{op}`"))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn includes() -> Includes {
        Includes::from_files([
            (
                "includes/calendar.js",
                r#"
                // fiscal calendar helpers
                const START_MONTH = 4;
                const WEEK = "WEEK(MONDAY)";
                function fiscalWeekStart(col) {
                  return `DATE_TRUNC(${col}, ${WEEK})`;
                }
                const fiscalYear = (col) => "EXTRACT(YEAR FROM DATE_SUB(" + col + ", INTERVAL " + (START_MONTH - 1) + " MONTH))";
                const cols = (names) => names.map(n => "t." + n).join(", ");
                module.exports = { fiscalWeekStart, fiscalYear, START_MONTH, cols, labels: { a: "x" } };
                "#,
            ),
            (
                "includes/risky.js",
                r#"
                function today() { return new Date().toISOString(); }
                function loops(n) { let s = ""; for (let i = 0; i < n; i++) { s += "x"; } return s; }
                function usesGlobal(c) { return Math.max(c, 1); }
                function viaOther(c) { return "a" + usesGlobal(c); }
                function spin() { return spin(); }
                const fromRequire = require("./calendar");
                module.exports = { today, loops, usesGlobal, viaOther, spin, fromRequire };
                "#,
            ),
        ])
    }

    fn ok(expression: &str) -> String {
        includes()
            .evaluate(expression, &[])
            .expect("an includes expression")
            .unwrap_or_else(|f| panic!("{f}"))
    }

    fn failure(expression: &str) -> HelperFailure {
        includes()
            .evaluate(expression, &[])
            .expect("an includes expression")
            .expect_err("outside the subset")
    }

    #[test]
    fn deeply_nested_input_is_refused_not_overflowed() {
        let refused = |expression: &str| match includes().evaluate(expression, &[]) {
            None => true,
            Some(Ok(_)) => false,
            Some(Err(f)) => matches!(
                f.kind,
                HelperReasonKind::LimitExceeded | HelperReasonKind::UnsupportedSyntax
            ),
        };
        let allowed = [
            HelperReasonKind::LimitExceeded,
            HelperReasonKind::UnsupportedSyntax,
        ];
        let n = 10_000;
        for (open, close) in [("(", ")"), ("[", "]"), ("!", ""), ("-", "")] {
            let nested = format!("calendar.cols({}1{})", open.repeat(n), close.repeat(n));
            assert!(refused(&nested), "{open}");
        }
        let chain = format!("calendar.START_MONTH{}", ".a".repeat(n));
        assert!(refused(&chain));
        let sum = format!("calendar.cols(1{})", " + 1".repeat(n));
        assert!(refused(&sum));
        let templates = format!("calendar.cols({}x{})", "`${".repeat(n), "}`".repeat(n));
        assert!(refused(&templates));
        // the same limit holds for a helper file
        let body = format!("{}1{}", "(".repeat(n), ")".repeat(n));
        let deep = Includes::from_files([(
            "includes/deep.js",
            format!("const f = () => {body};\nmodule.exports = {{ f }};\n").as_str(),
        )]);
        let failure = deep
            .evaluate("deep.f()", &[])
            .expect("an includes expression")
            .expect_err("too deep");
        assert!(allowed.contains(&failure.kind));
        // ordinary nesting still works
        assert_eq!(ok("calendar.cols([\"a\", (\"b\")])"), "t.a, t.b");
    }

    #[test]
    fn evaluates_helpers_constants_and_lookups() {
        assert_eq!(
            ok(r#"calendar.fiscalWeekStart("order_date")"#),
            "DATE_TRUNC(order_date, WEEK(MONDAY))"
        );
        assert_eq!(
            ok("calendar.fiscalYear('d')"),
            "EXTRACT(YEAR FROM DATE_SUB(d, INTERVAL 3 MONTH))"
        );
        assert_eq!(ok("calendar.START_MONTH"), "4");
        assert_eq!(ok("calendar.labels.a"), "x");
        assert_eq!(ok("calendar['labels']['a']"), "x");
        assert_eq!(ok(r#"calendar.cols(["a", "b"])"#), "t.a, t.b");
        assert!(includes().evaluate("other.thing()", &[]).is_none());
        // a local declaration of the same name hides the module
        assert!(includes()
            .evaluate("calendar.START_MONTH", &["calendar".to_string()])
            .is_none());
        assert!(includes()
            .evaluate("dataform.projectConfig.vars.x", &[])
            .is_none());
    }

    #[test]
    fn reports_file_function_and_typed_reason() {
        let f = failure("risky.today()");
        assert_eq!(
            (f.file.as_str(), f.function.as_str(), f.kind),
            (
                "includes/risky.js",
                "today",
                HelperReasonKind::UnsupportedSyntax
            )
        );
        let f = failure("risky.loops(3)");
        assert_eq!(
            (f.function.as_str(), f.kind),
            ("loops", HelperReasonKind::UnsupportedSyntax)
        );
        // the innermost function that failed is named
        let f = failure("risky.viaOther(1)");
        assert_eq!(
            (f.function.as_str(), f.kind),
            ("usesGlobal", HelperReasonKind::UnknownIdentifier)
        );
        let f = failure("risky.spin()");
        assert_eq!(f.kind, HelperReasonKind::LimitExceeded);
        let f = failure("risky.missing()");
        assert_eq!(f.kind, HelperReasonKind::NotExported);
        let f = failure("risky.fromRequire");
        assert_eq!(
            (f.function.as_str(), f.kind),
            ("fromRequire", HelperReasonKind::UnknownIdentifier)
        );
        let f = failure("calendar.labels");
        assert_eq!(f.kind, HelperReasonKind::NonScalarResult);
        let f = failure("calendar.fiscalWeekStart(someVariable)");
        assert_eq!(f.kind, HelperReasonKind::UnknownIdentifier);
        let f = failure("calendar.fiscalWeekStart()");
        assert_eq!(f.kind, HelperReasonKind::NonScalarResult);
    }

    #[test]
    fn never_runs_code() {
        for expression in [
            "calendar.fiscalWeekStart.constructor('return 1')()",
            "calendar.cols.call(null, [])",
            "calendar.fiscalWeekStart(process.exit(1))",
            "calendar.fiscalWeekStart(require('fs'))",
            "calendar.fiscalWeekStart(eval('1'))",
            "calendar.fiscalWeekStart(new Date())",
        ] {
            let outcome = includes()
                .evaluate(expression, &[])
                .expect("includes expression");
            assert!(outcome.is_err(), "{expression}");
        }
    }

    #[test]
    fn subfolder_require_diagnostics_and_js_subset_extensions() {
        let inc = Includes::from_files([(
            "includes/helpers/calc.js",
            r#"
                function label(name, prefix = "raw", sep = "_") {
                    return prefix + sep + name;
                }
                const add = (a, b = 10) => a + b;
                const TIERS = { 1: "gold", 2: "silver" };
                const tier = (n) => TIERS[n];
                const META = { id: "INT64", region: "STRING" };
                const colList = () => Object.keys(META).join(", ");
                const typeList = () => Object.values(META).join(", ");
                const pairList = () => Object.entries(META).map((e) => e[0] + ":" + e[1]).join(", ");
                module.exports = { label, add, tier, colList, typeList, pairList };
                "#,
        )]);
        let eval = |e: &str| {
            inc.evaluate(e, &[])
                .expect("should handle expression")
                .unwrap_or_else(|f| panic!("{e}: {f}"))
        };
        assert_eq!(
            eval(r#"require("includes/helpers/calc").label("orders")"#),
            "raw_orders"
        );
        assert_eq!(
            eval(r#"require("includes/helpers/calc.js").label("orders", "stg")"#),
            "stg_orders"
        );
        assert_eq!(
            eval(r#"require("includes/helpers/calc").label("orders", undefined, "-")"#),
            "raw-orders"
        );
        assert_eq!(eval(r#"require("includes/helpers/calc").add(5)"#), "15");
        assert_eq!(eval(r#"require("includes/helpers/calc").add(5, 3)"#), "8");
        assert_eq!(eval(r#"require("includes/helpers/calc").tier(1)"#), "gold");
        assert_eq!(
            eval(r#"require("includes/helpers/calc").colList()"#),
            "id, region"
        );
        assert_eq!(
            eval(r#"require("includes/helpers/calc").typeList()"#),
            "INT64, STRING"
        );
        assert_eq!(
            eval(r#"require("includes/helpers/calc").pairList()"#),
            "id:INT64, region:STRING"
        );
        // missing or non-leading require("includes/...") must return Some(Err), never silent None
        let missing = inc
            .evaluate(r#"require("includes/helpers/missing").fn()"#, &[])
            .expect("must diagnose missing require")
            .expect_err("must be error");
        assert_eq!(missing.kind, HelperReasonKind::UnknownIdentifier);
        assert_eq!(missing.file, "includes/helpers/missing.js");

        let nested = inc
            .evaluate(r#"wrap(require("includes/helpers/calc").add(1))"#, &[])
            .expect("must diagnose nested require")
            .expect_err("must be error");
        assert_eq!(nested.kind, HelperReasonKind::UnsupportedSyntax);

        let broken = inc
            .evaluate(r#"require("includes/helpers/calc").add(1"#, &[])
            .expect("must diagnose malformed require")
            .expect_err("must be error");
        assert_eq!(broken.kind, HelperReasonKind::UnsupportedSyntax);
    }

    #[test]
    fn backslash_escapes_and_line_continuations() {
        let inc = Includes::from_files([(
            "includes/strings.js",
            "const DQ = \"a\\nb\\tc\\rd\\\\e\\\"f\\0g\";\n\
             const SQ = 'it\\'s\\nok';\n\
             const CONT = \"hel\\\nlo \\\r\nworld\";\n\
             function tpl(name) {\n\
               return `it's ${name}\\n\\t\\`tick\\` \\${lit} // keep`;\n\
             }\n\
             function escSingle(v) {\n\
               return v.replaceAll(\"'\", \"\\\\'\");\n\
             }\n\
             module.exports = { DQ, SQ, CONT, tpl, escSingle };\n",
        )]);
        let eval = |e: &str| {
            inc.evaluate(e, &[])
                .expect("includes expression")
                .unwrap_or_else(|f| panic!("{e}: {f}"))
        };
        assert_eq!(eval("strings.DQ"), "a\nb\tc\rd\\e\"f\0g");
        assert_eq!(eval("strings.SQ"), "it's\nok");
        assert_eq!(eval("strings.CONT"), "hello world");
        assert_eq!(
            eval(r#"strings.tpl("orders")"#),
            "it's orders\n\t`tick` ${lit} // keep"
        );
        assert_eq!(eval(r#"strings.escSingle("a'b")"#), "a\\'b");
    }

    #[test]
    fn if_else_in_functions_and_modules_with_truthiness_and_scoping() {
        let inc = Includes::from_files([(
            "includes/cond.js",
            r#"
            const ENV = "prod";
            let DATASET = "dev_ds";
            if (ENV === "staging") {
                DATASET = "stg_ds";
            } else if (ENV === "prod") {
                DATASET = "prod_ds";
            } else {
                DATASET = "other_ds";
            }
            let UNINIT;
            if (UNINIT) {
                DATASET = "wrong";
            }
            function classify(val) {
                if (!val) {
                    return "falsy";
                }
                let tag = "truthy";
                if (val === "vip") {
                    const tag = "shadowed";
                    if (tag === "shadowed") {
                        return "vip_tier";
                    }
                } else if (val === "new") {
                    tag = "new_tier";
                } else {
                    tag = "std_tier";
                }
                return tag;
            }
            function isTruthy(v) {
                if (v) return "yes";
                else return "no";
            }
            module.exports = { DATASET, classify, isTruthy };
            // after the line above, which replaces whatever `exports` held
            if (true) {
                module.exports.MODE = "active";
            } else {
                module.exports.MODE = "inactive";
            }
            "#,
        )]);
        let eval = |e: &str| {
            inc.evaluate(e, &[])
                .expect("includes expression")
                .unwrap_or_else(|f| panic!("{e}: {f}"))
        };
        assert_eq!(eval("cond.DATASET"), "prod_ds");
        assert_eq!(eval("cond.MODE"), "active");
        assert_eq!(eval("cond.classify(false)"), "falsy");
        assert_eq!(eval("cond.classify(null)"), "falsy");
        assert_eq!(eval("cond.classify(undefined)"), "falsy");
        assert_eq!(eval("cond.classify(0)"), "falsy");
        assert_eq!(eval(r#"cond.classify("")"#), "falsy");
        assert_eq!(eval(r#"cond.classify("vip")"#), "vip_tier");
        assert_eq!(eval(r#"cond.classify("new")"#), "new_tier");
        assert_eq!(eval(r#"cond.classify("other")"#), "std_tier");
        assert_eq!(eval(r#"cond.isTruthy("x")"#), "yes");
        assert_eq!(eval("cond.isTruthy(42)"), "yes");
        assert_eq!(eval("cond.isTruthy({})"), "yes");
        assert_eq!(eval("cond.isTruthy([])"), "yes");
        assert_eq!(eval("cond.isTruthy(0)"), "no");

        // Top-level if with unknown identifier marks branch targets as opaque.
        let opaque = Includes::from_files([(
            "includes/dyn.js",
            r#"
            let target = "default";
            if (dataform.projectConfig.vars.env === "prod") {
                target = "prod";
            }
            module.exports = { target };
            "#,
        )]);
        let err = opaque
            .evaluate("dyn.target", &[])
            .expect("includes expression")
            .expect_err("unknown global in condition");
        assert_eq!(err.kind, HelperReasonKind::UnknownIdentifier);

        // Deeply nested if statements hit limit cleanly without overflowing.
        let n = 300;
        let deep_if = format!(
            "function f() {{ {} return \"ok\"; {} }}\nmodule.exports = {{ f }};\n",
            "if (true) { ".repeat(n),
            "}".repeat(n)
        );
        let deep = Includes::from_files([("includes/deep_if.js", deep_if.as_str())]);
        let err = deep
            .evaluate("deep_if.f()", &[])
            .expect("includes expression")
            .expect_err("too deeply nested");
        assert!(matches!(
            err.kind,
            HelperReasonKind::LimitExceeded | HelperReasonKind::UnsupportedSyntax
        ));
    }

    #[test]
    fn object_destructuring_bindings_and_parameters() {
        let inc = Includes::from_files([(
            "includes/destr.js",
            r#"
            const CFG = { dataset: "core", prefix: "dim" };
            const { dataset, suffix = "v1", prefix: tblPrefix } = CFG;
            const { missing = dataset } = {};
            function tableRef({ name, schema = dataset, tag: t = "base" } = {}) {
                if (!name) return "unnamed";
                return `${schema}.${tblPrefix}_${name}_${t}_${suffix}`;
            }
            const pick = ({ a, b = 10, c: alias = a + b } = {}) => alias;
            function localDestr(obj) {
                const { x, y = 2, z: renamed } = obj;
                return `${x}:${y}:${renamed}`;
            }
            module.exports = { dataset, suffix, tblPrefix, missing, tableRef, pick, localDestr };
            "#,
        )]);
        let eval = |e: &str| {
            inc.evaluate(e, &[])
                .expect("includes expression")
                .unwrap_or_else(|f| panic!("{e}: {f}"))
        };
        assert_eq!(eval("destr.dataset"), "core");
        assert_eq!(eval("destr.suffix"), "v1");
        assert_eq!(eval("destr.tblPrefix"), "dim");
        assert_eq!(eval("destr.missing"), "core");
        assert_eq!(
            eval(r#"destr.tableRef({ name: "orders" })"#),
            "core.dim_orders_base_v1"
        );
        assert_eq!(
            eval(r#"destr.tableRef({ name: "orders", schema: "mart", tag: "daily" })"#),
            "mart.dim_orders_daily_v1"
        );
        assert_eq!(eval("destr.tableRef()"), "unnamed");
        assert_eq!(eval("destr.pick({ a: 5 })"), "15");
        assert_eq!(eval("destr.pick({ a: 5, b: 0 })"), "5");
        assert_eq!(eval("destr.pick({ a: 5, b: undefined, c: 99 })"), "99");
        assert_eq!(eval(r#"destr.localDestr({ x: "k", z: "v" })"#), "k:2:v");

        // Destructuring null/undefined fails cleanly.
        let err = inc
            .evaluate("destr.localDestr(null)", &[])
            .expect("includes expression")
            .expect_err("cannot destructure null");
        assert_eq!(err.kind, HelperReasonKind::NonScalarResult);

        // Unsupported destructuring shapes still return UnsupportedSyntax.
        for (bad, expr) in [
            (
                "const { a, ...rest } = { a: 1 }; module.exports = { a };",
                "bad.a",
            ),
            (
                "const { a: { b } } = { a: { b: 1 } }; module.exports = { b };",
                "bad.b",
            ),
            ("const [a, b] = [1, 2]; module.exports = { a };", "bad.a"),
            (
                "const { [k]: a } = { x: 1 }; module.exports = { a };",
                "bad.a",
            ),
        ] {
            let bad_inc = Includes::from_files([("includes/bad.js", bad)]);
            let err = bad_inc
                .evaluate(expr, &[])
                .expect("includes expression")
                .expect_err("unsupported destructuring");
            assert_eq!(err.kind, HelperReasonKind::UnsupportedSyntax, "{bad}");
        }
    }

    fn helpers(file: &str, text: &str) -> Includes {
        Includes::from_files([(file, text)])
    }

    #[test]
    fn a_regular_expression_with_quotes_does_not_break_the_rest_of_the_module() {
        let module = helpers(
            "includes/text.js",
            r#"
            const A = 'it\'s';
            const B = "say \"hi\"";
            const C = "back\\slash"; // a comment with "quotes" and 'more'
            /* a block comment with a ' quote */
            function esc(v) { return v.replaceAll("'", "\\'"); }
            function dq(v) { return "\"" + v + "\""; }
            function re(v) { return v.replace(/"/g, "\\\""); }
            function slashes(v) { return v.replace(/\/\/[^'"]*/g, ""); }
            const ratio = (a, b) => a / b / 2;
            module.exports = { A, B, C, esc, dq, re, slashes, ratio };
            "#,
        );
        let ok = |e: &str| module.evaluate(e, &[]).unwrap().unwrap();
        assert_eq!(ok("text.A"), "it's");
        assert_eq!(ok("text.B"), "say \"hi\"");
        assert_eq!(ok("text.C"), "back\\slash");
        assert_eq!(ok(r#"text.esc("a'b")"#), "a\\'b");
        assert_eq!(ok(r#"text.dq("x")"#), "\"x\"");
        // division is still division
        assert_eq!(ok("text.ratio(8, 2)"), "2");
        // and so are the regular expressions
        assert_eq!(ok(r#"text.re("a\"b")"#), r#"a\"b"#);
        assert_eq!(ok(r#"text.slashes("x // y")"#), "x ");
    }

    #[test]
    fn throw_guards_are_read_and_a_reached_throw_is_reported() {
        let module = helpers(
            "includes/guard.js",
            r#"
            function quoted(name) {
              if (!name) {
                throw new Error(`name is required: ${name}`);
              }
              if (name === "x") throw new Error("no \"x\"; ever");
              return `"${name}"`;
            }
            const pick = (kind) => {
              if (kind === "a") { return "A"; }
              throw { code: 1, why: "unknown kind" };
            };
            module.exports = { quoted, pick };
            "#,
        );
        let eval = |e: &str| module.evaluate(e, &[]).unwrap();
        assert_eq!(eval(r#"guard.quoted("region")"#).unwrap(), "\"region\"");
        assert_eq!(eval(r#"guard.pick("a")"#).unwrap(), "A");
        for reached in [
            r#"guard.quoted("")"#,
            r#"guard.quoted("x")"#,
            r#"guard.pick("b")"#,
        ] {
            let fail = eval(reached).expect_err("throws");
            assert_eq!(fail.kind, HelperReasonKind::Throws, "{reached}");
            assert_eq!(fail.kind.code(), "throws");
            assert_eq!(fail.file, "includes/guard.js");
            // the thrown message is never echoed
            assert!(!fail.to_string().contains("required"), "{fail}");
        }
    }

    #[test]
    fn a_top_level_throw_fails_the_module_only_when_it_is_reached() {
        let guarded = helpers(
            "includes/cfg.js",
            r#"
            const MODE = "prod";
            if (MODE !== "prod" && MODE !== "dev") {
              throw new Error("bad mode");
            }
            module.exports = { MODE };
            "#,
        );
        assert_eq!(guarded.evaluate("cfg.MODE", &[]).unwrap().unwrap(), "prod");
        let broken = helpers(
            "includes/cfg.js",
            "const MODE = \"x\";\nif (MODE !== \"prod\") { throw new Error(\"bad\"); }\nmodule.exports = { MODE };\n",
        );
        let fail = broken
            .evaluate("cfg.MODE", &[])
            .unwrap()
            .expect_err("the module throws");
        assert_eq!(fail.kind, HelperReasonKind::Throws);
    }

    #[test]
    fn number_and_string_convert_like_javascript() {
        let module = helpers(
            "includes/num.js",
            r#"
            const LIMIT = Number("10");
            const DAYS = Number(7);
            const RATE = Number(" 0.25 ");
            const HEX = Number("0x1A");
            const BAD = Number("12px");
            const NONE = Number(undefined);
            const EMPTY = Number("");
            const BIG = Number("1e3");
            const INF = Number("-Infinity");
            const YES = Number(true);
            const LABEL = String(42) + "/" + String(null) + "/" + String(false);
            const limit = (n) => `LIMIT ${Number(n) + 1}`;
            const bad = () => Number([1]);
            module.exports = { LIMIT, DAYS, RATE, HEX, BAD, NONE, EMPTY, BIG, INF, YES, LABEL, limit, bad };
            "#,
        );
        let ok = |e: &str| module.evaluate(e, &[]).unwrap().unwrap();
        assert_eq!(ok("num.LIMIT"), "10");
        assert_eq!(ok("num.DAYS"), "7");
        assert_eq!(ok("num.RATE"), "0.25");
        assert_eq!(ok("num.HEX"), "26");
        assert_eq!(ok("num.BAD"), "NaN");
        assert_eq!(ok("num.NONE"), "NaN");
        assert_eq!(ok("num.EMPTY"), "0");
        assert_eq!(ok("num.BIG"), "1000");
        assert_eq!(ok("num.INF"), "-Infinity");
        assert_eq!(ok("num.YES"), "1");
        assert_eq!(ok("num.LABEL"), "42/null/false");
        assert_eq!(ok(r#"num.limit("9")"#), "LIMIT 10");
        let fail = module
            .evaluate("num.bad()", &[])
            .unwrap()
            .expect_err("an array");
        assert_eq!(fail.kind, HelperReasonKind::NonScalarResult);
        // a module's own `Number` wins over the global
        let shadow = helpers(
            "includes/own.js",
            "function Number(x) { return \"own\"; }\nconst N = Number(1);\nmodule.exports = { N };\n",
        );
        assert_eq!(shadow.evaluate("own.N", &[]).unwrap().unwrap(), "own");
    }

    fn value(module: &Includes, expression: &str) -> String {
        module
            .evaluate(expression, &[])
            .expect("an includes expression")
            .unwrap_or_else(|fail| panic!("{expression}: {fail}"))
    }

    fn refuses(module: &Includes, expression: &str) {
        let outcome = module
            .evaluate(expression, &[])
            .expect("an includes expression");
        assert!(outcome.is_err(), "{expression} gave {outcome:?}");
    }

    #[test]
    fn replace_reads_regular_expressions_and_patterns_as_javascript_does() {
        let module = helpers(
            "includes/s.js",
            r##"
            const SPACES = /\s+/g;
            const snake = (v) => v.replace(SPACES, "_");
            const first = (v) => v.replace(/o/, "0");
            const all = (v) => v.replace(/o/g, "0");
            const every = (v) => v.replaceAll(/o/g, "0");
            const anyCase = (v) => v.replace(/ab/gi, "x");
            const swap = (v) => v.replace(/(\w+)\.(\w+)/, "$2.$1");
            const wrap = (v) => v.replace(/[a-z]+/g, "<$&>");
            const money = (v) => v.replace(/N/g, "$$");
            const around = (v) => v.replace(/-/, "[$`|$']");
            const missing = (v) => v.replace(/(a)/, "$2-$0-$1");
            const optional = (v) => v.replace(/x(y)?/g, "($1)");
            const tail = (v) => v.replace(/\s*$/, ";");
            const bounded = (v) => v.replace(/\bid\b/g, "key");
            const digits = (v) => v.replace(/\d{2,}?/g, "#");
            const dot = (v) => v.replace(/a.c/g, "!");
            const text = (v) => v.replace("-", "$&$&$1$$");
            const textAll = (v) => v.replaceAll("-", "<$&>");
            module.exports = { snake, first, all, every, anyCase, swap, wrap, money, around,
              missing, optional, tail, bounded, digits, dot, text, textAll };
            "##,
        );
        for (expression, expected) in [
            (r#"s.snake("a  b c")"#, "a_b_c"),
            (r#"s.first("foo")"#, "f0o"),
            (r#"s.all("foo")"#, "f00"),
            (r#"s.every("foo")"#, "f00"),
            (r#"s.anyCase("AB ab Ab")"#, "x x x"),
            (r#"s.swap("sales.orders")"#, "orders.sales"),
            (r#"s.wrap("ab 1 cd")"#, "<ab> 1 <cd>"),
            (r#"s.money("N5")"#, "$5"),
            (r#"s.around("a-b")"#, "a[a|b]b"),
            (r#"s.missing("a")"#, "$2-$0-a"),
            (r#"s.optional("xy x")"#, "(y) ()"),
            (r#"s.tail("q  ")"#, "q;"),
            (r#"s.bounded("id, ids, user_id")"#, "key, ids, user_id"),
            (r#"s.digits("a12345")"#, "a##5"),
            (r#"s.dot("abc a\nc")"#, "! a\nc"),
            (r#"s.text("a-b-c")"#, "a--$1$b-c"),
            (r#"s.textAll("a-b-c")"#, "a<->b<->c"),
        ] {
            assert_eq!(value(&module, expression), expected, "{expression}");
        }
    }

    #[test]
    fn a_regular_expression_that_could_match_differently_is_refused() {
        for body in [
            r#"v.replace(/a(?=b)/, "")"#,
            r#"v.replace(/a(?!b)/, "")"#,
            r#"v.replace(/(?<=a)b/, "")"#,
            r#"v.replace(/(a)\1/, "")"#,
            r#"v.replace(/(?<n>a)/, "")"#,
            r#"v.replace(/^a/m, "")"#,
            r#"v.replace(/a.b/s, "")"#,
            r#"v.replace(/a/u, "")"#,
            r#"v.replace(/a/y, "")"#,
            r#"v.replace(/x*/g, "-")"#,
            r#"v.replace(/(?:(a)|b)+/, "$1")"#,
            r#"v.replace(/(a*)*/, "$1")"#,
            r#"v.replace(/\u0041/, "")"#,
            r#"v.replace(/a{,2}/, "")"#,
            r#"v.replaceAll(/a/, "")"#,
            r#"v.replace(/a/, (m) => m)"#,
        ] {
            let text = format!("const f = (v) => {body};\nmodule.exports = {{ f }};\n");
            refuses(&helpers("includes/r.js", &text), r#"r.f("aab")"#);
        }
        // JavaScript matches the two halves of this character one at a time
        let module = helpers(
            "includes/r.js",
            "const f = (v) => v.replace(/./g, \"x\");\nmodule.exports = { f };\n",
        );
        refuses(&module, "r.f(\"\u{1F600}\")");
    }

    #[test]
    fn numbers_are_read_and_written_as_javascript_does() {
        let module = helpers(
            "includes/n.js",
            "
            const num = (v) => `${Number(v)}`;
            const none = () => `${Number()}|${String()}`;
            const big = 1e21;
            const small = 0.0000001;
            const thousand = 1e3;
            const hex = 0x1F;
            const minus = () => `${-0}`;
            const octal = 010;
            const huge = 12n;
            module.exports = { num, none, big, small, thousand, hex, minus, octal, huge };
            ",
        );
        for (expression, expected) in [
            (r#"n.num("1e21")"#, "1e+21"),
            (r#"n.num("123456789012345678901")"#, "123456789012345680000"),
            (r#"n.num("0.000001")"#, "0.000001"),
            (r#"n.num("-1.5e-7")"#, "-1.5e-7"),
            (r#"n.num("  12\t")"#, "12"),
            ("n.num(\"\u{85}1\")", "NaN"),
            ("n.num(\"\u{feff}1\")", "1"),
            (r#"n.none()"#, "0|"),
            ("n.big", "1e+21"),
            ("n.small", "1e-7"),
            ("n.thousand", "1000"),
            ("n.hex", "31"),
            ("n.minus()", "0"),
            // halfway between two shortest forms
            (r#"n.num("1978441008424287.25")"#, "1978441008424287.2"),
        ] {
            assert_eq!(value(&module, expression), expected, "{expression}");
        }
        for expression in ["n.octal", "n.huge"] {
            refuses(&module, expression);
        }
    }

    #[test]
    fn push_appends_to_a_local_array_and_returns_the_new_length() {
        let module = helpers(
            "includes/p.js",
            r#"
            function where(a, b) {
              const out = [];
              if (a) out.push(a);
              if (b) { out.push(b); }
              return out.join(" AND ");
            }
            function count() { let out = ["x"]; const n = out.push("y", "z"); return n + ":" + out.length; }
            function alias() { const out = []; const same = out; out.push("a"); return same.join(); }
            function seen() { const out = []; const show = () => out.join(); out.push("a"); return show(); }
            // without semicolons an arrow ends where the next statement begins
            function bare(v) {
              const out = []
              const same = x => x
              out.push(same(v))
              return out.join()
            }
            module.exports = { where, count, alias, seen, bare };
            "#,
        );
        for (expression, expected) in [
            (r#"p.where("x > 0", "y > 0")"#, "x > 0 AND y > 0"),
            (r#"p.where("", "y > 0")"#, "y > 0"),
            ("p.count()", "3:3"),
            ("p.alias()", "a"),
            ("p.seen()", "a"),
            (r#"p.bare("q")"#, "q"),
        ] {
            assert_eq!(value(&module, expression), expected, "{expression}");
        }
    }

    #[test]
    fn a_push_that_could_change_what_other_actions_read_is_refused() {
        // in Dataform the module is loaded once, so a change to a module array is seen by every
        // later action, in an order this evaluator does not know
        for text in [
            // the module's own array
            "const L = [\"a\"];\nconst add = (v) => { L.push(v); return L.join(); };\n\
             const read = () => L.join();\nmodule.exports = { add, read, L };\n",
            // through a parameter
            "const L = [\"a\"];\nconst add = (list) => { list.push(\"b\"); return list.join(); };\n\
             const read = () => L.join();\nconst go = () => add(L);\nmodule.exports = { add: go, read, L };\n",
            // while the module loads
            "const L = [];\nL.push(\"a\");\nconst read = () => L.join();\n\
             const add = read;\nmodule.exports = { add, read, L };\n",
            "const L = [];\nfor (let i = 0; i < 2; i++) { L.push(i); }\n\
             const read = () => L.join();\nconst add = read;\nmodule.exports = { add, read, L };\n",
            // a block of the module is not a function
            "if (true) {\n  const L = [];\n}\nconst add = () => { L.push(\"b\"); return L.join(); };\n\
             const read = () => L.join();\nmodule.exports = { add, read, L };\n",
            // an alias of a module array
            "const L = [\"a\"];\nconst add = () => { const x = [L][0]; x.push(\"b\"); return x.join(); };\n\
             const read = () => L.join();\nmodule.exports = { add, read, L };\n",
        ] {
            let module = helpers("includes/m.js", text);
            for expression in ["m.add(\"z\")", "m.read()", "m.L.length"] {
                refuses(&module, expression);
            }
        }
        // another module's array
        let module = Includes::from_files([
            (
                "includes/a.js",
                "const L = [\"a\"];\nmodule.exports = { L };\n",
            ),
            (
                "includes/b.js",
                "const add = () => a.L.push(\"b\");\nmodule.exports = { add };\n",
            ),
        ]);
        refuses(&module, "b.add()");
        refuses(&module, "a.L.length");
        // a push written in the action itself
        let module = helpers(
            "includes/m.js",
            "const L = [\"a\"];\nmodule.exports = { L };\n",
        );
        refuses(&module, "m.L.push(\"b\")");
        assert_eq!(value(&module, "m.L.length"), "1");
    }

    #[test]
    fn a_push_onto_an_array_a_closure_keeps_is_refused() {
        // the module is loaded once, so the array lives on between calls: in JavaScript
        // `add("a")` and then `add("b")` give "a" and "a,b"
        let keeps = "(v) => { seen.push(v); return seen.join(); }";
        for text in [
            // a factory
            format!(
                "const make = () => {{ const seen = []; return {keeps}; }};\n\
                 const add = make();\nmodule.exports = {{ add }};\n"
            ),
            // an immediately invoked one
            format!(
                "const add = (() => {{ const seen = []; return {keeps}; }})();\n\
                 module.exports = {{ add }};\n"
            ),
            // an expression body
            "const make = () => { const seen = []; return (v) => seen.push(v); };\n\
             const add = make();\nmodule.exports = { add };\n"
                .to_string(),
            // made by a later assignment
            "const make = () => { const seen = [];\n\
               return (v) => { if (v) { seen.push(v); } return seen.join(); }; };\n\
             let add = null;\nadd = make();\nmodule.exports = { add };\n"
                .to_string(),
            // an object of closures
            "const make = () => { const seen = [];\n\
               return { add: (v) => { seen.push(v); return \"\"; }, read: () => seen.join() }; };\n\
             const api = make();\n\
             const add = (v) => api.add(v);\nconst read = () => api.read();\n\
             module.exports = { add, read };\n"
                .to_string(),
            // a call that does not push still reads what earlier calls pushed
            "const make = () => { const seen = [];\n\
               return (v) => { if (v) { seen.push(v); } return seen.join(); }; };\n\
             const add = make();\nmodule.exports = { add };\n"
                .to_string(),
            // a method named like a statement is a function too
            "const make = () => { const seen = [];\n\
               return { if(v) { if (v) { seen.push(v); } return seen.join(); } }; };\n\
             const api = make().if;\nconst add = (v) => api(v);\nmodule.exports = { add };\n"
                .to_string(),
            // a callback is a function of its own
            "const add = (v) => { const out = []; [v].map((x) => out.push(x)); return out.join(); };\n\
             module.exports = { add };\n"
                .to_string(),
        ] {
            let module = helpers("includes/m.js", &text);
            for expression in ["m.add(\"a\")", "m.add(\"\")", "m.read()"] {
                refuses(&module, expression);
            }
        }
    }

    #[test]
    fn a_push_receiver_that_may_be_another_array_is_refused() {
        for change in [
            "for (x of [L]) { x.push(\"b\"); }",
            "[x] = [L]; x.push(\"b\");",
            "({ x } = { x: L }); x.push(\"b\");",
            "x &&= L; x.push(\"b\");",
            "x.push.call(L, \"b\");",
            "try { throw L; } catch (x) { x.push(\"b\"); }",
        ] {
            let text = format!(
                "const L = [\"a\"];\nconst add = () => {{ let x = []; {change} return \"\"; }};\n\
                 const read = () => L.join();\nmodule.exports = {{ add, read }};\n"
            );
            refuses(&helpers("includes/m.js", &text), "m.read()");
        }
    }

    #[test]
    fn values_are_computed_as_javascript_computes_them() {
        let text = "// a comment ends at a lone return\rconst R = \"r\";\n\
             const face = () => \"\u{1F600}\".length;\n\
             const order = () => Object.keys({ b: 0, \"10\": 0, \"1\": 0, a: 0, \"01\": 0, 2: 0,\n\
               \"4294967295\": 0, \"4294967294\": 0 }).join();\n\
             const values = () => Object.values({ b: \"b\", \"1\": \"one\" }).join();\n\
             const entries = () => Object.entries({ b: 0, \"0\": 1 }).map((e) => e[0]).join();\n\
             const third = () => [\"y\"].map((x, i, all) => all[i]).join();\n\
             const trim = () => \"\u{feff}a\u{a0}\".trim();\n\
             const before = () => (\"\u{1F600}\" < \"\u{ff61}\" ? \"yes\" : \"no\");\n\
             const lines = `a\r\nb\rc`;\n\
             const joined = \"a\\\u{2028}b\";\n\
             module.exports = { R, face, order, values, entries, third, trim, before, lines, joined };\n";
        let module = helpers("includes/v.js", text);
        for (expression, expected) in [
            ("v.R", "r"),
            ("v.face()", "2"),
            ("v.order()", "1,2,10,4294967294,b,a,01,4294967295"),
            ("v.values()", "one,b"),
            ("v.entries()", "0,b"),
            ("v.third()", "y"),
            ("v.trim()", "a"),
            ("v.before()", "yes"),
            ("v.lines", "a\nb\nc"),
            ("v.joined", "ab"),
        ] {
            assert_eq!(value(&module, expression), expected, "{expression}");
        }
    }

    #[test]
    fn a_case_change_that_depends_on_the_unicode_version_is_refused() {
        let module = helpers(
            "includes/m.js",
            "const up = (v) => v.toUpperCase();\nconst low = (v) => v.toLowerCase();\n\
             module.exports = { up, low };\n",
        );
        refuses(&module, "m.up(\"\u{277}\")");
        refuses(&module, "m.low(\"\u{a7dd}\")");
        assert_eq!(value(&module, "m.up(\"\u{e9}\u{df}\")"), "\u{c9}SS");
    }

    #[test]
    fn an_expression_that_is_only_partly_read_is_refused() {
        for body in [
            "const v = 1 | 2;",
            "const v = 1 & 3;",
            "const v = 1 ^ 3;",
            "const v = 1 << 2;",
            "const v = 8 >> 1;",
            "const v = 2 ** 3;",
            "const v = null ?? \"q\";",
            "const v = \"a\" in {};",
            "const v = 1++;",
            "const v = \"a\" `b`;",
            "const v = 1, w = 2;",
            "exports.v = 1 | 2;",
            "const v = () => {\n  return\n  \"a\";\n};",
            "const v = \"\\01\";",
            "const v = \"\\1\";",
            "const o = {}; const v = o.constructor ? \"a\" : \"b\";",
            "const v = Object.keys({ __proto__: \"x\" }).join();",
        ] {
            let text = if body.starts_with("exports") {
                format!("{body}\n")
            } else {
                format!("{body}\nmodule.exports = {{ v }};\n")
            };
            let module = helpers("includes/m.js", &text);
            for expression in ["m.v", "m.v()"] {
                refuses(&module, expression);
            }
        }
    }

    #[test]
    fn a_statement_that_is_not_read_hides_what_it_could_change() {
        for statement in [
            "T.n = \"b\";",
            "T[\"n\"] = \"b\";",
            "L.reverse();",
            "Object.assign(T, { n: \"b\" });",
            "for (let i = 0; i < 1; i++) { x = \"b\"; }",
            "{ x = \"b\"; }",
            "x += \"b\";",
            "delete T.n;",
            "init();",
            "const a = 1, b = (x = \"b\");",
            "if (dataform.on) { module.exports.x = \"b\"; }",
            "if (true) { const x = \"b\"; }",
        ] {
            let text = format!(
                "let x = \"a\";\nconst T = {{ n: \"a\" }};\nconst L = [\"a\", \"b\"];\n\
                 function init() {{ x = \"b\"; }}\nmodule.exports = {{ x, T, L }};\n{statement}\n"
            );
            let module = helpers("includes/m.js", &text);
            let changed: &[&str] = match statement {
                s if s.starts_with('T') || s.starts_with("Object") || s.starts_with("delete") => {
                    &["m.T.n"]
                }
                s if s.starts_with('L') => &["m.L.join()"],
                _ => &["m.x"],
            };
            for expression in changed {
                refuses(&module, expression);
            }
        }
    }

    #[test]
    fn a_write_inside_a_function_hides_what_it_writes() {
        for (write, read) in [
            ("x = \"b\";", "x"),
            ("x++;", "x"),
            ("T.n = \"b\";", "T.n"),
            ("T[\"n\"] = \"b\";", "T.n"),
            ("delete T.n;", "T.n"),
            ("L.splice(0, 1);", "L.join()"),
            ("L.length = 0;", "L.join()"),
            ("Object.assign(T, { n: \"b\" });", "T.n"),
            ("const same = T; same.n = \"b\";", "T.n"),
        ] {
            let text = format!(
                "let x = \"a\";\nconst T = {{ n: \"a\" }};\nconst L = [\"a\", \"b\"];\n\
                 const set = () => {{ {write} return \"\"; }};\nconst z = set();\n\
                 const read = () => {read};\nmodule.exports = {{ read, z }};\n"
            );
            refuses(&helpers("includes/m.js", &text), "m.read()");
        }
        // what a function makes for itself is its own
        let module = helpers(
            "includes/m.js",
            "const T = { n: \"a\" };\n\
             function own(v) { let i = 0; i++; v = v || \"d\"; const out = {}; out.a = v; return out; }\n\
             function list() { const out = [\"b\"]; out.sort(); return out; }\n\
             const names = [\"q\"].map((c) => c).sort();\n\
             module.exports = { T, own, list };\n",
        );
        assert_eq!(value(&module, "m.T.n"), "a");
    }

    #[test]
    fn a_closure_does_not_keep_an_old_value() {
        for body in [
            "let x = \"a\"; const g = () => x; x = \"b\"; return g();",
            "let x = \"a\"; const g = () => x; if (true) { x = \"b\"; } return g();",
            "const g = () => h; const h = \"local\"; return g();",
            "const g = (n) => (n ? g(0) : \"a\"); return g(1);",
        ] {
            let text = format!(
                "const h = \"module\";\nconst g = () => \"module\";\n\
                 const v = () => {{ {body} }};\nmodule.exports = {{ v }};\n"
            );
            refuses(&helpers("includes/m.js", &text), "m.v()");
        }
        // a name the closure binds for itself is not the one declared later
        let module = helpers(
            "includes/m.js",
            "const v = () => { const out = [\"a\"].map((s) => s).join(); const s = \"-\"; return out + s; };\n\
             module.exports = { v };\n",
        );
        assert_eq!(value(&module, "m.v()"), "a-");
    }

    #[test]
    fn a_value_taken_before_a_name_changes_is_not_read_as_the_new_one() {
        for (body, expression) in [
            ("let x = \"a\";\nconst y = x;\nx = \"b\";", "m.y"),
            ("let x = \"a\";\nconst y = [x];\nx = \"b\";", "m.y.join()"),
            (
                "let x = \"a\";\nconst f = () => x;\nconst y = f();\nx = \"b\";",
                "m.y",
            ),
            ("const y = x;\nvar x = \"b\";", "m.y"),
            ("let x = \"a\";\nexports.y = x;\nx = \"b\";", "m.y"),
            (
                "let x = \"a\";\nmodule.exports = { y: x };\nx = \"b\";",
                "m.y",
            ),
        ] {
            let text = if body.contains("exports") {
                format!("{body}\n")
            } else {
                format!("{body}\nmodule.exports = {{ y }};\n")
            };
            refuses(&helpers("includes/m.js", &text), expression);
        }
        // functions see the latest value, and `var` without a value changes nothing
        let module = helpers(
            "includes/m.js",
            "let x = \"a\";\nconst f = () => x;\nconst g = f;\nvar w = \"w\";\n\
             module.exports = { f, g };\nx = \"b\";\nvar w;\nexports.w = \"\";\n\
             module.exports.w = w;\n",
        );
        for (expression, expected) in [("m.f()", "b"), ("m.g()", "b"), ("m.w", "w")] {
            assert_eq!(value(&module, expression), expected, "{expression}");
        }
    }

    #[test]
    fn exports_handed_around_are_not_read() {
        // whoever holds the object can change what the module exports
        for body in [
            "const m = module.exports;\nconst set = () => { m.x = \"b\"; return \"\"; };",
            "const set = () => { Object.assign(module.exports, { x: \"b\" }); return \"\"; };",
            "const put = (o) => { o.x = \"b\"; return \"\"; };\nconst set = () => put(exports);",
        ] {
            let text = format!("exports.x = \"a\";\n{body}\nexports.set = set;\n");
            refuses(&helpers("includes/m.js", &text), "m.x");
        }
    }

    #[test]
    fn a_write_into_another_module_hides_what_it_could_change() {
        for write in [
            "a.MODE = \"y\";",
            "const b = require(\"includes/a\"); b.MODE = \"y\";",
            "require(\"includes/a\").MODE = \"y\";",
        ] {
            let other = format!(
                "const set = () => {{ {write} return \"\"; }};\nmodule.exports = {{ set }};\n"
            );
            let module = Includes::from_files([
                ("includes/a.js", "module.exports = { MODE: \"x\" };\n"),
                ("includes/b.js", other.as_str()),
            ]);
            refuses(&module, "a.MODE");
        }
    }

    #[test]
    fn calling_a_function_named_like_an_array_method_changes_nothing() {
        let module = Includes::from_files([
            (
                "includes/a.js",
                "const shift = (v) => v;\nmodule.exports = { L: [\"a\"], shift };\n",
            ),
            (
                "includes/b.js",
                "const d = require(\"includes/a\");\n\
                 const f = (v) => a.shift(v);\nconst g = (v) => d.fill(v);\n\
                 const h = (make) => { const k = (sep = \"-\") => sep; return make; };\n\
                 const sep = \"+\";\nmodule.exports = { f, g, h, sep };\n",
            ),
        ]);
        for (expression, expected) in [("a.L.join()", "a"), ("b.sep", "+")] {
            assert_eq!(value(&module, expression), expected, "{expression}");
        }
    }

    #[test]
    fn replacing_module_exports_drops_the_earlier_exports() {
        let module = helpers(
            "includes/m.js",
            "exports.a = \"1\";\nmodule.exports = { b: \"2\" };\nexports.c = \"3\";\n\
             module.exports.d = \"4\";\n",
        );
        for (expression, expected) in [("m.b", "2"), ("m.d", "4")] {
            assert_eq!(value(&module, expression), expected, "{expression}");
        }
        for expression in ["m.a", "m.c"] {
            refuses(&module, expression);
        }
    }
}

//! A safe-subset static evaluator for the JavaScript helpers of `includes/*.js`.
//!
//! A SQLX body may call a helper (`${calendar.fiscalWeekStart("order_date")}`) or read a constant
//! (`${constants.FACT_DATASET}`). Without a compiled graph the loader would mask such an
//! expression. This module evaluates it instead, when every step stays inside a tiny subset:
//!
//! * literals (strings, template literals, numbers, booleans, `null`), array and object literals,
//!   `const` / `let` bindings, property lookups (`a.b`, `a["b"]`, `a[0]`);
//! * pure functions (`function f(a) { return ... }`, arrow functions) that return an expression
//!   built from `+`, `-`, `*`, `/`, `%`, comparisons, `&&`, `||`, `!`, `?:`, template literals,
//!   calls of other such functions and a few pure methods (`toUpperCase`, `toLowerCase`, `trim`,
//!   `join`, `map`, `replace`, `replaceAll`, `.length`);
//! * `module.exports = {...}`, `exports.name = ...`.
//!
//! Nothing here runs code: the source is tokenised and parsed into a small tree that is
//! interpreted with a step limit and a call-depth limit. There is no JavaScript engine, no
//! `require`, no global (`Date`, `Math`, `dataform`, ...), no assignment, no loop and no `new`.
//! Whatever falls outside the subset gives a [`HelperFailure`] naming the file, the function and a
//! typed [`HelperReasonKind`]; the caller leaves the expression masked and reports it.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use indexmap::IndexMap;
use kumosql_sql::js::{skip_js_braces, skip_js_string, strip_comments};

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
enum Tok {
    Ident(String),
    Num(f64),
    Str(String),
    /// Literal text and the source of each `${...}` part, in order.
    Template(Vec<TemplatePiece>),
    Punct(&'static str),
}

#[derive(Debug, Clone, PartialEq)]
enum TemplatePiece {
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
        Some('0') => out.push('\0'),
        Some('u' | 'x') => return Err(Fail::syntax("unicode or hex escape")),
        Some(other) => out.push(other),
        None => {}
    }
    Ok(())
}

fn lex(text: &str) -> Res<Vec<Tok>> {
    let mut toks = Vec::new();
    let mut i = 0;
    while i < text.len() {
        let c = text[i..].chars().next().unwrap_or(' ');
        if c.is_whitespace() {
            i += c.len_utf8();
        } else if c.is_alphabetic() || c == '_' || c == '$' {
            let end = text[i..]
                .find(|ch: char| !(ch.is_alphanumeric() || ch == '_' || ch == '$'))
                .map_or(text.len(), |e| i + e);
            toks.push(Tok::Ident(text[i..end].to_string()));
            i = end;
        } else if c.is_ascii_digit() {
            let end = text[i..]
                .find(|ch: char| !(ch.is_ascii_digit() || ch == '.'))
                .map_or(text.len(), |e| i + e);
            let value = text[i..end]
                .parse::<f64>()
                .map_err(|_| Fail::syntax("number"))?;
            toks.push(Tok::Num(value));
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
        if c == '\\' {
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

#[derive(Debug, PartialEq)]
struct FuncDef {
    name: String,
    params: Vec<(String, Option<Expr>)>,
    body: Vec<Stmt>,
}

#[derive(Debug, Clone, PartialEq)]
enum Stmt {
    Bind(String, Expr),
    Return(Expr),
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
            toks: lex(&strip_comments(text))?,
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

    fn params(&mut self) -> Res<Vec<(String, Option<Expr>)>> {
        let mut params = Vec::new();
        self.expect_punct("(")?;
        while !self.eat_punct(")") {
            let name = self.ident().map_err(|_| {
                Fail::syntax("a parameter that is not a plain name (rest or destructured)")
            })?;
            if self.is_punct("...") {
                return Err(Fail::syntax("rest parameter"));
            }
            let default = if self.eat_punct("=") {
                Some(self.expr()?)
            } else {
                None
            };
            params.push((name, default));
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
            body.push(self.statement()?);
        }
        Ok(body)
    }

    fn statement(&mut self) -> Res<Stmt> {
        let stmt = if self.is_ident("return") {
            self.at += 1;
            Stmt::Return(self.expr()?)
        } else if self.is_ident("const") || self.is_ident("let") {
            self.at += 1;
            let name = self.ident().map_err(|_| Fail::syntax("destructuring"))?;
            self.expect_punct("=")?;
            Stmt::Bind(name, self.expr()?)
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
        Ok(Expr::Func(Arc::new(FuncDef { name, params, body })))
    }

    fn arrow(&mut self) -> Res<Expr> {
        let params = if self.is_punct("(") {
            self.params()?
        } else {
            vec![(self.ident()?, None)]
        };
        self.expect_punct("=>")?;
        let body = if self.is_punct("{") {
            self.block()?
        } else {
            vec![Stmt::Return(self.expr()?)]
        };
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
                    if self.eat_punct(":") {
                        props.push((key, self.expr()?));
                    } else if self.is_punct("(") {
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
        }
    }
}

fn number_text(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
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
    Array(Vec<Value>),
    Object(IndexMap<String, Value>),
    Func(Closure),
    /// The exports of an `includes/` module (an index into [`Includes::modules`]).
    Module(usize),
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
    parent: Option<Arc<Env>>,
}

impl Env {
    fn root() -> Arc<Env> {
        Arc::new(Env {
            vars: HashMap::new(),
            parent: None,
        })
    }

    fn get(&self, name: &str) -> Option<Value> {
        self.vars
            .get(name)
            .cloned()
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
    /// A statement the parser could not read, named when it binds a name.
    Opaque(Fail),
}

struct Module {
    file: String,
    bindings: HashMap<String, Binding>,
    /// Exported members in order: name -> expression (by binding name or literal).
    exports: Vec<(String, Expr)>,
    /// A whole-module `module.exports = <expression>` that is not an object literal.
    export_failure: Option<Fail>,
}

/// The `includes/*.js` modules of a project, ready to evaluate expressions.
#[derive(Default)]
pub struct Includes {
    names: Vec<String>,
    modules: Vec<Module>,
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
            includes.modules.push(read_module(path, text));
        }
        includes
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
                includes: self,
                fuel: FUEL,
                depth: 0,
            };
            let value = run.eval(&expr, &Env::root(), None)?;
            let text = value.scalar_text().ok_or_else(|| {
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

// ------------------------------------------------------------------------ reading a module

fn read_module(file: &str, text: &str) -> Module {
    let mut module = Module {
        file: file.to_string(),
        bindings: HashMap::new(),
        exports: Vec::new(),
        export_failure: None,
    };
    let stripped = strip_comments(text);
    let toks = match lex(&stripped) {
        Ok(t) => t,
        Err(fail) => {
            module.export_failure = Some(fail);
            return module;
        }
    };
    let mut parser = Parser {
        toks,
        at: 0,
        depth: 0,
    };
    while !parser.done() {
        if parser.eat_punct(";") {
            continue;
        }
        let start = parser.at;
        match top_level_statement(&mut parser, &mut module) {
            Ok(()) => {}
            Err(fail) => {
                // name the binding the statement would have made, then skip to its end
                let name = binding_name(&parser.toks, start);
                parser.at = skip_statement(&parser.toks, start);
                match name {
                    Some(name) => {
                        module.bindings.insert(name, Binding::Opaque(fail));
                    }
                    None => {
                        if module.export_failure.is_none() {
                            module.export_failure = Some(fail);
                        }
                    }
                }
            }
        }
    }
    module
}

fn binding_name(toks: &[Tok], start: usize) -> Option<String> {
    match (toks.get(start), toks.get(start + 1)) {
        (Some(Tok::Ident(k)), Some(Tok::Ident(n)))
            if matches!(k.as_str(), "const" | "let" | "var" | "function") =>
        {
            Some(n.clone())
        }
        _ => None,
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
                        Some(Tok::Ident(k)) if matches!(k.as_str(), "function" | "class" | "if" | "for" | "while" | "switch" | "try")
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

fn top_level_statement(parser: &mut Parser, module: &mut Module) -> Res<()> {
    if parser.is_ident("const") || parser.is_ident("let") || parser.is_ident("var") {
        parser.at += 1;
        let name = parser
            .ident()
            .map_err(|_| Fail::syntax("destructuring or a computed binding"))?;
        parser.expect_punct("=")?;
        let expr = parser.expr()?;
        parser.eat_punct(";");
        module.bindings.insert(name, Binding::Expr(expr));
        return Ok(());
    }
    if parser.is_ident("function") {
        parser.at += 1;
        let name = parser.ident()?;
        let func = parser.function_rest(name.clone())?;
        module.bindings.insert(name, Binding::Expr(func));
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
            parser.eat_punct(";");
            module.exports.retain(|(n, _)| *n != member);
            module.exports.push((member, expr));
            return Ok(());
        }
        if !whole {
            return Err(Fail::syntax("exports"));
        }
        parser.expect_punct("=")?;
        let expr = parser.expr()?;
        parser.eat_punct(";");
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

struct Run<'a> {
    includes: &'a Includes,
    fuel: usize,
    depth: usize,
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
        &self.includes.modules[index]
    }

    /// A name in scope: locals, then the module's own bindings, then (at the top) a module name.
    fn lookup(&mut self, name: &str, env: &Arc<Env>, module: Option<usize>) -> Res<Value> {
        if let Some(value) = env.get(name) {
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
                    Ok(named(value, name))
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
        match self.includes.names.iter().position(|n| n == name) {
            Some(index) => Ok(Value::Module(index)),
            None => Err(Fail::new(
                HelperReasonKind::UnknownIdentifier,
                format!("`{name}` is not an includes module"),
            )),
        }
    }

    fn member(&mut self, object: Value, name: &str) -> Res<Value> {
        match object {
            Value::Module(index) => {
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
                        Ok(named(value, name))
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
            Value::Object(map) => Ok(map.get(name).cloned().unwrap_or(Value::Undefined)),
            Value::Array(items) if name == "length" => Ok(Value::Num(items.len() as f64)),
            Value::Str(s) if name == "length" => Ok(Value::Num(s.chars().count() as f64)),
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
            Expr::Array(items) => Value::Array(
                items
                    .iter()
                    .map(|e| self.eval(e, env, module))
                    .collect::<Res<_>>()?,
            ),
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
                        items.get(*n as usize).cloned().unwrap_or(Value::Undefined)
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

    fn apply(&mut self, closure: &Closure, args: Vec<Value>) -> Res<Value> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            self.depth -= 1;
            return Err(Fail::new(HelperReasonKind::LimitExceeded, "call depth"));
        }
        let module = (closure.module != usize::MAX).then_some(closure.module);
        let mut vars: HashMap<String, Value> = HashMap::new();
        let fn_label = if closure.name.is_empty() {
            "(anonymous function)"
        } else {
            &closure.name
        };
        for (i, (param, default)) in closure.def.params.iter().enumerate() {
            let value = match args.get(i) {
                Some(v) if !matches!(v, Value::Undefined) => v.clone(),
                _ => match default {
                    Some(expr) => {
                        let scope = Arc::new(Env {
                            vars: vars.clone(),
                            parent: Some(Arc::clone(&closure.env)),
                        });
                        match self.eval(expr, &scope, module) {
                            Ok(v) => v,
                            Err(mut fail) => {
                                self.depth -= 1;
                                if fail.site.is_none() {
                                    fail.site = site(module.map(|m| self.module(m)), fn_label);
                                }
                                return Err(fail);
                            }
                        }
                    }
                    None => Value::Undefined,
                },
            };
            vars.insert(param.clone(), value);
        }
        let mut result = Ok(Value::Undefined);
        for stmt in &closure.def.body {
            let scope = Arc::new(Env {
                vars: vars.clone(),
                parent: Some(Arc::clone(&closure.env)),
            });
            match stmt {
                Stmt::Bind(name, e) => match self.eval(e, &scope, module) {
                    Ok(v) => {
                        vars.insert(name.clone(), v);
                    }
                    Err(f) => {
                        result = Err(f);
                        break;
                    }
                },
                Stmt::Return(e) => {
                    result = self.eval(e, &scope, module);
                    break;
                }
            }
        }
        self.depth -= 1;
        result.map_err(|mut fail| {
            if fail.site.is_none() {
                fail.site = site(
                    module.map(|m| self.module(m)),
                    if closure.name.is_empty() {
                        "(anonymous function)"
                    } else {
                        &closure.name
                    },
                );
            }
            fail
        })
    }

    fn object_builtin(&mut self, name: &str, args: Vec<Value>) -> Res<Value> {
        let Some(Value::Object(map)) = args.first() else {
            return Err(Fail::new(
                HelperReasonKind::NonLiteralArgument,
                format!("`Object.{name}` needs an object argument"),
            ));
        };
        Ok(Value::Array(match name {
            "keys" => map.keys().cloned().map(Value::Str).collect(),
            "values" => map.values().cloned().collect(),
            _ => map
                .iter()
                .map(|(k, v)| Value::Array(vec![Value::Str(k.clone()), v.clone()]))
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
            (Value::Str(s), "toUpperCase") => Ok(Value::Str(s.to_uppercase())),
            (Value::Str(s), "toLowerCase") => Ok(Value::Str(s.to_lowercase())),
            (Value::Str(s), "trim") => Ok(Value::Str(s.trim().to_string())),
            (Value::Str(s), "toString") => Ok(Value::Str(s)),
            (Value::Str(s), "replaceAll") => {
                Ok(Value::Str(s.replace(&text_arg(0)?, &text_arg(1)?)))
            }
            (Value::Str(s), "replace") => {
                Ok(Value::Str(s.replacen(&text_arg(0)?, &text_arg(1)?, 1)))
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
                for item in &items {
                    parts.push(item.scalar_text().ok_or_else(|| {
                        Fail::new(
                            HelperReasonKind::NonScalarResult,
                            "an array item that is not text, a number or a boolean",
                        )
                    })?);
                }
                Ok(Value::Str(parts.join(&separator)))
            }
            (Value::Array(items), "map") => {
                let Some(Value::Func(function)) = args.first() else {
                    return Err(Fail::new(
                        HelperReasonKind::UnsupportedCall,
                        "`map` needs a function",
                    ));
                };
                let mut mapped = Vec::new();
                for (i, item) in items.into_iter().enumerate() {
                    mapped.push(self.apply(function, vec![item, Value::Num(i as f64)])?);
                }
                Ok(Value::Array(mapped))
            }
            (_, other) => Err(Fail::new(
                HelperReasonKind::UnsupportedCall,
                format!("the method `{other}` is not in the safe subset"),
            )),
        }
    }
}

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
                (Value::Str(a), Value::Str(b)) => Some(a.cmp(b)),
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
}

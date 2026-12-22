//! GoogleSQL (BigQuery) lexer.
//!
//! [`tokenize`] returns the significant tokens; [`tokenize_with_trivia`] also returns whitespace and
//! comments so a formatter can lay the text out again without losing anything. Every token keeps
//! its byte [`Span`] in the source and its exact source text.

use crate::error::{Result, SqlError};
use serde::{Deserialize, Serialize};

/// A byte range `start..end` in the source text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

impl Span {
    pub fn new(start: usize, end: usize) -> Self {
        Span { start, end }
    }

    /// The smallest span covering both.
    pub fn union(self, other: Span) -> Span {
        Span::new(self.start.min(other.start), self.end.max(other.end))
    }

    pub fn len(&self) -> usize {
        self.end.saturating_sub(self.start)
    }

    pub fn is_empty(&self) -> bool {
        self.end <= self.start
    }
}

/// Which quotes delimit a string, bytes literal or quoted name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum QuoteStyle {
    #[default]
    Single,
    Double,
    TripleSingle,
    TripleDouble,
}

impl QuoteStyle {
    pub fn delimiter(self) -> &'static str {
        match self {
            QuoteStyle::Single => "'",
            QuoteStyle::Double => "\"",
            QuoteStyle::TripleSingle => "'''",
            QuoteStyle::TripleDouble => "\"\"\"",
        }
    }

    pub fn is_triple(self) -> bool {
        matches!(self, QuoteStyle::TripleSingle | QuoteStyle::TripleDouble)
    }

    pub fn quote_char(self) -> char {
        match self {
            QuoteStyle::Single | QuoteStyle::TripleSingle => '\'',
            QuoteStyle::Double | QuoteStyle::TripleDouble => '"',
        }
    }
}

/// The kind of comment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CommentKind {
    /// `-- text`
    DoubleDash,
    /// `# text`
    Hash,
    /// `/* text */`
    Block,
}

/// Punctuation and operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Punct {
    /// `|>`
    Pipe,
    /// `!=`
    NotEq,
    /// `<>`
    LtGt,
    LtEq,
    GtEq,
    /// `||`
    Concat,
    /// `=>`
    FatArrow,
    /// `->`
    Arrow,
    /// `::`
    DoubleColon,
    ShiftLeft,
    ShiftRight,
    Dot,
    Comma,
    Semicolon,
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Eq,
    Lt,
    Gt,
    Ampersand,
    Bar,
    Caret,
    Tilde,
    Colon,
    Question,
    Bang,
}

impl Punct {
    pub fn as_str(self) -> &'static str {
        match self {
            Punct::Pipe => "|>",
            Punct::NotEq => "!=",
            Punct::LtGt => "<>",
            Punct::LtEq => "<=",
            Punct::GtEq => ">=",
            Punct::Concat => "||",
            Punct::FatArrow => "=>",
            Punct::Arrow => "->",
            Punct::DoubleColon => "::",
            Punct::ShiftLeft => "<<",
            Punct::ShiftRight => ">>",
            Punct::Dot => ".",
            Punct::Comma => ",",
            Punct::Semicolon => ";",
            Punct::LParen => "(",
            Punct::RParen => ")",
            Punct::LBracket => "[",
            Punct::RBracket => "]",
            Punct::LBrace => "{",
            Punct::RBrace => "}",
            Punct::Plus => "+",
            Punct::Minus => "-",
            Punct::Star => "*",
            Punct::Slash => "/",
            Punct::Percent => "%",
            Punct::Eq => "=",
            Punct::Lt => "<",
            Punct::Gt => ">",
            Punct::Ampersand => "&",
            Punct::Bar => "|",
            Punct::Caret => "^",
            Punct::Tilde => "~",
            Punct::Colon => ":",
            Punct::Question => "?",
            Punct::Bang => "!",
        }
    }
}

/// What a token is.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TokenKind {
    /// An unquoted identifier or keyword: the parser decides which from context.
    Word,
    /// A backtick-quoted identifier, with its decoded value (`` `a.b` `` is `a.b`).
    QuotedIdentifier(String),
    /// A string literal with its decoded value.
    String {
        value: String,
        raw: bool,
        quote: QuoteStyle,
    },
    /// A bytes literal with its decoded value.
    Bytes {
        value: Vec<u8>,
        raw: bool,
        quote: QuoteStyle,
    },
    /// An integer literal (decimal or `0x` hexadecimal) as written.
    Integer,
    /// A floating point literal as written.
    Float,
    /// `@name`, holding `name`.
    Parameter(String),
    /// `@@name`, holding `name` (dots included).
    SystemVariable(String),
    Punct(Punct),
    Comment(CommentKind),
    Whitespace,
}

/// One token with its exact source text and span.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Token {
    pub kind: TokenKind,
    pub text: String,
    pub span: Span,
}

impl Token {
    pub fn is_trivia(&self) -> bool {
        matches!(self.kind, TokenKind::Comment(_) | TokenKind::Whitespace)
    }

    pub fn is_comment(&self) -> bool {
        matches!(self.kind, TokenKind::Comment(_))
    }

    pub fn is_word(&self) -> bool {
        matches!(self.kind, TokenKind::Word)
    }

    /// Whether this is the unquoted word `keyword` (case-insensitive).
    pub fn is_keyword(&self, keyword: &str) -> bool {
        self.is_word() && self.text.eq_ignore_ascii_case(keyword)
    }

    pub fn is_punct(&self, punct: Punct) -> bool {
        self.kind == TokenKind::Punct(punct)
    }

    /// The upper-cased text of a word, empty for anything else.
    pub fn upper(&self) -> String {
        if self.is_word() {
            self.text.to_ascii_uppercase()
        } else {
            String::new()
        }
    }
}

/// GoogleSQL reserved keywords: never an unquoted identifier (except after a `.`).
pub const RESERVED_KEYWORDS: &[&str] = &[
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

/// Whether `word` is a GoogleSQL reserved keyword (case-insensitive).
pub fn is_reserved_keyword(word: &str) -> bool {
    RESERVED_KEYWORDS
        .binary_search_by(|kw| {
            let mut a = kw.bytes();
            let mut b = word.bytes().map(|c| c.to_ascii_uppercase());
            loop {
                match (a.next(), b.next()) {
                    (Some(x), Some(y)) if x == y => {}
                    (Some(x), Some(y)) => return x.cmp(&y),
                    (None, None) => return std::cmp::Ordering::Equal,
                    (None, Some(_)) => return std::cmp::Ordering::Less,
                    (Some(_), None) => return std::cmp::Ordering::Greater,
                }
            }
        })
        .is_ok()
}

/// The significant tokens of `sql` (no whitespace or comments).
pub fn tokenize(sql: &str) -> Result<Vec<Token>> {
    let mut lexer = Lexer::new(sql);
    lexer.skip_trivia = true;
    lexer.run()
}

/// Every token of `sql`, whitespace and comments included, in order. Concatenating their texts gives `sql`.
pub fn tokenize_with_trivia(sql: &str) -> Result<Vec<Token>> {
    Lexer::new(sql).run()
}

/// Like [`tokenize`], with `$` allowed inside identifiers (`EXPR$0`) and at the start of a name (`$f1`).
pub fn tokenize_extended(sql: &str) -> Result<Vec<Token>> {
    let mut lexer = Lexer::new(sql);
    lexer.dollar_in_words = true;
    lexer.skip_trivia = true;
    lexer.run()
}

/// The comments of `sql`, in order.
pub fn comments(sql: &str) -> Result<Vec<Token>> {
    Ok(tokenize_with_trivia(sql)?
        .into_iter()
        .filter(Token::is_comment)
        .collect())
}

struct Lexer<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    tokens: Vec<Token>,
    /// Index in `tokens` of the last significant token.
    last_significant: Option<usize>,
    /// `$` continues an identifier (`EXPR$0`) and starts one when a letter or `_` follows
    /// (`$f1`); BigQuery has no such names.
    dollar_in_words: bool,
    /// When true, whitespace and comments are skipped without allocating tokens or strings.
    skip_trivia: bool,
}

/// The byte offset just past the quoted text (`'`, `"`, backtick or triple-quoted) opening at
/// `start`, or the length of `text` when it never closes. A backslash escapes the next byte. For
/// scanners that only need to step over literals in text the lexer cannot read, such as SQLX.
pub fn quoted_end(text: &[u8], start: usize) -> usize {
    let quote = text[start];
    let triple = quote != b'`' && text[start..].starts_with(&[quote; 3]);
    let close = &[quote; 3][..if triple { 3 } else { 1 }];
    let mut i = start + close.len();
    while i < text.len() {
        if text[i] == b'\\' {
            i += 2;
        } else if text[i..].starts_with(close) {
            return i + close.len();
        } else {
            i += 1;
        }
    }
    text.len()
}

fn is_ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_'
}

fn is_ident_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

impl<'a> Lexer<'a> {
    fn new(src: &'a str) -> Self {
        Lexer {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            tokens: Vec::new(),
            last_significant: None,
            dollar_in_words: false,
            skip_trivia: false,
        }
    }

    fn peek(&self, offset: usize) -> u8 {
        *self.bytes.get(self.pos + offset).unwrap_or(&0)
    }

    #[inline]
    fn starts_with(&self, text: &str) -> bool {
        self.bytes[self.pos..].starts_with(text.as_bytes())
    }

    fn push(&mut self, kind: TokenKind, start: usize) {
        let trivia = matches!(kind, TokenKind::Comment(_) | TokenKind::Whitespace);
        if self.skip_trivia && trivia {
            return;
        }
        let token = Token {
            kind,
            text: self.src[start..self.pos].to_string(),
            span: Span::new(start, self.pos),
        };
        if !trivia {
            self.last_significant = Some(self.tokens.len());
        }
        self.tokens.push(token);
    }

    fn previous_adjacent(&self, start: usize) -> Option<&Token> {
        let token = &self.tokens[self.last_significant?];
        (token.span.end == start).then_some(token)
    }

    fn error(&self, start: usize, message: &str) -> SqlError {
        SqlError::lex(self.src, Span::new(start, self.src.len()), message)
    }

    fn run(mut self) -> Result<Vec<Token>> {
        while self.pos < self.bytes.len() {
            let start = self.pos;
            let c = self.peek(0);
            if c.is_ascii_whitespace() {
                while self.pos < self.bytes.len() && self.peek(0).is_ascii_whitespace() {
                    self.pos += 1;
                }
                self.push(TokenKind::Whitespace, start);
            } else if self.starts_with("--") || c == b'#' {
                let kind = if c == b'#' {
                    CommentKind::Hash
                } else {
                    CommentKind::DoubleDash
                };
                while self.pos < self.bytes.len() && self.peek(0) != b'\n' && self.peek(0) != b'\r'
                {
                    self.pos += 1;
                }
                self.push(TokenKind::Comment(kind), start);
            } else if self.starts_with("/*") {
                match self.src[self.pos + 2..].find("*/") {
                    Some(end) => self.pos += 2 + end + 2,
                    None => return Err(self.error(start, "unterminated block comment")),
                }
                self.push(TokenKind::Comment(CommentKind::Block), start);
            } else if c == b'`' {
                let value = self.quoted_identifier(start)?;
                self.push(TokenKind::QuotedIdentifier(value), start);
            } else if c == b'\'' || c == b'"' {
                let (value, quote) = self.string_body(start, false)?;
                self.push(
                    TokenKind::String {
                        value,
                        raw: false,
                        quote,
                    },
                    start,
                );
            } else if is_ident_start(c)
                || (self.dollar_in_words && c == b'$' && is_ident_start(self.peek(1)))
            {
                self.word_or_prefixed_string(start)?;
            } else if c.is_ascii_digit()
                || (c == b'.' && self.peek(1).is_ascii_digit() && !self.dot_is_path(start))
            {
                self.number(start);
            } else if c == b'@' {
                self.parameter(start)?;
            } else {
                self.punct(start)?;
            }
        }
        Ok(self.tokens)
    }

    /// A `.` right after a name, `)` or `]` is a path separator, never the start of `.5`.
    fn dot_is_path(&self, start: usize) -> bool {
        matches!(
            self.previous_adjacent(start).map(|t| &t.kind),
            Some(TokenKind::Word)
                | Some(TokenKind::QuotedIdentifier(_))
                | Some(TokenKind::Punct(Punct::RParen))
                | Some(TokenKind::Punct(Punct::RBracket))
        )
    }

    fn quoted_identifier(&mut self, start: usize) -> Result<String> {
        self.pos += 1;
        let mut value = String::new();
        loop {
            if self.pos >= self.bytes.len() {
                return Err(self.error(start, "unterminated quoted identifier"));
            }
            let ch = self.src[self.pos..].chars().next().unwrap_or('\0');
            match ch {
                '`' => {
                    self.pos += 1;
                    return Ok(value);
                }
                '\\' => {
                    let (decoded, used) = self.escape(start, false)?;
                    value.push_str(&decoded);
                    self.pos += used;
                }
                _ => {
                    value.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
    }

    fn word_or_prefixed_string(&mut self, start: usize) -> Result<()> {
        // a path part after a dot may start with digits only in numbers; words are letters first
        while self.pos < self.bytes.len()
            && (is_ident_char(self.peek(0)) || (self.dollar_in_words && self.peek(0) == b'$'))
        {
            self.pos += 1;
        }
        let word = &self.src[start..self.pos];
        let next = self.peek(0);
        if (next == b'\'' || next == b'"')
            && word.len() <= 2
            && (word.eq_ignore_ascii_case("r")
                || word.eq_ignore_ascii_case("b")
                || word.eq_ignore_ascii_case("rb")
                || word.eq_ignore_ascii_case("br"))
        {
            let raw = word.bytes().any(|c| c == b'r' || c == b'R');
            let bytes = word.bytes().any(|c| c == b'b' || c == b'B');
            let quote_start = self.pos;
            let (value, quote) = self.string_body(quote_start, raw)?;
            if bytes {
                let value = if raw {
                    value.into_bytes()
                } else {
                    self.decode_bytes_value(quote_start, quote)?
                };
                self.push(TokenKind::Bytes { value, raw, quote }, start);
            } else {
                self.push(TokenKind::String { value, raw, quote }, start);
            }
            return Ok(());
        }
        self.push(TokenKind::Word, start);
        Ok(())
    }

    /// Re-decode the body of a non-raw bytes literal so `\xff` becomes one byte, not U+00FF.
    fn decode_bytes_value(&self, quote_start: usize, quote: QuoteStyle) -> Result<Vec<u8>> {
        let delim = quote.delimiter().len();
        let body = &self.src[quote_start + delim..self.pos - delim];
        let mut out = Vec::new();
        let bytes = body.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                let c = bytes[i + 1];
                match c {
                    b'x' | b'X' => {
                        let hex = body.get(i + 2..i + 4).unwrap_or("");
                        let value = u8::from_str_radix(hex, 16).map_err(|_| {
                            SqlError::lex(
                                self.src,
                                Span::new(quote_start, self.pos),
                                "bad \\x escape",
                            )
                        })?;
                        out.push(value);
                        i += 4;
                    }
                    b'0'..=b'7' => {
                        let oct = body.get(i + 1..i + 4).unwrap_or("");
                        let value = u8::from_str_radix(oct, 8).map_err(|_| {
                            SqlError::lex(
                                self.src,
                                Span::new(quote_start, self.pos),
                                "bad octal escape",
                            )
                        })?;
                        out.push(value);
                        i += 4;
                    }
                    _ => {
                        let simple = simple_escape(c as char).ok_or_else(|| {
                            SqlError::lex(
                                self.src,
                                Span::new(quote_start, self.pos),
                                "unsupported escape in bytes literal",
                            )
                        })?;
                        let mut buf = [0u8; 4];
                        out.extend_from_slice(simple.encode_utf8(&mut buf).as_bytes());
                        i += 2;
                    }
                }
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        Ok(out)
    }

    /// Lex a string body starting at the opening quote; returns the decoded value.
    fn string_body(&mut self, start: usize, raw: bool) -> Result<(String, QuoteStyle)> {
        let c = self.peek(0);
        let triple = self.peek(1) == c && self.peek(2) == c;
        let quote = match (c, triple) {
            (b'\'', false) => QuoteStyle::Single,
            (b'\'', true) => QuoteStyle::TripleSingle,
            (_, false) => QuoteStyle::Double,
            (_, true) => QuoteStyle::TripleDouble,
        };
        let delimiter = quote.delimiter();
        self.pos += delimiter.len();
        let mut value = String::new();
        loop {
            if self.pos >= self.bytes.len() {
                return Err(self.error(start, "unterminated string literal"));
            }
            if self.starts_with(delimiter) {
                self.pos += delimiter.len();
                return Ok((value, quote));
            }
            let ch = self.src[self.pos..].chars().next().unwrap_or('\0');
            if !triple && (ch == '\n' || ch == '\r') {
                return Err(self.error(start, "unterminated string literal"));
            }
            if ch == '\\' {
                if raw {
                    // a raw string keeps the backslash, but it still stops the next quote from closing it
                    let next = self.src[self.pos + 1..].chars().next();
                    value.push('\\');
                    self.pos += 1;
                    if let Some(next) = next {
                        value.push(next);
                        self.pos += next.len_utf8();
                    }
                } else {
                    let (decoded, used) = self.escape(start, true)?;
                    value.push_str(&decoded);
                    self.pos += used;
                }
                continue;
            }
            value.push(ch);
            self.pos += ch.len_utf8();
        }
    }

    /// Decode the escape at `self.pos` (a backslash); returns the text and how many bytes it used.
    fn escape(&self, start: usize, in_string: bool) -> Result<(String, usize)> {
        let rest = &self.src[self.pos + 1..];
        let next = rest
            .chars()
            .next()
            .ok_or_else(|| self.error(start, "unterminated escape"))?;
        let bad = || {
            SqlError::lex(
                self.src,
                Span::new(self.pos, self.pos + 1 + next.len_utf8()),
                "invalid escape sequence",
            )
        };
        match next {
            'x' | 'X' | 'u' | 'U' => {
                let digits = match next {
                    'u' => 4,
                    'U' => 8,
                    _ => 2,
                };
                // from_str_radix accepts a leading '+'. Every position of
                // a fixed-width SQL escape must be a hexadecimal digit.
                let hex = rest
                    .get(1..1 + digits)
                    .filter(|s| s.bytes().all(|b| b.is_ascii_hexdigit()))
                    .ok_or_else(bad)?;
                let value = u32::from_str_radix(hex, 16).map_err(|_| bad())?;
                Ok((
                    char::from_u32(value).ok_or_else(bad)?.to_string(),
                    2 + digits,
                ))
            }
            '0'..='7' if in_string => {
                let oct = rest.get(0..3).ok_or_else(bad)?;
                let value = u32::from_str_radix(oct, 8).map_err(|_| bad())?;
                Ok((char::from_u32(value).ok_or_else(bad)?.to_string(), 4))
            }
            other => match simple_escape(other) {
                Some(value) => Ok((value.to_string(), 1 + other.len_utf8())),
                None if !in_string => Ok((other.to_string(), 1 + other.len_utf8())),
                None => Err(bad()),
            },
        }
    }

    fn number(&mut self, start: usize) {
        let mut float = false;
        if self.peek(0) == b'0'
            && matches!(self.peek(1), b'x' | b'X')
            && self.peek(2).is_ascii_hexdigit()
        {
            self.pos += 2;
            while self.peek(0).is_ascii_hexdigit() {
                self.pos += 1;
            }
            self.push(TokenKind::Integer, start);
            return;
        }
        while self.peek(0).is_ascii_digit() {
            self.pos += 1;
        }
        if self.peek(0) == b'.' {
            let after = self.peek(1);
            if after.is_ascii_digit() {
                float = true;
                self.pos += 1;
                while self.peek(0).is_ascii_digit() {
                    self.pos += 1;
                }
            } else if !is_ident_start(after) || self.exponent_at(1) {
                float = true;
                self.pos += 1;
            }
        }
        if self.exponent_at(0) {
            float = true;
            self.pos += 1;
            if matches!(self.peek(0), b'+' | b'-') {
                self.pos += 1;
            }
            while self.peek(0).is_ascii_digit() {
                self.pos += 1;
            }
        }
        self.push(
            if float {
                TokenKind::Float
            } else {
                TokenKind::Integer
            },
            start,
        );
    }

    fn exponent_at(&self, offset: usize) -> bool {
        matches!(self.peek(offset), b'e' | b'E')
            && (self.peek(offset + 1).is_ascii_digit()
                || (matches!(self.peek(offset + 1), b'+' | b'-')
                    && self.peek(offset + 2).is_ascii_digit()))
    }

    fn parameter(&mut self, start: usize) -> Result<()> {
        if self.peek(1) == b'@' {
            self.pos += 2;
            let name_start = self.pos;
            while is_ident_char(self.peek(0))
                || (self.peek(0) == b'.' && is_ident_start(self.peek(1)))
            {
                self.pos += 1;
            }
            if self.pos == name_start {
                return Err(self.error(start, "expected a system variable name after @@"));
            }
            let name = self.src[name_start..self.pos].to_string();
            self.push(TokenKind::SystemVariable(name), start);
            return Ok(());
        }
        self.pos += 1;
        if self.peek(0) == b'`' {
            let value = self.quoted_identifier(start)?;
            self.push(TokenKind::Parameter(value), start);
            return Ok(());
        }
        let name_start = self.pos;
        while is_ident_char(self.peek(0)) {
            self.pos += 1;
        }
        if self.pos == name_start {
            // a bare `@` (query hints `@{...}`) is punctuation the parser rejects
            return Err(self.error(start, "expected a parameter name after @"));
        }
        let name = self.src[name_start..self.pos].to_string();
        self.push(TokenKind::Parameter(name), start);
        Ok(())
    }

    fn punct(&mut self, start: usize) -> Result<()> {
        const TWO: &[(&str, Punct)] = &[
            ("|>", Punct::Pipe),
            ("!=", Punct::NotEq),
            ("<>", Punct::LtGt),
            ("<=", Punct::LtEq),
            (">=", Punct::GtEq),
            ("||", Punct::Concat),
            ("=>", Punct::FatArrow),
            ("->", Punct::Arrow),
            ("::", Punct::DoubleColon),
            ("<<", Punct::ShiftLeft),
            (">>", Punct::ShiftRight),
        ];
        for (text, punct) in TWO {
            if self.starts_with(text) {
                self.pos += 2;
                self.push(TokenKind::Punct(*punct), start);
                return Ok(());
            }
        }
        let punct = match self.peek(0) {
            b'.' => Punct::Dot,
            b',' => Punct::Comma,
            b';' => Punct::Semicolon,
            b'(' => Punct::LParen,
            b')' => Punct::RParen,
            b'[' => Punct::LBracket,
            b']' => Punct::RBracket,
            b'{' => Punct::LBrace,
            b'}' => Punct::RBrace,
            b'+' => Punct::Plus,
            b'-' => Punct::Minus,
            b'*' => Punct::Star,
            b'/' => Punct::Slash,
            b'%' => Punct::Percent,
            b'=' => Punct::Eq,
            b'<' => Punct::Lt,
            b'>' => Punct::Gt,
            b'&' => Punct::Ampersand,
            b'|' => Punct::Bar,
            b'^' => Punct::Caret,
            b'~' => Punct::Tilde,
            b':' => Punct::Colon,
            b'?' => Punct::Question,
            b'!' => Punct::Bang,
            _ => {
                let ch = self.src[self.pos..].chars().next().unwrap_or('\0');
                return Err(SqlError::lex(
                    self.src,
                    Span::new(start, start + ch.len_utf8()),
                    format!("unexpected character {ch:?}"),
                ));
            }
        };
        self.pos += 1;
        self.push(TokenKind::Punct(punct), start);
        Ok(())
    }
}

fn simple_escape(c: char) -> Option<char> {
    Some(match c {
        'a' => '\u{07}',
        'b' => '\u{08}',
        'f' => '\u{0C}',
        'n' => '\n',
        'r' => '\r',
        't' => '\t',
        'v' => '\u{0B}',
        '\\' => '\\',
        '?' => '?',
        '"' => '"',
        '\'' => '\'',
        '`' => '`',
        _ => return None,
    })
}

/// Escape `value` for a non-raw GoogleSQL string with `quote`.
pub fn escape_string(value: &str, quote: QuoteStyle) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    let q = quote.quote_char();
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' if !quote.is_triple() => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == q => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

/// Escape `value` for a backtick-quoted identifier.
pub fn escape_identifier(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '`' => out.push_str("\\`"),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(sql: &str) -> Vec<TokenKind> {
        tokenize(sql).unwrap().into_iter().map(|t| t.kind).collect()
    }

    #[test]
    fn reserved_list_is_sorted() {
        let mut sorted = RESERVED_KEYWORDS.to_vec();
        sorted.sort_unstable();
        assert_eq!(sorted, RESERVED_KEYWORDS);
        assert!(is_reserved_keyword("select"));
        assert!(!is_reserved_keyword("date"));
    }

    #[test]
    fn round_trips_text_exactly() {
        let sql = "SELECT a, 'x' -- c\n/* b */ FROM `p.d.t` # h\nWHERE x >= 1.5e3";
        let joined: String = tokenize_with_trivia(sql)
            .unwrap()
            .iter()
            .map(|t| t.text.as_str())
            .collect();
        assert_eq!(joined, sql);
    }

    #[test]
    fn strings_and_prefixes() {
        let toks = tokenize(r#"'a\'b' "c" '''d'e''' r'\d+' b'\x41' RB"\n" """x"y""""#).unwrap();
        assert_eq!(
            toks[0].kind,
            TokenKind::String {
                value: "a'b".into(),
                raw: false,
                quote: QuoteStyle::Single
            }
        );
        assert_eq!(
            toks[2].kind,
            TokenKind::String {
                value: "d'e".into(),
                raw: false,
                quote: QuoteStyle::TripleSingle
            }
        );
        assert_eq!(
            toks[3].kind,
            TokenKind::String {
                value: r"\d+".into(),
                raw: true,
                quote: QuoteStyle::Single
            }
        );
        assert_eq!(
            toks[4].kind,
            TokenKind::Bytes {
                value: b"A".to_vec(),
                raw: false,
                quote: QuoteStyle::Single
            }
        );
        assert_eq!(
            toks[5].kind,
            TokenKind::Bytes {
                value: br"\n".to_vec(),
                raw: true,
                quote: QuoteStyle::Double
            }
        );
        assert_eq!(
            toks[6].kind,
            TokenKind::String {
                value: "x\"y".into(),
                raw: false,
                quote: QuoteStyle::TripleDouble
            }
        );
    }

    #[test]
    fn quoted_identifiers_and_paths() {
        let toks = tokenize("`my-proj.ds.t` `a\\`b` t.1x").unwrap();
        assert_eq!(
            toks[0].kind,
            TokenKind::QuotedIdentifier("my-proj.ds.t".into())
        );
        assert_eq!(toks[1].kind, TokenKind::QuotedIdentifier("a`b".into()));
        assert_eq!(toks[3].kind, TokenKind::Punct(Punct::Dot));
        assert_eq!(toks[4].kind, TokenKind::Integer);
    }

    #[test]
    fn numbers() {
        assert_eq!(
            kinds("1 0x1F 1.5 .5 1e10 2.5E-3 1."),
            vec![
                TokenKind::Integer,
                TokenKind::Integer,
                TokenKind::Float,
                TokenKind::Float,
                TokenKind::Float,
                TokenKind::Float,
                TokenKind::Float
            ]
        );
        // `a.5` is not a float after a name
        let toks = tokenize("a.b").unwrap();
        assert_eq!(toks.len(), 3);
    }

    #[test]
    fn operators() {
        let toks = tokenize("|> != <> <= >= || => -> :: << >> @p @@dataset_id ?").unwrap();
        let texts: Vec<_> = toks.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "|>",
                "!=",
                "<>",
                "<=",
                ">=",
                "||",
                "=>",
                "->",
                "::",
                "<<",
                ">>",
                "@p",
                "@@dataset_id",
                "?"
            ]
        );
        assert_eq!(toks[11].kind, TokenKind::Parameter("p".into()));
        assert_eq!(
            toks[12].kind,
            TokenKind::SystemVariable("dataset_id".into())
        );
    }

    #[test]
    fn comments_are_trivia() {
        let all = comments("SELECT 1 -- a\n# b\n/* c */").unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[1].kind, TokenKind::Comment(CommentKind::Hash));
    }

    #[test]
    fn errors_have_positions() {
        let err = tokenize("SELECT 'abc").unwrap_err();
        assert!(matches!(
            err,
            SqlError::Lex {
                line: 1,
                column: 8,
                ..
            }
        ));
        assert!(tokenize("/* x").is_err());
        assert!(tokenize("`x").is_err());
    }

    #[test]
    fn malformed_escape_spans_end_on_character_boundaries() {
        for ch in ['é', '水', '🦀'] {
            let source = format!("SELECT 'λ\\{ch}'");
            let span = tokenize(&source).unwrap_err().span().unwrap();
            assert_eq!(&source[span.start..span.end], format!("\\{ch}"));
        }
    }

    #[test]
    fn escape_digits_cannot_start_with_a_sign() {
        for sql in [
            r"'\x+1'",
            r"b'\X+f'",
            r"'\u+123'",
            r"'\U+0000041'",
            r"`\x+1`",
        ] {
            assert!(tokenize(sql).is_err());
        }
        assert!(tokenize(r"r'\x+1' rb'\X+f' '\u0123' '\U00000041'").is_ok());
    }

    #[test]
    fn escapes_round_trip() {
        let value = "a'b\\c\nd";
        let escaped = escape_string(value, QuoteStyle::Single);
        let toks = tokenize(&format!("'{escaped}'")).unwrap();
        assert_eq!(
            toks[0].kind,
            TokenKind::String {
                value: value.into(),
                raw: false,
                quote: QuoteStyle::Single
            }
        );
    }
}

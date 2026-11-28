//! JavaScript tokens without running JavaScript: the tokenizer for Dataform config blocks that an
//! edit splicing text needs ([`crate::sqlx_config`]).
//!
//! Mirrors `kumosql.js_tokens`. [`tokens`] yields every token with its byte span (whitespace and
//! comments included). [`strip_comments`] blanks comments and keeps strings and template literals
//! whole. Template literals nest as JavaScript nests them: `${...}` is code, so a brace, backtick
//! or comment marker inside one does not end the literal.

use std::sync::OnceLock;

use regex::Regex;

/// What a token is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Space,
    Comment,
    String,
    Template,
    Number,
    Name,
    Spread,
    Punct,
    Op,
}

/// One JavaScript token with its byte span.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub start: usize,
    pub end: usize,
    /// A template literal with `${...}`.
    pub computed: bool,
    /// A string, template literal or block comment that never ends.
    pub unterminated: bool,
}

impl Token {
    fn new(kind: TokenKind, start: usize, end: usize) -> Self {
        Token {
            kind,
            start,
            end,
            computed: false,
            unterminated: false,
        }
    }
}

fn re(pattern: &'static str, cell: &'static OnceLock<Regex>) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("valid regex"))
}

fn space_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(r"^\s+", &R)
}
fn comment_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(r"^(?s://[^\n]*|/\*.*?\*/|/\*.*)", &R)
}
fn string_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(r#"^(?s:'(?:[^'\\]|\\.)*'|"(?:[^"\\]|\\.)*")"#, &R)
}
fn number_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(
        r"^(?:0[xX][0-9a-fA-F_]+|0[bB][01_]+|0[oO][0-7_]+|(?:\d[\d_]*(?:\.[\d_]*)?|\.\d[\d_]*)(?:[eE][+-]?\d+)?)n?",
        &R,
    )
}
fn name_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(r"^(?:[^\W\d][\w$]*|\$[\w$]*)", &R)
}

/// The JavaScript tokens of `text` from byte `start`, whitespace and comments included. Lenient:
/// a string or comment that never ends runs to the end of the text and is marked `unterminated`.
pub fn tokens(text: &str, start: usize) -> Vec<Token> {
    let mut out = Vec::new();
    let mut index = start;
    let length = text.len();
    while index < length {
        let rest = &text[index..];
        if let Some(m) = space_re().find(rest) {
            out.push(Token::new(TokenKind::Space, index, index + m.end()));
            index += m.end();
            continue;
        }
        if rest.starts_with("//") || rest.starts_with("/*") {
            let m = comment_re().find(rest).expect("a comment matches");
            let end = index + m.end();
            let closed = !rest.starts_with("/*") || (m.end() >= 4 && m.as_str().ends_with("*/"));
            out.push(Token {
                unterminated: !closed,
                ..Token::new(TokenKind::Comment, index, end)
            });
            index = end;
            continue;
        }
        if let Some(m) = string_re().find(rest) {
            out.push(Token::new(TokenKind::String, index, index + m.end()));
            index += m.end();
            continue;
        }
        let first = rest.chars().next().expect("not empty");
        if first == '`' {
            let (end, computed, closed) = template_end(text, index);
            out.push(Token {
                computed,
                unterminated: !closed,
                ..Token::new(TokenKind::Template, index, end)
            });
            index = end;
            continue;
        }
        if first == '\'' || first == '"' {
            out.push(Token {
                unterminated: true,
                ..Token::new(TokenKind::String, index, length)
            });
            index = length;
            continue;
        }
        if let Some(m) = number_re().find(rest) {
            out.push(Token::new(TokenKind::Number, index, index + m.end()));
            index += m.end();
            continue;
        }
        if let Some(m) = name_re().find(rest) {
            out.push(Token::new(TokenKind::Name, index, index + m.end()));
            index += m.end();
            continue;
        }
        if rest.starts_with("...") {
            out.push(Token::new(TokenKind::Spread, index, index + 3));
            index += 3;
            continue;
        }
        let width = first.len_utf8();
        let kind = if "{}[](),:;?.".contains(first) {
            TokenKind::Punct
        } else {
            TokenKind::Op
        };
        out.push(Token::new(kind, index, index + width));
        index += width;
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpanKind {
    Open,
    Close,
    Comment,
    Template,
    String,
}

/// `(kind, start, end)` of each comment, string, template literal and brace from `start`.
fn spans(text: &str, start: usize) -> Vec<(SpanKind, usize, usize)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut index = start;
    while index < bytes.len() {
        let c = bytes[index];
        match c {
            b'{' => {
                out.push((SpanKind::Open, index, index + 1));
                index += 1;
            }
            b'}' => {
                out.push((SpanKind::Close, index, index + 1));
                index += 1;
            }
            b'/' if matches!(bytes.get(index + 1), Some(b'/') | Some(b'*')) => {
                let m = comment_re()
                    .find(&text[index..])
                    .expect("a comment matches");
                out.push((SpanKind::Comment, index, index + m.end()));
                index += m.end();
            }
            b'`' => {
                let end = template_end(text, index).0;
                out.push((SpanKind::Template, index, end));
                index = end;
            }
            b'\'' | b'"' => {
                let end = string_re()
                    .find(&text[index..])
                    .map(|m| index + m.end())
                    .unwrap_or(bytes.len());
                out.push((SpanKind::String, index, end));
                index = end;
            }
            _ => index += 1,
        }
    }
    out
}

/// `(end, has ${...}, closed)` of the template literal whose backtick is at `start`.
fn template_end(text: &str, start: usize) -> (usize, bool, bool) {
    let bytes = text.as_bytes();
    let mut index = start + 1;
    let mut computed = false;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'`' => return (index + 1, computed, true),
            b'$' if bytes.get(index + 1) == Some(&b'{') => {
                computed = true;
                index = code_end(text, index + 2);
            }
            _ => index += 1,
        }
    }
    (bytes.len(), computed, false)
}

/// The offset just after the `}` that closes the code starting at `start` (inside a `${`).
fn code_end(text: &str, start: usize) -> usize {
    let mut depth = 0usize;
    for (kind, _, end) in spans(text, start) {
        match kind {
            SpanKind::Open => depth += 1,
            SpanKind::Close => {
                if depth == 0 {
                    return end;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    text.len()
}

/// `text` with each `//` and `/* */` comment outside a string replaced by one space; strings and
/// template literals are kept whole.
pub fn strip_comments(text: &str) -> String {
    let mut out = String::new();
    let mut cursor = 0;
    let mut any = false;
    for (kind, start, end) in spans(text, 0) {
        if kind == SpanKind::Comment {
            out.push_str(&text[cursor..start]);
            out.push(' ');
            cursor = end;
            any = true;
        }
    }
    if !any {
        return text.to_string();
    }
    out.push_str(&text[cursor..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(text: &str) -> Vec<(TokenKind, &str)> {
        tokens(text, 0)
            .into_iter()
            .filter(|t| t.kind != TokenKind::Space)
            .map(|t| (t.kind, &text[t.start..t.end]))
            .collect()
    }

    #[test]
    fn tokens_keep_spans() {
        let text = "{ a: 'x', // c\n b: [1, 2.5e3], ...s, c: `t ${f({})} u` }";
        let found = kinds(text);
        assert_eq!(found[0], (TokenKind::Punct, "{"));
        assert!(found.contains(&(TokenKind::Comment, "// c")));
        assert!(found.contains(&(TokenKind::Number, "2.5e3")));
        assert!(found.contains(&(TokenKind::Spread, "...")));
        let template = tokens(text, 0)
            .into_iter()
            .find(|t| t.kind == TokenKind::Template)
            .unwrap();
        assert!(template.computed && !template.unterminated);
        assert_eq!(&text[template.start..template.end], "`t ${f({})} u`");
    }

    #[test]
    fn unterminated_parts_are_marked() {
        assert!(tokens("'abc", 0)[0].unterminated);
        assert!(tokens("/* abc", 0)[0].unterminated);
        assert!(tokens("`abc", 0)[0].unterminated);
    }

    #[test]
    fn strip_comments_keeps_strings() {
        assert_eq!(
            strip_comments("a: '//not', /* x */ b // y\n"),
            "a: '//not',   b  \n"
        );
        assert_eq!(strip_comments("no comments"), "no comments");
    }
}

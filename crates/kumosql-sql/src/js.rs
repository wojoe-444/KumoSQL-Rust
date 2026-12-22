//! Read plain data out of Dataform JavaScript without running it.
//!
//! Mirrors `kumosql.js_literals`: strings, arrays and objects written as literals, the exports of a
//! module, `require` bindings and loop substitution. Anything computed is reported as computed
//! ([`JsValue::Expression`] in lenient parsing, `None` in strict parsing), never guessed.

use std::sync::OnceLock;

use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};

/// A JavaScript value read from source text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum JsValue {
    String(String),
    /// A number as written.
    Number(String),
    Bool(bool),
    Null,
    Undefined,
    Array(Vec<JsValue>),
    Object(IndexMap<String, JsValue>),
    /// Anything that is only known by running the code (`a + b`, `vars.x`, `` `${x}` ``), as written.
    Expression(String),
}

impl JsValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            JsValue::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            JsValue::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[JsValue]> {
        match self {
            JsValue::Array(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&IndexMap<String, JsValue>> {
        match self {
            JsValue::Object(map) => Some(map),
            _ => None,
        }
    }

    /// Whether the value, or anything inside it, is computed.
    pub fn is_computed(&self) -> bool {
        match self {
            JsValue::Expression(_) => true,
            JsValue::Array(items) => items.iter().any(JsValue::is_computed),
            JsValue::Object(map) => map.values().any(JsValue::is_computed),
            _ => false,
        }
    }

    /// A string, or every string of an array of strings; `None` for anything else.
    pub fn string_list(&self) -> Option<Vec<String>> {
        match self {
            JsValue::String(s) => Some(vec![s.clone()]),
            JsValue::Array(items) => items
                .iter()
                .map(|i| i.as_str().map(str::to_string))
                .collect(),
            _ => None,
        }
    }

    /// The value as JSON (expressions become `{"$expression": text}`).
    pub fn to_json(&self) -> serde_json::Value {
        use serde_json::Value;
        match self {
            JsValue::String(s) => Value::String(s.clone()),
            JsValue::Number(n) => n
                .replace('_', "")
                .parse::<serde_json::Number>()
                .map(Value::Number)
                .unwrap_or_else(|_| Value::String(n.clone())),
            JsValue::Bool(b) => Value::Bool(*b),
            JsValue::Null | JsValue::Undefined => Value::Null,
            JsValue::Array(items) => Value::Array(items.iter().map(JsValue::to_json).collect()),
            JsValue::Object(map) => {
                Value::Object(map.iter().map(|(k, v)| (k.clone(), v.to_json())).collect())
            }
            JsValue::Expression(text) => serde_json::json!({ "$expression": text }),
        }
    }
}

// ------------------------------------------------------------------------ scanning

fn is_ident_start(c: char) -> bool {
    c.is_alphabetic() || c == '_' || c == '$'
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// A small lexical cursor shared by SQLX delimiters, argument parsing and call discovery.
/// Track whether a slash can start an operand so division doesn't swallow the next delimiter.
pub(crate) struct JsScanner<'a> {
    text: &'a str,
    pub pos: usize,
    operand: bool,
    template_depth: usize,
    pub line_break_in_string: Option<usize>,
}

impl<'a> JsScanner<'a> {
    pub fn new(text: &'a str, pos: usize) -> Self {
        Self {
            text,
            pos,
            operand: true,
            template_depth: 0,
            line_break_in_string: None,
        }
    }

    /// Next non-trivia token. Strings, templates and regexes are single tokens.
    pub fn next(&mut self) -> Option<&'a str> {
        let text = self.text;
        loop {
            let rest = text[self.pos..].trim_start();
            self.pos = text.len() - rest.len();
            if rest.starts_with("//") {
                self.pos += rest
                    .find(['\r', '\n', '\u{2028}', '\u{2029}'])
                    .unwrap_or(rest.len());
            } else if let Some(comment) = rest.strip_prefix("/*") {
                self.pos += comment.find("*/")? + 4;
            } else {
                break;
            }
        }
        let start = self.pos;
        let rest = &text[start..];
        let c = rest.chars().next()?;
        self.pos = match c {
            '\'' | '"' | '`' => self.string_end(start)?,
            '/' if self.operand => regex_end(text, start)?,
            '+' | '-' if rest.as_bytes().get(1) == Some(&(c as u8)) => start + 2,
            _ if is_ident_char(c) => {
                start + rest.find(|ch| !is_ident_char(ch)).unwrap_or(rest.len())
            }
            _ => start + c.len_utf8(),
        };
        let token = &text[start..self.pos];
        self.operand = match token {
            "return" | "throw" | "case" | "yield" | "await" | "delete" | "typeof" | "void"
            | "in" | "of" | "instanceof" | "new" | "else" | "do" => true,
            ")" | "]" | "}" | "." => false,
            "++" | "--" => self.operand,
            _ => {
                !(is_ident_char(c)
                    || matches!(c, '\'' | '"' | '`')
                    || token.starts_with('/') && token.len() > 1)
            }
        };
        Some(token)
    }
}

/// End (exclusive) of the regular expression literal opening at `start` (a `/`), flags included:
/// escapes and `[...]` classes are skipped, so a `/` or a quote inside them does not end it.
pub fn regex_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = start + 1;
    let mut class = false;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 1,
            b'\r' | b'\n' => return None,
            b'[' => class = true,
            b']' => class = false,
            b'/' if !class => {
                i += 1;
                while bytes.get(i).is_some_and(u8::is_ascii_alphabetic) {
                    i += 1;
                }
                return Some(i);
            }
            _ => {}
        }
        i += 1;
    }
    None
}

impl JsScanner<'_> {
    fn string_end(&mut self, start: usize) -> Option<usize> {
        let text = self.text;
        let depth = self.template_depth;
        let bytes = text.as_bytes();
        let quote = bytes[start];
        let mut i = start + 1;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' if bytes[i..].starts_with(b"\\\r\n") => i += 3,
                b'\\' => {
                    let next = text[i + 1..].chars().next().map_or(0, char::len_utf8);
                    i += 1 + next;
                }
                b'$' if quote == b'`' && bytes.get(i + 1) == Some(&b'{') => {
                    if depth >= MAX_LITERAL_DEPTH {
                        return None;
                    }
                    let mut nested = JsScanner::new(text, i + 1);
                    nested.template_depth = depth + 1;
                    let end = nested.group_end();
                    self.line_break_in_string = nested.line_break_in_string;
                    i = end?;
                }
                c if c == quote => return Some(i + 1),
                b'\r' | b'\n' if quote != b'`' => {
                    self.line_break_in_string = Some(i);
                    return None;
                }
                _ => i += 1,
            }
        }
        None
    }

    pub fn group_end(&mut self) -> Option<usize> {
        let mut expected = Vec::new();
        while let Some(token) = self.next() {
            match token {
                "{" => expected.push("}"),
                "[" => expected.push("]"),
                "(" => expected.push(")"),
                "}" | "]" | ")" => {
                    if expected.pop()? != token {
                        return None;
                    }
                    if expected.is_empty() {
                        return Some(self.pos);
                    }
                }
                _ => {}
            }
        }
        None
    }
}

/// End byte offset (exclusive) of the balanced group opening at `start`.
/// Accepts braces, brackets and parentheses. Returns `None` for other
/// starting bytes, mismatched closers and unterminated groups.
pub fn skip_js_braces(text: &str, start: usize) -> Option<usize> {
    if !matches!(text.as_bytes().get(start), Some(b'{' | b'[' | b'(')) {
        return None;
    }
    JsScanner::new(text, start).group_end()
}

/// End byte offset (exclusive) of a quoted JS string or template at `start`.
pub fn skip_js_string(text: &str, start: usize) -> Option<usize> {
    if !matches!(text.as_bytes().get(start), Some(b'\'' | b'"' | b'`')) {
        return None;
    }
    JsScanner::new(text, start).string_end(start)
}

/// Split at top-level commas, keeping nested calls and template literals intact.
/// Leading and trailing trivia is omitted. This is a lexical split, without
/// evaluating JavaScript. A lexical error leaves the input unsplit.
pub fn split_arguments(text: &str) -> Vec<&str> {
    let mut scanner = JsScanner::new(text, 0);
    let mut args = Vec::new();
    let mut start = None;
    let mut end = 0;
    let mut depth = 0usize;
    while let Some(token) = scanner.next() {
        if token == "," && depth == 0 {
            args.push(&text[start.take().unwrap_or(end)..end]);
            continue;
        }
        start.get_or_insert(scanner.pos - token.len());
        end = scanner.pos;
        match token {
            "{" | "[" | "(" => depth += 1,
            "}" | "]" | ")" => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    if scanner.pos != text.len() {
        return vec![text.trim()];
    }
    if let Some(start) = start {
        args.push(&text[start..end]);
    }
    args
}

/// `text` without `//` and `/* */` comments (string contents are left alone).
pub fn strip_comments(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'\'' || c == b'"' || c == b'`' {
            let end = if c == b'`' {
                skip_js_string(text, i)
            } else {
                simple_string_end(text, i)
            }
            .unwrap_or(i + 1);
            out.push_str(&text[i..end]);
            i = end;
        } else if text[i..].starts_with("//") {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            out.push(' ');
        } else if text[i..].starts_with("/*") {
            i = text[i + 2..]
                .find("*/")
                .map_or(bytes.len(), |e| i + 2 + e + 2);
            out.push(' ');
        } else {
            let ch = text[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// End of a quoted string with no template interpolation (as `js_literals._STRING_RE` reads one).
fn simple_string_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let quote = bytes[start];
    let mut i = start + 1;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'\\' {
            if bytes[i..].starts_with(b"\\\r\n") {
                i += 3;
            } else {
                let next = text[i + 1..].chars().next().map_or(0, char::len_utf8);
                i += 1 + next;
            }
            continue;
        }
        if quote == b'`' && c == b'$' {
            return None;
        }
        if c == quote {
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

fn unescape_js(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('b') => out.push('\u{08}'),
            Some('f') => out.push('\u{0C}'),
            Some('v') => out.push('\u{0B}'),
            Some('0') => out.push('\0'),
            Some('u') => {
                let hex: String = chars.by_ref().take(4).collect();
                match u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                    Some(ch) => out.push(ch),
                    None => out.push_str(&hex),
                }
            }
            Some('x') => {
                let hex: String = chars.by_ref().take(2).collect();
                match u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                    Some(ch) => out.push(ch),
                    None => out.push_str(&hex),
                }
            }
            Some('\n') => {}
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

// ------------------------------------------------------------------------ parsing

/// The deepest nesting of arrays and objects read as a literal; deeper text is an expression.
const MAX_LITERAL_DEPTH: usize = 64;

struct JsParser<'a> {
    text: &'a str,
    pos: usize,
    lenient: bool,
    /// How many values are being read, one inside the other.
    depth: usize,
}

impl<'a> JsParser<'a> {
    fn peek(&self) -> Option<char> {
        self.text[self.pos..].chars().next()
    }

    fn skip_trivia(&mut self) {
        loop {
            let rest = &self.text[self.pos..];
            if let Some(c) = rest.chars().next().filter(|c| c.is_whitespace()) {
                self.pos += c.len_utf8();
            } else if self.lenient && rest.starts_with("//") {
                self.pos += rest.find('\n').unwrap_or(rest.len());
            } else if self.lenient && rest.starts_with("/*") {
                self.pos += rest[2..].find("*/").map_or(rest.len(), |e| e + 4);
            } else {
                break;
            }
        }
    }

    /// The text of a computed expression starting here, up to the next `,`, `}`, `]` or `)`
    /// outside brackets, strings and comments.
    fn expression(&mut self) -> Option<JsValue> {
        let start = self.pos;
        let mut scanner = JsScanner::new(self.text, start);
        let mut i = start;
        while let Some(token) = scanner.next() {
            match token {
                "{" | "[" | "(" => {
                    scanner.pos = skip_js_braces(self.text, scanner.pos - 1)?;
                    scanner.operand = false;
                }
                "," | "}" | "]" | ")" => break,
                _ => {}
            }
            i = scanner.pos;
        }
        let expr = strip_comments(&self.text[start..i]).trim().to_string();
        if expr.is_empty() {
            return None;
        }
        self.pos = i;
        Some(JsValue::Expression(expr))
    }

    fn value(&mut self) -> Option<JsValue> {
        // values are read recursively: refuse nesting that would exhaust the stack
        if self.depth >= MAX_LITERAL_DEPTH {
            return None;
        }
        self.depth += 1;
        let value = self.value_at_depth();
        self.depth -= 1;
        value
    }

    fn value_at_depth(&mut self) -> Option<JsValue> {
        self.skip_trivia();
        let start = self.pos;
        let literal = self.literal();
        if !self.lenient {
            return literal;
        }
        // a literal followed by more code (`"a" + x`, `[1].map(f)`) is an expression
        let save = self.pos;
        self.skip_trivia();
        let complete = literal.is_some()
            && matches!(
                self.peek(),
                None | Some(',') | Some('}') | Some(']') | Some(')')
            );
        if complete {
            self.pos = save;
            return literal;
        }
        self.pos = start;
        self.expression()
    }

    fn literal(&mut self) -> Option<JsValue> {
        let c = self.peek()?;
        match c {
            '\'' | '"' | '`' => {
                let end = simple_string_end(self.text, self.pos)?;
                let body = &self.text[self.pos + 1..end - 1];
                self.pos = end;
                Some(JsValue::String(unescape_js(body)))
            }
            '[' => {
                self.pos += 1;
                let mut items = Vec::new();
                loop {
                    self.skip_trivia();
                    match self.peek()? {
                        ']' => {
                            self.pos += 1;
                            return Some(JsValue::Array(items));
                        }
                        _ => {
                            items.push(self.value()?);
                            self.skip_trivia();
                            match self.peek()? {
                                ',' => self.pos += 1,
                                ']' => {}
                                _ => return None,
                            }
                        }
                    }
                }
            }
            '{' => {
                self.pos += 1;
                let mut map = IndexMap::new();
                loop {
                    self.skip_trivia();
                    if self.peek()? == '}' {
                        self.pos += 1;
                        return Some(JsValue::Object(map));
                    }
                    let key = self.key()?;
                    self.skip_trivia();
                    let value = if self.peek() == Some(':') {
                        self.pos += 1;
                        self.value()?
                    } else if self.lenient && matches!(self.peek(), Some(',') | Some('}')) {
                        // shorthand `{ a }`: the value of a variable
                        JsValue::Expression(key.clone())
                    } else {
                        return None;
                    };
                    map.insert(key, value);
                    self.skip_trivia();
                    match self.peek()? {
                        ',' => self.pos += 1,
                        '}' => {}
                        _ => return None,
                    }
                }
            }
            _ => {
                let rest = &self.text[self.pos..];
                let number_re = number_re();
                if let Some(m) = number_re.find(rest) {
                    self.pos += m.end();
                    return Some(JsValue::Number(m.as_str().to_string()));
                }
                for (word, value) in [
                    ("true", JsValue::Bool(true)),
                    ("false", JsValue::Bool(false)),
                    ("null", JsValue::Null),
                    ("undefined", JsValue::Undefined),
                ] {
                    if rest.starts_with(word) && !rest[word.len()..].starts_with(is_ident_char) {
                        self.pos += word.len();
                        return Some(value);
                    }
                }
                None
            }
        }
    }

    /// The byte range of the value read since `start`, without trailing whitespace.
    fn value_range(&self, start: usize) -> std::ops::Range<usize> {
        start..start + self.text[start..self.pos].trim_end().len()
    }

    /// `(key, value range)` of each entry of the object starting here (as [`Self::literal`] reads
    /// one), a later entry of a repeated key after the earlier.
    fn entry_ranges(&mut self) -> Option<Vec<(String, std::ops::Range<usize>)>> {
        self.skip_trivia();
        if self.peek()? != '{' {
            return None;
        }
        self.pos += 1;
        let mut entries = Vec::new();
        loop {
            self.skip_trivia();
            if self.peek()? == '}' {
                self.pos += 1;
                return Some(entries);
            }
            let key_start = self.pos;
            let key = self.key()?;
            self.skip_trivia();
            let range = if self.peek() == Some(':') {
                self.pos += 1;
                self.skip_trivia();
                let start = self.pos;
                self.value()?;
                self.value_range(start)
            } else if self.lenient && matches!(self.peek(), Some(',') | Some('}')) {
                key_start..self.pos.min(key_start + key.len())
            } else {
                return None;
            };
            entries.push((key, range));
            self.skip_trivia();
            match self.peek()? {
                ',' => self.pos += 1,
                '}' => {}
                _ => return None,
            }
        }
    }

    /// The byte range of each item of the array starting here.
    fn item_ranges(&mut self) -> Option<Vec<std::ops::Range<usize>>> {
        self.skip_trivia();
        if self.peek()? != '[' {
            return None;
        }
        self.pos += 1;
        let mut items = Vec::new();
        loop {
            self.skip_trivia();
            if self.peek()? == ']' {
                self.pos += 1;
                return Some(items);
            }
            let start = self.pos;
            self.value()?;
            items.push(self.value_range(start));
            self.skip_trivia();
            match self.peek()? {
                ',' => self.pos += 1,
                ']' => {}
                _ => return None,
            }
        }
    }

    fn key(&mut self) -> Option<String> {
        let c = self.peek()?;
        if c == '\'' || c == '"' {
            let end = simple_string_end(self.text, self.pos)?;
            let key = unescape_js(&self.text[self.pos + 1..end - 1]);
            self.pos = end;
            return Some(key);
        }
        if is_ident_start(c) || c.is_ascii_digit() {
            let rest = &self.text[self.pos..];
            let len = rest
                .find(|ch: char| !is_ident_char(ch))
                .unwrap_or(rest.len());
            self.pos += len;
            return Some(rest[..len].to_string());
        }
        None
    }
}

fn number_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^-?\d[\d_.]*(?:[eE][+-]?\d+)?").expect("valid regex"))
}

/// Parse one literal value at byte `index` (strings, arrays, objects, numbers, booleans, null):
/// `(value, end)`, or `None` when the value is computed or malformed.
pub fn parse_literal(text: &str, index: usize) -> Option<(JsValue, usize)> {
    let mut parser = JsParser {
        text,
        pos: index,
        lenient: false,
        depth: 0,
    };
    let value = parser.value()?;
    Some((value, parser.pos))
}

/// Like [`parse_literal`], but the literal must end its expression (`[...].map(f)` is not one).
pub fn parse_complete(text: &str, index: usize) -> Option<(JsValue, usize)> {
    let (value, end) = parse_literal(text, index)?;
    let rest: String = text[end..].chars().take(40).collect();
    let rest = rest.trim_start_matches([' ', '\t']);
    match rest.chars().next() {
        None => Some((value, end)),
        Some(c) if ";\n\r,})".contains(c) => Some((value, end)),
        _ => None,
    }
}

/// Parse a value leniently: comments are skipped, trailing commas and unquoted keys allowed, and
/// anything computed becomes [`JsValue::Expression`]. Returns the value and where it ends.
pub fn parse_lenient(text: &str, index: usize) -> Option<(JsValue, usize)> {
    let mut parser = JsParser {
        text,
        pos: index,
        lenient: true,
        depth: 0,
    };
    let value = parser.value()?;
    Some((value, parser.pos))
}

/// Where each entry of the object literal at byte `index` is written, read leniently as
/// [`parse_lenient`] does: `(key, byte range of its value)` in source order. `None` when the object
/// is not readable.
pub fn lenient_object_ranges(
    text: &str,
    index: usize,
) -> Option<Vec<(String, std::ops::Range<usize>)>> {
    JsParser {
        text,
        pos: index,
        lenient: true,
        depth: 0,
    }
    .entry_ranges()
}

/// Where each item of the array literal at byte `index` is written (see
/// [`lenient_object_ranges`]); `None` when the array is not readable.
pub fn lenient_array_ranges(text: &str, index: usize) -> Option<Vec<std::ops::Range<usize>>> {
    JsParser {
        text,
        pos: index,
        lenient: true,
        depth: 0,
    }
    .item_ranges()
}

// ------------------------------------------------------------------------ modules

fn declaration_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\b(?:const|let|var)\s+([A-Za-z_$][\w$]*)\s*=\s*").expect("valid regex")
    })
}

/// What a module offers a `require`: `{"": whole export, "name": member}`, literals only.
///
/// Understands `module.exports = <literal>`, `module.exports = { a, b: <literal> }` with `a` a
/// literal `const`, and `exports.name = <literal>`.
pub fn module_exports(text: &str) -> IndexMap<String, JsValue> {
    let text = strip_comments(text);
    let mut constants: IndexMap<String, Option<JsValue>> = IndexMap::new();
    for caps in declaration_re().captures_iter(&text) {
        let name = caps[1].to_string();
        let end = caps.get(0).map_or(0, |m| m.end());
        if let Some((value, _)) = parse_complete(&text, end) {
            let entry = if constants.contains_key(&name) {
                None
            } else {
                Some(value)
            };
            constants.insert(name, entry);
        }
    }
    let mut exports = IndexMap::new();
    static WHOLE: OnceLock<Regex> = OnceLock::new();
    let whole = WHOLE.get_or_init(|| Regex::new(r"\bmodule\.exports\s*=\s*").expect("valid regex"));
    if let Some(m) = whole.find(&text) {
        if let Some((value, _)) = parse_complete(&text, m.end()) {
            if let JsValue::Object(map) = &value {
                exports.insert(String::new(), value.clone());
                for (k, v) in map {
                    exports.insert(k.clone(), v.clone());
                }
            } else {
                exports.insert(String::new(), value);
            }
        } else {
            let after = &text[m.end()..];
            let trimmed = after.trim_start();
            if trimmed.starts_with('{') {
                let start = m.end() + (after.len() - trimmed.len());
                for (name, local) in shorthand_members(&text, start) {
                    if let Some(Some(value)) = constants.get(&local) {
                        exports.insert(name, value.clone());
                    }
                }
            }
        }
    }
    static MEMBER: OnceLock<Regex> = OnceLock::new();
    let member = MEMBER
        .get_or_init(|| Regex::new(r"\bexports\.([A-Za-z_$][\w$]*)\s*=\s*").expect("valid regex"));
    static IDENT_END: OnceLock<Regex> = OnceLock::new();
    let ident_end =
        IDENT_END.get_or_init(|| Regex::new(r"^([A-Za-z_$][\w$]*)\s*[;\n]").expect("valid regex"));
    for caps in member.captures_iter(&text) {
        let name = caps[1].to_string();
        let end = caps.get(0).map_or(0, |m| m.end());
        if let Some((value, _)) = parse_complete(&text, end) {
            exports.insert(name, value);
        } else if let Some(ident) = ident_end.captures(&text[end..]) {
            if let Some(Some(value)) = constants.get(&ident[1]) {
                exports.insert(name, value.clone());
            }
        }
    }
    exports
}

/// `{ a, b: c }` after `module.exports =`: `[(exported name, local name)]`.
fn shorthand_members(text: &str, start: usize) -> Vec<(String, String)> {
    let bytes = text.as_bytes();
    let mut depth = 0i32;
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            depth += 1;
        } else if bytes[i] == b'}' {
            depth -= 1;
            if depth == 0 {
                break;
            }
        }
        i += 1;
    }
    let body = &text[(start + 1).min(i)..i];
    let mut members = Vec::new();
    let ident =
        |s: &str| !s.is_empty() && s.starts_with(is_ident_start) && s.chars().all(is_ident_char);
    for part in body.split(',') {
        let part = part.trim();
        if ident(part) {
            members.push((part.to_string(), part.to_string()));
        } else if let Some((name, local)) = part.split_once(':') {
            let (name, local) = (name.trim(), local.trim());
            if ident(name) && ident(local) {
                members.push((name.to_string(), local.to_string()));
            }
        }
    }
    members
}

/// The exports of `require(spec)` from the project-relative file `from_file`, if known.
pub fn resolve_module<'m>(
    spec: &str,
    from_file: &str,
    modules: &'m IndexMap<String, IndexMap<String, JsValue>>,
) -> Option<&'m IndexMap<String, JsValue>> {
    let base: Vec<&str> = {
        let mut parts: Vec<&str> = from_file.split('/').collect();
        parts.pop();
        parts
    };
    let mut candidates: Vec<Vec<&str>> = Vec::new();
    let spec_parts: Vec<&str> = spec.split('/').collect();
    if spec.starts_with('.') {
        candidates.push(
            base.iter()
                .copied()
                .chain(spec_parts.iter().copied())
                .collect(),
        );
    } else {
        candidates.push(spec_parts.clone());
        candidates.push(
            base.iter()
                .copied()
                .chain(spec_parts.iter().copied())
                .collect(),
        );
    }
    for candidate in candidates {
        let mut parts: Vec<&str> = Vec::new();
        for part in candidate {
            match part {
                ".." => {
                    parts.pop();
                }
                "." | "" => {}
                other => parts.push(other),
            }
        }
        let mut key = parts.join("/");
        if let Some(stripped) = key.strip_suffix(".js") {
            key = stripped.to_string();
        }
        for option in [key.clone(), format!("{key}/index")] {
            if let Some(found) = modules.get(&option) {
                return Some(found);
            }
        }
    }
    None
}

/// Names this file binds from `require`: `const x = require("m")` and `const { a, b } = require("m")`.
/// A name bound more than once is left out.
pub fn required_bindings(
    text: &str,
    from_file: &str,
    modules: &IndexMap<String, IndexMap<String, JsValue>>,
) -> IndexMap<String, JsValue> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r#"\b(?:const|let|var)\s+(?:(\w+)|\{([^}]*)\})\s*=\s*require\(\s*(?:'([^'"`]+)'|"([^'"`]+)"|`([^'"`]+)`)\s*\)(\.\w+)?"#,
        )
        .expect("valid regex")
    });
    let text = strip_comments(text);
    let mut bound: IndexMap<String, JsValue> = IndexMap::new();
    let mut seen: IndexMap<String, usize> = IndexMap::new();
    for caps in re.captures_iter(&text) {
        let spec = caps
            .get(3)
            .or(caps.get(4))
            .or(caps.get(5))
            .map_or("", |m| m.as_str());
        let Some(exported) = resolve_module(spec, from_file, modules) else {
            continue;
        };
        let member = caps.get(6).map(|m| m.as_str()[1..].to_string());
        let mut names: Vec<(String, Option<JsValue>)> = Vec::new();
        if let Some(name) = caps.get(1) {
            let value = match &member {
                Some(m) => exported.get(m).cloned(),
                None => match exported.get("") {
                    Some(whole) => Some(whole.clone()),
                    None => Some(JsValue::Object(
                        exported
                            .iter()
                            .filter(|(k, _)| !k.is_empty())
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect(),
                    )),
                },
            };
            names.push((name.as_str().to_string(), value));
        } else if let Some(list) = caps.get(2) {
            for item in list.as_str().split(',') {
                let pair: Vec<&str> = item.split(':').map(str::trim).collect();
                if let Some(first) = pair.first().filter(|f| !f.is_empty()) {
                    let local = pair.last().copied().unwrap_or(first);
                    names.push((local.to_string(), exported.get(*first).cloned()));
                }
            }
        }
        for (name, value) in names {
            *seen.entry(name.clone()).or_insert(0) += 1;
            if let Some(value) = value {
                bound.insert(name, value);
            }
        }
    }
    bound
        .into_iter()
        .filter(|(name, _)| seen.get(name) == Some(&1))
        .collect()
}

/// Literal `const` values defined once in this file.
pub fn local_constants(text: &str) -> IndexMap<String, JsValue> {
    let text = strip_comments(text);
    let mut found = IndexMap::new();
    let mut counts: IndexMap<String, usize> = IndexMap::new();
    for caps in declaration_re().captures_iter(&text) {
        let name = caps[1].to_string();
        *counts.entry(name.clone()).or_insert(0) += 1;
        let end = caps.get(0).map_or(0, |m| m.end());
        if let Some((value, _)) = parse_complete(&text, end) {
            found.insert(name, value);
        }
    }
    found
        .into_iter()
        .filter(|(name, _)| counts.get(name) == Some(&1))
        .collect()
}

/// The items a loop ranges over when `expression` is a literal array, a name in `scope` or
/// `name.member`; `None` when unknown.
pub fn source_items(expression: &str, scope: &IndexMap<String, JsValue>) -> Option<Vec<JsValue>> {
    let expression = expression.trim();
    let value = match parse_literal(expression, 0) {
        Some((value, end)) => {
            if !expression[end..].trim().is_empty() {
                return None;
            }
            value
        }
        None => {
            let parts: Vec<&str> = expression.split('.').collect();
            let ident = |s: &str| {
                !s.is_empty() && s.starts_with(is_ident_start) && s.chars().all(is_ident_char)
            };
            if !parts.iter().all(|p| ident(p)) {
                return None;
            }
            let mut value = scope.get(parts[0])?.clone();
            for member in &parts[1..] {
                value = value.as_object()?.get(*member)?.clone();
            }
            value
        }
    };
    match value {
        JsValue::Array(items) => Some(items),
        _ => None,
    }
}

fn js_quote(value: &JsValue) -> Option<String> {
    let s = value.as_str()?;
    Some(format!(
        "\"{}\"",
        s.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

fn word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Occurrences of `variable` in `text` whose previous character satisfies `before_ok` and that
/// are not followed by an identifier character.
fn occurrences(text: &str, variable: &str, before_ok: impl Fn(Option<char>) -> bool) -> Vec<usize> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(found) = text[from..].find(variable) {
        let start = from + found;
        let end = start + variable.len();
        let before = text[..start].chars().next_back();
        let after = text[end..].chars().next();
        if before_ok(before) && !after.is_some_and(|c| word_char(c) || c == '$') {
            out.push(start);
        }
        from = start + variable.len().max(1);
    }
    out
}

fn followed_by_colon(text: &str, end: usize) -> bool {
    text[end..].trim_start().starts_with(':')
}

/// `config` with the loop variable replaced by this item's literals; `None` when a member is
/// missing or not a string, or the variable is still used afterwards.
pub fn substitute(config: &str, variable: &str, item: &JsValue) -> Option<String> {
    if variable.is_empty() {
        return None;
    }
    let mut failed = false;
    // `variable.member`, `variable['member']`, `variable["member"]`
    let mut out = String::with_capacity(config.len());
    let mut cursor = 0;
    let boundary = |before: Option<char>| !before.is_some_and(word_char);
    let mut from = 0;
    while let Some(found) = config[from..].find(variable) {
        let start = from + found;
        let end = start + variable.len();
        from = end;
        if !boundary(config[..start].chars().next_back()) {
            continue;
        }
        let rest = &config[end..];
        let (key, used) = if let Some(member) = rest.strip_prefix('.') {
            let len = member
                .find(|c: char| !is_ident_char(c))
                .unwrap_or(member.len());
            if len == 0 || !member.starts_with(is_ident_start) {
                continue;
            }
            (member[..len].to_string(), 1 + len)
        } else if let Some(inner) = rest.strip_prefix('[') {
            let trimmed = inner.trim_start();
            let ws = inner.len() - trimmed.len();
            let Some(q) = trimmed.chars().next().filter(|c| *c == '\'' || *c == '"') else {
                continue;
            };
            let Some(close) = trimmed[1..].find(q) else {
                continue;
            };
            let after = &trimmed[1 + close + 1..];
            let after_trim = after.trim_start();
            if !after_trim.starts_with(']') {
                continue;
            }
            let key = trimmed[1..1 + close].to_string();
            (
                key,
                1 + ws + 1 + close + 1 + (after.len() - after_trim.len()) + 1,
            )
        } else {
            continue;
        };
        let replacement = match item {
            JsValue::Object(map) => match map.get(&key) {
                None => Some("undefined".to_string()),
                Some(value) => js_quote(value),
            },
            _ => None,
        };
        out.push_str(&config[cursor..start]);
        match replacement {
            Some(text) => out.push_str(&text),
            None => {
                failed = true;
                out.push_str(&config[start..end + used]);
            }
        }
        cursor = end + used;
        from = cursor;
    }
    out.push_str(&config[cursor..]);
    if let Some(quoted) = js_quote(item) {
        // shorthand `{ variable }` / `, variable,` becomes `variable: "item"`
        let mut next = String::with_capacity(out.len());
        let mut cursor = 0;
        for start in occurrences(&out, variable, |_| true) {
            let before = &out[..start];
            let trimmed = before.trim_end();
            let after = &out[start + variable.len()..];
            let after_trim = after.trim_start();
            if (trimmed.ends_with('{') || trimmed.ends_with(','))
                && (after_trim.starts_with(',') || after_trim.starts_with('}'))
            {
                next.push_str(&out[cursor..start]);
                next.push_str(&format!("{variable}: {quoted}"));
                cursor = start + variable.len();
            }
        }
        next.push_str(&out[cursor..]);
        out = next;
        // a bare use of the variable becomes the item
        let not_member =
            |before: Option<char>| !before.is_some_and(|c| word_char(c) || "$.\"'".contains(c));
        let mut next = String::with_capacity(out.len());
        let mut cursor = 0;
        for start in occurrences(&out, variable, not_member) {
            if followed_by_colon(&out, start + variable.len()) {
                continue;
            }
            next.push_str(&out[cursor..start]);
            next.push_str(&quoted);
            cursor = start + variable.len();
        }
        next.push_str(&out[cursor..]);
        out = next;
    }
    let not_member =
        |before: Option<char>| !before.is_some_and(|c| word_char(c) || "$.\"'".contains(c));
    let still_used = occurrences(&out, variable, not_member)
        .into_iter()
        .any(|start| !followed_by_colon(&out, start + variable.len()));
    if failed || still_used {
        return None;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> JsValue {
        JsValue::String(v.into())
    }

    #[test]
    fn deep_nesting_is_an_expression_not_a_stack_overflow() {
        let deep = format!("{{ tags: {}{} }}", "[".repeat(50_000), "]".repeat(50_000));
        let (value, end) = parse_lenient(&deep, 0).unwrap();
        assert_eq!(end, deep.len());
        let JsValue::Object(map) = value else {
            panic!("not an object")
        };
        assert!(matches!(map["tags"], JsValue::Array(_)));
        assert!(parse_literal(&deep, 0).is_none());
        let shallow = format!("{}1{}", "[".repeat(10), "]".repeat(10));
        assert!(parse_literal(&shallow, 0).is_some());
    }

    #[test]
    fn strips_comments_outside_strings() {
        assert_eq!(strip_comments("a // it's {\nb"), "a  \nb");
        assert_eq!(strip_comments("'//x' /* y */ z"), "'//x'   z");
        assert_eq!(
            strip_comments("`it's ${x} // keep` /* drop */"),
            "`it's ${x} // keep`  "
        );
    }

    #[test]
    fn parses_literals() {
        let (v, end) = parse_literal(" ['a', \"b\", `c`, 1, true]", 0).unwrap();
        assert_eq!(
            v,
            JsValue::Array(vec![
                s("a"),
                s("b"),
                s("c"),
                JsValue::Number("1".into()),
                JsValue::Bool(true)
            ])
        );
        assert_eq!(end, 25);
        let (v, _) = parse_literal("{a: 'x', 'b': [1,], c: {d: null},}", 0).unwrap();
        assert_eq!(v.as_object().unwrap().len(), 3);
        assert!(parse_literal("`${x}`", 0).is_none());
        assert!(parse_literal("foo", 0).is_none());
        assert!(parse_complete("[1].map(f)", 0).is_none());
        assert!(parse_complete("[1];", 0).is_some());
    }

    #[test]
    fn lenient_parsing_keeps_expressions() {
        let (v, _) = parse_lenient(
            "{ type: \"table\", schema: vars.s, name: 'a' + b, // c\n tags: [], x }",
            0,
        )
        .unwrap();
        let map = v.as_object().unwrap();
        assert_eq!(map["type"], s("table"));
        assert_eq!(map["schema"], JsValue::Expression("vars.s".into()));
        assert_eq!(map["name"], JsValue::Expression("'a' + b".into()));
        assert_eq!(map["tags"], JsValue::Array(vec![]));
        assert_eq!(map["x"], JsValue::Expression("x".into()));
    }

    #[test]
    fn reads_module_exports_and_requires() {
        let exports = module_exports(
            "const SOURCES = ['a', 'b'];\nmodule.exports = { SOURCES, other: 'x' };",
        );
        assert_eq!(exports["SOURCES"], JsValue::Array(vec![s("a"), s("b")]));
        let exports2 =
            module_exports("exports.tables = ['t1'];\nexports.n = NAME;\nconst NAME = 'n';");
        assert_eq!(exports2["tables"], JsValue::Array(vec![s("t1")]));
        let mut modules = IndexMap::new();
        modules.insert("includes/sources".to_string(), exports);
        let bound = required_bindings(
            "const { SOURCES } = require('../includes/sources');\nconst all = require(\"includes/sources\");",
            "definitions/x.js",
            &modules,
        );
        assert_eq!(bound["SOURCES"], JsValue::Array(vec![s("a"), s("b")]));
        assert!(bound["all"].as_object().is_some());
        let consts = local_constants("const a = 'x'; const b = [1]; let a = 'y';");
        assert!(!consts.contains_key("a"));
        assert!(consts.contains_key("b"));
    }

    #[test]
    fn loops_and_substitution() {
        let mut scope = IndexMap::new();
        scope.insert(
            "m".to_string(),
            JsValue::Object(
                [("list".to_string(), JsValue::Array(vec![s("a")]))]
                    .into_iter()
                    .collect(),
            ),
        );
        assert_eq!(source_items("m.list", &scope), Some(vec![s("a")]));
        assert_eq!(
            source_items("['x', 'y']", &scope),
            Some(vec![s("x"), s("y")])
        );
        assert_eq!(source_items("f()", &scope), None);

        let item = JsValue::Object(
            [
                ("name".to_string(), s("t1")),
                ("schema".to_string(), s("raw")),
            ]
            .into_iter()
            .collect(),
        );
        assert_eq!(
            substitute(
                "{ name: src.name, schema: src['schema'], x: src.missing }",
                "src",
                &item
            )
            .as_deref(),
            Some("{ name: \"t1\", schema: \"raw\", x: undefined }")
        );
        assert_eq!(
            substitute("{ name: t }", "t", &s("tbl")).as_deref(),
            Some("{ name: \"tbl\" }")
        );
        assert_eq!(
            substitute("{ t, schema: 's' }", "t", &s("tbl")).as_deref(),
            Some("{ t: \"tbl\", schema: 's' }")
        );
        assert_eq!(substitute("{ name: f(src) }", "src", &item), None);
    }
}

//! Expected results: typed values read from the printed text, independent of any engine.
//!
//! A result prints as `TYPE[rows]`, for example
//! `ARRAY<STRUCT<fruit STRING, NUMERIC>>[known order:{"apple", 1}, {"banana", 3}]`, or as
//! `ERROR: generic::out_of_range: ...`. Arrays with more than one element say `known order:` or
//! `unknown order:`; a value whose header type is a bare `ARRAY<>` carries its own type
//! (`ARRAY<INT64>[1, 2]`), and a typed NULL may print as `ARRAY<INT64>(NULL)`. A trailing
//! `NOTE: Reference implementation reports non-determinism.` marks the rows as one possible answer.
//!
//! Every value of a type the reader models is decoded and validated; a value of any other type
//! (PROTO, ENUM, JSON, GEOGRAPHY, RANGE, MAP, UUID, ...) is kept as [`Value::Raw`] text so a scorer
//! can classify it explicitly.

use std::fmt;

use serde::Serialize;

use crate::types::{clip, FixtureType, Scalar, TypeParser};

/// A decimal number as printed (NUMERIC, BIGNUMERIC), normalised: no trailing fractional zeros,
/// no leading integer zeros, zero is never negative.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct Decimal {
    pub negative: bool,
    /// All significant digits, integer part then fraction (`12345` for `123.45`).
    pub digits: String,
    /// Digits after the decimal point.
    pub scale: u32,
}

impl Decimal {
    pub fn parse(text: &str) -> Option<Decimal> {
        let (negative, body) = match text.as_bytes().first()? {
            b'-' => (true, &text[1..]),
            b'+' => (false, &text[1..]),
            _ => (false, text),
        };
        let (int, frac) = body.split_once('.').unwrap_or((body, ""));
        if (int.is_empty() && frac.is_empty())
            || !int.bytes().all(|b| b.is_ascii_digit())
            || !frac.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let frac = frac.trim_end_matches('0');
        let mut digits = format!("{int}{frac}").trim_start_matches('0').to_string();
        if digits.is_empty() {
            digits.push('0');
        }
        let zero = digits == "0";
        Some(Decimal {
            negative: negative && !zero,
            digits,
            scale: if zero { 0 } else { frac.len() as u32 },
        })
    }
}

impl fmt::Display for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.negative {
            f.write_str("-")?;
        }
        let scale = self.scale as usize;
        if scale == 0 {
            return f.write_str(&self.digits);
        }
        let padded = format!("{:0>width$}", self.digits, width = scale + 1);
        let (int, frac) = padded.split_at(padded.len() - scale);
        write!(f, "{int}.{frac}")
    }
}

/// A civil date.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct Date {
    pub year: i32,
    pub month: u32,
    pub day: u32,
}

/// A time of day. `picos` keeps every printed fraction digit: GoogleSQL prints up to picoseconds,
/// BigQuery has microseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct Time {
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub picos: u64,
}

/// An instant: seconds since the Unix epoch and picoseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct Timestamp {
    pub unix_seconds: i64,
    pub picos: u64,
}

/// `Y-M D H:M:S[.F]` with independent signs for months, days and time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct Interval {
    pub months: i64,
    pub days: i64,
    pub picos: i128,
}

/// Whether an array's printed order is meaningful.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Order {
    /// `known order:`: compare as a list.
    Known,
    /// `unknown order:`: compare as a multiset.
    Unknown,
    /// No marker; the printer omits it for arrays with fewer than two elements.
    Unmarked,
}

/// A decoded value.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum Value {
    Null,
    Bool(bool),
    /// INT32, INT64, UINT32 and UINT64, range-checked against the type.
    Int(i128),
    /// DOUBLE (FLOAT64); NaN and infinities are kept.
    Double(f64),
    /// FLOAT (FLOAT32).
    Float(f32),
    Numeric(Decimal),
    BigNumeric(Decimal),
    String(String),
    Bytes(Vec<u8>),
    Date(Date),
    Time(Time),
    Datetime {
        date: Date,
        time: Time,
    },
    Timestamp(Timestamp),
    Interval(Interval),
    Array(ArrayValue),
    Struct(Vec<Value>),
    /// A value of a type the reader does not model, as printed.
    Raw {
        type_name: String,
        text: String,
    },
}

/// An array value.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ArrayValue {
    pub order: Order,
    pub elements: Vec<Value>,
    /// The array's own type when the value carried one (`ARRAY<INT64>[...]` under an `ARRAY<>` header).
    pub own_type: Option<FixtureType>,
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    /// Visits this value and every value inside it.
    pub fn walk(&self, visit: &mut dyn FnMut(&Value)) {
        visit(self);
        match self {
            Value::Array(array) => array.elements.iter().for_each(|v| v.walk(visit)),
            Value::Struct(fields) => fields.iter().for_each(|v| v.walk(visit)),
            _ => {}
        }
    }

    /// Whether a TIME, DATETIME, TIMESTAMP or INTERVAL value inside has sub-microsecond digits.
    pub fn has_sub_microsecond(&self) -> bool {
        let mut found = false;
        self.walk(&mut |v| {
            let picos = match v {
                Value::Time(t) | Value::Datetime { time: t, .. } => i128::from(t.picos),
                Value::Timestamp(t) => i128::from(t.picos),
                Value::Interval(i) => i.picos,
                _ => 0,
            };
            if picos % 1_000_000 != 0 {
                found = true;
            }
        });
        found
    }
}

/// A result the reader could not read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ValueError(pub String);

impl fmt::Display for ValueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ValueError {}

/// One result column.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Column {
    pub name: Option<String>,
    /// The type as the header prints it (array columns are a bare `ARRAY<>`).
    pub header_type: FixtureType,
    /// The header type with `ARRAY<>` filled in from the first value that carries a type; equal to
    /// `header_type` when no value does (an empty or all-NULL column).
    pub resolved_type: FixtureType,
}

/// A row result, read from `ARRAY<STRUCT<...>>[...]` (or `ARRAY<T>[...]` for a value table).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RowSet {
    pub columns: Vec<Column>,
    /// `true` when each row is a single value (`SELECT AS VALUE`, `SELECT AS STRUCT`).
    pub value_table: bool,
    pub order: Order,
    pub rows: Vec<Vec<Value>>,
}

/// What a case expects.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Expected {
    /// A typed value; for a query, an array of rows.
    Value {
        #[serde(rename = "type")]
        ty: FixtureType,
        value: Value,
        /// `NOTE: Reference implementation reports non-determinism.`
        nondeterministic: bool,
    },
    /// `ERROR: [generic::]code: message`.
    Error {
        code: Option<String>,
        message: String,
    },
    /// A script's printed results (`ScriptResult ...`), not read further.
    Script { text: String },
}

const NONDETERMINISM_NOTE: &str = "NOTE: Reference implementation reports non-determinism.";

impl Expected {
    /// Reads one output part.
    pub fn parse(text: &str) -> Result<Expected, ValueError> {
        let mut text = text.trim();
        if let Some(rest) = text.strip_prefix("ERROR") {
            let rest = rest.trim_start_matches(':').trim_start();
            let rest = rest.strip_prefix("generic::").unwrap_or(rest);
            let (code, message) = match rest.split_once(':') {
                Some((code, message))
                    if !code.is_empty()
                        && code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') =>
                {
                    (Some(code.to_string()), message.trim().to_string())
                }
                _ => (None, rest.to_string()),
            };
            return Ok(Expected::Error { code, message });
        }
        if text.starts_with("ScriptResult") {
            return Ok(Expected::Script {
                text: text.to_string(),
            });
        }
        let mut nondeterministic = false;
        if let Some(rest) = text.strip_suffix(NONDETERMINISM_NOTE) {
            nondeterministic = true;
            text = rest.trim_end();
        }
        let mut parser = ValueParser { text, pos: 0 };
        let (ty, value) = parser.typed_value()?;
        parser.skip_ws();
        if parser.pos != text.len() {
            return parser.fail("text after the result");
        }
        Ok(Expected::Value {
            ty,
            value,
            nondeterministic,
        })
    }

    /// The rows, when the result is an array (`None` for an error, a script or a DML struct).
    pub fn rows(&self) -> Option<RowSet> {
        let Expected::Value {
            ty: FixtureType::Array(elem),
            value: Value::Array(array),
            ..
        } = self
        else {
            return None;
        };
        let elem = elem.as_deref()?;
        let (columns, value_table): (Vec<(Option<String>, FixtureType)>, bool) = match elem {
            FixtureType::Struct(fields) => (
                fields
                    .iter()
                    .map(|f| (f.name.clone(), f.ty.clone()))
                    .collect(),
                false,
            ),
            other => (vec![(None, other.clone())], true),
        };
        let rows: Vec<Vec<Value>> = array
            .elements
            .iter()
            .map(|row| match (row, value_table) {
                (Value::Struct(fields), false) => fields.clone(),
                (other, _) => vec![other.clone()],
            })
            .collect();
        let columns = columns
            .into_iter()
            .enumerate()
            .map(|(i, (name, header_type))| {
                let mut resolved = header_type.clone();
                if header_type.has_placeholder() {
                    for row in &rows {
                        if let Some(seen) = row.get(i).and_then(carried_type) {
                            resolved = resolved.merge(&seen);
                            if !resolved.has_placeholder() {
                                break;
                            }
                        }
                    }
                }
                Column {
                    name,
                    header_type,
                    resolved_type: resolved,
                }
            })
            .collect();
        Some(RowSet {
            columns,
            value_table,
            order: array.order,
            rows,
        })
    }
}

/// The type a value carries for an `ARRAY<>` placeholder, recursively.
fn carried_type(value: &Value) -> Option<FixtureType> {
    match value {
        Value::Array(array) => array.own_type.clone(),
        _ => None,
    }
}

struct ValueParser<'a> {
    text: &'a str,
    pos: usize,
}

const TYPE_PREFIXES: [&str; 6] = ["ARRAY", "STRUCT", "PROTO", "ENUM", "RANGE", "MAP"];

impl ValueParser<'_> {
    fn fail<T>(&self, message: &str) -> Result<T, ValueError> {
        let start = self.pos.saturating_sub(20);
        let mut s = start;
        while !self.text.is_char_boundary(s) {
            s -= 1;
        }
        Err(ValueError(format!(
            "{message} at byte {}: {:?}",
            self.pos,
            clip(&self.text[s..])
        )))
    }

    fn skip_ws(&mut self) {
        while self.pos < self.text.len() && self.text.as_bytes()[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn rest(&self) -> &str {
        &self.text[self.pos..]
    }

    fn eat(&mut self, token: &str) -> bool {
        if self.rest().starts_with(token) {
            self.pos += token.len();
            true
        } else {
            false
        }
    }

    /// A type prefix at `pos`: one of [`TYPE_PREFIXES`] followed by `<`.
    fn at_type_prefix(&self) -> bool {
        let rest = self.rest();
        TYPE_PREFIXES.iter().any(|p| {
            rest.starts_with(p)
                && rest[p.len()..]
                    .trim_start_matches(|c: char| c.is_ascii_whitespace())
                    .starts_with('<')
        })
    }

    fn read_type(&mut self) -> Result<FixtureType, ValueError> {
        let mut parser = TypeParser {
            text: self.text,
            pos: self.pos,
        };
        let ty = parser.one().map_err(|e| ValueError(e.0))?;
        self.pos = parser.pos;
        Ok(ty)
    }

    fn at_null(&self) -> bool {
        let rest = self.rest();
        rest.starts_with("NULL")
            && rest[4..]
                .chars()
                .next()
                .is_none_or(|c| c.is_whitespace() || ",}])".contains(c))
    }

    /// The top-level value: a type, then the value.
    fn typed_value(&mut self) -> Result<(FixtureType, Value), ValueError> {
        self.skip_ws();
        if !self.at_type_prefix() {
            return self.fail("a result must start with a type");
        }
        let ty = self.read_type()?;
        self.skip_ws();
        if self.eat("(NULL)") {
            return Ok((ty, Value::Null));
        }
        let (seen, value) = self.value(&ty)?;
        Ok((ty.merge(&seen), value))
    }

    /// A value of type `hint`, which an inline type prefix overrides. Returns the type seen.
    fn value(&mut self, hint: &FixtureType) -> Result<(FixtureType, Value), ValueError> {
        self.skip_ws();
        let mut ty = hint.clone();
        let mut carried = false;
        if self.at_type_prefix() {
            ty = self.read_type()?;
            carried = true;
            self.skip_ws();
            if self.eat("(NULL)") {
                return Ok((ty, Value::Null));
            }
        }
        if self.at_null() {
            self.pos += 4;
            return Ok((ty, Value::Null));
        }
        let value = match &ty {
            FixtureType::Array(elem) => {
                if !self.rest().starts_with('[') {
                    return self.fail("'[' expected");
                }
                let elem_hint = elem.as_deref().cloned();
                let mut array = self.array(elem_hint)?;
                if carried {
                    array.own_type = Some(ty.clone());
                }
                Value::Array(array)
            }
            FixtureType::Struct(fields) => {
                if !self.eat("{") {
                    return self.fail("'{' expected");
                }
                let mut values = Vec::with_capacity(fields.len());
                for (i, field) in fields.iter().enumerate() {
                    let (_, v) = self.value(&field.ty)?;
                    values.push(v);
                    self.skip_ws();
                    if i + 1 < fields.len() && !self.eat(",") {
                        return self.fail("',' expected between STRUCT fields");
                    }
                }
                self.skip_ws();
                if !self.eat("}") {
                    return self.fail("'}' expected (more fields than the type has?)");
                }
                Value::Struct(values)
            }
            FixtureType::Scalar(scalar) => self.scalar(scalar)?,
            FixtureType::Parameterized { name, .. } => {
                let text = self.raw()?;
                Value::Raw {
                    type_name: name.clone(),
                    text,
                }
            }
        };
        Ok((ty, value))
    }

    fn array(&mut self, elem: Option<FixtureType>) -> Result<ArrayValue, ValueError> {
        self.pos += 1; // '['
        self.skip_ws();
        let order = if self.eat("unknown order:") {
            Order::Unknown
        } else if self.eat("known order:") {
            Order::Known
        } else {
            Order::Unmarked
        };
        let mut elements = Vec::new();
        let mut elem_type = elem.clone();
        loop {
            self.skip_ws();
            if self.eat("]") {
                break;
            }
            if self.pos >= self.text.len() {
                return self.fail("unterminated array");
            }
            let hint = match &elem_type {
                Some(t) => t.clone(),
                None if self.at_type_prefix() || self.at_null() => FixtureType::Array(None),
                None => return self.fail("an element of an ARRAY<> with no type of its own"),
            };
            let (seen, v) = self.value(&hint)?;
            if elem_type.is_none() && !v.is_null() {
                elem_type = Some(seen);
            }
            elements.push(v);
            self.skip_ws();
            if !self.eat(",") && !self.rest().starts_with(']') {
                return self.fail("',' or ']' expected");
            }
        }
        Ok(ArrayValue {
            order,
            elements,
            own_type: None,
        })
    }

    /// The text of a value of an unmodelled type: up to the next top-level `,` `]` `}` or `)`.
    fn raw(&mut self) -> Result<String, ValueError> {
        let bytes = self.text.as_bytes();
        let start = self.pos;
        let mut depth = 0i32;
        let mut i = start;
        while i < bytes.len() {
            match bytes[i] {
                b'"' | b'\'' | b'`' => {
                    i = self.skip_quoted(i)?;
                    continue;
                }
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                }
                b',' if depth == 0 => break,
                _ => {}
            }
            i += 1;
        }
        self.pos = i;
        let text = self.text[start..i].trim();
        if text.is_empty() {
            return self.fail("an empty value");
        }
        Ok(text.to_string())
    }

    fn skip_quoted(&self, start: usize) -> Result<usize, ValueError> {
        let bytes = self.text.as_bytes();
        let quote = bytes[start];
        let triple = [quote; 3];
        if bytes[start..].starts_with(&triple) {
            let end = self.text[start + 3..].find(std::str::from_utf8(&triple).unwrap_or("\"\"\""));
            return match end {
                Some(e) => Ok(start + 3 + e + 3),
                None => self.fail("unterminated string"),
            };
        }
        let mut i = start + 1;
        while i < bytes.len() && bytes[i] != quote {
            i += if bytes[i] == b'\\' { 2 } else { 1 };
        }
        if i >= bytes.len() {
            return self.fail("unterminated string");
        }
        Ok(i + 1)
    }

    /// A token up to the next top-level delimiter, for numbers and date/time text.
    fn token(&mut self) -> &str {
        let bytes = self.text.as_bytes();
        let start = self.pos;
        while self.pos < bytes.len() && !b",]})".contains(&bytes[self.pos]) {
            self.pos += 1;
        }
        self.text[start..self.pos].trim()
    }

    fn scalar(&mut self, scalar: &Scalar) -> Result<Value, ValueError> {
        match scalar {
            Scalar::String => {
                let bytes = self.literal(false)?;
                return String::from_utf8(bytes)
                    .map(Value::String)
                    .or_else(|_| self.fail("a STRING literal that is not UTF-8"));
            }
            Scalar::Bytes => return Ok(Value::Bytes(self.literal(true)?)),
            Scalar::Json | Scalar::Geography | Scalar::Uuid | Scalar::Other(_) => {
                let text = self.raw()?;
                return Ok(Value::Raw {
                    type_name: scalar.printed_name().to_string(),
                    text,
                });
            }
            _ => {}
        }
        let start = self.pos;
        let token = self.token().to_string();
        let parsed = parse_scalar(scalar, &token);
        match parsed {
            Some(v) => Ok(v),
            None => {
                self.pos = start;
                self.fail(&format!(
                    "bad {} value {:?}",
                    scalar.printed_name(),
                    clip(&token)
                ))
            }
        }
    }

    /// A quoted string or bytes literal, escapes decoded, as bytes.
    fn literal(&mut self, is_bytes: bool) -> Result<Vec<u8>, ValueError> {
        if is_bytes && !(self.eat("b") || self.eat("B")) {
            return self.fail("bytes literal expected");
        }
        let bytes = self.text.as_bytes();
        let Some(&quote) = bytes.get(self.pos) else {
            return self.fail("literal expected");
        };
        if quote != b'"' && quote != b'\'' {
            return self.fail("quoted literal expected");
        }
        let end = self.skip_quoted(self.pos)?;
        let width = if bytes[self.pos..].starts_with(&[quote; 3]) {
            3
        } else {
            1
        };
        let body = &self.text[self.pos + width..end - width];
        let decoded =
            unescape(body, is_bytes).map_err(|m| ValueError(format!("{m} in {:?}", clip(body))))?;
        self.pos = end;
        Ok(decoded)
    }
}

/// Decodes GoogleSQL literal escapes. Strings: `\u`/`\U` give code points and `\x`/octal give
/// bytes (the whole must be UTF-8, checked by the caller); bytes: `\u` is not allowed.
pub fn unescape(body: &str, is_bytes: bool) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(body.len());
    let mut chars = body.char_indices().peekable();
    while let Some((_, c)) = chars.next() {
        if c != '\\' {
            let mut buf = [0u8; 4];
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            continue;
        }
        let Some((i, e)) = chars.next() else {
            return Err("a literal ending in a backslash".into());
        };
        let simple = match e {
            'a' => Some(0x07),
            'b' => Some(0x08),
            'f' => Some(0x0c),
            'n' => Some(b'\n'),
            'r' => Some(b'\r'),
            't' => Some(b'\t'),
            'v' => Some(0x0b),
            '\\' => Some(b'\\'),
            '\'' => Some(b'\''),
            '"' => Some(b'"'),
            '?' => Some(b'?'),
            '`' => Some(b'`'),
            _ => None,
        };
        if let Some(b) = simple {
            out.push(b);
            continue;
        }
        match e {
            'x' | 'X' => {
                let digits = body
                    .get(i + 1..i + 3)
                    .filter(|d| d.bytes().all(|b| b.is_ascii_hexdigit()));
                let digits = digits.ok_or("a bad \\x escape")?;
                out.push(u8::from_str_radix(digits, 16).map_err(|e| e.to_string())?);
                chars.next();
                chars.next();
            }
            'u' | 'U' if !is_bytes => {
                let width = if e == 'u' { 4 } else { 8 };
                let digits = body
                    .get(i + 1..i + 1 + width)
                    .filter(|d| d.bytes().all(|b| b.is_ascii_hexdigit()));
                let digits = digits.ok_or("a bad unicode escape")?;
                let code = u32::from_str_radix(digits, 16).map_err(|e| e.to_string())?;
                let c = char::from_u32(code).ok_or("a unicode escape that is not a character")?;
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                for _ in 0..width {
                    chars.next();
                }
            }
            '0'..='7' => {
                let digits = body
                    .get(i..i + 3)
                    .filter(|d| d.bytes().all(|b| (b'0'..=b'7').contains(&b)));
                let digits = digits.ok_or("an octal escape needs three digits")?;
                let v = u32::from_str_radix(digits, 8).map_err(|e| e.to_string())?;
                out.push(u8::try_from(v).map_err(|_| "an octal escape above \\377")?);
                chars.next();
                chars.next();
            }
            other => return Err(format!("an unknown escape \\{other}")),
        }
    }
    Ok(out)
}

fn parse_scalar(scalar: &Scalar, token: &str) -> Option<Value> {
    Some(match scalar {
        Scalar::Bool => match token {
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            _ => return None,
        },
        Scalar::Int32 | Scalar::Int64 | Scalar::Uint32 | Scalar::Uint64 => {
            let v: i128 = token.parse().ok()?;
            let (lo, hi) = match scalar {
                Scalar::Int32 => (i128::from(i32::MIN), i128::from(i32::MAX)),
                Scalar::Int64 => (i128::from(i64::MIN), i128::from(i64::MAX)),
                Scalar::Uint32 => (0, i128::from(u32::MAX)),
                _ => (0, i128::from(u64::MAX)),
            };
            if v < lo || v > hi {
                return None;
            }
            Value::Int(v)
        }
        Scalar::Double => Value::Double(parse_float(token)?),
        Scalar::Float => Value::Float(parse_float(token)? as f32),
        Scalar::Numeric => Value::Numeric(Decimal::parse(token)?),
        Scalar::BigNumeric => Value::BigNumeric(Decimal::parse(token)?),
        Scalar::Date => Value::Date(parse_date(token)?),
        Scalar::Time => Value::Time(parse_time(token)?),
        Scalar::Datetime => {
            let (date, time) = token.split_once([' ', 'T'])?;
            Value::Datetime {
                date: parse_date(date)?,
                time: parse_time(time)?,
            }
        }
        Scalar::Timestamp => Value::Timestamp(parse_timestamp(token)?),
        Scalar::Interval => Value::Interval(parse_interval(token)?),
        _ => return None,
    })
}

fn parse_float(token: &str) -> Option<f64> {
    match token {
        "nan" | "NaN" | "-nan" => Some(f64::NAN),
        "inf" | "+inf" => Some(f64::INFINITY),
        "-inf" => Some(f64::NEG_INFINITY),
        _ if token
            .bytes()
            .all(|b| b.is_ascii_digit() || b"+-.eE".contains(&b)) =>
        {
            token.parse().ok()
        }
        _ => None,
    }
}

fn digits(text: &str, len: usize) -> Option<u32> {
    (text.len() == len && text.bytes().all(|b| b.is_ascii_digit())).then(|| text.parse().ok())?
}

fn parse_date(text: &str) -> Option<Date> {
    let mut parts = text.splitn(3, '-');
    let year = digits(parts.next()?, 4)? as i32;
    let month = digits(parts.next()?, 2)?;
    let day = digits(parts.next()?, 2)?;
    if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) || year == 0 {
        return None;
    }
    Some(Date { year, month, day })
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        _ => 28,
    }
}

fn fraction_picos(fraction: &str) -> Option<u64> {
    if fraction.is_empty() || fraction.len() > 12 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    format!("{fraction:0<12}").parse().ok()
}

fn parse_time(text: &str) -> Option<Time> {
    let (clock, fraction) = match text.split_once('.') {
        Some((c, f)) => (c, Some(f)),
        None => (text, None),
    };
    let mut parts = clock.splitn(3, ':');
    let hour = digits(parts.next()?, 2)?;
    let minute = digits(parts.next()?, 2)?;
    let second = digits(parts.next()?, 2)?;
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let picos = match fraction {
        Some(f) => fraction_picos(f)?,
        None => 0,
    };
    Some(Time {
        hour,
        minute,
        second,
        picos,
    })
}

/// Days from 1970-01-01 to a civil date (proleptic Gregorian).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn parse_timestamp(text: &str) -> Option<Timestamp> {
    let (date, rest) = text.split_once([' ', 'T'])?;
    let date = parse_date(date)?;
    let split = rest.find(['+', '-', 'Z', 'z']);
    let (clock, offset) = match split {
        Some(i) => (&rest[..i], rest[i..].trim()),
        None => (rest.trim(), ""),
    };
    let time = parse_time(clock.trim())?;
    let offset_seconds: i64 = match offset {
        "" | "Z" | "z" => 0,
        _ => {
            let sign = if offset.starts_with('-') { -1 } else { 1 };
            let body = offset[1..].replace(':', "");
            let (h, m) = match body.len() {
                2 => (digits(&body, 2)?, 0),
                4 => (digits(&body[..2], 2)?, digits(&body[2..], 2)?),
                _ => return None,
            };
            sign * (i64::from(h) * 3600 + i64::from(m) * 60)
        }
    };
    let days = days_from_civil(
        i64::from(date.year),
        i64::from(date.month),
        i64::from(date.day),
    );
    let seconds = days * 86_400
        + i64::from(time.hour) * 3600
        + i64::from(time.minute) * 60
        + i64::from(time.second);
    Some(Timestamp {
        unix_seconds: seconds - offset_seconds,
        picos: time.picos,
    })
}

fn parse_interval(text: &str) -> Option<Interval> {
    // [-]Y-M [-]D [-]H:M:S[.F]
    let mut parts = text.split_whitespace();
    let ym = parts.next()?;
    let d = parts.next()?;
    let hms = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let (ym_neg, ym) = ym.strip_prefix('-').map_or((false, ym), |r| (true, r));
    let (y, m) = ym.split_once('-')?;
    let months = y.parse::<i64>().ok()? * 12 + m.parse::<i64>().ok()?;
    let days: i64 = d.parse().ok()?;
    let (t_neg, hms) = hms.strip_prefix('-').map_or((false, hms), |r| (true, r));
    let (clock, fraction) = hms
        .split_once('.')
        .map_or((hms, None), |(c, f)| (c, Some(f)));
    let mut clock_parts = clock.splitn(3, ':');
    let h: i128 = clock_parts.next()?.parse().ok()?;
    let mi: i128 = clock_parts.next()?.parse().ok()?;
    let s: i128 = clock_parts.next()?.parse().ok()?;
    let frac = match fraction {
        Some(f) => i128::from(fraction_picos(f)?),
        None => 0,
    };
    let picos = ((h * 60 + mi) * 60 + s) * 1_000_000_000_000 + frac;
    Some(Interval {
        months: if ym_neg { -months } else { months },
        days,
        picos: if t_neg { -picos } else { picos },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(text: &str) -> RowSet {
        Expected::parse(text).unwrap().rows().unwrap()
    }

    #[test]
    fn rows_with_order_nulls_and_duplicates() {
        let r = rows("ARRAY<STRUCT<NUMERIC>>[unknown order:{6}, {6}, {NULL}]");
        assert_eq!(r.order, Order::Unknown);
        assert_eq!(r.rows.len(), 3);
        assert_eq!(r.rows[0], r.rows[1]);
        assert!(r.rows[2][0].is_null());
        let r = rows("ARRAY<STRUCT<fruit STRING, NUMERIC>>[known order:\n  {\"apple\", 1},\n  {\"banana\", 3.50}\n]");
        assert_eq!(r.order, Order::Known);
        assert_eq!(r.columns[0].name.as_deref(), Some("fruit"));
        assert_eq!(r.rows[1][1], Value::Numeric(Decimal::parse("3.5").unwrap()));
    }

    #[test]
    fn empty_and_value_table_results() {
        let r = rows("ARRAY<STRUCT<x INT64>>[]");
        assert!(r.rows.is_empty());
        assert_eq!(r.columns.len(), 1);
        let r = rows("ARRAY<INT64>[known order:1, 2]");
        assert!(r.value_table);
        assert_eq!(r.rows, vec![vec![Value::Int(1)], vec![Value::Int(2)]]);
    }

    #[test]
    fn special_floats_and_nested_arrays() {
        let r = rows("ARRAY<STRUCT<DOUBLE, ARRAY<>>>[known order:{nan, ARRAY<DOUBLE>[inf, -inf]}, {-0, ARRAY<DOUBLE>(NULL)}]");
        assert!(matches!(r.rows[0][0], Value::Double(v) if v.is_nan()));
        let Value::Array(a) = &r.rows[0][1] else {
            panic!()
        };
        assert_eq!(
            a.elements,
            vec![
                Value::Double(f64::INFINITY),
                Value::Double(f64::NEG_INFINITY)
            ]
        );
        assert_eq!(r.columns[1].resolved_type.to_string(), "ARRAY<DOUBLE>");
        assert_eq!(r.columns[1].header_type.to_string(), "ARRAY<>");
        assert!(r.rows[1][1].is_null());
        assert!(matches!(r.rows[1][0], Value::Double(v) if v == 0.0 && v.is_sign_negative()));
    }

    #[test]
    fn strings_bytes_and_times() {
        let r = rows(
            "ARRAY<STRUCT<STRING, BYTES, TIMESTAMP, DATETIME, INTERVAL>>[{\"a\\n\\\"\\u00e9\", b\"\\x00\\377z\", 1970-01-01 00:00:01.5+00, 2001-02-03 04:05:06, 1-2 3 4:05:06.7}]",
        );
        assert_eq!(r.rows[0][0], Value::String("a\n\"é".into()));
        assert_eq!(r.rows[0][1], Value::Bytes(vec![0, 255, b'z']));
        assert_eq!(
            r.rows[0][2],
            Value::Timestamp(Timestamp {
                unix_seconds: 1,
                picos: 500_000_000_000
            })
        );
        assert_eq!(
            r.rows[0][4],
            Value::Interval(Interval {
                months: 14,
                days: 3,
                picos: (4 * 3600 + 5 * 60 + 6) * 1_000_000_000_000 + 700_000_000_000
            })
        );
        let ts = rows("ARRAY<STRUCT<TIMESTAMP>>[{2000-01-01 05:30:00+05:30}]");
        assert_eq!(
            ts.rows[0][0],
            Value::Timestamp(Timestamp {
                unix_seconds: 946_684_800,
                picos: 0
            })
        );
    }

    #[test]
    fn errors_notes_and_dml() {
        assert_eq!(
            Expected::parse("ERROR: generic::out_of_range: Division by zero: 1 / 0").unwrap(),
            Expected::Error {
                code: Some("out_of_range".into()),
                message: "Division by zero: 1 / 0".into()
            }
        );
        let e = Expected::parse(
            "ARRAY<STRUCT<INT64>>[{1}]\n\nNOTE: Reference implementation reports non-determinism.",
        )
        .unwrap();
        assert!(matches!(
            e,
            Expected::Value {
                nondeterministic: true,
                ..
            }
        ));
        let dml = Expected::parse("STRUCT<\n  num_rows_modified INT64,\n  all_rows ARRAY<>\n>{\n  0,\n  ARRAY<STRUCT<k INT64>>[]\n}").unwrap();
        assert!(dml.rows().is_none());
    }

    #[test]
    fn unmodelled_types_are_raw() {
        let r = rows("ARRAY<STRUCT<JSON, PROTO<a.B>>>[{{\"a\": [1, 2]}, {x: 1 y: \"}\"}}]");
        assert_eq!(
            r.rows[0][0],
            Value::Raw {
                type_name: "JSON".into(),
                text: "{\"a\": [1, 2]}".into()
            }
        );
        assert_eq!(
            r.rows[0][1],
            Value::Raw {
                type_name: "PROTO".into(),
                text: "{x: 1 y: \"}\"}".into()
            }
        );
    }

    #[test]
    fn bad_values_are_errors_not_drops() {
        for text in [
            "ARRAY<STRUCT<INT64>>[{1.5}]",
            "ARRAY<STRUCT<INT32>>[{2147483648}]",
            "ARRAY<STRUCT<INT64, INT64>>[{1}]",
            "ARRAY<STRUCT<INT64>>[{1, 2}]",
            "ARRAY<STRUCT<DATE>>[{2001-02-29}]",
            "ARRAY<STRUCT<STRING>>[{\"\\xff\"}]",
            "ARRAY<STRUCT<STRING>>[{\"unterminated}]",
            "ARRAY<STRUCT<INT64>>[{1}",
            "ARRAY<STRUCT<INT64>>[{1}] trailing",
            "ARRAY<STRUCT<BOOL>>[{TRUE}]",
            "SELECT 1",
            "",
        ] {
            assert!(Expected::parse(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn decimals_normalise() {
        assert_eq!(Decimal::parse("-0.000").unwrap().to_string(), "0");
        assert_eq!(Decimal::parse("012.3400").unwrap().to_string(), "12.34");
        assert_eq!(Decimal::parse("-0.05").unwrap().to_string(), "-0.05");
        assert!(Decimal::parse("1e5").is_none());
        assert!(Decimal::parse(".").is_none());
    }
}

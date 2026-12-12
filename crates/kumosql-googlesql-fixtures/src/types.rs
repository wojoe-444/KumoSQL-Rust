//! Types as the compliance printer writes them in result headers.
//!
//! `ARRAY<STRUCT<a INT64, b STRING>>`; GoogleSQL's printer names FLOAT64 `DOUBLE` and FLOAT32
//! `FLOAT`; an array column's header is a bare `ARRAY<>` and each value then carries its own type
//! (`ARRAY<INT64>[1, 2]`). Field names are printed as they are, so they may hold spaces
//! (`STRUCT<GROUPING SETS INT64>`): the type is what ends a field and the name is the rest.

use std::fmt;

use serde::{Serialize, Serializer};

/// A scalar type name.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Scalar {
    Int32,
    Int64,
    Uint32,
    Uint64,
    Bool,
    /// 32-bit float (printed `FLOAT`).
    Float,
    /// 64-bit float (printed `DOUBLE`; BigQuery's FLOAT64).
    Double,
    Numeric,
    BigNumeric,
    String,
    Bytes,
    Date,
    Time,
    Datetime,
    Timestamp,
    Interval,
    Json,
    Geography,
    Uuid,
    /// Any other name, upper-cased (`TOKENLIST`, `GRAPH_ELEMENT`, ...): read as raw text.
    Other(std::string::String),
}

impl Scalar {
    fn from_name(name: &str) -> Scalar {
        match name.to_ascii_uppercase().as_str() {
            "INT32" => Scalar::Int32,
            "INT64" => Scalar::Int64,
            "UINT32" => Scalar::Uint32,
            "UINT64" => Scalar::Uint64,
            "BOOL" => Scalar::Bool,
            "FLOAT" => Scalar::Float,
            "DOUBLE" => Scalar::Double,
            "NUMERIC" => Scalar::Numeric,
            "BIGNUMERIC" => Scalar::BigNumeric,
            "STRING" => Scalar::String,
            "BYTES" => Scalar::Bytes,
            "DATE" => Scalar::Date,
            "TIME" => Scalar::Time,
            "DATETIME" => Scalar::Datetime,
            "TIMESTAMP" => Scalar::Timestamp,
            "INTERVAL" => Scalar::Interval,
            "JSON" => Scalar::Json,
            "GEOGRAPHY" => Scalar::Geography,
            "UUID" => Scalar::Uuid,
            other => Scalar::Other(other.to_string()),
        }
    }

    /// The name the compliance printer uses.
    pub fn printed_name(&self) -> &str {
        match self {
            Scalar::Int32 => "INT32",
            Scalar::Int64 => "INT64",
            Scalar::Uint32 => "UINT32",
            Scalar::Uint64 => "UINT64",
            Scalar::Bool => "BOOL",
            Scalar::Float => "FLOAT",
            Scalar::Double => "DOUBLE",
            Scalar::Numeric => "NUMERIC",
            Scalar::BigNumeric => "BIGNUMERIC",
            Scalar::String => "STRING",
            Scalar::Bytes => "BYTES",
            Scalar::Date => "DATE",
            Scalar::Time => "TIME",
            Scalar::Datetime => "DATETIME",
            Scalar::Timestamp => "TIMESTAMP",
            Scalar::Interval => "INTERVAL",
            Scalar::Json => "JSON",
            Scalar::Geography => "GEOGRAPHY",
            Scalar::Uuid => "UUID",
            Scalar::Other(name) => name,
        }
    }

    /// The BigQuery name, or `None` for a type BigQuery does not have.
    pub fn bigquery_name(&self) -> Option<&'static str> {
        Some(match self {
            Scalar::Int64 => "INT64",
            Scalar::Bool => "BOOL",
            Scalar::Double => "FLOAT64",
            Scalar::Numeric => "NUMERIC",
            Scalar::BigNumeric => "BIGNUMERIC",
            Scalar::String => "STRING",
            Scalar::Bytes => "BYTES",
            Scalar::Date => "DATE",
            Scalar::Time => "TIME",
            Scalar::Datetime => "DATETIME",
            Scalar::Timestamp => "TIMESTAMP",
            Scalar::Interval => "INTERVAL",
            Scalar::Json => "JSON",
            Scalar::Geography => "GEOGRAPHY",
            Scalar::Int32
            | Scalar::Uint32
            | Scalar::Uint64
            | Scalar::Float
            | Scalar::Uuid
            | Scalar::Other(_) => return None,
        })
    }
}

/// One STRUCT field.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct Field {
    /// `None` for an anonymous field (`STRUCT<INT64>`).
    pub name: Option<String>,
    #[serde(rename = "type")]
    pub ty: FixtureType,
}

/// A printed type.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum FixtureType {
    Scalar(Scalar),
    /// `None` is the printer's bare `ARRAY<>`: the element type is on each value.
    Array(Option<Box<FixtureType>>),
    Struct(Vec<Field>),
    /// `PROTO<...>`, `ENUM<...>`, `RANGE<...>`, `MAP<...>` and other parameterised types, kept as text.
    Parameterized {
        name: String,
        args: String,
    },
}

impl Serialize for FixtureType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl fmt::Display for FixtureType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FixtureType::Scalar(s) => f.write_str(s.printed_name()),
            FixtureType::Array(None) => f.write_str("ARRAY<>"),
            FixtureType::Array(Some(elem)) => write!(f, "ARRAY<{elem}>"),
            FixtureType::Struct(fields) => {
                f.write_str("STRUCT<")?;
                for (i, field) in fields.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    if let Some(name) = &field.name {
                        write!(f, "{name} ")?;
                    }
                    write!(f, "{}", field.ty)?;
                }
                f.write_str(">")
            }
            FixtureType::Parameterized { name, args } => write!(f, "{name}<{args}>"),
        }
    }
}

/// A type the reader could not parse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeError(pub String);

impl fmt::Display for TypeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FixtureType {
    /// Parses a complete printed type.
    pub fn parse(text: &str) -> Result<FixtureType, TypeError> {
        let mut parser = TypeParser { text, pos: 0 };
        let ty = parser.one()?;
        parser.skip_ws();
        if parser.pos != text.len() {
            return Err(TypeError(format!(
                "text after the type in {:?}",
                clip(text)
            )));
        }
        Ok(ty)
    }

    /// Whether the type, or a type inside it, is a bare `ARRAY<>`.
    pub fn has_placeholder(&self) -> bool {
        match self {
            FixtureType::Array(None) => true,
            FixtureType::Array(Some(elem)) => elem.has_placeholder(),
            FixtureType::Struct(fields) => fields.iter().any(|f| f.ty.has_placeholder()),
            _ => false,
        }
    }

    /// `self` with its `ARRAY<>` placeholders filled from `seen` (a type a value carried).
    pub fn merge(&self, seen: &FixtureType) -> FixtureType {
        match (self, seen) {
            (FixtureType::Array(None), FixtureType::Array(_)) => seen.clone(),
            (FixtureType::Array(Some(a)), FixtureType::Array(Some(b))) => {
                FixtureType::Array(Some(Box::new(a.merge(b))))
            }
            (FixtureType::Struct(a), FixtureType::Struct(b)) if a.len() == b.len() => {
                FixtureType::Struct(
                    a.iter()
                        .zip(b)
                        .map(|(x, y)| Field {
                            name: x.name.clone(),
                            ty: x.ty.merge(&y.ty),
                        })
                        .collect(),
                )
            }
            _ => self.clone(),
        }
    }

    /// Every type name used, upper-case, recursively (`ARRAY`, `STRUCT`, `INT64`, `PROTO`, ...).
    pub fn names(&self, out: &mut std::collections::BTreeSet<String>) {
        match self {
            FixtureType::Scalar(s) => {
                out.insert(s.printed_name().to_string());
            }
            FixtureType::Array(elem) => {
                out.insert("ARRAY".into());
                if let Some(elem) = elem {
                    elem.names(out);
                }
            }
            FixtureType::Struct(fields) => {
                out.insert("STRUCT".into());
                for field in fields {
                    field.ty.names(out);
                }
            }
            FixtureType::Parameterized { name, .. } => {
                out.insert(name.clone());
            }
        }
    }

    /// The type names inside that BigQuery lacks (`INT32`, `FLOAT`, `PROTO`, `MAP`, ...).
    pub fn non_bigquery_names(&self) -> Vec<String> {
        let mut out = Vec::new();
        self.collect_non_bigquery(&mut out);
        out.sort();
        out.dedup();
        out
    }

    fn collect_non_bigquery(&self, out: &mut Vec<String>) {
        match self {
            FixtureType::Scalar(s) => {
                if s.bigquery_name().is_none() {
                    out.push(s.printed_name().to_string());
                }
            }
            FixtureType::Array(Some(elem)) => elem.collect_non_bigquery(out),
            FixtureType::Array(None) => {}
            FixtureType::Struct(fields) => {
                fields.iter().for_each(|f| f.ty.collect_non_bigquery(out))
            }
            FixtureType::Parameterized { name, .. } => {
                if name != "RANGE" {
                    out.push(name.clone());
                }
            }
        }
    }

    /// The type in BigQuery spelling (`FLOAT64` for `DOUBLE`), or `None` when BigQuery lacks a part
    /// of it or a placeholder is unresolved.
    pub fn to_bigquery(&self) -> Option<String> {
        match self {
            FixtureType::Scalar(s) => s.bigquery_name().map(str::to_string),
            FixtureType::Array(Some(elem)) => Some(format!("ARRAY<{}>", elem.to_bigquery()?)),
            FixtureType::Array(None) => None,
            FixtureType::Struct(fields) => {
                let mut parts = Vec::with_capacity(fields.len());
                for field in fields {
                    let ty = field.ty.to_bigquery()?;
                    parts.push(match &field.name {
                        Some(name) => format!("{name} {ty}"),
                        None => ty,
                    });
                }
                Some(format!("STRUCT<{}>", parts.join(", ")))
            }
            FixtureType::Parameterized { name, args } if name == "RANGE" => {
                let inner = FixtureType::parse(args).ok()?.to_bigquery()?;
                Some(format!("RANGE<{inner}>"))
            }
            FixtureType::Parameterized { .. } => None,
        }
    }
}

pub(crate) fn clip(text: &str) -> String {
    let mut end = text.len().min(80);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

pub(crate) struct TypeParser<'a> {
    pub text: &'a str,
    pub pos: usize,
}

impl TypeParser<'_> {
    pub fn skip_ws(&mut self) {
        while self.pos < self.text.len() && self.text.as_bytes()[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn fail<T>(&self, message: &str) -> Result<T, TypeError> {
        Err(TypeError(format!(
            "{message} at {} in {:?}",
            self.pos,
            clip(self.text)
        )))
    }

    fn word(&mut self) -> &str {
        self.skip_ws();
        let start = self.pos;
        let bytes = self.text.as_bytes();
        while self.pos < bytes.len()
            && (bytes[self.pos].is_ascii_alphanumeric() || b"_.$".contains(&bytes[self.pos]))
        {
            self.pos += 1;
        }
        &self.text[start..self.pos]
    }

    /// The `<...>` text starting at `pos` (which is the `<`), balanced.
    fn balanced(&mut self) -> Result<String, TypeError> {
        let start = self.pos;
        let mut depth = 0;
        let bytes = self.text.as_bytes();
        while self.pos < bytes.len() {
            match bytes[self.pos] {
                b'<' => depth += 1,
                b'>' => depth -= 1,
                _ => {}
            }
            self.pos += 1;
            if depth == 0 {
                return Ok(self.text[start + 1..self.pos - 1].to_string());
            }
        }
        self.fail("unbalanced <>")
    }

    /// Where the STRUCT field starting at `start` ends: a top-level `,` or the closing `>`.
    fn field_end(&self, start: usize) -> Result<usize, TypeError> {
        let mut depth = 0;
        for (offset, byte) in self.text.as_bytes()[start..].iter().enumerate() {
            match byte {
                b'<' => depth += 1,
                b'>' if depth == 0 => return Ok(start + offset),
                b'>' => depth -= 1,
                b',' if depth == 0 => return Ok(start + offset),
                _ => {}
            }
        }
        self.fail("unterminated STRUCT")
    }

    pub fn one(&mut self) -> Result<FixtureType, TypeError> {
        let name = self.word().to_string();
        if name.is_empty() {
            return self.fail("a type name expected");
        }
        let upper = name.to_ascii_uppercase();
        self.skip_ws();
        let has_args = self.text.as_bytes().get(self.pos) == Some(&b'<');
        if upper == "ARRAY" && has_args {
            self.pos += 1;
            self.skip_ws();
            if self.text.as_bytes().get(self.pos) == Some(&b'>') {
                self.pos += 1;
                return Ok(FixtureType::Array(None));
            }
            let elem = self.one()?;
            self.skip_ws();
            if self.text.as_bytes().get(self.pos) != Some(&b'>') {
                return self.fail("'>' expected");
            }
            self.pos += 1;
            return Ok(FixtureType::Array(Some(Box::new(elem))));
        }
        if upper == "STRUCT" && has_args {
            self.pos += 1;
            let mut fields = Vec::new();
            loop {
                self.skip_ws();
                match self.text.as_bytes().get(self.pos) {
                    None => return self.fail("unterminated STRUCT"),
                    Some(b'>') => {
                        self.pos += 1;
                        break;
                    }
                    _ => {}
                }
                let end = self.field_end(self.pos)?;
                fields.push(split_field(&self.text[self.pos..end])?);
                self.pos = end;
                self.skip_ws();
                if self.text.as_bytes().get(self.pos) == Some(&b',') {
                    self.pos += 1;
                }
            }
            return Ok(FixtureType::Struct(fields));
        }
        if has_args {
            let args = self.balanced()?;
            return Ok(FixtureType::Parameterized { name: upper, args });
        }
        Ok(FixtureType::Scalar(Scalar::from_name(&upper)))
    }
}

/// `name type` or `type`.
fn split_field(chunk: &str) -> Result<Field, TypeError> {
    let chunk = chunk.trim();
    if chunk.is_empty() {
        return Err(TypeError("an empty STRUCT field".into()));
    }
    let bytes = chunk.as_bytes();
    let mut start;
    if chunk.ends_with('>') {
        let mut depth = 0;
        start = None;
        for i in (0..bytes.len()).rev() {
            match bytes[i] {
                b'>' => depth += 1,
                b'<' => {
                    depth -= 1;
                    if depth == 0 {
                        start = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }
        let mut s =
            start.ok_or_else(|| TypeError(format!("unbalanced <> in field {:?}", clip(chunk))))?;
        while s > 0 && bytes[s - 1].is_ascii_whitespace() {
            s -= 1;
        }
        while s > 0 && (bytes[s - 1].is_ascii_alphanumeric() || b"_.$".contains(&bytes[s - 1])) {
            s -= 1;
        }
        start = Some(s);
    } else {
        start = Some(
            chunk
                .rfind(|c: char| c.is_whitespace())
                .map_or(0, |i| i + 1),
        );
    }
    let start = start.unwrap_or(0);
    let name = chunk[..start].trim();
    let ty = FixtureType::parse(&chunk[start..])?;
    Ok(Field {
        name: (!name.is_empty()).then(|| name.to_string()),
        ty,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_headers_round_trip() {
        for text in [
            "ARRAY<STRUCT<a INT64, b STRING>>",
            "ARRAY<STRUCT<ARRAY<>>>",
            "STRUCT<num_rows_modified INT64, all_rows ARRAY<>>",
            "ARRAY<STRUCT<GROUPING SETS INT64, x STRUCT<y DOUBLE, ARRAY<FLOAT>>>>",
            "ARRAY<STRUCT<p PROTO<googlesql_test.KitchenSinkPB>, r RANGE<DATE>>>",
            "STRUCT<>",
        ] {
            assert_eq!(FixtureType::parse(text).unwrap().to_string(), text);
        }
    }

    #[test]
    fn multiline_header() {
        let ty =
            FixtureType::parse("ARRAY<STRUCT<\n  row_id INT64,\n  float_val FLOAT\n>>").unwrap();
        assert_eq!(
            ty.to_string(),
            "ARRAY<STRUCT<row_id INT64, float_val FLOAT>>"
        );
        assert_eq!(ty.non_bigquery_names(), vec!["FLOAT".to_string()]);
        assert_eq!(ty.to_bigquery(), None);
    }

    #[test]
    fn bigquery_spelling_and_placeholders() {
        let ty = FixtureType::parse("ARRAY<STRUCT<a DOUBLE, ARRAY<>>>").unwrap();
        assert!(ty.has_placeholder());
        assert_eq!(ty.to_bigquery(), None);
        let seen = FixtureType::parse("ARRAY<STRUCT<a DOUBLE, ARRAY<INT64>>>").unwrap();
        let merged = ty.merge(&seen);
        assert_eq!(
            merged.to_bigquery().unwrap(),
            "ARRAY<STRUCT<a FLOAT64, ARRAY<INT64>>>"
        );
    }

    #[test]
    fn malformed_types_are_errors() {
        for text in [
            "",
            "ARRAY<INT64",
            "STRUCT<a INT64",
            "ARRAY<INT64> x",
            "STRUCT<a INT64,, b INT64>",
        ] {
            assert!(FixtureType::parse(text).is_err(), "{text:?}");
        }
    }
}

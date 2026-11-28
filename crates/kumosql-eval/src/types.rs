//! GoogleSQL types as the evaluator sees them, and the coercion rules between them.
//!
//! Every expression gets one static type when the query is analysed, as in BigQuery. `GEOGRAPHY`, `RANGE` and the
//! GoogleSQL-only types (`INT32`, `UINT64`, `FLOAT`...) are [`EvalType::Other`]: tables may hold them, but any
//! expression reading one is unsupported. Numbers widen along INT64, NUMERIC, BIGNUMERIC, FLOAT64.

use std::fmt;

use kumosql_sql::{DataType, StructField};
use serde::{Deserialize, Serialize};

use crate::error::{anal, unsup, EvalFailure};

type R<T> = Result<T, EvalFailure>;

/// A GoogleSQL type.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EvalType {
    Int64,
    Numeric,
    BigNumeric,
    Float64,
    Bool,
    String,
    Bytes,
    Date,
    Datetime,
    Time,
    Timestamp,
    Interval,
    Json,
    Array(Box<EvalType>),
    Struct(Vec<(Option<String>, EvalType)>),
    /// A type the evaluator does not compute with (`GEOGRAPHY`, `RANGE<...>`, `INT32`...).
    Other(String),
}

impl fmt::Display for EvalType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EvalType::Int64 => f.write_str("INT64"),
            EvalType::Numeric => f.write_str("NUMERIC"),
            EvalType::BigNumeric => f.write_str("BIGNUMERIC"),
            EvalType::Float64 => f.write_str("FLOAT64"),
            EvalType::Bool => f.write_str("BOOL"),
            EvalType::String => f.write_str("STRING"),
            EvalType::Bytes => f.write_str("BYTES"),
            EvalType::Date => f.write_str("DATE"),
            EvalType::Datetime => f.write_str("DATETIME"),
            EvalType::Time => f.write_str("TIME"),
            EvalType::Timestamp => f.write_str("TIMESTAMP"),
            EvalType::Interval => f.write_str("INTERVAL"),
            EvalType::Json => f.write_str("JSON"),
            EvalType::Array(e) => write!(f, "ARRAY<{e}>"),
            EvalType::Struct(fields) => {
                f.write_str("STRUCT<")?;
                for (i, (n, t)) in fields.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    match n {
                        Some(n) => write!(f, "{n} {t}")?,
                        None => write!(f, "{t}")?,
                    }
                }
                f.write_str(">")
            }
            EvalType::Other(label) => f.write_str(label),
        }
    }
}

impl EvalType {
    pub fn array(elem: EvalType) -> EvalType {
        EvalType::Array(Box::new(elem))
    }

    pub fn struct_of(fields: Vec<(Option<String>, EvalType)>) -> EvalType {
        EvalType::Struct(fields)
    }

    /// INT64, NUMERIC or FLOAT64: the number types every numeric function here computes with. BIGNUMERIC is a number
    /// too ([`EvalType::is_number`]) but only the operations that implement it accept it.
    pub fn is_numeric(&self) -> bool {
        matches!(
            self,
            EvalType::Int64 | EvalType::Numeric | EvalType::Float64
        )
    }

    /// Any number type, BIGNUMERIC included.
    pub fn is_number(&self) -> bool {
        self.is_numeric() || *self == EvalType::BigNumeric
    }

    /// The type or one inside it is BIGNUMERIC.
    pub fn has_bignumeric(&self) -> bool {
        match self {
            EvalType::BigNumeric => true,
            EvalType::Array(e) => e.has_bignumeric(),
            EvalType::Struct(f) => f.iter().any(|(_, t)| t.has_bignumeric()),
            _ => false,
        }
    }

    pub fn is_array(&self) -> bool {
        matches!(self, EvalType::Array(_))
    }

    pub fn is_struct(&self) -> bool {
        matches!(self, EvalType::Struct(_))
    }

    pub fn is_temporal(&self) -> bool {
        matches!(
            self,
            EvalType::Date | EvalType::Datetime | EvalType::Time | EvalType::Timestamp
        )
    }

    /// The element type of an array.
    pub fn elem(&self) -> Option<&EvalType> {
        match self {
            EvalType::Array(e) => Some(e),
            _ => None,
        }
    }

    pub fn fields(&self) -> &[(Option<String>, EvalType)] {
        match self {
            EvalType::Struct(f) => f,
            _ => &[],
        }
    }

    /// A type the evaluator does not compute with, anywhere inside.
    pub fn foreign(&self) -> bool {
        match self {
            EvalType::Other(_) => true,
            EvalType::Array(e) => e.foreign(),
            EvalType::Struct(f) => f.iter().any(|(_, t)| t.foreign()),
            _ => false,
        }
    }

    /// An array of arrays anywhere inside (BigQuery has none).
    pub fn nested_array(&self) -> bool {
        match self {
            EvalType::Array(e) => e.is_array() || e.nested_array(),
            EvalType::Struct(f) => f.iter().any(|(_, t)| t.nested_array()),
            _ => false,
        }
    }

    /// The position of field `name` (case-insensitive); an ambiguous name is an analysis error.
    pub fn field_index(&self, name: &str) -> R<Option<usize>> {
        let hits: Vec<usize> = self
            .fields()
            .iter()
            .enumerate()
            .filter(|(_, (n, _))| n.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(name)))
            .map(|(i, _)| i)
            .collect();
        if hits.len() > 1 {
            return Err(anal(format!("Struct field name {name} is ambiguous")));
        }
        Ok(hits.first().copied())
    }

    /// Whether `<`, `ORDER BY`, `MIN`/`MAX` accept the type.
    pub fn comparable(&self) -> bool {
        !matches!(
            self,
            EvalType::Array(_) | EvalType::Struct(_) | EvalType::Json | EvalType::Other(_)
        )
    }

    /// Whether `=` accepts the type (structs compare field by field, never arrays or JSON).
    pub fn equatable(&self) -> bool {
        match self {
            EvalType::Struct(f) => f.iter().all(|(_, t)| t.equatable()),
            other => other.comparable(),
        }
    }

    /// `GROUP BY`, `DISTINCT` and set operations.
    pub fn groupable(&self) -> bool {
        match self {
            EvalType::Array(e) => e.groupable(),
            EvalType::Struct(f) => f.iter().all(|(_, t)| t.groupable()),
            EvalType::Json | EvalType::Other(_) => false,
            _ => true,
        }
    }

    pub fn numeric_rank(&self) -> i32 {
        match self {
            EvalType::Int64 => 0,
            EvalType::Numeric => 1,
            EvalType::BigNumeric => 2,
            EvalType::Float64 => 3,
            _ => -1,
        }
    }

    /// The evaluator's type for a parsed data type (`NUMERIC(10, 2)`, `STRING(3)` and other parameterized types are
    /// unsupported: they round or check lengths).
    pub fn from_data_type(dt: &DataType) -> R<EvalType> {
        Ok(match dt {
            DataType::Int64 => EvalType::Int64,
            DataType::Float64 => EvalType::Float64,
            DataType::Numeric(None) => EvalType::Numeric,
            DataType::Numeric(Some(_)) => return Err(unsup("parameterized NUMERIC type")),
            DataType::BigNumeric(None) => EvalType::BigNumeric,
            DataType::BigNumeric(Some(_)) => return Err(unsup("parameterized BIGNUMERIC type")),
            DataType::Bool => EvalType::Bool,
            DataType::String(None) => EvalType::String,
            DataType::String(Some(_)) => return Err(unsup("parameterized STRING type")),
            DataType::Bytes(None) => EvalType::Bytes,
            DataType::Bytes(Some(_)) => return Err(unsup("parameterized BYTES type")),
            DataType::Date => EvalType::Date,
            DataType::Datetime => EvalType::Datetime,
            DataType::Time => EvalType::Time,
            DataType::Timestamp => EvalType::Timestamp,
            DataType::Interval => EvalType::Interval,
            DataType::Json => EvalType::Json,
            DataType::Geography => return Err(unsup("GEOGRAPHY")),
            DataType::Array(e) => EvalType::array(EvalType::from_data_type(e)?),
            DataType::Struct(fields) => EvalType::Struct(struct_fields(fields)?),
            DataType::Range(_) => return Err(unsup("RANGE type")),
            DataType::Other(name) => return Err(unsup(format!("type {name}"))),
        })
    }

    /// A type written in GoogleSQL (`INT64`, `ARRAY<STRUCT<a INT64, STRING>>`); unknown names become
    /// [`EvalType::Other`].
    pub fn parse(text: &str) -> Option<EvalType> {
        let mut p = TypeText {
            s: text.trim().as_bytes(),
            pos: 0,
        };
        let t = p.one()?;
        p.skip();
        if p.pos != p.s.len() {
            return None;
        }
        Some(t)
    }
}

fn struct_fields(fields: &[StructField]) -> R<Vec<(Option<String>, EvalType)>> {
    fields
        .iter()
        .map(|f| {
            if f.not_null || !f.options.is_empty() {
                return Err(unsup("STRUCT field with NOT NULL or OPTIONS"));
            }
            Ok((
                f.name.as_ref().map(|n| n.value.clone()),
                EvalType::from_data_type(&f.data_type)?,
            ))
        })
        .collect()
}

struct TypeText<'a> {
    s: &'a [u8],
    pos: usize,
}

impl TypeText<'_> {
    fn skip(&mut self) {
        while self.pos < self.s.len() && self.s[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn word(&mut self) -> String {
        self.skip();
        let start = self.pos;
        while self.pos < self.s.len()
            && (self.s[self.pos].is_ascii_alphanumeric() || self.s[self.pos] == b'_')
        {
            self.pos += 1;
        }
        String::from_utf8_lossy(&self.s[start..self.pos]).into_owned()
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.pos).copied()
    }

    fn one(&mut self) -> Option<EvalType> {
        let name = self.word().to_ascii_uppercase();
        self.skip();
        if (name == "ARRAY" || name == "STRUCT") && self.peek() == Some(b'<') {
            self.pos += 1;
            if name == "ARRAY" {
                let elem = self.one()?;
                self.skip();
                if self.peek() != Some(b'>') {
                    return None;
                }
                self.pos += 1;
                return Some(EvalType::array(elem));
            }
            let mut fields = Vec::new();
            loop {
                self.skip();
                if self.peek() == Some(b'>') {
                    self.pos += 1;
                    break;
                }
                let save = self.pos;
                let first = self.word();
                self.skip();
                let next_alpha = self.peek().is_some_and(|c| c.is_ascii_alphabetic());
                if !first.is_empty() && next_alpha {
                    fields.push((Some(first), self.one()?));
                } else {
                    self.pos = save;
                    fields.push((None, self.one()?));
                }
                self.skip();
                if self.peek() == Some(b',') {
                    self.pos += 1;
                }
            }
            return Some(EvalType::Struct(fields));
        }
        Some(match name.as_str() {
            "INT64" | "INT" | "INTEGER" | "BIGINT" | "SMALLINT" | "TINYINT" | "BYTEINT" => {
                EvalType::Int64
            }
            "FLOAT64" | "DOUBLE" => EvalType::Float64,
            "NUMERIC" | "DECIMAL" => EvalType::Numeric,
            "BIGNUMERIC" | "BIGDECIMAL" => EvalType::BigNumeric,
            "BOOL" | "BOOLEAN" => EvalType::Bool,
            "STRING" => EvalType::String,
            "BYTES" => EvalType::Bytes,
            "DATE" => EvalType::Date,
            "DATETIME" => EvalType::Datetime,
            "TIME" => EvalType::Time,
            "TIMESTAMP" => EvalType::Timestamp,
            "INTERVAL" => EvalType::Interval,
            "JSON" => EvalType::Json,
            "" => return None,
            other => EvalType::Other(other.to_string()),
        })
    }
}

/// What coercion may use of an expression besides its type: the NULL literal takes any type, a literal coerces more
/// freely (a string literal becomes a date), and a STRUCT constructor carries the info of each field.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Info {
    Plain,
    Null,
    Literal,
    Struct(Vec<Info>),
}

/// Coercion of a non-literal value: widening numbers and DATE to DATETIME, field by field through structs and arrays.
pub(crate) fn implicitly_coercible(source: &EvalType, target: &EvalType) -> bool {
    if source == target {
        return true;
    }
    if source.is_number() && target.is_number() {
        return source.numeric_rank() <= target.numeric_rank();
    }
    if *source == EvalType::Date && *target == EvalType::Datetime {
        return true;
    }
    match (source, target) {
        (EvalType::Struct(a), EvalType::Struct(b)) if a.len() == b.len() => a
            .iter()
            .zip(b)
            .all(|((_, s), (_, t))| implicitly_coercible(s, t)),
        (EvalType::Array(a), EvalType::Array(b)) => implicitly_coercible(a, b),
        _ => false,
    }
}

/// Like [`implicitly_coercible`] for a value with literal info.
pub(crate) fn coercible_with_info(source: &EvalType, target: &EvalType, info: &Info) -> bool {
    match info {
        Info::Null => true,
        Info::Struct(infos) => match (source, target) {
            (EvalType::Struct(a), EvalType::Struct(b))
                if a.len() == b.len() && infos.len() == a.len() =>
            {
                a.iter()
                    .zip(b)
                    .zip(infos)
                    .all(|(((_, s), (_, t)), i)| coercible_with_info(s, t, i))
            }
            _ => implicitly_coercible(source, target),
        },
        Info::Literal if *source == EvalType::String && target.is_temporal() => true,
        _ => implicitly_coercible(source, target),
    }
}

/// The common supertype of `(type, info)` pairs: NULL literals take any type, string literals may become a date or
/// time type, numbers widen along INT64, NUMERIC, FLOAT64.
pub(crate) fn supertype(types: &[(EvalType, Info)]) -> R<EvalType> {
    let typed: Vec<&(EvalType, Info)> = types.iter().filter(|(_, k)| *k != Info::Null).collect();
    if typed.is_empty() {
        return Ok(EvalType::Int64);
    }
    let candidates: Vec<&EvalType> = typed.iter().map(|(t, _)| t).collect();
    let first = candidates[0];
    if candidates.iter().all(|t| *t == first) {
        return Ok(first.clone());
    }
    let non_literal: Vec<&EvalType> = typed
        .iter()
        .filter(|(_, k)| *k != Info::Literal)
        .map(|(t, _)| t)
        .collect();
    if candidates.iter().all(|t| t.is_number()) {
        if let Some(best) = non_literal.iter().max_by_key(|t| t.numeric_rank()) {
            let best = (*best).clone();
            let ok = typed.iter().all(|(t, k)| {
                *k != Info::Literal
                    || *t == EvalType::Int64
                    || t.numeric_rank() <= best.numeric_rank()
                    || (*t == EvalType::Float64
                        && matches!(best, EvalType::Numeric | EvalType::BigNumeric))
            });
            if ok {
                return Ok(best);
            }
        }
        return Ok((*candidates.iter().max_by_key(|t| t.numeric_rank()).unwrap()).clone());
    }
    let all_temporal_or_string = candidates
        .iter()
        .all(|t| t.is_temporal() || **t == EvalType::String);
    if all_temporal_or_string {
        let strings_literal = typed
            .iter()
            .filter(|(t, _)| *t == EvalType::String)
            .all(|(_, k)| *k == Info::Literal);
        let mut others: Vec<&EvalType> = candidates
            .iter()
            .copied()
            .filter(|t| **t != EvalType::String)
            .collect();
        others.dedup();
        let other_kinds: std::collections::BTreeSet<String> =
            others.iter().map(|t| t.to_string()).collect();
        let has_string = candidates.iter().any(|t| **t == EvalType::String);
        if strings_literal && other_kinds.len() == 1 {
            return Ok(others[0].clone());
        }
        let date_datetime: std::collections::BTreeSet<String> =
            ["DATE".to_string(), "DATETIME".to_string()]
                .into_iter()
                .collect();
        if strings_literal && other_kinds == date_datetime {
            return Ok(EvalType::Datetime);
        }
        if !has_string && other_kinds == date_datetime {
            return Ok(EvalType::Datetime);
        }
    }
    if candidates.iter().all(|t| t.is_struct()) {
        let n = first.fields().len();
        if candidates.iter().all(|t| t.fields().len() == n) {
            let mut fields = Vec::new();
            for i in 0..n {
                let members: Vec<(EvalType, Info)> = typed
                    .iter()
                    .map(|(t, k)| {
                        let sub = match k {
                            Info::Struct(infos) => infos.get(i).cloned().unwrap_or(Info::Plain),
                            _ => Info::Plain,
                        };
                        (t.fields()[i].1.clone(), sub)
                    })
                    .collect();
                fields.push((first.fields()[i].0.clone(), supertype(&members)?));
            }
            let result = EvalType::Struct(fields);
            if typed
                .iter()
                .all(|(t, k)| coercible_with_info(t, &result, k))
            {
                return Ok(result);
            }
        }
    }
    if candidates.iter().all(|t| t.is_array()) {
        let real: Vec<&EvalType> = typed
            .iter()
            .filter(|(_, k)| *k != Info::Literal)
            .map(|(t, _)| t)
            .collect();
        let real = if real.is_empty() {
            candidates.clone()
        } else {
            real
        };
        let elems: Vec<(EvalType, Info)> = real
            .iter()
            .map(|t| (t.elem().unwrap().clone(), Info::Plain))
            .collect();
        let result = EvalType::array(supertype(&elems)?);
        if typed
            .iter()
            .all(|(t, k)| implicitly_coercible(t, &result) || *k == Info::Literal)
        {
            return Ok(result);
        }
    }
    if let Some(target) = non_literal.first() {
        if candidates.iter().all(|t| implicitly_coercible(t, target)) {
            return Ok((*target).clone());
        }
    }
    Err(anal(format!(
        "No common supertype for {}",
        candidates
            .iter()
            .map(|t| t.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    )))
}

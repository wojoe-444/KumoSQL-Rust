//! Values, rows, three-valued truth and errors of the reference semantics.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::ident::{quote, Column, Relation};

/// A scalar SQL value: a literal in a predicate, or a cell in a row.
///
/// The model covers the types whose SQL comparison is unambiguous and total: `BOOL`, `INT64`
/// and `STRING`, plus `NULL`. Floating point, dates, timestamps, numerics and structured values
/// are unsupported; express facts that need them as [`CustomFact`](crate::CustomFact)s.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum Value {
    /// SQL `NULL`.
    Null,
    /// `BOOL`; `FALSE < TRUE`.
    Bool(bool),
    /// `INT64`.
    Int(i64),
    /// `STRING`, ordered by UTF-8 bytes (the same order as Rust's `str`).
    Str(String),
}

impl Value {
    /// True for `NULL`.
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub(crate) fn type_name(&self) -> &'static str {
        match self {
            Value::Null => "NULL",
            Value::Bool(_) => "BOOL",
            Value::Int(_) => "INT64",
            Value::Str(_) => "STRING",
        }
    }

    pub(crate) fn canonical(&self) -> String {
        match self {
            Value::Null => "null".to_owned(),
            Value::Bool(b) => format!("bool:{b}"),
            Value::Int(i) => format!("int:{i}"),
            Value::Str(s) => format!("str:{}", quote(s)),
        }
    }

    /// SQL ordering of two non-NULL values of one type.
    pub(crate) fn sql_cmp(&self, other: &Value) -> Result<Ordering, EvalError> {
        match (self, other) {
            (Value::Bool(a), Value::Bool(b)) => Ok(a.cmp(b)),
            (Value::Int(a), Value::Int(b)) => Ok(a.cmp(b)),
            (Value::Str(a), Value::Str(b)) => Ok(a.cmp(b)),
            (a, b) => Err(EvalError::TypeMismatch {
                left: a.type_name(),
                right: b.type_name(),
            }),
        }
    }
}

impl From<bool> for Value {
    fn from(v: bool) -> Self {
        Value::Bool(v)
    }
}
impl From<i64> for Value {
    fn from(v: i64) -> Self {
        Value::Int(v)
    }
}
impl From<i32> for Value {
    fn from(v: i32) -> Self {
        Value::Int(v.into())
    }
}
impl From<&str> for Value {
    fn from(v: &str) -> Self {
        Value::Str(v.to_owned())
    }
}
impl From<String> for Value {
    fn from(v: String) -> Self {
        Value::Str(v)
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => f.write_str("NULL"),
            Value::Bool(true) => f.write_str("TRUE"),
            Value::Bool(false) => f.write_str("FALSE"),
            Value::Int(i) => write!(f, "{i}"),
            Value::Str(s) => write!(f, "'{}'", s.replace('\\', "\\\\").replace('\'', "\\'")),
        }
    }
}

/// One row: a value for each named column.
pub type Row = BTreeMap<Column, Value>;

/// SQL three-valued (Kleene) truth.
///
/// A `WHERE` clause keeps a row only when its predicate is [`Truth::True`]; `FALSE` and
/// `UNKNOWN` both drop it. A Dataform `rowConditions` assertion reports a row only when the
/// condition is [`Truth::False`] (see [`UnknownHandling`](crate::UnknownHandling)).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Truth {
    /// `TRUE`.
    True,
    /// `FALSE`.
    False,
    /// `UNKNOWN`, the result of most comparisons with `NULL`.
    Unknown,
}

impl Truth {
    /// Kleene conjunction: `FALSE` dominates, then `UNKNOWN`.
    pub fn and(self, other: Truth) -> Truth {
        match (self, other) {
            (Truth::False, _) | (_, Truth::False) => Truth::False,
            (Truth::True, Truth::True) => Truth::True,
            _ => Truth::Unknown,
        }
    }

    /// Kleene disjunction: `TRUE` dominates, then `UNKNOWN`.
    pub fn or(self, other: Truth) -> Truth {
        match (self, other) {
            (Truth::True, _) | (_, Truth::True) => Truth::True,
            (Truth::False, Truth::False) => Truth::False,
            _ => Truth::Unknown,
        }
    }

    /// Kleene negation: `NOT UNKNOWN` is `UNKNOWN`.
    pub fn negate(self) -> Truth {
        match self {
            Truth::True => Truth::False,
            Truth::False => Truth::True,
            Truth::Unknown => Truth::Unknown,
        }
    }

    /// True only for [`Truth::True`]: the `WHERE` filter rule.
    pub fn is_true(self) -> bool {
        self == Truth::True
    }
}

impl From<bool> for Truth {
    fn from(b: bool) -> Self {
        if b {
            Truth::True
        } else {
            Truth::False
        }
    }
}

/// Why the reference semantics could not give an answer. Messages carry names and types only,
/// never row values.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum EvalError {
    /// A row has no value for a column the fact or predicate mentions.
    #[error("row has no column `{0}`")]
    MissingColumn(Column),
    /// Two non-NULL operands of a comparison have different types.
    #[error("cannot compare {left} with {right}")]
    TypeMismatch {
        /// Type of the left operand.
        left: &'static str,
        /// Type of the right operand.
        right: &'static str,
    },
    /// An `INT64` addition or subtraction overflowed (BigQuery fails the query).
    #[error("INT64 arithmetic overflowed")]
    Overflow,
    /// The instance has no rows for a relation the fact mentions.
    #[error("instance has no relation `{0}`")]
    UnknownRelation(Relation),
    /// The fact kind has no reference semantics here (a [`CustomFact`](crate::CustomFact)).
    #[error("fact kind `{0}` has no reference semantics")]
    UnsupportedKind(String),
}

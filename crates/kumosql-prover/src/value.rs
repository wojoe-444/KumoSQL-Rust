//! Concrete SQL values: what counterexample databases, synthetic datasets and the bounded
//! evaluator hold.

use rust_decimal::Decimal;
use serde::{Serialize, Serializer};
use std::cmp::Ordering;
use std::fmt;

/// One BigQuery value of the subset the prover generates and evaluates.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Numeric(Decimal),
    Str(String),
    /// Days since 1970-01-01.
    Date(i32),
    /// Ordered scalar elements, including NULLs in intermediate arrays.
    Array(Vec<Value>),
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    /// The BigQuery type name of a non-NULL value.
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Null => "NULL",
            Value::Bool(_) => "BOOL",
            Value::Int(_) => "INT64",
            Value::Float(_) => "FLOAT64",
            Value::Numeric(_) => "NUMERIC",
            Value::Str(_) => "STRING",
            Value::Date(_) => "DATE",
            Value::Array(_) => "ARRAY",
        }
    }

    /// The value as a number, for numeric comparison and arithmetic.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Int(i) => Some(*i as f64),
            Value::Float(f) => Some(*f),
            Value::Numeric(d) => d.to_string().parse().ok(),
            _ => None,
        }
    }

    pub fn is_numeric(&self) -> bool {
        matches!(self, Value::Int(_) | Value::Float(_) | Value::Numeric(_))
    }

    /// SQL comparison of two non-NULL values; `None` when they are not comparable.
    pub fn sql_cmp(&self, other: &Value) -> Option<Ordering> {
        match (self, other) {
            (Value::Int(a), Value::Int(b)) => Some(a.cmp(b)),
            (Value::Numeric(a), Value::Numeric(b)) => Some(a.cmp(b)),
            (Value::Int(a), Value::Numeric(b)) => Some(Decimal::from(*a).cmp(b)),
            (Value::Numeric(a), Value::Int(b)) => Some(a.cmp(&Decimal::from(*b))),
            (a, b) if a.is_numeric() && b.is_numeric() => {
                let (x, y) = (a.as_f64()?, b.as_f64()?);
                x.partial_cmp(&y)
            }
            (Value::Str(a), Value::Str(b)) => Some(a.cmp(b)),
            (Value::Bool(a), Value::Bool(b)) => Some(a.cmp(b)),
            (Value::Date(a), Value::Date(b)) => Some(a.cmp(b)),
            _ => None,
        }
    }

    /// A key that groups values the way `GROUP BY`, `DISTINCT` and bag comparison do: numbers by
    /// value (an INT64 1 and a FLOAT64 1.0 are the same key), floats to 12 significant digits.
    pub fn group_key(&self) -> String {
        match self {
            Value::Null => "N".to_string(),
            Value::Bool(b) => format!("B{b}"),
            Value::Int(i) => format!("#{i}"),
            Value::Numeric(d) => {
                let n = d.normalize();
                if n.fract().is_zero() {
                    format!("#{}", n.trunc())
                } else {
                    format!("#{n}")
                }
            }
            Value::Float(f) => {
                if f.is_nan() {
                    "#nan".to_string()
                } else if f.fract() == 0.0 && f.abs() < 9.0e15 {
                    format!("#{}", *f as i64)
                } else {
                    format!("#{:.11e}", f)
                }
            }
            Value::Str(s) => format!("S{s:?}"),
            Value::Date(d) => format!("D{d}"),
            Value::Array(a) => format!("A{:?}", a.iter().map(Value::group_key).collect::<Vec<_>>()),
        }
    }

    /// The value as a SQL literal.
    pub fn to_sql(&self) -> String {
        match self {
            Value::Null => "NULL".to_string(),
            Value::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_string(),
            Value::Int(i) => i.to_string(),
            Value::Float(f) => {
                if f.is_nan() {
                    "CAST('NaN' AS FLOAT64)".to_string()
                } else if f.is_infinite() {
                    format!("CAST('{}inf' AS FLOAT64)", if *f < 0.0 { "-" } else { "" })
                } else {
                    let text = format!("{f:?}");
                    if text.contains('.') || text.contains('e') {
                        text
                    } else {
                        format!("{text}.0")
                    }
                }
            }
            Value::Numeric(d) => format!("NUMERIC '{d}'"),
            Value::Str(s) => format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'")),
            Value::Date(d) => format!("DATE '{}'", format_date(*d)),
            Value::Array(a) => format!(
                "[{}]",
                a.iter().map(Value::to_sql).collect::<Vec<_>>().join(", ")
            ),
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Value::Null => serde_json::Value::Null,
            Value::Bool(b) => serde_json::Value::Bool(*b),
            Value::Int(i) => serde_json::Value::from(*i),
            Value::Float(f) => serde_json::Number::from_f64(*f)
                .map(serde_json::Value::Number)
                .unwrap_or_else(|| serde_json::Value::String(f.to_string())),
            Value::Numeric(d) => serde_json::Value::String(d.to_string()),
            Value::Str(s) => serde_json::Value::String(s.clone()),
            Value::Date(d) => serde_json::Value::String(format_date(*d)),
            Value::Array(a) => serde_json::Value::Array(a.iter().map(Value::to_json).collect()),
        }
    }
}

impl Serialize for Value {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_json().serialize(serializer)
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_sql())
    }
}

/// Days since 1970-01-01 of a civil date.
pub fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = month as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// The civil date of a day count.
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// `YYYY-MM-DD`.
pub fn format_date(days: i32) -> String {
    let (y, m, d) = civil_from_days(days as i64);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Parse `YYYY-M-D` (BigQuery's canonical and short forms).
pub fn parse_date(text: &str) -> Option<i32> {
    let mut parts = text.trim().splitn(3, '-');
    let y: i64 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let d: u32 = parts.next()?.trim().parse().ok()?;
    if !(1..=12).contains(&m) || d == 0 || d > 31 || !(1..=9999).contains(&y) {
        return None;
    }
    let days = days_from_civil(y, m, d);
    // reject 2023-02-30 and the like
    if civil_from_days(days) != (y, m, d) {
        return None;
    }
    i32::try_from(days).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_round_trip() {
        let d = parse_date("2024-03-01").unwrap();
        assert_eq!(format_date(d), "2024-03-01");
        assert_eq!(parse_date("1970-01-01"), Some(0));
        assert!(parse_date("2023-02-30").is_none());
        assert_eq!(
            parse_date("2024-02-29").map(format_date).as_deref(),
            Some("2024-02-29")
        );
    }

    #[test]
    fn numbers_share_group_keys() {
        assert_eq!(Value::Int(1).group_key(), Value::Float(1.0).group_key());
        assert_ne!(
            Value::Int(1).group_key(),
            Value::Str("1".into()).group_key()
        );
        assert_eq!(
            Value::Float(0.1 + 0.2).group_key(),
            Value::Float(0.3).group_key()
        );
    }

    #[test]
    fn literals() {
        assert_eq!(Value::Str("it's".into()).to_sql(), "'it\\'s'");
        assert_eq!(Value::Float(2.0).to_sql(), "2.0");
        assert_eq!(Value::Date(0).to_sql(), "DATE '1970-01-01'");
    }
}

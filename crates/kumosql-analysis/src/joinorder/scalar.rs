//! Stored scalars: what a sampled row or a frequent key value can hold, their identity for
//! joins, their order, and the tagged JSON form shared with the Python implementation's
//! statistics files.

use std::cmp::Ordering;

use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Utc};
use kumosql_eval::{BigNumeric, EvalType, Interval, Numeric, Value};
use serde_json::{Map, Number, Value as Json};

/// A stored scalar: null, boolean, integer, finite float, decimal, string, bytes, date, time,
/// datetime (with or without a zone) or duration.
#[derive(Debug, Clone, PartialEq, PartialOrd)]
pub enum Scalar {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    /// Decimal text, kept as written (`1.50`); equal values join however they are written.
    Decimal(String),
    Bytes(Vec<u8>),
    Date(NaiveDate),
    /// A datetime without a zone.
    DateTime(NaiveDateTime),
    /// A datetime with a zone, as microseconds since 1970-01-01 00:00:00 UTC.
    Timestamp(i64),
    Time(NaiveTime),
    /// A duration as Python's `timedelta` keeps it: whole days, then seconds and microseconds.
    Duration {
        days: i64,
        seconds: i64,
        micros: i64,
    },
}

/// The tagged JSON form (see [`Scalar::to_json`]); plain JSON for the kinds earlier versions
/// stored.
impl serde::Serialize for Scalar {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let json = self.to_json().map_err(serde::ser::Error::custom)?;
        serde::Serialize::serialize(&json, serializer)
    }
}

impl<'de> serde::Deserialize<'de> for Scalar {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Scalar, D::Error> {
        let json = <Json as serde::Deserialize>::deserialize(deserializer)?;
        Scalar::from_json(&json).map_err(serde::de::Error::custom)
    }
}

const MICROS_PER_SECOND: i64 = 1_000_000;
const SECONDS_PER_DAY: i64 = 86_400;

impl Scalar {
    pub fn is_null(&self) -> bool {
        matches!(self, Scalar::Null)
    }

    /// The identity of the value as a join key: `1`, `1.0` and `1.00` are one key, as in SQL.
    pub fn key(&self) -> String {
        match self {
            Scalar::Null => "n".into(),
            Scalar::Bool(b) => format!("b{}", *b as u8),
            Scalar::Int(i) => format!("i{i}"),
            Scalar::Float(f) => {
                if f.is_finite() && f.fract() == 0.0 && f.abs() < 9.0e18 {
                    format!("i{}", *f as i64)
                } else {
                    format!("f{f:?}")
                }
            }
            Scalar::Decimal(text) => normal_decimal(text),
            Scalar::Str(s) => format!("s{s}"),
            Scalar::Bytes(b) => format!("x{}", hex_encode(b)),
            Scalar::Date(d) => format!("D{d}"),
            Scalar::DateTime(d) => format!("T{}", d.format("%Y-%m-%dT%H:%M:%S%.6f")),
            Scalar::Timestamp(m) => format!("S{m}"),
            Scalar::Time(t) => format!("t{}", t.format("%H:%M:%S%.6f")),
            Scalar::Duration {
                days,
                seconds,
                micros,
            } => format!("u{}", duration_micros(*days, *seconds, *micros)),
        }
    }

    fn rank(&self) -> u8 {
        match self {
            Scalar::Null => 0,
            Scalar::Bool(_) => 1,
            Scalar::Int(_) | Scalar::Float(_) | Scalar::Decimal(_) => 2,
            Scalar::Str(_) => 3,
            Scalar::Bytes(_) => 4,
            Scalar::Date(_) => 5,
            Scalar::DateTime(_) => 6,
            Scalar::Timestamp(_) => 7,
            Scalar::Time(_) => 8,
            Scalar::Duration { .. } => 9,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            Scalar::Int(i) => Some(*i as f64),
            Scalar::Float(f) => Some(*f),
            Scalar::Decimal(t) => t.trim().parse::<f64>().ok(),
            _ => None,
        }
    }

    /// A total order: numbers by value, strings and bytes bytewise, dates and times
    /// chronologically; different kinds by kind.
    pub fn cmp_order(&self, other: &Scalar) -> Ordering {
        match (self, other) {
            (Scalar::Int(a), Scalar::Int(b)) => a.cmp(b),
            (Scalar::Bool(a), Scalar::Bool(b)) => a.cmp(b),
            (Scalar::Str(a), Scalar::Str(b)) => a.cmp(b),
            (Scalar::Bytes(a), Scalar::Bytes(b)) => a.cmp(b),
            (Scalar::Date(a), Scalar::Date(b)) => a.cmp(b),
            (Scalar::DateTime(a), Scalar::DateTime(b)) => a.cmp(b),
            (Scalar::Timestamp(a), Scalar::Timestamp(b)) => a.cmp(b),
            (Scalar::Time(a), Scalar::Time(b)) => a.cmp(b),
            (
                Scalar::Duration {
                    days: d1,
                    seconds: s1,
                    micros: m1,
                },
                Scalar::Duration {
                    days: d2,
                    seconds: s2,
                    micros: m2,
                },
            ) => duration_micros(*d1, *s1, *m1).cmp(&duration_micros(*d2, *s2, *m2)),
            _ => match (self.as_f64(), other.as_f64()) {
                (Some(a), Some(b)) => a.partial_cmp(&b).unwrap_or(Ordering::Equal),
                _ => self
                    .rank()
                    .cmp(&other.rank())
                    .then_with(|| self.key().cmp(&other.key())),
            },
        }
    }

    /// The evaluator's value for this scalar.
    pub fn to_value(&self) -> Value {
        match self {
            Scalar::Null => Value::Null,
            Scalar::Bool(b) => Value::Bool(*b),
            Scalar::Int(i) => Value::Int64(*i),
            Scalar::Float(f) => Value::Float64(*f),
            Scalar::Str(s) => Value::String(s.clone()),
            Scalar::Decimal(t) => t
                .parse::<Numeric>()
                .map(Value::Numeric)
                .or_else(|_| t.parse::<BigNumeric>().map(Value::BigNumeric))
                .unwrap_or_else(|_| t.trim().parse::<f64>().map_or(Value::Null, Value::Float64)),
            Scalar::Bytes(b) => Value::Bytes(b.clone()),
            Scalar::Date(d) => Value::Date(*d),
            Scalar::DateTime(d) => Value::Datetime(*d),
            Scalar::Timestamp(m) => Value::Timestamp(*m),
            Scalar::Time(t) => Value::Time(*t),
            Scalar::Duration {
                days,
                seconds,
                micros,
            } => Value::Interval(Interval::new(
                0,
                *days,
                seconds * MICROS_PER_SECOND + micros,
            )),
        }
    }

    /// The evaluator type of a non-null scalar.
    pub fn eval_type(&self) -> Option<EvalType> {
        Some(match self {
            Scalar::Null => return None,
            Scalar::Bool(_) => EvalType::Bool,
            Scalar::Int(_) => EvalType::Int64,
            Scalar::Float(_) => EvalType::Float64,
            Scalar::Str(_) => EvalType::String,
            Scalar::Decimal(t) => {
                if t.parse::<Numeric>().is_ok() {
                    EvalType::Numeric
                } else if t.parse::<BigNumeric>().is_ok() {
                    EvalType::BigNumeric
                } else {
                    EvalType::Float64
                }
            }
            Scalar::Bytes(_) => EvalType::Bytes,
            Scalar::Date(_) => EvalType::Date,
            Scalar::DateTime(_) => EvalType::Datetime,
            Scalar::Timestamp(_) => EvalType::Timestamp,
            Scalar::Time(_) => EvalType::Time,
            Scalar::Duration { .. } => EvalType::Interval,
        })
    }

    /// A stored scalar from an evaluator value; `Err` for values statistics cannot hold
    /// (arrays, structs, JSON, month intervals, non-finite floats).
    pub fn from_value(value: &Value) -> Result<Scalar, String> {
        Ok(match value {
            Value::Null => Scalar::Null,
            Value::Bool(b) => Scalar::Bool(*b),
            Value::Int64(i) => Scalar::Int(*i),
            Value::Float64(f) if f.is_finite() => Scalar::Float(*f),
            Value::Float64(_) => return Err("non-finite floats cannot be stored".into()),
            Value::Numeric(n) => Scalar::Decimal(n.to_string()),
            Value::BigNumeric(n) => Scalar::Decimal(n.to_string()),
            Value::String(s) => Scalar::Str(s.clone()),
            Value::Bytes(b) => Scalar::Bytes(b.clone()),
            Value::Date(d) => Scalar::Date(*d),
            Value::Datetime(d) => Scalar::DateTime(*d),
            Value::Time(t) => Scalar::Time(*t),
            Value::Timestamp(m) => Scalar::Timestamp(*m),
            Value::Interval(i) if i.months == 0 => {
                let total = i.days * SECONDS_PER_DAY * MICROS_PER_SECOND + i.micros;
                let (days, rest) = (
                    total.div_euclid(SECONDS_PER_DAY * MICROS_PER_SECOND),
                    total.rem_euclid(SECONDS_PER_DAY * MICROS_PER_SECOND),
                );
                Scalar::Duration {
                    days,
                    seconds: rest / MICROS_PER_SECOND,
                    micros: rest % MICROS_PER_SECOND,
                }
            }
            _ => return Err("unsupported statistics value".into()),
        })
    }

    // ------------------------------------------------------------------ the JSON form

    /// The tagged JSON form: plain JSON for null, booleans, integers, finite floats and strings,
    /// `{"type": ..., "value": ...}` for the rest. `Err` for a value statistics cannot hold.
    pub fn to_json(&self) -> Result<Json, String> {
        let tagged = |kind: &str, value: Json| {
            let mut m = Map::new();
            m.insert("type".into(), Json::String(kind.into()));
            m.insert("value".into(), value);
            Json::Object(m)
        };
        Ok(match self {
            Scalar::Null => Json::Null,
            Scalar::Bool(b) => Json::Bool(*b),
            Scalar::Int(i) => Json::Number((*i).into()),
            Scalar::Float(f) => Json::Number(
                Number::from_f64(*f).ok_or_else(|| "unsupported statistics value".to_string())?,
            ),
            Scalar::Str(s) => Json::String(s.clone()),
            Scalar::Decimal(t) => {
                if !is_decimal_text(t) {
                    return Err("unsupported statistics value".into());
                }
                tagged("decimal", Json::String(t.clone()))
            }
            Scalar::Bytes(b) => tagged("bytes", Json::String(hex_encode(b))),
            Scalar::Date(d) => tagged("date", Json::String(d.format("%Y-%m-%d").to_string())),
            Scalar::DateTime(d) => tagged("datetime", Json::String(iso_naive(d))),
            Scalar::Timestamp(m) => {
                let when = DateTime::<Utc>::from_timestamp_micros(*m)
                    .ok_or_else(|| "unsupported statistics value".to_string())?;
                let naive = iso_naive(&when.naive_utc());
                tagged("datetime", Json::String(format!("{naive}+00:00")))
            }
            Scalar::Time(t) => tagged("time", Json::String(iso_time(t))),
            Scalar::Duration {
                days,
                seconds,
                micros,
            } => tagged(
                "timedelta",
                Json::Array(vec![
                    Json::Number((*days).into()),
                    Json::Number((*seconds).into()),
                    Json::Number((*micros).into()),
                ]),
            ),
        })
    }

    /// Read the tagged JSON form, validating the type tag and the value.
    pub fn from_json(value: &Json) -> Result<Scalar, String> {
        match value {
            Json::Null => Ok(Scalar::Null),
            Json::Bool(b) => Ok(Scalar::Bool(*b)),
            Json::String(s) => Ok(Scalar::Str(s.clone())),
            Json::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Ok(Scalar::Int(i))
                } else if n.is_u64() {
                    Err("statistics integer out of range".into())
                } else {
                    match n.as_f64() {
                        Some(f) if f.is_finite() => Ok(Scalar::Float(f)),
                        _ => Err("invalid statistics number".into()),
                    }
                }
            }
            Json::Object(obj) => {
                if obj.len() != 2 || !obj.contains_key("type") || !obj.contains_key("value") {
                    return Err("invalid statistics fields".into());
                }
                let kind = obj["type"]
                    .as_str()
                    .ok_or_else(|| "invalid statistics scalar".to_string())?;
                let payload = &obj["value"];
                if kind == "timedelta" {
                    let parts = payload
                        .as_array()
                        .filter(|a| a.len() == 3)
                        .and_then(|a| a.iter().map(Json::as_i64).collect::<Option<Vec<_>>>())
                        .ok_or_else(|| "invalid statistics scalar".to_string())?;
                    return Ok(Scalar::Duration {
                        days: parts[0],
                        seconds: parts[1],
                        micros: parts[2],
                    });
                }
                let text = payload
                    .as_str()
                    .ok_or_else(|| "invalid statistics scalar".to_string())?;
                match kind {
                    "date" => NaiveDate::parse_from_str(text, "%Y-%m-%d")
                        .map(Scalar::Date)
                        .map_err(|_| "invalid statistics date".to_string()),
                    "time" => NaiveTime::parse_from_str(text, "%H:%M:%S%.f")
                        .map(Scalar::Time)
                        .map_err(|_| "invalid statistics time".to_string()),
                    "datetime" => parse_datetime(text),
                    "decimal" => {
                        if is_decimal_text(text) {
                            Ok(Scalar::Decimal(text.to_string()))
                        } else {
                            Err("non-finite statistics value".into())
                        }
                    }
                    "bytes" => hex_decode(text)
                        .map(Scalar::Bytes)
                        .ok_or_else(|| "invalid statistics bytes".to_string()),
                    _ => Err("unknown statistics scalar type".into()),
                }
            }
            Json::Array(_) => Err("invalid statistics scalar".into()),
        }
    }
}

fn duration_micros(days: i64, seconds: i64, micros: i64) -> i128 {
    (days as i128 * SECONDS_PER_DAY as i128 + seconds as i128) * MICROS_PER_SECOND as i128
        + micros as i128
}

fn iso_naive(d: &NaiveDateTime) -> String {
    let base = d.format("%Y-%m-%dT%H:%M:%S").to_string();
    match d.nanosecond() / 1000 {
        0 => base,
        micros => format!("{base}.{micros:06}"),
    }
}

fn iso_time(t: &NaiveTime) -> String {
    let base = t.format("%H:%M:%S").to_string();
    match t.nanosecond() / 1000 {
        0 => base,
        micros => format!("{base}.{micros:06}"),
    }
}

fn parse_datetime(text: &str) -> Result<Scalar, String> {
    let text = text.trim();
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f%:z", "%Y-%m-%d %H:%M:%S%.f%:z"] {
        if let Ok(d) = DateTime::parse_from_str(text, fmt) {
            return Ok(Scalar::Timestamp(d.timestamp_micros()));
        }
    }
    if let Some(stripped) = text.strip_suffix('Z') {
        if let Ok(d) = NaiveDateTime::parse_from_str(stripped, "%Y-%m-%dT%H:%M:%S%.f") {
            return Ok(Scalar::Timestamp(d.and_utc().timestamp_micros()));
        }
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(d) = NaiveDateTime::parse_from_str(text, fmt) {
            return Ok(Scalar::DateTime(d));
        }
    }
    if let Ok(d) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        return Ok(Scalar::DateTime(d.and_hms_opt(0, 0, 0).expect("midnight")));
    }
    Err("invalid statistics datetime".into())
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.is_ascii() {
        return None;
    }
    (0..text.len() / 2)
        .map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok())
        .collect()
}

/// `[+-]digits[.digits][e[+-]digits]`, finite.
fn is_decimal_text(text: &str) -> bool {
    let t = text.trim();
    let t = t.strip_prefix(['+', '-']).unwrap_or(t);
    let (mantissa, exponent) = match t.split_once(['e', 'E']) {
        Some((m, e)) => (m, Some(e)),
        None => (t, None),
    };
    let (int, frac) = match mantissa.split_once('.') {
        Some((i, f)) => (i, f),
        None => (mantissa, ""),
    };
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if int.is_empty() && frac.is_empty() || !digits(int) || !digits(frac) {
        return false;
    }
    match exponent {
        None => true,
        Some(e) => {
            let e = e.strip_prefix(['+', '-']).unwrap_or(e);
            !e.is_empty() && digits(e)
        }
    }
}

/// A canonical key for decimal text: integral values share the integer keys, others are
/// normalised (no sign on zero, no trailing zeros).
fn normal_decimal(text: &str) -> String {
    let Ok(f) = text.trim().parse::<f64>() else {
        return format!("d{}", text.trim());
    };
    if f.fract() == 0.0 && f.abs() < 9.0e18 {
        return format!("i{}", f as i64);
    }
    let t = text.trim();
    if t.contains(['e', 'E']) {
        return format!("f{f:?}");
    }
    let (sign, body) = match t.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", t.strip_prefix('+').unwrap_or(t)),
    };
    let body = body.trim_end_matches('0').trim_end_matches('.');
    format!("d{sign}{}", body.trim_start_matches('0'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_numbers_share_a_key() {
        assert_eq!(Scalar::Int(3).key(), Scalar::Float(3.0).key());
        assert_eq!(Scalar::Int(3).key(), Scalar::Decimal("3.00".into()).key());
        assert_eq!(
            Scalar::Decimal("1.50".into()).key(),
            Scalar::Decimal("1.5".into()).key()
        );
        assert_ne!(Scalar::Int(3).key(), Scalar::Str("3".into()).key());
    }

    #[test]
    fn json_form_round_trips_and_rejects_bad_values() {
        let day = NaiveDate::from_ymd_opt(2020, 2, 29).unwrap();
        let values = [
            Scalar::Null,
            Scalar::Bool(true),
            Scalar::Int(-7),
            Scalar::Float(0.25),
            Scalar::Str("a".into()),
            Scalar::Decimal("12.50".into()),
            Scalar::Bytes(vec![0, 255, 16]),
            Scalar::Date(day),
            Scalar::DateTime(day.and_hms_micro_opt(1, 2, 3, 4).unwrap()),
            Scalar::Timestamp(1_600_000_000_123_456),
            Scalar::Time(NaiveTime::from_hms_opt(23, 59, 1).unwrap()),
            Scalar::Duration {
                days: -1,
                seconds: 5,
                micros: 6,
            },
        ];
        for v in values {
            let back = Scalar::from_json(&v.to_json().unwrap()).unwrap();
            assert_eq!(back, v);
        }
        assert!(Scalar::Float(f64::NAN).to_json().is_err());
        assert!(Scalar::Decimal("NaN".into()).to_json().is_err());
        let bad: Json = serde_json::from_str(r#"{"type":"pickle","value":"x"}"#).unwrap();
        assert!(Scalar::from_json(&bad).is_err());
        let extra: Json =
            serde_json::from_str(r#"{"type":"date","value":"2020-01-01","x":1}"#).unwrap();
        assert!(Scalar::from_json(&extra).is_err());
        assert!(Scalar::from_json(&serde_json::json!([1])).is_err());
    }

    #[test]
    fn order_is_total_across_kinds() {
        assert_eq!(
            Scalar::Int(2).cmp_order(&Scalar::Float(2.5)),
            Ordering::Less
        );
        assert_eq!(
            Scalar::Str("a".into()).cmp_order(&Scalar::Int(9)),
            Ordering::Greater
        );
    }
}

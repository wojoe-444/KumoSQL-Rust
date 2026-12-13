//! Runtime values and their semantics: arithmetic limits, comparison, grouping keys, text forms and casts.
//!
//! A [`Value`] carries its own tag, but every column and expression also has a static [`EvalType`] fixed at analysis
//! time (as in BigQuery), so a value never has to guess its type: `NULL` is [`Value::Null`] for every type.
//!
//! `NUMERIC` values are [`Numeric`]s (an `i128` scaled by 10^9, all 38 digits) and `BIGNUMERIC` values
//! [`BigNumeric`]s (scaled by 10^38, the full signed 256-bit range). Arithmetic on both is exact, rounding half away
//! from zero to the type's fractional digits.

use std::cmp::Ordering;
use std::fmt;

use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use serde::{Deserialize, Serialize};

use crate::numeric::{self as nm, BigNumeric, Numeric};

use crate::datetime::{self as dt, Zone};
use crate::error::{anal, rt, unsup, EvalFailure};
pub use crate::types::EvalType;

type R<T> = Result<T, EvalFailure>;

pub const INT64_MIN: i64 = i64::MIN;
pub const INT64_MAX: i64 = i64::MAX;
pub const MICROS_PER_DAY: i64 = 86_400_000_000;

/// GoogleSQL `INTERVAL`: months, days and microseconds kept apart (BigQuery's precision).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Interval {
    pub months: i64,
    pub days: i64,
    pub micros: i64,
}

impl Interval {
    pub fn new(months: i64, days: i64, micros: i64) -> Interval {
        Interval {
            months,
            days,
            micros,
        }
    }

    /// Comparison value: a month is 30 days and a day 24 hours, as GoogleSQL compares intervals.
    pub fn total(&self) -> i128 {
        (self.months as i128 * 30 + self.days as i128) * MICROS_PER_DAY as i128
            + self.micros as i128
    }

    pub fn neg(&self) -> Interval {
        Interval::new(-self.months, -self.days, -self.micros)
    }
}

/// A BigQuery runtime value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Value {
    Null,
    Bool(bool),
    Int64(i64),
    Float64(f64),
    Numeric(Numeric),
    BigNumeric(BigNumeric),
    String(String),
    Bytes(Vec<u8>),
    Date(NaiveDate),
    Datetime(NaiveDateTime),
    Time(NaiveTime),
    /// Microseconds since 1970-01-01 00:00:00 UTC.
    Timestamp(i64),
    Interval(Interval),
    Json(serde_json::Value),
    Array(Vec<Value>),
    Struct(Vec<(Option<String>, Value)>),
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn str(s: impl Into<String>) -> Value {
        Value::String(s.into())
    }

    pub fn date(y: i32, m: u32, d: u32) -> Value {
        Value::Date(NaiveDate::from_ymd_opt(y, m, d).expect("valid date"))
    }

    pub fn numeric(text: &str) -> Value {
        Value::Numeric(text.parse().expect("valid NUMERIC"))
    }

    pub fn bignumeric(text: &str) -> Value {
        Value::BigNumeric(text.parse().expect("valid BIGNUMERIC"))
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int64(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Float64(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(v) => Some(v),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Value::Array(v) => Some(v),
            _ => None,
        }
    }

    /// A short, unambiguous text of the value (for messages and debugging; not BigQuery's CAST AS STRING).
    pub fn display(&self) -> String {
        match self {
            Value::Null => "NULL".into(),
            Value::String(s) => format!("{s:?}"),
            Value::Bytes(b) => format!("b{:?}", String::from_utf8_lossy(b)),
            Value::Array(items) => format!(
                "[{}]",
                items
                    .iter()
                    .map(|v| v.display())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Value::Struct(fields) => format!(
                "({})",
                fields
                    .iter()
                    .map(|(_, v)| v.display())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Value::Json(j) => j.to_string(),
            Value::Timestamp(m) => {
                format_timestamp(*m, Zone::UTC).unwrap_or_else(|_| m.to_string())
            }
            other => to_text(other, Zone::UTC).unwrap_or_else(|_| format!("{other:?}")),
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display())
    }
}

// --- integers --------------------------------------------------------------------------------------------------

pub(crate) fn int_overflow() -> EvalFailure {
    rt("int64 overflow")
}

pub(crate) fn add_i64(a: i64, b: i64) -> R<i64> {
    a.checked_add(b).ok_or_else(int_overflow)
}

pub(crate) fn sub_i64(a: i64, b: i64) -> R<i64> {
    a.checked_sub(b).ok_or_else(int_overflow)
}

pub(crate) fn mul_i64(a: i64, b: i64) -> R<i64> {
    a.checked_mul(b).ok_or_else(int_overflow)
}

// --- NUMERIC: exact arithmetic on integers scaled by 10^9 --------------------------------------------------------

pub(crate) const NUM_SCALE: u32 = 9;
pub(crate) const NUM_ONE: i128 = 1_000_000_000;
/// Exclusive bound of a scaled NUMERIC (10^29 * 10^9).
pub(crate) const NUM_LIMIT: i128 = 100_000_000_000_000_000_000_000_000_000_000_000_000;

pub(crate) fn pow10(n: u32) -> i128 {
    10i128.pow(n)
}

fn num_overflow() -> EvalFailure {
    rt("numeric overflow")
}

/// A scaled NUMERIC, or BigQuery's overflow error.
pub(crate) fn num_check(v: i128) -> R<i128> {
    if v <= -NUM_LIMIT || v >= NUM_LIMIT {
        return Err(num_overflow());
    }
    Ok(v)
}

/// `n / d` rounded half away from zero (`d > 0`).
pub(crate) fn div_round_half_away(n: i128, d: i128) -> i128 {
    let q = n / d;
    let r = n % d;
    if r.unsigned_abs() * 2 >= d.unsigned_abs() {
        if n < 0 {
            q - 1
        } else {
            q + 1
        }
    } else {
        q
    }
}

pub(crate) fn num_value(v: i128) -> R<Value> {
    Numeric::from_scaled(num_check(v)?)
        .map(Value::Numeric)
        .ok_or_else(num_overflow)
}

pub(crate) fn num_of(v: &Value) -> R<i128> {
    match v {
        Value::Numeric(d) => Ok(d.scaled()),
        Value::Int64(i) => num_check(*i as i128 * NUM_ONE),
        other => Err(unsup(format!("NUMERIC operation on {other:?}"))),
    }
}

/// 256-bit unsigned products and quotients, for NUMERIC multiplication and division.
#[derive(Clone, Copy)]
struct U256 {
    hi: u128,
    lo: u128,
}

fn mul_u128(a: u128, b: u128) -> U256 {
    let (a1, a0) = (a >> 64, a & u64::MAX as u128);
    let (b1, b0) = (b >> 64, b & u64::MAX as u128);
    let p00 = a0 * b0;
    let p01 = a0 * b1;
    let p10 = a1 * b0;
    let p11 = a1 * b1;
    let mid = (p00 >> 64) + (p01 & u64::MAX as u128) + (p10 & u64::MAX as u128);
    let lo = (p00 & u64::MAX as u128) | (mid << 64);
    let hi = p11 + (p01 >> 64) + (p10 >> 64) + (mid >> 64);
    U256 { hi, lo }
}

/// `(quotient, remainder)` of a 256-bit number by a non-zero 128-bit one; `None` if the quotient needs >128 bits.
fn divrem_u256(n: U256, d: u128) -> Option<(u128, u128)> {
    if n.hi >= d {
        return None;
    }
    let mut rem: u128 = n.hi;
    let mut q: u128 = 0;
    for i in (0..128).rev() {
        let carry = rem >> 127;
        rem = (rem << 1) | ((n.lo >> i) & 1);
        q <<= 1;
        if carry == 1 || rem >= d {
            rem = rem.wrapping_sub(d);
            q |= 1;
        }
    }
    Some((q, rem))
}

fn round_quotient(q: u128, r: u128, d: u128, negative: bool) -> R<i128> {
    // r < d, so 2r may need 129 bits: compare r >= d - r instead
    // Rounding never reduces the magnitude. Reject before incrementing
    // since even u128::MAX is a possible truncated quotient.
    if q >= NUM_LIMIT as u128 {
        return Err(num_overflow());
    }
    let v = q as i128 + i128::from(r >= d - r);
    num_check(if negative { -v } else { v })
}

pub(crate) fn num_add(a: i128, b: i128) -> R<i128> {
    a.checked_add(b)
        .ok_or_else(num_overflow)
        .and_then(num_check)
}

pub(crate) fn num_sub(a: i128, b: i128) -> R<i128> {
    a.checked_sub(b)
        .ok_or_else(num_overflow)
        .and_then(num_check)
}

pub(crate) fn num_mul(a: i128, b: i128) -> R<i128> {
    let negative = (a < 0) != (b < 0);
    let p = mul_u128(a.unsigned_abs(), b.unsigned_abs());
    let (q, r) = divrem_u256(p, NUM_ONE as u128).ok_or_else(num_overflow)?;
    round_quotient(q, r, NUM_ONE as u128, negative)
}

pub(crate) fn num_div(a: i128, b: i128) -> R<i128> {
    if b == 0 {
        return Err(rt(format!(
            "division by zero: {} / {}",
            format_scaled(a),
            format_scaled(b)
        )));
    }
    let negative = (a < 0) != (b < 0);
    let p = mul_u128(a.unsigned_abs(), NUM_ONE as u128);
    let (q, r) = divrem_u256(p, b.unsigned_abs()).ok_or_else(num_overflow)?;
    round_quotient(q, r, b.unsigned_abs(), negative)
}

/// A scaled NUMERIC rounded to a whole number with `mode` ("half_away", "half_even", "floor", "ceil", "trunc"),
/// still scaled.
pub(crate) fn num_round_digits(v: i128, digits: i64, mode: RoundMode) -> R<i128> {
    if digits >= NUM_SCALE as i64 {
        return Ok(v);
    }
    let drop = NUM_SCALE as i64 - digits;
    if drop > 38 {
        return Ok(0);
    }
    let unit = pow10(drop as u32);
    let q = v.div_euclid(unit);
    let r = v.rem_euclid(unit); // v = q*unit + r, 0 <= r < unit
    let down = q; // floor
    let rounded = match mode {
        RoundMode::Floor => down,
        RoundMode::Ceil => {
            if r > 0 {
                down + 1
            } else {
                down
            }
        }
        RoundMode::Trunc => {
            if v < 0 && r > 0 {
                down + 1
            } else {
                down
            }
        }
        RoundMode::HalfAway | RoundMode::HalfEven => {
            // At 10^38 the remainder fits in i128 but twice it may not.
            let complement = unit - r;
            if r > complement {
                down + 1
            } else if r < complement {
                down
            } else {
                match mode {
                    RoundMode::HalfAway => {
                        if v < 0 {
                            down
                        } else {
                            down + 1
                        }
                    }
                    _ => {
                        if down % 2 == 0 {
                            down
                        } else {
                            down + 1
                        }
                    }
                }
            }
        }
    };
    rounded
        .checked_mul(unit)
        .ok_or_else(num_overflow)
        .and_then(num_check)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum RoundMode {
    HalfAway,
    HalfEven,
    Floor,
    Ceil,
    Trunc,
}

/// NUMERIC as BigQuery prints it: no exponent, no trailing zeros after the point.
pub(crate) fn format_scaled(v: i128) -> String {
    let negative = v < 0;
    let a = v.unsigned_abs();
    let whole = a / NUM_ONE as u128;
    let frac = a % NUM_ONE as u128;
    let mut text = whole.to_string();
    if frac != 0 {
        let f = format!("{frac:09}");
        text.push('.');
        text.push_str(f.trim_end_matches('0'));
    }
    if negative && (whole != 0 || frac != 0) {
        text.insert(0, '-');
    }
    text
}

/// A scaled NUMERIC as the nearest double.
pub(crate) fn scaled_to_f64(v: i128) -> f64 {
    let negative = v < 0;
    let a = v.unsigned_abs();
    let text = format!(
        "{}{}.{:09}",
        if negative { "-" } else { "" },
        a / NUM_ONE as u128,
        a % NUM_ONE as u128
    );
    text.parse().unwrap_or(f64::NAN)
}

/// The exact value of a double rounded half away from zero to 9 digits, scaled; `None` beyond i128.
pub(crate) fn f64_to_scaled(x: f64) -> Option<i128> {
    if !x.is_finite() {
        return None;
    }
    if x == 0.0 {
        return Some(0);
    }
    let bits = x.to_bits();
    let negative = bits >> 63 == 1;
    let exp_bits = ((bits >> 52) & 0x7ff) as i32;
    let frac = bits & ((1u64 << 52) - 1);
    let (mant, exp) = if exp_bits == 0 {
        (frac, -1074)
    } else {
        (frac | (1u64 << 52), exp_bits - 1075)
    };
    let num = mant as u128 * NUM_ONE as u128;
    let value: u128 = if exp >= 0 {
        if exp > 60 {
            return None;
        }
        num.checked_mul(1u128 << exp)?
    } else {
        let shift = -exp;
        if shift >= 128 {
            0
        } else {
            let q = num >> shift;
            let r = num & ((1u128 << shift) - 1);
            let half = 1u128 << (shift - 1);
            if r >= half {
                q + 1
            } else {
                q
            }
        }
    };
    if value > i128::MAX as u128 {
        return None;
    }
    let v = value as i128;
    Some(if negative { -v } else { v })
}

/// A decimal number written as text (`1.5`, `-.25e3`), exactly, rounded half away from zero to 9 digits.
pub(crate) fn parse_scaled(text: &str) -> Option<i128> {
    use num_traits::ToPrimitive;
    // As before, require the unsigned magnitude to fit a positive i128.
    match nm::parse_decimal(text, NUM_SCALE) {
        nm::Parsed::Value(v) => v.to_i128().filter(|n| *n != i128::MIN),
        _ => None,
    }
}

// --- FLOAT64 ---------------------------------------------------------------------------------------------------

/// An arithmetic result: an infinity from finite operands is BigQuery's `double overflow`.
pub(crate) fn float_checked(result: f64, a: f64, b: f64) -> R<f64> {
    if result.is_infinite() && !(a.is_infinite() || b.is_infinite()) {
        return Err(rt("double overflow"));
    }
    Ok(result)
}

/// C's `%e` with `prec` digits after the point.
pub(crate) fn fmt_e(v: f64, prec: usize, upper: bool) -> String {
    let s = format!("{:.*e}", prec, v);
    let (mant, exp) = s.split_once('e').unwrap_or((&s, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let sign = if exp < 0 { '-' } else { '+' };
    let e = if upper { 'E' } else { 'e' };
    format!("{mant}{e}{sign}{:02}", exp.abs())
}

/// C's `%g` with precision `prec` (`alt` is the `#` flag).
pub(crate) fn fmt_g(v: f64, prec: usize, alt: bool, upper: bool) -> String {
    let p = if prec == 0 { 1 } else { prec };
    if v == 0.0 {
        let mut s = if v.is_sign_negative() {
            "-0".to_string()
        } else {
            "0".to_string()
        };
        if alt {
            s.push('.');
            s.push_str(&"0".repeat(p - 1));
        }
        return s;
    }
    let e_form = format!("{:.*e}", p - 1, v);
    let exp: i32 = e_form
        .split_once('e')
        .map(|(_, e)| e.parse().unwrap_or(0))
        .unwrap_or(0);
    let mut out = if (exp as i64) < p as i64 && exp >= -4 {
        format!("{:.*}", (p as i64 - 1 - exp as i64).max(0) as usize, v)
    } else {
        fmt_e(v, p - 1, upper)
    };
    if !alt {
        let (body, tail) = match out.find(['e', 'E']) {
            Some(i) => (out[..i].to_string(), out[i..].to_string()),
            None => (out.clone(), String::new()),
        };
        let body = if body.contains('.') {
            body.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            body
        };
        out = body + &tail;
    }
    out
}

/// FLOAT64 as text: the shortest of 15 or 17 significant digits that reads back the same (ZetaSQL's rule).
pub fn format_double(v: f64) -> String {
    if v.is_nan() {
        return "nan".into();
    }
    if v.is_infinite() {
        return if v > 0.0 { "inf".into() } else { "-inf".into() };
    }
    let text = fmt_g(v, 15, false, false);
    if text.parse::<f64>().ok() == Some(v) {
        return text;
    }
    fmt_g(v, 17, false, false)
}

// --- strings and bytes -----------------------------------------------------------------------------------------

pub(crate) fn utf8(b: &[u8]) -> R<String> {
    String::from_utf8(b.to_vec()).map_err(|_| rt("invalid UTF-8"))
}

/// A LIKE pattern as an anchored regular expression: `%` any run, `_` one character, `\` escapes the next one.
pub(crate) fn like_regex(pattern: &str) -> R<String> {
    let mut out = String::from("(?s)^");
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some(n) => out.push_str(&regex::escape(&n.to_string())),
                None => return Err(rt("LIKE pattern ends with a backslash")),
            },
            '%' => out.push_str(".*"),
            '_' => out.push('.'),
            other => out.push_str(&regex::escape(&other.to_string())),
        }
    }
    out.push('$');
    Ok(out)
}

// --- comparison, grouping and equality -------------------------------------------------------------------------

/// `a = b` with three-valued logic (`None` is unknown).
pub(crate) fn sql_equal(a: &Value, b: &Value) -> R<Option<bool>> {
    match (a, b) {
        (Value::Null, _) | (_, Value::Null) => Ok(None),
        (Value::Struct(x), Value::Struct(y)) => {
            let mut unknown = false;
            for ((_, p), (_, q)) in x.iter().zip(y) {
                match sql_equal(p, q)? {
                    Some(false) => return Ok(Some(false)),
                    None => unknown = true,
                    Some(true) => {}
                }
            }
            Ok(if unknown { None } else { Some(true) })
        }
        (Value::Array(_), _) => Err(unsup("array equality")),
        (Value::Interval(x), Value::Interval(y)) => Ok(Some(x.total() == y.total())),
        (Value::Float64(x), Value::Float64(y)) => Ok(Some(x == y)),
        (Value::Numeric(x), Value::Numeric(y)) => Ok(Some(x == y)),
        (Value::BigNumeric(x), Value::BigNumeric(y)) => Ok(Some(x == y)),
        (Value::Json(_), _) => Err(anal("Equality is not defined for JSON")),
        (x, y) => Ok(Some(compare(x, y)? == Ordering::Equal)),
    }
}

/// The ORDER BY order of two non-NULL values of one type (NaN first among floats, -0.0 equal to 0.0).
pub(crate) fn compare(a: &Value, b: &Value) -> R<Ordering> {
    Ok(match (a, b) {
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (Value::Int64(x), Value::Int64(y)) => x.cmp(y),
        (Value::Float64(x), Value::Float64(y)) => match (x.is_nan(), y.is_nan()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            _ => x.partial_cmp(y).unwrap_or(Ordering::Equal),
        },
        (Value::Numeric(x), Value::Numeric(y)) => x.cmp(y),
        (Value::BigNumeric(x), Value::BigNumeric(y)) => x.cmp(y),
        (Value::String(x), Value::String(y)) => x.cmp(y),
        (Value::Bytes(x), Value::Bytes(y)) => x.cmp(y),
        (Value::Date(x), Value::Date(y)) => x.cmp(y),
        (Value::Datetime(x), Value::Datetime(y)) => x.cmp(y),
        (Value::Time(x), Value::Time(y)) => x.cmp(y),
        (Value::Timestamp(x), Value::Timestamp(y)) => x.cmp(y),
        (Value::Interval(x), Value::Interval(y)) => x.total().cmp(&y.total()),
        (Value::Struct(_), _) | (Value::Array(_), _) => {
            return Err(anal("ORDER BY does not support STRUCT or ARRAY values"))
        }
        (x, y) => return Err(unsup(format!("comparison of {x:?} with {y:?}"))),
    })
}

/// A hashable key, equal exactly for the values GROUP BY, DISTINCT and set operations treat as one.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Key {
    Null,
    Bool(bool),
    Int(i64),
    Float(u64),
    Numeric(i128),
    BigNumeric(num_bigint::BigInt),
    Str(String),
    Bytes(Vec<u8>),
    Date(i32),
    Datetime(i64, u32),
    Time(u32, u32),
    Timestamp(i64),
    Interval(i128),
    Json(String),
    Array(Vec<Key>),
    Struct(Vec<Key>),
}

pub(crate) fn float_key(x: f64) -> u64 {
    if x.is_nan() {
        f64::NAN.to_bits() | 1
    } else if x == 0.0 {
        0.0f64.to_bits()
    } else {
        x.to_bits()
    }
}

pub fn group_key(v: &Value) -> Key {
    match v {
        Value::Null => Key::Null,
        Value::Bool(b) => Key::Bool(*b),
        Value::Int64(i) => Key::Int(*i),
        Value::Float64(f) => Key::Float(float_key(*f)),
        Value::Numeric(d) => Key::Numeric(d.scaled()),
        Value::BigNumeric(d) => Key::BigNumeric(d.scaled().clone()),
        Value::String(s) => Key::Str(s.clone()),
        Value::Bytes(b) => Key::Bytes(b.clone()),
        Value::Date(d) => Key::Date(d.num_days_from_ce()),
        Value::Datetime(d) => Key::Datetime(
            d.and_utc().timestamp(),
            d.and_utc().timestamp_subsec_micros(),
        ),
        Value::Time(t) => Key::Time(t.num_seconds_from_midnight(), t.nanosecond() / 1000),
        Value::Timestamp(m) => Key::Timestamp(*m),
        Value::Interval(i) => Key::Interval(i.total()),
        Value::Json(j) => Key::Json(j.to_string()),
        Value::Array(items) => Key::Array(items.iter().map(group_key).collect()),
        Value::Struct(fields) => Key::Struct(fields.iter().map(|(_, v)| group_key(v)).collect()),
    }
}

pub fn row_key(row: &[Value]) -> Vec<Key> {
    row.iter().map(group_key).collect()
}

/// Whether every value is the same for GROUP BY (and so prints the same).
pub(crate) fn all_identical(values: &[Value]) -> bool {
    match values.first() {
        None => true,
        Some(first) => {
            let k = group_key(first);
            values[1..]
                .iter()
                .all(|v| group_key(v) == k && same_spelling(first, v))
        }
    }
}

/// Values equal for grouping may still print differently (`0.0` and `-0.0`, intervals of equal total, NUMERIC
/// digits): this is exact identity.
pub(crate) fn same_spelling(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Float64(x), Value::Float64(y)) => {
            x.to_bits() == y.to_bits() || (x.is_nan() && y.is_nan())
        }
        (Value::Interval(x), Value::Interval(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| same_spelling(p, q))
        }
        (Value::Struct(x), Value::Struct(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|((_, p), (_, q))| same_spelling(p, q))
        }
        _ => group_key(a) == group_key(b),
    }
}

// --- text forms (CAST AS STRING) -------------------------------------------------------------------------------

pub(crate) fn format_date(d: &NaiveDate) -> String {
    format!("{:04}-{:02}-{:02}", d.year(), d.month(), d.day())
}

fn fraction(micros: u32) -> String {
    if micros == 0 {
        String::new()
    } else if micros.is_multiple_of(1000) {
        format!(".{:03}", micros / 1000)
    } else {
        format!(".{micros:06}")
    }
}

pub(crate) fn format_time(t: &NaiveTime) -> String {
    format!(
        "{:02}:{:02}:{:02}{}",
        t.hour(),
        t.minute(),
        t.second(),
        fraction(t.nanosecond() / 1000)
    )
}

pub(crate) fn format_datetime(d: &NaiveDateTime) -> String {
    format!("{} {}", format_date(&d.date()), format_time(&d.time()))
}

pub(crate) fn format_offset(minutes: i32) -> String {
    let sign = if minutes < 0 { '-' } else { '+' };
    let a = minutes.abs();
    if a % 60 == 0 {
        format!("{sign}{:02}", a / 60)
    } else {
        format!("{sign}{:02}:{:02}", a / 60, a % 60)
    }
}

pub(crate) fn format_timestamp(micros: i64, zone: Zone) -> R<String> {
    let civil = dt::to_civil(micros, zone)?;
    Ok(format!(
        "{}{}",
        format_datetime(&civil),
        format_offset(zone.offset_at(micros)?)
    ))
}

pub(crate) fn format_interval(i: &Interval) -> String {
    let sign_ym = if i.months < 0 { "-" } else { "" };
    let m = i.months.unsigned_abs();
    let sign_t = if i.micros < 0 { "-" } else { "" };
    let total = i.micros.unsigned_abs();
    let hours = total / 3_600_000_000;
    let rest = total % 3_600_000_000;
    let minutes = rest / 60_000_000;
    let rest = rest % 60_000_000;
    let seconds = rest / 1_000_000;
    let frac = rest % 1_000_000;
    let mut text = format!(
        "{sign_ym}{}-{} {} {sign_t}{hours}:{minutes}:{seconds}",
        m / 12,
        m % 12,
        i.days
    );
    if frac != 0 {
        text.push('.');
        text.push_str(format!("{frac:06}").trim_end_matches('0'));
    }
    text
}

/// CAST(value AS STRING).
pub(crate) fn to_text(v: &Value, zone: Zone) -> R<String> {
    Ok(match v {
        Value::String(s) => s.clone(),
        Value::Int64(i) => i.to_string(),
        Value::Numeric(d) => d.to_string(),
        Value::BigNumeric(d) => d.to_string(),
        Value::Float64(f) => format_double(*f),
        Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Value::Bytes(b) => utf8(b)?,
        Value::Date(d) => format_date(d),
        Value::Datetime(d) => format_datetime(d),
        Value::Time(t) => format_time(t),
        Value::Timestamp(m) => format_timestamp(*m, zone)?,
        Value::Interval(i) => format_interval(i),
        other => return Err(unsup(format!("CAST of {other:?} AS STRING"))),
    })
}

// --- parsing text ----------------------------------------------------------------------------------------------

pub(crate) fn parse_int64(text: &str) -> R<i64> {
    let bad = || rt(format!("Bad int64 value: {text}"));
    let t = text.trim();
    let (negative, body) = match t.as_bytes().first() {
        Some(b'-') => (true, t[1..].trim_start()),
        Some(b'+') => (false, t[1..].trim_start()),
        _ => (false, t),
    };
    if body.is_empty() {
        return Err(bad());
    }
    let magnitude: u128 = if body.len() > 2 && (body.starts_with("0x") || body.starts_with("0X")) {
        let hex = &body[2..];
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) || hex.len() > 32 {
            return Err(bad());
        }
        u128::from_str_radix(hex, 16).map_err(|_| bad())?
    } else {
        if !body.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        let digits = body.trim_start_matches('0');
        if digits.len() > 30 {
            return Err(int_overflow());
        }
        if digits.is_empty() {
            0
        } else {
            digits.parse().map_err(|_| bad())?
        }
    };
    let v: i128 = if negative {
        -(magnitude as i128)
    } else {
        magnitude as i128
    };
    if v < i64::MIN as i128 || v > i64::MAX as i128 {
        return Err(int_overflow());
    }
    Ok(v as i64)
}

pub(crate) fn parse_float64(text: &str) -> R<f64> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(
            r"(?i)^\s*([+-]?)(([0-9]+\.?[0-9]*|\.[0-9]+)(e[+-]?[0-9]+)?|inf|infinity|nan)\s*$",
        )
        .unwrap()
    });
    let bad = || rt(format!("Bad double value: {text}"));
    let caps = re.captures(text).ok_or_else(bad)?;
    let negative = &caps[1] == "-";
    let body = caps[2].to_ascii_lowercase();
    Ok(match body.as_str() {
        "inf" | "infinity" => {
            if negative {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            }
        }
        "nan" => f64::NAN,
        _ => {
            let v: f64 = body.parse().map_err(|_| bad())?;
            if negative {
                -v
            } else {
                v
            }
        }
    })
}

pub(crate) fn parse_numeric_text(text: &str) -> R<i128> {
    let bad = || rt(format!("Invalid NUMERIC value: {text}"));
    let v = parse_scaled(text).ok_or_else(bad)?;
    num_check(v).map_err(|_| bad())
}

pub(crate) fn parse_bignumeric_text(text: &str) -> R<BigNumeric> {
    let bad = || rt(format!("Invalid BIGNUMERIC value: {text}"));
    match nm::parse_decimal(text, BigNumeric::SCALE) {
        nm::Parsed::Value(v) => BigNumeric::from_scaled(v).ok_or_else(bad),
        _ => Err(bad()),
    }
}

pub(crate) fn parse_bool(text: &str) -> R<bool> {
    match text.trim().to_ascii_lowercase().as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(rt(format!("Bad bool value: {text}"))),
    }
}

// --- casts -----------------------------------------------------------------------------------------------------

/// Whether `CAST(source AS target)` exists.
pub(crate) fn castable(source: &EvalType, target: &EvalType) -> bool {
    use EvalType::*;
    if source == target {
        return true;
    }
    if source.foreign() || target.foreign() {
        return false;
    }
    match (source, target) {
        (Array(a), Array(b)) => castable(a, b),
        (Struct(a), Struct(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|((_, s), (_, t))| castable(s, t))
        }
        (Int64, Numeric | BigNumeric | Float64 | Bool | String)
        | (Numeric, Int64 | BigNumeric | Float64 | String)
        | (BigNumeric, Int64 | Numeric | Float64 | String)
        | (Float64, Int64 | Numeric | BigNumeric | String)
        | (Bool, Int64 | String)
        | (
            String,
            Int64 | Numeric | BigNumeric | Float64 | Bool | Bytes | Date | Datetime | Time
            | Timestamp | Interval,
        )
        | (Bytes, String)
        | (Date, String | Datetime | Timestamp)
        | (Datetime, String | Date | Time | Timestamp)
        | (Time, String)
        | (Timestamp, String | Date | Datetime | Time)
        | (Interval, String) => true,
        _ => false,
    }
}

fn float_to_int(x: f64) -> R<i64> {
    if !x.is_finite() {
        return Err(rt(format!(
            "Illegal conversion of non-finite floating point number to an integer: {}",
            format_double(x)
        )));
    }
    let rounded = x.round(); // half away from zero
    let limit = (1u64 << 63) as f64;
    if rounded < -limit || rounded >= limit {
        return Err(rt(format!("int64 out of range: {}", format_double(x))));
    }
    Ok(rounded as i64)
}

/// CAST of a non-NULL value to `target` (failing where BigQuery does); NULL stays NULL.
pub(crate) fn cast(v: &Value, target: &EvalType, zone: Zone) -> R<Value> {
    use EvalType as T;
    if v.is_null() {
        return Ok(Value::Null);
    }
    Ok(match (v, target) {
        (Value::Array(items), T::Array(elem)) => Value::Array(
            items
                .iter()
                .map(|x| cast(x, elem, zone))
                .collect::<R<_>>()?,
        ),
        (Value::Struct(fields), T::Struct(tf)) => {
            if fields.len() != tf.len() {
                return Err(anal("Invalid cast between structs of different sizes"));
            }
            Value::Struct(
                fields
                    .iter()
                    .zip(tf)
                    .map(|((_, x), (n, t))| Ok((n.clone(), cast(x, t, zone)?)))
                    .collect::<R<_>>()?,
            )
        }
        (Value::Int64(i), T::Int64) => Value::Int64(*i),
        (Value::Int64(i), T::Numeric) => num_value(*i as i128 * NUM_ONE)?,
        (Value::Int64(i), T::BigNumeric) => Value::BigNumeric(BigNumeric::from_i64(*i)),
        (Value::Int64(i), T::Float64) => Value::Float64(*i as f64),
        (Value::Int64(i), T::Bool) => Value::Bool(*i != 0),
        (Value::Int64(i), T::String) => Value::String(i.to_string()),
        (Value::Numeric(d), T::Numeric) => Value::Numeric(*d),
        (Value::Numeric(d), T::BigNumeric) => Value::BigNumeric(BigNumeric::from_numeric(*d)),
        (Value::Numeric(d), T::Int64) => {
            let s = d.scaled();
            let r = div_round_half_away(s, NUM_ONE);
            if r < i64::MIN as i128 || r > i64::MAX as i128 {
                return Err(rt(format!("int64 out of range: {}", format_scaled(s))));
            }
            Value::Int64(r as i64)
        }
        (Value::Numeric(d), T::Float64) => Value::Float64(scaled_to_f64(d.scaled())),
        (Value::Numeric(d), T::String) => Value::String(d.to_string()),
        (Value::BigNumeric(d), T::BigNumeric) => Value::BigNumeric(d.clone()),
        (Value::BigNumeric(d), T::Numeric) => Value::Numeric(nm::big_to_numeric(d)?),
        (Value::BigNumeric(d), T::Int64) => Value::Int64(nm::big_to_i64(d)?),
        (Value::BigNumeric(d), T::Float64) => Value::Float64(d.to_f64()),
        (Value::BigNumeric(d), T::String) => Value::String(d.to_string()),
        (Value::Float64(f), T::BigNumeric) => Value::BigNumeric(nm::big_from_f64(*f)?),
        (Value::String(s), T::BigNumeric) => Value::BigNumeric(parse_bignumeric_text(s)?),
        (Value::Float64(f), T::Float64) => Value::Float64(*f),
        (Value::Float64(f), T::Int64) => Value::Int64(float_to_int(*f)?),
        (Value::Float64(f), T::Numeric) => {
            if !f.is_finite() {
                return Err(rt(format!(
                    "Illegal conversion of non-finite floating point number to NUMERIC: {}",
                    format_double(*f)
                )));
            }
            let s = f64_to_scaled(*f)
                .and_then(|s| num_check(s).ok())
                .ok_or_else(|| rt(format!("NUMERIC out of range: {}", format_double(*f))))?;
            num_value(s)?
        }
        (Value::Float64(f), T::String) => Value::String(format_double(*f)),
        (Value::Bool(b), T::Bool) => Value::Bool(*b),
        (Value::Bool(b), T::Int64) => Value::Int64(*b as i64),
        (Value::Bool(b), T::String) => Value::String(if *b { "true" } else { "false" }.into()),
        (Value::String(s), T::String) => Value::String(s.clone()),
        (Value::String(s), T::Int64) => Value::Int64(parse_int64(s)?),
        (Value::String(s), T::Float64) => Value::Float64(parse_float64(s)?),
        (Value::String(s), T::Numeric) => num_value(parse_numeric_text(s)?)?,
        (Value::String(s), T::Bool) => Value::Bool(parse_bool(s)?),
        (Value::String(s), T::Bytes) => Value::Bytes(s.as_bytes().to_vec()),
        (Value::String(s), T::Date) => Value::Date(dt::parse_date(s)?),
        (Value::String(s), T::Datetime) => Value::Datetime(dt::parse_datetime(s)?),
        (Value::String(s), T::Time) => Value::Time(dt::parse_time(s)?),
        (Value::String(s), T::Timestamp) => Value::Timestamp(dt::parse_timestamp(s, zone)?),
        (Value::String(s), T::Interval) => Value::Interval(dt::interval_from_string(s)?),
        (Value::Bytes(b), T::Bytes) => Value::Bytes(b.clone()),
        (Value::Bytes(b), T::String) => Value::String(utf8(b)?),
        (Value::Date(d), T::Date) => Value::Date(*d),
        (Value::Date(d), T::String) => Value::String(format_date(d)),
        (Value::Date(d), T::Datetime) => Value::Datetime(d.and_hms_opt(0, 0, 0).unwrap()),
        (Value::Date(d), T::Timestamp) => Value::Timestamp(dt::check_timestamp(dt::from_civil(
            &d.and_hms_opt(0, 0, 0).unwrap(),
            zone,
        )?)?),
        (Value::Datetime(d), T::Datetime) => Value::Datetime(*d),
        (Value::Datetime(d), T::String) => Value::String(format_datetime(d)),
        (Value::Datetime(d), T::Date) => Value::Date(d.date()),
        (Value::Datetime(d), T::Time) => Value::Time(d.time()),
        (Value::Datetime(d), T::Timestamp) => {
            Value::Timestamp(dt::check_timestamp(dt::from_civil(d, zone)?)?)
        }
        (Value::Time(t), T::Time) => Value::Time(*t),
        (Value::Time(t), T::String) => Value::String(format_time(t)),
        (Value::Timestamp(m), T::Timestamp) => Value::Timestamp(*m),
        (Value::Timestamp(m), T::String) => Value::String(format_timestamp(*m, zone)?),
        (Value::Timestamp(m), T::Date) => Value::Date(dt::to_civil(*m, zone)?.date()),
        (Value::Timestamp(m), T::Datetime) => Value::Datetime(dt::to_civil(*m, zone)?),
        (Value::Timestamp(m), T::Time) => Value::Time(dt::to_civil(*m, zone)?.time()),
        (Value::Interval(i), T::Interval) => Value::Interval(*i),
        (Value::Interval(i), T::String) => Value::String(format_interval(i)),
        (Value::Json(j), T::Json) => Value::Json(j.clone()),
        (v, t) => {
            return Err(anal(format!(
                "Invalid cast from {} to {t}",
                type_name_of(v)
            )))
        }
    })
}

/// The type name of a value's tag (for messages).
pub(crate) fn type_name_of(v: &Value) -> &'static str {
    match v {
        Value::Null => "NULL",
        Value::Bool(_) => "BOOL",
        Value::Int64(_) => "INT64",
        Value::Float64(_) => "FLOAT64",
        Value::Numeric(_) => "NUMERIC",
        Value::BigNumeric(_) => "BIGNUMERIC",
        Value::String(_) => "STRING",
        Value::Bytes(_) => "BYTES",
        Value::Date(_) => "DATE",
        Value::Datetime(_) => "DATETIME",
        Value::Time(_) => "TIME",
        Value::Timestamp(_) => "TIMESTAMP",
        Value::Interval(_) => "INTERVAL",
        Value::Json(_) => "JSON",
        Value::Array(_) => "ARRAY",
        Value::Struct(_) => "STRUCT",
    }
}

/// Whether a value fits a static type (used to check table data).
pub fn value_matches_type(v: &Value, t: &EvalType) -> bool {
    match (v, t) {
        (Value::Null, _) => true,
        (_, EvalType::Other(_)) => true,
        (Value::Bool(_), EvalType::Bool)
        | (Value::Int64(_), EvalType::Int64)
        | (Value::Float64(_), EvalType::Float64)
        | (Value::Numeric(_), EvalType::Numeric)
        | (Value::BigNumeric(_), EvalType::BigNumeric)
        | (Value::String(_), EvalType::String)
        | (Value::Bytes(_), EvalType::Bytes)
        | (Value::Date(_), EvalType::Date)
        | (Value::Datetime(_), EvalType::Datetime)
        | (Value::Time(_), EvalType::Time)
        | (Value::Timestamp(_), EvalType::Timestamp)
        | (Value::Interval(_), EvalType::Interval)
        | (Value::Json(_), EvalType::Json) => true,
        (Value::Array(items), EvalType::Array(e)) => items
            .iter()
            .all(|x| !x.is_null() && value_matches_type(x, e)),
        (Value::Struct(fields), EvalType::Struct(tf)) => {
            fields.len() == tf.len()
                && fields
                    .iter()
                    .zip(tf)
                    .all(|((_, x), (_, t))| value_matches_type(x, t))
        }
        _ => false,
    }
}

/// The value with the field names of `t` (struct values carry names; a coercion renames them).
pub(crate) fn rename_struct(v: Value, t: &EvalType) -> Value {
    match (v, t) {
        (Value::Struct(fields), EvalType::Struct(tf)) if fields.len() == tf.len() => Value::Struct(
            fields
                .into_iter()
                .zip(tf)
                .map(|((_, x), (n, ft))| (n.clone(), rename_struct(x, ft)))
                .collect(),
        ),
        (Value::Array(items), EvalType::Array(e)) => {
            Value::Array(items.into_iter().map(|x| rename_struct(x, e)).collect())
        }
        (v, _) => v,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimal_wide_intermediates_match_biguint() {
        use num_bigint::BigUint;
        use num_traits::ToPrimitive;

        // Include carries beyond the top bit, and quotient overflow before
        // the SQL range check. Compare the actual limbs before rounding.
        let words = [
            0,
            1,
            99_690,
            NUM_ONE as u128,
            u64::MAX as u128,
            1 << 64,
            NUM_LIMIT as u128 - 1,
            1 << 127,
            u128::MAX - 1,
            u128::MAX,
        ];
        for a in words {
            for b in words {
                let product = mul_u128(a, b);
                let exact = BigUint::from(a) * b;
                assert_eq!((BigUint::from(product.hi) << 128usize) + product.lo, exact);
                for d in words.into_iter().filter(|&d| d != 0) {
                    let expected = (&exact / d)
                        .to_u128()
                        .map(|q| (q, (&exact % d).to_u128().unwrap()));
                    assert_eq!(divrem_u256(product, d), expected);
                }
            }
        }
    }

    #[test]
    fn decimal_boundary_rounding() {
        // For a negative input just below zero the Euclidean remainder is
        // almost 10^38. Doubling that remainder exceeds i128::MAX.
        for mode in [RoundMode::HalfAway, RoundMode::HalfEven] {
            assert_eq!(num_round_digits(-NUM_ONE, -29, mode).unwrap(), 0);
            assert!(num_round_digits(NUM_LIMIT - 1, -29, mode)
                .unwrap_err()
                .is_runtime_error());
        }
    }

    #[test]
    fn decimal_boundary_division() {
        // The truncated scaled quotient is u128::MAX with remainder 51050,
        // above half of 99690. Rounding must report overflow, never wrap.
        let a = 33_922_749_158_348_355_422_663_814_614_872_973;
        for n in [a, -a] {
            assert!(num_div(n, 99_690).unwrap_err().is_runtime_error());
        }
    }

    #[test]
    fn decimal_boundary_exponents() {
        assert_eq!(parse_scaled("1e9223372036854775807"), None);
        assert_eq!(parse_scaled("0e9223372036854775807"), Some(0));
        assert_eq!(parse_scaled("1.1e-9223372036854775808"), Some(0));
        assert_eq!(parse_scaled("1.000000000e-9223372036854775808"), Some(0));
    }

    #[test]
    fn numeric_scaled_arithmetic() {
        let a = parse_scaled("1.5").unwrap();
        let b = parse_scaled("2.25").unwrap();
        assert_eq!(format_scaled(num_mul(a, b).unwrap()), "3.375");
        assert_eq!(
            format_scaled(num_div(parse_scaled("1").unwrap(), parse_scaled("3").unwrap()).unwrap()),
            "0.333333333"
        );
        assert_eq!(
            format_scaled(num_div(parse_scaled("2").unwrap(), parse_scaled("3").unwrap()).unwrap()),
            "0.666666667"
        );
        assert!(num_mul(parse_scaled("1e20").unwrap(), parse_scaled("1e10").unwrap()).is_err());
        assert_eq!(parse_scaled("0.0000000005"), Some(1));
        assert_eq!(parse_scaled("-0.0000000005"), Some(-1));
        assert_eq!(parse_scaled("0.00000000049"), Some(0));
        assert_eq!(parse_scaled("1e-12"), Some(0));
        assert_eq!(parse_scaled("12.3e2"), Some(1230 * NUM_ONE));
    }

    #[test]
    fn double_text() {
        assert_eq!(format_double(1.0), "1");
        assert_eq!(format_double(0.1), "0.1");
        assert_eq!(format_double(1e20), "1e+20");
        assert_eq!(format_double(1.5e-7), "1.5e-07");
        assert_eq!(format_double(123456.789), "123456.789");
        assert_eq!(format_double(0.1 + 0.2), "0.30000000000000004");
        assert_eq!(format_double(-0.0), "-0");
        assert_eq!(fmt_e(12345.678, 2, false), "1.23e+04");
    }

    #[test]
    fn float_to_numeric_rounds_half_away() {
        assert_eq!(f64_to_scaled(1.0 / 1024.0), Some(976_563));
        assert_eq!(f64_to_scaled(-1.0 / 1024.0), Some(-976_563));
        assert_eq!(f64_to_scaled(0.1), Some(100_000_000));
    }
}

//! Comparing the reference implementation's typed rows with the rows the shipped backend returns.
//!
//! Rules (documented in `docs/googlesql-duckdb-translation.md`):
//!
//! * The column count must match and each DuckDB column type must belong to the expected type's
//!   family. This is checked on empty results too. Column names are not compared.
//! * Rows of a `known order` result compare as a list. Other results compare as a bag: every
//!   expected row must be matched by a distinct actual row, so a lost or extra duplicate is a
//!   mismatch. Arrays inside values follow their own order marker the same way.
//! * Values compare exactly by type. DOUBLE is equal within 4 units in the last place (the
//!   compliance `FloatMargin::UlpMargin(4)`), NaN equals NaN and `0.0` equals `-0.0`.
//! * Allowances are compliance-only and are counted, never silent: `null_array_as_empty` (BigQuery
//!   returns a NULL array as an empty one), `narrower_integer` and `wider_integer` (a DuckDB integer
//!   type other than BIGINT for INT64), `decimal_for_bignumeric`.
//! * `strict` reads the cells in the forms the backend promises (INT64 as a number, BOOL as a
//!   boolean, DOUBLE as a number or `"NaN"`/`"Infinity"`, everything else as text). Text mode reads
//!   every scalar from DuckDB's own text, as an independent decoder for localisation.

use std::collections::BTreeSet;

use kumosql_duckdb::{Cell, Column as DuckColumn, Rows};
use kumosql_googlesql_fixtures::types::{FixtureType, Scalar};
use kumosql_googlesql_fixtures::value::{Decimal, Order, RowSet, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// The cell forms the shipped decoder promises.
    Strict,
    /// Every scalar read from DuckDB's text (`CAST(.. AS VARCHAR)`).
    Text,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Match {
        allowances: BTreeSet<&'static str>,
    },
    /// A column count or type family differs.
    Schema(String),
    /// The rows or values differ.
    Rows(String),
    /// A value came back in a form that cannot be read exactly.
    ConversionLoss(String),
    /// The comparator does not read this result (a raw type, a value table, a row limit).
    NotCompared(String),
}

impl Verdict {
    pub fn is_match(&self) -> bool {
        matches!(self, Verdict::Match { .. })
    }
}

struct Cx {
    mode: Mode,
    allowances: BTreeSet<&'static str>,
    loss: Option<String>,
    unread: Option<String>,
}

// ----------------------------------------------------------------------------------- types

fn base(type_name: &str) -> String {
    let t = type_name.trim().to_ascii_uppercase();
    t.split('(').next().unwrap_or("").trim().to_string()
}

/// Splits `STRUCT(a T, b U)` / `T[]` text one level.
enum DuckShape {
    Scalar(String),
    List(String),
    Struct(Vec<(String, String)>),
    Other,
}

fn shape(type_name: &str) -> DuckShape {
    let t = type_name.trim();
    if let Some(inner) = t.strip_suffix("[]") {
        return DuckShape::List(inner.to_string());
    }
    if t.ends_with(']') {
        return DuckShape::Other;
    }
    let upper = t.to_ascii_uppercase();
    if upper.starts_with("STRUCT(") && t.ends_with(')') {
        let inner = &t[7..t.len() - 1];
        let mut fields = Vec::new();
        for part in split_top(inner) {
            let part = part.trim();
            let (name, rest) = if let Some(rest) = part.strip_prefix('"') {
                let mut name = String::new();
                let mut chars = rest.char_indices().peekable();
                let mut end = rest.len();
                while let Some((i, c)) = chars.next() {
                    if c == '"' {
                        if chars.peek().map(|(_, c)| *c) == Some('"') {
                            name.push('"');
                            chars.next();
                        } else {
                            end = i + 1;
                            break;
                        }
                    } else {
                        name.push(c);
                    }
                }
                (name, rest[end..].trim().to_string())
            } else {
                match part.split_once(' ') {
                    Some((n, r)) => (n.to_string(), r.trim().to_string()),
                    None => return DuckShape::Other,
                }
            };
            fields.push((name, rest));
        }
        return DuckShape::Struct(fields);
    }
    if upper.starts_with("MAP(") || upper.starts_with("UNION(") {
        return DuckShape::Other;
    }
    DuckShape::Scalar(base(t))
}

fn split_top(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut quoted = false;
    let mut current = String::new();
    for c in text.chars() {
        match c {
            '"' => quoted = !quoted,
            '(' | '[' if !quoted => depth += 1,
            ')' | ']' if !quoted => depth -= 1,
            ',' if !quoted && depth == 0 => {
                parts.push(std::mem::take(&mut current));
                continue;
            }
            _ => {}
        }
        current.push(c);
    }
    if !current.trim().is_empty() {
        parts.push(current);
    }
    parts
}

const INTEGERS: &[&str] = &[
    "TINYINT",
    "SMALLINT",
    "INTEGER",
    "INT",
    "UTINYINT",
    "USMALLINT",
    "UINTEGER",
];
const WIDE_INTEGERS: &[&str] = &["HUGEINT", "UBIGINT", "UHUGEINT", "BIGNUM", "VARINT"];

/// Whether DuckDB type `duck` can carry expected type `want`; allowances go to `cx`.
fn type_fits(want: &FixtureType, duck: &str, cx: &mut Cx) -> Result<(), String> {
    let mismatch = || Err(format!("expected {want}, DuckDB returned {duck}"));
    match (want, shape(duck)) {
        (FixtureType::Scalar(s), DuckShape::Scalar(b)) => {
            let ok = match s {
                Scalar::Int64 => {
                    if b == "BIGINT" {
                        true
                    } else if INTEGERS.contains(&b.as_str()) {
                        cx.allowances.insert("narrower_integer");
                        true
                    } else if WIDE_INTEGERS.contains(&b.as_str()) {
                        cx.allowances.insert("wider_integer");
                        true
                    } else {
                        false
                    }
                }
                Scalar::Bool => b == "BOOLEAN",
                Scalar::Double => b == "DOUBLE",
                Scalar::Numeric => b == "DECIMAL",
                Scalar::BigNumeric => {
                    if b == "DECIMAL" {
                        cx.allowances.insert("decimal_for_bignumeric");
                    }
                    b == "DECIMAL"
                }
                Scalar::String => b == "VARCHAR",
                Scalar::Bytes => b == "BLOB",
                Scalar::Date => b == "DATE",
                Scalar::Time => b == "TIME",
                Scalar::Datetime => ["TIMESTAMP", "TIMESTAMP_S", "TIMESTAMP_MS", "TIMESTAMP_NS"]
                    .contains(&b.as_str()),
                Scalar::Timestamp => b == "TIMESTAMP WITH TIME ZONE" || b == "TIMESTAMPTZ",
                Scalar::Interval => b == "INTERVAL",
                _ => return Err(format!("the result type {want} is not compared")),
            };
            if ok {
                Ok(())
            } else {
                mismatch()
            }
        }
        (FixtureType::Array(Some(elem)), DuckShape::List(inner)) => type_fits(elem, &inner, cx),
        (FixtureType::Array(None), DuckShape::List(_)) => Ok(()),
        (FixtureType::Struct(fields), DuckShape::Struct(duck_fields)) => {
            if fields.len() != duck_fields.len() {
                return mismatch();
            }
            for (f, (_, t)) in fields.iter().zip(&duck_fields) {
                type_fits(&f.ty, t, cx)?;
            }
            Ok(())
        }
        _ => mismatch(),
    }
}

// ---------------------------------------------------------------------------------- values

fn ulp_equal(a: f64, b: f64) -> bool {
    if a.is_nan() || b.is_nan() {
        return a.is_nan() && b.is_nan();
    }
    if a == b {
        return true;
    }
    if a.is_infinite() || b.is_infinite() || a.signum() != b.signum() {
        return false;
    }
    let (x, y) = (a.to_bits() as i64, b.to_bits() as i64);
    (x - y).abs() <= 4
}

fn parse_float_text(text: &str) -> Option<f64> {
    match text.trim() {
        "NaN" | "nan" | "-nan" => Some(f64::NAN),
        "Infinity" | "inf" | "+inf" | "infinity" => Some(f64::INFINITY),
        "-Infinity" | "-inf" | "-infinity" => Some(f64::NEG_INFINITY),
        t => t.parse().ok(),
    }
}

fn parse_date(text: &str) -> Option<(i32, u32, u32)> {
    let mut parts = text.splitn(3, '-');
    let y = parts.next()?.parse().ok()?;
    let m = parts.next()?.parse().ok()?;
    let d = parts.next()?.parse().ok()?;
    Some((y, m, d))
}

/// `HH:MM:SS[.f]` as microseconds of the day; `None` when it has digits below microseconds.
fn parse_time(text: &str) -> Option<u64> {
    let (hms, frac) = text.split_once('.').unwrap_or((text, ""));
    let mut parts = hms.split(':');
    let h: u64 = parts.next()?.parse().ok()?;
    let m: u64 = parts.next()?.parse().ok()?;
    let s: u64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || frac.len() > 6 || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let micros: u64 = if frac.is_empty() {
        0
    } else {
        format!("{frac:0<6}").parse().ok()?
    };
    Some(((h * 60 + m) * 60 + s) * 1_000_000 + micros)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `YYYY-MM-DD[T ]HH:MM:SS[.f]` as (date, micros of day).
fn parse_datetime(text: &str) -> Option<((i32, u32, u32), u64)> {
    let (d, t) = text.split_once(['T', ' '])?;
    Some((parse_date(d)?, parse_time(t)?))
}

/// An instant as microseconds since the epoch, from `...Z`, `...+00` or `...+00:00` text.
fn parse_timestamp(text: &str) -> Option<i128> {
    let body = ["+00:00", "+00", "Z"]
        .iter()
        .find_map(|s| text.strip_suffix(s))?;
    let ((y, m, d), micros) = parse_datetime(body)?;
    Some(i128::from(days_from_civil(i64::from(y), m, d)) * 86_400_000_000 + i128::from(micros))
}

/// DuckDB's text for an instant at any offset (`2014-01-01 00:00:01-08`, `...+05:30`), as
/// microseconds since the epoch. Text mode only: a session in another zone prints its offset.
fn parse_timestamp_any_offset(text: &str) -> Option<i128> {
    if let Some(utc) = parse_timestamp(text) {
        return Some(utc);
    }
    let at = text.rfind(['+', '-']).filter(|&i| i > 10)?;
    let (body, offset) = text.split_at(at);
    let sign: i128 = if offset.starts_with('-') { -1 } else { 1 };
    let (h, m) = offset[1..].split_once(':').unwrap_or((&offset[1..], "0"));
    let minutes: i128 = h.parse::<i128>().ok()? * 60 + m.parse::<i128>().ok()?;
    let ((y, mo, d), micros) = parse_datetime(body)?;
    let local =
        i128::from(days_from_civil(i64::from(y), mo, d)) * 86_400_000_000 + i128::from(micros);
    Some(local - sign * minutes * 60_000_000)
}

/// DuckDB interval text (`1 year 2 months 3 days 04:05:06.5`) as (months, days, micros).
fn parse_interval(text: &str) -> Option<(i64, i64, i128)> {
    let (mut months, mut days, mut micros) = (0i64, 0i64, 0i128);
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut i = 0;
    while i < words.len() {
        let w = words[i];
        if w.contains(':') {
            let (neg, t) = match w.strip_prefix('-') {
                Some(t) => (true, t),
                None => (false, w),
            };
            let (hms, frac) = t.split_once('.').unwrap_or((t, ""));
            let parts: Vec<&str> = hms.split(':').collect();
            if parts.len() != 3 || frac.len() > 6 {
                return None;
            }
            let h: i128 = parts[0].parse().ok()?;
            let m: i128 = parts[1].parse().ok()?;
            let s: i128 = parts[2].parse().ok()?;
            let f: i128 = if frac.is_empty() {
                0
            } else {
                format!("{frac:0<6}").parse().ok()?
            };
            let v = ((h * 60 + m) * 60 + s) * 1_000_000 + f;
            micros += if neg { -v } else { v };
            i += 1;
            continue;
        }
        let n: i64 = w.parse().ok()?;
        let unit = words.get(i + 1)?.trim_end_matches('s');
        match unit {
            "year" => months += n * 12,
            "mon" | "month" => months += n,
            "day" => days += n,
            _ => return None,
        }
        i += 2;
    }
    Some((months, days, micros))
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = 0u32;
    let mut bits = 0;
    for c in text.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

/// DuckDB's text for a BLOB: printable ASCII as is, other bytes as `\xHH`.
fn blob_text_decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && bytes.get(i + 1) == Some(&b'x') {
            let h = std::str::from_utf8(bytes.get(i + 2..i + 4)?).ok()?;
            out.push(u8::from_str_radix(h, 16).ok()?);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Some(out)
}

impl Cx {
    fn lose(&mut self, what: String) -> bool {
        self.loss.get_or_insert(what);
        false
    }

    fn unread(&mut self, what: String) -> bool {
        self.unread.get_or_insert(what);
        false
    }

    /// Whether `cell` is the expected `value` of type `ty`.
    fn value(&mut self, ty: &FixtureType, value: &Value, cell: &Cell, nested: bool) -> bool {
        if let (Value::Null, Cell::Null) = (value, cell) {
            return true;
        }
        // BigQuery returns a NULL array as an empty one.
        if let FixtureType::Array(_) = ty {
            let empty_expected = matches!(value, Value::Array(a) if a.elements.is_empty());
            let empty_actual = matches!(cell, Cell::List(items) if items.is_empty());
            if (matches!(value, Value::Null) && empty_actual)
                || (empty_expected && matches!(cell, Cell::Null))
            {
                self.allowances.insert("null_array_as_empty");
                return true;
            }
        }
        if matches!(value, Value::Null) || matches!(cell, Cell::Null) {
            return false;
        }
        let text_mode = self.mode == Mode::Text && !nested;
        match (ty, value) {
            (_, Value::Raw { type_name, .. }) => self.unread(format!("a raw {type_name} value")),
            (_, Value::Bool(b)) => match cell {
                Cell::Bool(c) => b == c,
                Cell::Str(t) if text_mode => t == if *b { "true" } else { "false" },
                other => self.lose(format!("BOOL came back as {other:?}")),
            },
            (_, Value::Int(i)) => match cell {
                Cell::Int(c) => i128::from(*c) == *i,
                Cell::Str(t) => match t.parse::<i128>() {
                    // text is promised only for values beyond 64 bits
                    Ok(c) if text_mode || i64::try_from(c).is_err() => c == *i,
                    Ok(_) => self.lose(format!("INT64 came back as text {t:?}")),
                    Err(_) => self.lose(format!("INT64 came back as {t:?}")),
                },
                other => self.lose(format!("INT64 came back as {other:?}")),
            },
            (_, Value::Double(f)) => match cell {
                Cell::Float(c) => ulp_equal(*f, *c),
                Cell::Int(c) => ulp_equal(*f, *c as f64),
                Cell::Str(t) => match parse_float_text(t) {
                    Some(c) if text_mode || !c.is_finite() => ulp_equal(*f, c),
                    _ => self.lose(format!("DOUBLE came back as text {t:?}")),
                },
                other => self.lose(format!("DOUBLE came back as {other:?}")),
            },
            (_, Value::Float(f)) => match cell {
                Cell::Float(c) => (*c as f32) == *f || (f.is_nan() && c.is_nan()),
                other => self.lose(format!("FLOAT came back as {other:?}")),
            },
            (_, Value::Numeric(d) | Value::BigNumeric(d)) => match cell {
                Cell::Str(t) => match Decimal::parse(t) {
                    Some(c) => c == *d,
                    None => self.lose(format!("NUMERIC came back as {t:?}")),
                },
                Cell::Int(c) if nested => Decimal::parse(&c.to_string()).as_ref() == Some(d),
                Cell::Float(c) if nested => {
                    // DuckDB writes a DECIMAL inside JSON as a number: exact only when it reads back
                    if Decimal::parse(&format!("{c}")).as_ref() == Some(d) {
                        self.allowances.insert("nested_decimal_as_json_number");
                        true
                    } else {
                        self.lose(format!(
                            "a NUMERIC inside a nested value came back as the JSON number {c}"
                        ))
                    }
                }
                other => self.lose(format!("NUMERIC came back as {other:?}")),
            },
            (_, Value::String(s)) => match cell {
                Cell::Str(t) => t == s,
                other => self.lose(format!("STRING came back as {other:?}")),
            },
            (_, Value::Bytes(b)) => match cell {
                Cell::Str(t) => {
                    if nested {
                        return self.lose(
                            "BYTES inside a nested value came back as DuckDB text, not base64"
                                .into(),
                        );
                    }
                    let decoded = if text_mode {
                        blob_text_decode(t)
                    } else {
                        base64_decode(t)
                    };
                    match decoded {
                        Some(c) => c == *b,
                        None => self.lose(format!("BYTES came back as {t:?}")),
                    }
                }
                other => self.lose(format!("BYTES came back as {other:?}")),
            },
            (_, Value::Date(d)) => match cell {
                Cell::Str(t) => match parse_date(t) {
                    Some(c) => c == (d.year, d.month, d.day),
                    None => self.lose(format!("DATE came back as {t:?}")),
                },
                other => self.lose(format!("DATE came back as {other:?}")),
            },
            (_, Value::Time(tm)) => match cell {
                Cell::Str(t) => match parse_time(t) {
                    Some(c) => {
                        tm.picos.is_multiple_of(1_000_000)
                            && c == ((u64::from(tm.hour) * 60 + u64::from(tm.minute)) * 60
                                + u64::from(tm.second))
                                * 1_000_000
                                + tm.picos / 1_000_000
                    }
                    None => self.lose(format!("TIME came back as {t:?}")),
                },
                other => self.lose(format!("TIME came back as {other:?}")),
            },
            (_, Value::Datetime { date, time }) => match cell {
                Cell::Str(t) => match parse_datetime(t) {
                    Some((d, c)) => {
                        d == (date.year, date.month, date.day)
                            && time.picos.is_multiple_of(1_000_000)
                            && c == ((u64::from(time.hour) * 60 + u64::from(time.minute)) * 60
                                + u64::from(time.second))
                                * 1_000_000
                                + time.picos / 1_000_000
                    }
                    None => self.lose(format!("DATETIME came back as {t:?}")),
                },
                other => self.lose(format!("DATETIME came back as {other:?}")),
            },
            (_, Value::Timestamp(ts)) => match cell {
                Cell::Str(t) => match if text_mode {
                    parse_timestamp_any_offset(t)
                } else {
                    parse_timestamp(t)
                } {
                    Some(c) => {
                        ts.picos.is_multiple_of(1_000_000)
                            && c == i128::from(ts.unix_seconds) * 1_000_000
                                + i128::from(ts.picos / 1_000_000)
                    }
                    None => self.lose(format!("TIMESTAMP came back as {t:?}")),
                },
                other => self.lose(format!("TIMESTAMP came back as {other:?}")),
            },
            (_, Value::Interval(iv)) => match cell {
                Cell::Str(t) => match parse_interval(t) {
                    Some(c) => {
                        iv.picos % 1_000_000 == 0 && c == (iv.months, iv.days, iv.picos / 1_000_000)
                    }
                    None => self.lose(format!("INTERVAL came back as {t:?}")),
                },
                other => self.lose(format!("INTERVAL came back as {other:?}")),
            },
            (FixtureType::Array(elem), Value::Array(array)) => {
                let elem = elem
                    .as_deref()
                    .or(array.own_type.as_ref().and_then(|t| match t {
                        FixtureType::Array(Some(e)) => Some(&**e),
                        _ => None,
                    }));
                let Some(elem) = elem else {
                    return self.unread("an array whose element type is unknown".into());
                };
                let Cell::List(items) = cell else {
                    return self.lose(format!("ARRAY came back as {cell:?}"));
                };
                self.sequence(elem, &array.elements, items, array.order == Order::Known)
            }
            (FixtureType::Struct(fields), Value::Struct(values)) => {
                let Cell::Map(items) = cell else {
                    return self.lose(format!("STRUCT came back as {cell:?}"));
                };
                if items.len() != values.len() || fields.len() != values.len() {
                    return false;
                }
                fields
                    .iter()
                    .zip(values)
                    .zip(items)
                    .all(|((f, v), (_, c))| self.value(&f.ty, v, c, true))
            }
            (ty, v) => self.unread(format!("a {v:?} value of type {ty}")),
        }
    }

    /// Elements in order, or as a bag: each expected element matched by a distinct actual one.
    fn sequence(
        &mut self,
        elem: &FixtureType,
        want: &[Value],
        got: &[Cell],
        ordered: bool,
    ) -> bool {
        if want.len() != got.len() {
            return false;
        }
        if ordered {
            return want
                .iter()
                .zip(got)
                .all(|(w, g)| self.value(elem, w, g, true));
        }
        let mut used = vec![false; got.len()];
        'outer: for w in want {
            for (j, g) in got.iter().enumerate() {
                if !used[j] && self.value(elem, w, g, true) {
                    used[j] = true;
                    continue 'outer;
                }
            }
            return false;
        }
        true
    }

    fn row(&mut self, types: &[FixtureType], want: &[Value], got: &[Cell]) -> bool {
        want.len() == got.len()
            && types
                .iter()
                .zip(want)
                .zip(got)
                .all(|((t, w), g)| self.value(t, w, g, false))
    }
}

fn show_row(row: &[Cell]) -> String {
    let text = format!("{row:?}");
    if text.chars().count() > 160 {
        format!("{}...", text.chars().take(157).collect::<String>())
    } else {
        text
    }
}

/// Compares `expected` with `actual` columns and rows.
pub fn compare(
    expected: &RowSet,
    columns: &[DuckColumn],
    rows: &[Vec<Cell>],
    truncated: bool,
    mode: Mode,
) -> Verdict {
    let mut cx = Cx {
        mode,
        allowances: BTreeSet::new(),
        loss: None,
        unread: None,
    };
    if truncated {
        return Verdict::NotCompared("the result passed the row limit".into());
    }
    if expected.value_table {
        return Verdict::NotCompared("a value-table result".into());
    }
    if expected.columns.len() != columns.len() {
        return Verdict::Schema(format!(
            "expected {} columns, DuckDB returned {}",
            expected.columns.len(),
            columns.len()
        ));
    }
    let types: Vec<FixtureType> = expected
        .columns
        .iter()
        .map(|c| c.resolved_type.clone())
        .collect();
    for (t, c) in types.iter().zip(columns) {
        if let Err(why) = type_fits(t, &c.type_name, &mut cx) {
            return if why.contains("is not compared") {
                Verdict::NotCompared(why)
            } else {
                Verdict::Schema(why)
            };
        }
    }
    let ordered = expected.order == Order::Known;
    let mut ok = expected.rows.len() == rows.len();
    let mut detail = format!(
        "expected {} rows, DuckDB returned {}",
        expected.rows.len(),
        rows.len()
    );
    if ok {
        if ordered {
            for (i, (w, g)) in expected.rows.iter().zip(rows).enumerate() {
                if !cx.row(&types, w, g) {
                    ok = false;
                    detail = format!("row {i} differs: DuckDB returned {}", show_row(g));
                    break;
                }
            }
        } else {
            let mut used = vec![false; rows.len()];
            'outer: for (i, w) in expected.rows.iter().enumerate() {
                for (j, g) in rows.iter().enumerate() {
                    if !used[j] && cx.row(&types, w, g) {
                        used[j] = true;
                        continue 'outer;
                    }
                }
                ok = false;
                let extra = rows
                    .iter()
                    .zip(&used)
                    .find(|(_, u)| !**u)
                    .map(|(r, _)| show_row(r));
                detail = format!(
                    "expected row {i} has no match in the bag{}",
                    extra
                        .map(|e| format!("; an unmatched DuckDB row is {e}"))
                        .unwrap_or_default()
                );
                break;
            }
        }
    }
    if ok {
        return Verdict::Match {
            allowances: cx.allowances,
        };
    }
    if let Some(why) = cx.unread {
        return Verdict::NotCompared(why);
    }
    if let Some(why) = cx.loss {
        return Verdict::ConversionLoss(why);
    }
    Verdict::Rows(detail)
}

/// [`compare`] on a whole result.
pub fn compare_rows(expected: &RowSet, actual: &Rows, mode: Mode) -> Verdict {
    compare(
        expected,
        &actual.columns,
        &actual.rows,
        actual.truncated,
        mode,
    )
}

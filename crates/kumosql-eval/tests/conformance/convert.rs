//! Independent conversion of printed fixture values into the evaluator's types.
//!
//! Every input table comes from the printed rows of a `[prepare_database]` block, decoded by
//! `kumosql-googlesql-fixtures`. Nothing here calls the evaluator, so the inputs never depend on
//! the engine being scored. A value or type the evaluator cannot represent exactly is refused with
//! a reason; it is never rounded, truncated or approximated.

use chrono::{NaiveDate, NaiveDateTime, NaiveTime};
use kumosql_eval::{BigNumeric, EvalType, Interval, Numeric, Table, Value as EV};
use kumosql_googlesql_fixtures::types::{FixtureType, Scalar};
use kumosql_googlesql_fixtures::value::{Date, RowSet, Time, Value as FV};

const PICOS_PER_MICRO: u64 = 1_000_000;

/// The evaluator type of a printed type, or why there is none.
///
/// A bare `ARRAY<>` (an array column whose element type no value carried) has no evaluator type.
pub fn eval_type(t: &FixtureType) -> Result<EvalType, String> {
    Ok(match t {
        FixtureType::Scalar(s) => match s {
            Scalar::Int64 => EvalType::Int64,
            Scalar::Bool => EvalType::Bool,
            Scalar::Double => EvalType::Float64,
            Scalar::Numeric => EvalType::Numeric,
            Scalar::BigNumeric => EvalType::BigNumeric,
            Scalar::String => EvalType::String,
            Scalar::Bytes => EvalType::Bytes,
            Scalar::Date => EvalType::Date,
            Scalar::Time => EvalType::Time,
            Scalar::Datetime => EvalType::Datetime,
            Scalar::Timestamp => EvalType::Timestamp,
            Scalar::Interval => EvalType::Interval,
            other => {
                return Err(format!(
                    "type {} has no evaluator value",
                    other.printed_name()
                ))
            }
        },
        FixtureType::Array(Some(elem)) => EvalType::Array(Box::new(eval_type(elem)?)),
        FixtureType::Array(None) => return Err("ARRAY<> without an element type".into()),
        FixtureType::Struct(fields) => EvalType::Struct(
            fields
                .iter()
                .map(|f| Ok((f.name.clone(), eval_type(&f.ty)?)))
                .collect::<Result<_, String>>()?,
        ),
        FixtureType::Parameterized { name, .. } => {
            return Err(format!("type {name}<...> has no evaluator value"))
        }
    })
}

fn date(d: &Date) -> Result<NaiveDate, String> {
    NaiveDate::from_ymd_opt(d.year, d.month, d.day)
        .ok_or_else(|| format!("date {}-{}-{} out of range", d.year, d.month, d.day))
}

fn micros_of(picos: u64) -> Result<u32, String> {
    if !picos.is_multiple_of(PICOS_PER_MICRO) {
        return Err("digits below microseconds".into());
    }
    u32::try_from(picos / PICOS_PER_MICRO).map_err(|_| "fraction out of range".into())
}

fn time(t: &Time) -> Result<NaiveTime, String> {
    if t.second >= 60 {
        return Err("a leap second".into());
    }
    NaiveTime::from_hms_micro_opt(t.hour, t.minute, t.second, micros_of(t.picos)?)
        .ok_or_else(|| "time out of range".into())
}

/// The evaluator value of a printed value of type `t`, or why there is none.
pub fn eval_value(v: &FV, t: &EvalType) -> Result<EV, String> {
    Ok(match (v, t) {
        (FV::Null, _) => EV::Null,
        (FV::Bool(b), EvalType::Bool) => EV::Bool(*b),
        (FV::Int(i), EvalType::Int64) => {
            EV::Int64(i64::try_from(*i).map_err(|_| format!("{i} is not an INT64"))?)
        }
        (FV::Double(x), EvalType::Float64) => EV::Float64(*x),
        (FV::Numeric(d), EvalType::Numeric) => EV::Numeric(d.to_string().parse::<Numeric>()?),
        (FV::BigNumeric(d), EvalType::BigNumeric) => {
            EV::BigNumeric(d.to_string().parse::<BigNumeric>()?)
        }
        (FV::String(s), EvalType::String) => EV::String(s.clone()),
        (FV::Bytes(b), EvalType::Bytes) => EV::Bytes(b.clone()),
        (FV::Date(d), EvalType::Date) => EV::Date(date(d)?),
        (FV::Time(x), EvalType::Time) => EV::Time(time(x)?),
        (FV::Datetime { date: d, time: x }, EvalType::Datetime) => {
            EV::Datetime(NaiveDateTime::new(date(d)?, time(x)?))
        }
        (FV::Timestamp(ts), EvalType::Timestamp) => {
            let micros = i64::from(micros_of(ts.picos)?);
            EV::Timestamp(
                ts.unix_seconds
                    .checked_mul(1_000_000)
                    .and_then(|s| s.checked_add(micros))
                    .ok_or("timestamp out of range")?,
            )
        }
        (FV::Interval(i), EvalType::Interval) => {
            if i.picos % i128::from(PICOS_PER_MICRO) != 0 {
                return Err("digits below microseconds".into());
            }
            let micros = i64::try_from(i.picos / i128::from(PICOS_PER_MICRO))
                .map_err(|_| "interval out of range".to_string())?;
            EV::Interval(Interval::new(i.months, i.days, micros))
        }
        (FV::Array(a), EvalType::Array(elem)) => EV::Array(
            a.elements
                .iter()
                .map(|e| eval_value(e, elem))
                .collect::<Result<_, _>>()?,
        ),
        (FV::Struct(values), EvalType::Struct(fields)) if values.len() == fields.len() => {
            EV::Struct(
                values
                    .iter()
                    .zip(fields)
                    .map(|(v, (n, t))| Ok((n.clone(), eval_value(v, t)?)))
                    .collect::<Result<_, String>>()?,
            )
        }
        (FV::Raw { type_name, .. }, _) => {
            return Err(format!("{type_name} value kept as raw text"))
        }
        (other, t) => return Err(format!("value {other:?} does not fit type {t}")),
    })
}

/// A typed evaluator table from a preparation block's printed rows.
pub fn table(rows: &RowSet) -> Result<Table, String> {
    if rows.value_table {
        return Err("a value table".into());
    }
    let mut columns = Vec::with_capacity(rows.columns.len());
    for (i, c) in rows.columns.iter().enumerate() {
        let name = c
            .name
            .clone()
            .ok_or_else(|| format!("column {} has no name", i + 1))?;
        let ty = eval_type(&c.resolved_type).map_err(|e| format!("column {name}: {e}"))?;
        columns.push((name, ty));
    }
    let mut out = Vec::with_capacity(rows.rows.len());
    for row in &rows.rows {
        if row.len() != columns.len() {
            return Err("a row with the wrong number of values".into());
        }
        out.push(
            row.iter()
                .zip(&columns)
                .map(|(v, (name, t))| eval_value(v, t).map_err(|e| format!("column {name}: {e}")))
                .collect::<Result<Vec<_>, _>>()?,
        );
    }
    let table = Table::new(columns, out);
    table.validate().map_err(|e| e.to_string())?;
    Ok(table)
}

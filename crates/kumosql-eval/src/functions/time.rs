//! Dates and times: constructors, the clock, `*_ADD`/`*_SUB`/`*_DIFF`/`*_TRUNC`, LAST_DAY, EXTRACT, FORMAT_* and
//! PARSE_*, Unix times, GENERATE_DATE_ARRAY / GENERATE_TIMESTAMP_ARRAY and the INTERVAL functions.

use chrono::NaiveDate;
use kumosql_sql::{Expr, Literal};

use super::{bad_signature, date_part, Call};
use crate::datetime::{self as dt, Zone};
use crate::engine::{Compiler, Cx};
use crate::error::{anal, rt, unsup};
use crate::runtime::{lift_n, CExpr, Env, Lit, R};
use crate::types::EvalType;
use crate::value::{self as v, Interval, Value};

const DATE_PARTS: [&str; 5] = ["DAY", "WEEK", "MONTH", "QUARTER", "YEAR"];
const SUB_DAY: [&str; 5] = ["MICROSECOND", "MILLISECOND", "SECOND", "MINUTE", "HOUR"];
const DIFF_DATE_PARTS: [&str; 7] = [
    "DAY", "WEEK", "ISOWEEK", "MONTH", "QUARTER", "YEAR", "ISOYEAR",
];

/// `value` as `target`; `extended` kinds are signatures only some engines have (declined).
fn typed(
    c: &Compiler,
    value: &CExpr,
    target: &EvalType,
    what: &str,
    extended: &[EvalType],
) -> R<CExpr> {
    if extended.contains(&value.ty) && value.lit != Lit::Null {
        return Err(unsup(format!("{what} of a {}", value.ty)));
    }
    c.coerce(value, target, what).map_err(|_| {
        anal(format!(
            "No matching signature for function {what} for argument type: {}",
            value.ty
        ))
    })
}

fn zone_of(env: &Env, z: Option<&Value>) -> R<Zone> {
    match z {
        Some(Value::String(name)) => dt::zone(name),
        _ => Ok(env.ctx.zone),
    }
}

fn zones(c: &Compiler, call: &Call, cx: &Cx, from: usize) -> R<Vec<CExpr>> {
    (from..call.len())
        .map(|i| c.coerce(&call.arg(c, i, cx)?, &EvalType::String, "time zone"))
        .collect()
}

/// The `INTERVAL n PART` argument of `*_ADD` and friends: its count expression and part.
fn interval_arg<'a>(e: &'a Expr, what: &str) -> R<(&'a Expr, String)> {
    match e.unnested() {
        Expr::Literal(Literal::Interval(i)) if i.trailing.is_none() => {
            Ok((&i.value, i.leading.to_ascii_uppercase()))
        }
        Expr::Literal(Literal::Interval(_)) => Err(unsup(format!("{what} with an INTERVAL range"))),
        _ => Err(unsup(format!(
            "{what} with a step that is not a written INTERVAL"
        ))),
    }
}

fn count_expr(c: &Compiler, e: &Expr, cx: &Cx, call: &Call) -> R<CExpr> {
    let what = &call.name;
    if let Expr::Literal(Literal::String(s)) = e {
        let t = s.value.trim();
        if !t
            .chars()
            .enumerate()
            .all(|(i, ch)| ch.is_ascii_digit() || (i == 0 && (ch == '+' || ch == '-')))
            || t.is_empty()
        {
            return Err(anal(format!("INTERVAL value for {what} must be an INT64")));
        }
        let n: i64 = t
            .parse()
            .map_err(|_| anal(format!("INTERVAL value {t} out of INT64 range")))?;
        return Ok(CExpr::constant(EvalType::Int64, Value::Int64(n)));
    }
    let value = call.compile_arg(c, e, cx)?;
    c.coerce(
        &value,
        &EvalType::Int64,
        &format!("INTERVAL value for {what}"),
    )
}

fn strict(t: EvalType, args: &[CExpr], f: impl Fn(&Env, &[Value]) -> R<Value> + 'static) -> CExpr {
    lift_n(args, t, move |values, env| f(env, &values))
}

fn date_of(v: &Value) -> NaiveDate {
    match v {
        Value::Date(d) => *d,
        Value::Datetime(d) => d.date(),
        _ => NaiveDate::from_ymd_opt(1970, 1, 1).unwrap(),
    }
}

pub(crate) fn call(c: &Compiler, call: &Call, cx: &Cx) -> R<Option<CExpr>> {
    let name = call.name.as_str();
    Ok(Some(match name {
        "DATE" => {
            if call.len() == 3 {
                let ints = (0..3)
                    .map(|i| c.coerce(&call.arg(c, i, cx)?, &EvalType::Int64, "DATE argument"))
                    .collect::<R<Vec<_>>>()?;
                return Ok(Some(strict(EvalType::Date, &ints, |_, v| {
                    let (y, m, d) = (
                        v[0].as_i64().unwrap(),
                        v[1].as_i64().unwrap(),
                        v[2].as_i64().unwrap(),
                    );
                    let bad = || rt(format!("Invalid DATE value: {y}-{m}-{d}"));
                    if !(1..=9999).contains(&y) {
                        return Err(bad());
                    }
                    let date = NaiveDate::from_ymd_opt(
                        y as i32,
                        u32::try_from(m).map_err(|_| bad())?,
                        u32::try_from(d).map_err(|_| bad())?,
                    )
                    .ok_or_else(bad)?;
                    Ok(Value::Date(date))
                })));
            }
            call.arity(1, 2)?;
            let first = call.arg(c, 0, cx)?;
            if first.lit == Lit::Null {
                return Err(unsup("DATE(NULL)"));
            }
            match first.ty {
                EvalType::Datetime => {
                    if call.len() == 2 {
                        return Err(anal("DATE(DATETIME, time zone) does not exist"));
                    }
                    strict(EvalType::Date, &[first], |_, v| {
                        Ok(Value::Date(date_of(&v[0])))
                    })
                }
                EvalType::String | EvalType::Timestamp => {
                    let first = if first.ty == EvalType::String {
                        if first.lit != Lit::Literal {
                            return Err(unsup("DATE of a non-literal STRING"));
                        }
                        c.coerce(&first, &EvalType::Timestamp, "DATE argument")?
                    } else {
                        first
                    };
                    let mut all = vec![first];
                    all.extend(zones(c, call, cx, 1)?);
                    strict(EvalType::Date, &all, |env, v| {
                        let zone = zone_of(env, v.get(1))?;
                        Ok(Value::Date(dt::to_civil(v[0].as_timestamp(), zone)?.date()))
                    })
                }
                EvalType::Date => return Err(unsup("DATE of a DATE")),
                _ => return Err(bad_signature(name, &[first])),
            }
        }
        "DATETIME" => {
            if call.len() == 6 {
                let ints = (0..6)
                    .map(|i| c.coerce(&call.arg(c, i, cx)?, &EvalType::Int64, "DATETIME argument"))
                    .collect::<R<Vec<_>>>()?;
                return Ok(Some(strict(EvalType::Datetime, &ints, |_, v| {
                    let n: Vec<i64> = v.iter().map(|x| x.as_i64().unwrap()).collect();
                    let bad = || {
                        rt(format!(
                            "Invalid DATETIME value: {}-{}-{} {}:{}:{}",
                            n[0], n[1], n[2], n[3], n[4], n[5]
                        ))
                    };
                    if !(1..=9999).contains(&n[0])
                        || n[1..].iter().any(|x| *x < 0 || *x > u32::MAX as i64)
                    {
                        return Err(bad());
                    }
                    let d = NaiveDate::from_ymd_opt(n[0] as i32, n[1] as u32, n[2] as u32)
                        .and_then(|d| d.and_hms_opt(n[3] as u32, n[4] as u32, n[5] as u32))
                        .ok_or_else(bad)?;
                    Ok(Value::Datetime(d))
                })));
            }
            call.arity(1, 2)?;
            let first = call.arg(c, 0, cx)?;
            if first.lit == Lit::Null {
                return Err(unsup("DATETIME(NULL)"));
            }
            match first.ty {
                EvalType::String => {
                    return Err(unsup(
                        "DATETIME of a STRING (the signature BigQuery picks is not documented)",
                    ))
                }
                EvalType::Date => {
                    let mut all = vec![first];
                    if call.len() == 2 {
                        all.push(c.coerce(
                            &call.arg(c, 1, cx)?,
                            &EvalType::Time,
                            "DATETIME time argument",
                        )?);
                    }
                    strict(EvalType::Datetime, &all, |_, v| {
                        let d = date_of(&v[0]);
                        Ok(Value::Datetime(match v.get(1) {
                            Some(Value::Time(t)) => d.and_time(*t),
                            _ => d.and_hms_opt(0, 0, 0).unwrap(),
                        }))
                    })
                }
                EvalType::Timestamp => {
                    let mut all = vec![first];
                    all.extend(zones(c, call, cx, 1)?);
                    strict(EvalType::Datetime, &all, |env, v| {
                        let zone = zone_of(env, v.get(1))?;
                        Ok(Value::Datetime(dt::to_civil(v[0].as_timestamp(), zone)?))
                    })
                }
                EvalType::Datetime => return Err(unsup("DATETIME of a DATETIME")),
                _ => return Err(bad_signature(name, &[first])),
            }
        }
        "TIME" => {
            if call.len() == 3 {
                let ints = (0..3)
                    .map(|i| c.coerce(&call.arg(c, i, cx)?, &EvalType::Int64, "TIME argument"))
                    .collect::<R<Vec<_>>>()?;
                return Ok(Some(strict(EvalType::Time, &ints, |_, v| {
                    let n: Vec<i64> = v.iter().map(|x| x.as_i64().unwrap()).collect();
                    let bad = || rt(format!("Invalid TIME value: {}:{}:{}", n[0], n[1], n[2]));
                    if n.iter().any(|x| *x < 0 || *x > 59) {
                        return Err(bad());
                    }
                    Ok(Value::Time(
                        chrono::NaiveTime::from_hms_opt(n[0] as u32, n[1] as u32, n[2] as u32)
                            .ok_or_else(bad)?,
                    ))
                })));
            }
            call.arity(1, 2)?;
            let first = call.arg(c, 0, cx)?;
            if first.lit == Lit::Null {
                return Err(unsup("TIME(NULL)"));
            }
            match first.ty {
                EvalType::String => {
                    return Err(unsup(
                        "TIME of a STRING (the signature BigQuery picks is not documented)",
                    ))
                }
                EvalType::Datetime => {
                    if call.len() == 2 {
                        return Err(anal("TIME(DATETIME, time zone) does not exist"));
                    }
                    strict(EvalType::Time, &[first], |_, v| match &v[0] {
                        Value::Datetime(d) => Ok(Value::Time(d.time())),
                        _ => Ok(Value::Null),
                    })
                }
                EvalType::Timestamp => {
                    let mut all = vec![first];
                    all.extend(zones(c, call, cx, 1)?);
                    strict(EvalType::Time, &all, |env, v| {
                        let zone = zone_of(env, v.get(1))?;
                        Ok(Value::Time(dt::to_civil(v[0].as_timestamp(), zone)?.time()))
                    })
                }
                EvalType::Time => return Err(unsup("TIME of a TIME")),
                _ => return Err(bad_signature(name, &[first])),
            }
        }
        "TIMESTAMP" => {
            call.arity(1, 2)?;
            let first = call.arg(c, 0, cx)?;
            if first.lit == Lit::Null {
                return Err(unsup("TIMESTAMP(NULL)"));
            }
            if first.ty == EvalType::Timestamp {
                return Err(unsup("TIMESTAMP of a TIMESTAMP"));
            }
            if !matches!(
                first.ty,
                EvalType::String | EvalType::Date | EvalType::Datetime
            ) {
                return Err(bad_signature(name, &[first]));
            }
            let mut all = vec![first];
            all.extend(zones(c, call, cx, 1)?);
            strict(EvalType::Timestamp, &all, |env, v| {
                let zone = zone_of(env, v.get(1))?;
                Ok(Value::Timestamp(match &v[0] {
                    Value::String(s) => dt::parse_timestamp(s, zone)?,
                    Value::Date(d) => dt::check_timestamp(dt::from_civil(
                        &d.and_hms_opt(0, 0, 0).unwrap(),
                        zone,
                    )?)?,
                    Value::Datetime(d) => dt::check_timestamp(dt::from_civil(d, zone)?)?,
                    _ => return Ok(Value::Null),
                }))
            })
        }
        "CURRENT_DATE" | "CURRENT_DATETIME" | "CURRENT_TIME" | "CURRENT_TIMESTAMP" => {
            call.arity(0, if name == "CURRENT_TIMESTAMP" { 0 } else { 1 })?;
            let zs = zones(c, call, cx, 0)?;
            let t = match name {
                "CURRENT_DATE" => EvalType::Date,
                "CURRENT_DATETIME" => EvalType::Datetime,
                "CURRENT_TIME" => EvalType::Time,
                _ => EvalType::Timestamp,
            };
            let label = name.to_string();
            let zf = zs.first().map(|z| z.f.clone());
            CExpr::from_fn(t, move |env| {
                env.ctx.nondet(&label);
                let zone = match &zf {
                    Some(f) => match f(env)? {
                        Value::Null => return Ok(Value::Null),
                        z => zone_of(env, Some(&z))?,
                    },
                    None => env.ctx.zone,
                };
                let now = env.ctx.now_micros();
                let civil = dt::to_civil(now, zone)?;
                Ok(match label.as_str() {
                    "CURRENT_DATE" => Value::Date(civil.date()),
                    "CURRENT_DATETIME" => Value::Datetime(civil),
                    "CURRENT_TIME" => Value::Time(civil.time()),
                    _ => Value::Timestamp(now),
                })
            })
        }
        "DATE_ADD" | "DATE_SUB" | "DATETIME_ADD" | "DATETIME_SUB" | "TIME_ADD" | "TIME_SUB"
        | "TIMESTAMP_ADD" | "TIMESTAMP_SUB" => {
            call.arity(2, 2)?;
            let (count_node, part) = interval_arg(call.raw[1], name)?;
            let sign: i64 = if name.ends_with("_ADD") { 1 } else { -1 };
            let count = count_expr(c, count_node, cx, call)?;
            let kind = &name[..name.len() - 4];
            let value = call.arg(c, 0, cx)?;
            let unsupported_part = || anal(format!("{name} does not support the date part {part}"));
            match kind {
                "DATE" => {
                    if !DATE_PARTS.contains(&part.as_str()) {
                        return Err(unsupported_part());
                    }
                    let value = typed(
                        c,
                        &value,
                        &EvalType::Date,
                        name,
                        &[EvalType::Datetime, EvalType::Timestamp],
                    )?;
                    strict(EvalType::Date, &[value, count], move |_, v| {
                        let n = v[1]
                            .as_i64()
                            .unwrap()
                            .checked_mul(sign)
                            .ok_or_else(v::int_overflow)?;
                        Ok(Value::Date(dt::add_date_part(date_of(&v[0]), &part, n)?))
                    })
                }
                "DATETIME" => {
                    if !DATE_PARTS.contains(&part.as_str()) && !SUB_DAY.contains(&part.as_str()) {
                        return Err(unsupported_part());
                    }
                    let value =
                        typed(c, &value, &EvalType::Datetime, name, &[EvalType::Timestamp])?;
                    strict(EvalType::Datetime, &[value, count], move |_, v| {
                        let n = v[1]
                            .as_i64()
                            .unwrap()
                            .checked_mul(sign)
                            .ok_or_else(v::int_overflow)?;
                        let Value::Datetime(d) = v[0] else {
                            return Ok(Value::Null);
                        };
                        Ok(Value::Datetime(match dt::micros_of_part(&part) {
                            Some(unit) if part != "DAY" => dt::datetime_add_micros(
                                d,
                                n.checked_mul(unit)
                                    .ok_or_else(|| rt("DATETIME out of range"))?,
                            )?,
                            _ => dt::datetime_add_date_part(d, &part, n)?,
                        }))
                    })
                }
                "TIME" => {
                    if !SUB_DAY.contains(&part.as_str()) {
                        return Err(unsupported_part());
                    }
                    let value = typed(c, &value, &EvalType::Time, name, &[])?;
                    let unit = dt::micros_of_part(&part).unwrap();
                    strict(EvalType::Time, &[value, count], move |_, v| {
                        let Value::Time(t) = v[0] else {
                            return Ok(Value::Null);
                        };
                        let n = v[1].as_i64().unwrap() as i128 * sign as i128 * unit as i128;
                        let m = (dt::time_micros(&t) as i128 + n)
                            .rem_euclid(v::MICROS_PER_DAY as i128)
                            as i64;
                        Ok(Value::Time(dt::time_of_micros(m)))
                    })
                }
                _ => {
                    if !SUB_DAY.contains(&part.as_str()) && part != "DAY" {
                        return Err(unsupported_part());
                    }
                    let value = typed(
                        c,
                        &value,
                        &EvalType::Timestamp,
                        name,
                        &[EvalType::Date, EvalType::Datetime],
                    )?;
                    let unit = dt::micros_of_part(&part).unwrap();
                    strict(EvalType::Timestamp, &[value, count], move |_, v| {
                        let delta = v[1]
                            .as_i64()
                            .unwrap()
                            .checked_mul(sign)
                            .and_then(|n| n.checked_mul(unit))
                            .ok_or_else(|| rt("Timestamp out of range"))?;
                        Ok(Value::Timestamp(dt::check_timestamp(
                            v[0].as_timestamp()
                                .checked_add(delta)
                                .ok_or_else(|| rt("Timestamp out of range"))?,
                        )?))
                    })
                }
            }
        }
        "DATE_DIFF" | "DATETIME_DIFF" | "TIME_DIFF" | "TIMESTAMP_DIFF" => {
            call.arity(3, 3)?;
            let (part, start) = date_part(call.raw[2], name)?;
            let kind = &name[..name.len() - 5];
            let (a, b) = (call.arg(c, 0, cx)?, call.arg(c, 1, cx)?);
            let bad_part = || anal(format!("{name} does not support the date part {part}"));
            match kind {
                "DATE" | "DATETIME" => {
                    let valid = DIFF_DATE_PARTS.contains(&part.as_str())
                        || (kind == "DATETIME" && SUB_DAY.contains(&part.as_str()));
                    if !valid || (start.is_some() && part != "WEEK") {
                        return Err(bad_part());
                    }
                    let (target, extended) = if kind == "DATE" {
                        (
                            EvalType::Date,
                            vec![EvalType::Datetime, EvalType::Timestamp],
                        )
                    } else {
                        (EvalType::Datetime, vec![EvalType::Timestamp])
                    };
                    let a = typed(c, &a, &target, name, &extended)?;
                    let b = typed(c, &b, &target, name, &extended)?;
                    strict(EvalType::Int64, &[a, b], move |_, v| {
                        Ok(Value::Int64(match (&v[0], &v[1]) {
                            (Value::Date(x), Value::Date(y)) => dt::date_diff(x, y, &part, start)?,
                            (Value::Datetime(x), Value::Datetime(y)) => {
                                dt::datetime_diff(x, y, &part, start)?
                            }
                            _ => return Ok(Value::Null),
                        }))
                    })
                }
                "TIME" => {
                    if start.is_some() || !SUB_DAY.contains(&part.as_str()) {
                        return Err(bad_part());
                    }
                    let a = typed(c, &a, &EvalType::Time, name, &[])?;
                    let b = typed(c, &b, &EvalType::Time, name, &[])?;
                    strict(EvalType::Int64, &[a, b], move |_, v| match (&v[0], &v[1]) {
                        (Value::Time(x), Value::Time(y)) => {
                            Ok(Value::Int64(dt::time_diff(x, y, &part)?))
                        }
                        _ => Ok(Value::Null),
                    })
                }
                _ => {
                    if start.is_some() || (!SUB_DAY.contains(&part.as_str()) && part != "DAY") {
                        return Err(bad_part());
                    }
                    let ext = [EvalType::Date, EvalType::Datetime];
                    let a = typed(c, &a, &EvalType::Timestamp, name, &ext)?;
                    let b = typed(c, &b, &EvalType::Timestamp, name, &ext)?;
                    strict(EvalType::Int64, &[a, b], move |_, v| {
                        Ok(Value::Int64(dt::timestamp_diff(
                            v[0].as_timestamp(),
                            v[1].as_timestamp(),
                            &part,
                        )?))
                    })
                }
            }
        }
        "DATE_TRUNC" | "DATETIME_TRUNC" | "TIME_TRUNC" | "TIMESTAMP_TRUNC" => {
            let kind = &name[..name.len() - 6];
            call.arity(2, if kind == "TIMESTAMP" { 3 } else { 2 })?;
            let (part, start) = date_part(call.raw[1], name)?;
            let allowed: Vec<&str> = match kind {
                "DATE" => DIFF_DATE_PARTS.to_vec(),
                "TIME" => SUB_DAY.to_vec(),
                _ => DIFF_DATE_PARTS
                    .iter()
                    .chain(SUB_DAY.iter())
                    .copied()
                    .collect(),
            };
            if !allowed.contains(&part.as_str()) || (start.is_some() && part != "WEEK") {
                return Err(anal(format!(
                    "{name} does not support the date part {part}"
                )));
            }
            let value = call.arg(c, 0, cx)?;
            match kind {
                "DATE" => {
                    let value = typed(
                        c,
                        &value,
                        &EvalType::Date,
                        name,
                        &[EvalType::Datetime, EvalType::Timestamp],
                    )?;
                    strict(EvalType::Date, &[value], move |_, v| {
                        Ok(Value::Date(dt::trunc_date(&date_of(&v[0]), &part, start)?))
                    })
                }
                "DATETIME" => {
                    let value =
                        typed(c, &value, &EvalType::Datetime, name, &[EvalType::Timestamp])?;
                    strict(EvalType::Datetime, &[value], move |_, v| match &v[0] {
                        Value::Datetime(d) => {
                            Ok(Value::Datetime(dt::trunc_datetime(d, &part, start)?))
                        }
                        _ => Ok(Value::Null),
                    })
                }
                "TIME" => {
                    let value = typed(c, &value, &EvalType::Time, name, &[])?;
                    strict(EvalType::Time, &[value], move |_, v| match &v[0] {
                        Value::Time(t) => Ok(Value::Time(dt::trunc_time(t, &part)?)),
                        _ => Ok(Value::Null),
                    })
                }
                _ => {
                    let value = typed(
                        c,
                        &value,
                        &EvalType::Timestamp,
                        name,
                        &[EvalType::Date, EvalType::Datetime],
                    )?;
                    let mut all = vec![value];
                    all.extend(zones(c, call, cx, 2)?);
                    strict(EvalType::Timestamp, &all, move |env, v| {
                        let zone = zone_of(env, v.get(1))?;
                        Ok(Value::Timestamp(dt::trunc_timestamp(
                            v[0].as_timestamp(),
                            &part,
                            start,
                            zone,
                        )?))
                    })
                }
            }
        }
        "LAST_DAY" => {
            call.arity(1, 2)?;
            let (part, start) = if call.len() == 2 {
                date_part(call.raw[1], name)?
            } else {
                ("MONTH".to_string(), None)
            };
            if !["YEAR", "QUARTER", "MONTH", "WEEK", "ISOWEEK", "ISOYEAR"].contains(&part.as_str())
                || (start.is_some() && part != "WEEK")
            {
                return Err(anal(format!(
                    "LAST_DAY does not support the date part {part}"
                )));
            }
            let first = call.arg(c, 0, cx)?;
            let value = if first.ty == EvalType::Datetime && first.lit != Lit::Null {
                first
            } else {
                typed(c, &first, &EvalType::Date, name, &[EvalType::Timestamp])?
            };
            strict(EvalType::Date, &[value], move |_, v| {
                Ok(Value::Date(dt::last_day(&date_of(&v[0]), &part, start)?))
            })
        }
        "FORMAT_DATE" | "FORMAT_DATETIME" | "FORMAT_TIME" | "FORMAT_TIMESTAMP" => {
            let kind = name[7..].to_string();
            call.arity(2, if kind == "TIMESTAMP" { 3 } else { 2 })?;
            let fmt = c.coerce(&call.arg(c, 0, cx)?, &EvalType::String, name)?;
            let (target, extended) = match kind.as_str() {
                "DATE" => (
                    EvalType::Date,
                    vec![EvalType::Datetime, EvalType::Timestamp],
                ),
                "DATETIME" => (EvalType::Datetime, vec![EvalType::Timestamp]),
                "TIME" => (
                    EvalType::Time,
                    vec![EvalType::Datetime, EvalType::Timestamp],
                ),
                _ => (
                    EvalType::Timestamp,
                    vec![EvalType::Date, EvalType::Datetime],
                ),
            };
            let value = typed(c, &call.arg(c, 1, cx)?, &target, name, &extended)?;
            let mut all = vec![fmt, value];
            all.extend(zones(c, call, cx, 2)?);
            strict(EvalType::String, &all, move |env, v| {
                let f = v[0].as_str().unwrap_or("");
                Ok(Value::String(match &v[1] {
                    Value::Date(d) => dt::format_elements(f, &kind, Some(*d), None, None)?,
                    Value::Datetime(d) => {
                        dt::format_elements(f, &kind, Some(d.date()), Some(d.time()), None)?
                    }
                    Value::Time(t) => dt::format_elements(f, &kind, None, Some(*t), None)?,
                    Value::Timestamp(m) => {
                        let zone = zone_of(env, v.get(2))?;
                        let local = dt::to_civil(*m, zone)?;
                        dt::format_elements(
                            f,
                            &kind,
                            Some(local.date()),
                            Some(local.time()),
                            Some((*m, zone)),
                        )?
                    }
                    _ => return Ok(Value::Null),
                }))
            })
        }
        "PARSE_DATE" | "PARSE_DATETIME" | "PARSE_TIME" | "PARSE_TIMESTAMP" => {
            let kind = name[6..].to_string();
            call.arity(2, if kind == "TIMESTAMP" { 3 } else { 2 })?;
            let all = (0..call.len())
                .map(|i| c.coerce(&call.arg(c, i, cx)?, &EvalType::String, name))
                .collect::<R<Vec<_>>>()?;
            let t = match kind.as_str() {
                "DATE" => EvalType::Date,
                "DATETIME" => EvalType::Datetime,
                "TIME" => EvalType::Time,
                _ => EvalType::Timestamp,
            };
            strict(t, &all, move |env, v| {
                let (f, s) = (v[0].as_str().unwrap_or(""), v[1].as_str().unwrap_or(""));
                Ok(match kind.as_str() {
                    "DATE" => Value::Date(dt::parse_date_fmt(f, s)?),
                    "DATETIME" => Value::Datetime(dt::parse_datetime_fmt(f, s)?),
                    "TIME" => Value::Time(dt::parse_time_fmt(f, s)?),
                    _ => Value::Timestamp(dt::parse_timestamp_fmt(f, s, zone_of(env, v.get(2))?)?),
                })
            })
        }
        "TIMESTAMP_SECONDS" | "TIMESTAMP_MILLIS" | "TIMESTAMP_MICROS" => {
            call.arity(1, 1)?;
            let factor: i64 = match name {
                "TIMESTAMP_SECONDS" => 1_000_000,
                "TIMESTAMP_MILLIS" => 1000,
                _ => 1,
            };
            let value = c.coerce(&call.arg(c, 0, cx)?, &EvalType::Int64, name)?;
            strict(EvalType::Timestamp, &[value], move |_, v| {
                let m = v[0]
                    .as_i64()
                    .unwrap()
                    .checked_mul(factor)
                    .ok_or_else(|| rt("Timestamp out of range"))?;
                Ok(Value::Timestamp(dt::check_timestamp(m)?))
            })
        }
        "UNIX_SECONDS" | "UNIX_MILLIS" | "UNIX_MICROS" => {
            call.arity(1, 1)?;
            let divisor: i64 = match name {
                "UNIX_SECONDS" => 1_000_000,
                "UNIX_MILLIS" => 1000,
                _ => 1,
            };
            let value = typed(
                c,
                &call.arg(c, 0, cx)?,
                &EvalType::Timestamp,
                name,
                &[EvalType::Date, EvalType::Datetime],
            )?;
            strict(EvalType::Int64, &[value], move |_, v| {
                Ok(Value::Int64(v[0].as_timestamp().div_euclid(divisor)))
            })
        }
        "UNIX_DATE" => {
            call.arity(1, 1)?;
            let value = typed(
                c,
                &call.arg(c, 0, cx)?,
                &EvalType::Date,
                name,
                &[EvalType::Datetime, EvalType::Timestamp],
            )?;
            strict(EvalType::Int64, &[value], |_, v| {
                Ok(Value::Int64(dt::unix_date(&date_of(&v[0]))))
            })
        }
        "DATE_FROM_UNIX_DATE" => {
            call.arity(1, 1)?;
            let value = c.coerce(&call.arg(c, 0, cx)?, &EvalType::Int64, name)?;
            strict(EvalType::Date, &[value], |_, v| {
                Ok(Value::Date(dt::date_from_unix_date(
                    v[0].as_i64().unwrap(),
                )?))
            })
        }
        "STRING" => {
            call.arity(1, 2)?;
            let first = call.arg(c, 0, cx)?;
            if first.ty != EvalType::Timestamp || first.lit == Lit::Null {
                return Err(unsup(format!("STRING of a {}", first.ty)));
            }
            let mut all = vec![first];
            all.extend(zones(c, call, cx, 1)?);
            strict(EvalType::String, &all, |env, v| {
                let zone = zone_of(env, v.get(1))?;
                Ok(Value::String(v::format_timestamp(
                    v[0].as_timestamp(),
                    zone,
                )?))
            })
        }
        "GENERATE_DATE_ARRAY" => {
            call.arity(2, 3)?;
            let (part, count) = if call.len() == 3 {
                let (count_node, part) = interval_arg(call.raw[2], name)?;
                if !DATE_PARTS.contains(&part.as_str()) {
                    return Err(anal(format!(
                        "GENERATE_DATE_ARRAY does not support the date part {part}"
                    )));
                }
                (part, count_expr(c, count_node, cx, call)?)
            } else {
                (
                    "DAY".to_string(),
                    CExpr::constant(EvalType::Int64, Value::Int64(1)),
                )
            };
            let ext = [EvalType::Datetime, EvalType::Timestamp];
            let a = typed(c, &call.arg(c, 0, cx)?, &EvalType::Date, name, &ext)?;
            let b = typed(c, &call.arg(c, 1, cx)?, &EvalType::Date, name, &ext)?;
            strict(
                EvalType::array(EvalType::Date),
                &[a, b, count],
                move |_, v| {
                    let dates = dt::generate_dates(
                        date_of(&v[0]),
                        date_of(&v[1]),
                        v[2].as_i64().unwrap(),
                        &part,
                    )?;
                    Ok(Value::Array(dates.into_iter().map(Value::Date).collect()))
                },
            )
        }
        "GENERATE_TIMESTAMP_ARRAY" => {
            call.arity(3, 3)?;
            let (count_node, part) = interval_arg(call.raw[2], name)?;
            if part == "NANOSECOND" {
                return Err(unsup("GENERATE_TIMESTAMP_ARRAY in NANOSECOND"));
            }
            if !SUB_DAY.contains(&part.as_str()) && part != "DAY" {
                return Err(anal(format!(
                    "GENERATE_TIMESTAMP_ARRAY does not support the date part {part}"
                )));
            }
            let count = count_expr(c, count_node, cx, call)?;
            let ext = [EvalType::Date, EvalType::Datetime];
            let a = typed(c, &call.arg(c, 0, cx)?, &EvalType::Timestamp, name, &ext)?;
            let b = typed(c, &call.arg(c, 1, cx)?, &EvalType::Timestamp, name, &ext)?;
            strict(
                EvalType::array(EvalType::Timestamp),
                &[a, b, count],
                move |_, v| {
                    let ts = dt::generate_timestamps(
                        v[0].as_timestamp(),
                        v[1].as_timestamp(),
                        v[2].as_i64().unwrap(),
                        &part,
                    )?;
                    Ok(Value::Array(ts.into_iter().map(Value::Timestamp).collect()))
                },
            )
        }
        "JUSTIFY_DAYS" | "JUSTIFY_HOURS" | "JUSTIFY_INTERVAL" => {
            call.arity(1, 1)?;
            let value = call.arg(c, 0, cx)?;
            if value.ty != EvalType::Interval && value.lit != Lit::Null {
                return Err(bad_signature(name, &[value]));
            }
            let value = c.coerce(&value, &EvalType::Interval, name)?;
            let which = name.to_string();
            strict(EvalType::Interval, &[value], move |_, v| {
                let Value::Interval(i) = v[0] else {
                    return Ok(Value::Null);
                };
                Ok(Value::Interval(match which.as_str() {
                    "JUSTIFY_DAYS" => dt::justify_days(i)?,
                    "JUSTIFY_HOURS" => dt::justify_hours(i)?,
                    _ => dt::justify_interval(i)?,
                }))
            })
        }
        "MAKE_INTERVAL" => {
            call.arity(0, 6)?;
            let ints = (0..call.len())
                .map(|i| c.coerce(&call.arg(c, i, cx)?, &EvalType::Int64, "MAKE_INTERVAL"))
                .collect::<R<Vec<_>>>()?;
            if ints.is_empty() {
                return Ok(Some(CExpr::constant(
                    EvalType::Interval,
                    Value::Interval(Interval::default()),
                )));
            }
            strict(EvalType::Interval, &ints, |_, v| {
                let n: Vec<i64> = v.iter().map(|x| x.as_i64().unwrap()).collect();
                let get = |i: usize| n.get(i).copied().unwrap_or(0);
                let ovf = || rt("Interval overflow");
                let months = get(0)
                    .checked_mul(12)
                    .and_then(|y| y.checked_add(get(1)))
                    .ok_or_else(ovf)?;
                let micros = get(3)
                    .checked_mul(dt::MICROS_PER_HOUR)
                    .and_then(|h| h.checked_add(get(4).checked_mul(dt::MICROS_PER_MINUTE)?))
                    .and_then(|x| x.checked_add(get(5).checked_mul(dt::MICROS_PER_SECOND)?))
                    .ok_or_else(ovf)?;
                Ok(Value::Interval(dt::check_interval(Interval::new(
                    months,
                    get(2),
                    micros,
                ))?))
            })
        }
        _ => return Ok(None),
    }))
}

/// `EXTRACT(part FROM value [AT TIME ZONE zone])`.
pub(crate) fn extract(
    c: &Compiler,
    part: &Expr,
    value: &Expr,
    time_zone: Option<&Expr>,
    cx: &Cx,
) -> R<CExpr> {
    let (part, start) = date_part(part, "EXTRACT")?;
    if start.is_some() && part != "WEEK" {
        return Err(anal(format!(
            "EXTRACT does not support the date part {part}"
        )));
    }
    let value = c.expr(value, cx)?;
    if value.lit == Lit::Null {
        return Err(unsup("EXTRACT from NULL"));
    }
    let date_parts = [
        "YEAR",
        "ISOYEAR",
        "QUARTER",
        "MONTH",
        "WEEK",
        "ISOWEEK",
        "DAY",
        "DAYOFWEEK",
        "DAYOFYEAR",
    ];
    let time_parts = ["HOUR", "MINUTE", "SECOND", "MILLISECOND", "MICROSECOND"];
    let interval_parts = [
        "YEAR",
        "MONTH",
        "DAY",
        "HOUR",
        "MINUTE",
        "SECOND",
        "MILLISECOND",
        "MICROSECOND",
        "NANOSECOND",
    ];
    if value.ty == EvalType::String {
        return Err(unsup(
            "EXTRACT from a STRING (BigQuery's choice of type is not documented)",
        ));
    }
    if time_zone.is_some() && value.ty != EvalType::Timestamp {
        return Err(anal("AT TIME ZONE is only valid on a TIMESTAMP"));
    }
    let p = part.clone();
    match value.ty {
        EvalType::Interval => {
            if !interval_parts.contains(&part.as_str()) {
                return Err(anal(format!(
                    "EXTRACT does not support {part} from an INTERVAL"
                )));
            }
            dt::extract_interval(&Interval::default(), &part)?;
            Ok(strict(EvalType::Int64, &[value], move |_, v| match &v[0] {
                Value::Interval(i) => Ok(Value::Int64(dt::extract_interval(i, &p)?)),
                _ => Ok(Value::Null),
            }))
        }
        EvalType::Time => {
            if !time_parts.contains(&part.as_str()) {
                return Err(anal(format!("EXTRACT does not support {part} from a TIME")));
            }
            Ok(strict(EvalType::Int64, &[value], move |_, v| match &v[0] {
                Value::Time(t) => Ok(Value::Int64(dt::extract_time_part(t, &p)?)),
                _ => Ok(Value::Null),
            }))
        }
        EvalType::Date => {
            if !date_parts.contains(&part.as_str()) {
                return Err(anal(format!("EXTRACT does not support {part} from a DATE")));
            }
            Ok(strict(EvalType::Int64, &[value], move |_, v| {
                Ok(Value::Int64(dt::extract_date_part(
                    &date_of(&v[0]),
                    &p,
                    start,
                )?))
            }))
        }
        EvalType::Datetime | EvalType::Timestamp => {
            let is_ts = value.ty == EvalType::Timestamp;
            let result = match part.as_str() {
                "DATE" => EvalType::Date,
                "TIME" => EvalType::Time,
                "DATETIME" if is_ts => EvalType::Datetime,
                x if date_parts.contains(&x) || time_parts.contains(&x) => EvalType::Int64,
                _ => {
                    return Err(anal(format!(
                        "EXTRACT does not support {part} from a {}",
                        value.ty
                    )))
                }
            };
            let mut all = vec![value];
            if let Some(z) = time_zone {
                let zv = c.expr(z, cx)?;
                all.push(c.coerce(&zv, &EvalType::String, "time zone")?);
            }
            Ok(strict(result, &all, move |env, v| {
                let civil = match &v[0] {
                    Value::Datetime(d) => *d,
                    Value::Timestamp(m) => dt::to_civil(*m, zone_of(env, v.get(1))?)?,
                    _ => return Ok(Value::Null),
                };
                Ok(match p.as_str() {
                    "DATE" => Value::Date(civil.date()),
                    "TIME" => Value::Time(civil.time()),
                    "DATETIME" => Value::Datetime(civil),
                    x if time_parts.contains(&x) => {
                        Value::Int64(dt::extract_time_part(&civil.time(), x)?)
                    }
                    x => Value::Int64(dt::extract_date_part(&civil.date(), x, start)?),
                })
            }))
        }
        other => Err(anal(format!("EXTRACT from {other} is not supported"))),
    }
}

trait AsTimestamp {
    fn as_timestamp(&self) -> i64;
}

impl AsTimestamp for Value {
    fn as_timestamp(&self) -> i64 {
        match self {
            Value::Timestamp(m) => *m,
            _ => 0,
        }
    }
}

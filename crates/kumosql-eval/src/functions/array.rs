//! Arrays: ARRAY_LENGTH, ARRAY_REVERSE, ARRAY_FIRST/LAST, ARRAY_SLICE, ARRAY_TO_STRING, ARRAY_CONCAT,
//! ARRAY_IS_DISTINCT, ARRAY_INCLUDES (with a value or a lambda), ARRAY_INCLUDES_ANY/ALL and GENERATE_ARRAY.

use std::collections::HashSet;

use super::{bad_signature, coerce_to, Call};
use crate::engine::{Compiler, Cx};
use crate::error::{anal, rt, unsup};
use crate::runtime::{bool_of, lift1, lift2, lift_n, CExpr, ExprFn, Lit, R};
use crate::types::{self as ty, EvalType, Info};
use crate::value::{self as v, group_key, Value};

const MAX_GENERATED: i128 = 16_000;

/// An array argument; a NULL literal becomes a NULL array of `hint` elements.
fn array_arg(c: &Compiler, name: &str, value: CExpr, hint: EvalType) -> R<CExpr> {
    if value.lit == Lit::Null {
        return c.coerce(&value, &EvalType::array(hint), "");
    }
    if !value.ty.is_array() {
        return Err(bad_signature(name, &[value]));
    }
    Ok(value)
}

fn items(v: Value) -> Vec<Value> {
    match v {
        Value::Array(items) => items,
        _ => vec![],
    }
}

fn is_empty_literal(value: &CExpr) -> bool {
    value.lit == Lit::Literal && matches!(&value.value, Some(Value::Array(a)) if a.is_empty())
}

/// `ARRAY_CONCAT(a, b, ...)` and `a || b` on arrays: element types unify (an untyped `[]` or NULL takes the
/// others'); NULL when any input is NULL.
pub(crate) fn array_concat(c: &Compiler, args: Vec<CExpr>) -> R<CExpr> {
    if args.is_empty() {
        return Err(anal("ARRAY_CONCAT needs at least one argument"));
    }
    let mut typed = Vec::new();
    for a in &args {
        if a.lit == Lit::Null || is_empty_literal(a) {
            continue;
        }
        if !a.ty.is_array() {
            return Err(bad_signature("ARRAY_CONCAT", &args));
        }
        typed.push(a.ty.elem().unwrap().clone());
    }
    let elem = if typed.is_empty() {
        EvalType::Int64
    } else {
        let pairs: Vec<(EvalType, Info)> = typed.iter().map(|t| (t.clone(), Info::Plain)).collect();
        ty::supertype(&pairs)?
    };
    if elem.is_array() {
        return Err(anal("Arrays of arrays are not supported"));
    }
    let target = EvalType::array(elem);
    let mut parts = Vec::new();
    for a in &args {
        if is_empty_literal(a) {
            parts.push(CExpr::constant(target.clone(), Value::Array(vec![])));
        } else {
            parts.push(c.coerce(a, &target, "ARRAY_CONCAT")?);
        }
    }
    Ok(lift_n(&parts, target, |values, _| {
        Ok(Value::Array(values.into_iter().flat_map(items).collect()))
    }))
}

fn unify_elements(
    c: &Compiler,
    name: &str,
    array: &CExpr,
    other: &CExpr,
    other_is_array: bool,
) -> R<(EvalType, CExpr, CExpr)> {
    let elem = array.ty.elem().unwrap().clone();
    let target = if other.lit == Lit::Null {
        elem.clone()
    } else {
        let (ot, oi) = if other_is_array {
            (
                other.ty.elem().cloned().unwrap_or(EvalType::Int64),
                Info::Plain,
            )
        } else {
            (other.ty.clone(), other.info())
        };
        ty::supertype(&[(elem.clone(), Info::Plain), (ot, oi)])
            .map_err(|_| bad_signature(name, &[array.clone(), other.clone()]))?
    };
    if !target.equatable() {
        return Err(anal(format!(
            "{name} is not defined for elements of type {target}"
        )));
    }
    let left = c.coerce(array, &EvalType::array(target.clone()), name)?;
    let right = if other_is_array {
        c.coerce(other, &EvalType::array(target.clone()), name)?
    } else {
        c.coerce(other, &target, name)?
    };
    Ok((target, left, right))
}

pub(crate) fn call(c: &Compiler, call: &Call, cx: &Cx) -> R<Option<CExpr>> {
    let name = call.name.as_str();
    Ok(Some(match name {
        "ARRAY_LENGTH" => {
            call.arity(1, 1)?;
            let a = array_arg(c, name, call.arg(c, 0, cx)?, EvalType::Int64)?;
            lift1(&a, EvalType::Int64, |x, _| {
                Ok(Value::Int64(items(x).len() as i64))
            })
        }
        "ARRAY_REVERSE" => {
            call.arity(1, 1)?;
            let a = array_arg(c, name, call.arg(c, 0, cx)?, EvalType::Int64)?;
            let t = a.ty.clone();
            lift1(&a, t, |x, _| {
                let mut i = items(x);
                i.reverse();
                Ok(Value::Array(i))
            })
        }
        "ARRAY_FIRST" | "ARRAY_LAST" => {
            call.arity(1, 1)?;
            let a = array_arg(c, name, call.arg(c, 0, cx)?, EvalType::Int64)?;
            let first = name == "ARRAY_FIRST";
            let elem = a.ty.elem().unwrap().clone();
            let label = name.to_string();
            lift1(&a, elem, move |x, _| {
                let i = items(x);
                let pick = if first { i.first() } else { i.last() };
                pick.cloned().ok_or_else(|| {
                    rt(format!(
                        "{label} cannot get the {} element of an empty array",
                        if first { "first" } else { "last" }
                    ))
                })
            })
        }
        "ARRAY_SLICE" => {
            call.arity(3, 3)?;
            let a = array_arg(c, name, call.arg(c, 0, cx)?, EvalType::Int64)?;
            let s = coerce_to(c, name, &call.arg(c, 1, cx)?, &EvalType::Int64)?;
            let e = coerce_to(c, name, &call.arg(c, 2, cx)?, &EvalType::Int64)?;
            let t = a.ty.clone();
            lift_n(&[a, s, e], t, |values, _| {
                let i = items(values[0].clone());
                let n = i.len() as i64;
                let (mut s, mut e) = (values[1].as_i64().unwrap(), values[2].as_i64().unwrap());
                if s < 0 {
                    s += n;
                }
                if e < 0 {
                    e += n;
                }
                let (s, e) = (s.max(0), e.min(n - 1));
                Ok(Value::Array(if s <= e {
                    i[s as usize..=e as usize].to_vec()
                } else {
                    vec![]
                }))
            })
        }
        "ARRAY_TO_STRING" => {
            call.arity(2, 3)?;
            let a = array_arg(c, name, call.arg(c, 0, cx)?, EvalType::String)?;
            let elem = a.ty.elem().unwrap().clone();
            if !matches!(elem, EvalType::String | EvalType::Bytes) {
                return Err(bad_signature(name, &[a]));
            }
            let delim = coerce_to(c, name, &call.arg(c, 1, cx)?, &elem)?;
            let null_text = if call.len() > 2 {
                Some(coerce_to(c, name, &call.arg(c, 2, cx)?, &elem)?)
            } else {
                None
            };
            let (af, df) = (a.f.clone(), delim.f.clone());
            let nf: Option<ExprFn> = null_text.map(|n| n.f.clone());
            CExpr::from_fn(elem, move |env| {
                let (arr, d) = (af(env)?, df(env)?);
                let t = match &nf {
                    Some(f) => Some(f(env)?),
                    None => None,
                };
                if arr.is_null() || d.is_null() {
                    return Ok(Value::Null);
                }
                if t.as_ref().is_some_and(Value::is_null) {
                    return Err(unsup("ARRAY_TO_STRING with a NULL null_text"));
                }
                let parts: Vec<Value> = items(arr)
                    .into_iter()
                    .filter_map(|x| if x.is_null() { t.clone() } else { Some(x) })
                    .collect();
                Ok(match d {
                    Value::String(sep) => Value::String(
                        parts
                            .iter()
                            .map(|p| p.as_str().unwrap_or("").to_string())
                            .collect::<Vec<_>>()
                            .join(&sep),
                    ),
                    Value::Bytes(sep) => {
                        let mut out = Vec::new();
                        for (i, p) in parts.iter().enumerate() {
                            if i > 0 {
                                out.extend_from_slice(&sep);
                            }
                            if let Value::Bytes(b) = p {
                                out.extend_from_slice(b);
                            }
                        }
                        Value::Bytes(out)
                    }
                    _ => Value::Null,
                })
            })
        }
        "ARRAY_CONCAT" => array_concat(c, call.args(c, cx)?)?,
        "ARRAY_IS_DISTINCT" => {
            call.arity(1, 1)?;
            let a = array_arg(c, name, call.arg(c, 0, cx)?, EvalType::Int64)?;
            if !a.ty.elem().unwrap().groupable() {
                return Err(anal(format!(
                    "ARRAY_IS_DISTINCT is not defined for arrays of {}",
                    a.ty.elem().unwrap()
                )));
            }
            lift1(&a, EvalType::Bool, |x, _| {
                let i = items(x);
                let keys: HashSet<_> = i.iter().map(group_key).collect();
                Ok(Value::Bool(keys.len() == i.len()))
            })
        }
        "ARRAY_INCLUDES" => {
            call.arity(2, 2)?;
            if let kumosql_sql::Expr::Lambda { .. } = call.raw[1] {
                let array = array_arg(c, name, call.arg(c, 0, cx)?, EvalType::Int64)?;
                let elem = array.ty.elem().unwrap().clone();
                let mut body = c.lambda(call.raw[1], &elem, cx)?;
                if body.lit == Lit::Null {
                    body = c.coerce(&body, &EvalType::Bool, "")?;
                }
                if body.ty != EvalType::Bool {
                    return Err(anal("The lambda of ARRAY_INCLUDES must return BOOL"));
                }
                let (af, bf) = (array.f.clone(), body.f.clone());
                return Ok(Some(CExpr::from_fn(EvalType::Bool, move |env| {
                    let arr = af(env)?;
                    if arr.is_null() {
                        return Ok(Value::Null);
                    }
                    for x in items(arr) {
                        let row = [x];
                        if bool_of(&bf(&env.child(&row))?) == Some(true) {
                            return Ok(Value::Bool(true));
                        }
                    }
                    Ok(Value::Bool(false))
                })));
            }
            let probe = call.arg(c, 1, cx)?;
            let hint = if probe.lit == Lit::Null {
                EvalType::Int64
            } else {
                probe.ty.clone()
            };
            let array = array_arg(c, name, call.arg(c, 0, cx)?, hint)?;
            let (_, left, right) = unify_elements(c, name, &array, &probe, false)?;
            let (lf, rf) = (left.f.clone(), right.f.clone());
            CExpr::from_fn(EvalType::Bool, move |env| {
                let (arr, x) = (lf(env)?, rf(env)?);
                if arr.is_null() || x.is_null() {
                    return Ok(Value::Null);
                }
                for y in items(arr) {
                    if v::sql_equal(&x, &y)? == Some(true) {
                        return Ok(Value::Bool(true));
                    }
                }
                Ok(Value::Bool(false))
            })
        }
        "ARRAY_INCLUDES_ANY" | "ARRAY_INCLUDES_ALL" => {
            call.arity(2, 2)?;
            let second = call.arg(c, 1, cx)?;
            let hint = match &second.ty {
                EvalType::Array(e) if second.lit != Lit::Null => (**e).clone(),
                _ => EvalType::Int64,
            };
            let array = array_arg(c, name, call.arg(c, 0, cx)?, hint)?;
            let mut probe = array_arg(c, name, second, array.ty.elem().unwrap().clone())?;
            if is_empty_literal(&probe) {
                probe = CExpr::constant(array.ty.clone(), Value::Array(vec![]));
            }
            let (_, left, right) = unify_elements(c, name, &array, &probe, true)?;
            let all = name == "ARRAY_INCLUDES_ALL";
            lift2(&left, &right, EvalType::Bool, move |a, w, _| {
                let present: Vec<Value> = items(a).into_iter().filter(|x| !x.is_null()).collect();
                let found = |x: &Value| -> R<bool> {
                    if x.is_null() {
                        return Ok(false);
                    }
                    for y in &present {
                        if v::sql_equal(x, y)? == Some(true) {
                            return Ok(true);
                        }
                    }
                    Ok(false)
                };
                let wanted = items(w);
                let mut hits = Vec::with_capacity(wanted.len());
                for x in &wanted {
                    hits.push(found(x)?);
                }
                Ok(Value::Bool(if all {
                    hits.iter().all(|h| *h)
                } else {
                    hits.iter().any(|h| *h)
                }))
            })
        }
        "GENERATE_ARRAY" => {
            call.arity(2, 3)?;
            let args = call.args(c, cx)?;
            for a in &args {
                if a.lit != Lit::Null && !a.ty.is_numeric() {
                    return Err(bad_signature(name, &args));
                }
            }
            let pairs: Vec<(EvalType, Info)> =
                args.iter().map(|a| (a.ty.clone(), a.info())).collect();
            let target = ty::supertype(&pairs)?;
            let coerced = args
                .iter()
                .map(|a| coerce_to(c, name, a, &target))
                .collect::<R<Vec<_>>>()?;
            let t = target.clone();
            lift_n(&coerced, EvalType::array(target), move |values, _| {
                generate_numbers(&t, &values)
            })
        }
        _ => return Ok(None),
    }))
}

fn generate_numbers(t: &EvalType, values: &[Value]) -> R<Value> {
    match t {
        EvalType::Int64 => {
            let (start, end) = (
                values[0].as_i64().unwrap() as i128,
                values[1].as_i64().unwrap() as i128,
            );
            let step = values.get(2).and_then(Value::as_i64).unwrap_or(1) as i128;
            if step == 0 {
                return Err(rt("Sequence step cannot be 0."));
            }
            if (step > 0 && start > end) || (step < 0 && start < end) {
                return Ok(Value::Array(vec![]));
            }
            let count = (end - start) / step + 1;
            if count > MAX_GENERATED {
                return Err(unsup("GENERATE_ARRAY beyond 16000 elements"));
            }
            Ok(Value::Array(
                (0..count)
                    .map(|k| Value::Int64((start + k * step) as i64))
                    .collect(),
            ))
        }
        EvalType::Numeric => {
            let start = v::num_of(&values[0])?;
            let end = v::num_of(&values[1])?;
            let step = match values.get(2) {
                Some(s) => v::num_of(s)?,
                None => v::NUM_ONE,
            };
            if step == 0 {
                return Err(rt("Sequence step cannot be 0."));
            }
            if (step > 0 && start > end) || (step < 0 && start < end) {
                return Ok(Value::Array(vec![]));
            }
            let count = (end - start) / step + 1;
            if count > MAX_GENERATED {
                return Err(unsup("GENERATE_ARRAY beyond 16000 elements"));
            }
            let mut out = Vec::new();
            for k in 0..count {
                out.push(v::num_value(start + k * step)?);
            }
            Ok(Value::Array(out))
        }
        _ => {
            let (start, end) = (values[0].as_f64().unwrap(), values[1].as_f64().unwrap());
            let step = values.get(2).and_then(Value::as_f64).unwrap_or(1.0);
            if step == 0.0 {
                return Err(rt("Sequence step cannot be 0."));
            }
            if [start, end, step].iter().any(|x| !x.is_finite()) {
                return Err(unsup("GENERATE_ARRAY with a NaN or infinite FLOAT64"));
            }
            let limit = 4_503_599_627_370_496.0;
            if start != start.trunc()
                || step != step.trunc()
                || start.abs() > limit
                || end.abs() > limit
                || step.abs() > limit
            {
                return Err(unsup(
                    "GENERATE_ARRAY of non-integral doubles (the accumulation order is not known)",
                ));
            }
            let end = if step > 0.0 { end.floor() } else { end.ceil() };
            let ints = generate_numbers(
                &EvalType::Int64,
                &[
                    Value::Int64(start as i64),
                    Value::Int64(end as i64),
                    Value::Int64(step as i64),
                ],
            )?;
            Ok(Value::Array(
                items(ints)
                    .into_iter()
                    .map(|x| Value::Float64(x.as_i64().unwrap() as f64))
                    .collect(),
            ))
        }
    }
}

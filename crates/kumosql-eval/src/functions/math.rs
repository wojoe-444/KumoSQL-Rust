//! Numbers: ABS, SIGN, rounding, MOD, DIV, the SAFE_ arithmetic functions, IEEE_DIVIDE, powers, logarithms,
//! trigonometry, GREATEST/LEAST, IS_INF/IS_NAN, RANGE_BUCKET and BIT_COUNT.
//!
//! Functions computed by the platform's libm (EXP, LN, LOG, POW, trigonometry...) mark the result inexact: their last
//! bit may differ from BigQuery's.

use super::{bad_signature, coerce_to, guard, safe_wrap, Call};
use crate::engine::{Compiler, Cx};
use crate::error::{anal, rt, unsup};
use crate::expr::{less, Arith};
use crate::runtime::{lift1, lift2, CExpr, ExprFn, Lit, R};
use crate::types::{self as ty, EvalType, Info};
use crate::value::{self as v, format_double, RoundMode, Value};

fn numeric_args(
    c: &Compiler,
    name: &str,
    args: &[CExpr],
    allow_float: bool,
) -> R<(EvalType, Vec<CExpr>)> {
    for a in args {
        if a.lit != Lit::Null && !a.ty.is_numeric() {
            return Err(bad_signature(name, args));
        }
    }
    let pairs: Vec<(EvalType, Info)> = args.iter().map(|a| (a.ty.clone(), a.info())).collect();
    let target = ty::supertype(&pairs)?;
    if !target.is_numeric() || (!allow_float && target == EvalType::Float64) {
        return Err(bad_signature(name, args));
    }
    let coerced = args
        .iter()
        .map(|a| coerce_to(c, name, a, &target))
        .collect::<R<Vec<_>>>()?;
    Ok((target, coerced))
}

fn floats(c: &Compiler, name: &str, args: &[CExpr], exact_refused: bool) -> R<Vec<CExpr>> {
    let mut out = Vec::new();
    for a in args {
        if a.lit != Lit::Null && !a.ty.is_numeric() {
            return Err(bad_signature(name, args));
        }
        if exact_refused && a.ty == EvalType::Numeric && a.lit != Lit::Null {
            return Err(unsup(format!("{name} on NUMERIC")));
        }
        out.push(coerce_to(c, name, a, &EvalType::Float64)?);
    }
    Ok(out)
}

fn f(x: &Value) -> f64 {
    x.as_f64().unwrap_or(f64::NAN)
}

/// A FLOAT64 function of one argument, marked inexact when `inexact`.
fn float1(c: &Compiler, call: &Call, cx: &Cx, inexact: bool, g: fn(f64) -> R<f64>) -> R<CExpr> {
    call.arity(1, 1)?;
    let args = floats(c, &call.name, &call.args(c, cx)?, true)?;
    Ok(lift1(&args[0], EvalType::Float64, move |x, env| {
        let x = f(&x);
        let r = g(x)?;
        if inexact && x.is_finite() && r.is_finite() && r != 0.0 {
            env.ctx.mark_inexact();
        }
        Ok(Value::Float64(r))
    }))
}

fn finite(x: f64) -> bool {
    x.is_finite()
}

pub(crate) fn call(c: &Compiler, call: &Call, cx: &Cx) -> R<Option<CExpr>> {
    let name = call.name.as_str();
    Ok(Some(match name {
        "ABS" | "SIGN" => {
            call.arity(1, 1)?;
            let mut a = call.arg(c, 0, cx)?;
            if a.lit == Lit::Null {
                a = c.coerce(&a, &EvalType::Int64, "")?;
            }
            let abs = name == "ABS";
            match a.ty {
                EvalType::Int64 => lift1(&a, EvalType::Int64, move |x, _| {
                    let i = x.as_i64().unwrap();
                    Ok(Value::Int64(if abs {
                        i.checked_abs().ok_or_else(v::int_overflow)?
                    } else {
                        i.signum()
                    }))
                }),
                EvalType::Numeric => lift1(&a, EvalType::Numeric, move |x, _| {
                    let s = v::num_of(&x)?;
                    v::num_value(if abs {
                        s.abs()
                    } else {
                        s.signum() * v::NUM_ONE
                    })
                }),
                EvalType::BigNumeric => lift1(&a, EvalType::BigNumeric, move |x, _| {
                    let Value::BigNumeric(b) = x else {
                        return Ok(Value::Null);
                    };
                    Ok(Value::BigNumeric(if abs {
                        if b.is_negative() {
                            crate::numeric::big_neg(&b)?
                        } else {
                            b
                        }
                    } else if b.is_zero() {
                        b
                    } else {
                        crate::numeric::BigNumeric::from_i64(if b.is_negative() { -1 } else { 1 })
                    }))
                }),
                EvalType::Float64 => lift1(&a, EvalType::Float64, move |x, _| {
                    let y = f(&x);
                    Ok(Value::Float64(if abs {
                        y.abs()
                    } else if y.is_nan() || y == 0.0 {
                        y
                    } else {
                        y.signum()
                    }))
                }),
                _ => return Err(bad_signature(name, &[a])),
            }
        }
        "CEIL" | "CEILING" | "FLOOR" => {
            call.arity(1, 1)?;
            let mut a = call.arg(c, 0, cx)?;
            if a.lit == Lit::Null {
                a = c.coerce(&a, &EvalType::Float64, "")?;
            }
            let ceil = name != "FLOOR";
            match a.ty {
                EvalType::Numeric => lift1(&a, EvalType::Numeric, move |x, _| {
                    v::num_value(v::num_round_digits(
                        v::num_of(&x)?,
                        0,
                        if ceil {
                            RoundMode::Ceil
                        } else {
                            RoundMode::Floor
                        },
                    )?)
                }),
                EvalType::BigNumeric => lift1(&a, EvalType::BigNumeric, move |x, _| match x {
                    Value::BigNumeric(b) => {
                        Ok(Value::BigNumeric(crate::numeric::big_round_digits(
                            &b,
                            0,
                            if ceil {
                                RoundMode::Ceil
                            } else {
                                RoundMode::Floor
                            },
                        )?))
                    }
                    other => Ok(other),
                }),
                EvalType::Int64 | EvalType::Float64 => {
                    let a = coerce_to(c, name, &a, &EvalType::Float64)?;
                    lift1(&a, EvalType::Float64, move |x, _| {
                        let y = f(&x);
                        Ok(Value::Float64(if ceil { y.ceil() } else { y.floor() }))
                    })
                }
                _ => return Err(bad_signature(name, &[a])),
            }
        }
        "ROUND" | "TRUNC" => round_or_trunc(c, call, cx, name == "ROUND")?,
        "MOD" | "DIV" => {
            call.arity(2, 2)?;
            let (target, a) = numeric_args(c, name, &call.args(c, cx)?, false)?;
            let is_mod = name == "MOD";
            match target {
                EvalType::Int64 => lift2(&a[0], &a[1], EvalType::Int64, move |x, y, _| {
                    let (x, y) = (x.as_i64().unwrap(), y.as_i64().unwrap());
                    if y == 0 {
                        return Err(rt(format!(
                            "division by zero: {}({x}, {y})",
                            if is_mod { "MOD" } else { "DIV" }
                        )));
                    }
                    Ok(Value::Int64(if is_mod {
                        x.wrapping_rem(y)
                    } else {
                        x.checked_div(y).ok_or_else(v::int_overflow)?
                    }))
                }),
                _ => lift2(&a[0], &a[1], EvalType::Numeric, move |x, y, _| {
                    let (p, q) = (v::num_of(&x)?, v::num_of(&y)?);
                    if q == 0 {
                        return Err(rt(format!(
                            "division by zero: {}({}, {})",
                            if is_mod { "MOD" } else { "DIV" },
                            v::format_scaled(p),
                            v::format_scaled(q)
                        )));
                    }
                    v::num_value(if is_mod {
                        p % q
                    } else {
                        (p / q)
                            .checked_mul(v::NUM_ONE)
                            .ok_or_else(|| rt("numeric overflow"))?
                    })
                }),
            }
        }
        "IEEE_DIVIDE" => {
            call.arity(2, 2)?;
            let a = floats(c, name, &call.args(c, cx)?, false)?;
            lift2(&a[0], &a[1], EvalType::Float64, |x, y, _| {
                let (x, y) = (f(&x), f(&y));
                Ok(Value::Float64(if y == 0.0 {
                    if x == 0.0 || x.is_nan() {
                        f64::NAN
                    } else {
                        f64::INFINITY.copysign(x) * 1f64.copysign(y)
                    }
                } else {
                    x / y
                }))
            })
        }
        "SAFE_ADD" | "SAFE_SUBTRACT" | "SAFE_MULTIPLY" | "SAFE_DIVIDE" => {
            call.arity(2, 2)?;
            let op = match name {
                "SAFE_ADD" => Arith::Add,
                "SAFE_SUBTRACT" => Arith::Sub,
                "SAFE_MULTIPLY" => Arith::Mul,
                _ => Arith::Div,
            };
            let mut a = guard(call.arg(c, 0, cx)?);
            let mut b = guard(call.arg(c, 1, cx)?);
            if a.lit == Lit::Null && b.lit == Lit::Null {
                return Err(unsup(format!("{name} of two NULL literals (BigQuery's typing of two untyped NULLs is not established)")));
            }
            if a.lit == Lit::Null && b.ty.is_numeric() {
                a = c.coerce(&a, &b.ty, "")?;
            }
            if b.lit == Lit::Null && a.ty.is_numeric() {
                b = c.coerce(&b, &a.ty, "")?;
            }
            if !(a.ty.is_numeric() && b.ty.is_numeric()) {
                return Err(bad_signature(name, &[a, b]));
            }
            safe_wrap(c.numeric_binary(op, a, b)?)
        }
        "SAFE_NEGATE" => {
            call.arity(1, 1)?;
            let mut a = call.arg(c, 0, cx)?;
            if a.lit == Lit::Null {
                a = c.coerce(&a, &EvalType::Int64, "")?;
            }
            match a.ty {
                EvalType::Int64 => lift1(&a, EvalType::Int64, |x, _| {
                    Ok(x.as_i64()
                        .unwrap()
                        .checked_neg()
                        .map_or(Value::Null, Value::Int64))
                }),
                EvalType::Numeric => {
                    lift1(&a, EvalType::Numeric, |x, _| v::num_value(-v::num_of(&x)?))
                }
                EvalType::Float64 => {
                    lift1(&a, EvalType::Float64, |x, _| Ok(Value::Float64(-f(&x))))
                }
                _ => return Err(bad_signature(name, &[a])),
            }
        }
        "SQRT" => float1(c, call, cx, false, |x| {
            if x < 0.0 {
                return Err(rt(format!(
                    "Argument to SQRT cannot be negative: {}",
                    format_double(x)
                )));
            }
            Ok(x.sqrt())
        })?,
        "EXP" => float1(c, call, cx, true, |x| {
            let r = x.exp();
            if r.is_infinite() && x.is_finite() {
                return Err(rt(format!("double overflow: EXP({})", format_double(x))));
            }
            Ok(r)
        })?,
        "LN" => float1(c, call, cx, true, |x| {
            if x <= 0.0 {
                return Err(rt(format!(
                    "Argument to LN must be positive: {}",
                    format_double(x)
                )));
            }
            Ok(x.ln())
        })?,
        "LOG10" => float1(c, call, cx, true, |x| {
            if x <= 0.0 {
                return Err(rt(format!(
                    "Argument to LOG10 must be positive: {}",
                    format_double(x)
                )));
            }
            Ok(x.log10())
        })?,
        "LOG" => {
            call.arity(1, 2)?;
            if call.len() == 1 {
                return Ok(Some(float1(c, call, cx, true, |x| {
                    if x <= 0.0 {
                        return Err(rt(format!(
                            "Argument to LN must be positive: {}",
                            format_double(x)
                        )));
                    }
                    Ok(x.ln())
                })?));
            }
            let a = floats(c, name, &call.args(c, cx)?, true)?;
            lift2(&a[0], &a[1], EvalType::Float64, |x, base, env| {
                let (x, base) = (f(&x), f(&base));
                let r = log_two(x, base)?;
                if finite(x) && finite(base) && r != 0.0 {
                    env.ctx.mark_inexact();
                }
                Ok(Value::Float64(r))
            })
        }
        "POW" | "POWER" => {
            call.arity(2, 2)?;
            let a = floats(c, name, &call.args(c, cx)?, true)?;
            lift2(&a[0], &a[1], EvalType::Float64, |x, y, env| {
                let (x, y) = (f(&x), f(&y));
                if x == 0.0 && y == f64::NEG_INFINITY {
                    return Err(unsup("POW(0, -inf)"));
                }
                if x == 0.0 && y < 0.0 {
                    return Err(rt(format!(
                        "Illegal arguments to POW: {}, {}",
                        format_double(x),
                        format_double(y)
                    )));
                }
                if x < 0.0 && y.is_finite() && y.fract() != 0.0 {
                    return Err(rt(format!(
                        "Illegal arguments to POW: {}, {}",
                        format_double(x),
                        format_double(y)
                    )));
                }
                let r = x.powf(y);
                if r.is_infinite() && x.is_finite() && y.is_finite() {
                    return Err(rt(format!(
                        "double overflow: POW({}, {})",
                        format_double(x),
                        format_double(y)
                    )));
                }
                if finite(x)
                    && finite(y)
                    && x != 0.0
                    && x != 1.0
                    && y != 0.0
                    && y != 1.0
                    && finite(r)
                    && r != 0.0
                {
                    env.ctx.mark_inexact();
                }
                Ok(Value::Float64(r))
            })
        }
        "SIN" => float1(c, call, cx, true, |x| Ok(x.sin()))?,
        "COS" => float1(c, call, cx, true, |x| Ok(x.cos()))?,
        "TAN" => float1(c, call, cx, true, |x| Ok(x.tan()))?,
        "ASIN" | "ACOS" => {
            let g: fn(f64) -> R<f64> = if name == "ASIN" {
                |x| {
                    if !(-1.0..=1.0).contains(&x) {
                        return Err(rt(format!(
                            "Argument to ASIN is out of domain: {}",
                            format_double(x)
                        )));
                    }
                    Ok(x.asin())
                }
            } else {
                |x| {
                    if !(-1.0..=1.0).contains(&x) {
                        return Err(rt(format!(
                            "Argument to ACOS is out of domain: {}",
                            format_double(x)
                        )));
                    }
                    Ok(x.acos())
                }
            };
            float1(c, call, cx, true, g)?
        }
        "ATAN" => float1(c, call, cx, true, |x| Ok(x.atan()))?,
        "SINH" => float1(c, call, cx, true, |x| {
            let r = x.sinh();
            if r.is_infinite() && x.is_finite() {
                return Err(rt(format!("double overflow: SINH({})", format_double(x))));
            }
            Ok(r)
        })?,
        "COSH" => float1(c, call, cx, true, |x| {
            let r = x.cosh();
            if r.is_infinite() && x.is_finite() {
                return Err(rt(format!("double overflow: COSH({})", format_double(x))));
            }
            Ok(r)
        })?,
        "TANH" => float1(c, call, cx, true, |x| Ok(x.tanh()))?,
        "ASINH" => float1(c, call, cx, true, |x| Ok(x.asinh()))?,
        "ACOSH" => float1(c, call, cx, true, |x| {
            if x < 1.0 {
                return Err(rt(format!(
                    "Argument to ACOSH must be >= 1: {}",
                    format_double(x)
                )));
            }
            Ok(x.acosh())
        })?,
        "ATANH" => float1(c, call, cx, true, |x| {
            if !(-1.0..=1.0).contains(&x) {
                return Err(rt(format!(
                    "Argument to ATANH is out of domain: {}",
                    format_double(x)
                )));
            }
            Ok(if x == 1.0 {
                f64::INFINITY
            } else if x == -1.0 {
                f64::NEG_INFINITY
            } else {
                x.atanh()
            })
        })?,
        "COT" | "CSC" | "SEC" => {
            let g: fn(f64) -> R<f64> = match name {
                "COT" => |x| {
                    if !x.is_finite() {
                        return Ok(f64::NAN);
                    }
                    let d = x.tan();
                    if d == 0.0 {
                        return Err(rt(format!("division by zero: COT({})", format_double(x))));
                    }
                    Ok(1.0 / d)
                },
                "CSC" => |x| {
                    if !x.is_finite() {
                        return Ok(f64::NAN);
                    }
                    let d = x.sin();
                    if d == 0.0 {
                        return Err(rt(format!("division by zero: CSC({})", format_double(x))));
                    }
                    Ok(1.0 / d)
                },
                _ => |x| {
                    Ok(if x.is_finite() {
                        1.0 / x.cos()
                    } else {
                        f64::NAN
                    })
                },
            };
            float1(c, call, cx, true, g)?
        }
        "COTH" => float1(c, call, cx, true, |x| {
            if x == 0.0 {
                return Err(rt("division by zero: COTH(0)"));
            }
            Ok(1.0 / x.tanh())
        })?,
        "CSCH" => float1(c, call, cx, true, |x| {
            if x == 0.0 {
                return Err(rt("division by zero: CSCH(0)"));
            }
            let d = x.sinh();
            if d.is_infinite() && x.is_finite() {
                return Err(unsup("CSCH of a large argument"));
            }
            Ok(1.0 / d)
        })?,
        "SECH" => float1(c, call, cx, true, |x| {
            let d = x.cosh();
            if d.is_infinite() && x.is_finite() {
                return Err(unsup("SECH of a large argument"));
            }
            Ok(1.0 / d)
        })?,
        "CBRT" => float1(c, call, cx, true, |x| Ok(x.cbrt()))?,
        "ATAN2" => {
            call.arity(2, 2)?;
            let a = floats(c, name, &call.args(c, cx)?, true)?;
            lift2(&a[0], &a[1], EvalType::Float64, |y, x, env| {
                let r = f(&y).atan2(f(&x));
                if r.is_finite() && r != 0.0 {
                    env.ctx.mark_inexact();
                }
                Ok(Value::Float64(r))
            })
        }
        "IS_INF" | "IS_NAN" => {
            call.arity(1, 1)?;
            let a = floats(c, name, &call.args(c, cx)?, false)?;
            let inf = name == "IS_INF";
            lift1(&a[0], EvalType::Bool, move |x, _| {
                let y = f(&x);
                Ok(Value::Bool(if inf { y.is_infinite() } else { y.is_nan() }))
            })
        }
        "GREATEST" | "LEAST" => {
            call.arity(1, usize::MAX)?;
            let (target, coerced) = c.unify(&call.args(c, cx)?, name)?;
            if !target.comparable() {
                return Err(anal(format!(
                    "{name} is not defined for arguments of type {target}"
                )));
            }
            let greater = name == "GREATEST";
            let is_float = target == EvalType::Float64;
            let fns: Vec<ExprFn> = coerced.iter().map(|e| e.f.clone()).collect();
            CExpr::from_fn(target, move |env| {
                let values = fns.iter().map(|g| g(env)).collect::<R<Vec<_>>>()?;
                if values.iter().any(Value::is_null) {
                    return Ok(Value::Null);
                }
                if is_float && values.iter().any(|x| f(x).is_nan()) {
                    return Ok(Value::Float64(f64::NAN));
                }
                let mut best = values[0].clone();
                for x in &values[1..] {
                    if if greater {
                        less(&best, x)?
                    } else {
                        less(x, &best)?
                    } {
                        best = x.clone();
                    }
                }
                Ok(best)
            })
        }
        "RANGE_BUCKET" => {
            call.arity(2, 2)?;
            let point = call.arg(c, 0, cx)?;
            let mut bounds = call.arg(c, 1, cx)?;
            if bounds.lit == Lit::Null {
                bounds.ty = EvalType::array(if point.lit == Lit::Null {
                    EvalType::Int64
                } else {
                    point.ty.clone()
                });
            }
            let EvalType::Array(elem) = &bounds.ty else {
                return Err(bad_signature(name, &[point, bounds]));
            };
            let target = ty::supertype(&[
                (point.ty.clone(), point.info()),
                ((**elem).clone(), Info::Plain),
            ])?;
            if !target.comparable() {
                return Err(anal(format!("RANGE_BUCKET is not defined for {target}")));
            }
            let point = c.coerce(&point, &target, "")?;
            let bounds = c.coerce(&bounds, &EvalType::array(target.clone()), "")?;
            lift2(&point, &bounds, EvalType::Int64, |x, array, _| {
                let Value::Array(items) = array else {
                    return Ok(Value::Null);
                };
                if x.as_f64().is_some_and(f64::is_nan) {
                    return Err(unsup("RANGE_BUCKET of NaN"));
                }
                if items.iter().any(Value::is_null) {
                    return Err(unsup("RANGE_BUCKET with a NULL boundary"));
                }
                for w in items.windows(2) {
                    if v::compare(&w[0], &w[1])?.is_gt() {
                        return Err(unsup("RANGE_BUCKET with unsorted boundaries"));
                    }
                }
                let mut n = 0;
                for b in &items {
                    if !v::compare(&x, b)?.is_lt() {
                        n += 1;
                    }
                }
                Ok(Value::Int64(n))
            })
        }
        "BIT_COUNT" => {
            call.arity(1, 1)?;
            let mut a = call.arg(c, 0, cx)?;
            if a.lit == Lit::Null {
                a = c.coerce(&a, &EvalType::Int64, "")?;
            }
            match a.ty {
                EvalType::Int64 => lift1(&a, EvalType::Int64, |x, _| {
                    Ok(Value::Int64(x.as_i64().unwrap().count_ones() as i64))
                }),
                EvalType::Bytes => lift1(&a, EvalType::Int64, |x, _| match x {
                    Value::Bytes(b) => {
                        Ok(Value::Int64(b.iter().map(|y| y.count_ones() as i64).sum()))
                    }
                    _ => Ok(Value::Null),
                }),
                _ => return Err(bad_signature(name, &[a])),
            }
        }
        "PI" => {
            return Err(unsup(
                "PI (not a BigQuery function this evaluator can confirm)",
            ))
        }
        _ => return Ok(None),
    }))
}

/// `LOG(x, base)` with BigQuery's table of special cases.
fn log_two(x: f64, base: f64) -> R<f64> {
    if x == f64::NEG_INFINITY || base == f64::INFINITY {
        return Ok(f64::NAN);
    }
    if x.is_nan() || base.is_nan() {
        if base == 1.0 {
            return Err(unsup("LOG(NaN, 1)"));
        }
        return Ok(f64::NAN);
    }
    if x <= 0.0 || base <= 0.0 || base == 1.0 {
        return Err(rt(format!(
            "Invalid arguments to LOG: {}, {}",
            format_double(x),
            format_double(base)
        )));
    }
    if x == f64::INFINITY {
        return Ok(if base > 1.0 {
            f64::INFINITY
        } else {
            f64::NEG_INFINITY
        });
    }
    if base == 10.0 {
        return Ok(x.log10());
    }
    Ok(x.ln() / base.ln())
}

fn round_float(x: f64, digits: Option<i64>, round: bool) -> R<f64> {
    let whole = |y: f64| -> f64 {
        if !y.is_finite() || y.abs() >= 4_503_599_627_370_496.0 {
            return y;
        }
        if round {
            y.round()
        } else {
            y.trunc()
        }
    };
    let Some(d) = digits else { return Ok(whole(x)) };
    if !x.is_finite() {
        return Ok(x);
    }
    if d.abs() > 300 {
        return Err(unsup("ROUND/TRUNC of a double to more than 300 digits"));
    }
    if d >= 0 {
        let scale = 10f64.powi(d as i32);
        let scaled = x * scale;
        if !scaled.is_finite() {
            return Ok(x);
        }
        Ok(whole(scaled) / scale)
    } else {
        let scale = 10f64.powi((-d) as i32);
        Ok(whole(x / scale) * scale)
    }
}

fn round_or_trunc(c: &Compiler, call: &Call, cx: &Cx, is_round: bool) -> R<CExpr> {
    let name = call.name.clone();
    call.arity(1, if is_round { 3 } else { 2 })?;
    let mut value = call.arg(c, 0, cx)?;
    let digits = if call.len() > 1 {
        Some(call.arg(c, 1, cx)?)
    } else {
        None
    };
    let mut mode = RoundMode::HalfAway;
    let mut mode_null = false;
    if call.len() > 2 {
        let m = call.arg(c, 2, cx)?;
        if m.lit == Lit::Null {
            mode_null = true;
        } else {
            match m.literal_value() {
                Some(Value::String(s)) if s == "ROUND_HALF_AWAY_FROM_ZERO" => {
                    mode = RoundMode::HalfAway
                }
                Some(Value::String(s)) if s == "ROUND_HALF_EVEN" => mode = RoundMode::HalfEven,
                _ => return Err(unsup("ROUND rounding mode")),
            }
        }
    }
    if value.lit == Lit::Null {
        value = c.coerce(&value, &EvalType::Float64, "")?;
    }
    if !value.ty.is_number() {
        return Err(bad_signature(&name, &[value]));
    }
    let digits = match digits {
        Some(d) => Some(coerce_to(c, &name, &d, &EvalType::Int64)?),
        None => None,
    };
    let out_type = match value.ty {
        EvalType::Numeric => EvalType::Numeric,
        EvalType::BigNumeric => EvalType::BigNumeric,
        _ => EvalType::Float64,
    };
    if mode_null {
        return Ok(CExpr::typed_null(out_type));
    }
    if out_type == EvalType::Float64 {
        if is_round && mode == RoundMode::HalfEven {
            return Err(unsup("ROUND_HALF_EVEN on a floating-point value"));
        }
        let value = coerce_to(c, &name, &value, &EvalType::Float64)?;
        return Ok(match digits {
            None => lift1(&value, EvalType::Float64, move |x, _| {
                Ok(Value::Float64(round_float(f(&x), None, is_round)?))
            }),
            Some(d) => lift2(&value, &d, EvalType::Float64, move |x, d, env| {
                let (x, d) = (f(&x), d.as_i64().unwrap());
                if d != 0 && x.is_finite() {
                    env.ctx.mark_inexact();
                }
                Ok(Value::Float64(round_float(x, Some(d), is_round)?))
            }),
        });
    }
    let mode = if is_round { mode } else { RoundMode::Trunc };
    if out_type == EvalType::BigNumeric {
        let big =
            move |x: Value, d: i64| -> R<Value> {
                match x {
                    Value::BigNumeric(b) => Ok(Value::BigNumeric(
                        crate::numeric::big_round_digits(&b, d.max(-120), mode)?,
                    )),
                    other => Ok(other),
                }
            };
        return Ok(match digits {
            None => lift1(&value, EvalType::BigNumeric, move |x, _| big(x, 0)),
            Some(d) => lift2(&value, &d, EvalType::BigNumeric, move |x, d, _| {
                big(x, d.as_i64().unwrap())
            }),
        });
    }
    Ok(match digits {
        None => lift1(&value, EvalType::Numeric, move |x, _| {
            v::num_value(v::num_round_digits(v::num_of(&x)?, 0, mode)?)
        }),
        Some(d) => lift2(&value, &d, EvalType::Numeric, move |x, d, _| {
            let d = d.as_i64().unwrap();
            if d < -40 {
                return v::num_value(0);
            }
            v::num_value(v::num_round_digits(v::num_of(&x)?, d, mode)?)
        }),
    })
}

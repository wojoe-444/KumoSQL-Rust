//! Aggregate functions: a call becomes an [`AggSpec`] with its result type and `compute(rows, env)`, a pure
//! function of the rows of one group (or one window frame). Specs hold no state, so the window evaluator can call
//! `compute` once per frame.
//!
//! Wherever the result could depend on something BigQuery leaves unspecified, or the rule is not known for certain,
//! the function declines (`Unsupported`) or marks the context nondeterministic instead of picking an answer.

use std::collections::HashSet;
use std::rc::Rc;

use kumosql_sql::{Expr, Function, FunctionArg, NullTreatment, OrderByExpr};

use crate::ast_util::{self as au};
use crate::engine::{cut_is_determined, sort_items, Compiler, Cx, Sig};
use crate::error::{anal, rt, unsup, EvalFailure};
use crate::runtime::{eval_rows, CExpr, Env, ExprFn, Lit, Row, R};
use crate::types::EvalType;
use crate::value::{self as v, all_identical, group_key, Key, Value};

pub(crate) type Compute = Rc<dyn Fn(&[Row], &Env) -> R<Value>>;

/// A compiled aggregate: its result type and `compute(rows, env)`.
#[derive(Clone)]
pub(crate) struct AggSpec {
    pub ty: EvalType,
    pub compute: Compute,
}

impl AggSpec {
    fn new(
        ty: EvalType,
        _name: &str,
        compute: impl Fn(&[Row], &Env) -> R<Value> + 'static,
    ) -> AggSpec {
        AggSpec {
            ty,
            compute: Rc::new(compute),
        }
    }
}

const FAILED: &str = "\u{0}failed aggregate\u{0}";

/// A group's aggregate that raised: GoogleSQL evaluates only the branches a conditional takes, so the error surfaces
/// only if the value is read.
pub(crate) fn failed_value(message: String) -> Value {
    Value::Struct(vec![(Some(FAILED.to_string()), Value::String(message))])
}

pub(crate) fn read_slot(v: &Value) -> R<Value> {
    if let Value::Struct(fields) = v {
        if let [(Some(name), Value::String(m))] = fields.as_slice() {
            if name == FAILED {
                // The group stored an existing runtime error. Preserve its encoding.
                return Err(EvalFailure::RuntimeError(m.clone()));
            }
        }
    }
    Ok(v.clone())
}

fn non_null(values: Vec<Value>) -> Vec<Value> {
    values.into_iter().filter(|v| !v.is_null()).collect()
}

fn distinct_values(values: Vec<Value>) -> Vec<Value> {
    let mut seen: HashSet<Key> = HashSet::new();
    values
        .into_iter()
        .filter(|v| seen.insert(group_key(v)))
        .collect()
}

/// The pieces of an aggregate call.
struct Parts<'a> {
    name: String,
    args: Vec<&'a Expr>,
    distinct: bool,
    nulls: Option<NullTreatment>,
    having: Option<(&'a Expr, bool)>,
    order: &'a [OrderByExpr],
    limit: Option<&'a Expr>,
}

fn parts(f: &Function) -> R<Parts<'_>> {
    let (name, safe) = au::function_name(f);
    if safe {
        return Err(unsup(format!("SAFE.{name}")));
    }
    let mut args = Vec::new();
    for a in &f.args {
        match a {
            FunctionArg::Expr(Expr::NamedArg { .. }) => {
                return Err(unsup("named argument of an aggregate"))
            }
            FunctionArg::Expr(e) => args.push(e),
            FunctionArg::Wildcard => {}
            _ => return Err(unsup(format!("{name} with a TABLE or MODEL argument"))),
        }
    }
    Ok(Parts {
        name,
        args,
        distinct: f.distinct,
        nulls: f.null_treatment,
        having: f.having.as_ref().map(|h| (h.expr.as_ref(), h.max)),
        order: &f.order_by,
        limit: f.limit.as_deref(),
    })
}

fn reject_nulls(p: &Parts) -> R<()> {
    if p.nulls.is_some() {
        return Err(unsup(format!("{} with IGNORE/RESPECT NULLS", p.name)));
    }
    Ok(())
}

fn plain(p: &Parts) -> R<()> {
    if !p.order.is_empty() || p.limit.is_some() {
        return Err(anal(format!(
            "{} does not accept ORDER BY or LIMIT",
            p.name
        )));
    }
    if p.having.is_some() {
        return Err(unsup(format!("{} with HAVING MAX/MIN", p.name)));
    }
    Ok(())
}

fn one_arg<'a>(p: &Parts<'a>) -> R<&'a Expr> {
    if p.args.len() != 1 {
        return Err(anal(format!(
            "No matching signature for aggregate function {} with {} arguments",
            p.name,
            p.args.len()
        )));
    }
    Ok(p.args[0])
}

fn check_type(value: &CExpr, name: &str) -> R<()> {
    if value.ty.foreign() {
        return Err(unsup(format!(
            "{name} of a type this evaluator does not compute with: {}",
            value.ty
        )));
    }
    Ok(())
}

/// An aggregate whose arguments read only the enclosing query's columns: GoogleSQL's rule for where it is
/// computed is not one this evaluator relies on.
fn outer_only(c: &Compiler, exprs: &[&Expr], cx: &Cx) -> bool {
    fn paths<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
        if au::path_parts(e).is_some() {
            out.push(e);
            return;
        }
        for k in e.children() {
            paths(k, out);
        }
    }
    let mut found = Vec::new();
    for e in exprs {
        paths(e, &mut found);
    }
    !found.is_empty()
        && found
            .iter()
            .all(|p| matches!(c.signature(p, &cx.scope), Sig::Outer { .. }))
}

/// Type an aggregate call and return its spec (`cx` is the FROM scope, with `in_agg` set).
pub(crate) fn compile_aggregate(c: &Compiler, f: &Function, cx: &Cx) -> R<AggSpec> {
    let p = parts(f)?;
    if f.args.iter().any(|a| matches!(a, FunctionArg::Wildcard)) && p.name != "COUNT" {
        return Err(anal(format!("{}(*) is not allowed", p.name)));
    }
    let mut exprs: Vec<&Expr> = p.args.clone();
    if let Some((h, _)) = p.having {
        exprs.push(h);
    }
    if outer_only(c, &exprs, cx) {
        return Err(unsup("an aggregate of the enclosing query's columns only"));
    }
    match p.name.as_str() {
        "COUNT" => count(c, f, &p, cx),
        "COUNTIF" => {
            reject_nulls(&p)?;
            plain(&p)?;
            if p.distinct {
                return Err(unsup("COUNTIF(DISTINCT ...)"));
            }
            let value = c.expr(one_arg(&p)?, cx)?;
            check_type(&value, "COUNTIF")?;
            let value = c.coerce(&value, &EvalType::Bool, "COUNTIF argument")?;
            let fv = value.f.clone();
            Ok(AggSpec::new(
                EvalType::Int64,
                "COUNTIF",
                move |rows, env| {
                    let mut n = 0;
                    for r in rows {
                        if fv(&env.child(r))? == Value::Bool(true) {
                            n += 1;
                        }
                    }
                    Ok(Value::Int64(n))
                },
            ))
        }
        "SUM" => sum(c, &p, cx),
        "AVG" => avg(c, &p, cx),
        "MIN" | "MAX" => min_max(c, &p, cx, p.name == "MAX"),
        "ANY_VALUE" => any_value(c, &p, cx),
        "MAX_BY" | "MIN_BY" => {
            reject_nulls(&p)?;
            plain(&p)?;
            if p.args.len() != 2 || p.distinct {
                return Err(anal(format!("{} takes two arguments", p.name)));
            }
            let value = c.expr(p.args[0], cx)?;
            check_type(&value, &p.name)?;
            by_ordering(c, cx, value, p.args[1], p.name == "MAX_BY", &p.name)
        }
        "ARRAY_AGG" => array_agg(c, &p, cx),
        "STRING_AGG" => string_agg(c, &p, cx),
        "ARRAY_CONCAT_AGG" => array_concat_agg(c, &p, cx),
        "LOGICAL_AND" | "LOGICAL_OR" => {
            reject_nulls(&p)?;
            plain(&p)?;
            if p.distinct {
                return Err(unsup(format!("{}(DISTINCT ...)", p.name)));
            }
            let is_and = p.name == "LOGICAL_AND";
            let value = c.expr(one_arg(&p)?, cx)?;
            let value = c.coerce(&value, &EvalType::Bool, &format!("{} argument", p.name))?;
            let fv = value.f.clone();
            Ok(AggSpec::new(EvalType::Bool, &p.name, move |rows, env| {
                let values = non_null(eval_rows(&fv, rows, env)?);
                if values.is_empty() {
                    return Ok(Value::Null);
                }
                let b = values.iter().map(|x| x == &Value::Bool(true));
                Ok(Value::Bool(if is_and {
                    b.clone().all(|x| x)
                } else {
                    b.clone().any(|x| x)
                }))
            }))
        }
        "BIT_AND" | "BIT_OR" | "BIT_XOR" => {
            reject_nulls(&p)?;
            plain(&p)?;
            if p.distinct {
                return Err(unsup(format!("{}(DISTINCT ...)", p.name)));
            }
            let mut value = c.expr(one_arg(&p)?, cx)?;
            if value.lit == Lit::Null {
                value = c.coerce(&value, &EvalType::Int64, "")?;
            }
            if value.ty != EvalType::Int64 {
                return Err(anal(format!(
                    "No matching signature for aggregate function {} for argument type {}",
                    p.name, value.ty
                )));
            }
            let fv = value.f.clone();
            let op = p.name.clone();
            Ok(AggSpec::new(EvalType::Int64, &p.name, move |rows, env| {
                let values: Vec<i64> = non_null(eval_rows(&fv, rows, env)?)
                    .into_iter()
                    .filter_map(|x| x.as_i64())
                    .collect();
                let Some((first, rest)) = values.split_first() else {
                    return Ok(Value::Null);
                };
                let mut acc = *first;
                for x in rest {
                    acc = match op.as_str() {
                        "BIT_AND" => acc & x,
                        "BIT_OR" => acc | x,
                        _ => acc ^ x,
                    };
                }
                Ok(Value::Int64(acc))
            }))
        }
        "STDDEV" | "STDDEV_SAMP" => variance(c, &p, cx, true, true),
        "STDDEV_POP" => variance(c, &p, cx, false, true),
        "VARIANCE" | "VAR_SAMP" => variance(c, &p, cx, true, false),
        "VAR_POP" => variance(c, &p, cx, false, false),
        "CORR" | "COVAR_POP" | "COVAR_SAMP" => covariance(c, &p, cx),
        "APPROX_COUNT_DISTINCT" => {
            reject_nulls(&p)?;
            plain(&p)?;
            let value = c.expr(one_arg(&p)?, cx)?;
            check_type(&value, "APPROX_COUNT_DISTINCT")?;
            if !value.ty.groupable() {
                return Err(anal(format!(
                    "APPROX_COUNT_DISTINCT does not support {}",
                    value.ty
                )));
            }
            let fv = value.f.clone();
            Ok(AggSpec::new(
                EvalType::Int64,
                "APPROX_COUNT_DISTINCT",
                move |rows, env| {
                    let keys: HashSet<Key> = non_null(eval_rows(&fv, rows, env)?)
                        .iter()
                        .map(group_key)
                        .collect();
                    if keys.len() > 1 {
                        env.ctx.nondet("APPROX_COUNT_DISTINCT is an approximation");
                    }
                    Ok(Value::Int64(keys.len() as i64))
                },
            ))
        }
        other => Err(unsup(format!("aggregate function {other}"))),
    }
}

fn count(c: &Compiler, f: &Function, p: &Parts, cx: &Cx) -> R<AggSpec> {
    reject_nulls(p)?;
    plain(p)?;
    if f.args.len() != 1 {
        return Err(anal("COUNT takes one argument"));
    }
    if matches!(f.args[0], FunctionArg::Wildcard) {
        if p.distinct {
            return Err(anal("COUNT(DISTINCT *) is not allowed"));
        }
        return Ok(AggSpec::new(EvalType::Int64, "COUNT(*)", |rows, _| {
            Ok(Value::Int64(rows.len() as i64))
        }));
    }
    let value = c.expr(p.args[0], cx)?;
    check_type(&value, "COUNT")?;
    let fv = value.f.clone();
    if p.distinct {
        if !value.ty.groupable() {
            return Err(anal(format!(
                "COUNT(DISTINCT) does not support {}",
                value.ty
            )));
        }
        return Ok(AggSpec::new(
            EvalType::Int64,
            "COUNT(DISTINCT)",
            move |rows, env| {
                let keys: HashSet<Key> = non_null(eval_rows(&fv, rows, env)?)
                    .iter()
                    .map(group_key)
                    .collect();
                Ok(Value::Int64(keys.len() as i64))
            },
        ));
    }
    if value.literal_value().is_some_and(|v| !v.is_null()) {
        return Ok(AggSpec::new(EvalType::Int64, "COUNT", |rows, _| {
            Ok(Value::Int64(rows.len() as i64))
        }));
    }
    Ok(AggSpec::new(EvalType::Int64, "COUNT", move |rows, env| {
        let mut n = 0;
        for r in rows {
            if !fv(&env.child(r))?.is_null() {
                n += 1;
            }
        }
        Ok(Value::Int64(n))
    }))
}

fn numeric_argument(c: &Compiler, p: &Parts, cx: &Cx) -> R<CExpr> {
    let mut value = c.expr(one_arg(p)?, cx)?;
    check_type(&value, &p.name)?;
    if value.lit == Lit::Null {
        value = c.coerce(&value, &EvalType::Int64, "")?;
    }
    if value.ty == EvalType::Interval {
        return Err(unsup(format!("{} of INTERVAL", p.name)));
    }
    if !value.ty.is_number() {
        return Err(anal(format!(
            "No matching signature for aggregate function {} for argument type {}",
            p.name, value.ty
        )));
    }
    Ok(value)
}

fn bignumerics(values: &[Value]) -> Vec<&crate::numeric::BigNumeric> {
    values
        .iter()
        .filter_map(|x| match x {
            Value::BigNumeric(b) => Some(b),
            _ => None,
        })
        .collect()
}

fn gather(f: &ExprFn, rows: &[Row], env: &Env, distinct: bool) -> R<Vec<Value>> {
    let values = non_null(eval_rows(f, rows, env)?);
    Ok(if distinct {
        distinct_values(values)
    } else {
        values
    })
}

/// Whether every partial sum of these floats is exact in any order (whole numbers adding up below 2**53).
fn floats_sum_is_exact(values: &[f64]) -> bool {
    let mut limit = 0.0;
    for v in values {
        if !v.is_finite() || *v != v.floor() {
            return false;
        }
        limit += v.abs();
    }
    limit <= 9_007_199_254_740_992.0
}

fn sum(c: &Compiler, p: &Parts, cx: &Cx) -> R<AggSpec> {
    reject_nulls(p)?;
    plain(p)?;
    let value = numeric_argument(c, p, cx)?;
    let fv = value.f.clone();
    let distinct = p.distinct;
    match value.ty {
        EvalType::Int64 => Ok(AggSpec::new(EvalType::Int64, "SUM", move |rows, env| {
            let values: Vec<i64> = gather(&fv, rows, env, distinct)?
                .iter()
                .filter_map(Value::as_i64)
                .collect();
            if values.is_empty() {
                return Ok(Value::Null);
            }
            let total: i128 = values.iter().map(|x| *x as i128).sum();
            if total < i64::MIN as i128 || total > i64::MAX as i128 {
                return Err(rt("int64 overflow"));
            }
            let mut partial: i128 = 0;
            for x in &values {
                partial += *x as i128;
                if partial < i64::MIN as i128 || partial > i64::MAX as i128 {
                    return Err(unsup(
                        "SUM whose partial sums overflow INT64 although the total does not",
                    ));
                }
            }
            Ok(Value::Int64(total as i64))
        })),
        EvalType::Numeric => Ok(AggSpec::new(EvalType::Numeric, "SUM", move |rows, env| {
            let values = gather(&fv, rows, env, distinct)?;
            if values.is_empty() {
                return Ok(Value::Null);
            }
            let (total, over) = decimal_total(&values)?;
            let result = v::num_check(total)?;
            if over {
                return Err(unsup(
                    "SUM whose partial sums overflow NUMERIC although the total does not",
                ));
            }
            v::num_value(result)
        })),
        EvalType::BigNumeric => Ok(AggSpec::new(
            EvalType::BigNumeric,
            "SUM",
            move |rows, env| {
                let values = gather(&fv, rows, env, distinct)?;
                if values.is_empty() {
                    return Ok(Value::Null);
                }
                let (total, over) = crate::numeric::big_total(bignumerics(&values));
                let result = crate::numeric::big_from_total(total)?;
                if over {
                    return Err(unsup(
                        "SUM whose partial sums overflow BIGNUMERIC although the total does not",
                    ));
                }
                Ok(Value::BigNumeric(result))
            },
        )),
        _ => Ok(AggSpec::new(EvalType::Float64, "SUM", move |rows, env| {
            let values: Vec<f64> = gather(&fv, rows, env, distinct)?
                .iter()
                .filter_map(Value::as_f64)
                .collect();
            if values.is_empty() {
                return Ok(Value::Null);
            }
            let total: f64 = values.iter().fold(0.0, |a, b| a + b);
            if total.is_infinite() && !values.iter().any(|x| x.is_infinite()) {
                return Err(unsup("SUM of FLOAT64 overflowing to infinity"));
            }
            if values.len() > 1 && !floats_sum_is_exact(&values) {
                env.ctx.mark_inexact();
            }
            Ok(Value::Float64(total))
        })),
    }
}

/// The exact scaled sum of NUMERIC values, and whether some prefix sum left the type's range.
fn decimal_total(values: &[Value]) -> R<(i128, bool)> {
    let mut total: i128 = 0;
    let mut over = false;
    for x in values {
        total = total
            .checked_add(v::num_of(x)?)
            .ok_or_else(|| unsup("NUMERIC sum beyond 128 bits"))?;
        if v::num_check(total).is_err() {
            over = true;
        }
    }
    Ok((total, over))
}

fn avg(c: &Compiler, p: &Parts, cx: &Cx) -> R<AggSpec> {
    reject_nulls(p)?;
    plain(p)?;
    let value = numeric_argument(c, p, cx)?;
    let fv = value.f.clone();
    let distinct = p.distinct;
    match value.ty {
        EvalType::Int64 => Ok(AggSpec::new(EvalType::Float64, "AVG", move |rows, env| {
            let values: Vec<i64> = gather(&fv, rows, env, distinct)?
                .iter()
                .filter_map(Value::as_i64)
                .collect();
            if values.is_empty() {
                return Ok(Value::Null);
            }
            let total: i128 = values.iter().map(|x| *x as i128).sum();
            if total.abs() >= 1i128 << 53 {
                return Err(unsup("AVG of INT64 with a sum beyond 2**53"));
            }
            Ok(Value::Float64(total as f64 / values.len() as f64))
        })),
        EvalType::Numeric => Ok(AggSpec::new(EvalType::Numeric, "AVG", move |rows, env| {
            let values = gather(&fv, rows, env, distinct)?;
            if values.is_empty() {
                return Ok(Value::Null);
            }
            let (total, over) = decimal_total(&values)?;
            if over {
                return Err(unsup("AVG whose sum leaves the range of NUMERIC"));
            }
            let n = values.len() as i128;
            v::num_value(crate::numeric::div_round_half_away_i128(total, n))
        })),
        EvalType::BigNumeric => Ok(AggSpec::new(
            EvalType::BigNumeric,
            "AVG",
            move |rows, env| {
                let values = gather(&fv, rows, env, distinct)?;
                if values.is_empty() {
                    return Ok(Value::Null);
                }
                let (total, over) = crate::numeric::big_total(bignumerics(&values));
                if over {
                    return Err(unsup("AVG whose sum leaves the range of BIGNUMERIC"));
                }
                Ok(Value::BigNumeric(crate::numeric::big_average(
                    &total,
                    values.len(),
                )?))
            },
        )),
        _ => Ok(AggSpec::new(EvalType::Float64, "AVG", move |rows, env| {
            let values: Vec<f64> = gather(&fv, rows, env, distinct)?
                .iter()
                .filter_map(Value::as_f64)
                .collect();
            if values.is_empty() {
                return Ok(Value::Null);
            }
            let total: f64 = values.iter().fold(0.0, |a, b| a + b);
            if total.is_infinite() && !values.iter().any(|x| x.is_infinite()) {
                return Err(unsup("AVG of FLOAT64 whose sum overflows"));
            }
            if values.len() > 1 && !floats_sum_is_exact(&values) {
                env.ctx.mark_inexact();
            }
            Ok(Value::Float64(total / values.len() as f64))
        })),
    }
}

fn orderable(t: &EvalType, name: &str) -> R<()> {
    if t.is_struct() {
        return Err(unsup(format!("{name} of a STRUCT")));
    }
    if !t.comparable() {
        return Err(anal(format!("{name} does not support values of type {t}")));
    }
    Ok(())
}

/// The largest or smallest of non-NULL values; declines the cases whose answer BigQuery does not pin down.
fn extreme(values: &[Value], want_max: bool) -> R<Value> {
    if let Value::Float64(_) = values[0] {
        let floats: Vec<f64> = values.iter().filter_map(Value::as_f64).collect();
        let nans = floats.iter().filter(|x| x.is_nan()).count();
        if nans > 0 {
            if nans == floats.len() {
                return Ok(Value::Float64(f64::NAN));
            }
            return Err(unsup("MIN/MAX of FLOAT64 values mixing NaN and numbers"));
        }
        let mut best = floats[0];
        for x in &floats[1..] {
            if (want_max && *x > best) || (!want_max && *x < best) {
                best = *x;
            }
        }
        if best == 0.0
            && floats
                .iter()
                .any(|x| *x == 0.0 && x.is_sign_negative() != best.is_sign_negative())
        {
            return Err(unsup("MIN/MAX of FLOAT64 mixing 0.0 and -0.0"));
        }
        return Ok(Value::Float64(best));
    }
    let mut best = &values[0];
    for x in &values[1..] {
        let o = v::compare(x, best)?;
        if (want_max && o == std::cmp::Ordering::Greater)
            || (!want_max && o == std::cmp::Ordering::Less)
        {
            best = x;
        }
    }
    if let Value::Interval(b) = best {
        if values
            .iter()
            .any(|x| matches!(x, Value::Interval(i) if i.total() == b.total() && i != b))
        {
            return Err(unsup("MIN/MAX of equal INTERVALs written differently"));
        }
    }
    Ok(best.clone())
}

fn min_max(c: &Compiler, p: &Parts, cx: &Cx, want_max: bool) -> R<AggSpec> {
    reject_nulls(p)?;
    plain(p)?;
    if p.distinct {
        return Err(unsup(format!("{}(DISTINCT ...)", p.name)));
    }
    let mut value = c.expr(one_arg(p)?, cx)?;
    check_type(&value, &p.name)?;
    if value.lit == Lit::Null {
        value = c.coerce(&value, &EvalType::Int64, "")?;
    }
    orderable(&value.ty, &p.name)?;
    let fv = value.f.clone();
    Ok(AggSpec::new(value.ty.clone(), &p.name, move |rows, env| {
        let values = non_null(eval_rows(&fv, rows, env)?);
        if values.is_empty() {
            return Ok(Value::Null);
        }
        extreme(&values, want_max)
    }))
}

fn any_value(c: &Compiler, p: &Parts, cx: &Cx) -> R<AggSpec> {
    reject_nulls(p)?;
    if !p.order.is_empty() || p.limit.is_some() {
        return Err(anal("ANY_VALUE does not accept ORDER BY or LIMIT"));
    }
    if p.distinct {
        return Err(unsup("ANY_VALUE(DISTINCT ...)"));
    }
    let value = c.expr(one_arg(p)?, cx)?;
    check_type(&value, "ANY_VALUE")?;
    if let Some((h, max)) = p.having {
        return by_ordering(c, cx, value, h, max, "ANY_VALUE HAVING");
    }
    let fv = value.f.clone();
    Ok(AggSpec::new(
        value.ty.clone(),
        "ANY_VALUE",
        move |rows, env| {
            let values = non_null(eval_rows(&fv, rows, env)?);
            if values.is_empty() {
                return Ok(Value::Null);
            }
            if !all_identical(&values) {
                env.ctx.nondet("ANY_VALUE of a group with different values");
            }
            Ok(values[0].clone())
        },
    ))
}

fn by_ordering(
    c: &Compiler,
    cx: &Cx,
    value: CExpr,
    order: &Expr,
    want_max: bool,
    name: &str,
) -> R<AggSpec> {
    let ordering = c.expr(order, cx)?;
    check_type(&ordering, name)?;
    orderable(&ordering.ty, name)?;
    let (fv, fo) = (value.f.clone(), ordering.f.clone());
    let is_float = ordering.ty == EvalType::Float64;
    let label = name.to_string();
    Ok(AggSpec::new(value.ty.clone(), name, move |rows, env| {
        let mut pairs: Vec<(Value, Value)> = Vec::new();
        for r in rows {
            let e = env.child(r);
            let y = fo(&e)?;
            if !y.is_null() {
                pairs.push((fv(&e)?, y));
            }
        }
        if pairs.is_empty() {
            return Ok(Value::Null);
        }
        if is_float
            && pairs
                .iter()
                .any(|(_, y)| y.as_f64().is_some_and(f64::is_nan))
        {
            return Err(unsup(format!("{label} ordered by a FLOAT64 with NaN")));
        }
        let non_null: Vec<&(Value, Value)> = pairs.iter().filter(|(x, _)| !x.is_null()).collect();
        if non_null.is_empty() {
            return Ok(Value::Null);
        }
        let mut best = &non_null[0].1;
        for (_, y) in &non_null {
            let o = v::compare(y, best)?;
            if (want_max && o.is_gt()) || (!want_max && o.is_lt()) {
                best = y;
            }
        }
        for (x, y) in &pairs {
            if x.is_null() {
                let o = v::compare(y, best)?;
                if o.is_eq() || (want_max && o.is_gt()) || (!want_max && o.is_lt()) {
                    return Err(unsup(format!("{label} whose extreme row has a NULL value")));
                }
            }
        }
        let mut chosen = Vec::new();
        for (x, y) in &non_null {
            if v::compare(y, best)?.is_eq() {
                chosen.push(x.clone());
            }
        }
        if !all_identical(&chosen) {
            env.ctx.nondet(&format!(
                "{label} among several rows with the same ordering value"
            ));
        }
        Ok(chosen[0].clone())
    }))
}

/// NULLs, DISTINCT, ORDER BY and LIMIT, as ARRAY_AGG, STRING_AGG and ARRAY_CONCAT_AGG share them.
struct Collector {
    value: ExprFn,
    distinct: bool,
    drop_nulls: bool,
    limit: Option<usize>,
    keys: Vec<ExprFn>,
    spec: Vec<(bool, bool)>,
}

struct Collected {
    values: Vec<Value>,
    determined: bool,
    cut_ok: bool,
    dropped: usize,
}

impl Collector {
    fn new(c: &Compiler, cx: &Cx, p: &Parts, value: &CExpr, drop_nulls: bool) -> R<Collector> {
        let limit = match p.limit {
            Some(l) => {
                let n = c.constant_int(l, &format!("{} LIMIT", p.name))?;
                if n == 0 {
                    return Err(unsup(format!("{} with LIMIT 0", p.name)));
                }
                Some(n as usize)
            }
            None => None,
        };
        let mut keys = Vec::new();
        let mut spec = Vec::new();
        if !p.order.is_empty() {
            if p.distinct && p.order.len() != 1 {
                return Err(anal(format!(
                    "{}(DISTINCT ...) can only be ordered by its argument",
                    p.name
                )));
            }
            for item in p.order {
                if item.collate.is_some() {
                    return Err(unsup("ORDER BY ... COLLATE in an aggregate"));
                }
                let desc = item.asc == Some(false);
                let nulls_first = item.nulls_first.unwrap_or(!desc);
                let key = c.expr(&item.expr, cx)?;
                check_type(&key, &format!("{} ORDER BY", p.name))?;
                if !key.ty.comparable() {
                    return Err(anal(format!(
                        "ORDER BY does not support expressions of type {}",
                        key.ty
                    )));
                }
                keys.push(key.f.clone());
                spec.push((desc, nulls_first));
            }
            if p.distinct
                && c.signature(p.args[0], &cx.scope) != c.signature(&p.order[0].expr, &cx.scope)
            {
                return Err(anal(format!(
                    "{}(DISTINCT x ORDER BY y) needs y to be x",
                    p.name
                )));
            }
        }
        Ok(Collector {
            value: value.f.clone(),
            distinct: p.distinct,
            drop_nulls,
            limit,
            keys,
            spec,
        })
    }

    fn run(&self, rows: &[Row], env: &Env) -> R<Collected> {
        let mut items: Vec<(Value, Vec<Value>)> = Vec::new();
        let mut dropped = 0;
        for r in rows {
            let e = env.child(r);
            let value = (self.value)(&e)?;
            if value.is_null() && self.drop_nulls {
                dropped += 1;
                continue;
            }
            let keys = self.keys.iter().map(|k| k(&e)).collect::<R<Vec<_>>>()?;
            items.push((value, keys));
        }
        if self.distinct {
            let mut seen = HashSet::new();
            items.retain(|(x, _)| seen.insert(group_key(x)));
        }
        let mut sort_keys: Option<Vec<Vec<Value>>> = None;
        let mut determined = true;
        if !self.keys.is_empty() {
            items = sort_items(items, &self.spec)?;
            let ks: Vec<Vec<Key>> = items
                .iter()
                .map(|(_, k)| k.iter().map(group_key).collect())
                .collect();
            let n = items.len();
            let mut start = 0;
            while determined && start < n {
                let mut end = start;
                while end + 1 < n && ks[end + 1] == ks[start] {
                    end += 1;
                }
                if end > start {
                    let tied: Vec<Value> =
                        items[start..=end].iter().map(|(x, _)| x.clone()).collect();
                    if !all_identical(&tied) {
                        determined = false;
                    }
                }
                start = end + 1;
            }
            sort_keys = Some(items.iter().map(|(_, k)| k.clone()).collect());
        } else {
            let values: Vec<Value> = items.iter().map(|(x, _)| x.clone()).collect();
            determined = all_identical(&values);
        }
        let mut values: Vec<Value> = items.into_iter().map(|(x, _)| x).collect();
        let mut cut_ok = true;
        if let Some(limit) = self.limit {
            if values.len() > limit {
                let as_rows: Vec<Row> = values.iter().map(|x| vec![x.clone()]).collect();
                if !cut_is_determined(&as_rows, 0, limit, sort_keys.as_deref()) {
                    cut_ok = false;
                }
            }
            values.truncate(limit);
        }
        Ok(Collected {
            values,
            determined,
            cut_ok,
            dropped,
        })
    }
}

fn array_agg(c: &Compiler, p: &Parts, cx: &Cx) -> R<AggSpec> {
    if p.having.is_some() {
        return Err(unsup("ARRAY_AGG with HAVING MAX/MIN"));
    }
    let value = c.expr(one_arg(p)?, cx)?;
    check_type(&value, "ARRAY_AGG")?;
    if p.distinct && !value.ty.groupable() {
        return Err(anal(format!(
            "ARRAY_AGG(DISTINCT) does not support {}",
            value.ty
        )));
    }
    if value.ty.is_array() {
        return Err(anal("Arrays of arrays are not supported"));
    }
    let drop_nulls = p.nulls == Some(NullTreatment::IgnoreNulls);
    let collector = Collector::new(c, cx, p, &value, drop_nulls)?;
    Ok(AggSpec::new(
        EvalType::array(value.ty.clone()),
        "ARRAY_AGG",
        move |rows, env| {
            if rows.is_empty() {
                return Ok(Value::Null);
            }
            let got = collector.run(rows, env)?;
            if !got.cut_ok {
                env.ctx
                    .nondet("ARRAY_AGG LIMIT cuts among rows tied in the ORDER BY");
            }
            if got.values.is_empty() && collector.limit.is_none() {
                return Err(unsup("ARRAY_AGG IGNORE NULLS over rows that are all NULL"));
            }
            if !got.determined {
                env.ctx.nondet("ARRAY_AGG element order is not determined");
            }
            Ok(Value::Array(got.values))
        },
    ))
}

fn string_agg(c: &Compiler, p: &Parts, cx: &Cx) -> R<AggSpec> {
    reject_nulls(p)?;
    if p.having.is_some() {
        return Err(unsup("STRING_AGG with HAVING MAX/MIN"));
    }
    if p.args.is_empty() || p.args.len() > 2 {
        return Err(anal("STRING_AGG takes one or two arguments"));
    }
    let mut value = c.expr(p.args[0], cx)?;
    check_type(&value, "STRING_AGG")?;
    if value.lit == Lit::Null {
        value = c.coerce(&value, &EvalType::String, "")?;
    }
    let t = value.ty.clone();
    if !matches!(t, EvalType::String | EvalType::Bytes) {
        return Err(anal(format!(
            "No matching signature for aggregate function STRING_AGG for argument type {t}"
        )));
    }
    let separator: Value = match p.args.get(1) {
        None => {
            if t == EvalType::String {
                Value::String(",".into())
            } else {
                Value::Bytes(b",".to_vec())
            }
        }
        Some(s) => {
            let sep = c.expr(s, cx)?;
            if sep.lit == Lit::Null {
                return Err(unsup("STRING_AGG with a NULL separator"));
            }
            let sep = c.coerce(&sep, &t, "STRING_AGG separator")?;
            match sep.literal_value() {
                Some(v) if !v.is_null() => v.clone(),
                Some(_) => return Err(unsup("STRING_AGG with a NULL separator")),
                None => {
                    return Err(unsup(
                        "STRING_AGG with a separator that is not a literal or parameter",
                    ))
                }
            }
        }
    };
    let collector = Collector::new(c, cx, p, &value, true)?;
    Ok(AggSpec::new(t, "STRING_AGG", move |rows, env| {
        if rows.is_empty() {
            return Ok(Value::Null);
        }
        let got = collector.run(rows, env)?;
        if collector.limit.is_some() && got.dropped > 0 {
            return Err(unsup("STRING_AGG with LIMIT over NULL values"));
        }
        if got.values.is_empty() {
            return Ok(Value::Null);
        }
        if !got.determined {
            env.ctx
                .nondet("STRING_AGG order of the concatenation is not determined");
        }
        if !got.cut_ok {
            env.ctx
                .nondet("STRING_AGG LIMIT cuts among rows tied in the ORDER BY");
        }
        Ok(match &separator {
            Value::String(sep) => Value::String(
                got.values
                    .iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect::<Vec<_>>()
                    .join(sep),
            ),
            Value::Bytes(sep) => {
                let mut out = Vec::new();
                for (i, x) in got.values.iter().enumerate() {
                    if i > 0 {
                        out.extend_from_slice(sep);
                    }
                    if let Value::Bytes(b) = x {
                        out.extend_from_slice(b);
                    }
                }
                Value::Bytes(out)
            }
            _ => Value::Null,
        })
    }))
}

fn array_concat_agg(c: &Compiler, p: &Parts, cx: &Cx) -> R<AggSpec> {
    reject_nulls(p)?;
    if p.distinct {
        return Err(unsup("ARRAY_CONCAT_AGG(DISTINCT ...)"));
    }
    if p.limit.is_some() {
        return Err(unsup("ARRAY_CONCAT_AGG with LIMIT"));
    }
    if p.having.is_some() {
        return Err(unsup("ARRAY_CONCAT_AGG with HAVING MAX/MIN"));
    }
    let value = c.expr(one_arg(p)?, cx)?;
    check_type(&value, "ARRAY_CONCAT_AGG")?;
    if value.lit == Lit::Null {
        return Err(unsup("ARRAY_CONCAT_AGG of NULL"));
    }
    if !value.ty.is_array() {
        return Err(anal(format!(
            "No matching signature for aggregate function ARRAY_CONCAT_AGG for argument type {}",
            value.ty
        )));
    }
    let collector = Collector::new(c, cx, p, &value, true)?;
    Ok(AggSpec::new(
        value.ty.clone(),
        "ARRAY_CONCAT_AGG",
        move |rows, env| {
            if rows.is_empty() {
                return Ok(Value::Null);
            }
            let got = collector.run(rows, env)?;
            if got.values.is_empty() {
                return Ok(Value::Null);
            }
            let mut flat = Vec::new();
            let mut non_empty = 0;
            for a in &got.values {
                if let Value::Array(items) = a {
                    if !items.is_empty() {
                        non_empty += 1;
                    }
                    flat.extend(items.iter().cloned());
                }
            }
            if !(got.determined || non_empty <= 1) && !all_identical(&flat) {
                env.ctx.nondet("ARRAY_CONCAT_AGG order is not determined");
            }
            Ok(Value::Array(flat))
        },
    ))
}

fn stat_argument(c: &Compiler, cx: &Cx, e: &Expr, name: &str) -> R<CExpr> {
    let value = c.expr(e, cx)?;
    check_type(&value, name)?;
    if value.lit == Lit::Null {
        return c.coerce(&value, &EvalType::Float64, "");
    }
    if !value.ty.is_numeric() {
        return Err(anal(format!(
            "No matching signature for aggregate function {name} for argument type {}",
            value.ty
        )));
    }
    Ok(value)
}

fn as_f64(x: &Value) -> R<f64> {
    Ok(match x {
        Value::Int64(i) => *i as f64,
        Value::Float64(f) => *f,
        Value::Numeric(_) => v::scaled_to_f64(v::num_of(x)?),
        other => return Err(unsup(format!("statistic of {other:?}"))),
    })
}

/// The rows whose ordering value is the largest (or smallest) non-NULL one, for `HAVING MAX/MIN`.
type RowFilter = Rc<dyn Fn(&[Row], &Env) -> R<Vec<Row>>>;

fn having_rows(
    c: &Compiler,
    cx: &Cx,
    having: Option<(&Expr, bool)>,
    name: &str,
) -> R<Option<RowFilter>> {
    let Some((e, want_max)) = having else {
        return Ok(None);
    };
    let ordering = c.expr(e, cx)?;
    check_type(&ordering, name)?;
    orderable(&ordering.ty, name)?;
    let fo = ordering.f.clone();
    let is_float = ordering.ty == EvalType::Float64;
    let label = name.to_string();
    Ok(Some(Rc::new(move |rows: &[Row], env: &Env| {
        let mut pairs: Vec<(&Row, Value)> = Vec::new();
        for r in rows {
            let y = fo(&env.child(r))?;
            if !y.is_null() {
                pairs.push((r, y));
            }
        }
        if pairs.is_empty() {
            return Ok(vec![]);
        }
        if is_float
            && pairs
                .iter()
                .any(|(_, y)| y.as_f64().is_some_and(f64::is_nan))
        {
            return Err(unsup(format!("{label} HAVING over a FLOAT64 with NaN")));
        }
        let mut best = pairs[0].1.clone();
        for (_, y) in &pairs {
            let o = v::compare(y, &best)?;
            if (want_max && o.is_gt()) || (!want_max && o.is_lt()) {
                best = y.clone();
            }
        }
        let mut out = Vec::new();
        for (r, y) in &pairs {
            if v::compare(y, &best)?.is_eq() {
                out.push((*r).clone());
            }
        }
        Ok(out)
    })))
}

/// VAR_* / STDDEV_*: computed in double precision with a two-pass algorithm (always marked inexact). A NaN or
/// infinite input gives NaN, a single value variance 0 (NULL for the sample forms).
fn variance(c: &Compiler, p: &Parts, cx: &Cx, sample: bool, root: bool) -> R<AggSpec> {
    reject_nulls(p)?;
    if !p.order.is_empty() || p.limit.is_some() {
        return Err(anal(format!(
            "{} does not accept ORDER BY or LIMIT",
            p.name
        )));
    }
    if p.distinct {
        return Err(unsup(format!("{}(DISTINCT ...)", p.name)));
    }
    let value = stat_argument(c, cx, one_arg(p)?, &p.name)?;
    let keep = having_rows(c, cx, p.having, &p.name)?;
    let fv = value.f.clone();
    Ok(AggSpec::new(
        EvalType::Float64,
        &p.name,
        move |rows, env| {
            let kept;
            let rows = match &keep {
                Some(k) => {
                    kept = k(rows, env)?;
                    &kept[..]
                }
                None => rows,
            };
            let values = non_null(eval_rows(&fv, rows, env)?);
            let n = values.len();
            if n == 0 || (sample && n < 2) {
                return Ok(Value::Null);
            }
            let xs = values.iter().map(as_f64).collect::<R<Vec<f64>>>()?;
            if xs.iter().any(|x| !x.is_finite()) {
                return Ok(Value::Float64(f64::NAN));
            }
            if n == 1 {
                return Ok(Value::Float64(0.0));
            }
            env.ctx.mark_inexact();
            let mean = xs.iter().sum::<f64>() / n as f64;
            let ss: f64 = xs.iter().map(|x| (x - mean) * (x - mean)).sum();
            let var = ss / if sample { (n - 1) as f64 } else { n as f64 };
            Ok(Value::Float64(if root { var.sqrt() } else { var }))
        },
    ))
}

fn covariance(c: &Compiler, p: &Parts, cx: &Cx) -> R<AggSpec> {
    reject_nulls(p)?;
    if !p.order.is_empty() || p.limit.is_some() {
        return Err(anal(format!(
            "{} does not accept ORDER BY or LIMIT",
            p.name
        )));
    }
    if p.distinct || p.args.len() != 2 {
        return Err(anal(format!("{} takes two arguments", p.name)));
    }
    let left = stat_argument(c, cx, p.args[0], &p.name)?;
    let right = stat_argument(c, cx, p.args[1], &p.name)?;
    let keep = having_rows(c, cx, p.having, &p.name)?;
    let (fl, fr) = (left.f.clone(), right.f.clone());
    let name = p.name.clone();
    Ok(AggSpec::new(
        EvalType::Float64,
        &p.name,
        move |rows, env| {
            let kept;
            let rows = match &keep {
                Some(k) => {
                    kept = k(rows, env)?;
                    &kept[..]
                }
                None => rows,
            };
            let mut xs = Vec::new();
            let mut ys = Vec::new();
            for r in rows {
                let e = env.child(r);
                let (x, y) = (fl(&e)?, fr(&e)?);
                if !x.is_null() && !y.is_null() {
                    xs.push(as_f64(&x)?);
                    ys.push(as_f64(&y)?);
                }
            }
            let n = xs.len();
            if n == 0 || (name != "COVAR_POP" && n < 2) {
                return Ok(Value::Null);
            }
            if xs.iter().chain(&ys).any(|x| !x.is_finite()) {
                return Ok(Value::Float64(f64::NAN));
            }
            if n > 1 {
                env.ctx.mark_inexact();
            }
            let mx = xs.iter().sum::<f64>() / n as f64;
            let my = ys.iter().sum::<f64>() / n as f64;
            let cxy: f64 = xs.iter().zip(&ys).map(|(x, y)| (x - mx) * (y - my)).sum();
            Ok(Value::Float64(match name.as_str() {
                "COVAR_POP" => cxy / n as f64,
                "COVAR_SAMP" => cxy / (n - 1) as f64,
                _ => {
                    let cxx: f64 = xs.iter().map(|x| (x - mx) * (x - mx)).sum();
                    let cyy: f64 = ys.iter().map(|y| (y - my) * (y - my)).sum();
                    if cxx == 0.0 || cyy == 0.0 {
                        f64::NAN
                    } else {
                        cxy / (cxx.sqrt() * cyy.sqrt())
                    }
                }
            }))
        },
    ))
}

/// GROUPING(x): 0 when `x` is a key of the grouping set the row belongs to, 1 when ROLLUP/CUBE rolled it up.
pub(crate) fn grouping(c: &Compiler, args: &[&Expr], cx: &Cx) -> R<CExpr> {
    let Some(group) = &cx.group else {
        return Err(anal("GROUPING can only be used in a query with GROUP BY"));
    };
    if args.len() != 1 {
        return Err(anal("GROUPING takes exactly one argument"));
    }
    let sig = c.signature(args[0], &group.base);
    let Some(position) = group
        .signatures
        .iter()
        .position(|s| *s == sig && !matches!(s, Sig::Unresolved(_)))
    else {
        return Err(unsup(
            "GROUPING of an expression the GROUP BY lists in another form",
        ));
    };
    let mask_slot = group.mask_slot;
    Ok(CExpr::from_fn(EvalType::Int64, move |env| {
        let mask = env.row[mask_slot].as_i64().unwrap_or(0);
        Ok(Value::Int64(if mask & (1 << position) != 0 {
            0
        } else {
            1
        }))
    }))
}

//! Scalar function calls: a call is typed once by name, then runs as a closure.
//!
//! Families live in submodules (`string`, `math`, `array`, `time`, `misc`); each exposes `call`, which returns
//! `None` for a name it does not know. A name no family knows is `Unsupported`.
//!
//! `SAFE.f(args)` turns a runtime error the function itself raises into NULL; an error raised while evaluating an
//! argument still propagates, so every argument of a safe call is guarded.

pub(crate) mod array;
#[cfg(test)]
mod lean;
pub(crate) mod math;
pub(crate) mod misc;
pub(crate) mod string;
pub(crate) mod time;

use kumosql_sql::{Expr, Function, FunctionArg};

use crate::ast_util::function_name;
use crate::engine::{Compiler, Cx};
use crate::error::{anal, unsup, EvalFailure, ARG_MARK};
use crate::runtime::{CExpr, Lit, R};
use crate::types::EvalType;
use crate::value::Value;

/// A function call being compiled: its name (upper case, without `SAFE.`) and its argument nodes.
pub(crate) struct Call<'a> {
    pub name: String,
    pub raw: Vec<&'a Expr>,
    pub safe: bool,
}

impl<'a> Call<'a> {
    pub fn len(&self) -> usize {
        self.raw.len()
    }

    pub fn is_empty(&self) -> bool {
        self.raw.is_empty()
    }

    pub fn arity(&self, low: usize, high: usize) -> R<()> {
        if self.raw.len() < low || self.raw.len() > high {
            return Err(anal(format!(
                "No matching signature for function {} for argument count {}",
                self.name,
                self.raw.len()
            )));
        }
        Ok(())
    }

    /// Compile argument `i` (guarded under `SAFE.`).
    pub fn arg(&self, c: &Compiler, i: usize, cx: &Cx) -> R<CExpr> {
        if matches!(self.raw[i], Expr::Lambda { .. }) {
            return Err(unsup(format!("lambda argument of {}", self.name)));
        }
        self.compile_arg(c, self.raw[i], cx)
    }

    // Some functions take a subexpression of an argument, e.g. the
    // count of a written INTERVAL. Its errors still belong to the caller.
    fn compile_arg(&self, c: &Compiler, expr: &Expr, cx: &Cx) -> R<CExpr> {
        let e = c.expr(expr, cx)?;
        Ok(if self.safe { guard(e) } else { e })
    }

    pub fn args(&self, c: &Compiler, cx: &Cx) -> R<Vec<CExpr>> {
        (0..self.raw.len()).map(|i| self.arg(c, i, cx)).collect()
    }
}

/// An error raised by an argument of a SAFE call belongs to the argument: it is marked so `safe_wrap` lets it through.
pub(crate) fn guard(value: CExpr) -> CExpr {
    let f = value.f.clone();
    let mut out = value.clone();
    out.f = std::rc::Rc::new(move |env| match f(env) {
        Err(EvalFailure::RuntimeError(m)) => {
            Err(EvalFailure::RuntimeError(format!("{ARG_MARK}{m}")))
        }
        other => other,
    });
    out
}

/// `SAFE.f(...)`: a runtime error raised by `f` becomes NULL (analysis errors, and errors of the arguments, still
/// raise).
pub(crate) fn safe_wrap(value: CExpr) -> CExpr {
    let f = value.f.clone();
    CExpr::from_fn(value.ty.clone(), move |env| match f(env) {
        Err(EvalFailure::RuntimeError(m)) => match m.strip_prefix(ARG_MARK) {
            Some(rest) => Err(EvalFailure::RuntimeError(rest.to_string())),
            None => Ok(Value::Null),
        },
        other => other,
    })
}

pub(crate) fn compile_call(c: &Compiler, f: &Function, cx: &Cx) -> R<CExpr> {
    let (name, safe) = function_name(f);
    if f.distinct
        || f.null_treatment.is_some()
        || f.having.is_some()
        || !f.order_by.is_empty()
        || f.limit.is_some()
    {
        return Err(unsup(format!(
            "{name} with DISTINCT, IGNORE/RESPECT NULLS, HAVING, ORDER BY or LIMIT"
        )));
    }
    let mut raw = Vec::new();
    for a in &f.args {
        match a {
            FunctionArg::Expr(Expr::NamedArg { .. }) => {
                return Err(unsup(format!("named argument of {name}")))
            }
            FunctionArg::Expr(e) => raw.push(e),
            FunctionArg::Wildcard => return Err(anal(format!("{name}(*) is not allowed"))),
            FunctionArg::Table(_) | FunctionArg::Model(_) => {
                return Err(unsup(format!("{name} with a TABLE or MODEL argument")))
            }
        }
    }
    if safe && raw.iter().any(|e| matches!(e, Expr::Lambda { .. })) {
        return Err(unsup("SAFE call with a lambda argument"));
    }
    let call = Call {
        name: name.clone(),
        raw,
        safe,
    };
    let result = dispatch(c, &call, cx)?;
    Ok(if safe { safe_wrap(result) } else { result })
}

fn dispatch(c: &Compiler, call: &Call, cx: &Cx) -> R<CExpr> {
    if let Some(r) = misc::call(c, call, cx)? {
        return Ok(r);
    }
    if let Some(r) = math::call(c, call, cx)? {
        return Ok(r);
    }
    if let Some(r) = string::call(c, call, cx)? {
        return Ok(r);
    }
    if let Some(r) = array::call(c, call, cx)? {
        return Ok(r);
    }
    if let Some(r) = time::call(c, call, cx)? {
        return Ok(r);
    }
    Err(unsup(format!("function {}", call.name)))
}

// --- helpers for the families ----------------------------------------------------------------------------------

pub(crate) fn bad_signature(name: &str, args: &[CExpr]) -> EvalFailure {
    // BigQuery accepts BIGNUMERIC wherever it accepts NUMERIC: a function that does not implement it here declines
    if args.iter().any(|a| a.ty.has_bignumeric()) {
        return unsup(format!("{name} with a BIGNUMERIC argument"));
    }
    anal(format!(
        "No matching signature for function {name} for argument types: {}",
        args.iter()
            .map(|a| a.ty.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

/// `value` as `target` (NULL literals, literals and widening); an analysis error when it does not coerce.
pub(crate) fn coerce_to(c: &Compiler, name: &str, value: &CExpr, target: &EvalType) -> R<CExpr> {
    if value.ty == *target || value.lit == Lit::Null {
        return c.coerce(value, target, "");
    }
    if value.lit == Lit::Literal || crate::types::implicitly_coercible(&value.ty, target) {
        if let Ok(v) = c.coerce(value, target, "") {
            return Ok(v);
        }
    }
    Err(anal(format!(
        "No matching signature for function {name} for argument type: {}",
        value.ty
    )))
}

/// The common STRING/BYTES type of `args` (an untyped NULL takes the other's) and the coerced arguments.
pub(crate) fn text_args(c: &Compiler, args: &[CExpr], name: &str) -> R<(EvalType, Vec<CExpr>)> {
    let target = if args.iter().all(|a| a.lit == Lit::Null) {
        EvalType::String
    } else {
        let pairs: Vec<(EvalType, crate::types::Info)> =
            args.iter().map(|a| (a.ty.clone(), a.info())).collect();
        crate::types::supertype(&pairs).map_err(|_| bad_signature(name, args))?
    };
    if !matches!(target, EvalType::String | EvalType::Bytes) {
        return Err(bad_signature(name, args));
    }
    let coerced = args
        .iter()
        .map(|a| c.coerce(a, &target, name))
        .collect::<R<Vec<_>>>()?;
    Ok((target, coerced))
}

pub(crate) fn typed_arg(c: &Compiler, arg: &CExpr, target: EvalType, name: &str) -> R<CExpr> {
    if arg.lit == Lit::Null {
        return c.coerce(arg, &target, "");
    }
    if arg.ty != target {
        return Err(anal(format!(
            "No matching signature for function {name}: {target} expected, got {}",
            arg.ty
        )));
    }
    Ok(arg.clone())
}

/// A date part argument: `DAY`, `WEEK(MONDAY)` (as `("WEEK", Some(0))`), or a string literal naming one.
pub(crate) fn date_part(e: &Expr, what: &str) -> R<(String, Option<u32>)> {
    match e.unnested() {
        Expr::Identifier(i) => Ok((i.value.to_ascii_uppercase(), None)),
        Expr::Function(f)
            if f.name.0.len() == 1 && f.name.0[0].value.eq_ignore_ascii_case("WEEK") =>
        {
            let day = match f.args.as_slice() {
                [FunctionArg::Expr(Expr::Identifier(d))] => d.value.to_ascii_uppercase(),
                _ => return Err(anal(format!("Invalid week start in {what}"))),
            };
            let index = [
                "MONDAY",
                "TUESDAY",
                "WEDNESDAY",
                "THURSDAY",
                "FRIDAY",
                "SATURDAY",
                "SUNDAY",
            ]
            .iter()
            .position(|d| *d == day)
            .ok_or_else(|| anal(format!("Invalid week start {day}")))?;
            Ok(("WEEK".into(), Some(index as u32)))
        }
        _ => Err(unsup(format!("{what} with a date part that is not a name"))),
    }
}

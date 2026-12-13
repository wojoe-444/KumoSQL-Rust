//! Expressions: literals, names, operators with BigQuery's three-valued logic and checked arithmetic, IN, LIKE,
//! BETWEEN, CASE, casts, constructors, subscripts and subqueries.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use kumosql_sql::{
    BinaryOperator, CaseWhen, DataType, Expr, IntervalLiteral, LikePatterns, LikeQuantifier,
    Literal, Parameter, StructExprField, StructField, SubscriptKind, UnaryOperator,
};

use crate::ast_util::{self as au, addr};
use crate::datetime as dt;
use crate::engine::{subscript_kind, Compiler, Cx, FromData, GroupInfo, Sig, Source};
use crate::error::{anal, rt, unsup, EvalFailure};
use crate::functions;
use crate::runtime::{bool_of, lift1, lift2, CExpr, ExprFn, Lit, R};
use crate::types::{self as ty, EvalType, Info};
use crate::value::{self as v, Interval, Value};

impl Compiler<'_> {
    pub(crate) fn expr(&self, node: &Expr, cx: &Cx) -> R<CExpr> {
        if let Some(r) = cx.replace.borrow().get(&addr(node)) {
            return Ok(r.clone());
        }
        if let Some(group) = &cx.group {
            let simple = matches!(
                node,
                Expr::Literal(Literal::Null | Literal::Bool(_))
                    | Expr::Identifier(_)
                    | Expr::CompoundIdentifier(_)
                    | Expr::Nested(_)
            );
            if !simple {
                if let Some(found) = self.group_key_match(node, group)? {
                    return Ok(found);
                }
            }
        }
        let value = self.expr_inner(node, cx)?;
        self.checked(value)
    }

    pub(crate) fn exprs(&self, nodes: &[Expr], cx: &Cx) -> R<Vec<CExpr>> {
        nodes.iter().map(|n| self.expr(n, cx)).collect()
    }

    /// The grouping key a post-GROUP BY expression stands for, or `None` (compile it from the keys).
    fn group_key_match(&self, node: &Expr, group: &GroupInfo) -> R<Option<CExpr>> {
        if let Some(direct) = group.by_node.get(&addr(node)) {
            return Ok(Some(direct.clone()));
        }
        let sig = self.signature(node, &group.base);
        let Some(found) = group.by_sig.get(&sig) else {
            return Ok(None);
        };
        if !au::has_column(node) && !group.always.contains(&sig) {
            return Err(unsup(
                "a constant expression equal to a GROUP BY expression some grouping sets leave out",
            ));
        }
        if self.keys_cover(node, group)? {
            return Ok(None);
        }
        Ok(Some(found.clone()))
    }

    /// Whether every column `node` reads (outside subqueries) is a grouping key, or sits in an operand that is one.
    fn keys_cover(&self, node: &Expr, group: &GroupInfo) -> R<bool> {
        for child in au::children(node) {
            let child = child.unnested();
            if matches!(
                child,
                Expr::Subquery(_) | Expr::Exists(_) | Expr::ArraySubquery(_)
            ) || matches!(child, Expr::Literal(Literal::Null | Literal::Bool(_)))
            {
                continue;
            }
            let sig = self.signature(child, &group.base);
            if let Expr::Literal(_) = child {
                if group.by_sig.contains_key(&sig) && !group.always.contains(&sig) {
                    return Err(unsup(
                        "a constant that equals a GROUP BY constant some grouping sets leave out",
                    ));
                }
                continue;
            }
            if group.by_node.contains_key(&addr(child)) {
                continue;
            }
            if au::path_parts(child).is_some() {
                let Sig::Col {
                    scope,
                    slot,
                    fields,
                } = &sig
                else {
                    return Ok(false);
                };
                let covered = group.by_sig.keys().any(|k| match k {
                    Sig::Col {
                        scope: s,
                        slot: c,
                        fields: f,
                    } => {
                        s == scope
                            && c == slot
                            && fields.len() >= f.len()
                            && fields[..f.len()] == f[..]
                    }
                    _ => false,
                });
                if !covered {
                    return Ok(false);
                }
                continue;
            }
            if group.by_sig.contains_key(&sig) {
                continue;
            }
            if !self.keys_cover(child, group)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn expr_inner(&self, node: &Expr, cx: &Cx) -> R<CExpr> {
        match node {
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                let parts = au::path_parts(node).unwrap();
                match self.resolve(&parts, &cx.scope)? {
                    Some(v) => Ok(v),
                    None => Err(anal(format!("Unrecognized name: {}", parts[0]))),
                }
            }
            Expr::Literal(l) => self.literal(l, cx),
            Expr::Parameter(p) => match p {
                Parameter::Named(name) => {
                    let key = name.trim_start_matches('@').to_lowercase();
                    let Some((t, value)) = self.params.get(&key) else {
                        return Err(anal(format!("Query parameter '{name}' not found")));
                    };
                    if !v::value_matches_type(value, t) {
                        return Err(anal(format!(
                            "Query parameter '{name}' does not hold a {t}"
                        )));
                    }
                    let mut c = CExpr::constant(t.clone(), value.clone());
                    if value.is_null() {
                        c.value = Some(Value::Null);
                    }
                    Ok(c)
                }
                Parameter::Positional => Err(unsup("positional query parameter")),
                Parameter::System(_) => Err(unsup("system variable")),
            },
            Expr::UnaryOp { op, expr } => self.unary(*op, expr, cx),
            Expr::BinaryOp { left, op, right } => self.binary(node, left, *op, right, cx),
            Expr::IsNull { expr, negated } => {
                let value = self.expr(expr, cx)?;
                let f = value.f.clone();
                let negated = *negated;
                Ok(CExpr::from_fn(EvalType::Bool, move |env| {
                    Ok(Value::Bool(f(env)?.is_null() != negated))
                }))
            }
            Expr::IsBool {
                expr,
                value,
                negated,
            } => {
                let mut operand = self.expr(expr, cx)?;
                if operand.lit == Lit::Null {
                    operand = self.coerce(&operand, &EvalType::Bool, "")?;
                }
                if operand.ty != EvalType::Bool {
                    return Err(anal(format!(
                        "IS TRUE/FALSE/UNKNOWN needs a BOOL, got {}",
                        operand.ty
                    )));
                }
                let f = operand.f.clone();
                let wanted = *value;
                let negated = *negated;
                Ok(CExpr::from_fn(EvalType::Bool, move |env| {
                    let x = f(env)?;
                    let hit = match wanted {
                        Some(b) => x == Value::Bool(b),
                        None => x.is_null(),
                    };
                    Ok(Value::Bool(hit != negated))
                }))
            }
            Expr::IsDistinctFrom {
                left,
                right,
                negated,
            } => {
                let (a, b) = (self.expr(left, cx)?, self.expr(right, cx)?);
                let (target, coerced) = self.unify(&[a, b], "Operand of IS DISTINCT FROM")?;
                if !target.groupable() {
                    return Err(anal(format!(
                        "IS DISTINCT FROM is not defined for {target}"
                    )));
                }
                let (fa, fb) = (coerced[0].f.clone(), coerced[1].f.clone());
                let negated = *negated;
                Ok(CExpr::from_fn(EvalType::Bool, move |env| {
                    let same = v::group_key(&fa(env)?) == v::group_key(&fb(env)?);
                    Ok(Value::Bool(if negated { same } else { !same }))
                }))
            }
            Expr::InList {
                expr,
                list,
                negated,
            } => {
                let r = self.in_list(expr, list, cx)?;
                Ok(not_if(r, *negated))
            }
            Expr::InSubquery {
                expr,
                subquery,
                negated,
            } => {
                let left = self.expr(expr, cx)?;
                let plan = self.query(subquery, &cx.scope)?;
                if plan.columns.len() != 1 {
                    return Err(anal("Subquery of IN must have only one output column"));
                }
                let elem = plan.columns[0].1.clone();
                let target =
                    ty::supertype(&[(left.ty.clone(), left.info()), (elem.clone(), Info::Plain)])?;
                if !target.equatable() {
                    return Err(anal(format!("IN is not defined for {target}")));
                }
                let left = self.coerce(&left, &target, "")?;
                let convert = elem != target;
                let (lf, run) = (left.f.clone(), plan.run.clone());
                let r = CExpr::from_fn(EvalType::Bool, move |env| {
                    let x = lf(env)?;
                    let rows = run(env)?;
                    let mut items = Vec::with_capacity(rows.len());
                    for r in rows {
                        let item = r.into_iter().next().unwrap_or(Value::Null);
                        items.push(if convert {
                            v::cast(&item, &target, env.ctx.zone)?
                        } else {
                            item
                        });
                    }
                    in_values(&x, &items)
                });
                Ok(not_if(r, *negated))
            }
            Expr::InUnnest {
                expr,
                array,
                negated,
            } => {
                let left = self.expr(expr, cx)?;
                let array = self.typed_empty(self.path_expr(array, cx)?, &left)?;
                if array.lit == Lit::Null {
                    return Err(anal("IN UNNEST of an untyped NULL"));
                }
                let EvalType::Array(elem) = &array.ty else {
                    return Err(anal("IN UNNEST needs an array"));
                };
                let elem = (**elem).clone();
                let target =
                    ty::supertype(&[(left.ty.clone(), left.info()), (elem.clone(), Info::Plain)])?;
                if !target.equatable() {
                    return Err(anal(format!("IN is not defined for {target}")));
                }
                let left = self.coerce(&left, &target, "")?;
                let convert = elem != target;
                let (lf, af) = (left.f.clone(), array.f.clone());
                let r = CExpr::from_fn(EvalType::Bool, move |env| {
                    let x = lf(env)?;
                    let items = match af(env)? {
                        Value::Array(items) => items,
                        _ => vec![],
                    };
                    let items = if convert {
                        items
                            .iter()
                            .map(|i| v::cast(i, &target, env.ctx.zone))
                            .collect::<R<Vec<_>>>()?
                    } else {
                        items
                    };
                    in_values(&x, &items)
                });
                Ok(not_if(r, *negated))
            }
            Expr::Between {
                expr,
                negated,
                low,
                high,
            } => {
                let values = vec![
                    self.expr(expr, cx)?,
                    self.expr(low, cx)?,
                    self.expr(high, cx)?,
                ];
                let (target, c) = self.unify(&values, "BETWEEN")?;
                if !target.comparable() {
                    return Err(anal(format!("BETWEEN is not defined for {target}")));
                }
                let (fv, fl, fh) = (c[0].f.clone(), c[1].f.clone(), c[2].f.clone());
                let r = CExpr::from_fn(EvalType::Bool, move |env| {
                    let (x, lo, hi) = (fv(env)?, fl(env)?, fh(env)?);
                    let ge = if x.is_null() || lo.is_null() {
                        None
                    } else {
                        Some(less(&lo, &x)? || eq_plain(&x, &lo)?)
                    };
                    let le = if x.is_null() || hi.is_null() {
                        None
                    } else {
                        Some(less(&x, &hi)? || eq_plain(&x, &hi)?)
                    };
                    Ok(match (ge, le) {
                        (Some(false), _) | (_, Some(false)) => Value::Bool(false),
                        (None, _) | (_, None) => Value::Null,
                        _ => Value::Bool(true),
                    })
                });
                Ok(not_if(r, *negated))
            }
            Expr::Like {
                expr,
                negated,
                pattern,
            } => {
                let value = self.expr(expr, cx)?;
                let pattern = self.expr(pattern, cx)?;
                let target = ty::supertype(&[
                    (value.ty.clone(), value.info()),
                    (pattern.ty.clone(), pattern.info()),
                ])?;
                if !matches!(target, EvalType::String | EvalType::Bytes) {
                    return Err(anal(format!(
                        "No matching signature for operator LIKE for argument types: {}, {}",
                        value.ty, pattern.ty
                    )));
                }
                let value = self.coerce(&value, &target, "")?;
                let pattern = self.coerce(&pattern, &target, "")?;
                let matcher = LikeMatcher::default();
                let r = lift2(&value, &pattern, EvalType::Bool, move |x, p, _| {
                    Ok(Value::Bool(matcher.matches(&x, &p)?))
                });
                Ok(not_if(r, *negated))
            }
            Expr::LikeQuantified {
                expr,
                negated,
                quantifier,
                patterns,
            } => self.quantified_like(expr, *negated, *quantifier, patterns, cx),
            Expr::Case {
                operand,
                branches,
                else_result,
            } => self.case(operand.as_deref(), branches, else_result.as_deref(), cx),
            Expr::Cast {
                expr,
                data_type,
                safe,
                format,
                time_zone,
            } => {
                if format.is_some() {
                    return Err(unsup("CAST ... FORMAT"));
                }
                if time_zone.is_some() {
                    return Err(unsup("CAST ... AT TIME ZONE"));
                }
                self.cast(expr, data_type, *safe, cx)
            }
            Expr::Extract {
                part,
                expr,
                time_zone,
            } => functions::time::extract(self, part, expr, time_zone.as_deref(), cx),
            Expr::Struct { fields, typed } => self.struct_expr(fields, typed.as_deref(), cx),
            Expr::Tuple(items) => {
                if items.len() < 2 {
                    return Err(unsup("tuple"));
                }
                let values = self.exprs(items, cx)?;
                Ok(struct_value(vec![None; values.len()], values))
            }
            Expr::Array {
                elements,
                element_type,
                ..
            } => {
                let declared = match element_type {
                    Some(t) => Some(EvalType::from_data_type(t)?),
                    None => None,
                };
                let values = self.exprs(elements, cx)?;
                self.array_literal(values, declared)
            }
            Expr::ArraySubquery(q) => {
                let plan = self.query(q, &cx.scope)?;
                if plan.columns.len() != 1 {
                    return Err(anal(
                        "ARRAY subquery cannot have more than one column unless using SELECT AS STRUCT",
                    ));
                }
                let elem = plan.columns[0].1.clone();
                if elem.is_array() {
                    return Err(anal("Cannot use array subquery with column of type ARRAY"));
                }
                let run = plan.run.clone();
                let ordered = plan.ordered;
                Ok(CExpr::from_fn(EvalType::array(elem), move |env| {
                    let rows = run(env)?;
                    let values: Vec<Value> = rows
                        .into_iter()
                        .map(|r| r.into_iter().next().unwrap_or(Value::Null))
                        .collect();
                    if !ordered && !v::all_identical(&values) {
                        env.ctx.nondet(
                            "ARRAY(subquery) without ORDER BY: element order is not determined",
                        );
                    }
                    Ok(Value::Array(values))
                }))
            }
            Expr::Subscript { expr, kind, index } => self.subscript(expr, *kind, index, cx),
            Expr::FieldAccess { expr, field } => {
                if let Some(parts) = au::path_parts(node) {
                    if let Some(v) = self.resolve(&parts, &cx.scope)? {
                        return Ok(v);
                    }
                }
                let base = self.expr(expr, cx)?;
                self.field_access(&base, &field.value)
            }
            Expr::Function(f) => {
                if au::is_aggregate_call(f) || au::is_window_call(f) {
                    if cx.in_agg {
                        return Err(anal("Aggregations of aggregations are not allowed"));
                    }
                    let kind = if au::is_window_call(f) {
                        "Analytic"
                    } else {
                        "Aggregate"
                    };
                    return Err(anal(format!(
                        "{kind} function not allowed in {}",
                        cx.no_agg.as_deref().unwrap_or("this context")
                    )));
                }
                functions::compile_call(self, f, cx)
            }
            Expr::Subquery(q) => {
                let plan = self.query(q, &cx.scope)?;
                if plan.columns.len() != 1 {
                    return Err(anal(
                        "Scalar subquery cannot have more than one column unless using SELECT AS STRUCT",
                    ));
                }
                let run = plan.run.clone();
                Ok(CExpr::from_fn(plan.columns[0].1.clone(), move |env| {
                    let mut rows = run(env)?;
                    if rows.len() > 1 {
                        return Err(rt("Scalar subquery produced more than one element"));
                    }
                    Ok(rows
                        .pop()
                        .and_then(|r| r.into_iter().next())
                        .unwrap_or(Value::Null))
                }))
            }
            Expr::Exists(q) => {
                let plan = self.query(q, &cx.scope)?;
                let run = plan.run.clone();
                Ok(CExpr::from_fn(EvalType::Bool, move |env| {
                    Ok(Value::Bool(!run(env)?.is_empty()))
                }))
            }
            Expr::ScalarWith { bindings, body } => self.scalar_with(bindings, body, cx),
            Expr::Lambda { .. } => Err(unsup("lambda outside a function that takes one")),
            Expr::NamedArg { .. } => Err(unsup("named argument")),
            Expr::Nested(inner) => self.expr(inner, cx),
            Expr::Default => Err(anal("DEFAULT is not allowed here")),
        }
    }

    // --- literals --------------------------------------------------------------------------------------------

    fn literal(&self, l: &Literal, cx: &Cx) -> R<CExpr> {
        Ok(match l {
            Literal::Null => CExpr::null(),
            Literal::Bool(b) => CExpr::constant(EvalType::Bool, Value::Bool(*b)),
            Literal::Int(text) => {
                CExpr::constant(EvalType::Int64, Value::Int64(int_literal(text, false)?))
            }
            Literal::Float(text) => {
                let value: f64 = text
                    .parse()
                    .map_err(|_| unsup(format!("number literal {text}")))?;
                if value.is_infinite() {
                    return Err(anal(format!("Invalid floating point literal: {text}")));
                }
                let mut c = CExpr::constant(EvalType::Float64, Value::Float64(value));
                c.exact = Some(text.clone());
                c
            }
            Literal::Numeric(text) => {
                let scaled = v::parse_numeric_text(text)
                    .map_err(|_| anal(format!("Invalid NUMERIC literal: {text}")))?;
                typed_literal(EvalType::Numeric, v::num_value(scaled)?)
            }
            Literal::BigNumeric(text) => {
                let value = v::parse_bignumeric_text(text)
                    .map_err(|_| anal(format!("Invalid BIGNUMERIC literal: {text}")))?;
                typed_literal(EvalType::BigNumeric, Value::BigNumeric(value))
            }
            Literal::String(s) => CExpr::constant(EvalType::String, Value::String(s.value.clone())),
            Literal::Bytes(b) => CExpr::constant(EvalType::Bytes, Value::Bytes(b.value.clone())),
            Literal::Date(t) => typed_literal(
                EvalType::Date,
                Value::Date(dt::parse_date(t).map_err(|e| literal_error(e, "DATE", t))?),
            ),
            Literal::Datetime(t) => typed_literal(
                EvalType::Datetime,
                Value::Datetime(
                    dt::parse_datetime(t).map_err(|e| literal_error(e, "DATETIME", t))?,
                ),
            ),
            Literal::Time(t) => typed_literal(
                EvalType::Time,
                Value::Time(dt::parse_time(t).map_err(|e| literal_error(e, "TIME", t))?),
            ),
            Literal::Timestamp(t) => typed_literal(
                EvalType::Timestamp,
                Value::Timestamp(
                    dt::parse_timestamp(t, self.zone)
                        .map_err(|e| literal_error(e, "TIMESTAMP", t))?,
                ),
            ),
            Literal::Interval(i) => return self.interval(i, cx),
            Literal::Json(t) => {
                let parsed = functions::misc::parse_json(t)
                    .map_err(|_| anal(format!("Invalid JSON literal: {t}")))?;
                typed_literal(EvalType::Json, Value::Json(parsed))
            }
            Literal::Range { .. } => return Err(unsup("RANGE literal")),
        })
    }

    fn interval(&self, i: &IntervalLiteral, cx: &Cx) -> R<CExpr> {
        let unit = i.leading.to_ascii_uppercase();
        if let Some(trailing) = &i.trailing {
            let Expr::Literal(Literal::String(s)) = i.value.as_ref() else {
                return Err(unsup("interval span of a non-literal"));
            };
            let value = dt::parse_interval_span(&s.value, &unit, &trailing.to_ascii_uppercase())?;
            return Ok(CExpr::constant(EvalType::Interval, Value::Interval(value)));
        }
        if let Expr::Literal(Literal::String(s)) = i.value.as_ref() {
            let value = dt::interval_from_text(&s.value, &unit)?;
            return Ok(CExpr::constant(EvalType::Interval, Value::Interval(value)));
        }
        if !dt::is_interval_unit(&unit) {
            dt::interval_of(&unit, 0)?;
        }
        let mut count = self.expr(&i.value, cx)?;
        if count.lit == Lit::Null {
            count = self.coerce(&count, &EvalType::Int64, "")?;
        }
        if count.ty != EvalType::Int64 {
            return Err(anal(format!(
                "INTERVAL count must be INT64, got {}",
                count.ty
            )));
        }
        Ok(lift1(&count, EvalType::Interval, move |n, _| {
            Ok(Value::Interval(dt::interval_of(
                &unit,
                n.as_i64().unwrap(),
            )?))
        }))
    }

    // --- operators -------------------------------------------------------------------------------------------

    fn unary(&self, op: UnaryOperator, inner: &Expr, cx: &Cx) -> R<CExpr> {
        match op {
            UnaryOperator::Not => {
                let operand = self.expr(inner, cx)?;
                let value = self.logical_operand(operand, "NOT")?;
                let f = value.f.clone();
                Ok(CExpr::from_fn(EvalType::Bool, move |env| {
                    Ok(match f(env)? {
                        Value::Bool(b) => Value::Bool(!b),
                        _ => Value::Null,
                    })
                }))
            }
            UnaryOperator::Minus => {
                if let Expr::Literal(Literal::Int(text)) = inner {
                    return Ok(CExpr::constant(
                        EvalType::Int64,
                        Value::Int64(int_literal(text, true)?),
                    ));
                }
                let value = self.expr(inner, cx)?;
                if let (Some(Value::Float64(x)), Lit::Literal) = (&value.value, value.lit) {
                    let mut c = CExpr::constant(EvalType::Float64, Value::Float64(-x));
                    c.exact = value.exact.as_ref().map(|e| format!("-{e}"));
                    return Ok(c);
                }
                if let (Some(Value::Numeric(d)), true) =
                    (&value.value, value.ty == EvalType::Numeric)
                {
                    return Ok(typed_literal(EvalType::Numeric, v::num_value(-d.scaled())?));
                }
                if let (Some(Value::BigNumeric(d)), true) =
                    (&value.value, value.ty == EvalType::BigNumeric)
                {
                    return Ok(typed_literal(
                        EvalType::BigNumeric,
                        Value::BigNumeric(crate::numeric::big_neg(d)?),
                    ));
                }
                let f = value.f.clone();
                let lit = if value.lit == Lit::Null {
                    Lit::Literal
                } else {
                    Lit::None
                };
                let mut out = match value.ty {
                    EvalType::Int64 => lift1(&value, EvalType::Int64, |x, _| {
                        Ok(Value::Int64(
                            x.as_i64()
                                .unwrap()
                                .checked_neg()
                                .ok_or_else(v::int_overflow)?,
                        ))
                    }),
                    EvalType::Numeric => lift1(&value, EvalType::Numeric, |x, _| {
                        v::num_value(-v::num_of(&x)?)
                    }),
                    EvalType::BigNumeric => lift1(&value, EvalType::BigNumeric, |x, _| match x {
                        Value::BigNumeric(d) => Ok(Value::BigNumeric(crate::numeric::big_neg(&d)?)),
                        other => Ok(other),
                    }),
                    EvalType::Float64 => lift1(&value, EvalType::Float64, |x, _| {
                        Ok(Value::Float64(-x.as_f64().unwrap()))
                    }),
                    EvalType::Interval => lift1(&value, EvalType::Interval, |x, _| match x {
                        Value::Interval(i) => Ok(Value::Interval(i.neg())),
                        other => Ok(other),
                    }),
                    _ => {
                        return Err(anal(format!(
                            "No matching signature for operator - for argument type {}",
                            value.ty
                        )))
                    }
                };
                let _ = f;
                out.lit = lit;
                Ok(out)
            }
            UnaryOperator::Plus => {
                let value = self.expr(inner, cx)?;
                if !value.ty.is_numeric() && value.lit != Lit::Null {
                    return Err(anal(format!(
                        "No matching signature for operator + for argument type {}",
                        value.ty
                    )));
                }
                Ok(value)
            }
            UnaryOperator::BitNot => {
                let mut value = self.expr(inner, cx)?;
                if value.lit == Lit::Null {
                    value = self.coerce(&value, &EvalType::Int64, "")?;
                }
                if value.ty != EvalType::Int64 {
                    if value.ty == EvalType::Bytes {
                        return Err(unsup("bitwise ~ on BYTES"));
                    }
                    return Err(anal(format!(
                        "No matching signature for operator ~ for argument type {}",
                        value.ty
                    )));
                }
                Ok(lift1(&value, EvalType::Int64, |x, _| {
                    Ok(Value::Int64(!x.as_i64().unwrap()))
                }))
            }
        }
    }

    fn logical_operand(&self, value: CExpr, what: &str) -> R<CExpr> {
        if value.lit == Lit::Null {
            return self.coerce(&value, &EvalType::Bool, "");
        }
        if value.ty != EvalType::Bool {
            return Err(anal(format!(
                "{what} needs BOOL arguments, got {}",
                value.ty
            )));
        }
        Ok(value)
    }

    fn binary(
        &self,
        node: &Expr,
        left: &Expr,
        op: BinaryOperator,
        right: &Expr,
        cx: &Cx,
    ) -> R<CExpr> {
        use BinaryOperator as B;
        match op {
            B::And | B::Or => {
                let mut operands: Vec<&Expr> = Vec::new();
                flatten(node, op, &mut operands);
                let mut fns: Vec<ExprFn> = Vec::new();
                for o in operands {
                    let value = self.expr(o, cx)?;
                    fns.push(self.logical_operand(value, op.as_str())?.f.clone());
                }
                let decisive = op == B::Or;
                Ok(CExpr::from_fn(EvalType::Bool, move |env| {
                    let mut unknown = false;
                    let mut error: Option<EvalFailure> = None;
                    let mut decided = false;
                    for f in &fns {
                        match f(env) {
                            Err(EvalFailure::RuntimeError(m)) => {
                                if decided {
                                    env.ctx.nondet(
                                        "AND/OR operand fails after another decided the result",
                                    );
                                    continue;
                                }
                                error = Some(EvalFailure::RuntimeError(m));
                            }
                            Err(other) => return Err(other),
                            Ok(Value::Bool(b)) if b == decisive => {
                                if error.is_some() {
                                    env.ctx.nondet(
                                        "AND/OR operand fails while another decides the result",
                                    );
                                }
                                decided = true;
                            }
                            Ok(Value::Null) => unknown = true,
                            Ok(_) => {}
                        }
                    }
                    if decided {
                        return Ok(Value::Bool(decisive));
                    }
                    if let Some(e) = error {
                        return Err(e);
                    }
                    Ok(if unknown {
                        Value::Null
                    } else {
                        Value::Bool(!decisive)
                    })
                }))
            }
            B::Eq | B::NotEq | B::Lt | B::LtEq | B::Gt | B::GtEq => {
                let (a, b) = (self.expr(left, cx)?, self.expr(right, cx)?);
                self.comparison(op, a, b)
            }
            B::Plus | B::Minus => {
                let (a, b) = (self.expr(left, cx)?, self.expr(right, cx)?);
                self.plus_minus(op == B::Plus, a, b)
            }
            B::Multiply => {
                let (a, b) = (self.expr(left, cx)?, self.expr(right, cx)?);
                self.multiply(a, b)
            }
            B::Divide => {
                let (mut a, mut b) = (self.expr(left, cx)?, self.expr(right, cx)?);
                if a.lit == Lit::Null && b.lit == Lit::Null {
                    return Err(unsup("/ of two NULL literals (BigQuery's typing of two untyped NULLs is not established)"));
                }
                if a.ty == EvalType::Interval && b.ty == EvalType::Int64 && a.lit != Lit::Null {
                    return Ok(lift2(&a, &b, EvalType::Interval, |x, n, _| match x {
                        Value::Interval(i) => Ok(Value::Interval(dt::interval_divide(
                            i,
                            n.as_i64().unwrap(),
                        )?)),
                        other => Ok(other),
                    }));
                }
                if a.lit == Lit::Null {
                    a = self.coerce(&a, &b.ty, "")?;
                }
                if b.lit == Lit::Null {
                    b = self.coerce(&b, &a.ty, "")?;
                }
                self.numeric_binary(Arith::Div, a, b)
            }
            B::Concat => {
                let (a, b) = (self.expr(left, cx)?, self.expr(right, cx)?);
                if a.ty.is_array() || b.ty.is_array() {
                    return functions::array::array_concat(self, vec![a, b]);
                }
                let text = |x: &CExpr| {
                    x.lit == Lit::Null || matches!(x.ty, EvalType::String | EvalType::Bytes)
                };
                if !text(&a) || !text(&b) {
                    return Err(unsup(
                        "|| of a value that is not STRING or BYTES (BigQuery casts it; the text form is not verified)",
                    ));
                }
                let target = ty::supertype(&[(a.ty.clone(), a.info()), (b.ty.clone(), b.info())])?;
                if !matches!(target, EvalType::String | EvalType::Bytes) {
                    return Err(anal(format!(
                        "No matching signature for operator || for argument types: {}, {}",
                        a.ty, b.ty
                    )));
                }
                let (a, b) = (self.coerce(&a, &target, "")?, self.coerce(&b, &target, "")?);
                Ok(lift2(&a, &b, target, |x, y, _| {
                    Ok(match (x, y) {
                        (Value::String(p), Value::String(q)) => Value::String(p + &q),
                        (Value::Bytes(mut p), Value::Bytes(q)) => {
                            p.extend(q);
                            Value::Bytes(p)
                        }
                        _ => Value::Null,
                    })
                }))
            }
            B::BitAnd | B::BitOr | B::BitXor | B::ShiftLeft | B::ShiftRight => {
                let (mut a, mut b) = (self.expr(left, cx)?, self.expr(right, cx)?);
                if a.lit == Lit::Null {
                    a = self.coerce(&a, &EvalType::Int64, "")?;
                }
                if b.lit == Lit::Null {
                    b = self.coerce(&b, &EvalType::Int64, "")?;
                }
                if a.ty != EvalType::Int64 || b.ty != EvalType::Int64 {
                    if a.ty == EvalType::Bytes || b.ty == EvalType::Bytes {
                        return Err(unsup(format!("bitwise {} on BYTES", op.as_str())));
                    }
                    return Err(anal(format!(
                        "No matching signature for operator {} for argument types: {}, {}",
                        op.as_str(),
                        a.ty,
                        b.ty
                    )));
                }
                Ok(lift2(&a, &b, EvalType::Int64, move |x, y, _| {
                    let (x, y) = (x.as_i64().unwrap(), y.as_i64().unwrap());
                    Ok(Value::Int64(match op {
                        B::BitAnd => x & y,
                        B::BitOr => x | y,
                        B::BitXor => x ^ y,
                        B::ShiftLeft => {
                            if y < 0 {
                                return Err(rt("Bitwise shift by negative offset."));
                            }
                            if y >= 64 {
                                0
                            } else {
                                ((x as u64) << y) as i64
                            }
                        }
                        _ => {
                            if y < 0 {
                                return Err(rt("Bitwise shift by negative offset."));
                            }
                            if y >= 64 {
                                0
                            } else {
                                ((x as u64) >> y) as i64
                            }
                        }
                    }))
                }))
            }
        }
    }

    pub(crate) fn comparison(&self, op: BinaryOperator, a: CExpr, b: CExpr) -> R<CExpr> {
        let (target, c) = self.unify(&[a, b], &format!("Operand of {}", op.as_str()))?;
        if matches!(op, BinaryOperator::Eq | BinaryOperator::NotEq) {
            if !target.equatable() {
                if target.is_array() {
                    return Err(unsup("array equality"));
                }
                return Err(anal(format!(
                    "Equality is not defined for arguments of type {target}"
                )));
            }
        } else if !target.comparable() {
            return Err(anal(format!(
                "Less than is not defined for arguments of type {target}"
            )));
        }
        let (fa, fb) = (c[0].f.clone(), c[1].f.clone());
        Ok(CExpr::from_fn(EvalType::Bool, move |env| {
            let (x, y) = (fa(env)?, fb(env)?);
            if matches!(op, BinaryOperator::Eq | BinaryOperator::NotEq) {
                return Ok(match v::sql_equal(&x, &y)? {
                    None => Value::Null,
                    Some(e) => Value::Bool(if op == BinaryOperator::Eq { e } else { !e }),
                });
            }
            if x.is_null() || y.is_null() {
                return Ok(Value::Null);
            }
            Ok(Value::Bool(match op {
                BinaryOperator::Lt => less(&x, &y)?,
                BinaryOperator::Gt => less(&y, &x)?,
                BinaryOperator::LtEq => less(&x, &y)? || eq_plain(&x, &y)?,
                _ => less(&y, &x)? || eq_plain(&x, &y)?,
            }))
        }))
    }

    pub(crate) fn numeric_binary(&self, op: Arith, a: CExpr, b: CExpr) -> R<CExpr> {
        let mut target = if op == Arith::Div && a.ty == EvalType::Int64 && b.ty == EvalType::Int64 {
            EvalType::Float64
        } else {
            ty::supertype(&[(a.ty.clone(), a.info()), (b.ty.clone(), b.info())])?
        };
        if op == Arith::Div && target == EvalType::Int64 {
            target = EvalType::Float64;
        }
        if !target.is_number() {
            return Err(anal(format!(
                "No matching signature for operator {} for argument types: {}, {}",
                op.symbol(),
                a.ty,
                b.ty
            )));
        }
        let (a, b) = (self.coerce(&a, &target, "")?, self.coerce(&b, &target, "")?);
        Ok(lift2(&a, &b, target, move |x, y, _| arith(op, &x, &y)))
    }

    fn plus_minus(&self, plus: bool, mut a: CExpr, mut b: CExpr) -> R<CExpr> {
        let sym = if plus { "+" } else { "-" };
        if a.lit == Lit::Null && b.lit == Lit::Null {
            return Err(unsup(format!("{sym} of two NULL literals (BigQuery's typing of two untyped NULLs is not established)")));
        }
        let (ka, kb) = (a.ty.clone(), b.ty.clone());
        let temporal =
            |t: &EvalType| matches!(t, EvalType::Date | EvalType::Datetime | EvalType::Timestamp);
        if ka == EvalType::Interval
            && kb == EvalType::Interval
            && a.lit != Lit::Null
            && b.lit != Lit::Null
        {
            let sign = if plus { 1 } else { -1 };
            return Ok(lift2(&a, &b, EvalType::Interval, move |x, y, _| {
                match (x, y) {
                    (Value::Interval(p), Value::Interval(q)) => {
                        let ovf = || rt("Interval overflow");
                        Ok(Value::Interval(dt::check_interval(Interval::new(
                            p.months.checked_add(sign * q.months).ok_or_else(ovf)?,
                            p.days.checked_add(sign * q.days).ok_or_else(ovf)?,
                            p.micros.checked_add(sign * q.micros).ok_or_else(ovf)?,
                        ))?))
                    }
                    _ => Ok(Value::Null),
                }
            }));
        }
        if kb == EvalType::Interval && b.lit != Lit::Null && temporal(&ka) {
            return self.temporal_plus(&ka, false, a, b, if plus { 1 } else { -1 });
        }
        if plus && ka == EvalType::Interval && a.lit != Lit::Null && temporal(&kb) {
            return self.temporal_plus(&kb.clone(), true, a, b, 1);
        }
        if !plus && ka == kb && (temporal(&ka) || ka == EvalType::Time) && a.lit != Lit::Null {
            return match ka {
                EvalType::Date => Ok(lift2(&a, &b, EvalType::Interval, |x, y, _| match (x, y) {
                    (Value::Date(p), Value::Date(q)) => Ok(Value::Interval(dt::check_interval(
                        Interval::new(0, (p - q).num_days(), 0),
                    )?)),
                    _ => Ok(Value::Null),
                })),
                EvalType::Timestamp => {
                    Ok(lift2(&a, &b, EvalType::Interval, |x, y, _| match (x, y) {
                        (Value::Timestamp(p), Value::Timestamp(q)) => Ok(Value::Interval(
                            dt::check_interval(Interval::new(0, 0, p - q))?,
                        )),
                        _ => Ok(Value::Null),
                    }))
                }
                _ => Err(unsup(format!("{ka} - {ka} as an INTERVAL"))),
            };
        }
        if (a.ty.is_number() || a.lit == Lit::Null) && (b.ty.is_number() || b.lit == Lit::Null) {
            if a.lit == Lit::Null {
                a = self.coerce(&a, &b.ty, "")?;
            }
            if b.lit == Lit::Null {
                b = self.coerce(&b, &a.ty, "")?;
            }
            return self.numeric_binary(if plus { Arith::Add } else { Arith::Sub }, a, b);
        }
        if (ka == EvalType::Date && kb == EvalType::Int64)
            || (ka == EvalType::Int64 && kb == EvalType::Date)
        {
            return Err(unsup("DATE +/- INT64"));
        }
        Err(anal(format!(
            "No matching signature for operator {sym} for argument types: {}, {}",
            a.ty, b.ty
        )))
    }

    fn temporal_plus(
        &self,
        value_type: &EvalType,
        interval_first: bool,
        a: CExpr,
        b: CExpr,
        sign: i64,
    ) -> R<CExpr> {
        let result = if *value_type == EvalType::Timestamp {
            EvalType::Timestamp
        } else {
            EvalType::Datetime
        };
        Ok(lift2(&a, &b, result, move |x, y, env| {
            let (value, interval) = if interval_first { (y, x) } else { (x, y) };
            let Value::Interval(i) = interval else {
                return Ok(Value::Null);
            };
            let i = if sign < 0 { i.neg() } else { i };
            match value {
                Value::Timestamp(m) => Ok(Value::Timestamp(dt::timestamp_add_interval(
                    m,
                    i,
                    env.ctx.zone,
                )?)),
                Value::Date(d) => Ok(Value::Datetime(dt::datetime_add_interval(
                    d.and_hms_opt(0, 0, 0).unwrap(),
                    i,
                )?)),
                Value::Datetime(d) => Ok(Value::Datetime(dt::datetime_add_interval(d, i)?)),
                _ => Ok(Value::Null),
            }
        }))
    }

    fn multiply(&self, mut a: CExpr, mut b: CExpr) -> R<CExpr> {
        if a.lit == Lit::Null && b.lit == Lit::Null {
            return Err(unsup("* of two NULL literals (BigQuery's typing of two untyped NULLs is not established)"));
        }
        let interval_int = (a.ty == EvalType::Interval && b.ty == EvalType::Int64)
            || (a.ty == EvalType::Int64 && b.ty == EvalType::Interval);
        if interval_int && a.lit != Lit::Null && b.lit != Lit::Null {
            let (i, n) = if a.ty == EvalType::Interval {
                (a, b)
            } else {
                (b, a)
            };
            return Ok(lift2(&i, &n, EvalType::Interval, |x, k, _| match (x, k) {
                (Value::Interval(p), Value::Int64(k)) => {
                    let ovf = v::int_overflow;
                    Ok(Value::Interval(dt::check_interval(Interval::new(
                        p.months.checked_mul(k).ok_or_else(ovf)?,
                        p.days.checked_mul(k).ok_or_else(ovf)?,
                        p.micros.checked_mul(k).ok_or_else(ovf)?,
                    ))?))
                }
                _ => Ok(Value::Null),
            }));
        }
        if (a.ty == EvalType::Interval && b.ty == EvalType::Float64)
            || (a.ty == EvalType::Float64 && b.ty == EvalType::Interval)
        {
            return Err(unsup("INTERVAL * FLOAT64"));
        }
        if a.lit == Lit::Null {
            a = self.coerce(&a, &b.ty, "")?;
        }
        if b.lit == Lit::Null {
            b = self.coerce(&b, &a.ty, "")?;
        }
        self.numeric_binary(Arith::Mul, a, b)
    }

    // --- IN, LIKE ----------------------------------------------------------------------------------------------

    fn in_list(&self, expr: &Expr, list: &[Expr], cx: &Cx) -> R<CExpr> {
        let left = self.expr(expr, cx)?;
        if list.is_empty() {
            return Err(anal("IN list is empty"));
        }
        let mut values = vec![left];
        values.extend(self.exprs(list, cx)?);
        let (target, coerced) = self.unify(&values, "IN")?;
        if !target.equatable() {
            if target.is_array() {
                return Err(unsup("IN over arrays"));
            }
            return Err(anal(format!("IN is not defined for {target}")));
        }
        let lf = coerced[0].f.clone();
        let fns: Vec<ExprFn> = coerced[1..].iter().map(|e| e.f.clone()).collect();
        Ok(CExpr::from_fn(EvalType::Bool, move |env| {
            let x = lf(env)?;
            if x.is_null() {
                return Ok(Value::Null);
            }
            let mut unknown = false;
            for f in &fns {
                match v::sql_equal(&x, &f(env)?)? {
                    Some(true) => return Ok(Value::Bool(true)),
                    None => unknown = true,
                    Some(false) => {}
                }
            }
            Ok(if unknown {
                Value::Null
            } else {
                Value::Bool(false)
            })
        }))
    }

    /// The untyped literal `[]` searched against `other` takes `other`'s type.
    pub(crate) fn typed_empty(&self, array: CExpr, other: &CExpr) -> R<CExpr> {
        if array.lit == Lit::Literal
            && matches!(&array.value, Some(Value::Array(a)) if a.is_empty())
        {
            return self.coerce(&array, &EvalType::array(other.ty.clone()), "");
        }
        Ok(array)
    }

    fn quantified_like(
        &self,
        expr: &Expr,
        negated: bool,
        quantifier: LikeQuantifier,
        patterns: &LikePatterns,
        cx: &Cx,
    ) -> R<CExpr> {
        let is_any = !matches!(quantifier, LikeQuantifier::All);
        let value = self.expr(expr, cx)?;
        let (value, source): (CExpr, PatternSource) = match patterns {
            LikePatterns::List(list) => {
                let mut all = vec![value];
                all.extend(self.exprs(list, cx)?);
                let (target, coerced) = self.unify(&all, "LIKE")?;
                if !matches!(target, EvalType::String | EvalType::Bytes) {
                    return Err(anal(format!("LIKE is not defined for {target}")));
                }
                let fns: Vec<ExprFn> = coerced[1..].iter().map(|c| c.f.clone()).collect();
                (
                    coerced[0].clone(),
                    Rc::new(move |env| fns.iter().map(|f| f(env)).collect::<R<Vec<_>>>()),
                )
            }
            LikePatterns::Unnest(array) => {
                let array = self.typed_empty(self.expr(array, cx)?, &value)?;
                let EvalType::Array(elem) = &array.ty else {
                    return Err(anal("LIKE ANY UNNEST needs an array"));
                };
                let target = ty::supertype(&[
                    (value.ty.clone(), value.info()),
                    ((**elem).clone(), Info::Plain),
                ])?;
                if !matches!(target, EvalType::String | EvalType::Bytes) {
                    return Err(anal(format!("LIKE is not defined for {target}")));
                }
                let value = self.coerce(&value, &target, "")?;
                if **elem != target {
                    return Err(anal("LIKE pattern array of another type"));
                }
                let af = array.f.clone();
                (
                    value,
                    Rc::new(move |env| match af(env)? {
                        Value::Array(items) => Ok(items),
                        _ => Ok(vec![]),
                    }),
                )
            }
            LikePatterns::Subquery(_) => return Err(unsup("LIKE ANY with a subquery")),
        };
        let vf = value.f.clone();
        let matcher = LikeMatcher::default();
        Ok(CExpr::from_fn(EvalType::Bool, move |env| {
            let x = vf(env)?;
            let patterns = source(env)?;
            if patterns.is_empty() {
                return Ok(Value::Bool(!is_any));
            }
            let mut results = Vec::with_capacity(patterns.len());
            for p in &patterns {
                if x.is_null() || p.is_null() {
                    results.push(None);
                } else {
                    let m = matcher.matches(&x, p)?;
                    results.push(Some(m != negated));
                }
            }
            Ok(if is_any {
                if results.contains(&Some(true)) {
                    Value::Bool(true)
                } else if results.contains(&None) {
                    Value::Null
                } else {
                    Value::Bool(false)
                }
            } else if results.contains(&Some(false)) {
                Value::Bool(false)
            } else if results.contains(&None) {
                Value::Null
            } else {
                Value::Bool(true)
            })
        }))
    }

    // --- conditionals ------------------------------------------------------------------------------------------

    fn case(
        &self,
        operand: Option<&Expr>,
        branches: &[CaseWhen],
        else_result: Option<&Expr>,
        cx: &Cx,
    ) -> R<CExpr> {
        let mut results = Vec::new();
        for b in branches {
            results.push(self.expr(&b.result, cx)?);
        }
        results.push(match else_result {
            Some(e) => self.expr(e, cx)?,
            None => CExpr::null(),
        });
        let (result_type, coerced) = self.unify(&results, "CASE result")?;
        let branch_fns: Vec<ExprFn> = coerced[..branches.len()]
            .iter()
            .map(|e| e.f.clone())
            .collect();
        let default_fn = coerced[branches.len()].f.clone();
        if let Some(op) = operand {
            let mut all = vec![self.expr(op, cx)?];
            for b in branches {
                all.push(self.expr(&b.condition, cx)?);
            }
            let (target, unified) = self.unify(&all, "CASE")?;
            if !target.equatable() {
                return Err(anal(format!(
                    "CASE operand of type {target} cannot be compared"
                )));
            }
            let of = unified[0].f.clone();
            let when_fns: Vec<ExprFn> = unified[1..].iter().map(|e| e.f.clone()).collect();
            return Ok(CExpr::from_fn(result_type, move |env| {
                let x = of(env)?;
                for (w, b) in when_fns.iter().zip(&branch_fns) {
                    if v::sql_equal(&x, &w(env)?)? == Some(true) {
                        return b(env);
                    }
                }
                default_fn(env)
            }));
        }
        let mut conds: Vec<ExprFn> = Vec::new();
        for b in branches {
            let c = self.expr(&b.condition, cx)?;
            conds.push(self.logical_operand(c, "CASE WHEN")?.f.clone());
        }
        Ok(CExpr::from_fn(result_type, move |env| {
            for (c, b) in conds.iter().zip(&branch_fns) {
                if bool_of(&c(env)?) == Some(true) {
                    return b(env);
                }
            }
            default_fn(env)
        }))
    }

    // --- casts -------------------------------------------------------------------------------------------------

    fn cast(&self, inner: &Expr, data_type: &DataType, safe: bool, cx: &Cx) -> R<CExpr> {
        let target = EvalType::from_data_type(data_type)?;
        let value = self.expr(inner, cx)?;
        if (value.ty == EvalType::Json || target == EvalType::Json)
            && (value.ty != target || value.lit == Lit::Null)
        {
            return Err(unsup("CAST to or from JSON"));
        }
        if let (Some(exact), EvalType::Numeric) = (&value.exact, &target) {
            if let Some(s) = v::parse_scaled(exact).filter(|s| v::num_check(*s).is_ok()) {
                return Ok(typed_literal(EvalType::Numeric, v::num_value(s)?));
            }
        }
        if let (Some(exact), EvalType::BigNumeric) = (&value.exact, &target) {
            if let Ok(b) = exact.parse::<crate::numeric::BigNumeric>() {
                return Ok(typed_literal(EvalType::BigNumeric, Value::BigNumeric(b)));
            }
        }
        if !safe {
            if let Some(lv) = value.literal_value().filter(|x| !x.is_null()) {
                if !v::castable(&value.ty, &target) {
                    return Err(anal(format!("Invalid cast from {} to {target}", value.ty)));
                }
                if let Ok(folded) = v::cast(lv, &target, self.zone) {
                    return Ok(typed_literal(target, folded));
                }
            }
        }
        self.cast_value(value, target, safe)
    }

    pub(crate) fn cast_value(&self, value: CExpr, target: EvalType, safe: bool) -> R<CExpr> {
        if value.lit == Lit::Null {
            let f = value.f.clone();
            return Ok(CExpr::new(target, f));
        }
        if !v::castable(&value.ty, &target) {
            return Err(anal(format!("Invalid cast from {} to {target}", value.ty)));
        }
        let f = value.f.clone();
        let t = target.clone();
        Ok(CExpr::from_fn(target, move |env| {
            let x = f(env)?;
            if x.is_null() {
                return Ok(Value::Null);
            }
            match v::cast(&x, &t, env.ctx.zone) {
                Err(EvalFailure::RuntimeError(_)) if safe => Ok(Value::Null),
                other => other,
            }
        }))
    }

    // --- constructors ------------------------------------------------------------------------------------------

    fn struct_expr(
        &self,
        fields: &[StructExprField],
        typed: Option<&[StructField]>,
        cx: &Cx,
    ) -> R<CExpr> {
        if let Some(typed) = typed {
            let target = EvalType::from_data_type(&DataType::Struct(typed.to_vec()))?;
            if fields.len() != typed.len() {
                return Err(anal("STRUCT constructor has the wrong number of fields"));
            }
            let mut values = Vec::new();
            for (f, (_, ft)) in fields.iter().zip(target.fields()) {
                if f.alias.is_some() {
                    return Err(anal("STRUCT<...> constructor fields cannot have aliases"));
                }
                let value = self.expr(&f.expr, cx)?;
                values.push(self.coerce(&value, ft, "STRUCT field")?);
            }
            let names: Vec<Option<String>> =
                target.fields().iter().map(|(n, _)| n.clone()).collect();
            let fns: Vec<ExprFn> = values.iter().map(|v| v.f.clone()).collect();
            return Ok(CExpr::from_fn(target, move |env| {
                let mut out = Vec::with_capacity(fns.len());
                for (n, f) in names.iter().zip(&fns) {
                    out.push((n.clone(), f(env)?));
                }
                Ok(Value::Struct(out))
            }));
        }
        let mut names = Vec::new();
        let mut values = Vec::new();
        for f in fields {
            names.push(match &f.alias {
                Some(a) => Some(a.value.clone()),
                None => f.expr.implicit_name(),
            });
            values.push(self.expr(&f.expr, cx)?);
        }
        Ok(struct_value(names, values))
    }

    pub(crate) fn array_literal(&self, values: Vec<CExpr>, declared: Option<EvalType>) -> R<CExpr> {
        let (elem, values) = match declared {
            Some(t) => {
                let coerced = values
                    .iter()
                    .map(|v| self.coerce(v, &t, "Array element"))
                    .collect::<R<Vec<_>>>()?;
                (t, coerced)
            }
            None if values.is_empty() => {
                let mut c = CExpr::constant(EvalType::array(EvalType::Int64), Value::Array(vec![]));
                c.lit = Lit::Literal;
                return Ok(c);
            }
            None => self.unify(&values, "Array element")?,
        };
        if elem.is_array() {
            return Err(anal("Arrays of arrays are not supported"));
        }
        let at = EvalType::array(elem);
        if values.iter().all(CExpr::is_constant) {
            let payload: Vec<Value> = values
                .iter()
                .map(|v| v.value.clone().unwrap_or(Value::Null))
                .collect();
            let payload = v::rename_struct(Value::Array(payload), &at);
            let mut c = CExpr::from_fn(at, move |_| Ok(payload.clone()));
            c.konst = true;
            return Ok(c);
        }
        let fns: Vec<ExprFn> = values.iter().map(|v| v.f.clone()).collect();
        Ok(CExpr::from_fn(at, move |env| {
            Ok(Value::Array(
                fns.iter().map(|f| f(env)).collect::<R<Vec<_>>>()?,
            ))
        }))
    }

    fn subscript(&self, expr: &Expr, kind: SubscriptKind, index: &Expr, cx: &Cx) -> R<CExpr> {
        let base = self.expr(expr, cx)?;
        let EvalType::Array(elem) = &base.ty else {
            if base.ty.is_struct() {
                return Err(unsup("struct positional access"));
            }
            if base.ty == EvalType::Json {
                return Err(unsup("JSON subscript"));
            }
            return Err(anal(format!(
                "Element access using [] is not supported on values of type {}",
                base.ty
            )));
        };
        let elem = (**elem).clone();
        let mut position = self.expr(index, cx)?;
        if position.lit == Lit::Null {
            position = self.coerce(&position, &EvalType::Int64, "")?;
        }
        if position.ty != EvalType::Int64 {
            return Err(anal(format!(
                "Array element access with array position of type {} is not supported",
                position.ty
            )));
        }
        let (offset, safe) = match kind {
            SubscriptKind::Plain => (0, false),
            other => subscript_kind(other)?,
        };
        let (bf, xf) = (base.f.clone(), position.f.clone());
        Ok(CExpr::from_fn(elem, move |env| {
            let array = bf(env)?;
            let p = xf(env)?;
            let (Value::Array(items), Value::Int64(p)) = (array, p) else {
                return Ok(Value::Null);
            };
            let item = p
                .checked_sub(offset)
                .and_then(|index| usize::try_from(index).ok())
                .and_then(|index| items.into_iter().nth(index));
            match item {
                Some(value) => Ok(value),
                None if safe => Ok(Value::Null),
                None => Err(rt(format!("Array index {p} is out of bounds"))),
            }
        }))
    }

    fn scalar_with(
        &self,
        bindings: &[(kumosql_sql::Ident, Expr)],
        body: &Expr,
        cx: &Cx,
    ) -> R<CExpr> {
        if cx.group.is_some() || !cx.replace.borrow().is_empty() {
            return Err(unsup(
                "WITH expression after GROUP BY or next to window functions",
            ));
        }
        let mut cols: Vec<(Option<String>, usize, EvalType)> = Vec::new();
        let mut fns: Vec<ExprFn> = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        for (name, e) in bindings {
            let lowered = name.value.to_lowercase();
            if seen.contains(&lowered) {
                return Err(anal(format!(
                    "Duplicate WITH expression variable {}",
                    name.value
                )));
            }
            let scope = self.new_from_scope(
                FromData {
                    sources: vec![Source {
                        name: None,
                        cols: cols.clone(),
                        value_slot: None,
                        value_type: None,
                    }],
                    width: cols.len(),
                    ..Default::default()
                },
                Some(cx.scope.clone()),
            );
            let value = self.expr(e, &cx.with_scope(scope))?;
            cols.push((Some(name.value.clone()), cols.len(), value.ty.clone()));
            fns.push(value.f.clone());
            seen.push(lowered);
        }
        let scope = self.new_from_scope(
            FromData {
                sources: vec![Source {
                    name: None,
                    cols: cols.clone(),
                    value_slot: None,
                    value_type: None,
                }],
                width: cols.len(),
                ..Default::default()
            },
            Some(cx.scope.clone()),
        );
        let body = self.expr(body, &cx.with_scope(scope))?;
        let bf = body.f.clone();
        Ok(CExpr::from_fn(body.ty.clone(), move |env| {
            let mut values: Vec<Value> = Vec::with_capacity(fns.len());
            for f in &fns {
                let x = f(&env.child(&values)).map_err(|e| match e {
                    EvalFailure::RuntimeError(m) => unsup(format!(
                        "WITH expression whose binding fails ({})",
                        crate::error::runtime_text(&m)
                    )),
                    other => other,
                })?;
                values.push(x);
            }
            bf(&env.child(&values))
        }))
    }

    /// A one-parameter lambda (`x -> body`) compiled with the parameter as a column of element type `elem`.
    pub(crate) fn lambda(&self, lambda: &Expr, elem: &EvalType, cx: &Cx) -> R<CExpr> {
        let Expr::Lambda { params, body } = lambda else {
            return Err(anal("expected a lambda"));
        };
        if params.len() != 1 {
            return Err(anal("The lambda takes one argument"));
        }
        if cx.group.is_some() || !cx.replace.borrow().is_empty() {
            return Err(unsup("lambda after GROUP BY"));
        }
        let scope = self.new_from_scope(
            FromData {
                sources: vec![Source {
                    name: None,
                    cols: vec![(Some(params[0].value.clone()), 0, elem.clone())],
                    value_slot: None,
                    value_type: None,
                }],
                width: 1,
                ..Default::default()
            },
            Some(cx.scope.clone()),
        );
        let inner = Cx {
            replace: Rc::new(RefCell::new(HashMap::new())),
            ..cx.with_scope(scope)
        };
        self.expr(body, &inner)
    }
}

// ------------------------------------------------------------------------------------------------- helpers

type PatternSource = Rc<dyn Fn(&crate::runtime::Env) -> R<Vec<Value>>>;

fn flatten<'a>(node: &'a Expr, op: BinaryOperator, out: &mut Vec<&'a Expr>) {
    match node {
        Expr::BinaryOp { left, op: o, right } if *o == op => {
            flatten(left, op, out);
            flatten(right, op, out);
        }
        other => out.push(other),
    }
}

fn not_if(r: CExpr, negated: bool) -> CExpr {
    if !negated {
        return r;
    }
    let f = r.f.clone();
    CExpr::from_fn(EvalType::Bool, move |env| {
        Ok(match f(env)? {
            Value::Bool(b) => Value::Bool(!b),
            other => other,
        })
    })
}

/// A typed literal (`DATE '2020-01-01'`, `NUMERIC '1.5'`): a constant with a fixed type, not a coercible literal.
pub(crate) fn typed_literal(t: EvalType, value: Value) -> CExpr {
    let v = value.clone();
    let mut c = CExpr::from_fn(t, move |_| Ok(v.clone()));
    c.value = Some(value);
    c.konst = true;
    c
}

fn literal_error(e: EvalFailure, kind: &str, text: &str) -> EvalFailure {
    match e {
        EvalFailure::RuntimeError(_) => anal(format!("Invalid {kind} literal: {text}")),
        other => other,
    }
}

/// An integer literal as written (decimal or hexadecimal), negated when it follows a minus sign.
fn int_literal(text: &str, negative: bool) -> R<i64> {
    let t = text.trim();
    let magnitude: u128 = if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        u128::from_str_radix(hex, 16)
            .map_err(|_| anal(format!("Invalid hex integer literal: {t}")))?
    } else {
        t.parse()
            .map_err(|_| unsup(format!("integer literal {t} beyond INT64")))?
    };
    let v: i128 = if negative {
        -(magnitude as i128)
    } else {
        magnitude as i128
    };
    if v < i64::MIN as i128 || v > i64::MAX as i128 {
        if t.starts_with("0x") || t.starts_with("0X") {
            return Err(anal(format!("Invalid hex integer literal: {t}")));
        }
        if negative {
            return Err(anal(format!("Invalid integer literal: -{t}")));
        }
        return Err(unsup(format!("integer literal {t} beyond INT64")));
    }
    Ok(v as i64)
}

pub(crate) fn struct_value(names: Vec<Option<String>>, values: Vec<CExpr>) -> CExpr {
    let t = EvalType::Struct(
        names
            .iter()
            .cloned()
            .zip(values.iter().map(|v| v.ty.clone()))
            .collect(),
    );
    let infos: Vec<Info> = values.iter().map(CExpr::info).collect();
    let fns: Vec<ExprFn> = values.iter().map(|v| v.f.clone()).collect();
    let mut c = CExpr::from_fn(t, move |env| {
        let mut out = Vec::with_capacity(fns.len());
        for (n, f) in names.iter().zip(&fns) {
            out.push((n.clone(), f(env)?));
        }
        Ok(Value::Struct(out))
    });
    c.sub = Some(infos);
    c
}

fn in_values(x: &Value, items: &[Value]) -> R<Value> {
    if items.is_empty() {
        return Ok(Value::Bool(false));
    }
    if x.is_null() {
        return Ok(Value::Null);
    }
    let mut unknown = false;
    for item in items {
        match v::sql_equal(x, item)? {
            Some(true) => return Ok(Value::Bool(true)),
            None => unknown = true,
            Some(false) => {}
        }
    }
    Ok(if unknown {
        Value::Null
    } else {
        Value::Bool(false)
    })
}

/// `a < b` of two non-NULL values of one type (a NaN compares false).
pub(crate) fn less(a: &Value, b: &Value) -> R<bool> {
    Ok(match (a, b) {
        (Value::Float64(x), Value::Float64(y)) => x < y,
        _ => v::compare(a, b)? == std::cmp::Ordering::Less,
    })
}

pub(crate) fn eq_plain(a: &Value, b: &Value) -> R<bool> {
    Ok(match (a, b) {
        (Value::Float64(x), Value::Float64(y)) => x == y,
        _ => v::compare(a, b)? == std::cmp::Ordering::Equal,
    })
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Arith {
    Add,
    Sub,
    Mul,
    Div,
}

impl Arith {
    fn symbol(self) -> &'static str {
        match self {
            Arith::Add => "+",
            Arith::Sub => "-",
            Arith::Mul => "*",
            Arith::Div => "/",
        }
    }
}

/// Arithmetic on two non-NULL values of one numeric type, with BigQuery's overflow and division errors.
pub(crate) fn arith(op: Arith, x: &Value, y: &Value) -> R<Value> {
    Ok(match (x, y) {
        (Value::Int64(a), Value::Int64(b)) => Value::Int64(match op {
            Arith::Add => v::add_i64(*a, *b)?,
            Arith::Sub => v::sub_i64(*a, *b)?,
            Arith::Mul => v::mul_i64(*a, *b)?,
            Arith::Div => return Err(unsup("INT64 division")),
        }),
        (Value::Numeric(_), Value::Numeric(_)) => {
            let (a, b) = (v::num_of(x)?, v::num_of(y)?);
            v::num_value(match op {
                Arith::Add => v::num_add(a, b)?,
                Arith::Sub => v::num_sub(a, b)?,
                Arith::Mul => v::num_mul(a, b)?,
                Arith::Div => v::num_div(a, b)?,
            })?
        }
        (Value::BigNumeric(a), Value::BigNumeric(b)) => Value::BigNumeric(match op {
            Arith::Add => crate::numeric::big_add(a, b)?,
            Arith::Sub => crate::numeric::big_sub(a, b)?,
            Arith::Mul => crate::numeric::big_mul(a, b)?,
            Arith::Div => crate::numeric::big_div(a, b)?,
        }),
        (Value::Float64(a), Value::Float64(b)) => Value::Float64(match op {
            Arith::Add => v::float_checked(a + b, *a, *b)?,
            Arith::Sub => v::float_checked(a - b, *a, *b)?,
            Arith::Mul => v::float_checked(a * b, *a, *b)?,
            Arith::Div => {
                if *b == 0.0 {
                    return Err(rt(format!(
                        "division by zero: {} / {}",
                        v::format_double(*a),
                        v::format_double(*b)
                    )));
                }
                v::float_checked(a / b, *a, *b)?
            }
        }),
        _ => return Err(unsup(format!("arithmetic on {x:?} and {y:?}"))),
    })
}

/// LIKE with a small cache of compiled patterns.
#[derive(Default, Clone)]
pub(crate) struct LikeMatcher {
    strings: Rc<RefCell<HashMap<String, regex::Regex>>>,
    bytes: Rc<RefCell<HashMap<Vec<u8>, regex::bytes::Regex>>>,
}

impl LikeMatcher {
    pub fn matches(&self, value: &Value, pattern: &Value) -> R<bool> {
        match (value, pattern) {
            (Value::String(s), Value::String(p)) => {
                let mut cache = self.strings.borrow_mut();
                if !cache.contains_key(p) {
                    let re =
                        regex::Regex::new(&v::like_regex(p)?).map_err(|_| unsup("LIKE pattern"))?;
                    if cache.len() > 256 {
                        cache.clear();
                    }
                    cache.insert(p.clone(), re);
                }
                Ok(cache[p].is_match(s))
            }
            (Value::Bytes(s), Value::Bytes(p)) => {
                let mut cache = self.bytes.borrow_mut();
                if !cache.contains_key(p) {
                    let re = regex::bytes::Regex::new(&like_regex_bytes(p)?)
                        .map_err(|_| unsup("LIKE pattern"))?;
                    if cache.len() > 256 {
                        cache.clear();
                    }
                    cache.insert(p.clone(), re);
                }
                Ok(cache[p].is_match(s))
            }
            _ => Ok(false),
        }
    }
}

fn like_regex_bytes(pattern: &[u8]) -> R<String> {
    let mut out = String::from("(?s-u)^");
    let mut i = 0;
    while i < pattern.len() {
        let b = pattern[i];
        match b {
            b'\\' => {
                let Some(n) = pattern.get(i + 1) else {
                    return Err(rt("LIKE pattern ends with a backslash"));
                };
                out.push_str(&format!("\\x{n:02x}"));
                i += 2;
                continue;
            }
            b'%' => out.push_str(".*"),
            b'_' => out.push('.'),
            other => out.push_str(&format!("\\x{other:02x}")),
        }
        i += 1;
    }
    out.push('$');
    Ok(out)
}

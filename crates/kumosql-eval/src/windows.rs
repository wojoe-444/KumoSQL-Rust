//! Window (analytic) functions: `fn(...) OVER (PARTITION BY ... ORDER BY ... frame)`.
//!
//! * Partitions are formed with grouping keys (NULLs and NaNs group together); inside a partition rows are sorted
//!   NULLS FIRST for ASC, LAST for DESC unless stated.
//! * Without ORDER BY every row of a partition is a peer of every other. The default frame is `RANGE BETWEEN
//!   UNBOUNDED PRECEDING AND CURRENT ROW` with ORDER BY and the whole partition without.
//! * A `RANGE` frame with an offset needs exactly one numeric ORDER BY key; rows whose key is NULL or NaN see only
//!   their peers through an offset boundary, and rows with a number as key never see them through one.
//! * When ties in the ORDER BY make an answer depend on the order of the tied rows the result is marked
//!   nondeterministic. This is decided exactly, by checking that swapping any two adjacent tied (and different) rows
//!   leaves the multiset of `(row, result)` pairs of the partition unchanged; past a work budget it assumes the worst.

use std::collections::HashMap;

use indexmap::IndexMap;
use kumosql_sql::{
    Expr, FrameBound, FrameUnits, Function, FunctionArg, NullTreatment, OrderByExpr, WindowSpec,
    WindowType,
};

use crate::aggregates::{self, AggSpec};
use crate::ast_util::{self as au, AGGREGATES};
use crate::engine::{sort_items, Compiler, Cx};
use crate::error::{anal, rt, unsup};
use crate::runtime::{CExpr, Ctx, Env, ExprFn, Lit, Row, R};
use crate::types::EvalType;
use crate::value::{self as v, group_key, Key, Value};

const BUDGET: usize = 400;

/// A compiled window function: its static type and `compute(rows, env)`, one value per row.
pub(crate) struct WindowFn {
    pub ty: EvalType,
    pub name: String,
    shape: Shape,
    kind: Kind,
    peer_invariant: bool,
    deferred: Option<String>,
}

struct Shape {
    partition: Vec<CExpr>,
    order: Vec<(CExpr, bool, bool)>,
}

#[derive(Clone, Copy, PartialEq)]
enum NumKind {
    RowNumber,
    Rank,
    DenseRank,
    PercentRank,
    CumeDist,
    Ntile,
}

#[derive(Clone, Copy, PartialEq)]
enum Which {
    First,
    Last,
    Nth,
}

enum Kind {
    Numbering(NumKind, i64),
    Lag {
        value: ExprFn,
        default: Option<ExprFn>,
        offset: i64,
        sign: i64,
        ignore: bool,
    },
    Nth {
        value: ExprFn,
        frame: Frame,
        which: Which,
        n: i64,
        ignore: bool,
    },
    Percentile {
        value: ExprFn,
        p: Value,
        disc: bool,
        respect_nulls: bool,
        result: EvalType,
    },
    Aggregate {
        spec: AggSpec,
        frame: Frame,
    },
}

// --- frames ----------------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum Off {
    I(i128),
    F(f64),
}

#[derive(Clone, Copy, Debug)]
enum Bound {
    UnbPrec,
    Prec(Off),
    Cur,
    Foll(Off),
    UnbFoll,
}

impl Bound {
    fn rank(&self) -> u8 {
        match self {
            Bound::UnbPrec => 0,
            Bound::Prec(_) => 1,
            Bound::Cur => 2,
            Bound::Foll(_) => 3,
            Bound::UnbFoll => 4,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Frame {
    rows: bool,
    start: Bound,
    end: Bound,
}

impl Frame {
    fn has_offsets(&self) -> bool {
        !self.rows
            && (matches!(self.start, Bound::Prec(_) | Bound::Foll(_))
                || matches!(self.end, Bound::Prec(_) | Bound::Foll(_)))
    }
}

/// One partition after sorting: peer groups and the first ORDER BY key of every position.
struct Layout {
    n: usize,
    peer_start: Vec<usize>,
    peer_end: Vec<usize>,
    group_no: Vec<usize>,
    keys: Vec<Value>,
    desc: bool,
}

fn off_i(o: Off) -> i128 {
    match o {
        Off::I(i) => i,
        Off::F(f) => f as i128,
    }
}

fn frame_bounds(frame: &Frame, layout: &Layout) -> R<Vec<(usize, usize)>> {
    let n = layout.n;
    let mut out = Vec::with_capacity(n);
    if frame.rows {
        for i in 0..n {
            let ii = i as i128;
            let lo: i128 = match frame.start {
                Bound::UnbPrec => 0,
                Bound::Prec(k) => ii - off_i(k),
                Bound::Cur => ii,
                Bound::Foll(k) => ii + off_i(k),
                Bound::UnbFoll => n as i128,
            };
            let hi: i128 = match frame.end {
                Bound::UnbFoll => n as i128,
                Bound::Cur => ii + 1,
                Bound::Prec(k) => ii - off_i(k) + 1,
                Bound::Foll(k) => ii + off_i(k) + 1,
                Bound::UnbPrec => 0,
            };
            let lo = lo.clamp(0, n as i128) as usize;
            let hi = hi.min(n as i128).max(0) as usize;
            out.push(if hi > lo { (lo, hi) } else { (0, 0) });
        }
        return Ok(out);
    }
    if !frame.has_offsets() {
        for i in 0..n {
            let lo = if matches!(frame.start, Bound::UnbPrec) {
                0
            } else {
                layout.peer_start[i]
            };
            let hi = if matches!(frame.end, Bound::UnbFoll) {
                n
            } else {
                layout.peer_end[i]
            };
            out.push(if hi > lo { (lo, hi) } else { (0, 0) });
        }
        return Ok(out);
    }
    // numbers on a line: NULL and NaN keys are not on it
    let is_number = |x: &Value| match x {
        Value::Null => false,
        Value::Float64(f) => !f.is_nan(),
        _ => true,
    };
    let non_null: Vec<usize> = (0..n).filter(|p| is_number(&layout.keys[*p])).collect();
    let (a, b) = match (non_null.first(), non_null.last()) {
        (Some(a), Some(b)) => (*a, *b + 1),
        _ => (0, 0),
    };
    let float = layout.keys.iter().any(|k| matches!(k, Value::Float64(_)));
    let sign = if layout.desc { -1.0 } else { 1.0 };
    let fkeys: Vec<f64> = layout
        .keys
        .iter()
        .map(|k| match k {
            Value::Float64(f) => *f * sign,
            Value::Int64(i) => *i as f64 * sign,
            _ => 0.0,
        })
        .collect();
    let mut ikeys: Vec<i128> = Vec::with_capacity(n);
    for k in &layout.keys {
        let x: i128 = match k {
            Value::Int64(i) => *i as i128,
            Value::Numeric(_) => v::num_of(k)?,
            _ => 0,
        };
        ikeys.push(if layout.desc { -x } else { x });
    }
    for i in 0..n {
        if !is_number(&layout.keys[i]) {
            let lo = match frame.start {
                Bound::UnbPrec => 0,
                Bound::UnbFoll => n,
                _ => layout.peer_start[i],
            };
            let hi = match frame.end {
                Bound::UnbPrec => 0,
                Bound::UnbFoll => n,
                _ => layout.peer_end[i],
            };
            out.push(if hi > lo { (lo, hi) } else { (0, 0) });
            continue;
        }
        let bound = |bd: Bound, is_start: bool| -> R<usize> {
            Ok(match bd {
                Bound::UnbPrec => 0,
                Bound::UnbFoll => n,
                Bound::Cur => {
                    if is_start {
                        layout.peer_start[i]
                    } else {
                        layout.peer_end[i]
                    }
                }
                Bound::Prec(o) | Bound::Foll(o) => {
                    let preceding = matches!(bd, Bound::Prec(_));
                    if float {
                        let off = match o {
                            Off::F(f) => f,
                            Off::I(i) => i as f64,
                        };
                        let mut target = if preceding {
                            fkeys[i] - off
                        } else {
                            fkeys[i] + off
                        };
                        if target.is_infinite() && fkeys[i].is_finite() && off.is_finite() {
                            target = f64::MAX.copysign(target);
                        } else if target.is_nan() {
                            return Err(unsup(
                                "RANGE offset arithmetic on infinite values giving NaN",
                            ));
                        }
                        let slice = &fkeys[a..b];
                        a + if is_start {
                            slice.partition_point(|x| *x < target)
                        } else {
                            slice.partition_point(|x| *x <= target)
                        }
                    } else {
                        let off = off_i(o);
                        // Scaled NUMERIC endpoints can exceed i128. Every key is
                        // strictly inside its limits, so both searches give the
                        // same cut as comparison with the mathematical endpoint.
                        let target = if preceding {
                            ikeys[i].saturating_sub(off)
                        } else {
                            ikeys[i].saturating_add(off)
                        };
                        let slice = &ikeys[a..b];
                        a + if is_start {
                            slice.partition_point(|x| *x < target)
                        } else {
                            slice.partition_point(|x| *x <= target)
                        }
                    }
                }
            })
        };
        let lo = bound(frame.start, true)?;
        let hi = bound(frame.end, false)?;
        out.push(if hi > lo { (lo, hi) } else { (0, 0) });
    }
    Ok(out)
}

// --- compile ---------------------------------------------------------------------------------------------------

struct Def {
    partition: Vec<Expr>,
    order: Vec<OrderByExpr>,
    frame: Option<kumosql_sql::WindowFrame>,
}

fn resolve(spec: &WindowSpec, named: &IndexMap<String, WindowSpec>, chain: &[String]) -> R<Def> {
    let Some(base) = &spec.base else {
        return Ok(Def {
            partition: spec.partition_by.clone(),
            order: spec.order_by.clone(),
            frame: spec.frame.clone(),
        });
    };
    let name = base.value.to_lowercase();
    if chain.contains(&name) {
        return Err(anal(format!("Window {name} refers to itself")));
    }
    let Some(base_spec) = named.get(&name) else {
        return Err(anal(format!("Window {} is not defined", base.value)));
    };
    if let Some(own) = chain.last() {
        let names: Vec<&String> = named.keys().collect();
        let (pi, po) = (
            names.iter().position(|n| **n == name),
            names.iter().position(|n| *n == own),
        );
        if let (Some(pi), Some(po)) = (pi, po) {
            if pi > po {
                return Err(unsup("named window referring to a later window"));
            }
        }
    }
    let mut next = chain.to_vec();
    next.push(name);
    let b = resolve(base_spec, named, &next)?;
    if !spec.partition_by.is_empty() {
        return Err(anal(
            "PARTITION BY is not allowed in a window that refers to a named window",
        ));
    }
    if !spec.order_by.is_empty() && !b.order.is_empty() {
        return Err(anal(
            "ORDER BY is not allowed in a window that refers to a named window with ORDER BY",
        ));
    }
    if spec.frame.is_some() && b.frame.is_some() {
        return Err(anal(
            "A window frame is not allowed in a window that refers to a named window with a frame",
        ));
    }
    if b.frame.is_some() && !spec.order_by.is_empty() {
        return Err(unsup("ORDER BY added to a named window that has a frame"));
    }
    Ok(Def {
        partition: b.partition,
        order: if spec.order_by.is_empty() {
            b.order
        } else {
            spec.order_by.clone()
        },
        frame: if spec.frame.is_some() {
            spec.frame.clone()
        } else {
            b.frame
        },
    })
}

/// `(compiled, payload)` of a constant expression, evaluated once.
fn constant(c: &Compiler, e: &Expr, what: &str) -> R<(CExpr, Value)> {
    fn walk(e: &Expr, what: &str) -> R<()> {
        if au::has_query(e) {
            return Err(unsup(format!("{what} that is a subquery")));
        }
        if au::path_parts(e).is_some() {
            return Err(anal(format!("{what} must be constant")));
        }
        if au::is_volatile(e) || matches!(e, Expr::Function(f) if au::function_name(f).0 == "RAND")
        {
            return Err(unsup(format!("{what} that is not deterministic")));
        }
        for k in au::children(e) {
            walk(k, what)?;
        }
        Ok(())
    }
    walk(e, what)?;
    let value = c.expr(e, &Cx::new(c.empty_scope(None)))?;
    if let Some(v) = &value.value {
        if value.lit != Lit::None {
            return Ok((value.clone(), v.clone()));
        }
    }
    let ctx = Ctx::new(c.zone, None, 500);
    let env = Env {
        row: &[],
        outer: None,
        ctx: &ctx,
        ctes: None,
    };
    let payload = value
        .eval(&env)
        .map_err(|e| unsup(format!("{what} whose evaluation fails ({e})")))?;
    if ctx.nondeterministic.get() || ctx.inexact.get() {
        return Err(unsup(format!("{what} that is not exactly determined")));
    }
    let p = payload.clone();
    let mut out = CExpr::from_fn(value.ty.clone(), move |_| Ok(p.clone()));
    out.value = Some(payload.clone());
    Ok((out, payload))
}

/// A constant INT64 argument. BigQuery rejects a NULL or too small value only while running (and only with rows).
fn const_int(
    c: &Compiler,
    e: &Expr,
    what: &str,
    minimum: i64,
    deferred: &mut Option<String>,
) -> R<i64> {
    let (value, payload) = constant(c, e, what)?;
    if value.ty != EvalType::Int64 && value.lit != Lit::Null {
        return Err(anal(format!("{what} expects an integer")));
    }
    match payload {
        Value::Int64(n) if n >= minimum => Ok(n),
        Value::Int64(_) => {
            *deferred = Some(format!(
                "{what} must be {}",
                if minimum > 0 {
                    "positive"
                } else {
                    "non-negative"
                }
            ));
            Ok(minimum)
        }
        _ => {
            *deferred = Some(format!("{what} must not be NULL"));
            Ok(minimum)
        }
    }
}

fn build_frame(
    c: &Compiler,
    def: &Def,
    shape: &Shape,
    name: &str,
    deferred: &mut Option<String>,
) -> R<Frame> {
    let has_order = !shape.order.is_empty();
    let Some(frame) = &def.frame else {
        return Ok(Frame {
            rows: !has_order,
            start: Bound::UnbPrec,
            end: if has_order {
                Bound::Cur
            } else {
                Bound::UnbFoll
            },
        });
    };
    let rows = frame.units == FrameUnits::Rows;
    let key_type = shape.order.first().map(|(e, _, _)| e.ty.clone());
    let one_key = shape.order.len() == 1;
    let mut bound = |b: &FrameBound, which: &str| -> R<Bound> {
        Ok(match b {
            FrameBound::UnboundedPreceding => {
                if which == "end" {
                    return Err(anal(
                        "Ending window frame boundary cannot be UNBOUNDED PRECEDING",
                    ));
                }
                Bound::UnbPrec
            }
            FrameBound::UnboundedFollowing => {
                if which == "start" {
                    return Err(anal(
                        "Starting window frame boundary cannot be UNBOUNDED FOLLOWING",
                    ));
                }
                Bound::UnbFoll
            }
            FrameBound::CurrentRow => Bound::Cur,
            FrameBound::Preceding(e) | FrameBound::Following(e) => {
                if matches!(e.as_ref(), Expr::Literal(kumosql_sql::Literal::Interval(_))) {
                    return Err(unsup("window frame offset of type INTERVAL"));
                }
                let off = if rows {
                    Off::I(const_int(c, e, "Window frame offset", 0, deferred)? as i128)
                } else {
                    range_offset(c, e, key_type.as_ref(), one_key, deferred)?
                };
                if matches!(b, FrameBound::Preceding(_)) {
                    Bound::Prec(off)
                } else {
                    Bound::Foll(off)
                }
            }
        })
    };
    let start = bound(&frame.start, "start")?;
    let end = match &frame.end {
        None => {
            if matches!(start, Bound::Foll(_)) {
                return Err(anal(
                    "A window frame without BETWEEN cannot start at n FOLLOWING",
                ));
            }
            Bound::Cur
        }
        Some(e) => bound(e, "end")?,
    };
    if start.rank() > end.rank() {
        return Err(unsup("window frame whose start comes after its end"));
    }
    let _ = name;
    Ok(Frame { rows, start, end })
}

fn range_offset(
    c: &Compiler,
    e: &Expr,
    key_type: Option<&EvalType>,
    one_key: bool,
    deferred: &mut Option<String>,
) -> R<Off> {
    if !one_key {
        return Err(anal(
            "A RANGE window frame with an offset needs exactly one ORDER BY key",
        ));
    }
    let Some(kt) = key_type.filter(|t| t.is_numeric()) else {
        if key_type.is_some_and(|t| t.is_temporal()) {
            return Err(unsup("RANGE offset over a date or time ORDER BY key"));
        }
        if key_type.is_some_and(|t| *t == EvalType::BigNumeric) {
            return Err(unsup("RANGE offset over a BIGNUMERIC ORDER BY key"));
        }
        return Err(anal(
            "A RANGE window frame with an offset needs a numeric ORDER BY key",
        ));
    };
    let (value, _) = constant(c, e, "Window frame offset")?;
    let value = c.coerce(&value, kt, "Window frame offset")?;
    let payload = value.value.clone().map_or_else(
        || {
            let ctx = Ctx::new(c.zone, None, 500);
            value.eval(&Env {
                row: &[],
                outer: None,
                ctx: &ctx,
                ctes: None,
            })
        },
        Ok,
    )?;
    Ok(match payload {
        Value::Int64(i) if i >= 0 => Off::I(i as i128),
        Value::Numeric(_) if v::num_of(&payload)? >= 0 => Off::I(v::num_of(&payload)?),
        Value::Float64(f) if f.is_nan() => return Err(unsup("NaN window frame offset")),
        Value::Float64(f) if f >= 0.0 => Off::F(f),
        _ => {
            *deferred = Some("Window frame offset must not be NULL or negative".into());
            Off::I(0)
        }
    })
}

fn contains_window(e: &Expr) -> bool {
    au::contains_window(e)
}

/// Compile `f(...) OVER (...)` in the post-GROUP BY context `cx`.
pub(crate) fn compile_window(c: &Compiler, f: &Function, cx: &Cx) -> R<WindowFn> {
    let spec = match &f.over {
        Some(WindowType::Spec(s)) => s.clone(),
        Some(WindowType::Named(n)) => WindowSpec {
            base: Some(n.clone()),
            ..WindowSpec::default()
        },
        None => return Err(unsup("window function without OVER")),
    };
    let def = resolve(&spec, &cx.windows, &[])?;
    for a in &f.args {
        if let FunctionArg::Expr(e) = a {
            if contains_window(e) {
                return Err(anal("Analytic functions cannot be nested"));
            }
        }
    }
    for e in def
        .partition
        .iter()
        .chain(def.order.iter().map(|o| &o.expr))
    {
        if contains_window(e) {
            return Err(anal(
                "Analytic functions are not allowed in a window specification",
            ));
        }
    }
    let mut partition = Vec::new();
    for p in &def.partition {
        let value = c.expr(p, cx)?;
        if !value.ty.groupable() {
            return Err(anal(format!(
                "Partitioning by expressions of type {} is not allowed",
                value.ty
            )));
        }
        partition.push(value);
    }
    let mut order = Vec::new();
    for item in &def.order {
        if item.collate.is_some() {
            return Err(unsup("window ORDER BY ... COLLATE"));
        }
        let key = c.expr(&item.expr, cx)?;
        if !key.ty.comparable() {
            return Err(anal(format!(
                "ORDER BY does not support expressions of type {}",
                key.ty
            )));
        }
        let desc = item.asc == Some(false);
        order.push((key, desc, item.nulls_first.unwrap_or(!desc)));
    }
    let shape = Shape { partition, order };
    let (name, safe) = au::function_name(f);
    let nulls = f.null_treatment;
    let args: Vec<&Expr> = f
        .args
        .iter()
        .filter_map(|a| match a {
            FunctionArg::Expr(e) => Some(e),
            _ => None,
        })
        .collect();
    let numbering = match name.as_str() {
        "ROW_NUMBER" => Some((NumKind::RowNumber, false)),
        "RANK" => Some((NumKind::Rank, true)),
        "DENSE_RANK" => Some((NumKind::DenseRank, true)),
        "PERCENT_RANK" => Some((NumKind::PercentRank, true)),
        "CUME_DIST" => Some((NumKind::CumeDist, true)),
        "NTILE" => Some((NumKind::Ntile, true)),
        _ => None,
    };
    if safe && numbering.is_none() {
        return Err(unsup("SAFE. on a window function"));
    }
    let mut deferred: Option<String> = None;
    let not_aggregate_modifiers = |what: &str| -> R<()> {
        if f.distinct || f.having.is_some() || !f.order_by.is_empty() || f.limit.is_some() {
            return Err(anal(format!(
                "{what} does not accept DISTINCT, HAVING, ORDER BY or LIMIT"
            )));
        }
        Ok(())
    };
    if let Some((kind, order_required)) = numbering {
        not_aggregate_modifiers(&name)?;
        if nulls.is_some() {
            return Err(unsup(format!("IGNORE/RESPECT NULLS on {name}")));
        }
        if def.frame.is_some() {
            return Err(anal(format!(
                "Window framing clause is not allowed for analytic function {name}"
            )));
        }
        if order_required && shape.order.is_empty() {
            return Err(anal(format!(
                "Window ORDER BY is required for analytic function {name}"
            )));
        }
        let mut buckets = 0;
        if kind == NumKind::Ntile {
            if args.len() != 1 {
                return Err(anal("NTILE needs the number of buckets"));
            }
            buckets = const_int(c, args[0], "NTILE", 1, &mut deferred)?;
        } else if !args.is_empty() {
            return Err(anal(format!("{name} takes no arguments")));
        }
        let ty = if matches!(kind, NumKind::PercentRank | NumKind::CumeDist) {
            EvalType::Float64
        } else {
            EvalType::Int64
        };
        return Ok(WindowFn {
            ty,
            name,
            shape,
            kind: Kind::Numbering(kind, buckets),
            peer_invariant: !matches!(kind, NumKind::RowNumber | NumKind::Ntile),
            deferred,
        });
    }
    match name.as_str() {
        "LAG" | "LEAD" => {
            not_aggregate_modifiers(&name)?;
            if def.frame.is_some() {
                return Err(anal(format!(
                    "Window framing clause is not allowed for analytic function {name}"
                )));
            }
            if shape.order.is_empty() {
                return Err(anal(format!(
                    "Window ORDER BY is required for analytic function {name}"
                )));
            }
            if args.is_empty() || args.len() > 3 {
                return Err(anal(format!("{name} takes one to three arguments")));
            }
            let mut value = c.expr(args[0], cx)?;
            let offset = match args.get(1) {
                Some(o) => const_int(c, o, &format!("{name} offset"), 0, &mut deferred)?,
                None => 1,
            };
            let mut default = None;
            if let Some(d) = args.get(2) {
                let (dv, _) = constant(c, d, &format!("The default expression of {name}"))?;
                if value.lit == Lit::Null {
                    let (_, unified) = c.unify(&[value.clone(), dv], &name)?;
                    value = unified[0].clone();
                    default = Some(unified[1].f.clone());
                } else {
                    default = Some(
                        c.coerce(&dv, &value.ty, &format!("{name} default"))?
                            .f
                            .clone(),
                    );
                }
            }
            let ignore = nulls == Some(NullTreatment::IgnoreNulls);
            if ignore && offset == 0 {
                return Err(unsup(format!("{name} with offset 0 and IGNORE NULLS")));
            }
            Ok(WindowFn {
                ty: value.ty.clone(),
                name: name.clone(),
                shape,
                kind: Kind::Lag {
                    value: value.f.clone(),
                    default,
                    offset,
                    sign: if name == "LAG" { -1 } else { 1 },
                    ignore,
                },
                peer_invariant: false,
                deferred,
            })
        }
        "FIRST_VALUE" | "LAST_VALUE" | "NTH_VALUE" => {
            not_aggregate_modifiers(&name)?;
            let which = match name.as_str() {
                "FIRST_VALUE" => Which::First,
                "LAST_VALUE" => Which::Last,
                _ => Which::Nth,
            };
            let expected = if which == Which::Nth { 2 } else { 1 };
            if args.len() != expected {
                return Err(anal(format!("{name} takes {expected} argument(s)")));
            }
            let value = c.expr(args[0], cx)?;
            let n = if which == Which::Nth {
                const_int(c, args[1], "NTH_VALUE offset", 1, &mut deferred)?
            } else {
                1
            };
            let frame = build_frame(c, &def, &shape, &name, &mut deferred)?;
            Ok(WindowFn {
                ty: value.ty.clone(),
                name,
                shape,
                kind: Kind::Nth {
                    value: value.f.clone(),
                    frame,
                    which,
                    n,
                    ignore: nulls == Some(NullTreatment::IgnoreNulls),
                },
                peer_invariant: false,
                deferred,
            })
        }
        "PERCENTILE_CONT" | "PERCENTILE_DISC" => {
            not_aggregate_modifiers(&name)?;
            let disc = name == "PERCENTILE_DISC";
            if !shape.order.is_empty() {
                return Err(anal(format!(
                    "Window ORDER BY is not allowed for analytic function {name}"
                )));
            }
            if def.frame.is_some() {
                return Err(anal(format!(
                    "Window framing clause is not allowed for analytic function {name}"
                )));
            }
            if args.len() != 2 {
                return Err(anal(format!("{name} needs a percentile argument")));
            }
            let value = c.expr(args[0], cx)?;
            let result = if disc {
                if !value.ty.comparable() {
                    return Err(anal(format!(
                        "{name} does not support values of type {}",
                        value.ty
                    )));
                }
                value.ty.clone()
            } else {
                match value.ty {
                    EvalType::Int64 | EvalType::Float64 => EvalType::Float64,
                    EvalType::Numeric => EvalType::Numeric,
                    _ if value.lit == Lit::Null => EvalType::Float64,
                    _ => {
                        return Err(anal(format!(
                            "{name} needs a numeric argument, not {}",
                            value.ty
                        )))
                    }
                }
            };
            let (percentile, payload) = constant(c, args[1], &format!("The percentile of {name}"))?;
            if !percentile.ty.is_numeric() && percentile.lit != Lit::Null {
                return Err(anal(format!("{name} percentile must be numeric")));
            }
            if payload.as_f64().is_some_and(f64::is_nan) {
                return Err(unsup(format!("{name} with a NaN percentile")));
            }
            Ok(WindowFn {
                ty: result.clone(),
                name,
                shape,
                kind: Kind::Percentile {
                    value: value.f.clone(),
                    p: payload,
                    disc,
                    respect_nulls: nulls == Some(NullTreatment::RespectNulls),
                    result,
                },
                peer_invariant: true,
                deferred,
            })
        }
        n if AGGREGATES.contains(&n) => {
            if f.distinct {
                if !shape.order.is_empty() {
                    return Err(anal(
                        "Window ORDER BY is not allowed if DISTINCT is specified",
                    ));
                }
                if def.frame.is_some() {
                    return Err(anal(
                        "Window framing clause is not allowed if DISTINCT is specified",
                    ));
                }
            }
            let frame = build_frame(c, &def, &shape, &name, &mut deferred)?;
            let spec = aggregates::compile_aggregate(c, f, cx)?;
            Ok(WindowFn {
                ty: spec.ty.clone(),
                name,
                shape,
                kind: Kind::Aggregate { spec, frame },
                peer_invariant: false,
                deferred,
            })
        }
        other => Err(unsup(format!("window function {other}"))),
    }
}

// --- run -------------------------------------------------------------------------------------------------------

enum State {
    None,
    Values(Vec<Value>, Option<Vec<Value>>),
}

impl WindowFn {
    fn prepare(&self, rows: &[Row], env: &Env) -> R<State> {
        Ok(match &self.kind {
            Kind::Lag { value, default, .. } => {
                let mut values = Vec::with_capacity(rows.len());
                let mut defaults = default.as_ref().map(|_| Vec::with_capacity(rows.len()));
                for r in rows {
                    let e = env.child(r);
                    values.push(value(&e)?);
                    if let (Some(d), Some(out)) = (default, defaults.as_mut()) {
                        out.push(d(&e)?);
                    }
                }
                State::Values(values, defaults)
            }
            Kind::Nth { value, .. } | Kind::Percentile { value, .. } => {
                let mut values = Vec::with_capacity(rows.len());
                for r in rows {
                    values.push(value(&env.child(r))?);
                }
                State::Values(values, None)
            }
            _ => State::None,
        })
    }

    fn run(
        &self,
        layout: &Layout,
        idx: &[usize],
        rows: &[Row],
        state: &State,
        env: &Env,
    ) -> R<Vec<Value>> {
        let n = layout.n;
        match (&self.kind, state) {
            (Kind::Numbering(kind, buckets), _) => Ok(match kind {
                NumKind::RowNumber => (1..=n as i64).map(Value::Int64).collect(),
                NumKind::Rank => layout
                    .peer_start
                    .iter()
                    .map(|p| Value::Int64(*p as i64 + 1))
                    .collect(),
                NumKind::DenseRank => layout
                    .group_no
                    .iter()
                    .map(|g| Value::Int64(*g as i64 + 1))
                    .collect(),
                NumKind::PercentRank => (0..n)
                    .map(|i| {
                        Value::Float64(if n == 1 {
                            0.0
                        } else {
                            layout.peer_start[i] as f64 / (n - 1) as f64
                        })
                    })
                    .collect(),
                NumKind::CumeDist => (0..n)
                    .map(|i| Value::Float64(layout.peer_end[i] as f64 / n as f64))
                    .collect(),
                NumKind::Ntile => {
                    // More buckets than rows always gives one row per used bucket.
                    let buckets = usize::try_from(*buckets).unwrap_or(usize::MAX);
                    let base = n / buckets;
                    let extra = n % buckets;
                    let cut = extra * (base + 1);
                    (0..n)
                        .map(|i| {
                            Value::Int64(if i < cut {
                                (i / (base + 1) + 1) as i64
                            } else {
                                (extra + (i - cut) / base.max(1) + 1) as i64
                            })
                        })
                        .collect()
                }
            }),
            (
                Kind::Lag {
                    offset,
                    sign,
                    ignore,
                    ..
                },
                State::Values(values, defaults),
            ) => {
                let mut out = Vec::with_capacity(n);
                for i in 0..n {
                    let fallback = || defaults.as_ref().map_or(Value::Null, |d| d[idx[i]].clone());
                    if !ignore {
                        // The row and the offset each fit i64, but their sum may not.
                        let j = i as i128 + i128::from(*sign) * i128::from(*offset);
                        if j >= 0 && j < n as i128 {
                            out.push(values[idx[j as usize]].clone());
                        } else {
                            out.push(fallback());
                        }
                        continue;
                    }
                    let mut remaining = *offset;
                    let mut j = i as i64;
                    let mut found = None;
                    loop {
                        j += sign;
                        if j < 0 || j as usize >= n {
                            break;
                        }
                        if !values[idx[j as usize]].is_null() {
                            remaining -= 1;
                            if remaining == 0 {
                                found = Some(values[idx[j as usize]].clone());
                                break;
                            }
                        }
                    }
                    out.push(found.unwrap_or_else(fallback));
                }
                Ok(out)
            }
            (
                Kind::Nth {
                    frame,
                    which,
                    n: nth,
                    ignore,
                    ..
                },
                State::Values(values, _),
            ) => {
                let bounds = frame_bounds(frame, layout)?;
                let mut cache: HashMap<(usize, usize), Value> = HashMap::new();
                let mut out = Vec::with_capacity(n);
                for (lo, hi) in bounds {
                    let v = cache
                        .entry((lo, hi))
                        .or_insert_with(|| {
                            if hi <= lo {
                                return Value::Null;
                            }
                            let positions: Vec<usize> = if *which == Which::Last {
                                (lo..hi).rev().collect()
                            } else {
                                (lo..hi).collect()
                            };
                            let target = if *which == Which::Nth { *nth } else { 1 };
                            let mut count = 0;
                            for p in positions {
                                let x = &values[idx[p]];
                                if *ignore && x.is_null() {
                                    continue;
                                }
                                count += 1;
                                if count == target {
                                    return x.clone();
                                }
                            }
                            Value::Null
                        })
                        .clone();
                    out.push(v);
                }
                Ok(out)
            }
            (
                Kind::Percentile {
                    p,
                    disc,
                    respect_nulls,
                    result,
                    ..
                },
                State::Values(values, _),
            ) => {
                let mine: Vec<Value> = idx.iter().map(|i| values[*i].clone()).collect();
                let r = percentile_value(&mine, p, *disc, *respect_nulls, result, env)?;
                Ok(vec![r; n])
            }
            (Kind::Aggregate { spec, frame }, _) => {
                let bounds = frame_bounds(frame, layout)?;
                let mut cache: HashMap<(usize, usize), Value> = HashMap::new();
                let mut out = Vec::with_capacity(n);
                for (lo, hi) in bounds {
                    if let Some(v) = cache.get(&(lo, hi)) {
                        out.push(v.clone());
                        continue;
                    }
                    let v = (spec.compute)(&rows[lo..hi], env)?;
                    cache.insert((lo, hi), v.clone());
                    out.push(v);
                }
                Ok(out)
            }
            _ => Err(unsup("internal: window state")),
        }
    }

    fn compute(&self, rows: &[Row], env: &Env) -> R<Vec<Value>> {
        let mut results = vec![Value::Null; rows.len()];
        if rows.is_empty() {
            return Ok(results);
        }
        if let Some(d) = &self.deferred {
            return Err(rt(d.clone()));
        }
        let state = self.prepare(rows, env)?;
        for (idx, layout) in partitions(&self.shape, rows, env)? {
            let part_rows: Vec<Row> = idx.iter().map(|i| rows[*i].clone()).collect();
            let values = self.run(&layout, &idx, &part_rows, &state, env)?;
            for (i, v) in idx.iter().zip(&values) {
                results[*i] = v.clone();
            }
            if !self.peer_invariant
                && !self.tie_free(&layout, &idx, &part_rows, &values, &state, env)?
            {
                env.ctx.nondet(&format!(
                    "window function {} over ties in its ORDER BY",
                    self.name
                ));
            }
        }
        Ok(results)
    }

    fn tie_free(
        &self,
        layout: &Layout,
        idx: &[usize],
        rows: &[Row],
        values: &[Value],
        state: &State,
        env: &Env,
    ) -> R<bool> {
        let repr = |r: &Row| format!("{r:?}");
        let swaps: Vec<usize> = (0..layout.n.saturating_sub(1))
            .filter(|p| {
                layout.group_no[*p] == layout.group_no[p + 1]
                    && repr(&rows[*p]) != repr(&rows[p + 1])
            })
            .collect();
        if swaps.is_empty() {
            return Ok(true);
        }
        if swaps.len() > BUDGET {
            return Ok(false);
        }
        let census = |rows: &[Row], vals: &[Value]| -> HashMap<(String, Key), usize> {
            let mut m = HashMap::new();
            for (r, v) in rows.iter().zip(vals) {
                *m.entry((repr(r), group_key(v))).or_insert(0) += 1;
            }
            m
        };
        let base = census(rows, values);
        for p in swaps {
            let mut idx2 = idx.to_vec();
            let mut rows2 = rows.to_vec();
            idx2.swap(p, p + 1);
            rows2.swap(p, p + 1);
            let other = self.run(layout, &idx2, &rows2, state, env)?;
            if census(&rows2, &other) != base {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// `(sorted original indices, layout)` for every partition, in first-appearance order.
fn partitions(shape: &Shape, rows: &[Row], env: &Env) -> R<Vec<(Vec<usize>, Layout)>> {
    let mut groups: IndexMap<Vec<Key>, Vec<usize>> = IndexMap::new();
    let mut order_values: Vec<Vec<Value>> = vec![Vec::new(); rows.len()];
    for (i, r) in rows.iter().enumerate() {
        let e = env.child(r);
        let key = shape
            .partition
            .iter()
            .map(|p| p.eval(&e).map(|v| group_key(&v)))
            .collect::<R<Vec<_>>>()?;
        groups.entry(key).or_default().push(i);
        if !shape.order.is_empty() {
            order_values[i] = shape
                .order
                .iter()
                .map(|(k, _, _)| k.eval(&e))
                .collect::<R<Vec<_>>>()?;
        }
    }
    let spec: Vec<(bool, bool)> = shape.order.iter().map(|(_, d, n)| (*d, *n)).collect();
    let mut out = Vec::new();
    for (_, members) in groups {
        let idx: Vec<usize> = if shape.order.is_empty() {
            members
        } else {
            let items: Vec<(usize, Vec<Value>)> = members
                .iter()
                .map(|i| (*i, order_values[*i].clone()))
                .collect();
            sort_items(items, &spec)?
                .into_iter()
                .map(|(i, _)| i)
                .collect()
        };
        let n = idx.len();
        let mut peer_start = vec![0; n];
        let mut peer_end = vec![n; n];
        let mut group_no = vec![0; n];
        let gkeys: Vec<Vec<Key>> = if shape.order.is_empty() {
            vec![vec![]; n]
        } else {
            idx.iter()
                .map(|i| order_values[*i].iter().map(group_key).collect())
                .collect()
        };
        let mut start = 0;
        let mut group = 0;
        for p in 1..=n {
            if p == n || gkeys[p] != gkeys[start] {
                for q in start..p {
                    peer_start[q] = start;
                    peer_end[q] = p;
                    group_no[q] = group;
                }
                start = p;
                group += 1;
            }
        }
        let keys: Vec<Value> = if shape.order.is_empty() {
            vec![Value::Null; n]
        } else {
            idx.iter().map(|i| order_values[*i][0].clone()).collect()
        };
        let desc = shape.order.first().is_some_and(|(_, d, _)| *d);
        out.push((
            idx,
            Layout {
                n,
                peer_start,
                peer_end,
                group_no,
                keys,
                desc,
            },
        ));
    }
    Ok(out)
}

/// PERCENTILE_CONT / PERCENTILE_DISC of `values` for the percentile `p`.
fn percentile_value(
    values: &[Value],
    p: &Value,
    disc: bool,
    respect_nulls: bool,
    result: &EvalType,
    env: &Env,
) -> R<Value> {
    let p_num: f64 = match p {
        Value::Null => return Err(rt("The percentile argument must not be NULL")),
        Value::Int64(i) => *i as f64,
        Value::Float64(f) => *f,
        Value::Numeric(_) => v::scaled_to_f64(v::num_of(p)?),
        _ => return Err(unsup("percentile of this type")),
    };
    if !(0.0..=1.0).contains(&p_num) {
        return Err(rt("The percentile argument must be in [0, 1]"));
    }
    let mut taken: Vec<Value> = values.iter().filter(|x| !x.is_null()).cloned().collect();
    let items: Vec<(Value, Vec<Value>)> = taken.drain(..).map(|x| (x.clone(), vec![x])).collect();
    let mut taken: Vec<Value> = sort_items(items, &[(false, true)])?
        .into_iter()
        .map(|(x, _)| x)
        .collect();
    if respect_nulls {
        let nulls = values.len() - taken.len();
        let mut with_nulls = vec![Value::Null; nulls];
        with_nulls.append(&mut taken);
        taken = with_nulls;
    }
    if taken.is_empty() {
        return Ok(Value::Null);
    }
    let n = taken.len();
    if disc {
        let rank = exact_rank(p, n)?;
        if let Value::Float64(f) = p {
            if (f * n as f64).ceil() as u128 != rank {
                return Err(unsup(
                    "PERCENTILE_DISC at a rank that float arithmetic places differently",
                ));
            }
        }
        let chosen = taken[(rank as usize).saturating_sub(1).min(n - 1)].clone();
        if !chosen.is_null() {
            let k = group_key(&chosen);
            if taken.iter().any(|x| {
                !x.is_null() && group_key(x) == k && format!("{x:?}") != format!("{chosen:?}")
            }) {
                env.ctx
                    .nondet("PERCENTILE_DISC chose between equal values that print differently");
            }
        }
        return Ok(chosen);
    }
    if *result == EvalType::Numeric {
        return Err(unsup("PERCENTILE_CONT of NUMERIC"));
    }
    let position = p_num * (n - 1) as f64;
    let low = position.floor() as usize;
    let frac = position - low as f64;
    let as_f = |x: &Value| -> R<f64> {
        match x {
            Value::Int64(i) => {
                if i.unsigned_abs() > 1 << 53 {
                    return Err(unsup("PERCENTILE_CONT over integers beyond 2**53"));
                }
                Ok(*i as f64)
            }
            Value::Float64(f) => Ok(*f),
            _ => Err(unsup("PERCENTILE_CONT of this type")),
        }
    };
    let lower = &taken[low];
    if frac == 0.0 {
        return if lower.is_null() {
            Ok(Value::Null)
        } else {
            Ok(Value::Float64(as_f(lower)?))
        };
    }
    let upper = &taken[low + 1];
    if lower.is_null() {
        return if upper.is_null() {
            Ok(Value::Null)
        } else {
            Ok(Value::Float64(as_f(upper)?))
        };
    }
    let (lo, hi) = (as_f(lower)?, as_f(upper)?);
    if lo.is_finite() && hi.is_finite() && lo != hi {
        env.ctx.mark_inexact();
    }
    Ok(Value::Float64((1.0 - frac) * lo + frac * hi))
}

/// `ceil(p * n)` computed exactly for a percentile in [0, 1].
fn exact_rank(p: &Value, n: usize) -> R<u128> {
    let n = n as u128;
    Ok(match p {
        Value::Int64(i) => *i as u128 * n,
        Value::Numeric(_) => {
            let s = v::num_of(p)? as u128;
            (s * n).div_ceil(v::NUM_ONE as u128)
        }
        Value::Float64(f) => {
            if *f == 0.0 {
                return Ok(0);
            }
            let bits = f.to_bits();
            let exp_bits = ((bits >> 52) & 0x7ff) as i32;
            let frac = (bits & ((1u64 << 52) - 1)) as u128;
            let (mant, exp) = if exp_bits == 0 {
                (frac, -1074)
            } else {
                (frac | (1u128 << 52), exp_bits - 1075)
            };
            let product = mant * n;
            if exp >= 0 {
                product << exp
            } else {
                let k = (-exp) as u32;
                if k >= 127 {
                    u128::from(product > 0)
                } else {
                    product.div_ceil(1u128 << k)
                }
            }
        }
        _ => return Err(unsup("percentile of this type")),
    })
}

/// Compute every window function over the rows (after HAVING) and append its values to each row.
pub(crate) fn apply_windows(specs: &[WindowFn], rows: Vec<Row>, env: &Env) -> R<Vec<Row>> {
    let columns = specs
        .iter()
        .map(|s| s.compute(&rows, env))
        .collect::<R<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .enumerate()
        .map(|(i, mut r)| {
            for c in &columns {
                r.push(c[i].clone());
            }
            r
        })
        .collect())
}

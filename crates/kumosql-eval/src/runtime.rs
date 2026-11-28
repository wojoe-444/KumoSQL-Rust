//! Runtime structures shared by the compiler, the functions and the executor.
//!
//! Analysis turns the query into closures: a [`CExpr`] is a typed scalar expression (its static type and a function
//! of the [`Env`]), a `Plan` (in `engine`) a function of the env returning rows.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use crate::datetime::Zone;
use crate::error::{unsup, EvalFailure};
use crate::types::{EvalType, Info};
use crate::value::Value;

pub(crate) type R<T> = Result<T, EvalFailure>;
pub(crate) type Row = Vec<Value>;
pub(crate) type ExprFn = Rc<dyn Fn(&Env) -> R<Value>>;
pub(crate) type RowsFn = Rc<dyn Fn(&Env) -> R<Vec<Row>>>;

/// State of one evaluation: options, and whether the result came out deterministic.
pub(crate) struct Ctx {
    pub zone: Zone,
    pub now: Cell<Option<i64>>,
    pub nondeterministic: Cell<bool>,
    pub inexact: Cell<bool>,
    pub reasons: RefCell<Vec<String>>,
    pub max_recursion: usize,
}

impl Ctx {
    pub fn new(zone: Zone, now: Option<i64>, max_recursion: usize) -> Ctx {
        Ctx {
            zone,
            now: Cell::new(now),
            nondeterministic: Cell::new(false),
            inexact: Cell::new(false),
            reasons: RefCell::new(Vec::new()),
            max_recursion,
        }
    }

    pub fn nondet(&self, why: &str) {
        self.nondeterministic.set(true);
        let mut reasons = self.reasons.borrow_mut();
        if reasons.len() < 8 && !reasons.iter().any(|r| r == why) {
            reasons.push(why.to_string());
        }
    }

    pub fn mark_inexact(&self) {
        self.inexact.set(true);
    }

    pub fn now_micros(&self) -> i64 {
        if let Some(n) = self.now.get() {
            return n;
        }
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_micros() as i64)
            .unwrap_or(0);
        self.now.set(Some(n));
        n
    }
}

/// The rows of one CTE activation, chained to the enclosing ones.
pub(crate) struct CteFrame<'a> {
    pub id: usize,
    pub rows: Rc<Vec<Row>>,
    pub parent: Option<&'a CteFrame<'a>>,
}

/// The row an expression is evaluated on, the enclosing query's env (for correlated names) and the CTE results.
pub(crate) struct Env<'a> {
    pub row: &'a [Value],
    pub outer: Option<&'a Env<'a>>,
    pub ctx: &'a Ctx,
    pub ctes: Option<&'a CteFrame<'a>>,
}

impl<'a> Env<'a> {
    pub fn child<'b>(&'b self, row: &'b [Value]) -> Env<'b> {
        Env {
            row,
            outer: Some(self),
            ctx: self.ctx,
            ctes: self.ctes,
        }
    }

    pub fn up(&self, depth: usize) -> &Env<'a> {
        let mut env = self;
        for _ in 0..depth {
            env = env.outer.expect("correlated name without an enclosing row");
        }
        env
    }

    pub fn cte(&self, id: usize) -> R<Rc<Vec<Row>>> {
        let mut frame = self.ctes;
        while let Some(f) = frame {
            if f.id == id {
                return Ok(f.rows.clone());
            }
            frame = f.parent;
        }
        Err(unsup("CTE read outside its activation"))
    }
}

/// How an expression may coerce besides its type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lit {
    /// An ordinary expression.
    None,
    /// The NULL literal (or something typed like it, such as `ERROR()`): takes any type.
    Null,
    /// A literal or query parameter: coerces more freely (a string literal becomes a date).
    Literal,
}

/// A compiled scalar expression: its static type and a function of the env.
#[derive(Clone)]
pub(crate) struct CExpr {
    pub ty: EvalType,
    pub f: ExprFn,
    pub lit: Lit,
    /// A literal's payload.
    pub value: Option<Value>,
    /// A FLOAT64 literal: its text as written (it converts to NUMERIC from that).
    pub exact: Option<String>,
    /// A STRUCT constructor: the literal info of each field.
    pub sub: Option<Vec<Info>>,
    /// A constant whose value may be folded.
    pub konst: bool,
}

impl CExpr {
    pub fn new(ty: EvalType, f: ExprFn) -> CExpr {
        CExpr {
            ty,
            f,
            lit: Lit::None,
            value: None,
            exact: None,
            sub: None,
            konst: false,
        }
    }

    pub fn from_fn(ty: EvalType, f: impl Fn(&Env) -> R<Value> + 'static) -> CExpr {
        CExpr::new(ty, Rc::new(f))
    }

    /// A literal constant.
    pub fn constant(ty: EvalType, value: Value) -> CExpr {
        let v = value.clone();
        CExpr {
            ty,
            f: Rc::new(move |_| Ok(v.clone())),
            lit: Lit::Literal,
            value: Some(value),
            exact: None,
            sub: None,
            konst: true,
        }
    }

    /// The NULL literal (typed INT64 until it meets another type).
    pub fn null() -> CExpr {
        CExpr {
            ty: EvalType::Int64,
            f: Rc::new(|_| Ok(Value::Null)),
            lit: Lit::Null,
            value: Some(Value::Null),
            exact: None,
            sub: None,
            konst: true,
        }
    }

    /// A NULL of a given type that is not the NULL literal.
    pub fn typed_null(ty: EvalType) -> CExpr {
        CExpr {
            ty,
            f: Rc::new(|_| Ok(Value::Null)),
            lit: Lit::Literal,
            value: Some(Value::Null),
            exact: None,
            sub: None,
            konst: true,
        }
    }

    /// A literal or the NULL literal itself (not merely something typed like NULL).
    pub fn is_constant(&self) -> bool {
        self.lit == Lit::Literal || (self.lit == Lit::Null && self.konst)
    }

    pub fn info(&self) -> Info {
        if let (Some(sub), Lit::None) = (&self.sub, self.lit) {
            return Info::Struct(sub.clone());
        }
        match self.lit {
            Lit::None => Info::Plain,
            Lit::Null => Info::Null,
            Lit::Literal => Info::Literal,
        }
    }

    pub fn eval(&self, env: &Env) -> R<Value> {
        (self.f)(env)
    }

    /// The literal value, when this is a literal with a known payload.
    pub fn literal_value(&self) -> Option<&Value> {
        if self.lit == Lit::Literal {
            self.value.as_ref()
        } else {
            None
        }
    }
}

/// A function of one non-NULL argument; NULL in, NULL out.
pub(crate) fn lift1(
    arg: &CExpr,
    out: EvalType,
    f: impl Fn(Value, &Env) -> R<Value> + 'static,
) -> CExpr {
    let a = arg.f.clone();
    CExpr::from_fn(out, move |env| {
        let v = a(env)?;
        if v.is_null() {
            Ok(Value::Null)
        } else {
            f(v, env)
        }
    })
}

/// A function of two non-NULL arguments (both evaluated first); NULL in, NULL out.
pub(crate) fn lift2(
    a: &CExpr,
    b: &CExpr,
    out: EvalType,
    f: impl Fn(Value, Value, &Env) -> R<Value> + 'static,
) -> CExpr {
    let (fa, fb) = (a.f.clone(), b.f.clone());
    CExpr::from_fn(out, move |env| {
        let x = fa(env)?;
        let y = fb(env)?;
        if x.is_null() || y.is_null() {
            Ok(Value::Null)
        } else {
            f(x, y, env)
        }
    })
}

/// A function of any number of non-NULL arguments (all evaluated); NULL in, NULL out.
pub(crate) fn lift_n(
    args: &[CExpr],
    out: EvalType,
    f: impl Fn(Vec<Value>, &Env) -> R<Value> + 'static,
) -> CExpr {
    let fns: Vec<ExprFn> = args.iter().map(|a| a.f.clone()).collect();
    CExpr::from_fn(out, move |env| {
        let mut values = Vec::with_capacity(fns.len());
        for g in &fns {
            values.push(g(env)?);
        }
        if values.iter().any(Value::is_null) {
            Ok(Value::Null)
        } else {
            f(values, env)
        }
    })
}

/// Evaluate `f` on every row of `rows` as the current row of a child env.
pub(crate) fn eval_rows(f: &ExprFn, rows: &[Row], env: &Env) -> R<Vec<Value>> {
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(f(&env.child(row))?);
    }
    Ok(out)
}

pub(crate) fn bool_of(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        _ => None,
    }
}

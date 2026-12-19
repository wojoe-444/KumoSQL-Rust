//! Expressions: what one value is computed from.
//!
//! The rules, which the execution oracle in `kumosql-eval` mirrors:
//!
//! * A column, variable or parameter flows directly. A literal is a [`Origin::Constant`]; a
//!   function that reads no column is a [`Origin::Function`].
//! * An operator or function computes from all of its arguments (all direct), except the
//!   functions that choose one argument: `CASE`, `IF`, `COALESCE`, `IFNULL`, `NULLIF`. For
//!   those only the chosen argument flows directly; the conditions tested (and the arguments
//!   found `NULL` by `COALESCE`) are indirect. Branches that can never be chosen (decided
//!   by constants) are left out.
//! * An aggregate computes from its arguments over the group (`COUNT(*)` from the rows), with
//!   the grouping keys indirect. A window function likewise, with its `PARTITION BY` and
//!   `ORDER BY` indirect; ranking functions compute from the rows.
//! * A scalar subquery is the value of its one column, with the conditions of its rows
//!   indirect; `EXISTS` computes from the rows of its subquery; `x IN (subquery)` from `x` and
//!   the subquery's column.

use std::collections::BTreeSet;
use std::rc::Rc;

use kumosql_sql::ast::*;
use kumosql_sql::printer::expr_to_sql;

use crate::catalog::LineageError;
use crate::interp::{Interp, Stop, R};
use crate::model::{Dom, Node, Nodes, Origin, Shape, Val};
use crate::rel::{ARow, Relation, Schema};
use crate::state::{FunctionDef, State};

/// One row scope: the columns of a `FROM` and the abstract row being evaluated.
#[derive(Debug, Clone)]
pub(crate) struct Frame {
    pub schema: Rc<Schema>,
    pub row: ARow,
}

/// What an aggregate sees: the grouping keys (indirect) and whether the input is empty.
#[derive(Debug, Clone, Default)]
pub(crate) struct AggCtx {
    pub keys: Nodes,
    /// No input row at all (an aggregate without `GROUP BY` over nothing).
    pub empty: bool,
}

/// Everything an expression can name.
#[derive(Debug, Clone, Default)]
pub(crate) struct Env {
    /// Row scopes, innermost last.
    pub frames: Vec<Frame>,
    /// Lambda parameters, `WITH(...)` bindings, function parameters, innermost last.
    pub locals: Vec<(String, Val)>,
    /// Named relations: CTEs and `TABLE` parameters, innermost last.
    pub ctes: Vec<(String, Rc<Relation>)>,
    pub agg: Option<Rc<AggCtx>>,
    /// `EXECUTE IMMEDIATE ... USING` values by parameter name (positional ones renamed).
    pub params: Vec<(String, Val)>,
    /// Inside a view or function body: script variables are not visible.
    pub no_vars: bool,
    /// Conditions assumed to hold (`true`) or not to hold (`false`) on this path, each for the
    /// frame depth it was assumed at.
    pub assume: Vec<(Expr, bool, usize)>,
}

impl Env {
    pub fn with_frame(&self, schema: Rc<Schema>, row: ARow) -> Env {
        let mut e = self.clone();
        e.frames.push(Frame { schema, row });
        e
    }

    pub fn current_rows(&self) -> Val {
        self.frames
            .last()
            .map(|f| f.row.rows.clone())
            .unwrap_or_default()
    }
}

/// Three-valued truth of a condition across what a value can be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tri {
    True,
    False,
    Maybe,
}

impl Tri {
    pub fn of(val: &Val) -> Tri {
        match &val.dom {
            Dom::Consts(c) if c.is_empty() => Tri::Maybe,
            Dom::Consts(c) => {
                let t = c.iter().filter(|x| x.eq_ignore_ascii_case("TRUE")).count();
                if t == c.len() {
                    Tri::True
                } else if t == 0 {
                    Tri::False
                } else {
                    Tri::Maybe
                }
            }
            _ => Tri::Maybe,
        }
    }
}

pub(crate) const AGGREGATES: &[&str] = &[
    "ANY_VALUE",
    "APPROX_COUNT_DISTINCT",
    "APPROX_QUANTILES",
    "APPROX_TOP_COUNT",
    "APPROX_TOP_SUM",
    "ARRAY_AGG",
    "ARRAY_CONCAT_AGG",
    "AVG",
    "BIT_AND",
    "BIT_OR",
    "BIT_XOR",
    "CORR",
    "COUNT",
    "COUNTIF",
    "COVAR_POP",
    "COVAR_SAMP",
    "GROUPING",
    "HLL_COUNT.INIT",
    "HLL_COUNT.MERGE",
    "HLL_COUNT.MERGE_PARTIAL",
    "LOGICAL_AND",
    "LOGICAL_OR",
    "MAX",
    "MAX_BY",
    "MIN",
    "MIN_BY",
    "ST_CENTROID_AGG",
    "ST_UNION_AGG",
    "STDDEV",
    "STDDEV_POP",
    "STDDEV_SAMP",
    "STRING_AGG",
    "SUM",
    "VAR_POP",
    "VAR_SAMP",
    "VARIANCE",
    "PERCENTILE_CONT",
    "PERCENTILE_DISC",
    "APPROX_COUNT_DISTINCT",
    "AVG_IF",
    "SUM_IF",
    "MIN_IF",
    "MAX_IF",
];

/// Window functions computed from which rows are in the window, not from a value.
const RANKING: &[&str] = &[
    "ROW_NUMBER",
    "RANK",
    "DENSE_RANK",
    "PERCENT_RANK",
    "CUME_DIST",
    "NTILE",
];

/// Functions whose date-part arguments are keywords, with the argument positions.
fn date_part_positions(name: &str) -> &'static [usize] {
    match name {
        "DATE_TRUNC" | "DATETIME_TRUNC" | "TIMESTAMP_TRUNC" | "TIME_TRUNC" | "LAST_DAY" => &[1],
        "DATE_DIFF" | "DATETIME_DIFF" | "TIMESTAMP_DIFF" | "TIME_DIFF" => &[2],
        "DATE_BUCKET" | "DATETIME_BUCKET" | "TIMESTAMP_BUCKET" => &[],
        "GENERATE_DATE_ARRAY" | "GENERATE_TIMESTAMP_ARRAY" => &[],
        _ => &[],
    }
}

pub(crate) fn is_date_part(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    let base = n.split('(').next().unwrap_or("");
    matches!(
        base,
        "MICROSECOND"
            | "MILLISECOND"
            | "SECOND"
            | "MINUTE"
            | "HOUR"
            | "DAY"
            | "DAYOFWEEK"
            | "DAYOFYEAR"
            | "WEEK"
            | "ISOWEEK"
            | "MONTH"
            | "QUARTER"
            | "YEAR"
            | "ISOYEAR"
            | "DATE"
            | "DATETIME"
            | "TIME"
            | "SUNDAY"
            | "MONDAY"
            | "TUESDAY"
            | "WEDNESDAY"
            | "THURSDAY"
            | "FRIDAY"
            | "SATURDAY"
    )
}

/// Builtins that never raise an error, whatever their arguments.
const TOTAL: &[&str] = &[
    "CONCAT",
    "UPPER",
    "LOWER",
    "LENGTH",
    "CHAR_LENGTH",
    "TRIM",
    "LTRIM",
    "RTRIM",
    "COALESCE",
    "IFNULL",
    "IF",
    "NULLIF",
    "GREATEST",
    "LEAST",
    "STARTS_WITH",
    "ENDS_WITH",
    "STRPOS",
    "REVERSE",
    "TO_JSON_STRING",
    "FARM_FINGERPRINT",
    "MD5",
    "SHA256",
    "SHA1",
    "SHA512",
    "TO_HEX",
    "IS_NAN",
    "IS_INF",
    "SIGN",
    "ARRAY_LENGTH",
    "ARRAY_TO_STRING",
    "ARRAY_REVERSE",
    "ARRAY_CONCAT",
    "STRUCT",
    "FORMAT",
    "SAFE_CAST",
    "SAFE_DIVIDE",
    "SAFE_ADD",
    "SAFE_SUBTRACT",
    "SAFE_MULTIPLY",
    "SAFE_NEGATE",
    "CURRENT_DATE",
    "CURRENT_TIMESTAMP",
    "CURRENT_DATETIME",
    "CURRENT_TIME",
    "GENERATE_UUID",
    "RAND",
    "SESSION_USER",
    "LEFT",
    "RIGHT",
    "REPLACE",
    "LPAD",
    "RPAD",
    "INITCAP",
    "CONTAINS_SUBSTR",
];

/// Builtins whose result is `NULL` exactly when an argument is (the usual case).
fn null_propagating(name: &str) -> bool {
    !matches!(
        name,
        "COALESCE"
            | "IFNULL"
            | "IF"
            | "NULLIF"
            | "CONCAT_WS"
            | "ARRAY_TO_STRING"
            | "FORMAT"
            | "TO_JSON_STRING"
            | "TO_JSON"
            | "ARRAY"
            | "STRUCT"
            | "SAFE_DIVIDE"
            | "SAFE_CAST"
            | "ERROR"
            | "IS_NAN"
            | "JSON_VALUE"
            | "JSON_QUERY"
            | "JSON_EXTRACT"
            | "JSON_EXTRACT_SCALAR"
            | "REGEXP_EXTRACT"
            | "SPLIT"
            | "ARRAY_LENGTH"
            | "NET.HOST"
            | "PARSE_DATE"
    ) && !name.starts_with("SAFE.")
}

pub(crate) fn lit_text(lit: &Literal) -> String {
    expr_to_sql(&Expr::Literal(lit.clone()))
}

impl Interp {
    /// Evaluate `e` in `env`.
    pub(crate) fn eval(&self, e: &Expr, env: &Env, st: &State) -> R<Val> {
        if !env.assume.is_empty() {
            let s = crate::interp::strip_nested(e);
            let depth = env.frames.len();
            if let Some((_, pos, _)) = env.assume.iter().find(|(a, _, d)| *d == depth && a == s) {
                let mut v = self.eval_inner(e, env, st)?;
                v.dom = if *pos {
                    Dom::constant("TRUE")
                } else {
                    Dom::Consts(BTreeSet::from(["FALSE".to_string(), "NULL".to_string()]))
                };
                return Ok(v);
            }
        }
        self.eval_inner(e, env, st)
    }

    fn eval_inner(&self, e: &Expr, env: &Env, st: &State) -> R<Val> {
        match e {
            Expr::Nested(inner) => self.eval(inner, env, st),
            Expr::Literal(Literal::Interval(i)) => {
                let v = self.eval(&i.value, env, st)?;
                let mut out = v.clone();
                out.shape = Shape::Opaque;
                out.dom = if matches!(&*i.value, Expr::Literal(_)) {
                    Dom::constant(expr_to_sql(e))
                } else {
                    nonnull_if(&[&v])
                };
                Ok(out)
            }
            Expr::Literal(lit) => {
                let text = lit_text(lit);
                Ok(Val::constant(&text))
            }
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                let parts: Vec<String> = e
                    .column_parts()
                    .unwrap_or_default()
                    .into_iter()
                    .map(str::to_string)
                    .collect();
                self.resolve(&parts, env, st)
            }
            Expr::Parameter(p) => Ok(self.parameter(p, env)),
            Expr::Default => Ok(Val::empty_null()),
            Expr::FieldAccess { expr, field } => {
                let base = self.eval(expr, env, st)?;
                Ok(self.field_of(&base, &field.value))
            }
            Expr::Subscript { expr, kind, index } => {
                let base = self.eval(expr, env, st)?;
                let idx = self.eval(index, env, st)?;
                if !matches!(kind, SubscriptKind::SafeOffset | SubscriptKind::SafeOrdinal) {
                    self.note_may_raise();
                }
                let mut out = base.element();
                if !matches!(base.shape, Shape::Array(_)) {
                    // a JSON or string subscript, or an array we know nothing of
                    out = Val {
                        d: base.d.clone(),
                        i: base.i.clone(),
                        shape: Shape::Opaque,
                        dom: Dom::Any,
                    };
                }
                out.i.extend(idx.all());
                out.dom = Dom::Any;
                Ok(out)
            }
            Expr::Case {
                operand,
                branches,
                else_result,
            } => self.eval_case(
                operand.as_deref(),
                branches,
                else_result.as_deref(),
                env,
                st,
            ),
            Expr::Function(f) => self.eval_function(f, env, st),
            Expr::Subquery(q) => {
                let rel = self.eval_query(q, env, st)?;
                let mut out = Val::default();
                let mut dom = None::<Dom>;
                for r in &rel.rows {
                    let mut v = r.vals.first().cloned().unwrap_or_default();
                    v.add_i(&r.rows.i);
                    dom = Some(match dom {
                        Some(d) => d.join(&v.dom),
                        None => v.dom.clone(),
                    });
                    out.absorb_lineage(&v);
                }
                // a scalar subquery may return no row (NULL) and must not return several
                if !self.single_row(q) {
                    self.note_may_raise();
                }
                out.dom = match (dom, self.at_least_one_row(q)) {
                    (Some(d), true) => d,
                    (Some(d), false) => d.join(&Dom::constant("NULL")),
                    (None, _) => Dom::constant("NULL"),
                };
                if rel.rows.len() == 1 {
                    if let Some(v) = rel.rows[0].vals.first() {
                        if out.shape == Shape::Opaque {
                            out.shape = v.shape.clone();
                        }
                    }
                }
                Ok(out)
            }
            Expr::ArraySubquery(q) => {
                let rel = self.eval_query(q, env, st)?;
                let mut elem = Val::default();
                let mut first = true;
                for r in &rel.rows {
                    let mut v = if rel.schema.cols.len() == 1 {
                        r.vals[0].clone()
                    } else {
                        struct_of(&rel.schema.names(), &r.vals)
                    };
                    v.add_i(&r.rows.i);
                    if first {
                        elem = v;
                        first = false;
                    } else {
                        elem = elem.join(&v);
                    }
                }
                let mut out = Val {
                    d: elem.d.clone(),
                    i: elem.i.clone(),
                    shape: Shape::Array(Box::new(elem)),
                    dom: Dom::NonNull,
                };
                out.dom = Dom::NonNull;
                Ok(out)
            }
            Expr::Exists(q) => {
                let rel = self.eval_query(q, env, st)?;
                let mut out = Val::default();
                for r in &rel.rows {
                    out.d.extend(r.rows.d.iter().cloned());
                    out.i.extend(r.rows.i.iter().cloned());
                }
                out.dom = if rel.rows.is_empty() {
                    Dom::constant("FALSE")
                } else {
                    Dom::NonNull
                };
                Ok(out)
            }
            Expr::InSubquery {
                expr,
                subquery,
                negated: _,
            } => {
                let left = self.eval(expr, env, st)?;
                let rel = self.eval_query(subquery, env, st)?;
                let mut out = Val {
                    d: left.d.clone(),
                    i: left.i.clone(),
                    ..Val::default()
                };
                for r in &rel.rows {
                    if let Some(v) = r.vals.first() {
                        out.d.extend(v.d.iter().cloned());
                        out.i.extend(v.i.iter().cloned());
                    }
                    out.i.extend(r.rows.i.iter().cloned());
                }
                out.dom = Dom::Any;
                Ok(out)
            }
            Expr::Struct { fields, typed } => {
                let mut parts = Vec::new();
                for (k, f) in fields.iter().enumerate() {
                    let v = self.eval(&f.expr, env, st)?;
                    let name = f
                        .alias
                        .as_ref()
                        .map(|n| n.value.clone())
                        .or_else(|| {
                            typed
                                .as_ref()
                                .and_then(|t| t.get(k))
                                .and_then(|t| t.name.as_ref().map(|n| n.value.clone()))
                        })
                        .or_else(|| f.expr.implicit_name())
                        .unwrap_or_else(|| format!("_field_{}", k + 1));
                    parts.push((name, v));
                }
                Ok(struct_val(parts))
            }
            Expr::Tuple(items) => {
                let mut parts = Vec::new();
                for (k, item) in items.iter().enumerate() {
                    let v = self.eval(item, env, st)?;
                    let name = item
                        .implicit_name()
                        .unwrap_or_else(|| format!("_field_{}", k + 1));
                    parts.push((name, v));
                }
                Ok(struct_val(parts))
            }
            Expr::Array { elements, .. } => {
                let mut elem: Option<Val> = None;
                let mut all = Val::default();
                for x in elements {
                    let v = self.eval(x, env, st)?;
                    all.absorb_lineage(&v);
                    elem = Some(match elem {
                        Some(e) => e.join(&v),
                        None => v,
                    });
                }
                let elem = elem.unwrap_or_default();
                Ok(Val {
                    d: all.d,
                    i: all.i,
                    shape: Shape::Array(Box::new(elem)),
                    dom: Dom::NonNull,
                })
            }
            Expr::ScalarWith { bindings, body } => {
                let mut env2 = env.clone();
                for (name, x) in bindings {
                    let v = self.eval(x, &env2, st)?;
                    env2.locals.push((name.value.to_lowercase(), v));
                }
                self.eval(body, &env2, st)
            }
            Expr::Lambda { body, .. } => self.eval(body, env, st),
            Expr::NamedArg { value, .. } => self.eval(value, env, st),
            Expr::LikeQuantified { expr, patterns, .. } => {
                let mut out = self.eval(expr, env, st)?;
                match patterns {
                    LikePatterns::List(list) => {
                        for p in list {
                            let v = self.eval(p, env, st)?;
                            out.absorb_lineage(&v);
                        }
                    }
                    LikePatterns::Unnest(arr) => {
                        let v = self.eval(arr, env, st)?;
                        out.absorb_lineage(&v);
                    }
                    LikePatterns::Subquery(q) => {
                        let rel = self.eval_query(q, env, st)?;
                        for r in &rel.rows {
                            if let Some(v) = r.vals.first() {
                                out.absorb_lineage(v);
                            }
                            out.i.extend(r.rows.i.iter().cloned());
                        }
                    }
                }
                out.shape = Shape::Opaque;
                out.dom = Dom::Any;
                Ok(out)
            }
            Expr::IsNull { expr, negated } => {
                let v = self.eval(expr, env, st)?;
                let mut out = lineage_only(&v);
                out.dom = match (&v.dom, negated) {
                    (d, false) if d.always_null() => Dom::constant("TRUE"),
                    (d, false) if !d.may_be_null() => Dom::constant("FALSE"),
                    (d, true) if d.always_null() => Dom::constant("FALSE"),
                    (d, true) if !d.may_be_null() => Dom::constant("TRUE"),
                    _ => match &v.dom {
                        Dom::Consts(_) => {
                            Dom::Consts(BTreeSet::from(["TRUE".to_string(), "FALSE".to_string()]))
                        }
                        _ => Dom::NonNull,
                    },
                };
                Ok(out)
            }
            Expr::UnaryOp { op, expr } => {
                let v = self.eval(expr, env, st)?;
                if matches!(op, UnaryOperator::Minus) && !is_constant(&v) {
                    self.note_may_raise();
                }
                let mut out = lineage_only(&v);
                out.dom = self.fold_node(e, &[&v]).unwrap_or_else(|| {
                    if is_null(&v) {
                        Dom::constant("NULL")
                    } else {
                        nonnull_if(&[&v])
                    }
                });
                Ok(out)
            }
            Expr::BinaryOp { left, op, right } => {
                let l = self.eval(left, env, st)?;
                let r = self.eval(right, env, st)?;
                if raises(op) && !(is_constant(&l) && is_constant(&r)) {
                    let divide = matches!(op, BinaryOperator::Divide);
                    if !divide || r.dom.consts().is_none_or(|c| c.iter().any(|x| zeroish(x))) {
                        self.note_may_raise();
                    } else if divide && !is_constant(&l) {
                        // float division of a non-constant cannot overflow; integer `/` returns
                        // FLOAT64 in BigQuery
                    }
                }
                let mut out = Val::combine([&l, &r]);
                out.dom = self.fold_node(e, &[&l, &r]).unwrap_or_else(|| {
                    let both = nonnull_if(&[&l, &r]);
                    match op {
                        BinaryOperator::And
                            if matches!(Tri::of(&l), Tri::False)
                                || matches!(Tri::of(&r), Tri::False) =>
                        {
                            Dom::constant("FALSE")
                        }
                        BinaryOperator::Or
                            if matches!(Tri::of(&l), Tri::True)
                                || matches!(Tri::of(&r), Tri::True) =>
                        {
                            Dom::constant("TRUE")
                        }
                        BinaryOperator::And | BinaryOperator::Or => both,
                        // every other operator is NULL when an operand is
                        _ if is_null(&l) || is_null(&r) => Dom::constant("NULL"),
                        o => int_binary(*o, &l.dom, &r.dom, left, right).unwrap_or(both),
                    }
                });
                if *op == BinaryOperator::And && Tri::of(&out) != Tri::False && unsatisfiable(e) {
                    // contradictory comparisons of one value: never TRUE
                    out.dom =
                        Dom::Consts(BTreeSet::from(["FALSE".to_string(), "NULL".to_string()]));
                }
                Ok(out)
            }
            Expr::Cast {
                expr,
                safe,
                data_type,
                ..
            } => {
                let v = self.eval(expr, env, st)?;
                let mut kids = vec![v.clone()];
                for c in e.children().into_iter().skip(1) {
                    kids.push(self.eval(c, env, st)?);
                }
                if !safe && !is_constant(&v) {
                    self.note_may_raise();
                }
                let refs: Vec<&Val> = kids.iter().collect();
                let mut out = Val::combine(refs.iter().copied());
                out.dom = self.fold_node(e, &refs).unwrap_or_else(|| {
                    let nn = nonnull_if(&refs);
                    if matches!(data_type, DataType::Int64) {
                        // an INT64 (NULL from NULL, or from a failed SAFE_CAST)
                        Dom::int(None, None, *safe || nn.may_be_null())
                    } else if *safe {
                        Dom::Any
                    } else {
                        nn
                    }
                });
                Ok(out)
            }
            Expr::InUnnest { expr, array, .. } => {
                let l = self.eval(expr, env, st)?;
                let a = self.eval(array, env, st)?;
                let mut out = Val::combine([&l, &a]);
                out.dom = Dom::Any;
                Ok(out)
            }
            _ => {
                // the remaining operators (IS DISTINCT FROM, IN list, BETWEEN, LIKE, EXTRACT,
                // IS TRUE, ...): computed from every child
                let mut kids = Vec::new();
                for c in e.children() {
                    if let Expr::Identifier(id) = c {
                        if matches!(e, Expr::Extract { .. }) && is_date_part(&id.value) {
                            continue;
                        }
                    }
                    kids.push(self.eval(c, env, st)?);
                }
                if matches!(e, Expr::Extract { .. }) {
                    // the part keyword is not an input
                }
                let refs: Vec<&Val> = kids.iter().collect();
                let mut out = Val::combine(refs.iter().copied());
                out.dom = self.fold_node(e, &refs).unwrap_or_else(|| match e {
                    Expr::IsBool { .. } | Expr::IsDistinctFrom { .. } => Dom::NonNull,
                    _ => nonnull_if(&refs),
                });
                Ok(out)
            }
        }
    }

    fn eval_case(
        &self,
        operand: Option<&Expr>,
        branches: &[CaseWhen],
        else_result: Option<&Expr>,
        env: &Env,
        st: &State,
    ) -> R<Val> {
        let op = match operand {
            Some(o) => Some(self.eval(o, env, st)?),
            None => None,
        };
        let mut out = Val::default();
        let mut dom: Option<Dom> = None;
        let mut tested = Nodes::new();
        if let Some(o) = &op {
            tested.extend(o.all());
        }
        let mut decided = false;
        // what the conditions passed over say about the values (`x IS NULL` was not true)
        let mut after: Env = env.clone();
        for b in branches {
            let env = &after.clone();
            let c = self.eval(&b.condition, env, st)?;
            let truth = match &op {
                Some(o) => {
                    let eq = Expr::binary(
                        (*operand.unwrap()).clone(),
                        BinaryOperator::Eq,
                        b.condition.clone(),
                    );
                    match self.fold_node(&eq, &[o, &c]) {
                        Some(d) => Tri::of(&Val {
                            dom: d,
                            ..Val::default()
                        }),
                        None => Tri::Maybe,
                    }
                }
                None => Tri::of(&c),
            };
            tested.extend(c.all());
            if truth == Tri::False {
                continue;
            }
            let r = if operand.is_none() {
                self.eval(&b.result, &self.refine(env, &b.condition, true, st), st)?
            } else {
                self.eval(&b.result, env, st)?
            };
            let mut r = r;
            r.add_i(&tested);
            out = if dom.is_none() {
                r.clone()
            } else {
                out.join(&r)
            };
            dom = Some(match dom {
                Some(d) => d.join(&r.dom),
                None => r.dom.clone(),
            });
            if truth == Tri::True {
                decided = true;
                break;
            }
            if operand.is_none() {
                after = self.refine(&after, &b.condition, false, st);
            }
        }
        if !decided {
            let mut r = match else_result {
                Some(x) => self.eval(x, &after, st)?,
                None => Val::empty_null(),
            };
            r.add_i(&tested);
            out = if dom.is_none() {
                r.clone()
            } else {
                out.join(&r)
            };
            dom = Some(match dom {
                Some(d) => d.join(&r.dom),
                None => r.dom.clone(),
            });
        }
        out.dom = dom.unwrap_or(Dom::Any);
        Ok(out)
    }

    /// `COALESCE` / `IFNULL`: the first non-NULL argument; arguments found NULL are indirect.
    fn eval_coalesce(&self, args: &[Expr], env: &Env, st: &State) -> R<Val> {
        let mut out: Option<Val> = None;
        let mut tested = Nodes::new();
        let n = args.len();
        for (k, a) in args.iter().enumerate() {
            let v = self.eval(a, env, st)?;
            let mut chosen = v.clone();
            chosen.add_i(&tested);
            // when every argument is NULL the result is the last one
            let can_be_result = v.dom.may_be_null() && k + 1 == n || !v.dom.always_null();
            if can_be_result {
                let mut c = chosen;
                if k + 1 < n {
                    // as a result it is not NULL
                    c.dom = c.dom.non_null();
                }
                out = Some(match out {
                    Some(o) => o.join(&c),
                    None => c,
                });
            }
            if !v.dom.may_be_null() {
                break;
            }
            tested.extend(v.all());
        }
        Ok(out.unwrap_or_else(Val::empty_null))
    }

    fn eval_args(&self, f: &Function, env: &Env, st: &State, keyword_at: &[usize]) -> R<Vec<Val>> {
        let mut out = Vec::new();
        for (k, a) in f.args.iter().enumerate() {
            match a {
                FunctionArg::Expr(Expr::Identifier(id))
                    if keyword_at.contains(&k) && is_date_part(&id.value) => {}
                FunctionArg::Expr(Expr::Function(g))
                    if keyword_at.contains(&k)
                        && is_date_part(&g.upper_name())
                        && g.args.len() == 1 => {}
                FunctionArg::Expr(x) => out.push(self.eval(x, env, st)?),
                FunctionArg::Wildcard => out.push(env.current_rows_d()),
                FunctionArg::Table(_) | FunctionArg::Model(_) => {}
            }
        }
        Ok(out)
    }

    pub(crate) fn eval_function(&self, f: &Function, env: &Env, st: &State) -> R<Val> {
        let full = f.upper_name();
        let (name, safe) = match full.strip_prefix("SAFE.") {
            Some(n) => (n.to_string(), true),
            None => (full.clone(), false),
        };
        // a user function shadows nothing built in: temp functions are one-part names,
        // persistent ones are qualified
        if let Some(def) = self.user_function(&f.name, st)? {
            return self.call_user_function(&def, f, env, st);
        }
        if f.over.is_some() {
            return self.eval_window(f, &name, env, st);
        }
        if AGGREGATES.contains(&name.as_str()) {
            return self.eval_aggregate(f, &name, env, st);
        }
        let exprs: Vec<&Expr> = f
            .args
            .iter()
            .filter_map(|a| match a {
                FunctionArg::Expr(e) => Some(e),
                _ => None,
            })
            .collect();
        match name.as_str() {
            "COALESCE" | "IFNULL" => {
                let owned: Vec<Expr> = exprs.iter().map(|e| (*e).clone()).collect();
                return self.eval_coalesce(&owned, env, st);
            }
            "IF" if exprs.len() == 3 => {
                return self.eval_case(
                    None,
                    &[CaseWhen {
                        condition: exprs[0].clone(),
                        result: exprs[1].clone(),
                    }],
                    Some(exprs[2]),
                    env,
                    st,
                );
            }
            "NULLIF" if exprs.len() == 2 => {
                let a = self.eval(exprs[0], env, st)?;
                let b = self.eval(exprs[1], env, st)?;
                let mut out = lineage_only(&a);
                out.i.extend(a.d.iter().cloned());
                out.i.extend(b.all());
                out.dom = Dom::Any;
                return Ok(out);
            }
            "ERROR" => {
                self.note_may_raise();
                let args = self.eval_args(f, env, st, &[])?;
                let mut out = Val::combine(args.iter());
                out.dom = Dom::Any;
                return Ok(out);
            }
            _ => {}
        }
        let keyword_at = date_part_positions(&name);
        let mut args = self.eval_args(f, env, st, keyword_at)?;
        // lambdas see the element of the array they run over
        if f.args
            .iter()
            .any(|a| matches!(a, FunctionArg::Expr(Expr::Lambda { .. })))
        {
            args = self.eval_lambda_args(f, env, st)?;
        }
        if !safe && !TOTAL.contains(&name.as_str()) && !args.iter().all(is_constant) {
            self.note_may_raise();
        }
        let mut out = Val::combine(args.iter());
        if args.is_empty() || is_value_function(&name) {
            out.d
                .insert(Node::Origin(Origin::Function { name: name.clone() }));
        }
        let refs: Vec<&Val> = args.iter().collect();
        out.dom = if is_nondeterministic(&name) {
            Dom::Any
        } else {
            self.fold_node(&Expr::Function(Box::new(f.clone())), &refs)
                .unwrap_or_else(|| {
                    if !safe && null_propagating(&name) && !refs.is_empty() {
                        nonnull_if(&refs)
                    } else {
                        Dom::Any
                    }
                })
        };
        // a few functions keep the shape of an argument
        match name.as_str() {
            "ARRAY_CONCAT" | "ARRAY_REVERSE" => {
                let elems: Vec<Val> = args.iter().map(|a| a.element()).collect();
                if let Some(first) = elems.first() {
                    let mut e = first.clone();
                    for x in &elems[1..] {
                        e = e.join(x);
                    }
                    out.shape = Shape::Array(Box::new(e));
                }
            }
            "GENERATE_ARRAY" | "GENERATE_DATE_ARRAY" | "GENERATE_TIMESTAMP_ARRAY" | "SPLIT" => {
                out.shape = Shape::Array(Box::new(Val {
                    d: out.d.clone(),
                    i: out.i.clone(),
                    shape: Shape::Opaque,
                    dom: Dom::Any,
                }));
            }
            _ => {}
        }
        Ok(out)
    }

    fn eval_lambda_args(&self, f: &Function, env: &Env, st: &State) -> R<Vec<Val>> {
        let mut out = Vec::new();
        let mut element = Val::default();
        for a in &f.args {
            match a {
                FunctionArg::Expr(Expr::Lambda { params, body }) => {
                    let mut env2 = env.clone();
                    for p in params {
                        env2.locals.push((p.value.to_lowercase(), element.clone()));
                    }
                    out.push(self.eval(body, &env2, st)?);
                }
                FunctionArg::Expr(x) => {
                    let v = self.eval(x, env, st)?;
                    if out.is_empty() {
                        element = v.element();
                    }
                    out.push(v);
                }
                _ => {}
            }
        }
        Ok(out)
    }

    fn eval_aggregate(&self, f: &Function, name: &str, env: &Env, st: &State) -> R<Val> {
        let agg = env.agg.clone().unwrap_or_default();
        if agg.empty {
            return Ok(match name {
                "COUNT" | "COUNTIF" | "APPROX_COUNT_DISTINCT" => Val {
                    dom: Dom::constant("0"),
                    ..Val::default()
                },
                "ARRAY_AGG" => Val {
                    dom: Dom::NonNull,
                    shape: Shape::Array(Box::default()),
                    ..Val::default()
                },
                _ => Val::empty_null(),
            });
        }
        let mut out = Val::default();
        let mut elem = Val::default();
        let mut all_dom: Option<Dom> = None;
        for a in &f.args {
            match a {
                FunctionArg::Wildcard => {
                    let rows = env.current_rows();
                    out.d.extend(rows.d.iter().cloned());
                }
                FunctionArg::Expr(x) => {
                    let v = self.eval(x, env, st)?;
                    if matches!(x, Expr::Literal(_)) && f.args.len() > 1 {
                        // a separator or parameter (STRING_AGG(x, ','), APPROX_QUANTILES(x, 4))
                    }
                    out.absorb_lineage(&v);
                    if elem == Val::default() {
                        elem = v.clone();
                    }
                    all_dom = Some(match all_dom {
                        Some(d) => d.join(&v.dom),
                        None => v.dom.clone(),
                    });
                }
                _ => {}
            }
        }
        if let Some(h) = &f.having {
            let v = self.eval(&h.expr, env, st)?;
            out.i.extend(v.all());
        }
        for o in &f.order_by {
            let v = self.eval(&o.expr, env, st)?;
            out.i.extend(v.all());
        }
        out.i.extend(agg.keys.iter().cloned());
        let has_wildcard = f.args.iter().any(|a| matches!(a, FunctionArg::Wildcard));
        if f.args.is_empty() || (name == "COUNT" && has_wildcard) {
            // COUNT(*) reads the rows
            let rows = env.current_rows();
            out.d.extend(rows.d.iter().cloned());
        }
        if matches!(name, "SUM") {
            self.note_may_raise();
        }
        out.dom = match name {
            "COUNT" | "COUNTIF" | "APPROX_COUNT_DISTINCT" => Dom::int(Some(0), None, false),
            "MIN" | "MAX" | "ANY_VALUE" => all_dom.unwrap_or(Dom::Any).join(&Dom::constant("NULL")),
            "SUM" if all_dom.as_ref().is_some_and(|d| d.as_int().is_some()) => {
                Dom::int(None, None, true)
            }
            _ => Dom::Any,
        };
        if name == "ARRAY_AGG" {
            let mut e = elem;
            e.add_i(&out.i);
            out.shape = Shape::Array(Box::new(e));
            out.dom = Dom::Any;
        }
        Ok(out)
    }

    fn eval_window(&self, f: &Function, name: &str, env: &Env, st: &State) -> R<Val> {
        let spec = match &f.over {
            Some(WindowType::Spec(s)) => Some(s.clone()),
            Some(WindowType::Named(n)) => self.named_window(n, env),
            None => None,
        };
        let mut out = Val::default();
        if RANKING.contains(&name) {
            let rows = env.current_rows();
            out.d.extend(rows.d.iter().cloned());
            for a in &f.args {
                if let FunctionArg::Expr(x) = a {
                    let v = self.eval(x, env, st)?;
                    out.absorb_lineage(&v);
                }
            }
        } else {
            for a in &f.args {
                match a {
                    FunctionArg::Expr(x) => {
                        let v = self.eval(x, env, st)?;
                        out.absorb_lineage(&v);
                    }
                    FunctionArg::Wildcard => {
                        let rows = env.current_rows();
                        out.d.extend(rows.d.iter().cloned());
                    }
                    _ => {}
                }
            }
            if f.args.is_empty() {
                let rows = env.current_rows();
                out.d.extend(rows.d.iter().cloned());
            }
        }
        if let Some(spec) = spec {
            for p in &spec.partition_by {
                let v = self.eval(p, env, st)?;
                out.i.extend(v.all());
            }
            for o in &spec.order_by {
                let v = self.eval(&o.expr, env, st)?;
                out.i.extend(v.all());
            }
        }
        if let Some(agg) = &env.agg {
            out.i.extend(agg.keys.iter().cloned());
        }
        if matches!(name, "SUM") {
            self.note_may_raise();
        }
        out.dom = match name {
            "ROW_NUMBER" | "RANK" | "DENSE_RANK" | "COUNT" | "NTILE" | "PERCENT_RANK"
            | "CUME_DIST" => Dom::NonNull,
            _ => Dom::Any,
        };
        Ok(out)
    }

    /// The value of a field of `base`, with what its declared type says when nothing else does.
    pub(crate) fn field_of(&self, base: &Val, field: &str) -> Val {
        base.field(field)
    }

    fn parameter(&self, p: &Parameter, env: &Env) -> Val {
        match p {
            Parameter::Named(n) => {
                let key = n.trim_start_matches('@').to_lowercase();
                if let Some((_, v)) = env.params.iter().rev().find(|(k, _)| *k == key) {
                    return v.clone();
                }
                Val::origin(Origin::Parameter { name: key })
            }
            Parameter::Positional => Val::origin(Origin::Parameter {
                name: "?".to_string(),
            }),
            Parameter::System(s) => {
                let mut v = Val::origin(Origin::Function {
                    name: format!("@@{}", s.to_lowercase()),
                });
                v.dom = Dom::Any;
                v
            }
        }
    }

    /// Resolve a name path (`a`, `t.a`, `t.s.f`, `var.f`).
    pub(crate) fn resolve(&self, parts: &[String], env: &Env, st: &State) -> R<Val> {
        let first = parts[0].to_lowercase();
        // lambda parameters, WITH bindings, routine parameters
        if let Some((_, v)) = env.locals.iter().rev().find(|(k, _)| *k == first) {
            return Ok(self.fields(v.clone(), &parts[1..]));
        }
        let n = env.frames.len();
        for (depth, frame) in env.frames.iter().enumerate().rev() {
            let schema = &frame.schema;
            let row = &frame.row;
            // a range variable
            if let Some(range) = schema.range(&first) {
                if parts.len() == 1 {
                    return self.range_value(range, schema, row);
                }
                let col = &parts[1];
                if let Some(&k) = range.cols.iter().find(|&&k| schema.cols[k].is(col)) {
                    return Ok(self.fields(row.vals[k].clone(), &parts[2..]));
                }
                if let Some(v) = range.value {
                    return Ok(self.fields(row.vals[v].clone(), &parts[1..]));
                }
                if let Some(o) = range.open {
                    return Ok(self.fields(row.opens[o].clone(), &parts[1..]));
                }
                return Err(self.fail(format!(
                    "{} has no column {}",
                    range.name,
                    parts[1..].join(".")
                )));
            }
            // a column
            if let Some((_, k)) = schema
                .using
                .iter()
                .find(|(u, _)| u.eq_ignore_ascii_case(&first))
            {
                return Ok(self.fields(row.vals[*k].clone(), &parts[1..]));
            }
            let hits: Vec<usize> = schema
                .cols
                .iter()
                .enumerate()
                .filter(|(_, c)| c.is(&first))
                .map(|(k, _)| k)
                .collect();
            if hits.len() == 1 {
                return Ok(self.fields(row.vals[hits[0]].clone(), &parts[1..]));
            }
            if hits.len() > 1 {
                return Err(self.fail(format!("column {first} is ambiguous")));
            }
            if !schema.open.is_empty() {
                // the name can only be settled with the schema of the open source when anything
                // else could also hold it
                let elsewhere = env.frames[..depth].iter().any(|f| {
                    f.schema.range(&first).is_some()
                        || f.schema.cols.iter().any(|c| c.is(&first))
                        || !f.schema.open.is_empty()
                }) || (!env.no_vars && st.var(&first).is_some())
                    || schema.open.len() > 1;
                if elsewhere {
                    let table = schema.open[0]
                        .table
                        .clone()
                        .unwrap_or_else(|| schema.open[0].label.clone());
                    return Err(Stop::Input(LineageError::MissingTableSchema {
                        table,
                        needed_for: format!("to tell which input `{}` is", parts.join(".")),
                        statement: self.where_(),
                    }));
                }
                return Ok(self.fields(row.opens[0].clone(), parts));
            }
            let _ = n;
        }
        if !env.no_vars {
            if let Some(v) = st.var(&first) {
                return Ok(self.fields(v.clone(), &parts[1..]));
            }
        }
        Err(self.fail(format!("unrecognized name {}", parts.join("."))))
    }

    fn range_value(&self, range: &crate::rel::Range, schema: &Schema, row: &ARow) -> R<Val> {
        if let Some(v) = range.value {
            return Ok(row.vals[v].clone());
        }
        if let Some(o) = range.open {
            let table = schema.open[o]
                .table
                .clone()
                .unwrap_or_else(|| schema.open[o].label.clone());
            return Err(Stop::Input(LineageError::MissingTableSchema {
                table,
                needed_for: format!("to read the whole row {}", range.name),
                statement: self.where_(),
            }));
        }
        let parts: Vec<(String, Val)> = range
            .cols
            .iter()
            .filter(|&&k| !schema.cols[k].hidden)
            .map(|&k| (schema.cols[k].name.clone(), row.vals[k].clone()))
            .collect();
        Ok(struct_val(parts))
    }

    fn fields(&self, mut v: Val, path: &[String]) -> Val {
        for p in path {
            v = self.field_of(&v, p);
        }
        v
    }

    fn named_window(&self, name: &Ident, env: &Env) -> Option<WindowSpec> {
        let _ = (name, env);
        self.windows
            .borrow()
            .iter()
            .rev()
            .find(|w| w.name.value.eq_ignore_ascii_case(&name.value))
            .map(|w| w.spec.clone())
    }

    /// Evaluate a condition: its value and whether it can hold.
    /// The value and truth of a condition. When it is undecided, the row is also split on what
    /// the condition chooses on: the condition holds on every part, on none, or on some, and
    /// its value is what it is on the parts.
    pub(crate) fn truth(&self, e: &Expr, env: &Env, st: &State) -> R<(Val, Tri)> {
        let (v, t) = self.truth_plain(e, env, st)?;
        if t != Tri::Maybe || env.frames.is_empty() {
            return Ok((v, t));
        }
        let atoms = crate::query::condition_atoms(e);
        if atoms.is_empty() {
            return Ok((v, t));
        }
        let variants = self.split_row(env.clone(), &atoms, st)?;
        if variants.len() <= 1 {
            return Ok((v, t));
        }
        let (mut all_true, mut all_false) = (true, true);
        let mut joined: Option<Val> = None;
        for ve in &variants {
            let (vv, vt) = self.truth_plain(e, ve, st)?;
            all_true &= vt == Tri::True;
            all_false &= vt == Tri::False;
            joined = Some(match joined {
                Some(j) => j.join(&vv),
                None => vv,
            });
        }
        let mut out = joined.unwrap_or(v);
        if all_true {
            out.dom = Dom::constant("TRUE");
            return Ok((out, Tri::True));
        }
        if all_false {
            out.dom = Dom::Consts(BTreeSet::from(["FALSE".to_string(), "NULL".to_string()]));
            return Ok((out, Tri::False));
        }
        Ok((out, Tri::Maybe))
    }

    /// [`Interp::truth`] without splitting.
    pub(crate) fn truth_plain(&self, e: &Expr, env: &Env, st: &State) -> R<(Val, Tri)> {
        let v = self.eval(e, env, st)?;
        let t = Tri::of(&v);
        Ok((v, t))
    }

    /// The constants `node` can be when each of its inputs is one of the constants its value
    /// lists, computed by the reference evaluator; `None` when that is not known.
    pub(crate) fn fold_node(&self, node: &Expr, inputs: &[&Val]) -> Option<Dom> {
        let sets: Vec<&BTreeSet<String>> = inputs
            .iter()
            .map(|v| v.dom.consts())
            .collect::<Option<Vec<_>>>()?;
        let mut combos: usize = 1;
        for s in &sets {
            combos = combos.saturating_mul(s.len().max(1));
        }
        if combos > 64 || sets.iter().any(|s| s.is_empty()) {
            return None;
        }
        let children = direct_inputs(node);
        if children.len() != inputs.len() {
            return None;
        }
        let mut out = BTreeSet::new();
        let mut idx = vec![0usize; sets.len()];
        let lists: Vec<Vec<&String>> = sets.iter().map(|s| s.iter().collect()).collect();
        loop {
            let values: Vec<&str> = idx
                .iter()
                .enumerate()
                .map(|(k, &i)| lists[k][i].as_str())
                .collect();
            let text = substitute(node, &values)?;
            out.insert(crate::fold::eval_constant(&text)?);
            // next combination
            let mut k = 0;
            loop {
                if k == idx.len() {
                    if out.len() > crate::model::MAX_CONSTS {
                        return None;
                    }
                    return Some(Dom::Consts(out));
                }
                idx[k] += 1;
                if idx[k] < lists[k].len() {
                    break;
                }
                idx[k] = 0;
                k += 1;
            }
        }
    }

    fn user_function(&self, name: &ObjectName, st: &State) -> R<Option<Rc<FunctionDef>>> {
        let parts = name.parts();
        if parts.len() == 1 {
            return Ok(st.functions.get(&parts[0].to_lowercase()).cloned());
        }
        let first = parts[0].to_ascii_uppercase();
        if BUILTIN_NAMESPACES.contains(&first.as_str()) {
            return Ok(None);
        }
        let key = self.key_of(name, st);
        if let Some(f) = st.functions.get(&key) {
            return Ok(Some(f.clone()));
        }
        match self.catalog_routine(&key)? {
            Some(crate::interp::Routine::Function(f)) => Ok(Some(f)),
            _ => Err(Stop::Input(LineageError::MissingRoutine {
                routine: key,
                statement: self.where_(),
            })),
        }
    }

    fn call_user_function(&self, def: &FunctionDef, f: &Function, env: &Env, st: &State) -> R<Val> {
        let mut args = Vec::new();
        for a in &f.args {
            if let FunctionArg::Expr(x) = a {
                args.push(self.eval(x, env, st)?);
            }
        }
        match def {
            FunctionDef::Sql { params, body } => {
                let mut env2 = Env {
                    no_vars: true,
                    ..Env::default()
                };
                for (p, v) in params.iter().zip(args.iter()) {
                    env2.locals.push((p.to_lowercase(), v.clone()));
                }
                self.note_may_raise();
                self.eval(body, &env2, st)
            }
            FunctionDef::Opaque => {
                self.note_may_raise();
                let mut out = Val::combine(args.iter());
                out.dom = Dom::Any;
                Ok(out)
            }
            FunctionDef::Table { .. } => Err(self.fail(format!(
                "{} is a table function, called as a scalar function",
                f.name.dotted()
            ))),
        }
    }
}

impl Env {
    /// `COUNT(*)`-like: what the current rows come from, as a value.
    pub fn current_rows_d(&self) -> Val {
        let rows = self.current_rows();
        Val {
            d: rows.d,
            i: Nodes::new(),
            shape: Shape::Opaque,
            dom: Dom::Any,
        }
    }
}

impl Val {
    /// Add another value's lineage (not its shape or domain).
    pub(crate) fn absorb_lineage(&mut self, other: &Val) {
        self.d.extend(other.d.iter().cloned());
        self.i.extend(other.i.iter().cloned());
    }
}

/// Namespaces of built-in functions (`SAFE.`, `NET.`, ...): a qualified call in one is not a UDF.
pub(crate) const BUILTIN_NAMESPACES: &[&str] = &[
    "SAFE",
    "NET",
    "KEYS",
    "AEAD",
    "DETERMINISTIC_ENCRYPT",
    "DETERMINISTIC_DECRYPT",
    "HLL_COUNT",
    "ML",
    "AI",
    "VECTOR",
    "OBJ",
    "JSON",
    "KLL_QUANTILES",
    "APPROX",
    "RANGE",
];

fn is_value_function(name: &str) -> bool {
    matches!(
        name,
        "CURRENT_DATE"
            | "CURRENT_TIMESTAMP"
            | "CURRENT_DATETIME"
            | "CURRENT_TIME"
            | "RAND"
            | "GENERATE_UUID"
            | "SESSION_USER"
    )
}

fn is_nondeterministic(name: &str) -> bool {
    is_value_function(name) || name.starts_with("NET.") || name == "ERROR"
}

fn raises(op: &BinaryOperator) -> bool {
    matches!(
        op,
        BinaryOperator::Plus
            | BinaryOperator::Minus
            | BinaryOperator::Multiply
            | BinaryOperator::Divide
            | BinaryOperator::ShiftLeft
    )
}

fn zeroish(text: &str) -> bool {
    let t = text.trim();
    t == "0" || t == "0.0" || t == "NULL" || t.starts_with("CAST('0") || t == "-0"
}

pub(crate) fn is_constant(v: &Val) -> bool {
    matches!(&v.dom, Dom::Consts(c) if !c.is_empty())
}

/// Never NULL when every input is never NULL.
fn nonnull_if(inputs: &[&Val]) -> Dom {
    if inputs.iter().all(|v| !v.dom.may_be_null()) {
        Dom::NonNull
    } else {
        Dom::Any
    }
}

fn lineage_only(v: &Val) -> Val {
    Val {
        d: v.d.clone(),
        i: v.i.clone(),
        shape: Shape::Opaque,
        dom: Dom::Any,
    }
}

pub(crate) fn struct_val(parts: Vec<(String, Val)>) -> Val {
    let mut d = Nodes::new();
    let mut i = Nodes::new();
    for (_, v) in &parts {
        d.extend(v.d.iter().cloned());
        i.extend(v.i.iter().cloned());
    }
    Val {
        d,
        i,
        shape: Shape::Struct(parts),
        dom: Dom::NonNull,
    }
}

pub(crate) fn struct_of(names: &[String], vals: &[Val]) -> Val {
    struct_val(names.iter().cloned().zip(vals.iter().cloned()).collect())
}

/// The inputs `fold_node` substitutes, in the order the evaluator computed them.
fn direct_inputs(node: &Expr) -> Vec<&Expr> {
    match node {
        Expr::UnaryOp { expr, .. } => vec![expr],
        Expr::BinaryOp { left, right, .. } => vec![left, right],
        Expr::Function(f) => {
            let keyword_at = date_part_positions(&f.upper_name());
            f.args
                .iter()
                .enumerate()
                .filter_map(|(k, a)| match a {
                    FunctionArg::Expr(Expr::Identifier(id))
                        if keyword_at.contains(&k) && is_date_part(&id.value) =>
                    {
                        None
                    }
                    FunctionArg::Expr(e) => Some(e),
                    _ => None,
                })
                .collect()
        }
        Expr::Cast { .. } => node.children(),
        Expr::Extract { .. } => node
            .children()
            .into_iter()
            .filter(|c| !matches!(c, Expr::Identifier(id) if is_date_part(&id.value)))
            .collect(),
        _ => node.children(),
    }
}

/// `node` with its direct inputs replaced by the constants `values`, as SQL.
fn substitute(node: &Expr, values: &[&str]) -> Option<String> {
    let mut copy = node.clone();
    let lits: Vec<Expr> = values
        .iter()
        .map(|v| kumosql_sql::parse_expr(v).ok())
        .collect::<Option<Vec<_>>>()?;
    let mut k = 0usize;
    let ok = replace_direct(&mut copy, &lits, &mut k);
    if !ok || k != lits.len() {
        return None;
    }
    Some(expr_to_sql(&copy))
}

fn replace_direct(node: &mut Expr, lits: &[Expr], k: &mut usize) -> bool {
    let mut take = |slot: &mut Expr| -> bool {
        if *k >= lits.len() {
            return false;
        }
        *slot = Expr::Nested(Box::new(lits[*k].clone()));
        *k += 1;
        true
    };
    match node {
        Expr::UnaryOp { expr, .. } => take(expr),
        Expr::BinaryOp { left, right, .. } => take(left) && take(right),
        Expr::Function(f) => {
            let keyword_at = date_part_positions(&f.upper_name());
            for (idx, a) in f.args.iter_mut().enumerate() {
                match a {
                    FunctionArg::Expr(Expr::Identifier(id))
                        if keyword_at.contains(&idx) && is_date_part(&id.value) => {}
                    FunctionArg::Expr(e) => {
                        if !take(e) {
                            return false;
                        }
                    }
                    _ => {}
                }
            }
            true
        }
        _ => {
            // every other node: replace the children `Expr::children` lists, in that order
            let n = node.children().len();
            let mut i = 0;
            let mut ok = true;
            kumosql_sql::ast::walk_expr_mut(node, false, &mut |_| {});
            // walk the children by rebuilding through the printer is not possible; use the
            // shallow mutable replacement below
            ok &= replace_children(node, lits, k, n, &mut i);
            ok
        }
    }
}

/// Replace the children of the node kinds `fold_node` folds besides operators and functions.
fn replace_children(
    node: &mut Expr,
    lits: &[Expr],
    k: &mut usize,
    n: usize,
    _i: &mut usize,
) -> bool {
    let mut take = |slot: &mut Expr| -> bool {
        if *k >= lits.len() {
            return false;
        }
        *slot = Expr::Nested(Box::new(lits[*k].clone()));
        *k += 1;
        true
    };
    match node {
        Expr::IsNull { expr, .. } | Expr::IsBool { expr, .. } => take(expr),
        Expr::IsDistinctFrom { left, right, .. } => take(left) && take(right),
        Expr::InList { expr, list, .. } => take(expr) && list.iter_mut().all(&mut take),
        Expr::Between {
            expr, low, high, ..
        } => take(expr) && take(low) && take(high),
        Expr::Like { expr, pattern, .. } => take(expr) && take(pattern),
        Expr::Cast {
            expr,
            format,
            time_zone,
            ..
        } => {
            take(expr)
                && format.as_mut().is_none_or(|f| take(f))
                && time_zone.as_mut().is_none_or(|t| take(t))
        }
        Expr::Extract {
            part,
            expr,
            time_zone,
        } => {
            let part_is_keyword =
                matches!(&**part, Expr::Identifier(id) if is_date_part(&id.value));
            (part_is_keyword || take(part))
                && take(expr)
                && time_zone.as_mut().is_none_or(|t| take(t))
        }
        _ => n == 0,
    }
}

/// Whether a conjunction compares one value with integer constants in ways no value meets
/// (`x > 3 AND x < 1`, `x IS NULL AND x = 2`).
pub(crate) fn unsatisfiable(e: &Expr) -> bool {
    use std::collections::BTreeMap;
    let mut bounds: BTreeMap<String, (i128, i128, bool, bool)> = BTreeMap::new();
    for c in crate::query::conjuncts(e) {
        match c {
            Expr::BinaryOp { left, op, right } => {
                let (x, n, op) = match (&**left, &**right) {
                    (x, Expr::Literal(Literal::Int(n))) => (x, n, *op),
                    (Expr::Literal(Literal::Int(n)), x) => (
                        x,
                        n,
                        match op {
                            BinaryOperator::Lt => BinaryOperator::Gt,
                            BinaryOperator::LtEq => BinaryOperator::GtEq,
                            BinaryOperator::Gt => BinaryOperator::Lt,
                            BinaryOperator::GtEq => BinaryOperator::LtEq,
                            o => *o,
                        },
                    ),
                    _ => continue,
                };
                let Ok(n) = n.trim().parse::<i128>() else {
                    continue;
                };
                if matches!(x, Expr::Literal(_)) {
                    continue;
                }
                let b =
                    bounds
                        .entry(expr_to_sql(x))
                        .or_insert((i128::MIN, i128::MAX, false, false));
                match op {
                    BinaryOperator::Gt => b.0 = b.0.max(n + 1),
                    BinaryOperator::GtEq => b.0 = b.0.max(n),
                    BinaryOperator::Lt => b.1 = b.1.min(n - 1),
                    BinaryOperator::LtEq => b.1 = b.1.min(n),
                    BinaryOperator::Eq => {
                        b.0 = b.0.max(n);
                        b.1 = b.1.min(n);
                    }
                    _ => continue,
                }
                b.3 = true;
            }
            Expr::IsNull {
                expr,
                negated: false,
            } => {
                bounds
                    .entry(expr_to_sql(expr))
                    .or_insert((i128::MIN, i128::MAX, false, false))
                    .2 = true;
            }
            _ => {}
        }
    }
    bounds
        .values()
        .any(|(lo, hi, null, compared)| lo > hi || (*null && *compared))
}

/// The environment in which `cond` is known TRUE (`positive`) or known not TRUE: the values
/// of plain column references it tests get narrower domains.
pub(crate) fn refined(env: &Env, cond: &Expr, positive: bool) -> Env {
    let mut out = env.clone();
    for (target, fact) in cond_facts(cond, positive) {
        let Some(parts) = target.column_parts() else {
            continue;
        };
        let parts: Vec<String> = parts.iter().map(|p| p.to_lowercase()).collect();
        if let Some((f, k)) = col_slot(&out, &parts) {
            let v = &mut out.frames[f].row.vals[k];
            v.dom = fact.apply(&v.dom);
        }
    }
    out
}

/// What a condition that holds (`positive`) or does not hold tells about one value.
#[derive(Debug, Clone)]
pub(crate) enum Fact {
    /// The value's domain is within this one.
    Exact(Dom),
    /// A number within the bounds (inclusive), or NULL when `null`.
    Range {
        lo: Option<i128>,
        hi: Option<i128>,
        null: bool,
    },
}

impl Fact {
    pub(crate) fn apply(&self, have: &Dom) -> Dom {
        match self {
            Fact::Exact(d) => narrow(have, d),
            Fact::Range { lo, hi, null } => {
                if have.as_int().is_some() {
                    narrow(have, &Dom::int(*lo, *hi, *null))
                } else if *null {
                    have.clone()
                } else {
                    narrow(have, &Dom::NonNull)
                }
            }
        }
    }
}

/// `x`, `x + c`, `c + x` or `x - c` for an integer literal `c`: `x` and what is added to it.
fn linear(e: &Expr) -> (&Expr, i128) {
    let e = crate::interp::strip_nested(e);
    if let Expr::BinaryOp { left, op, right } = e {
        let int = |x: &Expr| match crate::interp::strip_nested(x) {
            Expr::Literal(Literal::Int(n)) => n.trim().parse::<i128>().ok(),
            _ => None,
        };
        match op {
            BinaryOperator::Plus => {
                if let Some(c) = int(right) {
                    let (x, k) = linear(left);
                    return (x, k + c);
                }
                if let Some(c) = int(left) {
                    let (x, k) = linear(right);
                    return (x, k + c);
                }
            }
            BinaryOperator::Minus => {
                if let Some(c) = int(right) {
                    let (x, k) = linear(left);
                    return (x, k - c);
                }
            }
            _ => {}
        }
    }
    (e, 0)
}

fn flip(op: BinaryOperator) -> BinaryOperator {
    match op {
        BinaryOperator::Lt => BinaryOperator::Gt,
        BinaryOperator::LtEq => BinaryOperator::GtEq,
        BinaryOperator::Gt => BinaryOperator::Lt,
        BinaryOperator::GtEq => BinaryOperator::LtEq,
        o => o,
    }
}

fn negate(op: BinaryOperator) -> Option<BinaryOperator> {
    Some(match op {
        BinaryOperator::Lt => BinaryOperator::GtEq,
        BinaryOperator::LtEq => BinaryOperator::Gt,
        BinaryOperator::Gt => BinaryOperator::LtEq,
        BinaryOperator::GtEq => BinaryOperator::Lt,
        BinaryOperator::Eq => BinaryOperator::NotEq,
        BinaryOperator::NotEq => BinaryOperator::Eq,
        _ => return None,
    })
}

/// The facts a condition gives about the values it compares, when it holds (`positive`) or
/// when it does not hold (it is FALSE or NULL).
pub(crate) fn cond_facts(cond: &Expr, positive: bool) -> Vec<(&Expr, Fact)> {
    let atoms: Vec<&Expr> = if positive {
        crate::query::conjuncts(cond)
    } else {
        vec![cond]
    };
    let mut out = Vec::new();
    for a in atoms {
        let a = crate::interp::strip_nested(a);
        match a {
            Expr::IsNull { expr, negated } => {
                let null = *negated != positive;
                out.push((
                    &**expr,
                    Fact::Exact(if null {
                        Dom::constant("NULL")
                    } else {
                        Dom::NonNull
                    }),
                ));
            }
            Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr,
            } if !positive => {
                // NOT p does not hold: p holds or is NULL; only p's comparisons narrow nothing
                let _ = expr;
            }
            Expr::BinaryOp { left, op, right }
                if matches!(
                    op,
                    BinaryOperator::Eq
                        | BinaryOperator::NotEq
                        | BinaryOperator::Lt
                        | BinaryOperator::LtEq
                        | BinaryOperator::Gt
                        | BinaryOperator::GtEq
                ) =>
            {
                // `x op n` (or `n op x`), as it is when the condition holds
                let lit_int = |x: &Expr| match crate::interp::strip_nested(x) {
                    Expr::Literal(Literal::Int(n)) => n.trim().parse::<i128>().ok(),
                    _ => None,
                };
                let (x, op2, n) = match (lit_int(left), lit_int(right)) {
                    (None, Some(n)) => (&**left, *op, Some(n)),
                    (Some(n), None) => (&**right, flip(*op), Some(n)),
                    _ => (&**left, *op, None),
                };
                if positive {
                    match (&**left, &**right) {
                        (x, Expr::Literal(l)) | (Expr::Literal(l), x)
                            if *op == BinaryOperator::Eq && !matches!(l, Literal::Null) =>
                        {
                            out.push((x, Fact::Exact(Dom::constant(lit_text(l)))));
                        }
                        (x, Expr::Literal(l)) | (Expr::Literal(l), x) => {
                            if !matches!(l, Literal::Null | Literal::Int(_)) {
                                out.push((x, Fact::Exact(Dom::NonNull)));
                            }
                        }
                        // a comparison that held had no NULL on either side
                        (x, y) => {
                            out.push((x, Fact::Exact(Dom::NonNull)));
                            out.push((y, Fact::Exact(Dom::NonNull)));
                        }
                    }
                }
                let Some(n) = n else { continue };
                let op2 = if positive { Some(op2) } else { negate(op2) };
                let Some(op2) = op2 else { continue };
                let (target, add) = linear(x);
                let m = n - add;
                let null = !positive;
                let fact = match op2 {
                    BinaryOperator::Eq => Fact::Range {
                        lo: Some(m),
                        hi: Some(m),
                        null,
                    },
                    BinaryOperator::Lt => Fact::Range {
                        lo: None,
                        hi: Some(m - 1),
                        null,
                    },
                    BinaryOperator::LtEq => Fact::Range {
                        lo: None,
                        hi: Some(m),
                        null,
                    },
                    BinaryOperator::Gt => Fact::Range {
                        lo: Some(m + 1),
                        hi: None,
                        null,
                    },
                    BinaryOperator::GtEq => Fact::Range {
                        lo: Some(m),
                        hi: None,
                        null,
                    },
                    _ => Fact::Range {
                        lo: None,
                        hi: None,
                        null,
                    },
                };
                out.push((target, fact));
            }
            _ => {}
        }
    }
    out
}

/// The frame and column a column reference resolves to, if it names exactly one.
fn col_slot(env: &Env, parts: &[String]) -> Option<(usize, usize)> {
    for (f, frame) in env.frames.iter().enumerate().rev() {
        let hits: Vec<usize> = frame
            .schema
            .cols
            .iter()
            .enumerate()
            .filter(|(_, c)| match parts.len() {
                1 => c.is(&parts[0]),
                2 => c.is(&parts[1]) && c.quals.iter().any(|q| *q == parts[0]),
                _ => false,
            })
            .map(|(k, _)| k)
            .collect();
        if hits.len() == 1 {
            return Some((f, hits[0]));
        }
        if !hits.is_empty() {
            return None;
        }
    }
    None
}

impl Interp {
    /// [`refined`], and also: a column that, were it NULL, would make the condition surely
    /// not hold (on the positive side) or surely hold (on the negative side) is not NULL.
    pub(crate) fn refine(&self, env: &Env, cond: &Expr, positive: bool, st: &State) -> Env {
        let mut out = refined(env, cond, positive);
        let mut cols: Vec<Vec<String>> = Vec::new();
        cond.walk_shallow(&mut |x| {
            if let Some(p) = x.column_parts() {
                let p: Vec<String> = p.iter().map(|s| s.to_lowercase()).collect();
                if !cols.contains(&p) {
                    cols.push(p);
                }
            }
            true
        });
        for parts in cols {
            let Some((f, k)) = col_slot(&out, &parts) else {
                continue;
            };
            let d = &out.frames[f].row.vals[k].dom;
            let may_be_null = d.may_be_null() && !d.always_null();
            if !may_be_null {
                continue;
            }
            let mut probe = out.clone();
            probe.frames[f].row.vals[k].dom = Dom::constant("NULL");
            let Ok(v) = self.eval(cond, &probe, st) else {
                continue;
            };
            let t = Tri::of(&v);
            if (positive && t == Tri::False) || (!positive && t == Tri::True) {
                let v = &mut out.frames[f].row.vals[k];
                v.dom = narrow(&v.dom, &Dom::NonNull);
            }
        }
        out
    }
}

fn narrow(have: &Dom, know: &Dom) -> Dom {
    let out = narrow_raw(have, know);
    match &out {
        // an empty domain means this cannot happen: keep what was known instead
        Dom::Consts(c) if c.is_empty() => have.clone(),
        _ => out,
    }
}

fn narrow_raw(have: &Dom, know: &Dom) -> Dom {
    if matches!(have, Dom::Int { .. }) || matches!(know, Dom::Int { .. }) {
        let in_range = |x: &String, lo: &Option<i128>, hi: &Option<i128>, null: bool| {
            if x == "NULL" {
                return null;
            }
            match x.parse::<i128>() {
                Ok(v) => lo.is_none_or(|l| v >= l) && hi.is_none_or(|h| v <= h),
                Err(_) => true,
            }
        };
        return match (have, know) {
            (Dom::Int { lo, hi, .. }, Dom::NonNull) => Dom::int(*lo, *hi, false),
            (
                Dom::Int {
                    lo: l1,
                    hi: h1,
                    null: n1,
                },
                Dom::Int {
                    lo: l2,
                    hi: h2,
                    null: n2,
                },
            ) => {
                let lo = match (l1, l2) {
                    (Some(a), Some(b)) => Some(*a.max(b)),
                    (a, b) => a.or(*b),
                };
                let hi = match (h1, h2) {
                    (Some(a), Some(b)) => Some(*a.min(b)),
                    (a, b) => a.or(*b),
                };
                Dom::int(lo, hi, *n1 && *n2)
            }
            (Dom::Int { lo, hi, null }, Dom::Consts(k))
            | (Dom::Consts(k), Dom::Int { lo, hi, null }) => Dom::Consts(
                k.iter()
                    .filter(|x| in_range(x, lo, hi, *null))
                    .cloned()
                    .collect(),
            ),
            (Dom::NonNull, Dom::Int { lo, hi, .. }) => Dom::int(*lo, *hi, false),
            (Dom::Int { .. }, Dom::Any) => have.clone(),
            (_, k) => k.clone(),
        };
    }
    match (have, know) {
        (Dom::Consts(c), Dom::NonNull) => {
            let nn: BTreeSet<String> = c.iter().filter(|x| *x != "NULL").cloned().collect();
            Dom::Consts(nn)
        }
        (Dom::Consts(c), Dom::Consts(k)) => Dom::Consts(c.intersection(k).cloned().collect()),
        (Dom::NonNull, Dom::Consts(k)) => {
            Dom::Consts(k.iter().filter(|x| *x != "NULL").cloned().collect())
        }
        (_, k) => k.clone(),
    }
}

/// The value is surely NULL.
fn is_null(v: &Val) -> bool {
    matches!(&v.dom, Dom::Consts(c) if c.len() == 1 && c.contains("NULL"))
}

/// The result of an arithmetic or comparison operator on INT64 ranges.
fn int_binary(op: BinaryOperator, l: &Dom, r: &Dom, le: &Expr, re: &Expr) -> Option<Dom> {
    let (l1, h1, n1) = l.as_int()?;
    let (l2, h2, n2) = r.as_int()?;
    let null = n1 || n2;
    let add = |a: Option<i128>, b: Option<i128>| match (a, b) {
        (Some(x), Some(y)) => Some(x + y),
        _ => None,
    };
    let lt = |a: Option<i128>, b: Option<i128>| match (a, b) {
        (Some(x), Some(y)) => x < y,
        _ => true,
    };
    let truth = |t: bool, f: bool| {
        let mut c = BTreeSet::new();
        if t {
            c.insert("TRUE".to_string());
        }
        if f {
            c.insert("FALSE".to_string());
        }
        if null {
            c.insert("NULL".to_string());
        }
        Dom::Consts(c)
    };
    // whether some x in [l1, h1] and y in [l2, h2] have x < y, x <= y, ...
    let some_lt = lt(l1, h2);
    let some_le = !lt(h2, l1) || l1.is_none() || h2.is_none();
    let some_gt = lt(l2, h1);
    let some_ge = !lt(h1, l2) || h1.is_none() || l2.is_none();
    let single = |a: Option<i128>, b: Option<i128>| a.is_some() && a == b;
    Some(match op {
        BinaryOperator::Plus => Dom::int(add(l1, l2), add(h1, h2), null),
        BinaryOperator::Minus => Dom::int(add(l1, h2.map(|v| -v)), add(h1, l2.map(|v| -v)), null),
        BinaryOperator::Multiply => {
            let (Some(a), Some(b), Some(c), Some(d)) = (l1, h1, l2, h2) else {
                // a constant factor keeps the sign of the range
                let k = match (l2, h2, l1, h1) {
                    (Some(c), Some(d), _, _) if c == d => Some((c, l1, h1)),
                    (_, _, Some(a), Some(b)) if a == b => Some((a, l2, h2)),
                    _ => None,
                }?;
                let (k, lo, hi) = k;
                let m = |v: Option<i128>| v.map(|x| x * k);
                return Some(if k >= 0 {
                    Dom::int(m(lo), m(hi), null)
                } else {
                    Dom::int(m(hi), m(lo), null)
                });
            };
            let p = [a * c, a * d, b * c, b * d];
            Dom::int(p.iter().min().copied(), p.iter().max().copied(), null)
        }
        BinaryOperator::Eq | BinaryOperator::NotEq => {
            let meet = some_le && some_ge;
            let differ = !(single(l1, h1) && single(l2, h2) && l1 == l2);
            // `x * k = n` with k not dividing n never holds
            let meet = meet && !indivisible(le, re) && !indivisible(re, le);
            if op == BinaryOperator::Eq {
                truth(meet, differ)
            } else {
                truth(differ, meet)
            }
        }
        BinaryOperator::Lt => truth(some_lt, some_ge),
        BinaryOperator::LtEq => truth(some_le, some_gt),
        BinaryOperator::Gt => truth(some_gt, some_le),
        BinaryOperator::GtEq => truth(some_ge, some_lt),
        _ => return None,
    })
}

/// `x * k` (or `k * x`) compared with an integer constant `n` that `k` does not divide.
fn indivisible(prod: &Expr, other: &Expr) -> bool {
    let int = |x: &Expr| match crate::interp::strip_nested(x) {
        Expr::Literal(Literal::Int(n)) => n.trim().parse::<i128>().ok(),
        _ => None,
    };
    let Some(n) = int(other) else { return false };
    let Expr::BinaryOp {
        left,
        op: BinaryOperator::Multiply,
        right,
    } = crate::interp::strip_nested(prod)
    else {
        return false;
    };
    let k = int(right).or_else(|| int(left));
    matches!(k, Some(k) if k != 0 && n % k != 0)
}

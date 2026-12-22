//! Row predicates with explicit three-valued semantics.
//!
//! A [`Predicate`] is evaluated against one [`Row`] and yields a [`Truth`]. Operands are all
//! evaluated (no short-circuit), so a type error is never masked by a decided sibling.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::ident::{quote, Column};
use crate::value::{EvalError, Row, Truth, Value};

/// An operand of a comparison: a column of the scoped relation or a literal.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "term", rename_all = "snake_case")]
pub enum Term {
    /// The value of a column in the current row.
    Column {
        /// The column.
        name: Column,
    },
    /// A literal value.
    Value {
        /// The literal.
        value: Value,
    },
    /// `left + right` or `left - right` over `INT64` operands. `NULL` when either side is
    /// `NULL`. An overflow is an evaluation error, as in BigQuery, which fails the query.
    Arith {
        /// The operator.
        op: ArithOp,
        /// The left operand.
        left: Box<Term>,
        /// The right operand.
        right: Box<Term>,
    },
}

/// An arithmetic operator of a [`Term`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArithOp {
    /// `+`.
    Add,
    /// `-`.
    Sub,
}

impl ArithOp {
    fn name(self) -> &'static str {
        match self {
            ArithOp::Add => "add",
            ArithOp::Sub => "sub",
        }
    }

    /// The SQL operator.
    pub fn symbol(self) -> &'static str {
        match self {
            ArithOp::Add => "+",
            ArithOp::Sub => "-",
        }
    }
}

/// `left + right`.
pub fn add(left: Term, right: Term) -> Term {
    Term::arith(ArithOp::Add, left, right)
}

/// `left - right`.
pub fn sub(left: Term, right: Term) -> Term {
    Term::arith(ArithOp::Sub, left, right)
}

/// A column reference term.
pub fn col(name: impl Into<Column>) -> Term {
    Term::Column { name: name.into() }
}

/// A literal term.
pub fn lit(value: impl Into<Value>) -> Term {
    Term::Value {
        value: value.into(),
    }
}

impl From<Value> for Term {
    fn from(value: Value) -> Self {
        Term::Value { value }
    }
}

impl Term {
    /// `left op right`.
    pub fn arith(op: ArithOp, left: Term, right: Term) -> Term {
        Term::Arith {
            op,
            left: Box::new(left),
            right: Box::new(right),
        }
    }

    /// The columns the term reads.
    pub fn columns(&self) -> BTreeSet<Column> {
        let mut out = BTreeSet::new();
        self.collect_columns(&mut out);
        out
    }

    pub(crate) fn collect_columns(&self, out: &mut BTreeSet<Column>) {
        match self {
            Term::Column { name } => {
                out.insert(name.clone());
            }
            Term::Value { .. } => {}
            Term::Arith { left, right, .. } => {
                left.collect_columns(out);
                right.collect_columns(out);
            }
        }
    }

    /// Rewrites every column the term reads.
    pub fn map_columns<E>(
        &self,
        f: &mut dyn FnMut(&Column) -> Result<Column, E>,
    ) -> Result<Term, E> {
        Ok(match self {
            Term::Column { name } => Term::Column { name: f(name)? },
            Term::Value { .. } => self.clone(),
            Term::Arith { op, left, right } => Term::Arith {
                op: *op,
                left: Box::new(left.map_columns(f)?),
                right: Box::new(right.map_columns(f)?),
            },
        })
    }

    fn eval(&self, row: &Row) -> Result<Value, EvalError> {
        match self {
            Term::Column { name } => row
                .get(name)
                .cloned()
                .ok_or_else(|| EvalError::MissingColumn(name.clone())),
            Term::Value { value } => Ok(value.clone()),
            Term::Arith { op, left, right } => {
                let (l, r) = (left.eval(row)?, right.eval(row)?);
                match (&l, &r) {
                    (Value::Null, Value::Null | Value::Int(_)) | (Value::Int(_), Value::Null) => {
                        Ok(Value::Null)
                    }
                    (Value::Int(a), Value::Int(b)) => match op {
                        ArithOp::Add => a.checked_add(*b),
                        ArithOp::Sub => a.checked_sub(*b),
                    }
                    .map(Value::Int)
                    .ok_or(EvalError::Overflow),
                    _ => Err(EvalError::TypeMismatch {
                        left: l.type_name(),
                        right: r.type_name(),
                    }),
                }
            }
        }
    }

    fn canonical(&self) -> String {
        match self {
            Term::Column { name } => format!("col({})", quote(name.as_str())),
            Term::Value { value } => format!("val({})", value.canonical()),
            Term::Arith { op, left, right } => {
                format!("{}({},{})", op.name(), left.canonical(), right.canonical())
            }
        }
    }
}

impl fmt::Display for Term {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Term::Column { name } => write_column(f, name),
            Term::Value { value } => write!(f, "{value}"),
            Term::Arith { op, left, right } => write!(f, "({left} {} {right})", op.symbol()),
        }
    }
}

pub(crate) fn write_column(f: &mut fmt::Formatter<'_>, name: &Column) -> fmt::Result {
    let s = name.as_str();
    let plain = !s.is_empty()
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !s.starts_with(|c: char| c.is_ascii_digit());
    if plain {
        f.write_str(s)
    } else {
        write!(f, "`{}`", s.replace('`', "\\`"))
    }
}

/// A comparison operator and its NULL behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CmpOp {
    /// `=`: `UNKNOWN` if either side is `NULL`.
    Eq,
    /// `<>`: `UNKNOWN` if either side is `NULL`.
    Ne,
    /// `<`: `UNKNOWN` if either side is `NULL`.
    Lt,
    /// `<=`: `UNKNOWN` if either side is `NULL`.
    Le,
    /// `>`: `UNKNOWN` if either side is `NULL`.
    Gt,
    /// `>=`: `UNKNOWN` if either side is `NULL`.
    Ge,
    /// `IS NOT DISTINCT FROM`: `NULL` equals `NULL`; never `UNKNOWN`.
    NotDistinct,
    /// `IS DISTINCT FROM`: `NULL` differs from non-`NULL`; never `UNKNOWN`.
    Distinct,
}

impl CmpOp {
    fn name(self) -> &'static str {
        match self {
            CmpOp::Eq => "eq",
            CmpOp::Ne => "ne",
            CmpOp::Lt => "lt",
            CmpOp::Le => "le",
            CmpOp::Gt => "gt",
            CmpOp::Ge => "ge",
            CmpOp::NotDistinct => "not_distinct",
            CmpOp::Distinct => "distinct",
        }
    }

    /// SQL operator spelling for this comparison.
    pub fn symbol(self) -> &'static str {
        match self {
            CmpOp::Eq => "=",
            CmpOp::Ne => "<>",
            CmpOp::Lt => "<",
            CmpOp::Le => "<=",
            CmpOp::Gt => ">",
            CmpOp::Ge => ">=",
            CmpOp::NotDistinct => "IS NOT DISTINCT FROM",
            CmpOp::Distinct => "IS DISTINCT FROM",
        }
    }
}

/// A boolean condition over one row.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Predicate {
    /// Always `TRUE`.
    True,
    /// Always `FALSE`.
    False,
    /// A comparison of two terms.
    Compare {
        /// The operator.
        cmp: CmpOp,
        /// The left operand.
        left: Term,
        /// The right operand.
        right: Term,
    },
    /// `term IS NULL`: never `UNKNOWN`.
    IsNull {
        /// The tested term.
        term: Term,
    },
    /// `term IN (values)`.
    ///
    /// `TRUE` if some non-NULL list value equals the term; otherwise `UNKNOWN` if the term is
    /// `NULL` or the list contains `NULL`; otherwise `FALSE`. An empty list is `FALSE`.
    In {
        /// The tested term.
        term: Term,
        /// The literal list.
        values: Vec<Value>,
    },
    /// Kleene negation: `NOT UNKNOWN` is `UNKNOWN`.
    Not {
        /// The negated predicate.
        operand: Box<Predicate>,
    },
    /// Kleene conjunction; the empty conjunction is `TRUE`.
    And {
        /// The conjuncts.
        operands: Vec<Predicate>,
    },
    /// Kleene disjunction; the empty disjunction is `FALSE`.
    Or {
        /// The disjuncts.
        operands: Vec<Predicate>,
    },
}

impl Predicate {
    /// The always-true predicate: the filter of an unscoped fact.
    pub fn always() -> Self {
        Predicate::True
    }

    /// A comparison.
    pub fn compare(cmp: CmpOp, left: impl Into<Term>, right: impl Into<Term>) -> Self {
        Predicate::Compare {
            cmp,
            left: left.into(),
            right: right.into(),
        }
    }

    /// `left = right`.
    pub fn eq(left: impl Into<Term>, right: impl Into<Term>) -> Self {
        Self::compare(CmpOp::Eq, left, right)
    }
    /// `left <> right`.
    pub fn ne(left: impl Into<Term>, right: impl Into<Term>) -> Self {
        Self::compare(CmpOp::Ne, left, right)
    }
    /// `left < right`.
    pub fn lt(left: impl Into<Term>, right: impl Into<Term>) -> Self {
        Self::compare(CmpOp::Lt, left, right)
    }
    /// `left <= right`.
    pub fn le(left: impl Into<Term>, right: impl Into<Term>) -> Self {
        Self::compare(CmpOp::Le, left, right)
    }
    /// `left > right`.
    pub fn gt(left: impl Into<Term>, right: impl Into<Term>) -> Self {
        Self::compare(CmpOp::Gt, left, right)
    }
    /// `left >= right`.
    pub fn ge(left: impl Into<Term>, right: impl Into<Term>) -> Self {
        Self::compare(CmpOp::Ge, left, right)
    }
    /// `left IS NOT DISTINCT FROM right`.
    pub fn not_distinct(left: impl Into<Term>, right: impl Into<Term>) -> Self {
        Self::compare(CmpOp::NotDistinct, left, right)
    }
    /// `left IS DISTINCT FROM right`.
    pub fn distinct(left: impl Into<Term>, right: impl Into<Term>) -> Self {
        Self::compare(CmpOp::Distinct, left, right)
    }
    /// `term IS NULL`.
    pub fn is_null(term: impl Into<Term>) -> Self {
        Predicate::IsNull { term: term.into() }
    }
    /// `term IS NOT NULL`.
    pub fn is_not_null(term: impl Into<Term>) -> Self {
        Self::is_null(term).negate()
    }
    /// `term IN (values)`.
    pub fn in_list<V: Into<Value>>(
        term: impl Into<Term>,
        values: impl IntoIterator<Item = V>,
    ) -> Self {
        Predicate::In {
            term: term.into(),
            values: values.into_iter().map(Into::into).collect(),
        }
    }
    /// `NOT self`.
    pub fn negate(self) -> Self {
        Predicate::Not {
            operand: Box::new(self),
        }
    }
    /// `self AND other`.
    pub fn and(self, other: Predicate) -> Self {
        Predicate::all([self, other])
    }
    /// `self OR other`.
    pub fn or(self, other: Predicate) -> Self {
        Predicate::any([self, other])
    }
    /// The conjunction of all operands.
    pub fn all(operands: impl IntoIterator<Item = Predicate>) -> Self {
        Predicate::And {
            operands: operands.into_iter().collect(),
        }
    }
    /// The disjunction of all operands.
    pub fn any(operands: impl IntoIterator<Item = Predicate>) -> Self {
        Predicate::Or {
            operands: operands.into_iter().collect(),
        }
    }

    /// Evaluates the predicate on one row under SQL three-valued logic.
    ///
    /// # Errors
    /// [`EvalError::MissingColumn`] for a column the row lacks and [`EvalError::TypeMismatch`]
    /// for a comparison of two non-NULL values of different types.
    pub fn evaluate(&self, row: &Row) -> Result<Truth, EvalError> {
        match self {
            Predicate::True => Ok(Truth::True),
            Predicate::False => Ok(Truth::False),
            Predicate::Compare { cmp, left, right } => {
                let (l, r) = (left.eval(row)?, right.eval(row)?);
                compare(*cmp, &l, &r)
            }
            Predicate::IsNull { term } => Ok(term.eval(row)?.is_null().into()),
            Predicate::In { term, values } => {
                let v = term.eval(row)?;
                let mut saw_null = v.is_null() && !values.is_empty();
                let mut matched = false;
                for candidate in values {
                    if v.is_null() {
                        break;
                    }
                    if candidate.is_null() {
                        saw_null = true;
                    } else if v.sql_cmp(candidate)?.is_eq() {
                        matched = true;
                    }
                }
                Ok(if matched {
                    Truth::True
                } else if saw_null {
                    Truth::Unknown
                } else {
                    Truth::False
                })
            }
            Predicate::Not { operand } => Ok(operand.evaluate(row)?.negate()),
            Predicate::And { operands } => {
                let mut acc = Truth::True;
                for op in operands {
                    acc = acc.and(op.evaluate(row)?);
                }
                Ok(acc)
            }
            Predicate::Or { operands } => {
                let mut acc = Truth::False;
                for op in operands {
                    acc = acc.or(op.evaluate(row)?);
                }
                Ok(acc)
            }
        }
    }

    /// The operands of nested `AND`s, as a set; `TRUE` adds none. Nothing is normalized.
    pub fn conjunct_set(&self) -> BTreeSet<Predicate> {
        match self {
            Predicate::True => BTreeSet::new(),
            Predicate::And { operands } => {
                operands.iter().flat_map(Predicate::conjunct_set).collect()
            }
            other => BTreeSet::from([other.clone()]),
        }
    }

    /// The columns the predicate mentions.
    pub fn columns(&self) -> BTreeSet<Column> {
        let mut out = BTreeSet::new();
        self.collect_columns(&mut out);
        out
    }

    fn collect_columns(&self, out: &mut BTreeSet<Column>) {
        let mut term = |t: &Term| t.collect_columns(out);
        match self {
            Predicate::True | Predicate::False => {}
            Predicate::Compare { left, right, .. } => {
                term(left);
                term(right);
            }
            Predicate::IsNull { term: t } | Predicate::In { term: t, .. } => term(t),
            Predicate::Not { operand } => operand.collect_columns(out),
            Predicate::And { operands } | Predicate::Or { operands } => {
                for op in operands {
                    op.collect_columns(out);
                }
            }
        }
    }

    /// True for the literal [`Predicate::True`] (after no simplification).
    pub fn is_always(&self) -> bool {
        matches!(self, Predicate::True)
    }

    /// The canonical form used for identity.
    ///
    /// Equivalence-preserving under Kleene logic: nested `AND`/`OR` flatten, `TRUE` (`FALSE`)
    /// operands of `AND` (`OR`) vanish, operands sort and deduplicate, `NOT NOT p` becomes `p`,
    /// `>`/`>=` become `<`/`<=` with swapped operands, symmetric comparisons order their
    /// operands, and `IN` lists sort and deduplicate. Nothing is folded across columns.
    pub fn normalized(&self) -> Predicate {
        match self {
            Predicate::True | Predicate::False | Predicate::IsNull { .. } => self.clone(),
            Predicate::Compare { cmp, left, right } => {
                let (mut cmp, mut l, mut r) = (*cmp, left.clone(), right.clone());
                match cmp {
                    CmpOp::Gt => {
                        cmp = CmpOp::Lt;
                        std::mem::swap(&mut l, &mut r);
                    }
                    CmpOp::Ge => {
                        cmp = CmpOp::Le;
                        std::mem::swap(&mut l, &mut r);
                    }
                    CmpOp::Eq | CmpOp::Ne | CmpOp::NotDistinct | CmpOp::Distinct
                        if l.canonical() > r.canonical() =>
                    {
                        std::mem::swap(&mut l, &mut r);
                    }
                    _ => {}
                }
                Predicate::Compare {
                    cmp,
                    left: l,
                    right: r,
                }
            }
            Predicate::In { term, values } => {
                let mut values = values.clone();
                values.sort_by_key(Value::canonical);
                values.dedup();
                Predicate::In {
                    term: term.clone(),
                    values,
                }
            }
            Predicate::Not { operand } => match operand.normalized() {
                Predicate::Not { operand } => *operand,
                Predicate::True => Predicate::False,
                Predicate::False => Predicate::True,
                other => Predicate::Not {
                    operand: Box::new(other),
                },
            },
            Predicate::And { operands } => normalize_junction(operands, true),
            Predicate::Or { operands } => normalize_junction(operands, false),
        }
    }

    pub(crate) fn canonical(&self) -> String {
        match self {
            Predicate::True => "true".to_owned(),
            Predicate::False => "false".to_owned(),
            Predicate::Compare { cmp, left, right } => {
                format!(
                    "cmp({},{},{})",
                    cmp.name(),
                    left.canonical(),
                    right.canonical()
                )
            }
            Predicate::IsNull { term } => format!("is_null({})", term.canonical()),
            Predicate::In { term, values } => {
                let list: Vec<String> = values.iter().map(Value::canonical).collect();
                format!("in({},[{}])", term.canonical(), list.join(","))
            }
            Predicate::Not { operand } => format!("not({})", operand.canonical()),
            Predicate::And { operands } => {
                let list: Vec<String> = operands.iter().map(Predicate::canonical).collect();
                format!("and({})", list.join(","))
            }
            Predicate::Or { operands } => {
                let list: Vec<String> = operands.iter().map(Predicate::canonical).collect();
                format!("or({})", list.join(","))
            }
        }
    }

    fn fmt_prec(&self, f: &mut fmt::Formatter<'_>, top: bool) -> fmt::Result {
        match self {
            Predicate::True => f.write_str("TRUE"),
            Predicate::False => f.write_str("FALSE"),
            Predicate::Compare { cmp, left, right } => {
                write!(f, "{left} {} {right}", cmp.symbol())
            }
            Predicate::IsNull { term } => write!(f, "{term} IS NULL"),
            Predicate::In { term, values } => {
                write!(f, "{term} IN (")?;
                for (i, v) in values.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{v}")?;
                }
                f.write_str(")")
            }
            Predicate::Not { operand } => match &**operand {
                Predicate::IsNull { term } => write!(f, "{term} IS NOT NULL"),
                inner => {
                    f.write_str("NOT ")?;
                    inner.fmt_prec(f, false)
                }
            },
            Predicate::And { operands } | Predicate::Or { operands } => {
                let (word, empty) = if matches!(self, Predicate::And { .. }) {
                    (" AND ", "TRUE")
                } else {
                    (" OR ", "FALSE")
                };
                if operands.is_empty() {
                    return f.write_str(empty);
                }
                if operands.len() == 1 {
                    return operands[0].fmt_prec(f, top);
                }
                if !top {
                    f.write_str("(")?;
                }
                for (i, op) in operands.iter().enumerate() {
                    if i > 0 {
                        f.write_str(word)?;
                    }
                    op.fmt_prec(f, false)?;
                }
                if !top {
                    f.write_str(")")?;
                }
                Ok(())
            }
        }
    }
}

/// Dialect/policy hook for rendering a [`Predicate`] into SQL text.
pub trait PredicateSqlFormat {
    /// Error returned when a column, value, or empty `IN` list cannot be rendered.
    type Error;

    /// Render a column reference.
    fn column(&self, name: &Column) -> Result<String, Self::Error>;

    /// Render a literal value.
    fn value(&self, value: &Value) -> Result<String, Self::Error>;

    /// Render an empty `IN ()` list. Defaults to `"FALSE"` (matching three-valued semantics).
    fn empty_in(&self, _term: &Term) -> Result<String, Self::Error> {
        Ok("FALSE".to_owned())
    }

    /// Whether atomic predicates (`a = b`, `a IS NULL`, `a IN (...)`, `NOT x`) are wrapped in
    /// outer parentheses. Defaults to `true`.
    fn parenthesize_atoms(&self) -> bool {
        true
    }

    /// Whether a single-operand `AND`/`OR` renders its child without adding extra parentheses.
    fn unwrap_single_junction(&self) -> bool {
        false
    }
}

impl Predicate {
    /// Render this predicate as SQL using the caller's dialect/escaping policy.
    pub fn render_sql<F: PredicateSqlFormat>(&self, fmt: &F) -> Result<String, F::Error> {
        fn render_term<F: PredicateSqlFormat>(t: &Term, fmt: &F) -> Result<String, F::Error> {
            match t {
                Term::Column { name } => fmt.column(name),
                Term::Value { value } => fmt.value(value),
                Term::Arith { op, left, right } => Ok(format!(
                    "({} {} {})",
                    render_term(left, fmt)?,
                    op.symbol(),
                    render_term(right, fmt)?
                )),
            }
        }
        let wrap = |s: String| {
            if fmt.parenthesize_atoms() {
                format!("({s})")
            } else {
                s
            }
        };
        Ok(match self {
            Predicate::True => "TRUE".to_owned(),
            Predicate::False => "FALSE".to_owned(),
            Predicate::Compare { cmp, left, right } => wrap(format!(
                "{} {} {}",
                render_term(left, fmt)?,
                cmp.symbol(),
                render_term(right, fmt)?
            )),
            Predicate::IsNull { term } => wrap(format!("{} IS NULL", render_term(term, fmt)?)),
            Predicate::In { term, values } => {
                if values.is_empty() {
                    fmt.empty_in(term)?
                } else {
                    let list: Result<Vec<String>, F::Error> =
                        values.iter().map(|v| fmt.value(v)).collect();
                    wrap(format!(
                        "{} IN ({})",
                        render_term(term, fmt)?,
                        list?.join(", ")
                    ))
                }
            }
            Predicate::Not { operand } => {
                if fmt.parenthesize_atoms() {
                    format!("(NOT {})", operand.render_sql(fmt)?)
                } else {
                    format!("NOT ({})", operand.render_sql(fmt)?)
                }
            }
            Predicate::And { operands } => render_junction(operands, "AND", "TRUE", fmt)?,
            Predicate::Or { operands } => render_junction(operands, "OR", "FALSE", fmt)?,
        })
    }
}

fn render_junction<F: PredicateSqlFormat>(
    operands: &[Predicate],
    word: &str,
    empty: &str,
    fmt: &F,
) -> Result<String, F::Error> {
    match operands {
        [] => Ok(empty.to_owned()),
        [only] if fmt.unwrap_single_junction() => only.render_sql(fmt),
        many => {
            let parts: Result<Vec<String>, F::Error> =
                many.iter().map(|o| o.render_sql(fmt)).collect();
            Ok(format!("({})", parts?.join(&format!(" {word} "))))
        }
    }
}

/// Human-readable, SQL-like text for diagnostics. It is **not** guaranteed to be valid SQL;
/// SQL generation belongs to the layers that own a dialect.
impl fmt::Display for Predicate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.fmt_prec(f, true)
    }
}

fn normalize_junction(operands: &[Predicate], conjunction: bool) -> Predicate {
    let identity = if conjunction {
        Predicate::True
    } else {
        Predicate::False
    };
    let mut flat: Vec<Predicate> = Vec::new();
    let mut stack: Vec<Predicate> = operands.iter().rev().map(Predicate::normalized).collect();
    while let Some(next) = stack.pop() {
        match next {
            Predicate::And { operands } if conjunction => {
                stack.extend(operands.into_iter().rev());
            }
            Predicate::Or { operands } if !conjunction => {
                stack.extend(operands.into_iter().rev());
            }
            other if other == identity => {}
            other => flat.push(other),
        }
    }
    flat.sort_by_key(Predicate::canonical);
    flat.dedup();
    match flat.len() {
        0 => identity,
        1 => flat.remove(0),
        _ if conjunction => Predicate::And { operands: flat },
        _ => Predicate::Or { operands: flat },
    }
}

fn compare(cmp: CmpOp, l: &Value, r: &Value) -> Result<Truth, EvalError> {
    match cmp {
        CmpOp::NotDistinct | CmpOp::Distinct => {
            let same = match (l.is_null(), r.is_null()) {
                (true, true) => true,
                (true, false) | (false, true) => false,
                (false, false) => l.sql_cmp(r)?.is_eq(),
            };
            Ok((same == (cmp == CmpOp::NotDistinct)).into())
        }
        _ if l.is_null() || r.is_null() => Ok(Truth::Unknown),
        _ => {
            let ord = l.sql_cmp(r)?;
            Ok(match cmp {
                CmpOp::Eq => ord.is_eq(),
                CmpOp::Ne => ord.is_ne(),
                CmpOp::Lt => ord.is_lt(),
                CmpOp::Le => ord.is_le(),
                CmpOp::Gt => ord.is_gt(),
                CmpOp::Ge => ord.is_ge(),
                CmpOp::NotDistinct | CmpOp::Distinct => unreachable!("handled above"),
            }
            .into())
        }
    }
}

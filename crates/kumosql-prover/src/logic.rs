//! A small decision procedure for SQL predicates under three-valued logic.
//!
//! A predicate `P` is encoded as two ordinary formulas, `T(P)` ("P is TRUE") and `F(P)`
//! ("P is FALSE"); `P` is NULL where neither holds. Value expressions become guarded cases
//! (`COALESCE`, `CASE` and `IF` split into one case per branch), each either NULL or a linear term
//! `x + c`. Atoms are
//!
//! * `x IS NULL` for a column or other opaque term;
//! * `a < b`, `a <= b`, `a = b` between linear terms and constants (numbers,
//!   booleans, dates);
//! * pair-local comparisons when coercion or collation may change the ordering.
//!   These preserve NULL guards and negation but do not imply transitivity across pairs;
//! * `a = b` being NULL although neither term is: two terms of unknown type may be STRUCTs,
//!   and "if all non-NULL field values are equal, the comparison returns NULL" (BigQuery,
//!   comparison operators). A term of known type is not a STRUCT;
//! * a boolean term being TRUE;
//! * opaque predicates (`LIKE`, subqueries, calls the procedure does not read), TRUE or FALSE
//!   but never both.
//!
//! Satisfiability is decided by a DPLL search over the atoms with a theory check at every node:
//! difference constraints over the rationals (Floyd–Warshall with strictness, integer tightening
//! for declared INT64 and DATE columns and for booleans; a term compared with DATE literals may
//! be a DATETIME, to which DATE coerces) plus disequalities, which over a dense order fail only when the
//! constraints force equality. Rationals relax the real domains, so an
//! UNSAT answer is a proof; a SAT answer is only a candidate counterexample and is reported with
//! its model, never as a refutation by itself.
//!
//! Arithmetic offsets require an exact column and an exact literal. FLOAT64 literals
//! retain their spelling because implicit coercion depends on the other operand.

use std::collections::{HashMap, HashSet};

use kumosql_sql::ast::*;
use kumosql_sql::printer::expr_to_sql;
use rust_decimal::Decimal;

use crate::value::Value;

/// What the procedure may assume about the terms of a predicate (keys are the terms' SQL).
#[derive(Debug, Clone, Default)]
pub struct PredicateFacts {
    /// Terms that are never NULL.
    pub not_null: HashSet<String>,
    /// Terms holding whole numbers (INT64).
    pub integer: HashSet<String>,
    /// Terms of an exact numeric type (INT64, NUMERIC, BIGNUMERIC), eligible for exact offsets.
    pub exact: HashSet<String>,
    /// Declared BigQuery types (`INT64`, `STRING`, ...) of terms, where known. Only the proofs
    /// of select-list values read them (see `row_conditions`): the solver itself does not.
    pub types: std::collections::HashMap<String, String>,
    /// Scoped row conditions of the tables the terms come from (see [`RowAxiom`]).
    pub row_axioms: Vec<RowAxiom>,
    /// Row conditions that were left out and why (an alias an outer join may null-extend, a
    /// condition outside the supported fragment). Diagnostics, never premises.
    pub inapplicable: Vec<String>,
}

impl PredicateFacts {
    /// The same facts without the row conditions: what a proof may use with no premise beyond
    /// the declared types and `NOT NULL` columns.
    pub fn without_row_axioms(&self) -> PredicateFacts {
        PredicateFacts {
            row_axioms: Vec::new(),
            inapplicable: Vec::new(),
            ..self.clone()
        }
    }
}

/// A premise about every row of one table alias: **in every row where `scope` is TRUE,
/// `predicate` is TRUE** (or, with `unknown_permitted`, is not FALSE: a `CHECK` constraint or a
/// Dataform `rowConditions` assertion, which accept UNKNOWN).
///
/// Columns are the alias's, written as the queries write them (`o.status`). The solver reads the
/// premise as the implication `T(scope) => T(predicate)` over the terms of one row, so it applies
/// only to rows a proof can show are in scope: a premise about `status = 'paid'` says nothing
/// about a row whose status is unconstrained.
///
/// `present_when` guards a table an outer join may null-extend: a null-extended row has every
/// column NULL and satisfies no table premise, so the premise is read only for rows where this
/// predicate (a column the table declares NOT NULL is not NULL) shows the row is a real one.
#[derive(Debug, Clone, PartialEq)]
pub struct RowAxiom {
    /// The premise as it is reported when a proof uses it. `None` marks a structural fact (the
    /// rows reaching a select list satisfy its WHERE clause) that is not an assumption.
    pub label: Option<String>,
    /// The rows the premise is about; `None` is every row.
    pub scope: Option<Expr>,
    /// What each in-scope row satisfies.
    pub predicate: Expr,
    /// `true`: UNKNOWN is allowed (only FALSE is forbidden).
    pub unknown_permitted: bool,
    /// For a possibly null-extended alias: the premise holds only where this is TRUE.
    pub present_when: Option<Expr>,
}

/// A candidate assignment of the terms of a predicate.
#[derive(Debug, Clone, PartialEq)]
pub struct Witness {
    /// Term SQL -> its value (`Value::Null` for NULL).
    pub values: Vec<(String, Value)>,
}

/// The outcome of a question to the procedure.
#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// The property holds on every row.
    Holds,
    /// The relaxed search found a candidate row breaking it (check it before relying on it).
    Fails(Option<Witness>),
    /// No answer: budget exhausted or a construct outside the procedure.
    Unknown(String),
}

impl Decision {
    pub fn holds(&self) -> bool {
        matches!(self, Decision::Holds)
    }
}

/// `T(a) <=> T(b)`: the two predicates keep the same rows in `WHERE`, `ON`, `HAVING`,
/// `QUALIFY`, `CASE WHEN` and `COUNTIF`.
pub fn filter_equivalent(a: &Expr, b: &Expr, facts: &PredicateFacts) -> Decision {
    let mut s = Solver::new(facts);
    let (ta, _) = s.pred(a);
    let (tb, _) = s.pred(b);
    let goal = iff(ta, tb);
    s.valid(goal)
}

/// `T(a) <=> T(b)` and `F(a) <=> F(b)`: the predicates are equal as three-valued values.
pub fn equivalent_3vl(a: &Expr, b: &Expr, facts: &PredicateFacts) -> Decision {
    let mut s = Solver::new(facts);
    let (ta, fa) = s.pred(a);
    let (tb, fb) = s.pred(b);
    let goal = and(vec![iff(ta, tb), iff(fa, fb)]);
    s.valid(goal)
}

/// The two expressions are the same SQL **value** in every row: both NULL, or both non-NULL and
/// equal. Predicate-shaped expressions are compared as three-valued values
/// ([`equivalent_3vl`]). `COALESCE`, `CASE` and `IF` are read as in the rest of this module;
/// anything else is an opaque term identified by its SQL text, so two calls only agree when they
/// are written alike. Errors are not modeled here: callers that must keep error behavior
/// restrict the expressions first (see `row_conditions`).
pub fn value_equivalent(a: &Expr, b: &Expr, facts: &PredicateFacts) -> Decision {
    if is_predicate_shaped(a) || is_predicate_shaped(b) {
        return equivalent_3vl(a, b, facts);
    }
    let mut s = Solver::new(facts);
    let va = s.val(a);
    let vb = s.val(b);
    let na = Solver::null_of(&va);
    let nb = Solver::null_of(&vb);
    let (equal, _) = s.compare(&va, BinaryOperator::Eq, &vb);
    let goal = and(vec![iff(na.clone(), nb), or(vec![na, equal])]);
    s.valid(goal)
}

/// `T(a) => T(b)`: every row `a` keeps, `b` keeps.
pub fn implies(a: &Expr, b: &Expr, facts: &PredicateFacts) -> Decision {
    let mut s = Solver::new(facts);
    let (ta, _) = s.pred(a);
    let (tb, _) = s.pred(b);
    s.valid(or(vec![not(ta), tb]))
}

/// `NOT T(a)`: no row makes `a` TRUE (`UNSAT(a)`).
pub fn never_true(a: &Expr, facts: &PredicateFacts) -> Decision {
    let mut s = Solver::new(facts);
    let (ta, _) = s.pred(a);
    s.valid(not(ta))
}

/// No row makes both `a` and `b` TRUE.
pub fn disjoint(a: &Expr, b: &Expr, facts: &PredicateFacts) -> Decision {
    let both = Expr::binary(a.clone(), BinaryOperator::And, b.clone());
    never_true(&both, facts)
}

/// Parse two predicates and ask [`filter_equivalent`].
pub fn filter_equivalent_sql(a: &str, b: &str, facts: &PredicateFacts) -> Decision {
    let (a, b) = match crate::sqlx::Input::pair(a, b) {
        Ok(pair) if !pair.0.interpolated() => pair,
        Ok(_) => return Decision::Unknown(crate::sqlx::DYNAMIC.into()),
        Err(reason) => return Decision::Unknown(reason),
    };
    match (
        kumosql_sql::parse_expr(&a.sql),
        kumosql_sql::parse_expr(&b.sql),
    ) {
        (Ok(x), Ok(y)) => filter_equivalent(&x, &y, facts),
        _ => Decision::Unknown("a predicate does not parse".into()),
    }
}

// ------------------------------------------------------------------ formulas

#[derive(Debug, Clone, PartialEq)]
enum F {
    True,
    False,
    Lit(usize, bool),
    And(Vec<F>),
    Or(Vec<F>),
}

fn and(items: Vec<F>) -> F {
    let mut out = Vec::new();
    for item in items {
        match item {
            F::True => {}
            F::False => return F::False,
            F::And(inner) => out.extend(inner),
            other => out.push(other),
        }
    }
    match out.len() {
        0 => F::True,
        1 => out.pop().expect("one"),
        _ => F::And(out),
    }
}

fn or(items: Vec<F>) -> F {
    let mut out = Vec::new();
    for item in items {
        match item {
            F::False => {}
            F::True => return F::True,
            F::Or(inner) => out.extend(inner),
            other => out.push(other),
        }
    }
    match out.len() {
        0 => F::False,
        1 => out.pop().expect("one"),
        _ => F::Or(out),
    }
}

fn not(f: F) -> F {
    match f {
        F::True => F::False,
        F::False => F::True,
        F::Lit(a, p) => F::Lit(a, !p),
        F::And(items) => or(items.into_iter().map(not).collect()),
        F::Or(items) => and(items.into_iter().map(not).collect()),
    }
}

fn iff(a: F, b: F) -> F {
    or(vec![
        and(vec![a.clone(), b.clone()]),
        and(vec![not(a), not(b)]),
    ])
}

fn eval(f: &F, assign: &[Option<bool>]) -> Option<bool> {
    match f {
        F::True => Some(true),
        F::False => Some(false),
        F::Lit(a, p) => assign[*a].map(|v| v == *p),
        F::And(items) => {
            let mut all = true;
            for i in items {
                match eval(i, assign) {
                    Some(false) => return Some(false),
                    None => all = false,
                    Some(true) => {}
                }
            }
            all.then_some(true)
        }
        F::Or(items) => {
            let mut none = true;
            for i in items {
                match eval(i, assign) {
                    Some(true) => return Some(true),
                    None => none = false,
                    Some(false) => {}
                }
            }
            none.then_some(false)
        }
    }
}

fn first_open(f: &F, assign: &[Option<bool>]) -> Option<usize> {
    match f {
        F::True | F::False => None,
        F::Lit(a, _) => assign[*a].is_none().then_some(*a),
        F::And(items) | F::Or(items) => {
            for i in items {
                if eval(i, assign).is_none() {
                    if let Some(a) = first_open(i, assign) {
                        return Some(a);
                    }
                }
            }
            None
        }
    }
}

// ------------------------------------------------------------------ atoms

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Sort {
    Unknown,
    Num,
    Str,
    Bool,
    Date,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Copy)]
enum NumericKind {
    Int,
    Numeric,
    BigNumeric,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Konst {
    Num(Decimal, NumericKind),
    Float(String),
    Str(String),
    Bool(bool),
    Date(i64),
}

impl Konst {
    fn sort(&self) -> Sort {
        match self {
            Konst::Num(..) | Konst::Float(_) => Sort::Num,
            Konst::Str(_) => Sort::Str,
            Konst::Bool(_) => Sort::Bool,
            Konst::Date(_) => Sort::Date,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Lin {
    // Keep the offset kind even at zero: x and x + NUMERIC '0' can
    // cause different coercions of a neighboring floating-point literal.
    Var(usize, Decimal, NumericKind),
    Const(Konst),
}

impl Lin {
    fn term(id: usize) -> Self {
        Self::Var(id, Decimal::ZERO, NumericKind::Int)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Op {
    Lt,
    Le,
    Eq,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Atom {
    Null(usize),
    EnumLabel(usize, String),
    Cmp(Lin, Op, Lin),
    PairLe(Lin, Lin),
    /// `a = b` is NULL for two non-NULL terms (STRUCTs with NULL fields); smaller id first.
    NullEq(usize, usize),
    Unordered(usize),
    BoolTrue(usize),
    Opaque(String, bool),
}

struct Term {
    key: String,
    sort: Sort,
    integer: bool,
}

/// A value: guarded cases, `None` standing for NULL. The guards are exclusive and exhaustive.
type Val = Vec<(F, Option<Lin>)>;

const MAX_CASES: usize = 24;
/// The most row premises one question reads.
const MAX_ROW_AXIOMS: usize = 16;
const MAX_NODES: usize = 200_000;

struct Solver<'f> {
    facts: &'f PredicateFacts,
    atoms: Vec<Atom>,
    index: HashMap<Atom, usize>,
    terms: Vec<Term>,
    term_index: HashMap<String, usize>,
    axioms: Vec<F>,
    problem: Option<String>,
}

impl<'f> Solver<'f> {
    fn new(facts: &'f PredicateFacts) -> Self {
        Solver {
            facts,
            atoms: Vec::new(),
            index: HashMap::new(),
            terms: Vec::new(),
            term_index: HashMap::new(),
            axioms: Vec::new(),
            problem: None,
        }
    }

    fn atom(&mut self, atom: Atom) -> F {
        let id = match self.index.get(&atom) {
            Some(id) => *id,
            None => {
                let id = self.atoms.len();
                self.atoms.push(atom.clone());
                self.index.insert(atom, id);
                id
            }
        };
        F::Lit(id, true)
    }

    fn term(&mut self, key: String) -> usize {
        if let Some(id) = self.term_index.get(&key) {
            return *id;
        }
        let id = self.terms.len();
        let integer = self.facts.integer.contains(&key);
        self.terms.push(Term {
            key: key.clone(),
            sort: if integer { Sort::Num } else { Sort::Unknown },
            integer,
        });
        self.term_index.insert(key.clone(), id);
        if self.facts.not_null.contains(&key) {
            let null = self.atom(Atom::Null(id));
            self.axioms.push(not(null));
        }
        id
    }

    fn set_sort(&mut self, lin: &Lin, sort: Sort) {
        if let Lin::Var(t, ..) = lin {
            let term = &mut self.terms[*t];
            if term.sort == Sort::Unknown {
                term.sort = sort;
            } else if term.sort != sort {
                self.problem = Some(format!("{} is compared with values of two types", term.key));
            }
        }
    }

    fn lin_sort(&self, lin: &Lin) -> Sort {
        match lin {
            Lin::Var(t, ..) => self.terms[*t].sort,
            Lin::Const(k) => k.sort(),
        }
    }

    // ------------------------------------------------------------ encoding

    fn opaque_val(&mut self, e: &Expr) -> Val {
        let key = expr_to_sql(e);
        let t = self.term(key);
        let null = self.atom(Atom::Null(t));
        vec![(not(null.clone()), Some(Lin::term(t))), (null, None)]
    }

    // Splitting a scalar conditional uses the raw branch values. Keep the
    // entire term opaque if that would bypass a possible implicit cast.
    fn can_split<'b>(&self, results: impl Iterator<Item = &'b Expr> + Clone) -> bool {
        crate::util::unchanged_branches(results, |e| self.facts.integer.contains(&expr_to_sql(e)))
    }

    fn val(&mut self, e: &Expr) -> Val {
        match e.unnested() {
            Expr::Literal(Literal::Null) => vec![(F::True, None)],
            Expr::Literal(_)
            | Expr::UnaryOp {
                op: UnaryOperator::Minus,
                ..
            } if crate::util::is_non_null_literal(e) => {
                let value = konst_of(e)
                    .map(Lin::Const)
                    .unwrap_or_else(|| Lin::term(self.term(expr_to_sql(e))));
                vec![(F::True, Some(value))]
            }
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Parameter(_) => {
                self.opaque_val(e)
            }
            Expr::BinaryOp {
                left,
                op: op @ (BinaryOperator::Plus | BinaryOperator::Minus),
                right,
            } => {
                let (var, literal) = match (konst_of(right), konst_of(left)) {
                    (Some(c), _) => (left, c),
                    (_, Some(c)) if *op == BinaryOperator::Plus => (right, c),
                    _ => return self.opaque_val(e),
                };
                if !matches!(
                    var.unnested(),
                    Expr::Identifier(_) | Expr::CompoundIdentifier(_)
                ) {
                    return self.opaque_val(e);
                }
                let id = self.term(expr_to_sql(var));
                let value = match literal {
                    Konst::Num(c, kind) if self.exact(id) => {
                        let offset = if *op == BinaryOperator::Plus { c } else { -c };
                        Lin::Var(id, offset, kind)
                    }
                    Konst::Float(_) | Konst::Num(..) => {
                        // Rounded result, but a non-NULL literal still preserves the input NULL guard.
                        Lin::term(self.term(expr_to_sql(e)))
                    }
                    _ => return self.opaque_val(e),
                };
                let null = self.atom(Atom::Null(id));
                vec![(not(null.clone()), Some(value)), (null, None)]
            }
            Expr::Function(f) if f.over.is_none() && !f.distinct => {
                let name = f.upper_name();
                let args: Option<Vec<&Expr>> = f
                    .args
                    .iter()
                    .map(|a| match a {
                        FunctionArg::Expr(x) => Some(x),
                        _ => None,
                    })
                    .collect();
                match (name.as_str(), args) {
                    ("COALESCE" | "IFNULL", Some(args))
                        if !args.is_empty() && self.can_split(args.iter().copied()) =>
                    {
                        let mut out: Val = Vec::new();
                        let mut pending = F::True;
                        for (i, a) in args.iter().enumerate() {
                            let v = self.val(a);
                            let last = i + 1 == args.len();
                            let mut next_null = Vec::new();
                            for (g, lin) in v {
                                let guard = and(vec![pending.clone(), g]);
                                match lin {
                                    Some(l) => out.push((guard, Some(l))),
                                    None if last => out.push((guard, None)),
                                    None => next_null.push(guard),
                                }
                            }
                            pending = or(next_null);
                            if pending == F::False {
                                break;
                            }
                        }
                        self.capped(out, e)
                    }
                    ("IF", Some(args))
                        if args.len() == 3 && self.can_split(args[1..].iter().copied()) =>
                    {
                        let (t, _) = self.pred(args[0]);
                        let a = self.val(args[1]);
                        let b = self.val(args[2]);
                        let mut out = Vec::new();
                        for (g, l) in a {
                            out.push((and(vec![t.clone(), g]), l));
                        }
                        for (g, l) in b {
                            out.push((and(vec![not(t.clone()), g]), l));
                        }
                        self.capped(out, e)
                    }
                    _ => self.opaque_val(e),
                }
            }
            Expr::Case {
                operand: None,
                branches,
                else_result,
            } => {
                let mut out = Vec::new();
                if !self.can_split(
                    branches
                        .iter()
                        .map(|b| &b.result)
                        .chain(else_result.as_deref()),
                ) {
                    return self.opaque_val(e);
                }
                let mut earlier = F::True;
                for b in branches {
                    let (t, _) = self.pred(&b.condition);
                    let here = and(vec![earlier.clone(), t.clone()]);
                    for (g, l) in self.val(&b.result) {
                        out.push((and(vec![here.clone(), g]), l));
                    }
                    earlier = and(vec![earlier, not(t)]);
                }
                match else_result {
                    Some(x) => {
                        for (g, l) in self.val(x) {
                            out.push((and(vec![earlier.clone(), g]), l));
                        }
                    }
                    None => out.push((earlier, None)),
                }
                self.capped(out, e)
            }
            _ => self.opaque_val(e),
        }
    }

    fn capped(&mut self, cases: Val, e: &Expr) -> Val {
        let cases: Val = cases.into_iter().filter(|(g, _)| *g != F::False).collect();
        if cases.len() > MAX_CASES {
            self.opaque_val(e)
        } else {
            cases
        }
    }

    fn null_of(v: &Val) -> F {
        or(v.iter()
            .filter(|(_, l)| l.is_none())
            .map(|(g, _)| g.clone())
            .collect())
    }

    fn exact(&self, id: usize) -> bool {
        let term = &self.terms[id];
        term.integer || self.facts.exact.contains(&term.key)
    }

    // Only non-NULL, potentially floating terms can supply a NaN. Keep
    // the branch guard so a NULL or an unselected CASE arm cannot match.
    fn nan_of(&mut self, v: &Val) -> F {
        let mut cases = Vec::new();
        for (guard, value) in v {
            if let Some(Lin::Var(id, ..)) = value {
                if !self.exact(*id) {
                    cases.push(and(vec![guard.clone(), self.atom(Atom::Unordered(*id))]));
                }
            }
        }
        or(cases)
    }

    /// `(c, n)`: for non-NULL operands the comparison is NULL where `n` holds, and otherwise TRUE
    /// exactly where `c` holds.
    fn comparison(&mut self, a: &Lin, op: Op, b: &Lin) -> (F, F) {
        let cmp = self.ordered(a, op, b);
        // Only equality is defined on STRUCTs, and only plain terms can hold them.
        let null = match (op, a, b) {
            (Op::Eq, Lin::Var(i, ..), Lin::Var(j, ..))
                if !matches!(cmp, F::True | F::False)
                    && !self.not_struct(*i)
                    && !self.not_struct(*j) =>
            {
                self.atom(Atom::NullEq(*i.min(j), *i.max(j)))
            }
            _ => F::False,
        };
        (cmp, null)
    }

    fn ordered(&mut self, a: &Lin, op: Op, b: &Lin) -> F {
        // Distinct lowercase ASCII words remain distinct under both binary and
        // und:ci equality. This gives row-condition enums no ordering facts.
        if op == Op::Eq && !self.facts.row_axioms.is_empty() {
            if let (Lin::Var(id, ..), Lin::Const(Konst::Str(word)))
            | (Lin::Const(Konst::Str(word)), Lin::Var(id, ..)) = (a, b)
            {
                if enum_word(word) {
                    return self.atom(Atom::EnumLabel(*id, word.clone()));
                }
            }
        }
        // Inferred sorts do not establish a common order. Only share bounds
        // across pairs if the operands survive comparison coercion unchanged.
        let linear = match (a, b) {
            (Lin::Var(i, ..), Lin::Var(j, ..)) => self.exact(*i) && self.exact(*j),
            (Lin::Const(x), Lin::Const(y)) => match compare_consts(x, op, y) {
                Some(true) => return F::True,
                Some(false) => return F::False,
                None => false,
            },
            (Lin::Var(i, ..), Lin::Const(k)) | (Lin::Const(k), Lin::Var(i, ..)) => match k {
                Konst::Bool(_) | Konst::Date(_) => true,
                Konst::Num(_, _) if self.exact(*i) => true,
                // Integer thresholds in this range are identical even for
                // FLOAT64. NaN makes all three primitive comparisons false.
                Konst::Num(d, NumericKind::Int) if d.abs() <= Decimal::from(1_i64 << 53) => {
                    let nan = self.atom(Atom::Unordered(*i));
                    let cmp = self.atom(Atom::Cmp(a.clone(), op, b.clone()));
                    return and(vec![not(nan), cmp]);
                }
                _ => false,
            },
        };
        if linear {
            return self.atom(Atom::Cmp(a.clone(), op, b.clone()));
        }

        // Two independent bits encode less, greater, equal (both set),
        // or unordered (neither). No relation to a different pair follows.
        let le = self.atom(Atom::PairLe(a.clone(), b.clone()));
        let ge = self.atom(Atom::PairLe(b.clone(), a.clone()));
        match op {
            Op::Eq => and(vec![le, ge]),
            Op::Lt => and(vec![le, not(ge)]),
            Op::Le => le,
        }
    }

    fn compare(&mut self, a: &Val, op: BinaryOperator, b: &Val) -> (F, F) {
        let mut t = Vec::new();
        let mut f = Vec::new();
        for (ga, la) in a {
            for (gb, lb) in b {
                let (Some(la), Some(lb)) = (la, lb) else {
                    continue;
                };
                let (sa, sb) = (self.lin_sort(la), self.lin_sort(lb));
                let sort = match (sa, sb) {
                    (Sort::Unknown, s) | (s, Sort::Unknown) => s,
                    (x, y) if x == y => x,
                    _ => {
                        self.problem = Some("a comparison of two different types".into());
                        Sort::Unknown
                    }
                };
                if sort != Sort::Unknown {
                    self.set_sort(la, sort);
                    self.set_sort(lb, sort);
                }
                let (cmp, null) = match op {
                    BinaryOperator::Eq => self.comparison(la, Op::Eq, lb),
                    BinaryOperator::NotEq => {
                        let (eq, null) = self.comparison(la, Op::Eq, lb);
                        (not(eq), null)
                    }
                    BinaryOperator::Lt => self.comparison(la, Op::Lt, lb),
                    BinaryOperator::LtEq => self.comparison(la, Op::Le, lb),
                    BinaryOperator::Gt => self.comparison(lb, Op::Lt, la),
                    _ => self.comparison(lb, Op::Le, la),
                };
                let guard = and(vec![ga.clone(), gb.clone(), not(null)]);
                t.push(and(vec![guard.clone(), cmp.clone()]));
                f.push(and(vec![guard, not(cmp)]));
            }
        }
        (or(t), or(f))
    }

    fn opaque_pred(&mut self, e: &Expr, two_valued: bool) -> (F, F) {
        let key = expr_to_sql(e);
        let t = self.atom(Atom::Opaque(key.clone(), true));
        if two_valued {
            return (t.clone(), not(t));
        }
        let f = self.atom(Atom::Opaque(key, false));
        self.axioms.push(not(and(vec![t.clone(), f.clone()])));
        (t, f)
    }

    /// `(T(e), F(e))`.
    fn pred(&mut self, e: &Expr) -> (F, F) {
        match e.unnested() {
            Expr::Literal(Literal::Bool(true)) => (F::True, F::False),
            Expr::Literal(Literal::Bool(false)) => (F::False, F::True),
            Expr::Literal(Literal::Null) => (F::False, F::False),
            Expr::BinaryOp {
                left,
                op: BinaryOperator::And,
                right,
            } => {
                let (lt, lf) = self.pred(left);
                let (rt, rf) = self.pred(right);
                (and(vec![lt, rt]), or(vec![lf, rf]))
            }
            Expr::BinaryOp {
                left,
                op: BinaryOperator::Or,
                right,
            } => {
                let (lt, lf) = self.pred(left);
                let (rt, rf) = self.pred(right);
                (or(vec![lt, rt]), and(vec![lf, rf]))
            }
            Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr,
            } => {
                let (t, f) = self.pred(expr);
                (f, t)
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
                if is_predicate_shaped(left) || is_predicate_shaped(right) {
                    return self.opaque_pred(e, false);
                }
                let a = self.val(left);
                let b = self.val(right);
                self.compare(&a, *op, &b)
            }
            Expr::IsNull { expr, negated } => {
                let null = if is_predicate_shaped(expr) {
                    let (t, f) = self.pred(expr);
                    and(vec![not(t), not(f)])
                } else {
                    let v = self.val(expr);
                    Self::null_of(&v)
                };
                if *negated {
                    (not(null.clone()), null)
                } else {
                    (null.clone(), not(null))
                }
            }
            Expr::IsBool {
                expr,
                value,
                negated,
            } => {
                let (t, f) = self.pred(expr);
                let hit = match value {
                    Some(true) => t,
                    Some(false) => f,
                    None => and(vec![not(t), not(f)]),
                };
                if *negated {
                    (not(hit.clone()), hit)
                } else {
                    (hit.clone(), not(hit))
                }
            }
            Expr::IsDistinctFrom {
                left,
                right,
                negated,
            } => {
                let a = self.val(left);
                let b = self.val(right);
                let (eq, _) = self.compare(&a, BinaryOperator::Eq, &b);
                let both_null = and(vec![Self::null_of(&a), Self::null_of(&b)]);
                // DISTINCT groups NaNs together even though ordinary
                // equality and ordering are false for two NaNs.
                let both_nan = and(vec![self.nan_of(&a), self.nan_of(&b)]);
                let same = or(vec![eq, both_null, both_nan]);
                if *negated {
                    (same.clone(), not(same))
                } else {
                    (not(same.clone()), same)
                }
            }
            Expr::InList {
                expr,
                list,
                negated,
            } => {
                if list.is_empty() {
                    return self.opaque_pred(e, false);
                }
                // All items share one comparison domain. Separate comparisons
                // can lose a collation or coercion supplied by another item.
                // Identical non-NULL items or uniform INT64s keep it unchanged.
                let labels = !self.facts.row_axioms.is_empty()
                    && matches!(expr.unnested(), Expr::Identifier(_) | Expr::CompoundIdentifier(_))
                    && list.iter().all(|e| matches!(e.unnested(), Expr::Literal(Literal::String(s)) if enum_word(&s.value)));
                if !labels && !self.can_split(list.iter()) {
                    self.problem = Some("unknown shared IN comparison domain".into());
                    return self.opaque_pred(e, false);
                }
                let mut disj = Vec::new();
                for item in list {
                    disj.push(Expr::binary(
                        (**expr).clone(),
                        BinaryOperator::Eq,
                        item.clone(),
                    ));
                }
                let mut acc = disj.pop().expect("item");
                while let Some(x) = disj.pop() {
                    acc = Expr::binary(x, BinaryOperator::Or, acc);
                }
                let (t, f) = self.pred(&acc);
                if *negated {
                    (f, t)
                } else {
                    (t, f)
                }
            }
            Expr::Between {
                expr,
                negated,
                low,
                high,
            } => {
                // As for IN, both bounds participate in domain selection.
                if !self.can_split([low.as_ref(), high.as_ref()].into_iter()) {
                    self.problem = Some("unknown shared BETWEEN comparison domain".into());
                    return self.opaque_pred(e, false);
                }
                let range = Expr::binary(
                    Expr::binary((**expr).clone(), BinaryOperator::GtEq, (**low).clone()),
                    BinaryOperator::And,
                    Expr::binary((**expr).clone(), BinaryOperator::LtEq, (**high).clone()),
                );
                let (t, f) = self.pred(&range);
                if *negated {
                    (f, t)
                } else {
                    (t, f)
                }
            }
            Expr::Case { .. } => {
                // a boolean CASE: TRUE where the chosen branch is TRUE
                self.bool_cases(e)
            }
            Expr::Function(f)
                if f.upper_name() == "IF" && f.args.len() == 3 && f.over.is_none() =>
            {
                self.bool_cases(e)
            }
            Expr::Function(f)
                if matches!(f.upper_name().as_str(), "COALESCE" | "IFNULL") && f.over.is_none() =>
            {
                self.bool_cases(e)
            }
            Expr::Exists(_) => self.opaque_pred(e, true),
            Expr::Like { expr, .. } => {
                let (t, f) = self.opaque_pred(e, false);
                // NULL LIKE p is NULL
                let v = self.val(expr);
                let null = Self::null_of(&v);
                self.axioms.push(or(vec![
                    not(null),
                    and(vec![not(t.clone()), not(f.clone())]),
                ]));
                (t, f)
            }
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Parameter(_) => {
                let key = expr_to_sql(e);
                let id = self.term(key);
                if self.terms[id].sort == Sort::Unknown {
                    self.terms[id].sort = Sort::Bool;
                } else if self.terms[id].sort != Sort::Bool {
                    self.problem = Some("a non-boolean column used as a predicate".into());
                }
                let null = self.atom(Atom::Null(id));
                let truth = self.atom(Atom::BoolTrue(id));
                (
                    and(vec![not(null.clone()), truth.clone()]),
                    and(vec![not(null), not(truth)]),
                )
            }
            _ => self.opaque_pred(e, false),
        }
    }

    /// A boolean-valued CASE/IF/COALESCE: read the branches as predicates.
    fn bool_cases(&mut self, e: &Expr) -> (F, F) {
        match e.unnested() {
            Expr::Case {
                operand: None,
                branches,
                else_result,
            } => {
                let mut t = Vec::new();
                let mut f = Vec::new();
                let mut earlier = F::True;
                for b in branches {
                    let (ct, _) = self.pred(&b.condition);
                    let (rt, rf) = self.pred(&b.result);
                    let here = and(vec![earlier.clone(), ct.clone()]);
                    t.push(and(vec![here.clone(), rt]));
                    f.push(and(vec![here, rf]));
                    earlier = and(vec![earlier, not(ct)]);
                }
                if let Some(x) = else_result {
                    let (rt, rf) = self.pred(x);
                    t.push(and(vec![earlier.clone(), rt]));
                    f.push(and(vec![earlier, rf]));
                }
                (or(t), or(f))
            }
            Expr::Function(func) if func.upper_name() == "IF" => {
                let args: Vec<&Expr> = func
                    .args
                    .iter()
                    .filter_map(|a| match a {
                        FunctionArg::Expr(x) => Some(x),
                        _ => None,
                    })
                    .collect();
                if args.len() != 3 {
                    return self.opaque_pred(e, false);
                }
                let (ct, _) = self.pred(args[0]);
                let (at, af) = self.pred(args[1]);
                let (bt, bf) = self.pred(args[2]);
                (
                    or(vec![
                        and(vec![ct.clone(), at]),
                        and(vec![not(ct.clone()), bt]),
                    ]),
                    or(vec![and(vec![ct.clone(), af]), and(vec![not(ct), bf])]),
                )
            }
            Expr::Function(func) => {
                // COALESCE of predicates: the first non-NULL one
                let args: Vec<&Expr> = func
                    .args
                    .iter()
                    .filter_map(|a| match a {
                        FunctionArg::Expr(x) => Some(x),
                        _ => None,
                    })
                    .collect();
                let mut t = Vec::new();
                let mut f = Vec::new();
                let mut earlier = F::True;
                for a in args {
                    let (at, af) = self.pred(a);
                    t.push(and(vec![earlier.clone(), at.clone()]));
                    f.push(and(vec![earlier.clone(), af.clone()]));
                    earlier = and(vec![earlier, not(at), not(af)]);
                }
                (or(t), or(f))
            }
            _ => self.opaque_pred(e, false),
        }
    }

    // ------------------------------------------------------------ search

    /// Reads the row premises that mention a term of the question (transitively through the
    /// terms of premises already read) as axioms. A premise left out only weakens the solver,
    /// never makes a proof wrong: at most [`MAX_ROW_AXIOMS`] are read.
    fn encode_row_axioms(&mut self) {
        let facts = self.facts;
        if facts.row_axioms.is_empty() {
            return;
        }
        let mut known: HashSet<String> = self.term_index.keys().cloned().collect();
        let mut taken = vec![false; facts.row_axioms.len()];
        let mut read = 0usize;
        loop {
            let mut progress = false;
            for (i, axiom) in facts.row_axioms.iter().enumerate() {
                if taken[i] {
                    continue;
                }
                let columns = axiom_terms(axiom);
                if !columns.iter().any(|c| known.contains(c)) {
                    continue;
                }
                taken[i] = true;
                progress = true;
                known.extend(columns);
                if read >= MAX_ROW_AXIOMS {
                    continue;
                }
                read += 1;
                let (in_scope, _) = match &axiom.scope {
                    Some(scope) => self.pred(scope),
                    None => (F::True, F::False),
                };
                let (is_true, is_false) = self.pred(&axiom.predicate);
                let holds = if axiom.unknown_permitted {
                    not(is_false)
                } else {
                    is_true
                };
                let mut body = or(vec![not(in_scope), holds]);
                if let Some(present) = &axiom.present_when {
                    let (real, _) = self.pred(present);
                    body = or(vec![not(real), body]);
                }
                self.axioms.push(body);
            }
            if !progress {
                break;
            }
        }
    }

    /// A term that is compared as a number, string, boolean or date, or has a declared type other
    /// than `STRUCT`, is not a STRUCT.
    fn not_struct(&self, id: usize) -> bool {
        let term = &self.terms[id];
        term.sort != Sort::Unknown
            || self.exact(id)
            || self
                .facts
                .types
                .get(&term.key)
                .is_some_and(|t| !t.trim_start().to_ascii_uppercase().starts_with("STRUCT"))
    }

    fn valid(&mut self, goal: F) -> Decision {
        self.encode_row_axioms();
        if let Some(p) = &self.problem {
            return Decision::Unknown(p.clone());
        }
        for id in 0..self.atoms.len() {
            if let Atom::NullEq(i, j) = self.atoms[id] {
                if self.not_struct(i) || self.not_struct(j) {
                    self.axioms.push(F::Lit(id, false));
                }
            }
        }
        let mut parts = self.axioms.clone();
        parts.push(not(goal));
        let formula = and(parts);
        #[cfg(test)]
        lean::capture(self, &formula);
        let mut assign = vec![None; self.atoms.len()];
        let mut nodes = 0usize;
        match self.search(&formula, &mut assign, &mut nodes) {
            Err(SearchError::Arithmetic) => {
                Decision::Unknown("inexact or overflowing difference constraint".into())
            }
            Err(SearchError::Budget) if crate::deadline::hit() => {
                Decision::Unknown("the time limit was reached".into())
            }
            Err(SearchError::Budget) => Decision::Unknown("the search budget ran out".into()),
            Ok(None) => Decision::Holds,
            Ok(Some(model))
                if self
                    .atoms
                    .iter()
                    .zip(&model)
                    .any(|(atom, value)| match atom {
                        Atom::PairLe(..) | Atom::EnumLabel(..) => value.is_some(),
                        Atom::Unordered(_) | Atom::NullEq(..) => *value == Some(true),
                        _ => false,
                    }) =>
            {
                Decision::Unknown("result depends on the comparison domain".into())
            }
            Ok(Some(model)) => Decision::Fails(self.witness(&model)),
        }
    }

    fn search(
        &self,
        f: &F,
        assign: &mut Vec<Option<bool>>,
        nodes: &mut usize,
    ) -> Result<Option<Vec<Option<bool>>>, SearchError> {
        *nodes += 1;
        if *nodes > MAX_NODES || crate::deadline::tick() {
            return Err(SearchError::Budget);
        }
        match eval(f, assign) {
            Some(false) => Ok(None),
            Some(true) => Ok(self.solve(assign)?.is_some().then(|| assign.clone())),
            None => {
                if self.solve(assign)?.is_none() {
                    return Ok(None);
                }
                // unreachable for a well-formed formula; never read it as UNSAT
                let Some(atom) = first_open(f, assign) else {
                    return Err(SearchError::Budget);
                };
                let first = !matches!(self.atoms[atom], Atom::Unordered(_));
                for value in [first, !first] {
                    assign[atom] = Some(value);
                    if let Some(m) = self.search(f, assign, nodes)? {
                        assign[atom] = None;
                        return Ok(Some(m));
                    }
                }
                assign[atom] = None;
                Ok(None)
            }
        }
    }

    fn const_value(k: &Konst) -> Option<Decimal> {
        Some(match k {
            Konst::Num(d, _) => *d,
            Konst::Str(_) | Konst::Float(_) => return None,
            Konst::Bool(b) => Decimal::from(*b as i64),
            Konst::Date(d) => Decimal::from(*d),
        })
    }

    /// Difference constraints of the assigned comparison literals: edges `(from, to, w, strict)`
    /// meaning `x_to - x_from <= w` (or `<`), plus disequalities `(a, b, c)`: `x_a - x_b != c`.
    #[allow(clippy::type_complexity)]
    fn constraints(
        &self,
        assign: &[Option<bool>],
    ) -> Option<(
        Vec<(usize, usize, Decimal, bool)>,
        Vec<(usize, usize, Decimal)>,
        Vec<bool>,
    )> {
        // node 0 is the constant zero; term t is node t + 1
        let n = self.terms.len() + 1;
        let mut integer = vec![true; n];
        for (i, t) in self.terms.iter().enumerate() {
            // DATE coerces to DATETIME, so only a declared DATE holds whole days.
            let date = t.sort == Sort::Date
                && self
                    .facts
                    .types
                    .get(&t.key)
                    .is_some_and(|ty| ty.trim().eq_ignore_ascii_case("DATE"));
            integer[i + 1] = t.integer || t.sort == Sort::Bool || date;
        }
        let mut edges = Vec::new();
        let mut diseq = Vec::new();
        for (id, value) in assign.iter().enumerate() {
            let Some(value) = value else { continue };
            let Atom::Cmp(l, op, r) = &self.atoms[id] else {
                continue;
            };
            let (a, ca) = match l {
                Lin::Var(t, d, _) => (t + 1, *d),
                Lin::Const(k) => (0, Self::const_value(k)?),
            };
            let (b, cb) = match r {
                Lin::Var(t, d, _) => (t + 1, *d),
                Lin::Const(k) => (0, Self::const_value(k)?),
            };
            // x_a + ca (op) x_b + cb  ->  x_a - x_b (op) cb - ca
            let c = exact_add(cb, -ca)?;
            match (op, value) {
                (Op::Lt, true) => edges.push((b, a, c, true)),
                (Op::Le, true) => edges.push((b, a, c, false)),
                (Op::Lt, false) => edges.push((a, b, -c, false)), // x_b - x_a <= -c
                (Op::Le, false) => edges.push((a, b, -c, true)),
                (Op::Eq, true) => {
                    edges.push((b, a, c, false));
                    edges.push((a, b, -c, false));
                }
                (Op::Eq, false) => diseq.push((a, b, c)),
            }
        }
        Some((edges, diseq, integer))
    }

    /// Only a contradiction yields Ok(None). Arithmetic failure cannot prune a branch.
    fn solve(&self, assign: &[Option<bool>]) -> Result<Option<Distances>, SearchError> {
        // Each atom is interned, so a second true label for one term is distinct.
        if !self.facts.row_axioms.is_empty() {
            let mut labeled = HashSet::new();
            for (atom, value) in self.atoms.iter().zip(assign) {
                if let (Atom::EnumLabel(id, _), Some(true)) = (atom, value) {
                    if !labeled.insert(id) {
                        return Ok(None);
                    }
                }
            }
        }
        let (edges, diseq, integer) = self.constraints(assign).ok_or(SearchError::Arithmetic)?;
        let n = self.terms.len() + 1;
        let mut d: Vec<Vec<Option<(Decimal, u32)>>> = vec![vec![None; n]; n];
        for (i, row) in d.iter_mut().enumerate() {
            row[i] = Some((Decimal::ZERO, 0));
        }
        for (from, to, w, strict) in edges {
            let mut weight = (w, strict as u32);
            if integer[from] && integer[to] {
                // whole numbers: x < c is x <= ceil(c) - 1, x <= c is x <= floor(c)
                weight = if strict {
                    (strict_bound(w)?, 0)
                } else {
                    (w.floor(), 0)
                };
            }
            let slot = &mut d[from][to];
            if slot.is_none_or(|cur| less(weight, cur)) {
                *slot = Some(weight);
            }
        }
        for k in 0..n {
            for i in 0..n {
                let Some(ik) = d[i][k] else { continue };
                for j in 0..n {
                    let Some(kj) = d[k][j] else { continue };
                    let sum = (
                        exact_add(ik.0, kj.0).ok_or(SearchError::Arithmetic)?,
                        ik.1.checked_add(kj.1).ok_or(SearchError::Arithmetic)?,
                    );
                    let sum = if integer[i] && integer[j] && sum.1 > 0 {
                        (strict_bound(sum.0)?, 0)
                    } else {
                        sum
                    };
                    if d[i][j].is_none_or(|cur| less(sum, cur)) {
                        d[i][j] = Some(sum);
                    }
                }
            }
        }
        for (i, row) in d.iter().enumerate() {
            if let Some((w, eps)) = row[i] {
                if w < Decimal::ZERO || (w == Decimal::ZERO && eps > 0) {
                    return Ok(None);
                }
            }
        }
        for (a, b, c) in diseq {
            // forced x_a - x_b = c: upper bound d[b][a] = c (non-strict) and lower bound -d[a][b] = c
            if let (Some(up), Some(down)) = (d[b][a], d[a][b]) {
                if up.1 == 0 && down.1 == 0 && up.0 == c && -down.0 == c {
                    return Ok(None);
                }
            }
        }
        Ok(Some(d))
    }

    fn witness(&self, assign: &[Option<bool>]) -> Option<Witness> {
        let d = self.solve(assign).ok()??;
        let mut values = Vec::new();
        for (i, term) in self.terms.iter().enumerate() {
            let null = self
                .index
                .get(&Atom::Null(i))
                .and_then(|id| assign[*id])
                .unwrap_or(false);
            if null {
                values.push((term.key.clone(), Value::Null));
                continue;
            }
            let value = match term.sort {
                Sort::Bool => {
                    let t = self
                        .index
                        .get(&Atom::BoolTrue(i))
                        .and_then(|id| assign[*id])
                        .unwrap_or(true);
                    Value::Bool(t)
                }
                Sort::Num | Sort::Unknown | Sort::Str | Sort::Date => {
                    // the largest value the constraints allow below zero-anchored bounds
                    let upper = d[0][i + 1];
                    let lower = d[i + 1][0].map(|(w, e)| (-w, e));
                    let v = match (lower, upper) {
                        (Some((lo, le)), Some((hi, he))) => {
                            if le == 0 {
                                lo
                            } else if he == 0 {
                                hi
                            } else {
                                lo.checked_add(hi)? / Decimal::TWO
                            }
                        }
                        (Some((lo, le)), None) => {
                            if le > 0 {
                                lo.checked_add(Decimal::ONE)?
                            } else {
                                lo
                            }
                        }
                        (None, Some((hi, he))) => {
                            if he > 0 {
                                hi.checked_sub(Decimal::ONE)?
                            } else {
                                hi
                            }
                        }
                        (None, None) => Decimal::ZERO,
                    };
                    match term.sort {
                        Sort::Str => return None,
                        Sort::Date => Value::Date(v.to_string().parse().ok()?),
                        _ => {
                            if v.fract().is_zero() {
                                Value::Int(v.to_string().parse().ok()?)
                            } else if term.integer {
                                return None;
                            } else {
                                Value::Float(v.to_string().parse().ok()?)
                            }
                        }
                    }
                }
            };
            values.push((term.key.clone(), value));
        }
        Some(Witness { values })
    }
}

enum SearchError {
    Budget,
    Arithmetic,
}

// checked_add can silently round when the aligned mantissa exceeds 96 bits.
fn exact_add(a: Decimal, b: Decimal) -> Option<Decimal> {
    let sum = a.checked_add(b)?;
    (sum.scale() >= a.scale().max(b.scale())).then(|| sum.normalize())
}

fn strict_bound(w: Decimal) -> Result<Decimal, SearchError> {
    w.ceil()
        .checked_sub(Decimal::ONE)
        .ok_or(SearchError::Arithmetic)
}

/// All-pairs shortest paths: `(weight, strict steps)` per pair, `None` when unbounded.
type Distances = Vec<Vec<Option<(Decimal, u32)>>>;

fn less(a: (Decimal, u32), b: (Decimal, u32)) -> bool {
    a.0 < b.0 || (a.0 == b.0 && a.1 > b.1)
}

/// The column terms (as the solver keys them) a row premise mentions.
fn axiom_terms(axiom: &RowAxiom) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut add = |e: &Expr| {
        crate::util::visit_shallow(e, &mut |x| {
            if matches!(x, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
                out.insert(expr_to_sql(x));
            }
        });
    };
    add(&axiom.predicate);
    if let Some(s) = &axiom.scope {
        add(s);
    }
    if let Some(p) = &axiom.present_when {
        add(p);
    }
    out
}

fn enum_word(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|c| c.is_ascii_lowercase())
}

fn compare_consts(a: &Konst, op: Op, b: &Konst) -> Option<bool> {
    let ord = match (a, b) {
        (Konst::Num(x, _), Konst::Num(y, _)) => x.cmp(y),
        (Konst::Float(x), Konst::Float(y)) => {
            let (x, y) = (x.parse::<f64>().ok()?, y.parse::<f64>().ok()?);
            if !x.is_finite() || !y.is_finite() {
                return None;
            }
            x.partial_cmp(&y)?
        }
        (Konst::Str(x), Konst::Str(y)) => x.cmp(y),
        (Konst::Bool(x), Konst::Bool(y)) => x.cmp(y),
        (Konst::Date(x), Konst::Date(y)) => x.cmp(y),
        _ => return None,
    };
    Some(match op {
        Op::Lt => ord.is_lt(),
        Op::Le => ord.is_le(),
        Op::Eq => ord.is_eq(),
    })
}

fn is_predicate_shaped(e: &Expr) -> bool {
    matches!(
        e.unnested(),
        Expr::Literal(Literal::Bool(_))
            | Expr::BinaryOp {
                op: BinaryOperator::And
                    | BinaryOperator::Or
                    | BinaryOperator::Eq
                    | BinaryOperator::NotEq
                    | BinaryOperator::Lt
                    | BinaryOperator::LtEq
                    | BinaryOperator::Gt
                    | BinaryOperator::GtEq,
                ..
            }
            | Expr::UnaryOp {
                op: UnaryOperator::Not,
                ..
            }
            | Expr::IsNull { .. }
            | Expr::IsDistinctFrom { .. }
            | Expr::IsBool { .. }
            | Expr::InList { .. }
            | Expr::InSubquery { .. }
            | Expr::Exists(_)
            | Expr::Like { .. }
            | Expr::Between { .. }
    )
}

fn konst_of(e: &Expr) -> Option<Konst> {
    match e.unnested() {
        Expr::Literal(lit) => konst(lit),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match expr.unnested() {
            Expr::Literal(lit) => match konst(lit)? {
                Konst::Num(d, kind) => Some(Konst::Num(-d, kind)),
                Konst::Float(s) => Some(Konst::Float(format!("-{s}"))),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

/// A literal as a constant of the procedure; `None` for one it does not read.
fn konst(lit: &Literal) -> Option<Konst> {
    match lit {
        Literal::Int(text) => {
            let v: i64 =
                if let Some(h) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
                    i64::from_str_radix(h, 16).ok()?
                } else {
                    text.parse().ok()?
                };
            Some(Konst::Num(Decimal::from(v), NumericKind::Int))
        }
        Literal::Float(text) => Some(Konst::Float(text.clone())),
        Literal::Numeric(text) | Literal::BigNumeric(text) => {
            let d = Decimal::from_str_exact(text.trim()).ok()?.normalize();
            let kind = if matches!(lit, Literal::Numeric(_)) {
                if d.scale() > 9 {
                    return None;
                }
                NumericKind::Numeric
            } else {
                NumericKind::BigNumeric
            };
            Some(Konst::Num(d, kind))
        }
        Literal::String(s) => Some(Konst::Str(s.value.clone())),
        Literal::Bool(b) => Some(Konst::Bool(*b)),
        Literal::Date(text) => crate::value::parse_date(text).map(|d| Konst::Date(d as i64)),
        _ => None,
    }
}

#[cfg(test)]
mod lean;

#[cfg(test)]
mod tests {
    use super::*;
    use kumosql_sql::parse_expr;

    fn facts() -> PredicateFacts {
        PredicateFacts::default()
    }

    fn fe(a: &str, b: &str) -> Decision {
        filter_equivalent(&parse_expr(a).unwrap(), &parse_expr(b).unwrap(), &facts())
    }

    fn eq3(a: &str, b: &str) -> Decision {
        equivalent_3vl(&parse_expr(a).unwrap(), &parse_expr(b).unwrap(), &facts())
    }

    #[test]
    fn boolean_identities() {
        assert!(eq3("NOT (a = 1 OR b = 2)", "a <> 1 AND b <> 2").holds());
        assert!(eq3("a BETWEEN 1 AND 5", "a >= 1 AND a <= 5").holds());
        assert!(eq3("a IN (1, 2)", "a = 1 OR a = 2").holds());
        assert!(eq3("x = 1 AND y = 2", "y = 2 AND x = 1").holds());
        assert!(eq3("NOT NOT p", "p").holds());
    }

    #[test]
    fn filter_vs_three_valued() {
        // in WHERE, x IS NOT NULL AND x = 1 keeps the same rows as x = 1 ...
        assert!(fe("x IS NOT NULL AND x = 1", "x = 1").holds());
        // ... but as values they differ when x is NULL (FALSE vs NULL)
        assert!(matches!(
            eq3("x IS NOT NULL AND x = 1", "x = 1"),
            Decision::Fails(_)
        ));
        // the NOT IN trap: NOT (x IN (1, NULL)) is never TRUE
        assert!(never_true(&parse_expr("x NOT IN (1, NULL)").unwrap(), &facts()).holds());
    }

    #[test]
    fn arithmetic_ranges() {
        assert!(fe("a > 1 AND a > 2", "a > 2").holds());
        assert!(implies(
            &parse_expr("a > 10").unwrap(),
            &parse_expr("a > 5").unwrap(),
            &facts()
        )
        .holds());
        assert!(!implies(
            &parse_expr("a > 5").unwrap(),
            &parse_expr("a > 10").unwrap(),
            &facts()
        )
        .holds());
        assert!(disjoint(
            &parse_expr("a < 1").unwrap(),
            &parse_expr("a > 2").unwrap(),
            &facts()
        )
        .holds());
        let chain = "a < b AND b < c AND a >= c";
        assert!(matches!(fe(chain, "FALSE"), Decision::Unknown(_)));
        let mut typed = facts();
        typed.exact.extend(["a", "b", "c"].map(String::from));
        assert!(never_true(&parse_expr(chain).unwrap(), &typed).holds());
        // Without collation facts even distinct string bounds stay pair-local.
        assert!(matches!(
            implies(
                &parse_expr("s = 'b'").unwrap(),
                &parse_expr("s > 'a'").unwrap(),
                &facts()
            ),
            Decision::Unknown(_)
        ));
        // whole numbers only with a declared INT64 column
        assert!(!fe("a > 5", "a >= 6").holds());
        let mut f = facts();
        f.integer.insert("a".into());
        assert!(filter_equivalent(
            &parse_expr("a > 5").unwrap(),
            &parse_expr("a >= 6").unwrap(),
            &f
        )
        .holds());
    }

    #[test]
    fn not_null_facts() {
        assert!(!fe("x IS NOT NULL", "TRUE").holds());
        let mut f = facts();
        f.not_null.insert("x".into());
        assert!(filter_equivalent(
            &parse_expr("x IS NOT NULL").unwrap(),
            &parse_expr("TRUE").unwrap(),
            &f
        )
        .holds());
    }

    #[test]
    fn coalesce_and_case_values() {
        let mut typed = facts();
        typed.integer.extend(["a", "b", "c"].map(String::from));
        let a = parse_expr("COALESCE(a, 0) > 0").unwrap();
        let b = parse_expr("a > 0").unwrap();
        assert!(filter_equivalent(&a, &b, &typed).holds());
        assert!(!equivalent_3vl(&a, &b, &typed).holds());
        assert!(fe("CASE WHEN a > 1 THEN TRUE ELSE FALSE END", "a > 1").holds());
        let choice = parse_expr("IF(a > 1, b, c) = 1").unwrap();
        let split =
            parse_expr("(a > 1 AND b = 1) OR (NOT (a > 1) AND c = 1) OR (a IS NULL AND c = 1)")
                .unwrap();
        assert!(filter_equivalent(&choice, &split, &typed).holds());
        assert!(!filter_equivalent(&choice, &split, &facts()).holds());
    }

    #[test]
    fn witnesses_are_reported() {
        match fe("a > 5", "a > 10") {
            Decision::Fails(Some(w)) => {
                let v = &w.values[0].1;
                assert!(matches!(v, Value::Int(_) | Value::Float(_)), "{w:?}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn opaque_predicates_are_consistent() {
        assert!(fe("name LIKE 'a%' AND x = 1", "x = 1 AND name LIKE 'a%'").holds());
        assert!(!fe("name LIKE 'a%'", "name LIKE 'b%'").holds());
        assert!(fe("EXISTS (SELECT 1) OR NOT EXISTS (SELECT 1)", "TRUE").holds());
    }

    #[test]
    fn float_literal_comparisons_are_pair_local() {
        assert!(fe("x > 0.1 AND x <= 0.1", "FALSE").holds());
        assert!(matches!(
            implies(
                &parse_expr("x > 0.3").unwrap(),
                &parse_expr("x > 0.29").unwrap(),
                &facts()
            ),
            Decision::Unknown(_)
        ));
    }
}

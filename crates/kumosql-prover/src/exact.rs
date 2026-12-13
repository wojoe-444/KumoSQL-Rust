//! Exact `+`, `-` and `*` (`--exact-arithmetic`).
//!
//! Without the option the canonicalizer never reorders arithmetic: FLOAT64 sums round, INT64
//! sums overflow, and either can make `(a + b) + c` differ from `a + (b + c)`. With it, a tree of
//! `+`, `-`, `*` and unary `-` is rewritten into one normal form, a sum of products with integer
//! coefficients over *atoms* (columns, function calls and other expressions the tree does not
//! look into), so queries that only differ by commutativity, associativity or distribution
//! compare equal. That is only right under the assumptions every proof that uses it lists:
//!
//! * [`EXACT_ARITHMETIC_ASSUMPTION`]: no rounding in FLOAT64 or fixed-point types, and no overflow;
//! * [`OPERAND_ASSUMPTION`]: an operand whose type is not declared is an INT64, NUMERIC or
//!   BIGNUMERIC value;
//! * [`ORDER_ASSUMPTION`]: an overflow of an intermediate result that only one evaluation order
//!   has is not modeled.
//!
//! What the option does **not** do is read a FLOAT64 into those assumptions. A tree with an
//! operand that is visibly not an exact number (a decimal or exponent literal, which BigQuery
//! types FLOAT64, a column declared FLOAT64 or anything else but INT64/NUMERIC/BIGNUMERIC, a
//! `CAST` to another type, `/`, a string, date or interval, a function not known to return an
//! exact number) is left as the default canonicalizer reads it, so a pair that needs the
//! rewrite stays unproven.
//!
//! A cancelled term still names its atoms. For example, `a + b - b` retains `b * 0`, preserving
//! the original NULL propagation and any numeric type promotion from `b`.

use std::collections::{BTreeMap, HashMap};

use kumosql_sql::ast::*;
use kumosql_sql::printer::expr_to_sql;

#[cfg(test)]
mod lean;

/// The assumption every proof under `--exact-arithmetic` carries (Python's wording).
pub const EXACT_ARITHMETIC_ASSUMPTION: &str =
    "+, - and * are exact (no FLOAT64 rounding or INT64 overflow)";
/// Fixed-point arithmetic can also overflow or round intermediate results.
pub(crate) const FIXED_POINT_ASSUMPTION: &str =
    "NUMERIC and BIGNUMERIC operations are assumed to have no rounding or overflow";
/// Recorded when an operand of a rewritten tree has no declared type.
pub const OPERAND_ASSUMPTION: &str = "operands of + - * whose type is not declared are INT64, NUMERIC or BIGNUMERIC values (not FLOAT64, DATE, TIMESTAMP, INTERVAL or STRING)";
/// Recorded when a rewrite changes the order a sum or product is computed in.
pub const ORDER_ASSUMPTION: &str = "sums and products the queries compute in a different order have the same value (an overflow of an intermediate result in only one order is not modeled)";

/// What is known of an operand's type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    /// Visibly INT64, NUMERIC or BIGNUMERIC.
    Exact,
    /// Not declared: assumed INT64 or NUMERIC (see [`OPERAND_ASSUMPTION`]).
    Assumed,
    /// Visibly something else, or unknown to this module.
    Reject,
}

/// The coefficient, term and degree limits that keep the expansion small.
const MAX_TERMS: usize = 64;
const MAX_DEGREE: usize = 8;

/// Functions that return an INT64 whatever their arguments are.
const INTEGER_FUNCTIONS: &[&str] = &[
    "COUNT",
    "COUNTIF",
    "ARRAY_LENGTH",
    "LENGTH",
    "CHAR_LENGTH",
    "CHARACTER_LENGTH",
    "BYTE_LENGTH",
    "ROW_NUMBER",
    "RANK",
    "DENSE_RANK",
    "NTILE",
];

/// Functions that return a value of their arguments' type (an exact number when they are).
const SAME_TYPE_FUNCTIONS: &[&str] = &[
    "SUM",
    "MIN",
    "MAX",
    "ANY_VALUE",
    "ABS",
    "SIGN",
    "MOD",
    "DIV",
    "COALESCE",
    "IFNULL",
    "NULLIF",
    "GREATEST",
    "LEAST",
    "FIRST_VALUE",
    "LAST_VALUE",
    "NTH_VALUE",
    "LAG",
    "LEAD",
    "SAFE_ADD",
    "SAFE_SUBTRACT",
    "SAFE_MULTIPLY",
    "SAFE_NEGATE",
];

/// The type class of an expression. `column` classifies a column reference.
pub(crate) fn class_of(e: &Expr, column: &dyn Fn(&Expr) -> Class) -> Class {
    match e.unnested() {
        Expr::Literal(Literal::Int(_) | Literal::Numeric(_) | Literal::BigNumeric(_)) => {
            Class::Exact
        }
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => column(e),
        Expr::UnaryOp {
            op: UnaryOperator::Minus | UnaryOperator::Plus,
            expr,
        } => class_of(expr, column),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Plus | BinaryOperator::Minus | BinaryOperator::Multiply,
            right,
        } => class_of(left, column).max(class_of(right, column)),
        Expr::Cast {
            data_type: DataType::Int64 | DataType::Numeric(_) | DataType::BigNumeric(_),
            ..
        } => Class::Exact,
        Expr::Cast { .. } => Class::Reject,
        Expr::Subquery(_) => Class::Assumed,
        Expr::Case {
            branches,
            else_result,
            ..
        } => {
            let mut class = Class::Exact;
            for b in branches {
                class = class.max(class_of(&b.result, column));
            }
            if let Some(e) = else_result {
                class = class.max(class_of(e, column));
            }
            class
        }
        Expr::Function(f) if f.name.0.len() == 1 => {
            let name = f.upper_name();
            if INTEGER_FUNCTIONS.contains(&name.as_str()) {
                return Class::Exact;
            }
            if !SAME_TYPE_FUNCTIONS.contains(&name.as_str()) {
                return Class::Reject;
            }
            let mut class = Class::Exact;
            for arg in &f.args {
                match arg {
                    FunctionArg::Expr(e) => class = class.max(class_of(e, column)),
                    _ => return Class::Reject,
                }
            }
            class
        }
        _ => Class::Reject,
    }
}

/// An atom of the normal form: an expression the arithmetic does not look into.
struct Atom {
    /// Orders atoms the way the canonicalizer orders operands (alias numbers masked).
    key: String,
    expr: Expr,
}

type Mono = Vec<usize>;
type Poly = BTreeMap<Mono, i128>;

struct Builder<'c> {
    atoms: Vec<Atom>,
    index: HashMap<String, usize>,
    column: &'c dyn Fn(&Expr) -> Class,
    assumed: bool,
    operators: usize,
}

/// The rewritten expression and what it rests on.
pub(crate) struct Normalized {
    pub expr: Expr,
    /// An operand without a declared type was read as an exact number.
    pub assumed: bool,
    /// The tree computes more than one operation, so the rewrite may reorder them.
    pub reordered: bool,
}

/// Rewrite an arithmetic tree (`e` is a `+`, `-`, `*` or unary `-` node) into its normal form;
/// `None` when an operand is not visibly an exact number or the expansion is too large.
pub(crate) fn normalize(e: &Expr, column: &dyn Fn(&Expr) -> Class) -> Option<Normalized> {
    let mut b = Builder {
        atoms: Vec::new(),
        index: HashMap::new(),
        column,
        assumed: false,
        operators: 0,
    };
    let poly = b.build(e)?;
    let expr = b.print(&poly)?;
    Some(Normalized {
        expr,
        assumed: b.assumed,
        reordered: b.operators > 1,
    })
}

fn bounded(c: i128) -> Option<i128> {
    (c.unsigned_abs() <= i64::MAX as u128).then_some(c)
}

fn add_into(into: &mut Poly, mono: Mono, c: i128) -> Option<()> {
    let slot = into.entry(mono).or_insert(0);
    *slot = bounded(slot.checked_add(c)?)?;
    Some(())
}

impl Builder<'_> {
    fn build(&mut self, e: &Expr) -> Option<Poly> {
        if crate::deadline::tick() {
            return None;
        }
        let e = e.unnested();
        match e {
            Expr::Literal(Literal::Int(_)) => {
                let v = crate::canonical::int_value(e)?;
                Some(Poly::from([(Vec::new(), i128::from(v))]))
            }
            Expr::UnaryOp {
                op: UnaryOperator::Minus,
                expr,
            } => {
                // `-5` is a literal, not an operation
                if !matches!(expr.unnested(), Expr::Literal(Literal::Int(_))) {
                    self.operators += 1;
                }
                let p = self.build(expr)?;
                p.into_iter().map(|(m, c)| Some((m, -c))).collect()
            }
            Expr::UnaryOp {
                op: UnaryOperator::Plus,
                expr,
            } => self.build(expr),
            Expr::BinaryOp {
                left,
                op: op @ (BinaryOperator::Plus | BinaryOperator::Minus),
                right,
            } => {
                self.operators += 1;
                let mut a = self.build(left)?;
                let b = self.build(right)?;
                let sign = if *op == BinaryOperator::Plus { 1 } else { -1 };
                for (m, c) in b {
                    add_into(&mut a, m, sign * c)?;
                }
                (a.len() <= MAX_TERMS).then_some(a)
            }
            Expr::BinaryOp {
                left,
                op: BinaryOperator::Multiply,
                right,
            } => {
                self.operators += 1;
                let a = self.build(left)?;
                let b = self.build(right)?;
                let mut out = Poly::new();
                for (m1, c1) in &a {
                    for (m2, c2) in &b {
                        let mut m = m1.clone();
                        m.extend(m2);
                        if m.len() > MAX_DEGREE {
                            return None;
                        }
                        m.sort_unstable();
                        add_into(&mut out, m, bounded(c1.checked_mul(*c2)?)?)?;
                        if out.len() > MAX_TERMS {
                            return None;
                        }
                    }
                }
                Some(out)
            }
            _ => {
                match class_of(e, self.column) {
                    Class::Reject => return None,
                    Class::Assumed => self.assumed = true,
                    Class::Exact => {}
                }
                let text = expr_to_sql(e);
                let id = match self.index.get(&text) {
                    Some(id) => *id,
                    None => {
                        let id = self.atoms.len();
                        self.atoms.push(Atom {
                            key: crate::canonical::sort_key_text(&text),
                            expr: e.clone(),
                        });
                        self.index.insert(text, id);
                        id
                    }
                };
                Some(Poly::from([(vec![id], 1)]))
            }
        }
    }

    /// The monomial's atoms in printing order.
    fn ordered(&self, mono: &[usize]) -> Vec<usize> {
        let mut atoms = mono.to_vec();
        atoms.sort_by(|a, b| self.atoms[*a].key.cmp(&self.atoms[*b].key));
        atoms
    }

    fn product(&self, atoms: &[usize], coefficient: i128) -> Expr {
        let mut it = atoms.iter().map(|a| self.atoms[*a].expr.clone());
        let mut e = it.next().expect("a term has an atom");
        for next in it {
            e = Expr::binary(e, BinaryOperator::Multiply, next);
        }
        if coefficient != 1 {
            e = Expr::binary(e, BinaryOperator::Multiply, literal(coefficient));
        }
        e
    }

    fn print(&self, poly: &Poly) -> Option<Expr> {
        let constant = poly.get(&Vec::new()).copied().unwrap_or(0);
        let nonzero = |m: &&Mono| !m.is_empty() && poly[*m] != 0;
        // Even cancelled atoms can affect the result's numeric type and nullability.
        let mut covered = vec![false; self.atoms.len()];
        for m in poly.keys().filter(nonzero) {
            for a in m {
                covered[*a] = true;
            }
        }
        let mut missing: Vec<usize> = poly
            .keys()
            .flat_map(|m| m.iter().copied())
            .filter(|a| !covered[*a])
            .collect();
        missing.sort_by(|a, b| self.atoms[*a].key.cmp(&self.atoms[*b].key));
        missing.dedup();

        // (atoms in printing order, coefficient)
        let mut terms: Vec<(Vec<usize>, i128)> = poly
            .iter()
            .filter(|(m, _)| nonzero(m))
            .map(|(m, c)| (self.ordered(m), *c))
            .collect();
        if !missing.is_empty() {
            terms.push((missing, 0));
        }
        let keys = |t: &(Vec<usize>, i128)| -> Vec<&str> {
            t.0.iter().map(|a| self.atoms[*a].key.as_str()).collect()
        };
        terms.sort_by(|a, b| keys(a).cmp(&keys(b)));

        let mut out: Option<Expr> = None;
        for (atoms, c) in &terms {
            let term = self.product(atoms, c.abs());
            out = Some(match out {
                None if *c < 0 => Expr::UnaryOp {
                    op: UnaryOperator::Minus,
                    expr: Box::new(term),
                },
                None => term,
                Some(acc) => Expr::binary(
                    acc,
                    if *c < 0 {
                        BinaryOperator::Minus
                    } else {
                        BinaryOperator::Plus
                    },
                    term,
                ),
            });
        }
        match out {
            None => Some(literal(constant)),
            Some(acc) if constant == 0 => Some(acc),
            Some(acc) => Some(Expr::binary(
                acc,
                if constant < 0 {
                    BinaryOperator::Minus
                } else {
                    BinaryOperator::Plus
                },
                literal(constant.abs()),
            )),
        }
    }
}

/// An integer as the canonicalizer writes it (`-3` is a negated literal).
fn literal(v: i128) -> Expr {
    let abs = Expr::Literal(Literal::Int(v.unsigned_abs().to_string()));
    if v < 0 {
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr: Box::new(abs),
        }
    } else {
        abs
    }
}

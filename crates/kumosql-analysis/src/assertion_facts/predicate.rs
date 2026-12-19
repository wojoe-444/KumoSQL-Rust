//! SQL conditions to [`kumosql_facts::Predicate`], or a refusal that says what was not read.
//!
//! The translation is exact under SQL's three-valued logic or it refuses: a comparison, `IS
//! [NOT] NULL`, `IS [NOT] DISTINCT FROM`, `[NOT] IN (literals)`, `[NOT] BETWEEN`, `IS [NOT]
//! TRUE|FALSE`, a bare boolean column, `AND`, `OR` and `NOT` over columns of one table and
//! `INT64`, `STRING`, `BOOL` and `NULL` literals, and `+` / `-` over columns and `INT64` literals as
//! the operands of a comparison (`a + b = c`, `a - b >= 0`). Anything else (a function, `*`, `/`, a
//! cast, `LIKE`, a subquery, a float or date literal, a nested field) is refused, never
//! approximated.
//!
//! Refusals name the kind of construct, never its text, so a diagnostic cannot leak a sensitive
//! literal or expression.

use kumosql_facts::{col, lit, ArithOp, CmpOp, Column, Predicate, Term, Value};
use kumosql_sql::ast::{BinaryOperator, Expr, Literal, UnaryOperator};

use super::{Decline, UnminedCode};

/// Which column spellings a condition may use.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Columns<'a> {
    /// The name or alias of the one table the condition is about (lower case).
    pub qualifier: Option<&'a str>,
    /// A bare `col` is refused: there is more than one table in scope, so which table it belongs
    /// to is not known without a schema.
    pub require_qualifier: bool,
}

impl<'a> Columns<'a> {
    /// A condition over the only table in scope.
    pub fn single(qualifier: Option<&'a str>) -> Self {
        Columns {
            qualifier,
            require_qualifier: false,
        }
    }

    /// A condition over one side of a join or correlated subquery.
    pub fn qualified(qualifier: &'a str) -> Self {
        Columns {
            qualifier: Some(qualifier),
            require_qualifier: true,
        }
    }
}

pub(crate) fn unsupported(what: &str) -> Decline {
    Decline::new(
        UnminedCode::UnsupportedPredicate,
        format!("the condition uses {what}, which a fact predicate cannot state exactly"),
    )
}

/// The kind of an expression, for a refusal that quotes no source text.
fn kind(e: &Expr) -> &'static str {
    match e {
        Expr::Function(_) => "a function call",
        Expr::Case { .. } => "a CASE expression",
        Expr::Cast { .. } => "a cast",
        Expr::Like { .. } | Expr::LikeQuantified { .. } => "LIKE",
        Expr::BinaryOp { .. } | Expr::UnaryOp { .. } => "arithmetic or an unsupported operator",
        Expr::Subquery(_) | Expr::Exists(_) | Expr::InSubquery { .. } | Expr::ArraySubquery(_) => {
            "a subquery"
        }
        Expr::InUnnest { .. } => "IN UNNEST",
        Expr::Parameter(_) => "a query parameter",
        Expr::FieldAccess { .. } | Expr::Subscript { .. } => "a nested field or array element",
        Expr::Extract { .. } => "EXTRACT",
        Expr::Struct { .. } | Expr::Tuple(_) | Expr::Array { .. } => "a struct or array value",
        Expr::Literal(Literal::Float(_) | Literal::Numeric(_) | Literal::BigNumeric(_)) => {
            "a floating point or numeric literal"
        }
        Expr::Literal(
            Literal::Date(_) | Literal::Datetime(_) | Literal::Time(_) | Literal::Timestamp(_),
        ) => "a date or time literal",
        Expr::Literal(_) => "a literal of an unsupported type",
        _ => "an unsupported expression",
    }
}

/// A column of the scoped table, lower-cased (BigQuery matches column names case-insensitively).
pub(crate) fn column_name(e: &Expr, cols: &Columns<'_>) -> Result<Column, Decline> {
    match e.unnested() {
        Expr::Identifier(i) => {
            if cols.require_qualifier {
                Err(Decline::new(
                    UnminedCode::UnqualifiedColumn,
                    "a column is not qualified by its table, and more than one table is in scope, so which table it belongs to is not known",
                ))
            } else {
                Ok(Column::new(i.value.to_lowercase()))
            }
        }
        Expr::CompoundIdentifier(parts) if parts.len() == 2 => match cols.qualifier {
            Some(q) if parts[0].value.eq_ignore_ascii_case(q) => {
                Ok(Column::new(parts[1].value.to_lowercase()))
            }
            _ => Err(unsupported(
                "a column qualified by another table or a nested field",
            )),
        },
        other => Err(unsupported(kind(other))),
    }
}

fn int_literal(text: &str, negative: bool) -> Option<i64> {
    let digits = text.trim();
    let magnitude: i128 = if let Some(hex) = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
    {
        i128::from_str_radix(hex, 16).ok()?
    } else {
        digits.parse::<i128>().ok()?
    };
    let value = if negative { -magnitude } else { magnitude };
    i64::try_from(value).ok()
}

/// A literal value, or `None` when the expression is not a supported literal.
fn literal_value(e: &Expr) -> Result<Option<Value>, Decline> {
    Ok(match e.unnested() {
        Expr::Literal(Literal::Null) => Some(Value::Null),
        Expr::Literal(Literal::Bool(b)) => Some(Value::Bool(*b)),
        Expr::Literal(Literal::Int(text)) => Some(Value::Int(
            int_literal(text, false).ok_or_else(|| unsupported("an integer outside INT64"))?,
        )),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match expr.unnested() {
            Expr::Literal(Literal::Int(text)) => Some(Value::Int(
                int_literal(text, true).ok_or_else(|| unsupported("an integer outside INT64"))?,
            )),
            _ => None,
        },
        Expr::Literal(Literal::String(s)) => Some(Value::Str(s.value.clone())),
        _ => None,
    })
}

fn term(e: &Expr, cols: &Columns<'_>) -> Result<Term, Decline> {
    if let Some(value) = literal_value(e)? {
        return Ok(lit(value));
    }
    if let Expr::BinaryOp {
        left,
        op: op @ (BinaryOperator::Plus | BinaryOperator::Minus),
        right,
    } = e.unnested()
    {
        let op = if *op == BinaryOperator::Plus {
            ArithOp::Add
        } else {
            ArithOp::Sub
        };
        return Ok(Term::arith(
            op,
            arith_operand(left, cols)?,
            arith_operand(right, cols)?,
        ));
    }
    Ok(col(column_name(e, cols)?))
}

/// An operand of `+` or `-`: a column, an `INT64` literal or a nested sum or difference. A
/// `STRING`, `BOOL` or `NULL` operand is refused, so a fact never rests on arithmetic the
/// reference semantics does not give a meaning.
fn arith_operand(e: &Expr, cols: &Columns<'_>) -> Result<Term, Decline> {
    match term(e, cols)? {
        Term::Value { value } if !matches!(value, Value::Int(_)) => Err(unsupported(
            "arithmetic on a literal that is not an integer",
        )),
        t => Ok(t),
    }
}

fn cmp_of(op: BinaryOperator) -> Option<CmpOp> {
    Some(match op {
        BinaryOperator::Eq => CmpOp::Eq,
        BinaryOperator::NotEq => CmpOp::Ne,
        BinaryOperator::Lt => CmpOp::Lt,
        BinaryOperator::LtEq => CmpOp::Le,
        BinaryOperator::Gt => CmpOp::Gt,
        BinaryOperator::GtEq => CmpOp::Ge,
        _ => return None,
    })
}

/// The condition `e` as a fact predicate, with the same truth value on every row.
pub(crate) fn translate(e: &Expr, cols: &Columns<'_>) -> Result<Predicate, Decline> {
    match e.unnested() {
        Expr::Literal(Literal::Bool(b)) => Ok(if *b {
            Predicate::True
        } else {
            Predicate::False
        }),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => Ok(Predicate::all([
            translate(left, cols)?,
            translate(right, cols)?,
        ])),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Or,
            right,
        } => Ok(Predicate::any([
            translate(left, cols)?,
            translate(right, cols)?,
        ])),
        Expr::BinaryOp { left, op, right } => match cmp_of(*op) {
            Some(cmp) => Ok(Predicate::compare(
                cmp,
                term(left, cols)?,
                term(right, cols)?,
            )),
            None => Err(unsupported("arithmetic or an unsupported operator")),
        },
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => Ok(translate(expr, cols)?.negate()),
        Expr::IsNull { expr, negated } => {
            let p = Predicate::is_null(term(expr, cols)?);
            Ok(if *negated { p.negate() } else { p })
        }
        Expr::IsDistinctFrom {
            left,
            right,
            negated,
        } => Ok(Predicate::compare(
            if *negated {
                CmpOp::NotDistinct
            } else {
                CmpOp::Distinct
            },
            term(left, cols)?,
            term(right, cols)?,
        )),
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let mut values = Vec::with_capacity(list.len());
            for item in list {
                match literal_value(item)? {
                    Some(v) => values.push(v),
                    None => return Err(unsupported("an IN list holding something but literals")),
                }
            }
            let p = Predicate::in_list(term(expr, cols)?, values);
            Ok(if *negated { p.negate() } else { p })
        }
        Expr::Between {
            expr,
            negated,
            low,
            high,
        } => {
            let subject = term(expr, cols)?;
            let p = Predicate::all([
                Predicate::ge(subject.clone(), term(low, cols)?),
                Predicate::le(subject, term(high, cols)?),
            ]);
            Ok(if *negated { p.negate() } else { p })
        }
        // `x IS TRUE` is a two-valued test: a NULL is not TRUE. `x = TRUE AND x IS NOT NULL` is
        // FALSE on NULL where `x = TRUE` alone would be UNKNOWN.
        Expr::IsBool {
            expr,
            value: Some(wanted),
            negated,
        } => {
            let subject = term(expr, cols)?;
            let p = Predicate::all([
                Predicate::eq(subject.clone(), lit(*wanted)),
                Predicate::is_not_null(subject),
            ]);
            Ok(if *negated { p.negate() } else { p })
        }
        Expr::IsBool { value: None, .. } => Err(unsupported("IS UNKNOWN")),
        // A bare boolean column in a condition: TRUE exactly when the column is TRUE.
        e @ (Expr::Identifier(_) | Expr::CompoundIdentifier(_)) => {
            Ok(Predicate::eq(col(column_name(e, cols)?), lit(true)))
        }
        other => Err(unsupported(kind(other))),
    }
}

/// The conjunction of `parts`, `TRUE` when there are none.
pub(crate) fn conjunction(parts: &[&Expr], cols: &Columns<'_>) -> Result<Predicate, Decline> {
    let mut translated = Vec::with_capacity(parts.len());
    for part in parts {
        translated.push(translate(part, cols)?);
    }
    Ok(match translated.len() {
        0 => Predicate::True,
        1 => translated.remove(0),
        _ => Predicate::all(translated),
    })
}

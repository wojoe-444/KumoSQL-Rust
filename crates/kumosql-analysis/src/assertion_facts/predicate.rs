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

use kumosql_facts::{Column, Predicate};
use kumosql_pipeline::fact_propagation::{
    translate_predicate, PredicateDecline, PredicateTranslateOptions,
};
use kumosql_sql::ast::{Expr, Literal};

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

const PREDICATE_OPTIONS: PredicateTranslateOptions = PredicateTranslateOptions {
    allow_is_bool: true,
    allow_bare_bool: true,
    allow_empty_in: true,
    allow_hex_int: true,
    allow_arith: true,
};

/// The condition `e` as a fact predicate, with the same truth value on every row.
pub(crate) fn translate(e: &Expr, cols: &Columns<'_>) -> Result<Predicate, Decline> {
    translate_predicate(e, PREDICATE_OPTIONS, &mut |expr| column_name(expr, cols)).map_err(
        |decline| match decline {
            PredicateDecline::Column(d) => d,
            PredicateDecline::Unsupported(what) => unsupported(what),
        },
    )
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

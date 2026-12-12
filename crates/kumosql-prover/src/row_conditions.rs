//! Scoped row conditions in predicate and expression proofs.
//!
//! A [`RowCondition`] says that in every row of a table where `scope` is TRUE, `predicate` is
//! TRUE (or, with [`RowCondition::unknown_permitted`], not FALSE). Ranges (`amount >= 0`),
//! enums (`status IN ('open', 'closed')`), cross-column inequalities (`start_date <= end_date`)
//! and guarded nullability (`status = 'paid'` implies `paid_at IS NOT NULL`) are all row
//! conditions. They are declared in [`TableSchema::row_conditions`](crate::schema::TableSchema)
//! (for example by `kumosql-contracts`, from admitted `row_predicate` facts) and read by the
//! equivalence prover:
//!
//! * a `WHERE`, `ON`, `HAVING` or `QUALIFY` filter that differs between two queries is proven to
//!   keep the same rows (filter absorption: `WHERE status = 'paid' AND paid_at IS NOT NULL` keeps
//!   what `WHERE status = 'paid'` keeps);
//! * a select-list expression that differs is proven to be the same value in every row that
//!   reaches it (unreachable `CASE`/`IF` arms, `COALESCE` that cannot fall through, conditional
//!   NOT NULL), with the query's own `WHERE` clause as a premise;
//! * `SAFE_DIVIDE(a, b)` is read as `a / b` only when `b` is never zero **and** both operands are
//!   INT64 columns or integer literals, so the division can neither raise nor overflow.
//!
//! # What a proof may rely on
//!
//! * **TRUE versus UNKNOWN.** A condition read from a `CHECK` or a Dataform `rowConditions`
//!   assertion normally accepts UNKNOWN: a row with `amount IS NULL` passes `amount >= 0`.
//!   Declare it with [`RowCondition::unknown_permitted`] and the prover only learns "not FALSE";
//!   by default it learns the stronger "TRUE". Choosing the stronger reading for a check that
//!   permits UNKNOWN is an unsound declaration, so [`RowCondition::check_sql`] returns the
//!   zero-row query that matches the reading exactly.
//! * **Scope.** A condition applies to the rows a proof can show are in scope. It is read as the
//!   implication `scope => predicate` over one row, never as an unconditional fact, so a
//!   condition about `status = 'paid'` says nothing about `status = 'refunded'` or about a row
//!   whose status is unconstrained.
//! * **Outer joins.** A table an outer join may null-extend can show a row with every column
//!   NULL, which satisfies no condition. For such an alias the condition is read only where a
//!   column the table declares `NOT NULL` is not NULL (so the row is a real one). A table with no
//!   NOT NULL column gives the proof nothing to tell real rows from null-extended ones: the
//!   condition is not applied and [`PredicateFacts::inapplicable`] says why.
//! * **Errors.** A proof that rests on a row condition is restricted to expressions that cannot
//!   raise a runtime error (columns, literals, comparisons, `AND`/`OR`/`NOT`, `IS` tests, `IN`
//!   lists, `BETWEEN`, `CASE`, `IF`, `COALESCE`, `IFNULL`), so dropping or reordering a part of
//!   an expression cannot hide an error. Arithmetic, casts and other function calls are outside
//!   the fragment, except the `SAFE_DIVIDE` rule above.
//! * **Volatility.** Nothing outside that fragment is read, so `RAND()` and friends never take
//!   part (and the prover refuses nondeterministic queries before it gets here).
//!
//! Every conclusion lists the exact conditions it used: the minimal subset of the declared
//! conditions that still lets the proof go through (found by dropping each in turn).
//!
//! Conditions about a derived table, CTE or subquery alias are not read: only base tables of the
//! schema carry them.

use kumosql_sql::ast::*;
use kumosql_sql::printer::expr_to_sql;
use serde::{Deserialize, Serialize};

use crate::logic::{filter_equivalent, never_true, value_equivalent, Decision};
use crate::logic::{PredicateFacts, RowAxiom};
use crate::schema::TableSchema;
use crate::util::quote_path;

/// Why a [`RowCondition`] cannot be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RowConditionError {
    /// The scope or predicate is not a SQL expression.
    #[error("the {0} does not parse as a SQL expression")]
    Parse(&'static str),
    /// The scope or predicate uses a construct outside the supported fragment.
    #[error("the {part} uses {what}, which a row condition cannot")]
    Unsupported {
        /// `scope` or `predicate`.
        part: &'static str,
        /// The construct.
        what: String,
    },
}

/// In every row of a table where `scope` is TRUE, `predicate` is TRUE (or not FALSE).
///
/// Columns are written bare (`status`, not `o.status`) and name columns of the table the
/// condition is declared on. The text is parsed when it is used, so a condition read from JSON
/// that is outside the supported fragment is reported and left out, never guessed at.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RowCondition {
    /// What this condition is called in the assumptions of a proof that uses it.
    pub label: String,
    /// A predicate over the table's columns; the condition is about the rows where it is TRUE.
    /// `None` is every row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// The predicate each in-scope row satisfies.
    pub predicate: String,
    /// `true`: a row only has to not make the predicate FALSE (UNKNOWN passes), as a SQL `CHECK`
    /// or a Dataform `rowConditions` assertion behaves.
    #[serde(default)]
    pub unknown_permitted: bool,
}

impl RowCondition {
    /// A condition that requires the predicate to be TRUE in every in-scope row.
    pub fn new(
        label: impl Into<String>,
        scope: Option<&str>,
        predicate: &str,
    ) -> Result<Self, RowConditionError> {
        let expression = |text: &str, part| {
            let input =
                crate::sqlx::Input::new(text).map_err(|_| RowConditionError::Parse(part))?;
            if input.interpolated() {
                return Err(RowConditionError::Unsupported {
                    part,
                    what: "an uncompiled Dataform expression".into(),
                });
            }
            Ok(input.sql.into_owned())
        };
        let condition = RowCondition {
            label: label.into(),
            scope: scope.map(|s| expression(s, "scope")).transpose()?,
            predicate: expression(predicate, "predicate")?,
            unknown_permitted: false,
        };
        condition.parts()?;
        Ok(condition)
    }

    /// The same condition, but UNKNOWN passes: only FALSE is forbidden.
    pub fn unknown_permitted(mut self) -> Self {
        self.unknown_permitted = true;
        self
    }

    /// The zero-row query that holds exactly when the condition holds on `table`: it selects the
    /// in-scope rows whose predicate is not TRUE (or, for [`unknown_permitted`](Self::unknown_permitted),
    /// is FALSE). The rows themselves are never selected, only a constant.
    pub fn check_sql(&self, table: &str) -> String {
        let violated = if self.unknown_permitted {
            format!("({}) IS FALSE", self.predicate)
        } else {
            format!("({}) IS NOT TRUE", self.predicate)
        };
        let scope = match &self.scope {
            Some(s) => format!("({s}) AND "),
            None => String::new(),
        };
        format!(
            "SELECT 1 AS violation FROM {} WHERE {scope}{violated}",
            quote_path(table)
        )
    }

    /// The condition in words, for assumptions.
    pub fn describe(&self, table: &str) -> String {
        let reading = if self.unknown_permitted {
            "is not FALSE"
        } else {
            "is TRUE"
        };
        let scope = match &self.scope {
            Some(s) => format!("where {s} "),
            None => String::new(),
        };
        format!(
            "row condition `{}` on {table}: every row {scope}has ({}) {reading} (declared)",
            self.label, self.predicate
        )
    }

    fn parts(&self) -> Result<(Option<Expr>, Expr), RowConditionError> {
        let scope = match &self.scope {
            Some(text) => {
                let e =
                    kumosql_sql::parse_expr(text).map_err(|_| RowConditionError::Parse("scope"))?;
                check_fragment(&e, "scope")?;
                Some(e)
            }
            None => None,
        };
        let predicate = kumosql_sql::parse_expr(&self.predicate)
            .map_err(|_| RowConditionError::Parse("predicate"))?;
        check_fragment(&predicate, "predicate")?;
        Ok((scope, predicate))
    }

    /// The premise for the alias `alias` of `table`, or why it cannot be applied.
    fn axiom(
        &self,
        table: &str,
        alias: &str,
        schema: &TableSchema,
        null_extended: bool,
    ) -> Result<RowAxiom, String> {
        let (scope, predicate) = self.parts().map_err(|e| e.to_string())?;
        let present_when = if null_extended {
            let witness = schema
                .not_null
                .iter()
                .find(|c| !c.is_empty())
                .ok_or_else(|| {
                    format!(
                        "{alias} may be null-extended by an outer join and {table} declares no NOT NULL column to tell a real row from a null-extended one"
                    )
                })?;
            Some(Expr::IsNull {
                expr: Box::new(column(alias, witness)),
                negated: true,
            })
        } else {
            None
        };
        let bind = |e: &Expr| {
            rebuild(e, &mut |node| match node {
                Expr::Identifier(i) => Ok(Some(column(alias, &i.value))),
                Expr::CompoundIdentifier(_) => Err("a qualified column".to_owned()),
                _ => Ok(None),
            })
        };
        Ok(RowAxiom {
            label: Some(self.describe(table)),
            scope: scope.map(|s| bind(&s)).transpose()?,
            predicate: bind(&predicate)?,
            unknown_permitted: self.unknown_permitted,
            present_when,
        })
    }
}

fn column(alias: &str, name: &str) -> Expr {
    Expr::CompoundIdentifier(vec![Ident::new(alias), Ident::new(name.to_lowercase())])
}

/// Reads the conditions of `table` for the alias `alias` into `facts`. An alias an outer join
/// may null-extend gets guarded premises (or none, with a note).
pub(crate) fn add_axioms(
    facts: &mut PredicateFacts,
    table_key: &str,
    alias: &str,
    table: &TableSchema,
    null_extended: bool,
) {
    for condition in &table.row_conditions {
        match condition.axiom(table_key, alias, table, null_extended) {
            Ok(axiom) => facts.row_axioms.push(axiom),
            Err(why) => facts.inapplicable.push(format!(
                "{} was not applied: {why}",
                condition.describe(table_key)
            )),
        }
    }
}

// ------------------------------------------------------------------- the supported fragment

fn check_fragment(e: &Expr, part: &'static str) -> Result<(), RowConditionError> {
    rebuild(e, &mut |node| match node {
        // a row condition does not divide: the check would have to know it never raises
        Expr::BinaryOp {
            op: BinaryOperator::Divide,
            ..
        } => Err("division".to_owned()),
        Expr::Function(f) if f.upper_name() == "SAFE_DIVIDE" => Err("SAFE_DIVIDE".to_owned()),
        _ => Ok(None),
    })
    .map(|_| ())
    .map_err(|what| RowConditionError::Unsupported { part, what })
}

/// Rebuilds `e` node by node over the fragment row conditions and proofs read: columns,
/// literals, parentheses, unary `NOT`/`-`/`+`, `AND`, `OR`, comparisons, `+`, `-`, `*`, `/`,
/// `IS [NOT] NULL`, `IS [NOT] TRUE|FALSE|UNKNOWN`, `IS [NOT] DISTINCT FROM`, `IN (list)`,
/// `BETWEEN`, `CASE`, and `IF`, `COALESCE`, `IFNULL`, `SAFE_DIVIDE` calls.
///
/// `visit` sees every node first and may replace it (`Ok(Some)`), keep going (`Ok(None)`) or
/// refuse (`Err(what)`). Anything outside the fragment is refused with its name.
fn rebuild(
    e: &Expr,
    visit: &mut dyn FnMut(&Expr) -> Result<Option<Expr>, String>,
) -> Result<Expr, String> {
    if let Some(replacement) = visit(e)? {
        return Ok(replacement);
    }
    let mut go = |x: &Expr| rebuild(x, visit);
    Ok(match e {
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => e.clone(),
        Expr::Literal(Literal::Interval(_)) => return Err("an interval literal".to_owned()),
        Expr::Literal(_) => e.clone(),
        Expr::Nested(inner) => Expr::Nested(Box::new(go(inner)?)),
        Expr::UnaryOp {
            op: op @ (UnaryOperator::Not | UnaryOperator::Minus | UnaryOperator::Plus),
            expr,
        } => Expr::UnaryOp {
            op: *op,
            expr: Box::new(go(expr)?),
        },
        Expr::BinaryOp { left, op, right }
            if matches!(
                op,
                BinaryOperator::And
                    | BinaryOperator::Or
                    | BinaryOperator::Eq
                    | BinaryOperator::NotEq
                    | BinaryOperator::Lt
                    | BinaryOperator::LtEq
                    | BinaryOperator::Gt
                    | BinaryOperator::GtEq
                    | BinaryOperator::Plus
                    | BinaryOperator::Minus
                    | BinaryOperator::Multiply
                    | BinaryOperator::Divide
            ) =>
        {
            Expr::BinaryOp {
                left: Box::new(go(left)?),
                op: *op,
                right: Box::new(go(right)?),
            }
        }
        Expr::IsNull { expr, negated } => Expr::IsNull {
            expr: Box::new(go(expr)?),
            negated: *negated,
        },
        Expr::IsBool {
            expr,
            value,
            negated,
        } => Expr::IsBool {
            expr: Box::new(go(expr)?),
            value: *value,
            negated: *negated,
        },
        Expr::IsDistinctFrom {
            left,
            right,
            negated,
        } => Expr::IsDistinctFrom {
            left: Box::new(go(left)?),
            right: Box::new(go(right)?),
            negated: *negated,
        },
        Expr::InList {
            expr,
            list,
            negated,
        } => Expr::InList {
            expr: Box::new(go(expr)?),
            list: list.iter().map(&mut go).collect::<Result<_, _>>()?,
            negated: *negated,
        },
        Expr::Between {
            expr,
            negated,
            low,
            high,
        } => Expr::Between {
            expr: Box::new(go(expr)?),
            negated: *negated,
            low: Box::new(go(low)?),
            high: Box::new(go(high)?),
        },
        Expr::Case {
            operand,
            branches,
            else_result,
        } => Expr::Case {
            operand: operand.as_ref().map(|o| go(o)).transpose()?.map(Box::new),
            branches: branches
                .iter()
                .map(|b| {
                    Ok(CaseWhen {
                        condition: go(&b.condition)?,
                        result: go(&b.result)?,
                    })
                })
                .collect::<Result<_, String>>()?,
            else_result: else_result
                .as_ref()
                .map(|x| go(x))
                .transpose()?
                .map(Box::new),
        },
        Expr::Function(f)
            if matches!(
                f.upper_name().as_str(),
                "COALESCE" | "IFNULL" | "IF" | "SAFE_DIVIDE"
            ) && f.over.is_none()
                && !f.distinct
                && f.null_treatment.is_none()
                && f.having.is_none()
                && f.order_by.is_empty()
                && f.limit.is_none() =>
        {
            let mut args = Vec::new();
            for a in &f.args {
                match a {
                    FunctionArg::Expr(x) => args.push(go(x)?),
                    _ => return Err(format!("an argument of {}", f.upper_name())),
                }
            }
            Expr::Function(Box::new(Function {
                args: args.into_iter().map(FunctionArg::Expr).collect(),
                ..(**f).clone()
            }))
        }
        Expr::Function(f) => return Err(format!("the function {}", f.upper_name())),
        other => return Err(format!("`{}`", short(&expr_to_sql(other)))),
    })
}

fn short(sql: &str) -> String {
    let flat: String = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > 40 {
        let head: String = flat.chars().take(40).collect();
        format!("{head}...")
    } else {
        flat
    }
}

/// Whether evaluating `e` can never raise a runtime error, so a proof may drop, reorder or
/// replace parts of it. `division` allows `/` and `SAFE_DIVIDE` (the caller has proven them).
fn error_free(e: &Expr, division: bool) -> bool {
    let all = |xs: &[&Expr]| xs.iter().all(|x| error_free(x, division));
    match e {
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => true,
        Expr::Literal(Literal::Interval(_)) => false,
        Expr::Literal(_) => true,
        Expr::Nested(x) => error_free(x, division),
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => error_free(expr, division),
        // `-x` overflows for the smallest INT64
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => matches!(
            expr.unnested(),
            Expr::Literal(Literal::Int(_) | Literal::Float(_))
        ),
        Expr::BinaryOp { left, op, right } => match op {
            BinaryOperator::And
            | BinaryOperator::Or
            | BinaryOperator::Eq
            | BinaryOperator::NotEq
            | BinaryOperator::Lt
            | BinaryOperator::LtEq
            | BinaryOperator::Gt
            | BinaryOperator::GtEq => all(&[left, right]),
            BinaryOperator::Divide => division && all(&[left, right]),
            _ => false,
        },
        Expr::IsNull { expr, .. } | Expr::IsBool { expr, .. } => error_free(expr, division),
        Expr::IsDistinctFrom { left, right, .. } => all(&[left, right]),
        Expr::InList { expr, list, .. } => {
            error_free(expr, division) && list.iter().all(|x| error_free(x, division))
        }
        Expr::Between {
            expr, low, high, ..
        } => all(&[expr, low, high]),
        Expr::Case {
            operand,
            branches,
            else_result,
        } => {
            operand.as_ref().is_none_or(|o| error_free(o, division))
                && branches
                    .iter()
                    .all(|b| error_free(&b.condition, division) && error_free(&b.result, division))
                && else_result.as_ref().is_none_or(|x| error_free(x, division))
        }
        Expr::Function(f) => {
            let name = f.upper_name();
            let plain = f.over.is_none()
                && !f.distinct
                && f.null_treatment.is_none()
                && f.having.is_none()
                && f.order_by.is_empty()
                && f.limit.is_none();
            let args_ok = || {
                f.args.iter().all(|a| match a {
                    FunctionArg::Expr(x) => error_free(x, division),
                    _ => false,
                })
            };
            match name.as_str() {
                "COALESCE" | "IFNULL" | "IF" => plain && args_ok(),
                // never raises: an error inside the call gives NULL (its operands are checked
                // by `plain_operand` before the rule reads it as `/`)
                "SAFE_DIVIDE" => division && plain && args_ok(),
                _ => false,
            }
        }
        _ => false,
    }
}

// --------------------------------------------------------------------------- SAFE_DIVIDE

/// A column read as a declared INT64, or an integer literal.
fn int_operand(e: &Expr, facts: &PredicateFacts) -> bool {
    match e.unnested() {
        Expr::Literal(Literal::Int(_)) => true,
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
            facts.integer.contains(&expr_to_sql(e.unnested()))
        }
        _ => false,
    }
}

/// `SAFE_DIVIDE(a, b)` and `a / b` read as one: both operands are INT64 columns or integer
/// literals (so the result is a FLOAT64 that cannot overflow) and `b = 0` is never TRUE under
/// `facts` (a NULL operand gives NULL either way). A `/` written by the user that does not meet
/// this makes the expression unreadable (it can raise); a `SAFE_DIVIDE` that does not meet it is
/// left as it is.
fn normalize_division(
    e: &Expr,
    facts: &PredicateFacts,
    notes: &mut Vec<String>,
) -> Result<Expr, String> {
    rebuild(e, &mut |node| {
        let (a, b, written): (Expr, Expr, bool) = match node {
            Expr::BinaryOp {
                left,
                op: BinaryOperator::Divide,
                right,
            } => ((**left).clone(), (**right).clone(), true),
            Expr::Function(f) if f.upper_name() == "SAFE_DIVIDE" && f.args.len() == 2 => {
                match (&f.args[0], &f.args[1]) {
                    (FunctionArg::Expr(a), FunctionArg::Expr(b)) => (a.clone(), b.clone(), false),
                    _ => return Ok(None),
                }
            }
            _ => return Ok(None),
        };
        let readable = int_operand(&a, facts) && int_operand(&b, facts);
        let zero = Expr::binary(
            b.unnested().clone(),
            BinaryOperator::Eq,
            Expr::Literal(Literal::Int("0".into())),
        );
        let nonzero = readable && never_true(&zero, facts).holds();
        if !nonzero {
            return if written {
                Err(format!(
                    "`{}` can raise (its operands are not both INT64 columns or literals, or the denominator can be zero)",
                    short(&expr_to_sql(node))
                ))
            } else {
                Ok(None)
            };
        }
        let divide = Expr::binary(
            a.unnested().clone(),
            BinaryOperator::Divide,
            b.unnested().clone(),
        );
        if !written {
            let note = format!(
                "`{}` is read as `{}`: both operands are INT64 (declared types or literals), so the division cannot overflow, and `{}` is never TRUE, so it cannot divide by zero",
                short(&expr_to_sql(node)),
                short(&expr_to_sql(&divide)),
                short(&expr_to_sql(&zero)),
            );
            if !notes.contains(&note) {
                notes.push(note);
            }
        }
        Ok(Some(divide))
    })
}

// -------------------------------------------------------------------------------- proofs

/// What a pair proof rests on.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct PairProof {
    /// The row conditions it used (the minimal set found), as [`RowCondition::describe`] words.
    pub premises: Vec<String>,
    /// Division reads it made, with their reasons.
    pub notes: Vec<String>,
}

/// The types a value expression can take, by what its result positions (the arms of `CASE`,
/// `IF` and `COALESCE`, or the expression itself) are made of: a column's declared type (or the
/// column itself when it is undeclared), `FLOAT64`/`NUMERIC`/... for a literal of that kind, `BOOL` for
/// a predicate. An integer or string literal and `NULL` coerce to the type of what they sit beside, so they only
/// count when nothing else is there.
///
/// Dropping an unreachable arm must not change the type a query returns: `CASE WHEN dead THEN 2.5
/// ELSE 1 END` is a `FLOAT64`, `1` is an `INT64`. Two expressions are compared as values only when
/// these sets are equal; `None` when a result position is something the check does not read.
fn value_types(e: &Expr, facts: &PredicateFacts) -> Option<std::collections::BTreeSet<String>> {
    fn go(
        e: &Expr,
        facts: &PredicateFacts,
        out: &mut std::collections::BTreeSet<String>,
        loose: &mut std::collections::BTreeSet<String>,
    ) -> Option<()> {
        match e.unnested() {
            Expr::Literal(Literal::Null) => {}
            Expr::Literal(Literal::Int(_)) => {
                loose.insert("INT64".into());
            }
            Expr::Literal(Literal::Float(_)) => {
                out.insert("FLOAT64".into());
            }
            Expr::Literal(Literal::Numeric(_)) => {
                out.insert("NUMERIC".into());
            }
            Expr::Literal(Literal::BigNumeric(_)) => {
                out.insert("BIGNUMERIC".into());
            }
            Expr::Literal(Literal::String(_)) => {
                loose.insert("STRING".into());
            }
            Expr::Literal(Literal::Bool(_)) => {
                out.insert("BOOL".into());
            }
            Expr::Literal(Literal::Date(_)) => {
                out.insert("DATE".into());
            }
            Expr::Literal(Literal::Datetime(_)) => {
                out.insert("DATETIME".into());
            }
            Expr::Literal(Literal::Timestamp(_)) => {
                out.insert("TIMESTAMP".into());
            }
            Expr::Literal(_) => return None,
            id @ (Expr::Identifier(_) | Expr::CompoundIdentifier(_)) => {
                let key = expr_to_sql(id);
                out.insert(match facts.types.get(&key) {
                    Some(t) => t.clone(),
                    None => format!("?{key}"),
                });
            }
            Expr::Case {
                branches,
                else_result,
                ..
            } => {
                for b in branches {
                    go(&b.result, facts, out, loose)?;
                }
                if let Some(x) = else_result {
                    go(x, facts, out, loose)?;
                }
            }
            Expr::Function(f) if matches!(f.upper_name().as_str(), "IF") && f.args.len() == 3 => {
                for a in &f.args[1..] {
                    match a {
                        FunctionArg::Expr(x) => go(x, facts, out, loose)?,
                        _ => return None,
                    }
                }
            }
            Expr::Function(f) if matches!(f.upper_name().as_str(), "COALESCE" | "IFNULL") => {
                for a in &f.args {
                    match a {
                        FunctionArg::Expr(x) => go(x, facts, out, loose)?,
                        _ => return None,
                    }
                }
            }
            // a read division is a FLOAT64 whatever the (INT64) operands
            Expr::BinaryOp {
                op: BinaryOperator::Divide,
                ..
            } => {
                out.insert("FLOAT64".into());
            }
            Expr::BinaryOp {
                op:
                    BinaryOperator::And
                    | BinaryOperator::Or
                    | BinaryOperator::Eq
                    | BinaryOperator::NotEq
                    | BinaryOperator::Lt
                    | BinaryOperator::LtEq
                    | BinaryOperator::Gt
                    | BinaryOperator::GtEq,
                ..
            }
            | Expr::IsNull { .. }
            | Expr::IsBool { .. }
            | Expr::IsDistinctFrom { .. }
            | Expr::InList { .. }
            | Expr::Between { .. }
            | Expr::UnaryOp {
                op: UnaryOperator::Not,
                ..
            } => {
                out.insert("BOOL".into());
            }
            Expr::UnaryOp {
                op: UnaryOperator::Minus,
                expr,
            } => go(expr, facts, out, loose)?,
            _ => return None,
        }
        Some(())
    }
    let mut out = std::collections::BTreeSet::new();
    let mut loose = std::collections::BTreeSet::new();
    go(e, facts, &mut out, &mut loose)?;
    if out.is_empty() {
        out = loose;
    }
    Some(out)
}

// Prove a fallback unreachable without distributing comparisons over untyped
// COALESCE or changing the common type of a CASE.
fn redundant_fallback(a: &Expr, b: &Expr, facts: &PredicateFacts) -> bool {
    let (value, column, guard) = match (a.unnested(), b.unnested()) {
        (
            Expr::Case {
                operand: None,
                branches,
                else_result,
            },
            other,
        ) if branches.len() == 1 => {
            let arm = &branches[0];
            if matches!(other, Expr::Literal(Literal::Float(_)))
                && matches!(arm.result, Expr::Literal(Literal::Float(_)))
                && else_result.as_deref() == Some(other)
            {
                return never_true(&arm.condition, facts).holds();
            }
            let column = match other {
                Expr::Case {
                    operand: None,
                    branches: rhs,
                    else_result: fallback,
                } if rhs.len() == 1
                    && rhs[0].condition == arm.condition
                    && fallback.is_none()
                    && else_result.is_none() =>
                {
                    &rhs[0].result
                }
                _ if else_result.as_deref() == Some(other) => other,
                _ => return false,
            };
            (arm.result.unnested(), column, Some(&arm.condition))
        }
        (value, column) => (value, column, None),
    };
    let Expr::Function(f) = value else {
        return false;
    };
    let [FunctionArg::Expr(first), FunctionArg::Expr(last)] = f.args.as_slice() else {
        return false;
    };
    if !matches!(f.upper_name().as_str(), "COALESCE" | "IFNULL")
        || !matches!(column, Expr::Identifier(_) | Expr::CompoundIdentifier(_))
        || first != column
        || !matches!(last, Expr::Literal(Literal::Int(_) | Literal::String(_)))
    {
        return false;
    }
    let null = Expr::IsNull {
        expr: Box::new(column.clone()),
        negated: false,
    };
    let selected = match guard {
        Some(g) => Expr::binary(g.clone(), BinaryOperator::And, null),
        None => null,
    };
    never_true(&selected, facts).holds()
}

fn attempt(a: &Expr, b: &Expr, is_filter: bool, facts: &PredicateFacts) -> Option<Vec<String>> {
    let mut notes = Vec::new();
    let a = normalize_division(a, facts, &mut notes).ok()?;
    let b = normalize_division(b, facts, &mut notes).ok()?;
    if !error_free(&a, true) || !error_free(&b, true) {
        return None;
    }
    if !is_filter && value_types(&a, facts)? != value_types(&b, facts)? {
        return None;
    }
    if !is_filter
        && (a == b || redundant_fallback(&a, &b, facts) || redundant_fallback(&b, &a, facts))
    {
        return Some(notes);
    }
    let decision = if is_filter {
        filter_equivalent(&a, &b, facts)
    } else {
        value_equivalent(&a, &b, facts)
    };
    matches!(decision, Decision::Holds).then_some(notes)
}

/// Proves that `a` and `b` keep the same rows (`is_filter`) or are the same value in every row,
/// from the row conditions and types in `facts`, without being able to raise a runtime error;
/// `None` when it cannot. The premises are minimal: no listed condition can be dropped.
pub(crate) fn prove_pair(
    a: &Expr,
    b: &Expr,
    is_filter: bool,
    facts: &PredicateFacts,
) -> Option<PairProof> {
    attempt(a, b, is_filter, facts)?;
    let mut keep: Vec<RowAxiom> = facts.row_axioms.clone();
    // drop every condition the proof can do without, last first
    if keep.len() <= 48 {
        let mut i = keep.len();
        while i > 0 {
            i -= 1;
            let mut trial = facts.clone();
            trial.row_axioms = keep.clone();
            trial.row_axioms.remove(i);
            if attempt(a, b, is_filter, &trial).is_some() {
                keep.remove(i);
            }
        }
    }
    // conditions that no row can satisfy together make every claim about a row hold vacuously:
    // such a proof says nothing, so it is not offered (inconsistent contracts are refused
    // earlier, at admission; this guards direct schema use)
    if vacuous(&keep) {
        return None;
    }
    let mut final_facts = facts.clone();
    final_facts.row_axioms = keep.clone();
    let notes = attempt(a, b, is_filter, &final_facts)?;
    let mut premises = Vec::new();
    for axiom in &keep {
        if let Some(label) = &axiom.label {
            if !premises.contains(label) {
                premises.push(label.clone());
            }
        }
    }
    Some(PairProof { premises, notes })
}

/// Whether the declared conditions among `axioms` cannot all hold of one row.
fn vacuous(axioms: &[RowAxiom]) -> bool {
    let declared: Vec<RowAxiom> = axioms
        .iter()
        .filter(|a| a.label.is_some())
        .cloned()
        .collect();
    if declared.is_empty() {
        return false;
    }
    let mut probe: Option<Expr> = None;
    for axiom in &declared {
        let mut exprs: Vec<&Expr> = vec![&axiom.predicate];
        exprs.extend(axiom.scope.as_ref());
        exprs.extend(axiom.present_when.as_ref());
        for e in exprs {
            crate::util::visit_shallow(e, &mut |x| {
                if matches!(x, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
                    // `x IS NULL OR x IS NOT NULL` is TRUE in every row and mentions the column
                    let both = Expr::binary(
                        Expr::IsNull {
                            expr: Box::new(x.clone()),
                            negated: false,
                        },
                        BinaryOperator::Or,
                        Expr::IsNull {
                            expr: Box::new(x.clone()),
                            negated: true,
                        },
                    );
                    probe = Some(match probe.take() {
                        Some(p) => Expr::binary(p, BinaryOperator::And, both),
                        None => both,
                    });
                }
            });
        }
    }
    let Some(probe) = probe else { return false };
    let facts = PredicateFacts {
        row_axioms: declared,
        ..PredicateFacts::default()
    };
    // "never TRUE" of a tautology holds only when no row satisfies the axioms
    never_true(&probe, &facts).holds()
}

/// Whether a select-list expression may be compared value by value: no aggregate, window call
/// or subquery.
pub(crate) fn projection_eligible(e: &Expr) -> bool {
    !crate::util::contains_aggregate(e)
        && !crate::util::contains_window(e)
        && !crate::util::contains_subquery(e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kumosql_sql::parse_expr;

    fn p(s: &str) -> Expr {
        parse_expr(s).expect("parses")
    }

    fn facts_with(axioms: Vec<RowAxiom>) -> PredicateFacts {
        PredicateFacts {
            row_axioms: axioms,
            ..PredicateFacts::default()
        }
    }

    fn axiom(label: &str, scope: Option<&str>, pred: &str, permitted: bool) -> RowAxiom {
        RowAxiom {
            label: Some(label.to_owned()),
            scope: scope.map(p),
            predicate: p(pred),
            unknown_permitted: permitted,
            present_when: None,
        }
    }

    #[test]
    fn conditions_outside_the_fragment_are_refused() {
        assert!(RowCondition::new("c", None, "amount >= 0").is_ok());
        assert!(RowCondition::new("c", Some("status = 'paid'"), "paid_at IS NOT NULL").is_ok());
        for bad in [
            "amount / qty > 1",
            "SAFE_DIVIDE(amount, qty) > 1",
            "amount IN (SELECT 1)",
            "EXISTS (SELECT 1)",
            "created <= CURRENT_DATE()",
            "RAND() < 0.5",
            "name LIKE 'a%'",
            "CAST(a AS INT64) > 1",
            "SUM(a) > 1",
            "a > @param",
        ] {
            assert!(
                matches!(
                    RowCondition::new("c", None, bad),
                    Err(RowConditionError::Unsupported { .. } | RowConditionError::Parse(_))
                ),
                "{bad}"
            );
        }
        assert!(matches!(
            RowCondition::new("c", Some("a +"), "a > 0"),
            Err(RowConditionError::Parse("scope"))
        ));
    }

    #[test]
    fn check_sql_matches_the_reading() {
        let strict =
            RowCondition::new("c", Some("status = 'paid'"), "paid_at IS NOT NULL").expect("valid");
        assert_eq!(
            strict.check_sql("sales.orders"),
            "SELECT 1 AS violation FROM `sales.orders` WHERE (status = 'paid') AND (paid_at IS NOT NULL) IS NOT TRUE"
        );
        let lenient = RowCondition::new("c", None, "amount >= 0")
            .expect("valid")
            .unknown_permitted();
        assert!(lenient
            .check_sql("orders")
            .ends_with("WHERE (amount >= 0) IS FALSE"));
    }

    #[test]
    fn unknown_permitting_conditions_only_forbid_false() {
        let lenient = facts_with(vec![axiom("c", None, "t.amount >= 0", true)]);
        // NULL passes the check: the filter still rejects NULL rows
        assert!(prove_pair(&p("t.amount >= 0"), &p("TRUE"), true, &lenient).is_none());
        // ... but it removes the negative rows
        assert!(prove_pair(&p("t.amount < 0"), &p("FALSE"), true, &lenient).is_some());
        assert!(prove_pair(
            &p("t.amount IS NULL OR t.amount >= 0"),
            &p("TRUE"),
            true,
            &lenient
        )
        .is_some());
        // required TRUE: every row passes, so the filter rejects nothing
        let strict = facts_with(vec![axiom("c", None, "t.amount >= 0", false)]);
        assert!(prove_pair(&p("t.amount >= 0"), &p("TRUE"), true, &strict).is_some());
        // the TRUE reading excludes NULL amounts altogether
        assert!(prove_pair(&p("t.amount IS NULL"), &p("FALSE"), true, &strict).is_some());
    }

    #[test]
    fn scope_decides_where_a_condition_applies() {
        let facts = facts_with(vec![axiom(
            "paid",
            Some("o.status = 'paid'"),
            "o.paid_at IS NOT NULL",
            false,
        )]);
        let guarded =
            p("CASE WHEN o.status = 'paid' THEN COALESCE(o.paid_at, 0) ELSE o.paid_at END");
        let plain = p("o.paid_at");
        let proof = prove_pair(&guarded, &plain, false, &facts).expect("the arm is in scope");
        assert_eq!(proof.premises.len(), 1);
        // outside the scope the premise says nothing
        let unscoped = p("COALESCE(o.paid_at, 0)");
        assert!(prove_pair(&unscoped, &plain, false, &facts).is_none());
        let other =
            p("CASE WHEN o.status = 'refunded' THEN COALESCE(o.paid_at, 0) ELSE o.paid_at END");
        assert!(prove_pair(&other, &plain, false, &facts).is_none());
    }

    #[test]
    fn conditions_no_row_can_satisfy_together_are_vacuous() {
        let low = axiom("low", None, "t.amount < 0", false);
        let high = axiom("high", None, "t.amount > 10", false);
        assert!(vacuous(&[low.clone(), high.clone()]));
        assert!(!vacuous(std::slice::from_ref(&low)));
        // scoped conditions on different rows do not contradict each other
        let a = axiom("a", Some("t.s = 'x'"), "t.amount < 0", false);
        let b = axiom("b", Some("t.s = 'y'"), "t.amount > 10", false);
        assert!(!vacuous(&[a, b]));
        // a structural WHERE clause is not a declared condition
        let mut where_false = axiom("w", None, "FALSE", false);
        where_false.label = None;
        assert!(!vacuous(&[low, where_false]));
    }

    #[test]
    fn enum_proofs_do_not_infer_collation_or_ordering() {
        let facts = facts_with(vec![axiom("enum", None, "t.s IN ('open', 'paid')", false)]);
        for condition in ["t.s = 'OPEN'", "t.s < 'a'", "t.s IN ('OPEN', 'PAID')"] {
            assert!(prove_pair(&p(condition), &p("FALSE"), true, &facts).is_none());
        }
        assert!(prove_pair(&p("t.s = 'void'"), &p("FALSE"), true, &facts).is_some());
    }

    #[test]
    fn minimal_premises_drop_unused_conditions() {
        let facts = facts_with(vec![
            axiom("range", None, "t.x >= 0", false),
            axiom("enum", None, "t.y IN ('a', 'b')", false),
        ]);
        let proof = prove_pair(&p("t.x >= 0 AND t.x IS NOT NULL"), &p("TRUE"), true, &facts)
            .expect("range implies it");
        assert_eq!(proof.premises.len(), 1);
        assert!(proof.premises[0].contains("range"));
    }

    #[test]
    fn expressions_that_can_raise_are_not_compared() {
        let facts = facts_with(vec![axiom("c", None, "t.x > 0", false)]);
        // x + 1 can overflow: the proof does not read arithmetic
        assert!(prove_pair(&p("t.x + 1 > 1"), &p("TRUE"), true, &facts).is_none());
        assert!(prove_pair(&p("CAST(t.x AS STRING) = '1'"), &p("t.x = 1"), true, &facts).is_none());
        assert!(!error_free(&p("RAND() > 0.5"), true));
    }

    #[test]
    fn safe_divide_needs_integers_and_a_nonzero_denominator() {
        let mut facts = facts_with(vec![axiom("positive", None, "t.b > 0", false)]);
        facts.integer.insert("t.a".into());
        facts.integer.insert("t.b".into());
        let safe = p("SAFE_DIVIDE(t.a, t.b)");
        let plain = p("t.a / t.b");
        let proof = prove_pair(&safe, &plain, false, &facts).expect("INT64 and b > 0");
        assert_eq!(proof.premises.len(), 1);
        assert_eq!(proof.notes.len(), 1);
        // a denominator that can be zero keeps SAFE_DIVIDE
        let mut zero_ok = facts_with(vec![axiom("nonneg", None, "t.b >= 0", false)]);
        zero_ok.integer.extend(["t.a".into(), "t.b".into()]);
        assert!(prove_pair(&safe, &plain, false, &zero_ok).is_none());
        // a nonzero denominator is not enough when an operand is not INT64
        let mut float_num = facts_with(vec![axiom("positive", None, "t.b > 0", false)]);
        float_num.integer.insert("t.b".into());
        assert!(prove_pair(&safe, &plain, false, &float_num).is_none());
        // NUMERIC operands can overflow in a division
        let mut numeric = float_num.clone();
        numeric.exact.insert("t.a".into());
        assert!(prove_pair(&safe, &plain, false, &numeric).is_none());
        // an expression operand is not read
        assert!(prove_pair(
            &p("SAFE_DIVIDE(t.a + 1, t.b)"),
            &p("(t.a + 1) / t.b"),
            false,
            &facts
        )
        .is_none());
    }
}

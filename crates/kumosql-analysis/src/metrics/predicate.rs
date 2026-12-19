//! Predicates in a normal form two spellings of one condition share: conjunctive normal form over
//! source columns, literals and clauses sorted, duplicates dropped. Works on meaning text
//! (`col:...` tokens), so aliases and names do not matter.

use std::collections::BTreeSet;

use kumosql_pipeline::sqlutil;
use kumosql_pipeline::table_profile::{meaning_text, meaning_tree};
use kumosql_sql::ast::{BinaryOperator, Expr, Literal, UnaryOperator};

/// More clauses than this and a condition is kept as written (distributing `OR` over `AND` can
/// grow exponentially).
const MAX_CLAUSES: usize = 64;

/// One conjunct: literals joined by `OR`.
#[derive(Debug, Clone)]
pub(crate) struct Clause {
    pub text: String,
    pub literals: Vec<Expr>,
    pub tokens: Vec<String>,
}

fn kept_as_written(text: &str) -> Vec<Clause> {
    vec![Clause {
        text: text.to_string(),
        literals: Vec::new(),
        tokens: Vec::new(),
    }]
}

/// The conjuncts of a condition in normal form.
pub(crate) fn clauses_of(text: &str) -> Vec<Clause> {
    if text.starts_with("const:") || text.starts_with("opaque:") {
        return kept_as_written(text);
    }
    let Some((mut tree, tokens)) = meaning_tree(text) else {
        return kept_as_written(text);
    };
    sqlutil::transform_bottom_up(&mut tree, &mut |e| {
        if let Expr::Function(f) = e {
            f.no_parens = false;
        }
    });
    let Some(cnf) = to_cnf(&tree, true) else {
        return vec![Clause {
            text: meaning_text(&tree, &tokens),
            literals: vec![tree],
            tokens,
        }];
    };
    // Each clause as its sorted, distinct literal texts.
    let mut keyed_clauses: Vec<Vec<(String, Expr)>> = cnf
        .into_iter()
        .map(|clause| {
            let mut keyed: Vec<(String, Expr)> = clause
                .into_iter()
                .map(|l| (meaning_text(&l, &tokens), l))
                .collect();
            keyed.sort_by(|a, b| a.0.cmp(&b.0));
            keyed.dedup_by(|a, b| a.0 == b.0);
            keyed
        })
        .collect();
    // Absorption: `a AND (a OR b)` is `a`.
    let sets: Vec<BTreeSet<String>> = keyed_clauses
        .iter()
        .map(|k| k.iter().map(|(t, _)| t.clone()).collect())
        .collect();
    let mut index = 0;
    keyed_clauses.retain(|_| {
        let mine = &sets[index];
        let absorbed = sets
            .iter()
            .enumerate()
            .any(|(other, set)| other != index && set.len() < mine.len() && set.is_subset(mine));
        index += 1;
        !absorbed
    });
    let mut clauses: Vec<Clause> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for keyed in keyed_clauses {
        let text = keyed
            .iter()
            .map(|(t, _)| t.as_str())
            .collect::<Vec<_>>()
            .join(" OR ");
        if seen.insert(text.clone()) {
            clauses.push(Clause {
                text,
                literals: keyed.into_iter().map(|(_, l)| l).collect(),
                tokens: tokens.clone(),
            });
        }
    }
    clauses.sort_by(|a, b| a.text.cmp(&b.text));
    clauses
}

type Cnf = Vec<Vec<Expr>>;

fn product(a: Cnf, b: Cnf) -> Option<Cnf> {
    if a.is_empty() || b.is_empty() {
        // `TRUE OR x` is `TRUE`: no clause.
        return Some(Vec::new());
    }
    if a.len().saturating_mul(b.len()) > MAX_CLAUSES {
        return None;
    }
    let mut out = Vec::new();
    for x in &a {
        for y in &b {
            let mut clause = x.clone();
            clause.extend(y.iter().cloned());
            out.push(clause);
        }
    }
    Some(out)
}

fn concat(mut a: Cnf, b: Cnf) -> Option<Cnf> {
    a.extend(b);
    (a.len() <= MAX_CLAUSES).then_some(a)
}

fn to_cnf(e: &Expr, positive: bool) -> Option<Cnf> {
    match e.unnested() {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            let (l, r) = (to_cnf(left, positive)?, to_cnf(right, positive)?);
            if positive {
                concat(l, r)
            } else {
                product(l, r)
            }
        }
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Or,
            right,
        } => {
            let (l, r) = (to_cnf(left, positive)?, to_cnf(right, positive)?);
            if positive {
                product(l, r)
            } else {
                concat(l, r)
            }
        }
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => to_cnf(expr, !positive),
        Expr::Literal(Literal::Bool(value)) => {
            if *value == positive {
                Some(Vec::new())
            } else {
                Some(vec![vec![Expr::Literal(Literal::Bool(false))]])
            }
        }
        Expr::Between {
            expr,
            negated,
            low,
            high,
        } if positive != *negated => {
            let ge = canon(Expr::binary(
                (**expr).clone(),
                BinaryOperator::GtEq,
                (**low).clone(),
            ));
            let le = canon(Expr::binary(
                (**expr).clone(),
                BinaryOperator::LtEq,
                (**high).clone(),
            ));
            Some(vec![vec![ge], vec![le]])
        }
        other => {
            let literal = if positive {
                canon(other.clone())
            } else {
                negate(other)
            };
            Some(vec![vec![literal]])
        }
    }
}

/// `a < b` as `b > a`, so the order of operands does not depend on how it was written.
fn canon(e: Expr) -> Expr {
    match e {
        Expr::BinaryOp {
            left,
            op: op @ (BinaryOperator::Lt | BinaryOperator::LtEq),
            right,
        } => Expr::BinaryOp {
            left: right,
            op: if op == BinaryOperator::Lt {
                BinaryOperator::Gt
            } else {
                BinaryOperator::GtEq
            },
            right: left,
        },
        other => other,
    }
}

/// The exact complement (three-valued logic included: `NOT (a = b)` is `a != b`, both `NULL` when
/// an operand is).
fn negate(e: &Expr) -> Expr {
    match e {
        Expr::BinaryOp { left, op, right } => {
            let flipped = match op {
                BinaryOperator::Eq => Some(BinaryOperator::NotEq),
                BinaryOperator::NotEq => Some(BinaryOperator::Eq),
                BinaryOperator::Gt => Some(BinaryOperator::LtEq),
                BinaryOperator::GtEq => Some(BinaryOperator::Lt),
                BinaryOperator::Lt => Some(BinaryOperator::GtEq),
                BinaryOperator::LtEq => Some(BinaryOperator::Gt),
                _ => None,
            };
            if let Some(op) = flipped {
                return canon(Expr::BinaryOp {
                    left: left.clone(),
                    op,
                    right: right.clone(),
                });
            }
        }
        Expr::IsNull { expr, negated } => {
            return Expr::IsNull {
                expr: expr.clone(),
                negated: !negated,
            }
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            return Expr::InList {
                expr: expr.clone(),
                list: list.clone(),
                negated: !negated,
            }
        }
        Expr::Between {
            expr,
            negated,
            low,
            high,
        } => {
            return Expr::Between {
                expr: expr.clone(),
                negated: !negated,
                low: low.clone(),
                high: high.clone(),
            }
        }
        _ => {}
    }
    Expr::UnaryOp {
        op: UnaryOperator::Not,
        expr: Box::new(Expr::Nested(Box::new(e.clone()))),
    }
}

const TIME_FUNCTIONS: [&str; 17] = [
    "CURRENT_DATE",
    "CURRENT_DATETIME",
    "CURRENT_TIMESTAMP",
    "DATE_ADD",
    "DATE_SUB",
    "DATE_TRUNC",
    "DATETIME_ADD",
    "DATETIME_SUB",
    "DATETIME_TRUNC",
    "TIMESTAMP_ADD",
    "TIMESTAMP_SUB",
    "TIMESTAMP_TRUNC",
    "DATE",
    "DATETIME",
    "TIMESTAMP",
    "LAST_DAY",
    "GENERATE_DATE_ARRAY",
];

fn is_time_type(kind: &str) -> bool {
    kind == "DATE" || kind.starts_with("DATETIME") || kind.starts_with("TIMESTAMP")
}

fn literal_is_time(
    lit: &Expr,
    tokens: &[String],
    column_type: &dyn Fn(&str) -> Option<String>,
) -> bool {
    if !matches!(
        lit.unnested(),
        Expr::BinaryOp {
            op: BinaryOperator::Eq
                | BinaryOperator::NotEq
                | BinaryOperator::Gt
                | BinaryOperator::GtEq
                | BinaryOperator::Lt
                | BinaryOperator::LtEq,
            ..
        } | Expr::Between { .. }
            | Expr::InList { .. }
    ) {
        return false;
    }
    let mut columns: Vec<&str> = Vec::new();
    let mut marker = false;
    let mut other_token = false;
    sqlutil::walk(lit, &mut |node| match node {
        Expr::Identifier(id) => {
            if let Some(index) = id.value.strip_prefix("__kumo_m") {
                match index.parse::<usize>().ok().and_then(|i| tokens.get(i)) {
                    Some(t) if t.starts_with("col:") => columns.push(t),
                    _ => other_token = true,
                }
            }
        }
        Expr::Function(f) if TIME_FUNCTIONS.contains(&f.upper_name().as_str()) => marker = true,
        Expr::Literal(Literal::Date(_) | Literal::Datetime(_) | Literal::Timestamp(_)) => {
            marker = true
        }
        _ => {}
    });
    if columns.is_empty() || other_token {
        return false;
    }
    marker
        || columns
            .iter()
            .all(|c| column_type(c).is_some_and(|t| is_time_type(&t)))
}

/// Whether the conjunct constrains a date or timestamp: every literal of it is a comparison that
/// reads only source columns, and each one reads columns the schema types as `DATE`,
/// `TIMESTAMP` or `DATETIME` or compares with the clock or a date constructor. Anything whose
/// type cannot be told stays in the row scope.
pub(crate) fn is_time_clause(
    clause: &Clause,
    column_type: &dyn Fn(&str) -> Option<String>,
) -> bool {
    !clause.literals.is_empty()
        && clause
            .literals
            .iter()
            .all(|l| literal_is_time(l, &clause.tokens, column_type))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(text: &str) -> Vec<String> {
        clauses_of(text).into_iter().map(|c| c.text).collect()
    }

    #[test]
    fn order_and_nesting_do_not_matter() {
        let a = texts("col:p.t.b > 1 AND col:p.t.a = 'x'");
        let b = texts("(col:p.t.a = 'x') AND (col:p.t.b > 1)");
        assert_eq!(a, b);
        assert_eq!(a.len(), 2);
    }

    #[test]
    fn or_distributes_into_clauses() {
        let t = texts("(col:p.t.a = 1 AND col:p.t.b = 2) OR col:p.t.c = 3");
        assert_eq!(
            t,
            vec![
                "col:p.t.a = 1 OR col:p.t.c = 3",
                "col:p.t.b = 2 OR col:p.t.c = 3"
            ]
        );
    }

    #[test]
    fn negations_and_between_are_normalized() {
        assert_eq!(texts("NOT (col:p.t.a > 1)"), vec!["1 >= col:p.t.a"]);
        assert_eq!(
            texts("col:p.t.a BETWEEN 1 AND 5"),
            texts("col:p.t.a >= 1 AND col:p.t.a <= 5")
        );
        assert_eq!(
            texts("NOT (col:p.t.a = 1 OR col:p.t.b IS NULL)"),
            vec!["col:p.t.a != 1", "col:p.t.b IS NOT NULL"]
        );
    }

    #[test]
    fn unparseable_text_is_kept() {
        assert_eq!(texts("const:1 = 1"), vec!["const:1 = 1"]);
        assert_eq!(texts("opaque:foo("), vec!["opaque:foo("]);
    }
}

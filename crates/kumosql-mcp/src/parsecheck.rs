//! The parse check: does KumoSQL read this SQL the way BigQuery does?
//!
//! Every answer about SQL (lineage, grain, types, fan-out, facts) is built on one parse. When that
//! parse groups operators differently from BigQuery, those answers describe a query nobody wrote.
//! Two independent checks are made on the parsed tree:
//!
//! * **non-associative comparisons**: GoogleSQL comparison operators (`=`, `<`, `IS`, `BETWEEN`,
//!   `LIKE`, `IN`, ...) do not associate, so `a > 10 IS TRUE` or `a = b = c` is rejected by
//!   BigQuery; a parser that accepts it has picked a grouping BigQuery never would;
//! * **the printed SQL reads back the same**: the tree is printed and parsed again, and the two
//!   trees must be equal; a difference means the reading is not stable.
//!
//! A misread is reported, never repaired: the fix is to add parentheses.

use kumosql_sql::ast::{BinaryOperator, Expr, Query};

use crate::answer::clip;

fn is_comparison(expr: &Expr) -> bool {
    match expr {
        Expr::BinaryOp { op, .. } => matches!(
            op,
            BinaryOperator::Eq
                | BinaryOperator::NotEq
                | BinaryOperator::Lt
                | BinaryOperator::LtEq
                | BinaryOperator::Gt
                | BinaryOperator::GtEq
        ),
        Expr::IsNull { .. }
        | Expr::IsBool { .. }
        | Expr::IsDistinctFrom { .. }
        | Expr::InList { .. }
        | Expr::InSubquery { .. }
        | Expr::InUnnest { .. }
        | Expr::Between { .. }
        | Expr::Like { .. }
        | Expr::LikeQuantified { .. } => true,
        _ => false,
    }
}

/// The operands of a comparison that are themselves unparenthesized comparisons.
fn chained(expr: &Expr) -> bool {
    if !is_comparison(expr) {
        return false;
    }
    let operands: Vec<&Expr> = match expr {
        Expr::BinaryOp { left, right, .. } => vec![left, right],
        Expr::IsDistinctFrom { left, right, .. } => vec![left, right],
        Expr::IsNull { expr, .. }
        | Expr::IsBool { expr, .. }
        | Expr::InList { expr, .. }
        | Expr::InSubquery { expr, .. }
        | Expr::InUnnest { expr, .. }
        | Expr::Like { expr, .. }
        | Expr::LikeQuantified { expr, .. } => vec![expr],
        Expr::Between {
            expr, low, high, ..
        } => vec![expr, low, high],
        _ => Vec::new(),
    };
    operands.into_iter().any(is_comparison)
}

/// What the check found in one parsed query: misreads (each a short description) and whether it
/// could run at all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParseCheck {
    pub misreads: Vec<String>,
    pub unchecked: Option<String>,
}

/// Check one parsed query.
pub fn check(query: &Query) -> ParseCheck {
    let mut out = ParseCheck::default();
    query.walk_exprs(|expr| {
        if chained(expr) && out.misreads.len() < 3 {
            let text = clip(&kumosql_sql::expr_to_sql(expr), 80);
            out.misreads.push(format!(
                "{text} chains comparison operators without parentheses: GoogleSQL comparisons do not associate, so BigQuery rejects it, while KumoSQL reads one grouping of it"
            ));
        }
    });
    let printed = kumosql_sql::printer::query_to_sql_compact(query);
    match kumosql_sql::parse_query(&printed) {
        Ok(again) if again == *query => {}
        Ok(_) => out
            .misreads
            .push("the query printed from KumoSQL's reading parses back as a different query, so the reading is not stable".into()),
        Err(_) => out.unchecked = Some("the query printed from KumoSQL's reading does not parse again".into()),
    }
    out
}

/// Check SQL text (one query).
pub fn check_sql(sql: &str) -> ParseCheck {
    match kumosql_sql::parse_query(sql) {
        Ok(query) => check(&query),
        Err(e) => ParseCheck {
            misreads: Vec::new(),
            unchecked: Some(format!(
                "the SQL does not parse: {}",
                clip(&e.to_string(), 120)
            )),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_queries_read_back_the_same() {
        for sql in [
            "SELECT a, b FROM d.t WHERE a > 1 AND b IS NOT NULL",
            "WITH x AS (SELECT id FROM d.t) SELECT id, COUNT(*) AS n FROM x GROUP BY id",
            "SELECT (a > 10) IS TRUE AS f FROM d.t",
        ] {
            let found = check_sql(sql);
            assert!(found.misreads.is_empty(), "{sql}: {:?}", found.misreads);
            assert!(found.unchecked.is_none(), "{sql}: {:?}", found.unchecked);
        }
    }

    #[test]
    fn chained_comparisons_are_misreads() {
        if let Ok(query) = kumosql_sql::parse_query("SELECT a FROM d.t WHERE a > 10 IS TRUE") {
            let found = check(&query);
            assert!(
                found
                    .misreads
                    .iter()
                    .any(|m| m.contains("do not associate")),
                "{found:?}"
            );
        }
    }
}

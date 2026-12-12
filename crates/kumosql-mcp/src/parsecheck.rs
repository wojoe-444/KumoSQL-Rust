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
use kumosql_sql::error::line_column;
use kumosql_sql::parser::parse_query_plain;
use kumosql_sql::sqlx::mask_sqlx_with_spans;
use kumosql_sql::{looks_like_sqlx, parse_query_with_spans, split_sqlx_sections, SqlError};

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
    check_with(query, |expr| clip(&kumosql_sql::expr_to_sql(expr), 80))
}

fn check_with(query: &Query, describe: impl Fn(&Expr) -> String) -> ParseCheck {
    let mut out = ParseCheck::default();
    query.walk_exprs(|expr| {
        if chained(expr) && out.misreads.len() < 3 {
            let text = describe(expr);
            out.misreads.push(format!(
                "{text} chains comparison operators without parentheses: GoogleSQL comparisons do not associate, so BigQuery rejects it, while KumoSQL reads one grouping of it"
            ));
        }
    });
    let printed = kumosql_sql::printer::query_to_sql_compact(query);
    match parse_query_plain(&printed) {
        Ok(again) if again == *query => {}
        Ok(_) => out
            .misreads
            .push("the query printed from KumoSQL's reading parses back as a different query, so the reading is not stable".into()),
        Err(_) => out.unchecked = Some("the query printed from KumoSQL's reading does not parse again".into()),
    }
    out
}

/// Check a single GoogleSQL query or the main query of a Dataform SQLX file.
/// SQLX blocks are skipped and interpolations are opaque. This checks the surrounding
/// SQL without running JavaScript or claiming to validate the compiled query.
pub fn check_sql(sql: &str) -> ParseCheck {
    // Try SQL first so block-like text and template syntax in ordinary SQL literals
    // and comments retain their original meaning.
    let result = match parse_query_plain(sql) {
        Ok(query) => return check(&query),
        Err(_) if looks_like_sqlx(sql.trim_start_matches('\u{feff}')) => check_sqlx(sql),
        Err(error) => Err(error),
    };
    match result {
        Ok(report) => report,
        Err(e) => ParseCheck {
            misreads: Vec::new(),
            unchecked: Some(format!(
                "the SQL does not parse: {}",
                clip(&e.to_string(), 120)
            )),
        },
    }
}

fn check_sqlx(source: &str) -> Result<ParseCheck, SqlError> {
    // Pad each block in characters so both SQLX and SQL diagnostics see the file's
    // line and column numbers even after a block with non-ASCII text on the same line.
    let input = source.strip_prefix('\u{feff}').unwrap_or(source);
    let mut body = String::with_capacity(input.len());
    for section in split_sqlx_sections(input)? {
        if section.is_block() {
            body.extend(
                section
                    .text
                    .chars()
                    .map(|ch| if ch == '\n' { '\n' } else { ' ' }),
            );
        } else {
            body.push_str(&section.text);
        }
    }
    let (masked, map) = mask_sqlx_with_spans(&body)?;
    let parsed = parse_query_with_spans(&masked.masked).map_err(|error| {
        let Some(span) = error.span() else {
            return error;
        };
        let (line, column) = line_column(&body, map.original_offset(span.start));
        // The parser can name the unexpected word, including a generated sentinel.
        let message = error.message();
        let reason = message
            .split_once(", found ")
            .map_or(message.as_str(), |(reason, _)| reason);
        SqlError::Sqlx(format!("{reason} at line {line}, column {column}"))
    })?;
    let spans = parsed.spans.bind_query(&parsed.value);
    Ok(check_with(&parsed.value, |expr| {
        // Do not put synthetic identifiers or JavaScript in a diagnostic.
        match spans.expr_span(expr) {
            Ok(span) => {
                let (line, column) = line_column(&body, map.original_offset(span.start));
                format!("the expression at line {line}, column {column}")
            }
            Err(_) => "the expression".to_string(),
        }
    }))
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

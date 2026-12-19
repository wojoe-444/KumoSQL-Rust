use kumosql_types::{check_operands_sql, FindingCode, OperandReport, TypeCatalog};

use super::common;
use common::catalog;

fn report(sql: &str) -> OperandReport {
    check_operands_sql(sql, &catalog()).unwrap().1
}

fn whats(sql: &str) -> Vec<(FindingCode, String, String)> {
    report(sql)
        .findings
        .into_iter()
        .map(|f| (f.code, f.what, f.fix))
        .collect()
}

#[test]
fn string_column_against_number_literal() {
    let found = whats("SELECT id FROM orders WHERE cid = 1");
    assert_eq!(found.len(), 1, "{found:?}");
    let (code, what, fix) = &found[0];
    assert_eq!(*code, FindingCode::IncompatibleOperands);
    assert!(
        what.starts_with("WHERE: = compares cid (STRING) with 1 (INT64 literal)"),
        "{what}"
    );
    assert!(
        fix.contains("'1'") && fix.contains("CAST(cid AS INT64)"),
        "{fix}"
    );
}

#[test]
fn number_column_against_quoted_text() {
    let found = whats("SELECT id FROM orders WHERE id = '7'");
    assert_eq!(found.len(), 1);
    assert!(
        found[0].2.starts_with("Write the number without quotes"),
        "{}",
        found[0].2
    );
}

#[test]
fn quoted_text_coerces_to_dates_and_times() {
    assert!(whats("SELECT id FROM orders WHERE ts > '2024-01-01' AND d = '2024-01-01'").is_empty());
    assert!(
        whats("SELECT id FROM orders WHERE cid = 'x' AND price > 1 AND amount < 2.5").is_empty()
    );
}

#[test]
fn incompatible_columns_in_joins() {
    let found = whats("SELECT o.id FROM orders o JOIN customers c ON o.id = c.id");
    assert_eq!(found.len(), 1);
    assert!(
        found[0]
            .1
            .starts_with("join condition: = compares o.id (INT64) with c.id (STRING)"),
        "{}",
        found[0].1
    );
    assert!(
        found[0].2.starts_with("Compare like with like"),
        "{}",
        found[0].2
    );
    assert!(whats("SELECT o.id FROM orders o JOIN customers c ON o.cid = c.id").is_empty());
    let found = whats("SELECT 1 FROM orders o JOIN customers c ON o.ts = c.dt");
    assert_eq!(found.len(), 1);
    assert!(
        found[0].1.contains("between TIMESTAMP and DATETIME"),
        "{}",
        found[0].1
    );
    // DATE and DATETIME have a common type
    assert!(whats("SELECT 1 FROM orders o JOIN customers c ON o.d = c.dt").is_empty());
}

#[test]
fn join_using_types() {
    let found = whats("SELECT 1 FROM (SELECT id AS k FROM orders) a JOIN (SELECT id AS k FROM customers) b USING (k)");
    assert_eq!(found.len(), 1);
    assert!(
        found[0]
            .1
            .contains("USING (k) joins a INT64 column to a STRING column"),
        "{}",
        found[0].1
    );
    assert!(whats("SELECT 1 FROM (SELECT cid AS k FROM orders) a JOIN (SELECT id AS k FROM customers) b USING (k)").is_empty());
}

#[test]
fn in_lists_between_and_distinct() {
    let found = whats("SELECT 1 FROM orders WHERE id IN ('a', 'b')");
    assert_eq!(found.len(), 1);
    assert!(
        found[0]
            .1
            .contains("IN compares id (INT64) with 'a' (STRING literal), 'b' (STRING literal)"),
        "{}",
        found[0].1
    );
    assert_eq!(
        whats("SELECT 1 FROM orders WHERE cid BETWEEN 1 AND 5").len(),
        1
    );
    assert_eq!(
        whats("SELECT 1 FROM orders WHERE cid NOT IN (1, 2)").len(),
        1
    );
    assert_eq!(
        whats("SELECT 1 FROM orders WHERE id IS DISTINCT FROM cid").len(),
        1
    );
    assert!(whats("SELECT 1 FROM orders WHERE id IN (1, 2, NULL)").is_empty());
    let found = whats("SELECT 1 FROM orders WHERE id IN UNNEST(tags)");
    assert_eq!(found.len(), 1);
    assert!(found[0].1.contains("IN UNNEST"), "{}", found[0].1);
}

#[test]
fn places_are_named() {
    let found = whats("SELECT cid, COUNT(*) AS n FROM orders GROUP BY cid HAVING MAX(id) = 'x'");
    assert!(found[0].1.starts_with("HAVING:"), "{}", found[0].1);
    let found = whats("SELECT IF(id = 'x', 1, 0) AS flag FROM orders");
    assert!(found[0].1.starts_with("expression:"), "{}", found[0].1);
}

#[test]
fn arithmetic_and_numeric_signatures() {
    let found = whats("SELECT MOD(price, id) FROM orders");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].0, FindingCode::NoMatchingSignature);
    assert!(
        found[0]
            .1
            .starts_with("MOD has no signature for (FLOAT64, INT64)"),
        "{}",
        found[0].1
    );
    let found = whats("SELECT cid + 1 FROM orders");
    assert_eq!(found.len(), 1);
    assert!(
        found[0]
            .1
            .starts_with("+ has no signature for (STRING, INT64)"),
        "{}",
        found[0].1
    );
    assert!(found[0].2.contains("CAST(cid AS INT64)"), "{}", found[0].2);
    let found = whats("SELECT SUM(cid) FROM orders");
    assert_eq!(found.len(), 1);
    assert!(
        found[0].1.starts_with("SUM has no signature for STRING"),
        "{}",
        found[0].1
    );
    assert_eq!(whats("SELECT SAFE.ABS(d) FROM orders").len(), 1);
    // valid signatures are quiet
    assert!(whats("SELECT MOD(id, 3), id + price, amount * 2, SUM(amount), d + 1, ts - ts, DIV(id, 2) FROM orders").is_empty());
}

#[test]
fn unknown_operands_are_named_not_guessed() {
    let r = report("SELECT * FROM mystery WHERE x = 1 AND y > z");
    assert!(r.findings.is_empty());
    assert_eq!(r.undecided, 2);
    let names: Vec<&str> = r.unknown.iter().map(|u| u.column.as_str()).collect();
    assert_eq!(names, ["x", "y", "z"]);
    assert_eq!(r.unknown[0].table.as_deref(), Some("mystery"));
    assert_eq!(r.unknown[0].place, "WHERE");
    let r = report("SELECT o.id FROM orders o JOIN mystery m ON o.id = m.k");
    assert_eq!(r.unknown.len(), 1);
    assert_eq!(r.unknown[0].table.as_deref(), Some("mystery"));
    assert_eq!(r.unknown[0].place, "join condition");
    // a positional set operation with an unknown branch column says so
    let r = report("SELECT x FROM mystery UNION ALL SELECT id FROM orders");
    assert_eq!(r.undecided, 1);
    assert_eq!(r.unknown[0].place, "UNION branch");
}

#[test]
fn decided_counts_and_structured_values_are_left_alone() {
    let r = report("SELECT 1 FROM orders o JOIN customers c ON o.cid = c.id WHERE o.items = o.items AND o.meta IS NOT NULL");
    assert!(r.findings.is_empty());
    assert_eq!(r.decided, 1);
    let r = report("SELECT 1 FROM orders WHERE id = @param");
    assert!(r.findings.is_empty());
    assert_eq!(r.unnamed, 0);
}

#[test]
fn subqueries_and_ctes_are_checked() {
    assert_eq!(
        whats("WITH c AS (SELECT id FROM customers) SELECT * FROM orders WHERE id IN (SELECT id FROM c WHERE id = 3)").len(),
        1
    );
    assert_eq!(whats("FROM orders |> WHERE cid = 5 |> SELECT id").len(), 1);
}

#[test]
fn parse_errors_are_errors() {
    assert!(check_operands_sql("SELECT (", &TypeCatalog::new()).is_err());
    assert!(check_operands_sql("DELETE FROM t WHERE TRUE", &TypeCatalog::new()).is_err());
}

use kumosql_sql::{parse_statement, to_sql_compact};
use kumosql_types::{qualify_sql, QualifyOutcome, TypeCatalog};

fn catalog() -> TypeCatalog {
    let mut c = TypeCatalog::new();
    c.add_type_strings(
        "p.d.orders",
        &[
            ("id", "INT64"),
            ("cid", "STRING"),
            ("total", "NUMERIC"),
            ("d", "DATE"),
            ("items", "ARRAY<STRING>"),
        ],
    );
    c.add_type_strings(
        "p.d.customers",
        &[
            ("cust_id", "STRING"),
            ("name", "STRING"),
            ("month", "INT64"),
        ],
    );
    c.add_type_strings(
        "p.d.payments",
        &[("pid", "INT64"), ("cid", "STRING"), ("paid", "NUMERIC")],
    );
    c
}

fn run(sql: &str) -> QualifyOutcome {
    qualify_sql(sql, &catalog()).unwrap()
}

fn compact(sql: &str) -> String {
    to_sql_compact(&parse_statement(sql).unwrap())
}

fn assert_rewrites(sql: &str, expected: &str) {
    let out = run(sql);
    assert_eq!(compact(&out.sql), compact(expected), "{sql}");
}

#[test]
fn qualifies_columns_with_one_owner() {
    assert_rewrites(
        "SELECT id, total, name FROM orders o JOIN customers c ON cid = cust_id WHERE total > 1",
        "SELECT o.id, o.total, c.name FROM orders o JOIN customers c ON o.cid = c.cust_id WHERE o.total > 1",
    );
    let out = run("SELECT id, name FROM orders JOIN customers ON TRUE");
    assert_eq!(out.report.qualified.len(), 2);
    assert_eq!(out.report.qualified[0].qualifier, "orders");
    assert_rewrites(
        "SELECT id, name FROM orders JOIN customers ON TRUE",
        "SELECT orders.id, customers.name FROM orders JOIN customers ON TRUE",
    );
}

#[test]
fn ambiguous_columns_are_reported_not_guessed() {
    let out = run("SELECT cid, paid FROM orders o JOIN payments p ON o.id = p.pid");
    assert_eq!(
        compact(&out.sql),
        compact("SELECT cid, p.paid FROM orders o JOIN payments p ON o.id = p.pid")
    );
    assert_eq!(out.report.ambiguous.len(), 1);
    assert_eq!(out.report.ambiguous[0].column, "cid");
    assert_eq!(out.report.ambiguous[0].owners, ["o", "p"]);
}

#[test]
fn selects_with_unknown_or_single_sources_are_left_alone() {
    let out = run("SELECT id, x FROM orders o JOIN mystery m ON TRUE");
    assert!(out.report.qualified.is_empty());
    assert_eq!(out.report.skipped_selects, 1);
    assert_eq!(out.sql, "SELECT id, x FROM orders o JOIN mystery m ON TRUE");
    let out = run("SELECT id FROM orders");
    assert!(out.report.qualified.is_empty() && out.report.skipped_selects == 0);
    let out = run("SELECT id FROM orders o, orders o");
    assert!(out.report.qualified.is_empty(), "two sources share a name");
}

#[test]
fn using_columns_aliases_and_final_order_by_stay_bare() {
    assert_rewrites(
        "SELECT cid, paid FROM orders JOIN payments USING (cid)",
        "SELECT cid, payments.paid FROM orders JOIN payments USING (cid)",
    );
    assert_rewrites(
        "SELECT total AS t, name FROM orders o JOIN customers c ON TRUE GROUP BY t, name ORDER BY name",
        "SELECT o.total AS t, c.name FROM orders o JOIN customers c ON TRUE GROUP BY t, c.name ORDER BY name",
    );
    // an alias that shadows a source column keeps its name in GROUP BY / HAVING
    assert_rewrites(
        "SELECT name AS id, COUNT(*) AS n FROM orders o JOIN customers c ON TRUE GROUP BY id HAVING MAX(total) > 1",
        "SELECT c.name AS id, COUNT(*) AS n FROM orders o JOIN customers c ON TRUE GROUP BY id HAVING MAX(o.total) > 1",
    );
}

#[test]
fn join_conditions_read_only_the_sources_so_far() {
    // in the first ON, `paid` (of the third source) is not readable yet
    assert_rewrites(
        "SELECT 1 FROM orders o JOIN customers c ON paid > 0 JOIN payments p ON p.pid = id",
        "SELECT 1 FROM orders o JOIN customers c ON paid > 0 JOIN payments p ON p.pid = o.id",
    );
}

#[test]
fn ctes_derived_tables_and_unnest() {
    assert_rewrites(
        "WITH a AS (SELECT id AS k, total FROM orders) SELECT k, name FROM a JOIN customers c ON TRUE",
        "WITH a AS (SELECT id AS k, total FROM orders) SELECT a.k, c.name FROM a JOIN customers c ON TRUE",
    );
    assert_rewrites(
        "SELECT k, name FROM (SELECT id AS k FROM orders) s JOIN customers c ON TRUE",
        "SELECT s.k, c.name FROM (SELECT id AS k FROM orders) s JOIN customers c ON TRUE",
    );
    // UNNEST(xs) AS x makes x the element: it stays bare
    assert_rewrites(
        "SELECT item, total FROM orders o, UNNEST(o.items) AS item JOIN customers c ON TRUE",
        "SELECT item, o.total FROM orders o, UNNEST(o.items) AS item JOIN customers c ON TRUE",
    );
    // a derived table hiding its columns behind a star makes the select unknown
    let out = run("SELECT k FROM (SELECT * FROM orders) s JOIN customers c ON TRUE");
    assert!(out.report.qualified.is_empty());
}

#[test]
fn date_parts_and_subqueries() {
    // MONTH as a date part argument is not the customers.month column
    assert_rewrites(
        "SELECT DATE_TRUNC(d, MONTH), name FROM orders o JOIN customers c ON TRUE",
        "SELECT DATE_TRUNC(o.d, MONTH), c.name FROM orders o JOIN customers c ON TRUE",
    );
    // a subquery's own select is qualified on its own
    assert_rewrites(
        "SELECT (SELECT MAX(paid) FROM payments p JOIN customers c ON TRUE) AS m FROM orders",
        "SELECT (SELECT MAX(p.paid) FROM payments p JOIN customers c ON TRUE) AS m FROM orders",
    );
}

#[test]
fn dml_is_left_alone() {
    let out = run("DELETE FROM orders WHERE id = 1");
    assert!(out.report.qualified.is_empty());
    assert_eq!(out.sql, "DELETE FROM orders WHERE id = 1");
}

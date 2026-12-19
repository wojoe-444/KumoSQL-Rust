//! The opt-in Spark/Calcite constructs: each reads as the BigQuery SQL it is desugared to, the
//! default parser still refuses them, and BigQuery queries parse alike either way.

use kumosql_sql::{parse_query, parse_query_extended, query_to_sql};

fn extended(sql: &str) -> String {
    query_to_sql(&parse_query_extended(sql).unwrap_or_else(|e| panic!("{sql}: {e}")))
}

#[test]
fn the_default_parser_stays_bigquery() {
    for sql in [
        "SELECT a FROM t LEFT SEMI JOIN u ON t.a = u.a",
        "SELECT a FROM t LEFT ANTI JOIN u ON t.a = u.a",
        "SELECT * FROM (VALUES (1, 2)) AS v(x, y)",
        "SELECT SUBSTRING(s FROM 1 FOR 2) FROM t",
        "SELECT 1 AS EXPR$0",
    ] {
        assert!(parse_query(sql).is_err(), "{sql} parsed");
    }
}

#[test]
fn bigquery_reads_the_same_in_both_modes() {
    for sql in [
        "SELECT a, COUNT(*) FROM t LEFT JOIN u ON t.a = u.a WHERE t.b > 1 GROUP BY a",
        "SELECT SUBSTRING(s, 1, 2) AS p FROM t",
        "SELECT * FROM (SELECT 1 AS x UNION ALL SELECT 2) AS v",
        "SELECT DISTINCT a FROM t ORDER BY a LIMIT 3",
    ] {
        assert_eq!(
            query_to_sql(&parse_query(sql).unwrap()),
            extended(sql),
            "{sql}"
        );
    }
}

#[test]
fn semi_and_anti_joins_become_exists() {
    assert_eq!(
        extended("SELECT d.a FROM t AS d LEFT SEMI JOIN u ON u.a = d.a"),
        extended("SELECT d.a FROM (SELECT * FROM t AS d WHERE EXISTS (SELECT 1 FROM u WHERE u.a = d.a)) AS d"),
    );
    assert_eq!(
        extended("SELECT d.a FROM t AS d LEFT ANTI JOIN u ON u.a = d.a"),
        extended("SELECT d.a FROM (SELECT * FROM t AS d WHERE NOT EXISTS (SELECT 1 FROM u WHERE u.a = d.a)) AS d"),
    );
    // an unaliased left table keeps its own name
    assert_eq!(
        extended("SELECT t.a FROM t LEFT SEMI JOIN u ON u.a = t.a"),
        extended(
            "SELECT t.a FROM (SELECT * FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.a = t.a)) AS t"
        ),
    );
    // later joins still read
    assert!(parse_query_extended(
        "SELECT t.a FROM t LEFT SEMI JOIN u ON u.a = t.a JOIN w ON w.a = t.a"
    )
    .is_ok());
    // after another join the left side is no single factor
    assert!(parse_query_extended(
        "SELECT t.a FROM t JOIN w ON w.a = t.a LEFT SEMI JOIN u ON u.a = t.a"
    )
    .is_err());
}

#[test]
fn values_tables_become_unions_of_selects() {
    assert_eq!(
        extended("SELECT * FROM (VALUES (1, 'a'), (2, 'b')) AS v(x, y)"),
        extended("SELECT * FROM (SELECT 1 AS x, 'a' AS y UNION ALL SELECT 2, 'b') AS v"),
    );
    // without a column list the columns are named EXPR$n
    assert_eq!(
        extended("SELECT * FROM (VALUES (1, 2))"),
        extended("SELECT * FROM (SELECT 1 AS EXPR$0, 2 AS EXPR$1)"),
    );
    assert!(parse_query_extended("SELECT * FROM (VALUES (1, 2), (3)) AS v(x, y)").is_err());
    assert!(parse_query_extended("SELECT * FROM (VALUES (1, 2)) AS v(x)").is_err());
}

#[test]
fn semi_join_does_not_rebind_on_columns() {
    assert_eq!(
        extended("SELECT k FROM (SELECT a AS k FROM t) AS l LEFT ANTI JOIN (SELECT b FROM u) AS r ON k = b"),
        extended("SELECT k FROM (SELECT a AS k FROM t) AS l LEFT ANTI JOIN (SELECT b FROM u) AS r ON l.k = r.b"),
    );
    for sql in [
        "SELECT t.a FROM t LEFT SEMI JOIN u ON a = u.a",
        "SELECT t.a FROM t LEFT ANTI JOIN u AS t ON t.a = t.b",
        "SELECT t.a FROM t LEFT SEMI JOIN u ON EXISTS (SELECT 1 WHERE u.a = t.a)",
        "SELECT l.a FROM (SELECT a FROM t) AS l LEFT SEMI JOIN (SELECT a FROM u) AS r ON a = r.a",
    ] {
        assert!(parse_query_extended(sql).is_err(), "{sql} parsed");
    }
}

#[test]
fn substring_from_for() {
    assert_eq!(
        extended("SELECT SUBSTRING(s FROM 2 FOR 3) FROM t"),
        extended("SELECT SUBSTRING(s, 2, 3) FROM t"),
    );
    assert_eq!(
        extended("SELECT SUBSTRING(s FROM 2) FROM t"),
        extended("SELECT SUBSTRING(s, 2) FROM t"),
    );
    // other functions keep FROM for their own syntax
    assert!(parse_query_extended("SELECT EXTRACT(YEAR FROM d) FROM t").is_ok());
}

#[test]
fn a_dollar_starts_a_name_only_in_the_opt_in_syntax() {
    for sql in ["SELECT 1 AS $f1", "SELECT t.$f1 FROM t"] {
        assert!(parse_query(sql).is_err(), "{sql} parsed");
    }
    assert_eq!(
        extended("SELECT t.$f1 FROM (SELECT 1 AS $f1) AS t"),
        extended("SELECT t.`$f1` FROM (SELECT 1 AS `$f1`) AS t"),
    );
    // a `$` alone or before a digit is no name
    for sql in ["SELECT $ FROM t", "SELECT $1 FROM t", "SELECT a $ FROM t"] {
        assert!(parse_query_extended(sql).is_err(), "{sql} parsed");
    }
}

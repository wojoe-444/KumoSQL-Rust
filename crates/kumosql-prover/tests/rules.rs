//! The proof rules added for the shared prover canary: each rule has a pair it must prove and the
//! neighbouring pairs it must not (overflow, three-valued logic, types, NULL extension).

use kumosql_prover::*;

fn schema() -> ProverSchema {
    let mut s = ProverSchema::new();
    s.add_table(
        "t",
        TableSchema::new(["a", "b", "f"])
            .with_types([("a", "INT"), ("b", "BIGINT"), ("f", "DOUBLE")])
            .with_not_null(["a"]),
    );
    s.add_table(
        "u",
        TableSchema::new(["k", "v"])
            .with_types([("k", "INT64"), ("v", "INT64")])
            .with_not_null(["k"])
            .with_unique_key(["k"]),
    );
    s.add_table(
        "w",
        TableSchema::new(["k", "y"]).with_types([("k", "INT64"), ("y", "INT64")]),
    );
    s
}

fn options() -> ProveOptions {
    ProveOptions::default().with_schema(schema())
}

fn proves(a: &str, b: &str) -> bool {
    let r = prove_equivalent(a, b, &options());
    if !r.proven() {
        eprintln!(
            "not proven: {a}\n         vs {b}\n  {}\n  left:  {}\n  right: {}",
            r.reason,
            r.normalized_left.clone().unwrap_or_default(),
            r.normalized_right.clone().unwrap_or_default()
        );
    }
    r.proven()
}

fn proves_extended(a: &str, b: &str) -> EquivalenceResult {
    let mut o = options();
    o.extended_syntax = true;
    prove_equivalent(a, b, &o)
}

// ------------------------------------------------------------ declared types and offsets

#[test]
fn offsets_of_a_declared_integer_column_combine_when_the_signs_agree() {
    // INT and BIGINT are INT64 in BigQuery
    assert!(proves("SELECT a + 2 + 3 FROM t", "SELECT a + 5 FROM t"));
    assert!(proves("SELECT b - 2 - 3 FROM t", "SELECT b - 5 FROM t"));
    assert!(proves(
        "SELECT 3 + (a + 2) + 12 FROM t",
        "SELECT a + 17 FROM t"
    ));
    // opposite signs: the intermediate sum can overflow where the final one does not
    assert!(!proves("SELECT a + 5 - 3 FROM t", "SELECT a + 2 FROM t"));
    // FLOAT64 sums round, so they do not associate
    assert!(!proves("SELECT f + 2 + 3 FROM t", "SELECT f + 5 FROM t"));
    // an undeclared column has no known type
    assert!(!proves("SELECT z + 2 + 3 FROM s", "SELECT z + 5 FROM s"));
}

#[test]
fn a_filter_through_an_offset_uses_the_declared_type() {
    assert!(proves(
        "SELECT * FROM t WHERE a = 3 AND b = a + 5",
        "SELECT * FROM t WHERE a = 3 AND b = 8"
    ));
    // not when the offset column is a float: x + 5 rounds
    assert!(!proves(
        "SELECT * FROM t WHERE f = 3 AND b = f + 5",
        "SELECT * FROM t WHERE f = 3 AND b = 8"
    ));
}

// ------------------------------------------------------------ empty subqueries

#[test]
fn predicates_over_a_subquery_without_rows() {
    assert!(proves(
        "SELECT a FROM t WHERE a IN (SELECT k FROM u WHERE FALSE)",
        "SELECT a FROM t WHERE FALSE"
    ));
    assert!(proves(
        "SELECT a FROM t WHERE a NOT IN (SELECT k FROM u WHERE FALSE)",
        "SELECT a FROM t"
    ));
    assert!(proves(
        "SELECT a FROM t WHERE EXISTS (SELECT 1 FROM u WHERE 1 = 0)",
        "SELECT a FROM t WHERE FALSE"
    ));
    assert!(proves(
        "SELECT a FROM t WHERE NOT EXISTS (SELECT 1 FROM u WHERE FALSE)",
        "SELECT a FROM t"
    ));
    // a grand-total aggregate returns a row even over no input
    assert!(!proves(
        "SELECT a FROM t WHERE EXISTS (SELECT COUNT(*) FROM u WHERE FALSE)",
        "SELECT a FROM t WHERE FALSE"
    ));
    // a probe expression that can fail is left alone
    assert!(!proves(
        "SELECT a FROM t WHERE a / 0 IN (SELECT k FROM u WHERE FALSE)",
        "SELECT a FROM t WHERE FALSE"
    ));
    // a grouped select over no rows is empty, an aggregate-free one too, but GROUP BY () is not
    assert!(proves(
        "SELECT a FROM t WHERE a IN (SELECT k FROM u WHERE FALSE GROUP BY k)",
        "SELECT a FROM t WHERE FALSE"
    ));
    assert!(!proves(
        "SELECT a FROM t WHERE a IN (SELECT COUNT(*) FROM u WHERE FALSE)",
        "SELECT a FROM t WHERE FALSE"
    ));
}

#[test]
fn aggregates_over_no_rows_return_one_row() {
    assert!(proves(
        "SELECT COUNT(*), SUM(k) FROM u WHERE FALSE",
        "SELECT 0, NULL"
    ));
    assert!(proves("SELECT MAX(k) FROM u WHERE 1 = 0", "SELECT NULL"));
    // without an aggregate the select returns no rows at all
    assert!(!proves("SELECT 1 FROM u WHERE FALSE", "SELECT 1"));
    // a grouped aggregate over no rows has no groups
    assert!(!proves(
        "SELECT COUNT(*) FROM u WHERE FALSE GROUP BY k",
        "SELECT 0"
    ));
    // COUNT is 0, not NULL
    assert!(!proves("SELECT COUNT(*) FROM u WHERE FALSE", "SELECT NULL"));
}

// ------------------------------------------------------------ joins

#[test]
fn a_filtered_right_operand_of_a_left_join_moves_into_on() {
    assert!(proves(
        "SELECT u.k, d.y FROM u LEFT JOIN (SELECT k, y FROM w WHERE y > 1) AS d ON u.k = d.k",
        "SELECT u.k, w.y FROM u LEFT JOIN w ON u.k = w.k AND w.y > 1"
    ));
    // a WHERE on the null-supplied side would drop the unmatched rows
    assert!(!proves(
        "SELECT u.k, d.y FROM u LEFT JOIN (SELECT k, y FROM w WHERE y > 1) AS d ON u.k = d.k",
        "SELECT u.k, w.y FROM u LEFT JOIN w ON u.k = w.k WHERE w.y > 1"
    ));
    // a computed column of the null-supplied side is not NULL for an unmatched row
    assert!(!proves(
        "SELECT u.k, d.z FROM u LEFT JOIN (SELECT k, COALESCE(y, 0) AS z FROM w) AS d ON u.k = d.k",
        "SELECT u.k, COALESCE(w.y, 0) FROM u LEFT JOIN w ON u.k = w.k"
    ));
    assert!(!proves(
        "SELECT * FROM u LEFT JOIN (SELECT k FROM w) AS d ON u.k = d.k",
        "SELECT * FROM u LEFT JOIN w ON u.k = w.k"
    ));
}

#[test]
fn a_filtered_preserved_operand_filters_the_result() {
    assert!(proves(
        "SELECT d.k, w.y FROM (SELECT k FROM u WHERE v > 1) AS d LEFT JOIN w ON d.k = w.k",
        "SELECT u.k, w.y FROM u LEFT JOIN w ON u.k = w.k WHERE u.v > 1"
    ));
}

// ------------------------------------------------------------ filters

#[test]
fn a_redundant_is_not_null_is_dropped_only_in_filters() {
    assert!(proves(
        "SELECT b FROM t WHERE b > 0 AND b IS NOT NULL",
        "SELECT b FROM t WHERE b > 0"
    ));
    assert!(proves(
        "SELECT b FROM t WHERE b IN (1, 2) AND b IS NOT NULL",
        "SELECT b FROM t WHERE b IN (1, 2)"
    ));
    // as a value, FALSE and NULL differ
    assert!(!proves(
        "SELECT b > 0 AND b IS NOT NULL FROM t",
        "SELECT b > 0 FROM t"
    ));
    // an IS NOT NULL on another column is not implied
    assert!(!proves(
        "SELECT b FROM t WHERE b > 0 AND f IS NOT NULL",
        "SELECT b FROM t WHERE b > 0"
    ));
    // under OR the comparison does not decide the NULL test
    assert!(!proves(
        "SELECT b FROM t WHERE (b > 0 OR f > 0) AND b IS NOT NULL",
        "SELECT b FROM t WHERE (b > 0 OR f > 0)"
    ));
}

#[test]
fn exists_subqueries_ignore_what_they_select() {
    assert!(proves(
        "SELECT a FROM t WHERE EXISTS (SELECT * FROM u WHERE u.k = t.a)",
        "SELECT a FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.k = t.a)"
    ));
    // a grand-total aggregate always yields a row
    assert!(!proves(
        "SELECT a FROM t WHERE EXISTS (SELECT COUNT(*) FROM u WHERE u.k = t.a)",
        "SELECT a FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.k = t.a)"
    ));
}

// ------------------------------------------------------------ stars and constants

#[test]
fn star_is_the_declared_column_list() {
    assert!(proves("SELECT * FROM u", "SELECT k, v FROM u"));
    assert!(proves(
        "SELECT * FROM u",
        "SELECT u.k AS k, u.v AS v FROM u"
    ));
    // order matters
    assert!(!proves("SELECT * FROM u", "SELECT v, k FROM u"));
    // no declared columns, no expansion
    assert!(!proves("SELECT * FROM z", "SELECT k, v FROM z"));
}

#[test]
fn a_where_equality_fixes_a_declared_integer_column() {
    assert!(proves(
        "SELECT * FROM u WHERE k = 10 AND v IS NULL",
        "SELECT 10 AS k, NULL AS v FROM u WHERE k = 10 AND v IS NULL"
    ));
    // a NUMERIC literal would be another type
    let mut s = schema();
    s.add_table("n", TableSchema::new(["x"]).with_types([("x", "NUMERIC")]));
    let o = ProveOptions::default().with_schema(s);
    let r = prove_equivalent(
        "SELECT x FROM n WHERE x = 10",
        "SELECT 10 AS x FROM n WHERE x = 10",
        &o,
    );
    assert!(!r.proven(), "{r:#?}");
    // the other columns still differ
    assert!(!proves(
        "SELECT k, v FROM u WHERE k = 10",
        "SELECT 10 AS k, 10 AS v FROM u WHERE k = 10"
    ));
}

// ------------------------------------------------------------ limits and ties

#[test]
fn an_inner_limit_is_stable_when_it_orders_by_a_declared_key() {
    assert!(proves(
        "SELECT k, k AS k2 FROM u ORDER BY k LIMIT 10 OFFSET 1",
        "SELECT k, k AS k2 FROM (SELECT * FROM u ORDER BY k LIMIT 10 OFFSET 1) AS d ORDER BY k"
    ));
    // ordered by a column that can tie
    assert!(!proves(
        "SELECT v, v AS v2 FROM u ORDER BY v LIMIT 10",
        "SELECT v, v AS v2 FROM (SELECT * FROM u ORDER BY v LIMIT 10) AS d ORDER BY v"
    ));
    // no schema key
    assert!(!proves(
        "SELECT k, k AS k2 FROM w ORDER BY k LIMIT 10",
        "SELECT k, k AS k2 FROM (SELECT * FROM w ORDER BY k LIMIT 10) AS d ORDER BY k"
    ));
}

// ------------------------------------------------------------ closed queries

#[test]
fn queries_that_read_no_data_are_compared_by_value() {
    assert!(!proves(
        "SELECT * FROM (SELECT 1 AS a)",
        "SELECT * FROM (SELECT 1 AS b)"
    ));
    assert!(proves(
        "SELECT * FROM (SELECT 1 AS a UNION ALL SELECT 2) WHERE a > 1",
        "SELECT 2 AS a"
    ));
    assert!(proves(
        "SELECT a + 1 FROM (SELECT 1 AS a UNION ALL SELECT 2)",
        "SELECT 3 UNION ALL SELECT 2"
    ));
    assert!(!proves(
        "SELECT * FROM (SELECT 1 AS a UNION ALL SELECT 2) WHERE a > 0",
        "SELECT 2 AS a"
    ));
    // INT64 1 is not the string '1', and 2 rows are not 1
    assert!(!proves("SELECT 1", "SELECT '1'"));
    assert!(!proves("SELECT 1 UNION ALL SELECT 1", "SELECT 1"));
    // overflow is an error, not a value
    assert!(!proves(
        "SELECT 9223372036854775807 + 1",
        "SELECT -9223372036854775808"
    ));
}

// ------------------------------------------------------------ set operations

#[test]
fn a_parenthesised_left_set_operand_is_flat() {
    assert!(proves(
        "SELECT * FROM (SELECT k FROM u EXCEPT DISTINCT SELECT k FROM w) AS d EXCEPT DISTINCT SELECT v FROM u",
        "SELECT k FROM u EXCEPT DISTINCT SELECT k FROM w EXCEPT DISTINCT SELECT v FROM u"
    ));
    // EXCEPT is not associative to the right
    assert!(!proves(
        "SELECT k FROM u EXCEPT DISTINCT (SELECT k FROM w EXCEPT DISTINCT SELECT v FROM u)",
        "SELECT k FROM u EXCEPT DISTINCT SELECT k FROM w EXCEPT DISTINCT SELECT v FROM u"
    ));
}

// ------------------------------------------------------------ extended syntax

#[test]
fn spark_and_calcite_syntax_is_read_only_on_request() {
    let semi = "SELECT d.k FROM u AS d LEFT SEMI JOIN w ON w.k = d.k";
    let exists = "SELECT d.k FROM u AS d WHERE EXISTS (SELECT 1 FROM w WHERE w.k = d.k)";
    // BigQuery has no LEFT SEMI JOIN: the default parser refuses it
    let plain = prove_equivalent(semi, exists, &options());
    assert!(!plain.proven(), "{plain:#?}");
    assert!(plain.reason.contains("does not parse"), "{plain:#?}");
    let r = proves_extended(semi, exists);
    assert!(r.proven(), "{r:#?}");
    let anti = "SELECT d.k FROM u AS d LEFT ANTI JOIN w ON w.k = d.k";
    let not_exists = "SELECT d.k FROM u AS d WHERE NOT EXISTS (SELECT 1 FROM w WHERE w.k = d.k)";
    let r = proves_extended(anti, not_exists);
    assert!(r.proven(), "{r:#?}");
    // semi is not anti
    assert!(!proves_extended(semi, not_exists).proven());
    // VALUES tables and SUBSTRING ... FROM ... FOR
    let r = proves_extended(
        "SELECT x + y FROM (VALUES (1, 2), (3, 4)) AS t(x, y)",
        "SELECT 3 UNION ALL SELECT 7",
    );
    assert!(r.proven(), "{r:#?}");
    let r = proves_extended(
        "SELECT SUBSTRING(CAST(k AS STRING) FROM 1 FOR 2) FROM u",
        "SELECT SUBSTRING(CAST(k AS STRING), 1, 2) FROM u",
    );
    assert!(r.proven(), "{r:#?}");
    let r = proves_extended("SELECT 1 AS EXPR$0", "SELECT 1 AS EXPR$0");
    assert!(r.proven(), "{r:#?}");
}

#[test]
fn derived_operands_of_right_and_full_joins_stay_in_place() {
    // the filter on the left side of a RIGHT JOIN decides which rows match, it does not drop rows
    assert!(!proves(
        "SELECT d.k, w.y FROM (SELECT k FROM u WHERE v > 1) AS d RIGHT JOIN w ON d.k = w.k",
        "SELECT u.k, w.y FROM u RIGHT JOIN w ON u.k = w.k WHERE u.v > 1"
    ));
    assert!(!proves(
        "SELECT d.k, w.y FROM (SELECT k FROM u WHERE v > 1) AS d FULL JOIN w ON d.k = w.k",
        "SELECT u.k, w.y FROM u FULL JOIN w ON u.k = w.k WHERE u.v > 1"
    ));
}

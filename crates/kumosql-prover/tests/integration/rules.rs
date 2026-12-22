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
fn an_order_by_aggregate_keeps_the_grand_total() {
    // An aggregate in ORDER BY (or QUALIFY, or a named window) makes the select a grand total,
    // like one in its select list: `SELECT 1 AS x FROM u ORDER BY COUNT(*)` returns one row
    // whatever `u` holds, so neither the ORDER BY nor that row may go.
    for (left, right) in [
        (
            "SELECT COUNT(*) AS c FROM (SELECT 1 AS x FROM u ORDER BY COUNT(*))",
            "SELECT COUNT(*) AS c FROM u",
        ),
        (
            "SELECT x FROM (SELECT 1 AS x FROM u ORDER BY COUNTIF(k > 0))",
            "SELECT 1 AS x FROM u",
        ),
        // at the root, where the bag comparison drops an ORDER BY too
        (
            "SELECT 1 AS x FROM u ORDER BY COUNT(*)",
            "SELECT 1 AS x FROM u",
        ),
        (
            "SELECT a FROM t WHERE EXISTS (SELECT 1 FROM u WHERE FALSE ORDER BY COUNT(*))",
            "SELECT a FROM t WHERE FALSE",
        ),
        (
            "SELECT a FROM t WHERE a IN (SELECT 1 FROM u WHERE FALSE ORDER BY COUNT(*))",
            "SELECT a FROM t WHERE FALSE",
        ),
        // in QUALIFY or a named window an aggregate makes the grand total as well
        (
            "SELECT a FROM t WHERE EXISTS \
             (SELECT 1 FROM u WHERE FALSE QUALIFY MAX(COUNT(*)) OVER () >= 0)",
            "SELECT a FROM t WHERE FALSE",
        ),
        (
            "SELECT a FROM t WHERE a IN \
             (SELECT 1 FROM u WHERE FALSE QUALIFY MAX(COUNT(*)) OVER () >= 0)",
            "SELECT a FROM t WHERE FALSE",
        ),
        // the canonicalizer refuses named windows today; select_empty would not read this as
        // empty if it got here
        (
            "SELECT a FROM t WHERE a NOT IN (SELECT RANK() OVER w FROM u WHERE FALSE \
             WINDOW w AS (ORDER BY COUNT(*)))",
            "SELECT a FROM t",
        ),
    ] {
        assert!(!proves(left, right), "{left}");
    }
    // an ORDER BY that does not aggregate still goes
    assert!(proves(
        "SELECT COUNT(*) AS c FROM (SELECT k AS x FROM u ORDER BY k)",
        "SELECT COUNT(*) AS c FROM u"
    ));
    assert!(proves(
        "SELECT a FROM t WHERE EXISTS (SELECT 1 FROM u WHERE FALSE ORDER BY k)",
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
fn a_declared_not_null_column_is_nullable_in_an_on_after_a_nested_outer_join() {
    // In the outer ON, `t` may be the NULL-supplied side of the parenthesized LEFT JOIN, so its
    // declared NOT NULL column can be NULL there and the test drops rows.
    for (left, right) in [
        (
            "SELECT w.y, t.b FROM w JOIN (u LEFT JOIN t ON u.v = t.b) ON w.k = u.k AND t.a IS NOT NULL",
            "SELECT w.y, t.b FROM w JOIN (u LEFT JOIN t ON u.v = t.b) ON w.k = u.k",
        ),
        (
            "SELECT w.y, t.b FROM (u LEFT JOIN t ON u.v = t.b) JOIN w ON w.k = u.k AND t.a IS NOT NULL",
            "SELECT w.y, t.b FROM (u LEFT JOIN t ON u.v = t.b) JOIN w ON w.k = u.k",
        ),
    ] {
        assert!(!proves(left, right), "{left}");
    }
    // Without the outer join the declared fact holds in the ON.
    assert!(proves(
        "SELECT w.y, t.b FROM w JOIN (u JOIN t ON u.v = t.b) ON w.k = u.k AND t.a IS NOT NULL",
        "SELECT w.y, t.b FROM w JOIN (u JOIN t ON u.v = t.b) ON w.k = u.k",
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
fn bare_names_resolve_through_a_pass_through_star() {
    let joined = "SELECT t.a, u.v FROM t JOIN u ON t.b = u.k";
    for through in [
        "WITH s AS (SELECT * FROM t) SELECT a, v FROM s JOIN u ON b = k",
        "WITH r AS (SELECT * FROM t), s AS (SELECT * FROM r) SELECT a, v FROM s JOIN u ON b = k",
        "SELECT a, v FROM (SELECT * FROM t) AS s JOIN (SELECT * FROM u) AS q ON b = k",
    ] {
        assert!(proves(through, joined), "{through}");
    }
    for other in [
        // another column, another join
        "WITH s AS (SELECT * FROM t) SELECT f AS a, v FROM s JOIN u ON b = k",
        "WITH s AS (SELECT * FROM t) SELECT a, v FROM s LEFT JOIN u ON b = k",
        // `a` is gone from the star, or is another value
        "WITH s AS (SELECT * EXCEPT (a) FROM t) SELECT a, v FROM s JOIN u ON b = k",
        "WITH s AS (SELECT * REPLACE (b AS a) FROM t) SELECT a, v FROM s JOIN u ON b = k",
    ] {
        assert!(!proves(other, joined), "{other}");
    }
    // both sides have a `k`: a bare one is ambiguous
    assert!(!proves(
        "WITH s AS (SELECT * FROM u) SELECT k FROM s JOIN w ON v = y",
        "SELECT u.k FROM u JOIN w ON u.v = w.y"
    ));
    // no declared columns: the name may be of either table
    let undeclared = prove_equivalent(
        "WITH s AS (SELECT * FROM x) SELECT a, v FROM s JOIN z ON b = k",
        "SELECT x.a, z.v FROM x JOIN z ON x.b = z.k",
        &options(),
    );
    assert!(!undeclared.proven());
}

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

#[test]
fn empty_and_null_closed_queries_require_matching_output_types() {
    let incompatible = [
        (
            "SELECT 1 AS x FROM (SELECT 1) WHERE FALSE",
            "SELECT 'hello' AS x FROM (SELECT 1) WHERE FALSE",
        ),
        (
            "SELECT 1 AS x FROM (SELECT 1) WHERE FALSE",
            "SELECT TRUE AS x FROM (SELECT 1) WHERE FALSE",
        ),
        ("SELECT 1 + NULL AS x", "SELECT (1 = NULL) AS x"),
        (
            "SELECT NULL AS x FROM (SELECT 1) WHERE FALSE",
            "SELECT 'hello' AS x FROM (SELECT 1) WHERE FALSE",
        ),
        (
            "SELECT * FROM (SELECT 1 AS x) WHERE FALSE",
            "SELECT * FROM (SELECT 'hello' AS x) WHERE FALSE",
        ),
    ];
    for (left, right) in incompatible {
        for (a, b) in [(left, right), (right, left)] {
            let r = prove_equivalent(a, b, &ProveOptions::default());
            assert_ne!(
                r.status,
                EquivalenceStatus::Proven,
                "incompatible closed-query output types must not be proven\n  {a}\n  {b}\n{r:#?}"
            );
        }
    }
    assert_ne!(
        prove_equivalent(
            "SELECT 1 AS x FROM (SELECT 1) WHERE FALSE",
            "SELECT 'hello' AS x FROM (SELECT 1) WHERE FALSE",
            &ProveOptions {
                compare_names: false,
                ..ProveOptions::default()
            },
        )
        .status,
        EquivalenceStatus::Proven
    );

    // Same-type empty closed queries remain provable. BigQuery refuses `WHERE` without
    // `FROM` ("Query without FROM clause cannot have a WHERE clause"; see
    // tests/upstream_intake/sqlglot.rs in the kumosql crate), so an empty closed query reads
    // the one-row source `FROM (SELECT 1)`, which is valid BigQuery and returns the same rows.
    assert!(proves(
        "SELECT 1 AS x FROM (SELECT 1) WHERE FALSE",
        "SELECT 2 AS x FROM (SELECT 1) WHERE FALSE"
    ));
    assert!(proves(
        "SELECT 'a' AS x FROM (SELECT 1) WHERE FALSE",
        "SELECT 'b' AS x FROM (SELECT 1) WHERE FALSE"
    ));
    assert!(proves(
        "SELECT * FROM (SELECT 1 AS x UNION ALL SELECT 2) WHERE x > 10",
        "SELECT 1 AS x FROM (SELECT 1) WHERE FALSE"
    ));
    assert!(proves(
        "SELECT * FROM (SELECT 1 AS x UNION ALL SELECT NULL) WHERE x > 10",
        "SELECT 1 AS x FROM (SELECT 1) WHERE FALSE"
    ));
    // The queries BigQuery refuses are not proven equivalent: they have no result to compare.
    assert!(!proves(
        "SELECT 1 AS x WHERE FALSE",
        "SELECT 2 AS x WHERE FALSE"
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

#[test]
fn an_intersect_is_not_regrouped_across_branch_types() {
    // `t.a` is INT64 and `t.f` FLOAT64. A nested INTERSECT compares in its own supertype: INT64
    // 2^53 + 1 and 2^53 differ there, so the left query returns no row, while the right one
    // compares both as the FLOAT64 2^53 and returns it.
    for quantifier in ["DISTINCT", "ALL"] {
        let left = format!(
            "SELECT f AS x FROM t INTERSECT {quantifier} \
             (SELECT a AS x FROM t INTERSECT {quantifier} SELECT k AS x FROM u)"
        );
        let right = format!(
            "(SELECT f AS x FROM t INTERSECT {quantifier} SELECT a AS x FROM t) \
             INTERSECT {quantifier} SELECT k AS x FROM u"
        );
        let reordered = format!(
            "SELECT a AS x FROM t INTERSECT {quantifier} SELECT k AS x FROM u \
             INTERSECT {quantifier} SELECT f AS x FROM t"
        );
        assert!(!proves(&left, &right), "{left}");
        assert!(!proves(&right, &reordered), "{right}");
    }
    let closed = "SELECT 9007199254740992.0 AS x INTERSECT DISTINCT \
                  (SELECT 9007199254740993 AS x INTERSECT DISTINCT SELECT 9007199254740992 AS x)";
    assert!(!proves(
        closed,
        "(SELECT 9007199254740992.0 AS x INTERSECT DISTINCT SELECT 9007199254740993 AS x) \
         INTERSECT DISTINCT SELECT 9007199254740992 AS x"
    ));
    // the same grouping with its operands swapped
    assert!(proves(
        closed,
        "SELECT 9007199254740993 AS x INTERSECT DISTINCT SELECT 9007199254740992 AS x \
         INTERSECT DISTINCT SELECT 9007199254740992.0 AS x"
    ));
    // the two operands of one INTERSECT still commute, and UNION still regroups
    assert!(proves(
        "SELECT f AS x FROM t INTERSECT DISTINCT (SELECT a AS x FROM t INTERSECT DISTINCT SELECT k AS x FROM u)",
        "(SELECT k AS x FROM u INTERSECT DISTINCT SELECT a AS x FROM t) INTERSECT DISTINCT SELECT f AS x FROM t"
    ));
    assert!(proves(
        "SELECT f AS x FROM t UNION DISTINCT (SELECT a AS x FROM t UNION ALL SELECT k AS x FROM u)",
        "SELECT k AS x FROM u UNION DISTINCT SELECT a AS x FROM t UNION DISTINCT SELECT f AS x FROM t"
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

// ------------------------------------------------------------ aggregates over UNION ALL

/// The rewrite steps the canonicalizer applied to `sql`.
fn steps(sql: &str) -> Vec<String> {
    let schema = schema();
    let query = kumosql_sql::parse_query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let opts = canonical::CanonOptions {
        schema: Some(&schema),
        compare_names: false,
        ..Default::default()
    };
    canonical::canonicalize_query(&query, &opts)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .steps
}

fn fired(sql: &str, step: &str) -> bool {
    steps(sql).iter().any(|s| s == step)
}

const PULL_UP: &str = "aggregate pulled up across UNION ALL";
const PRUNE: &str = "unused UNION ALL columns pruned";
const AS_EXISTS: &str = "join with a derived table that only tests for a match read as EXISTS";

/// Two grouped branches and the rows they read.
const BRANCHES: &str = "SELECT k, COUNT(y) AS c FROM w GROUP BY k UNION ALL SELECT k, COUNT(y) FROM w WHERE y > 3 GROUP BY k";
const ROWS: &str = "SELECT k, y FROM w UNION ALL SELECT k, y FROM w WHERE y > 3";

#[test]
fn counts_minimums_and_maximums_of_grouped_branches_are_read_over_the_union_of_rows() {
    assert!(proves(
        &format!("SELECT d.k, SUM(d.c) FROM ({BRANCHES}) AS d GROUP BY d.k"),
        &format!("SELECT d.k, COUNT(d.y) FROM ({ROWS}) AS d GROUP BY d.k"),
    ));
    // COUNT(*) branches over different tables
    assert!(proves(
        "SELECT d.k, SUM(d.n) FROM (SELECT k, COUNT(*) AS n FROM w GROUP BY k UNION ALL SELECT k, COUNT(*) FROM u GROUP BY k) AS d GROUP BY d.k",
        "SELECT d.k, COUNT(*) FROM (SELECT k FROM w UNION ALL SELECT k FROM u) AS d GROUP BY d.k",
    ));
    // MIN and MAX, with a filter on the key
    for name in ["MIN", "MAX"] {
        assert!(proves(
            &format!("SELECT d.k, {name}(d.m) FROM (SELECT k, {name}(y) AS m FROM w GROUP BY k UNION ALL SELECT k, {name}(y) FROM w WHERE y > 3 GROUP BY k) AS d WHERE d.k > 1 GROUP BY d.k"),
            &format!("SELECT d.k, {name}(d.y) FROM ({ROWS}) AS d WHERE d.k > 1 GROUP BY d.k"),
        ));
    }
    // a condition on the aggregate of the outer groups
    assert!(proves(
        &format!("SELECT d.k, SUM(d.c) FROM ({BRANCHES}) AS d GROUP BY d.k HAVING SUM(d.c) > 2"),
        &format!("SELECT d.k, COUNT(d.y) FROM ({ROWS}) AS d GROUP BY d.k HAVING COUNT(d.y) > 2"),
    ));
    // the branches may group by more than the outer query does
    assert!(proves(
        "SELECT d.k, SUM(d.c) FROM (SELECT k, y, COUNT(*) AS c FROM w GROUP BY k, y UNION ALL SELECT k, y, COUNT(*) FROM w WHERE y > 3 GROUP BY k, y) AS d GROUP BY d.k",
        "SELECT d.k, COUNT(*) FROM (SELECT k FROM w UNION ALL SELECT k FROM w WHERE y > 3) AS d GROUP BY d.k",
    ));
}

#[test]
fn unused_columns_of_a_union_all_are_dropped_from_every_branch() {
    assert!(proves(
        "SELECT d.k FROM (SELECT k, y FROM w UNION ALL SELECT k, y FROM w WHERE y > 3) AS d",
        "SELECT d.k FROM (SELECT k FROM w UNION ALL SELECT k FROM w WHERE y > 3) AS d",
    ));
    assert!(proves(
        "SELECT d.k, COUNT(d.y) FROM (SELECT k, y, k AS z FROM w UNION ALL SELECT k, y, 0 FROM w) AS d GROUP BY d.k",
        "SELECT d.k, COUNT(d.y) FROM (SELECT k, y FROM w UNION ALL SELECT k, y FROM w) AS d GROUP BY d.k",
    ));
}

#[test]
fn a_union_column_that_may_fail_or_is_read_is_kept() {
    // y / k can fail (division by zero): dropping it could hide the error
    assert!(!fired(
        "SELECT d.k FROM (SELECT k, y / k AS q FROM w UNION ALL SELECT k, y FROM w) AS d",
        PRUNE
    ));
    // the whole row is read
    assert!(!fired(
        "SELECT d.* FROM (SELECT k, y FROM w UNION ALL SELECT k, y FROM w) AS d",
        PRUNE
    ));
    // DISTINCT branches: dropping a column changes which rows are duplicates
    assert!(!fired(
        "SELECT d.k FROM (SELECT DISTINCT k, y FROM w UNION ALL SELECT DISTINCT k, y FROM w) AS d",
        PRUNE
    ));
    // UNION (distinct) is not UNION ALL
    assert!(!fired(
        "SELECT d.k FROM (SELECT k, y FROM w UNION DISTINCT SELECT k, y FROM w) AS d",
        PRUNE
    ));
    assert!(!proves(
        "SELECT d.k FROM (SELECT k, y FROM w UNION DISTINCT SELECT k, y FROM w) AS d",
        "SELECT d.k FROM (SELECT k FROM w UNION DISTINCT SELECT k FROM w) AS d",
    ));
}

#[test]
fn a_union_column_that_decides_the_rows_of_its_branch_is_kept() {
    // the only aggregate of an ungrouped branch makes it one row: without it the branch returns
    // one row per row of w (2 rows against 2 * |w|)
    let total = "SELECT COUNT(*) FROM (SELECT 1 AS k, COUNT(*) AS c FROM w UNION ALL SELECT 2 AS k, MAX(y) AS c FROM w) AS d";
    assert!(!proves(
        total,
        "SELECT COUNT(*) FROM (SELECT 1 AS k FROM w UNION ALL SELECT 2 AS k FROM w) AS d",
    ));
    // GROUP BY ALL groups by the projected columns, so dropping y merges groups
    let all = "SELECT COUNT(*) FROM (SELECT k, y FROM w GROUP BY ALL UNION ALL SELECT k, y FROM w GROUP BY ALL) AS d";
    assert!(!fired(all, PRUNE));
    assert!(!proves(
        all,
        "SELECT COUNT(*) FROM (SELECT k FROM w GROUP BY ALL UNION ALL SELECT k FROM w GROUP BY ALL) AS d",
    ));
    // an aggregate of a grouped branch, or of a branch that HAVING keeps one row, still goes
    assert!(proves(
        "SELECT COUNT(*) FROM (SELECT k, COUNT(*) AS c FROM w GROUP BY k UNION ALL SELECT k, MIN(y) AS c FROM w GROUP BY k) AS d",
        "SELECT COUNT(*) FROM (SELECT k FROM w GROUP BY k UNION ALL SELECT k FROM w GROUP BY k) AS d",
    ));
    assert!(proves(
        "SELECT COUNT(*) FROM (SELECT 1 AS k, COUNT(*) AS c FROM w HAVING COUNT(*) > 0 UNION ALL SELECT 2 AS k, COUNT(*) AS c FROM w HAVING COUNT(*) > 0) AS d",
        "SELECT COUNT(*) FROM (SELECT 1 AS k FROM w HAVING COUNT(*) > 0 UNION ALL SELECT 2 AS k FROM w HAVING COUNT(*) > 0) AS d",
    ));
}

const UNREAD: &str = "unread outputs of a grouped derived table dropped";

#[test]
fn unread_outputs_of_a_grouped_derived_table_are_dropped() {
    // an aggregate next to a key, and one of two grand totals
    assert!(proves(
        "SELECT d.k FROM (SELECT k, SUM(y) AS s FROM w GROUP BY k) AS d",
        "SELECT d.k FROM (SELECT k FROM w GROUP BY k) AS d",
    ));
    assert!(proves(
        "SELECT d.m FROM (SELECT SUM(y) AS s, MAX(k) AS m FROM w) AS d",
        "SELECT d.m FROM (SELECT MAX(k) AS m FROM w) AS d",
    ));
    // ordinals of GROUP BY and of an ORDER BY without a limit
    assert!(proves(
        "SELECT d.k, d.n FROM (SELECT k, COUNT(k) AS unused, y, COUNT(*) AS n FROM w GROUP BY 1, 3 ORDER BY 4) AS d",
        "SELECT d.k, d.n FROM (SELECT k, y, COUNT(*) AS n FROM w GROUP BY 1, 2 ORDER BY 3) AS d",
    ));
    // the other side of a join
    assert!(proves(
        "SELECT u.k, d.k FROM u LEFT JOIN (SELECT k, SUM(y) AS s FROM w GROUP BY k) AS d ON u.k = d.k",
        "SELECT u.k, d.k FROM u LEFT JOIN (SELECT k FROM w GROUP BY k) AS d ON u.k = d.k",
    ));
}

#[test]
fn an_output_that_decides_the_rows_of_a_grouped_derived_table_is_kept() {
    // the only aggregate makes it one row: without it the table has one row per row of w
    let total = "SELECT COUNT(*) FROM (SELECT SUM(y) AS s FROM w) AS d";
    assert!(!fired(total, UNREAD));
    assert!(!proves(
        total,
        "SELECT COUNT(*) FROM (SELECT y FROM w) AS d"
    ));
    // the groups stay
    assert!(!proves(
        "SELECT COUNT(*) FROM (SELECT k, SUM(y) AS s FROM w GROUP BY k) AS d",
        "SELECT COUNT(*) FROM (SELECT k FROM w) AS d",
    ));
    // HAVING keeps filtering on the aggregate of a dropped alias
    assert!(!proves(
        "SELECT d.k FROM (SELECT k, SUM(y) AS s FROM w GROUP BY k HAVING s > 1) AS d",
        "SELECT d.k FROM (SELECT k FROM w GROUP BY k) AS d",
    ));
    // the reader reads every column, or a LIMIT sorts by the output
    for kept in [
        "SELECT * FROM (SELECT k, SUM(y) AS s FROM w GROUP BY k) AS d",
        "SELECT d.k FROM (SELECT k, SUM(y) AS s FROM w GROUP BY k ORDER BY 2 LIMIT 3) AS d",
    ] {
        assert!(!fired(kept, UNREAD), "{kept}");
    }
}

#[test]
fn near_misses_of_the_union_pull_up_stay_as_written() {
    let outer = |inner: &str| format!("SELECT d.k, SUM(d.c) FROM ({inner}) AS d GROUP BY d.k");
    // a global SUM of counts over no rows is NULL, a COUNT is 0
    let global = format!("SELECT SUM(d.c) FROM ({BRANCHES}) AS d");
    assert!(!fired(&global, PULL_UP));
    assert!(!proves(
        &global,
        &format!("SELECT COUNT(d.y) FROM ({ROWS}) AS d")
    ));
    // COUNT(DISTINCT) is not additive: a value may occur in both branches
    let distinct = outer("SELECT k, COUNT(DISTINCT y) AS c FROM w GROUP BY k UNION ALL SELECT k, COUNT(DISTINCT y) FROM w WHERE y > 3 GROUP BY k");
    assert!(!fired(&distinct, PULL_UP));
    assert!(!proves(
        &distinct,
        &format!("SELECT d.k, COUNT(DISTINCT d.y) FROM ({ROWS}) AS d GROUP BY d.k")
    ));
    // UNION removes a (key, count) row that both branches produce
    let union = outer("SELECT k, COUNT(y) AS c FROM w GROUP BY k UNION DISTINCT SELECT k, COUNT(y) FROM w GROUP BY k");
    assert!(!fired(&union, PULL_UP));
    assert!(!proves(
        &union,
        "SELECT d.k, COUNT(d.y) FROM (SELECT k, y FROM w UNION ALL SELECT k, y FROM w) AS d GROUP BY d.k"
    ));
    // integer sums can overflow in a branch where the total does not; float sums depend on the
    // order of the additions
    for column in ["y", "f"] {
        let sums = outer(&format!("SELECT k, SUM({column}) AS c FROM (SELECT a AS k, b AS y, f FROM t) AS w GROUP BY k UNION ALL SELECT k, SUM({column}) FROM (SELECT a AS k, b AS y, f FROM t) AS w GROUP BY k"));
        assert!(!fired(&sums, PULL_UP), "{sums}");
    }
    // a condition on the count selects groups, not rows
    let filtered =
        format!("SELECT d.k, SUM(d.c) FROM ({BRANCHES}) AS d WHERE d.c > 1 GROUP BY d.k");
    assert!(!fired(&filtered, PULL_UP));
    assert!(!proves(
        &filtered,
        &format!("SELECT d.k, COUNT(d.y) FROM ({ROWS}) AS d GROUP BY d.k")
    ));
    // an aggregate over a key counts once per group; grouping by the aggregate column
    assert!(!fired(
        &format!("SELECT d.k, SUM(d.k) FROM ({BRANCHES}) AS d GROUP BY d.k"),
        PULL_UP
    ));
    assert!(!fired(
        &format!("SELECT d.c, COUNT(*) FROM ({BRANCHES}) AS d GROUP BY d.c"),
        PULL_UP
    ));
    // COUNT of the count column; a SUM over MIN branches
    assert!(!fired(
        &format!("SELECT d.k, COUNT(d.c) FROM ({BRANCHES}) AS d GROUP BY d.k"),
        PULL_UP
    ));
    assert!(!fired(
        &outer(
            "SELECT k, MIN(y) AS c FROM w GROUP BY k UNION ALL SELECT k, MIN(y) FROM w GROUP BY k"
        ),
        PULL_UP
    ));
    // branches of different kinds, a HAVING in a branch
    assert!(!fired(
        &outer("SELECT k, COUNT(y) AS c FROM w GROUP BY k UNION ALL SELECT k, MAX(y) FROM w GROUP BY k"),
        PULL_UP
    ));
    assert!(!fired(
        &outer("SELECT k, COUNT(y) AS c FROM w GROUP BY k HAVING COUNT(y) > 1 UNION ALL SELECT k, COUNT(y) FROM w GROUP BY k"),
        PULL_UP
    ));
    // a branch without GROUP BY is one row per branch, empty or not
    assert!(!fired(
        &outer("SELECT 1 AS k, COUNT(y) AS c FROM w UNION ALL SELECT 1, COUNT(y) FROM w"),
        PULL_UP
    ));
}

// ------------------------------------------------------------ joins that only test for a match

#[test]
fn a_join_with_a_derived_table_unique_on_the_compared_columns_is_a_semi_join() {
    let exists = "SELECT t.a, t.b FROM t WHERE EXISTS (SELECT 1 FROM w WHERE w.k = t.a)";
    for derived in [
        "SELECT k FROM w GROUP BY k",
        "SELECT DISTINCT k FROM w",
        "SELECT DISTINCT k, 1 AS m FROM w",
        "SELECT k, 1 AS m FROM w GROUP BY k",
    ] {
        assert!(
            proves(
                &format!("SELECT t.a, t.b FROM t INNER JOIN ({derived}) AS d ON t.a = d.k"),
                exists
            ),
            "{derived}"
        );
    }
    // a filter inside the derived table and a composite key
    assert!(proves(
        "SELECT t.a FROM t JOIN (SELECT k FROM w WHERE y > 1 GROUP BY k) AS d ON d.k = t.a",
        "SELECT t.a FROM t WHERE EXISTS (SELECT 1 FROM w WHERE w.k = t.a AND w.y > 1)",
    ));
    assert!(proves(
        "SELECT t.a FROM t JOIN (SELECT k, y FROM w GROUP BY k, y) AS d ON t.a = d.k AND t.b = d.y",
        "SELECT t.a FROM t WHERE EXISTS (SELECT 1 FROM w WHERE w.k = t.a AND w.y = t.b)",
    ));
}

#[test]
fn near_misses_of_the_semi_join_keep_their_multiplicity() {
    let join = |derived: &str, on: &str| format!("SELECT t.a FROM t JOIN ({derived}) AS d ON {on}");
    for sql in [
        // the derived table is unique on (k, y) but only k is compared: a row matches many times
        join("SELECT k, y FROM w GROUP BY k, y", "t.a = d.k"),
        // not grouped: one row per w row
        join("SELECT k FROM w", "t.a = d.k"),
        join("SELECT DISTINCT k, y FROM w", "t.a = d.k"),
        // an inequality does not pick one row
        join("SELECT k FROM w GROUP BY k", "t.a < d.k"),
        // Comparing the integer key to FLOAT64 can make adjacent large keys equal.
        join("SELECT k FROM w GROUP BY k", "t.f = d.k"),
        join("SELECT k FROM w GROUP BY k", "t.a = d.k OR t.b = d.k"),
        // a global aggregate, and a derived table that is read elsewhere
        join("SELECT COUNT(*) AS k FROM w", "t.a = d.k"),
        // a RIGHT JOIN keeps the rows of w the semi join would drop from t
        "SELECT t.a, w.y FROM t JOIN (SELECT k FROM w GROUP BY k) AS d ON t.a = d.k RIGHT JOIN w ON w.k = t.a".to_string(),
        "SELECT t.a, d.k FROM t JOIN (SELECT k FROM w GROUP BY k) AS d ON t.a = d.k".to_string(),
        "SELECT t.a FROM t JOIN (SELECT k FROM w GROUP BY k) AS d ON t.a = d.k WHERE d.k > 1"
            .to_string(),
    ] {
        assert!(!fired(&sql, AS_EXISTS), "{sql}");
    }
    assert!(!proves(
        &join("SELECT k, y FROM w GROUP BY k, y", "t.a = d.k"),
        "SELECT t.a FROM t WHERE EXISTS (SELECT 1 FROM w WHERE w.k = t.a)",
    ));
}

#[test]
fn a_left_join_whose_unmatched_rows_are_kept_is_an_anti_join() {
    let not_exists = "SELECT t.a, t.b FROM t WHERE NOT EXISTS (SELECT 1 FROM w WHERE w.k = t.a)";
    // the test reads a column the ON condition compares, or a constant of the derived table
    for (derived, test) in [
        ("SELECT k FROM w", "d.k"),
        ("SELECT k FROM w GROUP BY k", "d.k"),
        ("SELECT k, 1 AS m FROM w GROUP BY k", "d.m"),
        ("SELECT k, y FROM w", "d.k"),
    ] {
        assert!(
            proves(
                &format!("SELECT t.a, t.b FROM t LEFT JOIN ({derived}) AS d ON t.a = d.k WHERE {test} IS NULL"),
                not_exists
            ),
            "{derived} {test}"
        );
    }
    // other filters stay
    assert!(proves(
        "SELECT t.a FROM t LEFT JOIN (SELECT k FROM w) AS d ON t.a = d.k WHERE d.k IS NULL AND t.b > 1",
        "SELECT t.a FROM t WHERE t.b > 1 AND NOT EXISTS (SELECT 1 FROM w WHERE w.k = t.a)",
    ));
}

#[test]
fn near_misses_of_the_anti_join_keep_their_null_semantics() {
    let anti = |derived: &str, on: &str, test: &str| {
        format!("SELECT t.a FROM t LEFT JOIN ({derived}) AS d ON {on} WHERE {test}")
    };
    for sql in [
        // w.y is nullable and not compared: a matched row with a NULL y passes the test
        anti("SELECT k, y FROM w", "t.a = d.k", "d.y IS NULL"),
        // IS NOT DISTINCT FROM matches NULL with NULL, so d.k is NULL in a matched row
        anti(
            "SELECT k FROM w",
            "t.b IS NOT DISTINCT FROM d.k",
            "d.k IS NULL",
        ),
        // the comparison is one branch of an OR
        anti("SELECT k FROM w", "t.a = d.k OR t.b = d.k", "d.k IS NULL"),
        // IS NOT NULL keeps the matched rows (and their multiplicity)
        anti("SELECT k FROM w", "t.a = d.k", "d.k IS NOT NULL"),
        // the derived table is read by the select list
        "SELECT t.a, d.y FROM t LEFT JOIN (SELECT k, y FROM w) AS d ON t.a = d.k WHERE d.k IS NULL"
            .to_string(),
        // a test inside an OR is not a conjunct
        anti("SELECT k FROM w", "t.a = d.k", "d.k IS NULL OR t.b > 1"),
    ] {
        assert!(!fired(&sql, AS_EXISTS), "{sql}");
    }
    assert!(!proves(
        &anti("SELECT k, y FROM w", "t.a = d.k", "d.y IS NULL"),
        "SELECT t.a FROM t WHERE NOT EXISTS (SELECT 1 FROM w WHERE w.k = t.a)",
    ));
    assert!(!proves(
        &anti(
            "SELECT k FROM w",
            "t.b IS NOT DISTINCT FROM d.k",
            "d.k IS NULL"
        ),
        "SELECT t.a FROM t WHERE NOT EXISTS (SELECT 1 FROM w WHERE w.k IS NOT DISTINCT FROM t.b)",
    ));
}

#[test]
fn leading_dollar_names_need_the_opt_in_syntax() {
    let calcite = "SELECT t.a FROM t LEFT JOIN (SELECT k, 1 AS $f1 FROM w GROUP BY k) AS d ON t.a = d.k WHERE d.$f1 IS NULL";
    let not_exists = "SELECT t.a FROM t WHERE NOT EXISTS (SELECT 1 FROM w WHERE w.k = t.a)";
    let plain = prove_equivalent(calcite, not_exists, &options());
    assert!(
        !plain.proven() && plain.reason.contains("does not parse"),
        "{plain:#?}"
    );
    let r = proves_extended(calcite, not_exists);
    assert!(r.proven(), "{r:#?}");
    // the name is only a name: a nullable column called $f1 is no marker
    let r = proves_extended(
        "SELECT t.a FROM t LEFT JOIN (SELECT k, y AS $f1 FROM w GROUP BY k, y) AS d ON t.a = d.k WHERE d.$f1 IS NULL",
        not_exists,
    );
    assert!(!r.proven(), "{r:#?}");
}

#[test]
fn an_anti_join_never_drops_a_grouping_that_adds_rows_of_its_own() {
    // ROLLUP, CUBE, grouping sets and `()` add a grand-total row whose key is NULL even when no
    // row of `w` has a NULL key, so `ON d.k IS NULL` matches it and the left join removes every
    // probe. Reading it as `NOT EXISTS (SELECT .. FROM w WHERE k IS NULL)` would keep them all.
    let anti = |group: &str| {
        format!(
            "SELECT t.a FROM t LEFT JOIN (SELECT k, 1 AS m FROM w GROUP BY {group}) AS d ON d.k IS NULL WHERE d.m IS NULL"
        )
    };
    for group in [
        "ROLLUP(k)",
        "CUBE(k)",
        "GROUPING SETS ((k), ())",
        "GROUPING SETS (())",
        "k, ROLLUP(y)",
        "()",
    ] {
        let sql = anti(group);
        // an unsupported grouping is refused outright, which is as safe as not converting
        let schema = schema();
        let converted = kumosql_sql::parse_query(&sql).ok().and_then(|q| {
            let opts = canonical::CanonOptions {
                schema: Some(&schema),
                compare_names: false,
                ..Default::default()
            };
            canonical::canonicalize_query(&q, &opts).ok()
        });
        assert!(
            converted.is_none_or(|c| !c.steps.iter().any(|s| s == AS_EXISTS)),
            "{sql}"
        );
        assert!(
            !proves(
                &sql,
                "SELECT t.a FROM t WHERE NOT EXISTS (SELECT 1 FROM w WHERE k IS NULL)"
            ),
            "{sql}"
        );
    }
    // positive controls: ordinary non-empty grouping still reads as an anti join, including over
    // an empty input and an expression key
    let ordinary = |derived: &str, on: &str, test: &str| {
        format!("SELECT t.a FROM t LEFT JOIN ({derived}) AS d ON {on} WHERE {test}")
    };
    assert!(fired(
        &ordinary(
            "SELECT k, 1 AS m FROM w GROUP BY k",
            "d.k IS NULL",
            "d.m IS NULL"
        ),
        AS_EXISTS
    ));
    assert!(proves(
        &ordinary(
            "SELECT k, 1 AS m FROM w GROUP BY k",
            "d.k IS NULL",
            "d.m IS NULL"
        ),
        "SELECT t.a FROM t WHERE NOT EXISTS (SELECT 1 FROM w WHERE k IS NULL)",
    ));
    assert!(proves(
        &ordinary(
            "SELECT k, 1 AS m FROM w WHERE FALSE GROUP BY k",
            "t.a = d.k",
            "d.m IS NULL"
        ),
        "SELECT t.a FROM t",
    ));
    assert!(proves(
        &ordinary(
            "SELECT k, y FROM w GROUP BY k, y",
            "t.a = d.k",
            "d.k IS NULL"
        ),
        "SELECT t.a FROM t WHERE NOT EXISTS (SELECT 1 FROM w WHERE w.k = t.a)",
    ));
}

// ------------------------------------------------ binding identity in the legacy canonicalizer

fn ordered_options() -> ProveOptions {
    let mut o = ProveOptions::default()
        .with_schema(ProverSchema::new().with_table("s", TableSchema::new(["a", "b", "c"])));
    o.ignore_row_order = false;
    o
}

fn proves_ordered(a: &str, b: &str) -> bool {
    prove_equivalent(a, b, &ordered_options()).proven()
}

#[test]
fn reordered_or_merged_positional_parameters_are_not_proven_equal() {
    // `b = ? AND a = ?` binds (v1, v2) as b = v1, a = v2; the sorted form binds the opposite
    assert!(!proves(
        "SELECT a FROM t WHERE b = ? AND a = ?",
        "SELECT a FROM t WHERE a = ? AND b = ?"
    ));
    // one `?` is read twice by the right side, two values are read by the left
    assert!(!proves(
        "SELECT a FROM t WHERE a = ? AND a = ?",
        "SELECT a FROM t WHERE a = ?"
    ));
    assert!(!proves(
        "SELECT a FROM t WHERE a IN (?, ?)",
        "SELECT a FROM t WHERE a = ?"
    ));
}

#[test]
fn a_single_positional_parameter_and_named_parameters_still_prove() {
    assert!(proves(
        "SELECT a FROM t WHERE b = ? AND a = 1",
        "SELECT a FROM t WHERE 1 = a AND b = ?"
    ));
    assert!(proves(
        "SELECT a FROM t WHERE b = @q AND a = @p",
        "SELECT a FROM t WHERE a = @p AND b = @q"
    ));
    assert!(!proves(
        "SELECT a FROM t WHERE a = @p AND b = @q",
        "SELECT a FROM t WHERE a = @q AND b = @p"
    ));
}

#[test]
fn an_ordinal_after_a_star_is_not_read_as_the_select_item() {
    // `SELECT *, c ... ORDER BY 2` sorts by the star's second column, b, not by c
    assert!(!proves_ordered(
        "SELECT *, c FROM s ORDER BY 2 LIMIT 1",
        "SELECT *, c FROM s ORDER BY c LIMIT 1"
    ));
    assert!(!proves_ordered(
        "SELECT *, c FROM s ORDER BY 2 LIMIT 1",
        "SELECT *, c FROM s ORDER BY b LIMIT 1"
    ));
    // controls: an ordinal before any star, an explicit list, and a name after a star
    assert!(proves_ordered(
        "SELECT c, * FROM s ORDER BY 1 LIMIT 1",
        "SELECT c, * FROM s ORDER BY c LIMIT 1"
    ));
    assert!(proves_ordered(
        "SELECT a, b, c FROM s ORDER BY 2 LIMIT 1",
        "SELECT a, b, c FROM s ORDER BY b LIMIT 1"
    ));
    assert!(proves_ordered(
        "SELECT *, c FROM s ORDER BY c LIMIT 1",
        "SELECT *, c FROM s ORDER BY s.c LIMIT 1"
    ));
    // a declared star keeps its known expansion
    assert!(proves_ordered(
        "SELECT * FROM s ORDER BY b LIMIT 1",
        "SELECT a, b, c FROM s ORDER BY b LIMIT 1"
    ));
}

#[test]
fn an_identity_projection_over_a_value_table_is_kept() {
    // The subquery returns one STRUCT column; reading its fields returns two columns.
    for outer in [
        "SELECT * FROM (SELECT AS STRUCT t.a AS x, t.b AS y FROM t)",
        "SELECT d.x AS x, d.y AS y FROM (SELECT AS STRUCT t.a AS x, t.b AS y FROM t) AS d",
    ] {
        assert!(
            !proves(outer, "SELECT AS STRUCT t.a AS x, t.b AS y FROM t"),
            "{outer}"
        );
    }
    assert!(!proves(
        "SELECT * FROM (SELECT AS VALUE STRUCT(t.a AS x, t.b AS y) FROM t)",
        "SELECT AS VALUE STRUCT(t.a AS x, t.b AS y) FROM t"
    ));
    // Over a plain subquery the projection still goes.
    assert!(proves(
        "SELECT d.x AS x, d.y AS y FROM (SELECT t.a AS x, t.b AS y FROM t) AS d",
        "SELECT t.a AS x, t.b AS y FROM t"
    ));
}

/// R-RES-06: in `GROUP BY`, `HAVING` and `ORDER BY` a select alias overrides a `FROM` column of
/// the same name (GoogleSQL query syntax). The evaluator that checks counterexamples must not
/// read the column instead.
#[test]
fn a_select_alias_overrides_a_column_of_its_name() {
    let mut s = ProverSchema::new();
    s.add_table(
        "t",
        TableSchema::new(["g", "x", "total"]).with_types([
            ("g", "INT64"),
            ("x", "INT64"),
            ("total", "INT64"),
        ]),
    );
    let options = ProveOptions::default().with_schema(s);
    for (left, right) in [
        (
            "SELECT g, SUM(x) AS total FROM t GROUP BY g, total HAVING total > 5",
            "SELECT g, SUM(x) AS total FROM t GROUP BY g, total HAVING SUM(x) > 5",
        ),
        (
            "SELECT x + 1 AS g, COUNT(*) AS n FROM t GROUP BY g",
            "SELECT x + 1 AS g, COUNT(*) AS n FROM t GROUP BY x + 1",
        ),
    ] {
        let verdict = prove_equivalent(left, right, &options);
        assert_ne!(
            verdict.status,
            EquivalenceStatus::NotEquivalent,
            "{left} / {right}: {verdict:?}"
        );
    }
    // The alias is substituted when the GROUP BY spells the column another way.
    let verdict = prove_equivalent(
        "SELECT g, SUM(x) AS total FROM t GROUP BY g, t.total HAVING total > 5",
        "SELECT g, SUM(x) AS total FROM t GROUP BY g, t.total HAVING SUM(x) > 5",
        &options,
    );
    assert!(verdict.proven(), "{verdict:?}");
    // Control: a column that is not an alias is still read as the column.
    let verdict = prove_equivalent(
        "SELECT g, SUM(x) AS s FROM t GROUP BY g, total HAVING total > 5",
        "SELECT g, SUM(x) AS s FROM t GROUP BY g, total HAVING SUM(x) > 5",
        &options,
    );
    assert_eq!(
        verdict.status,
        EquivalenceStatus::NotEquivalent,
        "{verdict:?}"
    );
}

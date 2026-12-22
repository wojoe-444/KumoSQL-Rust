use kumosql_types::static_checks::is_reserved_keyword;
use kumosql_types::{run_static_checks, StaticCheckContext, StaticCheckResult, RESERVED_KEYWORDS};

use super::common;
use common::catalog;

fn check(sql: &str) -> StaticCheckResult {
    run_static_checks(sql, &StaticCheckContext::new())
}

fn found(result: &StaticCheckResult, rule: &str) -> Vec<String> {
    result.of(rule).iter().map(|f| f.what.clone()).collect()
}

fn gaps(result: &StaticCheckResult) -> Vec<String> {
    result.gaps.iter().map(|(what, _)| what.clone()).collect()
}

#[test]
fn reserved_keyword_list() {
    assert_eq!(RESERVED_KEYWORDS.len(), 96);
    assert!(is_reserved_keyword("select") && is_reserved_keyword("Qualify"));
    assert!(
        !is_reserved_keyword("date")
            && !is_reserved_keyword("value")
            && !is_reserved_keyword("graph_table")
    );
}

// ------------------------------------------------------------------ 1. reserved_alias

#[test]
fn reserved_words_as_aliases() {
    let r = check("SELECT id AS select, cid AS end FROM orders");
    let what = found(&r, "reserved_alias");
    assert_eq!(what.len(), 2, "{r:?}");
    assert!(
        what[0].starts_with(
            "SELECT is a reserved GoogleSQL keyword and is used unquoted as a column alias"
        ),
        "{}",
        what[0]
    );
    assert!(what[1].starts_with("END is a reserved"), "{}", what[1]);
    assert!(r.of("reserved_alias")[0].fix.contains("`select`"));

    let r = check("SELECT t.a FROM orders AS from JOIN customers AS t ON TRUE");
    assert!(
        found(&r, "reserved_alias")[0].contains("table alias"),
        "{r:?}"
    );

    let r = check("WITH end AS (SELECT 1 AS x) SELECT x FROM end");
    let what = found(&r, "reserved_alias");
    assert_eq!(what.len(), 1, "{r:?}");
    assert!(what[0].contains("CTE name"), "{}", what[0]);

    let r = check("SELECT v FROM UNNEST([1]) AS v WITH OFFSET AS rows");
    assert!(
        found(&r, "reserved_alias")[0].contains("offset alias"),
        "{r:?}"
    );
}

#[test]
fn quoted_reserved_words_and_other_syntax_errors_are_not_reported() {
    let r = check("SELECT id AS `select` FROM orders");
    assert!(r.findings.is_empty() && r.gaps.is_empty(), "{r:?}");
    // a reserved word that is not an alias is a syntax error this rule does not judge
    let r = check("SELECT 1 + FROM orders");
    assert!(found(&r, "reserved_alias").is_empty());
    assert_eq!(gaps(&r), ["static checks not run"]);
    // other rules still run once the aliases are quoted
    let r = check("SELECT x AS end FROM t WHERE x NOT IN (1, NULL)");
    assert_eq!(found(&r, "reserved_alias").len(), 1);
    assert_eq!(found(&r, "not_in_null").len(), 1);
}

// ------------------------------------------------------------------ 2. subquery

#[test]
fn in_subquery_inside_a_join_condition() {
    let r = check("SELECT a.id FROM orders a JOIN customers c ON c.id IN (SELECT cid FROM orders)");
    let what = found(&r, "subquery");
    assert_eq!(what.len(), 1);
    assert!(
        what[0].starts_with("IN (SELECT ...) inside a JOIN condition"),
        "{}",
        what[0]
    );
}

#[test]
fn correlated_subqueries_bigquery_cannot_decorrelate() {
    let r = check(
        "SELECT (SELECT c.name FROM customers c WHERE c.id = o.cid LIMIT 1) AS n FROM orders o",
    );
    assert!(
        found(&r, "subquery")[0].contains("a scalar subquery with LIMIT"),
        "{r:?}"
    );

    let r =
        check("SELECT (SELECT MAX(c.name) FROM customers c WHERE c.id < o.cid) AS n FROM orders o");
    assert!(
        found(&r, "subquery")[0].contains("correlated only by an inequality"),
        "{r:?}"
    );

    let r = check("SELECT 1 FROM orders o JOIN customers c ON c.id = (SELECT MAX(x.id) FROM customers x WHERE x.name = o.cid)");
    assert!(
        found(&r, "subquery")[0].contains("it sits in a JOIN condition"),
        "{r:?}"
    );
}

#[test]
fn equality_correlation_and_uncorrelated_subqueries_are_not_findings() {
    let r =
        check("SELECT (SELECT MAX(c.name) FROM customers c WHERE c.id = o.cid) AS n FROM orders o");
    assert!(found(&r, "subquery").is_empty());
    assert_eq!(gaps(&r), ["correlated subqueries not classified"]);
    let r = check("SELECT (SELECT MAX(price) FROM orders) AS top, id FROM orders WHERE id IN (SELECT id FROM orders LIMIT 5)");
    assert!(r.findings.is_empty() && r.gaps.is_empty(), "{r:?}");
    // a correlated subquery that reads no table is fine
    let r = check("SELECT (SELECT x FROM UNNEST(o.tags) AS x LIMIT 1) AS t FROM orders o");
    assert!(found(&r, "subquery").is_empty(), "{r:?}");
}

// ------------------------------------------------------------------ 3. not_in_null

#[test]
fn not_in_a_list_holding_null() {
    let r = check("SELECT id FROM orders WHERE cid NOT IN ('a', NULL)");
    assert!(
        found(&r, "not_in_null")[0].starts_with("cid NOT IN (..., NULL) never returns a row"),
        "{r:?}"
    );
    let r = check("SELECT id FROM orders WHERE NOT (cid IN ('a', NULL))");
    assert_eq!(found(&r, "not_in_null").len(), 1);
    assert!(found(
        &check("SELECT id FROM orders WHERE cid NOT IN ('a', 'b')"),
        "not_in_null"
    )
    .is_empty());
    assert!(found(
        &check("SELECT id FROM orders WHERE cid IN ('a', NULL)"),
        "not_in_null"
    )
    .is_empty());
}

#[test]
fn not_in_a_nullable_subquery_column() {
    let sql = "SELECT id FROM orders WHERE cid NOT IN (SELECT id FROM customers)";
    // without nullability the rule says it could not decide
    let r = check(sql);
    assert!(found(&r, "not_in_null").is_empty());
    assert_eq!(gaps(&r), ["NOT IN subqueries not checked"]);
    // with a hook that says the column may be NULL
    let ctx = StaticCheckContext::new()
        .with_table("proj.sales.customers", &["id", "name"])
        .with_nullability(|table, column| {
            (table == "proj.sales.customers" && column == "id").then_some(true)
        });
    let r = run_static_checks(sql, &ctx);
    let what = found(&r, "not_in_null");
    assert_eq!(what.len(), 1, "{r:?}");
    assert!(what[0].contains("the column is nullable"), "{}", what[0]);
    assert!(r.of("not_in_null")[0].fix.starts_with("Use NOT EXISTS"));
    // REQUIRED columns, IS NOT NULL filters, literals and COUNT are never NULL
    let ctx = StaticCheckContext::new()
        .with_table("proj.sales.customers", &["id"])
        .with_nullability(|_, _| Some(false));
    assert!(run_static_checks(sql, &ctx).findings.is_empty());
    for safe in [
        "SELECT id FROM orders WHERE cid NOT IN (SELECT id FROM customers WHERE id IS NOT NULL)",
        "SELECT id FROM orders WHERE cid NOT IN (SELECT 'x' FROM customers)",
        "SELECT id FROM orders WHERE id NOT IN (SELECT COUNT(*) FROM customers)",
    ] {
        let r = check(safe);
        assert!(r.findings.is_empty() && r.gaps.is_empty(), "{safe}: {r:?}");
    }
}

#[test]
fn nullability_from_a_type_catalog() {
    let mut c = catalog();
    c.add_table_with_nullability(
        "proj.sales.flags",
        vec![
            ("code".into(), None, Some(true)),
            ("key".into(), None, Some(false)),
        ],
    );
    let ctx = StaticCheckContext::from_catalog(&c);
    let r = run_static_checks(
        "SELECT 1 FROM orders WHERE cid NOT IN (SELECT code FROM flags)",
        &ctx,
    );
    assert_eq!(found(&r, "not_in_null").len(), 1, "{r:?}");
    let r = run_static_checks(
        "SELECT 1 FROM orders WHERE cid NOT IN (SELECT key FROM flags)",
        &ctx,
    );
    assert!(r.findings.is_empty() && r.gaps.is_empty(), "{r:?}");
}

// ------------------------------------------------------------------ 4. limit_reread

#[test]
fn limit_without_order_in_a_cte_read_twice() {
    let r = check(
        "WITH c AS (SELECT id FROM orders LIMIT 10) SELECT * FROM c JOIN c AS c2 ON c.id = c2.id",
    );
    let what = found(&r, "limit_reread");
    assert_eq!(what.len(), 1, "{r:?}");
    assert!(
        what[0].starts_with("CTE c has LIMIT without ORDER BY and is read 2 times"),
        "{}",
        what[0]
    );
}

#[test]
fn limit_reread_negatives() {
    for sql in [
        "WITH c AS (SELECT id FROM orders ORDER BY id LIMIT 10) SELECT * FROM c JOIN c AS c2 ON c.id = c2.id",
        "WITH c AS (SELECT id FROM orders LIMIT 10) SELECT * FROM c",
        "WITH c AS (SELECT MAX(id) AS m FROM orders LIMIT 1) SELECT * FROM c, c AS c2",
        "WITH c AS (SELECT id FROM orders LIMIT 0) SELECT * FROM c, c AS c2",
        "WITH c AS (SELECT 1 AS x LIMIT 1) SELECT * FROM c, c AS c2",
    ] {
        assert!(found(&check(sql), "limit_reread").is_empty(), "{sql}");
    }
    let r = check("WITH c AS (SELECT 1 AS x), d AS (WITH c AS (SELECT 2 AS x) SELECT * FROM c) SELECT * FROM d");
    assert!(gaps(&r).contains(&"CTEs with a repeated name not checked for LIMIT".to_string()));
}

// ------------------------------------------------------------------ 5. duplicate_column

#[test]
fn star_plus_a_colliding_alias() {
    let ctx = StaticCheckContext::new().with_table("proj.sales.t", &["id", "x"]);
    let r = run_static_checks("SELECT t.*, x * 2 AS id FROM t", &ctx);
    let what = found(&r, "duplicate_column");
    assert_eq!(what.len(), 1, "{r:?}");
    assert!(
        what[0].starts_with("t.* already outputs a column named id"),
        "{}",
        what[0]
    );
    assert!(r.of("duplicate_column")[0].fix.contains("t.* EXCEPT (id)"));
    // EXCEPT removes the clash
    let r = run_static_checks("SELECT t.* EXCEPT (id), x * 2 AS id FROM t", &ctx);
    assert!(r.findings.is_empty(), "{r:?}");
    // CTEs and derived tables list their own columns
    let r = check("WITH c AS (SELECT 1 AS a, 2 AS b) SELECT *, 3 AS a FROM c");
    assert_eq!(found(&r, "duplicate_column").len(), 1, "{r:?}");
    let r = check("SELECT s.*, 1 AS b FROM (SELECT 1 AS a, 2 AS b) AS s");
    assert_eq!(found(&r, "duplicate_column").len(), 1, "{r:?}");
    // a table with unknown columns is a gap, not a pass
    let r = check("SELECT *, 1 AS id FROM unknown_t");
    assert!(r.findings.is_empty());
    assert_eq!(gaps(&r), ["star expansions with unknown columns"]);
}

// ------------------------------------------------------------------ 6. case_branch

#[test]
fn unreachable_case_branches() {
    let cases = [
        ("SELECT CASE WHEN x > 10 THEN 'a' WHEN x > 20 THEN 'b' END FROM t", "CASE branch 2 (x > 20) can never be reached: every row it matches is already taken by branch 1 (x > 10)"),
        ("SELECT CASE WHEN TRUE THEN 1 WHEN x = 1 THEN 2 END FROM t", "CASE branch 2 (x = 1) can never be reached: branch 1 (TRUE) is always true"),
        ("SELECT CASE WHEN x IS NULL THEN 1 WHEN x IS NOT NULL THEN 2 ELSE 3 END FROM t", "CASE ELSE can never be reached: the branches IS NULL and IS NOT NULL on the same column cover every row"),
        ("SELECT CASE x WHEN 1 THEN 'a' WHEN 1 THEN 'b' END FROM t", "CASE branch 2 (WHEN 1) can never be reached: every row it matches is already taken by branch 1 (WHEN 1)"),
        ("SELECT CASE WHEN x = 1 AND x = 2 THEN 'a' END FROM t", "CASE branch 1 (x = 1 AND x = 2) can never be reached: its condition is always false"),
        ("SELECT CASE WHEN NULL THEN 1 ELSE 2 END FROM t", "CASE branch 1 (NULL) can never be reached: its condition is NULL, which is never true"),
        ("SELECT CASE WHEN x BETWEEN 1 AND 5 THEN 1 WHEN x BETWEEN 2 AND 3 THEN 2 END FROM t", "CASE branch 2 (x BETWEEN 2 AND 3) can never be reached"),
        ("SELECT CASE WHEN s IN ('a', 'b') THEN 1 WHEN s = 'a' THEN 2 END FROM t", "CASE branch 2 (s = 'a') can never be reached"),
        ("SELECT CASE WHEN 1 = 2 THEN 'never' ELSE 'always' END FROM t", "CASE branch 1 (1 = 2) can never be reached: its condition is always false"),
        ("SELECT CASE WHEN x >= 0 OR x < 0 THEN 1 WHEN x > 5 THEN 2 END FROM t", "CASE branch 2 (x > 5) can never be reached"),
        ("SELECT CASE WHEN TRUE THEN 1 ELSE 2 END FROM t", "CASE ELSE can never be reached: branch 1 (TRUE) is always true"),
        ("SELECT CASE WHEN x > 1.50 THEN 'a' WHEN x > 1.5e0 THEN 'b' END FROM t", "CASE branch 2"),
    ];
    for (sql, expected) in cases {
        let what = found(&check(sql), "case_branch");
        assert_eq!(what.len(), 1, "{sql}: {what:?}");
        assert!(
            what[0].starts_with(expected),
            "{sql}:\n  got  {}\n  want {expected}",
            what[0]
        );
    }
}

#[test]
fn reachable_case_branches_are_quiet() {
    for sql in [
        "SELECT CASE WHEN x > 20 THEN 'b' WHEN x > 10 THEN 'a' ELSE 'c' END FROM t",
        "SELECT CASE WHEN x = 1 THEN 'a' WHEN y = 1 THEN 'b' END FROM t",
        "SELECT CASE WHEN x > 10 AND y = 1 THEN 'a' WHEN x > 20 THEN 'b' END FROM t",
        "SELECT CASE x WHEN 1 THEN 'a' WHEN 2 THEN 'b' ELSE 'c' END FROM t",
        "SELECT CASE WHEN x < 0 THEN 'neg' WHEN x = 0 THEN 'zero' ELSE 'pos' END FROM t",
        "SELECT CASE WHEN s LIKE 'a%' THEN 1 WHEN s = 'abc' THEN 2 END FROM t",
        "SELECT CASE WHEN x >= 1 THEN 1 WHEN x >= -1 THEN 2 END FROM t",
    ] {
        let r = check(sql);
        assert!(found(&r, "case_branch").is_empty(), "{sql}: {r:?}");
    }
}

// ------------------------------------------------------------------ 7. system_time

#[test]
fn system_time_on_only_some_references() {
    let r = check("SELECT * FROM orders FOR SYSTEM_TIME AS OF TIMESTAMP '2024-01-01' AS a JOIN orders AS b ON a.id = b.id");
    let what = found(&r, "system_time");
    assert_eq!(what.len(), 1, "{r:?}");
    assert!(
        what[0]
            .starts_with("orders is read 2 times but FOR SYSTEM_TIME AS OF is on only 1 of them"),
        "{}",
        what[0]
    );
    for quiet in [
        "SELECT * FROM orders FOR SYSTEM_TIME AS OF TIMESTAMP '2024-01-01' AS a JOIN orders FOR SYSTEM_TIME AS OF TIMESTAMP '2024-01-01' AS b ON a.id = b.id",
        "SELECT * FROM orders AS a JOIN orders AS b ON a.id = b.id",
        "SELECT * FROM orders FOR SYSTEM_TIME AS OF TIMESTAMP '2024-01-01'",
    ] {
        assert!(found(&check(quiet), "system_time").is_empty(), "{quiet}");
    }
    // two spellings of one known table are one table
    let ctx = StaticCheckContext::new().with_table("proj.sales.orders", &["id"]);
    let r = run_static_checks(
        "SELECT * FROM proj.sales.orders FOR SYSTEM_TIME AS OF CURRENT_TIMESTAMP() AS a, sales.orders AS b",
        &ctx,
    );
    assert_eq!(found(&r, "system_time").len(), 1, "{r:?}");
}

// ------------------------------------------------------------------ 8. cte_shadow

#[test]
fn cte_named_like_a_column_of_another_table() {
    let ctx = StaticCheckContext::new().with_table("proj.sales.t", &["c", "y"]);
    let sql = "WITH c AS (SELECT 1 AS x) SELECT c FROM t, c";
    let r = run_static_checks(sql, &ctx);
    let what = found(&r, "cte_shadow");
    assert_eq!(what.len(), 1, "{r:?}");
    assert!(
        what[0].starts_with("c is both a CTE read in FROM and a column of t"),
        "{}",
        what[0]
    );
    // an aliased CTE, or a qualified column, does not shadow
    assert!(
        run_static_checks("WITH c AS (SELECT 1 AS x) SELECT c FROM t, c AS cc", &ctx)
            .findings
            .is_empty()
    );
    assert!(
        run_static_checks("WITH c AS (SELECT 1 AS x) SELECT t.c FROM t, c", &ctx)
            .findings
            .is_empty()
    );
    // a neighbour with unknown columns is a gap
    let r = check(sql);
    assert!(r.findings.is_empty());
    assert_eq!(gaps(&r), ["CTE names that may shadow a column"]);
}

#[test]
fn clean_queries_have_no_findings_or_gaps() {
    let ctx = StaticCheckContext::from_catalog(Box::leak(Box::new(catalog())));
    for sql in [
        "SELECT id, cid FROM orders WHERE price > 1",
        "WITH c AS (SELECT cid, SUM(amount) AS total FROM orders GROUP BY cid) SELECT * FROM c ORDER BY total DESC",
        "SELECT o.id, c.name FROM orders o JOIN customers c ON o.cid = c.id",
        "FROM orders |> WHERE price > 1 |> SELECT id",
    ] {
        let r = run_static_checks(sql, &ctx);
        assert!(r.findings.is_empty() && r.gaps.is_empty(), "{sql}: {r:?}");
    }
}

#[test]
fn several_gaps_of_one_kind_are_counted() {
    let r =
        check("SELECT 1 FROM t WHERE a NOT IN (SELECT x FROM u) AND b NOT IN (SELECT y FROM v)");
    assert_eq!(gaps(&r), ["2 NOT IN subqueries not checked"]);
}

#[test]
fn partition_pruning_needs_the_partitioning() {
    use kumosql_types::partition_pruning::Partitioning;
    use kumosql_types::{run_static_checks, StaticCheckContext};
    let sql = "SELECT * FROM p.d.events WHERE CAST(day AS STRING) = '2024-01-01'";
    let silent = run_static_checks(sql, &StaticCheckContext::new());
    assert!(silent.of("partition_pruning").is_empty());
    let ctx = StaticCheckContext::new().with_partitioning(|table| {
        (table.name == "events").then(|| Partitioning {
            column: "day".into(),
            column_type: Some("DATE".into()),
            require_filter: Some(true),
            source: "schema snapshot".into(),
        })
    });
    let found = run_static_checks(sql, &ctx);
    let errors = found.of("partition_filter_required");
    assert_eq!(errors.len(), 1, "{found:?}");
    assert!(errors[0].what.contains("BigQuery refuses the query"));
    assert!(errors[0].fix.contains("day = DATE '2024-01-01'"));
    let fine = run_static_checks(
        "SELECT * FROM p.d.events WHERE day = DATE '2024-01-01'",
        &ctx,
    );
    assert!(fine.findings.is_empty() && fine.gaps.is_empty(), "{fine:?}");
}

#[test]
fn rules_read_every_clause_of_a_query() {
    // the window clause used to be skipped
    let result = check(
        "SELECT SUM(amount) OVER w AS s FROM orders WINDOW w AS (PARTITION BY id NOT IN (1, NULL))",
    );
    assert_eq!(
        found(&result, "not_in_null").len(),
        1,
        "{:?}",
        result.findings
    );
}

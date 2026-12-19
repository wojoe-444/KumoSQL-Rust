//! End-to-end tests of the evaluator: SQL text in, rows (or a failure kind) out.

use kumosql_eval::{
    evaluate, results_bag_equal, Database, EvalFailure, EvalOptions, EvalResult, EvalType, Table,
    Value,
};

fn i(n: i64) -> Value {
    Value::Int64(n)
}

fn s(x: &str) -> Value {
    Value::String(x.into())
}

fn f(x: f64) -> Value {
    Value::Float64(x)
}

fn b(x: bool) -> Value {
    Value::Bool(x)
}

const N: Value = Value::Null;

fn db() -> Database {
    let mut db = Database::new();
    db.add(
        "proj.ds.t",
        Table::new(
            vec![
                ("id".into(), EvalType::Int64),
                ("name".into(), EvalType::String),
                ("score".into(), EvalType::Float64),
                ("grp".into(), EvalType::String),
            ],
            vec![
                vec![i(1), s("ann"), f(10.0), s("a")],
                vec![i(2), s("bob"), f(20.0), s("a")],
                vec![i(3), s("cy"), N, s("b")],
                vec![i(4), N, f(40.0), s("b")],
                vec![i(5), s("eve"), f(50.0), N],
            ],
        ),
    );
    db.add(
        "customers",
        Table::new(
            vec![
                ("id".into(), EvalType::Int64),
                ("name".into(), EvalType::String),
            ],
            vec![
                vec![i(1), s("ann")],
                vec![i(2), s("bob")],
                vec![i(3), s("cy")],
            ],
        ),
    );
    db.add(
        "orders",
        Table::new(
            vec![
                ("oid".into(), EvalType::Int64),
                ("cust".into(), EvalType::Int64),
                ("amount".into(), EvalType::Int64),
            ],
            vec![
                vec![i(10), i(1), i(5)],
                vec![i(11), i(1), i(7)],
                vec![i(12), i(2), i(3)],
                vec![i(13), i(9), i(1)],
            ],
        ),
    );
    db.add(
        "nested",
        Table::new(
            vec![
                ("k".into(), EvalType::Int64),
                ("tags".into(), EvalType::array(EvalType::String)),
                (
                    "info".into(),
                    EvalType::Struct(vec![
                        (Some("city".into()), EvalType::String),
                        (
                            Some("geo".into()),
                            EvalType::Struct(vec![(Some("lat".into()), EvalType::Float64)]),
                        ),
                    ]),
                ),
            ],
            vec![
                vec![
                    i(1),
                    Value::Array(vec![s("x"), s("y")]),
                    Value::Struct(vec![
                        (Some("city".into()), s("Oslo")),
                        (
                            Some("geo".into()),
                            Value::Struct(vec![(Some("lat".into()), f(59.9))]),
                        ),
                    ]),
                ],
                vec![i(2), Value::Array(vec![]), N],
            ],
        ),
    );
    db
}

fn try_run(sql: &str) -> Result<EvalResult, EvalFailure> {
    evaluate(sql, &db(), &EvalOptions::default())
}

fn run(sql: &str) -> EvalResult {
    try_run(sql).unwrap_or_else(|e| panic!("{sql}\n  failed: {e}"))
}

fn rows(sql: &str) -> Vec<Vec<Value>> {
    run(sql).rows
}

fn row(sql: &str) -> Vec<Value> {
    let r = rows(sql);
    assert_eq!(r.len(), 1, "{sql} returned {r:?}");
    r.into_iter().next().unwrap()
}

fn one(sql: &str) -> Value {
    let r = row(sql);
    assert_eq!(r.len(), 1, "{sql} returned {r:?}");
    r.into_iter().next().unwrap()
}

fn sorted(mut rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    rows.sort_by_key(|r| format!("{r:?}"));
    rows
}

fn fails(sql: &str) -> EvalFailure {
    match try_run(sql) {
        Ok(r) => panic!("{sql}\n  unexpectedly returned {:?}", r.rows),
        Err(e) => e,
    }
}

fn unsupported(sql: &str) {
    let e = fails(sql);
    assert!(e.is_unsupported(), "{sql}: expected Unsupported, got {e}");
}

fn analysis(sql: &str) {
    let e = fails(sql);
    assert!(
        e.is_analysis_error(),
        "{sql}: expected AnalysisError, got {e}"
    );
}

fn runtime(sql: &str) {
    let e = fails(sql);
    assert!(
        e.is_runtime_error(),
        "{sql}: expected RuntimeError, got {e}"
    );
}

// --- three-valued logic and NULL semantics --------------------------------------------------------------------

#[test]
fn three_valued_logic() {
    assert_eq!(
        row("SELECT NULL AND FALSE, NULL AND TRUE, NULL OR TRUE, NULL OR FALSE, NOT CAST(NULL AS BOOL)"),
        vec![b(false), N, b(true), N, N]
    );
    assert_eq!(
        row("SELECT NULL = NULL, 1 = NULL, NULL != 1, NULL IS NULL"),
        vec![N, N, N, b(true)]
    );
    assert_eq!(
        row("SELECT TRUE IS NOT FALSE, CAST(NULL AS BOOL) IS TRUE, CAST(NULL AS BOOL) IS NOT TRUE"),
        vec![b(true), b(false), b(true)]
    );
}

#[test]
fn where_keeps_only_true_rows() {
    assert_eq!(
        sorted(rows("SELECT id FROM proj.ds.t WHERE score > 15")),
        vec![vec![i(2)], vec![i(4)], vec![i(5)]]
    );
    assert_eq!(
        rows("SELECT id FROM proj.ds.t WHERE NOT (score > 15) ORDER BY id"),
        vec![vec![i(1)]]
    );
}

#[test]
fn in_and_not_in_with_null() {
    assert_eq!(
        row("SELECT 1 IN (1, NULL), 2 IN (1, NULL), 2 NOT IN (1, NULL), 1 NOT IN (2, 3)"),
        vec![b(true), N, N, b(true)]
    );
    assert_eq!(
        row("SELECT NULL IN (1, 2), 1 IN UNNEST([1, 2]), 3 IN UNNEST(CAST([] AS ARRAY<INT64>))"),
        vec![N, b(true), b(false)]
    );
    assert_eq!(
        one("SELECT 5 NOT IN (SELECT score FROM proj.ds.t)"),
        N,
        "NOT IN over a subquery containing NULL is unknown"
    );
    assert_eq!(
        one("SELECT COUNT(*) FROM proj.ds.t WHERE id NOT IN (SELECT cust FROM orders)"),
        i(3)
    );
}

#[test]
fn between_like_distinct() {
    assert_eq!(row("SELECT 2 BETWEEN 1 AND 3, 5 BETWEEN 1 AND NULL, 0 BETWEEN 1 AND NULL, 2 NOT BETWEEN 1 AND 3"), vec![b(true), N, b(false), b(false)]);
    assert_eq!(
        row(
            r"SELECT 'abc' LIKE 'a%', 'abc' LIKE 'a_c', 'a%c' LIKE 'a\\%c', 'abc' LIKE 'a\\%c', 'ABC' LIKE 'a%'"
        ),
        vec![b(true), b(true), b(true), b(false), b(false)]
    );
    assert_eq!(
        row("SELECT 'apple' LIKE ANY ('a%', 'z%'), 'apple' LIKE ALL ('a%', 'z%'), 'apple' NOT LIKE ALL ('b%', 'c%')"),
        vec![b(true), b(false), b(true)]
    );
    assert_eq!(
        row("SELECT NULL IS DISTINCT FROM NULL, 1 IS DISTINCT FROM NULL, 1 IS NOT DISTINCT FROM 1"),
        vec![b(false), b(true), b(true)]
    );
}

// --- arithmetic, overflow and SAFE ----------------------------------------------------------------------------

#[test]
fn integer_overflow_is_a_runtime_error() {
    runtime("SELECT 9223372036854775807 + 1");
    runtime("SELECT -9223372036854775807 - 2");
    runtime("SELECT 4611686018427387904 * 2");
    assert_eq!(one("SELECT -9223372036854775808"), i(i64::MIN));
    assert_eq!(one("SELECT SAFE_ADD(9223372036854775807, 1)"), N);
    assert_eq!(one("SELECT SAFE_MULTIPLY(3, 4)"), i(12));
    assert_eq!(one("SELECT SAFE_NEGATE(-9223372036854775808)"), N);
    runtime("SELECT SUM(x) FROM UNNEST([9223372036854775807, 1]) AS x");
}

#[test]
fn division_and_safe_division() {
    assert_eq!(
        row("SELECT 7 / 2, DIV(7, 2), MOD(-7, 2), DIV(-7, 2)"),
        vec![f(3.5), i(3), i(-1), i(-3)]
    );
    runtime("SELECT 1 / 0");
    runtime("SELECT MOD(1, 0)");
    assert_eq!(
        row("SELECT SAFE_DIVIDE(1, 0), SAFE_DIVIDE(6, 3), IEEE_DIVIDE(1, 0)"),
        vec![N, f(2.0), f(f64::INFINITY)]
    );
    assert!(one("SELECT IEEE_DIVIDE(0, 0)").as_f64().unwrap().is_nan());
}

#[test]
fn safe_prefix_and_safe_cast() {
    assert_eq!(row("SELECT SAFE_CAST('x' AS INT64), SAFE_CAST('12' AS INT64), SAFE.SQRT(-1), SAFE.SUBSTR('abc', 1, -1)"), vec![N, i(12), N, N]);
    runtime("SELECT CAST('x' AS INT64)");
    runtime("SELECT SAFE.SQRT(1 / 0)");
    assert_eq!(one("SELECT SAFE.LOG(-1, 2)"), N);
}

#[test]
fn numeric_is_exact() {
    assert_eq!(
        one("SELECT CAST(NUMERIC '1.1' + NUMERIC '2.2' AS STRING)"),
        s("3.3")
    );
    assert_eq!(
        one("SELECT CAST(NUMERIC '1' / 3 AS STRING)"),
        s("0.333333333")
    );
    assert_eq!(
        one("SELECT CAST(SUM(x) AS STRING) FROM UNNEST([NUMERIC '0.1', NUMERIC '0.2']) AS x"),
        s("0.3")
    );
    assert_eq!(
        one("SELECT CAST(0.1 + 0.2 AS STRING)"),
        s("0.30000000000000004")
    );
    assert_eq!(one("SELECT ROUND(NUMERIC '2.5') = NUMERIC '3'"), b(true));
}

#[test]
fn decimal_boundaries_report_sql_outcomes() {
    assert_eq!(
        one("SELECT ROUND(NUMERIC '-1', -29)"),
        Value::Numeric(0.into())
    );
    runtime("SELECT NUMERIC '33922749158348355422663814.614872973' / NUMERIC '0.000099690'");
    assert_eq!(
        one("SELECT SAFE_DIVIDE(NUMERIC '33922749158348355422663814.614872973', NUMERIC '0.000099690')"),
        N
    );
    for ty in ["NUMERIC", "BIGNUMERIC"] {
        runtime(&format!("SELECT CAST('1e9223372036854775807' AS {ty})"));
        assert_eq!(
            one(&format!(
                "SELECT CAST('1.1e-9223372036854775808' AS {ty}) = {ty} '0'"
            )),
            b(true)
        );
    }
}

#[test]
fn bigquery_types_flow_through_case_and_coalesce() {
    let r = run("SELECT CASE WHEN id = 1 THEN 1 ELSE 2.5 END AS v FROM proj.ds.t WHERE id = 1");
    assert_eq!(r.columns[0].1, EvalType::Float64);
    assert_eq!(r.rows, vec![vec![f(1.0)]]);
    assert_eq!(row("SELECT COALESCE(NULL, 2, 3), IFNULL(NULL, 'x'), NULLIF(1, 1), NULLIF(1, 2), IF(1 < 2, 'yes', 'no')"), vec![i(2), s("x"), N, i(1), s("yes")]);
    assert_eq!(row("SELECT CASE 2 WHEN 1 THEN 'one' WHEN 2 THEN 'two' END, CASE NULL WHEN NULL THEN 1 ELSE 0 END"), vec![s("two"), i(0)]);
    analysis("SELECT 1 = 'a'");
}

// --- FROM, joins, subqueries ----------------------------------------------------------------------------------

#[test]
fn joins() {
    assert_eq!(
        sorted(rows(
            "SELECT c.name, o.oid FROM customers c JOIN orders o ON o.cust = c.id"
        )),
        vec![
            vec![s("ann"), i(10)],
            vec![s("ann"), i(11)],
            vec![s("bob"), i(12)]
        ]
    );
    assert_eq!(
        sorted(rows(
            "SELECT c.name, o.oid FROM customers c LEFT JOIN orders o ON o.cust = c.id"
        )),
        vec![
            vec![s("ann"), i(10)],
            vec![s("ann"), i(11)],
            vec![s("bob"), i(12)],
            vec![s("cy"), N]
        ]
    );
    assert_eq!(
        sorted(rows(
            "SELECT c.name, o.oid FROM customers c RIGHT JOIN orders o ON o.cust = c.id"
        )),
        vec![
            vec![N, i(13)],
            vec![s("ann"), i(10)],
            vec![s("ann"), i(11)],
            vec![s("bob"), i(12)]
        ]
    );
    assert_eq!(
        rows("SELECT COUNT(*) FROM customers c FULL JOIN orders o ON o.cust = c.id"),
        vec![vec![i(5)]]
    );
    assert_eq!(
        rows("SELECT COUNT(*) FROM customers CROSS JOIN orders"),
        vec![vec![i(12)]]
    );
    analysis("SELECT * FROM customers LEFT JOIN orders");
}

#[test]
fn join_using_merges_the_column() {
    let r = run("SELECT * FROM customers JOIN (SELECT cust AS id, amount FROM orders) USING (id) ORDER BY amount");
    assert_eq!(
        r.columns
            .iter()
            .map(|(n, _)| n.clone().unwrap())
            .collect::<Vec<_>>(),
        vec!["id", "name", "amount"]
    );
    assert_eq!(
        r.rows,
        vec![
            vec![i(2), s("bob"), i(3)],
            vec![i(1), s("ann"), i(5)],
            vec![i(1), s("ann"), i(7)]
        ]
    );
    assert_eq!(
        sorted(rows(
            "SELECT id FROM customers FULL JOIN (SELECT cust AS id FROM orders) USING (id)"
        )),
        vec![vec![i(1)], vec![i(1)], vec![i(2)], vec![i(3)], vec![i(9)]]
    );
}

#[test]
fn correlated_subqueries() {
    assert_eq!(
        rows("SELECT name, (SELECT SUM(amount) FROM orders WHERE cust = c.id) AS total FROM customers c ORDER BY id"),
        vec![vec![s("ann"), i(12)], vec![s("bob"), i(3)], vec![s("cy"), N]]
    );
    assert_eq!(
        rows("SELECT name FROM customers c WHERE EXISTS (SELECT 1 FROM orders o WHERE o.cust = c.id) ORDER BY name"),
        vec![vec![s("ann")], vec![s("bob")]]
    );
    runtime("SELECT (SELECT oid FROM orders)");
    assert_eq!(one("SELECT (SELECT oid FROM orders WHERE oid > 100)"), N);
}

#[test]
fn unnest_with_offset_and_correlated_unnest() {
    assert_eq!(
        rows("SELECT x, o FROM UNNEST(['a', 'b', 'c']) AS x WITH OFFSET AS o ORDER BY o"),
        vec![vec![s("a"), i(0)], vec![s("b"), i(1)], vec![s("c"), i(2)]]
    );
    assert_eq!(
        sorted(rows("SELECT k, tag FROM nested, UNNEST(tags) AS tag")),
        vec![vec![i(1), s("x")], vec![i(1), s("y")]]
    );
    assert_eq!(
        sorted(rows(
            "SELECT k, tag FROM nested LEFT JOIN UNNEST(nested.tags) AS tag"
        )),
        vec![vec![i(1), s("x")], vec![i(1), s("y")], vec![i(2), N]]
    );
    assert_eq!(
        one("SELECT SUM(x) FROM UNNEST(GENERATE_ARRAY(1, 10)) AS x"),
        i(55)
    );
}

#[test]
fn ctes_and_recursive_ctes() {
    assert_eq!(
        rows("WITH big AS (SELECT * FROM orders WHERE amount > 4), n AS (SELECT COUNT(*) AS c FROM big) SELECT c FROM n"),
        vec![vec![i(2)]]
    );
    assert_eq!(
        rows("WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 5) SELECT SUM(n) FROM r"),
        vec![vec![i(15)]]
    );
    runtime(
        "WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r) SELECT COUNT(*) FROM r",
    );
    analysis("WITH a AS (SELECT 1), a AS (SELECT 2) SELECT * FROM a");
}

// --- grouping -------------------------------------------------------------------------------------------------

#[test]
fn group_by_having_and_aliases() {
    assert_eq!(
        rows("SELECT grp, COUNT(*) AS n, SUM(score) AS total FROM proj.ds.t GROUP BY grp ORDER BY grp NULLS LAST"),
        vec![vec![s("a"), i(2), f(30.0)], vec![s("b"), i(2), f(40.0)], vec![N, i(1), f(50.0)]]
    );
    assert_eq!(
        rows("SELECT grp AS g, COUNT(*) AS n FROM proj.ds.t GROUP BY 1 HAVING n > 1 ORDER BY g"),
        vec![vec![s("a"), i(2)], vec![s("b"), i(2)]]
    );
    assert_eq!(
        rows("SELECT grp AS g FROM proj.ds.t GROUP BY g HAVING COUNT(*) = 1"),
        vec![vec![N]]
    );
    analysis("SELECT name, COUNT(*) FROM proj.ds.t GROUP BY grp");
    assert_eq!(one("SELECT COUNT(*) FROM proj.ds.t WHERE id > 100"), i(0));
    assert_eq!(
        rows("SELECT grp, COUNT(*) FROM proj.ds.t WHERE id > 100 GROUP BY grp"),
        Vec::<Vec<Value>>::new()
    );
}

#[test]
fn rollup_and_grouping() {
    let r = rows(
        "SELECT grp, GROUPING(grp) AS g, COUNT(*) AS n FROM proj.ds.t WHERE grp IS NOT NULL GROUP BY ROLLUP(grp) ORDER BY g, grp",
    );
    assert_eq!(
        r,
        vec![
            vec![s("a"), i(0), i(2)],
            vec![s("b"), i(0), i(2)],
            vec![N, i(1), i(4)]
        ]
    );
    assert_eq!(
        rows("SELECT COUNT(*) FROM proj.ds.t GROUP BY CUBE(grp, id)").len(),
        1 + 3 + 5 + 5
    );
}

#[test]
fn aggregates() {
    assert_eq!(
        row("SELECT COUNT(score), COUNT(DISTINCT grp), AVG(score), MIN(name), MAX(id), LOGICAL_AND(id > 0), BIT_XOR(id) FROM proj.ds.t"),
        vec![i(4), i(2), f(30.0), s("ann"), i(5), b(true), i(1)]
    );
    assert_eq!(one("SELECT COUNTIF(score > 15) FROM proj.ds.t"), i(3));
    assert_eq!(
        one("SELECT STRING_AGG(name, '|' ORDER BY id DESC) FROM proj.ds.t"),
        s("eve|cy|bob|ann")
    );
    assert_eq!(
        one("SELECT ARRAY_AGG(id IGNORE NULLS ORDER BY id DESC LIMIT 2) FROM proj.ds.t"),
        Value::Array(vec![i(5), i(4)])
    );
    assert_eq!(
        one("SELECT ARRAY_AGG(DISTINCT grp IGNORE NULLS ORDER BY grp) FROM proj.ds.t"),
        Value::Array(vec![s("a"), s("b")])
    );
    let r = run("SELECT VAR_SAMP(score), STDDEV_POP(score) FROM proj.ds.t");
    assert!(r.inexact);
    let var = r.rows[0][0].as_f64().unwrap();
    assert!((var - 333.3333333333333).abs() < 1e-9);
    assert_eq!(
        one("SELECT SUM(x) FROM UNNEST(CAST([] AS ARRAY<INT64>)) AS x"),
        N
    );
}

#[test]
fn nondeterminism_is_reported() {
    let r = run("SELECT ANY_VALUE(name) FROM proj.ds.t");
    assert!(!r.deterministic);
    let r = run("SELECT id FROM proj.ds.t LIMIT 2");
    assert!(!r.deterministic);
    let r = run("SELECT id FROM proj.ds.t ORDER BY id LIMIT 2");
    assert!(r.deterministic && r.ordered);
    let r = run("SELECT APPROX_COUNT_DISTINCT(id) FROM proj.ds.t");
    assert!(!r.deterministic);
    let r = run("SELECT ARRAY_AGG(id) FROM proj.ds.t");
    assert!(!r.deterministic);
    let r = run("SELECT ROW_NUMBER() OVER (ORDER BY grp) FROM proj.ds.t");
    assert!(
        !r.deterministic,
        "ROW_NUMBER over ties in the ORDER BY depends on their order"
    );
}

// --- windows --------------------------------------------------------------------------------------------------

#[test]
fn window_extreme_numeric_range() {
    // Both keys fit NUMERIC. The extreme frame endpoints exceed i128 when scaled.
    let query = "SELECT
        COUNT(*) OVER (ORDER BY x RANGE BETWEEN NUMERIC '90000000000000000000000000000' PRECEDING AND CURRENT ROW),
        COUNT(*) OVER (ORDER BY x RANGE BETWEEN CURRENT ROW AND NUMERIC '90000000000000000000000000000' FOLLOWING)
        FROM UNNEST([NUMERIC '-90000000000000000000000000000', NUMERIC '0', NUMERIC '90000000000000000000000000000']) AS x
        ORDER BY x";
    assert_eq!(
        rows(query),
        vec![vec![i(1), i(2)], vec![i(2), i(2)], vec![i(2), i(1)]]
    );
}

#[test]
fn window_extreme_offsets() {
    let result = rows(
        "SELECT LEAD(id, 9223372036854775807, -1) OVER (ORDER BY id),
                LAG(id, 9223372036854775807, -2) OVER (ORDER BY id),
                NTILE(4294967296) OVER (ORDER BY id),
                COUNT(*) OVER (ORDER BY id ROWS BETWEEN 4294967296 FOLLOWING AND UNBOUNDED FOLLOWING)
         FROM proj.ds.t ORDER BY id",
    );
    assert_eq!(
        result,
        (1..=5)
            .map(|id| vec![i(-1), i(-2), i(id), i(0)])
            .collect::<Vec<_>>()
    );
}

#[test]
fn window_functions() {
    assert_eq!(
        rows("SELECT id, ROW_NUMBER() OVER (ORDER BY id DESC) AS rn, RANK() OVER (ORDER BY grp) AS rk FROM proj.ds.t ORDER BY id"),
        vec![
            vec![i(1), i(5), i(2)],
            vec![i(2), i(4), i(2)],
            vec![i(3), i(3), i(4)],
            vec![i(4), i(2), i(4)],
            vec![i(5), i(1), i(1)],
        ]
    );
    assert_eq!(
        rows("SELECT id, SUM(id) OVER (ORDER BY id) AS running, SUM(id) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS w FROM proj.ds.t ORDER BY id"),
        vec![
            vec![i(1), i(1), i(3)],
            vec![i(2), i(3), i(6)],
            vec![i(3), i(6), i(9)],
            vec![i(4), i(10), i(12)],
            vec![i(5), i(15), i(9)],
        ]
    );
    assert_eq!(
        rows("SELECT id, LAG(id) OVER (ORDER BY id), LEAD(id, 2, -1) OVER (ORDER BY id), FIRST_VALUE(id) OVER (PARTITION BY grp ORDER BY id) FROM proj.ds.t ORDER BY id"),
        vec![
            vec![i(1), N, i(3), i(1)],
            vec![i(2), i(1), i(4), i(1)],
            vec![i(3), i(2), i(5), i(3)],
            vec![i(4), i(3), i(-1), i(3)],
            vec![i(5), i(4), i(-1), i(5)],
        ]
    );
    assert_eq!(
        rows("SELECT id, DENSE_RANK() OVER w, NTILE(2) OVER (ORDER BY id) FROM proj.ds.t WINDOW w AS (ORDER BY grp DESC) ORDER BY id"),
        vec![vec![i(1), i(2), i(1)], vec![i(2), i(2), i(1)], vec![i(3), i(1), i(1)], vec![i(4), i(1), i(2)], vec![i(5), i(3), i(2)]]
    );
    assert_eq!(
        rows("SELECT id FROM proj.ds.t QUALIFY ROW_NUMBER() OVER (PARTITION BY grp ORDER BY id DESC) = 1 ORDER BY id"),
        vec![vec![i(2)], vec![i(4)], vec![i(5)]]
    );
    assert_eq!(
        rows("SELECT grp, SUM(SUM(id)) OVER () AS total FROM proj.ds.t GROUP BY grp ORDER BY grp NULLS FIRST"),
        vec![vec![N, i(15)], vec![s("a"), i(15)], vec![s("b"), i(15)]]
    );
    assert_eq!(
        rows("SELECT x, SUM(x) OVER (ORDER BY x RANGE BETWEEN 2 PRECEDING AND CURRENT ROW) FROM UNNEST([1, 2, 4, 7]) AS x ORDER BY x"),
        vec![vec![i(1), i(1)], vec![i(2), i(3)], vec![i(4), i(6)], vec![i(7), i(7)]]
    );
    analysis("SELECT RANK() OVER () FROM proj.ds.t");
}

// --- set operations -------------------------------------------------------------------------------------------

#[test]
fn set_operations() {
    assert_eq!(
        rows("SELECT 1 UNION ALL SELECT 1 UNION ALL SELECT 2").len(),
        3
    );
    assert_eq!(
        sorted(rows(
            "SELECT 1 AS x UNION DISTINCT SELECT 1 UNION DISTINCT SELECT 2"
        )),
        vec![vec![i(1)], vec![i(2)]]
    );
    assert_eq!(
        sorted(rows(
            "SELECT id FROM customers INTERSECT DISTINCT SELECT cust FROM orders"
        )),
        vec![vec![i(1)], vec![i(2)]]
    );
    assert_eq!(
        rows("SELECT id FROM customers EXCEPT DISTINCT SELECT cust FROM orders"),
        vec![vec![i(3)]]
    );
    let r = run("SELECT 1 AS x UNION ALL SELECT 2.5");
    assert_eq!(r.columns[0].1, EvalType::Float64);
    analysis("SELECT 1 UNION SELECT 2");
    analysis("SELECT 1, 2 UNION ALL SELECT 1");
    unsupported("SELECT 1 INTERSECT ALL SELECT 1");
}

#[test]
fn set_operations_by_name() {
    assert_eq!(
        rows("SELECT 1 AS a, 2 AS b UNION ALL BY NAME SELECT 3 AS b, 4 AS a"),
        vec![vec![i(1), i(2)], vec![i(4), i(3)]]
    );
    assert_eq!(
        rows("SELECT 1 AS a, 2 AS b UNION ALL CORRESPONDING SELECT 3 AS b, 5 AS c"),
        vec![vec![i(2)], vec![i(3)]]
    );
    assert_eq!(
        rows("SELECT 1 AS a FULL UNION ALL BY NAME SELECT 2 AS b"),
        vec![vec![i(1), N], vec![N, i(2)]]
    );
    analysis("SELECT 1 AS a UNION ALL STRICT CORRESPONDING SELECT 2 AS b");
}

// --- SELECT forms ---------------------------------------------------------------------------------------------

#[test]
fn star_except_replace_and_value_tables() {
    let r = run(
        "SELECT * EXCEPT (score, grp) REPLACE (UPPER(name) AS name) FROM proj.ds.t WHERE id = 1",
    );
    assert_eq!(r.rows, vec![vec![i(1), s("ANN")]]);
    let r = run("SELECT AS STRUCT id, name FROM customers WHERE id = 2");
    assert!(r.value_table);
    assert_eq!(
        r.rows,
        vec![vec![Value::Struct(vec![
            (Some("id".into()), i(2)),
            (Some("name".into()), s("bob"))
        ])]]
    );
    assert_eq!(
        rows("SELECT DISTINCT grp FROM proj.ds.t ORDER BY grp DESC NULLS LAST"),
        vec![vec![s("b")], vec![s("a")], vec![N]]
    );
    assert_eq!(
        rows("SELECT id FROM proj.ds.t ORDER BY score DESC LIMIT 2 OFFSET 1"),
        vec![vec![i(4)], vec![i(2)]]
    );
    assert_eq!(
        rows("SELECT id FROM proj.ds.t ORDER BY score NULLS FIRST LIMIT 1"),
        vec![vec![i(3)]]
    );
}

#[test]
fn structs_arrays_and_subscripts() {
    assert_eq!(
        row("SELECT info.city, info.geo.lat FROM nested WHERE k = 1"),
        vec![s("Oslo"), f(59.9)]
    );
    assert_eq!(one("SELECT STRUCT(1 AS a, 'x' AS b).b"), s("x"));
    assert_eq!(
        row("SELECT [1, 2, 3][OFFSET(1)], [1, 2, 3][ORDINAL(1)], [1, 2][SAFE_OFFSET(5)]"),
        vec![i(2), i(1), N]
    );
    runtime("SELECT [1, 2][OFFSET(2)]");
    assert_eq!(
        one("SELECT ARRAY(SELECT id FROM customers ORDER BY id DESC)"),
        Value::Array(vec![i(3), i(2), i(1)])
    );
    assert_eq!(
        one("SELECT ARRAY_LENGTH(tags) FROM nested WHERE k = 2"),
        i(0)
    );
    runtime("SELECT [1, NULL]");
    assert_eq!(one("SELECT ARRAY_LENGTH([1, NULL])"), i(2));
    assert_eq!(one("SELECT WITH(a AS 1, b AS a + 1, a * 10 + b)"), i(12));
}

#[test]
fn query_parameters() {
    let opts = EvalOptions::default().with_param("min", EvalType::Int64, i(3));
    let r = evaluate(
        "SELECT COUNT(*) FROM proj.ds.t WHERE id >= @min",
        &db(),
        &opts,
    )
    .unwrap();
    assert_eq!(r.rows, vec![vec![i(3)]]);
    analysis("SELECT @missing");
}

// --- pipe syntax ----------------------------------------------------------------------------------------------

#[test]
fn pipe_syntax() {
    assert_eq!(
        rows("FROM proj.ds.t |> WHERE score IS NOT NULL |> AGGREGATE COUNT(*) AS n, SUM(score) AS total GROUP BY grp |> ORDER BY n DESC, grp"),
        vec![vec![s("a"), i(2), f(30.0)], vec![N, i(1), f(50.0)], vec![s("b"), i(1), f(40.0)]]
    );
    assert_eq!(
        rows("FROM customers |> EXTEND id * 10 AS big |> WHERE big > 10 |> SELECT name, big |> ORDER BY big"),
        vec![vec![s("bob"), i(20)], vec![s("cy"), i(30)]]
    );
    assert_eq!(
        rows("FROM customers AS c |> JOIN orders AS o ON o.cust = c.id |> AGGREGATE SUM(amount) AS total GROUP AND ORDER BY c.name"),
        vec![vec![s("ann"), i(12)], vec![s("bob"), i(3)]]
    );
    assert_eq!(
        rows("FROM customers |> SET name = UPPER(name) |> DROP id |> RENAME name AS who |> ORDER BY who |> LIMIT 2"),
        vec![vec![s("ANN")], vec![s("BOB")]]
    );
    assert_eq!(
        rows("SELECT id FROM customers |> WHERE id > 1 |> AS x |> SELECT x.id |> ORDER BY id"),
        vec![vec![i(2)], vec![i(3)]]
    );
    assert_eq!(
        rows("FROM customers |> SELECT id |> UNION ALL (SELECT 7) |> ORDER BY id DESC |> LIMIT 1"),
        vec![vec![i(7)]]
    );
    assert_eq!(
        rows("FROM orders |> AGGREGATE COUNT(*) AS n"),
        vec![vec![i(4)]]
    );
    assert_eq!(
        sorted(rows("FROM proj.ds.t |> SELECT grp |> DISTINCT")).len(),
        3
    );
    let r = run("FROM customers |> EXTEND ROW_NUMBER() OVER (ORDER BY id DESC) AS rn |> WHERE rn = 1 |> SELECT name");
    assert_eq!(r.rows, vec![vec![s("cy")]]);
}

// --- functions ------------------------------------------------------------------------------------------------

#[test]
fn string_functions() {
    assert_eq!(
        row("SELECT CONCAT('a', 'b', 'c'), LENGTH('héllo'), BYTE_LENGTH('héllo'), UPPER('abc'), LOWER('ÀB'), TRIM('  x  '), LTRIM('xxy', 'x')"),
        vec![s("abc"), i(5), i(6), s("ABC"), s("àb"), s("x"), s("y")]
    );
    assert_eq!(
        row("SELECT SUBSTR('abcdef', 2, 3), SUBSTR('abcdef', -2), LEFT('abc', 2), RIGHT('abc', 2), REPLACE('aXbX', 'X', '-'), REVERSE('abc'), REPEAT('ab', 3)"),
        vec![s("bcd"), s("ef"), s("ab"), s("bc"), s("a-b-"), s("cba"), s("ababab")]
    );
    assert_eq!(
        row("SELECT LPAD('7', 3, '0'), RPAD('ab', 5, 'xy'), STRPOS('banana', 'na'), INSTR('banana', 'a', 1, 3), STARTS_WITH('abc', 'ab'), ENDS_WITH('abc', 'bc')"),
        vec![s("007"), s("abxyx"), i(3), i(6), b(true), b(true)]
    );
    assert_eq!(
        one("SELECT SPLIT('a,b,,c')"),
        Value::Array(vec![s("a"), s("b"), s(""), s("c")])
    );
    assert_eq!(
        row(
            r"SELECT REGEXP_CONTAINS('abc123', r'\d+'), REGEXP_EXTRACT('abc123def', r'[a-z]+([0-9]+)'), REGEXP_REPLACE('a1b22', r'\d+', 'N'), REGEXP_EXTRACT_ALL('a1b22c333', r'\d+')"
        ),
        vec![
            b(true),
            s("123"),
            s("aNbN"),
            Value::Array(vec![s("1"), s("22"), s("333")])
        ]
    );
    assert_eq!(
        row("SELECT FORMAT('%d-%05.1f-%s', 42, 3.14159, 'x'), INITCAP('hello world-foo'), TO_HEX(b'\\x01\\xab'), TO_BASE64(b'hi'), FROM_HEX('0a')"),
        vec![s("42-003.1-x"), s("Hello World-Foo"), s("01ab"), s("aGk="), Value::Bytes(vec![10])]
    );
    assert_eq!(row("SELECT CONTAINS_SUBSTR('Hello World', 'world'), ASCII('A'), CHR(66), TO_CODE_POINTS('ab')"), vec![b(true), i(65), s("B"), Value::Array(vec![i(97), i(98)])]);
    assert_eq!(
        one("SELECT TO_HEX(MD5('abc'))"),
        s("900150983cd24fb0d6963f7d28e17f72")
    );
    assert_eq!(
        one("SELECT TO_HEX(SHA256('abc'))"),
        s("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
    );
    runtime("SELECT SUBSTR('abc', 1, -1)");
}

#[test]
fn math_functions() {
    assert_eq!(
        row("SELECT ABS(-3), SIGN(-2.5), ROUND(2.5), ROUND(-2.5), ROUND(1.23456, 2), TRUNC(2.7), CEIL(1.2), FLOOR(-1.2)"),
        vec![i(3), f(-1.0), f(3.0), f(-3.0), f(1.23), f(2.0), f(2.0), f(-2.0)]
    );
    assert_eq!(
        row("SELECT GREATEST(1, 5, 3), LEAST(4, 2), GREATEST(1, NULL, 3), POW(2, 10), SQRT(16)"),
        vec![i(5), i(2), N, f(1024.0), f(4.0)]
    );
    assert_eq!(
        row("SELECT IS_INF(IEEE_DIVIDE(1, 0)), IS_NAN(SQRT(4)), MOD(10, 3)"),
        vec![b(true), b(false), i(1)]
    );
    runtime("SELECT SQRT(-1)");
    runtime("SELECT LN(0)");
    assert_eq!(one("SELECT EXP(0)"), f(1.0));
    let r = run("SELECT LOG(8, 2)");
    assert!(r.inexact);
}

#[test]
fn array_functions() {
    assert_eq!(
        row("SELECT ARRAY_LENGTH([1, 2, 3]), ARRAY_CONCAT([1], [2, 3]), ARRAY_REVERSE([1, 2, 3]), ARRAY_TO_STRING(['a', 'b'], '-')"),
        vec![i(3), Value::Array(vec![i(1), i(2), i(3)]), Value::Array(vec![i(3), i(2), i(1)]), s("a-b")]
    );
    assert_eq!(
        one("SELECT GENERATE_ARRAY(1, 10, 3)"),
        Value::Array(vec![i(1), i(4), i(7), i(10)])
    );
    assert_eq!(
        one("SELECT ARRAY_SLICE([1, 2, 3, 4], 1, -2)"),
        Value::Array(vec![i(2), i(3)])
    );
    assert_eq!(
        one("SELECT ARRAY_TO_STRING(['a', NULL, 'c'], ',', 'null')"),
        s("a,null,c")
    );
    assert_eq!(one("SELECT ARRAY_INCLUDES([1, 2, 3], x -> x > 2)"), b(true));
    assert_eq!(
        one("SELECT GENERATE_DATE_ARRAY(DATE '2024-01-30', DATE '2024-02-02')"),
        Value::Array(vec![
            Value::date(2024, 1, 30),
            Value::date(2024, 1, 31),
            Value::date(2024, 2, 1),
            Value::date(2024, 2, 2)
        ])
    );
}

#[test]
fn date_and_time_functions() {
    assert_eq!(
        row("SELECT DATE_ADD(DATE '2024-01-31', INTERVAL 1 MONTH), DATE_SUB(DATE '2024-03-01', INTERVAL 1 DAY), DATE_DIFF(DATE '2024-03-01', DATE '2024-01-01', DAY), DATE_TRUNC(DATE '2024-05-17', MONTH)"),
        vec![Value::date(2024, 2, 29), Value::date(2024, 2, 29), i(60), Value::date(2024, 5, 1)]
    );
    assert_eq!(
        row("SELECT EXTRACT(YEAR FROM DATE '2024-05-17'), EXTRACT(DAYOFWEEK FROM DATE '2024-05-17'), EXTRACT(ISOWEEK FROM DATE '2024-01-01'), LAST_DAY(DATE '2024-02-10')"),
        vec![i(2024), i(6), i(1), Value::date(2024, 2, 29)]
    );
    assert_eq!(
        row("SELECT FORMAT_DATE('%Y/%m/%d', DATE '2024-05-07'), PARSE_DATE('%Y%m%d', '20240507'), CAST(DATE '2024-05-07' AS STRING)"),
        vec![s("2024/05/07"), Value::date(2024, 5, 7), s("2024-05-07")]
    );
    assert_eq!(
        row("SELECT UNIX_SECONDS(TIMESTAMP '2020-01-01 00:00:00+00'), TIMESTAMP_DIFF(TIMESTAMP '2020-01-02', TIMESTAMP '2020-01-01', HOUR), CAST(TIMESTAMP_SECONDS(0) AS STRING)"),
        vec![i(1_577_836_800), i(24), s("1970-01-01 00:00:00+00")]
    );
    assert_eq!(
        row("SELECT FORMAT_TIMESTAMP('%Y-%m-%d %H:%M', TIMESTAMP '2020-03-04 05:06:07'), TIMESTAMP_TRUNC(TIMESTAMP '2020-03-04 05:06:07', DAY) = TIMESTAMP '2020-03-04'"),
        vec![s("2020-03-04 05:06"), b(true)]
    );
    assert_eq!(
        one("SELECT CAST(DATE '2020-01-31' + INTERVAL 1 MONTH AS STRING)"),
        s("2020-02-29 00:00:00")
    );
    assert_eq!(
        row("SELECT DATETIME_DIFF(DATETIME '2024-01-02 00:00:00', DATETIME '2024-01-01 23:59:59', DAY), TIME_ADD(TIME '23:30:00', INTERVAL 1 HOUR), DATE(2024, 2, 29)"),
        vec![i(1), Value::Time(chrono::NaiveTime::from_hms_opt(0, 30, 0).unwrap()), Value::date(2024, 2, 29)]
    );
    runtime("SELECT DATE(2023, 2, 29)");
    analysis("SELECT DATE '2024-13-01'");
    let r = run("SELECT CURRENT_DATE()");
    assert!(!r.deterministic);
}

#[test]
fn json_functions() {
    assert_eq!(
        row(
            r#"SELECT JSON_VALUE('{"a": {"b": "x", "n": 3}}', '$.a.b'), JSON_VALUE('{"a": [10, 20]}', '$.a[1]'), JSON_QUERY('{"a": [1, 2]}', '$.a'), JSON_VALUE('{"a": 1}', '$.zz')"#
        ),
        vec![s("x"), s("20"), s("[1,2]"), N]
    );
    assert_eq!(
        one("SELECT TO_JSON_STRING(STRUCT(1 AS a, 'x' AS b, [true] AS c))"),
        s(r#"{"a":1,"b":"x","c":[true]}"#)
    );
}

// --- what is declined and what is rejected --------------------------------------------------------------------

#[test]
fn explicit_unsupported() {
    unsupported("SELECT NO_SUCH_FUNCTION(1)");
    unsupported("SELECT DATE(TIMESTAMP '2020-01-01', 'america/new_york')");
    unsupported("SELECT * FROM customers TABLESAMPLE SYSTEM (10 PERCENT)");
    unsupported(
        "SELECT * FROM orders MATCH_RECOGNIZE (ORDER BY oid MEASURES COUNT(*) AS n PATTERN (a+))",
    );
    unsupported("SELECT CAST('1' AS STRING FORMAT 'x')");
    unsupported(r"SELECT REGEXP_CONTAINS('a', r'(?=a)')");
    unsupported("INSERT INTO customers VALUES (1, 'x')");
    let opts = EvalOptions::default().with_time_zone("Mars/Phobos");
    assert!(evaluate("SELECT 1", &db(), &opts)
        .unwrap_err()
        .is_unsupported());
}

#[test]
fn analysis_errors() {
    analysis("SELECT nope FROM customers");
    analysis("SELECT * FROM missing_table");
    analysis("SELECT SUM(id) FROM customers WHERE SUM(id) > 1");
    analysis("SELECT 'a' + 1");
    analysis("SELECT name FROM customers c, proj.ds.t WHERE id = 1");
    analysis("SELECT SUM(COUNT(*)) FROM customers");
}

#[test]
fn tables_resolve_by_short_and_qualified_names() {
    assert_eq!(one("SELECT COUNT(*) FROM t"), i(5));
    assert_eq!(one("SELECT COUNT(*) FROM `proj.ds.t`"), i(5));
    assert_eq!(one("SELECT COUNT(*) FROM PROJ.DS.T"), i(5));
    assert_eq!(one("SELECT COUNT(*) FROM other.customers"), i(3));
}

#[test]
fn bag_equality_of_results() {
    let a = run("SELECT id FROM customers WHERE id IN (1, 2, 3)");
    let b = run("SELECT c.id FROM customers c JOIN (SELECT DISTINCT cust FROM orders UNION DISTINCT SELECT 3) d ON d.cust = c.id");
    assert!(results_bag_equal(&a, &b));
    let c = run("SELECT id FROM customers WHERE id < 3");
    assert!(!results_bag_equal(&a, &c));
    let d = run("SELECT CAST(id AS FLOAT64) FROM customers");
    assert!(!results_bag_equal(&a, &d), "column types take part");
}

// --- second round: edge cases --------------------------------------------------------------------------------

#[test]
fn grouping_by_expressions_and_aliases() {
    assert_eq!(
        rows("SELECT id + 1 AS x, COUNT(*) FROM proj.ds.t WHERE id < 3 GROUP BY x ORDER BY x"),
        vec![vec![i(2), i(1)], vec![i(3), i(1)]]
    );
    assert_eq!(
        rows("SELECT MOD(id, 2) AS parity, SUM(id) FROM proj.ds.t GROUP BY MOD(id, 2) ORDER BY parity"),
        vec![vec![i(0), i(6)], vec![i(1), i(9)]]
    );
    assert_eq!(
        rows("SELECT grp, MAX(id) - MIN(id) AS spread FROM proj.ds.t GROUP BY grp HAVING spread > 0 ORDER BY grp"),
        vec![vec![s("a"), i(1)], vec![s("b"), i(1)]]
    );
    analysis("SELECT id + 2 FROM proj.ds.t GROUP BY id + 1");
}

#[test]
fn struct_coercion_in_set_operations_renames_fields() {
    let r = run("SELECT STRUCT(1 AS a) AS s UNION ALL SELECT STRUCT(2.5 AS b)");
    assert_eq!(
        r.columns[0].1,
        EvalType::Struct(vec![(Some("a".into()), EvalType::Float64)])
    );
    assert_eq!(
        r.rows,
        vec![
            vec![Value::Struct(vec![(Some("a".into()), f(1.0))])],
            vec![Value::Struct(vec![(Some("a".into()), f(2.5))])],
        ]
    );
}

#[test]
fn bytes_like_and_concat() {
    assert_eq!(
        row("SELECT b'abc' LIKE b'a%', b'abc' LIKE b'_b_', CONCAT(b'a', b'b')"),
        vec![b(true), b(true), Value::Bytes(b"ab".to_vec())]
    );
    assert_eq!(one("SELECT 'a' || 'b' || NULL"), N);
    unsupported("SELECT CONCAT('a', 1)");
    unsupported("SELECT 'a' || 1");
    unsupported("SELECT NULL + NULL");
}

#[test]
fn recursive_cte_with_distinct_stops_on_cycles() {
    assert_eq!(
        sorted(rows(
            "WITH RECURSIVE r AS (SELECT 1 AS n UNION DISTINCT SELECT MOD(n, 3) + 1 FROM r) SELECT n FROM r"
        )),
        vec![vec![i(1)], vec![i(2)], vec![i(3)]]
    );
}

#[test]
fn temporal_arithmetic() {
    assert_eq!(
        one("SELECT CAST(TIMESTAMP '2020-01-02 00:00:00' - TIMESTAMP '2020-01-01 12:00:00' AS STRING)"),
        s("0-0 0 12:0:0")
    );
    assert_eq!(
        one("SELECT DATE_TRUNC(DATE '2024-05-17', WEEK(MONDAY))"),
        Value::date(2024, 5, 13)
    );
    assert_eq!(
        one("SELECT DATE_TRUNC(DATE '2024-05-17', WEEK)"),
        Value::date(2024, 5, 12)
    );
    assert_eq!(
        one("SELECT EXTRACT(HOUR FROM TIMESTAMP '2020-01-01 10:00:00+00' AT TIME ZONE '+05:30')"),
        i(15)
    );
    assert_eq!(
        one("SELECT DATE(TIMESTAMP '2020-01-01 22:00:00+00', '+05:00')"),
        Value::date(2020, 1, 2)
    );
    runtime("SELECT DATE_ADD(DATE '9999-12-31', INTERVAL 1 DAY)");
    analysis("SELECT DATE_ADD(DATE '2020-01-01', INTERVAL 1 HOUR)");
}

#[test]
fn ordering_and_limits() {
    assert_eq!(
        rows("SELECT x FROM UNNEST([3, 1, 2]) AS x ORDER BY x DESC"),
        vec![vec![i(3)], vec![i(2)], vec![i(1)]]
    );
    let first =
        rows("SELECT x FROM UNNEST([2.0, CAST('nan' AS FLOAT64), 1.0]) AS x ORDER BY x LIMIT 1");
    assert!(first[0][0].as_f64().unwrap().is_nan(), "NaN sorts first");
    assert_eq!(
        rows("SELECT 1 AS x UNION ALL SELECT 2 ORDER BY x DESC LIMIT 1"),
        vec![vec![i(2)]]
    );
    let r = run("SELECT grp FROM proj.ds.t WHERE grp = 'a' LIMIT 1");
    assert!(r.deterministic, "a cut among identical rows is determined");
    assert_eq!(
        rows("SELECT id FROM proj.ds.t ORDER BY id LIMIT 0"),
        Vec::<Vec<Value>>::new()
    );
    analysis("SELECT id FROM proj.ds.t ORDER BY 7");
}

#[test]
fn more_aggregates() {
    assert_eq!(
        one("SELECT STRING_AGG(DISTINCT grp, ',' ORDER BY grp) FROM proj.ds.t"),
        s("a,b")
    );
    assert_eq!(
        one("SELECT ARRAY_CONCAT_AGG(x ORDER BY y) FROM UNNEST([STRUCT([1, 2] AS x, 2 AS y), STRUCT([3] AS x, 1 AS y)])"),
        Value::Array(vec![i(3), i(1), i(2)])
    );
    assert_eq!(one("SELECT MAX_BY(name, score) FROM proj.ds.t"), s("eve"));
    assert_eq!(
        one("SELECT ANY_VALUE(name HAVING MIN id) FROM proj.ds.t"),
        s("ann")
    );
    assert_eq!(
        row("SELECT LOGICAL_OR(score > 45), BIT_OR(id), BIT_AND(id) FROM proj.ds.t"),
        vec![b(true), i(7), i(0)]
    );
    assert_eq!(
        one("SELECT AVG(DISTINCT x) FROM UNNEST([1, 1, 4]) AS x"),
        f(2.5)
    );
    assert_eq!(
        one("SELECT CAST(AVG(x) AS STRING) FROM UNNEST([NUMERIC '1', NUMERIC '2']) AS x"),
        s("1.5")
    );
    let r =
        run("SELECT CORR(x, y) FROM UNNEST([STRUCT(1 AS x, 2 AS y), STRUCT(2, 4), STRUCT(3, 6)])");
    assert!((r.rows[0][0].as_f64().unwrap() - 1.0).abs() < 1e-12);
}

#[test]
fn window_edge_cases() {
    assert_eq!(
        rows("SELECT x, LAST_VALUE(x) OVER (ORDER BY x ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING), NTH_VALUE(x, 2) OVER (ORDER BY x) FROM UNNEST([10, 20, 30]) AS x ORDER BY x"),
        vec![vec![i(10), i(30), N], vec![i(20), i(30), i(20)], vec![i(30), i(30), i(20)]]
    );
    assert_eq!(
        rows("SELECT x, PERCENT_RANK() OVER (ORDER BY x), CUME_DIST() OVER (ORDER BY x) FROM UNNEST([1, 2, 2, 3]) AS x ORDER BY x"),
        vec![
            vec![i(1), f(0.0), f(0.25)],
            vec![i(2), f(1.0 / 3.0), f(0.75)],
            vec![i(2), f(1.0 / 3.0), f(0.75)],
            vec![i(3), f(1.0), f(1.0)],
        ]
    );
    assert_eq!(
        rows("SELECT x, COUNT(*) OVER (PARTITION BY MOD(x, 2)) FROM UNNEST([1, 2, 3, 4, 5]) AS x ORDER BY x"),
        vec![vec![i(1), i(3)], vec![i(2), i(2)], vec![i(3), i(3)], vec![i(4), i(2)], vec![i(5), i(3)]]
    );
    analysis("SELECT ROW_NUMBER() OVER (ORDER BY x ROWS 1 PRECEDING) FROM UNNEST([1]) AS x");
    analysis("SELECT x FROM UNNEST([1]) AS x WHERE ROW_NUMBER() OVER () = 1");
}

#[test]
fn more_pipe_operators() {
    assert_eq!(
        rows("FROM UNNEST([1, 2, 3]) AS x |> WHERE x > 1 |> AGGREGATE SUM(x) AS total"),
        vec![vec![i(5)]]
    );
    assert_eq!(
        rows("SELECT 1 AS a, 2 AS b |> RENAME a AS c |> EXTEND c + b AS d"),
        vec![vec![i(1), i(2), i(3)]]
    );
    assert_eq!(
        rows("FROM customers |> ORDER BY id DESC |> LIMIT 1 OFFSET 1 |> SELECT name"),
        vec![vec![s("bob")]]
    );
    assert_eq!(
        rows("FROM orders |> AGGREGATE COUNT(*) AS n GROUP BY cust DESC"),
        vec![vec![i(9), i(1)], vec![i(2), i(1)], vec![i(1), i(2)]]
    );
    runtime("FROM customers |> ASSERT id < 3, 'too big'");
    unsupported("FROM customers AS c |> DROP name |> SELECT c.id");
}

#[test]
fn safe_functions_and_offsets() {
    assert_eq!(
        row("SELECT SAFE.ARRAY_FIRST(CAST([] AS ARRAY<INT64>)), SAFE.PARSE_DATE('%Y', 'x'), SAFE_CAST('2020-13-01' AS DATE)"),
        vec![N, N, N]
    );
    runtime("SELECT ARRAY_FIRST(CAST([] AS ARRAY<INT64>))");
    runtime("SELECT PARSE_DATE('%Y-%m-%d', '2020-02-30')");
    assert_eq!(one("SELECT ['a', 'b'][SAFE_ORDINAL(0)]"), N);
    assert_eq!(one("SELECT ['a', 'b'][ORDINAL(2)]"), s("b"));
}

#[test]
fn casts() {
    assert_eq!(
        row("SELECT CAST('  42 ' AS INT64), CAST('0x1F' AS INT64), CAST(2.5 AS INT64), CAST(-2.5 AS INT64), CAST(TRUE AS INT64), CAST('true' AS BOOL)"),
        vec![i(42), i(31), i(3), i(-3), i(1), b(true)]
    );
    assert_eq!(
        row("SELECT CAST(1.5e300 AS STRING), CAST(123 AS STRING), CAST(NUMERIC '1.50' AS STRING)"),
        vec![s("1.5e+300"), s("123"), s("1.5")]
    );
    runtime("SELECT CAST(1e30 AS INT64)");
    runtime("SELECT CAST('2020-01-32' AS DATE)");
    analysis("SELECT CAST(DATE '2020-01-01' AS INT64)");
    assert_eq!(
        one("SELECT CAST(CAST('2020-01-02 03:04:05.678' AS DATETIME) AS STRING)"),
        s("2020-01-02 03:04:05.678")
    );
}

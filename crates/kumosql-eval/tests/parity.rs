//! Evaluator coverage added for parity with the Python reference: FARM_FINGERPRINT, PIVOT / UNPIVOT, TABLESAMPLE,
//! SQL table-valued functions, named IANA time zones, and full-range NUMERIC / BIGNUMERIC.

use kumosql_eval::{
    evaluate, Database, EvalFailure, EvalOptions, EvalResult, EvalType, Table, Value,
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

const N: Value = Value::Null;

fn db() -> Database {
    let mut db = Database::new();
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
        "sales",
        Table::new(
            vec![
                ("product".into(), EvalType::String),
                ("q1".into(), EvalType::Int64),
                ("q2".into(), EvalType::Int64),
                ("q3".into(), EvalType::Float64),
            ],
            vec![
                vec![s("kale"), i(51), i(23), f(45.5)],
                vec![s("apple"), i(77), N, N],
            ],
        ),
    );
    db.add(
        "grouped",
        Table::new(
            vec![
                ("grp".into(), EvalType::String),
                ("v".into(), EvalType::Int64),
            ],
            vec![
                vec![s("a"), i(1)],
                vec![s("a"), i(2)],
                vec![s("b"), i(4)],
                vec![N, i(8)],
            ],
        ),
    );
    db.add_table_function_sql(
        "CREATE TABLE FUNCTION ds.big_orders(min_amount INT64) AS \
         SELECT oid, amount FROM orders WHERE amount >= min_amount",
    )
    .unwrap();
    db.add_table_function_sql(
        "CREATE TEMP TABLE FUNCTION typed_orders(c INT64, label STRING) \
         RETURNS TABLE<oid INT64, tag STRING> AS \
         SELECT oid, CONCAT(label, '-', CAST(oid AS STRING)) FROM orders WHERE cust = c",
    )
    .unwrap();
    db.add_table_function_sql(
        "CREATE TABLE FUNCTION ds.ambiguous(amount INT64) AS SELECT oid FROM orders WHERE amount > amount",
    )
    .unwrap();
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

fn sorted(sql: &str) -> Vec<Vec<Value>> {
    let mut r = rows(sql);
    r.sort_by_key(|row| format!("{row:?}"));
    r
}

fn one(sql: &str) -> Value {
    let r = rows(sql);
    assert_eq!(r.len(), 1, "{sql}: {r:?}");
    assert_eq!(r[0].len(), 1, "{sql}: {r:?}");
    r[0][0].clone()
}

fn names(sql: &str) -> Vec<String> {
    run(sql)
        .columns
        .iter()
        .map(|(n, _)| n.clone().unwrap_or_default())
        .collect()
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

// --- FARM_FINGERPRINT ---------------------------------------------------------------------------------------------

#[test]
fn farm_fingerprint_matches_bigquery() {
    // the example of BigQuery's documentation, row for row
    let sql = "WITH example AS (
                 SELECT 1 AS x, 'foo' AS y, true AS z UNION ALL
                 SELECT 2 AS x, 'apple' AS y, false AS z UNION ALL
                 SELECT 3 AS x, '' AS y, true AS z)
               SELECT x, FARM_FINGERPRINT(CONCAT(CAST(x AS STRING), y, CAST(z AS STRING))) AS row_fingerprint
               FROM example ORDER BY x";
    assert_eq!(
        rows(sql),
        vec![
            vec![i(1), i(-1541654101129638711)],
            vec![i(2), i(2794438866806483259)],
            vec![i(3), i(-4880158226897771312)],
        ]
    );
    assert_eq!(one("SELECT FARM_FINGERPRINT('')"), i(-7286425919675154353));
    assert_eq!(
        one("SELECT FARM_FINGERPRINT('foo')"),
        i(6150913649986995171)
    );
    // BYTES hash their bytes; a STRING its UTF-8 bytes
    assert_eq!(
        one("SELECT FARM_FINGERPRINT(b'foo')"),
        i(6150913649986995171)
    );
    assert_eq!(
        one("SELECT FARM_FINGERPRINT('日本語のテキスト')"),
        i(3319086538622314836)
    );
    assert_eq!(
        one("SELECT FARM_FINGERPRINT(FROM_HEX('00'))"),
        i(-4728684028706075820)
    );
    assert_eq!(
        one("SELECT FARM_FINGERPRINT(REPEAT('KumoSQL ', 40))"),
        i(6995334840851106896)
    );
    assert_eq!(one("SELECT FARM_FINGERPRINT(NULL)"), N);
    assert_eq!(one("SELECT FARM_FINGERPRINT(CAST(NULL AS BYTES))"), N);
    assert_eq!(
        run("SELECT FARM_FINGERPRINT('a') AS h").columns[0].1,
        EvalType::Int64
    );
    analysis("SELECT FARM_FINGERPRINT(1)");
    analysis("SELECT FARM_FINGERPRINT('a', 'b')");
}

// --- PIVOT --------------------------------------------------------------------------------------------------------

#[test]
fn pivot_groups_by_the_columns_it_does_not_read() {
    let sql =
        "SELECT * FROM (SELECT cust, amount FROM orders) PIVOT (SUM(amount) FOR cust IN (1, 2, 3))";
    assert_eq!(names(sql), ["_1", "_2", "_3"]);
    assert_eq!(rows(sql), vec![vec![i(12), i(3), N]]);

    let sql = "SELECT * FROM orders PIVOT (SUM(amount) AS total, COUNT(*) AS n FOR cust IN (1 AS one, 2 AS two))";
    assert_eq!(
        names(sql),
        ["oid", "total_one", "n_one", "total_two", "n_two"]
    );
    assert_eq!(
        sorted(sql),
        vec![
            vec![i(10), i(5), i(1), N, i(0)],
            vec![i(11), i(7), i(1), N, i(0)],
            vec![i(12), N, i(0), i(3), i(1)],
            vec![i(13), N, i(0), N, i(0)],
        ]
    );

    let sql = "SELECT * FROM grouped PIVOT (MAX(v) AS top FOR grp IN ('a', 'b'))";
    assert_eq!(names(sql), ["top_a", "top_b"]);
    assert_eq!(rows(sql), vec![vec![i(2), i(4)]]);
    // the pivoted table can be aliased and filtered
    assert_eq!(
        rows("SELECT p.a FROM grouped PIVOT (SUM(v) FOR grp IN ('a', 'b')) AS p WHERE p.b > 0"),
        vec![vec![i(3)]]
    );
    // an empty input without grouping columns still gives one row
    assert_eq!(
        rows(
            "SELECT * FROM (SELECT grp FROM grouped WHERE FALSE) PIVOT (COUNT(*) FOR grp IN ('a'))"
        ),
        vec![vec![i(0)]]
    );
}

#[test]
fn pipe_pivot_and_its_limits() {
    let sql = "FROM orders |> SELECT cust, amount |> PIVOT (SUM(amount) FOR cust IN (1, 2))";
    assert_eq!(rows(sql), vec![vec![i(12), i(3)]]);
    analysis("SELECT * FROM orders PIVOT (amount FOR cust IN (1))");
    unsupported("SELECT * FROM orders PIVOT (SUM(amount) FOR cust IN (oid))");
    unsupported("SELECT * FROM orders PIVOT (SUM(amount), COUNT(*) FOR cust IN (1))");
    unsupported("SELECT * FROM orders PIVOT (SUM(amount) FOR cust IN (1.5))");
    unsupported("SELECT * FROM orders PIVOT (SUM(amount * RAND()) FOR cust IN (1))");
}

// --- UNPIVOT ------------------------------------------------------------------------------------------------------

#[test]
fn unpivot_rotates_columns_into_rows() {
    let sql = "SELECT * FROM sales UNPIVOT (amount FOR quarter IN (q1, q2, q3))";
    assert_eq!(names(sql), ["product", "amount", "quarter"]);
    // the value column is the supertype of INT64 and FLOAT64; all-NULL rows are left out
    assert_eq!(run(sql).columns[1].1, EvalType::Float64);
    assert_eq!(
        sorted(sql),
        vec![
            vec![s("apple"), f(77.0), s("q1")],
            vec![s("kale"), f(23.0), s("q2")],
            vec![s("kale"), f(45.5), s("q3")],
            vec![s("kale"), f(51.0), s("q1")],
        ]
    );
    let sql = "SELECT product, amount, quarter FROM sales UNPIVOT INCLUDE NULLS (amount FOR quarter IN (q1 AS 'Q1', q2 AS 'Q2'))";
    assert_eq!(
        sorted(sql),
        vec![
            vec![s("apple"), i(77), s("Q1")],
            vec![s("apple"), N, s("Q2")],
            vec![s("kale"), i(23), s("Q2")],
            vec![s("kale"), i(51), s("Q1")],
        ]
    );
    let sql = "SELECT * FROM sales UNPIVOT ((first, second) FOR half IN ((q1, q2) AS 'H1', (q3, q3) AS 'H2'))";
    assert_eq!(names(sql), ["product", "first", "second", "half"]);
    assert_eq!(
        sorted(sql),
        vec![
            vec![s("apple"), f(77.0), N, s("H1")],
            vec![s("kale"), f(45.5), f(45.5), s("H2")],
            vec![s("kale"), f(51.0), f(23.0), s("H1")],
        ]
    );
    assert_eq!(
        sorted("FROM sales |> UNPIVOT (amount FOR quarter IN (q1, q2)) |> WHERE amount > 50 |> SELECT product"),
        vec![vec![s("apple")], vec![s("kale")]]
    );
    analysis("SELECT * FROM sales UNPIVOT (amount FOR quarter IN (q9))");
    analysis("SELECT * FROM sales UNPIVOT ((a, b) FOR quarter IN (q1))");
}

// --- TABLESAMPLE --------------------------------------------------------------------------------------------------

#[test]
fn tablesample_is_exact_only_at_zero_and_one_hundred_percent() {
    assert_eq!(
        one("SELECT COUNT(*) FROM orders TABLESAMPLE SYSTEM (100 PERCENT)"),
        i(4)
    );
    assert_eq!(
        one("SELECT COUNT(*) FROM orders TABLESAMPLE SYSTEM (0 PERCENT)"),
        i(0)
    );
    assert_eq!(
        one("SELECT COUNT(*) FROM orders AS o TABLESAMPLE SYSTEM (100.0 PERCENT)"),
        i(4)
    );
    assert_eq!(
        one("FROM orders |> TABLESAMPLE SYSTEM (100 PERCENT) |> AGGREGATE COUNT(*)"),
        i(4)
    );
    assert_eq!(
        one("FROM orders |> TABLESAMPLE SYSTEM (0 PERCENT) |> AGGREGATE COUNT(*)"),
        i(0)
    );
    unsupported("SELECT COUNT(*) FROM orders TABLESAMPLE SYSTEM (10 PERCENT)");
    unsupported("SELECT COUNT(*) FROM orders TABLESAMPLE SYSTEM (5 ROWS)");
    unsupported("WITH c AS (SELECT 1 AS x) SELECT * FROM c TABLESAMPLE SYSTEM (100 PERCENT)");
    analysis("SELECT COUNT(*) FROM orders TABLESAMPLE SYSTEM (101 PERCENT)");
}

// --- table-valued functions ---------------------------------------------------------------------------------------

#[test]
fn table_valued_functions_bind_their_arguments() {
    assert_eq!(
        sorted("SELECT * FROM ds.big_orders(5)"),
        vec![vec![i(10), i(5)], vec![i(11), i(7)]]
    );
    assert_eq!(
        rows("SELECT b.oid FROM big_orders(6) AS b"),
        vec![vec![i(11)]]
    );
    // a query parameter is a constant argument
    assert_eq!(rows_with_param(), sorted("SELECT * FROM ds.big_orders(5)"));
    let sql = "SELECT * FROM typed_orders(1, 'c1')";
    assert_eq!(names(sql), ["oid", "tag"]);
    assert_eq!(
        sorted(sql),
        vec![vec![i(10), s("c1-10")], vec![i(11), s("c1-11")]]
    );
    // a TVF joins like a table
    assert_eq!(
        rows("SELECT COUNT(*) FROM orders AS o JOIN ds.big_orders(4) AS b ON o.oid = b.oid"),
        vec![vec![i(2)]]
    );
    analysis("SELECT * FROM ds.big_orders()");
    analysis("SELECT * FROM ds.big_orders('x')");
    analysis("SELECT * FROM ds.no_such_function(1)");
    unsupported("SELECT * FROM ds.ambiguous(1)");
    unsupported("SELECT * FROM ds.big_orders((SELECT 1))");
    unsupported("SELECT * FROM ML.PREDICT(MODEL m, TABLE orders)");
    unsupported("SELECT * FROM APPENDS(TABLE orders, NULL, NULL)");
}

fn rows_with_param() -> Vec<Vec<Value>> {
    let mut options = EvalOptions::default();
    options
        .params
        .insert("floor".into(), (EvalType::Int64, i(5)));
    let mut r = evaluate("SELECT * FROM ds.big_orders(@floor)", &db(), &options)
        .unwrap()
        .rows;
    r.sort_by_key(|row| format!("{row:?}"));
    r
}

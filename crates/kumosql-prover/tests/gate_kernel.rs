//! The nondeterminism gate reports the decision of `gate_kernel` (kernel Rust, translated to Lean
//! with `--kernel`). Debug builds assert that the kernel agrees with the earlier gate on every
//! input. This corpus reaches each source of nondeterminism the gate reads, through the public
//! API, with and without `same_tie_breaking`, so that any disagreement fails here.

use kumosql_prover::{
    prove_equivalent_smt, prove_statements, EquivalenceStatus, ProveOptions, ProverSchema,
    SmtOptions, TableSchema,
};

fn schema() -> ProverSchema {
    ProverSchema::new()
        .with_table(
            "t",
            TableSchema::new(["k", "a"])
                .with_types([("k", "INT64"), ("a", "INT64")])
                .with_unique_key(["k"])
                .with_base_table(),
        )
        .with_table(
            "d",
            TableSchema::new(["k", "a", "b"])
                .with_types([("k", "INT64"), ("a", "INT64"), ("b", "STRING")])
                .with_defaults([("a", "CAST(RAND() * 10 AS INT64)"), ("b", "SESSION_USER()")])
                .with_base_table(),
        )
        .with_table(
            "e",
            TableSchema::new(["k", "a"])
                .with_types([("k", "INT64"), ("a", "INT64")])
                .with_defaults([("a", "(SELECT 1)")])
                .with_base_table(),
        )
        .with_table(
            "v",
            TableSchema::new(["k", "a"])
                .with_view_query("SELECT k, ANY_VALUE(a) AS a FROM t GROUP BY k"),
        )
        .with_table(
            "w",
            TableSchema::new(["k", "a"]).with_view_query("SELECT k, a FROM v"),
        )
        .with_table(
            "bad",
            TableSchema::new(["k", "a"]).with_view_query("SELECT FROM WHERE"),
        )
        .with_table(
            "loop1",
            TableSchema::new(["k", "a"]).with_view_query("SELECT k, a FROM loop1"),
        )
}

const QUERIES: &[&str] = &[
    "SELECT k, a FROM t",
    "SELECT k, RAND() AS r FROM t",
    "SELECT k, CURRENT_DATE() AS d, SAFE.GENERATE_UUID() AS u FROM t",
    "SELECT k, ANY_VALUE(a) AS a FROM t GROUP BY k",
    "SELECT k, ARRAY_AGG(a ORDER BY a) AS a FROM t GROUP BY k",
    "SELECT k, ARRAY_AGG(a) AS a FROM t GROUP BY k",
    "SELECT APPROX_COUNT_DISTINCT(a) AS n FROM t",
    "SELECT HLL_COUNT.EXTRACT(a) AS n FROM t",
    "SELECT k, ROW_NUMBER() OVER (ORDER BY a) AS r FROM t",
    "SELECT k, ROW_NUMBER() OVER (ORDER BY k) AS r FROM t",
    "SELECT k, SUM(a) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS s FROM t",
    "SELECT k, SUM(a) OVER w AS s FROM t WINDOW w AS (ORDER BY a)",
    "SELECT k, RANK() OVER (ORDER BY a) AS r FROM t",
    "SELECT k, a FROM t TABLESAMPLE SYSTEM (10 PERCENT)",
    "SELECT @@current_job_id AS j, k FROM t",
    "SELECT k, my_ds.f(a) AS f FROM t",
    "SELECT k FROM (SELECT k FROM t ORDER BY a LIMIT 3)",
    "SELECT k FROM (SELECT k FROM t ORDER BY k LIMIT 3)",
    "SELECT k FROM t LIMIT 3",
    "SELECT k FROM t ORDER BY a LIMIT 3",
    "SELECT ARRAY(SELECT a FROM t) AS arr",
    "SELECT ARRAY(SELECT a FROM t ORDER BY k) AS arr",
    "SELECT k, a FROM v",
    "SELECT k, a FROM w",
    "SELECT * FROM ML.PREDICT(MODEL m, TABLE t)",
    "FROM t |> TABLESAMPLE SYSTEM (5 PERCENT) |> SELECT k",
    "FROM t |> ORDER BY a |> LIMIT 2",
];

const STATEMENTS: &[&str] = &[
    "INSERT INTO t (k, a) SELECT k, a FROM t",
    "INSERT INTO t (k, a) SELECT k, a FROM v",
    "INSERT INTO t (k, a) SELECT k, a FROM w",
    "INSERT INTO t (k, a) SELECT k, a FROM bad",
    "INSERT INTO t (k, a) SELECT k, a FROM loop1",
    "INSERT INTO t (k, a) SELECT k, a FROM unknown_rel",
    "INSERT INTO t (k, a) SELECT k, a FROM t ORDER BY a LIMIT 1",
    "INSERT INTO t (k, a) SELECT k, a FROM t ORDER BY k LIMIT 1",
    "INSERT INTO t (k, a) VALUES (1, CAST(RAND() * 10 AS INT64))",
    "INSERT INTO d (k) VALUES (1)",
    "INSERT INTO d (k, a) VALUES (1, DEFAULT)",
    "INSERT INTO e (k) VALUES (1)",
    "INSERT INTO d (k, a, b) VALUES (1, 2, 'x')",
    "UPDATE t SET a = (SELECT ANY_VALUE(a) FROM t) WHERE k = 1",
    "UPDATE t SET a = v.a FROM v WHERE t.k = v.k",
    "UPDATE d SET a = DEFAULT WHERE k = 1",
    "DELETE FROM t WHERE k IN (SELECT k FROM v)",
    "DELETE FROM t WHERE a > @@row_count",
    "MERGE t USING v ON t.k = v.k WHEN MATCHED THEN UPDATE SET a = v.a",
    "SET x = (SELECT ARRAY(SELECT a FROM t))",
    "SET x = CURRENT_TIMESTAMP()",
    "SET x = ANY_VALUE_LIKE_ROUTINE(1)",
    "BEGIN DELETE FROM t WHERE k IN (SELECT k FROM v); INSERT INTO d (k) VALUES (1); END",
    "BEGIN CREATE TEMP FUNCTION f(x INT64) AS (x); SELECT f(1); END",
    "FOR r IN (SELECT k FROM t) DO DELETE FROM t WHERE k = r.k; END FOR",
    "FOR r IN (SELECT k FROM t ORDER BY k) DO DELETE FROM t WHERE k = r.k; END FOR",
    "LOOP DELETE FROM t WHERE k = 1; END LOOP",
    "IF RAND() < 0.5 THEN DELETE FROM t WHERE TRUE; END IF",
    "EXECUTE IMMEDIATE 'SELECT 1'",
    "CALL d.p()",
    "CREATE TABLE out1 AS SELECT k, a FROM v",
    "CREATE VIEW out2 AS SELECT k, RAND() AS r FROM t",
    "CREATE TEMP TABLE out3 AS SELECT * FROM t TABLESAMPLE SYSTEM (10 PERCENT)",
    "SELECT * FROM ML.PREDICT(MODEL m, TABLE t)",
];

fn options(same_tie_breaking: bool) -> ProveOptions {
    ProveOptions {
        schema: Some(schema()),
        same_tie_breaking,
        ..ProveOptions::default()
    }
}

#[test]
fn identical_statements_agree_with_the_kernel() {
    for same in [false, true] {
        let opts = options(same);
        for sql in STATEMENTS.iter().chain(QUERIES) {
            // the debug assertion in the gate fires on any disagreement
            let _ = prove_statements(sql, &format!("{sql} "), &opts);
        }
    }
}

#[test]
fn query_pairs_agree_with_the_kernel() {
    let schema = schema();
    for same in [false, true] {
        let opts = SmtOptions {
            schema: Some(&schema),
            same_tie_breaking: same,
            ..SmtOptions::default()
        };
        for sql in QUERIES {
            let _ = prove_equivalent_smt(sql, sql, &opts);
            let _ = prove_equivalent_smt(sql, "SELECT k, a FROM t", &opts);
        }
    }
}

#[test]
fn the_kernel_decides_each_source() {
    let opts = options(false);
    for (sql, why) in [
        ("SELECT k, RAND() AS r FROM t", "volatile call"),
        (
            "SELECT k, a FROM t TABLESAMPLE SYSTEM (10 PERCENT)",
            "TABLESAMPLE",
        ),
        ("SELECT @@current_job_id AS j, k FROM t", "system variable"),
        (
            "SELECT k, ANY_VALUE(a) AS a FROM t GROUP BY k",
            "order-dependent aggregate",
        ),
        (
            "SELECT APPROX_COUNT_DISTINCT(a) AS n FROM t",
            "approximate aggregate",
        ),
        ("INSERT INTO t (k, a) SELECT k, a FROM v", "the view v"),
        ("INSERT INTO d (k) VALUES (1)", "the DEFAULT of d.a"),
        ("INSERT INTO e (k) VALUES (1)", "reads rows"),
        (
            "INSERT INTO t (k, a) SELECT k, a FROM loop1",
            "reads itself",
        ),
        (
            "INSERT INTO t (k, a) SELECT k, a FROM bad",
            "could not be read",
        ),
        ("EXECUTE IMMEDIATE 'SELECT 1'", "EXECUTE IMMEDIATE"),
    ] {
        let result = prove_statements(sql, &format!("{sql} "), &opts);
        assert_eq!(
            result.status,
            EquivalenceStatus::Unknown,
            "{sql}: {result:#?}"
        );
        let text = format!("{} {:?}", result.reason, result.diagnostics);
        assert!(text.contains(why), "{sql}: {result:#?}");
    }
}

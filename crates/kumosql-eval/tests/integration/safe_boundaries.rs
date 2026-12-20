//! Public regressions for the error boundary of SAFE calls.
use kumosql_eval::{evaluate, Database, EvalFailure, EvalOptions, Table, Value};

fn database(message: &str) -> Database {
    let t = Table::with_types(
        &[("msg", "STRING"), ("n", "INT64")],
        vec![vec![Value::String(message.into()), Value::Int64(0)]],
    )
    .unwrap();
    Database::with_tables([("t", t)])
}

fn run(db: &Database, expr: &str) -> Result<Value, EvalFailure> {
    let read = |table: &str| {
        let query = format!("SELECT {expr} FROM {table}");
        evaluate(&query, db, &EvalOptions::default()).map(|mut r| {
            assert_eq!(r.rows.len(), 1);
            assert_eq!(r.rows[0].len(), 1);
            r.rows.remove(0).remove(0)
        })
    };
    let actual = read("t");
    assert_eq!(actual, read(r#"${ref("t")}"#), "{expr}");
    actual
}

#[test]
fn public_error_text_round_trips() {
    for text in [
        "",
        "\0",
        "\0\0",
        "\0arg\0",
        "\0arg\0\0arg\0tail",
        "prefix\0arg\0suffix",
        "雪",
    ] {
        let db = database(text);
        for expr in [
            "ERROR(msg)",
            "SAFE.ABS(ERROR(msg))",
            "SAFE.ABS(SAFE_ADD(1, ERROR(msg)))",
            "SAFE_CAST(ERROR(msg) AS INT64)",
            "SUM(IF(n = 0, ERROR(msg), n))",
            "SAFE.ABS(SUM(IF(n = 0, ERROR(msg), n)))",
        ] {
            let err = run(&db, expr).unwrap_err();
            assert!(err.is_runtime_error(), "{expr}: {err:?}");
            assert_eq!(err.message(), text, "{expr}");
            assert_eq!(err, EvalFailure::RuntimeError(text.into()));
        }
    }
}

#[test]
fn safe_error_uses_the_source_of_the_failure() {
    for text in ["ordinary", "\0arg\0body", "\0\0arg\0"] {
        let db = database(text);
        let err = run(&db, "WITH(x AS ERROR(msg), x)").unwrap_err();
        assert!(err.is_unsupported(), "{err:?}");
        assert_eq!(
            err.message(),
            format!("WITH expression whose binding fails ({text})")
        );
        assert_eq!(run(&db, "SAFE.ERROR(msg)"), Ok(Value::Null));
        assert_eq!(run(&db, "SAFE.ABS(SAFE.ERROR(msg))"), Ok(Value::Null));
    }
}

// The two successful values are zero and one. Typed conditionals ensure
// that a pair of NULLs or errors still has an INT64 signature.
fn code(db: &Database, sql: &str) -> u8 {
    match run(db, sql) {
        Ok(Value::Int64(0) | Value::Float64(0.0) | Value::Bool(false)) => 0,
        Ok(Value::Int64(1) | Value::Float64(1.0) | Value::Bool(true)) => 1,
        Ok(Value::Null) => 2,
        Err(EvalFailure::RuntimeError(_)) => 3,
        Err(EvalFailure::Unsupported(_)) => 4,
        Err(EvalFailure::AnalysisError(_)) => 5,
        other => panic!("unexpected result for {sql}: {other:?}"),
    }
}

#[test]
#[ignore = "run with experiments/check_lean.py"]
fn replay_safe() {
    let db = database("\0arg\0example");
    let cells = [
        ("n", "(.val false)"),
        ("n + 1", "(.val true)"),
        ("IF(TRUE, NULL, n)", ".null"),
        ("IF(TRUE, ERROR(msg), n)", "(.fail .runtime)"),
        ("IF(TRUE, ERROR(NULL), n)", "(.fail .unsupported)"),
    ];
    for (x, a) in cells {
        let unary = [
            format!("SAFE_CAST(CASE {x} WHEN 0 THEN 'bad' WHEN 1 THEN '1' END AS INT64)"),
            format!("SAFE.DATE_ADD(DATE '9999-12-31', INTERVAL ({x}) DAY) = DATE '9999-12-31'"),
            format!("SAFE.ABS(SAFE.DIV(1, {x}))"),
            format!("SAFE.ABS(DIV(1, {x}))"),
            format!("SAFE_CAST(DIV(1,{x}) AS INT64)"),
        ]
        .map(|sql| code(&db, &sql));
        println!("UNARY example : unary {a} = {unary:?} := by decide +kernel");
        for (y, b) in cells {
            let results = [
                format!("DIV({x},{y})"),
                format!("SAFE.DIV({x},{y})"),
                format!("SAFE_DIVIDE({x},{y})"),
                format!("SAFE.SAFE_DIVIDE({x},{y})"),
                format!("SAFE.MOD({x},{y})"),
                format!("SAFE.ABS(DIV({x},{y}))"),
                format!("IFERROR(SAFE.DIV({x},{y}), 1)"),
                format!("SAFE.SUBSTR('x',{x},-({y})) IS NULL"),
            ]
            .map(|sql| code(&db, &sql));
            println!("BINARY example : binary {a} {b} = {results:?} := by decide +kernel");
        }
    }
}

#[test]
fn extreme_date_counts_preserve_the_safe_boundary() {
    for (part, n) in [("DAY", i64::MIN), ("MONTH", i64::MAX)] {
        let t = Table::with_types(&[("n", "INT64")], vec![vec![Value::Int64(n)]]).unwrap();
        let db = Database::with_tables([("t", t)]);
        let call = format!("DATE_ADD(DATE '2024-01-01', INTERVAL n {part})");
        assert_eq!(
            run(&db, &call),
            Err(EvalFailure::RuntimeError("Date out of range".into()))
        );
        assert_eq!(run(&db, &format!("SAFE.{call}")), Ok(Value::Null));
    }
}

#[test]
fn safe_interval_counts_are_arguments() {
    let db = database("test");
    for call in [
        "DATE_ADD(DATE '2001-01-01', INTERVAL DIV(1,n) DAY)",
        "DATE_SUB(DATE '2001-01-01', INTERVAL DIV(1,n) DAY)",
        "TIMESTAMP_ADD(TIMESTAMP '2001-01-01 00:00:00+00', INTERVAL DIV(1,n) SECOND)",
        "TIMESTAMP_SUB(TIMESTAMP '2001-01-01 00:00:00+00', INTERVAL DIV(1,n) SECOND)",
        "TIME_ADD(TIME '00:00:00', INTERVAL DIV(1,n) SECOND)",
        "TIME_SUB(TIME '00:00:00', INTERVAL DIV(1,n) SECOND)",
        "DATETIME_ADD(DATETIME '2001-01-01 00:00:00', INTERVAL DIV(1,n) DAY)",
        "DATETIME_SUB(DATETIME '2001-01-01 00:00:00', INTERVAL DIV(1,n) DAY)",
        "GENERATE_DATE_ARRAY(DATE '2001-01-01', DATE '2001-01-02', INTERVAL DIV(1,n) DAY)",
        "GENERATE_TIMESTAMP_ARRAY(TIMESTAMP '2001-01-01 00:00:00+00',
            TIMESTAMP '2001-01-01 00:00:01+00', INTERVAL DIV(1,n) SECOND)",
    ] {
        let err = run(&db, call).unwrap_err();
        assert!(err.is_runtime_error(), "{call}: {err:?}");
        assert_eq!(run(&db, &format!("SAFE.{call}")), Err(err), "{call}");
    }
    assert_eq!(
        run(&db, "SAFE.DATE_ADD(DATE '9999-12-31', INTERVAL 1 DAY)"),
        Ok(Value::Null)
    );
}

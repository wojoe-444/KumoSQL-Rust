//! Conditional expressions on one local row, with errors kept distinct from SQL NULL.
use kumosql_eval::{evaluate, Database, EvalFailure, EvalOptions, EvalType, Numeric, Table, Value};

fn outcome(db: &Database, expr: &str) -> u8 {
    let read = |table: &str| {
        let sql = format!("SELECT {expr} FROM {table}");
        match evaluate(&sql, db, &EvalOptions::default()) {
            Ok(v) => {
                assert_eq!(v.rows.len(), 1);
                match v.rows[0].as_slice() {
                    [Value::Bool(b)] => u8::from(*b),
                    [Value::Null] => 2,
                    _ => panic!("expected one nullable BOOL"),
                }
            }
            Err(EvalFailure::RuntimeError(_)) => 3,
            Err(EvalFailure::Unsupported(_)) => 4,
            Err(EvalFailure::AnalysisError(_)) => 5,
        }
    };
    let actual = read("t");
    assert_eq!(actual, read(r#"${ref("t")}"#), "{expr}");
    actual
}

#[test]
#[ignore = "run by experiments/check_lean.py"]
fn replay_conditionals() {
    zero_cases();
    let t = Table::with_types(&[("p", "BOOL")], vec![vec![Value::Bool(true)]]).unwrap();
    let db = Database::with_tables([("t", t)]);
    let values = [
        ("NOT p", "(.val false)"),
        ("p", "(.val true)"),
        ("CAST(NULL AS BOOL)", ".null"),
        ("CAST(ERROR('branch') AS BOOL)", "(.fail .runtime)"),
        ("CAST(ERROR(NULL) AS BOOL)", "(.fail .unsupported)"),
    ];
    for (i, (v, _)) in values.iter().enumerate() {
        assert_eq!(usize::from(outcome(&db, v)), i, "{v}");
    }
    for (x, a) in values {
        for (y, b) in values {
            for (z, c) in values {
                let results = [
                    format!("IF({x}, {y}, {z})"),
                    format!("CASE WHEN {x} THEN {y} ELSE {z} END"),
                    format!("CASE WHEN {x} THEN {y} WHEN {z} THEN TRUE END"),
                    format!("CASE {x} WHEN {y} THEN {z} WHEN TRUE THEN FALSE ELSE TRUE END"),
                    format!("COALESCE({x},{y},{z})"),
                    format!("IFNULL({x},{y})"),
                    format!("NULLIF({x},{y})"),
                    format!("CASE {x} WHEN {y} THEN CAST(NULL AS BOOL) ELSE {x} END"),
                    format!("IFERROR({x},{y})"),
                    format!("NULLIFERROR({x})"),
                    format!("ISERROR({x})"),
                    format!("IFERROR(COALESCE({x},{y}),{z})"),
                    format!("COALESCE(NULLIFERROR({x}),{y},{z})"),
                ]
                .map(|expr| outcome(&db, &expr));
                println!(
                    "CHOICE example : observed {a} {b} {c} = {results:?} := by decide +kernel"
                );
            }
        }
    }
    // Static errors are found even when runtime selection would skip the expression.
    for bad in [
        "IF(TRUE, p, missing)",
        "CASE WHEN p THEN p ELSE missing END",
        "COALESCE(p, missing)",
        "IFERROR(missing, p)",
        "IF(p, p, 'x')",
    ] {
        assert_eq!(outcome(&db, bad), 5, "{bad}");
    }
}

// Rank each returned nonzero value only after checking that its payload is unchanged.
fn zero_cases() {
    let numeric = |n| Value::Numeric(Numeric::from_scaled(n).unwrap());
    for (ty, zero, others) in [
        (
            EvalType::Int64,
            Value::Int64(0),
            vec![Value::Int64(i64::MIN), Value::Int64(1)],
        ),
        (EvalType::Numeric, numeric(0), vec![numeric(-1), numeric(1)]),
        (
            EvalType::Float64,
            Value::Float64(0.0),
            vec![
                Value::Float64(-0.0),
                Value::Float64(-1.0),
                Value::Float64(f64::INFINITY),
                Value::Float64(f64::from_bits(0x7ff8_0000_0000_0001)),
            ],
        ),
    ] {
        for x in [Value::Null, zero.clone()].into_iter().chain(others) {
            let db = Database::with_tables([(
                "t",
                Table::new(vec![("x".into(), ty.clone())], vec![vec![x.clone()]]),
            )]);
            let classify = |v: &Value| {
                if matches!(v, Value::Null) {
                    return 2;
                }
                if v == &zero {
                    return 0;
                }
                match (&x, v) {
                    (Value::Float64(a), Value::Float64(b)) => assert_eq!(a.to_bits(), b.to_bits()),
                    _ => assert_eq!(&x, v),
                }
                1
            };
            let run = |table: &str| {
                let sql = format!(
                    "SELECT ZEROIFNULL(x), NULLIFZERO(x),
                    ZEROIFNULL(NULLIFZERO(x)), NULLIFZERO(ZEROIFNULL(x)) FROM {table}"
                );
                let result = evaluate(&sql, &db, &EvalOptions::default()).unwrap();
                assert_eq!(result.rows.len(), 1);
                assert!(result.columns.iter().all(|(_, t)| t == &ty));
                if let (Value::Float64(a), Value::Float64(b)) = (&x, &result.rows[0][0]) {
                    assert_eq!(a.to_bits(), b.to_bits());
                }
                result.rows[0].iter().map(classify).collect::<Vec<_>>()
            };
            let out = run("t");
            assert_eq!(out, run(r#"${ref("t")}"#));
            let input = ["(.val false)", "(.val true)", ".null"][classify(&x)];
            println!("ZERO example : zeroResults {input} = {out:?} := by decide +kernel");
        }
    }
}

//! Boundary cases shared by SQL and SQLX string operations.
use kumosql_eval::{evaluate, Database, EvalFailure, EvalOptions, EvalType, Table, Value};

fn run(v: Value, expr: &str) -> Result<Value, EvalFailure> {
    let ty = match &v {
        Value::Bytes(_) => EvalType::Bytes,
        _ => EvalType::String,
    };
    let db = Database::with_tables([("t", Table::new(vec![("x".into(), ty)], vec![vec![v]]))]);
    let read = |source: &str| {
        evaluate(
            &format!("SELECT {expr} FROM {source}"),
            &db,
            &EvalOptions::default(),
        )
        .map(|mut out| out.rows.remove(0).remove(0))
    };
    let result = read("t");
    assert_eq!(result, read(r#"${ref("t")}"#));
    result
}

#[test]
fn truncated_padding_checks_the_encoded_result() {
    for (value, n, bytes) in [
        (Value::String("雪".repeat(333_335)), 333_334, 999_999),
        (Value::Bytes(vec![0xff; 1_000_002]), 1_000_001, 1_000_000),
    ] {
        for name in ["LPAD", "RPAD"] {
            let length = |k| run(value.clone(), &format!("BYTE_LENGTH({name}(x,{k}))"));
            assert!(
                matches!(length(n), Err(EvalFailure::Unsupported(_))),
                "{name}"
            );
            assert_eq!(length(n - 1), Ok(Value::Int64(bytes)));
        }
    }
}

#[test]
fn large_counts_keep_their_significance() {
    let regex = run(
        Value::String("x".into()),
        "REGEXP_EXTRACT(x,'x',4294967297)",
    );
    assert!(regex.unwrap_err().is_unsupported());
    for x in [Value::String("x".into()), Value::Bytes(vec![0xff])] {
        for expr in ["LEFT(x,4294967296)", "RIGHT(x,4294967296)"] {
            assert_eq!(run(x.clone(), expr), Ok(x.clone()));
        }
        assert_eq!(run(x.clone(), "INSTR(x,x,4294967297)"), Ok(Value::Int64(0)));
        for expr in [
            "LPAD(x,4294967296)",
            "RPAD(x,4294967296)",
            "REPEAT(x,4294967296)",
        ] {
            assert!(run(x.clone(), expr).unwrap_err().is_runtime_error());
        }
    }
    for empty in [Value::String(String::new()), Value::Bytes(vec![])] {
        assert_eq!(
            run(empty.clone(), "REPEAT(x,9223372036854775807)"),
            Ok(empty)
        );
    }
}

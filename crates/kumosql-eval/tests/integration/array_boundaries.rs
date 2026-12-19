//! Extreme array positions and exact ranges through both public input syntaxes.
use kumosql_eval::{evaluate, Database, EvalFailure, EvalOptions, EvalType, Numeric, Table, Value};

fn run(table: Table, expr: &str) -> Result<Value, EvalFailure> {
    let db = Database::with_tables([("t", table)]);
    let read = |source: &str| {
        evaluate(
            &format!("SELECT {expr} FROM {source}"),
            &db,
            &EvalOptions::default(),
        )
        .map(|mut out| {
            assert_eq!(out.rows.len(), 1);
            assert_eq!(out.rows[0].len(), 1);
            out.rows.remove(0).remove(0)
        })
    };
    let sql = read("t");
    assert_eq!(sql, read(r#"${ref("t")}"#));
    sql
}

#[test]
fn extreme_indices_do_not_wrap() {
    for p in [i64::MIN, i64::MAX, 1 << 32, (1 << 32) + 1] {
        let t = Table::with_types(&[("p", "INT64")], vec![vec![Value::Int64(p)]]).unwrap();
        for op in ["ORDINAL", "OFFSET"] {
            assert_eq!(
                run(t.clone(), &format!("[7][SAFE_{op}(p)]")),
                Ok(Value::Null)
            );
            assert!(run(t.clone(), &format!("[7][{op}(p)]"))
                .unwrap_err()
                .is_runtime_error());
        }
    }
}

fn numeric(x: i128) -> Value {
    Value::Numeric(Numeric::from_scaled(x).unwrap())
}

fn sequence(a: i128, b: i128, s: i128) -> Result<Value, EvalFailure> {
    let t = Table::new(
        ["a", "b", "s"]
            .map(|n| (n.into(), EvalType::Numeric))
            .to_vec(),
        vec![vec![numeric(a), numeric(b), numeric(s)]],
    );
    run(t, "GENERATE_ARRAY(a,b,s)")
}

#[test]
fn numeric_distance_and_intermediate_product_can_exceed_i128() {
    let max = Numeric::LIMIT - 1;
    for step in [max, -max] {
        assert_eq!(
            sequence(-step, step, step),
            Ok(Value::Array(vec![
                numeric(-step),
                numeric(0),
                numeric(step)
            ]))
        );
        assert!(sequence(-step, step, step.signum())
            .unwrap_err()
            .is_unsupported());
    }
}

#[test]
fn generation_limit_includes_the_first_item() {
    assert_eq!(
        sequence(1, 16000, 1).unwrap(),
        Value::Array((1..=16000).map(numeric).collect())
    );
    assert!(sequence(1, 16001, 1).unwrap_err().is_unsupported());
    assert!(sequence(1, 1, 0).unwrap_err().is_runtime_error());
    assert_eq!(sequence(1, 0, 1), Ok(Value::Array(vec![])));
}

#[test]
fn lambda_stops_at_the_first_match_or_error() {
    let probe = |xs: Value| {
        let t = Table::new(
            vec![("a".into(), EvalType::array(EvalType::Int64))],
            vec![vec![xs]],
        );
        run(t, "ARRAY_INCLUDES(a, x -> DIV(1, x) = 1)")
    };
    use Value::{Array, Bool, Int64, Null};
    assert_eq!(probe(Null), Ok(Null));
    assert_eq!(probe(Array(vec![Null, Int64(2)])), Ok(Bool(false)));
    assert_eq!(
        probe(Array(vec![Null, Int64(2), Int64(1), Int64(0)])),
        Ok(Bool(true))
    );
    assert!(probe(Array(vec![Null, Int64(2), Int64(0), Int64(1)]))
        .unwrap_err()
        .is_runtime_error());
}

#[test]
fn range_defaults_and_float_limits() {
    let call = |args: &str| {
        let t = Table::with_types(&[("x", "INT64")], vec![vec![Value::Int64(1)]]).unwrap();
        run(t, &format!("GENERATE_ARRAY({args})"))
    };
    assert_eq!(
        call("x,2"),
        Ok(Value::Array(vec![Value::Int64(1), Value::Int64(2)]))
    );
    assert_eq!(
        call("NUMERIC '1',NUMERIC '2.5'"),
        Ok(Value::Array(vec![
            numeric(1_000_000_000),
            numeric(2_000_000_000)
        ]))
    );
    assert_eq!(
        call("1.0,2.75"),
        Ok(Value::Array(vec![Value::Float64(1.0), Value::Float64(2.0)]))
    );
    assert_eq!(call("1, NULL, 0"), Ok(Value::Null));
    for args in [
        "0.25, 2.0",
        "1.0, 2.0, 0.5",
        "0.0, 4503599627370497.0, -1.0",
        "CAST('NaN' AS FLOAT64), 1.0",
        "0.0, CAST('inf' AS FLOAT64)",
    ] {
        assert!(call(args).unwrap_err().is_unsupported(), "{args}");
    }
}
